// SPDX-License-Identifier: AGPL-3.0-or-later
use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Duration;

pub use super::thought_signatures::ThoughtSignatureCache;
use crate::admission::AdmissionTracker;
use crate::circuit_breaker::CircuitBreaker;
use crate::config::policy::BootInfraSummary;
use crate::config::{Config, RuntimePolicy};
use crate::debug_capture::DebugCapture;
use crate::quota::QuotaTracker;
use crate::ratelimit::RateLimitTracker;
use crate::retry_budget::RetryBudget;
use crate::routing::EwmaTracker;
use crate::stickiness::StickySessionTracker;

use super::routing_telemetry::RoutingTelemetry;

// ============================================================================
// Error Types
// ============================================================================

/// Error type for try_request that distinguishes rate limits from other errors.
#[derive(Debug)]
pub enum TryRequestError {
    /// 429 Too Many Requests - includes optional Retry-After header value
    RateLimited(Option<std::time::Duration>),
    /// Deterministic upstream rejection (401/402/403/404). Retrying the same
    /// request cannot succeed, and the retry load can trip rate limits that
    /// providers enforce across every model on the same account.
    Rejected(u16, anyhow::Error),
    /// A `on_error: "fail"` transformer rejected the payload. The request is
    /// rejected as a whole: it must not be retried on the same tier, and it
    /// must not cascade to another tier whose chain may omit the plugin.
    PluginRejected(anyhow::Error),
    /// Other errors
    Other(anyhow::Error),
}

