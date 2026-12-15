// SPDX-License-Identifier: AGPL-3.0-or-later
use super::*;
use axum::body::Body;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;

fn frame(event: Option<&str>, data: &str) -> ParsedFrame {
    ParsedFrame {
        event: event.map(str::to_string),
        data: data.to_string(),
    }
}

#[test]
fn embedded_error_classification_covers_rate_limits_rejections_and_context_window() {
    assert_eq!(
        classify_embedded_error(Some("1302"), "High concurrency rate limit"),
        EmbeddedErrorClass::RateLimited { retry_after: None }
    );
    assert_eq!(
        classify_embedded_error(Some("1305"), "Service temporarily overloaded"),
        EmbeddedErrorClass::RateLimited { retry_after: None }
    );
    assert_eq!(
        classify_embedded_error(Some("1310"), "Weekly/Monthly Limit Exhausted"),
        EmbeddedErrorClass::RateLimited { retry_after: None }
    );
    assert_eq!(
        classify_embedded_error(Some("1113"), "Account quota exhausted"),
        EmbeddedErrorClass::RateLimited { retry_after: None }
    );
    assert_eq!(
        classify_embedded_error(Some("rate_limit_error"), "Too many requests"),
        EmbeddedErrorClass::RateLimited { retry_after: None }
    );
    assert_eq!(
        classify_embedded_error(Some("overloaded_error"), "Overloaded"),
        EmbeddedErrorClass::RateLimited { retry_after: None }
    );
    assert_eq!(
        classify_embedded_error(Some("invalid_request_error"), "malformed tool call"),
        EmbeddedErrorClass::Rejected
    );
    // Context-window errors remain Other so larger-context fallback tiers can serve.
    assert_eq!(
        classify_embedded_error(
            Some("invalid_request_error"),
            "prompt is too long: 200000 tokens > 128000 maximum"
        ),
        EmbeddedErrorClass::Other
    );
    assert_eq!(
        classify_embedded_error(None, "context length exceeded: 429,000 tokens > 200,000"),
        EmbeddedErrorClass::Other
    );
    assert_eq!(
        classify_embedded_error(
            Some("invalid_request_error"),
            "context length exceeded: 429,000 tokens > 200,000"
        ),
        EmbeddedErrorClass::Other
    );
    assert_eq!(
        classify_embedded_error(None, "HTTP 429 rate limit exceeded"),
        EmbeddedErrorClass::RateLimited { retry_after: None }
    );
    assert_eq!(
        classify_embedded_error(None, "HTTP/1.1 429 Too Many Requests"),
        EmbeddedErrorClass::RateLimited { retry_after: None }
    );
    assert_eq!(
        classify_embedded_error(None, "upstream returned HTTP/2 429"),
        EmbeddedErrorClass::RateLimited { retry_after: None }
    );
    assert_eq!(
        classify_embedded_error(None, "upstream returned status 429"),
        EmbeddedErrorClass::RateLimited { retry_after: None }
    );
    assert_eq!(
        classify_embedded_error(None, "error 429: too fast"),
        EmbeddedErrorClass::RateLimited { retry_after: None }
    );
    assert_eq!(
        classify_embedded_error(
            Some("429"),
            "context length exceeded: 429 tokens > model limit"
        ),
        EmbeddedErrorClass::Other
    );
    assert_eq!(
        classify_embedded_error(None, "429 tokens exceeds maximum"),
        EmbeddedErrorClass::Other
    );
    assert_eq!(
        classify_embedded_error(None, "request 14290 failed"),
        EmbeddedErrorClass::Other
    );
    assert_eq!(
        classify_embedded_error(Some("authentication_error"), "Invalid API key"),
        EmbeddedErrorClass::Rejected
    );
    assert_eq!(
        classify_embedded_error(Some("401"), "Unauthorized"),
        EmbeddedErrorClass::Rejected
    );
    assert!(matches!(
        embedded_error_to_try_error(
            "authentication_error",
            "Invalid API key",
            "test-tier",
            "200 body",
            None,
            None
        ),
        TryRequestError::Rejected(401, _)
    ));
    assert_eq!(
        classify_embedded_error(Some("internal_error"), "upstream panic"),
        EmbeddedErrorClass::Other
    );
}

