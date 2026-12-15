// SPDX-License-Identifier: AGPL-3.0-or-later
use super::*;
use std::sync::Barrier;

fn sec(s: u64) -> Duration {
    Duration::from_secs(s)
}
fn expect_probe(decision: CircuitDecision) -> ProbeGuard {
    match decision {
        CircuitDecision::AllowProbe(guard) => guard,
        other => panic!("expected AllowProbe, got {:?}", other),
    }
}
fn fast_cb(base_secs: u64) -> CircuitBreaker {
    CircuitBreaker::with_config(CircuitBreakerConfig {
        failure_threshold: 1,
        base_cooldown: sec(base_secs),
        max_cooldown: sec(40),
        immediate_open_on_endpoint_auth: true,
    })
}

#[test]
fn client_rejected_never_trips_or_advances_failures() {
    let (cb, now) = (CircuitBreaker::new(), Instant::now());
    for _ in 0..10 {
        cb.record_failure_at("p,m", CircuitFailureKind::ClientRejected, now);
    }
    assert!(cb.try_acquire_at("p,m", now).is_allowed());
    for kind in [
        CircuitFailureKind::ServerError,
        CircuitFailureKind::Timeout,
        CircuitFailureKind::ClientRejected,
    ] {
        cb.record_failure_at("p,m", kind, now);
    }
    assert_eq!(cb.state_snapshot("p,m"), CircuitStateKind::Closed);
    cb.record_failure_at("p,m", CircuitFailureKind::ConnectionOrTransport, now);
    assert_eq!(cb.state_snapshot("p,m"), CircuitStateKind::Open);
}

#[test]
fn endpoint_auth_opens_immediately_and_backoff_caps_at_max() {
    let (cb, t0) = (CircuitBreaker::new(), Instant::now());
    cb.record_failure_at("p,m", CircuitFailureKind::EndpointAuthOrMissing, t0);
    assert_eq!(cb.state_snapshot("p,m"), CircuitStateKind::Open);
    assert_eq!(cb.try_acquire_at("p,m", t0).retry_after(), Some(sec(15)));
    let mut cursor = t0 + sec(15);
    for expected in [30u64, 60, 120, 120] {
        let guard = expect_probe(cb.try_acquire_at("p,m", cursor));
        assert_eq!(cb.state_snapshot("p,m"), CircuitStateKind::HalfOpen);
        guard.record_failure_at(CircuitFailureKind::ServerError, cursor);
        assert_eq!(
            cb.try_acquire_at("p,m", cursor).retry_after(),
            Some(sec(expected))
        );
        cursor += sec(expected);
    }
    expect_probe(cb.try_acquire_at("p,m", cursor)).record_success();
    assert_eq!(cb.state_snapshot("p,m"), CircuitStateKind::Closed);
    cb.record_failure_at("p,m", CircuitFailureKind::EndpointAuthOrMissing, cursor);
    assert_eq!(
        cb.try_acquire_at("p,m", cursor).retry_after(),
        Some(sec(15))
    );
}

#[test]
fn half_open_allows_single_probe_and_drop_releases_slot() {
    let (cb, t0) = (fast_cb(10), Instant::now());
    cb.record_failure_at("r1", CircuitFailureKind::Timeout, t0);
    let t1 = t0 + sec(10);
    let guard = expect_probe(cb.try_acquire_at("r1", t1));
    assert_eq!(cb.state_snapshot("r1"), CircuitStateKind::HalfOpen);
    assert!(cb.try_acquire_at("r1", t1).retry_after().is_some());
    drop(guard);
    let guard2 = expect_probe(cb.try_acquire_at("r1", t1));
    cb.record_success("r1");
    assert_eq!(cb.state_snapshot("r1"), CircuitStateKind::Closed);
    drop(guard2);
    assert_eq!(cb.state_snapshot("r1"), CircuitStateKind::Closed);
}

