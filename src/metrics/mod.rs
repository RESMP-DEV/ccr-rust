// SPDX-License-Identifier: AGPL-3.0-or-later
mod handlers;
pub use handlers::*;
mod tool_telemetry;
pub use tool_telemetry::{
    record_anthropic_request_tools, record_anthropic_response_tools,
    record_anthropic_response_tools_from_response, record_streamed_tool_call,
};

mod persistence;
use persistence::*;
pub use persistence::{clear_redis_persistence, init_persistence};

use lazy_static::lazy_static;
use parking_lot::RwLock;
use prometheus::{
    register_counter, register_counter_vec, register_gauge, register_gauge_vec,
    register_histogram_vec, Counter, CounterVec, Gauge, GaugeVec, HistogramVec,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::SystemTime;
use tiktoken_rs::cl100k_base;
use tracing::info;

use crate::frontend::FrontendType;
use crate::routing::EwmaTracker;

lazy_static! {
    static ref REQUESTS_TOTAL: CounterVec = register_counter_vec!(
        "ccr_requests_total",
        "Total number of requests per tier",
        &["tier"]
    )
    .unwrap();

    static ref REQUEST_DURATION: HistogramVec = register_histogram_vec!(
        "ccr_request_duration_seconds",
        "Request duration in seconds per tier",
        &["tier"],
        vec![0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0]
    )
    .unwrap();

    static ref FRONTEND_REQUESTS_TOTAL: CounterVec = register_counter_vec!(
        "ccr_frontend_requests_total",
        "Total number of requests per frontend",
        &["frontend"]
    )
    .unwrap();

    static ref FRONTEND_REQUEST_LATENCY: HistogramVec = register_histogram_vec!(
        "ccr_frontend_request_duration_seconds",
        "Request duration in seconds per frontend",
        &["frontend"],
        vec![0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0]
    )
    .unwrap();

    static ref FAILURES_TOTAL: CounterVec = register_counter_vec!(
        "ccr_failures_total",
        "Total number of failures per tier and reason",
        &["tier", "reason"]
    )
    .unwrap();

    static ref COST_USD_TOTAL: CounterVec = register_counter_vec!(
        "ccr_cost_usd_total",
        "Total estimated USD cost per tier (priced tiers only)",
        &["tier"]
    )
    .unwrap();

    static ref ACTIVE_STREAMS: Gauge = register_gauge!(
        "ccr_active_streams",
        "Current number of active SSE streams"
    )
    .unwrap();

    static ref ACTIVE_REQUESTS: Gauge = register_gauge!(
        "ccr_active_requests",
        "Current number of in-flight requests (streaming or non-streaming)"
    )
    .unwrap();

    // Usage reporting: token counters per tier
    static ref INPUT_TOKENS_TOTAL: CounterVec = register_counter_vec!(
        "ccr_input_tokens_total",
        "Total input tokens consumed per tier",
        &["tier"]
    )
    .unwrap();

    static ref OUTPUT_TOKENS_TOTAL: CounterVec = register_counter_vec!(
        "ccr_output_tokens_total",
        "Total output tokens generated per tier",
        &["tier"]
    )
    .unwrap();

    static ref CACHE_READ_TOKENS_TOTAL: CounterVec = register_counter_vec!(
        "ccr_cache_read_tokens_total",
        "Total cache read tokens per tier",
        &["tier"]
    )
    .unwrap();

    static ref CACHE_CREATION_TOKENS_TOTAL: CounterVec = register_counter_vec!(
        "ccr_cache_creation_tokens_total",
        "Total cache creation tokens per tier",
        &["tier"]
    )
    .unwrap();

    // Reasoning tokens are a labeled subset of the output tokens: providers
    // already count them inside `completion_tokens`/`output_tokens`, so they
    // are recorded on their own counter and never subtracted from output.
    static ref REASONING_TOKENS_TOTAL: CounterVec = register_counter_vec!(
        "ccr_reasoning_tokens_total",
        "Total reasoning tokens per tier (labeled subset of output tokens)",
        &["tier"]
    )
    .unwrap();

    // Dynamic reasoning modulation telemetry. Every label is a closed set
    // except `tier`, which is bounded by the configured tier chain.
    static ref REASONING_POLICY_EVALUATIONS_TOTAL: CounterVec = register_counter_vec!(
        "ccr_reasoning_policy_evaluations_total",
        "Reasoning policy evaluations per tier, outcome, reason, effort, attempt class, and request kind",
        &[
            "tier",
            "protocol",
            "outcome",
            "reason",
            "requested_effort",
            "effective_effort",
            "attempt",
            "request_kind"
        ]
    )
    .unwrap();

    static ref REASONING_POLICY_CHANGES_TOTAL: CounterVec = register_counter_vec!(
        "ccr_reasoning_policy_changes_total",
        "Reasoning policy wire changes per tier, protocol, change type, and request kind",
        &["tier", "protocol", "change", "reason", "request_kind"]
    )
    .unwrap();

    // Cardinality: `served_model` is bounded by the models configured for the
    // router, so this label set stays small.
    static ref SERVED_MODEL_REQUESTS_TOTAL: CounterVec = register_counter_vec!(
        "ccr_served_model_requests_total",
        "Total requests per tier and the model that actually served them",
        &["tier", "served_model"]
    )
    .unwrap();

    static ref TIER_EWMA_LATENCY: GaugeVec = register_gauge_vec!(
        "ccr_tier_ewma_latency_seconds",
        "EWMA latency per tier in seconds (alpha=0.3)",
        &["tier"]
    )
    .unwrap();

    static ref STREAM_BACKPRESSURE: Counter = register_counter!(
        "ccr_stream_backpressure_total",
        "Number of times an SSE stream producer blocked due to full channel buffer"
    )
    .unwrap();

    static ref PEAK_ACTIVE_STREAMS: Gauge = register_gauge!(
        "ccr_peak_active_streams",
        "High-water mark for concurrent SSE streams"
    )
    .unwrap();

    static ref REJECTED_STREAMS: Counter = register_counter!(
        "ccr_rejected_streams_total",
        "Reserved: no concurrent stream cap is enforced; 0 unless restored from a legacy snapshot"
    )
    .unwrap();

    static ref RETRY_SWEEPS_TOTAL: Counter = register_counter!(
        "ccr_retry_sweeps_total",
        "Number of retry sweeps performed while holding exhausted requests open (retrySweeps)"
    )
    .unwrap();

    static ref DETERMINISTIC_REJECTIONS_TOTAL: CounterVec = register_counter_vec!(
        "ccr_deterministic_rejections_total",
        "Total deterministic upstream rejections per tier",
        &["tier"]
    )
    .unwrap();

    static ref TIER_INFLIGHT: GaugeVec = register_gauge_vec!(
        "ccr_tier_inflight",
        "Current in-flight upstream attempts per tier",
        &["tier"]
    )
    .unwrap();

    static ref TIER_LIMIT: GaugeVec = register_gauge_vec!(
        "ccr_tier_limit",
        "Current AIMD admission limit per tier",
        &["tier"]
    )
    .unwrap();

    static ref TIER_INFLIGHT_TOKENS: GaugeVec = register_gauge_vec!(
        "ccr_tier_inflight_tokens",
        "Current in-flight estimated prompt tokens per tier",
        &["tier"]
    )
    .unwrap();

    static ref ADMISSION_DEFERS: CounterVec = register_counter_vec!(
        "ccr_admission_defers_total",
        "Attempts deferred because a tier was at its AIMD admission limit",
        &["tier"]
    )
    .unwrap();

    static ref RETRY_BUDGET_OVERFLOW: Counter = register_counter!(
        "ccr_retry_budget_overflow_total",
        "Retries rejected by the process-wide retry budget"
    )
    .unwrap();

    static ref HEDGES_LAUNCHED: Counter = register_counter!(
        "ccr_hedges_launched_total",
        "Fallback attempts launched because the primary crossed its hedge threshold"
    )
    .unwrap();

    static ref HEDGE_WINS: CounterVec = register_counter_vec!(
        "ccr_hedge_wins_total",
        "Hedged fallback attempts that won the race",
        &["tier"]
    )
    .unwrap();

    static ref PRIMARY_HEDGE_WINS: CounterVec = register_counter_vec!(
        "ccr_primary_hedge_wins_total",
        "Primary attempts that won after a fallback hedge was launched",
        &["tier"]
    )
    .unwrap();

    static ref HOLD_WAIT_SECONDS: HistogramVec = register_histogram_vec!(
        "ccr_hold_wait_seconds",
        "Wall-clock time exhausted requests were held before terminal response",
        &[],
        vec![0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 120.0]
    )
    .unwrap();

    // Pre-request token audit: estimated input tokens before sending to backend
    static ref PRE_REQUEST_TOKENS: CounterVec = register_counter_vec!(
        "ccr_pre_request_tokens_total",
        "Estimated input tokens per tier and component before sending to backend",
        &["tier", "component"]
    )
    .unwrap();

    static ref PRE_REQUEST_TOKENS_HIST: HistogramVec = register_histogram_vec!(
        "ccr_pre_request_tokens",
        "Distribution of estimated pre-request token counts per tier",
        &["tier"],
        vec![100.0, 500.0, 1000.0, 2000.0, 5000.0, 10000.0, 25000.0, 50000.0, 100000.0, 200000.0]
    )
    .unwrap();

    static ref RATE_LIMIT_HITS: CounterVec = register_counter_vec!(
        "ccr_rate_limit_hits_total",
        "Number of 429 responses received per tier",
        &["tier"]
    )
    .unwrap();

    // Token drift verification: absolute difference between local estimate and upstream reported
    static ref TOKEN_DRIFT_ABS: GaugeVec = register_gauge_vec!(
        "ccr_token_drift_absolute",
        "Absolute difference (local_estimate - upstream_reported) of input tokens per tier",
        &["tier"]
    )
    .unwrap();

    static ref TOKEN_DRIFT_PCT: GaugeVec = register_gauge_vec!(
        "ccr_token_drift_pct",
        "Percentage drift ((local - upstream) / upstream * 100) of input tokens per tier",
        &["tier"]
    )
    .unwrap();

    static ref TOKEN_DRIFT_ALERTS: CounterVec = register_counter_vec!(
        "ccr_token_drift_alerts_total",
        "Number of times token drift exceeded the alert threshold per tier",
        &["tier", "severity"]
    )
    .unwrap();

    // TTFT: Time To First Token (from stream start to first content chunk)
    static ref TTFT_SECONDS: HistogramVec = register_histogram_vec!(
        "ccr_ttft_seconds",
        "Time to first token in seconds per tier",
        &["tier"],
        vec![0.1, 0.25, 0.5, 1.0, 2.0, 3.0, 5.0, 10.0, 20.0, 30.0]
    )
    .unwrap();

    // Output throughput: tokens per second
    static ref OUTPUT_TOKENS_PER_SECOND: HistogramVec = register_histogram_vec!(
        "ccr_output_tokens_per_second",
        "Output token throughput (tokens/sec) per tier",
        &["tier"],
        vec![1.0, 5.0, 10.0, 20.0, 40.0, 60.0, 80.0, 100.0, 150.0, 200.0]
    )
    .unwrap();

    static ref BPE: tiktoken_rs::CoreBPE = cl100k_base().expect("failed to load cl100k_base tokenizer");
}

const METRIC_REQUESTS_TOTAL: &str = "ccr_requests_total";
const METRIC_REQUEST_DURATION_SECONDS: &str = "ccr_request_duration_seconds";
const METRIC_FRONTEND_REQUESTS_TOTAL: &str = "ccr_frontend_requests_total";
const METRIC_FRONTEND_REQUEST_DURATION_SECONDS: &str = "ccr_frontend_request_duration_seconds";
const METRIC_FAILURES_TOTAL: &str = "ccr_failures_total";
const METRIC_PEAK_ACTIVE_STREAMS: &str = "ccr_peak_active_streams";
const METRIC_STREAM_BACKPRESSURE_TOTAL: &str = "ccr_stream_backpressure_total";
const METRIC_REJECTED_STREAMS_TOTAL: &str = "ccr_rejected_streams_total";
const METRIC_INPUT_TOKENS_TOTAL: &str = "ccr_input_tokens_total";
const METRIC_OUTPUT_TOKENS_TOTAL: &str = "ccr_output_tokens_total";
const METRIC_CACHE_READ_TOKENS_TOTAL: &str = "ccr_cache_read_tokens_total";
const METRIC_CACHE_CREATION_TOKENS_TOTAL: &str = "ccr_cache_creation_tokens_total";
const METRIC_COST_USD_TOTAL: &str = "ccr_cost_usd_total";
const METRIC_PRE_REQUEST_TOKENS_TOTAL: &str = "ccr_pre_request_tokens_total";
const METRIC_PRE_REQUEST_TOKENS: &str = "ccr_pre_request_tokens";
const METRIC_RATE_LIMIT_HITS_TOTAL: &str = "ccr_rate_limit_hits_total";
const METRIC_RATE_LIMIT_BACKOFFS_TOTAL: &str = "ccr_rate_limit_backoffs_total";
const METRIC_RETRY_SWEEPS_TOTAL: &str = "ccr_retry_sweeps_total";
const METRIC_DETERMINISTIC_REJECTIONS_TOTAL: &str = "ccr_deterministic_rejections_total";
const METRIC_TIER_INFLIGHT: &str = "ccr_tier_inflight";
const METRIC_TIER_LIMIT: &str = "ccr_tier_limit";
const METRIC_TIER_INFLIGHT_TOKENS: &str = "ccr_tier_inflight_tokens";
const METRIC_ADMISSION_DEFERS_TOTAL: &str = "ccr_admission_defers_total";
const METRIC_RETRY_BUDGET_OVERFLOW_TOTAL: &str = "ccr_retry_budget_overflow_total";
const METRIC_HEDGES_LAUNCHED_TOTAL: &str = "ccr_hedges_launched_total";
const METRIC_HEDGE_WINS_TOTAL: &str = "ccr_hedge_wins_total";
const METRIC_PRIMARY_HEDGE_WINS_TOTAL: &str = "ccr_primary_hedge_wins_total";
const METRIC_HOLD_WAIT_SECONDS: &str = "ccr_hold_wait_seconds";
const METRIC_TIER_EWMA_LATENCY_SECONDS: &str = "ccr_tier_ewma_latency_seconds";
const METRIC_TOKEN_DRIFT_ABSOLUTE: &str = "ccr_token_drift_absolute";
const METRIC_TOKEN_DRIFT_PCT: &str = "ccr_token_drift_pct";
const METRIC_TOKEN_DRIFT_ALERTS_TOTAL: &str = "ccr_token_drift_alerts_total";
const METRIC_TTFT_SECONDS: &str = "ccr_ttft_seconds";
const METRIC_OUTPUT_TOKENS_PER_SECOND: &str = "ccr_output_tokens_per_second";

const REQUEST_DURATION_BUCKETS: &[f64] = &[0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0];
const PRE_REQUEST_TOKENS_BUCKETS: &[f64] = &[
    100.0, 500.0, 1000.0, 2000.0, 5000.0, 10000.0, 25000.0, 50000.0, 100000.0, 200000.0,
];

// Per-tier token drift state: tracks running totals for local estimates vs upstream reported.
// Fields: (local_estimate_sum, upstream_reported_sum, sample_count, last_drift_pct)
static TOKEN_DRIFT_STATE: RwLock<Option<HashMap<String, TokenDriftEntry>>> = RwLock::new(None);

/// Maximum number of pre-request audit entries retained in the ring buffer.
const AUDIT_LOG_CAPACITY: usize = 1024;

/// Ring buffer holding the most recent pre-request token audit entries.
static AUDIT_LOG: RwLock<Option<VecDeque<PreRequestAuditEntry>>> = RwLock::new(None);

/// A single pre-request token audit record capturing the estimated token
/// breakdown for a request before it is dispatched to a backend tier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreRequestAuditEntry {
    /// ISO-8601 timestamp of when the audit was recorded.
    pub timestamp: String,
    /// Backend tier the request targets.
    pub tier: String,
    /// Estimated tokens from message content.
    pub message_tokens: u64,
    /// Estimated tokens from the system prompt.
    pub system_tokens: u64,
    /// Estimated tokens from tool definitions.
    pub tool_tokens: u64,
    /// Sum of all component token estimates.
    pub total_tokens: u64,
}

