use std::{
    collections::BTreeSet,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use crossbeam_utils::atomic::AtomicCell;
use futures::Future;
use std::sync::RwLock;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tracing::Instrument;

use crate::{
    config::PeerId,
    peers::{
        peer_rpc::PeerRpcManager,
        route::{RouteCostCalculator, RouteCostCalculatorInterface},
    },
    proto::{
        core_peer::peer::Route as CoreRoute,
        peer_rpc::{
            GetGlobalPeerMapRequest, GetGlobalPeerMapResponse, GlobalPeerMap, PeerCenterRpc,
            PeerCenterRpcClientFactory, PeerCenterRpcServer, PeerInfoForGlobalMap,
            ReportPeersRequest, ReportPeersResponse,
        },
        rpc_types::{self, controller::BaseController},
    },
};

use super::{Digest, Error, server::PeerCenterServer};

#[async_trait::async_trait]
#[auto_impl::auto_impl(&, Arc, Box)]
pub trait PeerCenterPeerManagerTrait: Send + Sync + 'static {
    async fn list_peers(&self) -> PeerInfoForGlobalMap;
    fn my_peer_id(&self) -> PeerId;
    fn network_name(&self) -> String;
    fn get_rpc_mgr(&self) -> Weak<PeerRpcManager>;
    async fn list_routes(&self) -> Vec<CoreRoute>;

    /// The flooded RoutePeerInfo advertised by `peer_id` (its direct-link
    /// metrics and node bandwidth). Sync: read on the route-build path.
    fn get_peer_route_info(
        &self,
        _peer_id: PeerId,
    ) -> Option<dokitier_proto::peer_rpc::RoutePeerInfo> {
        None
    }
}

struct PeerCenterBase {
    peer_mgr: Arc<dyn PeerCenterPeerManagerTrait>,
    my_peer_id: PeerId,
    tasks: Mutex<JoinSet<()>>,
    lock: Arc<Mutex<()>>,
}

struct PeridicJobCtx<T> {
    my_peer_id: PeerId,
    center_peer: AtomicCell<PeerId>,
    job_ctx: T,
}

impl PeerCenterBase {
    pub async fn init(&self) -> Result<(), Error> {
        let Some(rpc_mgr) = self.peer_mgr.get_rpc_mgr().upgrade() else {
            return Err(Error::Shutdown);
        };
        rpc_mgr.rpc_server().registry().register(
            PeerCenterRpcServer::new(PeerCenterServer::new()),
            &self.peer_mgr.network_name(),
        );
        Ok(())
    }

    async fn select_center_peer(peer_mgr: &dyn PeerCenterPeerManagerTrait) -> Option<PeerId> {
        let peers = peer_mgr.list_routes().await;
        if peers.is_empty() {
            return None;
        }
        // find peer with alphabetical smallest id.
        let mut min_peer = peer_mgr.my_peer_id();
        for peer in peers
            .iter()
            .filter(|r| r.feature_flag.map(|r| !r.is_public_server).unwrap_or(true))
        {
            let peer_id = peer.peer_id;
            if peer_id < min_peer {
                min_peer = peer_id;
            }
        }
        Some(min_peer)
    }

