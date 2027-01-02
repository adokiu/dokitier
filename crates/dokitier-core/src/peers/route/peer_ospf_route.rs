use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Debug,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, SystemTime},
};

use arc_swap::ArcSwap;
use atomic_shim::AtomicU64;
use cidr::{IpCidr, Ipv4Cidr, Ipv6Cidr, Ipv6Inet};
use crossbeam_utils::atomic::AtomicCell;
use dashmap::DashMap;
use ordered_hash_map::OrderedHashMap;
use parking_lot::{RwLock, lock_api::RwLockUpgradableReadGuard};
use petgraph::{
    Directed,
    algo::dijkstra,
    graph::{Graph, NodeIndex},
    visit::{EdgeRef, IntoNodeReferences},
};
use prefix_trie::PrefixMap;
use prost::Message;
use quanta::Instant;
use tokio::{
    select,
    sync::{Mutex, RwLock as AsyncRwLock},
    task::{JoinHandle, JoinSet},
};

use crate::{
    config::PeerId,
    config::peers::PeerGroupIdentity,
    foundation::small_map_shard_amount,
    peers::{
        PeerPacketFilter,
        context::{
            ArcPeerContext, NetworkIdentity as CoreNetworkIdentity, PeerContext, PeerContextEvent,
            TrustedKeyMetadata, TrustedKeySource,
        },
        peer_rpc::PeerRpcManager,
        public_ipv6::{
            PublicIpv6PeerRouteInfo, PublicIpv6RouteControl, PublicIpv6Runtime, PublicIpv6Service,
            PublicIpv6SyncTrigger,
        },
        util::shrink_dashmap,
    },
    proto::{
        common::{RuntimeTimestamp as Timestamp, TimestampExt},
        core_peer::peer::{
            ListPublicIpv6InfoResponse as CoreListPublicIpv6InfoResponse,
            PublicIpv6LeaseInfo as CorePublicIpv6LeaseInfo, Route as CoreRouteInfo,
        },
        peer_rpc::{
            BandwidthProbeRpcServer, DirectConnMetric, ForeignNetworkRouteInfoEntry,
            ForeignNetworkRouteInfoKey, OspfRouteRpc, OspfRouteRpcClientFactory,
            OspfRouteRpcServer, PeerGroupInfo, PeerIdVersion, PeerIdentityType,
            PublicIpv6AddrRpcServer, RouteForeignNetworkInfos, RouteForeignNetworkSummary,
            RouteInfoSummaryEntry, RoutePeerInfo, RoutePeerInfos, SyncRouteInfoError,
            SyncRouteInfoRequest, SyncRouteInfoResponse, TrustedCredentialPubkey,
            TrustedCredentialPubkeyProof, WithdrawnPeerInfo, route_foreign_network_infos,
            route_foreign_network_summary, sync_route_info_request::ConnInfo,
        },
        rpc_types::{
            self,
            controller::{BaseController, Controller},
        },
    },
};

use super::{
    DefaultRouteCostCalculator, ForeignNetworkRouteInfoMap, NextHopPolicy, Route,
    RouteCostCalculator, RouteCostCalculatorInterface, RouteCostMode, RouteInterfaceBox,
    graph_algo::{dijkstra_peer_edges, dijkstra_with_first_hop},
    route_peer_wire::{
        self, RawRoutePeerInfo, extract_route_peer_infos, patch_credential_route_peer_info,
        raw_credential_bytes, raw_route_peer_info,
    },
};

pub type Version = u32;
pub(crate) mod exchange;
mod forwarding;
mod incremental;
#[cfg(test)]
mod simulation;
use crate::proto::peer_rpc::RouteExchange;
use exchange::*;

// the cost (latency between two peers) is i32, i32::MAX is large enough.
const AVOID_RELAY_COST: usize = i32::MAX as usize;

/// Check if `child` CIDR is a subset of `parent` CIDR.
/// Returns true if `child` is contained within `parent`, or if they are equal.
pub fn cidr_is_subset(child: &IpCidr, parent: &IpCidr) -> bool {
    match (child, parent) {
        (IpCidr::V4(c), IpCidr::V4(p)) => {
            p.first_address() <= c.first_address() && c.last_address() <= p.last_address()
        }
        (IpCidr::V6(c), IpCidr::V6(p)) => {
            p.first_address() <= c.first_address() && c.last_address() <= p.last_address()
        }
        _ => false, // mixed v4/v6
    }
}

/// Check if `child` CIDR is a subset of `parent` CIDR (both as string representations).
pub fn cidr_is_subset_str(child: &str, parent: &str) -> bool {
    let Ok(child_cidr) = child.parse::<IpCidr>() else {
        return false;
    };
    let Ok(parent_cidr) = parent.parse::<IpCidr>() else {
        return false;
    };
    cidr_is_subset(&child_cidr, &parent_cidr)
}

#[derive(Debug, Clone)]
pub struct AtomicVersion(Arc<AtomicU32>);

impl AtomicVersion {
    pub fn new() -> Self {
        AtomicVersion(Arc::new(AtomicU32::new(0)))
    }

    pub fn get(&self) -> Version {
        self.0.load(Ordering::Relaxed)
    }

    pub fn inc(&self) -> Version {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn set_if_larger(&self, version: Version) -> bool {
        // return true if the version is set.
        self.0.fetch_max(version, Ordering::Relaxed) < version
    }
}

impl From<Version> for AtomicVersion {
    fn from(version: Version) -> Self {
        AtomicVersion(Arc::new(AtomicU32::new(version)))
    }
}

#[derive(Debug, Clone)]
pub struct OspfPeerInfo {
    pub peer_id: PeerId,
    pub info: RoutePeerInfo,
}

#[derive(Debug, Clone)]
pub struct OspfPeerConnInfo {
    pub peer_id: PeerId,
    pub connected_peers: BTreeSet<PeerId>,
}

#[derive(Debug, Clone)]
pub struct OspfRouteSnapshot {
    pub peer_infos: Vec<OspfPeerInfo>,
    pub conn_map: Vec<OspfPeerConnInfo>,
    pub suppressed_peer_ids: BTreeSet<PeerId>,
    pub version: Version,
}

impl OspfRouteSnapshot {
    fn lookup(&self) -> OspfRouteSnapshotLookup<'_> {
        OspfRouteSnapshotLookup {
            peer_infos: self
                .peer_infos
                .iter()
                .map(|entry| (entry.peer_id, &entry.info))
                .collect(),
            conn_map: self
                .conn_map
                .iter()
                .map(|entry| (entry.peer_id, entry))
                .collect(),
        }
    }
}

struct OspfRouteSnapshotLookup<'a> {
    peer_infos: HashMap<PeerId, &'a RoutePeerInfo>,
    conn_map: HashMap<PeerId, &'a OspfPeerConnInfo>,
}

impl OspfRouteSnapshotLookup<'_> {
    fn peer_info(&self, peer_id: PeerId) -> Option<&RoutePeerInfo> {
        self.peer_infos.get(&peer_id).copied()
    }

    fn connected_peers<T: FromIterator<PeerId>>(&self, peer_id: PeerId) -> Option<T> {
        self.conn_map
            .get(&peer_id)
            .map(|entry| entry.connected_peers.iter().copied().collect())
    }

    // Use a deterministic endpoint from this SPF snapshot, even while
    // another generation of measurements is arriving in the live database.
    fn metric(&self, a: PeerId, b: PeerId) -> Option<&DirectConnMetric> {
        let (lo, hi) = (a.min(b), a.max(b));
        self.peer_info(lo)
            .and_then(|p| p.direct_conn_metrics.get(&hi))
            .or_else(|| {
                self.peer_info(hi)
                    .and_then(|p| p.direct_conn_metrics.get(&lo))
            })
    }

    fn latency_us<T: RouteCostCalculatorInterface>(&self, a: PeerId, b: PeerId, calc: &T) -> i64 {
        match self.metric(a, b) {
            Some(m) if m.latency_us != 0 => i64::from(m.latency_us),
            Some(m) if m.latency_ms != 0 => i64::from(m.latency_ms) * 1000,
            _ => i64::from(calc.link_latency_ms(a, b).max(1)) * 1000,
        }
    }

    fn get_avoid_relay_data(&self, peer_id: PeerId) -> bool {
        // if avoid relay, just set all outgoing edges to a large value: AVOID_RELAY_COST.
        self.peer_info(peer_id)
            .and_then(|x| x.feature_flag)
            .map(|x| x.avoid_relay_data)
            .unwrap_or_default()
    }
}

type PeerGraph = Graph<PeerId, usize, Directed>;
type PeerIdToNodeIdxMap = HashMap<PeerId, NodeIndex>;

#[derive(Debug, Clone, Copy)]
pub struct OspfNextHopInfo {
    pub next_hop_peer_id: PeerId,
    pub path_latency: i32,
    pub path_len: usize, // path includes src and dst.
    pub version: Version,
}

type NextHopMap = DashMap<PeerId, OspfNextHopInfo>;

/// One direct link in the mode-specific edge list (peer-id keyed).
#[derive(Debug, Clone)]
struct SmartEdge {
    from: PeerId,
    to: PeerId,
    latency_us: i64,
    loss_pct: f32,
    avoid_relay: bool,
    /// Mbps the `from` peer reports forwarding out of this link (all
    /// destinations) — propagated via peer center for remote links.
    forward_total_mbps: f64,
    /// Per-final-destination forwarded rates on this link, reported by the
    /// `from` peer.
    dst_rates_mbps: std::collections::BTreeMap<PeerId, f64>,
}

// computed with SyncedRouteInfo snapshot. used to get next hop.
#[derive(Debug)]
pub struct OspfRouteTable {
    peer_infos: DashMap<PeerId, RoutePeerInfo>,
    next_hop_map: NextHopMap,
    suppressed_peer_ids: DashMap<PeerId, ()>,
    ipv4_peer_id_map: DashMap<Ipv4Addr, PeerIdVersion>,
    ipv6_peer_id_map: DashMap<Ipv6Addr, PeerIdVersion>,
    cidr_peer_id_map: ArcSwap<PrefixMap<Ipv4Cidr, PeerIdVersion>>,
    cidr_v6_peer_id_map: ArcSwap<PrefixMap<Ipv6Cidr, PeerIdVersion>>,
    next_hop_map_version: AtomicVersion,
    pending_latency: DashMap<PeerId, switching::Proposal>,
    switched: DashMap<PeerId, switching::History>,
    recovering: DashMap<PeerId, Instant>,
    smart_spare: parking_lot::Mutex<HashMap<PeerId, PeerId>>,
    tree: parking_lot::Mutex<incremental::Tree>,
}

mod switching;
const LATENCY_HOLD: Duration = Duration::from_millis(1500);

impl OspfRouteTable {
    pub fn new() -> Self {
        OspfRouteTable {
            peer_infos: DashMap::with_shard_amount(small_map_shard_amount()),
            next_hop_map: DashMap::with_shard_amount(small_map_shard_amount()),
            suppressed_peer_ids: DashMap::with_shard_amount(small_map_shard_amount()),
            ipv4_peer_id_map: DashMap::with_shard_amount(small_map_shard_amount()),
            ipv6_peer_id_map: DashMap::with_shard_amount(small_map_shard_amount()),
            cidr_peer_id_map: ArcSwap::new(Arc::new(PrefixMap::new())),
            cidr_v6_peer_id_map: ArcSwap::new(Arc::new(PrefixMap::new())),
            next_hop_map_version: AtomicVersion::new(),
            pending_latency: DashMap::with_shard_amount(small_map_shard_amount()),
            switched: Default::default(),
            recovering: Default::default(),
            smart_spare: Default::default(),
            tree: Default::default(),
        }
    }

    pub fn get_next_hop(&self, dst_peer_id: PeerId) -> Option<OspfNextHopInfo> {
        if self.suppressed_peer_ids.contains_key(&dst_peer_id) {
            return None;
        }
        self.get_topology_next_hop(dst_peer_id)
    }

    pub fn get_topology_next_hop(&self, dst_peer_id: PeerId) -> Option<OspfNextHopInfo> {
        let cur_version = self.next_hop_map_version.get();
        self.next_hop_map.get(&dst_peer_id).and_then(|x| {
            if x.version >= cur_version {
                Some(*x)
            } else {
                None
            }
        })
    }

    pub fn peer_reachable(&self, peer_id: PeerId) -> bool {
        self.get_next_hop(peer_id).is_some()
    }

    pub fn topology_peer_reachable(&self, peer_id: PeerId) -> bool {
        self.get_topology_next_hop(peer_id).is_some()
    }

    pub fn get_peer_info(&self, peer_id: PeerId) -> Option<RoutePeerInfo> {
        self.peer_infos.get(&peer_id).map(|x| x.clone())
    }

    fn sync_suppressed_peer_ids(&self, snapshot: &OspfRouteSnapshot) {
        self.suppressed_peer_ids
            .retain(|peer_id, _| snapshot.suppressed_peer_ids.contains(peer_id));
        for peer_id in &snapshot.suppressed_peer_ids {
            self.suppressed_peer_ids.insert(*peer_id, ());
        }
    }

    // return graph and start node index (node of my peer id).
    fn build_peer_graph_from_snapshot<T: RouteCostCalculatorInterface>(
        my_peer_id: PeerId,
        snapshot: &OspfRouteSnapshot,
        lookup: &OspfRouteSnapshotLookup<'_>,
        cost_calc: &T,
        smart_edges: &mut Vec<SmartEdge>,
    ) -> (PeerGraph, NodeIndex) {
        let mut graph: PeerGraph = PeerGraph::new();

        let mut start_node_idx = None;
        let mut peer_id_to_node_index = PeerIdToNodeIdxMap::new();
        for entry in &snapshot.peer_infos {
            let peer_id = entry.peer_id;

            if entry.info.version == 0 {
                continue;
            }

            let node_idx = graph.add_node(peer_id);

            peer_id_to_node_index.insert(peer_id, node_idx);
            if peer_id == my_peer_id {
                start_node_idx = Some(node_idx);
            }
        }

        if start_node_idx.is_none() {
            return (graph, NodeIndex::end());
        }

        for (&src_peer_id, src_node_idx) in &peer_id_to_node_index {
            if src_peer_id != my_peer_id && snapshot.suppressed_peer_ids.contains(&src_peer_id) {
                continue;
            }
            let connected_peers: BTreeSet<_> =
                lookup.connected_peers(src_peer_id).unwrap_or_default();

            // if avoid relay, just set all outgoing edges to a large value: AVOID_RELAY_COST.
            let peer_avoid_relay_data = lookup.get_avoid_relay_data(src_peer_id);

            for dst_peer_id in connected_peers.iter() {
                let Some(dst_node_idx) = peer_id_to_node_index.get(dst_peer_id) else {
                    continue;
                };

                // OSPF 2-Way requirement: an adjacency is only routed through
                // when BOTH endpoints currently advertise each other. One
                // side still listing the link (stale conn_info from a
                // half-dead / one-way tunnel) must not put the edge into the
                // graph — traffic forwarded into such an edge blackholes.
                let bidirectional = lookup
                    .conn_map
                    .get(dst_peer_id)
                    .is_some_and(|row| row.connected_peers.contains(&src_peer_id));
                if !bidirectional {
                    continue;
                }

                let mut cost = cost_calc.calculate_cost(src_peer_id, *dst_peer_id) as usize;
                if peer_avoid_relay_data {
                    cost += AVOID_RELAY_COST;
                }

                graph.add_edge(*src_node_idx, *dst_node_idx, cost);

                smart_edges.push(SmartEdge {
                    from: src_peer_id,
                    to: *dst_peer_id,
                    latency_us: lookup.latency_us(src_peer_id, *dst_peer_id, cost_calc),
                    loss_pct: lookup
                        .metric(src_peer_id, *dst_peer_id)
                        .map(|m| m.loss_perm as f32 / 10.0)
                        .unwrap_or_else(|| cost_calc.link_loss_pct(src_peer_id, *dst_peer_id)),
                    avoid_relay: peer_avoid_relay_data,
                    forward_total_mbps: cost_calc
                        .link_forward_total_mbps(src_peer_id, *dst_peer_id),
                    dst_rates_mbps: cost_calc.link_dst_rates_map(src_peer_id, *dst_peer_id),
                });
            }
        }

        (graph, start_node_idx.unwrap())
    }

    pub fn clean_expired_route_info(&self) {
        let cur_version = self.next_hop_map_version.get();
        self.next_hop_map.retain(|_, v| {
            // remove next hop map for peers we cannot reach.
            v.version >= cur_version
        });
        self.pending_latency
            .retain(|dst, _| self.peer_reachable(*dst));
        self.switched.retain(|dst, _| self.peer_reachable(*dst));
        self.peer_infos.retain(|k, _| {
            // remove peer info for peers we cannot forward to.
            self.peer_reachable(*k)
        });
        self.ipv4_peer_id_map.retain(|_, v| {
            // remove ipv4 map for peers we cannot forward to.
            v.version >= cur_version && self.peer_reachable(v.peer_id)
        });
        self.ipv6_peer_id_map.retain(|_, v| {
            // remove ipv6 map for peers we cannot forward to.
            v.version >= cur_version && self.peer_reachable(v.peer_id)
        });

        shrink_dashmap(&self.peer_infos, None);
        shrink_dashmap(&self.next_hop_map, None);
        shrink_dashmap(&self.suppressed_peer_ids, None);
        shrink_dashmap(&self.ipv4_peer_id_map, None);
        shrink_dashmap(&self.ipv6_peer_id_map, None);
    }

    /// MinLatency mode: pure per-link latency sum, plain Dijkstra.
    fn gen_next_hop_map_min_latency(
        &self,
        my_peer_id: PeerId,
        edges: &[SmartEdge],
        version: Version,
    ) {
        let weighted = edges
            .iter()
            .map(|e| {
                (
                    e.from,
                    e.to,
                    if e.avoid_relay && e.from != my_peer_id {
                        AVOID_RELAY_COST as i64
                    } else {
                        e.latency_us.max(1)
                    },
                )
            })
            .collect::<Vec<_>>();
        self.additive_paths(my_peer_id, &weighted, 0, RouteCostMode::MinLatency, version);
    }

    // All destinations using one old next hop share a constrained search.
    // Never accept a path through the local node to justify holding a route.
    fn additive_paths(
        &self,
        src: PeerId,
        weighted: &[(PeerId, PeerId, i64)],
        penalty: i64,
        mode: RouteCostMode,
        version: Version,
    ) {
        let reached = self.tree.lock().update(weighted, src);
        let links: HashMap<_, _> = weighted
            .iter()
            .filter(|e| e.0 == src)
            .map(|e| (e.1, e.2))
            .collect();
        let remainder: Vec<_> = weighted
            .iter()
            .copied()
            .filter(|e| e.0 != src && e.1 != src)
            .collect();
        let mut cached = HashMap::new();
        let mut reverse = None;
        for (&dst, &(total, first, hops)) in &reached {
            self.install_mode_candidate(
                src,
                dst,
                (total.saturating_add(penalty), first.unwrap_or(src), hops),
                |hop| {
                    let link = *links.get(&hop)?;
                    let result = cached
                        .entry(hop)
                        .or_insert_with(|| dijkstra_peer_edges(&remainder, hop));
                    let &(tail, _, count) = result.get(&dst)?;
                    // Even if a path exists without us, the neighbour might
                    // prefer to send back to us. Check the loop-free bound.
                    if tail >= total {
                        let to_root = reverse.get_or_insert_with(|| {
                            let edges = weighted
                                .iter()
                                .map(|&(a, b, w)| (b, a, w))
                                .collect::<Vec<_>>();
                            dijkstra_peer_edges(&edges, src)
                        });
                        if tail >= to_root.get(&hop)?.0.saturating_add(total) {
                            return None;
                        }
                    }
                    Some((link.saturating_add(tail).saturating_add(penalty), count + 1))
                },
                mode,
                version,
            );
        }
    }

    /// Smart mode: per-hop base cost (latency + loss + hop) summed along the
    /// path, plus the bottleneck-bandwidth penalty counted ONCE per path. A
    /// path's available bandwidth is the minimum of its links' AVAILABLE
    /// capacity: capacity minus the traffic of every OTHER destination — the
    /// destination being routed never counts against itself (anti-oscillation),
    /// and user-configured node bandwidth overrides auto measurements.
    /// Implemented as a level-restricted Dijkstra per destination: for each
    /// distinct available-capacity level, run base-cost Dijkstra over links
    /// with available capacity >= level and add that level's bottleneck
    /// penalty once; the minimum over levels is the exact optimum of
    /// `sum(base) + ref_bw/bottleneck * w_bw`.
    fn gen_next_hop_map_smart(&self, my_peer_id: PeerId, edges: &[SmartEdge], version: Version) {
        // Fresh per-(link, dst) rates for this rebuild: sampling here (control
        // plane, once per rebuild) keeps the accounting deterministic and
        // avoids any background task touching the data-plane counters.
        crate::peers::link_policy::sample_link_dst_rates();
        let global = crate::peers::link_policy::routing_weights();
        let min_bw = global.min_bandwidth_mbps;
        let base_of = |e: &SmartEdge, util: Option<f64>| -> i64 {
            let mut base = crate::peers::link_policy::link_base_cost_milli(
                e.from,
                e.to,
                e.latency_us,
                e.loss_pct,
                util,
            ) as i64;
            if e.avoid_relay {
                base += AVOID_RELAY_COST as i64;
            }
            base
        };
        // Raw link capacity (manual node bandwidth > per-link > auto probe).
        let raw_cap_of =
            |e: &SmartEdge| -> f64 { crate::peers::link_policy::link_capacity_mbps(e.from, e.to) };
        // Traffic on this link that belongs to destinations OTHER than `dst`:
        // the link owner's flooded/peer-center report, for EVERY node — the
        // local side included. Using live local counters for our own links
        // gave this node edge weights that nobody else could reproduce, which
        // let the per-node SPF trees diverge into forwarding loops.
        let other_traffic_mbps = |e: &SmartEdge, dst: PeerId| -> f64 {
            if e.forward_total_mbps > 0.0 {
                (e.forward_total_mbps - e.dst_rates_mbps.get(&dst).copied().unwrap_or(0.0)).max(0.0)
            } else {
                0.0
            }
        };
        // Available capacity for a route towards `dst`: raw capacity minus the
        // traffic of every OTHER destination on this link. Links leaving this
        // node use our own per-destination counters; remote links use the
        // rates their owner reports via peer center.
        let cap_of = |e: &SmartEdge, dst: PeerId| -> f64 {
            let raw = raw_cap_of(e);
            let other = other_traffic_mbps(e, dst);
            (raw - other).max(0.1)
        };
        // Utilization fraction of the link consumed by other destinations.
        let util_of = |e: &SmartEdge, dst: PeerId| -> Option<f64> {
            let raw = raw_cap_of(e);
            if raw <= 0.1 {
                return None;
            }
            let other = other_traffic_mbps(e, dst);
            Some((other / raw).clamp(0.0, 1.0))
        };
        let mut dsts: Vec<PeerId> = edges.iter().flat_map(|e| [e.from, e.to]).collect();
        dsts.sort_unstable();
        dsts.dedup();

        let mut spares = self.smart_spare.lock();
        spares.clear();
        // With uniform capacity and no destination-specific traffic the
        // bottleneck term is constant. One SPF serves every destination.
        if let Some(first) = edges.first() {
            let cap = raw_cap_of(first).max(0.1);
            if cap >= min_bw
                && edges
                    .iter()
                    .all(|e| e.forward_total_mbps <= 0. && raw_cap_of(e).max(0.1) == cap)
            {
                let weighted: Vec<_> = edges
                    .iter()
                    .map(|e| (e.from, e.to, base_of(e, util_of(e, my_peer_id))))
                    .collect();
                let penalty = ((global.reference_bandwidth_mbps.max(0.1) / cap)
                    * global.bandwidth_weight
                    * 1000.) as i64;
                self.additive_paths(
                    my_peer_id,
                    &weighted,
                    penalty,
                    RouteCostMode::Smart,
                    version,
                );
                let primary = self
                    .next_hop_map
                    .iter()
                    .filter(|n| n.version == version)
                    .map(|n| (*n.key(), n.next_hop_peer_id))
                    .collect();
                *spares = forwarding::alternates(my_peer_id, &weighted, &primary);
                return;
            }
        }
        for dst in dsts {
            // NOTE: the self entry (dst == me) is installed like any other:
            // topology_peer_reachable(self) must stay true, otherwise this
            // node would stop announcing its own route info network-wide.
            // Available capacities at this destination define the levels.
            let mut caps: Vec<f64> = edges
                .iter()
                .map(|e| cap_of(e, dst))
                .filter(|cap| min_bw <= 0.0 || *cap >= min_bw)
                .collect();
            caps.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
            caps.dedup();
            if caps.is_empty() {
                continue;
            }
            let penalty_of = |level: f64| -> i64 {
                ((global.reference_bandwidth_mbps.max(0.1) / level.max(0.1))
                    * global.bandwidth_weight
                    * 1000.) as i64
            };
            // One reverse search per capacity threshold gives both the
            // optimum and every neighbour's remaining cost. Exclude paths
            // returning through us by requiring a strictly smaller tail.
            let mut choices = BTreeMap::<PeerId, (i64, usize, i64)>::new();
            for &level in &caps {
                let weighted: Vec<_> = edges
                    .iter()
                    .filter(|e| cap_of(e, dst) >= level)
                    .map(|e| (e.to, e.from, base_of(e, util_of(e, dst))))
                    .collect();
                let dist = dijkstra_peer_edges(&weighted, dst);
                let Some(&(root_cost, _, _)) = dist.get(&my_peer_id) else {
                    continue;
                };
                let penalty = penalty_of(level);
                for &(hop, source, weight) in &weighted {
                    if source != my_peer_id {
                        continue;
                    }
                    let Some(&(tail, _, hops)) = dist.get(&hop) else {
                        continue;
                    };
                    if tail >= root_cost {
                        continue;
                    }
                    let rem = tail.saturating_add(penalty);
                    let choice = (weight.saturating_add(rem), hops + 1, rem);
                    choices
                        .entry(hop)
                        .and_modify(|old| *old = (*old).min(choice))
                        .or_insert(choice);
                }
            }
            let candidate = if dst == my_peer_id {
                (0, my_peer_id, 0)
            } else {
                let Some(best) = choices
                    .iter()
                    .map(|(&hop, &(total, hops, _))| (total, hop, hops))
                    .min()
                else {
                    continue;
                };
                best
            };
            self.install_mode_candidate(
                my_peer_id,
                dst,
                candidate,
                |hop| {
                    choices
                        .get(&hop)
                        .filter(|choice| choice.2 < candidate.0)
                        .map(|&(v, h, _)| (v, h))
                },
                RouteCostMode::Smart,
                version,
            );
            if let Some(current) = self.next_hop_map.get(&dst)
                && let Some((_, alternate)) = choices
                    .iter()
                    .filter_map(|(&hop, &(total, _, tail))| {
                        (hop != current.next_hop_peer_id
                            && tail < candidate.0
                            && total < AVOID_RELAY_COST as i64)
                            .then_some((total, hop))
                    })
                    .min()
            {
                spares.insert(dst, alternate);
            }
        }
    }

    /// Install one mode-computed candidate with path stickiness: when the best
    /// first hop changed, the previous one is kept only if it still reaches
    /// the destination under the same model (validated over the current edge
    /// list). Both modes use a margin and a sustained improvement window.
    #[allow(clippy::too_many_arguments)]
    fn install_mode_candidate(
        &self,
        my_peer_id: PeerId,
        dst: PeerId,
        candidate: (i64, PeerId, usize),
        via: impl FnOnce(PeerId) -> Option<(i64, usize)>,
        mode: RouteCostMode,
        version: Version,
    ) {
        // Keep public millisecond/cost fields compatible. Compare raw
        // thousandths internally, rounding only after the path sum.
        let display = |v: i64| (v.saturating_add(500) / 1000).clamp(1, i32::MAX as i64) as i32;
        let info = OspfNextHopInfo {
            next_hop_peer_id: candidate.1,
            path_latency: display(candidate.0),
            path_len: candidate.2,
            version,
        };
        let old = self.next_hop_map.get(&dst).map(|x| *x);
        if old.is_some_and(|old| old.version >= version) {
            return;
        }
        let previous = old
            .filter(|old| {
                old.next_hop_peer_id != info.next_hop_peer_id && old.next_hop_peer_id != my_peer_id
            })
            .and_then(|old| {
                let (total, hops) = via(old.next_hop_peer_id)?;
                Some((
                    total,
                    OspfNextHopInfo {
                        next_hop_peer_id: old.next_hop_peer_id,
                        path_latency: display(total),
                        path_len: hops,
                        version,
                    },
                ))
            });
        let mut info = info;
        if let Some((old_cost, previous)) = previous {
            if self.defer_switch(
                dst,
                previous.next_hop_peer_id,
                old_cost,
                info.next_hop_peer_id,
                candidate.0,
                mode,
            ) {
                info = previous;
            }
        } else {
            self.pending_latency.remove(&dst);
            if old.is_some_and(|entry| entry.next_hop_peer_id != info.next_hop_peer_id) {
                // Loss of reachability always overrides preference and cooldown.
                self.switched.remove(&dst);
            }
        }
        self.next_hop_map
            .entry(dst)
            .and_modify(|x| {
                if x.version < version {
                    *x = info;
                }
            })
            .or_insert(info);
    }

    fn gen_next_hop_map_with_least_hop(
        &self,
        graph: &PeerGraph,
        start_node: &NodeIndex,
        version: Version,
    ) {
        if graph.node_weight(*start_node).is_none() {
            tracing::warn!(
                ?start_node,
                version,
                "invalid start node for least-hop route rebuild"
            );
            return;
        }
        let normalize_edge_cost = |e: petgraph::graph::EdgeReference<usize>| {
            if *e.weight() >= AVOID_RELAY_COST {
                AVOID_RELAY_COST + 1
            } else {
                1
            }
        };
        // Step 1: first Dijkstra, compute shortest hop count.
        let path_len_map = dijkstra(graph, *start_node, None, normalize_edge_cost);

        // Step 2: build subgraph containing only shortest-hop and AVOID RELAY edges.
        let mut subgraph: PeerGraph = PeerGraph::new();
        let mut start_node_idx = None;
        for (node_idx, peer_id) in graph.node_references() {
            let new_node_idx = subgraph.add_node(*peer_id);
            if node_idx == *start_node {
                start_node_idx = Some(new_node_idx);
            }
        }

        for edge in graph.edge_references() {
            let (src, tgt) = graph.edge_endpoints(edge.id()).unwrap();
            let Some(src_path_len) = path_len_map.get(&src) else {
                continue;
            };
            let Some(tgt_path_len) = path_len_map.get(&tgt) else {
                continue;
            };
            if *src_path_len + normalize_edge_cost(edge) == *tgt_path_len {
                subgraph.add_edge(src, tgt, *edge.weight());
            }
        }

        // Step 3: second Dijkstra on subgraph, choose least-cost among shortest-hop paths.
        self.gen_next_hop_map_with_least_cost(&subgraph, &start_node_idx.unwrap(), version);
    }

    fn gen_next_hop_map_with_least_cost(
        &self,
        graph: &PeerGraph,
        start_node: &NodeIndex,
        version: Version,
    ) {
        if graph.node_weight(*start_node).is_none() {
            tracing::warn!(
                ?start_node,
                version,
                "invalid start node for least-cost route rebuild"
            );
            return;
        }
        let (costs, next_hops) = dijkstra_with_first_hop(graph, *start_node, |e| *e.weight());

        for (dst, (next_hop, path_len)) in next_hops.iter() {
            let dst_peer_id = *graph.node_weight(*dst).unwrap();
            let candidate = OspfNextHopInfo {
                next_hop_peer_id: *graph.node_weight(*next_hop).unwrap(),
                path_latency: (*costs.get(dst).unwrap() % AVOID_RELAY_COST) as i32,
                path_len: *path_len,
                version,
            };
            let info =
                self.stabilize_next_hop_choice(graph, *start_node, *dst, dst_peer_id, candidate);
            self.next_hop_map
                .entry(dst_peer_id)
                .and_modify(|x| {
                    if x.version < version {
                        *x = info;
                    }
                })
                .or_insert(info);
        }

        self.next_hop_map_version.set_if_larger(version);
    }

    /// Keep the previous first hop for a destination while it still routes to
    /// the destination in the CURRENT graph within a margin of the newly
    /// computed best path. Link cost metrics jitter by a few units every
    /// measurement round; without this margin the chosen first hop flips back
    /// and forth between equal-ish paths, so traffic simultaneously traverses
    /// multiple links (latency/bandwidth jitter, packet reordering). The old
    /// path is fully re-validated in the current graph: the previous first hop
    /// must still be a direct neighbour AND still have a route to the
    /// destination — a dead path never sticks.
    fn stabilize_next_hop_choice(
        &self,
        graph: &PeerGraph,
        start_node: NodeIndex,
        dst: NodeIndex,
        dst_peer_id: PeerId,
        candidate: OspfNextHopInfo,
    ) -> OspfNextHopInfo {
        const SWITCH_MARGIN_PCT: i64 = 20; // candidate must be >=20% better to take over
        let old = match self.next_hop_map.get(&dst_peer_id) {
            Some(x) if x.version < candidate.version => *x,
            _ => return candidate,
        };
        if old.next_hop_peer_id == candidate.next_hop_peer_id || old.path_latency <= 0 {
            return candidate;
        }
        let Some(old_idx) = graph
            .node_references()
            .find(|(idx, w)| **w == old.next_hop_peer_id && *idx != start_node)
            .map(|(idx, _)| idx)
        else {
            return candidate;
        };
        let Some(first) = graph.find_edge(start_node, old_idx) else {
            return candidate;
        };
        // Re-validate the old path end to end in the current graph.
        let (_costs, hops) = dijkstra_with_first_hop(graph, old_idx, |e| *e.weight());
        let Some(&(_, old_hops)) = hops.get(&dst) else {
            return candidate;
        };
        let Some(&old_cost) = _costs.get(&dst) else {
            return candidate;
        };
        // Include our own first link and reject any neighbour whose
        // shortest path may turn straight back through the local node.
        let back = _costs.get(&start_node).copied().unwrap_or(usize::MAX);
        if old_cost >= back.saturating_add(candidate.path_latency.max(0) as usize) {
            return candidate;
        }
        let old_cost = old_cost.saturating_add(graph[first]);
        let total = (old_cost % AVOID_RELAY_COST) as i64;
        let candidate_cost = candidate.path_latency.max(1) as i64;
        if total * 100 > candidate_cost * (100 + SWITCH_MARGIN_PCT) {
            // New best path is more than SWITCH_MARGIN_PCT better: switch.
            return candidate;
        }
        OspfNextHopInfo {
            next_hop_peer_id: old.next_hop_peer_id,
            path_latency: (old_cost % AVOID_RELAY_COST) as i32,
            path_len: old_hops + 1, // +1 for the me -> first hop edge
            version: candidate.version,
        }
    }

    pub fn build_from_snapshot<T: RouteCostCalculatorInterface>(
        &self,
        my_peer_id: PeerId,
        snapshot: &OspfRouteSnapshot,
        cost_mode: Option<RouteCostMode>,
        cost_calc: &T,
    ) {
        self.rebuild(my_peer_id, snapshot, cost_mode, cost_calc, false);
    }

