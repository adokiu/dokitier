use super::*;
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
};

static STATE: OnceLock<PathBuf> = OnceLock::new();
static LAST: AtomicU64 = AtomicU64::new(0);

pub fn set_route_state_dir(dir: PathBuf) {
    let _ = STATE.set(dir.join("route-epochs"));
}

fn persist(dir: &Path, key: &str, floor: u64) -> io::Result<u64> {
    fs::create_dir_all(dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(format!("{key}.lock")))?;
    lock.lock()?;
    let path = dir.join(key);
    let prev = match fs::read_to_string(&path) {
        Ok(s) => s
            .trim()
            .parse::<u64>()
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    let epoch = prev
        .checked_add(1)
        .ok_or(io::ErrorKind::InvalidData)?
        .max(floor);
    let tmp = path.with_extension("tmp");
    let mut file = fs::File::create(&tmp)?;
    writeln!(file, "{epoch}")?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, path)?;
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(epoch)
}

pub(super) fn next_epoch(instance: uuid::Uuid, id: PeerId) -> u64 {
    let clock = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64;
    let old = LAST
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            Some(clock.max(v.saturating_add(1)))
        })
        .unwrap();
    let floor = clock.max(old.saturating_add(1));
    if let Some(dir) = STATE.get() {
        match persist(dir, &format!("{instance}-{id}"), floor) {
            Ok(epoch) => {
                LAST.fetch_max(epoch, Ordering::Relaxed);
                return epoch;
            }
            Err(err) => tracing::warn!(?err, ?id, "cannot persist route epoch, using local clock"),
        }
    }
    floor
}

// Legacy peers only know the per-row sequence.
pub(super) fn epoch_cmp(a: u64, b: u64) -> std::cmp::Ordering {
    if a == 0 || b == 0 {
        std::cmp::Ordering::Equal
    } else {
        a.cmp(&b)
    }
}

pub(super) fn bucket(id: PeerId) -> u64 {
    1u64 << (id.wrapping_mul(2654435761) >> 26)
}
pub(super) fn digest(rows: &[RouteInfoSummaryEntry]) -> Vec<u64> {
    // Deterministic, order-independent fingerprint of version headers.
    let mut buckets = vec![0u64; 64];
    for row in rows {
        let mut hash = 0xcbf29ce484222325u64;
        for v in [
            row.peer_id as u64,
            row.boot_epoch,
            row.peer_info_version as u64,
            row.conn_info_version as u64,
        ] {
            hash = (hash ^ v).wrapping_mul(0x100000001b3);
        }
        buckets[bucket(row.peer_id).trailing_zeros() as usize] ^= hash;
    }
    buckets
}

pub(super) fn diff(local: &[RouteInfoSummaryEntry], remote: &[u64]) -> u64 {
    if remote.len() != 64 {
        return u64::MAX;
    }
    digest(local)
        .iter()
        .zip(remote)
        .enumerate()
        .fold(
            0,
            |mask, (i, (a, b))| if a != b { mask | (1 << i) } else { mask },
        )
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) enum Outcome {
    #[default]
    Idle,
    Sent,
    More,
    Failed,
}

#[derive(Debug, Default)]
pub(super) struct ExchangeState {
    pub scan: Option<(Version, Version)>,
    pub negotiated: bool,
    pub digest_at: Option<Instant>,
    pub send_mask: u64,
    pub last_sent: Option<Instant>,
    pub failures: u32,
    pub missing_since: Option<Instant>,
    pub repair_stage: u8,
    pub last_supplement: Option<Instant>,
    pub withdrawals: HashMap<PeerId, (u64, Version, Version, bool)>,
    pub repair: BTreeSet<PeerId>,
}

pub(super) fn marker(item: &WithdrawnPeerInfo) -> (u64, Version, Version, bool) {
    (
        item.boot_epoch,
        item.peer_info_version,
        item.conn_info_version,
        item.by_origin,
    )
}

impl ExchangeState {
    pub fn due(&self) -> bool {
        self.digest_at.is_none_or(|d| Instant::now() >= d)
    }
    pub fn reset_ack(&mut self) {
        self.scan = None;
        self.withdrawals.clear();
        self.digest_at = None;
        self.send_mask = u64::MAX;
    }
}