    async fn init_periodic_job<
        T: Send + Sync + 'static + Clone,
        Fut: Future<Output = Result<u32, rpc_types::error::Error>> + Send + 'static,
    >(
        &self,
        job_ctx: T,
        job_fn: impl Fn(
            Box<dyn PeerCenterRpc<Controller = BaseController> + Send>,
            Arc<PeridicJobCtx<T>>,
        ) -> Fut
        + Send
        + Sync
        + 'static,
    ) {
        let my_peer_id = self.my_peer_id;
        let peer_mgr = self.peer_mgr.clone();
        let lock = self.lock.clone();
        self.tasks.lock().await.spawn(
            async move {
                let ctx = Arc::new(PeridicJobCtx {
                    my_peer_id,
                    center_peer: AtomicCell::new(PeerId::default()),
                    job_ctx,
                });
                loop {
                    let Some(center_peer) = Self::select_center_peer(&peer_mgr).await else {
                        // Visible at info on purpose: a node stuck here loses
                        // its peer-center map (all costs fall back to 500)
                        // and this is the only hint it ever gets.
                        tracing::info!("peer-center: no center peer found, sleep 1 second");
                        crate::foundation::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    };
                    let Some(rpc_mgr) = peer_mgr.get_rpc_mgr().upgrade() else {
                        tracing::error!("rpc manager is shutdown, exit periodic job");
                        return;
                    };

                    ctx.center_peer.store(center_peer);
                    let _g = lock.lock().await;
                    let stub = rpc_mgr
                        .rpc_client()
                        .scoped_client::<PeerCenterRpcClientFactory<BaseController>>(
                            my_peer_id,
                            center_peer,
                            peer_mgr.network_name(),
                        );
                    // Hard timeout around the whole job: the two periodic
                    // jobs serialize on the shared lock, so ONE hung RPC
                    // (lost response, dead center peer) used to deadlock the
                    // other job forever — the node silently stopped
                    // reporting and fetching its peer-center map.
                    let ret = match tokio::time::timeout(
                        Duration::from_secs(60),
                        job_fn(stub, ctx.clone()),
                    )
                    .await
                    {
                        Ok(ret) => ret,
                        Err(_) => {
                            tracing::error!(
                                ?center_peer,
                                "peer-center periodic job timed out after 60s"
                            );
                            crate::foundation::time::sleep(Duration::from_secs(5)).await;
                            continue;
                        }
                    };
                    drop(_g);

                    let Ok(sleep_time_ms) = ret else {
                        tracing::error!("periodic job to center server rpc failed: {:?}", ret);
                        crate::foundation::time::sleep(Duration::from_secs(3)).await;
                        continue;
                    };

                    if sleep_time_ms > 0 {
                        crate::foundation::time::sleep(Duration::from_millis(sleep_time_ms as u64))
                            .await;
                    }
                }
            }
            .instrument(tracing::info_span!("periodic_job", ?my_peer_id)),
        );
    }

    pub fn new(peer_mgr: Arc<dyn PeerCenterPeerManagerTrait>) -> Self {
        let my_peer_id = peer_mgr.my_peer_id();
        PeerCenterBase {
            peer_mgr,
            my_peer_id,
            tasks: Mutex::new(JoinSet::new()),
            lock: Arc::new(Mutex::new(())),
        }
    }

    async fn stop(&self) {
        let mut tasks = self.tasks.lock().await;
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
}

#[derive(Clone)]
pub struct PeerCenterInstanceService {
    global_peer_map: Arc<RwLock<GlobalPeerMap>>,
    global_peer_map_digest: Arc<AtomicCell<Digest>>,
}

#[async_trait::async_trait]
impl PeerCenterRpc for PeerCenterInstanceService {
    type Controller = BaseController;

    async fn get_global_peer_map(
        &self,
        _: BaseController,
        _: GetGlobalPeerMapRequest,
    ) -> Result<GetGlobalPeerMapResponse, rpc_types::error::Error> {
        let global_peer_map = self.global_peer_map.read().unwrap();
        Ok(GetGlobalPeerMapResponse {
            global_peer_map: global_peer_map.map.clone(),
            digest: Some(self.global_peer_map_digest.load()),
        })
    }

    async fn report_peers(
        &self,
        _: BaseController,
        _req: ReportPeersRequest,
    ) -> Result<ReportPeersResponse, rpc_types::error::Error> {
        Err(anyhow::anyhow!("not implemented").into())
    }
}

pub struct PeerCenterInstance {
    peer_mgr: Arc<dyn PeerCenterPeerManagerTrait>,

    client: Arc<PeerCenterBase>,
    global_peer_map: Arc<RwLock<GlobalPeerMap>>,
    global_peer_map_digest: Arc<AtomicCell<Digest>>,
    global_peer_map_update_time: Arc<AtomicCell<Instant>>,
}

impl PeerCenterInstance {
    pub fn new(peer_mgr: Arc<dyn PeerCenterPeerManagerTrait>) -> Self {
        PeerCenterInstance {
            peer_mgr: peer_mgr.clone(),
            client: Arc::new(PeerCenterBase::new(peer_mgr.clone())),
            global_peer_map: Arc::new(RwLock::new(GlobalPeerMap::default())),
            global_peer_map_digest: Arc::new(AtomicCell::new(Digest::default())),
            global_peer_map_update_time: Arc::new(AtomicCell::new(Instant::now())),
        }
    }