impl std::fmt::Display for TryRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TryRequestError::RateLimited(d) => {
                write!(f, "Rate limited")?;
                if let Some(dur) = d {
                    write!(f, " (retry after {}s)", dur.as_secs())?;
                }
                Ok(())
            }
            TryRequestError::Rejected(code, e) => write!(f, "HTTP {code}: {e}"),
            TryRequestError::PluginRejected(e) => {
                write!(f, "transform rejected the request: {e}")
            }
            TryRequestError::Other(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for TryRequestError {}

impl From<anyhow::Error> for TryRequestError {
    fn from(e: anyhow::Error) -> Self {
        TryRequestError::Other(e)
    }
}

// ============================================================================
// Application State
// ============================================================================

/// Shared application state threaded through Axum handlers.
#[derive(Clone)]
pub struct AppState {
    pub policy: Arc<ArcSwap<RuntimePolicy>>,
    pub boot_infra: Arc<BootInfraSummary>,
    pub max_request_body_bytes: usize,
    pub ewma_tracker: Arc<EwmaTracker>,
    pub active_streams: Arc<AtomicUsize>,
    pub max_streams: usize,
    pub ratelimit_tracker: Arc<RateLimitTracker>,
    pub circuit_breaker: Arc<CircuitBreaker>,
    pub admission_tracker: Arc<AdmissionTracker>,
    pub retry_budget: Arc<RetryBudget>,
    pub sticky_sessions: Arc<StickySessionTracker>,
    pub thought_signatures: Arc<ThoughtSignatureCache>,
    pub quota_tracker: Arc<QuotaTracker>,
    /// Bounded routing-decision ring buffer and cumulative per-tier counters
    /// served by `/v1/routing/state`.
    pub routing_telemetry: Arc<RoutingTelemetry>,
    /// Deprecated compatibility field retained for external consumers; use
    /// the server-level shutdown timeout instead.
    #[deprecated(since = "0.0.0", note = "retained for compatibility; no longer used by the router")]
    #[allow(dead_code)]
    pub shutdown_timeout: u64,
    /// Debug capture manager for recording raw API interactions.
    pub debug_capture: Option<Arc<DebugCapture>>,
}

impl AppState {
    /// Load a strong snapshot of the active [`RuntimePolicy`].
    pub fn policy_snapshot(&self) -> Arc<RuntimePolicy> {
        self.policy.load_full()
    }

    /// Construct [`AppState`] from a validated [`Config`] with standard
    /// tracker defaults.
    pub fn from_config(config: Config) -> anyhow::Result<Self> {
        let boot_infra = Arc::new(BootInfraSummary::from_config(&config));
        let max_request_body_bytes = config.max_request_body_bytes();
        let sticky_ttl = Duration::from_millis(config.router().sticky_sessions.ttl_ms);
        let policy = RuntimePolicy::from_config(config)?;
        Ok(Self {
            policy: Arc::new(ArcSwap::from_pointee(policy)),
            boot_infra,
            max_request_body_bytes,
            ewma_tracker: Arc::new(EwmaTracker::new()),
            active_streams: Arc::new(AtomicUsize::new(0)),
            max_streams: 0,
            ratelimit_tracker: Arc::new(RateLimitTracker::new()),
            circuit_breaker: Arc::new(CircuitBreaker::new()),
            admission_tracker: Arc::new(AdmissionTracker::new()),
            retry_budget: Arc::new(RetryBudget::new()),
            sticky_sessions: Arc::new(StickySessionTracker::new(sticky_ttl)),
            thought_signatures: Arc::new(ThoughtSignatureCache::new()),
            quota_tracker: Arc::new(QuotaTracker::new()),
            routing_telemetry: Arc::new(RoutingTelemetry::new()),
            #[allow(deprecated)]
            shutdown_timeout: 30,
            debug_capture: None,
        })
    }

    pub fn with_ewma_tracker(mut self, ewma_tracker: Arc<EwmaTracker>) -> Self {
        self.ewma_tracker = ewma_tracker;
        self
    }

    #[deprecated(since = "0.0.0", note = "retained for compatibility")]
    pub fn with_active_streams(mut self, active_streams: Arc<AtomicUsize>) -> Self {
        self.active_streams = active_streams;
        self
    }

    pub fn with_max_streams(mut self, max_streams: usize) -> Self {
        self.max_streams = max_streams;
        self
    }

    pub fn with_ratelimit_tracker(mut self, ratelimit_tracker: Arc<RateLimitTracker>) -> Self {
        self.ratelimit_tracker = ratelimit_tracker;
        self
    }

    pub fn with_circuit_breaker(mut self, circuit_breaker: Arc<CircuitBreaker>) -> Self {
        self.circuit_breaker = circuit_breaker;
        self
    }

    pub fn with_retry_budget(mut self, retry_budget: Arc<RetryBudget>) -> Self {
        self.retry_budget = retry_budget;
        self
    }

    #[deprecated(since = "0.0.0", note = "retained for compatibility")]
    pub fn with_admission_tracker(mut self, admission_tracker: Arc<AdmissionTracker>) -> Self {
        self.admission_tracker = admission_tracker;
        self
    }

    #[deprecated(since = "0.0.0", note = "retained for compatibility")]
    pub fn with_sticky_sessions(mut self, sticky_sessions: Arc<StickySessionTracker>) -> Self {
        self.sticky_sessions = sticky_sessions;
        self
    }

    pub fn with_quota_tracker(mut self, quota_tracker: Arc<QuotaTracker>) -> Self {
        self.quota_tracker = quota_tracker;
        self
    }

    #[deprecated(since = "0.0.0", note = "retained for compatibility")]
    pub fn with_routing_telemetry(mut self, routing_telemetry: Arc<RoutingTelemetry>) -> Self {
        self.routing_telemetry = routing_telemetry;
        self
    }

    #[deprecated(since = "0.0.0", note = "retained for compatibility")]
    #[allow(deprecated)]
    pub fn with_shutdown_timeout(mut self, shutdown_timeout: u64) -> Self {
        self.shutdown_timeout = shutdown_timeout;
        self
    }

    pub fn with_debug_capture(mut self, debug_capture: Option<Arc<DebugCapture>>) -> Self {
        self.debug_capture = debug_capture;
        self
    }
}

/// Internal Responses sentinel keys that inbound clients must never spoof.
pub(super) const RESPONSES_REQUEST_PASSTHROUGH_KEY: &str = "__ccr_responses_request";
pub(super) const RESPONSES_RESPONSE_PASSTHROUGH_KEY: &str = "__ccr_responses_response";

/// Trusted native Responses API response attached via response extensions.
#[derive(Clone, Debug)]
pub(super) struct TrustedResponsesResponse(pub(super) serde_json::Value);

/// Typed inbound protocol context carried alongside an `AnthropicRequest` so
/// upstream encoders preserve native OpenAI Chat / Responses payloads without
/// stuffing magic sentinel keys into JSON bodies.
#[derive(Clone, Debug, Default)]
pub(super) struct InboundPassthrough {
    pub(super) openai_chat: Option<serde_json::Value>,
    pub(super) native_responses: Option<serde_json::Value>,
}

// ============================================================================
// Anthropic Format Types (Input)
// ============================================================================

#[derive(Debug, Serialize, Deserialize)]
pub struct AnthropicRequest {
    pub model: String,
    pub messages: Vec<Message>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<serde_json::Value>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<serde_json::Value>>,

    /// Native thinking controls, including provider-supported modes and budgets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<serde_json::Value>,

    /// Native output controls. Preserve members such as effort and format intact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_config: Option<serde_json::Value>,

    /// Additional top-level Anthropic fields (`tool_choice`, `stop_sequences`,
    /// `metadata`, `top_p`, `top_k`, `service_tier`, etc.) preserved losslessly
    /// across tier dispatch.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Message {
    pub role: String,
    pub content: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

// ============================================================================
// OpenAI Format Types
// ============================================================================

/// OpenAI chat completion request format.
#[derive(Debug, Serialize, Deserialize)]
pub struct OpenAIRequest {
    pub model: String,
    pub messages: Vec<OpenAIMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<serde_json::Value>,
}

/// OpenAI message format.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct OpenAIMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// Ordered provider reasoning blocks, including opaque signatures when
    /// the source protocol supplied them. This is an internal compatibility
    /// field; `reasoning_content` remains the flattened Chat-compatible text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_blocks: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Router-internal preservation of Anthropic `tool_result.is_error`
    /// for tool messages; never serialized into the upstream wire body.
    #[serde(skip)]
    pub is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<OpenAIToolCall>>,
}

/// OpenAI non-streaming response.
#[derive(Debug, Deserialize)]
pub struct OpenAIResponse {
    pub id: String,
    #[allow(dead_code)]
    pub object: String,
    #[allow(dead_code)]
    pub created: i64,
    pub model: String,
    pub choices: Vec<OpenAIChoice>,
    pub usage: Option<OpenAIUsage>,
    #[serde(default)]
    pub response_status: Option<String>,
    #[serde(default)]
    pub incomplete_details: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct OpenAIChoice {
    #[allow(dead_code)]
    pub index: u32,
    pub message: OpenAIResponseMessage,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct OpenAIResponseMessage {
    #[allow(dead_code)]
    pub role: String,
    #[serde(default)]
    pub content: Option<serde_json::Value>,
    #[serde(default, rename = "reasoning_content", alias = "reasoning")]
    pub reasoning_content: Option<String>,
    #[serde(default)]
    pub refusal: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<OpenAIToolCall>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct OpenAIToolCall {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default, rename = "type")]
    pub tool_type: Option<String>,
    #[serde(default)]
    pub function: Option<OpenAIToolFunction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct OpenAIToolFunction {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct OpenAIUsage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub prompt_tokens_details: Option<serde_json::Value>,
    #[serde(default)]
    pub completion_tokens_details: Option<serde_json::Value>,
}

/// OpenAI streaming response chunk.
#[derive(Debug, Deserialize)]
pub struct OpenAIStreamChunk {
    pub id: String,
    #[allow(dead_code)]
    pub object: String,
    #[allow(dead_code)]
    pub created: i64,
    pub model: String,
    pub choices: Vec<OpenAIStreamChoice>,
    pub usage: Option<OpenAIUsage>,
}

#[derive(Debug, Deserialize)]
pub struct OpenAIStreamChoice {
    #[allow(dead_code)]
    pub index: u32,
    pub delta: OpenAIDelta,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct OpenAIDelta {
    #[serde(default)]
    #[allow(dead_code)]
    pub role: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default, rename = "reasoning_content", alias = "reasoning")]
    pub reasoning_content: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<OpenAIStreamToolCall>>,
}

#[derive(Debug, Deserialize, Default)]
pub struct OpenAIStreamToolCall {
    #[serde(default)]
    pub index: usize,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub function: Option<OpenAIStreamToolFunction>,
}

#[derive(Debug, Deserialize, Default)]
pub struct OpenAIStreamToolFunction {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Option<String>,
}

/// Resolves OpenAI streaming `delta.tool_calls` entries to unique logical tool
/// slots even when an upstream omits `index` (defaulting to `0`) or reuses the
/// same `index` across distinct `id`s (such as Gemini OpenAI-compat SSE).
#[derive(Debug, Default)]
pub(in crate::router) struct OpenAiToolSlotTracker {
    active_slot_by_raw_index: std::collections::BTreeMap<usize, usize>,
    slot_ids: std::collections::BTreeMap<usize, String>,
    slot_by_id: std::collections::BTreeMap<String, usize>,
    used_slots: std::collections::BTreeSet<usize>,
    next_slot: usize,
}

impl OpenAiToolSlotTracker {
    pub(in crate::router) fn resolve(&mut self, raw_index: usize, id: Option<&str>) -> usize {
        if let Some(new_id) = id.filter(|value| !value.is_empty()) {
            if let Some(&existing_slot) = self.slot_by_id.get(new_id) {
                self.active_slot_by_raw_index
                    .insert(raw_index, existing_slot);
                return existing_slot;
            }
            if let Some(&current_slot) = self.active_slot_by_raw_index.get(&raw_index) {
                if self.slot_ids.contains_key(&current_slot) {
                    let new_slot = self.alloc_slot(None);
                    self.bind_slot(raw_index, new_slot, Some(new_id));
                    return new_slot;
                }
                self.slot_ids.insert(current_slot, new_id.to_string());
                self.slot_by_id.insert(new_id.to_string(), current_slot);
                return current_slot;
            }
            let slot = self.alloc_slot(Some(raw_index));
            self.bind_slot(raw_index, slot, Some(new_id));
            return slot;
        }
        if let Some(&current_slot) = self.active_slot_by_raw_index.get(&raw_index) {
            return current_slot;
        }
        let slot = self.alloc_slot(Some(raw_index));
        self.bind_slot(raw_index, slot, None);
        slot
    }

    fn bind_slot(&mut self, raw_index: usize, slot: usize, id: Option<&str>) {
        self.active_slot_by_raw_index.insert(raw_index, slot);
        if let Some(id) = id {
            self.slot_ids.insert(slot, id.to_string());
            self.slot_by_id.insert(id.to_string(), slot);
        }
    }

    fn alloc_slot(&mut self, preferred: Option<usize>) -> usize {
        if let Some(idx) = preferred.filter(|idx| self.used_slots.insert(*idx)) {
            self.next_slot = self.next_slot.max(idx + 1);
            return idx;
        }
        while !self.used_slots.insert(self.next_slot) {
            self.next_slot += 1;
        }
        let slot = self.next_slot;
        self.next_slot += 1;
        slot
    }
}

// ============================================================================
// Anthropic Response Types (Output)
// ============================================================================

/// Anthropic non-streaming response format.
#[derive(Debug, Serialize, Deserialize)]
pub struct AnthropicResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub response_type: String,
    pub role: String,
    pub model: String,
    pub content: Vec<AnthropicContentBlock>,
    pub usage: AnthropicUsage,
    pub stop_reason: Option<String>,
    /// Optional reasoning_content from non-Anthropic providers (e.g. GLM-5.2, DeepSeek)
    /// Serialized back to OpenAI format instead of thinking blocks
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// OpenAI Responses refusal metadata carried through the internal Anthropic shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    /// Original Responses API terminal status carried through the adapter pipeline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_status: Option<String>,
    /// Original Responses API incomplete metadata carried through the adapter pipeline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete_details: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AnthropicContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "thinking")]
    Thinking { thinking: String, signature: String },
    // Anthropic redacted thinking: opaque provider reasoning (Muse returns
    // these on its Messages-compatible surface). Kept faithful for
    // Anthropic-surface clients; OpenAI-surface serialization drops it.
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
}

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
pub struct AnthropicUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

/// Anthropic streaming event types.
#[derive(Debug, Serialize)]
pub struct AnthropicStreamEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_block: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<AnthropicUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
}

