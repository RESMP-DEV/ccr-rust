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
        401 | 402 | 404 | 408 => Some(CircuitFailureKind::EndpointAuthOrMissing),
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
}

impl RouteEntry {
    fn is_active_probe(&self) -> bool {
        matches!(self.kind, RouteKind::HalfOpen(Some(_), _))
    }

    fn is_cooling(&self, now: Instant) -> bool {
        matches!(self.kind, RouteKind::Open(until, _) if now < until)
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
                            && matches!(entry.kind, RouteKind::Open(_, _)) =>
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
                    if allow_cooling_fail_open && matches!(entry.kind, RouteKind::Open(_, _)) =>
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
        routes.insert(
            route.to_string(),
            RouteEntry {
                kind: RouteKind::HalfOpen(Some(probe_id), trip_count),
                gen: probe_gen,
                last_updated: now,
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
                    entry.last_updated = Instant::now();
                }
                RouteKind::Open(_, _) if fail_open => {
                    info!(route = %route, "Circuit breaker closed after successful request");
                    entry.kind = RouteKind::Closed(0);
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
        });
        entry.last_updated = now;
        match entry.kind {
            RouteKind::Closed(prev) => {
                let immediate = kind == CircuitFailureKind::EndpointAuthOrMissing
                    && cfg.immediate_open_on_endpoint_auth;
                let failures = prev.saturating_add(1);
                if immediate || failures >= cfg.failure_threshold {
                    entry.kind = self.open_route(route, 1, now, kind);
                    entry.gen = self.next_gen();
                } else {
                    entry.kind = RouteKind::Closed(failures);
                }
            }
            RouteKind::Open(until, _) if now < until => {}
            RouteKind::Open(_, trips) | RouteKind::HalfOpen(_, trips) => {
                entry.kind = self.open_route(route, trips.saturating_add(1), now, kind);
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
            match guard.get(tier.as_str()).map(|e| &e.kind) {
                Some(RouteKind::Open(until, _)) if now < *until => {
                    let remaining = until.saturating_duration_since(now);
                    if best.is_none_or(|(_, cur)| remaining < cur) {
                        best = Some((tier.as_str(), remaining));
                    }
                }
                Some(RouteKind::HalfOpen(Some(_), _)) => continue,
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
            reqwest::StatusCode::REQUEST_TIMEOUT,
        ] {
            assert_eq!(
                classify_http_status(status, false),
                Some(CircuitFailureKind::EndpointAuthOrMissing)
            );
        }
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
}