    fn rebuild<T: RouteCostCalculatorInterface>(
        &self,
        my_peer_id: PeerId,
        snapshot: &OspfRouteSnapshot,
        cost_mode: Option<RouteCostMode>,
        cost_calc: &T,
        reuse: bool,
    ) {
        let version = snapshot.version;
        if !matches!(
            cost_mode,
            Some(RouteCostMode::MinLatency | RouteCostMode::Smart)
        ) {
            self.pending_latency.clear();
            self.switched.clear();
        }
        self.sync_suppressed_peer_ids(snapshot);
        let lookup = snapshot.lookup();

        let local_proxy_cidrs = lookup
            .peer_info(my_peer_id)
            .into_iter()
            .flat_map(|info| &info.proxy_cidrs)
            .filter_map(|cidr| cidr.parse::<IpCidr>().ok())
            .collect::<Vec<_>>();

        if reuse {
            for mut entry in self.next_hop_map.iter_mut() {
                entry.version = version;
            }
        } else {
            // build next hop map
            let mut smart_edges: Vec<SmartEdge> = Vec::new();
            let (graph, start_node) = Self::build_peer_graph_from_snapshot(
                my_peer_id,
                snapshot,
                &lookup,
                cost_calc,
                &mut smart_edges,
            );

            if graph.node_count() == 0 {
                tracing::warn!("no peer in graph, cannot build next hop map");
                self.next_hop_map_version.set_if_larger(version);
                self.clean_expired_route_info();
                return;
            }
            if start_node == NodeIndex::end() {
                tracing::warn!(
                    ?my_peer_id,
                    version,
                    "my peer id is missing in graph, skip next-hop rebuild this round"
                );
                self.next_hop_map_version.set_if_larger(version);
                self.clean_expired_route_info();
                return;
            }

            match cost_mode {
                None => self.gen_next_hop_map_with_least_hop(&graph, &start_node, version),
                Some(RouteCostMode::Smart) => {
                    self.gen_next_hop_map_smart(my_peer_id, &smart_edges, version)
                }
                Some(RouteCostMode::MinLatency) => {
                    self.gen_next_hop_map_min_latency(my_peer_id, &smart_edges, version)
                }
                Some(RouteCostMode::LeastHop) => {
                    self.gen_next_hop_map_with_least_cost(&graph, &start_node, version)
                }
            }
        }
        self.next_hop_map_version.set_if_larger(version);
        let mut new_cidr_prefix_trie = PrefixMap::new();
        let mut new_cidr_v6_prefix_trie = PrefixMap::new();

        // build peer_infos, ipv4_peer_id_map, cidr_peer_id_map
        // only set map for peers we can reach.
        for item in self.next_hop_map.iter() {
            if item.version < version {
                // skip if the next hop entry is outdated. (peer is unreachable)
                continue;
            }

            let peer_id = item.key();
            if !self.peer_reachable(*peer_id) {
                continue;
            }

            let Some(info) = lookup.peer_info(*peer_id).cloned() else {
                continue;
            };

            self.peer_infos.insert(*peer_id, info.clone());

            let peer_id_and_version = PeerIdVersion {
                boot_epoch: 0,
                peer_id: *peer_id,
                version,
            };

            let is_new_peer_better = |old_peer: &PeerIdVersion| -> bool {
                if peer_id_and_version.version > old_peer.version {
                    return true;
                }
                if peer_id_and_version.peer_id == old_peer.peer_id {
                    return false;
                }
                let old_next_hop = self.get_next_hop(old_peer.peer_id);
                let new_next_hop = item.value();
                old_next_hop.is_none() || new_next_hop.path_len < old_next_hop.unwrap().path_len
            };

            if let Some(ipv4_addr) = info.ipv4_addr {
                self.ipv4_peer_id_map
                    .entry(ipv4_addr.into())
                    .and_modify(|v| {
                        if is_new_peer_better(v) {
                            *v = peer_id_and_version;
                        }
                    })
                    .or_insert(peer_id_and_version);
            }

            if let Some(ipv6_addr) = info.ipv6_addr.and_then(|x| x.address) {
                self.ipv6_peer_id_map
                    .entry(ipv6_addr.into())
                    .and_modify(|v| {
                        if is_new_peer_better(v) {
                            *v = peer_id_and_version;
                        }
                    })
                    .or_insert(peer_id_and_version);
            }

            if let Some(ipv6_addr) = info
                .ipv6_public_addr_lease
                .as_ref()
                .and_then(|addr| addr.address)
            {
                self.ipv6_peer_id_map
                    .entry(ipv6_addr.into())
                    .and_modify(|v| {
                        if is_new_peer_better(v) {
                            *v = peer_id_and_version;
                        }
                    })
                    .or_insert(peer_id_and_version);
            }

            for cidr in info.proxy_cidrs.iter() {
                let Ok(cidr) = cidr.parse::<IpCidr>() else {
                    tracing::warn!("invalid proxy cidr: {:?}, from peer: {:?}", cidr, peer_id);
                    continue;
                };

                if *peer_id != my_peer_id
                    && local_proxy_cidrs
                        .iter()
                        .any(|local_cidr| cidr_is_subset(&cidr, local_cidr))
                {
                    tracing::debug!(
                        ?peer_id,
                        ?my_peer_id,
                        ?local_proxy_cidrs,
                        ?cidr,
                        "skip remote proxy cidr covered by local announced proxy cidr while building route table"
                    );
                    continue;
                }
                match cidr {
                    IpCidr::V4(cidr) => {
                        new_cidr_prefix_trie
                            .entry(cidr)
                            .and_modify(|e| {
                                // if ourself has same cidr, ensure here put my peer id, so we can know deadloop may happen.
                                if *peer_id == my_peer_id || is_new_peer_better(e) {
                                    *e = peer_id_and_version;
                                }
                            })
                            .or_insert(peer_id_and_version);
                    }

                    IpCidr::V6(cidr) => {
                        new_cidr_v6_prefix_trie
                            .entry(cidr)
                            .and_modify(|e| {
                                // if ourself has same cidr, ensure here put my peer id, so we can know deadloop may happen.
                                if *peer_id == my_peer_id || is_new_peer_better(e) {
                                    *e = peer_id_and_version;
                                }
                            })
                            .or_insert(peer_id_and_version);
                    }
                }
                tracing::debug!(
                    "add cidr: {:?} to peer: {:?}, my peer id: {:?}",
                    cidr,
                    peer_id,
                    my_peer_id
                );
            }
        }

        // Static routes override computed proxy CIDRs (web console managed).
        for (cidr, peer_id) in crate::peers::link_policy::list_static_routes() {
            let apply = |e: &mut PeerIdVersion| {
                e.peer_id = peer_id;
                e.version = u32::MAX;
            };
            match cidr {
                IpCidr::V4(cidr) => {
                    new_cidr_prefix_trie
                        .entry(cidr)
                        .and_modify(apply)
                        .or_insert(PeerIdVersion {
                            boot_epoch: 0,
                            peer_id,
                            version: u32::MAX,
                        });
                }
                IpCidr::V6(cidr) => {
                    new_cidr_v6_prefix_trie
                        .entry(cidr)
                        .and_modify(apply)
                        .or_insert(PeerIdVersion {
                            boot_epoch: 0,
                            peer_id,
                            version: u32::MAX,
                        });
                }
            }
        }

        self.cidr_peer_id_map.store(Arc::new(new_cidr_prefix_trie));
        self.cidr_v6_peer_id_map
            .store(Arc::new(new_cidr_v6_prefix_trie));
        tracing::trace!(
            my_peer_id = my_peer_id,
            cidrs = ?self.cidr_peer_id_map.load(),
            cidrs_v6 = ?self.cidr_v6_peer_id_map.load(),
            "update peer cidr map"
        );
        self.clean_expired_route_info();
    }

    pub fn get_peer_id_for_proxy(&self, ip: &IpAddr) -> Option<PeerId> {
        match ip {
            IpAddr::V4(ipv4) => self
                .cidr_peer_id_map
                .load()
                .get_lpm(&Ipv4Cidr::new(*ipv4, 32).unwrap())
                .map(|x| x.1.peer_id),
            IpAddr::V6(ipv6) => self
                .cidr_v6_peer_id_map
                .load()
                .get_lpm(&Ipv6Cidr::new(*ipv6, 128).unwrap())
                .map(|x| x.1.peer_id),
        }
    }

    pub fn list_routes(
        &self,
        my_peer_id: PeerId,
        route_table_with_cost: &Self,
    ) -> Vec<CoreRouteInfo> {
        let mut routes = Vec::new();
        for item in self.peer_infos.iter() {
            if *item.key() == my_peer_id {
                continue;
            }
            let Some(next_hop_peer) = self.get_next_hop(*item.key()) else {
                continue;
            };
            let next_hop_peer_latency_first = route_table_with_cost.get_next_hop(*item.key());
            let mut route: CoreRouteInfo = item.value().clone().into();
            route.next_hop_peer_id = next_hop_peer.next_hop_peer_id;
            route.cost = next_hop_peer.path_len as i32;
            route.path_latency = next_hop_peer.path_latency;

            route.next_hop_peer_id_latency_first =
                next_hop_peer_latency_first.map(|x| x.next_hop_peer_id);
            route.cost_latency_first = next_hop_peer_latency_first.map(|x| x.path_len as i32);
            route.path_latency_latency_first = next_hop_peer_latency_first.map(|x| x.path_latency);

            route.feature_flag = item.feature_flag;

            routes.push(route);
        }
        routes
    }

    pub fn list_proxy_cidrs_excluding(&self, peer_id: PeerId) -> BTreeSet<Ipv4Cidr> {
        self.cidr_peer_id_map
            .load()
            .iter()
            .filter(|(_, pv)| pv.peer_id != peer_id)
            .map(|(cidr, _)| cidr)
            .collect()
    }

    pub fn list_proxy_cidrs_v6_excluding(&self, peer_id: PeerId) -> BTreeSet<Ipv6Cidr> {
        self.cidr_v6_peer_id_map
            .load()
            .iter()
            .filter(|(_, pv)| pv.peer_id != peer_id)
            .map(|(cidr, _)| cidr)
            .collect()
    }
}

static UPDATE_PEER_INFO_PERIOD: Duration = Duration::from_secs(3600);
static REMOVE_DEAD_PEER_INFO_AFTER: Duration = Duration::from_secs(3660);
static FORCE_USE_CONN_LIST: AtomicBool = AtomicBool::new(false);

/// OSPF Database Description cadence. Every session exchanges its full route
/// database summary at least this often, even with no incremental delta, so a
/// peer that lost rows (restart, GC, dropped batch) is repaired without
/// waiting for unrelated traffic. 300 nodes × ~20 B per summary row is a few
/// KB per peer per period — negligible.
const FULL_SYNC_INTERVAL: Duration = Duration::from_secs(90);

/// OSPF LSRefreshTime analog: re-originate our own LSA (new sequence number)
/// even when nothing changed. This is the last-resort self-healing layer: a
/// lost LSA is re-flooded network-wide within one interval, independent of any
/// per-session bookkeeping. The upstream default (1800 s) is too slow for a
/// console-managed overlay where a missing row means an unreachable node.
const LS_REFRESH_INTERVAL: Duration = Duration::from_secs(180);
// Two missed refresh cycles, including up to 60 seconds of jitter per cycle.
const STALE_LSA_RECHECK_AFTER: Duration = Duration::from_secs(480);

// if a peer is unreachable for `REMOVE_UNREACHABLE_PEER_INFO_AFTER` time, we can remove it because
// 1. all the ospf sessions between two zone are already destroy, new created session will resend the peer info.
// 2. all the dst_saved_peer_info_version in all sessions already remove the peer info, the peer info will be propagated
//    in another zone when two zone restore the conneciton.
// Upstream uses 90s. We tombstone GC removals (see clear_expired_peer), which
// kills the mesh resurrection loop that made short windows unsafe upstream, so
// a tighter window is possible: a crashed peer's entry is reaped 15-20s after
// its last edge disappears instead of after 90-150s.
static REMOVE_UNREACHABLE_PEER_INFO_AFTER: Duration = Duration::from_secs(15);

fn route_peer_inst_id(info: &RoutePeerInfo) -> Option<uuid::Uuid> {
    info.inst_id.map(Into::into)
}

/// Keep only the sender's own connection row from a conn-info payload.
///
/// Used for credential peers that do not have `allow_relay`: we must not adopt
/// their view of other nodes, but their own adjacency to us is what makes the
/// OSPF 2-Way check succeed for the us<->peer edge.
fn filter_conn_info_to_peer(conn_info: &ConnInfo, peer_id: PeerId) -> Option<ConnInfo> {
    match conn_info {
        ConnInfo::ConnPeerList(list) => {
            let rows: Vec<PeerConnInfo> = list
                .peer_conn_infos
                .iter()
                .filter(|row| row.peer_id.map(|p| p.peer_id) == Some(peer_id))
                .cloned()
                .collect();
            if rows.is_empty() {
                return None;
            }
            Some(ConnInfo::ConnPeerList(RouteConnPeerList {
                peer_conn_infos: rows,
            }))
        }
        ConnInfo::ConnBitmap(bitmap) => {
            let idx = bitmap.peer_ids.iter().position(|p| p.peer_id == peer_id)?;
            let connected: Vec<PeerId> = bitmap.get_connected_peers(idx).into_iter().collect();
            Some(ConnInfo::ConnPeerList(RouteConnPeerList {
                peer_conn_infos: vec![PeerConnInfo {
                    peer_id: bitmap.peer_ids.get(idx).cloned(),
                    connected_peer_ids: connected,
                }],
            }))
        }
    }
}

fn is_foreign_network_info_newer(
    next: &ForeignNetworkRouteInfoEntry,
    prev: &ForeignNetworkRouteInfoEntry,
) -> Option<bool> {
    Some(
        SystemTime::try_from(next.last_update?).ok()?
            > SystemTime::try_from(prev.last_update?).ok()?,
    )
}

#[allow(deprecated)]
fn new_route_peer_info_with_version(easytier_version: String) -> RoutePeerInfo {
    RoutePeerInfo {
        peer_id: 0,
        inst_id: Some(uuid::Uuid::nil().into()),
        cost: 0,
        ipv4_addr: None,
        proxy_cidrs: Vec::new(),
        hostname: None,
        udp_nat_type: 0,
        tcp_nat_type: 0,
        // ensure this is updated when the peer_infos/conn_info/foreign_network lock is acquired.
        // else we may assign a older timestamp than iterate time.
        last_update: None,
        version: 0,
        easytier_version,
        feature_flag: None,
        peer_route_id: 0,
        network_length: 24,
        ipv6_addr: None,
        groups: Vec::new(),

        quic_port: None,
        noise_static_pubkey: Vec::new(),
        trusted_credential_pubkeys: Vec::new(),
        ipv6_public_addr_prefix: None,
        ipv6_public_addr_lease: None,
        p2p_group: String::new(),
        boot_epoch: 0,
        metric_sequence: 0,
        metadata_sequence: 0,
        direct_conn_metrics: Default::default(),
        bandwidth_up_mbps: 0.0,
        bandwidth_down_mbps: 0.0,
    }
}

/// Creates a new `RoutePeerInfo` instance with updated information from the given context.
pub fn new_updated_self_route_peer_info(
    my_peer_id: PeerId,
    peer_route_id: u64,
    context: &dyn PeerContext,
    public_ipv6_addr_lease: Option<Ipv6Inet>,
) -> RoutePeerInfo {
    let stun_info = context.stun_info();
    let network_identity = context.network_identity();
    let ipv4 = context.ipv4();
    let noise_static_pubkey = context
        .secure_mode()
        .and_then(|cfg| cfg.public_key().ok())
        .map(|pk| pk.as_bytes().to_vec())
        .unwrap_or_default();
    RoutePeerInfo {
        peer_id: my_peer_id,
        inst_id: Some(context.instance_id().into()),
        cost: 0,
        ipv4_addr: ipv4.as_ref().map(|x| x.address().into()),
        proxy_cidrs: context
            .proxy_cidrs()
            .into_iter()
            .map(|x| x.to_string())
            .collect(),
        hostname: Some(context.hostname()),
        udp_nat_type: stun_info.udp_nat_type,
        tcp_nat_type: stun_info.tcp_nat_type,

        // these two fields should not participate in comparison.
        last_update: None,
        version: 0,

        easytier_version: context.easytier_version(),
        feature_flag: Some(crate::proto::common::PeerFeatureFlag {
            ip_hop_limit: true,
            ..context.feature_flags()
        }),
        peer_route_id,
        network_length: ipv4
            .as_ref()
            .map(|x| x.network_length() as u32)
            .unwrap_or(24),

        ipv6_addr: context.ipv6().map(|x| x.into()),
        ipv6_public_addr_prefix: context.advertised_ipv6_public_addr_prefix().map(|prefix| {
            Ipv6Inet::new(prefix.first_address(), prefix.network_length())
                .unwrap()
                .into()
        }),
        ipv6_public_addr_lease: public_ipv6_addr_lease.map(Into::into),

        groups: context.peer_groups(my_peer_id),

        // Advertise the p2p group so cross-group auto-p2p candidates can be
        // filtered. Never leave it empty when a group is configured.
        p2p_group: network_identity.p2p_group.clone().unwrap_or_default(),

        noise_static_pubkey,

        // Only admin nodes (holding network_secret) publish trusted credential pubkeys
        trusted_credential_pubkeys: if let Some(network_secret) =
            network_identity.network_secret.as_deref()
        {
            context.trusted_credential_pubkeys(network_secret)
        } else {
            Vec::new()
        },

        // Decentralized link-metric flood: advertise OUR measured metrics for
        // every direct link. Retain rounded milliseconds for legacy peers.
        direct_conn_metrics: crate::peers::link_policy::direct_conn_metrics(my_peer_id)
            .into_iter()
            .map(|(peer, (latency_us, loss_perm))| {
                (
                    peer,
                    DirectConnMetric {
                        latency_ms: ((latency_us + 500) / 1000).max(1),
                        latency_us,
                        loss_perm,
                    },
                )
            })
            .collect(),
        bandwidth_up_mbps: crate::peers::link_policy::node_bandwidth(my_peer_id)
            .map(|bw| bw.up_mbps)
            .unwrap_or(0.0),
        bandwidth_down_mbps: crate::peers::link_policy::node_bandwidth(my_peer_id)
            .map(|bw| bw.down_mbps)
            .unwrap_or(0.0),

        ..Default::default()
    }
}

type RouteConnBitmap = crate::proto::peer_rpc::RouteConnBitmap;
type RouteConnPeerList = crate::proto::peer_rpc::RouteConnPeerList;
type PeerConnInfo = crate::proto::peer_rpc::route_conn_peer_list::PeerConnInfo;

/// Attempts to update the `new` RoutePeerInfo based on the `old` RoutePeerInfo.
/// Unix-seconds floor for self-announced route info versions. Own peer_info /
/// conn_info versions are per-process counters, so they reset to 1 on every
/// restart; other nodes reject versions not strictly greater than their
/// stored value. Anchoring the counter at unix seconds makes the first
/// post-restart version larger than anything announced before it, keeping
/// route info monotonic across restarts (same guarantee the foreign-network
/// path already applies). Resolution is seconds: within one second the local
/// counter keeps incrementing past the floor.
fn self_version_floor() -> Version {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as Version)
        .unwrap_or(0)
}

fn try_update_new_peer_info(old: &RoutePeerInfo, new: &mut RoutePeerInfo) -> bool {
    let need_update_periodically = if let Ok(Ok(d)) =
        SystemTime::try_from(old.last_update.unwrap_or_default()).map(|x| x.elapsed())
    {
        d > UPDATE_PEER_INFO_PERIOD
    } else {
        true
    };

    // these two fields should not participate in comparison.
    new.version = old.version;
    new.last_update = old.last_update;

    if *new != *old || need_update_periodically {
        new.version += 1;
        true
    } else {
        false
    }
}

type Error = SyncRouteInfoError;

#[derive(Debug, Clone)]
struct RouteConnInfo {
    boot_epoch: u64,
    connected_peers: BTreeSet<PeerId>,
    version: AtomicVersion,
    last_update: SystemTime,
}