/// Percentage thresholds for drift severity classification.
const DRIFT_WARN_PCT: f64 = 10.0;
const DRIFT_ALERT_PCT: f64 = 25.0;
const TOKEN_DRIFT_SEMANTICS_VERSION: u8 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TokenDriftEntry {
    #[serde(default)]
    semantics_version: u8,
    local_sum: u64,
    upstream_sum: u64,
    samples: u64,
    last_drift_pct: f64,
    last_local: u64,
    last_upstream: u64,
}

// Atomic counters for fast aggregate access without Prometheus iteration
pub static TOTAL_INPUT_TOKENS: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_OUTPUT_TOKENS: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_CACHE_READ_TOKENS: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_CACHE_CREATION_TOKENS: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_REQUESTS: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_FAILURES: AtomicU64 = AtomicU64::new(0);

/// Get the current number of active streams.
pub fn get_active_streams() -> f64 {
    ACTIVE_STREAMS.get()
}

/// Get the current number of active requests (streaming or non-streaming).
pub fn get_active_requests() -> f64 {
    ACTIVE_REQUESTS.get()
}

/// Increment or decrement the active requests counter.
/// Call with +1 when a request starts, -1 when it completes.
pub fn increment_active_requests(delta: i64) {
    if delta > 0 {
        ACTIVE_REQUESTS.add(delta as f64);
    } else {
        ACTIVE_REQUESTS.sub((-delta) as f64);
    }
}

