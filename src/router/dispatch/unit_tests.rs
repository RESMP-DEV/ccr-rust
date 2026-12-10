use super::*;
use crate::config::Provider;
use crate::transformer::Transformer;

#[path = "tests/endpoint_tests.rs"]
mod endpoint_tests;

fn anthropic_provider(auth_header: Option<&str>) -> Provider {
    let mut value = serde_json::json!({
        "name": "test-anthropic",
        "api_base_url": "https://api.example.test/anthropic/v1",
        "api_key": "ak-test",
        "models": ["model-v1"],
        "protocol": "anthropic"
    });
    if let Some(header) = auth_header {
        value["auth_header"] = serde_json::Value::String(header.to_string());
    }
    serde_json::from_value(value).expect("provider config should parse")
}

#[test]
fn anthropic_headers_default_to_x_api_key() {
    let headers = build_anthropic_headers(&anthropic_provider(None)).unwrap();

    assert_eq!(headers.get("x-api-key").unwrap(), "ak-test");
    assert!(headers.get("authorization").is_none());
}

#[test]
fn anthropic_headers_can_use_bearer_authorization() {
    let headers = build_anthropic_headers(&anthropic_provider(Some("authorization"))).unwrap();

    assert_eq!(headers.get("authorization").unwrap(), "Bearer ak-test");
    assert!(headers.get("x-api-key").is_none());
}

#[test]
fn plugin_stage_errors_are_request_fatal() {
    let plugin_error =
        map_transform_error(anyhow::Error::new(crate::transformer::PluginStageError {
            plugin: "redact-pii".to_string(),
            message: "plugin 'redact-pii': request stage timed out".to_string(),
        }));
    assert!(matches!(plugin_error, TryRequestError::PluginRejected(_)));

    let other = map_transform_error(anyhow::anyhow!("serialize failed"));
    assert!(matches!(other, TryRequestError::Other(_)));
}

