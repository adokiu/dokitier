use super::*;

#[derive(Default)]
pub(super) struct Published {
    pub hops: HashMap<PeerId, PeerId>,
    pub cost: HashMap<PeerId, PeerId>,
    pub spare: HashMap<PeerId, PeerId>,
    pub spare_cost: HashMap<PeerId, PeerId>,
    pub ipv4: HashMap<Ipv4Addr, PeerId>,
    pub ipv6: HashMap<Ipv6Addr, PeerId>,
    pub v4: Arc<PrefixMap<Ipv4Cidr, PeerIdVersion>>,
    pub v6: Arc<PrefixMap<Ipv6Cidr, PeerIdVersion>>,
}

impl Published {
    // Reachability by ID is not sufficient: IP lookup happens before packet
    // forwarding. Check both completeness and ownership. Multiple nodes may
    // legitimately advertise an address, so do not prescribe a tie-break.
    pub(super) fn matches_snapshot(
        &self,
        me: PeerId,
        snapshot: &OspfRouteSnapshot,
        active: &HashSet<PeerId>,
    ) -> bool {
        let lookup = snapshot.lookup();
        let eligible =
            |id: &PeerId| active.contains(id) && !snapshot.suppressed_peer_ids.contains(id);
        let direct = |hop: &PeerId| {
            eligible(hop)
                && lookup
                    .conn_map
                    .get(&me)
                    .is_some_and(|r| r.connected_peers.contains(hop))
                && lookup
                    .conn_map
                    .get(hop)
                    .is_some_and(|r| r.connected_peers.contains(&me))
        };
        if self
            .hops
            .iter()
            .chain(&self.cost)
            .any(|(dst, hop)| *dst != me && (*hop == me || !direct(hop)))
        {
            return false;
        }
        for row in &snapshot.peer_infos {
            if !eligible(&row.peer_id) {
                continue;
            }
            if let Some(addr) = row.info.ipv4_addr
                && !self.ipv4.contains_key(&Ipv4Addr::from(addr))
            {
                return false;
            }
            for addr in [
                row.info.ipv6_addr.and_then(|ip| ip.address),
                row.info
                    .ipv6_public_addr_lease
                    .as_ref()
                    .and_then(|ip| ip.address),
            ]
            .into_iter()
            .flatten()
            {
                if !self.ipv6.contains_key(&Ipv6Addr::from(addr)) {
                    return false;
                }
            }
        }
        self.ipv4.iter().all(|(ip, id)| {
            eligible(id)
                && lookup
                    .peer_info(*id)
                    .and_then(|p| p.ipv4_addr)
                    .map(Ipv4Addr::from)
                    == Some(*ip)
        }) && self.ipv6.iter().all(|(ip, id)| {
            eligible(id)
                && lookup.peer_info(*id).is_some_and(|p| {
                    p.ipv6_addr.and_then(|x| x.address).map(Ipv6Addr::from) == Some(*ip)
                        || p.ipv6_public_addr_lease
                            .as_ref()
                            .and_then(|x| x.address)
                            .map(Ipv6Addr::from)
                            == Some(*ip)
                })
        })
    }
}

fn hops(table: &OspfRouteTable) -> HashMap<PeerId, PeerId> {
    table
        .next_hop_map
        .iter()
        .filter(|e| !table.suppressed_peer_ids.contains_key(e.key()))
        .map(|e| (*e.key(), e.next_hop_peer_id))
        .collect()
}

// D(N,D) < D(N,S) + D(S,D). The neighbour's shortest path cannot
// traverse us. Never extrapolate an additive distance for Smart's
// destination-specific bottleneck objective.
pub(super) fn alternates(
    src: PeerId,
    edges: &[(PeerId, PeerId, i64)],
    primary: &HashMap<PeerId, PeerId>,
) -> HashMap<PeerId, PeerId> {
    let root = dijkstra_peer_edges(edges, src);
    let mut direct = edges
        .iter()
        .filter(|e| e.0 == src && e.2 < AVOID_RELAY_COST as i64)
        .map(|e| (e.2, e.1))
        .collect::<Vec<_>>();
    direct.sort_unstable();
    let mut best = HashMap::<PeerId, (i64, PeerId)>::new();
    // Bound the extra SPF work on high-degree hubs.
    for (first, n) in direct.into_iter().take(8) {
        let dist = dijkstra_peer_edges(edges, n);
        let Some(&(back, _, _)) = dist.get(&src) else {
            continue;
        };
        for (&dst, &(d, _, _)) in &dist {
            if dst == src
                || primary.get(&dst).is_none_or(|p| *p == n)
                || d >= AVOID_RELAY_COST as i64
            {
                continue;
            }
            if root.get(&dst).is_some_and(|r| d < back.saturating_add(r.0)) {
                let candidate = (first.saturating_add(d), n);
                best.entry(dst)
                    .and_modify(|v| *v = (*v).min(candidate))
                    .or_insert(candidate);
            }
        }
    }
    best.into_iter().map(|(dst, (_, n))| (dst, n)).collect()
}

