// SPDX-License-Identifier: AGPL-3.0-or-later
//! Discriminating coverage for tier-normalized rate-limit labels, SSE stream
//! terminal telemetry, and base64 image skipping in token estimation.

use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::StreamExt;
use serde_json::json;

use ccr_rust::frontend::FrontendType;
use ccr_rust::metrics::{
    estimate_request_token_components, estimate_request_tokens,
    record_pre_request_tokens_from_components, record_rate_limit_backoff, record_rate_limit_hit,
};
use ccr_rust::ratelimit::RateLimitTracker;
use ccr_rust::router::{
    stream_anthropic_response_with_tracking, stream_response_translated, BoxByteStream,
};
use ccr_rust::sse::StreamVerifyCtx;
use ccr_rust::transformer::TransformerChain;

fn counter_value(metric: &str, labels: &[(&str, &str)]) -> f64 {
    for family in prometheus::gather() {
        if family.name() != metric {
            continue;
        }
        for entry in family.get_metric() {
            let matched = labels.iter().all(|(name, value)| {
                entry
                    .get_label()
                    .iter()
                    .any(|label| label.name() == *name && label.value() == *value)
            });
            if matched {
                return entry.get_counter().value();
            }
        }
    }
    0.0
}

#[test]
fn rate_limit_labels_use_tier_not_route_key() {
    let key = "rate-label-check-zai,glm-5.4";
    let tier = "rate-label-check-zai";
    let hits_before = counter_value("ccr_rate_limit_hits_total", &[("tier", tier)]);
    let backoffs_before = counter_value("ccr_rate_limit_backoffs_total", &[("tier", tier)]);

    record_rate_limit_hit(key);
    record_rate_limit_backoff(key);

    assert_eq!(
        counter_value("ccr_rate_limit_hits_total", &[("tier", tier)]),
        hits_before + 1.0
    );
    assert_eq!(
        counter_value("ccr_rate_limit_backoffs_total", &[("tier", tier)]),
        backoffs_before + 1.0
    );
}

#[test]
fn token_components_skip_base64_image_payloads() {
    let tiny = vec![json!({
        "role": "user",
        "content": [{"type": "text", "text": "describe this"}]
    })];
    let without_image = estimate_request_token_components(&tiny, None, None);
    let make_anthropic = |data: &str| {
        vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "describe this"},
                {"type": "image", "source": {
                    "type": "base64", "media_type": "image/png", "data": data
                }}
            ]
        })]
    };
    let make_openai = |data: &str| {
        vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "describe this"},
                {"type": "image_url", "image_url": {
                    "url": format!("data:image/png;base64,{data}")
                }}
            ]
        })]
    };

    let anthropic_components =
        estimate_request_token_components(&make_anthropic("QUJDREVGR0hJSktMTU5PUQ=="), None, None);
    let anthropic_control = estimate_request_token_components(&make_anthropic("A"), None, None);
    let openai_components =
        estimate_request_token_components(&make_openai("QUJDREVGR0hJSktMTU5PUQ=="), None, None);
    let openai_control = estimate_request_token_components(&make_openai("A"), None, None);
    assert_eq!(anthropic_components, anthropic_control);
    assert_eq!(openai_components, openai_control);
    assert!(anthropic_control.0 > 0);

    let components = (without_image.0, without_image.1, without_image.2);
    assert_eq!(
        record_pre_request_tokens_from_components("token-component-check", components),
        components.0 + components.1 + components.2
    );
    assert_eq!(estimate_request_tokens(&tiny, None, None), components.0);
}

fn context(idle: Duration, tier: &str, frontend: FrontendType) -> StreamVerifyCtx {
    StreamVerifyCtx {
        tier_name: tier.to_string(),
        frontend,
        served_model: "model-v1".to_string(),
        ratelimit_key: "stream-terminal-provider,model-v1".to_string(),
        ratelimit_generation: 0,
        local_estimate: 1,
        ratelimit_tracker: Some(std::sync::Arc::new(RateLimitTracker::new())),
        admission_permit: None,
        rate_limit_info: None,
        stream_start: Instant::now(),
        stream_idle_timeout: idle,
        pricing: None,
        circuit_attempt: None,
    }
}

fn terminal_value(tier: &str, frontend: &str, outcome: &str) -> f64 {
    counter_value(
        "ccr_stream_terminals_total",
        &[("tier", tier), ("frontend", frontend), ("outcome", outcome)],
    )
}

const ANTHROPIC_TIER: &str = "stream-terminal-anthropic";
const OPENAI_TIER: &str = "stream-terminal-openai";

fn text(payload: &str) -> BoxByteStream {
    Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
        Bytes::from(payload.to_owned()),
    )]))
}

async fn drain(response: axum::response::Response) {
    let mut body = response.into_body().into_data_stream();
    while body.next().await.is_some() {}
}

async fn anthropic_stream(stream: BoxByteStream, idle: Duration) -> axum::response::Response {
    stream_anthropic_response_with_tracking(
        stream,
        8,
        context(idle, ANTHROPIC_TIER, FrontendType::ClaudeCode),
        TransformerChain::new(),
    )
    .await
}