struct SlowTransformer {
    running: Arc<std::sync::atomic::AtomicBool>,
    started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl Transformer for SlowTransformer {
    fn name(&self) -> &str {
        "slow"
    }

    fn transform_request(&self, request: serde_json::Value) -> anyhow::Result<serde_json::Value> {
        self.running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut guard) = self.started.lock() {
            if let Some(sender) = guard.take() {
                let _ = sender.send(());
            }
        }
        // Block until the test releases the stage, so the assertion below
        // cannot race a fixed sleep on a loaded runner.
        if let Ok(mut guard) = self.release.lock() {
            if let Some(receiver) = guard.take() {
                let _ = receiver.recv();
            }
        }
        self.running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        Ok(request)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn plugin_stage_runs_off_the_async_worker() {
    let running = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let chain = TransformerChain::new().with_transformer(Arc::new(SlowTransformer {
        running: running.clone(),
        started: std::sync::Mutex::new(Some(started_tx)),
        release: std::sync::Mutex::new(Some(release_rx)),
    }));

    let task = tokio::spawn(super::super::encoders::apply_request_chain(
        chain,
        serde_json::json!({"model": "test"}),
    ));
    started_rx
        .await
        .expect("the stage must start on the blocking pool");
    assert!(
        running.load(std::sync::atomic::Ordering::SeqCst),
        "the async worker must be free while the plugin stage blocks"
    );
    release_tx.send(()).unwrap();
    task.await.unwrap().unwrap();
    assert!(!running.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn provider_reasoning_effort_override_is_forced() {
    let provider: Provider = serde_json::from_value(serde_json::json!({
        "name": "upstage",
        "api_base_url": "https://api.upstage.ai/v1",
        "api_key": "up-test",
        "models": ["solar-pro4"],
        "force_reasoning_effort": "max"
    }))
    .unwrap();
    let mut request = serde_json::json!({"reasoning_effort": "low"});

    apply_provider_request_overrides(&provider, &mut request, None).unwrap();

    assert_eq!(request["reasoning_effort"], "max");
}

#[test]
fn provider_reasoning_effort_override_rejects_non_openai_protocol() {
    let provider: Provider = serde_json::from_value(serde_json::json!({
        "name": "test-responses",
        "api_base_url": "https://api.example.test/v1",
        "api_key": "test",
        "models": ["model"],
        "protocol": "responses",
        "force_reasoning_effort": "max"
    }))
    .unwrap();
    let mut request = serde_json::json!({});

    let error = apply_provider_request_overrides(&provider, &mut request, None).unwrap_err();
    assert!(error.to_string().contains("requires protocol 'openai'"));
}

fn upstream_test_provider() -> Provider {
    serde_json::from_value(serde_json::json!({
        "name": "upstream",
        "api_base_url": "https://api.example.test/v1",
        "api_key": "test",
        "models": ["model"]
    }))
    .expect("provider config should parse")
}

fn assert_rejection(status: u16, body: &str) -> u16 {
    let error = provider_upstream_error(
        reqwest::StatusCode::from_u16(status).unwrap(),
        "https://api.example.test/v1/messages",
        body,
        &upstream_test_provider(),
    );
    match error {
        TryRequestError::Rejected(code, _) => code,
        TryRequestError::Other(_) => panic!("expected deterministic rejection"),
        TryRequestError::RateLimited(_) => panic!("expected deterministic rejection"),
        TryRequestError::PluginRejected(_) => panic!("expected deterministic rejection"),
    }
}

fn assert_retryable(status: u16, body: &str) {
    let error = provider_upstream_error(
        reqwest::StatusCode::from_u16(status).unwrap(),
        "https://api.example.test/v1/messages",
        body,
        &upstream_test_provider(),
    );
    assert!(matches!(error, TryRequestError::Other(_)));
}

#[test]
fn deterministic_validation_failures_are_rejected_once() {
    assert_eq!(
        assert_rejection(400, r#"{"error":"invalid tool result"}"#),
        400
    );
    assert_eq!(
        assert_rejection(422, r#"{"error":"thinking is invalid"}"#),
        422
    );
}

#[test]
fn context_window_rejections_remain_steerable() {
    assert_retryable(400, r#"{"error":"prompt is too long"}"#);
    assert_retryable(
        422,
        r#"{"error":"This model has a maximum context length of 100 tokens"}"#,
    );
}

#[test]
fn strata_context_window_rejections_remain_steerable() {
    // The Strata server states the overflow in its own words and never
    // truncates, so the tier must not be treated as a deterministic
    // rejection: a larger-context later tier may serve the request.
    let body = r#"{"error":{"message":"prompt (29786 tokens) + max tokens (4096) exceeds the context (16384); requests are never truncated. Send a smaller max_tokens (at most 0 here), or add \"fit_max_tokens\": true to the model strata-qwen4-35b-a3b-strata.json to shorten it to the room left (#545)"}}"#;
    assert_retryable(400, body);
    assert_retryable(
        400,
        "prompt (4096 tokens) + max tokens (4096) exceeds the context (16384)",
    );
    assert_retryable(400, "requests are never truncated");
    assert_retryable(400, "add \"fit_max_tokens\": true to shorten it");
}

#[test]
fn hostile_reset_timestamp_does_not_panic_dispatch() {
    assert_eq!(reset_at_from_unix_timestamp(u64::MAX), None);
}

#[test]
fn debug_capture_headers_are_bounded_and_redacted() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_static("Bearer secret"),
    );
    headers.insert(
        reqwest::header::HeaderName::from_static("x-api-key"),
        reqwest::header::HeaderValue::from_static("also-secret"),
    );
    headers.insert(
        reqwest::header::HeaderName::from_static("x-request-id"),
        reqwest::header::HeaderValue::from_static("request-123"),
    );

    let captured = sanitized_capture_headers(&headers);

    assert_eq!(captured["authorization"], "[REDACTED]");
    assert_eq!(captured["x-api-key"], "[REDACTED]");
    assert_eq!(captured["x-request-id"], "request-123");
}

#[test]
fn openai_success_envelope_is_unwrapped() {
    let body = bytes::Bytes::from(
        serde_json::to_vec(&serde_json::json!({
            "success": true,
            "data": {
                "id": "chatcmpl-wrapped",
                "choices": [{"message": {"role": "assistant", "content": "ok"}}]
            }
        }))
        .unwrap(),
    );

    let normalized = normalize_openai_response_body(body);
    let payload: serde_json::Value = serde_json::from_slice(&normalized).unwrap();

    assert_eq!(payload["id"], "chatcmpl-wrapped");
    assert!(payload.get("success").is_none());
    assert_eq!(payload["choices"][0]["message"]["content"], "ok");
}

#[test]
fn unrelated_success_envelope_is_preserved() {
    let body = bytes::Bytes::from_static(br#"{"success":true,"data":{"value":1}}"#);

    assert_eq!(normalize_openai_response_body(body.clone()), body);
}

#[test]
fn every_non_null_error_value_is_an_embedded_error() {
    for body in [
        br#"{"error":"rate limited","output":[]}"#.as_slice(),
        br#"{"error":[],"output":[]}"#.as_slice(),
    ] {
        assert!(check_body_for_embedded_error(body, "test-tier").is_err());
        assert!(embedded_stream_error(std::str::from_utf8(body).unwrap()).is_some());
    }
    let null_error = br#"{"error":null,"output":[]}"#;
    assert!(check_body_for_embedded_error(null_error, "test-tier").is_ok());
    assert!(embedded_stream_error(std::str::from_utf8(null_error).unwrap()).is_none());
}

#[test]
fn responses_success_and_error_envelopes_are_unwrapped() {
    for body in [
        bytes::Bytes::from_static(br#"{"success":true,"data":{"id":"resp_1","output":[]}}"#),
        bytes::Bytes::from_static(
            br#"{"success":true,"data":{"error":{"message":"bad request"}}}"#,
        ),
        bytes::Bytes::from_static(br#"{"success":true,"data":{"error":"rate limited"}}"#),
    ] {
        let normalized = normalize_openai_response_body(body);
        let payload: serde_json::Value = serde_json::from_slice(&normalized).unwrap();
        assert!(payload.get("success").is_none());
        assert!(payload.get("output").is_some() || payload.get("error").is_some());
    }
}