fn frontend_label(frontend: FrontendType) -> &'static str {
    match frontend {
        FrontendType::Codex => "codex",
        FrontendType::ClaudeCode => "claude_code",
    }
}

pub fn record_request_with_frontend(tier: &str, frontend: FrontendType) {
    REQUESTS_TOTAL.with_label_values(&[tier]).inc();
    TOTAL_REQUESTS.fetch_add(1, Ordering::Relaxed);
    persist_counter_inc(METRIC_REQUESTS_TOTAL, &[("tier", tier)], 1.0);
    FRONTEND_REQUESTS_TOTAL
        .with_label_values(&[frontend_label(frontend)])
        .inc();
    persist_counter_inc(
        METRIC_FRONTEND_REQUESTS_TOTAL,
        &[("frontend", frontend_label(frontend))],
        1.0,
    );
}

/// Record request duration with frontend information.
pub fn record_request_duration_with_frontend(tier: &str, duration: f64, frontend: FrontendType) {
    REQUEST_DURATION
        .with_label_values(&[tier])
        .observe(duration);
    persist_histogram_observe(METRIC_REQUEST_DURATION_SECONDS, &[("tier", tier)], duration);
    FRONTEND_REQUEST_LATENCY
        .with_label_values(&[frontend_label(frontend)])
        .observe(duration);
    persist_histogram_observe(
        METRIC_FRONTEND_REQUEST_DURATION_SECONDS,
        &[("frontend", frontend_label(frontend))],
        duration,
    );
}

/// Sync the Prometheus EWMA gauge from the routing tracker. Called after the
/// tracker records a success or failure so the gauge stays in sync for scraping.
pub fn sync_ewma_gauge(tracker: &EwmaTracker) {
    for (tier, ewma, count) in tracker.get_all_latencies() {
        TIER_EWMA_LATENCY.with_label_values(&[&tier]).set(ewma);
        persist_gauge_set(METRIC_TIER_EWMA_LATENCY_SECONDS, &[("tier", &tier)], ewma);
        persist_ewma_state(&tier, ewma, count);
    }
}

