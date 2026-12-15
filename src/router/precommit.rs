// SPDX-License-Identifier: AGPL-3.0-or-later
//! Semantic pre-commit gate and embedded HTTP 200 error classification.
//!
//! Buffers upstream streaming bytes under a single unbroken deadline until the
//! stream emits a semantic commit event (first real content, tool call, or
//! terminal event) or an embedded error, so pre-content failures fail over
//! cleanly before HTTP 200 is committed to the downstream client.

use crate::config::ProviderProtocol;
use crate::metrics::{record_rate_limit_backoff, record_rate_limit_hit};
use crate::ratelimit::RateLimitTracker;
use crate::router::streaming::BoxByteStream;
use crate::router::types::TryRequestError;
use futures::StreamExt;
use serde_json::Value;
use std::time::Duration;
use tracing::warn;

/// Maximum bytes buffered while waiting for the stream's semantic commit event.
pub(super) const MAX_STREAM_PEEK_BYTES: usize = 1024 * 1024;

/// Classification for provider errors embedded inside an HTTP 200 response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EmbeddedErrorClass {
    RateLimited { retry_after: Option<Duration> },
    Rejected,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameDecision {
    Preamble,
    Commit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedFrame {
    event: Option<String>,
    data: String,
}

/// Return true when an upstream error body indicates context-window overflow
/// rather than a deterministic request error, allowing fallback to larger-context tiers.
pub(super) fn is_context_window_rejection(body: &str) -> bool {
    let normalized = body.to_ascii_lowercase();
    [
        "prompt is too long",
        "context_length_exceeded",
        "context length exceeded",
        "maximum context length",
        "context window",
        // Strata reports context overflow in its own wording without truncating.
        "exceeds the context",
        "requests are never truncated",
        "fit_max_tokens",
    ]
    .iter()
    .any(|signature| normalized.contains(signature))
}

/// Extract `(code, message)` from a JSON provider error value.
fn extract_error_code_and_message(error: &Value, fallback_msg: &str) -> (String, String) {
    let msg = error["message"]
        .as_str()
        .or_else(|| error.as_str())
        .unwrap_or(fallback_msg)
        .to_string();
    let code = error["code"]
        .as_str()
        .map(str::to_string)
        .or_else(|| {
            error
                .get("code")
                .filter(|v| !v.is_null())
                .map(Value::to_string)
        })
        .or_else(|| error["type"].as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string());
    (code, msg)
}

/// Extract `(code, message)` from an embedded error payload (raw JSON or SSE).
pub(super) fn embedded_stream_error(payload: &str) -> Option<(String, String)> {
    let trimmed = payload.trim();
    let json_candidate = if trimmed.starts_with('{') {
        Some(trimmed.to_string())
    } else {
        let data_lines: Vec<&str> = trimmed
            .lines()
            .filter_map(|line| {
                line.strip_prefix("data:")
                    .map(|rest| rest.strip_prefix(' ').unwrap_or(rest))
            })
            .collect();
        if data_lines.is_empty() {
            None
        } else {
            let joined = data_lines.join("\n");
            let joined_trimmed = joined.trim();
            joined_trimmed
                .starts_with('{')
                .then(|| joined_trimmed.to_string())
        }
    };

    let candidate = json_candidate?;
    let json = serde_json::from_str::<Value>(&candidate).ok()?;
    let error = json
        .get("error")
        .filter(|error| !error.is_null())
        .or_else(|| (json.get("type").and_then(Value::as_str) == Some("error")).then_some(&json))?;
    Some(extract_error_code_and_message(
        error,
        "Unknown error in stream body",
    ))
}

fn contains_status_429(msg_norm: &str) -> bool {
    const STATUS_429_MARKERS: &[&str] = &[
        "http 429",
        "http/429",
        "http/1.0 429",
        "http/1.1 429",
        "http/2 429",
        "http/3 429",
        "status 429",
        "status: 429",
        "status=429",
        "code 429",
        "code: 429",
        "code=429",
        "error 429",
        "error: 429",
        "429 too many",
    ];
    let bytes = msg_norm.as_bytes();
    STATUS_429_MARKERS.iter().any(|marker| {
        let mut offset = 0;
        while let Some(pos) = msg_norm[offset..].find(marker) {
            let start = offset + pos;
            let end = start + marker.len();
            let prev_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            let next_ok =
                end == bytes.len() || (!bytes[end].is_ascii_alphanumeric() && bytes[end] != b',');
            if prev_ok && next_ok {
                return true;
            }
            offset = start + 1;
        }
        false
    })
}

/// Classify an embedded 200 error by its provider error code/type and message.
pub(super) fn classify_embedded_error(code: Option<&str>, msg: &str) -> EmbeddedErrorClass {
    let code_norm = code.unwrap_or_default().trim().to_ascii_lowercase();
    let msg_norm = msg.to_ascii_lowercase();

    if is_context_window_rejection(msg) {
        return EmbeddedErrorClass::Other;
    }

    let is_rate_limit_code = matches!(
        code_norm.as_str(),
        "429"
            | "rate_limit"
            | "rate_limit_error"
            | "rate_limit_exceeded"
            | "overloaded"
            | "overloaded_error"
            | "too_many_requests"
            | "resource_exhausted"
            | "quota_exceeded"
            | "insufficient_quota"
            | "1302"
            | "1305"
            | "1310"
            | "1113"
    ) || code_norm.contains("rate_limit")
        || code_norm.contains("overloaded");

    if is_rate_limit_code {
        return EmbeddedErrorClass::RateLimited { retry_after: None };
    }

    let is_rate_limit_msg = [
        "rate_limit",
        "rate limit",
        "ratelimit",
        "too many requests",
        "overloaded",
        "high concurrency",
        "limit exhausted",
        "quota exceeded",
        "insufficient_quota",
        "resource_exhausted",
    ]
    .iter()
    .any(|sig| msg_norm.contains(sig))
        || contains_status_429(&msg_norm);

    if is_rate_limit_msg {
        return EmbeddedErrorClass::RateLimited { retry_after: None };
    }

    let is_rejected_code = matches!(
        code_norm.as_str(),
        "400"
            | "401"
            | "402"
            | "403"
            | "404"
            | "422"
            | "invalid_request_error"
            | "invalid_request"
            | "invalid_argument"
            | "bad_request"
            | "validation_error"
            | "malformed_payload"
            | "authentication_error"
            | "permission_error"
            | "not_found_error"
    );
    let is_rejected_msg = [
        "invalid_request",
        "invalid request",
        "malformed",
        "invalid payload",
        "validation error",
    ]
    .iter()
    .any(|sig| msg_norm.contains(sig));

    if is_rejected_code || is_rejected_msg {
        return EmbeddedErrorClass::Rejected;
    }

    EmbeddedErrorClass::Other
}

fn rejected_status_code(code: &str) -> u16 {
    let normalized = code.trim().to_ascii_lowercase();
    if let Ok(parsed) = normalized.parse::<u16>() {
        if (400..=499).contains(&parsed) {
            return parsed;
        }
    }
    match normalized.as_str() {
        "authentication_error" => 401,
        "permission_error" => 403,
        "not_found_error" => 404,
        _ => 400,
    }
}

fn embedded_error_to_try_error(
    code: &str,
    msg: &str,
    tier_name: &str,
    context_label: &str,
    retry_after_hint: Option<Duration>,
    ratelimit_ctx: Option<(&str, &RateLimitTracker)>,
) -> TryRequestError {
    match classify_embedded_error(Some(code), msg) {
        EmbeddedErrorClass::RateLimited { retry_after } => {
            let effective_retry_after = retry_after.or(retry_after_hint);
            if let Some((ratelimit_key, tracker)) = ratelimit_ctx {
                record_rate_limit_hit(tier_name);
                tracker.record_429(ratelimit_key, effective_retry_after);
                record_rate_limit_backoff(tier_name);
            }
            TryRequestError::RateLimited(effective_retry_after)
        }
        EmbeddedErrorClass::Rejected => TryRequestError::Rejected(
            rejected_status_code(code),
            anyhow::anyhow!("Provider error in {context_label} (code {code}): {msg}"),
        ),
        EmbeddedErrorClass::Other => TryRequestError::Other(anyhow::anyhow!(
            "Provider error in {context_label} (code {code}): {msg}"
        )),
    }
}

/// Check a non-streaming HTTP 200 response body for an embedded provider error.
pub(super) fn check_body_for_embedded_error(
    body: &[u8],
    tier_name: &str,
    ratelimit_ctx: Option<(&str, &RateLimitTracker)>,
) -> Result<(), TryRequestError> {
    if let Ok(json) = serde_json::from_slice::<Value>(body) {
        if let Some(error) = json.get("error").filter(|error| !error.is_null()) {
            let (code, msg) =
                extract_error_code_and_message(error, "Unknown error in response body");
            warn!(
                tier = tier_name,
                error_code = %code,
                "Provider returned error in 200 body: {}",
                msg
            );
            return Err(embedded_error_to_try_error(
                &code,
                &msg,
                tier_name,
                "200 body",
                None,
                ratelimit_ctx,
            ));
        }
    }
    Ok(())
}

/// Buffer a streaming HTTP 200 response until semantic commit or embedded error.
pub(super) async fn peek_until_semantic_commit(
    mut resp: reqwest::Response,
    protocol: ProviderProtocol,
    tier_name: &str,
    ratelimit_key: &str,
    ratelimit_tracker: &RateLimitTracker,
    timeout: Duration,
) -> Result<BoxByteStream, TryRequestError> {
    let retry_after_hint = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf: Vec<u8> = Vec::new();
    let mut parsed_offset: usize = 0;
    let mut valid_sse_frames: usize = 0;

    loop {
        match tokio::time::timeout_at(deadline, resp.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                if bytes.is_empty() {
                    continue;
                }
                buf.extend_from_slice(&bytes);
                if buf.len() > MAX_STREAM_PEEK_BYTES {
                    return Err(TryRequestError::Other(anyhow::anyhow!(
                        "CCR stream first event peek exceeded {} bytes on {}",
                        MAX_STREAM_PEEK_BYTES,
                        tier_name
                    )));
                }

                let frames = extract_complete_sse_frames(&buf, &mut parsed_offset);
                let mut should_commit = false;
                for frame in frames {
                    valid_sse_frames += 1;
                    if evaluate_sse_frame(
                        &frame,
                        protocol,
                        tier_name,
                        retry_after_hint,
                        Some((ratelimit_key, ratelimit_tracker)),
                    )? == FrameDecision::Commit
                    {
                        should_commit = true;
                        break;
                    }
                }
                if should_commit {
                    break;
                }

                if valid_sse_frames == 0 {
                    let text = String::from_utf8_lossy(&buf);
                    let trimmed = text.trim();
                    if trimmed.starts_with('{') && serde_json::from_str::<Value>(trimmed).is_ok() {
                        if let Some((code, msg)) = embedded_stream_error(trimmed) {
                            warn!(
                                tier = tier_name,
                                error_code = %code,
                                "Provider returned error in 200 stream body: {}",
                                msg
                            );
                            return Err(embedded_error_to_try_error(
                                &code,
                                &msg,
                                tier_name,
                                "200 stream",
                                retry_after_hint,
                                Some((ratelimit_key, ratelimit_tracker)),
                            ));
                        }
                        break;
                    }
                }
            }
            Ok(Ok(None)) => {
                let mut committed = false;
                if parsed_offset < buf.len() {
                    if let Some(frame) = parse_sse_frame(&buf[parsed_offset..]) {
                        valid_sse_frames += 1;
                        if evaluate_sse_frame(
                            &frame,
                            protocol,
                            tier_name,
                            retry_after_hint,
                            Some((ratelimit_key, ratelimit_tracker)),
                        )? == FrameDecision::Commit
                        {
                            committed = true;
                        }
                    }
                }

                if valid_sse_frames == 0 {
                    let text = String::from_utf8_lossy(&buf);
                    let trimmed = text.trim();
                    if let Some((code, msg)) = embedded_stream_error(trimmed) {
                        warn!(
                            tier = tier_name,
                            error_code = %code,
                            "Provider returned error in 200 stream body: {}",
                            msg
                        );
                        return Err(embedded_error_to_try_error(
                            &code,
                            &msg,
                            tier_name,
                            "200 stream",
                            retry_after_hint,
                            Some((ratelimit_key, ratelimit_tracker)),
                        ));
                    }
                    if trimmed.starts_with('{') && serde_json::from_str::<Value>(trimmed).is_ok() {
                        committed = true;
                    } else {
                        return Err(TryRequestError::Other(anyhow::anyhow!(
                            "upstream closed empty 200 stream before first event on {}",
                            tier_name
                        )));
                    }
                }
                if !committed {
                    return Err(TryRequestError::Other(anyhow::anyhow!(
                        "upstream closed 200 stream after preamble without semantic commit on {}",
                        tier_name
                    )));
                }
                break;
            }
            Ok(Err(e)) => return Err(TryRequestError::Other(e.into())),
            Err(_timeout) => {
                return Err(TryRequestError::Other(anyhow::anyhow!(
                    "CCR stream first event timeout on {} after {}ms",
                    tier_name,
                    timeout.as_millis()
                )));
            }
        }
    }

    let peeked = bytes::Bytes::from(buf);
    let rest = resp.bytes_stream();
    let first = futures::stream::once(async move { Ok(peeked) });
    let stream: BoxByteStream = Box::pin(first.chain(rest));
    Ok(stream)
}

