//! Helpers every integration test crate would otherwise copy.
//!
//! Each test crate compiles this module on its own and uses a subset of it.
#![allow(dead_code)]

mod codex_stream;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, MethodRouter};
use axum::Router;
use bytes::Bytes;
#[allow(unused_imports)]
pub(crate) use codex_stream::{
    base_routes, build_app, make_codex_stream_request, make_test_config, parse_sse_data_frames,
};
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_stream::wrappers::ReceiverStream;
use tower::ServiceExt;

/// POST a JSON body and return status, response headers, and parsed JSON.
pub(crate) async fn send_json_with_headers(
    app: &Router,
    uri: &'static str,
    body: &Value,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let parsed = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, parsed)
}

pub(crate) fn skip_if_localhost_bind_unavailable(test_name: &str) -> bool {
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        return false;
    }
    eprintln!("Skipping {test_name}: cannot bind localhost sockets in this environment");
    true
}

/// Upstream that holds its first request open until released, then answers
/// with a valid OpenAI chat completion. `started` fires when the request is
/// genuinely in flight.
pub(crate) async fn spawn_blocking_upstream() -> (String, Arc<Notify>, Arc<Notify>) {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let handler_started = started.clone();
    let handler_release = release.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let started = handler_started.clone();
            let release = handler_release.clone();
            async move {
                started.notify_one();
                release.notified().await;
                axum::Json(json!({
                    "id": "resp_blocked",
                    "object": "chat.completion",
                    "created": 1,
                    "model": "test-model",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                }))
                .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), started, release)
}

pub(crate) async fn spawn_fixed_upstream(status: u16, body: Value) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let status = axum::http::StatusCode::from_u16(status).expect("valid status code");
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = counter.clone();
            let body = body.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                if status.is_success() {
                    axum::Json(json!({
                        "id": "resp_ok",
                        "object": "chat.completion",
                        "created": 1,
                        "model": "test-model",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": "ok"},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                    }))
                    .into_response()
                } else {
                    (status, axum::Json(body)).into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), hits)
}

pub(crate) async fn spawn_upstream(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

/// A router that serves `method` on `path`, the shape every mock upstream uses.
pub(crate) fn upstream_router(path: &str, method: MethodRouter<()>) -> Router {
    Router::new().route(path, method)
}

/// An SSE response carrying `rx`.
pub(crate) fn sse_response(rx: ReceiverStream<Result<Bytes, std::io::Error>>) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(rx))
        .unwrap()
}

/// Write `config_json` to a temporary file, load it, and build the app with `build`.
pub(crate) fn app_from_config<F>(config_json: &str, build: F) -> Router
where
    F: FnOnce(ccr_rust::config::Config) -> Router,
{
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap();
    build(config)
}

/// Mount a single-hit mock on `path` that answers `body` as an SSE stream.
pub(crate) async fn mount_sse_mock(mock_server: &wiremock::MockServer, path: &str, body: &str) {
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path(path))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_string(body.to_string())
                .insert_header("content-type", "text/event-stream"),
        )
        .expect(1)
        .mount(mock_server)
        .await;
}

/// Load a `Config` from JSON the way the binary does, through a file on disk.
pub(crate) fn load_config(config_json: &Value) -> ccr_rust::config::Config {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, serde_json::to_vec(config_json).unwrap()).unwrap();
    ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap()
}

/// Load a `Config` from a serialized JSON document, the shape `make_test_config`
/// returns.
pub(crate) fn load_config_str(config_json: &str) -> ccr_rust::config::Config {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, config_json).unwrap();
    ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap()
}

/// Write a config JSON value to a temporary file and load it, keeping the
/// directory alive for the caller so relative paths inside the config stay
/// valid.
pub(crate) fn write_config(config_json: Value) -> (tempfile::TempDir, ccr_rust::config::Config) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, serde_json::to_string_pretty(&config_json).unwrap()).unwrap();
    let config = ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap();
    (dir, config)
}

/// An app exposing only `POST /v1/messages`, the narrow surface used by
/// routing and usage tests.
pub(crate) fn build_messages_app(config: ccr_rust::config::Config) -> Router {
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state)
}

/// An app exposing the Anthropic and OpenAI surfaces a client can pin
/// (`/v1/messages`, `/v1/chat/completions`, `/v1/responses`).
pub(crate) fn build_responses_app(config: ccr_rust::config::Config) -> Router {
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .route(
            "/v1/chat/completions",
            post(ccr_rust::router::handle_chat_completions),
        )
        .route("/v1/responses", post(ccr_rust::router::handle_responses))
        .with_state(state)
}

