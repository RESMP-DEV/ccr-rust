// SPDX-License-Identifier: AGPL-3.0-or-later
//! Per-route circuit breaker isolating failing upstream backends without
//! blocking healthy routes or penalizing caller-caused 400/422 rejections.

use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Default maximum number of per-route entries retained in memory.
const DEFAULT_MAX_TRACKED_ROUTES: usize = 4_096;

/// Idle duration after which non-cooling, non-probing entries can be evicted.
const ROUTE_IDLE_TTL: Duration = Duration::from_secs(600);

/// Classify an upstream HTTP error status into a circuit-breaker failure kind.
/// `429` is handled by `RateLimitTracker` (`None`); `400`, `403`, `422`, and
/// other caller/policy 4xx statuses map to `ClientRejected` (never trip).
///
/// Note on `403`: `dispatch` treats `401..=404` as deterministic per-request
/// rejections (`TryRequestError::Rejected`) so a single request will not retry
/// the same tier, whereas the circuit breaker keeps `403` non-tripping
/// (`ClientRejected`) because per-request WAF/moderation/safety-filter 403s
/// must not poison a route for unrelated traffic.
pub fn classify_http_status(
    status: reqwest::StatusCode,
    is_context_window_error: bool,
) -> Option<CircuitFailureKind> {
    if is_context_window_error {
        return Some(CircuitFailureKind::ClientRejected);
    }
    match status.as_u16() {
        429 => None,
        408 => Some(CircuitFailureKind::Timeout),
        401 | 402 | 404 => Some(CircuitFailureKind::EndpointAuthOrMissing),
        500..=599 => Some(CircuitFailureKind::ServerError),
        400..=499 => Some(CircuitFailureKind::ClientRejected),
        _ => None,
    }
}

/// Classify a transport/timeout `reqwest::Error` for the circuit breaker.
pub fn classify_reqwest_error(err: &reqwest::Error) -> CircuitFailureKind {
    if err.is_timeout() {
        CircuitFailureKind::Timeout
    } else {
        CircuitFailureKind::ConnectionOrTransport
    }
}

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
enum RouteKind {
    Closed(u32),
    Open(Instant, u32),
    HalfOpen(Option<u64>, u32),
}

#[derive(Debug, Clone, Copy)]
struct RouteEntry {
    kind: RouteKind,
    gen: u64,
    last_updated: Instant,
    /// The failure kind that most recently opened this route's circuit, used
    /// to keep 401/402/404 circuits out of fail-open selection/acquisition.
    open_kind: Option<CircuitFailureKind>,
}

impl RouteEntry {
    fn is_active_probe(&self) -> bool {
        matches!(self.kind, RouteKind::HalfOpen(Some(_), _))
    }

    fn is_cooling(&self, now: Instant) -> bool {
        matches!(self.kind, RouteKind::Open(until, _) if now < until)
    }

    fn is_fail_open_blocked(&self, now: Instant) -> bool {
        self.is_cooling(now) && self.open_kind == Some(CircuitFailureKind::EndpointAuthOrMissing)
    }
}

fn evaluate_slot(kind: &RouteKind, now: Instant) -> Result<Option<u32>, Duration> {
    match *kind {
        RouteKind::Closed(_) => Ok(None),
        RouteKind::Open(until, _) if now < until => Err(until.saturating_duration_since(now)),
        RouteKind::Open(_, trips) | RouteKind::HalfOpen(None, trips) => Ok(Some(trips)),
        RouteKind::HalfOpen(Some(_), _) => Err(Duration::ZERO),
    }
}

fn checked_deadline(now: Instant, mut cooldown: Duration) -> Instant {
    loop {
        if let Some(until) = now.checked_add(cooldown) {
            return until;
        }
        if cooldown.is_zero() {
            return now;
        }
        cooldown /= 2;
    }
}

#[derive(Debug)]
struct Inner {
    config: CircuitBreakerConfig,
    routes: RwLock<HashMap<String, RouteEntry>>,
    next_probe_id: AtomicU64,
    next_generation: AtomicU64,
    max_routes: usize,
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
    gen: u64,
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

    fn release_slot(&self) {
        let mut routes = self.breaker.inner.routes.write();
        if let Some(entry) = routes.get_mut(&self.route) {
            if entry.gen == self.gen {
                if let RouteKind::HalfOpen(active, _) = &mut entry.kind {
                    if *active == Some(self.probe_id) {
                        *active = None;
                        entry.last_updated = Instant::now();
                        debug!(route = %self.route, "Released half-open probe slot without advancing cooldown");
                    }
                }
            }
        }
    }

