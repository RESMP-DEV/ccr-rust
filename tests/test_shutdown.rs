// SPDX-License-Identifier: AGPL-3.0-or-later
//! Graceful shutdown drain tests (ORACLE-CLI-04).
//!
//! A shutdown signal must let an in-flight request finish and deliver its
//! complete response before the listener exits; after the drain the listener
//! must refuse new connections instead of silently accepting work it cannot
//! serve.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::routing::post;
use axum::Router;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::sync::Notify;

mod support;
use support::{
    skip_if_localhost_bind_unavailable, spawn_blocking_upstream, start_gated_openai_sse_server,
};

fn app_for(upstream: &str) -> Router {
    let config = support::load_config(&json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": upstream,
            "api_key": "test-key",
            "models": ["m"]
        }],
        "Router": {"default": "mock,m"},
        "API_TIMEOUT_MS": 5000
    }));
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    Router::new()
        .route(
            "/v1/chat/completions",
            post(ccr_rust::router::handle_chat_completions),
        )
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state)
}

/// Serve `app` with a graceful-shutdown future armed by the returned sender.
async fn serve_until_shutdown(
    app: Router,
) -> (
    String,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });
    (format!("http://{addr}"), shutdown_tx, server)
}

async fn assert_new_connection_refused(base: &str) {
    let refused = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({"model": "mock,m", "messages": []}))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect_err("listener accepted a new connection after the graceful shutdown drain");
    assert!(
        refused.is_connect(),
        "post-shutdown request failed for a non-connection reason: {refused}"
    );
}

/// ORACLE-CLI-04: an in-flight non-streaming request finishes cleanly.
#[tokio::test]
async fn oracle_cli_04_graceful_shutdown_drains_in_flight_non_stream_request() {
    if skip_if_localhost_bind_unavailable(
        "oracle_cli_04_graceful_shutdown_drains_in_flight_non_stream_request",
    ) {
        return;
    }
    let (upstream, started, release) = spawn_blocking_upstream().await;
    let (base, shutdown_tx, server) = serve_until_shutdown(app_for(&upstream)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let request_client = client.clone();
    let request_base = base.clone();
    let request = tokio::spawn(async move {
        request_client
            .post(format!("{request_base}/v1/chat/completions"))
            .json(&json!({
                "model": "mock,m",
                "messages": [{"role": "user", "content": "hold this"}],
                "stream": false
            }))
            .timeout(Duration::from_secs(20))
            .send()
            .await
    });

    // The upstream is genuinely holding the request when shutdown arrives.
    tokio::time::timeout(Duration::from_secs(20), started.notified())
        .await
        .expect("upstream never started the in-flight request");
    shutdown_tx.send(()).unwrap();
    release.notify_one();

    let response = tokio::time::timeout(Duration::from_secs(20), request)
        .await
        .expect("drained request did not finish")
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "ok");

    tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("server did not exit after draining the in-flight request")
        .unwrap();
    assert_new_connection_refused(&base).await;
}

/// ORACLE-CLI-04: an in-flight SSE stream is not cut off by shutdown; it
/// delivers its tail and terminal `[DONE]` frame before the server exits.
#[tokio::test]
async fn oracle_cli_04_graceful_shutdown_drains_in_flight_stream() {
    if skip_if_localhost_bind_unavailable("oracle_cli_04_graceful_shutdown_drains_in_flight_stream")
    {
        return;
    }
    let tail_gate = Arc::new(Notify::new());
    let upstream_closed = Arc::new(AtomicBool::new(false));
    let upstream = start_gated_openai_sse_server(
        tail_gate.clone(),
        upstream_closed.clone(),
        "chunk-shutdown",
        "m",
        "stream-head",
        "stream-tail",
    )
    .await;
    let (base, shutdown_tx, server) = serve_until_shutdown(app_for(&upstream)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": "mock,m",
            "messages": [{"role": "user", "content": "stream this"}],
            "stream": true
        }))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );

    let mut stream = response.bytes_stream();
    let mut collected = Vec::new();
    loop {
        let chunk = tokio::time::timeout(Duration::from_secs(20), stream.next())
            .await
            .expect("stream produced no head chunk")
            .expect("stream errored before the head chunk")
            .unwrap();
        collected.push(chunk);
        let bytes = collected.concat();
        let text = String::from_utf8_lossy(&bytes);
        if text.contains("stream-head") {
            break;
        }
    }

    shutdown_tx.send(()).unwrap();
    tail_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(chunk) = stream.next().await {
            collected.push(chunk.unwrap());
        }
    })
    .await
    .expect("drained stream did not finish its tail");
    let text = String::from_utf8(collected.concat()).unwrap();
    assert!(
        text.contains("stream-tail"),
        "drained stream lost its tail: {text}"
    );
    assert!(
        text.contains("data: [DONE]"),
        "drained stream lost [DONE]: {text}"
    );
    assert!(
        upstream_closed.load(Ordering::SeqCst),
        "upstream never observed the released tail"
    );

    tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("server did not exit after draining the in-flight stream")
        .unwrap();
    assert_new_connection_refused(&base).await;
}