pub fn record_failure(tier: &str, reason: &str) {
    FAILURES_TOTAL.with_label_values(&[tier, reason]).inc();
    TOTAL_FAILURES.fetch_add(1, Ordering::Relaxed);
    persist_counter_inc(
        METRIC_FAILURES_TOTAL,
        &[("tier", tier), ("reason", reason)],
        1.0,
    );
}

/// Count one retry sweep: a full tier cascade that exhausted while the
/// request was held open under `retrySweeps` and is about to re-run.
pub fn record_retry_sweep() {
    RETRY_SWEEPS_TOTAL.inc();
    persist_counter_inc(METRIC_RETRY_SWEEPS_TOTAL, &[], 1.0);
}

/// Count a deterministic rejection that must not be retried on the same tier.
pub fn record_deterministic_rejection(tier: &str) {
    DETERMINISTIC_REJECTIONS_TOTAL
        .with_label_values(&[tier])
        .inc();
    persist_counter_inc(
        METRIC_DETERMINISTIC_REJECTIONS_TOTAL,
        &[("tier", tier)],
        1.0,
    );
}

pub fn record_tier_inflight(tier: &str, value: u64) {
    TIER_INFLIGHT.with_label_values(&[tier]).set(value as f64);
    persist_gauge_set(METRIC_TIER_INFLIGHT, &[("tier", tier)], value as f64);
}

pub fn record_tier_limit(tier: &str, value: u64) {
    TIER_LIMIT.with_label_values(&[tier]).set(value as f64);
    persist_gauge_set(METRIC_TIER_LIMIT, &[("tier", tier)], value as f64);
}

/// Record the estimated prompt tokens currently in flight for one tier.
///
/// This is the token-budget counterpart of `ccr_tier_inflight`: a provider
/// that 429s on concurrent prefill volume shows a low request count next to
/// a high token total, so the two gauges have to be read together.
pub fn record_tier_inflight_tokens(tier: &str, value: u64) {
    TIER_INFLIGHT_TOKENS
        .with_label_values(&[tier])
        .set(value as f64);
    persist_gauge_set(METRIC_TIER_INFLIGHT_TOKENS, &[("tier", tier)], value as f64);
}

pub fn record_admission_defer(tier: &str) {
    ADMISSION_DEFERS.with_label_values(&[tier]).inc();
    persist_counter_inc(METRIC_ADMISSION_DEFERS_TOTAL, &[("tier", tier)], 1.0);
}

pub fn record_retry_budget_overflow() {
    RETRY_BUDGET_OVERFLOW.inc();
    persist_counter_inc(METRIC_RETRY_BUDGET_OVERFLOW_TOTAL, &[], 1.0);
}

pub fn record_hedge_launched() {
    HEDGES_LAUNCHED.inc();
    persist_counter_inc(METRIC_HEDGES_LAUNCHED_TOTAL, &[], 1.0);
}

pub fn record_hedge_win(tier: &str) {
    HEDGE_WINS.with_label_values(&[tier]).inc();
    persist_counter_inc(METRIC_HEDGE_WINS_TOTAL, &[("tier", tier)], 1.0);
}

pub fn record_primary_hedge_win(tier: &str) {
    PRIMARY_HEDGE_WINS.with_label_values(&[tier]).inc();
    persist_counter_inc(METRIC_PRIMARY_HEDGE_WINS_TOTAL, &[("tier", tier)], 1.0);
}

pub fn record_hold_wait(seconds: f64) {
    HOLD_WAIT_SECONDS
        .with_label_values(&[] as &[&str])
        .observe(seconds);
    persist_histogram_observe(METRIC_HOLD_WAIT_SECONDS, &[], seconds);
}

pub fn increment_active_streams(delta: i64) {
    if delta > 0 {
        ACTIVE_STREAMS.add(delta as f64);
        // Update high-water mark
        let current = ACTIVE_STREAMS.get();
        let peak = PEAK_ACTIVE_STREAMS.get();
        if current > peak {
            PEAK_ACTIVE_STREAMS.set(current);
            persist_gauge_max(METRIC_PEAK_ACTIVE_STREAMS, &[], current);
        }
    } else {
        ACTIVE_STREAMS.sub((-delta) as f64);
    }
}

tokio::task_local! {
    static ACTIVE_STREAM_COUNTER: Arc<AtomicUsize>;
}

/// Run `fut` with `counter` bound as the task-local active-stream counter.
pub async fn scope_active_stream_counter<F, T>(counter: Arc<AtomicUsize>, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    ACTIVE_STREAM_COUNTER.scope(counter, fut).await
}

/// RAII active-stream marker.
///
/// Creating the guard increments `ccr_active_streams` (and the optional
/// `AppState.active_streams` counter) once; dropping it on any early return,
/// timeout, client disconnect, or task completion decrements both exactly once.
/// Streaming tasks must hold it in the spawned producer task so the gauges
/// cover the actual producer lifetime rather than only response construction.
#[derive(Debug)]
pub struct ActiveStreamGuard {
    counter: Option<Arc<AtomicUsize>>,
}

impl ActiveStreamGuard {
    // `Default` must not create an active-stream guard implicitly because
    // construction has an observable metrics side effect.
    #[expect(clippy::new_without_default)]
    pub fn new() -> Self {
        Self::with_optional_counter(None)
    }

    /// Create an active-stream guard that keeps `counter` (`AppState.active_streams`)
    /// in lockstep with `ccr_active_streams`.
    pub fn with_counter(counter: Arc<AtomicUsize>) -> Self {
        Self::with_optional_counter(Some(counter))
    }

    /// Create an active-stream guard with an optional shared stream counter.
    pub fn with_optional_counter(counter: Option<Arc<AtomicUsize>>) -> Self {
        increment_active_streams(1);
        if let Some(ref counter) = counter {
            counter.fetch_add(1, Ordering::Relaxed);
        }
        Self { counter }
    }

    /// Create an active-stream guard bound to the current task-local counter, if any.
    pub fn from_current_scope() -> Self {
        let counter = ACTIVE_STREAM_COUNTER.try_with(Clone::clone).ok();
        Self::with_optional_counter(counter)
    }
}

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        increment_active_streams(-1);
        if let Some(ref counter) = self.counter {
            counter.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Record that an SSE producer hit a full channel buffer (backpressure event).
pub fn record_stream_backpressure() {
    STREAM_BACKPRESSURE.inc();
    persist_counter_inc(METRIC_STREAM_BACKPRESSURE_TOTAL, &[], 1.0);
}

/// Record a 429 rate limit response from a backend tier.
pub fn record_rate_limit_hit(tier: &str) {
    RATE_LIMIT_HITS.with_label_values(&[tier]).inc();
    persist_counter_inc(METRIC_RATE_LIMIT_HITS_TOTAL, &[("tier", tier)], 1.0);
}

/// Persist 429 backoff counter state managed by `ratelimit.rs`.
pub fn record_rate_limit_backoff(tier: &str) {
    persist_counter_inc(METRIC_RATE_LIMIT_BACKOFFS_TOTAL, &[("tier", tier)], 1.0);
}

/// Per-tier throughput sample for the /v1/throughput endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThroughputSample {
    pub ttft_seconds: f64,
    pub tokens_per_second: f64,
    pub output_tokens: u64,
    pub generation_seconds: f64,
    pub timestamp: String,
}

