use super::*;
use serde_json::json;

#[test]
fn rejects_non_object_responses_reasoning() {
    let request = json!({
        "model": "auto",
        "input": "Think",
        "reasoning": "high"
    });

    let error = responses_request_to_openai_chat_request(&request).unwrap_err();

    assert_eq!(error, "responses request 'reasoning' must be an object");
}

#[test]
fn drops_null_previous_response_id() {
    let request = json!({
        "model": "auto",
        "input": "Continue",
        "previous_response_id": null
    });

    let converted = responses_request_to_openai_chat_request(&request).unwrap();

    assert!(converted.get("previous_response_id").is_none());
}

#[test]
fn preserves_parallel_tool_calls_for_chat_translation() {
    let convert = |req| responses_request_to_openai_chat_request(&req).unwrap();
    for enabled in [true, false] {
        let req = json!({"model": "auto", "input": "Use tools", "parallel_tool_calls": enabled});
        assert_eq!(convert(req)["parallel_tool_calls"], enabled);
    }
    let absent = json!({"model": "auto", "input": "Use tools"});
    let null = json!({"model": "auto", "input": "Use tools", "parallel_tool_calls": null});
    assert!(convert(absent).get("parallel_tool_calls").is_none());
    assert!(convert(null).get("parallel_tool_calls").is_none());
}

#[test]
fn continuation_fallback_omits_identity_metadata() {
    let item = json!({
        "type": "mcp_approval_response",
        "approval_request_id": "approval_1",
        "approve": true
    });

    assert_eq!(normalize_continuation_output(&item), "{\"approve\":true}");
}

#[test]
fn input_image_accepts_string_and_object_forms() {
    let content = json!([
        {"type": "input_text", "text": "see:"},
        {"type": "input_image", "image_url": "data:image/png;base64,AAAA"},
        {"type": "input_image", "image_url": {"url": "https://example.test/x.png", "detail": "low"}}
    ]);
    let converted = responses_content_to_openai_content(&content);
    let blocks = converted.as_array().unwrap();
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "image_url");
    assert_eq!(blocks[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    assert_eq!(blocks[2]["type"], "image_url");
    assert_eq!(blocks[2]["image_url"]["url"], "https://example.test/x.png");
}

#[test]
fn input_image_without_url_is_dropped() {
    let content = json!([
        {"type": "input_text", "text": "hi"},
        {"type": "input_image"}
    ]);
    let converted = responses_content_to_openai_content(&content);
    // The surviving single text block collapses to a plain string.
    assert_eq!(converted, json!("hi"));
}

#[test]
fn chat_refusal_serializes_as_responses_refusal_block() {
    let openai = json!({
        "id": "resp_refusal",
        "object": "chat.completion",
        "created": 42,
        "model": "muse",
        "response_status": "incomplete",
        "incomplete_details": {"reason": "content_filter"},
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "refusal": "I cannot help with that."
            },
            "finish_reason": "content_filter"
        }]
    });

    let response = openai_chat_completion_to_responses_json(&openai, None);

    assert_eq!(
        response["output"][0]["content"].as_array().unwrap().len(),
        1
    );
    assert_eq!(response["output"][0]["content"][0]["type"], "refusal");
    assert_eq!(
        response["output"][0]["content"][0]["refusal"],
        "I cannot help with that."
    );
    assert_eq!(response["status"], "incomplete");
    assert_eq!(
        response["incomplete_details"],
        json!({"reason": "content_filter"})
    );
}

#[tokio::test]
async fn stream_adapter_preserves_pre_stream_503_status_body_and_headers() {
    let error_body = serde_json::json!({
        "error": {
            "type": "server_error",
            "message": "all tiers failed",
            "code": "service_unavailable"
        }
    });
    let upstream = Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .header("x-ccr-tier", "mock")
        .body(Body::from(error_body.to_string()))
        .unwrap();

    let adapted = convert_openai_stream_response_to_responses(upstream).await;

    assert_eq!(adapted.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        adapted
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .unwrap(),
        "application/json"
    );
    assert_eq!(adapted.headers().get("x-ccr-tier").unwrap(), "mock");
    let bytes = axum::body::to_bytes(adapted.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body, error_body);
}

#[tokio::test]
async fn stream_adapter_preserves_other_non_200_pre_stream_statuses() {
    let cases = [
        (StatusCode::BAD_GATEWAY, "bad gateway"),
        (StatusCode::GATEWAY_TIMEOUT, "gateway timeout"),
        (StatusCode::BAD_REQUEST, "bad request"),
        (StatusCode::TOO_MANY_REQUESTS, "rate limited"),
    ];
    for (status, message) in cases {
        let error_body = serde_json::json!({"error": {"message": message}});
        let upstream = Response::builder()
            .status(status)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(error_body.to_string()))
            .unwrap();

        let adapted = convert_openai_stream_response_to_responses(upstream).await;

        assert_eq!(
            adapted.status(),
            status,
            "status {status} was not preserved"
        );
        let bytes = axum::body::to_bytes(adapted.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body, error_body,
            "body for status {status} was not preserved"
        );
    }
}