impl PeerRouteServiceImpl {
    pub(super) fn publish(
        &self,
        snapshot: &OspfRouteSnapshot,
        mode: RouteCostMode,
        calc: &RouteCostCalculator,
        reuse: bool,
    ) {
        let table = &self.route_table;
        let prev = self.published.load();
        let mut next = Published {
            hops: hops(table),
            cost: hops(&self.route_table_with_cost),
            ipv4: table
                .ipv4_peer_id_map
                .iter()
                .map(|i| (*i.key(), i.peer_id))
                .collect(),
            ipv6: table
                .ipv6_peer_id_map
                .iter()
                .map(|i| (*i.key(), i.peer_id))
                .collect(),
            v4: table.cidr_peer_id_map.load_full(),
            v6: table.cidr_v6_peer_id_map.load_full(),
            ..Default::default()
        };
        if reuse {
            next.spare.clone_from(&prev.spare);
            next.spare_cost.clone_from(&prev.spare_cost);
        } else {
            let lookup = snapshot.lookup();
            let mut hops_edges = Vec::new();
            let mut cost_edges = Vec::new();
            for row in &snapshot.conn_map {
                let a = row.peer_id;
                if snapshot.suppressed_peer_ids.contains(&a) || !next.hops.contains_key(&a) {
                    continue;
                }
                for &b in &row.connected_peers {
                    if !next.hops.contains_key(&b)
                        || !lookup
                            .conn_map
                            .get(&b)
                            .is_some_and(|r| r.connected_peers.contains(&a))
                    {
                        continue;
                    }
                    let avoid = lookup.get_avoid_relay_data(a);
                    let penalty = if avoid { AVOID_RELAY_COST as i64 } else { 0 };
                    hops_edges.push((a, b, penalty + 1));
                    let w = match mode {
                        RouteCostMode::Smart => continue,
                        RouteCostMode::LeastHop => i64::from(calc.calculate_cost(a, b).max(1)),
                        RouteCostMode::MinLatency => lookup.latency_us(a, b, calc),
                    };
                    cost_edges.push((a, b, penalty + w));
                }
            }
            next.spare = alternates(self.my_peer_id, &hops_edges, &next.hops);
            if mode == RouteCostMode::Smart {
                next.spare_cost = self.route_table_with_cost.smart_spare.lock().clone();
            } else {
                next.spare_cost = alternates(self.my_peer_id, &cost_edges, &next.cost);
            }
        }
        self.published.store(Arc::new(next));
    }

    pub(super) fn forwarding_hop(&self, dst: PeerId, cost: bool) -> Option<PeerId> {
        let published = self.published.load();
        let (main, spare) = if cost {
            (&published.cost, &published.spare_cost)
        } else {
            (&published.hops, &published.spare)
        };
        let hop = *main.get(&dst)?;
        let down = self.failed.load();
        if !down.contains(&hop) {
            return Some(hop);
        }
        spare.get(&dst).copied().filter(|n| !down.contains(n))
    }

    pub(super) async fn spf_worker(self: Arc<Self>, sync: RouteSessionManager) {
        loop {
            self.spf_notify.notified().await;
            if !self.urgent.swap(false, Ordering::AcqRel) {
                tokio::select! {
                    _=crate::foundation::time::sleep(Duration::from_millis(15))=>{}
                    _=self.expedite.notified()=>{}
                }
            }
            let service = self.clone();
            let Some(started) = self.dirty_since.swap(None) else {
                continue;
            };
            if let Err(error) = tokio::task::spawn_blocking(move || {
                if service.stopped.load(Ordering::Acquire) {
                    return;
                }
                service.rebuild_and_cache();
                service.update_foreign_network_owner_map();
            })
            .await
            {
                tracing::error!(?error, "route computation failed");
                continue;
            }
            self.health
                .convergence_us
                .store(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            self.notify_public_ipv6_route_change();
            sync.sync_now("published routes");
        }
    }
}

#[derive(PartialEq)]
pub(super) struct GraphInputs {
    mode: RouteCostMode,
    generation: u64,
    links: BTreeMap<PeerId, BTreeSet<PeerId>>,
    suppressed: BTreeSet<PeerId>,
    nodes: BTreeMap<PeerId, (bool, u64, u64, BTreeMap<PeerId, (u32, u32, u32)>)>,
}
impl GraphInputs {
    pub fn new(snapshot: &OspfRouteSnapshot, mode: RouteCostMode) -> Self {
        Self {
            mode,
            generation: crate::peers::link_policy::generation(),
            links: snapshot
                .conn_map
                .iter()
                .map(|row| (row.peer_id, row.connected_peers.clone()))
                .collect(),
            suppressed: snapshot.suppressed_peer_ids.clone(),
            nodes: snapshot
                .peer_infos
                .iter()
                .filter(|row| row.info.version != 0)
                .map(|row| {
                    let p = &row.info;
                    (
                        row.peer_id,
                        (
                            p.feature_flag.is_some_and(|f| f.avoid_relay_data),
                            p.bandwidth_up_mbps.to_bits(),
                            p.bandwidth_down_mbps.to_bits(),
                            p.direct_conn_metrics
                                .iter()
                                .map(|(&id, v)| (id, (v.latency_ms, v.latency_us, v.loss_perm)))
                                .collect(),
                        ),
                    )
                })
                .collect(),
        }
    }
}
