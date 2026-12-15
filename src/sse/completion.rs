// SPDX-License-Identifier: AGPL-3.0-or-later
//! Deferred stream-completion settlement for EWMA, circuit breaker, and
//! conversation stickiness.
//!
//! Streaming responses return HTTP 200 headers before the SSE body finishes.
//! Settling EWMA, circuit breaker, and stickiness when upstream headers arrive
//! would record fast success and pin stickiness even if frame #2 hits an idle
//! timeout, transport error, premature EOF, or truncated tool arguments. This
//! module transfers settlement into the spawned SSE producer task via a
//! task-local slot (`scope_stream_completion`).

use crate::circuit_breaker::{CircuitAttempt, CircuitFailureKind};
use crate::frontend::FrontendType;
use crate::metrics::{record_request_duration_with_frontend, sync_ewma_gauge};
use crate::routing::EwmaTracker;
use crate::stickiness::StickySessionTracker;
use parking_lot::Mutex;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;
use tracing::debug;

/// Construction parameters for [`StreamCompletionHook`].
pub struct StreamCompletionInit {
    pub ewma_tracker: Arc<EwmaTracker>,
    pub sticky_sessions: Arc<StickySessionTracker>,
    pub sticky_key: Option<String>,
    pub sticky_provider: Option<String>,
    /// Full route key (`provider,model`) used by stickiness fallback and logs.
    pub route: String,
    /// Backend tier abbreviation used by `EwmaTracker` and Prometheus metrics.
    pub tier_name: String,
    pub started_at: Instant,
    pub max_duration_secs: f64,
    pub frontend: FrontendType,
    pub circuit_attempt: Option<CircuitAttempt>,
}

/// Owned deferred settlement hook handed off to an SSE producer task.
///
/// Invariant: an unsettled `Drop` (for example, early client disconnect or
/// spawned task cancellation before an upstream outcome) MUST NOT trip
/// `CircuitBreaker`, penalize `EwmaTracker`, or pin `StickySessionTracker`;
/// `CircuitAttempt::drop` releases any `HalfOpen` probe slot cleanly.
/// Upstream failures (idle timeout, transport error, missing terminal event)
/// settle explicitly via `finish(false)` / `finish_timeout()`, while
/// model-emitted invalid tool arguments (`finish_outcome(true, true)`) drop
/// `CircuitAttempt` unsettled while recording EWMA failure and skipping sticky.
pub struct StreamCompletionHook {
    ewma_tracker: Option<Arc<EwmaTracker>>,
    sticky_sessions: Option<Arc<StickySessionTracker>>,
    sticky_key: Option<String>,
    sticky_provider: Option<String>,
    route: String,
    tier_name: String,
    started_at: Instant,
    max_duration_secs: f64,
    frontend: FrontendType,
    circuit_attempt: Option<CircuitAttempt>,
    settled: bool,
}

impl StreamCompletionHook {
    pub fn new(init: StreamCompletionInit) -> Self {
        Self {
            ewma_tracker: Some(init.ewma_tracker),
            sticky_sessions: Some(init.sticky_sessions),
            sticky_key: init.sticky_key,
            sticky_provider: init.sticky_provider,
            route: init.route,
            tier_name: init.tier_name,
            started_at: init.started_at,
            max_duration_secs: init.max_duration_secs,
            frontend: init.frontend,
            circuit_attempt: init.circuit_attempt,
            settled: false,
        }
    }

    fn circuit_only(attempt: CircuitAttempt) -> Self {
        Self {
            ewma_tracker: None,
            sticky_sessions: None,
            sticky_key: None,
            sticky_provider: None,
            route: String::new(),
            tier_name: String::new(),
            started_at: Instant::now(),
            max_duration_secs: 0.0,
            frontend: FrontendType::ClaudeCode,
            circuit_attempt: Some(attempt),
            settled: false,
        }
    }