/// Per-tier throughput state: tracks recent samples for the API endpoint.
static THROUGHPUT_STATE: RwLock<Option<HashMap<String, VecDeque<ThroughputSample>>>> =
    RwLock::new(None);

/// Maximum number of throughput samples retained per tier.
const THROUGHPUT_SAMPLES_CAPACITY: usize = 256;

/// Record Time To First Token (TTFT) for a tier.
///
/// `ttft_secs` is the wall-clock duration from when the upstream HTTP response
/// started streaming to when the first content-bearing SSE chunk was received.
pub fn record_ttft(tier: &str, ttft_secs: f64) {
    TTFT_SECONDS.with_label_values(&[tier]).observe(ttft_secs);
    persist_histogram_observe(METRIC_TTFT_SECONDS, &[("tier", tier)], ttft_secs);
}

/// Record output token throughput (tok/s) for a tier.
///
/// `output_tokens` is the number of output tokens generated. `generation_secs`
/// is the wall-clock duration from first token to last token. `ttft_secs` is
/// the TTFT for this request (stored alongside for the /v1/throughput endpoint).
pub fn record_throughput(tier: &str, output_tokens: u64, generation_secs: f64, ttft_secs: f64) {
    if generation_secs <= 0.0 || output_tokens == 0 {
        return;
    }
    let tok_per_sec = output_tokens as f64 / generation_secs;
    OUTPUT_TOKENS_PER_SECOND
        .with_label_values(&[tier])
        .observe(tok_per_sec);
    persist_histogram_observe(
        METRIC_OUTPUT_TOKENS_PER_SECOND,
        &[("tier", tier)],
        tok_per_sec,
    );

    // Store sample for the /v1/throughput API
    let sample = ThroughputSample {
        ttft_seconds: ttft_secs,
        tokens_per_second: (tok_per_sec * 10.0).round() / 10.0,
        output_tokens,
        generation_seconds: (generation_secs * 1000.0).round() / 1000.0,
        timestamp: humantime::format_rfc3339_millis(SystemTime::now()).to_string(),
    };

    {
        let mut guard = THROUGHPUT_STATE.write();
        let state = guard.get_or_insert_with(HashMap::new);
        let samples = state
            .entry(tier.to_string())
            .or_insert_with(|| VecDeque::with_capacity(THROUGHPUT_SAMPLES_CAPACITY));
        if samples.len() >= THROUGHPUT_SAMPLES_CAPACITY {
            samples.pop_front();
        }
        samples.push_back(sample);
    }

    info!(
        tier = tier,
        output_tokens = output_tokens,
        ttft_ms = format!("{:.0}", ttft_secs * 1000.0),
        tok_per_sec = format!("{:.1}", tok_per_sec),
        generation_ms = format!("{:.0}", generation_secs * 1000.0),
        "throughput metrics"
    );
}

/// Read the current per-tier throughput state for the /v1/throughput handler.
pub fn get_throughput_state() -> HashMap<String, VecDeque<ThroughputSample>> {
    let guard = THROUGHPUT_STATE.read();
    guard.as_ref().cloned().unwrap_or_default()
}

/// Estimate token count for a JSON value by serializing it to a string and
/// running through the cl100k_base BPE tokenizer.
fn count_tokens_json(value: &serde_json::Value) -> u64 {
    let text = match value {
        serde_json::Value::String(s) => s.clone(),
        _ => serde_json::to_string(value).unwrap_or_default(),
    };
    BPE.encode_ordinary(&text).len() as u64
}

/// Per-component token counts for one request body.
///
/// The audit records the three components separately, but every caller that
/// needs a total must derive it from these same numbers: the admission
/// token budget and the pre-request audit have to agree on what a request
/// costs, or a budget would be checked against a different estimate than the
/// one the request was admitted on.
fn request_token_components(
    messages: &[serde_json::Value],
    system: Option<&serde_json::Value>,
    tools: Option<&[serde_json::Value]>,
) -> (u64, u64, u64) {
    let msg_tokens: u64 = messages.iter().map(count_tokens_json).sum();
    let sys_tokens = system.map(count_tokens_json).unwrap_or(0);
    let tool_tokens = tools
        .map(|t| t.iter().map(count_tokens_json).sum())
        .unwrap_or(0);
    (msg_tokens, sys_tokens, tool_tokens)
}

/// Estimate a request's input tokens without recording any metric.
///
/// The admission pass needs a request-level estimate before any tier is
/// attempted, while the per-tier audit runs only once a tier is dispatched;
/// both read the same request body, so both use this estimator.
pub fn estimate_request_tokens(
    messages: &[serde_json::Value],
    system: Option<&serde_json::Value>,
    tools: Option<&[serde_json::Value]>,
) -> u64 {
    let (msg_tokens, sys_tokens, tool_tokens) = request_token_components(messages, system, tools);
    msg_tokens + sys_tokens + tool_tokens
}