fn evaluate_sse_frame(
    frame: &ParsedFrame,
    protocol: ProviderProtocol,
    tier_name: &str,
    retry_after_hint: Option<Duration>,
    ratelimit_ctx: Option<(&str, &RateLimitTracker)>,
) -> Result<FrameDecision, TryRequestError> {
    let data = frame.data.trim();
    if data.is_empty() {
        return Ok(FrameDecision::Preamble);
    }

    // A Responses `response.failed` frame carries its error nested under
    // `response.error`; when that classifies as a rate limit or deterministic
    // rejection, fail the attempt before semantic commit so the tier tracks
    // the failure and cascades instead of committing a failed envelope.
    let parsed_frame = serde_json::from_str::<Value>(data).ok();
    if frame.event.as_deref() == Some("response.failed")
        || parsed_frame
            .as_ref()
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            == Some("response.failed")
    {
        if let Some(error) = parsed_frame
            .as_ref()
            .and_then(|v| v.get("response"))
            .and_then(|response| response.get("error"))
            .filter(|error| !error.is_null())
        {
            let (code, msg) = extract_error_code_and_message(error, "response.failed");
            if matches!(
                classify_embedded_error(Some(&code), &msg),
                EmbeddedErrorClass::RateLimited { .. } | EmbeddedErrorClass::Rejected
            ) {
                warn!(
                    tier = tier_name,
                    error_code = %code,
                    "Provider returned response.failed in 200 stream body: {}",
                    msg
                );
                return Err(embedded_error_to_try_error(
                    &code,
                    &msg,
                    tier_name,
                    "200 stream",
                    retry_after_hint,
                    ratelimit_ctx,
                ));
            }
        }
    }

    if let Some((code, msg)) = embedded_stream_error(data) {
        warn!(
            tier = tier_name,
            error_code = %code,
            "Provider returned error in 200 stream body: {}",
            msg
        );
        return Err(embedded_error_to_try_error(
            &code,
            &msg,
            tier_name,
            "200 stream",
            retry_after_hint,
            ratelimit_ctx,
        ));
    }

    if frame.event.as_deref() == Some("error") {
        let parsed = serde_json::from_str::<Value>(data).ok();
        let code = parsed
            .as_ref()
            .and_then(|v| v.get("code").or_else(|| v.get("type")))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let msg = parsed
            .as_ref()
            .and_then(|v| v.get("message"))
            .and_then(Value::as_str)
            .unwrap_or(data);
        warn!(
            tier = tier_name,
            error_code = %code,
            "Provider returned SSE error event in 200 stream: {}",
            msg
        );
        return Err(embedded_error_to_try_error(
            code,
            msg,
            tier_name,
            "200 stream",
            retry_after_hint,
            ratelimit_ctx,
        ));
    }

    classify_frame(protocol, frame)
}