/// Fixtures for the worker report reader: files, event offsets, one command event.
pub(crate) mod worker_report {
    use super::*;
    use std::fs;
    use std::path::Path;

    pub(crate) fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    pub(crate) fn event_offsets(trace: &Path, events: &[Value]) -> (Vec<u64>, Vec<u64>) {
        let mut offset = if trace.exists() {
            fs::metadata(trace).unwrap().len()
        } else {
            0
        };
        let mut starts = Vec::new();
        let mut cursors = Vec::new();
        let mut contents = if trace.exists() {
            fs::read_to_string(trace).unwrap()
        } else {
            String::new()
        };
        for event in events {
            let line = serde_json::to_string(event).unwrap();
            starts.push(offset);
            contents.push_str(&line);
            contents.push('\n');
            offset += line.len() as u64 + 1;
            cursors.push(offset);
        }
        write(trace, &contents);
        (starts, cursors)
    }

    pub(crate) fn command_event(id: &str, exit_code: i64, status: &str) -> Value {
        json!({
            "type": "item.completed",
            "item": {
                "type": "command_execution",
                "id": id,
                "status": status,
                "command": "checked saved evidence",
                "exit_code": exit_code,
                "aggregated_output": format!("output from {id}")
            }
        })
    }
}

/// An OpenAI SSE upstream that sends `head` at once and holds `tail` behind a gate.
pub(crate) async fn start_gated_openai_sse_server(
    tail_gate: Arc<Notify>,
    upstream_closed: Arc<AtomicBool>,
    chunk_id: &'static str,
    model: &'static str,
    head: &'static str,
    tail: &'static str,
) -> String {
    let app = upstream_router(
        "/chat/completions",
        post(move || {
            let tail_gate = tail_gate.clone();
            let upstream_closed = upstream_closed.clone();
            async move {
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                tokio::spawn(async move {
                    let first = format!(
                        "data: {}\n\n",
                        json!({
                            "id": chunk_id,
                            "object": "chat.completion.chunk",
                            "created": 1730000000,
                            "model": model,
                            "choices": [{
                                "index": 0,
                                "delta": {"role": "assistant", "content": head},
                                "finish_reason": null
                            }]
                        })
                    );
                    if tx.send(Ok(Bytes::from(first))).await.is_err() {
                        upstream_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                    tokio::select! {
                        _ = tail_gate.notified() => {}
                        _ = tx.closed() => {
                            upstream_closed.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                    let tail = format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        json!({
                            "id": chunk_id,
                            "object": "chat.completion.chunk",
                            "created": 1730000000,
                            "model": model,
                            "choices": [{
                                "index": 0,
                                "delta": {"content": tail},
                                "finish_reason": "stop"
                            }]
                        })
                    );
                    let _ = tx.send(Ok(Bytes::from(tail))).await;
                    upstream_closed.store(true, Ordering::SeqCst);
                });

                sse_response(ReceiverStream::new(rx))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

/// An SSE upstream on `route` that sends `chunks` in order, delaying each by its
/// milliseconds, and holds everything after the first chunk behind `tail_gate`.
pub(crate) async fn start_chunked_sse_server(
    route: &'static str,
    chunks: Vec<(Bytes, u64)>,
    tail_gate: Option<Arc<Notify>>,
) -> String {
    let chunks = std::sync::Arc::new(chunks);
    let app = upstream_router(
        route,
        post({
            let chunks = chunks.clone();
            let tail_gate = tail_gate.clone();
            move || {
                let chunks = chunks.clone();
                let tail_gate = tail_gate.clone();
                async move {
                    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
                    tokio::spawn(async move {
                        for (index, (chunk, delay_ms)) in chunks.iter().enumerate() {
                            if tx.send(Ok(chunk.clone())).await.is_err() {
                                return;
                            }
                            if index == 0 {
                                if let Some(gate) = &tail_gate {
                                    gate.notified().await;
                                }
                            }
                            if *delay_ms > 0 {
                                tokio::time::sleep(std::time::Duration::from_millis(*delay_ms))
                                    .await;
                            }
                        }
                    });

                    sse_response(ReceiverStream::new(rx))
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    format!("http://{}", addr)
}

/// Build the `POST /v1/messages` request used by the tests below.
pub(crate) fn messages_request(body: &Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

/// Post `body` to `uri` on the app in one shot and return the status with the
/// JSON body, or the raw text when the body is not JSON.
pub(crate) async fn send_json(app: &Router, uri: &'static str, body: Value) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"raw_body": String::from_utf8_lossy(&bytes).to_string()}));
    (status, value)
}