    pub fn record_success(&self) {
        if self.claim() {
            self.breaker
                .record_probe_success(&self.route, self.probe_id, self.gen);
        }
    }

    pub fn record_failure(&self, kind: CircuitFailureKind) {
        self.record_failure_at(kind, Instant::now());
    }

    pub fn record_failure_at(&self, kind: CircuitFailureKind, now: Instant) {
        if self.claim() {
            if kind == CircuitFailureKind::ClientRejected {
                self.release_slot();
            } else {
                self.breaker.record_probe_failure_at(
                    &self.route,
                    self.probe_id,
                    self.gen,
                    kind,
                    now,
                );
            }
        }
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if self.completed.load(Ordering::Acquire) {
            return;
        }
        self.release_slot();
    }
}

/// Generation-scoped admission handle for a single upstream attempt. Ensures
/// each attempt settles the breaker at most once and stale attempts cannot
/// close or extend a newer circuit state or hijack an active probe.
#[derive(Debug)]
pub struct CircuitAttempt {
    breaker: CircuitBreaker,
    route: String,
    admission_gen: u64,
    probe: Option<ProbeGuard>,
    fail_open: bool,
    settled: AtomicBool,
}

impl CircuitAttempt {
    pub fn is_probe(&self) -> bool {
        self.probe.is_some()
    }

    pub fn is_fail_open(&self) -> bool {
        self.fail_open
    }

