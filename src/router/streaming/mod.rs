// SPDX-License-Identifier: AGPL-3.0-or-later
use anthropic::emit_anthropic_sse_events;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::types::*;

use crate::metrics::record_stream_backpressure;
use crate::sse::{SseFrameDecoder, StreamCompletionHook};
use bytes::Bytes;

mod anthropic;
mod openai_translated;

pub use anthropic::stream_anthropic_response_with_tracking;
pub use openai_translated::stream_response_translated;

#[cfg(test)]
mod reasoning_tests;
#[cfg(test)]
mod tests;

async fn send_stream_timeout_error(
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    tier_name: &str,
    idle_timeout: std::time::Duration,
) {
    let message = format!(
        "CCR stream idle timeout on {} after {}ms",
        tier_name,
        idle_timeout.as_millis()
    );
    let payload = serde_json::json!({
        "type": "error",
        "error": {
            "type": "timeout_error",
            "message": message
        }
    });
    let sse_data = format!("event: error\ndata: {}\n\n", payload);
    let _ = tx.send(Ok(Bytes::from(sse_data))).await;
}

/// A boxed byte stream that both streaming handlers accept.
pub type BoxByteStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

/// The state every SSE streaming pump shares.
///
/// Both streaming handlers run the same select loop, so the idle window, the
/// route outcome, and the deferred stream completion live here once instead
/// of being copied into each protocol handler.
pub(super) struct SsePump {
    /// The SSE frame decoder; the pump drains it on every exit path.
    pub decoder: SseFrameDecoder,
    /// Maximum idle time between useful frames.
    pub idle_timeout: std::time::Duration,
    /// The instant the current idle window closes.
    pub idle_deadline: tokio::time::Instant,
    /// False once the upstream or the client broke the stream.
    pub upstream_completed_cleanly: bool,
    /// The deferred stream completion, settled when the stream ends.
    pub completion: Option<StreamCompletionHook>,
    /// True when the stream ended on the idle timeout.
    pub ended_with_timeout: bool,
    /// Bounded terminal classification recorded in `record_stream_terminal`.
    pub terminal_outcome: &'static str,
}

impl SsePump {
    /// Build a pump with a fresh decoder and a fresh idle window.
    pub(super) fn new(
        idle_timeout: std::time::Duration,
        completion: Option<StreamCompletionHook>,
    ) -> Self {
        Self {
            decoder: SseFrameDecoder::new(),
            idle_timeout,
            idle_deadline: tokio::time::Instant::now() + idle_timeout,
            upstream_completed_cleanly: true,
            completion,
            ended_with_timeout: false,
            terminal_outcome: "missing_terminal",
        }
    }
}

/// Send one SSE payload, tracking backpressure and the route outcome.
///
/// Returns false when the client is gone: the caller stops emitting frames
/// and the route is not recorded as a clean success.
pub(super) async fn send_sse_payload(
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    payload: Bytes,
    pump: &mut SsePump,
) -> bool {
    send_sse_payload_with_backpressure(tx, payload, pump, true).await
}

/// Send one SSE payload without recording stream backpressure.
///
/// Used for passthrough frames, which historically went out through a bare
/// `tx.send(...)` and never counted toward the backpressure metric.
pub(super) async fn send_sse_payload_passthrough(
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    payload: Bytes,
    pump: &mut SsePump,
) -> bool {
    send_sse_payload_with_backpressure(tx, payload, pump, false).await
}

async fn send_sse_payload_with_backpressure(
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    payload: Bytes,
    pump: &mut SsePump,
    record_backpressure: bool,
) -> bool {
    if record_backpressure && tx.capacity() == 0 {
        record_stream_backpressure();
    }
    if tx.send(Ok(payload)).await.is_err() {
        pump.upstream_completed_cleanly = false;
        pump.terminal_outcome = "client_disconnect";
        pump.completion = None;
        return false;
    }
    true
}