async fn openai_stream(stream: BoxByteStream, idle: Duration) -> axum::response::Response {
    stream_response_translated(
        stream,
        8,
        Some(context(idle, OPENAI_TIER, FrontendType::Codex)),
        "model-v1",
        TransformerChain::new(),
    )
    .await
}

async fn drain_terminal(
    tier: &str,
    frontend: &str,
    outcome: &str,
    before: f64,
    resp: axum::response::Response,
) {
    drain(resp).await;
    assert_eq!(terminal_value(tier, frontend, outcome), before + 1.0);
}

#[tokio::test]
async fn anthropic_clean_and_missing_terminals_are_distinguished() {
    let clean_before = terminal_value(ANTHROPIC_TIER, "claude_code", "clean_end");
    let missing_before = terminal_value(ANTHROPIC_TIER, "claude_code", "missing_terminal");
    let clean_payload = concat!(
        "data: {\"type\":\"message_start\"}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let clean = anthropic_stream(text(clean_payload), Duration::from_secs(1)).await;
    drain_terminal(
        ANTHROPIC_TIER,
        "claude_code",
        "clean_end",
        clean_before,
        clean,
    )
    .await;

    let missing = anthropic_stream(
        text("data: {\"type\":\"message_start\"}\n\n"),
        Duration::from_secs(1),
    )
    .await;
    drain_terminal(
        ANTHROPIC_TIER,
        "claude_code",
        "missing_terminal",
        missing_before,
        missing,
    )
    .await;
}

#[tokio::test]
async fn anthropic_transport_error_records_failure_and_terminal() {
    let failure_before = counter_value(
        "ccr_failures_total",
        &[
            ("tier", ANTHROPIC_TIER),
            ("reason", "stream_transport_error"),
        ],
    );
    let transport_before = terminal_value(ANTHROPIC_TIER, "claude_code", "stream_transport_error");
    let connect_error = reqwest::get("http://127.0.0.1:1/").await.unwrap_err();
    let stream = Box::pin(futures::stream::iter([
        Ok::<Bytes, reqwest::Error>(Bytes::from("data: {\"type\":\"message_start\"}\n\n")),
        Err(connect_error),
    ]));
    let response = anthropic_stream(stream, Duration::from_secs(1)).await;
    drain(response).await;

    assert_eq!(
        counter_value(
            "ccr_failures_total",
            &[
                ("tier", ANTHROPIC_TIER),
                ("reason", "stream_transport_error")
            ],
        ),
        failure_before + 1.0
    );
    assert_eq!(
        terminal_value(ANTHROPIC_TIER, "claude_code", "stream_transport_error"),
        transport_before + 1.0
    );
}

#[tokio::test]
async fn anthropic_idle_timeout_records_terminal() {
    let before = terminal_value(ANTHROPIC_TIER, "claude_code", "stream_idle_timeout");
    let stream = Box::pin(futures::stream::unfold(0, move |state| async move {
        match state {
            0 => Some((Ok::<Bytes, reqwest::Error>(Bytes::from("data: {}\n\n")), 1)),
            _ => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                None
            }
        }
    }));
    let response = anthropic_stream(stream, Duration::from_millis(20)).await;
    drain(response).await;
    assert_eq!(
        terminal_value(ANTHROPIC_TIER, "claude_code", "stream_idle_timeout"),
        before + 1.0
    );
}

#[tokio::test]
async fn openai_transport_error_and_clean_end_record_terminals() {
    let transport_before = terminal_value(ANTHROPIC_TIER, "claude_code", "stream_transport_error");
    let clean_before = terminal_value(OPENAI_TIER, "codex", "clean_end");
    let connect_error = reqwest::get("http://127.0.0.1:1/").await.unwrap_err();
    let transport = Box::pin(futures::stream::iter([
        Ok::<Bytes, reqwest::Error>(Bytes::from(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
        )),
        Err(connect_error),
    ]));
    let response = openai_stream(transport, Duration::from_secs(1)).await;
    drain(response).await;
    assert_eq!(
        terminal_value(ANTHROPIC_TIER, "claude_code", "stream_transport_error"),
        transport_before + 1.0
    );

    let clean = openai_stream(
        text("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
        Duration::from_secs(1),
    )
    .await;
    drain_terminal(OPENAI_TIER, "codex", "clean_end", clean_before, clean).await;
}

#[tokio::test]
async fn anthropic_client_disconnect_records_terminal() {
    let before = terminal_value(ANTHROPIC_TIER, "claude_code", "client_disconnect");
    let stream = Box::pin(futures::stream::unfold(0, move |state| async move {
        match state {
            0 => Some((Ok::<Bytes, reqwest::Error>(Bytes::from("data: {}\n\n")), 1)),
            _ => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                None
            }
        }
    }));
    let response = stream_anthropic_response_with_tracking(
        stream,
        8,
        context(
            Duration::from_secs(1),
            ANTHROPIC_TIER,
            FrontendType::ClaudeCode,
        ),
        TransformerChain::new(),
    )
    .await;
    drop(response);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        terminal_value(ANTHROPIC_TIER, "claude_code", "client_disconnect"),
        before + 1.0
    );
}