    fn claim_settled(&self) -> bool {
        self.settled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub fn record_success(&self) {
        if !self.claim_settled() {
            return;
        }
        if let Some(ref probe) = self.probe {
            probe.record_success();
        } else {
            self.breaker
                .record_attempt_success(&self.route, self.admission_gen, self.fail_open);
        }
    }

    pub fn record_failure(&self, kind: CircuitFailureKind) {
        self.record_failure_at(kind, Instant::now());
    }

    pub fn record_failure_at(&self, kind: CircuitFailureKind, now: Instant) {
        if !self.claim_settled() {
            return;
        }
        if let Some(ref probe) = self.probe {
            probe.record_failure_at(kind, now);
        } else {
            self.breaker
                .record_attempt_failure_at(&self.route, self.admission_gen, kind, now);
        }
    }

    pub fn record_http_status(&self, status: reqwest::StatusCode, is_context_window_error: bool) {
        if let Some(kind) = classify_http_status(status, is_context_window_error) {
            self.record_failure(kind);
        }
    }

    pub fn record_reqwest_error(&self, err: &reqwest::Error) {
        self.record_failure(classify_reqwest_error(err));
    }

    pub fn settle_stream(self, cleanly: bool, timed_out: bool, client_disconnected: bool) {
        if cleanly {
            self.record_success();
        } else if timed_out {
            self.record_failure(CircuitFailureKind::Timeout);
        } else if !client_disconnected {
            self.record_failure(CircuitFailureKind::ConnectionOrTransport);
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
                next_generation: AtomicU64::new(1),
                max_routes: DEFAULT_MAX_TRACKED_ROUTES,
            }),
        }
    }

    #[cfg(test)]
    fn with_max_routes(mut self, max_routes: usize) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.max_routes = max_routes.max(1);
        }
        self
    }

    pub fn config(&self) -> &CircuitBreakerConfig {
        &self.inner.config
    }

    fn next_gen(&self) -> u64 {
        self.inner.next_generation.fetch_add(1, Ordering::Relaxed)
    }

    fn prune_if_needed(&self, routes: &mut HashMap<String, RouteEntry>, route: &str, now: Instant) {
        if routes.contains_key(route) || routes.len() < self.inner.max_routes {
            return;
        }
        routes.retain(|_, entry| {
            entry.is_active_probe()
                || entry.is_cooling(now)
                || now.saturating_duration_since(entry.last_updated) < ROUTE_IDLE_TTL
        });
        while routes.len() >= self.inner.max_routes {
            let victim = routes
                .iter()
                .filter(|(_, entry)| !entry.is_active_probe())
                .min_by_key(|(_, entry)| entry.last_updated)
                .map(|(k, _)| k.clone());
            let Some(key) = victim else {
                break;
            };
            routes.remove(&key);
        }
    }

    pub fn try_acquire(&self, route: &str) -> CircuitDecision {
        self.try_acquire_at(route, Instant::now())
    }

    pub fn try_acquire_at(&self, route: &str, now: Instant) -> CircuitDecision {
        match self.acquire_attempt_at(route, now) {
            Ok(attempt) => match attempt.probe {
                Some(probe) => CircuitDecision::AllowProbe(probe),
                None => CircuitDecision::Allow,
            },
            Err(retry_after) => CircuitDecision::Skip { retry_after },
        }
    }

    pub fn acquire_attempt(&self, route: &str) -> Result<CircuitAttempt, Duration> {
        self.acquire_attempt_at(route, Instant::now())
    }

    pub fn acquire_attempt_at(
        &self,
        route: &str,
        now: Instant,
    ) -> Result<CircuitAttempt, Duration> {
        self.acquire_attempt_inner(route, now, false)
    }

    pub fn acquire_fail_open_attempt(&self, route: &str) -> Result<CircuitAttempt, Duration> {
        self.acquire_fail_open_attempt_at(route, Instant::now())
    }

    pub fn acquire_fail_open_attempt_at(
        &self,
        route: &str,
        now: Instant,
    ) -> Result<CircuitAttempt, Duration> {
        self.acquire_attempt_inner(route, now, true)
    }

    fn acquire_attempt_inner(
        &self,
        route: &str,
        now: Instant,
        allow_cooling_fail_open: bool,
    ) -> Result<CircuitAttempt, Duration> {
        {
            let routes = self.inner.routes.read();
            match routes.get(route) {
                None => {
                    return Ok(CircuitAttempt {
                        breaker: self.clone(),
                        route: route.to_string(),
                        admission_gen: 0,
                        probe: None,
                        fail_open: false,
                        settled: AtomicBool::new(false),
                    });
                }
                Some(entry) => match evaluate_slot(&entry.kind, now) {
                    Ok(None) => {
                        return Ok(CircuitAttempt {
                            breaker: self.clone(),
                            route: route.to_string(),
                            admission_gen: entry.gen,
                            probe: None,
                            fail_open: false,
                            settled: AtomicBool::new(false),
                        });
                    }
                    Err(_)
                        if allow_cooling_fail_open
                            && matches!(entry.kind, RouteKind::Open(_, _))
                            && !entry.is_fail_open_blocked(now) =>
                    {
                        return Ok(CircuitAttempt {
                            breaker: self.clone(),
                            route: route.to_string(),
                            admission_gen: entry.gen,
                            probe: None,
                            fail_open: true,
                            settled: AtomicBool::new(false),
                        });
                    }
                    Err(retry_after) => return Err(retry_after),
                    Ok(Some(_)) => {}
                },
            }
        }

        let mut routes = self.inner.routes.write();
        let trip_count = match routes.get(route) {
            None => {
                return Ok(CircuitAttempt {
                    breaker: self.clone(),
                    route: route.to_string(),
                    admission_gen: 0,
                    probe: None,
                    fail_open: false,
                    settled: AtomicBool::new(false),
                });
            }
            Some(entry) => match evaluate_slot(&entry.kind, now) {
                Ok(None) => {
                    return Ok(CircuitAttempt {
                        breaker: self.clone(),
                        route: route.to_string(),
                        admission_gen: entry.gen,
                        probe: None,
                        fail_open: false,
                        settled: AtomicBool::new(false),
                    });
                }
                Err(_)
                    if allow_cooling_fail_open
                        && matches!(entry.kind, RouteKind::Open(_, _))
                        && !entry.is_fail_open_blocked(now) =>
                {
                    return Ok(CircuitAttempt {
                        breaker: self.clone(),
                        route: route.to_string(),
                        admission_gen: entry.gen,
                        probe: None,
                        fail_open: true,
                        settled: AtomicBool::new(false),
                    });
                }
                Err(retry_after) => return Err(retry_after),
                Ok(Some(trips)) => trips,
            },
        };

        let probe_id = self.inner.next_probe_id.fetch_add(1, Ordering::Relaxed);
        let probe_gen = self.next_gen();
        let prior_open_kind = match routes.get(route) {
            Some(entry) => entry.open_kind,
            None => None,
        };
        routes.insert(
            route.to_string(),
            RouteEntry {
                kind: RouteKind::HalfOpen(Some(probe_id), trip_count),
                gen: probe_gen,
                last_updated: now,
                open_kind: prior_open_kind,
            },
        );
        debug!(route = %route, trip_count, "Circuit breaker entering half-open probe");

        let probe = ProbeGuard {
            breaker: self.clone(),
            route: route.to_string(),
            probe_id,
            gen: probe_gen,
            completed: AtomicBool::new(false),
        };
        Ok(CircuitAttempt {
            breaker: self.clone(),
            route: route.to_string(),
            admission_gen: probe_gen,
            probe: Some(probe),
            fail_open: false,
            settled: AtomicBool::new(false),
        })
    }

    pub fn is_open(&self, route: &str) -> bool {
        self.is_open_at(route, Instant::now())
    }

    pub fn is_open_at(&self, route: &str, now: Instant) -> bool {
        matches!(
            self.inner.routes.read().get(route).map(|e| &e.kind),
            Some(RouteKind::Open(until, _)) if now < *until
        ) || matches!(
            self.inner.routes.read().get(route).map(|e| &e.kind),
            Some(RouteKind::HalfOpen(Some(_), _))
        )
    }

    /// Whether the route is currently cooling open because of a deterministic
    /// 401/402/404 endpoint-auth-or-missing failure. These circuits must not
    /// be treated as transient fail-open fallback candidates.
    pub fn is_endpoint_auth_or_missing_open(&self, route: &str) -> bool {
        self.inner
            .routes
            .read()
            .get(route)
            .is_some_and(|entry| entry.is_fail_open_blocked(Instant::now()))
    }

    pub fn record_success(&self, route: &str) {
        if matches!(
            self.inner.routes.read().get(route).map(|e| &e.kind),
            None | Some(RouteKind::Closed(0))
        ) {
            return;
        }
        let mut guard = self.inner.routes.write();
        if let Some(entry) = guard.get_mut(route) {
            if !matches!(entry.kind, RouteKind::Closed(_)) {
                info!(route = %route, "Circuit breaker closed after successful request");
                entry.gen = self.next_gen();
            }
            entry.kind = RouteKind::Closed(0);
            entry.open_kind = None;
            entry.last_updated = Instant::now();
        }
    }

    fn record_probe_success(&self, route: &str, probe_id: u64, expected_gen: u64) {
        let mut guard = self.inner.routes.write();
        if let Some(entry) = guard.get_mut(route) {
            if entry.gen == expected_gen
                && matches!(entry.kind, RouteKind::HalfOpen(Some(id), _) if id == probe_id)
            {
                info!(route = %route, "Circuit breaker closed after successful request");
                entry.kind = RouteKind::Closed(0);
                entry.open_kind = None;
                entry.gen = self.next_gen();
                entry.last_updated = Instant::now();
            }
        }
    }

    fn record_attempt_success(&self, route: &str, admission_gen: u64, fail_open: bool) {
        let mut guard = self.inner.routes.write();
        if let Some(entry) = guard.get_mut(route) {
            if entry.gen != admission_gen {
                return;
            }
            match entry.kind {
                RouteKind::Closed(n) if n > 0 => {
                    entry.kind = RouteKind::Closed(0);
                    entry.open_kind = None;
                    entry.last_updated = Instant::now();
                }
                RouteKind::Open(_, _) if fail_open => {
                    info!(route = %route, "Circuit breaker closed after successful request");
                    entry.kind = RouteKind::Closed(0);
                    entry.open_kind = None;
                    entry.gen = self.next_gen();
                    entry.last_updated = Instant::now();
                }
                _ => {}
            }
        }
    }

    pub fn record_failure(&self, route: &str, kind: CircuitFailureKind) {
        self.record_failure_at(route, kind, Instant::now());
    }

    pub fn record_failure_at(&self, route: &str, kind: CircuitFailureKind, now: Instant) {
        self.record_failure_inner(route, kind, now, None);
    }

    fn record_attempt_failure_at(
        &self,
        route: &str,
        admission_gen: u64,
        kind: CircuitFailureKind,
        now: Instant,
    ) {
        self.record_failure_inner(route, kind, now, Some((admission_gen, None)));
    }

    fn record_probe_failure_at(
        &self,
        route: &str,
        probe_id: u64,
        expected_gen: u64,
        kind: CircuitFailureKind,
        now: Instant,
    ) {
        self.record_failure_inner(route, kind, now, Some((expected_gen, Some(probe_id))));
    }

    fn record_failure_inner(
        &self,
        route: &str,
        kind: CircuitFailureKind,
        now: Instant,
        ownership: Option<(u64, Option<u64>)>,
    ) {
        if kind == CircuitFailureKind::ClientRejected {
            return;
        }
        let cfg = &self.inner.config;
        let mut guard = self.inner.routes.write();
        if let Some((expected_gen, expected_probe)) = ownership {
            match guard.get(route) {
                None if expected_gen != 0 || expected_probe.is_some() => return,
                Some(entry) if entry.gen != expected_gen => return,
                Some(entry)
                    if expected_probe.is_some_and(
                        |pid| !matches!(entry.kind, RouteKind::HalfOpen(Some(id), _) if id == pid),
                    ) =>
                {
                    return;
                }
                Some(entry)
                    if expected_probe.is_none()
                        && matches!(entry.kind, RouteKind::HalfOpen(_, _)) =>
                {
                    return;
                }
                _ => {}
            }
        }
        self.prune_if_needed(&mut guard, route, now);
        let entry = guard.entry(route.to_string()).or_insert(RouteEntry {
            kind: RouteKind::Closed(0),
            gen: 0,
            last_updated: now,
            open_kind: None,
        });
        entry.last_updated = now;
        match entry.kind {
            RouteKind::Closed(prev) => {
                let immediate = kind == CircuitFailureKind::EndpointAuthOrMissing
                    && cfg.immediate_open_on_endpoint_auth;
                let failures = prev.saturating_add(1);
                if immediate || failures >= cfg.failure_threshold {
                    entry.kind = self.open_route(route, 1, now, kind);
                    entry.open_kind = Some(kind);
                    entry.gen = self.next_gen();
                } else {
                    entry.kind = RouteKind::Closed(failures);
                }
            }
            RouteKind::Open(until, _) if now < until => {}
            RouteKind::Open(_, trips) | RouteKind::HalfOpen(_, trips) => {
                entry.kind = self.open_route(route, trips.saturating_add(1), now, kind);
                entry.open_kind = Some(kind);
                entry.gen = self.next_gen();
            }
        }
    }

    fn open_route(
        &self,
        route: &str,
        trips: u32,
        now: Instant,
        kind: CircuitFailureKind,
    ) -> RouteKind {
        let cfg = &self.inner.config;
        let shift = trips.saturating_sub(1).min(30);
        let cooldown = cfg
            .base_cooldown
            .saturating_mul(1u32 << shift)
            .min(cfg.max_cooldown);
        warn!(route = %route, ?kind, cooldown_secs = cooldown.as_secs(), trip_count = trips, "Circuit breaker opened");
        RouteKind::Open(checked_deadline(now, cooldown), trips)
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
            let Some(RouteEntry {
                kind: RouteKind::Open(until, _),
                ..
            }) = guard.get(route.as_str())
            else {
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
        match self.inner.routes.read().get(route).map(|e| &e.kind) {
            None | Some(RouteKind::Closed(_)) => CircuitStateKind::Closed,
            Some(RouteKind::Open(_, _)) => CircuitStateKind::Open,
            Some(RouteKind::HalfOpen(_, _)) => CircuitStateKind::HalfOpen,
        }
    }

    pub fn record_http_status(
        &self,
        route: &str,
        status: reqwest::StatusCode,
        is_context_window_error: bool,
    ) {
        if let Some(kind) = classify_http_status(status, is_context_window_error) {
            self.record_failure(route, kind);
        }
    }

    pub fn record_reqwest_error(&self, route: &str, err: &reqwest::Error) {
        self.record_failure(route, classify_reqwest_error(err));
    }

    /// If every non-rejected, non-rate-limited, non-probing route in `routes`
    /// is currently `Open` (not `Closed` and not ready to probe), return the
    /// route with the shortest remaining cooldown so the router fails open
    /// instead of skipping every candidate. Occupied `HalfOpen` probes are
    /// skipped so one in-flight probe cannot block fallback to a cooling route.
    pub fn fail_open_candidate<'a>(
        &self,
        routes: &[&'a (String, String)],
        rejected: &HashSet<String>,
        ratelimit: &crate::ratelimit::RateLimitTracker,
        config: &crate::config::Config,
    ) -> Option<&'a str> {
        self.fail_open_candidate_at(
            routes,
            rejected,
            ratelimit,
            |tier| {
                config
                    .resolve_provider(tier)
                    .map(|p| p.honor_ratelimit_headers)
                    .unwrap_or(true)
            },
            Instant::now(),
        )
    }

    pub fn fail_open_candidate_at<'a>(
        &self,
        routes: &[&'a (String, String)],
        rejected: &HashSet<String>,
        ratelimit: &crate::ratelimit::RateLimitTracker,
        honor_remaining_for: impl Fn(&str) -> bool,
        now: Instant,
    ) -> Option<&'a str> {
        let guard = self.inner.routes.read();
        let mut best: Option<(&'a str, Duration)> = None;
        for (tier, _) in routes {
            if rejected.contains(tier.as_str())
                || ratelimit.should_skip_tier(tier.as_str(), honor_remaining_for(tier.as_str()))
            {
                continue;
            }
            match guard.get(tier.as_str()) {
                Some(entry) if matches!(entry.kind, RouteKind::Open(until, _) if now < until) => {
                    if entry.is_fail_open_blocked(now) {
                        continue;
                    }
                    let remaining = match entry.kind {
                        RouteKind::Open(until, _) => until.saturating_duration_since(now),
                        _ => unreachable!("arm guarantees a cooling Open route"),
                    };
                    if best.is_none_or(|(_, cur)| remaining < cur) {
                        best = Some((tier.as_str(), remaining));
                    }
                }
                Some(entry) if matches!(entry.kind, RouteKind::HalfOpen(Some(_), _)) => continue,
                _ => return None,
            }
        }
        best.map(|(route, _)| route)
    }

    /// Select and acquire the next candidate from `skipped` after the primary
    /// cascade finishes without a successful upstream response.
    pub fn acquire_fallback_attempt<'a>(
        &self,
        skipped: &mut Vec<(bool, &'a (String, String))>,
        rejected: &HashSet<String>,
        ratelimit: &crate::ratelimit::RateLimitTracker,
        config: &crate::config::Config,
    ) -> Option<(&'a (String, String), CircuitAttempt)> {
        while !skipped.is_empty() {
            skipped.retain(|(_, (tier, _))| !rejected.contains(tier));
            let honor = |tier: &str| {
                config
                    .resolve_provider(tier)
                    .map(|p| p.honor_ratelimit_headers)
                    .unwrap_or(true)
            };
            if let Some(pos) = skipped.iter().position(|(_, (tier, _))| {
                !ratelimit.should_skip_tier(tier.as_str(), honor(tier.as_str()))
                    && matches!(self.state_snapshot(tier.as_str()), CircuitStateKind::Closed)
            }) {
                let (_, entry) = skipped.remove(pos);
                if let Ok(attempt) = self.acquire_attempt(entry.0.as_str()) {
                    return Some((entry, attempt));
                }
                continue;
            }
            // Try any skipped route whose cooldown expired or whose HalfOpen slot freed up.
            if let Some(pos) = skipped.iter().position(|(_, (tier, _))| {
                !ratelimit.should_skip_tier(tier.as_str(), honor(tier.as_str()))
                    && !self.is_open(tier.as_str())
            }) {
                let (_, entry) = skipped.remove(pos);
                if let Ok(attempt) = self.acquire_attempt(entry.0.as_str()) {
                    return Some((entry, attempt));
                }
                continue;
            }
            let ready: Vec<&(String, String)> = skipped
                .iter()
                .filter(|(is_ready, _)| *is_ready)
                .map(|(_, entry)| *entry)
                .collect();
            let deferred: Vec<&(String, String)> = skipped
                .iter()
                .filter(|(is_ready, _)| !*is_ready)
                .map(|(_, entry)| *entry)
                .collect();
            let chosen = self
                .fail_open_candidate(&ready, rejected, ratelimit, config)
                .or_else(|| self.fail_open_candidate(&deferred, rejected, ratelimit, config))?
                .to_string();
            let pos = skipped.iter().position(|(_, (tier, _))| tier == &chosen)?;
            let (_, entry) = skipped.remove(pos);
            if let Ok(attempt) = self.acquire_fail_open_attempt(entry.0.as_str()) {
                return Some((entry, attempt));
            }
        }
        None
    }
}

#[cfg(test)]
#[path = "circuit_breaker_tests.rs"]
mod tests;
