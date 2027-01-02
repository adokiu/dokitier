use super::tests::{
    install_conn_row, install_peer_info, test_route_with_admin_peer, test_service_impl,
};
use super::*;
use crate::peers::test_support::NoopPeerContext;

fn graph(size: u32) -> PeerRouteServiceImpl {
    let service = test_service_impl(1);
    for id in 1..=size {
        install_peer_info(&service, id, vec![], false);
        let neighbors = [1, 7, size - 1, size - 7].map(|delta| (id - 1 + delta) % size + 1);
        install_conn_row(&service, id, neighbors);
    }
    service.synced_route_info.version.inc();
    service
}

#[test]
fn negotiated_digest_repairs_only_different_buckets_and_handles_loss() {
    let source = graph(100);
    let target = graph(100);
    let session = source.get_or_create_session(2);
    let mut state = ExchangeState::default();
    let (legacy, all) = source.synced_route_info.exchange_request(&state, false);
    assert_eq!(legacy.covered, u64::MAX);
    assert_eq!(all.len(), 100);
    session.update_dst_saved_peer_info_version(
        &source
            .synced_route_info
            .peer_infos
            .read()
            .values()
            .cloned()
            .collect::<Vec<_>>(),
        2,
    );
    source.update_route_table_and_cached_local_conn_bitmap();
    assert!(source.build_route_info(&session).is_none());
    state.negotiated = true;
    let (digest_msg, empty) = source.synced_route_info.exchange_request(&state, false);
    assert!(empty.is_empty());
    assert_eq!(digest_msg.digest.len(), 64);
    let (equal, rows) = target
        .synced_route_info
        .exchange_response(Some(&digest_msg));
    assert_eq!(equal.request, 0);
    assert!(rows.is_empty());
    target.synced_route_info.remove_peer(55);
    let lost = target
        .synced_route_info
        .exchange_response(Some(&digest_msg));
    let (reply, partial) = target
        .synced_route_info
        .exchange_response(Some(&digest_msg));
    assert_eq!(lost, (reply.clone(), partial.clone()));
    assert_eq!(reply.covered, bucket(55));
    assert!(partial.len() <= 2);
    source.process_peer_route_summary(&session, &partial, reply.covered);
    let data = source.build_route_info(&session).unwrap();
    assert_eq!(data.iter().map(|p| p.peer_id).collect::<Vec<_>>(), vec![55]);
    assert_eq!(source.build_route_info(&session).unwrap(), data);
    session.update_dst_saved_peer_info_version(&data, 2);
    source.process_peer_route_summary(&session, &[], 0);
    assert!(source.build_route_info(&session).is_none());
    state.digest_at = Some(Instant::now() + Duration::from_secs(5));
    let (heartbeat, rows) = source.synced_route_info.exchange_request(&state, false);
    assert!(rows.is_empty() && heartbeat.digest.is_empty() && heartbeat.covered == 0);
    assert!(
        target
            .synced_route_info
            .exchange_response(Some(&heartbeat))
            .1
            .is_empty()
    );
    assert_eq!(target.synced_route_info.exchange_response(None).1.len(), 99);
}

#[test]
fn epoch_beats_sequence_for_restart_with_old_acks_and_withdrawals() {
    let service = test_service_impl(1);
    let db = &service.synced_route_info;
    let session = service.get_or_create_session(2);
    let send = |epoch, version| {
        let info = RoutePeerInfo {
            peer_id: 3,
            peer_route_id: epoch,
            boot_epoch: epoch,
            version,
            ..Default::default()
        };
        db.update_peer_infos(
            1,
            1,
            2,
            std::slice::from_ref(&info),
            &[raw_route_peer_info(&info)],
        )
        .unwrap();
        info
    };
    let old = send(10, 100);
    session.update_dst_saved_peer_info_version(&[old], 2);
    let current = send(11, 1);
    assert!(
        !session
            .dst_saved_peer_info_versions
            .get(&3)
            .unwrap()
            .covers(11, 1)
    );
    session.update_dst_saved_peer_info_version(&[current], 2);
    send(10, 101);
    assert!(!db.update_conn_info_one_peer(
        &PeerIdVersion {
            peer_id: 3,
            version: 500,
            boot_epoch: 10
        },
        BTreeSet::new()
    ));
    assert!(db.update_conn_info_one_peer(
        &PeerIdVersion {
            peer_id: 3,
            version: 1,
            boot_epoch: 11
        },
        BTreeSet::from([2])
    ));
    assert!(!db.withdraw_peer_infos(
        1,
        &[WithdrawnPeerInfo {
            peer_id: 3,
            peer_info_version: 500,
            conn_info_version: 500,
            boot_epoch: 10,
            by_origin: true,
            remaining_secs: 0
        }]
    ));
    assert_eq!(db.peer_infos.read().get(&3).unwrap().boot_epoch, 11);
    assert_eq!(db.get_connected_peers::<Vec<_>>(3), Some(vec![2]));
}