/// RAII guard that decrements `ccr_active_requests` and `RetryBudget` when dropped,
/// optionally carrying an [`ActiveStreamGuard`] for JSON-to-SSE fallback streams.
pub(crate) struct ActiveRequestGuard {
    _retry_budget: crate::retry_budget::ActiveRequest,
    _stream_guard: Option<crate::metrics::ActiveStreamGuard>,
}

impl ActiveRequestGuard {
    pub(crate) fn new(retry_budget: &Arc<RetryBudget>) -> Self {
        crate::metrics::increment_active_requests(1);
        Self {
            _retry_budget: retry_budget.request_started(),
            _stream_guard: None,
        }
    }

    pub(crate) fn with_stream_guard_if_sse(mut self, response: &axum::response::Response) -> Self {
        let is_sse = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        if is_sse && self._stream_guard.is_none() {
            self._stream_guard = Some(crate::metrics::ActiveStreamGuard::from_current_scope());
        }
        self
    }
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        crate::metrics::increment_active_requests(-1);
        // `_retry_budget` and `_stream_guard` drop after this method.
    }
}

#[derive(Clone)]
struct PendingRequestGuard(Arc<parking_lot::Mutex<Option<ActiveRequestGuard>>>);

/// Body stream wrapper that holds an [`ActiveRequestGuard`] until the stream
/// reaches EOF or the response body is dropped on client disconnect.
struct GuardedBodyStream {
    inner: std::pin::Pin<Box<axum::body::BodyDataStream>>,
    guard: Arc<parking_lot::Mutex<Option<ActiveRequestGuard>>>,
}