    pub fn global_peer_map_snapshot(&self) -> GetGlobalPeerMapResponse {
        GetGlobalPeerMapResponse {
            global_peer_map: self.global_peer_map.read().unwrap().map.clone(),
            digest: Some(self.global_peer_map_digest.load()),
        }
    }

    pub async fn init(&self) {
        self.client.init().await.unwrap();
        self.init_get_global_info_job().await;
        self.init_report_peers_job().await;
    }

    pub async fn stop(&self) {
        self.client.stop().await;
    }

    async fn init_get_global_info_job(&self) {
        struct Ctx {
            global_peer_map: Arc<RwLock<GlobalPeerMap>>,
            global_peer_map_digest: Arc<AtomicCell<Digest>>,
            global_peer_map_update_time: Arc<AtomicCell<Instant>>,
        }

        let ctx = Arc::new(Ctx {
            global_peer_map: self.global_peer_map.clone(),
            global_peer_map_digest: self.global_peer_map_digest.clone(),
            global_peer_map_update_time: self.global_peer_map_update_time.clone(),
        });

        self.client
            .init_periodic_job(ctx, |client, ctx| async move {
                if crate::peers::peer_manager::diag_sample() {
                    tracing::info!(
                        center_peer = ?ctx.center_peer.load(),
                        map_entries = ctx.job_ctx.global_peer_map.read().unwrap().map.len(),
                        "peer-center fetch tick"
                    );
                }
                if ctx
                    .job_ctx
                    .global_peer_map_update_time
                    .load()
                    .elapsed()
                    .as_secs()
                    > 120
                {
                    ctx.job_ctx.global_peer_map_digest.store(Digest::default());
                }

                let ret = client
                    .get_global_peer_map(
                        BaseController::default(),
                        GetGlobalPeerMapRequest {
                            digest: ctx.job_ctx.global_peer_map_digest.load(),
                        },
                    )
                    .await;

                let Ok(resp) = ret else {
                    tracing::error!(
                        "get global info from center server got error result: {:?}",
                        ret
                    );
                    return Ok(10000);
                };

                if resp == GetGlobalPeerMapResponse::default() {
                    // digest match, no need to update
                    return Ok(15000);
                }

                tracing::info!(
                    "get global info from center server: {:?}, digest: {:?}",
                    resp.global_peer_map,
                    resp.digest
                );

                for (peer_id, info) in &resp.global_peer_map {
                    if info.bandwidth_up_mbps > 0.0 && info.bandwidth_down_mbps > 0.0 {
                        crate::peers::link_policy::set_node_bandwidth_silent(
                            *peer_id,
                            info.bandwidth_up_mbps,
                            info.bandwidth_down_mbps,
                        );
                        crate::peers::link_policy::set_peer_capacity(
                            *peer_id,
                            info.bandwidth_down_mbps,
                        );
                    }
                }
                *ctx.job_ctx.global_peer_map.write().unwrap() = GlobalPeerMap {
                    map: resp.global_peer_map,
                };
                ctx.job_ctx
                    .global_peer_map_digest
                    .store(resp.digest.unwrap_or_default());
                ctx.job_ctx
                    .global_peer_map_update_time
                    .store(Instant::now());

                Ok(15000)
            })
            .await;
    }