/// Pre-request token audit: estimate the number of input tokens from the
/// request body before dispatching to the backend. Logs per-component counts
/// and records them to Prometheus for observability.
///
/// Components counted:
/// - `messages`: all message content
/// - `system`: system prompt (if present)
/// - `tools`: tool definitions (if present)
pub fn record_pre_request_tokens(
    tier: &str,
    messages: &[serde_json::Value],
    system: Option<&serde_json::Value>,
    tools: Option<&[serde_json::Value]>,
) -> u64 {
    let mut total: u64 = 0;

    // The same three component counts the pure estimator uses, so the audit
    // total and an admission-time estimate can never disagree.
    let (msg_tokens, sys_tokens, tool_tokens) = request_token_components(messages, system, tools);

    // Messages
    if msg_tokens > 0 {
        PRE_REQUEST_TOKENS
            .with_label_values(&[tier, "messages"])
            .inc_by(msg_tokens as f64);
        persist_counter_inc(
            METRIC_PRE_REQUEST_TOKENS_TOTAL,
            &[("tier", tier), ("component", "messages")],
            msg_tokens as f64,
        );
    }
    total += msg_tokens;

    // System prompt
    if sys_tokens > 0 {
        PRE_REQUEST_TOKENS
            .with_label_values(&[tier, "system"])
            .inc_by(sys_tokens as f64);
        persist_counter_inc(
            METRIC_PRE_REQUEST_TOKENS_TOTAL,
            &[("tier", tier), ("component", "system")],
            sys_tokens as f64,
        );
    }
    total += sys_tokens;

    // Tool definitions
    if tool_tokens > 0 {
        PRE_REQUEST_TOKENS
            .with_label_values(&[tier, "tools"])
            .inc_by(tool_tokens as f64);
        persist_counter_inc(
            METRIC_PRE_REQUEST_TOKENS_TOTAL,
            &[("tier", tier), ("component", "tools")],
            tool_tokens as f64,
        );
    }
    total += tool_tokens;

    PRE_REQUEST_TOKENS_HIST
        .with_label_values(&[tier])
        .observe(total as f64);
    persist_histogram_observe(METRIC_PRE_REQUEST_TOKENS, &[("tier", tier)], total as f64);

    // Persist audit entry to the ring buffer for the /v1/token-audit endpoint.
    let entry = PreRequestAuditEntry {
        timestamp: humantime::format_rfc3339_millis(SystemTime::now()).to_string(),
        tier: tier.to_string(),
        message_tokens: msg_tokens,
        system_tokens: sys_tokens,
        tool_tokens,
        total_tokens: total,
    };

    {
        let mut guard = AUDIT_LOG.write();
        let log = guard.get_or_insert_with(|| VecDeque::with_capacity(AUDIT_LOG_CAPACITY));
        if log.len() >= AUDIT_LOG_CAPACITY {
            log.pop_front();
        }
        log.push_back(entry.clone());
    }

    persist_token_audit(&entry);

    info!(
        tier = tier,
        messages = msg_tokens,
        system = sys_tokens,
        tools = tool_tokens,
        total = total,
        "pre-request token audit"
    );

    total
}

/// Record token usage from a backend response.
///
/// `input_tokens` counts the full prompt-side volume, including any cached
/// share: callers on Anthropic-style protocols (where `input_tokens` excludes
/// cache activity) add `cache_read` and `cache_creation` back in before
/// calling, while OpenAI-style `prompt_tokens` already include cached reads.
/// `cache_read` and `cache_creation` are subsets of `input_tokens`, so cache
/// hit rate is `cache_read / input_tokens`.
///
/// `served_model` is the model that actually answered on the wire. The router
/// may fall back to another tier, so this is not the client-requested model;
/// it is `None` only when the caller has no wire model to report.
///
/// `reasoning_tokens` is the provider-reported reasoning volume. Providers
/// already include reasoning inside the completion/output token count, so it
/// is recorded as a labeled subset and never subtracted from output tokens.
pub fn record_usage(
    tier: &str,
    input_tokens: u64,
    output_tokens: u64,
    cache_read: u64,
    cache_creation: u64,
    served_model: Option<&str>,
    reasoning_tokens: u64,
) {
    if input_tokens > 0 {
        INPUT_TOKENS_TOTAL
            .with_label_values(&[tier])
            .inc_by(input_tokens as f64);
        TOTAL_INPUT_TOKENS.fetch_add(input_tokens, Ordering::Relaxed);
        persist_counter_inc(
            METRIC_INPUT_TOKENS_TOTAL,
            &[("tier", tier)],
            input_tokens as f64,
        );
    }
    if output_tokens > 0 {
        OUTPUT_TOKENS_TOTAL
            .with_label_values(&[tier])
            .inc_by(output_tokens as f64);
        TOTAL_OUTPUT_TOKENS.fetch_add(output_tokens, Ordering::Relaxed);
        persist_counter_inc(
            METRIC_OUTPUT_TOKENS_TOTAL,
            &[("tier", tier)],
            output_tokens as f64,
        );
    }
    if cache_read > 0 {
        CACHE_READ_TOKENS_TOTAL
            .with_label_values(&[tier])
            .inc_by(cache_read as f64);
        TOTAL_CACHE_READ_TOKENS.fetch_add(cache_read, Ordering::Relaxed);
        persist_counter_inc(
            METRIC_CACHE_READ_TOKENS_TOTAL,
            &[("tier", tier)],
            cache_read as f64,
        );
    }
    if cache_creation > 0 {
        CACHE_CREATION_TOKENS_TOTAL
            .with_label_values(&[tier])
            .inc_by(cache_creation as f64);
        TOTAL_CACHE_CREATION_TOKENS.fetch_add(cache_creation, Ordering::Relaxed);
        persist_counter_inc(
            METRIC_CACHE_CREATION_TOKENS_TOTAL,
            &[("tier", tier)],
            cache_creation as f64,
        );
    }
    if reasoning_tokens > 0 {
        REASONING_TOKENS_TOTAL
            .with_label_values(&[tier])
            .inc_by(reasoning_tokens as f64);
    }
    let served_model_label = served_model.unwrap_or("unknown");
    SERVED_MODEL_REQUESTS_TOTAL
        .with_label_values(&[tier, served_model_label])
        .inc();
    info!(
        tier = tier,
        served_model = served_model_label,
        input = input_tokens,
        cached_input = cache_read,
        output = output_tokens,
        reasoning = reasoning_tokens,
        "request token usage"
    );
}

/// Record one dynamic reasoning-policy evaluation, whether it changed the
/// upstream body or not. Labels are closed sets so a request cannot create
/// unbounded Prometheus series.
#[allow(clippy::too_many_arguments)]
pub fn record_reasoning_policy_evaluation(
    tier: &str,
    protocol: &str,
    outcome: &str,
    reason: &str,
    requested_effort: &str,
    effective_effort: &str,
    attempt: &str,
    request_kind: &str,
) {
    REASONING_POLICY_EVALUATIONS_TOTAL
        .with_label_values(&[
            tier,
            protocol,
            outcome,
            reason,
            requested_effort,
            effective_effort,
            attempt,
            request_kind,
        ])
        .inc();
}

/// Record one concrete wire change made by the dynamic reasoning policy.
pub fn record_reasoning_policy_change(
    tier: &str,
    protocol: &str,
    change: &str,
    reason: &str,
    request_kind: &str,
) {
    REASONING_POLICY_CHANGES_TOTAL
        .with_label_values(&[tier, protocol, change, reason, request_kind])
        .inc();
}

/// Record estimated USD cost for one completed request against its tier.
///
/// Callers resolve the model's pricing at request time (where the tier and
/// model are both known) and pass the estimated dollar cost here. Non-finite
/// or non-positive values are ignored so an unpriced tier contributes nothing.
pub fn record_cost(tier: &str, cost_usd: f64) {
    if cost_usd.is_finite() && cost_usd > 0.0 {
        COST_USD_TOTAL.with_label_values(&[tier]).inc_by(cost_usd);
        persist_counter_inc(METRIC_COST_USD_TOTAL, &[("tier", tier)], cost_usd);
    }
}

