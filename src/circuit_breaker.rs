// SPDX-License-Identifier: AGPL-3.0-or-later
//! Per-route circuit breaker isolating failing upstream backends without
//! blocking healthy routes or penalizing caller-caused 400/422 rejections.

use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitFailureKind {
    ConnectionOrTransport,
    ServerError,
    Timeout,
    EndpointAuthOrMissing,
    ClientRejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitStateKind {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitBreakerConfig {
    pub failure_threshold: u32,
    pub base_cooldown: Duration,
    pub max_cooldown: Duration,
    pub immediate_open_on_endpoint_auth: bool,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            base_cooldown: Duration::from_secs(15),
            max_cooldown: Duration::from_secs(120),
            immediate_open_on_endpoint_auth: true,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum RouteState {
    Closed(u32),
    Open(Instant, u32),
    HalfOpen(Option<u64>, u32),
}

fn evaluate_slot(state: &RouteState, now: Instant) -> Result<Option<u32>, Duration> {
    match *state {
        RouteState::Closed(_) => Ok(None),
        RouteState::Open(until, _) if now < until => Err(until.saturating_duration_since(now)),
        RouteState::Open(_, trips) | RouteState::HalfOpen(None, trips) => Ok(Some(trips)),
        RouteState::HalfOpen(Some(_), _) => Err(Duration::ZERO),
    }
}

#[derive(Debug)]
struct Inner {
    config: CircuitBreakerConfig,
    routes: RwLock<HashMap<String, RouteState>>,
    next_probe_id: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    inner: Arc<Inner>,
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
pub enum CircuitDecision {
    Allow,
    AllowProbe(ProbeGuard),
    Skip { retry_after: Duration },
}

impl CircuitDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow | Self::AllowProbe(_))
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Skip { retry_after } => Some(*retry_after),
            _ => None,
        }
    }
}

/// RAII lease for a single half-open probe; releases the probe slot on drop
/// if no outcome was recorded so cancelled/panicking probes cannot wedge a route.
#[derive(Debug)]
pub struct ProbeGuard {
    breaker: CircuitBreaker,
    route: String,
    probe_id: u64,
    completed: AtomicBool,
}

impl ProbeGuard {
    pub fn route(&self) -> &str {
        &self.route
    }

    fn claim(&self) -> bool {
        self.completed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub fn record_success(&self) {
        if self.claim() {
            self.breaker.record_success(&self.route);
        }
    }

    pub fn record_failure(&self, kind: CircuitFailureKind) {
        self.record_failure_at(kind, Instant::now());
    }

    pub fn record_failure_at(&self, kind: CircuitFailureKind, now: Instant) {
        if self.claim() {
            self.breaker.record_failure_at(&self.route, kind, now);
        }
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if self.completed.load(Ordering::Acquire) {
            return;
        }
        let mut routes = self.breaker.inner.routes.write();
        if let Some(RouteState::HalfOpen(active, _)) = routes.get_mut(&self.route) {
            if *active == Some(self.probe_id) {
                *active = None;
                debug!(route = %self.route, "ProbeGuard dropped without outcome; released half-open slot");
            }
        }
    }
}

impl CircuitBreaker {
    pub fn new() -> Self {
        Self::with_config(CircuitBreakerConfig::default())
    }

    pub fn with_config(mut config: CircuitBreakerConfig) -> Self {
        config.failure_threshold = config.failure_threshold.max(1);
        Self {
            inner: Arc::new(Inner {
                config,
                routes: RwLock::new(HashMap::new()),
                next_probe_id: AtomicU64::new(1),
            }),
        }
    }

    pub fn config(&self) -> &CircuitBreakerConfig {
        &self.inner.config
    }

    pub fn try_acquire(&self, route: &str) -> CircuitDecision {
        self.try_acquire_at(route, Instant::now())
    }