#[test]
fn bridge_is_primary_even_when_other_neighbors_are_faster() {
    let service = test_service_impl(1);
    for id in 2..=11 {
        install_conn_row(&service, id, (1..=11).filter(|p| *p != id));
    }
    install_conn_row(&service, 12, [1, 13]);
    let picked = service.primaries(&(2..=12).collect());
    assert!(picked.contains(&12));
    assert!((4..=5).contains(&picked.len()));
}

#[test]
fn no_loop_on_fast_failover_or_double_failure() {
    let service = test_service_impl(1);
    for (id, adj) in [
        (1, vec![2, 3, 5]),
        (2, vec![1, 4]),
        (3, vec![1, 4]),
        (4, vec![2, 3]),
        (5, vec![1]),
    ] {
        install_peer_info(&service, id, vec![], false);
        install_conn_row(&service, id, adj);
    }
    service.synced_route_info.version.inc();
    service.update_route_table_and_cached_local_conn_bitmap();
    let main = service.forwarding_hop(4, false).unwrap();
    let alternate = if main == 2 { 3 } else { 2 };
    service.handle_peer_context_event(&PeerContextEvent::PeerRemoved(main));
    assert_eq!(service.forwarding_hop(4, false), Some(alternate));
    service.handle_peer_context_event(&PeerContextEvent::PeerRemoved(alternate));
    assert_eq!(service.forwarding_hop(4, false), None);
    service.handle_peer_context_event(&PeerContextEvent::PeerAdded(main));
    assert_eq!(service.forwarding_hop(4, false), Some(main));
}

#[tokio::test]
async fn retry_and_omitted_summary_do_not_trigger_spf() {
    let (route, _rpc) = test_route_with_admin_peer(Arc::new(NoopPeerContext::default())).await;
    let service = &route.service_impl;
    service.update_my_infos().await;
    service.get_or_create_session(2);
    let info = RoutePeerInfo {
        peer_id: 2,
        version: 20,
        peer_route_id: 2,
        ..Default::default()
    };
    let mut builds = None;
    for _ in 0..4 {
        let reply = route
            .session_mgr
            .do_sync_route_info(
                2,
                99,
                true,
                Some(vec![info.clone()]),
                Some(vec![raw_route_peer_info(&info)]),
                None,
                None,
                vec![],
                vec![],
                Some(RouteExchange::default()),
            )
            .await
            .unwrap();
        assert!(reply.route_info_summary.is_empty());
        let n = service.health.builds.load(Ordering::Relaxed);
        assert_eq!(*builds.get_or_insert(n), n);
    }
    route.stop().await;
}