/// Compare local token estimate against upstream-reported input tokens.
///
/// Computes absolute and percentage drift, updates Prometheus gauges, and fires
/// alert counters when drift exceeds severity thresholds. The local estimate
/// comes from `record_pre_request_tokens` (tiktoken cl100k_base) and the
/// upstream value comes from the response `usage.input_tokens` field.
///
/// Drift = local_estimate - upstream_reported (positive means we over-estimated).
pub fn verify_token_usage(tier: &str, local_estimate: u64, upstream_input: u64) {
    if upstream_input == 0 {
        return;
    }

    let drift_abs = local_estimate as i64 - upstream_input as i64;
    let drift_pct = (drift_abs as f64 / upstream_input as f64) * 100.0;

    TOKEN_DRIFT_ABS
        .with_label_values(&[tier])
        .set(drift_abs as f64);
    TOKEN_DRIFT_PCT.with_label_values(&[tier]).set(drift_pct);
    persist_gauge_set(
        METRIC_TOKEN_DRIFT_ABSOLUTE,
        &[("tier", tier)],
        drift_abs as f64,
    );
    persist_gauge_set(METRIC_TOKEN_DRIFT_PCT, &[("tier", tier)], drift_pct);

    // Classify severity and fire alert counters
    let abs_pct = drift_pct.abs();
    if abs_pct >= DRIFT_ALERT_PCT {
        TOKEN_DRIFT_ALERTS
            .with_label_values(&[tier, "critical"])
            .inc();
        persist_counter_inc(
            METRIC_TOKEN_DRIFT_ALERTS_TOTAL,
            &[("tier", tier), ("severity", "critical")],
            1.0,
        );
        tracing::warn!(
            tier = tier,
            local = local_estimate,
            upstream = upstream_input,
            drift_pct = format!("{:.1}", drift_pct),
            "CRITICAL token drift: local estimate diverges >{}% from upstream",
            DRIFT_ALERT_PCT,
        );
    } else if abs_pct >= DRIFT_WARN_PCT {
        TOKEN_DRIFT_ALERTS
            .with_label_values(&[tier, "warning"])
            .inc();
        persist_counter_inc(
            METRIC_TOKEN_DRIFT_ALERTS_TOTAL,
            &[("tier", tier), ("severity", "warning")],
            1.0,
        );
        tracing::info!(
            tier = tier,
            local = local_estimate,
            upstream = upstream_input,
            drift_pct = format!("{:.1}", drift_pct),
            "token drift warning: local estimate diverges >{}% from upstream",
            DRIFT_WARN_PCT,
        );
    }

    // Update running state
    let mut guard = TOKEN_DRIFT_STATE.write();
    let state = guard.get_or_insert_with(HashMap::new);
    let entry = state.entry(tier.to_string()).or_insert(TokenDriftEntry {
        semantics_version: TOKEN_DRIFT_SEMANTICS_VERSION,
        local_sum: 0,
        upstream_sum: 0,
        samples: 0,
        last_drift_pct: 0.0,
        last_local: 0,
        last_upstream: 0,
    });
    entry.local_sum += local_estimate;
    entry.upstream_sum += upstream_input;
    entry.samples += 1;
    entry.last_drift_pct = drift_pct;
    entry.last_local = local_estimate;
    entry.last_upstream = upstream_input;
    persist_token_drift_state(tier, entry);
}

#[cfg(test)]
mod tests {
    use super::{
        estimate_request_tokens, key_matches_persistence_prefix, record_pre_request_tokens,
        record_reasoning_policy_change, record_reasoning_policy_evaluation, record_usage,
        ActiveStreamGuard, Arc, AtomicUsize, Ordering, AUDIT_LOG, REASONING_POLICY_CHANGES_TOTAL,
        REASONING_POLICY_EVALUATIONS_TOTAL, REASONING_TOKENS_TOTAL, REJECTED_STREAMS,
        SERVED_MODEL_REQUESTS_TOTAL,
    };

    /// The router can fall back to another tier, so the served model is
    /// recorded separately from the tier label, and the reasoning volume is
    /// recorded as its own counter.
    #[test]
    fn record_usage_tracks_served_model_and_reasoning_tokens() {
        let tier = "served-model-metrics-tier";
        let reasoning_before = REASONING_TOKENS_TOTAL.with_label_values(&[tier]).get();
        let served_before = SERVED_MODEL_REQUESTS_TOTAL
            .with_label_values(&[tier, "served-model-a"])
            .get();

        record_usage(tier, 10, 20, 5, 0, Some("served-model-a"), 7);

        assert_eq!(
            REASONING_TOKENS_TOTAL.with_label_values(&[tier]).get() - reasoning_before,
            7.0
        );
        assert_eq!(
            SERVED_MODEL_REQUESTS_TOTAL
                .with_label_values(&[tier, "served-model-a"])
                .get()
                - served_before,
            1.0
        );
    }

    /// `ccr_rejected_streams_total` stays exported as reserved (no cap enforced);
    /// it only becomes non-zero if a legacy snapshot restores it.
    #[test]
    fn rejected_streams_metric_is_reserved_and_zero() {
        let _registered = REJECTED_STREAMS.get();
        let families = prometheus::gather();
        let family = families
            .iter()
            .find(|f| f.name() == "ccr_rejected_streams_total")
            .expect("ccr_rejected_streams_total must stay exported");
        assert!(family.help().contains("no concurrent stream cap"));
        let all_zero = family
            .get_metric()
            .iter()
            .all(|m| m.get_counter().as_ref().map(|c| c.value()) == Some(0.0));
        assert!(
            all_zero,
            "reserved metric must stay at 0 until restored from a snapshot"
        );
    }

    /// Reasoning tokens are a labeled subset of the output tokens, so a
    /// request that reports none must not move the reasoning counter.
    #[test]
    fn record_usage_leaves_reasoning_counter_alone_without_reasoning() {
        let tier = "no-reasoning-metrics-tier";
        let before = REASONING_TOKENS_TOTAL.with_label_values(&[tier]).get();

        record_usage(tier, 10, 20, 0, 0, None, 0);

        assert_eq!(
            REASONING_TOKENS_TOTAL.with_label_values(&[tier]).get(),
            before
        );
    }