fn classify_frame(
    protocol: ProviderProtocol,
    frame: &ParsedFrame,
) -> Result<FrameDecision, TryRequestError> {
    let data = frame.data.trim();
    if data == "[DONE]" {
        return Ok(FrameDecision::Commit);
    }

    let json = serde_json::from_str::<Value>(data).map_err(|err| {
        TryRequestError::Other(anyhow::anyhow!(
            "malformed or truncated SSE JSON frame before semantic commit: {err}"
        ))
    })?;

    Ok(match protocol {
        ProviderProtocol::Anthropic => classify_anthropic_event(&json, frame.event.as_deref()),
        ProviderProtocol::Openai => classify_openai_chunk(&json),
        ProviderProtocol::Responses => {
            if matches!(
                json.get("type").and_then(Value::as_str),
                Some("ping")
                    | Some("response.created")
                    | Some("response.in_progress")
                    | Some("response.queued")
            ) {
                FrameDecision::Preamble
            } else {
                FrameDecision::Commit
            }
        }
    })
}

fn classify_anthropic_event(json: &Value, sse_event: Option<&str>) -> FrameDecision {
    let event_type = json.get("type").and_then(Value::as_str).or(sse_event);
    match event_type {
        Some("ping") => FrameDecision::Preamble,
        Some("message_start") => {
            let has_content = json
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
                .is_some_and(|c| !c.is_empty());
            if has_content {
                FrameDecision::Commit
            } else {
                FrameDecision::Preamble
            }
        }
        Some("content_block_start") => {
            let Some(block) = json.get("content_block") else {
                return FrameDecision::Preamble;
            };
            let block_type = block.get("type").and_then(Value::as_str);
            let is_semantic = match block_type {
                Some("tool_use" | "server_tool_use" | "mcp_tool_use") => {
                    has_non_empty_str(block.get("id")) || has_non_empty_str(block.get("name"))
                }
                Some("text") => has_non_empty_str(block.get("text")),
                Some("thinking") => has_non_empty_str(block.get("thinking")),
                Some("redacted_thinking") => has_non_empty_str(block.get("data")),
                _ => false,
            };
            if is_semantic {
                FrameDecision::Commit
            } else {
                FrameDecision::Preamble
            }
        }
        Some("content_block_delta") => {
            let Some(delta) = json.get("delta") else {
                return FrameDecision::Preamble;
            };
            let delta_type = delta.get("type").and_then(Value::as_str);
            let non_empty_known = match delta_type {
                Some("text_delta") => has_non_empty_str(delta.get("text")),
                Some("thinking_delta") => has_non_empty_str(delta.get("thinking")),
                Some("input_json_delta") => has_non_empty_str(delta.get("partial_json")),
                Some("signature_delta") => has_non_empty_str(delta.get("signature")),
                _ => false,
            };
            if non_empty_known {
                FrameDecision::Commit
            } else {
                FrameDecision::Preamble
            }
        }
        Some("content_block_stop" | "message_delta" | "message_stop") => FrameDecision::Commit,
        _ => FrameDecision::Preamble,
    }
}