#[test]
fn shortest_remaining_cooldown_reports_min_only_when_all_open() {
    let (cb, t0) = (CircuitBreaker::new(), Instant::now());
    let routes = vec!["a,m".to_string(), "b,m".to_string()];
    assert_eq!(cb.shortest_remaining_cooldown_at(&[], t0), None);
    assert_eq!(cb.shortest_remaining_cooldown_at(&routes, t0), None);
    cb.record_failure_at("a,m", CircuitFailureKind::EndpointAuthOrMissing, t0);
    assert_eq!(cb.shortest_remaining_cooldown_at(&routes, t0), None);
    cb.record_failure_at(
        "b,m",
        CircuitFailureKind::EndpointAuthOrMissing,
        t0 + sec(5),
    );
    assert_eq!(
        cb.shortest_remaining_cooldown_at(&routes, t0 + sec(5)),
        Some(sec(10))
    );
    assert_eq!(
        cb.shortest_remaining_cooldown_at(&routes, t0 + sec(15)),
        None
    );
}

#[test]
fn concurrent_try_acquire_admits_exactly_one_half_open_probe() {
    let (cb, t0) = (fast_cb(5), Instant::now());
    cb.record_failure_at("shared,route", CircuitFailureKind::ServerError, t0);
    let (t1, threads) = (t0 + sec(5), 8);
    let (start, done) = (
        Arc::new(Barrier::new(threads)),
        Arc::new(Barrier::new(threads)),
    );
    let probes: usize = std::thread::scope(|s| {
        (0..threads)
            .map(|_| {
                let (cb_ref, sb, db) = (&cb, Arc::clone(&start), Arc::clone(&done));
                s.spawn(move || {
                    sb.wait();
                    let d = cb_ref.try_acquire_at("shared,route", t1);
                    db.wait();
                    usize::from(matches!(d, CircuitDecision::AllowProbe(_)))
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .sum()
    });
    assert_eq!(probes, 1);
}

#[test]
fn http_status_classification_covers_429_4xx_auth_and_5xx() {
    assert_eq!(
        classify_http_status(reqwest::StatusCode::TOO_MANY_REQUESTS, false),
        None
    );
    assert_eq!(
        classify_http_status(reqwest::StatusCode::BAD_REQUEST, false),
        Some(CircuitFailureKind::ClientRejected)
    );
    assert_eq!(
        classify_http_status(reqwest::StatusCode::BAD_REQUEST, true),
        Some(CircuitFailureKind::ClientRejected)
    );
    assert_eq!(
        classify_http_status(reqwest::StatusCode::UNPROCESSABLE_ENTITY, true),
        Some(CircuitFailureKind::ClientRejected)
    );
    assert_eq!(
        classify_http_status(reqwest::StatusCode::FORBIDDEN, false),
        Some(CircuitFailureKind::ClientRejected)
    );
    for status in [
        reqwest::StatusCode::UNAUTHORIZED,
        reqwest::StatusCode::PAYMENT_REQUIRED,
        reqwest::StatusCode::NOT_FOUND,
    ] {
        assert_eq!(
            classify_http_status(status, false),
            Some(CircuitFailureKind::EndpointAuthOrMissing)
        );
    }
    assert_eq!(
        classify_http_status(reqwest::StatusCode::REQUEST_TIMEOUT, false),
        Some(CircuitFailureKind::Timeout)
    );
    assert_eq!(
        classify_http_status(reqwest::StatusCode::INTERNAL_SERVER_ERROR, false),
        Some(CircuitFailureKind::ServerError)
    );
    assert_eq!(
        classify_http_status(reqwest::StatusCode::SERVICE_UNAVAILABLE, false),
        Some(CircuitFailureKind::ServerError)
    );
}

#[test]
fn fail_open_selects_shortest_open_route_only_when_all_eligible_are_open() {
    let (cb, t0) = (CircuitBreaker::new(), Instant::now());
    let rl = crate::ratelimit::RateLimitTracker::new();
    let r0 = ("p0,m".to_string(), "t0".to_string());
    let r1 = ("p1,m".to_string(), "t1".to_string());
    let r2 = ("p2,m".to_string(), "t2".to_string());
    let routes = [&r0, &r1, &r2];
    let mut rejected = HashSet::new();

    cb.record_failure_at("p0,m", CircuitFailureKind::EndpointAuthOrMissing, t0);
    cb.record_failure_at(
        "p1,m",
        CircuitFailureKind::EndpointAuthOrMissing,
        t0 + sec(5),
    );
    // p2,m is still closed -> do not fail open.
    assert_eq!(
        cb.fail_open_candidate_at(&routes, &rejected, &rl, |_| true, t0 + sec(6)),
        None
    );

    // Reject p2,m -> all eligible routes (p0,m and p1,m) are Open; p0,m has 9s vs 14s.
    rejected.insert("p2,m".to_string());
    assert_eq!(
        cb.fail_open_candidate_at(&routes, &rejected, &rl, |_| true, t0 + sec(6)),
        Some("p0,m")
    );

    // Rate-limit p0,m -> only p1,m remains eligible and is Open -> pick p1,m.
    rl.record_429("p0,m", Some(sec(30)));
    assert_eq!(
        cb.fail_open_candidate_at(&routes, &rejected, &rl, |_| true, t0 + sec(6)),
        Some("p1,m")
    );

    // Once p1,m's cooldown expires (t0 + 20s), it is ready to probe -> None.
    assert_eq!(
        cb.fail_open_candidate_at(&routes, &rejected, &rl, |_| true, t0 + sec(20)),
        None
    );
}

#[test]
fn probe_client_rejected_releases_slot_while_503_reopens() {
    let (cb, t0) = (fast_cb(10), Instant::now());
    cb.record_failure_at("r1", CircuitFailureKind::EndpointAuthOrMissing, t0);
    let t1 = t0 + sec(10);

    // ClientRejected releases the probe slot without extending cooldown.
    let guard1 = expect_probe(cb.try_acquire_at("r1", t1));
    guard1.record_failure_at(CircuitFailureKind::ClientRejected, t1);
    drop(guard1);

    let guard2 = expect_probe(cb.try_acquire_at("r1", t1));
    // 503 / ServerError reopens with doubled cooldown (20s).
    guard2.record_failure_at(CircuitFailureKind::ServerError, t1);
    assert_eq!(cb.state_snapshot("r1"), CircuitStateKind::Open);
    assert_eq!(cb.try_acquire_at("r1", t1).retry_after(), Some(sec(20)));
}

#[test]
fn stale_attempt_cannot_close_or_extend_newer_probe() {
    let (cb, t0) = (fast_cb(10), Instant::now());
    let stale_ok = cb.acquire_attempt_at("r1", t0).unwrap();
    let stale_err = cb.acquire_attempt_at("r1", t0).unwrap();

    // Another request opens the circuit, then a third acquires the half-open probe.
    cb.record_failure_at("r1", CircuitFailureKind::EndpointAuthOrMissing, t0);
    let t1 = t0 + sec(10);
    let probe = cb.acquire_attempt_at("r1", t1).unwrap();
    assert!(probe.is_probe());
    assert_eq!(cb.state_snapshot("r1"), CircuitStateKind::HalfOpen);

    // Stale outcomes from before Open must be ignored.
    stale_ok.record_success();
    assert_eq!(cb.state_snapshot("r1"), CircuitStateKind::HalfOpen);
    stale_err.record_failure_at(CircuitFailureKind::ServerError, t1);
    assert_eq!(cb.state_snapshot("r1"), CircuitStateKind::HalfOpen);

    // Probe settles once; a second record_success call after a later reopen is ignored.
    probe.record_success();
    assert_eq!(cb.state_snapshot("r1"), CircuitStateKind::Closed);
    cb.record_failure_at("r1", CircuitFailureKind::EndpointAuthOrMissing, t1);
    assert_eq!(cb.state_snapshot("r1"), CircuitStateKind::Open);
    probe.record_success();
    assert_eq!(cb.state_snapshot("r1"), CircuitStateKind::Open);
}

#[test]
fn route_map_evicts_old_entries_while_preserving_active_probes() {
    let cb = fast_cb(10).with_max_routes(3);
    let t0 = Instant::now();
    cb.record_failure_at("probe,m", CircuitFailureKind::EndpointAuthOrMissing, t0);
    let probe = cb.acquire_attempt_at("probe,m", t0 + sec(10)).unwrap();
    assert!(probe.is_probe());

    for i in 0..10 {
        cb.record_failure_at(
            &format!("dyn,m{i}"),
            CircuitFailureKind::EndpointAuthOrMissing,
            t0 + sec(10 + i as u64),
        );
    }

    assert!(cb.inner.routes.read().len() <= 3);
    assert_eq!(cb.state_snapshot("probe,m"), CircuitStateKind::HalfOpen);
    probe.record_success();
    assert_eq!(cb.state_snapshot("probe,m"), CircuitStateKind::Closed);
}

#[test]
fn extreme_cooldown_duration_max_does_not_panic() {
    let cb = CircuitBreaker::with_config(CircuitBreakerConfig {
        failure_threshold: 1,
        base_cooldown: Duration::MAX,
        max_cooldown: Duration::MAX,
        immediate_open_on_endpoint_auth: true,
    });
    let t0 = Instant::now();
    cb.record_failure_at("p,m", CircuitFailureKind::EndpointAuthOrMissing, t0);
    assert_eq!(cb.state_snapshot("p,m"), CircuitStateKind::Open);
    assert!(cb.try_acquire_at("p,m", t0).retry_after().is_some());
}

#[test]
fn occupied_probe_does_not_block_fail_open_to_cooling_route() {
    let (cb, t0) = (fast_cb(10), Instant::now());
    let rl = crate::ratelimit::RateLimitTracker::new();
    let r0 = ("p0,m".to_string(), "t0".to_string());
    let r1 = ("p1,m".to_string(), "t1".to_string());
    let routes = [&r0, &r1];
    let rejected = HashSet::new();

    cb.record_failure_at("p0,m", CircuitFailureKind::EndpointAuthOrMissing, t0);
    cb.record_failure_at(
        "p1,m",
        CircuitFailureKind::EndpointAuthOrMissing,
        t0 + sec(12),
    );
    let _active_probe = cb.acquire_attempt_at("p0,m", t0 + sec(13)).unwrap();

    // p0,m has an occupied HalfOpen probe; fail-open must skip it and select p1,m.
    assert_eq!(
        cb.fail_open_candidate_at(&routes, &rejected, &rl, |_| true, t0 + sec(13)),
        Some("p1,m")
    );
    // Fail-open admission must still reject p0,m while its probe is occupied, and
    // acquire a real probe lease on p1,m once p1,m's cooldown expires.
    assert!(cb
        .acquire_fail_open_attempt_at("p0,m", t0 + sec(13))
        .is_err());
    let fo_cooling = cb
        .acquire_fail_open_attempt_at("p1,m", t0 + sec(13))
        .unwrap();
    assert!(fo_cooling.is_fail_open());
    let fo_expired = cb
        .acquire_fail_open_attempt_at("p1,m", t0 + sec(25))
        .unwrap();
    assert!(fo_expired.is_probe());
}

#[test]
fn context_window_flag_overrides_server_error_to_client_rejected() {
    assert_eq!(
        classify_http_status(reqwest::StatusCode::INTERNAL_SERVER_ERROR, true),
        Some(CircuitFailureKind::ClientRejected)
    );
}