    #[test]
    fn reasoning_policy_metrics_record_evaluation_and_change() {
        let tier = "reasoning-policy-metrics-tier";
        let evaluation = REASONING_POLICY_EVALUATIONS_TOTAL.with_label_values(&[
            tier,
            "openai",
            "applied",
            "compaction",
            "high",
            "low",
            "initial",
            "codex_compaction",
        ]);
        let change = REASONING_POLICY_CHANGES_TOTAL.with_label_values(&[
            tier,
            "openai",
            "effort",
            "compaction",
            "codex_compaction",
        ]);
        let evaluation_before = evaluation.get();
        let change_before = change.get();

        record_reasoning_policy_evaluation(
            tier,
            "openai",
            "applied",
            "compaction",
            "high",
            "low",
            "initial",
            "codex_compaction",
        );
        record_reasoning_policy_change(tier, "openai", "effort", "compaction", "codex_compaction");

        assert_eq!(evaluation.get() - evaluation_before, 1.0);
        assert_eq!(change.get() - change_before, 1.0);
    }

    #[test]
    fn key_prefix_match_accepts_prefix_root_and_namespace() {
        assert!(key_matches_persistence_prefix(
            "ccr-rust:persistence:v1",
            "ccr-rust:persistence:v1"
        ));
        assert!(key_matches_persistence_prefix(
            "ccr-rust:persistence:v1:counter:ccr_requests_total",
            "ccr-rust:persistence:v1"
        ));
    }

    #[test]
    fn key_prefix_match_rejects_partial_or_unrelated_prefixes() {
        assert!(!key_matches_persistence_prefix(
            "ccr-rust:persistence:v10:counter:ccr_requests_total",
            "ccr-rust:persistence:v1"
        ));
        assert!(!key_matches_persistence_prefix(
            "another-prefix:counter:ccr_requests_total",
            "ccr-rust:persistence:v1"
        ));
    }

    #[test]
    fn token_audit_records_tool_tokens() {
        use serde_json::json;

        let body_str = serde_json::to_string(&json!({
            "model": "test-model",
            "messages": [
                {"role": "user", "content": "Hello"}
            ],
            "system": "You are a helpful assistant with calculator and search tools.",
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "calculator",
                        "description": "Perform arithmetic",
                        "parameters": {"type": "object", "properties": {}}
                    }
                },
                {
                    "type": "function",
                    "function": {
                        "name": "search",
                        "description": "Search the web",
                        "parameters": {"type": "object", "properties": {}}
                    }
                }
            ]
        }))
        .unwrap();
        let body: serde_json::Value = serde_json::from_str(&body_str).unwrap();

        let messages = body["messages"].as_array().unwrap().clone();
        let system = Some(&body["system"]);
        let tools = Some(body["tools"].as_array().unwrap().as_slice());

        let total = record_pre_request_tokens("test_tier", &messages, system, tools);

        // Read the most recent audit entry from the ring buffer.
        let guard = AUDIT_LOG.read();
        let log = guard.as_ref().expect("audit log should exist");
        let entry = log
            .back()
            .expect("audit log should have at least one entry");

        assert_eq!(entry.tier, "test_tier");
        assert!(entry.message_tokens > 0, "message_tokens should be > 0");
        assert!(entry.system_tokens > 0, "system_tokens should be > 0");
        assert!(entry.tool_tokens > 0, "tool_tokens should be > 0");
        assert_eq!(
            entry.total_tokens,
            entry.message_tokens + entry.system_tokens + entry.tool_tokens,
            "total should equal sum of components"
        );
        assert_eq!(
            entry.total_tokens, total,
            "returned total should match audit entry total"
        );
    }

    /// The admission token budget is checked against the pure estimator,
    /// while the admitted attempt is measured by the audit. Both must read
    /// the same request body, so the two totals have to be identical.
    #[test]
    fn estimate_request_tokens_matches_the_audit_total() {
        use serde_json::json;

        let body: serde_json::Value = serde_json::from_value(json!({
            "messages": [{"role": "user", "content": "Hello there"}],
            "system": "You are a helpful assistant.",
            "tools": [{"type": "function", "function": {"name": "calculator"}}]
        }))
        .unwrap();

        let messages = body["messages"].as_array().unwrap().clone();
        let system = Some(&body["system"]);
        let tools = Some(body["tools"].as_array().unwrap().as_slice());

        let audited = record_pre_request_tokens("estimate_tier", &messages, system, tools);
        let estimated = estimate_request_tokens(&messages, system, tools);

        assert_eq!(estimated, audited);
    }

    #[test]
    fn token_audit_includes_tool_tokens() {
        // Focused coverage: verify PreRequestAuditEntry serializes with tool_tokens field.
        use super::PreRequestAuditEntry;

        let entry = PreRequestAuditEntry {
            timestamp: "2024-01-01T00:00:00.000Z".to_string(),
            tier: "test_tier".to_string(),
            message_tokens: 10,
            system_tokens: 20,
            tool_tokens: 30,
            total_tokens: 60,
        };

        let json = serde_json::to_string(&entry).expect("should serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("should parse");

        // Verify all fields are present including tool_tokens
        assert!(
            parsed.get("timestamp").is_some(),
            "timestamp should be in JSON"
        );
        assert!(parsed.get("tier").is_some(), "tier should be in JSON");
        assert!(
            parsed.get("message_tokens").is_some(),
            "message_tokens should be in JSON"
        );
        assert!(
            parsed.get("system_tokens").is_some(),
            "system_tokens should be in JSON"
        );
        assert!(
            parsed.get("tool_tokens").is_some(),
            "tool_tokens should be in JSON"
        );
        assert!(
            parsed.get("total_tokens").is_some(),
            "total_tokens should be in JSON"
        );

        // Verify the tool_tokens value
        assert_eq!(
            parsed["tool_tokens"].as_u64(),
            Some(30),
            "tool_tokens value should be 30"
        );
        assert_eq!(
            parsed["message_tokens"].as_u64(),
            Some(10),
            "message_tokens should be 10"
        );
        assert_eq!(
            parsed["system_tokens"].as_u64(),
            Some(20),
            "system_tokens should be 20"
        );
        assert_eq!(
            parsed["total_tokens"].as_u64(),
            Some(60),
            "total_tokens should be 60"
        );
    }

    #[test]
    fn active_stream_guard_tracks_atomic_counter() {
        let counter = Arc::new(AtomicUsize::new(0));

        {
            let _guard = ActiveStreamGuard::with_counter(counter.clone());
            assert_eq!(counter.load(Ordering::Relaxed), 1);
        }

        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn active_stream_guard_decrements_counter_on_panic_unwind() {
        let counter = Arc::new(AtomicUsize::new(0));

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ActiveStreamGuard::with_counter(counter.clone());
            assert_eq!(counter.load(Ordering::Relaxed), 1);
            panic!("simulated stream task panic");
        }));

        assert!(result.is_err());
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }
}