impl SyncedRouteInfo {
    // During a version upgrade absence of an envelope always means the
    // entire summary. Never infer database loss from an omitted v2 summary.
    pub(super) fn exchange_request(
        &self,
        state: &ExchangeState,
        full: bool,
    ) -> (RouteExchange, Vec<RouteInfoSummaryEntry>) {
        let mut msg = RouteExchange {
            covered: if full || !state.negotiated {
                u64::MAX
            } else {
                state.send_mask
            },
            repair_ids: state.repair.iter().take(128).copied().collect(),
            ..Default::default()
        };
        if msg.covered != 0 {
            let mut rows = self.build_route_info_summary();
            rows.retain(|r| bucket(r.peer_id) & msg.covered != 0);
            return (msg, rows);
        }
        if state.due() {
            msg.digest = digest(&self.build_route_info_summary());
        }
        (msg, vec![])
    }
    pub(super) fn exchange_response(
        &self,
        incoming: Option<&RouteExchange>,
    ) -> (RouteExchange, Vec<RouteInfoSummaryEntry>) {
        let mut msg = RouteExchange::default();
        if incoming.is_some_and(|e| e.digest.is_empty() && e.covered != u64::MAX) {
            return (msg, vec![]);
        }
        let mut rows = self.build_route_info_summary();
        if let Some(incoming) = incoming.filter(|e| !e.digest.is_empty()) {
            msg.request = diff(&rows, &incoming.digest);
            msg.covered = msg.request;
            rows.retain(|r| bucket(r.peer_id) & msg.covered != 0);
        } else {
            msg.covered = u64::MAX;
        }
        (msg, rows)
    }
}

#[derive(Default, Debug)]
pub(super) struct Health {
    pub repairs: AtomicU64,
    pub resets: AtomicU64,
    pub retries: AtomicU64,
    pub tx_bytes: AtomicU64,
    pub builds: AtomicU64,
    pub convergence_us: AtomicU64,
    pub failovers: AtomicU64,
}

impl PeerRouteServiceImpl {
    // Keep every bridge. Only demote a neighbour when another selected
    // neighbour has a reciprocal link to it. Re-evaluate on loss of contact.
    pub(super) fn primaries(&self, peers: &BTreeSet<PeerId>) -> BTreeSet<PeerId> {
        let limit = match peers.len() {
            0..=4 => return peers.clone(),
            5..=15 => 4,
            16..=50 => 5,
            _ => 7,
        };
        let metrics = crate::peers::link_policy::direct_conn_metrics(self.my_peer_id);
        let mut order: Vec<_> = peers.iter().copied().collect();
        order.sort_by_cached_key(|id| {
            let (us, loss) = metrics.get(id).copied().unwrap_or((1_000_000, 0));
            let (bad, prior) = self.get_session(*id).map_or((false, false), |s| {
                (
                    s.exchange.lock().failures > 0
                        || s.last_contact_instant.load().elapsed() > Duration::from_secs(10),
                    s.primary.load(Ordering::Relaxed),
                )
            });
            (
                bad,
                (us.max(1) as u64 + loss as u64 * 2000) * if prior { 9 } else { 10 },
                *id,
            )
        });
        let snapshot = self.cached_interface_peer_snapshot.lock().unwrap().clone();
        let conn = self.synced_route_info.conn_map.read();
        let mut picked = BTreeSet::new();
        let mut covered = BTreeSet::new();
        for id in order {
            if picked.len() >= limit && covered.contains(&id) {
                continue;
            }
            picked.insert(id);
            if matches!(
                snapshot.identity_types.get(&id),
                Some(Some(PeerIdentityType::Credential))
            ) {
                continue;
            }
            if let Some(row) = conn.get(&id) {
                for n in &row.connected_peers {
                    if peers.contains(n)
                        && conn.get(n).is_some_and(|r| r.connected_peers.contains(&id))
                    {
                        covered.insert(*n);
                    }
                }
            }
        }
        picked
    }

    // An ACK may outlive the row it acknowledged. Do not wait for another
    // adjacency change to solicit an equal-version copy from a live neighbour.
    pub(super) fn request_expired_rows(&self, expired: &[WithdrawnPeerInfo]) {
        let mut wanted: BTreeSet<_> = expired.iter().map(|r| r.peer_id).collect();
        let mut ids = BTreeSet::new();
        for (id, row) in self.synced_route_info.conn_map.read().iter() {
            if *id == self.my_peer_id || self.route_table.topology_peer_reachable(*id) {
                for other in &row.connected_peers {
                    if wanted.remove(other) {
                        ids.insert(*other);
                    }
                }
            }
            if wanted.is_empty() {
                break;
            }
        }
        self.request_rows(&ids, true);
    }