    pub fn try_acquire_at(&self, route: &str, now: Instant) -> CircuitDecision {
        match self
            .inner
            .routes
            .read()
            .get(route)
            .map(|s| evaluate_slot(s, now))
        {
            None | Some(Ok(None)) => return CircuitDecision::Allow,
            Some(Err(retry_after)) => return CircuitDecision::Skip { retry_after },
            Some(Ok(Some(_))) => {}
        }

        let mut routes = self.inner.routes.write();
        let trip_count = match routes.get_mut(route).map(|s| evaluate_slot(s, now)) {
            None | Some(Ok(None)) => return CircuitDecision::Allow,
            Some(Err(retry_after)) => return CircuitDecision::Skip { retry_after },
            Some(Ok(Some(trips))) => trips,
        };
        let probe_id = self.inner.next_probe_id.fetch_add(1, Ordering::Relaxed);
        routes.insert(
            route.to_string(),
            RouteState::HalfOpen(Some(probe_id), trip_count),
        );
        debug!(route = %route, trip_count, "Circuit breaker entering half-open probe");

        CircuitDecision::AllowProbe(ProbeGuard {
            breaker: self.clone(),
            route: route.to_string(),
            probe_id,
            completed: AtomicBool::new(false),
        })
    }

    pub fn record_success(&self, route: &str) {
        if matches!(
            self.inner.routes.read().get(route),
            None | Some(RouteState::Closed(0))
        ) {
            return;
        }
        let mut guard = self.inner.routes.write();
        if let Some(state) = guard.get_mut(route) {
            if !matches!(state, RouteState::Closed(_)) {
                info!(route = %route, "Circuit breaker closed after successful request");
            }
            *state = RouteState::Closed(0);
        }
    }

    pub fn record_failure(&self, route: &str, kind: CircuitFailureKind) {
        self.record_failure_at(route, kind, Instant::now());
    }

    pub fn record_failure_at(&self, route: &str, kind: CircuitFailureKind, now: Instant) {
        if kind == CircuitFailureKind::ClientRejected {
            return;
        }
        let cfg = &self.inner.config;
        let mut guard = self.inner.routes.write();
        let state = guard
            .entry(route.to_string())
            .or_insert(RouteState::Closed(0));
        match *state {
            RouteState::Closed(prev) => {
                let immediate = kind == CircuitFailureKind::EndpointAuthOrMissing
                    && cfg.immediate_open_on_endpoint_auth;
                let failures = prev.saturating_add(1);
                *state = if immediate || failures >= cfg.failure_threshold {
                    self.open_route(route, 1, now, kind)
                } else {
                    RouteState::Closed(failures)
                };
            }
            RouteState::Open(until, _) if now < until => {}
            RouteState::Open(_, trips) | RouteState::HalfOpen(_, trips) => {
                *state = self.open_route(route, trips.saturating_add(1), now, kind);
            }
        }
    }

    fn open_route(
        &self,
        route: &str,
        trips: u32,
        now: Instant,
        kind: CircuitFailureKind,
    ) -> RouteState {
        let cfg = &self.inner.config;
        let shift = trips.saturating_sub(1).min(30);
        let cooldown = cfg
            .base_cooldown
            .saturating_mul(1u32 << shift)
            .min(cfg.max_cooldown);
        warn!(route = %route, ?kind, cooldown_secs = cooldown.as_secs(), trip_count = trips, "Circuit breaker opened");
        RouteState::Open(now + cooldown, trips)
    }

    /// Shortest remaining cooldown across `routes` when every route is actively `Open`.
    pub fn shortest_remaining_cooldown(&self, routes: &[String]) -> Option<Duration> {
        self.shortest_remaining_cooldown_at(routes, Instant::now())
    }

    pub fn shortest_remaining_cooldown_at(
        &self,
        routes: &[String],
        now: Instant,
    ) -> Option<Duration> {
        if routes.is_empty() {
            return None;
        }
        let guard = self.inner.routes.read();
        let mut shortest: Option<Duration> = None;
        for route in routes {
            let Some(RouteState::Open(until, _)) = guard.get(route.as_str()) else {
                return None;
            };
            let remaining = until.saturating_duration_since(now);
            if remaining.is_zero() {
                return None;
            }
            shortest = Some(shortest.map_or(remaining, |cur| cur.min(remaining)));
        }
        shortest
    }

    pub fn state_snapshot(&self, route: &str) -> CircuitStateKind {
        match self.inner.routes.read().get(route) {
            None | Some(RouteState::Closed(_)) => CircuitStateKind::Closed,
            Some(RouteState::Open(_, _)) => CircuitStateKind::Open,
            Some(RouteState::HalfOpen(_, _)) => CircuitStateKind::HalfOpen,
        }
    }
}

#[cfg(test)]
mod tests {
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
}