#[test]
fn scale_and_recovery_100_to_1000() {
    for n in [100, 300, 500, 1000] {
        let service = graph(n);
        let db = &service.synced_route_info;
        let mut snapshot = service.local_route_snapshot();
        let table = OspfRouteTable::new();
        let start = Instant::now();
        table.build_from_snapshot(
            1,
            &snapshot,
            Some(RouteCostMode::MinLatency),
            &DefaultRouteCostCalculator,
        );
        let initial = start.elapsed();
        assert_eq!(table.next_hop_map.len(), n as usize);
        let full = db.build_route_info_summary();
        let summary = SyncRouteInfoRequest {
            route_info_summary: full.clone(),
            ..Default::default()
        };
        let delta = SyncRouteInfoRequest {
            exchange: Some(RouteExchange {
                digest: digest(&full),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(delta.encoded_len() < summary.encoded_len());
        let old = table.get_next_hop(n / 2).unwrap().next_hop_peer_id;
        let before = snapshot.clone();
        for row in &mut snapshot.conn_map {
            if row.peer_id == old {
                row.connected_peers.clear();
            } else {
                row.connected_peers.remove(&old);
            }
        }
        snapshot.version += 1;
        let down = Instant::now();
        table.build_from_snapshot(
            1,
            &snapshot,
            Some(RouteCostMode::MinLatency),
            &DefaultRouteCostCalculator,
        );
        let reroute = down.elapsed();
        assert!(table.get_next_hop(old).is_none());
        assert_eq!(table.next_hop_map.len(), n as usize - 1);
        assert_ne!(table.get_next_hop(n / 2).unwrap().next_hop_peer_id, old);
        snapshot = before;
        snapshot.version += 2;
        let restore = Instant::now();
        table.build_from_snapshot(
            1,
            &snapshot,
            Some(RouteCostMode::MinLatency),
            &DefaultRouteCostCalculator,
        );
        assert_eq!(table.next_hop_map.len(), n as usize);
        println!(
            "nodes={n} full={} digest={} initial={initial:?} reroute={reroute:?} restore={:?}",
            summary.encoded_len(),
            delta.encoded_len(),
            restore.elapsed()
        );
    }
}

#[test]
fn new_generation_takes_over_immediately_without_accepting_delayed_sync() {
    let session = SyncRouteSession::new(1, 2);
    let mut packet = RouteExchange {
        sender_epoch: 10,
        session_generation: 1,
        ..Default::default()
    };
    assert!(session.accept_exchange_locked(42, true, Some(&packet)));
    packet.session_generation = 2;
    assert!(session.accept_exchange_locked(50, true, Some(&packet)));
    packet.session_generation = 1;
    assert!(!session.accept_exchange_locked(42, true, Some(&packet)));
    packet.sender_epoch = 11;
    assert!(session.accept_exchange_locked(55, true, Some(&packet)));
    assert_eq!(session.dst_session_id.load(Ordering::Relaxed), 55);
}

#[test]
fn repair_escalates_without_resetting_other_links() {
    let service = graph(20);
    let sick = service.get_or_create_session(2);
    let good = service.get_or_create_session(3);
    good.exchange.lock().negotiated = true;
    service
        .synced_route_info
        .peer_infos
        .write()
        .get_mut(&5)
        .unwrap()
        .version = 0;
    sick.missing_peer_ids.lock().insert(5);
    sick.exchange.lock().missing_since = Some(Instant::now() - Duration::from_secs(2));
    let peers = BTreeSet::from([2, 3]);
    assert!(service.repair_sessions(&peers).is_empty());
    assert!(good.exchange.lock().repair.contains(&5));
    service
        .synced_route_info
        .peer_infos
        .write()
        .get_mut(&5)
        .unwrap()
        .version = 10;
    assert!(service.repair_sessions(&peers).is_empty());
    assert_eq!(service.health.repairs.load(Ordering::Relaxed), 1);
    sick.exchange.lock().failures = 5;
    sick.last_contact_instant
        .store(Instant::now() - Duration::from_secs(9));
    assert_eq!(service.repair_sessions(&peers), vec![2]);
    assert!(service.is_current_session(3, &good));
}

#[test]
fn origin_withdrawal_cannot_be_released_by_repair_or_refresh_its_lifetime() {
    let service = graph(20);
    let db = &service.synced_route_info;
    let item = WithdrawnPeerInfo {
        peer_id: 3,
        boot_epoch: 1,
        peer_info_version: 2,
        conn_info_version: 2,
        by_origin: true,
        remaining_secs: 35,
    };
    assert!(db.withdraw_peer_infos(1, &[item]));
    db.release_withdrawn_floor_for(
        &BTreeSet::from([3]),
        &[RoutePeerInfo {
            peer_id: 3,
            boot_epoch: 1,
            version: 2,
            ..Default::default()
        }],
    );
    let expiry = db.withdrawn_peer_infos.read().get(&3).unwrap().expires_at;
    assert!(!db.withdraw_peer_infos(1, &[item]));
    assert_eq!(
        db.withdrawn_peer_infos.read().get(&3).unwrap().expires_at,
        expiry
    );
    let relayed = db.list_withdrawn_peer_infos();
    assert!(relayed[0].remaining_secs <= 35 && relayed[0].remaining_secs > 0);
}

#[test]
fn one_way_links_cannot_become_backup_routes() {
    let edges = [
        (1, 2, 1),
        (2, 1, 1),
        (1, 3, 1),
        (3, 1, 1),
        (2, 4, 1),
        (4, 2, 1),
    ];
    let primary = HashMap::from([(4, 2)]);
    assert!(!forwarding::alternates(1, &edges, &primary).contains_key(&4));
}

#[test]
fn idle_audit_recovers_a_lost_forwarding_entry_without_a_new_lsa() {
    let service = graph(40);
    service.rebuild_and_cache();
    let version = service.synced_route_info.version.get();
    let before = service.synced_route_info.build_route_info_summary();
    service.audit_forwarding();
    assert_eq!(service.synced_route_info.version.get(), version);
    let broken = service.published.load_full();
    let mut copy = forwarding::Published::default();
    copy.hops.clone_from(&broken.hops);
    copy.cost.clone_from(&broken.cost);
    assert!(copy.cost.remove(&12).is_some());
    service.published.store(Arc::new(copy));
    assert!(service.forwarding_hop(12, true).is_none());
    service.audit_forwarding();
    assert_eq!(
        service.forwarding_hop(12, true),
        broken.cost.get(&12).copied()
    );
    assert_eq!(service.synced_route_info.build_route_info_summary(), before);
}

#[tokio::test]
async fn truncated_bitmap_cannot_replace_a_live_session() {
    let (route, _rpc) = test_route_with_admin_peer(Arc::new(NoopPeerContext::default())).await;
    let session = route.service_impl.get_or_create_session(2);
    let old = session.dst_session_id.load(Ordering::Relaxed);
    let map = RouteConnBitmap {
        peer_ids: vec![PeerIdVersion {
            peer_id: 2,
            version: 1,
            boot_epoch: 1,
        }],
        bitmap: vec![],
    };
    assert!(
        route
            .session_mgr
            .do_sync_route_info(
                2,
                11,
                true,
                None,
                None,
                Some(map.into()),
                None,
                vec![],
                vec![],
                None
            )
            .await
            .is_err()
    );
    assert_eq!(session.dst_session_id.load(Ordering::Relaxed), old);
    assert_eq!(session.rpc_rx_count.load(Ordering::Relaxed), 0);
}

#[test]
fn requested_copy_must_not_clear_a_newer_gc_floor() {
    let service = graph(20);
    let db = &service.synced_route_info;
    let item = WithdrawnPeerInfo {
        peer_id: 3,
        boot_epoch: 11,
        peer_info_version: 100,
        conn_info_version: 10,
        by_origin: false,
        remaining_secs: 30,
    };
    assert!(db.withdraw_peer_infos(1, &[item]));
    for (boot_epoch, version, blocked) in [(10, 200, true), (11, 99, true), (11, 100, false)] {
        db.release_withdrawn_floor_for(
            &BTreeSet::from([3]),
            &[RoutePeerInfo {
                peer_id: 3,
                boot_epoch,
                version,
                ..Default::default()
            }],
        );
        assert_eq!(db.blocked_peer_info_floor(3, 0).is_some(), blocked);
    }
}

#[test]
fn submillisecond_paths_are_compared_before_rounding_and_old_links_still_work() {
    let service = graph(10);
    let mut snapshot = service.local_route_snapshot();
    snapshot.conn_map.retain(|row| row.peer_id <= 3);
    for row in &mut snapshot.conn_map {
        row.connected_peers = (1..=3).filter(|id| *id != row.peer_id).collect();
    }
    for (a, b, us) in [(1, 2, 125), (2, 3, 134), (1, 3, 415)] {
        let owner = snapshot
            .peer_infos
            .iter_mut()
            .find(|row| row.peer_id == a)
            .unwrap();
        owner.info.direct_conn_metrics.insert(
            b,
            DirectConnMetric {
                latency_us: us,
                latency_ms: 1,
                loss_perm: 0,
            },
        );
    }
    let calc = super::super::DefaultRouteCostCalculator;
    let table = OspfRouteTable::new();
    table.build_from_snapshot(1, &snapshot, Some(RouteCostMode::MinLatency), &calc);
    assert_eq!(table.get_next_hop(3).unwrap().next_hop_peer_id, 2);
    let owner = snapshot
        .peer_infos
        .iter_mut()
        .find(|row| row.peer_id == 2)
        .unwrap();
    owner
        .info
        .direct_conn_metrics
        .get_mut(&3)
        .unwrap()
        .latency_us = 0;
    assert_eq!(snapshot.lookup().latency_us(3, 2, &calc), 1000);
    let table = OspfRouteTable::new();
    table.build_from_snapshot(1, &snapshot, Some(RouteCostMode::MinLatency), &calc);
    assert_eq!(table.get_next_hop(3).unwrap().next_hop_peer_id, 3);
}

#[tokio::test]
async fn reachable_old_bridge_is_revalidated_without_evicting_its_subtree() {
    let (route, _rpc) = test_route_with_admin_peer(Arc::new(NoopPeerContext::default())).await;
    let service = &route.service_impl;
    service.update_my_infos().await;
    let session = service.get_or_create_session(2);
    session.exchange.lock().negotiated = true;
    for (id, adjacent) in [(2, vec![1, 3]), (3, vec![2, 4]), (4, vec![3])] {
        install_peer_info(service, id, vec![], false);
        install_conn_row(service, id, adjacent);
    }
    let db = &service.synced_route_info;
    db.version.inc();
    service.rebuild_and_cache();
    let before = db.version.get();
    assert_eq!(service.forwarding_hop(4, false), Some(2));
    db.peer_infos.write().get_mut(&3).unwrap().last_update =
        Some((SystemTime::now() - Duration::from_secs(7200)).into());
    service.clear_expired_peer().await;
    assert_eq!(service.forwarding_hop(4, false), Some(2));
    assert_eq!(db.version.get(), before);
    assert!(db.list_withdrawn_peer_infos().is_empty());
    assert!(session.exchange.lock().repair.remove(&3));
    service.clear_expired_peer().await;
    assert!(session.exchange.lock().repair.is_empty());
    // A real link loss still invalidates the path.
    install_conn_row(service, 2, [1]);
    db.version.inc();
    service.rebuild_and_cache();
    assert_eq!(service.forwarding_hop(4, false), None);
    service.clear_expired_peer().await;
    assert!(db.peer_infos.read().contains_key(&3));
    service.unreachable_since.lock().get_mut(&3).unwrap().1 =
        Instant::now() - REMOVE_UNREACHABLE_PEER_INFO_AFTER;
    service.clear_expired_peer().await;
    assert!(!db.peer_infos.read().contains_key(&3));
}

#[tokio::test]
async fn metadata_alone_requests_the_missing_adjacency_immediately() {
    let (route, _rpc) = test_route_with_admin_peer(Arc::new(NoopPeerContext::default())).await;
    let service = &route.service_impl;
    service.update_my_infos().await;
    service.get_or_create_session(2);
    let info = RoutePeerInfo {
        peer_id: 2,
        boot_epoch: 11,
        version: 3,
        ..Default::default()
    };
    let response = route
        .session_mgr
        .do_sync_route_info(
            2,
            10,
            true,
            Some(vec![info.clone()]),
            Some(vec![raw_route_peer_info(&info)]),
            None,
            None,
            vec![],
            vec![],
            Some(RouteExchange::default()),
        )
        .await
        .unwrap();
    assert_eq!(response.missing_conn_peer_ids, vec![2]);
    assert!(response.missing_peer_ids.is_empty());
}

#[test]
fn idle_audit_detects_missing_ip_and_invalid_first_hop() {
    let service = graph(32);
    let addr = Ipv4Addr::new(10, 23, 0, 11);
    let addr6: Ipv6Addr = "fd00::11".parse().unwrap();
    {
        let mut db = service.synced_route_info.peer_infos.write();
        let p = db.get_mut(&11).unwrap();
        p.ipv4_addr = Some(addr.into());
        p.ipv6_addr = Some(Ipv6Inet::new(addr6, 64).unwrap().into());
    }
    service.rebuild_and_cache();
    let snapshot = service
        .published
        .swap(Arc::new(forwarding::Published::default()));
    let mut broken = Arc::try_unwrap(snapshot).ok().unwrap();
    let hop = broken.hops[&11];
    broken.hops.insert(11, 11);
    service.published.store(Arc::new(broken));
    service.audit_forwarding();
    assert_eq!(service.forwarding_hop(11, false), Some(hop));
    for v6 in [false, true] {
        let old = service
            .published
            .swap(Arc::new(forwarding::Published::default()));
        let mut broken = Arc::try_unwrap(old).ok().unwrap();
        if v6 {
            broken.ipv6.remove(&addr6);
        } else {
            broken.ipv4.remove(&addr);
        }
        service.published.store(Arc::new(broken));
        service.audit_forwarding();
        let view = service.published.load();
        assert_eq!(view.ipv4.get(&addr), Some(&11));
        assert_eq!(view.ipv6.get(&addr6), Some(&11));
    }
}

#[test]
fn long_outage_retries_every_page_after_ack_without_repair() {
    let service = graph(300);
    let session = service.get_or_create_session(2);
    let db = &service.synced_route_info;
    let ids: BTreeSet<_> = (3..=272).collect();
    for id in &ids {
        db.peer_infos.write().get_mut(id).unwrap().version = 0;
    }
    session.missing_peer_ids.lock().extend(&ids);
    {
        let mut state = session.exchange.lock();
        state.negotiated = true;
        state.missing_since = Some(Instant::now() - Duration::from_secs(2970));
        state.repair_stage = 2;
        state.last_supplement = Some(Instant::now() - Duration::from_secs(16));
    }
    let peers = BTreeSet::from([2]);
    for _ in 0..2 {
        assert!(service.repair_sessions(&peers).is_empty());
        let mut seen = BTreeSet::new();
        for count in [128, 128, 14] {
            let mut state = session.exchange.lock();
            let (msg, _) = db.exchange_request(&state, false);
            assert_eq!(msg.repair_ids.len(), count);
            for id in msg.repair_ids {
                assert!(seen.insert(id));
                assert!(state.repair.remove(&id));
            }
        }
        assert_eq!(seen, ids);
        assert!(service.repair_sessions(&peers).is_empty());
        assert!(session.exchange.lock().repair.is_empty());
        session.exchange.lock().last_supplement = Some(Instant::now() - Duration::from_secs(16));
    }
    for id in &ids {
        db.peer_infos.write().get_mut(id).unwrap().version = 2;
    }
    assert!(service.repair_sessions(&peers).is_empty());
    assert!(session.missing_peer_ids.lock().is_empty());
    assert!(session.exchange.lock().missing_since.is_none());
}

#[test]
fn adjacency_before_metadata_never_combines_different_boots() {
    for epoch in [12, 13] {
        let service = test_service_impl(1);
        let db = &service.synced_route_info;
        db.fill_empty_peer_info(&BTreeSet::from([3]));
        let links = |boot_epoch, version| {
            db.update_conn_info_one_peer(
                &PeerIdVersion {
                    peer_id: 3,
                    boot_epoch,
                    version,
                },
                BTreeSet::from([2]),
            )
        };
        assert!(links(12, 77));
        assert!(!links(13, 0));
        let update = |boot_epoch| {
            let info = RoutePeerInfo {
                peer_id: 3,
                peer_route_id: boot_epoch,
                boot_epoch,
                version: 1,
                ..Default::default()
            };
            db.update_peer_infos(
                1,
                1,
                2,
                std::slice::from_ref(&info),
                &[raw_route_peer_info(&info)],
            )
            .unwrap();
        };
        update(11);
        assert_eq!(db.peer_infos.read().get(&3).unwrap().version, 0);
        let summary = db.build_route_info_summary();
        let row = summary.iter().find(|row| row.peer_id == 3).unwrap();
        assert_eq!((row.boot_epoch, row.conn_info_version), (12, 77));
        update(epoch);
        assert_eq!(db.peer_infos.read().get(&3).unwrap().boot_epoch, epoch);
        assert_eq!(db.conn_map.read().contains_key(&3), epoch == 12);
        if epoch == 13 {
            assert!(links(13, 1));
        }
    }
}

#[test]
fn neighbour_gc_cannot_expand_an_origin_withdrawal() {
    let origin = WithdrawnPeerInfo {
        peer_id: 3,
        boot_epoch: 10,
        peer_info_version: 100,
        conn_info_version: 77,
        by_origin: true,
        ..Default::default()
    };
    let local = WithdrawnPeerInfo {
        by_origin: false,
        peer_info_version: 200,
        conn_info_version: 90,
        ..origin
    };
    for withdrawals in [[local, origin], [origin, local]] {
        let service = test_service_impl(1);
        let db = &service.synced_route_info;
        db.withdraw_peer_infos(1, &withdrawals);
        let sent = db.list_withdrawn_peer_infos();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].by_origin);
        assert_eq!(
            (sent[0].peer_info_version, sent[0].conn_info_version),
            (100, 77)
        );
        let info = RoutePeerInfo {
            peer_id: 3,
            peer_route_id: 10,
            boot_epoch: 10,
            version: 200,
            ..Default::default()
        };
        db.update_peer_infos(
            1,
            1,
            2,
            std::slice::from_ref(&info),
            &[raw_route_peer_info(&info)],
        )
        .unwrap();
        assert_eq!(db.peer_infos.read().get(&3).unwrap().version, 200);
        // A late replay guards older copies, but cannot suppress a request for
        // the adjacency of the newer, still-live announcement.
        db.withdraw_peer_infos(1, &[origin]);
        let session = service.get_or_create_session(2);
        session.missing_peer_ids.lock().insert(3);
        assert_eq!(
            service.collect_missing_peer_ids(&session, None, false, &[]),
            (vec![], vec![3])
        );
    }
}