#[test]
fn anthropic_preamble_and_commit_rules() {
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(Some("ping"), r#"{"type":"ping"}"#)
        )
        .unwrap(),
        FrameDecision::Preamble
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("message_start"),
                r#"{"type":"message_start","message":{"id":"m1","content":[]}}"#
            )
        )
        .unwrap(),
        FrameDecision::Preamble
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("message_start"),
                r#"{"type":"message_start","message":{"id":"m1"}}"#
            )
        )
        .unwrap(),
        FrameDecision::Preamble
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_delta"),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":""}}"#
            )
        )
        .unwrap(),
        FrameDecision::Preamble
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#
            )
        )
        .unwrap(),
        FrameDecision::Preamble
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#
            )
        )
        .unwrap(),
        FrameDecision::Preamble
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hi"}}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"bash","input":{}}}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","name":"web_search"}}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"opaque"}}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_delta"),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_delta"),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_delta"),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_delta"),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(Some("vendor_keepalive"), r#"{"type":"vendor_keepalive"}"#)
        )
        .unwrap(),
        FrameDecision::Preamble
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(
                Some("content_block_delta"),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"unknown_delta","x":1}}"#
            )
        )
        .unwrap(),
        FrameDecision::Preamble
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(Some("message_stop"), r#"{"type":"message_stop"}"#)
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert!(matches!(
        classify_frame(
            ProviderProtocol::Anthropic,
            &frame(Some("message_start"), r#"{"type":"message_start""#)
        ),
        Err(TryRequestError::Other(_))
    ));
}

#[test]
fn openai_preamble_and_commit_rules() {
    assert_eq!(
        classify_frame(
            ProviderProtocol::Openai,
            &frame(None, r#"{"id":"1","choices":[]}"#)
        )
        .unwrap(),
        FrameDecision::Preamble
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Openai,
            &frame(
                None,
                r#"{"id":"1","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#
            )
        )
        .unwrap(),
        FrameDecision::Preamble
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Openai,
            &frame(
                None,
                r#"{"id":"1","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#
            )
        )
        .unwrap(),
        FrameDecision::Preamble
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Openai,
            &frame(
                None,
                r#"{"id":"1","choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":null}]}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Openai,
            &frame(
                None,
                r#"{"id":"1","choices":[{"index":0,"delta":{"reasoning_content":"step"},"finish_reason":null}]}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Openai,
            &frame(
                None,
                r#"{"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0}]},"finish_reason":null}]}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(
            ProviderProtocol::Openai,
            &frame(
                None,
                r#"{"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#
            )
        )
        .unwrap(),
        FrameDecision::Commit
    );
    assert_eq!(
        classify_frame(ProviderProtocol::Openai, &frame(None, "[DONE]")).unwrap(),
        FrameDecision::Commit
    );
}

#[test]
fn sse_cursor_parses_crlf_and_lf_incrementally() {
    let mut buf = b"event: ping\r\ndata: {\"type\":\"ping\"}\r\n\r\n".to_vec();
    let mut offset = 0;
    let f1 = extract_complete_sse_frames(&buf, &mut offset);
    assert_eq!(f1.len(), 1);
    assert_eq!(f1[0].event.as_deref(), Some("ping"));
    assert_eq!(offset, buf.len());

    buf.extend_from_slice(b"data: {\"id\":\"1\"}\n");
    let f2 = extract_complete_sse_frames(&buf, &mut offset);
    assert!(f2.is_empty());

    buf.extend_from_slice(b"\n");
    let f3 = extract_complete_sse_frames(&buf, &mut offset);
    assert_eq!(f3.len(), 1);
    assert_eq!(f3[0].data, r#"{"id":"1"}"#);
    assert_eq!(offset, buf.len());
}

#[test]
fn embedded_stream_error_parses_anthropic_and_openai_errors() {
    assert_eq!(
        embedded_stream_error(
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
        ),
        Some(("overloaded_error".to_string(), "Overloaded".to_string()))
    );
    assert_eq!(
        embedded_stream_error(
            r#"{"error":{"code":"1310","message":"Weekly/Monthly Limit Exhausted"}}"#
        ),
        Some((
            "1310".to_string(),
            "Weekly/Monthly Limit Exhausted".to_string()
        ))
    );
    assert_eq!(
        embedded_stream_error(concat!(
            "event: error\n",
            "data: {\"type\":\"error\",\n",
            "data: \"error\":{\"type\":\"rate_limit_error\",\"message\":\"Split rate limit\"}}\n\n",
        )),
        Some((
            "rate_limit_error".to_string(),
            "Split rate limit".to_string()
        ))
    );
}

async fn mock_stream_response(payload: &'static str) -> reqwest::Response {
    if std::net::TcpListener::bind("127.0.0.1:0").is_err() {
        panic!("localhost bind unavailable");
    }
    let app = Router::new().route(
        "/sse",
        get(move || async move {
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from(payload))
                .unwrap()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    reqwest::get(format!("http://{addr}/sse")).await.unwrap()
}

#[tokio::test]
async fn empty_eof_stream_is_rejected() {
    if std::net::TcpListener::bind("127.0.0.1:0").is_err() {
        return;
    }
    let resp = mock_stream_response("").await;
    let tracker = RateLimitTracker::new();
    let err = match peek_until_semantic_commit(
        resp,
        ProviderProtocol::Openai,
        "tier-0",
        "p0,m0",
        &tracker,
        Duration::from_secs(2),
    )
    .await
    {
        Ok(_) => panic!("empty stream must fail pre-commit"),
        Err(e) => e,
    };
    assert!(
        err.to_string()
            .contains("upstream closed empty 200 stream before first event"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn anthropic_preamble_then_error_records_rate_limit_and_fails_precommit() {
    if std::net::TcpListener::bind("127.0.0.1:0").is_err() {
        return;
    }
    let sse = concat!(
        "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m0\",\"content\":[]}}\n\n",
        "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"Rate limit exceeded\"}}\n\n",
    );
    let resp = mock_stream_response(sse).await;
    let tracker = RateLimitTracker::new();
    let err = match peek_until_semantic_commit(
        resp,
        ProviderProtocol::Anthropic,
        "tier-0",
        "p0,m0",
        &tracker,
        Duration::from_secs(2),
    )
    .await
    {
        Ok(_) => panic!("embedded rate limit error must fail pre-commit"),
        Err(e) => e,
    };
    assert!(matches!(err, TryRequestError::RateLimited(_)));
    assert!(tracker.has_backoff("p0,m0"));
}

#[tokio::test]
async fn message_start_plus_message_stop_eof_commits_and_replays() {
    if std::net::TcpListener::bind("127.0.0.1:0").is_err() {
        return;
    }
    let sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m0\",\"content\":[]}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    let resp = mock_stream_response(sse).await;
    let tracker = RateLimitTracker::new();
    let mut stream = peek_until_semantic_commit(
        resp,
        ProviderProtocol::Anthropic,
        "tier-0",
        "p0,m0",
        &tracker,
        Duration::from_secs(2),
    )
    .await
    .expect("message_start + message_stop should commit");
    let mut collected = Vec::new();
    while let Some(chunk) = stream.next().await {
        collected.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(String::from_utf8_lossy(&collected), sse);
}

#[tokio::test]
async fn preamble_only_eof_stream_is_rejected() {
    if std::net::TcpListener::bind("127.0.0.1:0").is_err() {
        return;
    }
    let sse = concat!(
        "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m0\",\"content\":[]}}\n\n",
    );
    let resp = mock_stream_response(sse).await;
    let tracker = RateLimitTracker::new();
    let err = match peek_until_semantic_commit(
        resp,
        ProviderProtocol::Anthropic,
        "tier-0",
        "p0,m0",
        &tracker,
        Duration::from_secs(2),
    )
    .await
    {
        Ok(_) => panic!("preamble-only EOF stream must fail pre-commit"),
        Err(e) => e,
    };
    assert!(matches!(err, TryRequestError::Other(_)));
}

#[tokio::test]
async fn truncated_frame_at_eof_is_rejected() {
    if std::net::TcpListener::bind("127.0.0.1:0").is_err() {
        return;
    }
    let resp = mock_stream_response("data: {\"choices\":[{\"delta\":{\"content\":\"hi").await;
    let tracker = RateLimitTracker::new();
    let err = match peek_until_semantic_commit(
        resp,
        ProviderProtocol::Openai,
        "tier-0",
        "p0,m0",
        &tracker,
        Duration::from_secs(2),
    )
    .await
    {
        Ok(_) => panic!("truncated frame at EOF must fail pre-commit"),
        Err(e) => e,
    };
    assert!(matches!(err, TryRequestError::Other(_)));
}

#[tokio::test]
async fn multiline_data_embedded_error_sse_fails_precommit() {
    if std::net::TcpListener::bind("127.0.0.1:0").is_err() {
        return;
    }
    let sse = concat!(
        "event: error\n",
        "data: {\"type\":\"error\",\n",
        "data: \"error\":{\"type\":\"rate_limit_error\",\"message\":\"Split SSE rate limit\"}}\n\n",
    );
    let resp = mock_stream_response(sse).await;
    let tracker = RateLimitTracker::new();
    let err = match peek_until_semantic_commit(
        resp,
        ProviderProtocol::Anthropic,
        "tier-0",
        "p0,m0",
        &tracker,
        Duration::from_secs(2),
    )
    .await
    {
        Ok(_) => panic!("multiline SSE embedded error must fail pre-commit"),
        Err(e) => e,
    };
    assert!(matches!(err, TryRequestError::RateLimited(_)));
    assert!(tracker.has_backoff("p0,m0"));
}

#[tokio::test]
async fn responses_failed_rate_limit_frame_fails_before_semantic_commit() {
    if std::net::TcpListener::bind("127.0.0.1:0").is_err() {
        return;
    }
    let sse = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r0\",\"status\":\"in_progress\"}}\n\n",
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"r0\",\"status\":\"failed\",\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"too many requests\"},\"output\":[]}}\n\n",
    );
    let resp = mock_stream_response(sse).await;
    let tracker = RateLimitTracker::new();
    let err = match peek_until_semantic_commit(
        resp,
        ProviderProtocol::Responses,
        "tier-0",
        "p0,m0",
        &tracker,
        Duration::from_secs(2),
    )
    .await
    {
        Ok(_) => panic!("response.failed rate limit must fail pre-commit"),
        Err(e) => e,
    };
    assert!(matches!(err, TryRequestError::RateLimited(_)), "{err}");
    assert!(tracker.has_backoff("p0,m0"));
}
