use std::time::{Duration, SystemTime};
use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Context;
use arc_swap::ArcSwap;
use dashmap::DashMap;
use quanta::Instant;
use serde::{Deserialize, Serialize};
use tokio::sync::{
    Mutex,
    mpsc::{self, UnboundedReceiver, UnboundedSender},
};
use tokio::task::JoinSet;
use url::Url;

use crate::{
    config::{
        P2pPolicyFlags, PeerId, ProxyNetworkConfig,
        peers::{
            AclRuleConfig, HostRoutingPolicy, PeerGroupIdentity, PeerRuntimeConfig,
            PeerRuntimeSnapshot,
        },
        runtime::{CoreInstanceRuntimeConfig, CoreRuntimeConfigStore},
        toml::ManagedCredentialConfig,
    },
    events::CoreEventSink,
    foundation::task::ExternalTaskSignal,
    host::packet::{HostPacket, HostPacketSender},
    packet::{
        CompressorAlgo, PacketType, ZCPacket,
        compressor::{Compressor as _, DefaultCompressor},
    },
    proto::common::{Flags, PeerFeatureFlag, StunInfo, Url as ProtoUrl},
    proto::core_peer::peer::{ListPublicIpv6InfoResponse, PeerConnInfo, Route as CoreRoute},
    tunnel::{
        Tunnel,
        encrypt::{
            Encryptor, NullCipher, create_encryptor, derive_key_128, derive_key_256,
            validate_algorithm,
        },
    },
};

use super::{
    BoxNicPacketFilter, BoxPeerPacketFilter, PacketRecvChanReceiver, PeerConnectionOrigin,
    PeerPacketFilter, PeerPacketFilterResult, PeerPacketIngress,
    acl::AclFilter,
    conn::{
        peer_conn::{PeerConn, PeerConnId},
        peer_map::{PeerMap, direct_peer_info},
        peer_session::PeerSessionStore,
    },
    context::{
        ArcPeerContext, CorePeerContext, CorePeerContextAdapters, NetworkIdentity, PeerContext,
        PeerPacketPolicy, PeerStunInfoSource,
    },
    credential_manager::{CredentialManager, CredentialStorage},
    error::Error,
    foreign_network::client::ForeignNetworkClient,
    foreign_network::{ForeignNetworkEntryInfo, ForeignNetworkManager, ForeignNetworkRpcRegistrar},
    ip_hops,
    peer_center::instance::PeerCenterPeerManagerTrait,
    peer_rpc::{PeerRpcManager, PeerRpcManagerTransport},
    public_ipv6::{CorePublicIpv6Runtime, PublicIpv6Runtime},
    relay_peer_map::RelayPeerMap,
    route::{
        ArcRoute, DisabledRoute, ForeignNetworkRouteInfoMap, NextHopPolicy, Route, RouteInterface,
        peer_ospf_route::PeerRoute,
    },
    traffic_metrics::{
        InstanceLabelKind, LogicalTrafficMetrics, TrafficKind, TrafficMetricRecorder,
        route_peer_info_instance_id, traffic_kind,
    },
    util::shrink_dashmap,
};
use crate::foundation::stats::{CounterHandle, LabelSet, LabelType, MetricName, StatsManager};
use crate::proto::peer_rpc::{
    ForeignNetworkRouteInfoEntry, ForeignNetworkRouteInfoKey, GetIpListResponse, PeerIdentityType,
    PeerInfoForGlobalMap, RouteForeignNetworkInfos, RouteForeignNetworkSummary,
};

#[derive(Debug, Clone)]
pub struct PeerSnapshot {
    pub peer_id: PeerId,
    pub default_conn_id: Option<PeerConnId>,
    pub directly_connected_conns: Vec<PeerConnId>,
    pub conns: Vec<PeerConnInfo>,
}

#[derive(Debug, Clone)]
pub struct NodeSnapshot {
    pub peer_id: PeerId,
    pub ipv4_addr: Option<cidr::Ipv4Inet>,
    pub ipv6_addr: Option<cidr::Ipv6Inet>,
    pub proxy_networks: Vec<ProxyNetworkConfig>,
    pub hostname: String,
    pub stun_info: StunInfo,
    pub instance_id: uuid::Uuid,
    pub listeners: Vec<Url>,
    pub version: String,
    pub feature_flags: PeerFeatureFlag,
    pub ip_list: GetIpListResponse,
    pub public_ipv6_addr: Option<cidr::Ipv6Inet>,
    pub ipv6_public_addr_prefix: Option<cidr::Ipv6Inet>,
}

struct RpcTransport {
    my_peer_id: PeerId,
    peers: Weak<PeerMap>,

    packet_recv: Mutex<UnboundedReceiver<ZCPacket>>,
    peer_rpc_tspt_sender: UnboundedSender<ZCPacket>,

    encryptor: Arc<dyn Encryptor>,
    is_secure_mode_enabled: bool,
}

impl RpcTransport {
    pub fn new(
        my_peer_id: PeerId,
        peers: Weak<PeerMap>,
        encryptor: Arc<dyn Encryptor>,
        is_secure_mode_enabled: bool,
    ) -> Arc<Self> {
        let (peer_rpc_tspt_sender, peer_rpc_tspt_recv) = mpsc::unbounded_channel();
        Arc::new(Self {
            my_peer_id,
            peers,
            packet_recv: Mutex::new(peer_rpc_tspt_recv),
            peer_rpc_tspt_sender,
            encryptor,
            is_secure_mode_enabled,
        })
    }

    pub fn packet_sender(&self) -> UnboundedSender<ZCPacket> {
        self.peer_rpc_tspt_sender.clone()
    }
}

#[async_trait::async_trait]
impl PeerRpcManagerTransport for RpcTransport {
    fn my_peer_id(&self) -> PeerId {
        self.my_peer_id
    }

    async fn send(&self, mut msg: ZCPacket, dst_peer_id: PeerId) -> anyhow::Result<()> {
        let peers = self
            .peers
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("peer map is gone"))?;
        // NOTE: if route info is not exchanged, this will return None. treat it as public server.
        let is_dst_peer_public_server = peers
            .get_route_peer_info(dst_peer_id)
            .await
            .and_then(|x| x.feature_flag.map(|x| x.is_public_server))
            // if dst is directly connected, it's must not public server
            .unwrap_or(!peers.has_peer(dst_peer_id));
        if !is_dst_peer_public_server && !self.is_secure_mode_enabled {
            self.encryptor
                .encrypt(&mut msg)
                .with_context(|| "encrypt failed")?;
        }
        // send to self and this packet will be forwarded in peer_recv loop
        peers.send_msg_directly(msg, self.my_peer_id).await?;
        Ok(())
    }

    async fn recv(&self) -> anyhow::Result<ZCPacket> {
        if let Some(o) = self.packet_recv.lock().await.recv().await {
            Ok(o)
        } else {
            Err(anyhow::anyhow!("rpc transport is closed"))
        }
    }
}

/// Default data/control packet TTL in hops when the config leaves it unset.
pub(crate) const DEFAULT_PACKET_TTL: u8 = 16;

pub(crate) fn get_next_hop_policy(is_latency_first: bool) -> NextHopPolicy {
    if is_latency_first || crate::peers::link_policy::weighted_mode() {
        NextHopPolicy::LeastCost
    } else {
        NextHopPolicy::LeastHop
    }
}

fn random_peer_id() -> PeerId {
    loop {
        let peer_id = rand::random();
        if peer_id != 0 {
            return peer_id;
        }
    }
}

/// 1-in-64 sampler for rate-limited diagnostics on the packet paths. Exit-node
/// routing failures are otherwise invisible: every drop site on the way is
/// either silent or logs below the production log level.
static DIAG_SAMPLE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn diag_sample() -> bool {
    use std::sync::atomic::Ordering;
    DIAG_SAMPLE_COUNTER.fetch_add(1, Ordering::Relaxed) & 0x3F == 0
}

/// Peer id must stay stable for the lifetime of the process for a given
/// instance: console config patches rebuild the peer manager, and re-rolling
/// the id on every rebuild leaves the previous incarnation's route rows alive
/// in the network (same-instance zombie pairs observed in production with two
/// peer_ids sharing one instance_id). The id is additionally DERIVED from the
/// persisted instance id, so console-driven service restarts also keep the
/// node identity (router-id semantics): the previous incarnation's rows in
/// every peer's route table are refreshed by the same identity instead of
/// lingering as a zombie until the withdraw/TTL machinery reaps them. Only a
/// genuinely new config (new instance_id) or an explicit configured peer_id
/// produces a different identity.
fn stable_process_peer_id(instance_id: uuid::Uuid, configured: Option<PeerId>) -> PeerId {
    static REGISTRY: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, PeerId>>,
    > = std::sync::OnceLock::new();
    let registry = REGISTRY.get_or_init(|| {
        std::sync::Mutex::new(std::collections::HashMap::new())
    });
    let mut map = registry.lock().unwrap();
    *map.entry(instance_id).or_insert_with(|| {
        configured
            .filter(|id| *id != 0)
            .unwrap_or_else(|| derive_persistent_peer_id(instance_id))
    })
}

/// Deterministic peer id derived from the persisted instance id (FNV-1a 32
/// bit over the UUID bytes). Stable across process restarts so a restarted
/// node keeps its route identity instead of leaving its previous incarnation
/// behind as a zombie in every peer's route table.
fn derive_persistent_peer_id(instance_id: uuid::Uuid) -> PeerId {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in instance_id.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    if hash == 0 { 1 } else { hash }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteAlgoType {
    Ospf,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortablePeerManagerConfig {
    pub snapshot: PeerRuntimeSnapshot,
    pub route_algo: RouteAlgoType,
    pub exit_nodes: Vec<IpAddr>,
    /// Egress interface pin for core-originated outbound connections
    /// (SO_BINDTODEVICE). See crate::socket::set_outbound_interface.
    pub outbound_interface: Option<String>,
    /// Defaults inherited by peer contexts created for foreign networks.
    ///
    /// This is explicit because those contexts participate in the same
    /// handshake as the parent but do not inherit all parent policy flags.
    pub foreign_context_default_flags: Flags,
}

impl PortablePeerManagerConfig {
    pub fn new(mut runtime: PeerRuntimeConfig) -> Self {
        let policy = &runtime.core.peer_policy;
        let traffic = &runtime.core.traffic;
        let flags = Flags {
            enable_encryption: policy.encryption_required,
            encryption_algorithm: crate::config::EncryptionAlgorithm::default().to_string(),
            disable_p2p: !policy.p2p_enabled,
            relay_all_peer_rpc: policy.relay_peer_rpc,
            disable_relay_data: !policy.relay_data,
            latency_first: policy.latency_first,
            data_compress_algo: crate::proto::common::CompressionAlgoPb::None.into(),
            mtu: traffic.mtu.map(u32::from).unwrap_or_default(),
            instance_recv_bps_limit: traffic.instance_recv_bps_limit.unwrap_or_default(),
            foreign_relay_bps_limit: traffic.foreign_relay_bps_limit.unwrap_or_default(),
            ..Default::default()
        };
        runtime.feature_flags.disable_p2p = flags.disable_p2p;
        runtime.feature_flags.avoid_relay_data |= flags.disable_relay_data;
        let foreign_context_default_flags = flags.clone();
        Self {
            snapshot: PeerRuntimeSnapshot::new(runtime, flags),
            route_algo: RouteAlgoType::Ospf,
            exit_nodes: Vec::new(),
            outbound_interface: None,
            foreign_context_default_flags,
        }
    }
}

fn matching_group_memberships(
    declarations: &[PeerGroupIdentity],
    configured_groups: &[String],
) -> Vec<PeerGroupIdentity> {
    let configured = configured_groups.iter().collect::<BTreeSet<_>>();
    declarations
        .iter()
        .filter(|declaration| configured.contains(&declaration.group_name))
        .cloned()
        .collect()
}

fn first_missing_group<'a>(
    memberships: &[PeerGroupIdentity],
    configured_groups: &'a [String],
) -> Option<&'a str> {
    let resolved = memberships
        .iter()
        .map(|membership| membership.group_name.as_str())
        .collect::<BTreeSet<_>>();
    configured_groups
        .iter()
        .map(String::as_str)
        .find(|group| !resolved.contains(group))
}

fn retain_runtime_owned_peer_state(
    current: &CoreInstanceRuntimeConfig,
    next: &mut CoreInstanceRuntimeConfig,
    peer_id: PeerId,
) {
    let next_peer = Arc::make_mut(&mut next.peer);
    next_peer.runtime.core.node.peer_id = Some(peer_id);
    next_peer.runtime.core.node.instance_id = current.peer.runtime.core.node.instance_id;
    next_peer.runtime.stun_info = current.peer.runtime.stun_info.clone();
    if current.services.dhcp_ipv4 && next.services.dhcp_ipv4 {
        next_peer.runtime.core.routes.ipv4 = current.peer.runtime.core.routes.ipv4.clone();
    }
    if current.services.dhcp_ipv6 && next.services.dhcp_ipv6 {
        next_peer.runtime.core.routes.ipv6 = current.peer.runtime.core.routes.ipv6.clone();
    }
}

fn validate_portable_routes(routes: &crate::config::RouteConfig) -> anyhow::Result<()> {
    if !routes.advertised_routes.is_empty() {
        anyhow::bail!("portable peer manager does not support advertised routes yet");
    }
    if !routes.foreign_networks.is_empty() {
        anyhow::bail!("portable peer manager does not support foreign networks yet");
    }
    if let Some(prefix) = &routes.ipv4
        && (!matches!(prefix.address, IpAddr::V4(_)) || prefix.prefix_len > 32)
    {
        anyhow::bail!("routes.ipv4 must contain a valid IPv4 prefix");
    }
    if let Some(prefix) = &routes.ipv6
        && (!matches!(prefix.address, IpAddr::V6(_)) || prefix.prefix_len > 128)
    {
        anyhow::bail!("routes.ipv6 must contain a valid IPv6 prefix");
    }
    for proxy in &routes.proxy_networks {
        for (field, prefix) in [
            ("real", Some(&proxy.real)),
            ("mapped", proxy.mapped.as_ref()),
        ] {
            let Some(prefix) = prefix else {
                continue;
            };
            let IpAddr::V4(address) = prefix.address else {
                anyhow::bail!("proxy network {field} prefix must be IPv4");
            };
            if cidr::Ipv4Cidr::new(address, prefix.prefix_len).is_err() {
                anyhow::bail!("proxy network {field} must be a valid IPv4 network prefix");
            }
        }
    }
    Ok(())
}

pub(crate) enum RouteAlgoInst {
    Ospf(Arc<PeerRoute>),
    None,
}

impl Clone for RouteAlgoInst {
    fn clone(&self) -> Self {
        match self {
            RouteAlgoInst::Ospf(route) => RouteAlgoInst::Ospf(route.clone()),
            RouteAlgoInst::None => RouteAlgoInst::None,
        }
    }
}

impl RouteAlgoInst {
    pub fn new(
        route_algo: RouteAlgoType,
        my_peer_id: PeerId,
        context: ArcPeerContext,
        public_ipv6_runtime: Arc<dyn PublicIpv6Runtime>,
        peer_rpc_mgr: Arc<super::peer_rpc::PeerRpcManager>,
    ) -> Self {
        match route_algo {
            RouteAlgoType::Ospf => RouteAlgoInst::Ospf(PeerRoute::new(
                my_peer_id,
                context,
                public_ipv6_runtime,
                peer_rpc_mgr,
            )),
            RouteAlgoType::None => RouteAlgoInst::None,
        }
    }

    pub fn ospf_route(&self) -> Option<Arc<PeerRoute>> {
        match self {
            RouteAlgoInst::Ospf(route) => Some(route.clone()),
            RouteAlgoInst::None => None,
        }
    }

    pub fn route_arc(&self) -> ArcRoute {
        match self {
            RouteAlgoInst::Ospf(route) => route.clone(),
            RouteAlgoInst::None => Arc::new(DisabledRoute),
        }
    }
}

fn network_secret_digest_is_empty(network: &NetworkIdentity) -> bool {
    network
        .network_secret_digest
        .as_ref()
        .is_none_or(|d| d.iter().all(|b| *b == 0))
}

pub(crate) async fn add_new_peer_conn(
    peer_map: &PeerMap,
    local_identity: &NetworkIdentity,
    local_secure_mode: bool,
    peer_conn: PeerConn,
) -> Result<PeerId, Error> {
    let peer_identity = peer_conn.get_network_identity();
    let conn_info = peer_conn.get_conn_info();
    let peer_secure_mode = !conn_info.noise_remote_static_pubkey.is_empty();

    if local_secure_mode != peer_secure_mode {
        return Err(Error::SecretKeyError(
            "same-network peers must use the same secure mode".to_string(),
        ));
    }

    // For credential nodes, network_secret_digest is either None or all-zeros
    // (all-zeros when received over the wire via handshake).
    // In this case, only compare network_name.
    let my_digest_empty = network_secret_digest_is_empty(local_identity);
    let peer_digest_empty = network_secret_digest_is_empty(&peer_identity);

    let identity_ok = if my_digest_empty || peer_digest_empty {
        // Credential node: only check network_name
        local_identity.network_name == peer_identity.network_name
    } else {
        local_identity == &peer_identity
    };

    if !identity_ok {
        return Err(Error::SecretKeyError(
            "network identity not match".to_string(),
        ));
    }
    let peer_id = peer_conn.get_peer_id();
    peer_map.add_new_peer_conn(peer_conn).await?;
    Ok(peer_id)
}

pub(crate) async fn close_untrusted_credential_peers<F>(
    peer_map: &PeerMap,
    network_name: &str,
    mut is_pubkey_trusted: F,
) where
    F: FnMut(&[u8], &str) -> bool + Send,
{
    for peer_id in peer_map.list_peers() {
        if !matches!(
            peer_map.get_peer_identity_type(peer_id),
            Some(PeerIdentityType::Credential)
        ) {
            continue;
        }
        let Some(peer) = peer_map.get_peer_by_id(peer_id) else {
            continue;
        };
        let Some(pubkey) = peer.get_peer_public_key() else {
            continue;
        };

        if is_pubkey_trusted(&pubkey, network_name) {
            continue;
        }

        tracing::warn!(?peer_id, "closing untrusted credential peer");
        if let Err(e) = peer_map.close_peer(peer_id).await {
            tracing::warn!(?e, ?peer_id, "failed to close untrusted credential peer");
        }
    }
}

struct NicPacketProcessor {
    nic_channel: HostPacketSender,
}

#[async_trait::async_trait]
impl PeerPacketFilter for NicPacketProcessor {
    async fn try_process_packet_from_peer(&self, packet: ZCPacket) -> PeerPacketFilterResult {
        let hdr = packet.peer_manager_header().unwrap();
        if hdr.packet_type == PacketType::Data as u8 && !hdr.is_not_send_to_tun() {
            if hdr.is_encrypted() || hdr.is_compressed() {
                tracing::warn!(
                    from_peer_id = hdr.from_peer_id.get(),
                    to_peer_id = hdr.to_peer_id.get(),
                    encrypted = hdr.is_encrypted(),
                    compressed = hdr.is_compressed(),
                    "dropping packet before nic because it is not fully decoded"
                );
                return PeerPacketFilterResult::Consumed;
            }
            tracing::trace!(?packet, "send packet to nic channel");
            if let Err(error) = self
                .nic_channel
                .try_send(HostPacket::from_core_packet(packet))
            {
                // The NIC channel being full used to be a trace-only drop: the
                // packet vanished between the peer pipeline and the TUN with
                // no visible evidence. Sample it at CORE level.
                if diag_sample() {
                    tracing::warn!(
                        target: "CORE",
                        ?error,
                        "dropping packet because nic channel cannot accept it"
                    );
                }
            }
            PeerPacketFilterResult::Consumed
        } else {
            PeerPacketFilterResult::Pass(packet)
        }
    }
}

struct PeerRpcPacketProcessor {
    peer_rpc_tspt_sender: UnboundedSender<ZCPacket>,
}

#[async_trait::async_trait]
impl PeerPacketFilter for PeerRpcPacketProcessor {
    async fn try_process_packet_from_peer(&self, packet: ZCPacket) -> PeerPacketFilterResult {
        let hdr = packet.peer_manager_header().unwrap();
        if hdr.packet_type == PacketType::TaRpc as u8
            || hdr.packet_type == PacketType::RpcReq as u8
            || hdr.packet_type == PacketType::RpcResp as u8
        {
            self.peer_rpc_tspt_sender.send(packet).unwrap();
            PeerPacketFilterResult::Consumed
        } else {
            PeerPacketFilterResult::Pass(packet)
        }
    }
}

#[derive(Clone)]
pub(crate) struct PeerPipelineEntry {
    active: Option<Arc<AtomicBool>>,
    filter: Arc<dyn PeerPacketFilter + Send + Sync>,
}

#[derive(Clone)]
pub(crate) struct NicPipelineEntry {
    active: Option<Arc<AtomicBool>>,
    filter: Arc<dyn super::NicPacketFilter + Send + Sync>,
}

type PeerPacketPipeline = Arc<ArcSwap<Vec<PeerPipelineEntry>>>;
type NicPacketPipeline = Arc<ArcSwap<Vec<NicPipelineEntry>>>;

impl PeerPipelineEntry {
    fn filter_if_active(&self) -> Option<&Arc<dyn PeerPacketFilter + Send + Sync>> {
        if self
            .active
            .as_ref()
            .is_some_and(|active| !active.load(Ordering::Acquire))
        {
            return None;
        }
        Some(&self.filter)
    }
}

impl NicPipelineEntry {
    fn filter_if_active(&self) -> Option<&Arc<dyn super::NicPacketFilter + Send + Sync>> {
        if self
            .active
            .as_ref()
            .is_some_and(|active| !active.load(Ordering::Acquire))
        {
            return None;
        }
        Some(&self.filter)
    }
}

#[derive(Clone)]
pub(crate) struct PipelineRegistrationGuard {
    active: Arc<AtomicBool>,
    unregister: Arc<dyn Fn() + Send + Sync>,
}

impl PipelineRegistrationGuard {
    pub fn close(&self) {
        if self.active.swap(false, Ordering::AcqRel) {
            (self.unregister)();
        }
    }
}

impl Drop for PipelineRegistrationGuard {
    fn drop(&mut self) {
        self.close();
    }
}

fn permanent_peer_pipeline_entry(filter: BoxPeerPacketFilter) -> PeerPipelineEntry {
    PeerPipelineEntry {
        active: None,
        filter: Arc::from(filter),
    }
}

fn permanent_nic_pipeline_entry(filter: BoxNicPacketFilter) -> NicPipelineEntry {
    NicPipelineEntry {
        active: None,
        filter: Arc::from(filter),
    }
}

fn managed_peer_pipeline_entry(
    filter: BoxPeerPacketFilter,
    pipeline: &PeerPacketPipeline,
) -> (PeerPipelineEntry, PipelineRegistrationGuard) {
    let active = Arc::new(AtomicBool::new(true));
    let weak_pipeline = Arc::downgrade(pipeline);
    let registration = active.clone();
    (
        PeerPipelineEntry {
            active: Some(active.clone()),
            filter: Arc::from(filter),
        },
        PipelineRegistrationGuard {
            active,
            unregister: Arc::new(move || {
                let Some(pipeline) = weak_pipeline.upgrade() else {
                    return;
                };
                pipeline.rcu(|current| {
                    Arc::new(
                        current
                            .iter()
                            .filter(|entry| {
                                entry
                                    .active
                                    .as_ref()
                                    .is_none_or(|active| !Arc::ptr_eq(active, &registration))
                            })
                            .cloned()
                            .collect(),
                    )
                });
            }),
        },
    )
}

#[cfg(any(feature = "proxy-packet", test))]
fn managed_nic_pipeline_entry(
    filter: BoxNicPacketFilter,
    pipeline: &NicPacketPipeline,
) -> (NicPipelineEntry, PipelineRegistrationGuard) {
    let active = Arc::new(AtomicBool::new(true));
    let weak_pipeline = Arc::downgrade(pipeline);
    let registration = active.clone();
    (
        NicPipelineEntry {
            active: Some(active.clone()),
            filter: Arc::from(filter),
        },
        PipelineRegistrationGuard {
            active,
            unregister: Arc::new(move || {
                let Some(pipeline) = weak_pipeline.upgrade() else {
                    return;
                };
                pipeline.rcu(|current| {
                    Arc::new(
                        current
                            .iter()
                            .filter(|entry| {
                                entry
                                    .active
                                    .as_ref()
                                    .is_none_or(|active| !Arc::ptr_eq(active, &registration))
                            })
                            .cloned()
                            .collect(),
                    )
                });
            }),
        },
    )
}

fn append_peer_pipeline(pipeline: &PeerPacketPipeline, entry: PeerPipelineEntry) {
    pipeline.rcu(|current| {
        let mut next = Vec::with_capacity(current.len() + 1);
        next.extend(
            current
                .iter()
                .filter(|entry| {
                    entry
                        .active
                        .as_ref()
                        .is_none_or(|active| active.load(Ordering::Acquire))
                })
                .cloned(),
        );
        next.push(entry.clone());
        Arc::new(next)
    });
}

