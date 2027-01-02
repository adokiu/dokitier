//! Hysteresis for preference changes only. A lost path bypasses this code.
use super::*;
use crate::peers::link_policy::forwarded_bytes;

const COOLDOWN: Duration = Duration::from_secs(8);
const QUIET: Duration = Duration::from_secs(5);
const ACTIVE_BYTES: u64 = 32 * 1024;

#[derive(Debug)]
pub(super) struct Proposal {
    hop: PeerId,
    mode: RouteCostMode,
    pub(super) since: Instant,
    initial_bytes: u64,
}

#[derive(Debug)]
pub(super) struct History {
    mode: RouteCostMode,
    switched_at: Instant,
    current: PeerId,
    bytes: u64,
    last_busy: Instant,
    // Cost *while carrying this demand*. An unloaded sample from a path
    // just vacated is a poor estimate of what moving the traffic back costs.
    loaded: HashMap<PeerId, i64>,
}

impl History {
    fn refresh(&mut self, bytes: u64, now: Instant) -> bool {
        if bytes.saturating_sub(self.bytes) >= ACTIVE_BYTES {
            self.last_busy = now;
            self.bytes = bytes;
        }
        if !self.loaded.is_empty() && self.last_busy.elapsed() >= QUIET {
            self.loaded.clear();
            return true;
        }
        false
    }
}

impl OspfRouteTable {
    pub(super) fn preference_due(&self) -> bool {
        let now = Instant::now();
        let mut released = false;
        self.switched.retain(|dst, h| {
            released |= h.refresh(forwarded_bytes(h.current, *dst), now);
            !h.loaded.is_empty() || h.switched_at.elapsed() < COOLDOWN
        });
        released
            || self.pending_latency.iter().any(|p| {
                p.since.elapsed() >= LATENCY_HOLD
                    && self
                        .switched
                        .get(p.key())
                        .is_none_or(|h| h.switched_at.elapsed() >= COOLDOWN)
            })
    }

    pub(super) fn defer_switch(
        &self,
        dst: PeerId,
        current: PeerId,
        cost: i64,
        hop: PeerId,
        proposed: i64,
        mode: RouteCostMode,
    ) -> bool {
        let now = Instant::now();
        let bytes = forwarded_bytes(current, dst);
        let mut estimate = proposed;
        let mut cooling = false;
        if let Some(mut h) = self.switched.get_mut(&dst)
            && h.mode == mode
            && h.current == current
        {
            h.refresh(bytes, now);
            cooling = h.switched_at.elapsed() < COOLDOWN;
            if let Some(&loaded) = h.loaded.get(&hop) {
                estimate = estimate.max(loaded);
            }
        }
        let improvement = cost.saturating_sub(estimate);
        let margin = if mode == RouteCostMode::MinLatency {
            15
        } else {
            20
        };
        if improvement < 100 || improvement.saturating_mul(100) < cost.saturating_mul(margin) {
            self.pending_latency.remove(&dst);
            return true;
        }
        let start = || Proposal {
            hop,
            mode,
            since: now,
            initial_bytes: bytes,
        };
        let mut p = self.pending_latency.entry(dst).or_insert_with(start);
        if p.hop != hop || p.mode != mode {
            *p = start();
        }
        if cooling
            || p.since.elapsed() < LATENCY_HOLD
            || self
                .recovering
                .get(&hop)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
        {
            return true;
        }
        let busy = bytes.saturating_sub(p.initial_bytes) >= ACTIVE_BYTES;
        drop(p);
        self.pending_latency.remove(&dst);
        let mut loaded = self
            .switched
            .remove(&dst)
            .filter(|(_, h)| h.mode == mode && h.current == current)
            .map(|(_, h)| h.loaded)
            .unwrap_or_default();
        loaded.remove(&hop);
        if busy {
            loaded.insert(current, cost);
        }
        self.switched.insert(
            dst,
            History {
                mode,
                switched_at: now,
                current: hop,
                bytes: forwarded_bytes(hop, dst),
                last_busy: now,
                loaded,
            },
        );
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peers::link_policy::add_link_dst_bytes;

    #[test]
    fn idle_former_path_does_not_take_back_a_busy_flow_after_cooldown() {
        for mode in [RouteCostMode::Smart, RouteCostMode::MinLatency] {
            let table = OspfRouteTable::new();
            let (a, b, dst) = (78101, 78102, 78103);
            assert!(table.defer_switch(dst, a, 40_000, b, 8_000, mode));
            table.pending_latency.get_mut(&dst).unwrap().since = Instant::now() - LATENCY_HOLD;
            add_link_dst_bytes(a, dst, 1_000_000);
            assert!(!table.defer_switch(dst, a, 40_000, b, 8_000, mode));
            table.switched.get_mut(&dst).unwrap().switched_at = Instant::now() - COOLDOWN;
            for _ in 0..30 {
                add_link_dst_bytes(b, dst, 1_000_000);
                assert!(table.defer_switch(dst, b, 22_000, a, 500, mode));
                assert!(!table.pending_latency.contains_key(&dst));
            }
            // The active link itself has now degraded past A's loaded cost.
            assert!(table.defer_switch(dst, b, 72_000, a, 500, mode));
            assert!(table.pending_latency.contains_key(&dst));
            assert!(table.defer_switch(dst, b, 22_000, a, 500, mode));
            table.switched.get_mut(&dst).unwrap().last_busy = Instant::now() - QUIET;
            assert!(table.preference_due());
            assert!(table.defer_switch(dst, b, 22_000, a, 500, mode));
            table.pending_latency.get_mut(&dst).unwrap().since = Instant::now() - LATENCY_HOLD;
            assert!(!table.defer_switch(dst, b, 22_000, a, 500, mode));
        }
    }

    #[test]
    fn hold_does_not_keep_a_neighbour_whose_shortest_route_returns_to_us() {
        let t = OspfRouteTable::new();
        let calculate = |via, direct, version| {
            t.additive_paths(
                1,
                &[(1, 2, 100), (2, 1, 100), (2, 3, via), (1, 3, direct)],
                0,
                RouteCostMode::MinLatency,
                version,
            );
            t.get_next_hop(3).unwrap().next_hop_peer_id
        };
        assert_eq!(calculate(100, 900, 1), 2);
        assert_eq!(calculate(950, 300, 2), 3);
        assert!(!t.pending_latency.contains_key(&3));
    }
}