/// Run the shared SSE pump.
///
/// The pump owns the select loop every streaming handler runs: the idle
/// timeout, the upstream read, the client disconnect, and the decoder drain
/// that recovers a newline-terminated tail. The caller supplies the
/// per-protocol frame handling in `handle_frame`.
///
/// `continue` and `break` inside the `handle_frame` block apply to the
/// innermost enclosing loop, which is not always the frame loop: a `continue`
/// or `break` written inside a nested `for` loop within the block exits that
/// inner loop, not the outer pump loop. Callers that need to leave the whole
/// pump must do so through the helper calls (for example, a failed
/// `send_sse_payload` returning `false`).
///
/// The caller must have `futures::StreamExt` in scope, because the macro
/// calls `$stream.next()`.
///
/// The `handle_frame` block must reference the caller-supplied `frame` and
/// `forwarded` identifiers; the macro binds them around each decoded frame.
macro_rules! pump_sse_stream {
    (
        pump: $pump:ident,
        stream: $stream:ident,
        tx: $tx:ident,
        tier_name: $tier_name:ident,
        frame: $frame:ident,
        forwarded: $forwarded:ident,
        disconnect_log: $disconnect_log:expr,
        on_transport_error: $on_transport_error:block,
        after_transport_error: $after_transport_error:block,
        handle_frame: $handle_frame:block $(,)?
    ) => {{
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until($pump.idle_deadline) => {
                    tracing::warn!(
                        tier = %$tier_name,
                        idle_timeout_ms = $pump.idle_timeout.as_millis(),
                        "CCR stream idle timeout"
                    );
                    crate::metrics::record_failure(&$tier_name, "stream_idle_timeout");
                    $pump.upstream_completed_cleanly = false;
                    $pump.ended_with_timeout = true;
                    $pump.terminal_outcome = "stream_idle_timeout";
                    break;
                }
                chunk = $stream.next() => {
                    let Some(chunk) = chunk else {
                        break;
                    };
                    match chunk {
                        Ok(bytes) => {
                            let mut $forwarded = false;
                            for $frame in $pump.decoder.push(&bytes) {
                                $handle_frame
                            }
                            if $forwarded {
                                $pump.idle_deadline = tokio::time::Instant::now() + $pump.idle_timeout;
                            }
                        }
                        Err(e) => {
                            $pump.upstream_completed_cleanly = false;
                            $pump.terminal_outcome = "stream_transport_error";
                            crate::metrics::record_failure(&$tier_name, "stream_transport_error");
                            if let Some(c) = $pump.completion.take() {
                                c.finish(false);
                            }
                            // Recover the pending final frame before the
                            // transport error reaches the client, so a
                            // newline-terminated tail is not dropped.
                            let mut $forwarded;
                            for $frame in $pump.decoder.finish() {
                                $handle_frame
                                let _ = $forwarded;
                            }
                            $on_transport_error
                            let _ = $tx.send(Err(std::io::Error::other(e.to_string()))).await;
                            $after_transport_error
                            break;
                        }
                    }
                }
                _ = $tx.closed() => {
                    tracing::debug!($disconnect_log);
                    $pump.upstream_completed_cleanly = false;
                    $pump.terminal_outcome = "client_disconnect";
                    $pump.completion = None;
                    break;
                }
            }
        }

        // Every end-of-stream branch flushes the decoder: `push` only emits
        // blank-line-terminated frames, so a newline-terminated tail is
        // recovered here instead of being dropped.
        let mut $forwarded;
        for $frame in $pump.decoder.finish() {
            $handle_frame
            let _ = $forwarded;
        }
    }};
}
pub(super) use pump_sse_stream;

/// Wrap a non-streaming Anthropic JSON response as pseudo-SSE.
///
/// Used when `forceNonStreaming` is true but the client requested `stream: true`.
/// Reads the response body, parses it as an `AnthropicResponse`, and re-emits it
/// as SSE events that Claude CLI can parse. Falls through to the original response
/// if parsing fails.
pub(super) async fn wrap_json_response_as_sse(
    response: Response,
    include_unsigned_reasoning: bool,
) -> Response {
    let (mut parts, body) = response.into_parts();

    // Only wrap successful JSON responses
    if parts.status != StatusCode::OK {
        return Response::from_parts(parts, body);
    }

    let bytes = match axum::body::to_bytes(body, 10 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to read response body",
            )
                .into_response();
        }
    };

    // Try to parse as AnthropicResponse
    if let Ok(anthropic_resp) = serde_json::from_slice::<AnthropicResponse>(&bytes) {
        let sse_events = emit_anthropic_sse_events(&anthropic_resp, include_unsigned_reasoning);
        let sse_body = sse_events.join("");
        apply_sse_headers(&mut parts);
        Response::from_parts(parts, Body::from(sse_body))
    } else {
        // Can't parse as Anthropic — return original response unchanged
        Response::from_parts(parts, Body::from(bytes))
    }
}

/// Apply the SSE response headers every streaming adapter emits.
///
/// The stale entity and length headers of the upstream response are dropped
/// so the client reads the SSE body it is actually sent.
pub(super) fn apply_sse_headers(parts: &mut axum::http::response::Parts) {
    parts.headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/event-stream"),
    );
    parts.headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    parts.headers.remove(axum::http::header::CONTENT_ENCODING);
    parts.headers.remove(axum::http::header::TRANSFER_ENCODING);
    parts.headers.remove(axum::http::header::ETAG);
    parts.headers.remove(axum::http::header::LAST_MODIFIED);
}