    async fn init_report_peers_job(&self) {
        struct Ctx {
            peer_mgr: Arc<dyn PeerCenterPeerManagerTrait>,
            last_report_peers: Mutex<BTreeSet<PeerId>>,

            last_center_peer: AtomicCell<PeerId>,
            last_report_time: AtomicCell<Instant>,
        }
        let ctx = Arc::new(Ctx {
            peer_mgr: self.peer_mgr.clone(),
            last_report_peers: Mutex::new(BTreeSet::new()),
            last_center_peer: AtomicCell::new(PeerId::default()),
            last_report_time: AtomicCell::new(Instant::now()),
        });

        self.client
            .init_periodic_job(ctx, |client, ctx| async move {
                let my_node_id = ctx.my_peer_id;
                if crate::peers::peer_manager::diag_sample() {
                    tracing::info!(
                        center_peer = ?ctx.center_peer.load(),
                        "peer-center report tick"
                    );
                }
                let mut peers = ctx.job_ctx.peer_mgr.list_peers().await;
                if let Some(bw) = crate::peers::link_policy::node_bandwidth(my_node_id) {
                    peers.bandwidth_up_mbps = bw.up_mbps;
                    peers.bandwidth_down_mbps = bw.down_mbps;
                }
                let peer_list = peers.direct_peers.keys().copied().collect();
                let job_ctx = &ctx.job_ctx;

                // only report when:
                // 1. center peer changed
                // 2. last report time is more than 60 seconds
                // 3. peers changed
                if ctx.center_peer.load() == ctx.job_ctx.last_center_peer.load()
                    && job_ctx.last_report_time.load().elapsed().as_secs() < 60
                    && *job_ctx.last_report_peers.lock().await == peer_list
                {
                    return Ok(5000);
                }

                let ret = client
                    .report_peers(
                        BaseController::default(),
                        ReportPeersRequest {
                            my_peer_id: my_node_id,
                            peer_infos: Some(peers),
                        },
                    )
                    .await;

                if ret.is_ok() {
                    ctx.job_ctx.last_center_peer.store(ctx.center_peer.load());
                    *ctx.job_ctx.last_report_peers.lock().await = peer_list;
                    ctx.job_ctx.last_report_time.store(Instant::now());
                } else {
                    tracing::error!("report peers to center server got error result: {:?}", ret);
                }

                Ok(5000)
            })
            .await;
    }

    pub fn get_rpc_service(&self) -> PeerCenterInstanceService {
        PeerCenterInstanceService {
            global_peer_map: self.global_peer_map.clone(),
            global_peer_map_digest: self.global_peer_map_digest.clone(),
        }
    }