fn append_nic_pipeline(pipeline: &NicPacketPipeline, entry: NicPipelineEntry) {
    pipeline.rcu(|current| {
        let mut next = Vec::with_capacity(current.len() + 1);
        next.extend(
            current
                .iter()
                .filter(|entry| {
                    entry
                        .active
                        .as_ref()
                        .is_none_or(|active| active.load(Ordering::Acquire))
                })
                .cloned(),
        );
        next.push(entry.clone());
        Arc::new(next)
    });
}

async fn init_packet_process_pipeline(
    peer_packet_process_pipeline: &PeerPacketPipeline,
    nic_channel: HostPacketSender,
    peer_rpc_tspt_sender: UnboundedSender<ZCPacket>,
) {
    // for tun/tap ip/eth packet.
    append_peer_pipeline(
        peer_packet_process_pipeline,
        permanent_peer_pipeline_entry(Box::new(NicPacketProcessor { nic_channel })),
    );

    // for peer rpc packet
    append_peer_pipeline(
        peer_packet_process_pipeline,
        permanent_peer_pipeline_entry(Box::new(PeerRpcPacketProcessor {
            peer_rpc_tspt_sender,
        })),
    );
}

async fn add_route<T>(
    peer_packet_process_pipeline: &PeerPacketPipeline,
    peers: Arc<PeerMap>,
    foreign_network_client: Arc<ForeignNetworkClient>,
    foreign_network_manager: Arc<ForeignNetworkManager>,
    my_peer_id: PeerId,
    route: Arc<T>,
) where
    T: Route + PeerPacketFilter + Send + Sync + 'static,
{
    // for route
    append_peer_pipeline(
        peer_packet_process_pipeline,
        permanent_peer_pipeline_entry(Box::new(route.clone())),
    );

    let _route_id = route
        .open(Box::new(PeerManagerRouteInterface {
            my_peer_id,
            peers: Arc::downgrade(&peers),
            foreign_network_client: Arc::downgrade(&foreign_network_client),
            foreign_network_manager: Arc::downgrade(&foreign_network_manager),
        }))
        .await
        .unwrap();

    let arc_route: ArcRoute = route;
    peers.add_route(arc_route).await;
}

pub(crate) struct PeerManagerTrafficCounters {
    pub self_tx_packets: CounterHandle,
    pub self_tx_bytes: CounterHandle,
    pub compress_tx_bytes_before: CounterHandle,
    pub compress_tx_bytes_after: CounterHandle,
}

pub struct PeerManagerCore {
    my_peer_id: PeerId,
    tasks: Mutex<JoinSet<()>>,
    packet_recv: Arc<Mutex<Option<Vec<PacketRecvChanReceiver>>>>,
    peers: Arc<PeerMap>,
    peer_rpc_mgr: Arc<super::peer_rpc::PeerRpcManager>,
    peer_rpc_tspt: Arc<RpcTransport>,
    peer_packet_process_pipeline: PeerPacketPipeline,
    nic_packet_process_pipeline: NicPacketPipeline,
    nic_channel: HostPacketSender,
    route_algo_inst: RouteAlgoInst,
    foreign_network_client: Arc<ForeignNetworkClient>,
    foreign_network_manager: Arc<ForeignNetworkManager>,
    relay_peer_map: Arc<RelayPeerMap>,
    peer_connection_admission: PeerConnectionAdmission,
    outbound_packet_router: PeerOutboundPacketRouter,
    recent_traffic: RecentTrafficTracker,
    peer_session_store: Arc<PeerSessionStore>,
    encryptor: Arc<dyn Encryptor + 'static>,
    data_compress_algo: CompressorAlgo,
    exit_nodes: Arc<ArcSwap<Vec<IpAddr>>>,
    acl_filter: Arc<AclFilter>,
    context: Arc<CorePeerContext>,
    runtime_config: CoreRuntimeConfigStore,
    runtime_config_update: Mutex<()>,
    is_secure_mode_enabled: bool,
    route: ArcRoute,
    traffic_metrics: Arc<TrafficMetricRecorder>,
    network_name: String,
    counters: PeerManagerTrafficCounters,
}

fn check_resolved_remote_addr_not_from_virtual_network(
    context: &ArcPeerContext,
    resolved_remote_addr: Option<ProtoUrl>,
) -> Result<(), Error> {
    let Some(remote_addr) = resolved_remote_addr.map(Url::from) else {
        return Ok(());
    };
    let Some(ip) = remote_addr.host().and_then(|host| match host {
        url::Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        url::Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
        url::Host::Domain(host) => host.parse().ok(),
    }) else {
        return Ok(());
    };

    // If no-tun is enabled, the src ip of packet in virtual network is converted to loopback.
    // TCP/QUIC/KCP proxy listeners already filter those connections.
    if ip.is_loopback() || !context.is_ip_in_same_network(&ip) {
        return Ok(());
    }

    Err(anyhow::anyhow!(
        "tunnel src {} is from the same network (ignore this error please)",
        ip
    )
    .into())
}

