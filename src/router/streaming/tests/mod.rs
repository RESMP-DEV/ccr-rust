// SPDX-License-Identifier: AGPL-3.0-or-later
//! Shared harness for the streaming integration tests.
//!
//! `anthropic.rs` covers the Anthropic passthrough pump, `translated.rs`
//! covers the OpenAI-to-Anthropic translation pump, and `events.rs` covers
//! pseudo-streaming event emission.

mod anthropic;
mod events;
mod translated;

use super::super::types::*;
use super::*;
use crate::sse::StreamVerifyCtx;
use crate::transformer::TransformerChain;
use bytes::Bytes;

pub(super) fn tracked_context(
    tracker: &std::sync::Arc<crate::ratelimit::RateLimitTracker>,
) -> (
    StreamVerifyCtx,
    std::sync::Arc<crate::admission::AdmissionTracker>,
) {
    let admission = std::sync::Arc::new(crate::admission::AdmissionTracker::new());
    let context = StreamVerifyCtx {
        tier_name: "provider".to_string(),
        frontend: crate::frontend::FrontendType::ClaudeCode,
        served_model: "model-v1".to_string(),
        ratelimit_key: "provider,model".to_string(),
        ratelimit_generation: tracker.generation("provider,model"),
        local_estimate: 1,
        ratelimit_tracker: Some(tracker.clone()),
        admission_permit: admission.acquire("provider,model", Some(8), 1, None),
        rate_limit_info: None,
        stream_start: std::time::Instant::now(),
        stream_idle_timeout: std::time::Duration::from_secs(5),
        pricing: None,
        circuit_attempt: None,
    };
    (context, admission)
}

fn context_with_idle(
    tracker: &std::sync::Arc<crate::ratelimit::RateLimitTracker>,
    idle: std::time::Duration,
) -> crate::sse::StreamVerifyCtx {
    let (context, _admission) = tracked_context(tracker);
    crate::sse::StreamVerifyCtx {
        stream_idle_timeout: idle,
        ..context
    }
}

/// A stream that delivers one chunk and then goes silent forever.
fn hanging_stream(payload: &'static str) -> BoxByteStream {
    Box::pin(futures::stream::unfold(0, move |state| async move {
        match state {
            0 => Some((Ok::<Bytes, reqwest::Error>(Bytes::from(payload)), 1)),
            _ => {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                None
            }
        }
    }))
}
