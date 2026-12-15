// SPDX-License-Identifier: AGPL-3.0-or-later
//! Helper utilities for upstream dispatch capture, response envelope
//! normalization, and non-streaming usage fallback estimation.

use std::sync::Arc;
use tracing::warn;

use crate::debug_capture::{CaptureBuilder, DebugCapture};
use crate::router::types::AnthropicContentBlock;

pub(super) fn sanitized_capture_headers(headers: &reqwest::header::HeaderMap) -> serde_json::Value {
    let mut values = serde_json::Map::new();
    for (name, value) in headers.iter().take(64) {
        let normalized = name.as_str().to_ascii_lowercase();
        let sensitive = matches!(
            normalized.as_str(),
            "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
        ) || normalized.contains("api-key")
            || normalized.contains("apikey")
            || normalized.contains("credential")
            || normalized.ends_with("-token")
            || normalized.ends_with("_token");
        let rendered = if sensitive {
            "[REDACTED]".to_string()
        } else {
            value
                .to_str()
                .unwrap_or("[NON_UTF8]")
                .chars()
                .take(512)
                .collect()
        };
        values.insert(
            name.as_str().to_string(),
            serde_json::Value::String(rendered),
        );
    }
    serde_json::Value::Object(values)
}

/// Normalize the success envelope used by some OpenAI-compatible gateways.
///
/// Some gateways return non-streaming OpenAI or Responses payloads inside
/// `{"success":true,"data":{...}}`. Normalize only an unambiguous response or
/// error payload so unrelated provider metadata remains untouched.
pub(super) fn normalize_openai_response_body(body: bytes::Bytes) -> bytes::Bytes {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    if value.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
        return body;
    }
    let Some(data) = value.get("data") else {
        return body;
    };
    if data
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .is_none()
        && data
            .get("output")
            .and_then(serde_json::Value::as_array)
            .is_none()
        && !data.get("error").is_some_and(|error| !error.is_null())
    {
        return body;
    }

    serde_json::to_vec(data).map_or(body, bytes::Bytes::from)
}

pub(super) async fn persist_debug_capture(
    capture: Option<&Arc<DebugCapture>>,
    builder: Option<CaptureBuilder>,
    status: u16,
    response_body: &str,
    response_headers: Option<serde_json::Value>,
    error: Option<String>,
) {
    if let (Some(capture), Some(builder)) = (capture, builder) {
        let interaction = builder.complete(status, response_body, response_headers, error);
        if let Err(capture_err) = capture.record(interaction).await {
            warn!("Failed to record debug capture: {}", capture_err);
        }
    }
}

/// Resolve effective `(input_tokens, output_tokens)` for non-streaming
/// responses, falling back to `local_estimate` and translated content length
/// when the provider omitted or zeroed usage.
pub(super) fn resolve_nonstream_usage_estimates(
    tier_name: &str,
    raw_prompt_tokens: u64,
    raw_completion_tokens: u64,
    local_estimate: u64,
    content: &[AnthropicContentBlock],
) -> (u64, u64) {
    let mut input_tokens = raw_prompt_tokens;
    if input_tokens == 0 && local_estimate > 0 {
        input_tokens = local_estimate;
        warn!(
            tier = tier_name,
            "Provider returned 0 input_tokens, using pre-request estimate: {}", input_tokens
        );
    }

    let mut output_tokens = raw_completion_tokens;
    if output_tokens == 0 {
        let content_len: usize = content
            .iter()
            .map(|block| match block {
                AnthropicContentBlock::Text { text } => text.len(),
                AnthropicContentBlock::Thinking { thinking, .. } => thinking.len(),
                AnthropicContentBlock::RedactedThinking { data } => data.len(),
                AnthropicContentBlock::ToolUse { input, .. } => input.to_string().len(),
            })
            .sum();
        if content_len > 0 {
            output_tokens = (content_len / 4).max(1) as u64;
            warn!(
                tier = tier_name,
                "Provider returned 0 output_tokens, estimated: {} (from {} chars)",
                output_tokens,
                content_len
            );
        }
    }

    (input_tokens, output_tokens)
}