impl futures::Stream for GuardedBodyStream {
    type Item = Result<bytes::Bytes, axum::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let poll = self.inner.as_mut().poll_next(cx);
        if matches!(poll, std::task::Poll::Ready(None)) {
            *self.guard.lock() = None;
        }
        poll
    }
}

/// Remove an inherited [`ActiveRequestGuard`] from an intermediate SSE response
/// so a downstream format converter can move it onto the client-facing body.
pub(super) fn take_request_guard(
    parts: &mut axum::http::response::Parts,
) -> Option<ActiveRequestGuard> {
    parts
        .extensions
        .remove::<PendingRequestGuard>()
        .and_then(|pending| pending.0.lock().take())
}

pub(super) fn reattach_request_guard(
    response: axum::response::Response,
    guard: Option<ActiveRequestGuard>,
) -> axum::response::Response {
    match guard {
        Some(guard) => maybe_attach_request_guard(response, guard),
        None => response,
    }
}

/// Attach `guard` to `response` when it is an SSE stream so `ccr_active_requests`
/// and `RetryBudget` stay elevated for the full streaming lifetime.
pub(super) fn maybe_attach_request_guard(
    response: axum::response::Response,
    guard: ActiveRequestGuard,
) -> axum::response::Response {
    let is_sse = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    if !is_sse {
        return response;
    }
    let shared = Arc::new(parking_lot::Mutex::new(Some(guard)));
    let (mut parts, body) = response.into_parts();
    parts.extensions.insert(PendingRequestGuard(shared.clone()));
    let guarded = GuardedBodyStream {
        inner: Box::pin(body.into_data_stream()),
        guard: shared,
    };
    axum::response::Response::from_parts(parts, axum::body::Body::from_stream(guarded))
}