    // Direct origins can always answer for themselves. Limit third-party
    // supplements to four admin neighbours even on high-degree hubs.
    pub(super) fn request_rows(&self, ids: &BTreeSet<PeerId>, missing: bool) {
        if ids.is_empty() {
            return;
        }
        let snapshot = self.cached_interface_peer_snapshot.lock().unwrap().clone();
        let mut count = 0;
        for id in self.list_session_peers() {
            let Some(session) = self.get_session(id) else {
                continue;
            };
            let can_relay = !matches!(
                snapshot.identity_types.get(&id),
                Some(Some(PeerIdentityType::Credential))
            ) && !self.synced_route_info.is_credential_peer(id);
            let group = can_relay && count < 4 && session.primary.load(Ordering::Relaxed);
            if !group && !ids.contains(&id) {
                continue;
            }
            let _lock = session.lock.lock();
            let mut state = session.exchange.lock();
            let requested = if group {
                count += 1;
                ids
            } else {
                &BTreeSet::from([id])
            };
            if missing {
                session.missing_peer_ids.lock().extend(requested);
            }
            if state.negotiated {
                state.repair.extend(requested);
            } else {
                session.force_full_sync_now();
            }
        }
    }

    pub(super) fn repair_sessions(&self, peers: &BTreeSet<PeerId>) -> Vec<PeerId> {
        let mut resets = vec![];
        let mut ask = BTreeSet::new();
        for &id in peers {
            let Some(session) = self.get_session(id) else {
                continue;
            };
            let _lock = session.lock.lock();
            let (missing_info, missing_conn) =
                self.collect_missing_peer_ids(&session, None, false, &[]);
            let mut state = session.exchange.lock();
            if missing_info.is_empty() && missing_conn.is_empty() {
                state.repair_stage = 0;
                state.last_supplement = None;
                if state.missing_since.take().is_some() {
                    self.health.repairs.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                let age = state
                    .missing_since
                    .get_or_insert_with(Instant::now)
                    .elapsed();
                // A repair request can be ACKed while its reverse transfer
                // is lost. Keep retrying while absent, even after escalation.
                let interval = if age < Duration::from_secs(8) { 2 } else { 15 };
                if age >= Duration::from_secs(1)
                    && state
                        .last_supplement
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(interval))
                {
                    state.last_supplement = Some(Instant::now());
                    ask.extend(missing_info);
                    ask.extend(missing_conn);
                }
                if age >= Duration::from_secs(4) && state.repair_stage < 1 {
                    state.repair_stage = 1;
                    session.force_full_sync_now();
                    state.reset_ack();
                }
                // Never tear down a healthy adjacency just because a third
                // party stopped advertising. Reconcile only its sync cursor.
                if age >= Duration::from_secs(8) && state.repair_stage < 2 {
                    state.repair_stage = 2;
                    session.dst_saved_peer_info_versions.clear();
                    session.dst_saved_conn_info_version.clear();
                    session.last_sync_succ_timestamp.store(None);
                    session.force_full_sync_now();
                }
            }
            if state.failures >= 5
                && session.last_contact_instant.load().elapsed() >= Duration::from_secs(8)
            {
                resets.push(id);
            }
        }
        // Queue the complete set. exchange_request limits each RPC to 128
        // IDs and removes only acknowledged IDs, so later IDs cannot starve.
        self.request_rows(&ask, true);
        resets
    }
}

impl PeerRoute {
    pub fn sync_health(&self) -> serde_json::Value {
        let service = &self.service_impl;
        let h = &service.health;
        let mut missing = HashSet::new();
        let mut active = 0;
        let mut primary = 0;
        let mut degraded = 0;
        for id in service.list_session_peers() {
            let Some(s) = service.get_session(id) else {
                continue;
            };
            active += 1;
            primary += usize::from(s.primary.load(Ordering::Relaxed));
            if s.exchange.lock().failures > 0
                || s.last_contact_instant.load().elapsed() > Duration::from_secs(10)
            {
                degraded += 1;
            }
            missing.extend(s.missing_peer_ids.lock().iter().copied());
        }
        serde_json::json!({"sessions":active,"primary":primary,"degraded":degraded,"missing":missing.len(),
            "repairs":h.repairs.load(Ordering::Relaxed),"resets":h.resets.load(Ordering::Relaxed),
            "retries":h.retries.load(Ordering::Relaxed),"request_bytes":h.tx_bytes.load(Ordering::Relaxed),
            "builds":h.builds.load(Ordering::Relaxed),"convergence_us":h.convergence_us.load(Ordering::Relaxed),
            "failovers":h.failovers.load(Ordering::Relaxed)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn epoch_is_durable_when_clock_moves_backwards() {
        let dir = std::env::temp_dir().join(format!("dokitier-epoch-{}", uuid::Uuid::new_v4()));
        assert_eq!(persist(&dir, "test", 100).unwrap(), 100);
        assert_eq!(persist(&dir, "test", 80).unwrap(), 101);
        assert_eq!(persist(&dir, "test", 102).unwrap(), 102);
        fs::remove_file(dir.join("test")).unwrap();
        fs::remove_file(dir.join("test.lock")).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