    pub fn get_cost_calculator(&self) -> RouteCostCalculator {
        struct RouteCostCalculatorImpl {
            peer_mgr: Arc<dyn PeerCenterPeerManagerTrait>,

            global_peer_map: Arc<RwLock<GlobalPeerMap>>,

            global_peer_map_clone: GlobalPeerMap,

            last_update_time: AtomicCell<Instant>,
            global_peer_map_update_time: Arc<AtomicCell<Instant>>,

            last_policy_generation: std::sync::atomic::AtomicU64,
        }

        impl RouteCostCalculatorImpl {
            /// Decentralized link metrics first: the flooded RoutePeerInfo
            /// carried by the OSPF sync (peer-center only as fallback for
            /// mixed-version fleets). The flooded data lives in this node's
            /// route table — zero network requests, zero added latency.
            fn direct_conn_metric(
                &self,
                owner: PeerId,
                neighbor: PeerId,
            ) -> Option<(i32, f32)> {
                let info = self.peer_mgr.get_peer_route_info(owner)?;
                let metric = info.direct_conn_metrics.get(&neighbor)?;
                Some((metric.latency_ms as i32, metric.loss_perm as f32 / 10.0))
            }

            fn directed_info(&self, src: PeerId, dst: PeerId) -> Option<(i32, f32)> {
                // Deterministic, node-independent resolution: both endpoints
                // flood their own reading of this link, and a node only falls
                // back to the other side when it has not received one of them
                // yet. Resolving a fixed side first (lower peer id) keeps every
                // node's edge weight identical, which is required for their
                // SPF trees to agree. Without it each node can land on a
                // different side's latency and next hops diverge into loops.
                let (first, second) = if src <= dst { (src, dst) } else { (dst, src) };
                self.direct_conn_metric(first, second)
                    .or_else(|| self.direct_conn_metric(second, first))
                    .or_else(|| {
                        self.global_peer_map_clone
                            .map
                            .get(&first)
                            .and_then(|first_peer_info| first_peer_info.direct_peers.get(&second))
                            .map(|info| (info.latency_ms, info.loss_rate * 100.0))
                    })
            }
        }

        impl RouteCostCalculatorInterface for RouteCostCalculatorImpl {
            fn calculate_cost(&self, src: PeerId, dst: PeerId) -> i32 {
                let (latency, loss) = self
                    .directed_info(src, dst)
                    .or_else(|| self.directed_info(dst, src))
                    .unwrap_or((500, 0.0));
                crate::peers::link_policy::calculate_cost(src, dst, latency, loss)
            }

            fn link_latency_ms(&self, src: PeerId, dst: PeerId) -> i32 {
                self.directed_info(src, dst)
                    .or_else(|| self.directed_info(dst, src))
                    .map(|(latency, _)| latency)
                    .unwrap_or(500)
            }

            fn link_loss_pct(&self, src: PeerId, dst: PeerId) -> f32 {
                self.directed_info(src, dst)
                    .or_else(|| self.directed_info(dst, src))
                    .map(|(_, loss)| loss)
                    .unwrap_or(0.0)
            }

            fn link_forward_total_mbps(&self, src: PeerId, dst: PeerId) -> f64 {
                self.global_peer_map_clone
                    .map
                    .get(&src)
                    .and_then(|info| info.direct_peers.get(&dst))
                    .map(|info| info.dst_rates_mbps.values().sum())
                    .unwrap_or(0.0)
            }

            fn link_dst_rates_map(
                &self,
                src: PeerId,
                dst: PeerId,
            ) -> std::collections::BTreeMap<PeerId, f64> {
                self.global_peer_map_clone
                    .map
                    .get(&src)
                    .and_then(|info| info.direct_peers.get(&dst))
                    .map(|info| info.dst_rates_mbps.clone())
                    .unwrap_or_default()
            }

            fn begin_update(&mut self) {
                let peer_ids: Vec<PeerId>;
                let snapshot;
                {
                    let global_peer_map = self.global_peer_map.read().unwrap();
                    for (peer_id, info) in &global_peer_map.map {
                        if info.bandwidth_up_mbps > 0.0 && info.bandwidth_down_mbps > 0.0 {
                            crate::peers::link_policy::set_node_bandwidth_silent(
                                *peer_id,
                                info.bandwidth_up_mbps,
                                info.bandwidth_down_mbps,
                            );
                        }
                    }
                    peer_ids = global_peer_map.map.keys().copied().collect();
                    snapshot = global_peer_map.clone();
                }
                // Flooded node bandwidth wins: it arrives with the OSPF sync
                // and does not depend on the peer-center aggregator.
                for peer_id in peer_ids {
                    if let Some(info) = self.peer_mgr.get_peer_route_info(peer_id)
                        && info.bandwidth_up_mbps > 0.0
                        && info.bandwidth_down_mbps > 0.0
                    {
                        crate::peers::link_policy::set_node_bandwidth_silent(
                            peer_id,
                            info.bandwidth_up_mbps,
                            info.bandwidth_down_mbps,
                        );
                    }
                }
                self.global_peer_map_clone = snapshot;
                self.last_policy_generation.store(
                    crate::peers::link_policy::generation(),
                    std::sync::atomic::Ordering::Relaxed,
                );
            }

            fn end_update(&mut self) {
                self.last_update_time
                    .store(self.global_peer_map_update_time.load());
            }

            fn need_update(&self) -> bool {
                self.last_update_time.load() < self.global_peer_map_update_time.load()
                    || self.last_policy_generation.load(std::sync::atomic::Ordering::Relaxed)
                        != crate::peers::link_policy::generation()
            }
        }

        Box::new(RouteCostCalculatorImpl {
            peer_mgr: self.peer_mgr.clone(),
            global_peer_map: self.global_peer_map.clone(),
            global_peer_map_clone: GlobalPeerMap::default(),
            last_update_time: AtomicCell::new(
                self.global_peer_map_update_time.load() - Duration::from_secs(1),
            ),
            global_peer_map_update_time: self.global_peer_map_update_time.clone(),
            last_policy_generation: std::sync::atomic::AtomicU64::new(0),
        })
    }
}