    /// Settle deferred EWMA, circuit breaker, stickiness, and duration metrics.
    pub fn finish(self, clean_ok: bool) {
        let kind = (!clean_ok).then_some(CircuitFailureKind::ConnectionOrTransport);
        self.settle(clean_ok, kind);
    }

    /// Settle deferred stream failure caused by an upstream idle timeout.
    pub fn finish_timeout(self) {
        self.settle(false, Some(CircuitFailureKind::Timeout));
    }

    /// Settle a translated stream end, keeping transport circuit-breaker health
    /// unpenalized when only model-emitted tool arguments were malformed.
    pub fn finish_outcome(self, clean_transport: bool, has_invalid_arguments: bool) {
        if clean_transport && !has_invalid_arguments {
            self.settle(true, None);
        } else if clean_transport {
            self.settle(false, None);
        } else {
            self.settle(false, Some(CircuitFailureKind::ConnectionOrTransport));
        }
    }

    fn settle(mut self, clean_ok: bool, circuit_failure: Option<CircuitFailureKind>) {
        self.settled = true;
        let elapsed = self.started_at.elapsed().as_secs_f64();

        if clean_ok {
            if let Some(ref ewma) = self.ewma_tracker {
                ewma.record_success_with_limit(&self.tier_name, elapsed, self.max_duration_secs);
            }
            if let Some(attempt) = self.circuit_attempt.take() {
                attempt.record_success();
            }
            if let (Some(ref sticky), Some(ref key)) = (&self.sticky_sessions, &self.sticky_key) {
                let provider = self
                    .sticky_provider
                    .as_deref()
                    .unwrap_or_else(|| self.route.split(',').next().unwrap_or(&self.route));
                sticky.remember(key, provider);
            }
        } else {
            if let Some(ref ewma) = self.ewma_tracker {
                ewma.record_failure_with_limit(&self.tier_name, self.max_duration_secs);
            }
            if let Some(attempt) = self.circuit_attempt.take() {
                if let Some(kind) = circuit_failure {
                    attempt.record_failure(kind);
                }
            }
        }

        if let Some(ref ewma) = self.ewma_tracker {
            record_request_duration_with_frontend(&self.tier_name, elapsed, self.frontend);
            sync_ewma_gauge(ewma);
        }
    }
}

impl Drop for StreamCompletionHook {
    fn drop(&mut self) {
        if !self.settled {
            // Unsettled drops occur when a client disconnects early or a task is
            // cancelled before the stream reaches an upstream outcome. Do not
            // punish a healthy upstream's CircuitBreaker/EWMA or pin stickiness.
            debug!(
                route = %self.route,
                tier = %self.tier_name,
                elapsed = self.started_at.elapsed().as_secs_f64(),
                "StreamCompletionHook dropped unsettled; leaving circuit breaker and stickiness unchanged"
            );
        }
    }
}

tokio::task_local! {
    static STREAM_COMPLETION_SLOT: Arc<Mutex<Option<StreamCompletionHook>>>;
}

/// Run `fut` with `slot` bound as the task-local stream-completion handoff slot.
pub async fn scope_stream_completion<F>(
    slot: Arc<Mutex<Option<StreamCompletionHook>>>,
    fut: F,
) -> F::Output
where
    F: Future,
{
    STREAM_COMPLETION_SLOT.scope(slot, fut).await
}

/// Store `hook` in the current task-local completion slot, if one is scoped.
pub fn set_current_stream_completion(hook: StreamCompletionHook) {
    let _ = STREAM_COMPLETION_SLOT.try_with(|slot| {
        *slot.lock() = Some(hook);
    });
}

/// Take the pending [`StreamCompletionHook`] from the current task-local slot,
/// attaching `circuit_attempt` if provided (or wrapping it in a circuit-only hook).
pub fn take_stream_completion(
    circuit_attempt: Option<CircuitAttempt>,
) -> Option<StreamCompletionHook> {
    match take_current_stream_completion() {
        Some(mut hook) => {
            if hook.circuit_attempt.is_none() {
                hook.circuit_attempt = circuit_attempt;
            }
            Some(hook)
        }
        None => circuit_attempt.map(StreamCompletionHook::circuit_only),
    }
}