impl Default for RouteConnInfo {
    fn default() -> Self {
        Self {
            boot_epoch: 0,
            connected_peers: BTreeSet::new(),
            version: AtomicVersion::new(),
            last_update: SystemTime::now(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct InterfacePeerSnapshot {
    generation: u64,
    peers: BTreeSet<PeerId>,
    identity_types: BTreeMap<PeerId, Option<PeerIdentityType>>,
    public_keys: BTreeMap<PeerId, Option<Vec<u8>>>,
}

/// Tombstone state for a withdrawn peer. Version floors are inclusive: any
/// stored peer/conn info of the peer with `version <= floor` must be dropped
/// and must not be re-accepted from flooded copies (this is what stops the
/// mesh-wide resurrection ping-pong of dead entries).
#[derive(Debug, Clone, Copy)]
struct WithdrawnPeerInfoState {
    boot_epoch: u64,
    peer_info_version: Version,
    conn_info_version: Version,
    expires_at: SystemTime,
    /// The withdrawal was declared by the peer itself (possibly relayed).
    by_origin: bool,
}

// Tombstones declared by the origin itself (graceful leave) are authoritative
// for the version they cover. peer ids are persistent across restarts now, so
// the same id legitimately comes back with a newer version; this long TTL only
// keeps stale copies of the withdrawn incarnation out and must never delete a
// newer row (see withdraw_peer_infos).
const WITHDRAWN_PEER_INFO_ORIGIN_TTL: Duration = Duration::from_secs(3660);
// Tombstones declared by neighbours (unreachable GC) may be produced by a mere
// link flap, so they get a short TTL and are cleared early by self-claim (the
// peer re-appearing on a live session).
const WITHDRAWN_PEER_INFO_NEIGHBOUR_TTL: Duration = Duration::from_secs(120);

// constructed with all infos synced from all peers.
struct SyncedRouteInfo {
    boot_epoch: u64,
    bandwidth_at: AtomicCell<Option<Instant>>,
    my_peer_id: PeerId,
    default_easytier_version: String,
    peer_infos: RwLock<OrderedHashMap<PeerId, RoutePeerInfo>>,
    // Keep the original protobuf bytes so unknown fields survive multi-hop propagation.
    raw_peer_infos: DashMap<PeerId, RawRoutePeerInfo>,
    conn_map: RwLock<OrderedHashMap<PeerId, RouteConnInfo>>,
    // Tombstones for withdrawn peers, see WithdrawnPeerInfoState.
    withdrawn_peer_infos: RwLock<OrderedHashMap<PeerId, WithdrawnPeerInfoState>>,
    foreign_network: DashMap<ForeignNetworkRouteInfoKey, ForeignNetworkRouteInfoEntry>,
    group_trust_map: DashMap<PeerId, HashMap<String, Vec<u8>>>,
    group_trust_map_cache: DashMap<PeerId, Arc<Vec<String>>>, // cache for group trust map, should sync with group_trust_map
    // Serializes every read-modify-write of the derived group maps. Both
    // proof verification and credential grants update these maps.
    group_trust_update_lock: parking_lot::Mutex<()>,

    // Aggregated trusted credential pubkeys from all admin nodes
    // Maps pubkey bytes -> TrustedCredentialPubkey
    trusted_credential_pubkeys: RwLock<HashMap<Vec<u8>, TrustedCredentialPubkey>>,
    // Tracks the currently accepted peer for non-reusable credentials.
    // Maps credential pubkey bytes -> peer_id.
    non_reusable_credential_owners: DashMap<Vec<u8>, PeerId>,
    // Duplicate non-reusable credential peers are kept for OSPF sync and topology
    // reachability, but excluded from forwarding until owner election selects them.
    suppressed_non_reusable_credential_peers: DashMap<PeerId, ()>,

    version: AtomicVersion,
}

impl Debug for SyncedRouteInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncedRouteInfo")
            .field("default_easytier_version", &self.default_easytier_version)
            .field("peer_infos", &self.peer_infos)
            .field("conn_map", &self.conn_map)
            .field(
                "withdrawn_peer_infos",
                &self.withdrawn_peer_infos.read().len(),
            )
            .field("foreign_network", &self.foreign_network)
            .field("group_trust_map", &self.group_trust_map)
            .field("version", &self.version.get())
            .finish()
    }
}

#[allow(dead_code)]
impl SyncedRouteInfo {
    // Must be called with group_trust_update_lock held.
    fn set_peer_groups_locked(&self, peer_id: PeerId, groups: HashMap<String, Vec<u8>>) {
        if groups.is_empty() {
            self.group_trust_map.remove(&peer_id);
            self.group_trust_map_cache.remove(&peer_id);
            return;
        }

        let group_names = groups.keys().cloned().collect();
        self.group_trust_map.insert(peer_id, groups);
        self.group_trust_map_cache
            .insert(peer_id, Arc::new(group_names));
    }

    // Must be called with group_trust_update_lock held.
    fn get_proof_groups_locked(&self, peer_id: PeerId) -> HashMap<String, Vec<u8>> {
        self.group_trust_map
            .get(&peer_id)
            .map(|groups| {
                groups
                    .iter()
                    .filter(|(_, proof)| !proof.is_empty())
                    .map(|(group, proof)| (group.clone(), proof.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn mark_credential_peer(info: &mut RoutePeerInfo, is_credential_peer: bool) {
        let mut feature_flag = info.feature_flag.unwrap_or_default();
        feature_flag.is_credential_peer = is_credential_peer;
        info.feature_flag = Some(feature_flag);
    }

    fn is_credential_peer_info(info: &RoutePeerInfo) -> bool {
        info.feature_flag
            .as_ref()
            .map(|x| x.is_credential_peer)
            .unwrap_or(false)
    }

    fn credential_is_reusable(info: &TrustedCredentialPubkey) -> bool {
        info.reusable.unwrap_or(true)
    }

    fn credential_proof_is_valid(
        &self,
        raw_route_info: Option<&RawRoutePeerInfo>,
        proof_idx: usize,
        proof: &TrustedCredentialPubkeyProof,
        network_secret: Option<&str>,
    ) -> bool {
        network_secret
            .map(|secret| {
                let Some(raw_route_info) = raw_route_info else {
                    return proof.verify_credential_hmac(secret);
                };
                match raw_credential_bytes(raw_route_info, proof_idx) {
                    Ok(Some(raw_credential_bytes)) => {
                        proof.verify_credential_hmac_with_bytes(&raw_credential_bytes, secret)
                    }
                    Ok(None) | Err(_) => false,
                }
            })
            .unwrap_or(true)
    }

    fn collect_trusted_credentials(
        &self,
        peer_infos: &OrderedHashMap<PeerId, RoutePeerInfo>,
        network_secret: Option<&str>,
        now: i64,
    ) -> (
        HashMap<Vec<u8>, TrustedCredentialPubkey>,
        HashMap<Vec<u8>, TrustedKeyMetadata>,
    ) {
        let mut all_trusted = HashMap::new();
        let mut global_trusted_keys = HashMap::new();

        for (peer_id, info) in peer_infos.iter() {
            if !self.is_admin_peer(info) {
                continue;
            }

            if !info.noise_static_pubkey.is_empty() {
                global_trusted_keys.insert(
                    info.noise_static_pubkey.clone(),
                    TrustedKeyMetadata {
                        source: TrustedKeySource::OspfNode,
                        expiry_unix: None,
                    },
                );
            }

            let raw_route_info = self.raw_peer_infos.get(peer_id);
            let raw_route_info = raw_route_info.as_deref();

            for (proof_idx, proof) in info.trusted_credential_pubkeys.iter().enumerate() {
                if !self.credential_proof_is_valid(raw_route_info, proof_idx, proof, network_secret)
                {
                    continue;
                }

                let Some(credential) = proof.credential.as_ref() else {
                    continue;
                };
                if credential.expiry_unix <= now {
                    continue;
                }

                all_trusted
                    .entry(credential.pubkey.clone())
                    .or_insert_with(|| credential.clone());
                global_trusted_keys.insert(
                    credential.pubkey.clone(),
                    TrustedKeyMetadata {
                        source: TrustedKeySource::OspfCredential,
                        expiry_unix: Some(credential.expiry_unix),
                    },
                );
            }
        }

        (all_trusted, global_trusted_keys)
    }

    fn replace_trusted_credential_pubkeys(
        &self,
        all_trusted: &HashMap<Vec<u8>, TrustedCredentialPubkey>,
    ) -> HashSet<Vec<u8>> {
        let mut trusted = self.trusted_credential_pubkeys.write();
        let prev_trusted = trusted.keys().cloned().collect();
        *trusted = all_trusted.clone();

        prev_trusted
    }

    fn collect_non_reusable_credential_owners<F>(
        &self,
        peer_infos: &OrderedHashMap<PeerId, RoutePeerInfo>,
        all_trusted: &HashMap<Vec<u8>, TrustedCredentialPubkey>,
        mut is_peer_active: F,
    ) -> (HashMap<Vec<u8>, PeerId>, BTreeSet<PeerId>)
    where
        F: FnMut(PeerId) -> bool,
    {
        let mut candidates: BTreeMap<Vec<u8>, BTreeSet<PeerId>> = BTreeMap::new();

        for (peer_id, info) in peer_infos.iter() {
            if info.noise_static_pubkey.is_empty() {
                continue;
            }

            let Some(credential) = all_trusted.get(&info.noise_static_pubkey) else {
                continue;
            };
            if Self::credential_is_reusable(credential) {
                continue;
            }
            if !is_peer_active(*peer_id) {
                continue;
            }

            candidates
                .entry(info.noise_static_pubkey.clone())
                .or_default()
                .insert(*peer_id);
        }

        let mut active_owners = HashMap::new();
        let mut duplicate_untrusted_peers = BTreeSet::new();

        for (pubkey, candidate_peer_ids) in candidates {
            let Some(owner_peer_id) = candidate_peer_ids.iter().next().copied() else {
                continue;
            };
            active_owners.insert(pubkey, owner_peer_id);

            duplicate_untrusted_peers.extend(
                candidate_peer_ids
                    .into_iter()
                    .filter(|peer_id| *peer_id != owner_peer_id),
            );
        }

        (active_owners, duplicate_untrusted_peers)
    }

    fn replace_non_reusable_credential_owners(&self, active_owners: HashMap<Vec<u8>, PeerId>) {
        self.non_reusable_credential_owners
            .retain(|pubkey, _| active_owners.contains_key(pubkey));

        for (pubkey, peer_id) in active_owners {
            self.non_reusable_credential_owners.insert(pubkey, peer_id);
        }
    }

    fn replace_suppressed_non_reusable_credential_peers(
        &self,
        suppressed_peers: BTreeSet<PeerId>,
    ) -> bool {
        let current: BTreeSet<_> = self
            .suppressed_non_reusable_credential_peers
            .iter()
            .map(|entry| *entry.key())
            .collect();
        if current == suppressed_peers {
            return false;
        }

        self.suppressed_non_reusable_credential_peers
            .retain(|peer_id, _| suppressed_peers.contains(peer_id));

        for peer_id in suppressed_peers {
            self.suppressed_non_reusable_credential_peers
                .insert(peer_id, ());
        }

        self.version.inc();
        true
    }

    fn update_credential_groups(
        &self,
        peer_infos: &OrderedHashMap<PeerId, RoutePeerInfo>,
        all_trusted: &HashMap<Vec<u8>, TrustedCredentialPubkey>,
    ) {
        let _group_trust_lock = self.group_trust_update_lock.lock();
        for (_, info) in peer_infos.iter() {
            if info.noise_static_pubkey.is_empty() {
                continue;
            }

            let Some(credential) = all_trusted.get(&info.noise_static_pubkey) else {
                continue;
            };
            let mut group_map = self.get_proof_groups_locked(info.peer_id);
            for group in &credential.groups {
                group_map.entry(group.clone()).or_default();
            }
            self.set_peer_groups_locked(info.peer_id, group_map);
        }
    }

    fn collect_revoked_credential_peers(
        peer_infos: &OrderedHashMap<PeerId, RoutePeerInfo>,
        prev_trusted: &HashSet<Vec<u8>>,
        all_trusted: &HashMap<Vec<u8>, TrustedCredentialPubkey>,
    ) -> BTreeSet<PeerId> {
        let mut untrusted_peers = BTreeSet::new();

        for (peer_id, info) in peer_infos.iter() {
            if info.noise_static_pubkey.is_empty() || info.version == 0 {
                continue;
            }

            if prev_trusted.contains(&info.noise_static_pubkey)
                && !all_trusted.contains_key(&info.noise_static_pubkey)
            {
                untrusted_peers.insert(*peer_id);
            }
        }

        untrusted_peers
    }

    fn get_connected_peers<T: FromIterator<PeerId>>(&self, peer_id: PeerId) -> Option<T> {
        self.conn_map
            .read()
            .get(&peer_id)
            .map(|x| x.connected_peers.iter().copied().collect())
    }

    fn route_snapshot(&self) -> OspfRouteSnapshot {
        // Pair metadata and adjacency under the same read locks. Otherwise
        // a concurrent restart can combine an old VPN IP with new links.
        let peer_infos = self.peer_infos.read();
        let conn_map = self.conn_map.read();
        let version = self.version.get();
        OspfRouteSnapshot {
            peer_infos: peer_infos
                .iter()
                .map(|(peer_id, info)| OspfPeerInfo {
                    peer_id: *peer_id,
                    info: info.clone(),
                })
                .collect(),
            conn_map: conn_map
                .iter()
                .filter(|(id, row)| {
                    peer_infos
                        .get(*id)
                        .is_none_or(|p| epoch_cmp(p.boot_epoch, row.boot_epoch).is_eq())
                })
                .map(|(peer_id, info)| OspfPeerConnInfo {
                    peer_id: *peer_id,
                    connected_peers: info.connected_peers.clone(),
                })
                .collect(),
            suppressed_peer_ids: self
                .suppressed_non_reusable_credential_peers
                .iter()
                .map(|entry| *entry.key())
                .collect(),
            version,
        }
    }

    fn remove_peer(&self, peer_id: PeerId) {
        self.remove_peers([peer_id]);
    }

    fn remove_peers<I>(&self, peer_ids: I)
    where
        I: IntoIterator<Item = PeerId>,
    {
        let peer_ids: HashSet<_> = peer_ids.into_iter().collect();
        if peer_ids.is_empty() {
            return;
        }

        for peer_id in &peer_ids {
            tracing::warn!(?peer_id, "remove_peer from synced_route_info");
        }

        {
            let mut peer_infos = self.peer_infos.write();
            let mut conn_map = self.conn_map.write();
            for peer_id in &peer_ids {
                peer_infos.remove(peer_id);
                conn_map.remove(peer_id);
            }
        }

        self.cleanup_removed_peers(peer_ids);
        self.version.inc();
    }

    fn cleanup_removed_peers(&self, mut peer_ids: HashSet<PeerId>) {
        // A live sync may have restored a row since it was withdrawn. Do not
        // erase the new row's cached bytes or its derived trust state.
        let current = self.peer_infos.read();
        peer_ids.retain(|peer_id| !current.contains_key(peer_id));
        if peer_ids.is_empty() {
            return;
        }
        {
            let _group_trust_lock = self.group_trust_update_lock.lock();
            for peer_id in &peer_ids {
                self.group_trust_map.remove(peer_id);
                self.group_trust_map_cache.remove(peer_id);
            }
            shrink_dashmap(&self.group_trust_map, None);
            shrink_dashmap(&self.group_trust_map_cache, None);
        }
        for peer_id in &peer_ids {
            self.raw_peer_infos.remove(peer_id);
        }
        self.foreign_network
            .retain(|k, _| !peer_ids.contains(&k.peer_id));

        shrink_dashmap(&self.raw_peer_infos, None);
        shrink_dashmap(&self.foreign_network, None);
    }

    /// Record tombstones for the given withdrawals and delete any stored
    /// entries of those peers. Returns true when this changed the synced state
    /// (i.e. the change must be re-flooded and the route table rebuilt).
    /// Withdrawals for `my_peer_id` are ignored: a relayed stale tombstone
    /// must never make us delete our own route/conn rows.
    fn withdraw_peer_infos(&self, my_peer_id: PeerId, withdrawn: &[WithdrawnPeerInfo]) -> bool {
        let mut changed = false;
        for item in withdrawn {
            if item.peer_id == my_peer_id {
                continue;
            }
            if self
                .peer_infos
                .read()
                .get(&item.peer_id)
                .is_some_and(|row| epoch_cmp(row.boot_epoch, item.boot_epoch).is_gt())
            {
                continue;
            }
            let ttl = if item.by_origin {
                WITHDRAWN_PEER_INFO_ORIGIN_TTL
            } else {
                WITHDRAWN_PEER_INFO_NEIGHBOUR_TTL
            };
            let ttl = if item.remaining_secs == 0 {
                ttl
            } else {
                ttl.min(Duration::from_secs(item.remaining_secs.into()))
            };
            {
                let mut tombstones = self.withdrawn_peer_infos.write();
                let state = tombstones
                    .entry(item.peer_id)
                    .or_insert(WithdrawnPeerInfoState {
                        boot_epoch: 0,
                        peer_info_version: 0,
                        conn_info_version: 0,
                        expires_at: SystemTime::now() + ttl,
                        by_origin: false,
                    });
                if epoch_cmp(state.boot_epoch, item.boot_epoch).is_gt() {
                    continue;
                }
                // Never give a neighbour's GC watermark the authority or
                // lifetime of an origin withdrawal, in either arrival order.
                if epoch_cmp(item.boot_epoch, state.boot_epoch).is_gt()
                    || state.expires_at <= SystemTime::now()
                    || (item.by_origin && !state.by_origin)
                {
                    *state = WithdrawnPeerInfoState {
                        boot_epoch: item.boot_epoch,
                        peer_info_version: item.peer_info_version,
                        conn_info_version: item.conn_info_version,
                        expires_at: SystemTime::now() + ttl,
                        by_origin: item.by_origin,
                    };
                } else if item.by_origin == state.by_origin {
                    // Replays cannot extend the original deadline.
                    if item.boot_epoch != 0 {
                        state.boot_epoch = item.boot_epoch;
                    }
                    state.peer_info_version = state.peer_info_version.max(item.peer_info_version);
                    state.conn_info_version = state.conn_info_version.max(item.conn_info_version);
                }
            }

            // Drop stored entries of the withdrawn peer, but only those the
            // tombstone actually covers: no tombstone, origin-declared ones
            // included, may delete a strictly newer incarnation of the peer.
            // peer ids are persistent across restarts (derived from the
            // instance id), so an origin withdrawal only retires the
            // incarnation/version it was issued for - the restarted peer comes
            // back with the same id and a newer version, and that row must
            // survive every relayed copy of the old tombstone. Tombstone
            // floors (not the deletion) are what keep flooded copies from
            // resurrecting older entries afterwards.
            let mut peer_infos = self.peer_infos.write();
            let mut conn_map = self.conn_map.write();
            if peer_infos.get(&item.peer_id).is_some_and(|row| {
                epoch_cmp(row.boot_epoch, item.boot_epoch)
                    .then(row.version.cmp(&item.peer_info_version))
                    .is_gt()
            }) {
                // The newer live announcement supersedes this withdrawal.
                // Its adjacency may still carry the same independent counter.
                continue;
            }
            if peer_infos.remove(&item.peer_id).is_some() {
                self.raw_peer_infos.remove(&item.peer_id);
                changed = true;
            }
            if conn_map.get(&item.peer_id).is_some_and(|row| {
                !epoch_cmp(row.boot_epoch, item.boot_epoch)
                    .then(row.version.get().cmp(&item.conn_info_version))
                    .is_gt()
            }) {
                conn_map.remove(&item.peer_id);
                changed = true;
            }
        }
        if changed {
            self.version.inc();
        }
        changed
    }

    /// Snapshot of all live tombstones, to be carried in every sync round.
    fn list_withdrawn_peer_infos(&self) -> Vec<WithdrawnPeerInfo> {
        let now = SystemTime::now();
        self.withdrawn_peer_infos
            .read()
            .iter()
            .filter(|(_, state)| state.expires_at > now)
            .map(|(peer_id, state)| WithdrawnPeerInfo {
                remaining_secs: state
                    .expires_at
                    .duration_since(now)
                    .unwrap_or_default()
                    .as_secs()
                    .max(1) as u32,
                boot_epoch: state.boot_epoch,
                peer_id: *peer_id,
                peer_info_version: state.peer_info_version,
                conn_info_version: state.conn_info_version,
                by_origin: state.by_origin,
            })
            .collect()
    }

    fn prune_expired_withdrawn_peer_infos(&self) {
        let now = SystemTime::now();
        let mut tombstones = self.withdrawn_peer_infos.write();
        let expired: Vec<PeerId> = tombstones
            .iter()
            .filter(|(_, state)| state.expires_at <= now)
            .map(|(peer_id, _)| *peer_id)
            .collect();
        for peer_id in expired {
            tombstones.remove(&peer_id);
        }
    }

    /// Drop local GC tombstones for peers whose rows we explicitly requested
    /// from a live neighbour (OSPF LSR semantics).
    ///
    /// A tombstone exists to stop stale *unsolicited* copies from resurrecting
    /// a peer we withdrew. When the peer is still advertised by a live neighbour
    /// in its connection list, we ask for its rows by id; the answer is not a
    /// stale copy and must be accepted, otherwise a transient unreachability
    /// fences the peer for the whole tombstone TTL and the route table stays
    /// incomplete until a fleet-wide restart.
    fn release_withdrawn_floor_for(&self, requested: &BTreeSet<PeerId>, rows: &[RoutePeerInfo]) {
        if requested.is_empty() {
            return;
        }
        let mut tombstones = self.withdrawn_peer_infos.write();
        for row in rows {
            if requested.contains(&row.peer_id)
                && row.version != 0
                && tombstones.get(&row.peer_id).is_some_and(|state| {
                    !state.by_origin
                        && !epoch_cmp(row.boot_epoch, state.boot_epoch)
                            .then(row.version.cmp(&state.peer_info_version))
                            .is_lt()
                })
            {
                tombstones.remove(&row.peer_id);
            }
        }
    }

    /// Some(peer_info_version floor) when a RoutePeerInfo of this peer with the
    /// given version must be dropped.
    fn blocked_peer_info_floor(&self, peer_id: PeerId, version: Version) -> Option<Version> {
        self.withdrawn_peer_infos
            .read()
            .get(&peer_id)
            .filter(|state| {
                state.expires_at > SystemTime::now() && state.peer_info_version >= version
            })
            .map(|state| state.peer_info_version)
    }

    /// LSDB header summary (OSPF DBD analog): one entry per known peer with
    /// the currently stored peer-info and conn-info versions. ~12 bytes per
    /// peer; receivers diff it against their own database to trigger refills.
    fn build_route_info_summary(&self) -> Vec<RouteInfoSummaryEntry> {
        let peer_infos = self.peer_infos.read();
        let conn_map = self.conn_map.read();
        let mut out = Vec::with_capacity(peer_infos.len() + conn_map.len());
        for (peer_id, info) in peer_infos.iter() {
            out.push(RouteInfoSummaryEntry {
                boot_epoch: if info.version == 0 {
                    conn_map.get(peer_id).map_or(0, |r| r.boot_epoch)
                } else {
                    info.boot_epoch
                },
                peer_id: *peer_id,
                peer_info_version: info.version,
                conn_info_version: conn_map.get(peer_id).map(|c| c.version.get()).unwrap_or(0),
            });
        }
        for (peer_id, conn) in conn_map.iter() {
            if peer_infos.get(peer_id).is_none() {
                out.push(RouteInfoSummaryEntry {
                    boot_epoch: conn.boot_epoch,
                    peer_id: *peer_id,
                    peer_info_version: 0,
                    conn_info_version: conn.version.get(),
                });
            }
        }
        out
    }

    fn fill_empty_peer_info(&self, peer_ids: &BTreeSet<PeerId>) {
        let mut need_inc_version = false;
        for peer_id in peer_ids {
            // Do not synthesize placeholder rows for withdrawn peers.
            if self.blocked_peer_info_floor(*peer_id, 0).is_some() {
                continue;
            }
            let guard = self.peer_infos.upgradable_read();
            if !guard.contains_key(peer_id) {
                let mut peer_info =
                    new_route_peer_info_with_version(self.default_easytier_version.clone());
                let mut guard = RwLockUpgradableReadGuard::upgrade(guard);
                peer_info.last_update = Some(Timestamp::now());
                guard.insert(*peer_id, peer_info);
                need_inc_version = true;
            } else {
                drop(guard);
            }

            let guard = self.conn_map.upgradable_read();
            if !guard.contains_key(peer_id) {
                let mut guard = RwLockUpgradableReadGuard::upgrade(guard);
                guard.insert(*peer_id, RouteConnInfo::default());
                need_inc_version = true;
            } else {
                drop(guard);
            }
        }
        if need_inc_version {
            self.version.inc();
        }
    }

    fn get_peer_info_version_with_default(&self, peer_id: PeerId) -> Version {
        self.peer_infos
            .read()
            .get(&peer_id)
            .map(|x| x.version)
            .unwrap_or(0)
    }

    fn get_avoid_relay_data(&self, peer_id: PeerId) -> bool {
        // if avoid relay, just set all outgoing edges to a large value: AVOID_RELAY_COST.
        self.peer_infos
            .read()
            .get(&peer_id)
            .and_then(|x| x.feature_flag)
            .map(|x| x.avoid_relay_data)
            .unwrap_or_default()
    }

    fn update_peer_infos(
        &self,
        my_peer_id: PeerId,
        my_peer_route_id: u64,
        dst_peer_id: PeerId,
        peer_infos: &[RoutePeerInfo],
        raw_peer_infos: &[RawRoutePeerInfo],
    ) -> Result<(), Error> {
        let mut need_inc_version = false;
        for (idx, route_info) in peer_infos.iter().enumerate() {
            let mut route_info = route_info.clone();
            let raw_route_info = &raw_peer_infos[idx];
            // Reflected copies cannot replace a local record. Out-of-order
            // records for other IDs are ignored individually below, so they
            // never abort a batch carrying unrelated fresh routes.
            if route_info.peer_id == my_peer_id {
                if route_info.peer_route_id != my_peer_route_id
                    && route_info.version > self_version_floor()
                    && route_info.version > self.get_peer_info_version_with_default(my_peer_id)
                {
                    tracing::warn!(
                        ?my_peer_id,
                        "ignoring a reflected route from another incarnation"
                    );
                }
                continue;
            }
            if let Some(state) = self
                .withdrawn_peer_infos
                .read()
                .get(&route_info.peer_id)
                .copied()
                && state.expires_at > SystemTime::now()
                && epoch_cmp(state.boot_epoch, route_info.boot_epoch).is_gt()
            {
                continue;
            }
            // A live session can reclaim its own row. Preserve its actual
            // version: inventing a higher one here disagrees with the cached
            // wire bytes and makes the next retry look like a duplicate ID.
            if self
                .blocked_peer_info_floor(route_info.peer_id, route_info.version)
                .is_some()
                && !self
                    .withdrawn_peer_infos
                    .read()
                    .get(&route_info.peer_id)
                    .is_some_and(|state| epoch_cmp(route_info.boot_epoch, state.boot_epoch).is_gt())
            {
                if route_info.peer_id != dst_peer_id
                    || self
                        .withdrawn_peer_infos
                        .read()
                        .get(&route_info.peer_id)
                        .is_some_and(|w| {
                            w.by_origin
                                && w.boot_epoch != 0
                                && w.boot_epoch == route_info.boot_epoch
                        })
                {
                    continue;
                }
                self.withdrawn_peer_infos
                    .write()
                    .remove(&route_info.peer_id);
            }

            let mut guard = self.peer_infos.write();
            // time between peers may not be synchronized, so update last_update to local now.
            // note only last_update with larger version will be updated to local saved peer info.
            route_info.last_update = Some(Timestamp::now());

            // Incarnation change: `peer_route_id` is randomized per process, so
            // a restarted peer shows up under the SAME (instance-derived) peer
            // id with a NEW route id. Everything derived from the previous
            // incarnation — its peer info, its adjacency conn_map row (the 2-way
            // adjacency rule reads it), its tombstone and the raw bytes — is
            // obsolete the moment the new incarnation claims itself. Accept the
            // new row even when its re-anchored version is lower than the old
            // watermark (a restarted process starts from its own clock floor),
            // and drop the stale state so routes rebuild immediately. Only rows
            // from the peer's own live session are authoritative; relayed rows
            // must be newer than what we hold so a stale flood cannot revert us.
            let epoch = guard
                .get(&route_info.peer_id)
                .map(|old| epoch_cmp(route_info.boot_epoch, old.boot_epoch))
                .unwrap_or(std::cmp::Ordering::Equal);
            if epoch.is_lt() {
                continue;
            }
            // A connection list or bitmap may have arrived before metadata,
            // leaving only a version-zero placeholder for this ID.
            if guard
                .get(&route_info.peer_id)
                .is_none_or(|p| p.version == 0)
                && route_info.boot_epoch != 0
            {
                let mut links = self.conn_map.write();
                if let Some(link) = links.get(&route_info.peer_id) {
                    match epoch_cmp(link.boot_epoch, route_info.boot_epoch) {
                        std::cmp::Ordering::Greater => continue,
                        std::cmp::Ordering::Less => {
                            links.remove(&route_info.peer_id);
                        }
                        std::cmp::Ordering::Equal => {}
                    }
                }
            }
            let incarnation_change = guard.get(&route_info.peer_id).and_then(|old| {
                (old.version != 0
                    && (old.peer_route_id != route_info.peer_route_id || epoch.is_gt()))
                .then_some((old.version, old.peer_route_id))
            });
            if let Some((old_version, old_route_id)) = incarnation_change {
                let authoritative = route_info.peer_id == dst_peer_id;
                if authoritative || epoch.is_gt() || route_info.version > old_version {
                    let peer_id = route_info.peer_id;
                    let new_route_id = route_info.peer_route_id;
                    let mut conn = self.conn_map.write();
                    if !conn
                        .get(&peer_id)
                        .is_some_and(|c| c.boot_epoch != 0 && c.boot_epoch == route_info.boot_epoch)
                    {
                        conn.remove(&peer_id);
                    }
                    drop(conn);
                    self.withdrawn_peer_infos.write().remove(&peer_id);
                    self.raw_peer_infos.insert(peer_id, raw_route_info.clone());
                    guard.insert(peer_id, route_info);
                    need_inc_version = true;
                    drop(guard);
                    tracing::info!(
                        ?peer_id,
                        old_route_id,
                        new_route_id,
                        ?authoritative,
                        "peer incarnation changed; stale route state invalidated immediately"
                    );
                    continue;
                }
                continue;
            }

            if guard
                .get_mut(&route_info.peer_id)
                .is_none_or(|old| route_info.version > old.version)
            {
                let peer_id = route_info.peer_id;
                self.raw_peer_infos.insert(peer_id, raw_route_info.clone());
                guard.insert(peer_id, route_info);
                need_inc_version = true;
                // A row newer than the withdrawal floor supersedes it: the
                // peer has claimed a new incarnation (possibly after the old
                // row was already deleted, so no incarnation-change match was
                // possible). Drop the tombstone here instead of waiting for
                // it to age out; otherwise every relayed copy keeps deleting
                // this live row for the whole tombstone TTL.
                drop(guard);
                self.withdrawn_peer_infos.write().remove(&peer_id);
            }
        }
        if need_inc_version {
            self.version.inc();
        }
        Ok(())
    }

    fn update_conn_info_one_peer(
        &self,
        peer_id_version: &PeerIdVersion,
        connected_peers: BTreeSet<PeerId>,
    ) -> bool {
        // Tombstone guard: conn rows of a withdrawn peer stay dropped; the edge
        // is restored through the other endpoint's conn row once it reconnects.
        let peer_infos = self.peer_infos.read();
        if peer_id_version.version == 0
            || peer_id_version.peer_id == self.my_peer_id
            || peer_infos
                .get(&peer_id_version.peer_id)
                .is_some_and(|p| !epoch_cmp(p.boot_epoch, peer_id_version.boot_epoch).is_eq())
            || self
                .withdrawn_peer_infos
                .read()
                .get(&peer_id_version.peer_id)
                .is_some_and(|s| {
                    s.expires_at > SystemTime::now()
                        && epoch_cmp(s.boot_epoch, peer_id_version.boot_epoch)
                            .then(s.conn_info_version.cmp(&peer_id_version.version))
                            .is_gt()
                })
        {
            return false;
        }
        let mut guard = self.conn_map.write();
        if guard.get_mut(&peer_id_version.peer_id).is_none_or(|old| {
            epoch_cmp(peer_id_version.boot_epoch, old.boot_epoch)
                .then(peer_id_version.version.cmp(&old.version.get()))
                .is_gt()
        }) {
            guard.insert(
                peer_id_version.peer_id,
                RouteConnInfo {
                    boot_epoch: peer_id_version.boot_epoch,
                    connected_peers,
                    version: peer_id_version.version.into(),
                    last_update: SystemTime::now(),
                },
            );
            return true;
        }

        false
    }

    fn update_conn_info_with_bitmap(&self, conn_bitmap: &RouteConnBitmap) {
        self.fill_empty_peer_info(&conn_bitmap.peer_ids.iter().map(|x| x.peer_id).collect());

        let mut need_inc_version = false;

        for (peer_idx, peer_id_version) in conn_bitmap.peer_ids.iter().enumerate() {
            let connceted_peers = conn_bitmap.get_connected_peers(peer_idx);
            self.fill_empty_peer_info(&connceted_peers);
            need_inc_version |= self.update_conn_info_one_peer(peer_id_version, connceted_peers);
        }
        if need_inc_version {
            self.version.inc();
        }
    }

    fn update_conn_info_with_list(&self, conn_peer_list: &RouteConnPeerList) {
        let mut need_inc_version = false;

        for peer_conn_info in &conn_peer_list.peer_conn_infos {
            let Some(peer_id_version) = peer_conn_info.peer_id else {
                continue;
            };
            let connected_peers: BTreeSet<PeerId> =
                peer_conn_info.connected_peer_ids.iter().copied().collect();

            self.fill_empty_peer_info(&connected_peers);
            need_inc_version |= self.update_conn_info_one_peer(&peer_id_version, connected_peers);
        }
        if need_inc_version {
            self.version.inc();
        }
    }

    fn update_conn_info(&self, conn_info: &ConnInfo) {
        match conn_info {
            ConnInfo::ConnBitmap(conn_bitmap) => {
                self.update_conn_info_with_bitmap(conn_bitmap);
            }
            ConnInfo::ConnPeerList(conn_peer_list) => {
                self.update_conn_info_with_list(conn_peer_list);
            }
        }
    }

    fn update_foreign_network(&self, foreign_network: &RouteForeignNetworkInfos) -> bool {
        let mut changed = false;
        for item in foreign_network.infos.iter().map(Clone::clone) {
            let Some(key) = item.key else {
                continue;
            };
            let Some(mut entry) = item.value else {
                continue;
            };

            entry.last_update = Some(Timestamp::now());

            self.foreign_network
                .entry(key.clone())
                .and_modify(|old_entry| {
                    if entry.version > old_entry.version {
                        *old_entry = entry.clone();
                        changed = true;
                    }
                })
                .or_insert_with(|| {
                    changed = true;
                    entry.clone()
                });
        }
        changed
    }

    fn update_my_peer_info(
        &self,
        my_peer_id: PeerId,
        my_peer_route_id: u64,
        context: &dyn PeerContext,
        public_ipv6_addr_lease: Option<Ipv6Inet>,
    ) -> bool {
        let mut new = new_updated_self_route_peer_info(
            my_peer_id,
            my_peer_route_id,
            context,
            public_ipv6_addr_lease,
        );
        let mut guard = self.peer_infos.upgradable_read();
        let old = guard.get(&my_peer_id);
        new.boot_epoch = self.boot_epoch;
        new.metadata_sequence = old.map_or(1, |x| x.metadata_sequence);
        new.metric_sequence = old.map_or(1, |x| x.metric_sequence);
        if let Some(old) = old {
            if let Some(age) = old
                .last_update
                .and_then(|t| SystemTime::try_from(t).ok())
                .and_then(|t| t.elapsed().ok())
            {
                if age < Duration::from_millis(500) {
                    new.direct_conn_metrics.clone_from(&old.direct_conn_metrics);
                }
                if self
                    .bandwidth_at
                    .load()
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
                {
                    new.bandwidth_up_mbps = old.bandwidth_up_mbps;
                    new.bandwidth_down_mbps = old.bandwidth_down_mbps;
                }
            }
            // Compare to the last published value, not the last sample:
            // sustained drift eventually crosses the threshold.
            for (id, metric) in &mut new.direct_conn_metrics {
                if let Some(prior) = old.direct_conn_metrics.get(id) {
                    let tolerance = (prior.latency_us / 20).clamp(50, 2_000);
                    if metric.latency_us.abs_diff(prior.latency_us) < tolerance {
                        metric.latency_us = prior.latency_us;
                        metric.latency_ms = prior.latency_ms;
                    }
                    if metric.loss_perm.abs_diff(prior.loss_perm) < 5 {
                        metric.loss_perm = prior.loss_perm;
                    }
                }
            }
            let metric_changed = new.direct_conn_metrics != old.direct_conn_metrics
                || new.bandwidth_up_mbps != old.bandwidth_up_mbps
                || new.bandwidth_down_mbps != old.bandwidth_down_mbps;
            if metric_changed {
                new.metric_sequence = new.metric_sequence.saturating_add(1);
            }
            let mut metadata = new.clone();
            metadata
                .direct_conn_metrics
                .clone_from(&old.direct_conn_metrics);
            metadata.bandwidth_up_mbps = old.bandwidth_up_mbps;
            metadata.bandwidth_down_mbps = old.bandwidth_down_mbps;
            metadata.metric_sequence = old.metric_sequence;
            if try_update_new_peer_info(old, &mut metadata) {
                new.metadata_sequence = new.metadata_sequence.saturating_add(1);
            }
        }
        // Floor at unix seconds: the local counter resets on every process
        // restart, and other nodes reject versions <= their stored value.
        // With the persistent peer id (stable across restarts) the first
        // post-restart announcement must therefore already exceed everything
        // that was stored before the restart, or the node would be stuck
        // with stale route info network-wide.
        let new_version = (old.map(|x| x.version).unwrap_or(0) + 1).max(self_version_floor());
        let need_insert_new = if let Some(old) = old {
            try_update_new_peer_info(old, &mut new)
        } else {
            true
        };

        if need_insert_new {
            if old.is_none_or(|v| {
                v.bandwidth_up_mbps != new.bandwidth_up_mbps
                    || v.bandwidth_down_mbps != new.bandwidth_down_mbps
            }) {
                self.bandwidth_at.store(Some(Instant::now()));
            }
            let acl_groups = if old.map(|x| x.groups != new.groups).unwrap_or(true) {
                Some(new.groups.clone())
            } else {
                None
            };

            guard.with_upgraded(|peer_infos| {
                new.last_update = Some(Timestamp::now());
                new.version = new_version;
                peer_infos.insert(my_peer_id, new)
            });
            drop(guard);

            if let Some(acl_groups) = acl_groups {
                self.update_my_group_trusts(my_peer_id, &acl_groups);
            }

            self.version.inc();
            true
        } else {
            false
        }
    }

    // Refresh periodically, or fight back against a withdrawal covering
    // our own live row. Only the origin advances its sequence number. Bound
    // remote input so an invalid floor cannot exhaust the local counter.
    fn refresh_version(current: Version, withdrawn: Option<Version>) -> Option<Version> {
        let now = self_version_floor();
        let floor = withdrawn.unwrap_or(current);
        if floor < current
            || (withdrawn.is_some()
                && floor > now.saturating_add(REMOVE_DEAD_PEER_INFO_AFTER.as_secs() as Version))
        {
            return None;
        }
        Some(floor.checked_add(1)?.max(now))
    }

    /// OSPF LSA refresh for our own router-LSA.
    ///
    /// Re-originates the row even when its content did not change, so a copy
    /// that was lost anywhere in the mesh (dropped batch, GC at a remote,
    /// summarization gap) is flooded again. `seq` (= `version`) must increase,
    /// otherwise correct receivers discard the refresh as stale.
    fn refresh_my_peer_info(&self, withdrawn: Option<Version>) -> bool {
        let my_peer_id = self.my_peer_id;
        let guard = self.peer_infos.upgradable_read();
        let Some(old) = guard.get(&my_peer_id).cloned() else {
            return false;
        };
        let Some(new_version) = Self::refresh_version(old.version, withdrawn) else {
            return false;
        };
        let mut guard = RwLockUpgradableReadGuard::upgrade(guard);
        let mut new = old;
        new.version = new_version;
        new.last_update = Some(Timestamp::now());
        guard.insert(my_peer_id, new);
        drop(guard);
        self.version.inc();
        true
    }

    /// LSA refresh for our own connection-list row (see `refresh_my_peer_info`).
    fn refresh_my_conn_info(&self, withdrawn: Option<Version>) -> bool {
        let my_peer_id = self.my_peer_id;
        let guard = self.conn_map.upgradable_read();
        let Some(old) = guard.get(&my_peer_id).cloned() else {
            return false;
        };
        let Some(new_version) = Self::refresh_version(old.version.get(), withdrawn) else {
            return false;
        };
        let mut guard = RwLockUpgradableReadGuard::upgrade(guard);
        let mut new = old;
        new.version = new_version.into();
        new.last_update = SystemTime::now();
        guard.insert(my_peer_id, new);
        drop(guard);
        self.version.inc();
        true
    }

    fn update_my_conn_info(&self, my_peer_id: PeerId, connected_peers: BTreeSet<PeerId>) -> bool {
        self.fill_empty_peer_info(&connected_peers);

        let guard = self.conn_map.upgradable_read();
        let my_conn_info = guard.get(&my_peer_id);
        // Same unix-seconds floor as update_my_peer_info: keep conn-info
        // versions monotonic across process restarts under a persistent
        // peer id, or peers would drop our connection-list announcements.
        let new_version =
            (my_conn_info.map(|x| x.version.get()).unwrap_or(0) + 1).max(self_version_floor());

        if my_conn_info.is_none_or(|old| old.connected_peers != connected_peers) {
            let mut guard = RwLockUpgradableReadGuard::upgrade(guard);
            guard.insert(
                my_peer_id,
                RouteConnInfo {
                    boot_epoch: self.boot_epoch,
                    connected_peers,
                    version: new_version.into(),
                    last_update: SystemTime::now(),
                },
            );
            self.version.inc();
            true
        } else {
            false
        }
    }

    fn update_my_foreign_network(
        &self,
        my_peer_id: PeerId,
        foreign_networks: ForeignNetworkRouteInfoMap,
    ) -> bool {
        let now = SystemTime::now();
        let now_version = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as Version;
        let mut updated = false;
        for mut item in self
            .foreign_network
            .iter_mut()
            .filter(|x| x.key().peer_id == my_peer_id)
        {
            let (key, entry) = item.pair_mut();
            if let Some(mut new_entry) = foreign_networks.get_mut(key) {
                assert!(!new_entry.foreign_peer_ids.is_empty());
                if let Some(is_newer) = is_foreign_network_info_newer(&new_entry, entry) {
                    let need_renew = is_newer
                        || now
                            .duration_since(entry.last_update.unwrap().try_into().unwrap())
                            .unwrap_or(Duration::from_secs(0))
                            > UPDATE_PEER_INFO_PERIOD;
                    if need_renew {
                        new_entry.version = std::cmp::max(new_entry.version + 1, now_version);
                        *entry = new_entry.clone();
                        updated = true;
                    }
                }
                drop(new_entry);
                foreign_networks.remove(key).unwrap();
            } else if !item.foreign_peer_ids.is_empty() {
                item.foreign_peer_ids.clear();
                item.last_update = Some(Timestamp::now());
                item.version = std::cmp::max(item.version + 1, now_version);
                updated = true;
            }
        }

        for item in foreign_networks.iter() {
            assert!(!item.value().foreign_peer_ids.is_empty());
            self.foreign_network
                .entry(item.key().clone())
                .and_modify(|old_entry| {
                    if item.value().version > old_entry.version {
                        *old_entry = item.value().clone();
                    }
                })
                .or_insert_with(|| {
                    let mut v = item.value().clone();
                    v.version = now_version;
                    v
                });
            updated = true;
        }

        if updated {
            self.version.inc();
        }

        updated
    }

    fn get_next_last_sync_succ_timestamp(&self) -> SystemTime {
        let _peer_info_lock = self.peer_infos.read();
        let _conn_info_lock = self.conn_map.read();
        // TODO: add conn and foreign network lock

        SystemTime::now()
    }

    fn verify_and_update_group_trusts(
        &self,
        peer_infos: &[RoutePeerInfo],
        local_group_declarations: &[PeerGroupIdentity],
        trust_admin_groups_without_proof: bool,
    ) {
        let _group_trust_lock = self.group_trust_update_lock.lock();
        let local_group_declarations = local_group_declarations
            .iter()
            .map(|g| (g.group_name.as_str(), g.group_secret.as_str()))
            .collect::<std::collections::HashMap<&str, &str>>();

        let verify_groups = |info: &RoutePeerInfo| -> HashMap<String, Vec<u8>> {
            let mut trusted_groups_for_peer: HashMap<String, Vec<u8>> = HashMap::new();

            for group_proof in &info.groups {
                let name = &group_proof.group_name;
                let proof_bytes = group_proof.group_proof.clone();

                if let Some(&local_secret) =
                    local_group_declarations.get(group_proof.group_name.as_str())
                {
                    if group_proof.verify(local_secret, info.peer_id) {
                        trusted_groups_for_peer.insert(name.clone(), proof_bytes);
                    } else {
                        tracing::warn!(
                            peer_id = info.peer_id,
                            group = %group_proof.group_name,
                            "Group proof verification failed"
                        );
                    }
                }
            }

            if trust_admin_groups_without_proof && self.is_admin_peer(info) {
                for group_proof in &info.groups {
                    trusted_groups_for_peer
                        .entry(group_proof.group_name.clone())
                        .or_default();
                }
            }

            trusted_groups_for_peer
        };

        for info in peer_infos {
            match self.group_trust_map.entry(info.peer_id) {
                dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                    let trusted_groups_for_peer = verify_groups(info);

                    if trusted_groups_for_peer.is_empty() {
                        entry.remove();
                        self.group_trust_map_cache.remove(&info.peer_id);
                    } else {
                        let group_names = trusted_groups_for_peer.keys().cloned().collect();
                        self.group_trust_map_cache
                            .insert(info.peer_id, Arc::new(group_names));
                        *entry.get_mut() = trusted_groups_for_peer;
                    }
                }
                dashmap::mapref::entry::Entry::Vacant(entry) => {
                    let trusted_groups_for_peer = verify_groups(info);

                    if !trusted_groups_for_peer.is_empty() {
                        let group_names = trusted_groups_for_peer.keys().cloned().collect();
                        self.group_trust_map_cache
                            .insert(info.peer_id, Arc::new(group_names));
                        entry.insert(trusted_groups_for_peer);
                    }
                }
            }
        }
    }

    fn verify_and_update_current_group_trusts(
        &self,
        received_peer_infos: &[RoutePeerInfo],
        local_group_declarations: &[PeerGroupIdentity],
        trust_admin_groups_without_proof: bool,
    ) {
        let peer_ids: HashSet<_> = received_peer_infos
            .iter()
            .map(|info| info.peer_id)
            .collect();
        let peer_infos_guard = self.peer_infos.read();
        let current_peer_infos: Vec<_> = peer_ids
            .iter()
            .filter_map(|peer_id| peer_infos_guard.get(peer_id).cloned())
            .collect();
        self.verify_and_update_group_trusts(
            &current_peer_infos,
            local_group_declarations,
            trust_admin_groups_without_proof,
        );
        // Keep the authoritative peer-info snapshot locked until its derived
        // ACL cache has been updated, so another sync cannot interleave a
        // newer peer version and then be overwritten by this one.
        drop(peer_infos_guard);
    }

    fn verify_and_update_all_current_group_trusts(
        &self,
        local_group_declarations: &[PeerGroupIdentity],
        trust_admin_groups_without_proof: bool,
    ) {
        let peer_infos_guard = self.peer_infos.read();
        let current_peer_infos: Vec<_> = peer_infos_guard
            .iter()
            .map(|(_, info)| info.clone())
            .collect();
        self.verify_and_update_group_trusts(
            &current_peer_infos,
            local_group_declarations,
            trust_admin_groups_without_proof,
        );
        drop(peer_infos_guard);
    }

    fn update_my_group_trusts(&self, my_peer_id: PeerId, groups: &[PeerGroupInfo]) {
        let _group_trust_lock = self.group_trust_update_lock.lock();
        let mut my_group_map = HashMap::new();

        for group in groups.iter() {
            my_group_map.insert(group.group_name.clone(), group.group_proof.clone());
        }

        self.set_peer_groups_locked(my_peer_id, my_group_map);
    }

    /// Collect trusted credential pubkeys from admin nodes (network_secret holders)
    /// and verify credential peers. Returns set of peer_ids that should be removed.
    /// Also returns trusted-key metadata for the core trust-state update.
    fn verify_and_update_credential_trusts(
        &self,
        network_secret: Option<&str>,
    ) -> (Vec<PeerId>, HashMap<Vec<u8>, TrustedKeyMetadata>) {
        self.verify_and_update_credential_trusts_with_active_peers(network_secret, |_| true)
    }

    fn verify_and_update_credential_trusts_with_active_peers<F>(
        &self,
        network_secret: Option<&str>,
        is_peer_active: F,
    ) -> (Vec<PeerId>, HashMap<Vec<u8>, TrustedKeyMetadata>)
    where
        F: FnMut(PeerId) -> bool,
    {
        let (untrusted_peers, global_trusted_keys, _) = self
            .verify_and_update_credential_trusts_with_active_peers_protecting(
                network_secret,
                is_peer_active,
                None,
            );
        (untrusted_peers, global_trusted_keys)
    }

    fn verify_and_update_credential_trusts_with_active_peers_protecting<F>(
        &self,
        network_secret: Option<&str>,
        is_peer_active: F,
        protected_peer_id: Option<PeerId>,
    ) -> (Vec<PeerId>, HashMap<Vec<u8>, TrustedKeyMetadata>, bool)
    where
        F: FnMut(PeerId) -> bool,
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let peer_infos = self.peer_infos.read();
        let (all_trusted, global_trusted_keys) =
            self.collect_trusted_credentials(&peer_infos, network_secret, now);
        let prev_trusted = self.replace_trusted_credential_pubkeys(&all_trusted);
        let (active_non_reusable_owners, mut duplicate_untrusted_peers) =
            self.collect_non_reusable_credential_owners(&peer_infos, &all_trusted, is_peer_active);
        if let Some(protected_peer_id) = protected_peer_id {
            duplicate_untrusted_peers.remove(&protected_peer_id);
        }
        self.replace_non_reusable_credential_owners(active_non_reusable_owners);
        let suppressed_changed =
            self.replace_suppressed_non_reusable_credential_peers(duplicate_untrusted_peers);
        self.update_credential_groups(&peer_infos, &all_trusted);

        let mut untrusted_peers =
            Self::collect_revoked_credential_peers(&peer_infos, &prev_trusted, &all_trusted);
        if let Some(protected_peer_id) = protected_peer_id {
            untrusted_peers.remove(&protected_peer_id);
        }

        // Remove untrusted peers from peer_infos so they won't appear in route graph
        if !untrusted_peers.is_empty() {
            drop(peer_infos); // release read lock before writing
            for peer_id in &untrusted_peers {
                tracing::warn!(?peer_id, "removing untrusted peer from route info");
            }
            self.remove_peers(untrusted_peers.iter().copied());
        }

        (
            untrusted_peers.into_iter().collect(),
            global_trusted_keys,
            suppressed_changed,
        )
    }

    fn is_admin_peer(&self, info: &RoutePeerInfo) -> bool {
        if info.version == 0 {
            return false;
        }
        !Self::is_credential_peer_info(info)
    }

    fn is_credential_peer(&self, peer_id: PeerId) -> bool {
        let peer_infos = self.peer_infos.read();
        peer_infos
            .get(&peer_id)
            .map(Self::is_credential_peer_info)
            .unwrap_or(false)
    }

    fn get_credential_info_by_pubkey(&self, peer_pubkey: &[u8]) -> Option<TrustedCredentialPubkey> {
        if peer_pubkey.is_empty() {
            return None;
        }
        self.trusted_credential_pubkeys
            .read()
            .get(peer_pubkey)
            .cloned()
    }
}

type SessionId = u64;

type AtomicSessionId = atomic_shim::AtomicU64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SyncRequestSnapshot {
    my_session_id: SessionId,
    state_revision: u64,
    is_initiator: bool,
}

struct SessionTask {
    my_peer_id: PeerId,
    task: Arc<std::sync::Mutex<Option<JoinHandle<()>>>>,
}

impl SessionTask {
    fn new(my_peer_id: PeerId) -> Self {
        SessionTask {
            my_peer_id,
            task: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    fn set_task(&self, task: JoinHandle<()>) {
        if let Some(old) = self.task.lock().unwrap().replace(task) {
            old.abort();
        }
    }

    fn is_running(&self) -> bool {
        if let Some(task) = self.task.lock().unwrap().as_ref() {
            !task.is_finished()
        } else {
            false
        }
    }

    async fn stop(&self) {
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for SessionTask {
    fn drop(&mut self) {
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
        tracing::debug!(my_peer_id = self.my_peer_id, "drop SessionTask");
    }
}

impl Debug for SessionTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionTask")
            .field("is_running", &self.is_running())
            .finish()
    }
}

#[derive(Debug)]
struct VersionAndTouchTime {
    epoch: AtomicU64,
    version: AtomicVersion,
    touch_time: AtomicCell<Instant>,
}

impl Default for VersionAndTouchTime {
    fn default() -> Self {
        VersionAndTouchTime {
            epoch: AtomicU64::new(0),
            version: AtomicVersion::new(),
            touch_time: AtomicCell::new(Instant::now()),
        }
    }
}

impl VersionAndTouchTime {
    // Mutations occur under the session lock. A new incarnation can
    // legitimately start below the last acknowledged sequence.
    fn acknowledge(&self, epoch: u64, version: Version) {
        match epoch_cmp(epoch, self.epoch.load(Ordering::Relaxed)) {
            std::cmp::Ordering::Less => return,
            std::cmp::Ordering::Greater => self.version.0.store(version, Ordering::Relaxed),
            std::cmp::Ordering::Equal => self.set_if_larger(version),
        }
        if epoch != 0 {
            self.epoch.store(epoch, Ordering::Relaxed);
        }
        self.touch();
    }
    fn covers(&self, epoch: u64, version: Version) -> bool {
        self.touch();
        !epoch_cmp(self.epoch.load(Ordering::Relaxed), epoch)
            .then(self.get().cmp(&version))
            .is_lt()
    }
    fn touch(&self) {
        self.touch_time.store(Instant::now());
    }

    fn get(&self) -> Version {
        self.version.get()
    }

    fn set_if_larger(&self, version: Version) {
        self.version.set_if_larger(version);
    }

    fn is_expired(&self) -> bool {
        self.touch_time.load().elapsed() > Duration::from_secs(240)
    }
}

// A responder session sends no keepalives when there is no new route data,
// so the only sign that the initiator still owns the session is its
// periodic inbound syncs (forced about every four seconds).
// Treat a longer silence as the initiator having lost this session (e.g.
// restarted) without telling us.
const INITIATOR_SESSION_LIVENESS_TIMEOUT: Duration = Duration::from_secs(16);

// if we need to sync route info with one peer, we create a SyncRouteSession with that peer.
static NEXT_SYNC_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
struct SyncRouteSession {
    generation: u64,
    remote_generation: AtomicCell<(u64, u64)>,
    exchange: parking_lot::Mutex<ExchangeState>,
    primary: AtomicBool,
    dst_peer_id: PeerId,
    dst_saved_peer_info_versions: DashMap<PeerId, VersionAndTouchTime>,
    dst_saved_conn_info_version: DashMap<PeerId, VersionAndTouchTime>,
    dst_saved_foreign_network_versions: DashMap<ForeignNetworkRouteInfoKey, VersionAndTouchTime>,

    // we don't want to send unreachable peer infos / conn infos to peer, so we keep track of them.
    unreachable_peers_for_peer_info: parking_lot::Mutex<BTreeMap<PeerId, Version>>,
    unreachable_peers_for_conn_info: parking_lot::Mutex<BTreeMap<PeerId, Version>>,

    // Keep requests until the data arrives, including when an RPC response is lost.
    missing_peer_ids: parking_lot::Mutex<BTreeSet<PeerId>>,

    last_sync_succ_timestamp: AtomicCell<Option<SystemTime>>,

    /// Next time this session must exchange a full database summary even when
    /// there is no incremental delta to send. This is the OSPF Database
    /// Description exchange: without it a session that has "nothing new" would
    /// never learn that the remote lost (restarted / GC'd) a row, because
    /// summaries are only piggybacked on requests that actually carry data.
    dd_due_at: AtomicCell<Instant>,

    // Last time any sync interaction (inbound request or successful
    // response) confirmed the peer still holds this session. Drives the
    // responder liveness timeout; initialized at session creation.
    last_contact_instant: AtomicCell<Instant>,

    my_session_id: AtomicSessionId,
    dst_session_id: AtomicSessionId,

    // A direct pair maintains a single bidirectional exchange.
    we_are_initiator: AtomicBool,
    dst_is_initiator: AtomicBool,

    // Serializes the compound session state observed by an outbound RPC.
    // A response may only commit while this revision still matches the
    // request snapshot captured before the await.
    state_revision: AtomicU64,

    need_sync_initiator_info: AtomicBool,

    rpc_tx_count: AtomicU32,
    rpc_rx_count: AtomicU32,

    task: SessionTask,

    lock: parking_lot::Mutex<()>,
}

impl SyncRouteSession {
    fn new(my_peer_id: PeerId, dst_peer_id: PeerId) -> Self {
        SyncRouteSession {
            generation: NEXT_SYNC_GENERATION.fetch_add(1, Ordering::Relaxed),
            remote_generation: AtomicCell::new((0, 0)),
            exchange: Default::default(),
            primary: AtomicBool::new(true),
            dst_peer_id,
            dst_saved_peer_info_versions: DashMap::with_shard_amount(small_map_shard_amount()),
            dst_saved_conn_info_version: DashMap::with_shard_amount(small_map_shard_amount()),
            dst_saved_foreign_network_versions: DashMap::with_shard_amount(small_map_shard_amount()),

            unreachable_peers_for_peer_info: parking_lot::Mutex::new(BTreeMap::new()),
            unreachable_peers_for_conn_info: parking_lot::Mutex::new(BTreeMap::new()),

            missing_peer_ids: parking_lot::Mutex::new(BTreeSet::new()),

            last_sync_succ_timestamp: AtomicCell::new(None),
            // Due immediately: the first exchange on a fresh session is always
            // a full summary.
            dd_due_at: AtomicCell::new(Instant::now()),

            last_contact_instant: AtomicCell::new(Instant::now()),

            my_session_id: AtomicSessionId::new(rand::random()),
            dst_session_id: AtomicSessionId::new(0),

            we_are_initiator: AtomicBool::new(false),
            dst_is_initiator: AtomicBool::new(false),
            state_revision: AtomicU64::new(0),

            need_sync_initiator_info: AtomicBool::new(false),

            rpc_tx_count: AtomicU32::new(0),
            rpc_rx_count: AtomicU32::new(0),

            task: SessionTask::new(my_peer_id),

            lock: parking_lot::Mutex::new(()),
        }
    }

    /// True when a periodic full-summary exchange is due (OSPF DD). Cheap:
    /// one atomic load per sync round.
    fn full_sync_due(&self) -> bool {
        Instant::now() >= self.dd_due_at.load()
    }

    fn schedule_next_full_sync(&self) {
        self.dd_due_at.store(
            Instant::now() + FULL_SYNC_INTERVAL + Duration::from_secs(rand::random::<u64>() % 30),
        );
    }

    /// Force the next exchange to be a full summary (used when the remote's
    /// session generation changed, i.e. it restarted).
    fn force_full_sync_now(&self) {
        self.dd_due_at.store(Instant::now());
    }

    fn check_saved_peer_info_update_to_date(&self, peer_id: PeerId, version: Version) -> bool {
        if version == 0 || peer_id == self.dst_peer_id {
            // never send version 0 peer info to dst peer.
            return true;
        }
        self.dst_saved_peer_info_versions
            .get(&peer_id)
            .map(|v| {
                v.touch();
                v.get() >= version
            })
            .unwrap_or(false)
    }

    fn check_saved_conn_version_update_to_date(&self, peer_id: PeerId, version: Version) -> bool {
        if version == 0 || peer_id == self.dst_peer_id {
            // never send version 0 conn bitmap to dst peer.
            return true;
        }
        self.dst_saved_conn_info_version
            .get(&peer_id)
            .map(|v| {
                v.touch();
                v.get() >= version
            })
            .unwrap_or(false)
    }

    fn check_saved_foreign_network_version_update_to_date(
        &self,
        foreign_network_key: &ForeignNetworkRouteInfoKey,
        version: Version,
    ) -> bool {
        if version == 0 || foreign_network_key.peer_id == self.dst_peer_id {
            // never send version 0 foreign network to dst peer.
            return true;
        }

        self.dst_saved_foreign_network_versions
            .get(foreign_network_key)
            .map(|x| {
                x.touch();
                x.get() >= version
            })
            .unwrap_or(false)
    }

    fn update_dst_saved_peer_info_version(&self, infos: &[RoutePeerInfo], dst_peer_id: PeerId) {
        for info in infos.iter() {
            if info.peer_id == dst_peer_id {
                // we never send dst peer info to dst peer, so no need to store it.
                continue;
            }

            self.dst_saved_peer_info_versions
                .entry(info.peer_id)
                .or_default()
                .acknowledge(info.boot_epoch, info.version);
        }
    }

    fn update_dst_saved_conn_bitmap_version(
        &self,
        conn_bitmap: &RouteConnBitmap,
        dst_peer_id: PeerId,
    ) {
        for peer_id_version in conn_bitmap.peer_ids.iter() {
            if peer_id_version.peer_id == dst_peer_id {
                continue;
            }

            self.dst_saved_conn_info_version
                .entry(peer_id_version.peer_id)
                .or_default()
                .acknowledge(peer_id_version.boot_epoch, peer_id_version.version);
        }
    }

    fn update_dst_saved_conn_peer_list_version(
        &self,
        conn_peer_list: &RouteConnPeerList,
        dst_peer_id: PeerId,
    ) {
        for peer_conn_info in &conn_peer_list.peer_conn_infos {
            let Some(peer_id_version) = peer_conn_info.peer_id else {
                continue;
            };
            if peer_id_version.peer_id == dst_peer_id {
                continue;
            }

            self.dst_saved_conn_info_version
                .entry(peer_id_version.peer_id)
                .or_default()
                .acknowledge(peer_id_version.boot_epoch, peer_id_version.version);
        }
    }

    fn update_dst_saved_conn_info_version(&self, conn_info: &ConnInfo, dst_peer_id: PeerId) {
        match conn_info {
            ConnInfo::ConnBitmap(conn_bitmap) => {
                self.update_dst_saved_conn_bitmap_version(conn_bitmap, dst_peer_id);
            }
            ConnInfo::ConnPeerList(peer_list) => {
                self.update_dst_saved_conn_peer_list_version(peer_list, dst_peer_id);
            }
        }
    }

    fn update_dst_saved_foreign_network_version(
        &self,
        foreign_network: &RouteForeignNetworkInfos,
        dst_peer_id: PeerId,
    ) {
        for item in foreign_network.infos.iter() {
            if item.key.as_ref().unwrap().peer_id == dst_peer_id {
                continue;
            }
            self.dst_saved_foreign_network_versions
                .entry(item.key.clone().unwrap())
                .or_default()
                .set_if_larger(item.value.as_ref().unwrap().version);
        }
    }

    fn update_initiator_flag(&self, is_initiator: bool) {
        let _session_lock = self.lock.lock();
        if self.we_are_initiator.load(Ordering::Relaxed) != is_initiator {
            self.we_are_initiator.store(is_initiator, Ordering::Relaxed);
            self.state_revision.fetch_add(1, Ordering::Relaxed);
        }
        self.need_sync_initiator_info.store(true, Ordering::Relaxed);
    }

    // Must be called with the session lock held.
    fn update_remote_state_locked(&self, session_id: SessionId, is_initiator: bool) {
        let session_id_changed = session_id != self.dst_session_id.load(Ordering::Relaxed);
        let initiator_changed = is_initiator != self.dst_is_initiator.load(Ordering::Relaxed);

        if session_id_changed {
            tracing::warn!(?self, ?session_id, "session id mismatch, clear saved info.");
            self.dst_session_id.store(session_id, Ordering::Relaxed);
            self.dst_saved_conn_info_version.clear();
            self.dst_saved_peer_info_versions.clear();
            self.dst_saved_foreign_network_versions.clear();

            self.last_sync_succ_timestamp.store(None);
            // The remote is a new generation: exchange a full summary on the
            // very next round instead of waiting for the periodic DD.
            self.force_full_sync_now();
            *self.exchange.lock() = ExchangeState::default();
            self.unreachable_peers_for_peer_info.lock().clear();
            self.unreachable_peers_for_conn_info.lock().clear();
            self.missing_peer_ids.lock().clear();
        }

        if initiator_changed {
            self.dst_is_initiator.store(is_initiator, Ordering::Relaxed);
        }

        if session_id_changed || initiator_changed {
            self.state_revision.fetch_add(1, Ordering::Relaxed);
        }
    }

    // Under the session lock a newer v2 generation can immediately take
    // over. A legacy initiator must first relinquish its role or expire.
    fn accept_exchange_locked(
        &self,
        id: SessionId,
        initiator: bool,
        msg: Option<&RouteExchange>,
    ) -> bool {
        let previous = self.remote_generation.load();
        if let Some(msg) = msg.filter(|m| m.sender_epoch != 0 && m.session_generation != 0) {
            let next = (msg.sender_epoch, msg.session_generation);
            if next < previous {
                return false;
            }
            if next > previous && previous != (0, 0) && initiator {
                self.update_remote_state_locked(id, true);
                self.remote_generation.store(next);
                return true;
            }
            if self.admit_inbound_locked(id, initiator) {
                self.remote_generation.store(next);
                return true;
            }
            return false;
        }
        self.admit_inbound_locked(id, initiator)
    }

    fn admit_inbound_locked(&self, session_id: SessionId, is_initiator: bool) -> bool {
        let current_session_id = self.dst_session_id.load(Ordering::Relaxed);
        if session_id == current_session_id {
            self.update_remote_state_locked(session_id, is_initiator);
            return true;
        }

        if current_session_id == 0 && !is_initiator && self.we_are_initiator.load(Ordering::Relaxed)
        {
            // The responder can send its first reverse sync before our
            // initiating RPC response arrives and teaches us its session ID.
            self.update_remote_state_locked(session_id, false);
            return true;
        }

        if !is_initiator || self.dst_is_initiator.load(Ordering::Relaxed) {
            return false;
        }

        self.update_remote_state_locked(session_id, true);
        true
    }

    // Must be called with the session lock held.
    fn request_snapshot_locked(&self) -> SyncRequestSnapshot {
        SyncRequestSnapshot {
            my_session_id: self.my_session_id.load(Ordering::Relaxed),
            state_revision: self.state_revision.load(Ordering::Relaxed),
            is_initiator: self.we_are_initiator.load(Ordering::Relaxed),
        }
    }

    // Must be called with the session lock held.
    fn request_is_current_locked(&self, snapshot: SyncRequestSnapshot) -> bool {
        snapshot.my_session_id == self.my_session_id.load(Ordering::Relaxed)
            && snapshot.state_revision == self.state_revision.load(Ordering::Relaxed)
            && snapshot.is_initiator == self.we_are_initiator.load(Ordering::Relaxed)
    }

    // Must be called with the session lock held.
    fn clear_dst_initiator_if_session_unchanged_locked(
        &self,
        expected_dst_session_id: SessionId,
    ) -> bool {
        if self.dst_session_id.load(Ordering::Relaxed) != expected_dst_session_id {
            return false;
        }

        self.update_remote_state_locked(expected_dst_session_id, false);
        true
    }

    // Responder sessions have no outbound keepalive, so the only sign that
    // the initiator still owns the session is its periodic inbound syncs.
    // If no sync interaction arrived within INITIATOR_SESSION_LIVENESS_TIMEOUT,
    // assume the initiator lost this session without telling us and clear the
    // stale role so the election loop can re-establish the edge. Only the
    // flag is cleared; the election loop takes over from there. Returns true
    // if the initiator role was cleared.
    fn clear_stale_dst_initiator(&self) -> bool {
        let _session_lock = self.lock.lock();
        if !self.dst_is_initiator.load(Ordering::Relaxed)
            || self.we_are_initiator.load(Ordering::Relaxed)
        {
            return false;
        }

        if self.last_contact_instant.load().elapsed() < INITIATOR_SESSION_LIVENESS_TIMEOUT {
            return false;
        }

        let session_id = self.dst_session_id.load(Ordering::Relaxed);
        self.update_remote_state_locked(session_id, false);
        true
    }

    fn clean_dst_saved_map(&self) {
        self.dst_saved_peer_info_versions
            .retain(|_, v| !v.is_expired());
        self.dst_saved_peer_info_versions.shrink_to_fit();

        self.dst_saved_conn_info_version
            .retain(|_, v| !v.is_expired());
        self.dst_saved_conn_info_version.shrink_to_fit();

        self.dst_saved_foreign_network_versions
            .retain(|_, v| !v.is_expired());
        self.dst_saved_foreign_network_versions.shrink_to_fit();
    }

    fn update_last_sync_succ_timestamp(&self, next_last_sync_succ_timestamp: SystemTime) {
        let _ = self.last_sync_succ_timestamp.fetch_update(|x| {
            if x.is_none_or(|old| old < next_last_sync_succ_timestamp) {
                Some(Some(next_last_sync_succ_timestamp))
            } else {
                None
            }
        });
    }

    fn short_debug_string(&self) -> String {
        format!(
            "session_dst_peer: {:?}, my_session_id: {:?}, dst_session_id: {:?}, we_are_initiator: {:?}, dst_is_initiator: {:?}, rpc_tx_count: {:?}, rpc_rx_count: {:?}, task: {:?}",
            self.dst_peer_id,
            self.my_session_id,
            self.dst_session_id,
            self.we_are_initiator,
            self.dst_is_initiator,
            self.rpc_tx_count,
            self.rpc_rx_count,
            self.task
        )
    }
}

impl Drop for SyncRouteSession {
    fn drop(&mut self) {
        tracing::debug!(?self, "drop SyncRouteSession");
    }
}

struct PeerRouteServiceImpl {
    health: Health,
    published: ArcSwap<forwarding::Published>,
    failed: ArcSwap<HashSet<PeerId>>,
    spf_notify: tokio::sync::Notify,
    expedite: tokio::sync::Notify,
    urgent: AtomicBool,
    dirty_since: AtomicCell<Option<Instant>>,
    worker_active: AtomicBool,
    force_spf: AtomicBool,
    build_lock: parking_lot::Mutex<()>,
    last_graph: parking_lot::Mutex<Option<forwarding::GraphInputs>>,
    unreachable_since: parking_lot::Mutex<HashMap<PeerId, (u64, Instant)>>,
    last_stale_query: AtomicCell<Option<Instant>>,
    my_peer_id: PeerId,
    my_peer_route_id: u64,
    context: ArcPeerContext,
    sessions: DashMap<PeerId, Arc<SyncRouteSession>>,
    stopped: AtomicBool,
    session_operation: AsyncRwLock<()>,

    interface: Mutex<Option<RouteInterfaceBox>>,

    cost_calculator: std::sync::RwLock<Option<RouteCostCalculator>>,
    route_table: OspfRouteTable,
    route_table_with_cost: OspfRouteTable,
    foreign_network_owner_map: DashMap<CoreNetworkIdentity, Vec<PeerId>>,
    foreign_network_my_peer_id_map: DashMap<(String, PeerId), PeerId>,
    synced_route_info: SyncedRouteInfo,
    public_ipv6_service: std::sync::Mutex<Weak<PublicIpv6Service>>,
    self_public_ipv6_addr_lease: std::sync::Mutex<Option<Ipv6Inet>>,
    cached_local_conn_map: std::sync::Mutex<RouteConnBitmap>,
    cached_local_conn_map_version: AtomicVersion,
    cached_interface_peer_snapshot: std::sync::Mutex<Arc<InterfacePeerSnapshot>>,
    interface_peers_generation: AtomicU64,
    applied_interface_peers_generation: AtomicU64,
    applied_interface_peers: std::sync::Mutex<BTreeSet<PeerId>>,
    self_conn_info_withdrawn: AtomicBool,

    last_update_my_foreign_network: AtomicCell<Option<Instant>>,

    peer_info_last_update: AtomicCell<Instant>,

    /// Next self-LSA refresh (OSPF LSRefreshTime analog). Re-originates our own
    /// router-LSA and connection list even without a semantic change, so any
    /// copy lost in the mesh is rebuilt without operator intervention.
    my_lsa_refresh_at: AtomicCell<Instant>,
}

impl Debug for PeerRouteServiceImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerRouteServiceImpl")
            .field("my_peer_id", &self.my_peer_id)
            .field("my_peer_route_id", &self.my_peer_route_id)
            .field("network", &self.context.network_identity())
            .field("sessions", &self.sessions)
            .field("route_table", &self.route_table)
            .field("route_table_with_cost", &self.route_table_with_cost)
            .field("synced_route_info", &self.synced_route_info)
            .field("foreign_network_owner_map", &self.foreign_network_owner_map)
            .field(
                "foreign_network_my_peer_id_map",
                &self.foreign_network_my_peer_id_map,
            )
            .field(
                "cached_local_conn_map",
                &self.cached_local_conn_map.lock().unwrap(),
            )
            .finish()
    }
}

#[allow(dead_code)]
impl PeerRouteServiceImpl {
    fn new(my_peer_id: PeerId, context: ArcPeerContext) -> Self {
        PeerRouteServiceImpl {
            health: Default::default(),
            published: ArcSwap::from_pointee(Default::default()),
            failed: ArcSwap::from_pointee(Default::default()),
            spf_notify: Default::default(),
            expedite: Default::default(),
            urgent: AtomicBool::new(false),
            dirty_since: AtomicCell::new(None),
            worker_active: AtomicBool::new(false),
            force_spf: AtomicBool::new(false),
            build_lock: Default::default(),
            last_graph: Default::default(),
            my_peer_id,
            my_peer_route_id: rand::random(),
            context: context.clone(),
            sessions: DashMap::with_shard_amount(small_map_shard_amount()),
            stopped: AtomicBool::new(false),
            session_operation: AsyncRwLock::new(()),

            interface: Mutex::new(None),

            cost_calculator: std::sync::RwLock::new(Some(Box::new(DefaultRouteCostCalculator))),

            route_table: OspfRouteTable::new(),
            route_table_with_cost: OspfRouteTable::new(),
            foreign_network_owner_map: DashMap::with_shard_amount(small_map_shard_amount()),
            foreign_network_my_peer_id_map: DashMap::with_shard_amount(small_map_shard_amount()),

            synced_route_info: SyncedRouteInfo {
                boot_epoch: next_epoch(context.instance_id(), my_peer_id),
                bandwidth_at: AtomicCell::new(None),
                my_peer_id,
                default_easytier_version: context.easytier_version(),
                peer_infos: RwLock::new(OrderedHashMap::new()),
                raw_peer_infos: DashMap::with_shard_amount(small_map_shard_amount()),
                conn_map: RwLock::new(OrderedHashMap::new()),
                withdrawn_peer_infos: RwLock::new(OrderedHashMap::new()),
                foreign_network: DashMap::with_shard_amount(small_map_shard_amount()),
                group_trust_map: DashMap::with_shard_amount(small_map_shard_amount()),
                group_trust_map_cache: DashMap::with_shard_amount(small_map_shard_amount()),
                group_trust_update_lock: parking_lot::Mutex::new(()),
                trusted_credential_pubkeys: RwLock::new(HashMap::new()),
                non_reusable_credential_owners: DashMap::with_shard_amount(small_map_shard_amount()),
                suppressed_non_reusable_credential_peers: DashMap::with_shard_amount(
                    small_map_shard_amount(),
                ),
                version: AtomicVersion::new(),
            },
            public_ipv6_service: std::sync::Mutex::new(Weak::new()),
            self_public_ipv6_addr_lease: std::sync::Mutex::new(None),
            unreachable_since: Default::default(),
            last_stale_query: AtomicCell::new(None),
            cached_local_conn_map: std::sync::Mutex::new(RouteConnBitmap::default()),
            cached_local_conn_map_version: AtomicVersion::new(),
            cached_interface_peer_snapshot: std::sync::Mutex::new(Arc::new(
                InterfacePeerSnapshot::default(),
            )),
            interface_peers_generation: AtomicU64::new(1),
            applied_interface_peers_generation: AtomicU64::new(0),
            applied_interface_peers: std::sync::Mutex::new(BTreeSet::new()),
            self_conn_info_withdrawn: AtomicBool::new(false),

            last_update_my_foreign_network: AtomicCell::new(None),

            peer_info_last_update: AtomicCell::new(Instant::now()),
            my_lsa_refresh_at: AtomicCell::new(
                Instant::now()
                    + LS_REFRESH_INTERVAL
                    + Duration::from_secs(rand::random::<u64>() % 60),
            ),
        }
    }

    fn is_credential_node(&self) -> bool {
        self.context.network_identity().network_secret.is_none()
            && self
                .context
                .secure_mode()
                .map(|c| c.enabled)
                .unwrap_or(false)
    }

    fn peer_relay_projection_enabled(&self) -> bool {
        self.context.flags().prefer_peer_relay && !self.is_credential_node()
    }

    fn set_public_ipv6_service(&self, service: Weak<PublicIpv6Service>) {
        *self.public_ipv6_service.lock().unwrap() = service;
    }

    fn public_ipv6_service(&self) -> Option<Arc<PublicIpv6Service>> {
        self.public_ipv6_service.lock().unwrap().upgrade()
    }

    fn notify_public_ipv6_route_change(&self) -> bool {
        self.public_ipv6_service()
            .map(|service| service.handle_route_change())
            .unwrap_or(false)
    }

    fn get_or_create_session(&self, dst_peer_id: PeerId) -> Arc<SyncRouteSession> {
        self.sessions
            .entry(dst_peer_id)
            .or_insert_with(|| Arc::new(SyncRouteSession::new(self.my_peer_id, dst_peer_id)))
            .value()
            .clone()
    }

    fn get_session(&self, dst_peer_id: PeerId) -> Option<Arc<SyncRouteSession>> {
        self.sessions.get(&dst_peer_id).map(|x| x.value().clone())
    }

    fn is_current_session(&self, dst_peer_id: PeerId, expected: &Arc<SyncRouteSession>) -> bool {
        self.sessions
            .get(&dst_peer_id)
            .is_some_and(|current| Arc::ptr_eq(current.value(), expected))
    }

    // Must be called with the expected session lock held. remove_session
    // takes the same lock before changing the map, so this check remains
    // valid until the caller finishes committing the RPC result.
    fn sync_request_is_current_locked(
        &self,
        dst_peer_id: PeerId,
        expected: &Arc<SyncRouteSession>,
        snapshot: SyncRequestSnapshot,
    ) -> bool {
        self.is_current_session(dst_peer_id, expected)
            && expected.request_is_current_locked(snapshot)
    }

    fn remove_session(&self, dst_peer_id: PeerId) {
        let Some(session) = self.get_session(dst_peer_id) else {
            return;
        };
        let _session_lock = session.lock.lock();
        self.sessions
            .remove_if(&dst_peer_id, |_, current| Arc::ptr_eq(current, &session));
        shrink_dashmap(&self.sessions, None);
    }

    fn list_session_peers(&self) -> Vec<PeerId> {
        self.sessions.iter().map(|x| *x.key()).collect()
    }

    pub fn mark_interface_peers_dirty(&self) {
        self.interface_peers_generation
            .fetch_add(1, Ordering::Relaxed);
    }

    async fn interface_peer_snapshot_uncached(&self) -> InterfacePeerSnapshot {
        let interface = self.interface.lock().await;
        let interface = interface.as_ref().unwrap();

        let peers: BTreeSet<_> = interface.list_peers().await.into_iter().collect();
        let mut identity_types = BTreeMap::new();
        let mut public_keys = BTreeMap::new();
        for peer_id in peers.iter().copied() {
            identity_types.insert(peer_id, interface.get_peer_identity_type(peer_id).await);
            if self.peer_relay_projection_enabled() {
                public_keys.insert(peer_id, interface.get_peer_public_key(peer_id).await);
            }
        }

        InterfacePeerSnapshot {
            generation: 0,
            peers,
            identity_types,
            public_keys,
        }
    }

    async fn interface_peer_snapshot(&self) -> Arc<InterfacePeerSnapshot> {
        loop {
            let start_generation = self.interface_peers_generation.load(Ordering::Acquire);
            {
                let cached = self.cached_interface_peer_snapshot.lock().unwrap();
                if cached.generation == start_generation {
                    return cached.clone();
                }
            }

            let mut snapshot = self.interface_peer_snapshot_uncached().await;
            let end_generation = self.interface_peers_generation.load(Ordering::Acquire);
            if start_generation == end_generation {
                snapshot.generation = end_generation;
                let snapshot = Arc::new(snapshot);
                *self.cached_interface_peer_snapshot.lock().unwrap() = snapshot.clone();
                return snapshot;
            }
        }
    }

    async fn get_peer_identity_type_from_interface(
        &self,
        peer_id: PeerId,
    ) -> Option<PeerIdentityType> {
        let snapshot = self.interface_peer_snapshot().await;
        if let Some(identity_type) = snapshot.identity_types.get(&peer_id) {
            return *identity_type;
        }

        self.interface
            .lock()
            .await
            .as_ref()
            .unwrap()
            .get_peer_identity_type(peer_id)
            .await
    }

    async fn get_peer_public_key_from_interface(&self, peer_id: PeerId) -> Option<Vec<u8>> {
        let snapshot = self.interface_peer_snapshot().await;
        if let Some(public_key) = snapshot.public_keys.get(&peer_id) {
            return public_key.clone();
        }

        self.interface
            .lock()
            .await
            .as_ref()
            .unwrap()
            .get_peer_public_key(peer_id)
            .await
    }

    fn derive_advertised_connected_peers(
        &self,
        snapshot: &InterfacePeerSnapshot,
    ) -> BTreeSet<PeerId> {
        if self.self_conn_info_withdrawn.load(Ordering::Acquire) {
            return BTreeSet::new();
        }

        if !self.peer_relay_projection_enabled() {
            return snapshot.peers.clone();
        }

        let is_credential_peer = |peer_id: PeerId| {
            matches!(
                snapshot.identity_types.get(&peer_id),
                Some(Some(PeerIdentityType::Credential))
            )
        };

        let eligible_relays: BTreeSet<_> = {
            let peer_infos = self.synced_route_info.peer_infos.read();
            snapshot
                .peers
                .iter()
                .copied()
                .filter(|peer_id| is_credential_peer(*peer_id))
                .filter(|peer_id| {
                    !self
                        .synced_route_info
                        .suppressed_non_reusable_credential_peers
                        .contains_key(peer_id)
                })
                .filter(|peer_id| {
                    let Some(Some(public_key)) = snapshot.public_keys.get(peer_id) else {
                        return false;
                    };
                    if peer_infos
                        .get(peer_id)
                        .and_then(|info| info.feature_flag)
                        .is_some_and(|flags| flags.avoid_relay_data)
                    {
                        return false;
                    }

                    self.synced_route_info
                        .get_credential_info_by_pubkey(public_key)
                        .is_some_and(|credential| credential.allow_relay)
                })
                .collect()
        };

        if eligible_relays.is_empty() {
            return snapshot.peers.clone();
        }

        let conn_map = self.synced_route_info.conn_map.read();
        let mut covered_targets = BTreeSet::new();
        for relay_peer_id in &eligible_relays {
            let Some(relay_conn_info) = conn_map.get(relay_peer_id) else {
                continue;
            };
            for target_peer_id in &relay_conn_info.connected_peers {
                if snapshot.peers.contains(target_peer_id)
                    && is_credential_peer(*target_peer_id)
                    && !eligible_relays.contains(target_peer_id)
                    && !self
                        .synced_route_info
                        .suppressed_non_reusable_credential_peers
                        .contains_key(target_peer_id)
                {
                    covered_targets.insert(*target_peer_id);
                }
            }
        }

        snapshot
            .peers
            .difference(&covered_targets)
            .copied()
            .collect()
    }

    fn reconcile_my_conn_info(
        &self,
        snapshot: &InterfacePeerSnapshot,
        interface_snapshot_changed: bool,
    ) -> bool {
        let advertised_peers = self.derive_advertised_connected_peers(snapshot);
        if self
            .synced_route_info
            .update_my_conn_info(self.my_peer_id, advertised_peers)
        {
            return true;
        }

        if interface_snapshot_changed && self.peer_relay_projection_enabled() {
            self.synced_route_info.version.inc();
            return true;
        }

        false
    }

    fn update_my_peer_info(&self) -> bool {
        self.synced_route_info.update_my_peer_info(
            self.my_peer_id,
            self.my_peer_route_id,
            self.context.as_ref(),
            *self.self_public_ipv6_addr_lease.lock().unwrap(),
        )
    }

    async fn update_my_conn_info(&self) -> bool {
        let current_generation = self.interface_peers_generation.load(Ordering::Acquire);
        let generation_applied = self
            .applied_interface_peers_generation
            .load(Ordering::Acquire)
            == current_generation;
        if generation_applied {
            let need_periodic_requery = self
                .interface
                .lock()
                .await
                .as_ref()
                .map(|x| x.need_periodic_requery_peers())
                .unwrap_or(false);
            let snapshot = self.cached_interface_peer_snapshot.lock().unwrap().clone();
            let need_peer_relay_metadata = self.peer_relay_projection_enabled()
                && snapshot.public_keys.len() != snapshot.peers.len();
            if !need_periodic_requery && !need_peer_relay_metadata {
                return self.reconcile_my_conn_info(&snapshot, false);
            }

            self.mark_interface_peers_dirty();
        }

        let snapshot = self.interface_peer_snapshot().await;
        let generation = snapshot.generation;
        let interface_snapshot_changed = {
            let mut applied_peers = self.applied_interface_peers.lock().unwrap();
            if *applied_peers == snapshot.peers {
                false
            } else {
                *applied_peers = snapshot.peers.clone();
                true
            }
        };
        let updated = self.reconcile_my_conn_info(&snapshot, interface_snapshot_changed);
        self.applied_interface_peers_generation
            .store(generation, Ordering::Release);
        updated
    }

    async fn update_my_foreign_network(&self) -> bool {
        let last_time = self.last_update_my_foreign_network.load();
        if last_time.is_some()
            && last_time.unwrap().elapsed().as_secs()
                < self.context.ospf_update_my_foreign_network_interval_sec()
        {
            return false;
        }

        self.last_update_my_foreign_network
            .store(Some(Instant::now()));

        let foreign_networks = self
            .interface
            .lock()
            .await
            .as_ref()
            .unwrap()
            .list_foreign_networks()
            .await;

        // do not need update owner map because we always filter out my peer id.

        self.synced_route_info
            .update_my_foreign_network(self.my_peer_id, foreign_networks)
    }

    fn local_route_snapshot(&self) -> OspfRouteSnapshot {
        let mut snapshot = self.synced_route_info.route_snapshot();
        if !self.peer_relay_projection_enabled()
            && !self.self_conn_info_withdrawn.load(Ordering::Acquire)
        {
            return snapshot;
        }

        let local_connected_peers = self
            .cached_interface_peer_snapshot
            .lock()
            .unwrap()
            .peers
            .clone();
        if let Some(self_row) = snapshot
            .conn_map
            .iter_mut()
            .find(|row| row.peer_id == self.my_peer_id)
        {
            self_row.connected_peers = local_connected_peers;
        }
        snapshot
    }

    fn update_route_table(&self) {
        let _exclusive = self.build_lock.lock();
        self.calculate_routes();
    }

    fn calculate_routes(&self) -> Version {
        self.cost_calculator
            .write()
            .unwrap()
            .as_mut()
            .unwrap()
            .begin_update();

        let calc_locked = self.cost_calculator.read().unwrap();
        let route_snapshot = self.local_route_snapshot();
        let mode = if self.context.packet_policy().latency_first {
            RouteCostMode::MinLatency
        } else {
            crate::peers::link_policy::routing_weights().cost_mode
        };
        let graph = forwarding::GraphInputs::new(&route_snapshot, mode);
        let reuse = !self.force_spf.swap(false, Ordering::AcqRel)
            && self.last_graph.lock().as_ref() == Some(&graph);
        if !reuse {
            self.health.builds.fetch_add(1, Ordering::Relaxed);
        }
        self.route_table.rebuild(
            self.my_peer_id,
            &route_snapshot,
            None,
            calc_locked.as_ref().unwrap(),
            reuse,
        );
        self.route_table_with_cost.rebuild(
            self.my_peer_id,
            &route_snapshot,
            Some(mode),
            calc_locked.as_ref().unwrap(),
            reuse,
        );
        self.publish(&route_snapshot, mode, calc_locked.as_ref().unwrap(), reuse);
        // An old LSA is normal on a stable network. Start the grace period
        // on actual path loss and cancel it on every recovery, even between GC scans.
        let now = Instant::now();
        let mut lost = self.unreachable_since.lock();
        let mut previous = std::mem::take(&mut *lost);
        for row in &route_snapshot.peer_infos {
            if row.peer_id != self.my_peer_id
                && !self.route_table.topology_peer_reachable(row.peer_id)
            {
                let epoch = row.info.boot_epoch;
                let since = previous
                    .remove(&row.peer_id)
                    .filter(|(old, _)| *old == epoch)
                    .unwrap_or((epoch, now));
                lost.insert(row.peer_id, since);
            }
        }
        drop(lost);
        *self.last_graph.lock() = Some(graph);
        drop(calc_locked);

        self.cost_calculator
            .write()
            .unwrap()
            .as_mut()
            .unwrap()
            .end_update();
        route_snapshot.version
    }

    fn update_foreign_network_owner_map(&self) {
        self.foreign_network_my_peer_id_map.clear();
        self.foreign_network_owner_map.clear();
        for item in self.synced_route_info.foreign_network.iter() {
            let key = item.key();
            let entry = item.value();
            if key.peer_id == self.my_peer_id
                || !self.route_table.peer_reachable(key.peer_id)
                || entry.foreign_peer_ids.is_empty()
            {
                continue;
            }
            let network_identity = CoreNetworkIdentity {
                p2p_group: None,
                network_name: key.network_name.clone(),
                network_secret: None,
                network_secret_digest: Some(
                    entry
                        .network_secret_digest
                        .clone()
                        .try_into()
                        .unwrap_or_default(),
                ),
            };
            self.foreign_network_owner_map
                .entry(network_identity)
                .or_default()
                .push(entry.my_peer_id_for_this_network);

            self.foreign_network_my_peer_id_map.insert(
                (key.network_name.clone(), entry.my_peer_id_for_this_network),
                key.peer_id,
            );
        }
    }

    fn cost_calculator_need_update(&self) -> bool {
        self.cost_calculator
            .read()
            .unwrap()
            .as_ref()
            .map(|x| x.need_update())
            .unwrap_or(false)
    }

    fn handle_peer_context_event(&self, event: &PeerContextEvent) {
        match event {
            PeerContextEvent::PeerRemoved(id) => {
                self.failed.rcu(|old| {
                    let mut ids = (**old).clone();
                    ids.insert(*id);
                    Arc::new(ids)
                });
                let view = self.published.load();
                if view
                    .hops
                    .iter()
                    .any(|(dst, hop)| hop == id && view.spare.contains_key(dst))
                    || view
                        .cost
                        .iter()
                        .any(|(dst, hop)| hop == id && view.spare_cost.contains_key(dst))
                {
                    self.health.failovers.fetch_add(1, Ordering::Relaxed);
                }
                self.urgent.store(true, Ordering::Release);
            }
            PeerContextEvent::PeerAdded(id) => {
                if self.failed.load().contains(id) {
                    self.route_table_with_cost
                        .recovering
                        .insert(*id, Instant::now());
                }
                self.failed.rcu(|old| {
                    let mut ids = (**old).clone();
                    ids.remove(id);
                    Arc::new(ids)
                });
            }
            _ => {}
        }
        self.mark_interface_peers_dirty();
    }

    fn update_route_table_and_cached_local_conn_bitmap(&self) {
        self.update_peer_info_last_update();
        if self.worker_active.load(Ordering::Acquire)
            && !self.self_conn_info_withdrawn.load(Ordering::Acquire)
        {
            let _ = self
                .dirty_since
                .compare_exchange(None, Some(Instant::now()));
            self.spf_notify.notify_one();
            if self.urgent.load(Ordering::Acquire) {
                self.expedite.notify_one();
            }
        } else {
            self.rebuild_and_cache();
        }
    }

    fn rebuild_and_cache(&self) {
        let _exclusive = self.build_lock.lock();
        let synced_version = self.calculate_routes();
        // the conn_bitmap should contain complete list of directly connected peers.
        // use union of dst peers can preserve this property.
        let mut all_peer_ids: BTreeMap<PeerId, Version> = BTreeMap::new();
        let mut add_to_all_peer_ids = |peer_id: PeerId, version: Version| {
            all_peer_ids
                .entry(peer_id)
                .and_modify(|x| {
                    if *x < version {
                        *x = version;
                    }
                })
                .or_insert(version);
        };
        let locked_conn_map = self.synced_route_info.conn_map.read();
        for item in locked_conn_map.iter() {
            let src_peer_id = *item.0;
            if !self.route_table.topology_peer_reachable(src_peer_id) {
                continue;
            }
            add_to_all_peer_ids(src_peer_id, item.1.version.get());
            for dst_peer_id in item.1.connected_peers.iter() {
                add_to_all_peer_ids(*dst_peer_id, 0);
            }
        }

        let mut conn_bitmap = RouteConnBitmap {
            bitmap: vec![0; (all_peer_ids.len() * all_peer_ids.len()).div_ceil(8)],
            peer_ids: all_peer_ids
                .iter()
                .map(|x| PeerIdVersion {
                    boot_epoch: locked_conn_map.get(x.0).map_or(0, |row| row.boot_epoch),
                    peer_id: *x.0,
                    version: *x.1,
                })
                .collect(),
        };

        let all_peer_ids = &conn_bitmap.peer_ids;
        let indices: HashMap<_, _> = all_peer_ids
            .iter()
            .enumerate()
            .map(|(i, p)| (p.peer_id, i))
            .collect();
        for (i, src) in all_peer_ids.iter().enumerate() {
            let Some(row) = locked_conn_map.get(&src.peer_id) else {
                continue;
            };
            for dst in &row.connected_peers {
                if let Some(&j) = indices.get(dst) {
                    let bit = i * all_peer_ids.len() + j;
                    conn_bitmap.bitmap[bit / 8] |= 1 << (bit % 8);
                }
            }
        }
        drop(locked_conn_map);

        let mut locked = self.cached_local_conn_map.lock().unwrap();
        if self
            .cached_local_conn_map_version
            .set_if_larger(synced_version)
        {
            *locked = conn_bitmap;
        }
    }

    fn collect_missing_peer_ids(
        &self,
        session: &SyncRouteSession,
        conn_info: Option<&ConnInfo>,
        from_is_credential: bool,
        untrusted_peers: &[PeerId],
    ) -> (Vec<PeerId>, Vec<PeerId>) {
        let mut missing = session.missing_peer_ids.lock();
        match conn_info {
            Some(ConnInfo::ConnBitmap(bitmap)) => {
                missing.extend(bitmap.peer_ids.iter().map(|p| p.peer_id));
            }
            Some(ConnInfo::ConnPeerList(list)) => {
                for row in &list.peer_conn_infos {
                    if let Some(peer) = row.peer_id {
                        missing.insert(peer.peer_id);
                        missing.extend(row.connected_peer_ids.iter().copied());
                    }
                }
            }
            None => {}
        }
        if missing.is_empty() {
            return (Vec::new(), Vec::new());
        }

        let mut missing_peer_ids = Vec::new();
        let mut missing_conn_peer_ids = Vec::new();
        let peer_infos = self.synced_route_info.peer_infos.read();
        let conn_map = self.synced_route_info.conn_map.read();
        missing.retain(|peer_id| {
            if *peer_id == self.my_peer_id
                || (from_is_credential && *peer_id != session.dst_peer_id)
                || untrusted_peers.contains(peer_id)
            {
                return false;
            }
            let info = peer_infos.get(peer_id);
            // An older withdrawal may still guard stale copies after the
            // current announcement arrived. Its missing links still need repair.
            if self
                .synced_route_info
                .withdrawn_peer_infos
                .read()
                .get(peer_id)
                .is_some_and(|w| {
                    w.by_origin
                        && w.expires_at > SystemTime::now()
                        && info.is_none_or(|p| {
                            !epoch_cmp(p.boot_epoch, w.boot_epoch)
                                .then(p.version.cmp(&w.peer_info_version))
                                .is_gt()
                        })
                })
            {
                return false;
            }
            let conn = conn_map.get(peer_id);
            if info.is_none() && conn.is_none() {
                // Both rows are gone locally. Two very different cases:
                //  * GC after transient unreachability leaves a tombstone; the
                //    live neighbour still advertises the peer, so it is exactly
                //    the row we must request (LSR semantics, the response is
                //    allowed to clear the local tombstone);
                //  * an explicit local removal / trust rejection leaves no
                //    tombstone and must never be resurrected.
                if self
                    .synced_route_info
                    .blocked_peer_info_floor(*peer_id, 0)
                    .is_none()
                {
                    return false;
                }
                missing_peer_ids.push(*peer_id);
                missing_conn_peer_ids.push(*peer_id);
                return true;
            }
            let missing_info = info.is_none_or(|p| p.version == 0);
            // Non-relaying credential nodes do not advertise connection rows.
            let needs_conn = info.is_none_or(|p| {
                !SyncedRouteInfo::is_credential_peer_info(p)
                    || self
                        .synced_route_info
                        .get_credential_info_by_pubkey(&p.noise_static_pubkey)
                        .is_some_and(|credential| credential.allow_relay)
            });
            let missing_conn = needs_conn
                && conn.is_none_or(|c| {
                    c.version.get() == 0
                        || info.is_some_and(|p| !epoch_cmp(c.boot_epoch, p.boot_epoch).is_eq())
                });
            if missing_info {
                missing_peer_ids.push(*peer_id);
            }
            if missing_conn {
                missing_conn_peer_ids.push(*peer_id);
            }
            missing_info || missing_conn
        });
        (missing_peer_ids, missing_conn_peer_ids)
    }

    // Called with the session lock held, after acknowledging the outgoing data.
    fn request_missing_peer_infos(
        &self,
        session: &SyncRouteSession,
        response: &SyncRouteInfoResponse,
    ) {
        #[cfg(test)]
        let _ = (
            response.missing_peer_ids.len(),
            response.missing_conn_peer_ids.len(),
        );
        if response.missing_peer_ids.is_empty() && response.missing_conn_peer_ids.is_empty() {
            return;
        }
        let peer_infos = self.synced_route_info.peer_infos.read();
        let mut pending = session.unreachable_peers_for_peer_info.lock();
        let conn_map = self.synced_route_info.conn_map.read();
        let mut pending_conn = session.unreachable_peers_for_conn_info.lock();
        for peer_id in &response.missing_peer_ids {
            if *peer_id == session.dst_peer_id {
                continue;
            }
            let Some(info) = peer_infos.get(peer_id).filter(|p| p.version != 0) else {
                continue;
            };
            // Invalidate only this peer's acknowledgement. The existing pending
            // paths bypass the time cursor and retry until a sync succeeds.
            session.dst_saved_peer_info_versions.remove(peer_id);
            pending.insert(*peer_id, info.version);
        }
        for peer_id in &response.missing_conn_peer_ids {
            if *peer_id == session.dst_peer_id {
                continue;
            }
            if let Some(conn) = conn_map.get(peer_id).filter(|c| c.version.get() != 0) {
                session.dst_saved_conn_info_version.remove(peer_id);
                pending_conn.insert(*peer_id, conn.version.get());
            }
        }
    }

    fn build_route_info(&self, session: &SyncRouteSession) -> Option<Vec<RoutePeerInfo>> {
        let mut route_infos = Vec::new();
        let mut included_peer_ids = HashSet::new();
        let peer_infos = self.synced_route_info.peer_infos.read();
        let mut unreachable_peers_for_peer_info = session.unreachable_peers_for_peer_info.lock();
        // NOTE: `peer_infos` is a DashMap: its iteration order is arbitrary and
        // stable only within one pass. The old code stopped the scan at the
        // first entry whose `last_update` predated the last successful sync
        // (`break`), which skipped every remaining entry in that shard order —
        // including rows this session had never sent. That is exactly the
        // "some peers are missing from the route table after a restart, and
        // only a fleet-wide restart fixes it" symptom. Per-entry dedup already
        // exists in `check_saved_peer_info_update_to_date`, so scan everything.
        for (peer_id, peer_info) in peer_infos.iter() {
            if peer_info.version == 0
                || *peer_id == session.dst_peer_id
                || session
                    .dst_saved_peer_info_versions
                    .get(peer_id)
                    .is_some_and(|ack| ack.covers(peer_info.boot_epoch, peer_info.version))
            {
                continue;
            }

            // do not send unreachable peer info to dst peer.
            if !self.route_table.topology_peer_reachable(*peer_id) {
                unreachable_peers_for_peer_info.insert(*peer_id, peer_info.version);
                continue;
            }

            included_peer_ids.insert(*peer_id);
            route_infos.push(peer_info.clone());
        }

        unreachable_peers_for_peer_info.retain(|peer_id, version| {
            if session.check_saved_peer_info_update_to_date(*peer_id, *version) {
                // if saved peer info is up-to-date, forget this peer id.
                return false;
            }
            let Some(peer_info) = peer_infos.get(peer_id) else {
                // if not found in peer info map, forget this peer id.
                return false;
            };

            if self.route_table.topology_peer_reachable(*peer_id)
                && included_peer_ids.insert(*peer_id)
            {
                route_infos.push(peer_info.clone());
            }

            // this round rpc may fail, so keep it and remove the id only when it's in dst_saved_map
            true
        });

        if route_infos.is_empty() {
            None
        } else {
            Some(route_infos)
        }
    }

    fn build_conn_peer_list(
        &self,
        session: &SyncRouteSession,
        estimated_size: &mut usize,
    ) -> Option<RouteConnPeerList> {
        let mut peer_conn_infos = Vec::new();
        let mut included_peer_ids = HashSet::new();
        *estimated_size = 0;

        let conn_map = self.synced_route_info.conn_map.read();
        let mut unreachable_peers_for_conn_info = session.unreachable_peers_for_conn_info.lock();

        let mut add_to_conn_peer_list = |peer_id: PeerId, conn_info: &RouteConnInfo| {
            if !included_peer_ids.insert(peer_id) {
                return;
            }
            peer_conn_infos.push(PeerConnInfo {
                peer_id: Some(PeerIdVersion {
                    boot_epoch: conn_info.boot_epoch,
                    peer_id,
                    version: conn_info.version.get(),
                }),
                connected_peer_ids: conn_info.connected_peers.iter().copied().collect(),
            });
            *estimated_size += std::mem::size_of::<PeerIdVersion>()
                + conn_info.connected_peers.len() * std::mem::size_of::<PeerId>();
        };

        for (peer_id, conn_info) in conn_map.iter() {
            if conn_info.version.get() == 0
                || *peer_id == session.dst_peer_id
                || session
                    .dst_saved_conn_info_version
                    .get(peer_id)
                    .is_some_and(|ack| ack.covers(conn_info.boot_epoch, conn_info.version.get()))
            {
                continue;
            }
            if !self.route_table.topology_peer_reachable(*peer_id) {
                unreachable_peers_for_conn_info.insert(*peer_id, conn_info.version.get());
                continue;
            }

            add_to_conn_peer_list(*peer_id, conn_info);
        }

        unreachable_peers_for_conn_info.retain(|peer_id, version| {
            if session.check_saved_conn_version_update_to_date(*peer_id, *version) {
                // if saved conn info is up-to-date, forget this peer id.
                return false;
            }
            let Some(conn_info) = conn_map.get(peer_id) else {
                // if not found in peer info map, forget this peer id.
                return false;
            };

            if self.route_table.topology_peer_reachable(*peer_id) {
                add_to_conn_peer_list(*peer_id, conn_info);
            }

            // this round rpc may fail, so keep it and remove the id only when it's in dst_saved_map
            true
        });

        if peer_conn_infos.is_empty() {
            return None;
        }

        Some(RouteConnPeerList { peer_conn_infos })
    }

    fn build_conn_bitmap(&self) -> RouteConnBitmap {
        self.cached_local_conn_map.lock().unwrap().clone()
    }

    fn estimate_conn_bitmap_size(&self) -> usize {
        let cached_conn_map = self.cached_local_conn_map.lock().unwrap();
        cached_conn_map.bitmap.len()
            + (cached_conn_map.peer_ids.len() * std::mem::size_of::<PeerIdVersion>())
    }

    fn build_foreign_network_info(
        &self,
        session: &SyncRouteSession,
    ) -> Option<RouteForeignNetworkInfos> {
        let mut foreign_networks = RouteForeignNetworkInfos::default();
        for item in self.synced_route_info.foreign_network.iter() {
            if session.check_saved_foreign_network_version_update_to_date(
                item.key(),
                item.value().version,
            ) {
                continue;
            }

            foreign_networks
                .infos
                .push(route_foreign_network_infos::Info {
                    key: Some(item.key().clone()),
                    value: Some(item.value().clone()),
                });
        }

        if foreign_networks.infos.is_empty() {
            None
        } else {
            Some(foreign_networks)
        }
    }

    async fn update_my_infos(&self) -> bool {
        let my_lsa_refreshed = self.refresh_my_lsa_if_due();
        let my_peer_info_updated = self.update_my_peer_info();
        let my_conn_info_updated = self.update_my_conn_info().await;
        let my_foreign_network_updated = self.update_my_foreign_network().await;
        if my_conn_info_updated || !self.failed.load().is_empty() {
            let now_up = self
                .cached_interface_peer_snapshot
                .lock()
                .unwrap()
                .peers
                .clone();
            self.failed.rcu(|old| {
                let mut down = (**old).clone();
                down.retain(|id| !now_up.contains(id));
                Arc::new(down)
            });
        }
        let mut untrusted_changed = false;
        if my_peer_info_updated || my_conn_info_updated || my_lsa_refreshed {
            untrusted_changed = self.refresh_credential_trusts_and_disconnect().await;
        }

        let mut public_ipv6_state_updated = false;
        if my_peer_info_updated || my_conn_info_updated || my_lsa_refreshed || untrusted_changed {
            self.update_route_table_and_cached_local_conn_bitmap();
            self.update_foreign_network_owner_map();
            public_ipv6_state_updated = self.notify_public_ipv6_route_change();
        }
        if my_peer_info_updated || my_lsa_refreshed {
            self.update_peer_info_last_update();
        }
        my_peer_info_updated
            || my_conn_info_updated
            || my_lsa_refreshed
            || my_foreign_network_updated
            || untrusted_changed
            || public_ipv6_state_updated
    }

    /// Re-origin our own LSA when the refresh interval elapsed.
    ///
    /// Deliberately independent of session state: even if every per-session
    /// acknowledgement map is wrong (the failure mode that previously required
    /// restarting the whole fleet), a version bump floods the row again and the
    /// periodic DD exchange picks up whatever is still missing.
    fn refresh_my_lsa_if_due(&self) -> bool {
        let now = Instant::now();
        if now < self.my_lsa_refresh_at.load() {
            return false;
        }
        self.my_lsa_refresh_at
            .store(now + LS_REFRESH_INTERVAL + Duration::from_secs(rand::random::<u64>() % 60));
        let peer_refreshed = self.synced_route_info.refresh_my_peer_info(None);
        let conn_refreshed = self.synced_route_info.refresh_my_conn_info(None);
        if peer_refreshed || conn_refreshed {
            tracing::debug!(
                my_peer_id = ?self.my_peer_id,
                peer_refreshed,
                conn_refreshed,
                "self LSA refresh (LSRefreshTime)"
            );
        }
        peer_refreshed || conn_refreshed
    }

    async fn refresh_acl_groups(&self) -> bool {
        let my_peer_info_updated = self.update_my_peer_info();
        let trust_admin_groups_without_proof =
            self.context.network_identity().network_secret.is_none();

        self.synced_route_info
            .verify_and_update_all_current_group_trusts(
                &self.context.acl_group_declarations(),
                trust_admin_groups_without_proof,
            );

        let untrusted = self.refresh_credential_trusts_with_current_topology();
        self.disconnect_untrusted_peers(&untrusted).await;

        let mut public_ipv6_state_updated = false;
        if my_peer_info_updated || !untrusted.is_empty() {
            self.update_route_table_and_cached_local_conn_bitmap();
            self.update_foreign_network_owner_map();
            public_ipv6_state_updated = self.notify_public_ipv6_route_change();
        }
        if my_peer_info_updated {
            self.update_peer_info_last_update();
        }

        my_peer_info_updated || !untrusted.is_empty() || public_ipv6_state_updated
    }

    fn refresh_credential_trusts(&self) -> Vec<PeerId> {
        let network_identity = self.context.network_identity();
        let (untrusted, global_trusted_keys, _) = self
            .synced_route_info
            .verify_and_update_credential_trusts_with_active_peers_protecting(
                network_identity.network_secret.as_deref(),
                |_| true,
                Some(self.my_peer_id),
            );
        PeerContext::update_trusted_keys(
            self.context.as_ref(),
            global_trusted_keys,
            &network_identity.network_name,
        );

        untrusted
    }

    // Independent of the SPF cache and the current forwarding table.
    fn reachable_in_snapshot(&self, snapshot: &OspfRouteSnapshot) -> HashSet<PeerId> {
        let mut active = HashSet::from([self.my_peer_id]);
        let lookup = snapshot.lookup();
        let mut todo = vec![self.my_peer_id];
        while let Some(id) = todo.pop() {
            if id != self.my_peer_id && snapshot.suppressed_peer_ids.contains(&id) {
                continue;
            }
            let Some(row) = lookup.conn_map.get(&id) else {
                continue;
            };
            for &next in &row.connected_peers {
                if !active.contains(&next)
                    && lookup.peer_info(next).is_some_and(|p| p.version != 0)
                    && lookup
                        .conn_map
                        .get(&next)
                        .is_some_and(|r| r.connected_peers.contains(&id))
                {
                    active.insert(next);
                    todo.push(next);
                }
            }
        }
        active
    }

    fn refresh_credential_trusts_with_current_topology(&self) -> Vec<PeerId> {
        let network_identity = self.context.network_identity();
        // Election must see this batch, even before asynchronous publication.
        let has_credentials = self.synced_route_info.peer_infos.read().values().any(|p| {
            !p.trusted_credential_pubkeys.is_empty() || SyncedRouteInfo::is_credential_peer_info(p)
        });
        let active =
            has_credentials.then(|| self.reachable_in_snapshot(&self.local_route_snapshot()));

        let (untrusted, global_trusted_keys, suppressed_changed) = self
            .synced_route_info
            .verify_and_update_credential_trusts_with_active_peers_protecting(
                network_identity.network_secret.as_deref(),
                |peer_id| active.as_ref().is_some_and(|ids| ids.contains(&peer_id)),
                Some(self.my_peer_id),
            );
        PeerContext::update_trusted_keys(
            self.context.as_ref(),
            global_trusted_keys,
            &network_identity.network_name,
        );

        if !untrusted.is_empty() || suppressed_changed {
            self.rebuild_and_cache();
        }
        untrusted
    }

    async fn refresh_credential_trusts_and_disconnect(&self) -> bool {
        let untrusted = self.refresh_credential_trusts_with_current_topology();
        self.disconnect_untrusted_peers(&untrusted).await;
        !untrusted.is_empty()
    }

    async fn disconnect_untrusted_peers(&self, untrusted_peers: &[PeerId]) {
        if untrusted_peers.is_empty() {
            return;
        }

        let interface = self.interface.lock().await;
        let Some(interface) = interface.as_ref() else {
            return;
        };

        for peer_id in untrusted_peers {
            tracing::warn!(?peer_id, "disconnecting untrusted peer");
            interface.close_peer(*peer_id).await;
        }
    }

    fn build_sync_request(
        &self,
        session: &SyncRouteSession,
        dst_peer_id: PeerId,
    ) -> (
        Option<Vec<RoutePeerInfo>>,
        Option<crate::proto::peer_rpc::sync_route_info_request::ConnInfo>,
        Option<RouteForeignNetworkInfos>,
    ) {
        let route_infos = self.build_route_info(session);
        let conn_info = self.build_conn_info(session, dst_peer_id);
        let foreign_network = self.build_foreign_network_info(session);

        (route_infos, conn_info, foreign_network)
    }

    fn build_conn_info(
        &self,
        session: &SyncRouteSession,
        dst_peer_id: PeerId,
    ) -> Option<crate::proto::peer_rpc::sync_route_info_request::ConnInfo> {
        // Check if destination peer supports selective peer list sync
        let dst_supports_peer_list = self
            .synced_route_info
            .peer_infos
            .read()
            .get(&dst_peer_id)
            .and_then(|p| p.feature_flag)
            .map(|x| x.support_conn_list_sync)
            .unwrap_or(false)
            || FORCE_USE_CONN_LIST.load(Ordering::Relaxed);

        // Both formats are supported, choose the more efficient one
        let mut conn_list_estimated_size = 0;
        let peer_list = self.build_conn_peer_list(session, &mut conn_list_estimated_size)?;
        let bitmap_size = self.estimate_conn_bitmap_size();

        // A bitmap may lag behind the LSDB while the worker computes the
        // next generation. Never acknowledge an unsent adjacency.
        if (self.cached_local_conn_map_version.get() < self.synced_route_info.version.get()
            && session.exchange.lock().negotiated)
            || (conn_list_estimated_size < bitmap_size && dst_supports_peer_list)
        {
            Some(peer_list.into())
        } else {
            Some(self.build_conn_bitmap().into())
        }
    }

    fn apply_remote_withdrawals(&self, withdrawn: &[WithdrawnPeerInfo]) -> bool {
        let mut changed = false;
        for item in withdrawn {
            if item.peer_id == self.my_peer_id {
                if !self.self_conn_info_withdrawn.load(Ordering::Acquire)
                    && epoch_cmp(item.boot_epoch, self.synced_route_info.boot_epoch).is_eq()
                {
                    changed |= self
                        .synced_route_info
                        .refresh_my_peer_info(Some(item.peer_info_version));
                    changed |= self
                        .synced_route_info
                        .refresh_my_conn_info(Some(item.conn_info_version));
                }
                continue;
            }
            // A neighbour's GC only reports loss of reachability from its
            // viewpoint. Preserve our reciprocal path so we can supply the
            // missing rows back to that neighbour in the next exchange.
            if !item.by_origin && self.route_table.topology_peer_reachable(item.peer_id) {
                continue;
            }
            changed |= self
                .synced_route_info
                .withdraw_peer_infos(self.my_peer_id, std::slice::from_ref(item));
        }
        changed
    }

    // Header reconciliation cannot detect a lost local publication when both
    // databases agree. Audit both policies even on a completely idle network.
    fn audit_forwarding(&self) {
        let Some(build) = self.build_lock.try_lock() else {
            return;
        };
        if self.dirty_since.load().is_some()
            || self.stopped.load(Ordering::Acquire)
            || self.self_conn_info_withdrawn.load(Ordering::Acquire)
        {
            return;
        }
        let snapshot = self.local_route_snapshot();
        let active = self.reachable_in_snapshot(&snapshot);
        let published = self.published.load();
        // A Smart bandwidth floor may intentionally prune a reachable path.
        let weights = crate::peers::link_policy::routing_weights();
        let may_prune = !self.context.packet_policy().latency_first
            && weights.cost_mode == RouteCostMode::Smart
            && weights.min_bandwidth_mbps > 0.;
        let inconsistent = active.iter().any(|id| {
            *id != self.my_peer_id
                && !snapshot.suppressed_peer_ids.contains(id)
                && (!published.hops.contains_key(id)
                    || (!may_prune && !published.cost.contains_key(id)))
        }) || published
            .hops
            .keys()
            .chain(published.cost.keys())
            .any(|id| !active.contains(id) || snapshot.suppressed_peer_ids.contains(id))
            || !published.matches_snapshot(self.my_peer_id, &snapshot, &active);
        if !inconsistent || snapshot.version != self.synced_route_info.version.get() {
            return;
        }
        tracing::warn!(
            peer_id = self.my_peer_id,
            "route publication disagrees with reciprocal links, rebuilding"
        );
        *self.route_table_with_cost.tree.lock() = Default::default();
        self.force_spf.store(true, Ordering::Release);
        self.synced_route_info.version.inc();
        self.urgent.store(true, Ordering::Release);
        drop(build);
        self.update_route_table_and_cached_local_conn_bitmap();
    }

    async fn clear_expired_peer(&self) {
        self.audit_forwarding();
        let now = SystemTime::now();
        // Capture the versions when deciding expiry. A second lookup by ID
        // could withdraw a new incarnation that arrived during this scan.
        let mut withdrawn = Vec::new();
        let mut stale = BTreeSet::new();
        let query_due = self
            .last_stale_query
            .load()
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(60));
        {
            let Some(_build) = self.build_lock.try_lock() else {
                return;
            };
            if self.dirty_since.load().is_some() {
                return;
            }
            let lost = self.unreachable_since.lock();
            let peer_infos = self.synced_route_info.peer_infos.read();
            let conn_map = self.synced_route_info.conn_map.read();
            for (peer_id, peer_info) in peer_infos.iter() {
                if *peer_id == self.my_peer_id {
                    continue;
                }
                let age = peer_info
                    .last_update
                    .and_then(|t| SystemTime::try_from(t).ok())
                    .and_then(|t| now.duration_since(t).ok());
                if self.route_table.topology_peer_reachable(*peer_id) {
                    // A missing refresh is not a withdrawal. An RPC outage or a
                    // forward wall-clock step must not cut a working subtree.
                    if query_due
                        && (age.is_some_and(|d| d >= STALE_LSA_RECHECK_AFTER)
                            || conn_map.get(peer_id).is_some_and(|row| {
                                now.duration_since(row.last_update)
                                    .is_ok_and(|d| d >= STALE_LSA_RECHECK_AFTER)
                            }))
                    {
                        stale.insert(*peer_id);
                    }
                    continue;
                }
                if age.is_some_and(|d| d >= REMOVE_UNREACHABLE_PEER_INFO_AFTER)
                    && lost.get(peer_id).is_some_and(|(epoch, since)| {
                        *epoch == peer_info.boot_epoch
                            && since.elapsed() >= REMOVE_UNREACHABLE_PEER_INFO_AFTER
                    })
                {
                    withdrawn.push(WithdrawnPeerInfo {
                        remaining_secs: 0,
                        boot_epoch: peer_info.boot_epoch,
                        peer_id: *peer_id,
                        peer_info_version: peer_info.version,
                        conn_info_version: conn_map.get(peer_id).map_or(0, |row| row.version.get()),
                        by_origin: false,
                    });
                }
            }
        }

        if !stale.is_empty() {
            self.last_stale_query.store(Some(Instant::now()));
            self.request_rows(&stale, false);
        }
        // The version-checked withdrawal already removed the rows. Never
        // follow it with an unconditional second deletion by peer ID.
        if self
            .synced_route_info
            .withdraw_peer_infos(self.my_peer_id, &withdrawn)
        {
            self.synced_route_info
                .cleanup_removed_peers(withdrawn.iter().map(|item| item.peer_id).collect());
            self.request_expired_rows(&withdrawn);
            self.update_route_table_and_cached_local_conn_bitmap();
        }
        self.synced_route_info.prune_expired_withdrawn_peer_infos();

        // clear expired foreign network info
        let mut to_remove = Vec::new();
        for item in self.synced_route_info.foreign_network.iter() {
            let Some(since_last_update) = item
                .value()
                .last_update
                .and_then(|x| SystemTime::try_from(x).ok())
                .and_then(|x| now.duration_since(x).ok())
            else {
                to_remove.push(item.key().clone());
                continue;
            };

            if since_last_update > REMOVE_DEAD_PEER_INFO_AFTER {
                to_remove.push(item.key().clone());
            }
        }

        for p in to_remove.iter() {
            self.synced_route_info.foreign_network.remove(p);
        }

        self.refresh_credential_trusts_and_disconnect().await;
    }

    fn build_sync_route_raw_req(
        req: &SyncRouteInfoRequest,
        raw_peer_infos: &DashMap<PeerId, RawRoutePeerInfo>,
    ) -> Result<Vec<u8>, route_peer_wire::WireError> {
        let infos = req
            .peer_infos
            .as_ref()
            .map(|peer_infos| {
                peer_infos
                    .items
                    .iter()
                    .map(|peer_info| {
                        raw_peer_infos
                            .get(&peer_info.peer_id)
                            .map(|raw| raw.clone())
                            .unwrap_or_else(|| raw_route_peer_info(peer_info))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        route_peer_wire::encode_sync_route_request(req, &infos)
    }

    async fn sync_route_with_peer(
        &self,
        dst_peer_id: PeerId,
        peer_rpc: Arc<PeerRpcManager>,
        sync_as_initiator: bool,
    ) -> Outcome {
        let Some(session) = self.get_session(dst_peer_id) else {
            return Outcome::Idle;
        };
        let _session_lock = session.lock.lock();
        let my_peer_id = self.my_peer_id;
        let next_last_sync_succ_timestamp =
            self.synced_route_info.get_next_last_sync_succ_timestamp();
        let request_snapshot = session.request_snapshot_locked();
        let expected_dst_session_id = session.dst_session_id.load(Ordering::Relaxed);
        let full = session.full_sync_due();
        let scan = (
            self.synced_route_info.version.get(),
            self.cached_local_conn_map_version.get(),
        );
        let (exchange, route_info_summary, withdrawn_peer_infos, send_rows) = {
            let state = session.exchange.lock();
            let heartbeat = sync_as_initiator && session.we_are_initiator.load(Ordering::Relaxed);
            let primary = session.primary.load(Ordering::Relaxed);
            let local_dirty = self
                .synced_route_info
                .conn_map
                .read()
                .get(&self.my_peer_id)
                .is_some_and(|row| {
                    !session
                        .check_saved_conn_version_update_to_date(self.my_peer_id, row.version.get())
                });
            let send_rows = ((primary || !state.negotiated) && state.scan != Some(scan))
                || local_dirty
                || full
                || state.failures > 0
                || !session.unreachable_peers_for_peer_info.lock().is_empty()
                || !session.unreachable_peers_for_conn_info.lock().is_empty()
                || self.self_conn_info_withdrawn.load(Ordering::Acquire);
            let mut withdrawn = self.synced_route_info.list_withdrawn_peer_infos();
            withdrawn.retain(|item| item.by_origin || !state.negotiated);
            if state.negotiated && !full {
                withdrawn
                    .retain(|item| state.withdrawals.get(&item.peer_id) != Some(&marker(item)));
            }
            if !send_rows
                && !heartbeat
                && !state.due()
                && state.send_mask == 0
                && state.repair.is_empty()
                && withdrawn.is_empty()
                && !session.need_sync_initiator_info.load(Ordering::Relaxed)
            {
                return Outcome::Idle;
            }
            let (mut msg, rows) = self.synced_route_info.exchange_request(&state, full);
            msg.sender_epoch = self.synced_route_info.boot_epoch;
            msg.session_generation = session.generation;
            (msg, rows, withdrawn, send_rows)
        };
        let (peer_infos, conn_info, foreign_network) = if send_rows {
            self.build_sync_request(&session, dst_peer_id)
        } else {
            (None, None, self.build_foreign_network_info(&session))
        };
        if peer_infos.is_none()
            && conn_info.is_none()
            && foreign_network.is_none()
            && withdrawn_peer_infos.is_empty()
            && !full
            && exchange.digest.is_empty()
            && exchange.repair_ids.is_empty()
            && session.exchange.lock().send_mask == 0
            && !session.need_sync_initiator_info.load(Ordering::Relaxed)
            && !(sync_as_initiator && session.we_are_initiator.load(Ordering::Relaxed))
        {
            if send_rows {
                session.exchange.lock().scan = Some(scan);
            }
            return Outcome::Idle;
        }

        tracing::debug!(
            ?foreign_network,
            "sync_route request need send to peer. my_id {:?}, dst_peer_id: {:?}, peer_infos: {:?}, conn_info: {:?}, synced_route_info: {:?} session: {:?}",
            my_peer_id,
            dst_peer_id,
            peer_infos,
            conn_info,
            self.synced_route_info,
            session
        );

        session
            .need_sync_initiator_info
            .store(false, Ordering::Relaxed);

        let rpc_stub = peer_rpc
            .rpc_client()
            .scoped_client::<OspfRouteRpcClientFactory<BaseController>>(
                self.my_peer_id,
                dst_peer_id,
                self.context.network_name(),
            );

        let sync_route_info_req = SyncRouteInfoRequest {
            exchange: Some(exchange.clone()),
            my_peer_id,
            my_session_id: request_snapshot.my_session_id,
            is_initiator: request_snapshot.is_initiator,
            peer_infos: peer_infos.clone().map(|x| RoutePeerInfos { items: x }),
            conn_info: conn_info.clone(),
            foreign_network_infos: foreign_network.clone(),
            withdrawn_peer_infos,
            route_info_summary,
        };

        let mut ctrl = BaseController::default();
        ctrl.set_timeout_ms(3000);
        let raw_request = match Self::build_sync_route_raw_req(
            &sync_route_info_req,
            &self.synced_route_info.raw_peer_infos,
        ) {
            Ok(raw_request) => raw_request,
            Err(error) => {
                tracing::error!(?error, "failed to encode raw OSPF route request");
                return Outcome::Failed;
            }
        };
        self.health
            .tx_bytes
            .fetch_add(raw_request.len() as u64, Ordering::Relaxed);
        ctrl.set_raw_input(raw_request.into());

        drop(_session_lock);
        let ret = rpc_stub
            .sync_route_info(ctrl, SyncRouteInfoRequest::default())
            .await;
        let _session_lock = session.lock.lock();

        tracing::debug!(
            "sync_route_info resp: {:?}, req: {:?}, session: {:?}, my_info: {:?}, next_last_sync_succ_timestamp: {:?}",
            ret,
            sync_route_info_req,
            session,
            self.context.network_identity(),
            next_last_sync_succ_timestamp
        );

        if !self.sync_request_is_current_locked(dst_peer_id, &session, request_snapshot) {
            tracing::debug!(
                ?my_peer_id,
                ?dst_peer_id,
                ?request_snapshot,
                "discard stale route sync response"
            );
            return Outcome::Failed;
        }

        match ret.as_ref() {
            Err(e) => {
                tracing::error!(
                    ?ret,
                    ?my_peer_id,
                    ?dst_peer_id,
                    ?e,
                    "sync_route_info failed"
                );
                session
                    .need_sync_initiator_info
                    .store(true, Ordering::Relaxed);
            }
            Ok(resp) => {
                if let Some(err) = resp.error {
                    if err == Error::Stopped as i32 && !sync_route_info_req.is_initiator {
                        let cleared = session.clear_dst_initiator_if_session_unchanged_locked(
                            expected_dst_session_id,
                        );
                        tracing::debug!(
                            ?my_peer_id,
                            ?dst_peer_id,
                            ?cleared,
                            "stale non-initiator route sync rejected"
                        );
                    } else if err == Error::DuplicatePeerId as i32 {
                        // Recoverable route-sync conflict (stale vs new
                        // incarnation of a stable peer id). Panicking here made
                        // a restarted peer crash the whole core in a loop;
                        // log it and force a fresh sync session instead.
                        tracing::warn!(
                            ?my_peer_id,
                            ?dst_peer_id,
                            "route sync reports a duplicate peer id; resetting sync session"
                        );
                        session
                            .need_sync_initiator_info
                            .store(true, Ordering::Relaxed);
                    } else {
                        tracing::error!(?ret, ?my_peer_id, ?dst_peer_id, "sync_route_info failed");
                        session
                            .need_sync_initiator_info
                            .store(true, Ordering::Relaxed);
                    }
                } else {
                    session.rpc_tx_count.fetch_add(1, Ordering::Relaxed);
                    session.last_contact_instant.store(Instant::now());

                    session.update_remote_state_locked(resp.session_id, resp.is_initiator);

                    if let Some(peer_infos) = &peer_infos {
                        session.update_dst_saved_peer_info_version(peer_infos, dst_peer_id);
                    }

                    if let Some(conn_info) = &conn_info {
                        session.update_dst_saved_conn_info_version(conn_info, dst_peer_id);
                    }

                    if let Some(foreign_network) = &foreign_network {
                        session
                            .update_dst_saved_foreign_network_version(foreign_network, dst_peer_id);
                    }
                    session.update_last_sync_succ_timestamp(next_last_sync_succ_timestamp);
                    self.request_missing_peer_infos(&session, resp);

                    let mut withdrawals = resp.withdrawn_peer_infos.clone();
                    if self.synced_route_info.is_credential_peer(dst_peer_id) {
                        withdrawals.retain(|w| w.peer_id == dst_peer_id);
                    }
                    if self.apply_remote_withdrawals(&withdrawals) {
                        self.urgent.store(true, Ordering::Release);
                        self.update_route_table_and_cached_local_conn_bitmap();
                    }

                    let mask = resp.exchange.as_ref().map_or(u64::MAX, |m| m.covered);
                    self.process_peer_route_summary(&session, &resp.route_info_summary, mask);
                    let mut state = session.exchange.lock();
                    state.negotiated = resp.exchange.is_some();
                    state.last_sent = Some(Instant::now());
                    if send_rows {
                        state.scan = Some(scan);
                    }
                    state.failures = 0;
                    if full {
                        session.schedule_next_full_sync();
                        state.withdrawals.clear();
                    }
                    if full || !exchange.digest.is_empty() {
                        state.digest_at = Some(
                            Instant::now()
                                + Duration::from_millis(10000 + rand::random::<u64>() % 5000),
                        );
                    }
                    for item in &sync_route_info_req.withdrawn_peer_infos {
                        state.withdrawals.insert(item.peer_id, marker(item));
                    }
                    for id in &exchange.repair_ids {
                        state.repair.remove(id);
                    }
                    state.send_mask &= !exchange.covered;
                    state.send_mask |= resp.exchange.as_ref().map_or(0, |e| e.request);
                    let more = state.send_mask != 0
                        || !state.repair.is_empty()
                        || !resp.missing_peer_ids.is_empty()
                        || !resp.missing_conn_peer_ids.is_empty()
                        || (mask != 0
                            && (!session.unreachable_peers_for_peer_info.lock().is_empty()
                                || !session.unreachable_peers_for_conn_info.lock().is_empty()));
                    return if more { Outcome::More } else { Outcome::Sent };
                }
            }
        }
        self.health.retries.fetch_add(1, Ordering::Relaxed);
        let mut state = session.exchange.lock();
        state.failures = state.failures.saturating_add(1);
        if state.failures == 3 {
            state.reset_ack();
            session.dst_saved_peer_info_versions.clear();
            session.dst_saved_conn_info_version.clear();
            session.last_sync_succ_timestamp.store(None);
        }
        Outcome::Failed
    }

    fn update_peer_info_last_update(&self) {
        tracing::debug!(
            "update_peer_info_last_update, my_peer_id: {:?}, prev: {:?}, new: {:?}",
            self.my_peer_id,
            self.peer_info_last_update.load(),
            Instant::now()
        );
        self.peer_info_last_update.store(Instant::now());
    }

    fn get_peer_info_last_update(&self) -> Instant {
        self.peer_info_last_update.load()
    }

    fn get_peer_groups(&self, peer_id: PeerId) -> Arc<Vec<String>> {
        self.synced_route_info
            .group_trust_map_cache
            .get(&peer_id)
            .map(|groups| groups.value().clone())
            .unwrap_or_default()
    }

    fn clean_dst_saved_map(&self, dst_peer_id: PeerId) {
        let Some(session) = self.get_session(dst_peer_id) else {
            return;
        };

        session.clean_dst_saved_map();
    }

    /// Anti-entropy (OSPF DBD/LSR analog): diff our route database against the
    /// remote summary and force a re-send of every row the remote lacks or
    /// holds at an older version. Re-sends reuse the existing watermark/pending
    /// machinery and stop once the remote acks, so any desync caused by GC,
    /// tombstones, restarts or bugs converges within one or two sync rounds.
    /// Must be called with the session lock held.
    fn process_peer_route_summary(
        &self,
        session: &SyncRouteSession,
        summary: &[RouteInfoSummaryEntry],
        mask: u64,
    ) {
        if mask == 0 {
            return;
        }
        // An empty summary means the remote database is empty (fresh restart):
        // every local row must be pushed, so do not early-return here.
        let remote: std::collections::HashMap<PeerId, (Version, Version, u64)> = summary
            .iter()
            .map(|e| {
                (
                    e.peer_id,
                    (e.peer_info_version, e.conn_info_version, e.boot_epoch),
                )
            })
            .collect();

        let peer_infos = self.synced_route_info.peer_infos.read();
        let conn_map = self.synced_route_info.conn_map.read();
        let mut pending_info = session.unreachable_peers_for_peer_info.lock();
        let mut pending_conn = session.unreachable_peers_for_conn_info.lock();

        for (peer_id, info) in peer_infos.iter() {
            if *peer_id == session.dst_peer_id || info.version == 0 {
                continue;
            }
            let remote_info_v = remote.get(peer_id).map(|x| x.0).unwrap_or(0);
            if mask & bucket(*peer_id) != 0
                && epoch_cmp(info.boot_epoch, remote.get(peer_id).map_or(0, |e| e.2))
                    .then(info.version.cmp(&remote_info_v))
                    .is_gt()
            {
                session.dst_saved_peer_info_versions.remove(peer_id);
                pending_info.insert(*peer_id, info.version);
            }
        }
        for (peer_id, conn) in conn_map.iter() {
            if *peer_id == session.dst_peer_id {
                continue;
            }
            let my_conn_v = conn.version.get();
            let remote_conn_v = remote.get(peer_id).map(|x| x.1).unwrap_or(0);
            if mask & bucket(*peer_id) != 0
                && epoch_cmp(conn.boot_epoch, remote.get(peer_id).map_or(0, |e| e.2))
                    .then(my_conn_v.cmp(&remote_conn_v))
                    .is_gt()
            {
                session.dst_saved_conn_info_version.remove(peer_id);
                pending_conn.insert(*peer_id, my_conn_v);
            }
        }
    }
}

impl Drop for PeerRouteServiceImpl {
    fn drop(&mut self) {
        tracing::debug!(?self, "drop PeerRouteServiceImpl");
    }
}

#[derive(Clone)]
struct RouteSessionManager {
    service_impl: Weak<PeerRouteServiceImpl>,
    peer_rpc: Weak<PeerRpcManager>,

    sync_now_broadcast: tokio::sync::broadcast::Sender<()>,
}

impl Debug for RouteSessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouteSessionManager")
            .field("dump_sessions", &self.dump_sessions())
            .finish()
    }
}

#[async_trait::async_trait]
impl OspfRouteRpc for RouteSessionManager {
    type Controller = BaseController;
    async fn sync_route_info(
        &self,
        ctrl: BaseController,
        request: SyncRouteInfoRequest,
    ) -> Result<SyncRouteInfoResponse, rpc_types::error::Error> {
        let from_peer_id = request.my_peer_id;
        let from_session_id = request.my_session_id;
        let is_initiator = request.is_initiator;
        let peer_infos = request.peer_infos.map(|x| x.items);
        let conn_info = request.conn_info;
        let foreign_network = request.foreign_network_infos;
        let raw_peer_infos = if let Some(peer_infos_ref) = &peer_infos {
            let raw_input = ctrl.get_raw_input().ok_or_else(|| {
                rpc_types::error::Error::MalformatRpcPacket(
                    "OSPF route request is missing raw protobuf input".to_owned(),
                )
            })?;
            let r = extract_route_peer_infos(&raw_input).map_err(anyhow::Error::new)?;
            let raw_matches_decoded = r.len() == peer_infos_ref.len()
                && r.iter().zip(peer_infos_ref).all(|(raw, decoded)| {
                    RoutePeerInfo::decode(raw.clone())
                        .map(|raw_decoded| raw_decoded.peer_id == decoded.peer_id)
                        .unwrap_or(false)
                });
            if !raw_matches_decoded {
                return Err(rpc_types::error::Error::MalformatRpcPacket(
                    "raw and decoded OSPF RoutePeerInfo values do not match".to_owned(),
                ));
            }
            Some(r)
        } else {
            None
        };

        let ret = self
            .do_sync_route_info(
                from_peer_id,
                from_session_id,
                is_initiator,
                peer_infos,
                raw_peer_infos,
                conn_info,
                foreign_network,
                request.withdrawn_peer_infos,
                request.route_info_summary,
                request.exchange,
            )
            .await;

        Ok(match ret {
            Ok(v) => v,
            Err(e) => SyncRouteInfoResponse {
                error: Some(e as i32),
                ..Default::default()
            },
        })
    }
}

#[allow(dead_code)]
impl RouteSessionManager {
    fn new(service_impl: Arc<PeerRouteServiceImpl>, peer_rpc: Arc<PeerRpcManager>) -> Self {
        RouteSessionManager {
            service_impl: Arc::downgrade(&service_impl),
            peer_rpc: Arc::downgrade(&peer_rpc),

            sync_now_broadcast: tokio::sync::broadcast::channel(100).0,
        }
    }

    async fn session_task(
        peer_rpc: Weak<PeerRpcManager>,
        service_impl: Weak<PeerRouteServiceImpl>,
        dst_peer_id: PeerId,
        mut sync_now: tokio::sync::broadcast::Receiver<()>,
    ) {
        let mut clean_at = Instant::now() + Duration::from_secs(60);
        let mut burst = 0u8;
        loop {
            let (Some(service), Some(rpc)) = (service_impl.upgrade(), peer_rpc.upgrade()) else {
                return;
            };
            let Some(session) = service.get_session(dst_peer_id) else {
                return;
            };
            let heartbeat = session
                .exchange
                .lock()
                .last_sent
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(4));
            let outcome = service
                .sync_route_with_peer(dst_peer_id, rpc, heartbeat)
                .await;
            if Instant::now() >= clean_at {
                session.clean_dst_saved_map();
                clean_at = Instant::now() + Duration::from_secs(60);
            }
            drop(service);
            let failures = session.exchange.lock().failures.min(6);
            drop(session);
            if outcome == Outcome::Failed {
                crate::foundation::time::sleep(Duration::from_millis(
                    (50u64 << failures) + rand::random::<u64>() % 50,
                ))
                .await;
                continue;
            }
            if outcome == Outcome::More && burst < 3 {
                burst += 1;
                crate::foundation::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            burst = 0;
            select! {
                _ = crate::foundation::time::sleep(Duration::from_secs(1)) => {}
                event=sync_now.recv()=>match event {
                    Err(tokio::sync::broadcast::error::RecvError::Closed)=>return,
                    // Lagged means some state changed. The LSDB is the source
                    // of truth, so one new pass drains the entire burst.
                    _=>{sync_now=sync_now.resubscribe();}
                }
            }
        }
    }

    fn stop_session(&self, peer_id: PeerId) -> Result<(), Error> {
        tracing::warn!(?peer_id, "stop ospf sync session");
        let Some(service_impl) = self.service_impl.upgrade() else {
            return Err(Error::Stopped);
        };
        service_impl.remove_session(peer_id);
        Ok(())
    }

    fn start_session_task(&self, session: &SyncRouteSession) {
        if !session.task.is_running() {
            session.task.set_task(tokio::spawn(Self::session_task(
                self.peer_rpc.clone(),
                self.service_impl.clone(),
                session.dst_peer_id,
                self.sync_now_broadcast.subscribe(),
            )));
        }
    }

    fn get_or_start_session(&self, peer_id: PeerId) -> Result<Arc<SyncRouteSession>, Error> {
        let Some(service_impl) = self.service_impl.upgrade() else {
            return Err(Error::Stopped);
        };
        if service_impl.stopped.load(Ordering::Acquire) {
            return Err(Error::Stopped);
        }

        tracing::info!(?service_impl.my_peer_id, ?peer_id, "start ospf sync session");

        let session = service_impl.get_or_create_session(peer_id);
        self.start_session_task(&session);
        Ok(session)
    }

    async fn maintain_sessions(&self, service_impl: Arc<PeerRouteServiceImpl>) -> bool {
        let mut wake = self.sync_now_broadcast.subscribe();
        let mut maintenance = Instant::now();
        let mut recheck = maintenance + Duration::from_secs(15);
        let mut generation = None;
        loop {
            // Recover even if the final link event was lost and no more
            // events arrive. Do not invalidate on every synchronization.
            if Instant::now() >= recheck {
                service_impl.mark_interface_peers_dirty();
                recheck = Instant::now() + Duration::from_secs(15);
            }
            let snapshot = service_impl.interface_peer_snapshot().await;
            let peers = &snapshot.peers;
            let now = Instant::now();
            if generation != Some(snapshot.generation) || now >= maintenance {
                generation = Some(snapshot.generation);
                maintenance = now + Duration::from_secs(1);
                for id in self.list_session_peer_set().difference(peers) {
                    let _ = self.stop_session(*id);
                }
                for id in service_impl.repair_sessions(peers) {
                    let _ = self.stop_session(id);
                    service_impl.health.resets.fetch_add(1, Ordering::Relaxed);
                }
                let primaries = service_impl.primaries(peers);
                for &id in peers {
                    let credential = matches!(
                        snapshot.identity_types.get(&id),
                        Some(Some(PeerIdentityType::Credential))
                    );
                    let session = match service_impl.get_session(id) {
                        Some(s) => s,
                        None if credential => continue,
                        None => service_impl.get_or_create_session(id),
                    };
                    let was_primary = session
                        .primary
                        .swap(primaries.contains(&id), Ordering::Relaxed);
                    if !was_primary && primaries.contains(&id) {
                        session.force_full_sync_now();
                    }
                    session.clear_stale_dst_initiator();
                    // Resolve simultaneous opens deterministically. A credential
                    // session is always initiated by the credential endpoint.
                    let initiator = !credential
                        && (service_impl.is_credential_node()
                            || service_impl.my_peer_id < id
                            || !session.dst_is_initiator.load(Ordering::Relaxed));
                    if session.we_are_initiator.load(Ordering::Relaxed) != initiator {
                        session.update_initiator_flag(initiator);
                    }
                    self.start_session_task(&session);
                }
            }
            select! {
                _=crate::foundation::time::sleep(maintenance.saturating_duration_since(Instant::now()))=>{}
                event=wake.recv()=>if matches!(event,Err(tokio::sync::broadcast::error::RecvError::Closed)){return false;}
            }
        }
    }

    fn list_session_peers(&self) -> Vec<PeerId> {
        let Some(service_impl) = self.service_impl.upgrade() else {
            return vec![];
        };

        service_impl.list_session_peers()
    }

    fn list_session_peer_set(&self) -> BTreeSet<PeerId> {
        let Some(service_impl) = self.service_impl.upgrade() else {
            return BTreeSet::new();
        };

        service_impl.list_session_peers().into_iter().collect()
    }

    fn dump_sessions(&self) -> Result<String, Error> {
        let Some(service_impl) = self.service_impl.upgrade() else {
            return Err(Error::Stopped);
        };

        let mut ret = format!("my_peer_id: {:?}\n", service_impl.my_peer_id);
        for item in service_impl.sessions.iter() {
            ret += format!(
                "    session: {}, {}\n",
                item.key(),
                item.value().short_debug_string()
            )
            .as_str();
        }

        Ok(ret.to_string())
    }

    fn sync_now(&self, reason: &str) {
        let ret = self.sync_now_broadcast.send(());
        tracing::debug!(?ret, ?reason, "sync_now_broadcast.send");
    }

    fn extract_credential_peer_info(
        &self,
        from_peer_id: PeerId,
        peer_infos: &[RoutePeerInfo],
        raw_peer_infos: &[RawRoutePeerInfo],
        credential: &TrustedCredentialPubkey,
    ) -> Option<(RoutePeerInfo, RawRoutePeerInfo)> {
        let info_idx = peer_infos.iter().position(|p| p.peer_id == from_peer_id)?;
        let mut info = peer_infos[info_idx].clone();
        let raw_info = raw_peer_infos[info_idx].clone();
        let allowed_cidrs = &credential.allowed_proxy_cidrs;
        // Filter proxy_cidrs to only those allowed by credential
        if !allowed_cidrs.is_empty() {
            info.proxy_cidrs.retain(|cidr| {
                allowed_cidrs
                    .iter()
                    .any(|allowed| cidr_is_subset_str(cidr, allowed))
            });
        } else {
            // No allowed_proxy_cidrs → no proxy_cidrs allowed
            info.proxy_cidrs.clear();
        }
        SyncedRouteInfo::mark_credential_peer(&mut info, true);
        let raw_info = patch_credential_route_peer_info(&raw_info, &info.proxy_cidrs).ok()?;
        Some((info, raw_info))
    }

    #[allow(clippy::too_many_arguments)]
    async fn do_sync_route_info(
        &self,
        from_peer_id: PeerId,
        from_session_id: SessionId,
        is_initiator: bool,
        peer_infos: Option<Vec<RoutePeerInfo>>,
        raw_peer_infos: Option<Vec<RawRoutePeerInfo>>,
        conn_info: Option<crate::proto::peer_rpc::sync_route_info_request::ConnInfo>,
        foreign_network: Option<RouteForeignNetworkInfos>,
        withdrawn_peer_infos: Vec<crate::proto::peer_rpc::WithdrawnPeerInfo>,
        route_info_summary: Vec<RouteInfoSummaryEntry>,
        incoming: Option<RouteExchange>,
    ) -> Result<SyncRouteInfoResponse, Error> {
        let Some(service_impl) = self.service_impl.upgrade() else {
            return Err(Error::Stopped);
        };
        // Reject truncated batches before accepting a generation or changing ACKs.
        if peer_infos
            .as_ref()
            .is_some_and(|infos| raw_peer_infos.as_ref().map(Vec::len) != Some(infos.len()))
            || foreign_network.as_ref().is_some_and(|net| {
                net.infos
                    .iter()
                    .any(|i| i.key.is_none() || i.value.is_none())
            })
            || matches!(&conn_info, Some(ConnInfo::ConnBitmap(map))
                if map.peer_ids.len().checked_mul(map.peer_ids.len()).is_none_or(|bits| bits.div_ceil(8) > map.bitmap.len()))
        {
            return Err(Error::Stopped);
        }
        let _session_operation = service_impl.session_operation.read().await;
        if service_impl.stopped.load(Ordering::Acquire) {
            return Err(Error::Stopped);
        }

        let my_peer_id = service_impl.my_peer_id;
        let session = if let Some(session) = service_impl.get_session(from_peer_id) {
            session
        } else if is_initiator {
            self.get_or_start_session(from_peer_id)?
        } else {
            tracing::debug!(
                ?from_peer_id,
                "ignore stale route sync from non-initiator without a session"
            );
            return Err(Error::Stopped);
        };

        let from_identity_type = service_impl
            .get_peer_identity_type_from_interface(from_peer_id)
            .await
            .unwrap_or(PeerIdentityType::Admin);
        let from_is_credential = matches!(from_identity_type, PeerIdentityType::Credential);
        let credential_info = if from_is_credential {
            service_impl
                .get_peer_public_key_from_interface(from_peer_id)
                .await
                .and_then(|pubkey| {
                    service_impl
                        .synced_route_info
                        .get_credential_info_by_pubkey(&pubkey)
                })
        } else {
            None
        };
        if from_is_credential && credential_info.is_none() {
            // no credential found
            return Err(Error::Stopped);
        }

        let _session_lock = session.lock.lock();

        if !service_impl.is_current_session(from_peer_id, &session)
            || !session.accept_exchange_locked(from_session_id, is_initiator, incoming.as_ref())
        {
            tracing::debug!(
                ?from_peer_id,
                ?from_session_id,
                ?is_initiator,
                "ignore route sync from a stale session generation"
            );
            return Err(Error::Stopped);
        }

        session.rpc_rx_count.fetch_add(1, Ordering::Relaxed);
        session.last_contact_instant.store(Instant::now());

        // A rejected session generation must never mutate the LSDB or the
        // pending resend queues of its replacement.
        let mut withdrawn_peer_infos = withdrawn_peer_infos;
        if from_is_credential {
            withdrawn_peer_infos.retain(|w| w.peer_id == from_peer_id);
        }
        let withdrawn_changed = service_impl.apply_remote_withdrawals(&withdrawn_peer_infos);
        if withdrawn_changed {
            service_impl.urgent.store(true, Ordering::Release);
        }
        let mask = incoming.as_ref().map_or(u64::MAX, |m| m.covered);
        service_impl.process_peer_route_summary(&session, &route_info_summary, mask);
        if let Some(m) = &incoming {
            session.exchange.lock().negotiated = true;
            if !m.repair_ids.is_empty() {
                let ids: Vec<_> = m.repair_ids.iter().take(128).copied().collect();
                service_impl.request_missing_peer_infos(
                    &session,
                    &SyncRouteInfoResponse {
                        missing_peer_ids: ids.clone(),
                        missing_conn_peer_ids: ids,
                        ..Default::default()
                    },
                );
            }
        }
        let version_before = service_impl.synced_route_info.version.get();

        let mut need_update_route_table = false;
        let mut untrusted_peers = Vec::new();
        let mut accepted_conn_info: Option<&ConnInfo> = None;
        // Owns the filtered conn_info for non-relaying credential peers; it must
        // outlive the borrow stored in `accepted_conn_info`.
        let accepted_conn_owned: Option<ConnInfo>;

        if let Some(peer_infos) = &peer_infos {
            // Step 9b: credential peers can only propagate their own route info
            let (pi, rpi) = if from_is_credential {
                if let Some(ret) = self.extract_credential_peer_info(
                    from_peer_id,
                    peer_infos,
                    raw_peer_infos.as_deref().unwrap(),
                    credential_info.as_ref().unwrap(),
                ) {
                    (&vec![ret.0], &vec![ret.1])
                } else {
                    (&vec![], &vec![])
                }
            } else {
                (peer_infos, raw_peer_infos.as_ref().unwrap())
            };
            if !pi.is_empty() {
                // Rows we asked for by id (missing_peer_ids / LSR) are answers
                // to our own request, not stale unsolicited copies: release the
                // local GC tombstone so a peer that was only transiently
                // unreachable is restored instead of staying fenced for the
                // full tombstone TTL.
                service_impl
                    .synced_route_info
                    .release_withdrawn_floor_for(&session.missing_peer_ids.lock(), pi);
                let trust_admin_groups_without_proof = service_impl
                    .context
                    .network_identity()
                    .network_secret
                    .is_none();
                service_impl.synced_route_info.update_peer_infos(
                    my_peer_id,
                    service_impl.my_peer_route_id,
                    from_peer_id,
                    pi,
                    rpi,
                )?;
                service_impl
                    .synced_route_info
                    .verify_and_update_current_group_trusts(
                        pi,
                        &service_impl.context.acl_group_declarations(),
                        trust_admin_groups_without_proof,
                    );
                // Metadata may arrive without its connection row, including
                // when a restart discarded the previous incarnation's links.
                session
                    .missing_peer_ids
                    .lock()
                    .extend(pi.iter().map(|p| p.peer_id));
                session.update_dst_saved_peer_info_version(pi, from_peer_id);
                need_update_route_table =
                    service_impl.synced_route_info.version.get() != version_before;
            }
        }

        // Step 9b: credential peers' conn_info depends on allow_relay flag.
        //
        // A non-relaying credential peer must not teach us other nodes'
        // adjacencies, but its *own* adjacency to us is directly observed and is
        // required for the OSPF 2-Way check: without that row the edge
        // us<->credential is pruned and the attached peer never becomes
        // routable. So keep exactly the sender's own row.
        if let Some(conn_info) = &conn_info {
            let allow_relay = credential_info.map(|tc| tc.allow_relay).unwrap_or(false);
            accepted_conn_owned = if !from_is_credential || allow_relay {
                Some(conn_info.clone())
            } else {
                filter_conn_info_to_peer(conn_info, from_peer_id)
            };
            if let Some(conn_info) = accepted_conn_owned.as_ref() {
                // A connection-only reply cannot clear a peer withdrawal.
                // Equal-version links can be cached until metadata arrives.
                service_impl.synced_route_info.update_conn_info(conn_info);
                session.update_dst_saved_conn_info_version(conn_info, from_peer_id);
                accepted_conn_info = Some(conn_info);
                need_update_route_table =
                    service_impl.synced_route_info.version.get() != version_before;
            }
        }

        if need_update_route_table {
            untrusted_peers = service_impl.refresh_credential_trusts_with_current_topology();
        }

        let mut foreign_network_changed = false;
        if let Some(foreign_network) = &foreign_network {
            // Step 9b: credential peers' foreign_network_infos are always ignored
            if !from_is_credential {
                foreign_network_changed = service_impl
                    .synced_route_info
                    .update_foreign_network(foreign_network);
                session.update_dst_saved_foreign_network_version(foreign_network, from_peer_id);
            }
        }

        if need_update_route_table || withdrawn_changed || foreign_network_changed {
            service_impl.update_route_table_and_cached_local_conn_bitmap();
            service_impl.update_foreign_network_owner_map();
            if need_update_route_table
                && let Some(public_ipv6_service) = service_impl.public_ipv6_service()
            {
                public_ipv6_service.handle_route_change();
            }
        }

        tracing::debug!(
            "handling sync_route_info rpc: from_peer_id: {:?}, is_initiator: {:?}, peer_infos: {:?}, conn_info: {:?}, synced_route_info: {:?} session: {:?}, new_route_table: {:?}",
            from_peer_id,
            is_initiator,
            peer_infos,
            conn_info,
            service_impl.synced_route_info,
            session,
            service_impl.route_table
        );

        let is_initiator = session.we_are_initiator.load(Ordering::Relaxed);
        let session_id = session.my_session_id.load(Ordering::Relaxed);
        let (missing_peer_ids, missing_conn_peer_ids) = service_impl.collect_missing_peer_ids(
            &session,
            accepted_conn_info,
            from_is_credential,
            &untrusted_peers,
        );

        {
            let mut state = session.exchange.lock();
            if missing_peer_ids.is_empty() && missing_conn_peer_ids.is_empty() {
                state.repair_stage = 0;
                state.last_supplement = None;
                if state.missing_since.take().is_some() {
                    service_impl.health.repairs.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                state.missing_since.get_or_insert_with(Instant::now);
            }
        }
        drop(_session_lock);
        service_impl
            .disconnect_untrusted_peers(&untrusted_peers)
            .await;

        // Only trigger reverse sync when we actually received new data that
        // needs to be propagated to other peers.  Previously this was
        // unconditional, which created an A→B→A→B ping-pong storm even when
        // there was nothing new to propagate.
        if need_update_route_table
            || withdrawn_changed
            || foreign_network_changed
            || incoming.as_ref().is_some_and(|m| {
                !m.repair_ids.is_empty()
                    || m.covered != 0
                        && (!session.unreachable_peers_for_peer_info.lock().is_empty()
                            || !session.unreachable_peers_for_conn_info.lock().is_empty())
            })
        {
            self.sync_now("sync_route_info");
        }

        let (reply, summary) = service_impl
            .synced_route_info
            .exchange_response(incoming.as_ref());
        let mut withdrawals = service_impl.synced_route_info.list_withdrawn_peer_infos();
        if incoming.is_some() {
            withdrawals.retain(|w| w.by_origin || w.peer_id == from_peer_id);
        }
        if incoming.is_some() && mask != u64::MAX {
            withdrawals.retain(|item| item.peer_id == from_peer_id);
        }
        Ok(SyncRouteInfoResponse {
            exchange: incoming.map(|_| reply),
            is_initiator,
            session_id,
            error: None,
            missing_peer_ids,
            missing_conn_peer_ids,
            withdrawn_peer_infos: withdrawals,
            route_info_summary: summary,
        })
    }
}

struct OspfPublicIpv6RouteHandle {
    service_impl: Weak<PeerRouteServiceImpl>,
}

impl PublicIpv6RouteControl for OspfPublicIpv6RouteHandle {
    fn my_peer_id(&self) -> PeerId {
        self.service_impl
            .upgrade()
            .map(|service_impl| service_impl.my_peer_id)
            .unwrap_or_default()
    }

    fn peer_route_snapshot(&self) -> Vec<PublicIpv6PeerRouteInfo> {
        let Some(service_impl) = self.service_impl.upgrade() else {
            return Vec::new();
        };

        service_impl
            .synced_route_info
            .peer_infos
            .read()
            .iter()
            .map(|(peer_id, info)| PublicIpv6PeerRouteInfo {
                peer_id: *peer_id,
                inst_id: route_peer_inst_id(info),
                is_provider: info
                    .feature_flag
                    .as_ref()
                    .map(|flags| flags.ipv6_public_addr_provider)
                    .unwrap_or(false),
                prefix: info
                    .ipv6_public_addr_prefix
                    .map(Into::into)
                    .map(|prefix: Ipv6Inet| prefix.network()),
                lease: info.ipv6_public_addr_lease.map(Into::into),
                reachable: *peer_id == service_impl.my_peer_id
                    || service_impl.route_table.peer_reachable(*peer_id),
            })
            .collect()
    }

    fn publish_self_public_ipv6_lease(&self, lease: Option<Ipv6Inet>) -> bool {
        let Some(service_impl) = self.service_impl.upgrade() else {
            return false;
        };

        let mut current = service_impl.self_public_ipv6_addr_lease.lock().unwrap();
        if *current == lease {
            return false;
        }
        *current = lease;
        drop(current);

        let changed = service_impl.update_my_peer_info();
        if changed {
            service_impl.update_route_table_and_cached_local_conn_bitmap();
            service_impl.update_foreign_network_owner_map();
        }
        changed
    }
}

#[derive(Clone)]
struct OspfPublicIpv6SyncTrigger {
    session_mgr: RouteSessionManager,
}

impl PublicIpv6SyncTrigger for OspfPublicIpv6SyncTrigger {
    fn sync_now(&self, reason: &str) {
        self.session_mgr.sync_now(reason);
    }
}

pub struct PeerRoute {
    my_peer_id: PeerId,
    context: ArcPeerContext,
    peer_rpc: Weak<PeerRpcManager>,

    service_impl: Arc<PeerRouteServiceImpl>,
    public_ipv6_service: Arc<PublicIpv6Service>,
    session_mgr: RouteSessionManager,

    tasks: std::sync::Mutex<JoinSet<()>>,
}

impl Debug for PeerRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerRoute")
            .field("my_peer_id", &self.my_peer_id)
            .field("service_impl", &self.service_impl)
            .field("session_mgr", &self.session_mgr)
            .finish()
    }
}

impl PeerRoute {
    pub(crate) async fn withdraw_self_conn_info(&self) -> bool {
        if self.service_impl.stopped.load(Ordering::Acquire) {
            return true;
        }
        if self.service_impl.interface.lock().await.is_none() {
            return true;
        }

        self.service_impl
            .self_conn_info_withdrawn
            .store(true, Ordering::Release);
        self.service_impl.mark_interface_peers_dirty();
        let direct_peers = self.service_impl.interface_peer_snapshot().await;
        self.service_impl.update_my_infos().await;

        let Some(conn_info_version) = self
            .service_impl
            .synced_route_info
            .conn_map
            .read()
            .get(&self.my_peer_id)
            .map(|info| info.version.get())
        else {
            return false;
        };

        // Declare our own withdrawal (origin-declared tombstone): every node
        // deletes our RoutePeerInfo row as soon as this propagates instead of
        // aging it out via GC, and stale flooded copies can never resurrect it.
        let peer_info_version = self
            .service_impl
            .synced_route_info
            .peer_infos
            .read()
            .get(&self.my_peer_id)
            .map(|info| info.version)
            .unwrap_or(0);
        // Publish our own withdrawal without deleting the local physical links
        // needed to deliver the final synchronization.
        let synced = &self.service_impl.synced_route_info;
        synced.withdrawn_peer_infos.write().insert(
            self.my_peer_id,
            WithdrawnPeerInfoState {
                boot_epoch: synced.boot_epoch,
                peer_info_version,
                conn_info_version,
                by_origin: true,
                expires_at: SystemTime::now() + WITHDRAWN_PEER_INFO_ORIGIN_TTL,
            },
        );

        let sessions = direct_peers
            .peers
            .iter()
            .filter_map(|peer_id| {
                self.service_impl
                    .get_session(*peer_id)
                    .map(|session| (*peer_id, session))
            })
            .collect::<Vec<_>>();
        if sessions.is_empty() {
            return true;
        }

        let Some(peer_rpc) = self.peer_rpc.upgrade() else {
            return false;
        };
        let synchronized = crate::foundation::time::timeout(Duration::from_secs(1), async {
            futures::future::join_all(sessions.iter().map(|(peer_id, _)| {
                self.service_impl
                    .sync_route_with_peer(*peer_id, peer_rpc.clone(), false)
            }))
            .await;

            sessions.iter().all(|(_, session)| {
                session.check_saved_conn_version_update_to_date(self.my_peer_id, conn_info_version)
            })
        })
        .await;

        matches!(synchronized, Ok(true))
    }

    pub fn new(
        my_peer_id: PeerId,
        context: ArcPeerContext,
        public_ipv6_runtime: Arc<dyn PublicIpv6Runtime>,
        peer_rpc: Arc<PeerRpcManager>,
    ) -> Arc<Self> {
        let service_impl = Arc::new(PeerRouteServiceImpl::new(my_peer_id, context.clone()));
        let session_mgr = RouteSessionManager::new(service_impl.clone(), peer_rpc.clone());
        let public_ipv6_service = Arc::new(PublicIpv6Service::new(
            public_ipv6_runtime,
            Arc::downgrade(&peer_rpc),
            Arc::new(OspfPublicIpv6RouteHandle {
                service_impl: Arc::downgrade(&service_impl),
            }),
            Arc::new(OspfPublicIpv6SyncTrigger {
                session_mgr: session_mgr.clone(),
            }),
        ));
        service_impl.set_public_ipv6_service(Arc::downgrade(&public_ipv6_service));

        Arc::new(PeerRoute {
            my_peer_id,
            context,
            peer_rpc: Arc::downgrade(&peer_rpc),

            service_impl,
            public_ipv6_service,
            session_mgr,

            tasks: std::sync::Mutex::new(JoinSet::new()),
        })
    }

    async fn clear_expired_peer(service_impl: Arc<PeerRouteServiceImpl>) {
        loop {
            // Scan frequently so the 15s unreachable window above actually
            // reaps crashed peers in ~15-20s (upstream: 60s scan + 90s window).
            crate::foundation::time::sleep(Duration::from_secs(5)).await;
            service_impl.clear_expired_peer().await;
            // TODO: use debug log level for this.
            tracing::debug!(?service_impl, "clear_expired_peer");
        }
    }

    async fn maintain_session_tasks(
        session_mgr: RouteSessionManager,
        service_impl: Arc<PeerRouteServiceImpl>,
    ) {
        session_mgr.maintain_sessions(service_impl).await;
    }

    async fn update_my_peer_info_routine(
        service_impl: Arc<PeerRouteServiceImpl>,
        session_mgr: RouteSessionManager,
    ) {
        let mut peer_event_receiver = service_impl.context.subscribe_peer_events();
        let mut runtime_change_receiver = service_impl.context.subscribe_runtime_changes();
        service_impl.mark_interface_peers_dirty();
        loop {
            if service_impl.update_my_infos().await {
                session_mgr.sync_now("update_my_infos");
            }

            // Re-evaluate a mature proposal even if no topology event arrived.
            let mut recovered = false;
            if !service_impl.route_table_with_cost.recovering.is_empty() {
                service_impl
                    .route_table_with_cost
                    .recovering
                    .retain(|_, time| {
                        let waiting = time.elapsed() < Duration::from_secs(3);
                        recovered |= !waiting;
                        waiting
                    });
            }
            if recovered
                || service_impl.cost_calculator_need_update()
                || service_impl.route_table_with_cost.preference_due()
            {
                tracing::debug!("cost_calculator_need_update");
                service_impl.synced_route_info.version.inc();
                service_impl.force_spf.store(true, Ordering::Release);
                service_impl.update_route_table_and_cached_local_conn_bitmap();
                if let Some(public_ipv6_service) = service_impl.public_ipv6_service() {
                    public_ipv6_service.handle_route_change();
                }
            }

            let peer_event = async {
                match peer_event_receiver.as_mut() {
                    Some(receiver) => Some(receiver.recv().await),
                    None => std::future::pending().await,
                }
            };
            let runtime_change = async {
                match runtime_change_receiver.as_mut() {
                    Some(receiver) => Some(receiver.changed().await),
                    None => std::future::pending().await,
                }
            };

            select! {
                Some(ev) = peer_event => {
                    if let Ok(ev_ref) = &ev {
                        service_impl.handle_peer_context_event(ev_ref);
                    } else {
                        service_impl.mark_interface_peers_dirty();
                        peer_event_receiver = service_impl.context.subscribe_peer_events();
                    }
                    tracing::info!(
                        ?ev,
                        "peer context event received in update_my_peer_info_routine"
                    );
                }
                Some(change) = runtime_change => {
                    if change.is_err() {
                        runtime_change_receiver =
                            service_impl.context.subscribe_runtime_changes();
                    }
                }
                _ = crate::foundation::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    }

    async fn start(&self) {
        let Some(peer_rpc) = self.peer_rpc.upgrade() else {
            return;
        };

        // Publish the initial local route before registering sync handlers.
        self.service_impl.update_my_infos().await;
        self.service_impl
            .worker_active
            .store(true, Ordering::Release);
        self.tasks.lock().unwrap().spawn(
            self.service_impl
                .clone()
                .spf_worker(self.session_mgr.clone()),
        );
        self.public_ipv6_service.handle_route_change();

        peer_rpc.rpc_server().registry().register(
            OspfRouteRpcServer::new(self.session_mgr.clone()),
            &self.context.network_name(),
        );
        peer_rpc.rpc_server().registry().register(
            PublicIpv6AddrRpcServer::new(self.public_ipv6_service.rpc_server()),
            &self.context.network_name(),
        );
        peer_rpc.rpc_server().registry().register(
            BandwidthProbeRpcServer::new(crate::peers::bandwidth_probe::BandwidthProbeServerImpl),
            &self.context.network_name(),
        );

        self.tasks
            .lock()
            .unwrap()
            .spawn(Self::update_my_peer_info_routine(
                self.service_impl.clone(),
                self.session_mgr.clone(),
            ));

        self.tasks
            .lock()
            .unwrap()
            .spawn(Self::maintain_session_tasks(
                self.session_mgr.clone(),
                self.service_impl.clone(),
            ));

        self.tasks
            .lock()
            .unwrap()
            .spawn(Self::clear_expired_peer(self.service_impl.clone()));

        self.tasks
            .lock()
            .unwrap()
            .spawn(self.public_ipv6_service.clone().provider_gc_routine());

        self.tasks
            .lock()
            .unwrap()
            .spawn(self.public_ipv6_service.clone().client_routine());
    }

    fn unregister_rpc_services(&self) {
        let Some(peer_rpc) = self.peer_rpc.upgrade() else {
            return;
        };

        peer_rpc.rpc_server().registry().unregister(
            OspfRouteRpcServer::new(self.session_mgr.clone()),
            &self.context.network_name(),
        );
        peer_rpc.rpc_server().registry().unregister(
            PublicIpv6AddrRpcServer::new(self.public_ipv6_service.rpc_server()),
            &self.context.network_name(),
        );
    }

    async fn stop(&self) {
        self.service_impl.stopped.store(true, Ordering::Release);
        self.unregister_rpc_services();

        let mut tasks = {
            let mut tasks = self.tasks.lock().unwrap();
            std::mem::replace(&mut *tasks, JoinSet::new())
        };
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}

        let _session_operation = self.service_impl.session_operation.write().await;
        let sessions = self
            .service_impl
            .sessions
            .iter()
            .map(|session| session.value().clone())
            .collect::<Vec<_>>();
        self.service_impl.sessions.clear();
        self.service_impl.sessions.shrink_to_fit();
        for session in sessions {
            session.task.stop().await;
        }

        *self.service_impl.interface.lock().await = None;
    }
}

impl Drop for PeerRoute {
    fn drop(&mut self) {
        tracing::debug!(
            self.my_peer_id,
            network = ?self.context.network_identity(),
            service = ?self.service_impl,
            "PeerRoute drop"
        );

        self.unregister_rpc_services();
    }
}

#[async_trait::async_trait]
impl Route for PeerRoute {
    fn get_peer_route_info(&self, peer_id: PeerId) -> Option<RoutePeerInfo> {
        self.service_impl
            .synced_route_info
            .peer_infos
            .read()
            .get(&peer_id)
            .cloned()
    }
    async fn open(&self, interface: RouteInterfaceBox) -> Result<u8, ()> {
        *self.service_impl.interface.lock().await = Some(interface);
        self.start().await;
        Ok(1)
    }

    async fn close(&self) {
        self.stop().await;
    }

    async fn list_conn_snapshots(&self) -> std::collections::HashMap<PeerId, Vec<PeerId>> {
        self.service_impl
            .synced_route_info
            .conn_map
            .read()
            .iter()
            .map(|(peer_id, info)| {
                (
                    *peer_id,
                    info.connected_peers.iter().copied().collect::<Vec<_>>(),
                )
            })
            .collect()
    }

    async fn get_next_hop(&self, dst_peer_id: PeerId) -> Option<PeerId> {
        self.service_impl.forwarding_hop(dst_peer_id, false)
    }

    async fn get_next_hop_with_policy(
        &self,
        dst_peer_id: PeerId,
        policy: NextHopPolicy,
    ) -> Option<PeerId> {
        self.service_impl
            .forwarding_hop(dst_peer_id, matches!(policy, NextHopPolicy::LeastCost))
    }

    fn alternate_hop(&self, dst: PeerId, policy: NextHopPolicy) -> Option<PeerId> {
        let service = &self.service_impl;
        let snapshot = service.published.load();
        let alternatives = match policy {
            NextHopPolicy::LeastHop => &snapshot.spare,
            NextHopPolicy::LeastCost => &snapshot.spare_cost,
        };
        alternatives
            .get(&dst)
            .copied()
            .filter(|hop| !service.failed.load().contains(hop))
    }

    async fn list_routes(&self) -> Vec<CoreRouteInfo> {
        self.service_impl
            .route_table
            .list_routes(self.my_peer_id, &self.service_impl.route_table_with_cost)
    }

    async fn list_proxy_cidrs(&self) -> BTreeSet<Ipv4Cidr> {
        self.service_impl
            .route_table
            .list_proxy_cidrs_excluding(self.my_peer_id)
    }

    async fn list_proxy_cidrs_v6(&self) -> BTreeSet<Ipv6Cidr> {
        self.service_impl
            .route_table
            .list_proxy_cidrs_v6_excluding(self.my_peer_id)
    }

    async fn list_public_ipv6_routes(&self) -> BTreeSet<Ipv6Inet> {
        self.public_ipv6_service.list_routes()
    }

    async fn get_my_public_ipv6_addr(&self) -> Option<Ipv6Inet> {
        self.public_ipv6_service.my_addr()
    }

    async fn get_public_ipv6_gateway_peer_id(&self) -> Option<PeerId> {
        self.public_ipv6_service.provider_peer_id_for_client()
    }

    async fn get_local_public_ipv6_info(&self) -> CoreListPublicIpv6InfoResponse {
        let Some((provider, leases)) = self.public_ipv6_service.local_provider_state() else {
            return CoreListPublicIpv6InfoResponse::default();
        };

        CoreListPublicIpv6InfoResponse {
            provider_prefix: Some(
                Ipv6Inet::new(
                    provider.prefix.first_address(),
                    provider.prefix.network_length(),
                )
                .unwrap()
                .into(),
            ),
            provider_leases: leases
                .into_iter()
                .map(|lease| CorePublicIpv6LeaseInfo {
                    peer_id: lease.peer_id,
                    inst_id: lease.inst_id.to_string(),
                    leased_addr: Some(lease.addr.into()),
                    valid_until_unix_seconds: lease
                        .valid_until
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64,
                    reused: lease.reused,
                })
                .collect(),
        }
    }

    async fn get_peer_id_by_ipv4(&self, ipv4_addr: &Ipv4Addr) -> Option<PeerId> {
        let published = self.service_impl.published.load();
        if let Some(&peer_id) = published.ipv4.get(ipv4_addr) {
            return Some(peer_id);
        }

        // only get peer id for proxy when the dst ipv4 is not in same network with us
        if PeerContext::is_ip_in_same_network(self.context.as_ref(), &IpAddr::V4(*ipv4_addr)) {
            tracing::trace!(?ipv4_addr, "ipv4 addr is in same network with us");
            return None;
        }

        if let Some(peer_id) = published
            .v4
            .get_lpm(&Ipv4Cidr::new(*ipv4_addr, 32).unwrap())
            .map(|x| x.1.peer_id)
        {
            return Some(peer_id);
        }

        tracing::debug!(?ipv4_addr, "no peer id for ipv4");
        None
    }

    async fn get_peer_id_by_ipv6(&self, ipv6_addr: &Ipv6Addr) -> Option<PeerId> {
        let published = self.service_impl.published.load();
        if let Some(&peer_id) = published.ipv6.get(ipv6_addr) {
            return Some(peer_id);
        }

        // only get peer id for proxy when the dst ipv4 is not in same network with us
        if PeerContext::is_ip_in_same_network(self.context.as_ref(), &IpAddr::V6(*ipv6_addr)) {
            tracing::trace!(?ipv6_addr, "ipv6 addr is in same network with us");
            return None;
        }

        if let Some(peer_id) = published
            .v6
            .get_lpm(&Ipv6Cidr::new(*ipv6_addr, 128).unwrap())
            .map(|x| x.1.peer_id)
        {
            return Some(peer_id);
        }

        tracing::debug!(?ipv6_addr, "no peer id for ipv6");
        None
    }

    async fn set_route_cost_fn(&self, _cost_fn: RouteCostCalculator) {
        *self.service_impl.cost_calculator.write().unwrap() = Some(_cost_fn);
        self.service_impl.synced_route_info.version.inc();
        self.service_impl.force_spf.store(true, Ordering::Release);
        self.service_impl
            .update_route_table_and_cached_local_conn_bitmap();
    }

    async fn dump(&self) -> String {
        format!("{:#?}", self)
    }

    async fn list_foreign_network_info(&self) -> RouteForeignNetworkInfos {
        let route_table = &self.service_impl.route_table;
        let mut foreign_networks = RouteForeignNetworkInfos::default();
        for item in self
            .service_impl
            .synced_route_info
            .foreign_network
            .iter()
            .filter(|x| !x.value().foreign_peer_ids.is_empty())
            .filter(|x| route_table.peer_reachable(x.key().peer_id))
        {
            foreign_networks
                .infos
                .push(route_foreign_network_infos::Info {
                    key: Some(item.key().clone()),
                    value: Some(item.value().clone()),
                });
        }
        foreign_networks
    }

    async fn get_foreign_network_summary(&self) -> RouteForeignNetworkSummary {
        let mut info_map: BTreeMap<PeerId, route_foreign_network_summary::Info> = BTreeMap::new();
        for item in self.service_impl.synced_route_info.foreign_network.iter() {
            let entry = info_map.entry(item.key().peer_id).or_default();
            entry.network_count += 1;
            entry.peer_count += item.value().foreign_peer_ids.len() as u32;
        }
        RouteForeignNetworkSummary { info_map }
    }

    async fn list_peers_own_foreign_network(
        &self,
        network_identity: &CoreNetworkIdentity,
    ) -> Vec<PeerId> {
        self.service_impl
            .foreign_network_owner_map
            .get(network_identity)
            .map(|x| x.clone())
            .unwrap_or_default()
    }

    async fn get_origin_my_peer_id(
        &self,
        network_name: &str,
        foreign_my_peer_id: PeerId,
    ) -> Option<PeerId> {
        self.service_impl
            .foreign_network_my_peer_id_map
            .get(&(network_name.to_string(), foreign_my_peer_id))
            .map(|x| *x)
    }

    async fn get_peer_info(&self, peer_id: PeerId) -> Option<RoutePeerInfo> {
        self.service_impl.route_table.get_peer_info(peer_id)
    }

    async fn get_peer_info_last_update_time(&self) -> Instant {
        self.service_impl.get_peer_info_last_update()
    }

    fn get_peer_groups(&self, peer_id: PeerId) -> Arc<Vec<String>> {
        self.service_impl.get_peer_groups(peer_id)
    }

    async fn refresh_acl_groups(&self) {
        if self.service_impl.refresh_acl_groups().await {
            self.session_mgr.sync_now("refresh_acl_groups");
        }
    }
}

impl PeerPacketFilter for PeerRoute {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::ZCPacket;
    use crate::peers::peer_rpc::PeerRpcManagerTransport;
    use crate::peers::route::{DefaultRouteCostCalculator, RouteInterface};
    use crate::peers::test_support::NoopPeerContext;
    use parking_lot::Mutex;
    use tokio::sync::Notify;

    impl PeerRouteServiceImpl {
        pub(crate) async fn list_peers_from_interface<T: FromIterator<PeerId>>(&self) -> T {
            self.interface_peer_snapshot()
                .await
                .peers
                .iter()
                .copied()
                .collect()
        }
    }

    impl PeerRoute {
        #[cfg(feature = "aes-gcm")]
        pub(crate) fn fail_primary_for_test(
            &self,
            dst: PeerId,
            cost: bool,
            down: bool,
        ) -> Option<PeerId> {
            let service = &self.service_impl;
            let view = service.published.load();
            let (main, spare) = if cost {
                (*view.cost.get(&dst)?, *view.spare_cost.get(&dst)?)
            } else {
                (*view.hops.get(&dst)?, *view.spare.get(&dst)?)
            };
            service.failed.store(Arc::new(if down {
                HashSet::from([main])
            } else {
                HashSet::new()
            }));
            let selected = service.forwarding_hop(dst, cost)?;
            assert_eq!(selected, if down { spare } else { main });
            Some(selected)
        }

        #[cfg(feature = "aes-gcm")]
        pub(crate) async fn pause_inbound_sync_and_age_routes(
            &self,
        ) -> tokio::sync::RwLockWriteGuard<'_, ()> {
            let service = &self.service_impl;
            let pause = service.session_operation.write().await;
            let old = SystemTime::now() - Duration::from_secs(7200);
            for (&id, row) in service.synced_route_info.peer_infos.write().iter_mut() {
                if id != service.my_peer_id {
                    row.last_update = Some(old.into());
                }
            }
            service.last_stale_query.store(None);
            tokio::time::timeout(Duration::from_secs(2), async {
                while service.last_stale_query.load().is_none() {
                    service.clear_expired_peer().await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("stale route revalidation did not run");
            pause
        }

        // Inject actual local row loss separately from age-based revalidation.
        #[cfg(feature = "aes-gcm")]
        pub(crate) async fn expire_route_for_test(&self, id: PeerId) {
            let service = &self.service_impl;
            let pause = service.session_operation.write().await;
            let db = &service.synced_route_info;
            let row = db.peer_infos.read().get(&id).cloned().unwrap();
            let lost = [WithdrawnPeerInfo {
                peer_id: id,
                boot_epoch: row.boot_epoch,
                peer_info_version: row.version,
                conn_info_version: db.conn_map.read().get(&id).unwrap().version.get(),
                ..Default::default()
            }];
            assert!(db.withdraw_peer_infos(service.my_peer_id, &lost));
            db.cleanup_removed_peers(HashSet::from([id]));
            assert!(!db.peer_infos.read().contains_key(&id));
            service.request_expired_rows(&lost);
            service.update_route_table_and_cached_local_conn_bitmap();
            drop(pause);
            tokio::time::timeout(Duration::from_secs(6), async {
                loop {
                    if service
                        .synced_route_info
                        .peer_infos
                        .read()
                        .get(&id)
                        .is_some_and(|p| p.version != 0)
                        && service
                            .synced_route_info
                            .conn_map
                            .read()
                            .get(&id)
                            .is_some_and(|r| r.version.get() != 0)
                        && service.published.load().hops.contains_key(&id)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("expired rows were not replenished over the existing session");
        }

        pub(crate) fn task_count(&self) -> usize {
            let route_tasks = self.tasks.lock().unwrap().len();
            let session_tasks = self
                .service_impl
                .sessions
                .iter()
                .filter(|session| session.task.is_running())
                .count();
            route_tasks + session_tasks
        }
    }

    struct CountingInterface {
        my_peer_id: PeerId,
        peers: Arc<Mutex<Vec<PeerId>>>,
        peer_identity_types: Arc<Mutex<HashMap<PeerId, Option<PeerIdentityType>>>>,
        list_peers_calls: Arc<AtomicU32>,
        get_peer_identity_type_calls: Arc<AtomicU32>,
    }

    struct PeriodicRequeryInterface {
        peers: Vec<PeerId>,
        list_peers_calls: Arc<AtomicU32>,
    }

    struct BlockingInterface {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[derive(Default)]
    struct TogglePeerRelayContext {
        enabled: AtomicBool,
    }

    impl PeerContext for TogglePeerRelayContext {
        fn network_identity(&self) -> CoreNetworkIdentity {
            CoreNetworkIdentity::default()
        }

        fn flags(&self) -> crate::proto::common::Flags {
            crate::proto::common::Flags {
                prefer_peer_relay: self.enabled.load(Ordering::Relaxed),
                ..Default::default()
            }
        }
    }

    #[async_trait::async_trait]
    impl RouteInterface for BlockingInterface {
        async fn list_peers(&self) -> Vec<PeerId> {
            self.entered.notify_one();
            self.release.notified().await;
            vec![2]
        }

        async fn get_peer_identity_type(&self, _peer_id: PeerId) -> Option<PeerIdentityType> {
            Some(PeerIdentityType::Admin)
        }

        fn my_peer_id(&self) -> PeerId {
            1
        }
    }

    struct TestPeerRpcTransport;

    #[async_trait::async_trait]
    impl PeerRpcManagerTransport for TestPeerRpcTransport {
        fn my_peer_id(&self) -> PeerId {
            1
        }

        async fn send(&self, _msg: ZCPacket, _dst_peer_id: PeerId) -> anyhow::Result<()> {
            Ok(())
        }

        async fn recv(&self) -> anyhow::Result<ZCPacket> {
            std::future::pending().await
        }
    }

    struct TestPublicIpv6Runtime;

    #[async_trait::async_trait]
    impl PublicIpv6Runtime for TestPublicIpv6Runtime {
        fn ipv6_public_addr_auto(&self) -> bool {
            false
        }

        fn ipv6_public_addr_provider(&self) -> bool {
            false
        }

        fn instance_id(&self) -> uuid::Uuid {
            uuid::Uuid::nil()
        }

        fn network_name(&self) -> String {
            "default".to_owned()
        }

        async fn collect_reserved_public_ipv6_addrs(&self, _prefix: Ipv6Cidr) -> HashSet<Ipv6Addr> {
            HashSet::new()
        }

        fn public_ipv6_lease_changed(&self, _old: Option<Ipv6Inet>, _new: Option<Ipv6Inet>) {}

        fn public_ipv6_routes_changed(&self, _added: Vec<Ipv6Inet>, _removed: Vec<Ipv6Inet>) {}
    }

    #[async_trait::async_trait]
    impl RouteInterface for CountingInterface {
        async fn list_peers(&self) -> Vec<PeerId> {
            self.list_peers_calls.fetch_add(1, Ordering::Relaxed);
            self.peers.lock().clone()
        }

        async fn get_peer_identity_type(&self, peer_id: PeerId) -> Option<PeerIdentityType> {
            self.get_peer_identity_type_calls
                .fetch_add(1, Ordering::Relaxed);
            self.peer_identity_types
                .lock()
                .get(&peer_id)
                .copied()
                .flatten()
        }

        async fn get_peer_public_key(&self, peer_id: PeerId) -> Option<Vec<u8>> {
            Some(vec![peer_id as u8; 32])
        }

        fn my_peer_id(&self) -> PeerId {
            self.my_peer_id
        }
    }

    #[async_trait::async_trait]
    impl RouteInterface for PeriodicRequeryInterface {
        async fn list_peers(&self) -> Vec<PeerId> {
            self.list_peers_calls.fetch_add(1, Ordering::Relaxed);
            self.peers.clone()
        }

        fn my_peer_id(&self) -> PeerId {
            1
        }

        fn need_periodic_requery_peers(&self) -> bool {
            true
        }

        async fn get_peer_identity_type(&self, _peer_id: PeerId) -> Option<PeerIdentityType> {
            Some(PeerIdentityType::Admin)
        }

        async fn get_peer_public_key(&self, peer_id: PeerId) -> Option<Vec<u8>> {
            Some(vec![peer_id as u8; 32])
        }
    }

    pub(super) fn test_service_impl(my_peer_id: PeerId) -> PeerRouteServiceImpl {
        PeerRouteServiceImpl::new(my_peer_id, Arc::new(NoopPeerContext::default()))
    }

    fn test_peer_relay_service_impl(my_peer_id: PeerId) -> PeerRouteServiceImpl {
        let flags = crate::proto::common::Flags {
            prefer_peer_relay: true,
            ..Default::default()
        };
        PeerRouteServiceImpl::new(
            my_peer_id,
            Arc::new(NoopPeerContext::default().with_flags(flags)),
        )
    }

    fn interface_peer_snapshot(
        peers: impl IntoIterator<Item = (PeerId, PeerIdentityType, Option<Vec<u8>>)>,
    ) -> InterfacePeerSnapshot {
        let peers: Vec<_> = peers.into_iter().collect();
        InterfacePeerSnapshot {
            generation: 1,
            peers: peers.iter().map(|(peer_id, _, _)| *peer_id).collect(),
            identity_types: peers
                .iter()
                .map(|(peer_id, identity, _)| (*peer_id, Some(*identity)))
                .collect(),
            public_keys: peers
                .into_iter()
                .map(|(peer_id, _, public_key)| (peer_id, public_key))
                .collect(),
        }
    }

    pub(super) fn install_peer_info(
        service_impl: &PeerRouteServiceImpl,
        peer_id: PeerId,
        advertised_public_key: Vec<u8>,
        avoid_relay_data: bool,
    ) {
        let feature_flag = crate::proto::common::PeerFeatureFlag {
            avoid_relay_data,
            ..Default::default()
        };
        service_impl.synced_route_info.peer_infos.write().insert(
            peer_id,
            RoutePeerInfo {
                peer_id,
                version: 1,
                feature_flag: Some(feature_flag),
                noise_static_pubkey: advertised_public_key,
                ..Default::default()
            },
        );
    }

    fn install_credential_grant(
        service_impl: &PeerRouteServiceImpl,
        public_key: Vec<u8>,
        allow_relay: bool,
    ) {
        service_impl
            .synced_route_info
            .trusted_credential_pubkeys
            .write()
            .insert(
                public_key,
                TrustedCredentialPubkey {
                    allow_relay,
                    ..Default::default()
                },
            );
    }

    pub(super) fn install_conn_row(
        service_impl: &PeerRouteServiceImpl,
        peer_id: PeerId,
        connected_peers: impl IntoIterator<Item = PeerId>,
    ) {
        service_impl.synced_route_info.conn_map.write().insert(
            peer_id,
            RouteConnInfo {
                boot_epoch: 0,
                connected_peers: connected_peers.into_iter().collect(),
                version: 1.into(),
                last_update: SystemTime::now(),
            },
        );
    }

    pub(super) async fn test_route_with_admin_peer(
        context: ArcPeerContext,
    ) -> (Arc<PeerRoute>, Arc<PeerRpcManager>) {
        let peer_rpc = Arc::new(PeerRpcManager::new(TestPeerRpcTransport));
        let route = PeerRoute::new(
            1,
            context,
            Arc::new(TestPublicIpv6Runtime),
            peer_rpc.clone(),
        );
        *route.service_impl.interface.lock().await = Some(Box::new(CountingInterface {
            my_peer_id: 1,
            peers: Arc::new(Mutex::new(vec![2])),
            peer_identity_types: Arc::new(Mutex::new(HashMap::from([(
                2,
                Some(PeerIdentityType::Admin),
            )]))),
            list_peers_calls: Arc::new(AtomicU32::new(0)),
            get_peer_identity_type_calls: Arc::new(AtomicU32::new(0)),
        }));
        (route, peer_rpc)
    }

    fn peer(peer_id: PeerId) -> OspfPeerInfo {
        OspfPeerInfo {
            peer_id,
            info: RoutePeerInfo {
                peer_id,
                version: 1,
                ..Default::default()
            },
        }
    }

    fn connected(
        peer_id: PeerId,
        connected_peers: impl IntoIterator<Item = PeerId>,
    ) -> OspfPeerConnInfo {
        OspfPeerConnInfo {
            peer_id,
            connected_peers: connected_peers.into_iter().collect(),
        }
    }

    #[test]
    fn trusted_credential_replacement_is_atomic_for_readers() {
        const CREDENTIAL_COUNT: u32 = 16_384;
        const REPLACEMENT_COUNT: usize = 16;

        let service_impl = test_service_impl(1);
        let credentials: HashMap<_, _> = (0..CREDENTIAL_COUNT)
            .map(|id| {
                (
                    id.to_le_bytes().to_vec(),
                    TrustedCredentialPubkey {
                        allow_relay: true,
                        ..Default::default()
                    },
                )
            })
            .collect();
        service_impl
            .synced_route_info
            .replace_trusted_credential_pubkeys(&credentials);

        let keys: Vec<_> = credentials.keys().cloned().collect();
        let start = std::sync::Barrier::new(2);

        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                start.wait();
                for _ in 0..REPLACEMENT_COUNT {
                    service_impl
                        .synced_route_info
                        .replace_trusted_credential_pubkeys(&credentials);
                }
            });

            start.wait();
            let mut snapshots_read = 0;
            while !writer.is_finished() {
                assert!(keys.iter().all(|key| {
                    service_impl
                        .synced_route_info
                        .get_credential_info_by_pubkey(key)
                        .is_some()
                }));
                snapshots_read += 1;
            }
            writer.join().unwrap();
            assert!(snapshots_read > 0);
        });
    }

    #[test]
    fn peer_relay_projection_suppresses_only_covered_credential_leaves() {
        let service_impl = test_peer_relay_service_impl(1);
        let relay_key = vec![2; 32];
        let leaf_a_key = vec![3; 32];
        let leaf_b_key = vec![4; 32];
        let snapshot = interface_peer_snapshot([
            (2, PeerIdentityType::Credential, Some(relay_key.clone())),
            (3, PeerIdentityType::Credential, Some(leaf_a_key.clone())),
            (4, PeerIdentityType::Credential, Some(leaf_b_key.clone())),
            (5, PeerIdentityType::Admin, None),
        ]);

        for peer_id in 1..=5 {
            install_peer_info(&service_impl, peer_id, vec![peer_id as u8; 32], false);
        }
        install_credential_grant(&service_impl, relay_key, true);
        install_credential_grant(&service_impl, leaf_a_key, false);
        install_credential_grant(&service_impl, leaf_b_key, false);
        install_conn_row(&service_impl, 2, [3, 4]);
        // OSPF 2-Way adjacency: an edge only enters the SPF graph when both
        // endpoints advertise it. The leaves are directly connected to us, so
        // their own rows must list us as well.
        install_conn_row(&service_impl, 3, [1]);
        install_conn_row(&service_impl, 4, [1]);

        assert!(service_impl.reconcile_my_conn_info(&snapshot, false));
        assert_eq!(
            service_impl
                .synced_route_info
                .get_connected_peers::<BTreeSet<_>>(1),
            Some(BTreeSet::from([2, 5]))
        );

        *service_impl.cached_interface_peer_snapshot.lock().unwrap() = Arc::new(snapshot.clone());
        let local_snapshot = service_impl.local_route_snapshot();
        assert_eq!(
            local_snapshot
                .conn_map
                .iter()
                .find(|row| row.peer_id == 1)
                .unwrap()
                .connected_peers,
            snapshot.peers
        );

        service_impl.update_route_table();
        assert_eq!(
            service_impl
                .route_table
                .get_next_hop(3)
                .unwrap()
                .next_hop_peer_id,
            3
        );
    }

    #[test]
    fn peer_relay_projection_uses_authenticated_public_key() {
        let service_impl = test_peer_relay_service_impl(1);
        let authenticated_key = vec![2; 32];
        let forged_relay_key = vec![9; 32];
        let snapshot = interface_peer_snapshot([
            (
                2,
                PeerIdentityType::Credential,
                Some(authenticated_key.clone()),
            ),
            (4, PeerIdentityType::Credential, Some(vec![4; 32])),
        ]);
        install_peer_info(&service_impl, 2, forged_relay_key.clone(), false);
        install_credential_grant(&service_impl, authenticated_key, false);
        install_credential_grant(&service_impl, forged_relay_key, true);
        install_conn_row(&service_impl, 2, [4]);

        assert_eq!(
            service_impl.derive_advertised_connected_peers(&snapshot),
            snapshot.peers
        );
    }

    #[test]
    fn peer_relay_projection_is_disabled_by_default() {
        let service_impl = test_service_impl(1);
        let snapshot = interface_peer_snapshot([
            (2, PeerIdentityType::Credential, Some(vec![2; 32])),
            (4, PeerIdentityType::Credential, Some(vec![4; 32])),
        ]);
        install_peer_info(&service_impl, 2, vec![2; 32], false);
        install_credential_grant(&service_impl, vec![2; 32], true);
        install_conn_row(&service_impl, 2, [4]);

        assert_eq!(
            service_impl.derive_advertised_connected_peers(&snapshot),
            snapshot.peers
        );
    }

    #[test]
    fn peer_relay_projection_restores_edges_after_last_coverage_disappears() {
        let service_impl = test_peer_relay_service_impl(1);
        let snapshot = interface_peer_snapshot([
            (2, PeerIdentityType::Credential, Some(vec![2; 32])),
            (3, PeerIdentityType::Credential, Some(vec![3; 32])),
            (4, PeerIdentityType::Credential, Some(vec![4; 32])),
            (5, PeerIdentityType::Credential, Some(vec![5; 32])),
        ]);
        for relay_peer_id in [2, 3] {
            install_peer_info(
                &service_impl,
                relay_peer_id,
                vec![relay_peer_id as u8; 32],
                false,
            );
            install_credential_grant(&service_impl, vec![relay_peer_id as u8; 32], true);
        }
        install_conn_row(&service_impl, 2, [4]);
        install_conn_row(&service_impl, 3, [4, 5]);

        assert!(service_impl.reconcile_my_conn_info(&snapshot, false));
        let first_version = service_impl
            .synced_route_info
            .conn_map
            .read()
            .get(&1)
            .unwrap()
            .version
            .get();
        assert_eq!(
            service_impl
                .synced_route_info
                .get_connected_peers::<BTreeSet<_>>(1),
            Some(BTreeSet::from([2, 3]))
        );

        service_impl.synced_route_info.conn_map.write().remove(&2);
        assert!(!service_impl.reconcile_my_conn_info(&snapshot, false));

        service_impl.synced_route_info.conn_map.write().remove(&3);
        assert!(service_impl.reconcile_my_conn_info(&snapshot, false));
        let self_row = service_impl.synced_route_info.conn_map.read();
        let self_row = self_row.get(&1).unwrap();
        assert_eq!(self_row.connected_peers, snapshot.peers);
        // Version is the local counter floored at unix seconds; the floor can
        // tick between the capture above and this reconcile, so assert both
        // bounds instead of an exact value.
        assert!(self_row.version.get() >= first_version + 1);
        assert!(self_row.version.get() >= self_version_floor());
    }

    #[test]
    fn peer_relay_projection_ignores_ineligible_relays() {
        let service_impl = test_peer_relay_service_impl(1);
        let snapshot = interface_peer_snapshot([
            (2, PeerIdentityType::Credential, Some(vec![2; 32])),
            (3, PeerIdentityType::Credential, Some(vec![3; 32])),
            (4, PeerIdentityType::Admin, Some(vec![4; 32])),
            (5, PeerIdentityType::Credential, Some(vec![5; 32])),
            (6, PeerIdentityType::Credential, Some(vec![6; 32])),
        ]);
        install_peer_info(&service_impl, 2, vec![2; 32], false);
        install_peer_info(&service_impl, 3, vec![3; 32], true);
        install_peer_info(&service_impl, 4, vec![4; 32], false);
        install_peer_info(&service_impl, 5, vec![5; 32], false);
        for peer_id in [2, 3, 4, 5] {
            install_credential_grant(&service_impl, vec![peer_id as u8; 32], peer_id != 2);
            install_conn_row(&service_impl, peer_id, [6]);
        }
        service_impl
            .synced_route_info
            .suppressed_non_reusable_credential_peers
            .insert(5, ());

        assert_eq!(
            service_impl.derive_advertised_connected_peers(&snapshot),
            snapshot.peers
        );
    }

    #[test]
    fn peer_relay_projection_refreshes_local_topology_when_advertisement_is_unchanged() {
        let service_impl = test_peer_relay_service_impl(1);
        install_peer_info(&service_impl, 2, vec![2; 32], false);
        install_credential_grant(&service_impl, vec![2; 32], true);
        install_conn_row(&service_impl, 2, [3, 4]);
        let first = interface_peer_snapshot([
            (2, PeerIdentityType::Credential, Some(vec![2; 32])),
            (3, PeerIdentityType::Credential, Some(vec![3; 32])),
        ]);
        assert!(service_impl.reconcile_my_conn_info(&first, false));
        let self_version = service_impl
            .synced_route_info
            .conn_map
            .read()
            .get(&1)
            .unwrap()
            .version
            .get();
        let route_version = service_impl.synced_route_info.version.get();

        let second = interface_peer_snapshot([
            (2, PeerIdentityType::Credential, Some(vec![2; 32])),
            (4, PeerIdentityType::Credential, Some(vec![4; 32])),
        ]);
        assert!(service_impl.reconcile_my_conn_info(&second, true));
        assert_eq!(
            service_impl
                .synced_route_info
                .conn_map
                .read()
                .get(&1)
                .unwrap()
                .version
                .get(),
            self_version
        );
        assert_eq!(
            service_impl.synced_route_info.version.get(),
            route_version + 1
        );
    }

    #[tokio::test]
    async fn peer_relay_projection_reconciles_forwarded_row_without_interface_change() {
        let service_impl = test_peer_relay_service_impl(1);
        let peers = Arc::new(Mutex::new(vec![2, 4]));
        let list_peers_calls = Arc::new(AtomicU32::new(0));
        *service_impl.interface.lock().await = Some(Box::new(CountingInterface {
            my_peer_id: 1,
            peers,
            peer_identity_types: Arc::new(Mutex::new(HashMap::from([
                (2, Some(PeerIdentityType::Credential)),
                (4, Some(PeerIdentityType::Credential)),
            ]))),
            list_peers_calls: list_peers_calls.clone(),
            get_peer_identity_type_calls: Arc::new(AtomicU32::new(0)),
        }));
        install_peer_info(&service_impl, 2, vec![2; 32], false);
        install_credential_grant(&service_impl, vec![2; 32], true);

        assert!(service_impl.update_my_conn_info().await);
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            service_impl
                .synced_route_info
                .get_connected_peers::<BTreeSet<_>>(1),
            Some(BTreeSet::from([2, 4]))
        );

        install_conn_row(&service_impl, 2, [4]);
        assert!(service_impl.update_my_conn_info().await);
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            service_impl
                .synced_route_info
                .get_connected_peers::<BTreeSet<_>>(1),
            Some(BTreeSet::from([2]))
        );
    }

    #[tokio::test]
    async fn interface_peer_cache_refreshes_only_when_marked_dirty() {
        let service_impl = test_service_impl(1);
        let peers = Arc::new(Mutex::new(vec![2, 3]));
        let peer_identity_types = Arc::new(Mutex::new(HashMap::new()));
        let list_peers_calls = Arc::new(AtomicU32::new(0));
        let get_peer_identity_type_calls = Arc::new(AtomicU32::new(0));
        *service_impl.interface.lock().await = Some(Box::new(CountingInterface {
            my_peer_id: 1,
            peers: peers.clone(),
            peer_identity_types,
            list_peers_calls: list_peers_calls.clone(),
            get_peer_identity_type_calls,
        }));

        let first: BTreeSet<_> = service_impl.list_peers_from_interface().await;
        let second: BTreeSet<_> = service_impl.list_peers_from_interface().await;

        assert_eq!(first, BTreeSet::from([2, 3]));
        assert_eq!(second, BTreeSet::from([2, 3]));
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 1);

        *peers.lock() = vec![2, 4];
        service_impl.handle_peer_context_event(&PeerContextEvent::PeerConnAdded);

        let third: BTreeSet<_> = service_impl.list_peers_from_interface().await;
        assert_eq!(third, BTreeSet::from([2, 4]));
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn update_my_conn_info_skips_interface_scan_when_topology_is_unchanged() {
        let service_impl = test_service_impl(1);
        let peers = Arc::new(Mutex::new(vec![2, 3]));
        let peer_identity_types = Arc::new(Mutex::new(HashMap::new()));
        let list_peers_calls = Arc::new(AtomicU32::new(0));
        let get_peer_identity_type_calls = Arc::new(AtomicU32::new(0));
        *service_impl.interface.lock().await = Some(Box::new(CountingInterface {
            my_peer_id: 1,
            peers: peers.clone(),
            peer_identity_types,
            list_peers_calls: list_peers_calls.clone(),
            get_peer_identity_type_calls: get_peer_identity_type_calls.clone(),
        }));

        assert!(service_impl.update_my_conn_info().await);
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 1);
        assert_eq!(get_peer_identity_type_calls.load(Ordering::Relaxed), 2);

        assert!(!service_impl.update_my_conn_info().await);
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 1);
        assert_eq!(get_peer_identity_type_calls.load(Ordering::Relaxed), 2);

        *peers.lock() = vec![2, 4];
        service_impl.handle_peer_context_event(&PeerContextEvent::PeerConnRemoved);

        assert!(service_impl.update_my_conn_info().await);
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 2);
        assert_eq!(get_peer_identity_type_calls.load(Ordering::Relaxed), 4);

        assert!(!service_impl.update_my_conn_info().await);
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 2);
        assert_eq!(get_peer_identity_type_calls.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn shutdown_withdrawal_preserves_local_physical_routes() {
        let (route, _peer_rpc) =
            test_route_with_admin_peer(Arc::new(NoopPeerContext::default())).await;

        assert!(route.service_impl.update_my_infos().await);
        assert_eq!(
            route
                .service_impl
                .synced_route_info
                .get_connected_peers::<BTreeSet<_>>(1),
            Some(BTreeSet::from([2]))
        );
        let previous_version = route
            .service_impl
            .synced_route_info
            .conn_map
            .read()
            .get(&1)
            .unwrap()
            .version
            .get();

        assert!(route.withdraw_self_conn_info().await);
        {
            let conn_map = route.service_impl.synced_route_info.conn_map.read();
            let withdrawn = conn_map.get(&1).unwrap();
            assert!(withdrawn.connected_peers.is_empty());
            assert!(withdrawn.version.get() > previous_version);
        }

        let local_snapshot = route.service_impl.local_route_snapshot();
        assert_eq!(
            local_snapshot
                .conn_map
                .iter()
                .find(|row| row.peer_id == 1)
                .unwrap()
                .connected_peers,
            BTreeSet::from([2])
        );

        route.service_impl.mark_interface_peers_dirty();
        assert!(!route.service_impl.update_my_conn_info().await);
        assert!(
            route
                .service_impl
                .synced_route_info
                .get_connected_peers::<BTreeSet<_>>(1)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn empty_self_conn_info_round_trips_through_list_and_bitmap() {
        let source = test_service_impl(1);
        *source.interface.lock().await = Some(Box::new(CountingInterface {
            my_peer_id: 1,
            peers: Arc::new(Mutex::new(vec![2])),
            peer_identity_types: Arc::new(Mutex::new(HashMap::from([(
                2,
                Some(PeerIdentityType::Admin),
            )]))),
            list_peers_calls: Arc::new(AtomicU32::new(0)),
            get_peer_identity_type_calls: Arc::new(AtomicU32::new(0)),
        }));
        assert!(source.update_my_infos().await);
        source
            .self_conn_info_withdrawn
            .store(true, Ordering::Release);
        source.mark_interface_peers_dirty();
        assert!(source.update_my_infos().await);

        let session = SyncRouteSession::new(1, 2);
        let mut estimated_size = 0;
        let peer_list = source
            .build_conn_peer_list(&session, &mut estimated_size)
            .expect("withdrawn row should remain in the peer list");
        let listed = peer_list
            .peer_conn_infos
            .iter()
            .find(|info| info.peer_id.is_some_and(|id| id.peer_id == 1))
            .expect("peer list should carry the withdrawn self row");
        assert!(listed.connected_peer_ids.is_empty());

        let list_receiver = test_service_impl(2);
        install_conn_row(&list_receiver, 1, [2]);
        list_receiver
            .synced_route_info
            .update_conn_info_with_list(&peer_list);
        assert!(
            list_receiver
                .synced_route_info
                .get_connected_peers::<BTreeSet<_>>(1)
                .unwrap()
                .is_empty()
        );

        let bitmap = source.build_conn_bitmap();
        let self_index = bitmap
            .peer_ids
            .iter()
            .position(|id| id.peer_id == 1)
            .expect("bitmap should carry the withdrawn self row");
        assert!(bitmap.get_connected_peers(self_index).is_empty());

        let bitmap_receiver = test_service_impl(2);
        install_conn_row(&bitmap_receiver, 1, [2]);
        bitmap_receiver
            .synced_route_info
            .update_conn_info_with_bitmap(&bitmap);
        assert!(
            bitmap_receiver
                .synced_route_info
                .get_connected_peers::<BTreeSet<_>>(1)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn periodic_requery_without_peer_change_keeps_route_version_stable() {
        let service_impl = test_peer_relay_service_impl(1);
        let list_peers_calls = Arc::new(AtomicU32::new(0));
        *service_impl.interface.lock().await = Some(Box::new(PeriodicRequeryInterface {
            peers: vec![2],
            list_peers_calls: list_peers_calls.clone(),
        }));

        assert!(service_impl.update_my_conn_info().await);
        let route_version = service_impl.synced_route_info.version.get();

        assert!(!service_impl.update_my_conn_info().await);
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 2);
        assert_eq!(service_impl.synced_route_info.version.get(), route_version);
    }

    #[tokio::test]
    async fn enabling_peer_relay_refreshes_authenticated_interface_metadata() {
        let context = Arc::new(TogglePeerRelayContext::default());
        let service_impl = PeerRouteServiceImpl::new(1, context.clone());
        let peer_identity_types = Arc::new(Mutex::new(HashMap::from([
            (2, Some(PeerIdentityType::Credential)),
            (3, Some(PeerIdentityType::Credential)),
        ])));
        let list_peers_calls = Arc::new(AtomicU32::new(0));
        *service_impl.interface.lock().await = Some(Box::new(CountingInterface {
            my_peer_id: 1,
            peers: Arc::new(Mutex::new(vec![2, 3])),
            peer_identity_types,
            list_peers_calls: list_peers_calls.clone(),
            get_peer_identity_type_calls: Arc::new(AtomicU32::new(0)),
        }));
        install_peer_info(&service_impl, 2, vec![2; 32], false);
        install_credential_grant(&service_impl, vec![2; 32], true);
        install_conn_row(&service_impl, 2, [3]);

        assert!(service_impl.update_my_conn_info().await);
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            service_impl
                .synced_route_info
                .get_connected_peers::<BTreeSet<_>>(1),
            Some(BTreeSet::from([2, 3]))
        );

        context.enabled.store(true, Ordering::Relaxed);

        assert!(service_impl.update_my_conn_info().await);
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 2);
        assert_eq!(
            service_impl
                .synced_route_info
                .get_connected_peers::<BTreeSet<_>>(1),
            Some(BTreeSet::from([2]))
        );
    }

    #[tokio::test]
    async fn get_peer_identity_type_reuses_snapshot_until_topology_changes() {
        let service_impl = test_service_impl(1);
        let peers = Arc::new(Mutex::new(vec![2, 3]));
        let peer_identity_types = Arc::new(Mutex::new(HashMap::from([
            (2, Some(PeerIdentityType::Credential)),
            (3, Some(PeerIdentityType::Admin)),
            (4, Some(PeerIdentityType::Admin)),
        ])));
        let list_peers_calls = Arc::new(AtomicU32::new(0));
        let get_peer_identity_type_calls = Arc::new(AtomicU32::new(0));
        *service_impl.interface.lock().await = Some(Box::new(CountingInterface {
            my_peer_id: 1,
            peers: peers.clone(),
            peer_identity_types: peer_identity_types.clone(),
            list_peers_calls: list_peers_calls.clone(),
            get_peer_identity_type_calls: get_peer_identity_type_calls.clone(),
        }));

        assert_eq!(
            service_impl.get_peer_identity_type_from_interface(2).await,
            Some(PeerIdentityType::Credential)
        );
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 1);
        assert_eq!(get_peer_identity_type_calls.load(Ordering::Relaxed), 2);

        assert_eq!(
            service_impl.get_peer_identity_type_from_interface(2).await,
            Some(PeerIdentityType::Credential)
        );
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 1);
        assert_eq!(get_peer_identity_type_calls.load(Ordering::Relaxed), 2);

        *peers.lock() = vec![2, 4];
        service_impl.handle_peer_context_event(&PeerContextEvent::PeerConnRemoved);

        assert_eq!(
            service_impl.get_peer_identity_type_from_interface(4).await,
            Some(PeerIdentityType::Admin)
        );
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 2);
        assert_eq!(get_peer_identity_type_calls.load(Ordering::Relaxed), 4);

        assert_eq!(
            service_impl.get_peer_identity_type_from_interface(4).await,
            Some(PeerIdentityType::Admin)
        );
        assert_eq!(list_peers_calls.load(Ordering::Relaxed), 2);
        assert_eq!(get_peer_identity_type_calls.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn missing_peer_resync_recovers_expired_multihop_route() {
        for use_bitmap in [false, true] {
            // B(1) -- C(2) -- A(3) -- D(4). Only B expires A's old metadata.
            let (receiver, _peer_rpc) =
                test_route_with_admin_peer(Arc::new(NoopPeerContext::default())).await;
            let service = &receiver.service_impl;
            service.update_my_infos().await;
            service.get_or_create_session(2);
            let sender = test_service_impl(2);
            let old = SystemTime::now() - Duration::from_secs(120);
            for peer_id in 1..=4 {
                install_peer_info(&sender, peer_id, Vec::new(), false);
                if peer_id != 1 {
                    install_peer_info(service, peer_id, Vec::new(), false);
                }
            }
            for (_, info) in sender.synced_route_info.peer_infos.write().iter_mut() {
                info.last_update = Some(old.into());
                info.feature_flag.as_mut().unwrap().support_conn_list_sync = true;
            }
            for (peer_id, info) in service.synced_route_info.peer_infos.write().iter_mut() {
                info.last_update = Some(
                    if *peer_id == 3 {
                        old
                    } else {
                        SystemTime::now()
                    }
                    .into(),
                );
            }
            for (peer_id, neighbors) in
                [(1, vec![2]), (2, vec![1, 3]), (3, vec![2, 4]), (4, vec![3])]
            {
                install_conn_row(&sender, peer_id, neighbors.clone());
                install_conn_row(service, peer_id, neighbors);
            }
            install_conn_row(service, 2, [1]);
            sender
                .synced_route_info
                .conn_map
                .read()
                .get(&2)
                .unwrap()
                .version
                .set_if_larger(2);
            service.update_route_table_and_cached_local_conn_bitmap();
            assert!(!service.route_table.topology_peer_reachable(3));
            service.clear_expired_peer().await;
            assert!(service.synced_route_info.peer_infos.read().contains_key(&3));
            service.unreachable_since.lock().get_mut(&3).unwrap().1 =
                Instant::now() - REMOVE_UNREACHABLE_PEER_INFO_AFTER;
            service.clear_expired_peer().await;
            assert!(!service.synced_route_info.peer_infos.read().contains_key(&3));

            sender.synced_route_info.version.inc();
            sender.update_route_table_and_cached_local_conn_bitmap();
            let session = sender.get_or_create_session(1);
            let infos: Vec<_> = sender
                .synced_route_info
                .peer_infos
                .read()
                .values()
                .cloned()
                .collect();
            session.update_dst_saved_peer_info_version(&infos, 1);
            session.update_dst_saved_conn_info_version(&sender.build_conn_bitmap().into(), 1);
            let cursor = SystemTime::now();
            session.update_last_sync_succ_timestamp(cursor);
            assert!(sender.build_route_info(&session).is_none());

            let conn_info = if use_bitmap {
                sender.build_conn_bitmap().into()
            } else {
                RouteConnPeerList {
                    peer_conn_infos: vec![PeerConnInfo {
                        peer_id: Some(PeerIdVersion {
                            boot_epoch: 0,
                            peer_id: 2,
                            version: 2,
                        }),
                        connected_peer_ids: vec![1, 3],
                    }],
                }
                .into()
            };
            let response = receiver
                .session_mgr
                .do_sync_route_info(
                    2,
                    10,
                    true,
                    None,
                    None,
                    Some(conn_info),
                    None,
                    Vec::new(),
                    Vec::new(),
                    None,
                )
                .await
                .unwrap();
            assert_eq!(response.missing_peer_ids, vec![3]);
            assert!(!service.route_table.topology_peer_reachable(4));

            // Lose the first response. A retry/keepalive without topology still
            // reports the missing peer; no periodic full topology scan is needed.
            let response = receiver
                .session_mgr
                .do_sync_route_info(
                    2,
                    10,
                    true,
                    None,
                    None,
                    None,
                    None,
                    Vec::new(),
                    Vec::new(),
                    None,
                )
                .await
                .unwrap();
            assert_eq!(response.missing_peer_ids, vec![3]);
            sender.request_missing_peer_infos(&session, &response);
            // A real response also carries the receiver's GC withdrawal.
            // Applying it must not erase the very rows requested for repair.
            assert!(!response.withdrawn_peer_infos.is_empty());
            assert!(!sender.apply_remote_withdrawals(&response.withdrawn_peer_infos));
            assert_eq!(session.last_sync_succ_timestamp.load(), Some(cursor));
            assert!(session.check_saved_peer_info_update_to_date(4, 1));

            let (infos, conn_info, foreign) = sender.build_sync_request(&session, 1);
            let infos = infos.unwrap();
            assert_eq!(infos.iter().map(|p| p.peer_id).collect::<Vec<_>>(), vec![3]);
            assert!(foreign.is_none());
            if use_bitmap {
                assert!(conn_info.is_none());
            } else {
                let Some(ConnInfo::ConnPeerList(list)) = &conn_info else {
                    panic!("a single missing row should use the smaller incremental list");
                };
                assert_eq!(list.peer_conn_infos.len(), 1);
                assert_eq!(list.peer_conn_infos[0].peer_id.unwrap().peer_id, 3);
                assert_eq!(list.peer_conn_infos[0].connected_peer_ids, vec![2, 4]);
            }

            // A failed supplement must remain eligible despite the old timestamp.
            assert_eq!(sender.build_route_info(&session).unwrap(), infos);
            assert_eq!(sender.build_conn_info(&session, 1), conn_info);

            // Metadata alone is insufficient when the connection row was also lost.
            let response = receiver
                .session_mgr
                .do_sync_route_info(
                    2,
                    10,
                    true,
                    Some(infos.clone()),
                    Some(infos.iter().map(raw_route_peer_info).collect()),
                    None,
                    None,
                    Vec::new(),
                    Vec::new(),
                    None,
                )
                .await
                .unwrap();
            assert!(response.missing_peer_ids.is_empty());
            assert_eq!(
                response.missing_conn_peer_ids,
                if use_bitmap { vec![] } else { vec![3] }
            );
            session.update_dst_saved_peer_info_version(&infos, 1);
            sender.request_missing_peer_infos(&session, &response);
            assert!(sender.build_route_info(&session).is_none());
            if !use_bitmap {
                assert!(!service.route_table.topology_peer_reachable(4));
            }
            let response = receiver
                .session_mgr
                .do_sync_route_info(
                    2,
                    10,
                    true,
                    None,
                    None,
                    conn_info.clone(),
                    None,
                    Vec::new(),
                    Vec::new(),
                    None,
                )
                .await
                .unwrap();
            assert!(response.missing_peer_ids.is_empty());
            assert!(response.missing_conn_peer_ids.is_empty());
            assert!(service.route_table.topology_peer_reachable(4));
            assert_eq!(
                service
                    .synced_route_info
                    .get_peer_info_version_with_default(3),
                1
            );

            session.update_dst_saved_peer_info_version(&infos, 1);
            if let Some(conn_info) = &conn_info {
                session.update_dst_saved_conn_info_version(conn_info, 1);
            }
            sender.request_missing_peer_infos(&session, &response);
            assert!(sender.build_route_info(&session).is_none());
            assert!(sender.build_conn_info(&session, 1).is_none());
            receiver.stop().await;
        }
    }

    #[test]
    fn missing_peer_resync_discards_collected_and_rejected_peers() {
        let service = test_service_impl(1);
        let session = SyncRouteSession::new(1, 2);
        let conn_info: ConnInfo = RouteConnPeerList {
            peer_conn_infos: vec![PeerConnInfo {
                peer_id: Some(PeerIdVersion {
                    boot_epoch: 0,
                    peer_id: 2,
                    version: 1,
                }),
                connected_peer_ids: vec![1, 3, 4],
            }],
        }
        .into();
        service.synced_route_info.update_conn_info(&conn_info);
        assert_eq!(
            service.collect_missing_peer_ids(&session, Some(&conn_info), false, &[4]),
            (vec![2, 3], vec![3])
        );
        service.synced_route_info.remove_peer(3);
        assert_eq!(
            service.collect_missing_peer_ids(&session, None, false, &[]),
            (vec![2], vec![])
        );
        // A credential peer cannot supply metadata for other nodes.
        assert_eq!(
            service.collect_missing_peer_ids(&session, Some(&conn_info), true, &[]),
            (vec![2], vec![])
        );
        session.update_remote_state_locked(123, true);
        assert!(session.missing_peer_ids.lock().is_empty());
    }

    #[test]
    fn missing_peer_resync_does_not_repeat_metadata_for_absent_connection_rows() {
        let service = test_service_impl(1);
        for peer_id in 1..=3 {
            install_peer_info(&service, peer_id, Vec::new(), false);
        }
        install_conn_row(&service, 1, [2]);
        let conn_info: ConnInfo = RouteConnPeerList {
            peer_conn_infos: vec![PeerConnInfo {
                peer_id: Some(PeerIdVersion {
                    boot_epoch: 0,
                    peer_id: 2,
                    version: 1,
                }),
                connected_peer_ids: vec![1, 3],
            }],
        }
        .into();
        service.synced_route_info.update_conn_info(&conn_info);
        service.update_route_table();
        let session = SyncRouteSession::new(1, 2);
        let (missing_peer_ids, missing_conn_peer_ids) =
            service.collect_missing_peer_ids(&session, Some(&conn_info), false, &[]);
        assert!(missing_peer_ids.is_empty());
        assert_eq!(missing_conn_peer_ids, vec![3]);

        let sender_session = SyncRouteSession::new(1, 2);
        let infos = service.build_route_info(&sender_session).unwrap();
        sender_session.update_dst_saved_peer_info_version(&infos, 2);
        service.request_missing_peer_infos(
            &sender_session,
            &SyncRouteInfoResponse {
                missing_peer_ids,
                missing_conn_peer_ids,
                ..Default::default()
            },
        );
        assert!(service.build_route_info(&sender_session).is_none());
        assert!(
            sender_session
                .unreachable_peers_for_conn_info
                .lock()
                .is_empty()
        );

        // Credential endpoints without relay permission never publish a row.
        service
            .synced_route_info
            .peer_infos
            .write()
            .get_mut(&3)
            .unwrap()
            .feature_flag
            .as_mut()
            .unwrap()
            .is_credential_peer = true;
        assert_eq!(
            service.collect_missing_peer_ids(&session, None, false, &[]),
            (vec![], vec![])
        );
        // A credential allowed to relay still needs its outgoing connections.
        service
            .synced_route_info
            .peer_infos
            .write()
            .get_mut(&3)
            .unwrap()
            .noise_static_pubkey = vec![3; 32];
        install_credential_grant(&service, vec![3; 32], true);
        assert_eq!(
            service.collect_missing_peer_ids(&session, Some(&conn_info), false, &[]),
            (vec![], vec![3])
        );
    }

    #[test]
    fn missing_peer_resync_deduplicates_new_versions_and_waits_for_reachability() {
        let service = test_service_impl(1);
        for peer_id in 1..=3 {
            install_peer_info(&service, peer_id, Vec::new(), false);
        }
        install_conn_row(&service, 1, [2]);
        install_conn_row(&service, 2, [1]);
        install_conn_row(&service, 3, [2]);
        service.update_route_table_and_cached_local_conn_bitmap();
        let session = SyncRouteSession::new(1, 2);
        service.request_missing_peer_infos(
            &session,
            &SyncRouteInfoResponse {
                missing_peer_ids: vec![3, 3, 99, 2],
                missing_conn_peer_ids: vec![3, 3, 99, 2],
                ..Default::default()
            },
        );
        assert_eq!(session.unreachable_peers_for_peer_info.lock().len(), 1);
        assert!(
            !service
                .build_route_info(&session)
                .unwrap()
                .iter()
                .any(|p| p.peer_id == 3)
        );
        install_conn_row(&service, 2, [1, 3]);
        service.update_route_table_and_cached_local_conn_bitmap();
        let infos = service.build_route_info(&session).unwrap();
        assert_eq!(infos.iter().filter(|p| p.peer_id == 3).count(), 1);
        let list = service.build_conn_peer_list(&session, &mut 0).unwrap();
        assert_eq!(
            list.peer_conn_infos
                .iter()
                .filter(|p| p.peer_id.unwrap().peer_id == 3)
                .count(),
            1
        );
    }

    #[test]
    fn stopped_sync_clears_matching_remote_initiator() {
        let session = SyncRouteSession::new(1, 2);
        let _session_lock = session.lock.lock();
        session.update_remote_state_locked(10, true);

        assert!(session.clear_dst_initiator_if_session_unchanged_locked(10));
        assert!(!session.dst_is_initiator.load(Ordering::Relaxed));
    }

    #[test]
    fn stopped_sync_preserves_newer_remote_initiator() {
        let session = SyncRouteSession::new(1, 2);
        let _session_lock = session.lock.lock();
        session.update_remote_state_locked(10, true);

        session.update_remote_state_locked(11, true);

        assert!(!session.clear_dst_initiator_if_session_unchanged_locked(10));
        assert!(session.dst_is_initiator.load(Ordering::Relaxed));
    }

    #[test]
    fn remote_state_change_invalidates_outbound_snapshot() {
        let service_impl = Arc::new(test_service_impl(1));
        let session = service_impl.get_or_create_session(2);
        let _session_lock = session.lock.lock();
        session.update_remote_state_locked(10, false);
        let snapshot = session.request_snapshot_locked();

        assert!(session.admit_inbound_locked(20, true));
        assert!(!service_impl.sync_request_is_current_locked(2, &session, snapshot));
        assert_eq!(session.dst_session_id.load(Ordering::Relaxed), 20);
        assert!(session.dst_is_initiator.load(Ordering::Relaxed));
        assert_eq!(session.rpc_tx_count.load(Ordering::Relaxed), 0);
        assert!(session.dst_saved_peer_info_versions.is_empty());
    }

    #[test]
    fn replaced_session_invalidates_outbound_snapshot() {
        let service_impl = Arc::new(test_service_impl(1));
        let old_session = service_impl.get_or_create_session(2);
        let snapshot = {
            let _session_lock = old_session.lock.lock();
            old_session.request_snapshot_locked()
        };

        service_impl.remove_session(2);
        let new_session = service_impl.get_or_create_session(2);
        let _old_session_lock = old_session.lock.lock();

        assert!(!Arc::ptr_eq(&old_session, &new_session));
        assert!(!service_impl.sync_request_is_current_locked(2, &old_session, snapshot));
    }

    #[test]
    fn active_remote_initiator_rejects_different_generation() {
        let session = SyncRouteSession::new(1, 2);
        {
            let _session_lock = session.lock.lock();
            assert!(session.admit_inbound_locked(20, true));
            assert!(!session.admit_inbound_locked(10, true));
            assert_eq!(session.dst_session_id.load(Ordering::Relaxed), 20);
        }

        session
            .last_contact_instant
            .store(Instant::now() - INITIATOR_SESSION_LIVENESS_TIMEOUT - Duration::from_secs(1));
        assert!(session.clear_stale_dst_initiator());

        let _session_lock = session.lock.lock();
        assert!(session.admit_inbound_locked(10, true));
        assert_eq!(session.dst_session_id.load(Ordering::Relaxed), 10);
    }

    #[test]
    fn local_initiator_accepts_initial_responder_generation() {
        let session = SyncRouteSession::new(1, 2);
        session.update_initiator_flag(true);

        let _session_lock = session.lock.lock();
        assert!(session.admit_inbound_locked(20, false));
        assert_eq!(session.dst_session_id.load(Ordering::Relaxed), 20);
        assert!(!session.dst_is_initiator.load(Ordering::Relaxed));
    }

    #[test]
    fn stale_responder_session_clears_initiator_after_liveness_timeout() {
        let session = SyncRouteSession::new(1, 2);
        {
            let _session_lock = session.lock.lock();
            session.update_remote_state_locked(10, true);
        }
        session
            .last_contact_instant
            .store(Instant::now() - INITIATOR_SESSION_LIVENESS_TIMEOUT - Duration::from_secs(1));

        assert!(session.clear_stale_dst_initiator());
        assert!(!session.dst_is_initiator.load(Ordering::Relaxed));
    }

    #[test]
    fn healthy_responder_session_keeps_initiator() {
        let session = SyncRouteSession::new(1, 2);
        {
            let _session_lock = session.lock.lock();
            session.update_remote_state_locked(10, true);
        }

        assert!(!session.clear_stale_dst_initiator());
        assert!(session.dst_is_initiator.load(Ordering::Relaxed));
    }

    #[test]
    fn initiator_session_ignores_liveness_timeout() {
        let session = SyncRouteSession::new(1, 2);
        session.update_initiator_flag(true);
        {
            let _session_lock = session.lock.lock();
            session.update_remote_state_locked(10, true);
        }
        session
            .last_contact_instant
            .store(Instant::now() - INITIATOR_SESSION_LIVENESS_TIMEOUT - Duration::from_secs(1));

        assert!(!session.clear_stale_dst_initiator());
        assert!(session.dst_is_initiator.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn initiator_sync_creates_session_and_marks_contact() {
        let peer_rpc = Arc::new(PeerRpcManager::new(TestPeerRpcTransport));
        let route = PeerRoute::new(
            1,
            Arc::new(NoopPeerContext::default()),
            Arc::new(TestPublicIpv6Runtime),
            peer_rpc,
        );
        let peers = Arc::new(Mutex::new(vec![2]));
        *route.service_impl.interface.lock().await = Some(Box::new(CountingInterface {
            my_peer_id: 1,
            peers,
            peer_identity_types: Arc::new(Mutex::new(HashMap::from([(
                2,
                Some(PeerIdentityType::Admin),
            )]))),
            list_peers_calls: Arc::new(AtomicU32::new(0)),
            get_peer_identity_type_calls: Arc::new(AtomicU32::new(0)),
        }));

        route
            .session_mgr
            .do_sync_route_info(
                2,
                1,
                true,
                None,
                None,
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
            .expect("initiator sync should succeed");

        let session = route
            .service_impl
            .get_session(2)
            .expect("initiator sync should create the session");
        assert!(session.dst_is_initiator.load(Ordering::Relaxed));
        assert!(
            session.last_contact_instant.load().elapsed() < Duration::from_secs(5),
            "inbound sync should refresh the liveness timestamp"
        );

        route.stop().await;
        assert!(route.service_impl.sessions.is_empty());
        assert_eq!(route.task_count(), 0);
    }

    #[tokio::test]
    async fn stale_non_initiator_sync_does_not_create_session() {
        let peer_rpc = Arc::new(PeerRpcManager::new(TestPeerRpcTransport));
        let route = PeerRoute::new(
            1,
            Arc::new(NoopPeerContext::default()),
            Arc::new(TestPublicIpv6Runtime),
            peer_rpc,
        );
        let peers = Arc::new(Mutex::new(vec![2]));
        *route.service_impl.interface.lock().await = Some(Box::new(CountingInterface {
            my_peer_id: 1,
            peers,
            peer_identity_types: Arc::new(Mutex::new(HashMap::from([(
                2,
                Some(PeerIdentityType::Admin),
            )]))),
            list_peers_calls: Arc::new(AtomicU32::new(0)),
            get_peer_identity_type_calls: Arc::new(AtomicU32::new(0)),
        }));

        let result = route
            .session_mgr
            .do_sync_route_info(
                2,
                1,
                false,
                None,
                None,
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
            )
            .await;

        assert!(matches!(result, Err(Error::Stopped)));
        assert!(route.service_impl.sessions.is_empty());
        assert_eq!(route.task_count(), 0);
    }

    #[tokio::test]
    async fn stale_non_initiator_sync_preserves_newer_session_generation() {
        let (route, _peer_rpc) =
            test_route_with_admin_peer(Arc::new(NoopPeerContext::default())).await;
        let session = route.service_impl.get_or_create_session(2);

        route
            .session_mgr
            .do_sync_route_info(
                2,
                22,
                true,
                None,
                None,
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
            .expect("new initiator generation should be accepted");
        let contact = session.last_contact_instant.load();
        let rx_count = session.rpc_rx_count.load(Ordering::Relaxed);

        install_peer_info(&route.service_impl, 4, Vec::new(), false);
        let stale_peer_info = RoutePeerInfo {
            peer_id: 3,
            version: 1,
            ..Default::default()
        };
        let result = route
            .session_mgr
            .do_sync_route_info(
                2,
                11,
                false,
                Some(vec![stale_peer_info.clone()]),
                Some(vec![raw_route_peer_info(&stale_peer_info)]),
                None,
                None,
                vec![WithdrawnPeerInfo {
                    remaining_secs: 0,
                    boot_epoch: 0,
                    peer_id: 4,
                    peer_info_version: 1,
                    conn_info_version: 1,
                    by_origin: true,
                }],
                Vec::new(),
                None,
            )
            .await;

        assert!(matches!(result, Err(Error::Stopped)));
        let synced = &route.service_impl.synced_route_info;
        assert!(synced.peer_infos.read().contains_key(&4));
        assert!(synced.list_withdrawn_peer_infos().is_empty());
        assert_eq!(session.dst_session_id.load(Ordering::Relaxed), 22);
        assert!(session.dst_is_initiator.load(Ordering::Relaxed));
        assert_eq!(session.last_contact_instant.load(), contact);
        assert_eq!(session.rpc_rx_count.load(Ordering::Relaxed), rx_count);
        assert!(
            !route
                .service_impl
                .synced_route_info
                .peer_infos
                .read()
                .contains_key(&3)
        );

        route.stop().await;
    }

    #[tokio::test]
    async fn stale_peer_info_does_not_restore_removed_acl_group() {
        let context = Arc::new(NoopPeerContext::new(CoreNetworkIdentity::new_credential(
            "default".to_owned(),
        )));
        let (route, _peer_rpc) = test_route_with_admin_peer(context).await;
        route.service_impl.get_or_create_session(2);

        let peer_info = |version, groups| RoutePeerInfo {
            peer_id: 3,
            peer_route_id: 30,
            version,
            groups,
            ..Default::default()
        };
        let sync_peer_info = |info: RoutePeerInfo| {
            let raw = raw_route_peer_info(&info);
            (Some(vec![info]), Some(vec![raw]))
        };

        let v1 = peer_info(
            1,
            vec![PeerGroupInfo {
                group_name: "legacy".to_owned(),
                group_proof: Vec::new(),
            }],
        );
        let (peer_infos, raw_peer_infos) = sync_peer_info(v1.clone());
        route
            .session_mgr
            .do_sync_route_info(
                2,
                22,
                true,
                peer_infos,
                raw_peer_infos,
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
            .expect("v1 peer info should be accepted");
        assert_eq!(route.service_impl.get_peer_groups(3).as_ref(), &["legacy"]);

        let v2 = peer_info(2, Vec::new());
        let (peer_infos, raw_peer_infos) = sync_peer_info(v2);
        route
            .session_mgr
            .do_sync_route_info(
                2,
                22,
                true,
                peer_infos,
                raw_peer_infos,
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
            .expect("v2 peer info should be accepted");
        assert!(route.service_impl.get_peer_groups(3).is_empty());

        let (peer_infos, raw_peer_infos) = sync_peer_info(v1);
        route
            .session_mgr
            .do_sync_route_info(
                2,
                22,
                true,
                peer_infos,
                raw_peer_infos,
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
            .expect("stale peer info should be ignored");

        assert_eq!(
            route
                .service_impl
                .synced_route_info
                .peer_infos
                .read()
                .get(&3)
                .expect("peer info should remain present")
                .version,
            2
        );
        assert!(route.service_impl.get_peer_groups(3).is_empty());

        route.stop().await;
    }

    #[test]
    fn credential_group_refresh_does_not_restore_removed_proof_group() {
        let service_impl = Arc::new(test_service_impl(1));
        let mut peer_infos = OrderedHashMap::new();
        peer_infos.insert(
            3,
            RoutePeerInfo {
                peer_id: 3,
                version: 3,
                noise_static_pubkey: vec![3; 32],
                ..Default::default()
            },
        );
        let all_trusted = HashMap::from([(
            vec![3; 32],
            TrustedCredentialPubkey {
                groups: vec!["credential".to_owned()],
                ..Default::default()
            },
        )]);

        let group_trust_lock = service_impl
            .synced_route_info
            .group_trust_update_lock
            .lock();
        service_impl
            .synced_route_info
            .set_peer_groups_locked(3, HashMap::from([("legacy".to_owned(), vec![1])]));

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let credential_refresh = std::thread::spawn({
            let service_impl = service_impl.clone();
            move || {
                started_tx.send(()).unwrap();
                service_impl
                    .synced_route_info
                    .update_credential_groups(&peer_infos, &all_trusted);
            }
        });
        started_rx.recv().unwrap();

        service_impl
            .synced_route_info
            .set_peer_groups_locked(3, HashMap::new());
        drop(group_trust_lock);
        credential_refresh.join().unwrap();

        assert_eq!(
            service_impl
                .synced_route_info
                .group_trust_map
                .get(&3)
                .as_deref(),
            Some(&HashMap::from([("credential".to_owned(), Vec::new())]))
        );
    }

    #[tokio::test]
    async fn stop_waits_for_in_flight_route_sync_before_draining_sessions() {
        let peer_rpc = Arc::new(PeerRpcManager::new(TestPeerRpcTransport));
        let route = PeerRoute::new(
            1,
            Arc::new(NoopPeerContext::default()),
            Arc::new(TestPublicIpv6Runtime),
            peer_rpc,
        );
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *route.service_impl.interface.lock().await = Some(Box::new(BlockingInterface {
            entered: entered.clone(),
            release: release.clone(),
        }));

        let sync_task = tokio::spawn({
            let session_mgr = route.session_mgr.clone();
            async move {
                session_mgr
                    .do_sync_route_info(
                        2,
                        1,
                        true,
                        None,
                        None,
                        None,
                        None,
                        Vec::new(),
                        Vec::new(),
                        None,
                    )
                    .await
            }
        });
        crate::foundation::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .expect("route sync did not enter the interface call");

        let stop_task = tokio::spawn({
            let route = route.clone();
            async move { route.stop().await }
        });
        crate::foundation::time::timeout(Duration::from_secs(1), async {
            while !route.service_impl.stopped.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("route did not enter the stopped state");

        assert!(!stop_task.is_finished());
        assert!(matches!(
            route.session_mgr.get_or_start_session(3),
            Err(Error::Stopped)
        ));

        release.notify_one();
        sync_task
            .await
            .expect("route sync task panicked")
            .expect("in-flight route sync failed");
        crate::foundation::time::timeout(Duration::from_secs(1), stop_task)
            .await
            .expect("route stop did not finish")
            .expect("route stop task panicked");

        assert!(route.service_impl.sessions.is_empty());
        assert_eq!(route.task_count(), 0);
    }

    #[test]
    fn min_latency_switches_between_direct_and_relay_on_rtt_change() {
        struct Rtt(i32);
        impl RouteCostCalculatorInterface for Rtt {
            fn link_latency_ms(&self, a: PeerId, b: PeerId) -> i32 {
                if a.min(b) == 1 && a.max(b) == 3 {
                    self.0
                } else {
                    5
                }
            }
        }
        let mut snapshot = OspfRouteSnapshot {
            peer_infos: vec![peer(1), peer(2), peer(3)],
            conn_map: vec![
                connected(1, [2, 3]),
                connected(2, [1, 3]),
                connected(3, [1, 2]),
            ],
            suppressed_peer_ids: BTreeSet::new(),
            version: 1,
        };
        let table = OspfRouteTable::new();
        let update = |snapshot: &mut OspfRouteSnapshot, direct| {
            table.build_from_snapshot(1, snapshot, Some(RouteCostMode::MinLatency), &Rtt(direct));
            snapshot.version += 1;
            let route = table.get_next_hop(3).unwrap();
            (route.next_hop_peer_id, route.path_len, route.path_latency)
        };
        assert_eq!(update(&mut snapshot, 9), (3, 1, 9));
        assert_eq!(update(&mut snapshot, 100), (3, 1, 100));
        assert_eq!(update(&mut snapshot, 9), (3, 1, 9));
        assert!(!table.pending_latency.contains_key(&3));
        assert_eq!(update(&mut snapshot, 11), (3, 1, 11));
        assert!(!table.pending_latency.contains_key(&3));
        assert_eq!(update(&mut snapshot, 14), (3, 1, 14));
        table.pending_latency.get_mut(&3).unwrap().since = Instant::now() - LATENCY_HOLD;
        assert_eq!(update(&mut snapshot, 14), (2, 2, 10));
        assert_eq!(update(&mut snapshot, 9), (2, 2, 10));
        snapshot.conn_map = vec![connected(1, [3]), connected(3, [1])];
        assert_eq!(update(&mut snapshot, 9), (3, 1, 9));
    }

    #[test]
    fn builds_next_hop_and_proxy_lookup_from_snapshot() {
        let mut remote_proxy_peer = peer(3);
        remote_proxy_peer
            .info
            .proxy_cidrs
            .push("10.10.0.0/16".into());

        let snapshot = OspfRouteSnapshot {
            peer_infos: vec![peer(1), peer(2), remote_proxy_peer],
            conn_map: vec![connected(1, [2]), connected(2, [1, 3]), connected(3, [2])],
            suppressed_peer_ids: BTreeSet::new(),
            version: 1,
        };

        let table = OspfRouteTable::new();
        table.build_from_snapshot(1, &snapshot, None, &DefaultRouteCostCalculator);

        let next_hop = table.get_next_hop(3).unwrap();
        assert_eq!(next_hop.next_hop_peer_id, 2);
        assert_eq!(next_hop.path_len, 2);
        assert_eq!(
            table.get_peer_id_for_proxy(&"10.10.1.1".parse::<IpAddr>().unwrap()),
            Some(3)
        );
    }

    #[tokio::test]
    async fn remote_gc_cannot_break_a_working_multihop_route() {
        let (route, _peer_rpc) =
            test_route_with_admin_peer(Arc::new(NoopPeerContext::default())).await;
        let service = &route.service_impl;
        service.update_my_infos().await;
        service.get_or_create_session(2);
        for (id, neighbors) in [(2, vec![1, 3]), (3, vec![2, 4]), (4, vec![3])] {
            install_peer_info(service, id, Vec::new(), false);
            install_conn_row(service, id, neighbors);
        }
        service.synced_route_info.version.inc();
        service.update_route_table_and_cached_local_conn_bitmap();
        assert!(service.route_table.topology_peer_reachable(4));

        // A remote observer lost sight of 3. Our own reciprocal path is intact.
        let response = route
            .session_mgr
            .do_sync_route_info(
                2,
                10,
                true,
                None,
                None,
                None,
                None,
                vec![WithdrawnPeerInfo {
                    remaining_secs: 0,
                    boot_epoch: 0,
                    peer_id: 3,
                    peer_info_version: 1,
                    conn_info_version: 1,
                    by_origin: false,
                }],
                Vec::new(),
                None,
            )
            .await
            .unwrap();
        assert!(service.route_table.topology_peer_reachable(4));
        assert!(response.withdrawn_peer_infos.is_empty());
        route.stop().await;
    }

    #[tokio::test]
    async fn live_origin_repairs_covered_versions_once_and_keeps_its_links() {
        let (route, _peer_rpc) =
            test_route_with_admin_peer(Arc::new(NoopPeerContext::default())).await;
        let service = &route.service_impl;
        service.update_my_infos().await;
        let synced = &service.synced_route_info;
        let floor = self_version_floor() + 5;
        let withdrawal = [WithdrawnPeerInfo {
            remaining_secs: 0,
            boot_epoch: 0,
            peer_id: 1,
            peer_info_version: floor,
            conn_info_version: floor,
            by_origin: true,
        }];
        assert!(service.apply_remote_withdrawals(&withdrawal));
        assert!(!service.apply_remote_withdrawals(&withdrawal));
        let info = synced.peer_infos.read().get(&1).unwrap().clone();
        assert!(info.version > floor);
        assert!(synced.conn_map.read().get(&1).unwrap().version.get() > floor);

        // An old process may still be reflected through a neighbour's bitmap.
        let mut stale = info.clone();
        stale.peer_route_id ^= 1;
        stale.version += 1;
        synced
            .update_peer_infos(
                1,
                service.my_peer_route_id,
                2,
                std::slice::from_ref(&stale),
                &[raw_route_peer_info(&stale)],
            )
            .unwrap();
        assert_eq!(synced.peer_infos.read().get(&1), Some(&info));
        assert!(!synced.update_conn_info_one_peer(
            &PeerIdVersion {
                boot_epoch: 0,
                peer_id: 1,
                version: Version::MAX
            },
            BTreeSet::new(),
        ));
        assert_eq!(synced.get_connected_peers::<Vec<_>>(1), Some(vec![2]));
        assert_eq!(
            SyncedRouteInfo::refresh_version(info.version, Some(Version::MAX)),
            None
        );

        service
            .self_conn_info_withdrawn
            .store(true, Ordering::Release);
        assert!(!service.apply_remote_withdrawals(&[WithdrawnPeerInfo {
            remaining_secs: 0,
            boot_epoch: 0,
            peer_info_version: info.version,
            ..withdrawal[0]
        }]));
        route.stop().await;
    }

    #[test]
    fn direct_reclaim_can_be_repeated_without_rejecting_the_batch() {
        let service = test_service_impl(1);
        let synced = &service.synced_route_info;
        let info = RoutePeerInfo {
            peer_id: 2,
            peer_route_id: 20,
            version: 100,
            ..Default::default()
        };
        synced.withdraw_peer_infos(
            1,
            &[WithdrawnPeerInfo {
                remaining_secs: 0,
                boot_epoch: 0,
                peer_id: 2,
                peer_info_version: 100,
                conn_info_version: 100,
                by_origin: false,
            }],
        );
        for _ in 0..2 {
            synced
                .update_peer_infos(
                    1,
                    1,
                    2,
                    std::slice::from_ref(&info),
                    &[raw_route_peer_info(&info)],
                )
                .unwrap();
        }
        assert_eq!(synced.get_peer_info_version_with_default(2), info.version);
    }

    #[test]
    fn origin_withdrawal_does_not_delete_a_newer_incarnation() {
        let service = test_service_impl(1);
        let synced = &service.synced_route_info;

        // Old incarnation of peer 3.
        synced.peer_infos.write().insert(
            3,
            RoutePeerInfo {
                peer_id: 3,
                version: 100,
                peer_route_id: 10,
                ..Default::default()
            },
        );
        synced.conn_map.write().insert(
            3,
            RouteConnInfo {
                boot_epoch: 0,
                connected_peers: BTreeSet::from([1]),
                version: 100.into(),
                last_update: SystemTime::now(),
            },
        );

        // Graceful stop: the old instance withdraws itself with by_origin=true.
        let withdrawal = WithdrawnPeerInfo {
            remaining_secs: 0,
            boot_epoch: 0,
            peer_id: 3,
            peer_info_version: 100,
            conn_info_version: 100,
            by_origin: true,
        };
        assert!(synced.withdraw_peer_infos(1, std::slice::from_ref(&withdrawal)));
        assert!(!synced.peer_infos.read().contains_key(&3));
        assert!(!synced.conn_map.read().contains_key(&3));

        // Restart: same (instance-derived) peer id, new route id and a version
        // above the tombstone floor. The old row is already gone, so
        // update_peer_infos cannot take the incarnation-change branch.
        let new_info = RoutePeerInfo {
            peer_id: 3,
            version: 200,
            peer_route_id: 20,
            ..Default::default()
        };
        synced
            .update_peer_infos(
                1,
                1,
                2,
                std::slice::from_ref(&new_info),
                &[raw_route_peer_info(&new_info)],
            )
            .unwrap();
        assert_eq!(
            synced.peer_infos.read().get(&3).map(|x| x.version),
            Some(200)
        );
        assert!(!synced.withdrawn_peer_infos.read().contains_key(&3));

        // The connection counter can coincide across a fast restart.
        install_conn_row(&service, 3, [1]);
        synced
            .conn_map
            .read()
            .get(&3)
            .unwrap()
            .version
            .set_if_larger(100);
        // The old origin tombstone keeps being relayed for its TTL. Replaying it
        // must not delete the newer incarnation, older copies stay guarded.
        assert!(!synced.withdraw_peer_infos(1, std::slice::from_ref(&withdrawal)));
        synced.cleanup_removed_peers(HashSet::from([3]));
        assert_eq!(synced.get_connected_peers::<Vec<_>>(3), Some(vec![1]));
        assert!(synced.raw_peer_infos.contains_key(&3));
        assert_eq!(
            synced.peer_infos.read().get(&3).map(|x| x.version),
            Some(200)
        );

        let stale = RoutePeerInfo {
            peer_id: 3,
            version: 150,
            peer_route_id: 30,
            ..Default::default()
        };
        synced
            .update_peer_infos(
                1,
                1,
                2,
                std::slice::from_ref(&stale),
                &[raw_route_peer_info(&stale)],
            )
            .unwrap();
        assert_eq!(
            synced.peer_infos.read().get(&3).map(|x| x.version),
            Some(200)
        );
        assert_eq!(synced.blocked_peer_info_floor(3, 99), Some(100));
    }
}