fn classify_openai_chunk(json: &Value) -> FrameDecision {
    let Some(choices) = json.get("choices").and_then(Value::as_array) else {
        return FrameDecision::Commit;
    };
    if choices.is_empty() {
        return FrameDecision::Preamble;
    }

    for choice in choices {
        let has_finish = choice
            .get("finish_reason")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
        if has_finish {
            return FrameDecision::Commit;
        }

        if let Some(delta) = choice.get("delta") {
            let has_semantic_delta = has_non_empty_str(delta.get("content"))
                || has_non_empty_str(delta.get("reasoning_content"))
                || has_non_empty_str(delta.get("reasoning"))
                || has_non_empty_str(delta.get("refusal"))
                || delta
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|calls| !calls.is_empty())
                || delta.get("function_call").is_some_and(|v| !v.is_null());
            if has_semantic_delta {
                return FrameDecision::Commit;
            }
        }
    }

    FrameDecision::Preamble
}

fn has_non_empty_str(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|s| !s.is_empty())
}

fn next_line(buf: &[u8], pos: usize) -> Option<(usize, usize)> {
    for (idx, &byte) in buf[pos..].iter().enumerate() {
        if byte == b'\n' {
            let abs = pos + idx;
            let line_end = if abs > pos && buf[abs - 1] == b'\r' {
                abs - 1
            } else {
                abs
            };
            return Some((line_end, abs + 1));
        }
    }
    None
}