/// Take the pending [`StreamCompletionHook`] from the current task-local slot.
pub fn take_current_stream_completion() -> Option<StreamCompletionHook> {
    STREAM_COMPLETION_SLOT
        .try_with(|slot| slot.lock().take())
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circuit_breaker::{CircuitBreaker, CircuitBreakerConfig, CircuitStateKind};
    use crate::router::{
        stream_anthropic_response_with_tracking, stream_response_translated, BoxByteStream,
    };
    use crate::sse::StreamVerifyCtx;
    use crate::transformer::TransformerChain;
    use bytes::Bytes;
    use futures::StreamExt;
    use std::time::Duration;

    struct Fixture {
        ewma: Arc<EwmaTracker>,
        breaker: Arc<CircuitBreaker>,
        sticky: Arc<StickySessionTracker>,
    }

    impl Fixture {
        fn new(failure_threshold: u32) -> Self {
            Self {
                ewma: Arc::new(EwmaTracker::new()),
                breaker: Arc::new(CircuitBreaker::with_config(CircuitBreakerConfig {
                    failure_threshold,
                    base_cooldown: Duration::from_secs(15),
                    max_cooldown: Duration::from_secs(60),
                    immediate_open_on_endpoint_auth: true,
                })),
                sticky: Arc::new(StickySessionTracker::new(Duration::from_secs(300))),
            }
        }

        fn hook(&self) -> StreamCompletionHook {
            let attempt = self.breaker.acquire_attempt("provider-a,model-x").ok();
            StreamCompletionHook::new(StreamCompletionInit {
                ewma_tracker: self.ewma.clone(),
                sticky_sessions: self.sticky.clone(),
                sticky_key: Some("conv-1".to_string()),
                sticky_provider: Some("provider-a".to_string()),
                route: "provider-a,model-x".to_string(),
                tier_name: "provider-a".to_string(),
                started_at: Instant::now() - Duration::from_millis(20),
                max_duration_secs: 30.0,
                frontend: FrontendType::ClaudeCode,
                circuit_attempt: attempt,
            })
        }

        fn hook_with_attempt(&self, attempt: CircuitAttempt) -> StreamCompletionHook {
            StreamCompletionHook::new(StreamCompletionInit {
                ewma_tracker: self.ewma.clone(),
                sticky_sessions: self.sticky.clone(),
                sticky_key: Some("conv-1".to_string()),
                sticky_provider: Some("provider-a".to_string()),
                route: "provider-a,model-x".to_string(),
                tier_name: "provider-a".to_string(),
                started_at: Instant::now() - Duration::from_millis(20),
                max_duration_secs: 30.0,
                frontend: FrontendType::ClaudeCode,
                circuit_attempt: Some(attempt),
            })
        }
    }

    fn test_verify_ctx() -> StreamVerifyCtx {
        StreamVerifyCtx {
            tier_name: "provider-a".to_string(),
            frontend: FrontendType::ClaudeCode,
            served_model: "model-x".to_string(),
            ratelimit_key: "provider-a,model-x".to_string(),
            ratelimit_generation: 0,
            local_estimate: 10,
            ratelimit_tracker: None,
            admission_permit: None,
            rate_limit_info: None,
            stream_start: Instant::now(),
            stream_idle_timeout: Duration::from_millis(50),
            pricing: None,
            circuit_attempt: None,
        }
    }

    #[test]
    fn finish_true_records_ewma_success_closes_circuit_breaker_and_pins_sticky() {
        let fix = Fixture::new(2);
        // Move breaker to HalfOpen via an expired Open state, then acquire probe attempt.
        let past = Instant::now() - Duration::from_secs(60);
        fix.breaker.record_failure_at(
            "provider-a,model-x",
            CircuitFailureKind::ConnectionOrTransport,
            past,
        );
        fix.breaker.record_failure_at(
            "provider-a,model-x",
            CircuitFailureKind::ConnectionOrTransport,
            past,
        );
        let attempt = fix.breaker.acquire_attempt("provider-a,model-x").unwrap();
        assert!(attempt.is_probe());
        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::HalfOpen
        );

        fix.hook_with_attempt(attempt).finish(true);

        let (ewma, samples) = fix.ewma.get_latency("provider-a").unwrap();
        assert_eq!(samples, 1);
        assert!(ewma > 0.0 && ewma <= 30.0);
        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::Closed
        );
        assert_eq!(
            fix.sticky.preferred_provider("conv-1").as_deref(),
            Some("provider-a")
        );
    }

    #[test]
    fn finish_false_records_ewma_failure_trips_circuit_breaker_and_skips_sticky() {
        let fix = Fixture::new(2);
        fix.ewma.record_success("provider-a", 0.5);

        fix.hook().finish(false);
        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::Closed
        );
        fix.hook().finish(false);

        let (ewma, samples) = fix.ewma.get_latency("provider-a").unwrap();
        assert_eq!(samples, 3);
        assert!(
            ewma > 0.5,
            "failure penalties should raise EWMA, got {ewma}"
        );
        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::Open
        );
        assert!(
            fix.sticky.preferred_provider("conv-1").is_none(),
            "failed stream must not pin sticky session"
        );
    }

    #[test]
    fn unsettled_drop_skips_sticky_and_does_not_trip_circuit_breaker() {
        let fix = Fixture::new(1);
        fix.ewma.record_success("provider-a", 0.5);

        {
            let _hook = fix.hook();
            // Dropped without calling finish(...)
        }

        let (ewma, samples) = fix.ewma.get_latency("provider-a").unwrap();
        assert_eq!(ewma, 0.5);
        assert_eq!(samples, 1);
        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::Closed
        );
        assert!(fix.sticky.preferred_provider("conv-1").is_none());
    }

    #[tokio::test]
    async fn task_local_scope_set_and_take_handoff_works() {
        assert!(take_current_stream_completion().is_none());

        let fix = Fixture::new(1);
        // Outside a scope, set drops the hook unsettled without tripping CB.
        set_current_stream_completion(fix.hook());
        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::Closed
        );
        assert!(fix.sticky.preferred_provider("conv-1").is_none());

        let slot = Arc::new(Mutex::new(None));
        scope_stream_completion(slot, async {
            set_current_stream_completion(fix.hook());
            let taken = take_current_stream_completion();
            assert!(taken.is_some());
            assert!(take_current_stream_completion().is_none());
            tokio::spawn(async move {
                taken.unwrap().finish(true);
            })
            .await
            .unwrap();
        })
        .await;

        assert_eq!(
            fix.sticky.preferred_provider("conv-1").as_deref(),
            Some("provider-a")
        );
        assert_eq!(fix.ewma.get_latency("provider-a").unwrap().1, 1);
    }

    #[tokio::test]
    async fn anthropic_stream_idle_timeout_settles_failure_and_skips_sticky() {
        let fix = Fixture::new(1);
        let slot = Arc::new(Mutex::new(None));
        let pending: BoxByteStream = Box::pin(futures::stream::pending());

        let response = scope_stream_completion(slot, async {
            set_current_stream_completion(fix.hook());
            stream_anthropic_response_with_tracking(
                pending,
                8,
                test_verify_ctx(),
                TransformerChain::new(),
            )
            .await
        })
        .await;

        let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();

        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::Open
        );
        assert!(fix.sticky.preferred_provider("conv-1").is_none());
        assert_eq!(fix.ewma.get_latency("provider-a").unwrap().1, 1);
    }

    #[tokio::test]
    async fn anthropic_stream_client_disconnect_drops_hook_unsettled() {
        let fix = Fixture::new(1);
        let slot = Arc::new(Mutex::new(None));
        let pending: BoxByteStream = Box::pin(futures::stream::pending());

        let response = scope_stream_completion(slot, async {
            set_current_stream_completion(fix.hook());
            stream_anthropic_response_with_tracking(
                pending,
                8,
                test_verify_ctx(),
                TransformerChain::new(),
            )
            .await
        })
        .await;

        // Drop the response body immediately (client disconnect before idle timeout).
        drop(response);
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::Closed
        );
        assert!(fix.sticky.preferred_provider("conv-1").is_none());
        assert!(fix.ewma.get_latency("provider-a").is_none());
    }

    #[tokio::test]
    async fn openai_translated_truncated_tool_args_settles_failure_and_skips_sticky() {
        let fix = Fixture::new(1);
        let slot = Arc::new(Mutex::new(None));
        let chunk = serde_json::json!({
            "id": "chatcmpl-trunc",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "model-x",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "read", "arguments": "{\"path\":" }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let payload = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let stream: BoxByteStream = Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

        let response = scope_stream_completion(slot, async {
            set_current_stream_completion(fix.hook());
            stream_response_translated(
                stream,
                8,
                Some(test_verify_ctx()),
                "model-x",
                TransformerChain::new(),
            )
            .await
        })
        .await;

        let mut body = response.into_body().into_data_stream();
        while body.next().await.is_some() {}

        // Model-emitted truncated tool arguments on an otherwise cleanly terminated
        // stream penalize EWMA and skip stickiness without tripping transport CB.
        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::Closed
        );
        assert!(fix.sticky.preferred_provider("conv-1").is_none());
        assert_eq!(fix.ewma.get_latency("provider-a").unwrap().1, 1);
    }

    #[tokio::test]
    async fn openai_translated_clean_completion_pins_sticky_and_records_ewma() {
        let fix = Fixture::new(1);
        let slot = Arc::new(Mutex::new(None));
        let chunk = serde_json::json!({
            "id": "chatcmpl-ok",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "model-x",
            "choices": [{
                "index": 0,
                "delta": { "content": "hello" },
                "finish_reason": "stop"
            }]
        });
        let payload = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let stream: BoxByteStream = Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

        let response = scope_stream_completion(slot, async {
            set_current_stream_completion(fix.hook());
            stream_response_translated(
                stream,
                8,
                Some(test_verify_ctx()),
                "model-x",
                TransformerChain::new(),
            )
            .await
        })
        .await;

        let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();

        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::Closed
        );
        assert_eq!(
            fix.sticky.preferred_provider("conv-1").as_deref(),
            Some("provider-a")
        );
        assert_eq!(fix.ewma.get_latency("provider-a").unwrap().1, 1);
    }

    #[test]
    fn half_open_probe_hook_settles_on_outcome_and_releases_slot_on_unsettled_drop() {
        let fix = Fixture::new(1);
        let past = Instant::now() - Duration::from_secs(60);
        fix.breaker.record_failure_at(
            "provider-a,model-x",
            CircuitFailureKind::ConnectionOrTransport,
            past,
        );
        let attempt1 = fix.breaker.acquire_attempt("provider-a,model-x").unwrap();
        assert!(attempt1.is_probe());
        // Dropping unsettled releases the HalfOpen slot without closing or opening.
        drop(fix.hook_with_attempt(attempt1));
        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::HalfOpen
        );
        let attempt2 = fix.breaker.acquire_attempt("provider-a,model-x").unwrap();
        assert!(attempt2.is_probe());
        fix.hook_with_attempt(attempt2).finish(false);
        assert_eq!(
            fix.breaker.state_snapshot("provider-a,model-x"),
            CircuitStateKind::Open
        );
    }
}