impl PeerManagerCore {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        mut config: PortablePeerManagerConfig,
        managed_credentials: Vec<ManagedCredentialConfig>,
        runtime_config: CoreRuntimeConfigStore,
        stun_info_source: Arc<dyn PeerStunInfoSource>,
        nic_channel: HostPacketSender,
        public_ipv6_runtime: Arc<CorePublicIpv6Runtime>,
        events: Arc<dyn CoreEventSink>,
        credential_storage: Option<Arc<dyn CredentialStorage>>,
        foreign_rpc_registrar: Arc<dyn ForeignNetworkRpcRegistrar>,
    ) -> anyhow::Result<Self> {
        let initial_acl = runtime_config.snapshot().services.acl.build()?;
        // Hot-reloadable egress pin: applied by the host socket factory to every
        // auto-initiated outbound connection from here on. Set on every manager
        // construction (initial + config-patch rebuilds) so console updates
        // take effect without a process restart.
        crate::socket::set_outbound_interface(config.outbound_interface.clone());
        let runtime = &mut config.snapshot.runtime;
        let flags = &config.snapshot.flags;
        let network_name = runtime.network_identity.network_name.clone();
        if network_name.is_empty() {
            anyhow::bail!("network identity name cannot be empty");
        }
        match runtime.core.node.network_name.as_str() {
            "" => runtime.core.node.network_name = network_name.clone(),
            configured if configured != network_name => anyhow::bail!(
                "core node network name {configured:?} does not match identity {network_name:?}"
            ),
            _ => {}
        }
        validate_portable_routes(&runtime.core.routes)?;

        if let (Some(_), Some(expected_digest)) = (
            runtime.network_identity.network_secret.as_ref(),
            runtime.network_identity.network_secret_digest.as_ref(),
        ) {
            let mut identity = runtime.network_identity.clone();
            identity.network_secret_digest = None;
            let derived_digest = identity
                .secret_digest()
                .expect("identity with a secret should derive a digest");
            if &derived_digest != expected_digest {
                anyhow::bail!("network secret does not match the configured digest");
            }
        }
        if runtime.network_identity.network_secret.is_none()
            && runtime
                .network_identity
                .network_secret_digest
                .as_ref()
                .is_some_and(|digest| digest.iter().any(|byte| *byte != 0))
        {
            anyhow::bail!("digest-only local identity requires credential key capabilities");
        }
        let is_secure_mode_enabled = runtime
            .secure_mode
            .as_ref()
            .is_some_and(|secure| secure.enabled);
        let is_credential_peer = runtime.network_identity.network_secret.is_none();
        if is_credential_peer && !is_secure_mode_enabled {
            anyhow::bail!("credential peer identity requires secure mode and a local keypair");
        }
        runtime.feature_flags.is_credential_peer = is_credential_peer;
        if let Some(secure) = runtime.secure_mode.as_ref().filter(|secure| secure.enabled) {
            let private_key = secure.private_key()?;
            let public_key = secure.public_key()?;
            let derived_public = x25519_dalek::PublicKey::from(&private_key);
            if derived_public.as_bytes() != public_key.as_bytes() {
                anyhow::bail!("secure mode public key does not match its private key");
            }
        }
        let data_compress_algo = CompressorAlgo::try_from(flags.data_compress_algo())?;
        data_compress_algo.ensure_available()?;
        if tokio::runtime::Handle::try_current().is_err() {
            anyhow::bail!("portable peer manager construction requires an entered Tokio runtime");
        }

        let instance_id = runtime
            .core
            .node
            .instance_id
            .map(uuid::Uuid::from_bytes)
            .unwrap_or_else(uuid::Uuid::new_v4);
        // Peer id is stable within the process for a given instance (see
        // stable_process_peer_id): config-patch rebuilds keep the identity so
        // no zombie incarnation is produced, while a process restart gets a
        // fresh random identity, matching upstream. The old identity is reaped
        // by the withdrawal/tombstone mechanism in the OSPF route layer.
        // instance_id stays stable for console mapping and diagnostics only.
        let my_peer_id = stable_process_peer_id(instance_id, runtime.core.node.peer_id);
        runtime.core.node.peer_id = Some(my_peer_id);
        runtime.core.node.instance_id = Some(*instance_id.as_bytes());

        let secret = runtime
            .network_identity
            .network_secret
            .as_deref()
            .unwrap_or_default();
        let encryptor: Arc<dyn Encryptor> = if flags.enable_encryption {
            validate_algorithm(&flags.encryption_algorithm)?;
            create_encryptor(
                &flags.encryption_algorithm,
                derive_key_128(secret),
                derive_key_256(secret),
            )
        } else {
            Arc::new(NullCipher)
        };
        runtime.feature_flags.disable_p2p = flags.disable_p2p;
        runtime.feature_flags.need_p2p = flags.need_p2p;
        runtime.feature_flags.avoid_relay_data |= flags.disable_relay_data;
        runtime_config.update_peer(Arc::new(config.snapshot.clone()));
        let public_ipv6_state = public_ipv6_runtime.clone();
        let public_ipv6_runtime: Arc<dyn PublicIpv6Runtime> = public_ipv6_runtime;
        let context = Arc::new(CorePeerContext::new(
            runtime_config,
            public_ipv6_state,
            CorePeerContextAdapters {
                stun_info_source: Some(stun_info_source),
                events,
                credential_storage,
            },
        ));
        context
            .credential_manager()
            .install_initial_managed_credentials(&managed_credentials)
            .map_err(anyhow::Error::msg)?;
        let peer_manager = Self::assemble(
            config.route_algo,
            my_peer_id,
            context,
            public_ipv6_runtime,
            nic_channel,
            encryptor,
            is_secure_mode_enabled,
            data_compress_algo,
            config.exit_nodes,
            config.foreign_context_default_flags,
            foreign_rpc_registrar,
        );
        peer_manager.reload_acl(initial_acl.as_ref());
        Ok(peer_manager)
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        route_algo: RouteAlgoType,
        my_peer_id: PeerId,
        core_context: Arc<CorePeerContext>,
        public_ipv6_runtime: Arc<dyn PublicIpv6Runtime>,
        nic_channel: HostPacketSender,
        encryptor: Arc<dyn Encryptor + 'static>,
        is_secure_mode_enabled: bool,
        data_compress_algo: CompressorAlgo,
        exit_nodes: Vec<IpAddr>,
        foreign_context_default_flags: Flags,
        foreign_rpc_registrar: Arc<dyn ForeignNetworkRpcRegistrar>,
    ) -> Self {
        let stats_manager = core_context.stats_manager();
        let acl_filter = Arc::new(AclFilter::new());
        let context: ArcPeerContext = core_context.clone();
        // One router worker per CPU (capped): a slow forwarding decision or a
        // congested peer must not head-of-line block unrelated flows. Flows are
        // hashed to a worker by (from,to), so per-pair ordering is preserved.
        // `DOKITIER_ROUTER_SHARDS` overrides the count (diagnostics / tests).
        let router_shards = std::env::var("DOKITIER_ROUTER_SHARDS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|shards| *shards > 0)
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1)
                    .clamp(1, 8)
            });
        let (packet_send, packet_recv) = super::create_sharded_packet_recv_chan(router_shards);
        let peers = Arc::new(PeerMap::new(
            packet_send.clone(),
            context.clone(),
            my_peer_id,
        ));
        let peer_session_store = Arc::new(PeerSessionStore::new());

        let rpc_tspt = RpcTransport::new(
            my_peer_id,
            Arc::downgrade(&peers),
            encryptor.clone(),
            is_secure_mode_enabled,
        );
        let peer_rpc_mgr = Arc::new(super::peer_rpc::PeerRpcManager::new_with_stats_manager(
            rpc_tspt.clone(),
            stats_manager.clone(),
        ));

        let route_algo_inst = RouteAlgoInst::new(
            route_algo,
            my_peer_id,
            context.clone(),
            public_ipv6_runtime,
            peer_rpc_mgr.clone(),
        );

        let foreign_network_manager = Arc::new(ForeignNetworkManager::new(
            foreign_rpc_registrar,
            core_context.clone(),
            foreign_context_default_flags,
            peer_session_store.clone(),
            packet_send.clone(),
            Arc::downgrade(&peers),
        ));
        let foreign_network_client = Arc::new(ForeignNetworkClient::new(
            context.clone(),
            packet_send,
            my_peer_id,
        ));

        let network_name = context.network_name();
        let traffic_tx_metrics = Arc::new(LogicalTrafficMetrics::new(
            stats_manager.clone(),
            network_name.clone(),
            MetricName::TrafficBytesTx,
            MetricName::TrafficPacketsTx,
            MetricName::TrafficBytesTxByInstance,
            MetricName::TrafficPacketsTxByInstance,
            InstanceLabelKind::To,
        ));
        let traffic_control_tx_metrics = Arc::new(LogicalTrafficMetrics::new(
            stats_manager.clone(),
            network_name.clone(),
            MetricName::TrafficControlBytesTx,
            MetricName::TrafficControlPacketsTx,
            MetricName::TrafficControlBytesTxByInstance,
            MetricName::TrafficControlPacketsTxByInstance,
            InstanceLabelKind::To,
        ));
        let self_tx_counters = PeerManagerTrafficCounters {
            self_tx_packets: stats_manager.get_counter(
                MetricName::TrafficPacketsSelfTx,
                LabelSet::new().with_label_type(LabelType::NetworkName(network_name.clone())),
            ),
            self_tx_bytes: stats_manager.get_counter(
                MetricName::TrafficBytesSelfTx,
                LabelSet::new().with_label_type(LabelType::NetworkName(network_name.clone())),
            ),
            compress_tx_bytes_before: stats_manager.get_counter(
                MetricName::CompressionBytesTxBefore,
                LabelSet::new().with_label_type(LabelType::NetworkName(network_name.clone())),
            ),
            compress_tx_bytes_after: stats_manager.get_counter(
                MetricName::CompressionBytesTxAfter,
                LabelSet::new().with_label_type(LabelType::NetworkName(network_name.clone())),
            ),
        };
        let traffic_rx_metrics = Arc::new(LogicalTrafficMetrics::new(
            stats_manager.clone(),
            network_name.clone(),
            MetricName::TrafficBytesRx,
            MetricName::TrafficPacketsRx,
            MetricName::TrafficBytesRxByInstance,
            MetricName::TrafficPacketsRxByInstance,
            InstanceLabelKind::From,
        ));
        let traffic_control_rx_metrics = Arc::new(LogicalTrafficMetrics::new(
            stats_manager.clone(),
            network_name.clone(),
            MetricName::TrafficControlBytesRx,
            MetricName::TrafficControlPacketsRx,
            MetricName::TrafficControlBytesRxByInstance,
            MetricName::TrafficControlPacketsRxByInstance,
            InstanceLabelKind::From,
        ));
        let route_algo_inst_for_metrics = route_algo_inst.clone();
        let traffic_metrics = Arc::new(TrafficMetricRecorder::new(
            my_peer_id,
            traffic_tx_metrics,
            traffic_control_tx_metrics,
            traffic_rx_metrics,
            traffic_control_rx_metrics,
            move |peer_id| {
                let route_algo_inst = route_algo_inst_for_metrics.clone();
                async move {
                    match route_algo_inst.ospf_route() {
                        Some(route) => route
                            .get_peer_info(peer_id)
                            .await
                            .as_ref()
                            .and_then(route_peer_info_instance_id),
                        None => None,
                    }
                }
            },
        ));
        let peer_packet_process_pipeline = Arc::new(ArcSwap::from_pointee(Vec::new()));
        let nic_packet_process_pipeline = Arc::new(ArcSwap::from_pointee(Vec::new()));
        let exit_nodes = Arc::new(ArcSwap::from_pointee(exit_nodes));
        let relay_peer_map = super::relay_peer_map::new_relay_peer_map(
            peers.clone(),
            Some(foreign_network_client.clone()),
            context.clone(),
            my_peer_id,
            peer_session_store.clone(),
        );
        let recent_traffic = RecentTrafficTracker::new(my_peer_id);
        let peer_connection_admission = PeerConnectionAdmission::new(
            my_peer_id,
            context.clone(),
            peers.clone(),
            foreign_network_client.clone(),
            foreign_network_manager.clone(),
            peer_session_store.clone(),
            recent_traffic.clone(),
        );
        let route = route_algo_inst.route_arc();
        let outbound_packet_router = PeerOutboundPacketRouter::new(
            my_peer_id,
            context.clone(),
            peers.clone(),
            route.clone(),
            foreign_network_client.clone(),
            relay_peer_map.clone(),
            nic_packet_process_pipeline.clone(),
            encryptor.clone(),
            data_compress_algo,
            exit_nodes.clone(),
            recent_traffic.clone(),
            traffic_metrics.clone(),
            acl_filter.clone(),
            is_secure_mode_enabled,
            self_tx_counters.self_tx_packets.clone(),
            self_tx_counters.self_tx_bytes.clone(),
            self_tx_counters.compress_tx_bytes_before.clone(),
            self_tx_counters.compress_tx_bytes_after.clone(),
        );

        Self {
            my_peer_id,
            tasks: Mutex::new(JoinSet::new()),
            packet_recv: Arc::new(Mutex::new(Some(packet_recv))),
            peers,
            peer_rpc_mgr,
            peer_rpc_tspt: rpc_tspt,
            peer_packet_process_pipeline,
            nic_packet_process_pipeline,
            nic_channel,
            route_algo_inst,
            foreign_network_client,
            foreign_network_manager,
            relay_peer_map,
            peer_connection_admission,
            outbound_packet_router,
            recent_traffic,
            peer_session_store,
            encryptor,
            data_compress_algo,
            exit_nodes,
            acl_filter,
            runtime_config: core_context.runtime_config_store(),
            runtime_config_update: Mutex::new(()),
            context: core_context,
            is_secure_mode_enabled,
            route,
            traffic_metrics,
            network_name,
            counters: self_tx_counters,
        }
    }

    pub fn my_peer_id(&self) -> PeerId {
        self.my_peer_id
    }

    /// Network identity of this instance, including its per-network P2P group.
    pub fn network_identity(&self) -> crate::config::NetworkIdentity {
        self.context.network_identity()
    }

    pub(crate) fn credential_manager(&self) -> Arc<CredentialManager> {
        self.context.credential_manager()
    }

    pub(crate) fn register_ephemeral_credential(
        &self,
        public_key: [u8; 32],
        groups: Vec<String>,
    ) -> anyhow::Result<uuid::Uuid> {
        let credential_id = self
            .credential_manager()
            .register_ephemeral_credential(public_key, groups)
            .map_err(anyhow::Error::msg)?;
        self.notify_credential_changed();
        Ok(credential_id)
    }

    pub(crate) async fn update_ephemeral_credential_groups(
        &self,
        credential_id: uuid::Uuid,
        groups: Vec<String>,
    ) -> Option<bool> {
        let changed = self
            .credential_manager()
            .update_ephemeral_credential_groups(credential_id, groups)?;
        if changed {
            self.notify_credential_changed();
            self.route.refresh_acl_groups().await;
        }
        Some(changed)
    }

    pub(crate) fn revoke_ephemeral_credential(&self, credential_id: uuid::Uuid) -> bool {
        let revoked = self
            .credential_manager()
            .revoke_ephemeral_credential(credential_id);
        if revoked {
            self.notify_credential_changed();
        }
        revoked
    }

    pub(crate) async fn revoke_ephemeral_credential_and_refresh(
        &self,
        credential_id: uuid::Uuid,
    ) -> bool {
        let revoked = self.revoke_ephemeral_credential(credential_id);
        if revoked {
            self.route.refresh_acl_groups().await;
        }
        revoked
    }

    pub fn stats_manager(&self) -> Arc<StatsManager> {
        self.context.stats_manager()
    }

    pub fn can_manage_credentials(&self) -> bool {
        self.context.network_identity().network_secret.is_some()
    }

    pub(crate) fn set_avoid_relay_data_preference(&self, avoid_relay_data: bool) {
        self.context
            .set_avoid_relay_data_preference(avoid_relay_data);
    }

    pub fn notify_credential_changed(&self) {
        self.context.issue_credential_changed();
    }

    pub async fn list_peer_snapshots(&self) -> Vec<PeerSnapshot> {
        let foreign_peer_map = self.foreign_network_client.get_peer_map();
        let mut peers = self.peers.list_peers();
        peers.extend(foreign_peer_map.list_peers());

        let mut snapshots = Vec::with_capacity(peers.len());
        for peer_id in peers {
            let conns = if let Some(conns) = self.peers.list_peer_conns(peer_id).await {
                conns
            } else {
                foreign_peer_map
                    .list_peer_conns(peer_id)
                    .await
                    .unwrap_or_default()
            };
            snapshots.push(PeerSnapshot {
                peer_id,
                default_conn_id: self.peers.get_peer_default_conn_id(peer_id).await,
                directly_connected_conns: self
                    .peers
                    .get_directly_connections_by_peer_id(peer_id)
                    .into_iter()
                    .collect(),
                conns,
            });
        }
        snapshots
    }

    pub(crate) fn instance_id(&self) -> uuid::Uuid {
        self.context.instance_id()
    }

    pub(crate) async fn node_snapshot(&self, listeners: Vec<Url>) -> NodeSnapshot {
        NodeSnapshot {
            peer_id: self.my_peer_id,
            ipv4_addr: self.context.ipv4(),
            ipv6_addr: self.context.ipv6(),
            proxy_networks: self.context.proxy_networks(),
            hostname: self.context.hostname(),
            stun_info: self.context.stun_info(),
            instance_id: self.context.instance_id(),
            listeners,
            version: self.context.easytier_version(),
            feature_flags: self.context.feature_flags(),
            ip_list: GetIpListResponse::default(),
            public_ipv6_addr: self.get_route().get_my_public_ipv6_addr().await,
            ipv6_public_addr_prefix: self.context.advertised_ipv6_public_addr_prefix().map(
                |prefix| {
                    cidr::Ipv6Inet::new(prefix.first_address(), prefix.network_length()).unwrap()
                },
            ),
        }
    }

    /// Policy used for locally originated VPN data, including controller settings.
    pub fn route_sync_health(&self) -> Option<serde_json::Value> {
        self.route_algo_inst
            .ospf_route()
            .map(|route| route.sync_health())
    }

    pub fn uses_cost_routes(&self) -> bool {
        matches!(
            forwarding_policy(self.context.packet_policy(), PacketType::Data as u8, false),
            NextHopPolicy::LeastCost
        )
    }

    pub async fn list_route_snapshots(&self) -> Vec<CoreRoute> {
        self.get_route().list_routes().await
    }

    pub async fn list_conn_snapshots(&self) -> std::collections::HashMap<PeerId, Vec<PeerId>> {
        self.get_route().list_conn_snapshots().await
    }

    pub async fn list_public_ipv6_routes(&self) -> BTreeSet<cidr::Ipv6Inet> {
        self.get_route().list_public_ipv6_routes().await
    }

    pub async fn public_ipv6_addr(&self) -> Option<cidr::Ipv6Inet> {
        self.get_route().get_my_public_ipv6_addr().await
    }

    pub async fn dump_route(&self) -> String {
        self.get_route().dump().await
    }

    pub async fn local_public_ipv6_info(&self) -> ListPublicIpv6InfoResponse {
        self.get_route().get_local_public_ipv6_info().await
    }

    pub async fn foreign_network_route_infos(&self) -> RouteForeignNetworkInfos {
        self.get_route().list_foreign_network_info().await
    }

    /// Whether the foreign network peer map can route back to `peer_id`.
    #[doc(hidden)]
    pub async fn foreign_network_has_gateway(
        &self,
        network_name: &str,
        peer_id: PeerId,
    ) -> Option<bool> {
        self.foreign_network_manager
            .has_gateway_for_peer(network_name, peer_id)
            .await
    }

    pub async fn list_foreign_network_infos(
        &self,
        include_trusted_keys: bool,
    ) -> std::collections::HashMap<String, ForeignNetworkEntryInfo> {
        self.foreign_network_manager
            .list_foreign_network_infos(include_trusted_keys)
            .await
    }

    pub async fn foreign_network_route_summary(&self) -> RouteForeignNetworkSummary {
        self.get_route().get_foreign_network_summary().await
    }

    pub fn acl_stats(&self) -> crate::proto::acl::AclStats {
        self.acl_filter.get_stats()
    }

    /// Bytes charged by the foreign network forward limiter, if configured.
    #[doc(hidden)]
    pub fn foreign_forward_metered_bytes(&self, network_name: &str) -> Option<u64> {
        self.context
            .foreign_forward_limiter(network_name)
            .map(|limiter| limiter.metered_bytes())
    }

    /// Bytes charged by the instance-wide receive limiter, if configured.
    #[doc(hidden)]
    pub fn instance_recv_metered_bytes(&self) -> Option<u64> {
        self.context
            .recv_limiter("", false)
            .map(|limiter| limiter.metered_bytes())
    }

    pub fn acl_filter(&self) -> Arc<AclFilter> {
        self.acl_filter.clone()
    }

    pub(crate) async fn update_runtime_config(
        &self,
        config: CoreInstanceRuntimeConfig,
    ) -> anyhow::Result<Arc<CoreInstanceRuntimeConfig>> {
        self.update_runtime_config_with(config, || ())
            .await
            .map(|(published, ())| published)
    }

    pub(crate) async fn update_runtime_config_with<T>(
        &self,
        config: CoreInstanceRuntimeConfig,
        before_publish: impl FnOnce() -> T,
    ) -> anyhow::Result<(Arc<CoreInstanceRuntimeConfig>, T)> {
        let _update = self.runtime_config_update.lock().await;
        let current = self.runtime_config.snapshot();
        let refresh_acl_groups = current.peer.peer_group_memberships
            != config.peer.peer_group_memberships
            || current.peer.acl_group_declarations != config.peer.acl_group_declarations;
        let reload_acl = current.services.acl != config.services.acl;
        let next_acl = reload_acl.then(|| config.services.acl.clone());
        let next_built_acl = next_acl.as_ref().map(AclRuleConfig::build).transpose()?;

        // Commit prepared host resources only after all fallible validation,
        // with no cancellation point before publishing their configuration.
        let committed = before_publish();
        self.set_avoid_relay_data_preference(config.peer.avoid_relay_data_preference);
        let published = self
            .runtime_config
            .replace_with_current(config, |current, next| {
                retain_runtime_owned_peer_state(current, next, self.my_peer_id);
            });
        if let Some(acl) = next_built_acl.as_ref() {
            self.reload_acl(acl.as_ref());
        }
        if refresh_acl_groups {
            self.route.refresh_acl_groups().await;
        }
        Ok((published, committed))
    }

    /// Keeps this manager's ACL rules and group assignments aligned with a
    /// network policy source. The subscription is owned by this manager and is
    /// stopped with its other runtime tasks.
    pub(crate) async fn follow_network_policy(
        self: &Arc<Self>,
        source: CoreRuntimeConfigStore,
        configured_groups: Vec<String>,
    ) -> anyhow::Result<()> {
        let mut peer_changes = source.subscribe_peer_runtime_changes();
        let mut service_changes = source.subscribe_service_runtime_changes();
        let configured_groups: Arc<[String]> = configured_groups.into();
        self.apply_network_policy(&source, &configured_groups)
            .await?;

        let peer_manager = Arc::downgrade(self);
        self.tasks.lock().await.spawn(async move {
            loop {
                let changed = tokio::select! {
                    changed = peer_changes.changed() => changed,
                    changed = service_changes.changed() => changed,
                };
                if changed.is_err() {
                    return;
                }
                let _ = peer_changes.borrow_and_update();
                let _ = service_changes.borrow_and_update();
                let Some(peer_manager) = peer_manager.upgrade() else {
                    return;
                };
                if let Err(error) = peer_manager
                    .apply_network_policy(&source, &configured_groups)
                    .await
                {
                    tracing::warn!(
                        ?error,
                        peer_id = peer_manager.my_peer_id,
                        "failed to apply peer manager network policy"
                    );
                }
            }
        });
        Ok(())
    }

    async fn apply_network_policy(
        &self,
        source: &CoreRuntimeConfigStore,
        configured_groups: &[String],
    ) -> anyhow::Result<()> {
        let source = source.snapshot();
        let credential_peer = self.context.feature_flags().is_credential_peer;
        let acl = if credential_peer {
            source.services.acl.for_credential_peer()
        } else {
            source.services.acl.clone()
        };
        let (declarations, memberships, missing_group) = if credential_peer {
            (Vec::new(), Vec::new(), None)
        } else {
            let declarations = source.peer.acl_group_declarations.clone();
            let memberships = matching_group_memberships(&declarations, configured_groups);
            let missing_group = first_missing_group(&memberships, configured_groups);
            (declarations, memberships, missing_group)
        };
        let current = self.runtime_config.snapshot();
        if current.services.acl == acl
            && current.peer.acl_group_declarations == declarations
            && current.peer.peer_group_memberships == memberships
        {
            return Ok(());
        }

        let mut next = current.as_ref().clone();
        next.services.acl = acl;
        let peer = Arc::make_mut(&mut next.peer);
        peer.acl_group_declarations = declarations;
        peer.peer_group_memberships = memberships;
        self.update_runtime_config(next).await?;
        if let Some(group) = missing_group {
            tracing::warn!(
                peer_id = self.my_peer_id,
                group,
                "configured peer ACL group is no longer declared"
            );
        }
        Ok(())
    }

    pub fn network_name(&self) -> &str {
        &self.network_name
    }

    pub(crate) fn dns_route_identity(
        &self,
    ) -> (String, Option<crate::proto::common::Ipv4Inet>, String) {
        (
            self.context.hostname(),
            self.context.ipv4().map(Into::into),
            self.context.flags().tld_dns_zone,
        )
    }

    pub fn p2p_policy_flags(&self) -> P2pPolicyFlags {
        let flags = self.context.flags();
        P2pPolicyFlags {
            disable_udp_hole_punching: flags.disable_udp_hole_punching,
            disable_sym_hole_punching: flags.disable_sym_hole_punching,
            disable_upnp: flags.disable_upnp,
            lazy_p2p: flags.lazy_p2p,
            disable_p2p: flags.disable_p2p,
            need_p2p: flags.need_p2p,
        }
    }

    pub fn tcp_hole_punching_disabled(&self) -> bool {
        self.context.flags().disable_tcp_hole_punching
    }

    pub fn get_peer_map(&self) -> Arc<PeerMap> {
        self.peers.clone()
    }

    pub fn get_relay_peer_map(&self) -> Arc<RelayPeerMap> {
        self.relay_peer_map.clone()
    }

    pub fn get_peer_rpc_mgr(&self) -> Arc<super::peer_rpc::PeerRpcManager> {
        self.peer_rpc_mgr.clone()
    }

    pub fn get_peer_session_store(&self) -> Arc<PeerSessionStore> {
        self.peer_session_store.clone()
    }
    pub(crate) fn get_nic_channel(&self) -> HostPacketSender {
        self.nic_channel.clone()
    }

    pub(crate) fn is_local_virtual_ip(&self, ip: &IpAddr) -> bool {
        self.context.is_ip_local_virtual_ip(ip)
    }

    pub fn get_foreign_network_client(&self) -> Arc<ForeignNetworkClient> {
        self.foreign_network_client.clone()
    }

    pub async fn is_easytier_managed_ipv6(&self, ip: &std::net::Ipv6Addr) -> bool {
        if self.context.is_ip_local_ipv6(ip) {
            return true;
        }
        self.route
            .list_public_ipv6_routes()
            .await
            .iter()
            .any(|route| route.address() == *ip)
    }

    pub fn traffic_metrics(&self) -> Arc<TrafficMetricRecorder> {
        self.traffic_metrics.clone()
    }

    pub fn get_route(&self) -> ArcRoute {
        self.route.clone()
    }

    pub(crate) async fn withdraw_routes_before_stop(&self) -> bool {
        let Some(route) = self.route_algo_inst.ospf_route() else {
            return true;
        };
        route.withdraw_self_conn_info().await
    }

    pub fn mark_recent_traffic(&self, dst_peer_id: PeerId) {
        let flags = self.context.flags();
        self.recent_traffic
            .mark(dst_peer_id, flags.disable_p2p, flags.lazy_p2p, |peer_id| {
                self.has_directly_connected_conn(peer_id)
            });
    }

    pub fn has_recent_traffic(&self, peer_id: PeerId, now: Instant) -> bool {
        self.recent_traffic.has(peer_id, now, |peer_id| {
            self.has_directly_connected_conn(peer_id)
        })
    }

    pub fn clear_recent_traffic(&self, peer_id: PeerId) {
        self.recent_traffic.clear(peer_id);
    }

    pub fn p2p_demand_notify(&self) -> Arc<ExternalTaskSignal> {
        self.recent_traffic.p2p_demand_notify()
    }

    pub fn gc_recent_traffic(&self) {
        self.recent_traffic.gc(Instant::now(), |peer_id| {
            self.has_directly_connected_conn(peer_id)
        });
    }

    pub fn has_directly_connected_conn(&self, peer_id: PeerId) -> bool {
        if let Some(peer) = self.peers.get_peer_by_id(peer_id) {
            peer.has_directly_connected_conn()
        } else {
            self.foreign_network_client.get_peer_map().has_peer(peer_id)
        }
    }

    pub async fn add_client_tunnel(
        &self,
        tunnel: Box<dyn Tunnel>,
    ) -> Result<(PeerId, PeerConnId), Error> {
        self.add_client_tunnel_with_peer_id_hint(tunnel, PeerConnectionOrigin::Manual, None)
            .await
    }

    pub(crate) async fn add_client_tunnel_with_peer_id_hint(
        &self,
        tunnel: Box<dyn Tunnel>,
        origin: PeerConnectionOrigin,
        peer_id_hint: Option<PeerId>,
    ) -> Result<(PeerId, PeerConnId), Error> {
        self.peer_connection_admission
            .add_client_tunnel_with_peer_id_hint(tunnel, origin, peer_id_hint)
            .await
    }

    pub(crate) async fn add_attached_ring_client_tunnel(
        &self,
        tunnel: Box<dyn Tunnel>,
    ) -> Result<(PeerId, PeerConnId), Error> {
        self.add_client_tunnel_with_peer_id_hint(tunnel, PeerConnectionOrigin::Attached, None)
            .await
    }

    pub async fn add_tunnel_as_server(&self, tunnel: Box<dyn Tunnel>) -> Result<(), Error> {
        self.add_tunnel_as_server_with_origin(tunnel, PeerConnectionOrigin::Listener)
            .await
            .map(|_| ())
    }

    pub(crate) async fn add_tunnel_as_server_with_origin(
        &self,
        tunnel: Box<dyn Tunnel>,
        origin: PeerConnectionOrigin,
    ) -> Result<(PeerId, PeerConnId), Error> {
        self.peer_connection_admission
            .add_tunnel_as_server_with_origin(tunnel, origin)
            .await
    }

    pub(crate) async fn add_attached_ring_tunnel_as_server(
        &self,
        tunnel: Box<dyn Tunnel>,
    ) -> Result<(PeerId, PeerConnId), Error> {
        self.add_tunnel_as_server_with_origin(tunnel, PeerConnectionOrigin::Attached)
            .await
    }

    pub async fn add_packet_process_pipeline(&self, pipeline: BoxPeerPacketFilter) {
        // newest pipeline will be executed first
        append_peer_pipeline(
            &self.peer_packet_process_pipeline,
            permanent_peer_pipeline_entry(pipeline),
        );
    }

    pub async fn add_nic_packet_process_pipeline(&self, pipeline: BoxNicPacketFilter) {
        // newest pipeline will be executed first
        append_nic_pipeline(
            &self.nic_packet_process_pipeline,
            permanent_nic_pipeline_entry(pipeline),
        );
    }

    pub(crate) async fn add_managed_packet_process_pipeline(
        &self,
        pipeline: BoxPeerPacketFilter,
    ) -> PipelineRegistrationGuard {
        let (entry, guard) =
            managed_peer_pipeline_entry(pipeline, &self.peer_packet_process_pipeline);
        append_peer_pipeline(&self.peer_packet_process_pipeline, entry);
        guard
    }

    #[cfg(feature = "proxy-packet")]
    pub(crate) async fn add_managed_nic_packet_process_pipeline(
        &self,
        pipeline: BoxNicPacketFilter,
    ) -> PipelineRegistrationGuard {
        let (entry, guard) =
            managed_nic_pipeline_entry(pipeline, &self.nic_packet_process_pipeline);
        append_nic_pipeline(&self.nic_packet_process_pipeline, entry);
        guard
    }

    #[cfg(feature = "proxy-packet")]
    pub(crate) async fn remove_managed_nic_packet_process_pipeline(
        &self,
        registration: &PipelineRegistrationGuard,
    ) {
        registration.close();
    }

    pub async fn add_route<T>(&self, route: Arc<T>)
    where
        T: Route + PeerPacketFilter + Send + Sync + 'static,
    {
        add_route(
            &self.peer_packet_process_pipeline,
            self.peers.clone(),
            self.foreign_network_client.clone(),
            self.foreign_network_manager.clone(),
            self.my_peer_id,
            route,
        )
        .await;
    }

    pub async fn remove_nic_packet_process_pipeline(&self, id: String) -> Result<(), Error> {
        let snapshot = self.nic_packet_process_pipeline.load_full();
        let Some(target) = snapshot
            .iter()
            .find(|entry| {
                entry
                    .filter_if_active()
                    .is_some_and(|filter| filter.id() == id)
            })
            .map(|entry| entry.filter.clone())
        else {
            return Err(Error::NotFound);
        };
        self.nic_packet_process_pipeline.rcu(|current| {
            Arc::new(
                current
                    .iter()
                    .filter(|entry| !Arc::ptr_eq(&entry.filter, &target))
                    .cloned()
                    .collect(),
            )
        });
        Ok(())
    }

    pub async fn send_msg_for_proxy(
        &self,
        msg: ZCPacket,
        dst_peer_id: PeerId,
    ) -> Result<(), Error> {
        self.outbound_packet_router
            .send_msg_for_proxy(msg, dst_peer_id)
            .await
    }

    pub async fn get_msg_dst_peer(&self, addr: &IpAddr) -> (Vec<PeerId>, bool) {
        self.outbound_packet_router.get_msg_dst_peer(addr).await
    }

    pub async fn get_msg_dst_peer_ipv4(&self, ipv4_addr: &Ipv4Addr) -> (Vec<PeerId>, bool) {
        self.outbound_packet_router
            .get_msg_dst_peer_ipv4(ipv4_addr)
            .await
    }

    pub async fn get_msg_dst_peer_ipv6(&self, ipv6_addr: &Ipv6Addr) -> (Vec<PeerId>, bool) {
        self.outbound_packet_router
            .get_msg_dst_peer_ipv6(ipv6_addr)
            .await
    }

    pub async fn send_msg_by_ip(
        &self,
        msg: ZCPacket,
        ip_addr: IpAddr,
        not_send_to_self: bool,
    ) -> Result<(), Error> {
        self.outbound_packet_router
            .send_msg_by_ip(msg, ip_addr, not_send_to_self)
            .await
    }

    pub(crate) async fn send_ip_burst(
        &self,
        packets: impl Iterator<Item = (ZCPacket, IpAddr, bool)>,
        runtime: &tokio::runtime::Handle,
    ) {
        let router = &self.outbound_packet_router;
        let mut ready = Vec::with_capacity(packets.size_hint().1.unwrap_or(0).min(32));
        for (packet, ip, local) in packets {
            match router.prepare_ip(packet, ip, local).await {
                Ok(Some(item)) => ready.push(item),
                Ok(None) => {}
                Err(err) => tracing::debug!(?err, "IP routing failed"),
            }
        }
        if !router.is_secure_mode_enabled {
            packet_crypto::process(&mut ready, runtime, &router.encryptor, PreparedIp::encrypt)
                .await;
        }
        for item in ready {
            if let Err(err) = router.deliver_ip(item).await {
                tracing::debug!(?err, "IP delivery failed");
            }
        }
    }

    pub async fn check_allow_kcp_to_dst(&self, dst_ip: &IpAddr) -> bool {
        self.outbound_packet_router
            .check_allow_kcp_to_dst(dst_ip)
            .await
    }

    pub async fn check_allow_quic_to_dst(&self, dst_ip: &IpAddr) -> bool {
        self.outbound_packet_router
            .check_allow_quic_to_dst(dst_ip)
            .await
    }

    pub async fn update_exit_nodes(&self, exit_nodes: Vec<IpAddr>) {
        self.exit_nodes.store(std::sync::Arc::new(exit_nodes));
    }

    /// Shares the network's current exit nodes, including later updates, while
    /// keeping this peer's route lookup and packet identity independent.
    pub(super) fn inherit_exit_nodes(&mut self, network: &Self) {
        self.exit_nodes = network.exit_nodes.clone();
        self.outbound_packet_router.exit_nodes = self.exit_nodes.clone();
    }

    fn reload_acl(&self, acl: Option<&crate::proto::acl::Acl>) {
        self.acl_filter.reload_rules(acl);
    }

    pub async fn wait(&self) {
        while !self.tasks.lock().await.is_empty() {
            crate::foundation::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    pub(crate) async fn stop(&self) {
        let mut tasks = {
            let mut task_slot = self.tasks.lock().await;
            std::mem::replace(&mut *task_slot, JoinSet::new())
        };
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        self.foreign_network_manager.stop().await;
        self.route.close().await;
        self.peer_rpc_mgr.stop().await;
        self.context.stop().await;
        self.context.stats_manager().stop_cleanup_task().await;
        self.acl_filter.stop_cleanup_task().await;
    }

    pub(crate) async fn clear_resources(&self) {
        self.stop().await;
        self.foreign_network_client.stop();
        self.peers.clear_resources().await;
        self.foreign_network_client
            .get_peer_map()
            .clear_resources()
            .await;
        self.peer_packet_process_pipeline
            .store(Arc::new(Vec::new()));
        self.nic_packet_process_pipeline.store(Arc::new(Vec::new()));

        self.peer_rpc_mgr.rpc_server().registry().unregister_all();
    }

    pub async fn close_peer_conn(
        &self,
        peer_id: PeerId,
        conn_id: &PeerConnId,
    ) -> Result<(), Error> {
        close_peer_conn(
            self.peers.as_ref(),
            &self.foreign_network_client,
            &self.foreign_network_manager,
            peer_id,
            conn_id,
        )
        .await
    }

    async fn start_peer_recv(&self) {
        let packet_recvs = self.packet_recv.lock().await.take().unwrap();
        let is_credential_node =
            self.context.network_identity().network_secret.is_none() && self.is_secure_mode_enabled;
        for packet_recv in packet_recvs {
            let router = PeerPacketRouter::new(
                packet_recv,
                self.my_peer_id,
                self.peers.clone(),
                self.peer_packet_process_pipeline.clone(),
                self.foreign_network_client.clone(),
                self.relay_peer_map.clone(),
                self.foreign_network_manager.clone(),
                self.encryptor.clone(),
                self.data_compress_algo,
                self.acl_filter.clone(),
                self.context.clone(),
                self.is_secure_mode_enabled,
                self.route.clone(),
                is_credential_node,
                self.traffic_metrics.clone(),
                self.context.stats_manager(),
                self.network_name.clone(),
                self.counters.self_tx_packets.clone(),
                self.counters.self_tx_bytes.clone(),
                self.counters.compress_tx_bytes_before.clone(),
                self.counters.compress_tx_bytes_after.clone(),
            );

            self.tasks.lock().await.spawn(router.run());
        }
    }

    pub(crate) async fn run(&self) -> Result<(), Error> {
        self.context.stats_manager().start_cleanup_task();

        if let Some(route) = self.route_algo_inst.ospf_route() {
            self.add_route(route).await;
        }

        init_packet_process_pipeline(
            &self.peer_packet_process_pipeline,
            self.nic_channel.clone(),
            self.peer_rpc_tspt.packet_sender(),
        )
        .await;
        self.peer_rpc_mgr.run();

        self.start_peer_recv().await;
        PeerMaintenanceTasks::new(
            self.peers.clone(),
            self.relay_peer_map.clone(),
            self.recent_traffic.clone(),
            self.foreign_network_client.clone(),
            self.peer_session_store.clone(),
            self.context.clone(),
            self.traffic_metrics.clone(),
        )
        .spawn_into(&self.tasks)
        .await;

        self.foreign_network_client.run().await;

        Ok(())
    }
}

#[async_trait::async_trait]
impl PeerCenterPeerManagerTrait for PeerManagerCore {
    async fn list_peers(&self) -> PeerInfoForGlobalMap {
        direct_peer_info(&[
            self.get_peer_map(),
            self.get_foreign_network_client().get_peer_map(),
        ])
        .await
    }

    fn my_peer_id(&self) -> PeerId {
        self.my_peer_id()
    }

    fn network_name(&self) -> String {
        self.network_name().to_owned()
    }

    fn get_rpc_mgr(&self) -> Weak<PeerRpcManager> {
        Arc::downgrade(&self.get_peer_rpc_mgr())
    }

    async fn list_routes(&self) -> Vec<CoreRoute> {
        self.get_route().list_routes().await
    }

    /// The flooded RoutePeerInfo advertised by `peer_id` (direct-link metrics
    /// + node bandwidth). Sync: the cost calculators read it while building
    /// route tables.
    fn get_peer_route_info(
        &self,
        peer_id: PeerId,
    ) -> Option<dokitier_proto::peer_rpc::RoutePeerInfo> {
        self.get_route().get_peer_route_info(peer_id)
    }
}

pub(crate) async fn close_peer_conn(
    peers: &PeerMap,
    foreign_network_client: &ForeignNetworkClient,
    foreign_network_manager: &ForeignNetworkManager,
    peer_id: PeerId,
    conn_id: &PeerConnId,
) -> Result<(), Error> {
    let ret = peers.close_peer_conn(peer_id, conn_id).await;
    tracing::info!("close_peer_conn in peer map: {:?}", ret);
    if ret.is_ok() || !matches!(ret.as_ref().unwrap_err(), Error::NotFound) {
        return ret;
    }

    let ret = foreign_network_client
        .get_peer_map()
        .close_peer_conn(peer_id, conn_id)
        .await;
    tracing::info!("close_peer_conn in foreign network client: {:?}", ret);
    if ret.is_ok() || !matches!(ret.as_ref().unwrap_err(), Error::NotFound) {
        return ret;
    }

    let ret = foreign_network_manager
        .close_peer_conn(peer_id, conn_id)
        .await;
    tracing::info!("close_peer_conn in foreign network manager done: {:?}", ret);
    ret
}

pub(crate) struct PeerConnectionAdmission {
    my_peer_id: PeerId,
    context: ArcPeerContext,
    peers: Arc<PeerMap>,
    foreign_network_client: Arc<ForeignNetworkClient>,
    foreign_network_manager: Arc<ForeignNetworkManager>,
    peer_session_store: Arc<PeerSessionStore>,
    recent_traffic: RecentTrafficTracker,
    reserved_my_peer_id_map: DashMap<String, PeerId>,
}

impl PeerConnectionAdmission {
    fn new(
        my_peer_id: PeerId,
        context: ArcPeerContext,
        peers: Arc<PeerMap>,
        foreign_network_client: Arc<ForeignNetworkClient>,
        foreign_network_manager: Arc<ForeignNetworkManager>,
        peer_session_store: Arc<PeerSessionStore>,
        recent_traffic: RecentTrafficTracker,
    ) -> Self {
        Self {
            my_peer_id,
            context,
            peers,
            foreign_network_client,
            foreign_network_manager,
            peer_session_store,
            recent_traffic,
            reserved_my_peer_id_map: DashMap::new(),
        }
    }

    pub async fn add_client_tunnel_with_peer_id_hint(
        &self,
        tunnel: Box<dyn Tunnel>,
        origin: PeerConnectionOrigin,
        peer_id_hint: Option<PeerId>,
    ) -> Result<(PeerId, PeerConnId), Error> {
        let mut peer = PeerConn::new_with_peer_id_hint_and_origin(
            self.my_peer_id,
            self.context.clone(),
            tunnel,
            peer_id_hint,
            self.peer_session_store.clone(),
            origin,
        );
        peer.do_handshake_as_client().await?;
        let conn_id = peer.get_conn_id();
        let peer_id = peer.get_peer_id();
        let local_identity = self.context.network_identity();
        let is_local_network =
            peer.get_network_identity().network_name == local_identity.network_name;
        if origin == PeerConnectionOrigin::Attached && !is_local_network {
            return Err(Error::SecretKeyError(
                "attached ring peer must belong to the local network".to_string(),
            ));
        }
        if is_local_network {
            let local_secure_mode = self
                .context
                .secure_mode()
                .as_ref()
                .map(|cfg| cfg.enabled)
                .unwrap_or(false);
            let peer_id = add_new_peer_conn(
                self.peers.as_ref(),
                &local_identity,
                local_secure_mode,
                peer,
            )
            .await?;
            self.recent_traffic.clear(peer_id);
        } else {
            self.foreign_network_client.add_new_peer_conn(peer).await?;
        }
        Ok((peer_id, conn_id))
    }

    fn release_reserved_peer_id(&self, network_name: &str) {
        self.reserved_my_peer_id_map.remove(network_name);
        shrink_dashmap(&self.reserved_my_peer_id_map, None);
    }

    #[tracing::instrument(ret, skip(self, tunnel))]
    async fn add_tunnel_as_server_with_origin(
        &self,
        tunnel: Box<dyn Tunnel>,
        origin: PeerConnectionOrigin,
    ) -> Result<(PeerId, PeerConnId), Error> {
        tracing::info!("add tunnel as server start");
        let resolved_remote_addr = tunnel.info().and_then(|info| info.resolved_remote_addr);
        check_resolved_remote_addr_not_from_virtual_network(&self.context, resolved_remote_addr)?;

        let mut conn = PeerConn::new_with_peer_id_hint_and_origin(
            self.my_peer_id,
            self.context.clone(),
            tunnel,
            None,
            self.peer_session_store.clone(),
            origin,
        );
        let mut reserved_peer_id_network_name = None;
        let handshake_ret = conn
            .do_handshake_as_server_ext(|peer, network_name: &str| {
                if network_name == self.context.network_identity().network_name {
                    return Ok(());
                }

                let mut peer_id = self
                    .foreign_network_manager
                    .get_network_peer_id(network_name);
                if peer_id.is_none() {
                    reserved_peer_id_network_name = Some(network_name.to_string());
                    peer_id = Some(
                        *self
                            .reserved_my_peer_id_map
                            .entry(network_name.to_string())
                            .or_insert_with(random_peer_id)
                            .value(),
                    );
                }
                peer.set_peer_id(peer_id.unwrap());

                tracing::info!(
                    ?peer_id,
                    ?network_name,
                    "handshake as server with foreign network, new peer id: {}, peer id in foreign manager: {:?}",
                    peer.get_my_peer_id(), peer_id
                );

                Ok(())
            })
            .await;

        if let Err(err) = handshake_ret {
            if let Some(network_name) = reserved_peer_id_network_name {
                self.release_reserved_peer_id(&network_name);
            }
            return Err(err);
        }

        let peer_identity = conn.get_network_identity();
        let peer_network_name = peer_identity.network_name.clone();
        let local_identity = self.context.network_identity();
        let is_local_network = peer_network_name == local_identity.network_name;
        if origin == PeerConnectionOrigin::Attached && !is_local_network {
            self.release_reserved_peer_id(&peer_network_name);
            return Err(Error::SecretKeyError(
                "attached ring peer must belong to the local network".to_string(),
            ));
        }
        let peer_id = conn.get_peer_id();
        let conn_id = conn.get_conn_id();
        let trusted_foreign_credential =
            matches!(conn.get_peer_identity_type(), PeerIdentityType::Credential)
                && self
                    .foreign_network_manager
                    .is_existing_credential_pubkey_trusted(
                        &peer_network_name,
                        &conn.get_conn_info().noise_remote_static_pubkey,
                    );
        let foreign_network_allowed =
            conn.matches_local_network_secret() || trusted_foreign_credential;

        if !is_local_network && self.context.flags().private_mode && !foreign_network_allowed {
            self.release_reserved_peer_id(&peer_network_name);
            return Err(Error::SecretKeyError(
                "private mode is turned on, foreign network secret mismatch".to_string(),
            ));
        }

        let add_peer_ret = if is_local_network {
            let local_secure_mode = self
                .context
                .secure_mode()
                .as_ref()
                .map(|cfg| cfg.enabled)
                .unwrap_or(false);
            match add_new_peer_conn(
                self.peers.as_ref(),
                &local_identity,
                local_secure_mode,
                conn,
            )
            .await
            {
                Ok(peer_id) => {
                    self.recent_traffic.clear(peer_id);
                    Ok(())
                }
                Err(err) => Err(err),
            }
        } else {
            self.foreign_network_manager.add_peer_conn(conn).await
        };

        if let Err(err) = add_peer_ret {
            self.release_reserved_peer_id(&peer_network_name);
            return Err(err);
        }

        self.release_reserved_peer_id(&peer_network_name);

        tracing::info!("add tunnel as server done");
        Ok((peer_id, conn_id))
    }
}

// Keep lazy-p2p demand alive across the 5s task rescan interval and a full on-demand
// connect attempt, without retaining extra per-task state in the hot path.
pub(crate) const RECENT_HAVE_TRAFFIC_TTL: Duration = Duration::from_secs(30);

pub(crate) fn should_mark_recent_traffic_for_fanout(total_dst_peers: usize) -> bool {
    total_dst_peers <= 1
}

fn gc_recent_traffic_entries<F>(
    recent_have_traffic: &DashMap<PeerId, Instant>,
    now: Instant,
    mut has_directly_connected_conn: F,
) where
    F: FnMut(PeerId) -> bool,
{
    let mut to_remove = Vec::new();
    for entry in recent_have_traffic.iter() {
        let peer_id = *entry.key();
        let expired = now.saturating_duration_since(*entry.value()) > RECENT_HAVE_TRAFFIC_TTL;
        if expired || has_directly_connected_conn(peer_id) {
            to_remove.push(peer_id);
        }
    }

    if !to_remove.is_empty() {
        for peer_id in to_remove {
            recent_have_traffic.remove(&peer_id);
        }
        shrink_dashmap(recent_have_traffic, None);
    }
}

#[derive(Clone)]
pub(crate) struct RecentTrafficTracker {
    my_peer_id: PeerId,
    recent_have_traffic: Arc<DashMap<PeerId, Instant>>,
    p2p_demand_notify: Arc<ExternalTaskSignal>,
}

impl RecentTrafficTracker {
    pub fn new(my_peer_id: PeerId) -> Self {
        Self {
            my_peer_id,
            recent_have_traffic: Arc::new(DashMap::new()),
            p2p_demand_notify: Arc::new(ExternalTaskSignal::new()),
        }
    }

    pub fn mark<F>(
        &self,
        dst_peer_id: PeerId,
        disable_p2p: bool,
        lazy_p2p: bool,
        mut has_directly_connected_conn: F,
    ) where
        F: FnMut(PeerId) -> bool,
    {
        if dst_peer_id == self.my_peer_id {
            return;
        }

        if disable_p2p || !lazy_p2p || has_directly_connected_conn(dst_peer_id) {
            return;
        }

        let now = Instant::now();
        if let Some(mut last_seen) = self.recent_have_traffic.get_mut(&dst_peer_id) {
            let should_notify = now.saturating_duration_since(*last_seen) > RECENT_HAVE_TRAFFIC_TTL;
            *last_seen = now;
            if !should_notify {
                return;
            }
        } else {
            self.recent_have_traffic.insert(dst_peer_id, now);
        }
        self.p2p_demand_notify.notify();
    }

    pub fn has<F>(&self, peer_id: PeerId, now: Instant, mut has_directly_connected_conn: F) -> bool
    where
        F: FnMut(PeerId) -> bool,
    {
        if has_directly_connected_conn(peer_id) {
            return false;
        }

        self.recent_have_traffic
            .get(&peer_id)
            .map(|last_seen| now.saturating_duration_since(*last_seen) <= RECENT_HAVE_TRAFFIC_TTL)
            .unwrap_or(false)
    }

    pub fn clear(&self, peer_id: PeerId) {
        self.recent_have_traffic.remove(&peer_id);
    }

    pub fn gc<F>(&self, now: Instant, has_directly_connected_conn: F)
    where
        F: FnMut(PeerId) -> bool,
    {
        gc_recent_traffic_entries(
            self.recent_have_traffic.as_ref(),
            now,
            has_directly_connected_conn,
        );
    }

    pub fn p2p_demand_notify(&self) -> Arc<ExternalTaskSignal> {
        self.p2p_demand_notify.clone()
    }
}

pub(crate) struct PeerMaintenanceTasks {
    peer_map: Arc<PeerMap>,
    relay_peer_map: Arc<RelayPeerMap>,
    recent_traffic: RecentTrafficTracker,
    foreign_network_client: Arc<ForeignNetworkClient>,
    peer_session_store: Arc<PeerSessionStore>,
    context: ArcPeerContext,
    traffic_metrics: Arc<TrafficMetricRecorder>,
}

impl PeerMaintenanceTasks {
    pub fn new(
        peer_map: Arc<PeerMap>,
        relay_peer_map: Arc<RelayPeerMap>,
        recent_traffic: RecentTrafficTracker,
        foreign_network_client: Arc<ForeignNetworkClient>,
        peer_session_store: Arc<PeerSessionStore>,
        context: ArcPeerContext,
        traffic_metrics: Arc<TrafficMetricRecorder>,
    ) -> Self {
        Self {
            peer_map,
            relay_peer_map,
            recent_traffic,
            foreign_network_client,
            peer_session_store,
            context,
            traffic_metrics,
        }
    }

    pub async fn spawn_into(self, tasks: &Mutex<JoinSet<()>>) {
        self.spawn_clean_peer_without_conn_routine(tasks).await;
        self.spawn_relay_session_gc_routine(tasks).await;
        self.spawn_recent_traffic_gc_routine(tasks).await;
        self.spawn_peer_session_gc_routine(tasks).await;
        self.spawn_credential_gc_routine(tasks).await;
        self.spawn_traffic_metrics_gc_routine(tasks).await;
    }

    async fn spawn_clean_peer_without_conn_routine(&self, tasks: &Mutex<JoinSet<()>>) {
        let peer_map = self.peer_map.clone();
        tasks.lock().await.spawn(async move {
            loop {
                peer_map.clean_peer_without_conn().await;
                crate::foundation::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        });
    }

    async fn spawn_relay_session_gc_routine(&self, tasks: &Mutex<JoinSet<()>>) {
        let relay_peer_map = self.relay_peer_map.clone();
        tasks.lock().await.spawn(async move {
            loop {
                relay_peer_map.evict_idle_sessions(std::time::Duration::from_secs(60));
                crate::foundation::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });
    }

    async fn spawn_recent_traffic_gc_routine(&self, tasks: &Mutex<JoinSet<()>>) {
        let recent_traffic = self.recent_traffic.clone();
        let peers = self.peer_map.clone();
        let foreign_network_client = self.foreign_network_client.clone();
        tasks.lock().await.spawn(async move {
            loop {
                recent_traffic.gc(Instant::now(), |peer_id| {
                    if let Some(peer) = peers.get_peer_by_id(peer_id) {
                        peer.has_directly_connected_conn()
                    } else {
                        foreign_network_client.get_peer_map().has_peer(peer_id)
                    }
                });
                crate::foundation::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });
    }

    async fn spawn_peer_session_gc_routine(&self, tasks: &Mutex<JoinSet<()>>) {
        let peer_session_store = self.peer_session_store.clone();
        tasks.lock().await.spawn(async move {
            loop {
                crate::foundation::time::sleep(std::time::Duration::from_secs(60)).await;
                peer_session_store.evict_unused_sessions();
            }
        });
    }

    async fn spawn_credential_gc_routine(&self, tasks: &Mutex<JoinSet<()>>) {
        let context = self.context.clone();
        let peer_map = self.peer_map.clone();
        tasks.lock().await.spawn(async move {
            loop {
                if context.network_identity().network_secret.is_some() {
                    if context.remove_expired_credentials() {
                        context.issue_credential_changed();
                    }

                    let network_name = context.network_name();
                    close_untrusted_credential_peers(
                        peer_map.as_ref(),
                        &network_name,
                        |pubkey, network_name| context.is_pubkey_trusted(pubkey, network_name),
                    )
                    .await;
                }
                crate::foundation::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
    }

    async fn spawn_traffic_metrics_gc_routine(&self, tasks: &Mutex<JoinSet<()>>) {
        let Some(mut event_receiver) = self.context.subscribe_peer_events() else {
            return;
        };
        let context = self.context.clone();
        let traffic_metrics = self.traffic_metrics.clone();
        tasks.lock().await.spawn(async move {
            loop {
                match event_receiver.recv().await {
                    Ok(super::context::PeerContextEvent::PeerRemoved(peer_id)) => {
                        traffic_metrics.remove_peer(peer_id);
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "traffic metrics GC receiver lagged; clearing peer cache to avoid stale metric attribution"
                        );
                        traffic_metrics.clear_peer_cache();
                        let Some(new_receiver) = context.subscribe_peer_events() else {
                            break;
                        };
                        event_receiver = new_receiver;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
}

pub(crate) async fn try_compress_and_encrypt(
    compress_algo: CompressorAlgo,
    encryptor: &Arc<dyn Encryptor + 'static>,
    msg: &mut ZCPacket,
    secure_mode_enabled: bool,
) -> Result<(), Error> {
    let compressor = DefaultCompressor {};
    compressor
        .compress(msg, compress_algo)
        .await
        .with_context(|| "compress failed")?;
    if !secure_mode_enabled {
        encryptor.encrypt(msg).with_context(|| "encrypt failed")?;
    }
    Ok(())
}

mod packet_crypto;

struct PreparedIp {
    msg: ZCPacket,
    packet_policy: PeerPacketPolicy,
    destination: IpDestination,
}

impl PreparedIp {
    fn encrypt(cipher: &dyn Encryptor, item: &mut Self) -> Result<(), crate::tunnel::encrypt::Error> {
        // A filter-directed packet has already completed its own processing.
        if matches!(item.destination, IpDestination::Routed { .. }) {
            cipher.encrypt(&mut item.msg)?;
        }
        Ok(())
    }
}

enum IpDestination {
    Filter(PeerId),
    Routed {
        dst_peers: Vec<PeerId>,
        ip_addr: IpAddr,
        is_exit_node: bool,
        not_send_to_self: bool,
    },
}

struct PeerOutboundPacketRouterCounters {
    self_tx_packets: CounterHandle,
    self_tx_bytes: CounterHandle,
    compress_tx_bytes_before: CounterHandle,
    compress_tx_bytes_after: CounterHandle,
}

pub(crate) struct PeerOutboundPacketRouter {
    my_peer_id: PeerId,
    context: ArcPeerContext,
    host_routing: HostRoutingPolicy,
    peers: Arc<PeerMap>,
    route: ArcRoute,
    foreign_network_client: Arc<ForeignNetworkClient>,
    relay_peer_map: Arc<RelayPeerMap>,
    nic_packet_process_pipeline: NicPacketPipeline,
    encryptor: Arc<dyn Encryptor>,
    data_compress_algo: CompressorAlgo,
    exit_nodes: Arc<ArcSwap<Vec<IpAddr>>>,
    recent_traffic: RecentTrafficTracker,
    traffic_metrics: Arc<TrafficMetricRecorder>,
    acl_filter: Arc<AclFilter>,
    is_secure_mode_enabled: bool,
    counters: PeerOutboundPacketRouterCounters,
}

impl PeerOutboundPacketRouter {
    #[allow(clippy::too_many_arguments)]
    fn new(
        my_peer_id: PeerId,
        context: ArcPeerContext,
        peers: Arc<PeerMap>,
        route: ArcRoute,
        foreign_network_client: Arc<ForeignNetworkClient>,
        relay_peer_map: Arc<RelayPeerMap>,
        nic_packet_process_pipeline: NicPacketPipeline,
        encryptor: Arc<dyn Encryptor>,
        data_compress_algo: CompressorAlgo,
        exit_nodes: Arc<ArcSwap<Vec<IpAddr>>>,
        recent_traffic: RecentTrafficTracker,
        traffic_metrics: Arc<TrafficMetricRecorder>,
        acl_filter: Arc<AclFilter>,
        is_secure_mode_enabled: bool,
        self_tx_packets: CounterHandle,
        self_tx_bytes: CounterHandle,
        compress_tx_bytes_before: CounterHandle,
        compress_tx_bytes_after: CounterHandle,
    ) -> Self {
        let host_routing = context.host_routing_policy();
        Self {
            my_peer_id,
            context,
            host_routing,
            peers,
            route,
            foreign_network_client,
            relay_peer_map,
            nic_packet_process_pipeline,
            encryptor,
            data_compress_algo,
            exit_nodes,
            recent_traffic,
            traffic_metrics,
            acl_filter,
            is_secure_mode_enabled,
            counters: PeerOutboundPacketRouterCounters {
                self_tx_packets,
                self_tx_bytes,
                compress_tx_bytes_before,
                compress_tx_bytes_after,
            },
        }
    }

    fn has_directly_connected_conn(&self, peer_id: PeerId) -> bool {
        if let Some(peer) = self.peers.get_peer_by_id(peer_id) {
            peer.has_directly_connected_conn()
        } else {
            self.foreign_network_client.get_peer_map().has_peer(peer_id)
        }
    }

    fn mark_recent_traffic_with_policy(
        &self,
        dst_peer_id: PeerId,
        packet_policy: PeerPacketPolicy,
    ) {
        self.recent_traffic.mark(
            dst_peer_id,
            packet_policy.disable_p2p,
            packet_policy.lazy_p2p,
            |peer_id| self.has_directly_connected_conn(peer_id),
        );
    }

    async fn run_nic_packet_process_pipeline(&self, data: &mut ZCPacket) -> bool {
        // Enforce ACL for outbound (NIC-originated) packets. If ACL denies, stop processing.
        if !self.acl_filter.process_packet_with_acl(
            data,
            false,
            None,
            |_| false,
            self.route.as_ref(),
        ) {
            if diag_sample() {
                tracing::warn!(target: "CORE", payload_len = data.buf_len(), "nic packet dropped by acl");
            }
            return false;
        }

        let pipelines = self.nic_packet_process_pipeline.load_full();
        for pipeline in pipelines.iter().rev() {
            if let Some(filter) = pipeline.filter_if_active() {
                let _ = filter.try_process_packet_from_nic(data).await;
            }
        }

        true
    }

    fn check_p2p_only_before_send(
        &self,
        dst_peer_id: PeerId,
        packet_policy: PeerPacketPolicy,
    ) -> Result<(), Error> {
        if packet_policy.p2p_only && !self.peers.has_peer(dst_peer_id) {
            return Err(Error::RouteError(None));
        }
        Ok(())
    }

    async fn check_allow_wrapped_proxy_to_dst(
        &self,
        dst_ip: &IpAddr,
        dst_allows_input: impl Fn(crate::proto::common::PeerFeatureFlag) -> bool,
        next_hop_disables_relay: impl Fn(crate::proto::common::PeerFeatureFlag) -> bool,
    ) -> bool {
        let Some(dst_peer_id) = self.route.get_peer_id_by_ip(dst_ip).await else {
            return false;
        };
        let Some(peer_info) = self.route.get_peer_info(dst_peer_id).await else {
            return false;
        };

        if !peer_info
            .feature_flag
            .map(dst_allows_input)
            .unwrap_or(false)
        {
            return false;
        }

        let next_hop_policy = get_next_hop_policy(self.context.flags().latency_first);
        let Some(next_hop_id) = self
            .route
            .get_next_hop_with_policy(dst_peer_id, next_hop_policy)
            .await
        else {
            return false;
        };

        if next_hop_id == dst_peer_id {
            return true;
        }

        let Some(next_hop_info) = self.route.get_peer_info(next_hop_id).await else {
            return false;
        };

        !next_hop_info
            .feature_flag
            .map(next_hop_disables_relay)
            .unwrap_or(false)
    }

    pub async fn check_allow_kcp_to_dst(&self, dst_ip: &IpAddr) -> bool {
        self.check_allow_wrapped_proxy_to_dst(
            dst_ip,
            |feature_flag| feature_flag.kcp_input,
            |feature_flag| feature_flag.no_relay_kcp,
        )
        .await
    }

    pub async fn check_allow_quic_to_dst(&self, dst_ip: &IpAddr) -> bool {
        self.check_allow_wrapped_proxy_to_dst(
            dst_ip,
            |feature_flag| feature_flag.quic_input,
            |feature_flag| feature_flag.no_relay_quic,
        )
        .await
    }

    pub async fn send_msg_for_proxy(
        &self,
        mut msg: ZCPacket,
        dst_peer_id: PeerId,
    ) -> Result<(), Error> {
        let packet_policy = self.context.packet_policy();
        self.mark_recent_traffic_with_policy(dst_peer_id, packet_policy);
        self.check_p2p_only_before_send(dst_peer_id, packet_policy)?;

        if msg.peer_manager_header().unwrap().packet_type == PacketType::Data as u8 {
            msg.flow_key = crate::packet::flow::parse_flow_key(&msg);
        }

        self.counters
            .compress_tx_bytes_before
            .add(msg.buf_len() as u64);

        self.relay_peer_map
            .ip_hops
            .prepare(&mut msg, packet_policy.packet_ttl);
        try_compress_and_encrypt(
            self.data_compress_algo,
            &self.encryptor,
            &mut msg,
            self.is_secure_mode_enabled,
        )
        .await?;

        self.counters
            .compress_tx_bytes_after
            .add(msg.buf_len() as u64);

        let msg_len = msg.buf_len() as u64;
        let result = send_msg_internal(
            self.peers.as_ref(),
            &self.foreign_network_client,
            &self.relay_peer_map,
            Some(&self.traffic_metrics),
            msg,
            dst_peer_id,
            packet_policy,
            None,
        )
        .await;
        if result.is_ok() {
            self.counters.self_tx_bytes.add(msg_len);
            self.counters.self_tx_packets.inc();
        }
        result
    }

    pub async fn get_msg_dst_peer(&self, addr: &IpAddr) -> (Vec<PeerId>, bool) {
        match addr {
            IpAddr::V4(ipv4_addr) => self.get_msg_dst_peer_ipv4(ipv4_addr).await,
            IpAddr::V6(ipv6_addr) => self.get_msg_dst_peer_ipv6(ipv6_addr).await,
        }
    }

    fn is_all_peers_broadcast_ipv4(&self, ipv4_addr: &Ipv4Addr) -> bool {
        let network_length = self
            .context
            .ipv4()
            .map(|x| x.network_length())
            .unwrap_or(24);
        let ipv4_inet = cidr::Ipv4Inet::new(*ipv4_addr, network_length).unwrap();
        ipv4_addr.is_broadcast()
            || ipv4_addr.is_multicast()
            || *ipv4_addr == ipv4_inet.last_address()
    }

    fn is_all_peers_broadcast_ipv6(&self, ipv6_addr: &Ipv6Addr) -> bool {
        let network_length = self
            .context
            .ipv6()
            .map(|x| x.network_length())
            .unwrap_or(64);
        let ipv6_inet = cidr::Ipv6Inet::new(*ipv6_addr, network_length).unwrap();
        ipv6_addr.is_multicast() || *ipv6_addr == ipv6_inet.last_address()
    }

    fn select_ipv4_broadcast_peers<'a>(
        routes: impl IntoIterator<Item = &'a CoreRoute>,
        my_peer_id: PeerId,
    ) -> Vec<PeerId> {
        routes
            .into_iter()
            .filter_map(|route| {
                (route.peer_id != my_peer_id && route.ipv4_addr.is_some()).then_some(route.peer_id)
            })
            .collect()
    }

    pub async fn get_msg_dst_peer_ipv4(&self, ipv4_addr: &Ipv4Addr) -> (Vec<PeerId>, bool) {
        let mut is_exit_node = false;
        let mut dst_peers = vec![];
        if self.is_all_peers_broadcast_ipv4(ipv4_addr) {
            dst_peers.extend(Self::select_ipv4_broadcast_peers(
                &self.peers.list_route_infos().await,
                self.my_peer_id,
            ));
        } else if let Some(peer_id) = self.peers.get_peer_id_by_ipv4(ipv4_addr).await {
            dst_peers.push(peer_id);
        } else if !self
            .context
            .is_ip_in_same_network(&std::net::IpAddr::V4(*ipv4_addr))
        {
            for exit_node in self.exit_nodes.load().iter() {
                let IpAddr::V4(exit_node) = exit_node else {
                    continue;
                };
                if let Some(peer_id) = self.peers.get_peer_id_by_ipv4(exit_node).await {
                    dst_peers.push(peer_id);
                    is_exit_node = true;
                    break;
                }
            }
        }
        if self.host_routing.local_exit_node_fallback
            && dst_peers.is_empty()
            && !self
                .context
                .is_ip_in_same_network(&std::net::IpAddr::V4(*ipv4_addr))
        {
            tracing::trace!(
                %ipv4_addr,
                "no peer route for external IPv4; use local exit-node fallback"
            );
            dst_peers.push(self.my_peer_id);
            is_exit_node = true;
        }
        (dst_peers, is_exit_node)
    }

    pub async fn get_msg_dst_peer_ipv6(&self, ipv6_addr: &Ipv6Addr) -> (Vec<PeerId>, bool) {
        let mut is_exit_node = false;
        let mut dst_peers = vec![];
        if self.is_all_peers_broadcast_ipv6(ipv6_addr) {
            dst_peers.extend(self.peers.list_routes().await.iter().map(|x| *x.key()));
        } else if let Some(peer_id) = self.peers.get_peer_id_by_ipv6(ipv6_addr).await {
            dst_peers.push(peer_id);
        } else if !ipv6_addr.is_unicast_link_local()
            && let Some(peer_id) = self.route.get_public_ipv6_gateway_peer_id().await
        {
            dst_peers.push(peer_id);
        } else if !ipv6_addr.is_unicast_link_local() {
            // NOTE: never route link local address to exit node.
            for exit_node in self.exit_nodes.load().iter() {
                let IpAddr::V6(exit_node) = exit_node else {
                    continue;
                };
                if let Some(peer_id) = self.peers.get_peer_id_by_ipv6(exit_node).await {
                    dst_peers.push(peer_id);
                    is_exit_node = true;
                    break;
                }
            }
        }

        (dst_peers, is_exit_node)
    }

    pub async fn send_msg_by_ip(
        &self,
        msg: ZCPacket,
        ip_addr: IpAddr,
        not_send_to_self: bool,
    ) -> Result<(), Error> {
        let Some(mut item) = self.prepare_ip(msg, ip_addr, not_send_to_self).await? else {
            return Ok(());
        };
        if !self.is_secure_mode_enabled {
            PreparedIp::encrypt(self.encryptor.as_ref(), &mut item).context("encrypt failed")?;
        }
        self.deliver_ip(item).await
    }

    async fn prepare_ip(
        &self,
        mut msg: ZCPacket,
        mut ip_addr: IpAddr,
        not_send_to_self: bool,
    ) -> Result<Option<PreparedIp>, Error> {
        tracing::trace!(
            "do send_msg in peer manager, msg: {:?}, ip_addr: {}",
            msg,
            ip_addr
        );
        if diag_sample() {
            tracing::info!(target: "CORE", dst = %ip_addr, "send_msg_by_ip entry");
        }

        msg.fill_peer_manager_hdr(self.my_peer_id, 0, PacketType::Data as u8);
        let filters_registered = !self.nic_packet_process_pipeline.load().is_empty();
        if !self.run_nic_packet_process_pipeline(&mut msg).await {
            return Ok(None);
        }

        if filters_registered
            && let Ok(meta) = crate::instance::packet_io::parse_ip_packet(msg.payload())
            && meta.destination != ip_addr
        {
            tracing::trace!(
                original_dst = %ip_addr,
                new_dst = %meta.destination,
                "destination rewritten by nic packet filter"
            );
            ip_addr = meta.destination;
        }

        msg.flow_key = crate::packet::flow::parse_flow_key(&msg);

        let packet_policy = self.context.packet_policy();
        let cur_to_peer_id = msg.peer_manager_header().unwrap().to_peer_id.into();
        if cur_to_peer_id != 0 {
            return Ok(Some(PreparedIp {
                msg,
                packet_policy,
                destination: IpDestination::Filter(cur_to_peer_id),
            }));
        }

        let (dst_peers, is_exit_node) = match ip_addr {
            IpAddr::V4(ipv4_addr) => self.get_msg_dst_peer_ipv4(&ipv4_addr).await,
            IpAddr::V6(ipv6_addr) => self.get_msg_dst_peer_ipv6(&ipv6_addr).await,
        };

        if dst_peers.is_empty() {
            if diag_sample() {
                let runtime_exit_nodes = self.exit_nodes.load().to_vec();
                tracing::info!(
                    target: "CORE",
                    dst = %ip_addr,
                    ?runtime_exit_nodes,
                    "tun packet unroutable: no peer id for ip"
                );
            }
            return Ok(None);
        }

        if is_exit_node && diag_sample() {
            tracing::info!(
                target: "CORE",
                dst = %ip_addr,
                exit_peer = ?dst_peers,
                "tun packet resolved to exit node"
            );
        }

        self.counters
            .compress_tx_bytes_before
            .add(msg.buf_len() as u64);

        self.relay_peer_map
            .ip_hops
            .prepare(&mut msg, packet_policy.packet_ttl);
        if !matches!(self.data_compress_algo, CompressorAlgo::None) {
            DefaultCompressor::new()
                .compress(&mut msg, self.data_compress_algo)
                .await
                .context("compress failed")?;
        }
        Ok(Some(PreparedIp {
            msg,
            packet_policy,
            destination: IpDestination::Routed {
                dst_peers,
                ip_addr,
                is_exit_node,
                not_send_to_self,
            },
        }))
    }

    async fn deliver_ip(&self, item: PreparedIp) -> Result<(), Error> {
        let PreparedIp {
            mut msg,
            packet_policy,
            destination,
        } = item;
        let (dst_peers, ip_addr, is_exit_node, not_send_to_self) = match destination {
            IpDestination::Routed {
                dst_peers,
                ip_addr,
                is_exit_node,
                not_send_to_self,
            } => (dst_peers, ip_addr, is_exit_node, not_send_to_self),
            IpDestination::Filter(cur_to_peer_id) => {
                self.mark_recent_traffic_with_policy(cur_to_peer_id, packet_policy);
                return send_msg_internal(
                    self.peers.as_ref(),
                    &self.foreign_network_client,
                    &self.relay_peer_map,
                    Some(&self.traffic_metrics),
                    msg,
                    cur_to_peer_id,
                    packet_policy,
                    None,
                )
                .await;
            }
        };

        self.counters
            .compress_tx_bytes_after
            .add(msg.buf_len() as u64);

        msg.mut_peer_manager_header()
            .unwrap()
            .set_latency_first(packet_policy.latency_first)
            .set_exit_node(is_exit_node);

        let mut errs: Vec<Error> = vec![];
        let mut msg = Some(msg);
        let total_dst_peers = dst_peers.len();
        let should_mark_recent_traffic = should_mark_recent_traffic_for_fanout(total_dst_peers);
        for (i, peer_id) in dst_peers.iter().enumerate() {
            if should_mark_recent_traffic {
                self.mark_recent_traffic_with_policy(*peer_id, packet_policy);
            }
            if let Err(e) = self.check_p2p_only_before_send(*peer_id, packet_policy) {
                if diag_sample() {
                    tracing::warn!(target: "CORE", ?e, dst = %ip_addr, ?peer_id, "send skipped by p2p-only policy");
                }
                errs.push(e);
                continue;
            }

            let mut msg = if i == total_dst_peers - 1 {
                msg.take().unwrap()
            } else {
                msg.clone().unwrap()
            };

            let hdr = msg.mut_peer_manager_header().unwrap();
            hdr.to_peer_id.set(*peer_id);

            if !self.host_routing.local_exit_node_fallback
                && not_send_to_self
                && *peer_id == self.my_peer_id
                && !self.context.is_ip_local_virtual_ip(&ip_addr)
            {
                // Keep the loop-prevention flags for proxy-induced self-delivery where
                // the destination is not this node's own EasyTier-managed IP.
                hdr.set_not_send_to_tun(true);
                hdr.set_no_proxy(true);
            }

            self.counters.self_tx_bytes.add(msg.buf_len() as u64);
            self.counters.self_tx_packets.inc();

            if let Err(e) = send_msg_internal(
                self.peers.as_ref(),
                &self.foreign_network_client,
                &self.relay_peer_map,
                Some(&self.traffic_metrics),
                msg,
                *peer_id,
                packet_policy,
                None,
            )
            .await
            {
                errs.push(e);
            }
        }

        tracing::trace!(?dst_peers, "do send_msg in peer manager done");

        if errs.is_empty() {
            Ok(())
        } else {
            tracing::error!(?errs, "send_msg has error");
            Err(anyhow::anyhow!("send_msg has error: {:?}", errs).into())
        }
    }
}

struct PeerPacketRouterCounters {
    self_tx_packets: CounterHandle,
    self_tx_bytes: CounterHandle,
    self_rx_packets: CounterHandle,
    self_rx_bytes: CounterHandle,
    forward_data_tx_packets: CounterHandle,
    forward_data_tx_bytes: CounterHandle,
    forward_control_tx_packets: CounterHandle,
    forward_control_tx_bytes: CounterHandle,
    compress_tx_bytes_before: CounterHandle,
    compress_tx_bytes_after: CounterHandle,
    compress_rx_bytes_before: CounterHandle,
    compress_rx_bytes_after: CounterHandle,
}

pub(crate) struct PeerPacketRouter {
    packet_recv: PacketRecvChanReceiver,
    my_peer_id: PeerId,
    peers: Arc<PeerMap>,
    peer_packet_process_pipeline: PeerPacketPipeline,
    foreign_client: Arc<ForeignNetworkClient>,
    relay_peer_map: Arc<RelayPeerMap>,
    foreign_network_manager: Arc<ForeignNetworkManager>,
    encryptor: Arc<dyn Encryptor>,
    compress_algo: CompressorAlgo,
    acl_filter: Arc<AclFilter>,
    context: ArcPeerContext,
    secure_mode_enabled: bool,
    route: ArcRoute,
    is_credential_node: bool,
    traffic_metrics: Arc<TrafficMetricRecorder>,
    stats_mgr: Arc<StatsManager>,
    counters: PeerPacketRouterCounters,
}

impl PeerPacketRouter {
    fn packet_ttl(&self) -> u8 {
        self.context.packet_ttl()
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        packet_recv: PacketRecvChanReceiver,
        my_peer_id: PeerId,
        peers: Arc<PeerMap>,
        peer_packet_process_pipeline: PeerPacketPipeline,
        foreign_client: Arc<ForeignNetworkClient>,
        relay_peer_map: Arc<RelayPeerMap>,
        foreign_network_manager: Arc<ForeignNetworkManager>,
        encryptor: Arc<dyn Encryptor>,
        compress_algo: CompressorAlgo,
        acl_filter: Arc<AclFilter>,
        context: ArcPeerContext,
        secure_mode_enabled: bool,
        route: ArcRoute,
        is_credential_node: bool,
        traffic_metrics: Arc<TrafficMetricRecorder>,
        stats_mgr: Arc<StatsManager>,
        network_name: String,
        self_tx_packets: CounterHandle,
        self_tx_bytes: CounterHandle,
        compress_tx_bytes_before: CounterHandle,
        compress_tx_bytes_after: CounterHandle,
    ) -> Self {
        let label_set = LabelSet::new().with_label_type(LabelType::NetworkName(network_name));
        Self {
            packet_recv,
            my_peer_id,
            peers,
            peer_packet_process_pipeline,
            foreign_client,
            relay_peer_map,
            foreign_network_manager,
            encryptor,
            compress_algo,
            acl_filter,
            context,
            secure_mode_enabled,
            route,
            is_credential_node,
            traffic_metrics,
            stats_mgr: stats_mgr.clone(),
            counters: PeerPacketRouterCounters {
                self_tx_packets,
                self_tx_bytes,
                self_rx_bytes: stats_mgr
                    .get_counter(MetricName::TrafficBytesSelfRx, label_set.clone()),
                self_rx_packets: stats_mgr
                    .get_counter(MetricName::TrafficPacketsSelfRx, label_set.clone()),
                forward_data_tx_bytes: stats_mgr
                    .get_counter(MetricName::TrafficBytesForwarded, label_set.clone()),
                forward_data_tx_packets: stats_mgr
                    .get_counter(MetricName::TrafficPacketsForwarded, label_set.clone()),
                forward_control_tx_bytes: stats_mgr
                    .get_counter(MetricName::TrafficControlBytesForwarded, label_set.clone()),
                forward_control_tx_packets: stats_mgr.get_counter(
                    MetricName::TrafficControlPacketsForwarded,
                    label_set.clone(),
                ),
                compress_tx_bytes_before,
                compress_tx_bytes_after,
                compress_rx_bytes_before: stats_mgr
                    .get_counter(MetricName::CompressionBytesRxBefore, label_set.clone()),
                compress_rx_bytes_after: stats_mgr
                    .get_counter(MetricName::CompressionBytesRxAfter, label_set),
            },
        }
    }

    pub async fn run(mut self) {
        tracing::trace!("start_peer_recv");
        // Drain only packets already queued. One worker retains ordering for
        // each peer pair. recv_many participates in Tokio's cooperative budget.
        const ROUTER_BATCH: usize = 32;
        let mut batch = Vec::with_capacity(ROUTER_BATCH);
        let runtime = tokio::runtime::Handle::current();
        let mut local = Vec::new();
        while self.packet_recv.0.recv_many(&mut batch, ROUTER_BATCH).await != 0 {
            // Only independent, locally addressed encrypted data may be opened
            // ahead of routing. Control, relayed, TTL-tagged and replay-checked
            // session packets always retain their original processing order.
            if !self.secure_mode_enabled
                && packet_crypto::can_split(batch.len(), &runtime)
                && batch
                    .iter()
                    .all(|env| packet_crypto::local_data(&env.packet, self.my_peer_id))
            {
                local.extend(batch.drain(..).map(|env| (env.packet.buf_len(), env)));
                packet_crypto::process(
                    &mut local,
                    &runtime,
                    &self.encryptor,
                    |cipher, (_, env)| cipher.decrypt(&mut env.packet),
                )
                .await;
                for (wire_len, env) in local.drain(..) {
                    self.handle_packet(
                        env.packet,
                        self.context.disable_relay_data(),
                        env.ingress,
                        Some(wire_len),
                    )
                    .await;
                }
                continue;
            }
            for envelope in batch.drain(..) {
                let (ret, ingress) = envelope.into_parts();
                let Some(header) = ret.peer_manager_header() else {
                    continue;
                };
                let disable_relay_data = self.context.disable_relay_data();
                let ret = if header.packet_type == PacketType::ForeignNetworkPacket as u8 {
                    let drop_data = disable_relay_data
                        && !ingress.is_attached()
                        && is_relay_data_zc_packet(&ret)
                        && !self.peers.has_direct_attached_peer(header.to_peer_id.get());
                    let Err(packet) = try_handle_foreign_network_packet(
                        ret,
                        self.my_peer_id,
                        &self.peers,
                        &self.foreign_network_manager,
                        self.stats_mgr.as_ref(),
                        drop_data,
                    )
                    .await
                    else {
                        continue;
                    };
                    packet
                } else {
                    ret
                };
                self.handle_packet(ret, disable_relay_data, ingress, None)
                    .await;
            }
        }
        panic!("done_peer_recv");
    }

    async fn send_time_exceeded(&self, source: PeerId, token: u64) {
        let addr = if ip_hops::is_v6(token) {
            self.context.ipv6().map(|ip| IpAddr::V6(ip.address()))
        } else {
            self.context.ipv4().map(|ip| IpAddr::V4(ip.address()))
        };
        let Some(addr) = addr else { return };
        if !self.relay_peer_map.ip_hops.allow_reply() {
            return;
        }
        let mut reply = ip_hops::expiry_message(token, addr);
        reply.fill_peer_manager_hdr(self.my_peer_id, source, PacketType::IpTimeExceeded as u8);
        if let Err(e) = try_compress_and_encrypt(
            CompressorAlgo::None,
            &self.encryptor,
            &mut reply,
            self.secure_mode_enabled,
        )
        .await
        {
            tracing::debug!(?e, "cannot encrypt hop expiry");
            return;
        }
        if let Err(e) = send_msg_internal(
            self.peers.as_ref(),
            &self.foreign_client,
            &self.relay_peer_map,
            Some(&self.traffic_metrics),
            reply,
            source,
            self.context.packet_policy(),
            None,
        )
        .await
        {
            tracing::debug!(?e, "cannot return hop expiry");
        }
    }

    async fn handle_packet(
        &self,
        mut ret: ZCPacket,
        disable_relay_data: bool,
        ingress: PeerPacketIngress,
        decrypted_wire_len: Option<usize>,
    ) {
        let buf_len = decrypted_wire_len.unwrap_or_else(|| ret.buf_len());
        let destination_is_attached = disable_relay_data
            && !ingress.is_attached()
            && ret.peer_manager_header().is_some_and(|header| {
                let dst = header.to_peer_id.get();
                dst != self.my_peer_id && self.peers.has_direct_attached_peer(dst)
            });
        let drop_relay_data = should_drop_relay_data(
            disable_relay_data,
            &ret,
            self.my_peer_id,
            ingress,
            destination_is_attached,
        );
        let hop_token = ip_hops::token(&ret);
        let Some(hdr) = ret.mut_peer_manager_header() else {
            tracing::warn!(?ret, "invalid packet, skip");
            return;
        };

        tracing::trace!(?hdr, "peer recv a packet...");
        let from_peer_id = hdr.from_peer_id.get();
        let to_peer_id = hdr.to_peer_id.get();
        let packet_type = hdr.packet_type;
        let is_encrypted = hdr.is_encrypted();
        let is_exit_packet = hdr.is_exit_node();
        let hops_traveled = hdr.forward_counter;
        if is_exit_packet && to_peer_id == self.my_peer_id && diag_sample() {
            tracing::info!(
                target: "CORE",
                from_peer_id,
                "exit-flagged packet reached the local packet pipeline"
            );
        }
        if to_peer_id != self.my_peer_id {
            if drop_relay_data {
                let ingress_connection = ingress.peer_connection();
                tracing::debug!(
                    ?from_peer_id,
                    ?to_peer_id,
                    packet_type,
                    ?ingress_connection,
                    "drop forwarded relay data while relay data is disabled"
                );
                return;
            }

            if let Some(token) = hop_token
                && ip_hops::expired(token, hops_traveled)
            {
                if from_peer_id != self.my_peer_id && ip_hops::should_reply(token, hops_traveled) {
                    self.send_time_exceeded(from_peer_id, token).await;
                }
                return;
            }

            // Configured TTL (hops) applies to every forwarded packet, data and
            // control alike. `forward_counter` counts how many nodes the packet
            // already crossed; it is dropped once that count reaches the
            // configured budget, so a routing loop can never keep circling the
            // mesh. A fixed small cap is wrong here: RPC/route-info relay in a
            // several-hundred-node mesh legitimately exceeds a handful of hops,
            // so the budget must scale with the configured TTL instead.
            let ttl = self.packet_ttl();
            if hops_traveled >= ttl {
                tracing::warn!(
                    target: "CORE",
                    dst = to_peer_id,
                    ingress = from_peer_id,
                    packet_type,
                    hops = hops_traveled,
                    ttl,
                    "packet TTL exhausted, drop packet (routing loop)"
                );
                return;
            }

            // Step 10b: credential nodes don't forward handshake packets
            if self.is_credential_node
                && (packet_type == PacketType::HandShake as u8
                    || packet_type == PacketType::NoiseHandshakeMsg1 as u8
                    || packet_type == PacketType::NoiseHandshakeMsg2 as u8
                    || packet_type == PacketType::NoiseHandshakeMsg3 as u8)
            {
                tracing::debug!("credential node dropping forwarded handshake packet");
                return;
            }

            if hops_traveled >= 2 && hdr.is_latency_first() {
                tracing::trace!(?hdr, "set_latency_first false because too many hop");
                hdr.set_latency_first(false);
            }

            hdr.forward_counter = hops_traveled.saturating_add(1);

            if from_peer_id == self.my_peer_id {
                self.counters.compress_tx_bytes_before.add(buf_len as u64);

                if packet_type == PacketType::Data as u8
                    || packet_type == PacketType::KcpSrc as u8
                    || packet_type == PacketType::KcpDst as u8
                {
                    let _ = try_compress_and_encrypt(
                        self.compress_algo,
                        &self.encryptor,
                        &mut ret,
                        self.secure_mode_enabled,
                    )
                    .await;
                }

                self.counters
                    .compress_tx_bytes_after
                    .add(ret.buf_len() as u64);
                self.counters.self_tx_bytes.add(ret.buf_len() as u64);
                self.counters.self_tx_packets.inc();
            } else {
                match traffic_kind(packet_type) {
                    TrafficKind::Data => {
                        self.counters.forward_data_tx_bytes.add(buf_len as u64);
                        self.counters.forward_data_tx_packets.inc();
                    }
                    TrafficKind::Control => {
                        self.counters.forward_control_tx_bytes.add(buf_len as u64);
                        self.counters.forward_control_tx_packets.inc();
                    }
                }
            }

            tracing::trace!(?to_peer_id, my_peer_id = ?self.my_peer_id, "need forward");
            let tx_metrics = if from_peer_id == self.my_peer_id {
                Some(&self.traffic_metrics)
            } else {
                None
            };
            let ret = send_msg_internal(
                self.peers.as_ref(),
                &self.foreign_client,
                &self.relay_peer_map,
                tx_metrics,
                ret,
                to_peer_id,
                self.context.packet_policy(),
                Some(from_peer_id),
            )
            .await;
            if ret.is_err() {
                tracing::warn!(
                    target: "CORE",
                    ?ret,
                    dst = to_peer_id,
                    ingress = from_peer_id,
                    "forward packet error"
                );
            }
        } else {
            // A data/control packet addressed to this node. Sample it so a
            // delivery that never reaches the TUN can be told apart from one
            // dropped later in the filter chain or the NIC channel.
            if packet_type == PacketType::Data as u8 && diag_sample() {
                tracing::info!(
                    target: "CORE",
                    from_peer_id,
                    to_peer_id = self.my_peer_id,
                    len = buf_len,
                    "peer packet arrived for local delivery"
                );
            }
            if packet_type == PacketType::RelayHandshake as u8
                || packet_type == PacketType::RelayHandshakeAck as u8
            {
                let _ = self.relay_peer_map.handle_handshake_packet(ret).await;
                return;
            }
            if hop_token.is_some() {
                ip_hops::strip_token(&mut ret);
            }
            if !self.secure_mode_enabled {
                if decrypted_wire_len.is_none()
                    && let Err(e) = self.encryptor.decrypt(&mut ret)
                {
                    tracing::error!(?e, "decrypt failed");
                    return;
                }
            } else if is_encrypted {
                match self.relay_peer_map.decrypt_if_needed(&mut ret).await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::error!("secure session not found");
                        return;
                    }
                    Err(e) => {
                        tracing::error!(?e, "secure decrypt failed");
                        return;
                    }
                }
            }

            self.counters.self_rx_bytes.add(buf_len as u64);
            self.counters.self_rx_packets.inc();
            self.traffic_metrics
                .record_rx(from_peer_id, packet_type, buf_len as u64)
                .await;
            self.counters.compress_rx_bytes_before.add(buf_len as u64);

            if ret.peer_manager_header().is_some_and(|h| h.is_compressed())
                && let Err(e) = DefaultCompressor::new().decompress(&mut ret).await
            {
                tracing::error!(?e, "decompress failed");
                return;
            }

            self.counters
                .compress_rx_bytes_after
                .add(ret.buf_len() as u64);

            if packet_type == PacketType::IpTimeExceeded as u8 {
                let Some(info) = self.route.get_peer_route_info(from_peer_id) else {
                    return;
                };
                let addr = match ret.payload_len() {
                    12 => info.ipv4_addr.map(|ip| IpAddr::V4(ip.into())),
                    24 => info
                        .ipv6_addr
                        .and_then(|ip| ip.address)
                        .map(|ip| IpAddr::V6(ip.into())),
                    _ => None,
                };
                let Some(icmp) =
                    addr.and_then(|addr| self.relay_peer_map.ip_hops.complete(ret.payload(), addr))
                else {
                    return;
                };
                ret = icmp;
                ret.fill_peer_manager_hdr(from_peer_id, self.my_peer_id, PacketType::Data as u8);
            }
            if (packet_type == PacketType::Data as u8
                || packet_type == PacketType::IpTimeExceeded as u8)
                && !ip_hops::apply_hops(ret.mut_payload(), hops_traveled.saturating_sub(1))
            {
                return;
            }

            if !self.acl_filter.process_packet_with_acl(
                &ret,
                true,
                self.context.ipv4().map(|x| x.address()),
                |dst| self.context.is_ip_local_ipv6(&dst),
                self.route.as_ref(),
            ) {
                return;
            }

            tracing::trace!(?ret, "try_process_packet_from_peer");
            let pipelines = self.peer_packet_process_pipeline.load_full();
            process_peer_packet(&pipelines, ret).await;
        }
    }
}

async fn process_peer_packet(pipelines: &[PeerPipelineEntry], packet: ZCPacket) {
    let mut first = Some((packet, pipelines.len()));
    // The ordinary single-packet path does not allocate this queue.
    let mut pending = Vec::new();
    'packets: while let Some((mut packet, next)) = first.take().or_else(|| pending.pop()) {
        for (index, pipeline) in pipelines[..next].iter().enumerate().rev() {
            let Some(filter) = pipeline.filter_if_active() else {
                continue;
            };
            match filter.try_process_packet_from_peer(packet).await {
                PeerPacketFilterResult::Consumed => continue 'packets,
                PeerPacketFilterResult::Pass(next) => packet = next,
                PeerPacketFilterResult::PassBatch(packets) => {
                    // Resume each packet after the filter that produced it.
                    pending.extend(packets.into_iter().rev().map(|packet| (packet, index)));
                    continue 'packets;
                }
            }
        }
        tracing::error!(?packet, "unhandled packet");
    }
}

pub(crate) fn is_relay_data_packet(packet_type: u8) -> bool {
    super::traffic_metrics::is_relay_data_packet_type(packet_type)
}

pub(crate) fn is_relay_data_zc_packet(packet: &ZCPacket) -> bool {
    let Some(hdr) = packet.peer_manager_header() else {
        return false;
    };

    if hdr.packet_type == PacketType::ForeignNetworkPacket as u8 {
        let inner_packet_type = packet.foreign_network_inner_packet_type();
        if inner_packet_type.is_none() {
            tracing::warn!(
                ?hdr,
                "foreign network packet has unparseable inner peer manager header"
            );
        }
        return inner_packet_type.is_none_or(is_relay_data_packet);
    }

    is_relay_data_packet(hdr.packet_type)
}

fn should_drop_relay_data(
    disable_relay_data: bool,
    packet: &ZCPacket,
    my_peer_id: PeerId,
    ingress: PeerPacketIngress,
    destination_is_attached: bool,
) -> bool {
    if !disable_relay_data || !is_relay_data_zc_packet(packet) {
        return false;
    }

    let is_forwarded = packet
        .peer_manager_header()
        .is_some_and(|header| header.to_peer_id.get() != my_peer_id);
    is_forwarded && !ingress.is_attached() && !destination_is_attached
}

pub(crate) async fn try_handle_foreign_network_packet(
    mut packet: ZCPacket,
    my_peer_id: PeerId,
    peer_map: &PeerMap,
    foreign_network_manager: &ForeignNetworkManager,
    stats_manager: &StatsManager,
    drop_relay_data: bool,
) -> Result<(), ZCPacket> {
    let pm_header = packet.peer_manager_header().unwrap();
    if pm_header.packet_type != PacketType::ForeignNetworkPacket as u8 {
        return Err(packet);
    }

    let from_peer_id = pm_header.from_peer_id.get();
    let to_peer_id = pm_header.to_peer_id.get();

    if drop_relay_data {
        tracing::debug!(
            ?from_peer_id,
            ?to_peer_id,
            inner_packet_type = ?packet.foreign_network_inner_packet_type(),
            "drop foreign network relay data while relay data is disabled"
        );
        return Ok(());
    }

    let foreign_hdr = packet.foreign_network_hdr().unwrap();
    let foreign_network_name = foreign_hdr.get_network_name(packet.payload());
    let foreign_peer_id = foreign_hdr.get_dst_peer_id();

    let foreign_network_my_peer_id =
        foreign_network_manager.get_network_peer_id(&foreign_network_name);

    let buf_len = packet.buf_len();
    let label_set =
        LabelSet::new().with_label_type(LabelType::NetworkName(foreign_network_name.clone()));
    let add_counter = move |bytes_metric, packets_metric| {
        stats_manager
            .get_counter(bytes_metric, label_set.clone())
            .add(buf_len as u64);
        stats_manager.get_counter(packets_metric, label_set).inc();
    };

    // NOTICE: the to peer id is modified by the src from foreign network my peer id to the origin my peer id
    if to_peer_id == my_peer_id {
        // packet sent from other peer to me, extract the inner packet and forward it
        add_counter(
            MetricName::TrafficBytesForeignForwardRx,
            MetricName::TrafficPacketsForeignForwardRx,
        );
        if let Err(e) = foreign_network_manager
            .forward_foreign_network_packet(
                &foreign_network_name,
                foreign_peer_id,
                packet.foreign_network_packet(),
            )
            .await
        {
            tracing::debug!(
                ?e,
                ?foreign_network_name,
                ?foreign_peer_id,
                "foreign network mgr send_msg_to_peer failed"
            );
        }
        Ok(())
    } else if Some(from_peer_id) == foreign_network_my_peer_id {
        // to_peer_id is my peer id for the foreign network, need to convert to the origin my_peer_id of dst
        let Some(to_peer_id) = peer_map
            .get_origin_my_peer_id(&foreign_network_name, to_peer_id)
            .await
        else {
            tracing::debug!(
                ?foreign_network_name,
                ?to_peer_id,
                "cannot find origin my peer id for foreign network."
            );
            return Err(packet);
        };

        add_counter(
            MetricName::TrafficBytesForeignForwardTx,
            MetricName::TrafficPacketsForeignForwardTx,
        );

        // modify the to_peer id from foreign network my peer id to the origin my peer id
        packet
            .mut_peer_manager_header()
            .unwrap()
            .to_peer_id
            .set(to_peer_id);

        // packet is generated from foreign network mgr and should be forward to other peer
        if let Err(e) = peer_map
            .send_msg(packet, to_peer_id, NextHopPolicy::LeastHop)
            .await
        {
            tracing::debug!(
                ?e,
                ?to_peer_id,
                "send_msg_directly failed when forward local generated foreign network packet"
            );
        }
        Ok(())
    } else {
        // target is not me, forward it. try get origin peer id
        add_counter(
            MetricName::TrafficBytesForeignForwardForwarded,
            MetricName::TrafficPacketsForeignForwardForwarded,
        );
        Err(packet)
    }
}

struct PeerManagerRouteInterface {
    my_peer_id: PeerId,
    peers: Weak<PeerMap>,
    foreign_network_client: Weak<ForeignNetworkClient>,
    foreign_network_manager: Weak<ForeignNetworkManager>,
}

#[async_trait::async_trait]
impl RouteInterface for PeerManagerRouteInterface {
    async fn list_peers(&self) -> Vec<PeerId> {
        let Some(foreign_client) = self.foreign_network_client.upgrade() else {
            return vec![];
        };

        let Some(peer_map) = self.peers.upgrade() else {
            return vec![];
        };

        let mut peers = foreign_client.list_public_peers().await;
        peers.extend(peer_map.list_peers_with_conn().await);
        peers
    }

    fn my_peer_id(&self) -> PeerId {
        self.my_peer_id
    }

    async fn close_peer(&self, peer_id: PeerId) {
        if let Some(peer_map) = self.peers.upgrade() {
            let _ = peer_map.close_peer(peer_id).await;
        }

        if let Some(foreign_client) = self.foreign_network_client.upgrade() {
            let _ = foreign_client.get_peer_map().close_peer(peer_id).await;
        }
    }

    async fn get_peer_public_key(&self, peer_id: PeerId) -> Option<Vec<u8>> {
        let peer_map = self.peers.upgrade()?;
        peer_map.get_peer_public_key(peer_id)
    }

    async fn get_peer_identity_type(&self, peer_id: PeerId) -> Option<PeerIdentityType> {
        let peer_map = self.peers.upgrade()?;
        peer_map.get_peer_identity_type(peer_id)
    }

    async fn list_foreign_networks(&self) -> ForeignNetworkRouteInfoMap {
        let ret = ForeignNetworkRouteInfoMap::new();
        let Some(foreign_network_manager) = self.foreign_network_manager.upgrade() else {
            return ret;
        };

        let networks = foreign_network_manager
            .list_foreign_network_route_infos()
            .await;
        for info in networks {
            if info.peer_ids.is_empty() {
                continue;
            }

            let last_update = foreign_network_manager
                .get_foreign_network_last_update(&info.network_name)
                .unwrap_or(SystemTime::now());
            ret.insert(
                ForeignNetworkRouteInfoKey {
                    peer_id: self.my_peer_id,
                    network_name: info.network_name,
                },
                ForeignNetworkRouteInfoEntry {
                    foreign_peer_ids: info.peer_ids,
                    last_update: Some(last_update.into()),
                    version: 0,
                    network_secret_digest: info.network_secret_digest,
                    my_peer_id_for_this_network: info.my_peer_id_for_this_network,
                },
            );
        }
        ret
    }
}

fn forwarding_policy(flags: PeerPacketPolicy, packet_type: u8, latency_first: bool) -> NextHopPolicy {
    // Keep probes and ordinary control traffic on the link they measure.
    let data = traffic_kind(packet_type) == TrafficKind::Data;
    if data && !flags.p2p_only {
        get_next_hop_policy(flags.latency_first || latency_first)
    } else if !data && latency_first {
        NextHopPolicy::LeastCost
    } else {
        NextHopPolicy::LeastHop
    }
}

pub(crate) async fn send_msg_internal(
    peers: &PeerMap,
    foreign_network_client: &Arc<ForeignNetworkClient>,
    relay_peer_map: &Arc<RelayPeerMap>,
    direct_tx_metrics: Option<&Arc<TrafficMetricRecorder>>,
    msg: ZCPacket,
    dst_peer_id: PeerId,
    packet_policy: PeerPacketPolicy,
    avoid_peer: Option<PeerId>,
) -> Result<(), Error> {
    let header = msg.peer_manager_header().unwrap();
    let packet_type = header.packet_type;
    let forwarded_data =
        packet_type == PacketType::Data as u8 && !peers.is_self(header.from_peer_id.get());
    let msg_len = msg.buf_len() as u64;
    let policy = forwarding_policy(packet_policy, packet_type, header.is_latency_first());
    let direct = peers.get_peer_by_id(dst_peer_id);
    let gateway = if direct.is_some() && matches!(policy, NextHopPolicy::LeastHop) {
        None
    } else {
        resolve_loop_free_gateway(
            peers,
            foreign_network_client,
            dst_peer_id,
            matches!(policy, NextHopPolicy::LeastCost),
            avoid_peer,
        ).await
    };
    // A live direct connection remains the fallback on a missing or unusable
    // route, but cannot override a cheaper usable relay.
    let via_relay = gateway.as_ref().is_some_and(|(hop, _)| *hop != dst_peer_id);
    let send_result = if let Some(peer) = direct.filter(|_| !via_relay) {
        crate::peers::link_policy::add_link_dst_bytes(dst_peer_id, dst_peer_id, msg_len);
        // Data packets are droppable and must never block the router on a
        // congested link; control/RPC packets keep the awaiting send because
        // their callers already apply a timeout and expect delivery.
        if packet_type == PacketType::Data as u8 {
            match peer.try_send_msg(msg) {
                Ok(()) => Ok(()),
                Err(crate::peers::error::Error::Tunnel(
                    crate::tunnel::TunnelError::BufferFull,
                )) => {
                    crate::peers::link_policy::record_tx_congestion(dst_peer_id);
                    Err(crate::peers::error::Error::Tunnel(
                        crate::tunnel::TunnelError::BufferFull,
                    ))
                }
                Err(error) => Err(error),
            }
        } else {
            peer.send_msg(msg).await
        }
    } else if peers.is_self(dst_peer_id) {
        peers.send_msg_directly(msg, dst_peer_id).await
    } else if !via_relay && foreign_network_client.has_next_hop(dst_peer_id) {
        foreign_network_client.send_msg(msg, dst_peer_id).await
    } else if let Some((gateway, gateway_policy)) = gateway {
        let local_hop = peers.has_peer(gateway);
        if gateway != dst_peer_id
            && (local_hop || foreign_network_client.has_next_hop(gateway))
        {
            if forwarded_data {
                // The origin already applied end-to-end encryption. Keep the
                // loop-checked hop even if routing changes mid-send, and never
                // park this worker on a full secure or plain peer queue.
                crate::peers::link_policy::add_link_dst_bytes(gateway, dst_peer_id, msg_len);
                if local_hop {
                    let result = peers.try_send_msg_directly(msg, gateway);
                    if matches!(
                        result,
                        Err(Error::Tunnel(crate::tunnel::TunnelError::BufferFull))
                    ) {
                        crate::peers::link_policy::record_tx_congestion(gateway);
                    }
                    result
                } else {
                    foreign_network_client.send_msg(msg, gateway).await
                }
            } else {
                relay_peer_map
                    .send_msg_via(msg, dst_peer_id, gateway_policy, Some(gateway))
                    .await
            }
        } else if let Some(peer) = peers.get_peer_by_id(dst_peer_id) {
            peer.send_msg(msg).await
        } else {
            tracing::warn!(
                target: "CORE",
                dst = dst_peer_id,
                ?policy,
                ?avoid_peer,
                gateway,
                "no route for packet through gateway; dropping"
            );
            Err(Error::RouteError(None))
        }
    } else {
        tracing::warn!(
            target: "CORE",
            dst = dst_peer_id,
            ?policy,
            ?avoid_peer,
            "no route for packet; dropping"
        );
        Err(Error::RouteError(None))
    };

    if send_result.is_ok()
        && let Some(metrics) = direct_tx_metrics
    {
        metrics.record_tx(dst_peer_id, packet_type, msg_len).await;
    }

    send_result
}

/// Pick a next hop that is both reachable from this node and not the peer the
/// packet just arrived from. The requested policy is tried first; the other
/// policy is the fallback. Returning `None` means there is genuinely no local
/// route, and the caller reports the drop instead of silently looping.
async fn resolve_loop_free_gateway(
    peers: &PeerMap,
    foreign_network_client: &Arc<ForeignNetworkClient>,
    dst_peer_id: PeerId,
    latency_first: bool,
    avoid_peer: Option<PeerId>,
) -> Option<(PeerId, NextHopPolicy)> {
    // Same policy precedence as the original implementation: the requested
    // policy first, the other one only as a fallback. The single difference is
    // loop safety — a candidate equal to the ingress peer is skipped, because
    // handing a forwarded packet straight back creates a two-node ping-pong.
    // Hop ordering itself is untouched.
    let policies: [NextHopPolicy; 2] = if latency_first {
        [NextHopPolicy::LeastCost, NextHopPolicy::LeastHop]
    } else {
        [NextHopPolicy::LeastHop, NextHopPolicy::LeastCost]
    };

    for policy in policies {
        let usable = |gateway: PeerId| {
            Some(gateway) != avoid_peer
                && (gateway == dst_peer_id
                    || peers.has_peer(gateway)
                    || foreign_network_client.has_next_hop(gateway))
        };
        if let Some(gateway) = peers.route_next_hop(dst_peer_id, policy.clone()).await
            && usable(gateway)
        {
            return Some((gateway, policy));
        }
        if let Some(hop) = peers.alternate_hop(dst_peer_id, policy.clone())
            && usable(hop)
        {
            return Some((hop, policy));
        }
        // The original `get_gateway_peer_id` also lets a directly connected
        // destination answer for the LeastHop policy; keep that as a fallback
        // so a route-table gap never regresses a previously working path.
        if matches!(policy, NextHopPolicy::LeastHop) && peers.has_peer(dst_peer_id)
            && usable(dst_peer_id)
        {
            return Some((dst_peer_id, policy));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
    use dashmap::DashMap;
    use quanta::Instant;
    use x25519_dalek::{PublicKey, StaticSecret};

    use super::*;
    use crate::{
        config::runtime::CoreRuntimeConfig,
        config::{CoreConfig, IpPrefix, NetworkIdentity, NodeConfig, ProxyNetworkConfig},
        host::packet::{HostPacketSender, host_packet_channel},
        peers::context::{PeerContext, PeerEvent},
        proto::common::{PeerFeatureFlag, StunInfo},
    };

    impl PeerManagerCore {
        pub(crate) fn new_portable_for_test(
            config: PortablePeerManagerConfig,
            nic_channel: HostPacketSender,
        ) -> anyhow::Result<Self> {
            let runtime_config = CoreRuntimeConfigStore::new(
                CoreRuntimeConfig::default(),
                Arc::new(config.snapshot.clone()),
            );
            let public_ipv6_runtime =
                CorePublicIpv6Runtime::new(runtime_config.clone(), Arc::new(()), Arc::new(()));
            let stun_info_source = Arc::new(RuntimeConfigStunInfoSource(runtime_config.clone()));
            Self::new(
                config,
                Vec::new(),
                runtime_config,
                stun_info_source,
                nic_channel,
                public_ipv6_runtime,
                Arc::new(()),
                None,
                Arc::new(()),
            )
        }
    }

    #[tokio::test]
    async fn packet_batches_resume_at_next_filter_in_order() {
        struct Filter {
            stage: u8,
            seen: Arc<std::sync::Mutex<Vec<(u8, u8)>>>,
        }
        #[async_trait::async_trait]
        impl PeerPacketFilter for Filter {
            async fn try_process_packet_from_peer(
                &self,
                packet: ZCPacket,
            ) -> PeerPacketFilterResult {
                self.seen
                    .lock()
                    .unwrap()
                    .push((self.stage, packet.payload()[0]));
                match self.stage {
                    0 => PeerPacketFilterResult::Consumed,
                    1 | 2 => {
                        let mut extra = packet.clone();
                        extra.mut_payload()[0] += if self.stage == 1 { 10 } else { 1 };
                        PeerPacketFilterResult::PassBatch(vec![packet, extra])
                    }
                    _ => PeerPacketFilterResult::Pass(packet),
                }
            }
        }
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let pipelines = (0..4)
            .map(|stage| {
                permanent_peer_pipeline_entry(Box::new(Filter {
                    stage,
                    seen: seen.clone(),
                }))
            })
            .collect::<Vec<_>>();
        process_peer_packet(&pipelines, ZCPacket::new_with_payload(&[0])).await;
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                (3, 0),
                (2, 0),
                (1, 0),
                (0, 0),
                (0, 10),
                (1, 1),
                (0, 1),
                (0, 11),
            ]
        );
    }

    struct RuntimeConfigStunInfoSource(CoreRuntimeConfigStore);

    impl PeerStunInfoSource for RuntimeConfigStunInfoSource {
        fn stun_info(&self) -> StunInfo {
            self.0.snapshot().peer.runtime.stun_info.clone()
        }
    }

    struct SameNetworkContext {
        contains_every_address: bool,
    }

    impl PeerContext for SameNetworkContext {
        fn network_identity(&self) -> NetworkIdentity {
            NetworkIdentity {
                p2p_group: None,
                network_name: "test".to_string(),
                network_secret: None,
                network_secret_digest: None,
            }
        }

        fn is_ip_in_same_network(&self, ip: &IpAddr) -> bool {
            self.contains_every_address
                || matches!(ip, IpAddr::V4(ip) if ip.octets()[0..2] == [10, 144])
        }
    }

    #[derive(Default)]
    struct CountingPeerEventSink(AtomicUsize);

    impl crate::events::CoreEventSink for CountingPeerEventSink {
        fn emit(&self, _event: crate::events::CoreEvent) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct DropCountingNicFilter(Arc<AtomicUsize>);

    impl Drop for DropCountingNicFilter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[async_trait::async_trait]
    impl super::super::NicPacketFilter for DropCountingNicFilter {
        async fn try_process_packet_from_nic(&self, _data: &mut ZCPacket) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn full_host_packet_queue_does_not_block_peer_packet_processing() {
        let (nic_channel, mut nic_receiver) = mpsc::channel(1);
        nic_channel
            .send(HostPacket::copy_from_payload(b"queued"))
            .await
            .unwrap();
        let processor = NicPacketProcessor { nic_channel };
        let mut packet = ZCPacket::new_with_payload(b"next");
        packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);

        let result = tokio::time::timeout(
            Duration::from_millis(100),
            processor.try_process_packet_from_peer(packet),
        )
        .await;

        assert!(result.is_ok(), "a full host queue blocked the peer router");
        assert!(matches!(result.unwrap(), PeerPacketFilterResult::Consumed));
        assert_eq!(nic_receiver.try_recv().unwrap().payload(), b"queued");
    }

    #[test]
    fn managed_nic_pipeline_removal_preserves_in_flight_snapshot() {
        let drops = Arc::new(AtomicUsize::new(0));
        let pipeline = Arc::new(ArcSwap::from_pointee(Vec::new()));
        let (entry, registration) =
            managed_nic_pipeline_entry(Box::new(DropCountingNicFilter(drops.clone())), &pipeline);
        append_nic_pipeline(&pipeline, entry);
        let reader = pipeline.load_full();

        registration.close();

        assert!(pipeline.load().is_empty());
        assert_eq!(drops.load(Ordering::Relaxed), 0);

        drop(reader);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn managed_pipeline_guard_releases_filter_without_a_runtime() {
        let drops = Arc::new(AtomicUsize::new(0));
        let pipeline = Arc::new(ArcSwap::from_pointee(Vec::new()));
        let (entry, registration) =
            managed_nic_pipeline_entry(Box::new(DropCountingNicFilter(drops.clone())), &pipeline);
        append_nic_pipeline(&pipeline, entry);

        drop(registration);

        assert!(pipeline.load().is_empty());
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    fn portable_runtime_config(network_name: &str) -> PeerRuntimeConfig {
        PeerRuntimeConfig {
            core: CoreConfig {
                node: NodeConfig {
                    peer_id: None,
                    network_name: network_name.to_owned(),
                    ..Default::default()
                },
                ..Default::default()
            },
            network_identity: NetworkIdentity {
                p2p_group: None,
                network_name: network_name.to_owned(),
                network_secret: Some("secret".to_owned()),
                network_secret_digest: None,
            },
            stun_info: StunInfo::default(),
            feature_flags: PeerFeatureFlag::default(),
            secure_mode: None,
            host_routing: HostRoutingPolicy::default(),
        }
    }

    fn credential_secure_mode() -> crate::proto::common::SecureModeConfig {
        let private = StaticSecret::from([7; 32]);
        let public = PublicKey::from(&private);
        crate::proto::common::SecureModeConfig {
            enabled: true,
            local_private_key: Some(BASE64_STANDARD.encode(private.as_bytes())),
            local_public_key: Some(BASE64_STANDARD.encode(public.as_bytes())),
        }
    }

    fn build_portable_for_test(runtime: PeerRuntimeConfig) -> anyhow::Result<PeerManagerCore> {
        build_portable_config_for_test(PortablePeerManagerConfig::new(runtime))
    }

    fn build_portable_config_for_test(
        config: PortablePeerManagerConfig,
    ) -> anyhow::Result<PeerManagerCore> {
        let (packet_tx, _packet_rx) = host_packet_channel();
        PeerManagerCore::new_portable_for_test(config, packet_tx)
    }

    #[tokio::test]
    async fn portable_peer_manager_builds_and_stops_from_normalized_config() {
        let runtime = portable_runtime_config("portable-net");
        let core = build_portable_for_test(runtime).unwrap();

        assert_eq!(core.context.network_name(), "portable-net");
        assert_ne!(core.context.instance_id(), uuid::Uuid::nil());
        assert_eq!(core.data_compress_algo, CompressorAlgo::None);
        assert!(core.list_foreign_network_infos(false).await.is_empty());

        core.run().await.unwrap();
        let route = core.route_algo_inst.ospf_route().unwrap();
        assert!(route.task_count() > 0);
        assert!(!core.stats_manager().cleanup_task_is_stopped());
        assert!(!core.acl_filter.cleanup_task_is_stopped());
        core.clear_resources().await;
        assert_eq!(route.task_count(), 0);
        assert!(core.stats_manager().cleanup_task_is_stopped());
        assert!(core.acl_filter.cleanup_task_is_stopped());
        assert!(core.foreign_network_manager.is_stopped_for_test().await);
        assert!(
            !core
                .foreign_network_manager
                .admission_is_open_for_test()
                .await
        );
    }
    #[tokio::test]
    async fn runtime_updates_retain_manager_owned_peer_identity() {
        let core = build_portable_for_test(portable_runtime_config("portable-net")).unwrap();
        let current = core.runtime_config.snapshot();
        let expected_peer_id = core.my_peer_id();
        let expected_instance_id = current.peer.runtime.core.node.instance_id;
        let mut next = current.as_ref().clone();
        let next_peer = Arc::make_mut(&mut next.peer);
        next_peer.runtime.core.node.peer_id = Some(expected_peer_id.wrapping_add(1));
        next_peer.runtime.core.node.instance_id = Some([1; 16]);
        let submitted = next.peer.clone();

        let published = core.update_runtime_config(next).await.unwrap();

        assert_eq!(
            published.peer.runtime.core.node.peer_id,
            Some(expected_peer_id)
        );
        assert_eq!(
            published.peer.runtime.core.node.instance_id,
            expected_instance_id
        );
        assert_eq!(
            submitted.runtime.core.node.peer_id,
            Some(expected_peer_id.wrapping_add(1))
        );
        assert_eq!(submitted.runtime.core.node.instance_id, Some([1; 16]));
        core.clear_resources().await;
    }

    #[cfg(not(feature = "zstd"))]
    #[tokio::test]
    async fn portable_peer_manager_rejects_requested_unavailable_zstd() {
        let mut config = PortablePeerManagerConfig::new(portable_runtime_config("portable-net"));
        config.snapshot.flags.data_compress_algo =
            crate::proto::common::CompressionAlgoPb::Zstd.into();

        let error = build_portable_config_for_test(config).err().unwrap();

        assert_eq!(
            error.to_string(),
            "compression algorithm is unavailable in this build: ZstdDefault"
        );
    }

    #[cfg(not(any(
        feature = "aes-gcm",
        feature = "openssl-crypto",
        feature = "ring-crypto"
    )))]
    #[tokio::test]
    async fn portable_peer_manager_rejects_requested_unavailable_aes() {
        let mut config = PortablePeerManagerConfig::new(portable_runtime_config("portable-net"));
        config.snapshot.flags.enable_encryption = true;
        config.snapshot.flags.encryption_algorithm = "aes-gcm".to_owned();

        let error = build_portable_config_for_test(config).err().unwrap();

        assert_eq!(
            error.to_string(),
            "encryption algorithm is unavailable in this build: aes-gcm"
        );
    }

    #[tokio::test]
    async fn portable_peer_manager_rejects_unknown_encryption_algorithm() {
        let mut config = PortablePeerManagerConfig::new(portable_runtime_config("portable-net"));
        config.snapshot.flags.enable_encryption = true;
        config.snapshot.flags.encryption_algorithm = "rot13".to_owned();

        let error = build_portable_config_for_test(config).err().unwrap();

        assert_eq!(error.to_string(), "invalid encryption algorithm: rot13");
    }

    #[tokio::test]
    async fn unknown_ipv6_has_no_peer_destination() {
        let core = build_portable_for_test(portable_runtime_config("ipv6-net")).unwrap();
        let unknown = "fd00::2".parse().unwrap();

        let (peers, is_self) = core.get_msg_dst_peer_ipv6(&unknown).await;

        assert!(peers.is_empty());
        assert!(!is_self);
    }

    #[cfg(feature = "aes-gcm")]
    #[tokio::test]
    async fn proxy_ip_responses_get_flow_keys_without_classifying_fragments_or_wrapped_data() {
        struct CaptureProxyPackets(mpsc::UnboundedSender<ZCPacket>);

        #[async_trait::async_trait]
        impl PeerPacketFilter for CaptureProxyPackets {
            async fn try_process_packet_from_peer(
                &self,
                packet: ZCPacket,
            ) -> PeerPacketFilterResult {
                let packet_type = packet.peer_manager_header().unwrap().packet_type;
                if [
                    PacketType::Data,
                    PacketType::KcpSrc,
                    PacketType::KcpDst,
                    PacketType::QuicSrc,
                    PacketType::QuicDst,
                ]
                .iter()
                .any(|kind| *kind as u8 == packet_type)
                {
                    self.0.send(packet).unwrap();
                    PeerPacketFilterResult::Consumed
                } else {
                    PeerPacketFilterResult::Pass(packet)
                }
            }
        }

        let mut config = PortablePeerManagerConfig::new(portable_runtime_config("proxy-flow-key"));
        config.snapshot.flags.enable_encryption = true;
        config.snapshot.flags.encryption_algorithm = "aes-gcm".to_owned();
        let core = build_portable_config_for_test(config).unwrap();
        core.run().await.unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        core.add_packet_process_pipeline(Box::new(CaptureProxyPackets(tx)))
            .await;

        let expected = crate::packet::FlowKey {
            src: ([10, 0, 0, 1], 1234).into(),
            dst: ([10, 0, 0, 2], 5000).into(),
            protocol: 17,
        };
        for (packet_type, fragment_flags, key) in [
            (PacketType::Data, 0u16, Some(expected)),
            (PacketType::Data, 0x2000, None),
            (PacketType::Data, 1, None),
            (PacketType::KcpSrc, 0, None),
            (PacketType::KcpDst, 0, None),
            (PacketType::QuicSrc, 0, None),
            (PacketType::QuicDst, 0, None),
        ] {
            // Wrapped payloads deliberately resemble IP to check the packet-type guard.
            let mut bytes = vec![0u8; 28];
            bytes[0] = 0x45;
            bytes[2..4].copy_from_slice(&28u16.to_be_bytes());
            bytes[6..8].copy_from_slice(&fragment_flags.to_be_bytes());
            bytes[8] = 64;
            bytes[9] = 17;
            bytes[12..16].copy_from_slice(&[10, 0, 0, 1]);
            bytes[20..22].copy_from_slice(&1234u16.to_be_bytes());
            bytes[22..24].copy_from_slice(&5000u16.to_be_bytes());
            bytes[24..26].copy_from_slice(&8u16.to_be_bytes());
            set_packet_destination(&mut bytes, expected.dst.ip());
            let mut packet = ZCPacket::new_with_payload(&bytes);
            packet.fill_peer_manager_hdr(core.my_peer_id(), core.my_peer_id(), packet_type as u8);
            packet.mut_peer_manager_header().unwrap().set_no_proxy(true);
            assert!(packet.flow_key.is_none());
            core.send_msg_for_proxy(packet, core.my_peer_id())
                .await
                .unwrap();
            let received = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(received.flow_key, key, "{packet_type:?}/{fragment_flags}");
            assert_eq!(received.payload(), bytes);
        }
        core.clear_resources().await;
    }

    fn set_packet_destination(packet: &mut [u8], destination: IpAddr) {
        match destination {
            IpAddr::V4(destination) => {
                assert_eq!(packet[0] >> 4, 4);
                packet[16..20].copy_from_slice(&destination.octets());
                packet[10..12].fill(0);
                let mut checksum: u32 = packet[..20]
                    .chunks_exact(2)
                    .map(|word| u32::from(u16::from_be_bytes([word[0], word[1]])))
                    .sum();
                while checksum >> 16 != 0 {
                    checksum = (checksum & 0xffff) + (checksum >> 16);
                }
                packet[10..12].copy_from_slice(&(!(checksum as u16)).to_be_bytes());
            }
            IpAddr::V6(destination) => {
                assert_eq!(packet[0] >> 4, 6);
                packet[24..40].copy_from_slice(&destination.octets());
            }
        }
    }

    struct DestinationRewriteNicFilter(IpAddr);

    #[async_trait::async_trait]
    impl super::super::NicPacketFilter for DestinationRewriteNicFilter {
        async fn try_process_packet_from_nic(&self, packet: &mut ZCPacket) -> bool {
            // Leave to_peer_id unset: the router must use the rewritten IP header.
            assert_eq!(packet.peer_manager_header().unwrap().to_peer_id.get(), 0);
            set_packet_destination(packet.mut_payload(), self.0);
            true
        }
    }

    #[cfg(feature = "aes-gcm")]
    #[tokio::test]
    async fn ip_hops_across_two_secure_relays() {
        check_ip_hops(true).await;
    }

    #[cfg(feature = "aes-gcm")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn ip_hops_across_two_shared_key_relays() {
        check_ip_hops(false).await;
    }

    #[cfg(feature = "aes-gcm")]
    async fn check_ip_hops(secure: bool) {
        let v4 = |n| Ipv4Addr::new(10, 82, 0, n);
        let v6 = |n| Ipv6Addr::new(0xfd82, 0, 0, 0, 0, 0, 0, n);
        let mut peers = Vec::new();
        let mut receivers = Vec::new();
        for n in 1..=4 {
            let mut runtime = portable_runtime_config("ip-hops");
            runtime.core.routes.ipv4 = Some(IpPrefix::new(v4(n).into(), 24).unwrap());
            runtime.core.routes.ipv6 = Some(IpPrefix::new(v6(n.into()).into(), 64).unwrap());
            let private = StaticSecret::from([n; 32]);
            runtime.secure_mode = secure.then(|| crate::proto::common::SecureModeConfig {
                enabled: true,
                local_private_key: Some(BASE64_STANDARD.encode(private.as_bytes())),
                local_public_key: Some(
                    BASE64_STANDARD.encode(PublicKey::from(&private).as_bytes()),
                ),
            });
            let (tx, rx) = host_packet_channel();
            let peer =
                PeerManagerCore::new_portable_for_test(PortablePeerManagerConfig::new(runtime), tx)
                    .unwrap();
            peer.run().await.unwrap();
            peers.push(peer);
            receivers.push(rx);
        }
        for pair in peers.windows(2) {
            let (client, server) = crate::tunnel::ring::create_ring_tunnel_pair();
            let (a, b) = tokio::join!(
                pair[0].add_client_tunnel(client),
                pair[1].add_tunnel_as_server(server),
            );
            a.unwrap();
            b.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(15), async {
            for n in 0..4 {
                for other in 0..4 {
                    if n == other {
                        continue;
                    }
                    while peers[n]
                        .get_msg_dst_peer(&v4(other as u8 + 1).into())
                        .await
                        .0
                        != [peers[other].my_peer_id()]
                    {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        })
        .await
        .expect("chain did not converge");

        if !secure {
            // Verify an ordered bulk burst followed by a small packet on
            // the same route, including the two encrypted relay hops.
            let dst = IpAddr::V4(v4(4));
            let packet = |n: u8| {
                let size = if n == 32 { 64u16 } else { 1300 };
                let mut data = vec![0; size as usize];
                data[0] = 0x45;
                data[2..4].copy_from_slice(&size.to_be_bytes());
                data[8] = 64;
                data[9] = 17;
                data[12..16].copy_from_slice(&v4(1).octets());
                data[20..24].copy_from_slice(&[0x12, 0x34, 0x12, 0x35]);
                data[24..26].copy_from_slice(&(size - 20).to_be_bytes());
                data[28] = n;
                set_packet_destination(&mut data, dst);
                ZCPacket::new_with_payload(&data)
            };
            peers[0]
                .send_ip_burst(
                    (0..32).map(|n| (packet(n), dst, true)),
                    &tokio::runtime::Handle::current(),
                )
                .await;
            peers[0]
                .send_msg_by_ip(packet(32), dst, true)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(6), async {
                for n in 0..=32 {
                    let received = receivers[3].recv().await.unwrap();
                    assert_eq!(received.payload()[28], n);
                    assert_eq!(received.payload()[8], 62);
                }
            })
            .await
            .expect("missing packet after parallel encryption");
        }

        for ipv6 in [false, true] {
            for ttl in [1u8, 2, 3, 64] {
                let mut packet = if ipv6 { vec![0u8; 48] } else { vec![0u8; 28] };
                let dst = if ipv6 {
                    packet[0] = 0x60;
                    packet[5] = 8;
                    packet[6] = 17;
                    packet[7] = ttl;
                    packet[8..24].copy_from_slice(&v6(1).octets());
                    IpAddr::V6(v6(4))
                } else {
                    packet[0] = 0x45;
                    packet[3] = 28;
                    packet[8] = ttl;
                    packet[9] = 17;
                    packet[12..16].copy_from_slice(&v4(1).octets());
                    IpAddr::V4(v4(4))
                };
                // Cover Windows tracert's ICMP echo and Unix traceroute's UDP probes.
                let probe = if secure && !ipv6 {
                    packet[9] = 1;
                    let [hi, lo] = (!(0x0800u16 + 0x1234 + u16::from(ttl))).to_be_bytes();
                    [8, 0, hi, lo, 0x12, 0x34, 0, ttl]
                } else {
                    [0x12, 0x34, 0x82, ttl, 0, 8, 0, 0]
                };
                packet
                    .last_chunk_mut::<8>()
                    .unwrap()
                    .copy_from_slice(&probe);
                set_packet_destination(&mut packet, dst);
                peers[0]
                    .send_msg_by_ip(ZCPacket::new_with_payload(&packet), dst, false)
                    .await
                    .unwrap();
                let receiver = if ttl <= 2 { 0 } else { 3 };
                let reply =
                    tokio::time::timeout(Duration::from_secs(6), receivers[receiver].recv())
                        .await
                        .unwrap_or_else(|_| panic!("missing reply for {dst} ttl {ttl}"))
                        .unwrap();
                let data = reply.payload();
                if ttl <= 2 {
                    if ipv6 {
                        assert_eq!(&data[8..24], &v6(u16::from(ttl + 1)).octets());
                        assert_eq!(&data[24..40], &v6(1).octets());
                        assert_eq!(&data[40..42], &[3, 0]);
                    } else {
                        assert_eq!(&data[12..16], &v4(ttl + 1).octets());
                        assert_eq!(&data[16..20], &v4(1).octets());
                        assert_eq!(&data[20..22], &[11, 0]);
                    }
                    assert_eq!(data.last_chunk::<8>().unwrap(), &probe);
                } else {
                    packet[if ipv6 { 7 } else { 8 }] -= 2;
                    set_packet_destination(&mut packet, dst);
                    assert_eq!(data, packet);
                }
            }
        }
        for peer in peers {
            peer.clear_resources().await;
        }
    }

    #[cfg(feature = "aes-gcm")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_diamond_delivers_numbered_udp_during_handoffs() {
        let v4 = |n| Ipv4Addr::new(10, 95, 1, n);
        let mut peers = Vec::new();
        let mut receivers = Vec::new();
        for n in 1..=4 {
            let mut runtime = portable_runtime_config("live-handoff");
            runtime.core.routes.ipv4 = Some(IpPrefix::new(v4(n).into(), 24).unwrap());
            let (tx, rx) = host_packet_channel();
            let peer = PeerManagerCore::new_portable_for_test(
                PortablePeerManagerConfig::new(runtime), tx,
            ).unwrap();
            peer.run().await.unwrap();
            peers.push(peer);
            receivers.push(rx);
        }
        for (i, j) in [(0, 1), (0, 2), (1, 3), (2, 3)] {
            let (client, server) = crate::tunnel::ring::create_ring_tunnel_pair();
            let (a, b) = tokio::join!(
                peers[i].add_client_tunnel(client),
                peers[j].add_tunnel_as_server(server)
            );
            a.unwrap();
            b.unwrap();
        }
        let src = &peers[0];
        let route = src.route_algo_inst.ospf_route().unwrap();
        let dst = peers[3].my_peer_id();
        let ip = IpAddr::V4(v4(4));
        tokio::time::timeout(Duration::from_secs(6), async {
            while route.fail_primary_for_test(dst, src.uses_cost_routes(), false).is_none()
                || peers[3].get_msg_dst_peer(&v4(1).into()).await.0 != [src.my_peer_id()]
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("diamond did not converge");
        // Drain concurrently just like the host NIC. Its 128-slot queue
        // is deliberately smaller than this transfer.
        let mut rx = receivers.pop().unwrap();
        let receive = tokio::spawn(async move {
            let mut seen = [false; 192];
            tokio::time::timeout(Duration::from_secs(6), async {
                for _ in 0..192 {
                    let packet = rx.recv().await.unwrap();
                    let seq = packet.payload()[28] as usize;
                    assert!(!seen[seq], "duplicate datagram {seq}");
                    seen[seq] = true;
                    assert_eq!(packet.payload()[8], 63);
                }
            }).await.unwrap_or_else(|_| panic!("received {}/192 datagrams", seen.iter().filter(|&&ok| ok).count()));
            assert!(seen.into_iter().all(|ok| ok));
        });
        let mut used = std::collections::HashSet::new();
        for seq in 0..192u8 {
            if seq % 16 == 0 {
                used.insert(route.fail_primary_for_test(dst, src.uses_cost_routes(), seq % 32 != 0).unwrap());
            }
            let mut bytes = [0u8; 128];
            bytes[0] = 0x45;
            bytes[3] = 128;
            bytes[8] = 64;
            bytes[9] = 17;
            bytes[12..16].copy_from_slice(&v4(1).octets());
            bytes[20..26].copy_from_slice(&[0x12, 0x34, 0x12, 0x35, 0, 108]);
            bytes[28] = seq;
            set_packet_destination(&mut bytes, ip);
            src.send_msg_by_ip(ZCPacket::new_with_payload(&bytes), ip, true).await.unwrap();
            if seq % 8 == 7 { tokio::task::yield_now().await; }
        }
        assert_eq!(used.len(), 2);
        for hop in used {
            assert!(crate::peers::link_policy::forwarded_bytes(hop, dst) >= 16 * 128);
        }
        receive.await.unwrap();
        for peer in peers { peer.clear_resources().await; }
    }

    #[cfg(feature = "aes-gcm")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn five_hop_sync_recovers_after_bridge_reconnect() {
        let mut peers = Vec::new();
        let mut receivers = Vec::new();
        let ip = |n| IpAddr::V4(Ipv4Addr::new(10, 94, 1, n));
        for n in 1..=6 {
            let mut runtime = portable_runtime_config("five-hop-sync");
            runtime.core.routes.ipv4 = Some(IpPrefix::new(ip(n), 24).unwrap());
            let (tx, rx) = host_packet_channel();
            let peer =
                PeerManagerCore::new_portable_for_test(PortablePeerManagerConfig::new(runtime), tx)
                    .unwrap();
            peer.run().await.unwrap();
            peers.push(peer);
            receivers.push(rx);
        }
        let connect = |i: usize| {
            let a = &peers[i];
            let b = &peers[i + 1];
            async move {
                let (client, server) = crate::tunnel::ring::create_ring_tunnel_pair();
                let (a, b) =
                    tokio::join!(a.add_client_tunnel(client), b.add_tunnel_as_server(server));
                a.unwrap();
                b.unwrap();
            }
        };
        let wait = |up| {
            let first = &peers[0];
            let last = &peers[5];
            async move {
                let start = std::time::Instant::now();
                tokio::time::timeout(Duration::from_secs(6), async {
                    loop {
                        let forward = first.get_msg_dst_peer(&ip(6)).await.0 == [last.my_peer_id()];
                        let back = last.get_msg_dst_peer(&ip(1)).await.0 == [first.my_peer_id()];
                        if forward == up && back == up {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("five-hop route failed to converge in both directions");
                println!("five-hop up={up} elapsed={:?}", start.elapsed());
            }
        };
        for i in 0..5 {
            connect(i).await;
        }
        wait(true).await;
        // Pause inbound route updates on the entire chain and age all remote
        // LSAs by two hours. The data plane must still deliver in both directions.
        let routes: Vec<_> = peers
            .iter()
            .map(|p| p.route_algo_inst.ospf_route().unwrap())
            .collect();
        let mut paused = Vec::new();
        for route in &routes {
            paused.push(route.pause_inbound_sync_and_age_routes().await);
        }
        for (src, dst) in [(0usize, 5usize), (5, 0)] {
            let mut bytes = [0u8; 64];
            bytes[0] = 0x45;
            bytes[3] = 64;
            bytes[8] = 64;
            bytes[9] = 17;
            bytes[12..16].copy_from_slice(&[10, 94, 1, src as u8 + 1]);
            bytes[20..26].copy_from_slice(&[0x12, 0x34, 0x12, 0x35, 0, 44]);
            bytes[28] = 83 + src as u8;
            let target = ip(dst as u8 + 1);
            set_packet_destination(&mut bytes, target);
            peers[src]
                .send_msg_by_ip(ZCPacket::new_with_payload(&bytes), target, true)
                .await
                .unwrap();
            let packet = tokio::time::timeout(Duration::from_secs(2), receivers[dst].recv())
                .await
                .expect("lost forwarding during route sync outage")
                .unwrap();
            assert_eq!(packet.payload()[28], bytes[28]);
            assert_eq!(packet.payload()[8], 60);
        }
        drop(paused);
        // Then simulate actual loss of the same middle row at both ends.
        for _ in 0..2 {
            let first = peers[0].route_algo_inst.ospf_route().unwrap();
            let last = peers[5].route_algo_inst.ospf_route().unwrap();
            let middle = peers[2].my_peer_id();
            let started = std::time::Instant::now();
            tokio::join!(
                first.expire_route_for_test(middle),
                last.expire_route_for_test(middle)
            );
            wait(true).await;
            println!("five-hop expiry recovery elapsed={:?}", started.elapsed());
        }
        for _ in 0..3 {
            peers[2]
                .get_peer_map()
                .close_peer(peers[3].my_peer_id())
                .await
                .unwrap();
            wait(false).await;
            connect(2).await;
            wait(true).await;
        }
        for peer in peers {
            peer.clear_resources().await;
        }
    }

    async fn check_nic_filter_destination_routing(addresses: [IpAddr; 4]) {
        let [source, original, rewritten, unrouted] = addresses;
        let mut peers = Vec::new();
        let mut receivers = Vec::new();
        for address in [source, original, rewritten] {
            let mut runtime = portable_runtime_config("nic-filter-routing");
            if address.is_ipv4() {
                runtime.core.routes.ipv4 = Some(IpPrefix::new(address, 24).unwrap());
            } else {
                runtime.core.routes.ipv6 = Some(IpPrefix::new(address, 64).unwrap());
            }
            let (sender, receiver) = host_packet_channel();
            let peer = PeerManagerCore::new_portable_for_test(
                PortablePeerManagerConfig::new(runtime),
                sender,
            )
            .unwrap();
            peer.run().await.unwrap();
            peers.push(peer);
            receivers.push(receiver);
        }
        let sender = &peers[0];
        for peer in &peers[1..] {
            let (client, server) = crate::tunnel::ring::create_ring_tunnel_pair();
            let (client_result, server_result) = tokio::join!(
                sender.add_client_tunnel(client),
                peer.add_tunnel_as_server(server),
            );
            client_result.unwrap();
            server_result.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if sender.get_msg_dst_peer(&original).await == (vec![peers[1].my_peer_id()], false)
                    && sender.get_msg_dst_peer(&rewritten).await
                        == (vec![peers[2].my_peer_id()], false)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both destination routes must be ready before sending");
        assert_eq!(
            sender.get_msg_dst_peer(&unrouted).await,
            (Vec::new(), false)
        );
        sender
            .add_nic_packet_process_pipeline(Box::new(DestinationRewriteNicFilter(rewritten)))
            .await;

        // Exercise both misdelivery to an existing peer and silent loss for an
        // address with no route. Send once per case, without retrying data packets.
        for destination in [original, unrouted] {
            let mut payload = match source {
                IpAddr::V4(source) => {
                    let mut payload = vec![0u8; 20];
                    payload[0] = 0x45;
                    payload[2..4].copy_from_slice(&20u16.to_be_bytes());
                    payload[8] = 64;
                    payload[9] = 253; // Experimental protocol; no transport header.
                    payload[12..16].copy_from_slice(&source.octets());
                    payload
                }
                IpAddr::V6(source) => {
                    let mut payload = vec![0u8; 40];
                    payload[0] = 0x60;
                    payload[6] = 59; // No next header.
                    payload[7] = 64;
                    payload[8..24].copy_from_slice(&source.octets());
                    payload
                }
            };
            set_packet_destination(&mut payload, destination);
            sender
                .send_msg_by_ip(ZCPacket::new_with_payload(&payload), destination, false)
                .await
                .unwrap();

            let packet = tokio::time::timeout(Duration::from_secs(5), receivers[2].recv())
                .await
                .expect("rewritten destination peer did not receive the packet")
                .unwrap()
                .into_core_packet();
            set_packet_destination(&mut payload, rewritten);
            assert_eq!(packet.payload(), payload);
            let header = packet.peer_manager_header().unwrap();
            assert_eq!(header.from_peer_id.get(), sender.my_peer_id());
            assert_eq!(header.to_peer_id.get(), peers[2].my_peer_id());
            assert!(
                tokio::time::timeout(Duration::from_millis(100), receivers[1].recv())
                    .await
                    .is_err(),
                "packet reached the old destination"
            );
        }

        for peer in &peers {
            peer.clear_resources().await;
        }
    }

    #[tokio::test]
    async fn nic_filter_rewritten_ipv4_destination_controls_routing() {
        check_nic_filter_destination_routing([
            "10.82.0.1".parse().unwrap(),
            "10.82.0.2".parse().unwrap(),
            "10.82.0.3".parse().unwrap(),
            "10.82.0.99".parse().unwrap(),
        ])
        .await;
    }

    #[tokio::test]
    async fn nic_filter_rewritten_ipv6_destination_controls_routing() {
        check_nic_filter_destination_routing([
            "fd00::1".parse().unwrap(),
            "fd00::2".parse().unwrap(),
            "fd00::3".parse().unwrap(),
            "fd00::99".parse().unwrap(),
        ])
        .await;
    }

    #[tokio::test]
    async fn foreign_network_stop_waits_for_inflight_admission() {
        let core = build_portable_for_test(portable_runtime_config("portable-net")).unwrap();
        let manager = core.foreign_network_manager.clone();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let admission_manager = manager.clone();
        let admission_entered = entered.clone();
        let admission_release = release.clone();
        let admission = tokio::spawn(async move {
            admission_manager
                .hold_admission_for_test(admission_entered, admission_release)
                .await
        });
        entered.notified().await;

        let stop_manager = manager.clone();
        let stop = tokio::spawn(async move { stop_manager.stop().await });
        tokio::task::yield_now().await;
        assert!(!stop.is_finished());

        release.notify_waiters();
        admission.await.unwrap().unwrap();
        stop.await.unwrap();
        assert!(manager.is_stopped_for_test().await);
        assert!(!manager.admission_is_open_for_test().await);

        core.clear_resources().await;
    }

    #[tokio::test]
    async fn portable_peer_manager_uses_host_context_adapters() {
        let config = PortablePeerManagerConfig::new(portable_runtime_config("portable-net"));
        let runtime_config = CoreRuntimeConfigStore::new(
            CoreRuntimeConfig::default(),
            Arc::new(config.snapshot.clone()),
        );
        let public_ipv6_runtime =
            CorePublicIpv6Runtime::new(runtime_config.clone(), Arc::new(()), Arc::new(()));
        let events = Arc::new(CountingPeerEventSink::default());
        let (packet_tx, _packet_rx) = host_packet_channel();

        let core = PeerManagerCore::new(
            config,
            Vec::new(),
            runtime_config,
            Arc::new(()),
            packet_tx,
            public_ipv6_runtime,
            events.clone(),
            None,
            Arc::new(()),
        )
        .unwrap();

        core.context.issue_event(PeerEvent::PeerAdded(99));
        assert_eq!(events.0.load(Ordering::Relaxed), 1);
        core.clear_resources().await;
    }

    #[tokio::test]
    async fn portable_peer_assembly_preserves_submitted_acl_groups() {
        let mut config = PortablePeerManagerConfig::new(portable_runtime_config("portable-net"));
        let acl = crate::proto::acl::Acl {
            acl_v1: Some(crate::proto::acl::AclV1 {
                chains: Vec::new(),
                group: Some(crate::proto::acl::GroupInfo {
                    declares: vec![crate::proto::acl::GroupIdentity {
                        group_name: "ops".to_owned(),
                        group_secret: "ops-secret".to_owned(),
                    }],
                    members: vec!["ops".to_owned()],
                }),
            }),
        };
        config.snapshot.set_acl_groups(Some(&acl));
        let (packet_tx, _packet_rx) = host_packet_channel();

        let core = PeerManagerCore::new_portable_for_test(config, packet_tx).unwrap();

        let groups = core.context.peer_groups(86);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].group_name, "ops");
        assert!(groups[0].verify("ops-secret", 86));
        assert_eq!(core.context.acl_group_declarations()[0].group_name, "ops");
        core.clear_resources().await;
    }

    #[tokio::test]
    async fn credential_peer_policy_sync_excludes_group_material() {
        let mut runtime = portable_runtime_config("portable-net");
        runtime.network_identity.network_secret = None;
        runtime.network_identity.network_secret_digest = None;
        runtime.secure_mode = Some(credential_secure_mode());
        let core = Arc::new(build_portable_for_test(runtime).unwrap());

        let acl = crate::proto::acl::Acl {
            acl_v1: Some(crate::proto::acl::AclV1 {
                chains: Vec::new(),
                group: Some(crate::proto::acl::GroupInfo {
                    declares: vec![crate::proto::acl::GroupIdentity {
                        group_name: "ops".to_owned(),
                        group_secret: "ops-secret".to_owned(),
                    }],
                    members: vec!["ops".to_owned()],
                }),
            }),
        };
        let mut services = CoreRuntimeConfig::default();
        services.acl.acl = Some(acl.clone());
        let mut source_peer = core.runtime_config.snapshot().peer.as_ref().clone();
        source_peer.set_acl_groups(Some(&acl));
        let source = CoreRuntimeConfigStore::new(services, Arc::new(source_peer));

        core.follow_network_policy(source.clone(), vec!["ops".to_owned()])
            .await
            .unwrap();

        let applied = core.runtime_config.snapshot();
        assert!(applied.peer.acl_group_declarations.is_empty());
        assert!(applied.peer.peer_group_memberships.is_empty());
        assert!(
            applied
                .services
                .acl
                .acl
                .as_ref()
                .unwrap()
                .acl_v1
                .as_ref()
                .unwrap()
                .group
                .is_none()
        );

        source.update_services(|services| {
            services.acl.tcp_whitelist = vec!["22".to_owned()];
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let applied = core.runtime_config.snapshot();
                if applied.services.acl.tcp_whitelist == ["22"] {
                    assert!(
                        applied
                            .services
                            .acl
                            .acl
                            .as_ref()
                            .unwrap()
                            .acl_v1
                            .as_ref()
                            .unwrap()
                            .group
                            .is_none()
                    );
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        core.clear_resources().await;
    }

    #[tokio::test]
    async fn node_snapshot_exposes_normalized_runtime_state() {
        let instance_id = uuid::Uuid::from_u128(0x00112233445566778899aabbccddeeff);
        let mut runtime = portable_runtime_config("portable-net");
        runtime.core.node.instance_id = Some(*instance_id.as_bytes());
        runtime.core.node.hostname = Some("portable-node".to_owned());
        runtime.core.routes.ipv4 = Some(IpPrefix::new("10.20.0.91".parse().unwrap(), 16).unwrap());
        runtime.core.routes.proxy_networks = vec![ProxyNetworkConfig {
            real: IpPrefix::new("10.40.0.0".parse().unwrap(), 16).unwrap(),
            mapped: Some(IpPrefix::new("10.50.0.0".parse().unwrap(), 16).unwrap()),
        }];
        runtime.stun_info.public_ip = vec!["192.0.2.91".to_owned()];
        let core = build_portable_for_test(runtime).unwrap();
        let listener = Url::parse("tcp://0.0.0.0:11010").unwrap();

        let snapshot = core.node_snapshot(vec![listener.clone()]).await;

        assert_eq!(snapshot.peer_id, core.my_peer_id());
        assert_eq!(snapshot.instance_id, instance_id);
        assert_eq!(snapshot.hostname, "portable-node");
        assert_eq!(snapshot.ipv4_addr, Some("10.20.0.91/16".parse().unwrap()));
        assert_eq!(snapshot.proxy_networks.len(), 1);
        assert_eq!(snapshot.listeners, vec![listener]);
        assert_eq!(snapshot.stun_info.public_ip, vec!["192.0.2.91"]);
        assert_eq!(snapshot.version, env!("CARGO_PKG_VERSION"));
        assert!(snapshot.public_ipv6_addr.is_none());
        assert!(snapshot.ipv6_public_addr_prefix.is_none());

        let dns_identity = core.dns_route_identity();
        assert_eq!(
            dns_identity,
            (
                "portable-node".to_owned(),
                Some("10.20.0.91/16".parse::<cidr::Ipv4Inet>().unwrap().into()),
                String::new(),
            )
        );
    }

    #[tokio::test]
    async fn portable_peer_manager_auth_uses_managed_credentials() {
        let admin_a = build_portable_for_test(portable_runtime_config("portable-net")).unwrap();
        let admin_b = build_portable_for_test(portable_runtime_config("portable-net")).unwrap();
        let generated = admin_a.credential_manager().generate_credential(
            vec!["guest".to_owned()],
            false,
            Vec::new(),
            Duration::from_secs(3600),
        );
        let private_bytes: [u8; 32] = BASE64_STANDARD
            .decode(generated.secret)
            .unwrap()
            .try_into()
            .unwrap();
        let public_key = PublicKey::from(&StaticSecret::from(private_bytes));

        assert!(
            admin_a
                .context
                .is_pubkey_trusted(public_key.as_bytes(), "portable-net")
        );
        assert!(
            !admin_a
                .context
                .is_pubkey_trusted(public_key.as_bytes(), "other")
        );
        let trusted = admin_a.context.trusted_credential_pubkeys("secret");
        assert_eq!(trusted.len(), 1);

        let propagated_key = trusted[0].credential.as_ref().unwrap().pubkey.clone();
        admin_b.context.update_trusted_keys(
            std::collections::HashMap::from([(
                propagated_key.clone(),
                crate::peers::context::TrustedKeyMetadata {
                    source: crate::peers::context::TrustedKeySource::OspfCredential,
                    expiry_unix: None,
                },
            )]),
            "portable-net",
        );
        assert!(
            admin_b
                .context
                .is_pubkey_trusted(&propagated_key, "portable-net")
        );
        assert!(admin_b.context.is_pubkey_trusted_with_source(
            &propagated_key,
            "portable-net",
            crate::peers::context::TrustedKeySource::OspfCredential,
        ));
        assert!(!admin_b.context.is_pubkey_trusted_with_source(
            &propagated_key,
            "portable-net",
            crate::peers::context::TrustedKeySource::OspfNode,
        ));

        assert!(
            admin_a
                .credential_manager()
                .revoke_credential(&generated.credential_id)
                .unwrap()
        );
        admin_b
            .context
            .update_trusted_keys(std::collections::HashMap::new(), "portable-net");
        assert!(
            !admin_b
                .context
                .is_pubkey_trusted(&propagated_key, "portable-net")
        );
    }

    #[tokio::test]
    async fn portable_host_policy_controls_local_exit_node_fallback() {
        let external_ipv4 = Ipv4Addr::new(203, 0, 113, 10);
        let default_core =
            build_portable_for_test(portable_runtime_config("portable-net")).unwrap();
        assert_eq!(
            default_core.get_msg_dst_peer_ipv4(&external_ipv4).await,
            (Vec::new(), false)
        );

        let mut runtime = portable_runtime_config("portable-net");
        runtime.host_routing.local_exit_node_fallback = true;
        let fallback_core = build_portable_for_test(runtime).unwrap();
        assert_eq!(
            fallback_core.get_msg_dst_peer_ipv4(&external_ipv4).await,
            (vec![fallback_core.my_peer_id()], true)
        );
    }

    #[tokio::test]
    async fn portable_peer_manager_rejects_inconsistent_network_names() {
        let mut runtime = portable_runtime_config("identity-net");
        runtime.core.node.network_name = "node-net".to_owned();
        let (packet_tx, _packet_rx) = host_packet_channel();

        let result = PeerManagerCore::new_portable_for_test(
            PortablePeerManagerConfig::new(runtime),
            packet_tx,
        );

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn portable_peer_manager_rejects_unavailable_config_capabilities() {
        let mut digest_mismatch = portable_runtime_config("portable-net");
        digest_mismatch.network_identity.network_secret_digest = Some([1; 32]);
        assert!(build_portable_for_test(digest_mismatch).is_err());

        let mut secure_without_keys = portable_runtime_config("portable-net");
        secure_without_keys.secure_mode = Some(crate::proto::common::SecureModeConfig {
            enabled: true,
            ..Default::default()
        });
        assert!(build_portable_for_test(secure_without_keys).is_err());

        let mut mismatched_keys = portable_runtime_config("portable-net");
        mismatched_keys.secure_mode = Some(credential_secure_mode());
        mismatched_keys
            .secure_mode
            .as_mut()
            .unwrap()
            .local_public_key = Some(BASE64_STANDARD.encode([9; 32]));
        assert!(build_portable_for_test(mismatched_keys).is_err());

        let mut credential_without_secure_mode = portable_runtime_config("portable-net");
        credential_without_secure_mode
            .network_identity
            .network_secret = None;
        credential_without_secure_mode
            .network_identity
            .network_secret_digest = None;
        assert!(build_portable_for_test(credential_without_secure_mode).is_err());
    }

    #[tokio::test]
    async fn portable_peer_manager_accepts_credential_client_config() {
        let mut runtime = portable_runtime_config("portable-net");
        runtime.network_identity.network_secret = None;
        runtime.network_identity.network_secret_digest = None;
        runtime.secure_mode = Some(credential_secure_mode());

        let core = build_portable_for_test(runtime).unwrap();
        assert!(core.context.feature_flags().is_credential_peer);
        assert!(core.context.network_identity().network_secret.is_none());
        assert!(core.is_secure_mode_enabled);
        core.clear_resources().await;
    }

    #[tokio::test]
    async fn portable_peer_manager_accepts_legacy_unlimited_limits() {
        let runtime = portable_runtime_config("portable-net");
        let mut flags = PortablePeerManagerConfig::new(runtime.clone())
            .snapshot
            .flags;
        flags.instance_recv_bps_limit = u64::MAX;
        flags.foreign_relay_bps_limit = u64::MAX;
        let mut config = PortablePeerManagerConfig::new(runtime.clone());
        config.snapshot = PeerRuntimeSnapshot::new(runtime, flags);

        let core = build_portable_config_for_test(config).unwrap();
        assert!(core.context.recv_limiter("portable-net", false).is_none());
        assert!(core.context.recv_limiter("foreign-net", true).is_none());
        core.clear_resources().await;
    }

    #[tokio::test]
    async fn portable_peer_manager_builds_configured_recv_limiters() {
        let mut runtime = portable_runtime_config("portable-net");
        runtime.core.traffic.instance_recv_bps_limit = Some(1024);
        runtime.core.traffic.foreign_relay_bps_limit = Some(2048);
        let core = build_portable_for_test(runtime).unwrap();

        let instance_a = core.context.recv_limiter("portable-net", false).unwrap();
        let instance_b = core.context.recv_limiter("other-net", false).unwrap();
        assert!(Arc::ptr_eq(&instance_a, &instance_b));

        let foreign_a = core.context.recv_limiter("foreign-a", true).unwrap();
        let foreign_a_again = core.context.recv_limiter("foreign-a", true).unwrap();
        let foreign_b = core.context.recv_limiter("foreign-b", true).unwrap();
        let foreign_named_instance = core.context.recv_limiter("instance", true).unwrap();
        assert!(Arc::ptr_eq(&foreign_a, &foreign_a_again));
        assert!(!Arc::ptr_eq(&foreign_a, &foreign_b));
        assert!(!Arc::ptr_eq(&instance_a, &foreign_a));
        assert!(!Arc::ptr_eq(&instance_a, &foreign_named_instance));

        core.clear_resources().await;
        assert!(core.context.recv_limiter("portable-net", false).is_none());
        assert!(core.context.recv_limiter("foreign-a", true).is_none());
    }

    #[tokio::test]
    async fn portable_peer_manager_rejects_invalid_identity_and_prefixes() {
        let mut digest_only = portable_runtime_config("portable-net");
        digest_only.network_identity.network_secret = None;
        digest_only.network_identity.network_secret_digest = Some([1; 32]);
        assert!(build_portable_for_test(digest_only).is_err());

        let mut wrong_family = portable_runtime_config("portable-net");
        wrong_family.core.routes.ipv4 = Some(IpPrefix {
            address: "2001:db8::1".parse().unwrap(),
            prefix_len: 64,
        });
        assert!(build_portable_for_test(wrong_family).is_err());

        let mut proxy_host_bits = portable_runtime_config("portable-net");
        proxy_host_bits.core.routes.proxy_networks = vec![crate::config::ProxyNetworkConfig {
            real: IpPrefix::new("10.50.0.7".parse().unwrap(), 16).unwrap(),
            mapped: None,
        }];
        assert!(build_portable_for_test(proxy_host_bits).is_err());

        let mut wrong_proxy_family = portable_runtime_config("portable-net");
        wrong_proxy_family.core.routes.proxy_networks = vec![crate::config::ProxyNetworkConfig {
            real: IpPrefix::new("10.50.0.0".parse().unwrap(), 16).unwrap(),
            mapped: Some(IpPrefix::new("2001:db8::".parse().unwrap(), 64).unwrap()),
        }];
        assert!(build_portable_for_test(wrong_proxy_family).is_err());

        let mut advertised = portable_runtime_config("portable-net");
        advertised
            .core
            .routes
            .advertised_routes
            .push(IpPrefix::new("10.60.0.0".parse().unwrap(), 16).unwrap());
        assert!(build_portable_for_test(advertised).is_err());

        let mut foreign = portable_runtime_config("portable-net");
        foreign
            .core
            .routes
            .foreign_networks
            .push(crate::config::ForeignNetworkConfig {
                name: "other-net".to_owned(),
                cidrs: Vec::new(),
            });
        assert!(build_portable_for_test(foreign).is_err());
    }

    #[test]
    fn portable_peer_manager_reports_missing_tokio_runtime() {
        let result = build_portable_for_test(portable_runtime_config("portable-net"));

        let Err(error) = result else {
            panic!("construction outside Tokio must fail");
        };
        assert!(error.to_string().contains("entered Tokio runtime"));
    }

    #[test]
    fn min_latency_policy_respects_direct_only_and_control_traffic() {
        let mut flags = PeerPacketPolicy { latency_first: true, ..Default::default() };
        for kind in [PacketType::Data, PacketType::QuicSrc, PacketType::KcpDst] {
            assert!(matches!(forwarding_policy(flags, kind as u8, false), NextHopPolicy::LeastCost));
        }
        assert!(matches!(forwarding_policy(flags, PacketType::Ping as u8, false), NextHopPolicy::LeastHop));
        flags.p2p_only = true;
        assert!(matches!(forwarding_policy(flags, PacketType::Data as u8, true), NextHopPolicy::LeastHop));
    }

    #[test]
    fn recent_traffic_fanout_policy_only_marks_single_peer() {
        assert!(should_mark_recent_traffic_for_fanout(0));
        assert!(should_mark_recent_traffic_for_fanout(1));
        assert!(!should_mark_recent_traffic_for_fanout(2));
    }

    fn resolved_remote_addr_from_url(addr: Option<&str>) -> Option<ProtoUrl> {
        addr.map(|addr| Url::parse(addr).unwrap().into())
    }

    #[test]
    fn resolved_remote_addr_check_rejects_virtual_network_ip() {
        let context: ArcPeerContext = Arc::new(SameNetworkContext {
            contains_every_address: false,
        });
        let resolved_remote_addr = resolved_remote_addr_from_url(Some("tcp://10.144.0.2:1234"));

        let err =
            check_resolved_remote_addr_not_from_virtual_network(&context, resolved_remote_addr);

        assert!(matches!(err, Err(Error::Other(_))));
    }

    #[test]
    fn resolved_remote_addr_check_allows_external_or_non_ip_sources() {
        let context: ArcPeerContext = Arc::new(SameNetworkContext {
            contains_every_address: false,
        });
        for resolved_remote_addr_url in [
            Some("tcp://192.0.2.10:1234"),
            Some("tcp://example.test:1234"),
            Some("ring://peer"),
            Some("unix:///tmp/dokitier.sock"),
            None,
        ] {
            assert!(
                check_resolved_remote_addr_not_from_virtual_network(
                    &context,
                    resolved_remote_addr_from_url(resolved_remote_addr_url),
                )
                .is_ok()
            );
        }
    }

    #[test]
    fn resolved_remote_addr_check_allows_loopback_inside_virtual_network() {
        let context: ArcPeerContext = Arc::new(SameNetworkContext {
            contains_every_address: true,
        });
        let resolved_remote_addr = resolved_remote_addr_from_url(Some("tcp://127.0.0.1:1234"));

        let ret =
            check_resolved_remote_addr_not_from_virtual_network(&context, resolved_remote_addr);

        assert!(ret.is_ok());
    }

    #[test]
    fn disable_relay_data_classifies_data_plane_packets_only() {
        for packet_type in [
            PacketType::Data,
            PacketType::KcpSrc,
            PacketType::KcpDst,
            PacketType::QuicSrc,
            PacketType::QuicDst,
            PacketType::DataWithKcpSrcModified,
            PacketType::DataWithQuicSrcModified,
            PacketType::ForeignNetworkPacket,
        ] {
            assert!(is_relay_data_packet(packet_type as u8));
        }

        for packet_type in [
            PacketType::RpcReq,
            PacketType::RpcResp,
            PacketType::Ping,
            PacketType::Pong,
            PacketType::HandShake,
            PacketType::NoiseHandshakeMsg1,
            PacketType::NoiseHandshakeMsg2,
            PacketType::NoiseHandshakeMsg3,
            PacketType::RelayHandshake,
            PacketType::RelayHandshakeAck,
        ] {
            assert!(!is_relay_data_packet(packet_type as u8));
        }
    }

    #[test]
    fn disable_relay_data_inspects_foreign_network_inner_packet_type() {
        let network_name = "net1".to_string();

        let mut rpc_packet = ZCPacket::new_with_payload(b"rpc");
        rpc_packet.fill_peer_manager_hdr(1, 2, PacketType::RpcReq as u8);
        let mut foreign_rpc_packet =
            ZCPacket::new_for_foreign_network(&network_name, 2, &rpc_packet);
        foreign_rpc_packet.fill_peer_manager_hdr(10, 20, PacketType::ForeignNetworkPacket as u8);

        assert_eq!(
            foreign_rpc_packet.foreign_network_inner_packet_type(),
            Some(PacketType::RpcReq as u8)
        );
        assert!(!is_relay_data_zc_packet(&foreign_rpc_packet));

        let mut data_packet = ZCPacket::new_with_payload(b"data");
        data_packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        let mut foreign_data_packet =
            ZCPacket::new_for_foreign_network(&network_name, 2, &data_packet);
        foreign_data_packet.fill_peer_manager_hdr(10, 20, PacketType::ForeignNetworkPacket as u8);

        assert_eq!(
            foreign_data_packet.foreign_network_inner_packet_type(),
            Some(PacketType::Data as u8)
        );
        assert!(is_relay_data_zc_packet(&foreign_data_packet));
    }

    fn data_packet(from_peer_id: PeerId, to_peer_id: PeerId) -> ZCPacket {
        let mut packet = ZCPacket::new_with_payload(b"data");
        packet.fill_peer_manager_hdr(from_peer_id, to_peer_id, PacketType::Data as u8);
        packet
    }

    #[test]
    fn forged_attached_source_header_does_not_bypass_relay_disable() {
        let packet = data_packet(77, 3);
        for origin in [
            PeerConnectionOrigin::Manual,
            PeerConnectionOrigin::Direct,
            PeerConnectionOrigin::Listener,
            PeerConnectionOrigin::TcpHolePunch,
            PeerConnectionOrigin::UdpHolePunch,
        ] {
            let network_ingress = PeerPacketIngress::Peer {
                peer_id: 2,
                conn_id: PeerConnId::new_v4(),
                origin,
            };

            assert!(should_drop_relay_data(
                true,
                &packet,
                1,
                network_ingress,
                false,
            ));
        }
    }

    #[test]
    fn attached_ingress_and_destination_bypass_relay_disable() {
        let packet = data_packet(2, 3);
        let attached_ingress = PeerPacketIngress::Peer {
            peer_id: 2,
            conn_id: PeerConnId::new_v4(),
            origin: PeerConnectionOrigin::Attached,
        };
        let network_ingress = PeerPacketIngress::Peer {
            peer_id: 2,
            conn_id: PeerConnId::new_v4(),
            origin: PeerConnectionOrigin::Listener,
        };

        assert!(!should_drop_relay_data(
            true,
            &packet,
            1,
            attached_ingress,
            false,
        ));
        assert!(!should_drop_relay_data(
            true,
            &packet,
            1,
            network_ingress,
            true,
        ));
    }

    fn route_with_ipv4(
        peer_id: u32,
        ipv4_addr: Option<std::net::Ipv4Addr>,
    ) -> crate::proto::core_peer::peer::Route {
        crate::proto::core_peer::peer::Route {
            peer_id,
            ipv4_addr: ipv4_addr.map(|addr| cidr::Ipv4Inet::new(addr, 24).unwrap().into()),
            ..Default::default()
        }
    }

    #[test]
    fn ipv4_broadcast_peer_selection_skips_peers_without_ipv4() {
        let routes = vec![
            route_with_ipv4(1, Some(std::net::Ipv4Addr::new(10, 126, 126, 1))),
            route_with_ipv4(2, None),
            route_with_ipv4(3, Some(std::net::Ipv4Addr::new(10, 126, 126, 3))),
            route_with_ipv4(4, None),
        ];

        assert_eq!(
            PeerOutboundPacketRouter::select_ipv4_broadcast_peers(&routes, 3),
            vec![1]
        );
    }

    #[test]
    fn gc_recent_traffic_removes_expired_and_connected_entries() {
        let stale_peer = 1;
        let direct_peer = 2;
        let active_peer = 3;
        let recent_have_traffic = DashMap::new();

        recent_have_traffic.insert(
            stale_peer,
            Instant::now() - RECENT_HAVE_TRAFFIC_TTL - Duration::from_millis(1),
        );
        recent_have_traffic.insert(direct_peer, Instant::now());
        recent_have_traffic.insert(active_peer, Instant::now());

        let future_peer = 4;
        recent_have_traffic.insert(future_peer, Instant::now() + Duration::from_secs(1));

        gc_recent_traffic_entries(&recent_have_traffic, Instant::now(), |peer_id| {
            peer_id == direct_peer
        });

        assert!(!recent_have_traffic.contains_key(&stale_peer));
        assert!(!recent_have_traffic.contains_key(&direct_peer));
        assert!(recent_have_traffic.contains_key(&active_peer));
        assert!(recent_have_traffic.contains_key(&future_peer));
    }

    #[test]
    fn recent_traffic_notifies_only_when_demand_becomes_active() {
        let tracker = RecentTrafficTracker::new(1);
        let peer_id = 2;
        let signal = tracker.p2p_demand_notify();

        let initial_version = signal.version();
        tracker.mark(peer_id, false, true, |_| false);
        assert_eq!(signal.version(), initial_version + 1);

        let first_seen = *tracker.recent_have_traffic.get(&peer_id).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        tracker.mark(peer_id, false, true, |_| false);
        assert_eq!(
            signal.version(),
            initial_version + 1,
            "fresh demand should not wake all p2p workers again"
        );
        let refreshed_seen = *tracker.recent_have_traffic.get(&peer_id).unwrap();
        assert!(refreshed_seen > first_seen);

        if let Some(mut last_seen) = tracker.recent_have_traffic.get_mut(&peer_id) {
            *last_seen = Instant::now() - RECENT_HAVE_TRAFFIC_TTL - Duration::from_millis(1);
        }
        tracker.mark(peer_id, false, true, |_| false);
        assert_eq!(signal.version(), initial_version + 2);
    }

    #[test]
    fn recent_traffic_tolerates_future_timestamps() {
        let tracker = RecentTrafficTracker::new(1);
        let peer_id = 2;
        tracker
            .recent_have_traffic
            .insert(peer_id, Instant::now() + Duration::from_secs(1));

        assert!(tracker.has(peer_id, Instant::now(), |_| false));
        tracker.mark(peer_id, false, true, |_| false);
    }
}