fn extract_complete_sse_frames(buf: &[u8], parsed_offset: &mut usize) -> Vec<ParsedFrame> {
    let mut frames = Vec::new();
    let mut frame_start = *parsed_offset;
    let mut cursor = frame_start;
    let mut has_lines = false;

    while let Some((line_end, next_pos)) = next_line(buf, cursor) {
        if line_end == cursor {
            if has_lines {
                if let Some(frame) = parse_sse_frame(&buf[frame_start..cursor]) {
                    frames.push(frame);
                }
                *parsed_offset = next_pos;
                frame_start = next_pos;
                has_lines = false;
            } else {
                *parsed_offset = next_pos;
                frame_start = next_pos;
            }
        } else {
            has_lines = true;
        }
        cursor = next_pos;
    }

    frames
}

fn parse_sse_frame(raw: &[u8]) -> Option<ParsedFrame> {
    let text = String::from_utf8_lossy(raw);
    let mut event: Option<String> = None;
    let mut data_lines: Vec<&str> = Vec::new();

    for line in text.lines() {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = Some(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }

    if data_lines.is_empty() {
        return None;
    }

    Some(ParsedFrame {
        event,
        data: data_lines.join("\n"),
    })
}

#[cfg(test)]
#[path = "precommit_tests.rs"]
mod tests;
