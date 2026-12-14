use axum::body::Body;
use axum::http::Request;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

/// A one-provider config pointing at `base_url`; `protocol` is written only when
/// it is not the default, so the file reads like a hand-written one.
pub(crate) fn make_test_config(protocol: &str, base_url: &str) -> String {
    let mut provider = json!({
        "name": "mock",
        "api_base_url": base_url,
        "api_key": "test-key",
        "models": ["test-model"]
    });
    if protocol != "openai" {
        provider["protocol"] = json!(protocol);
    }
    let config = json!({
        "Providers": [provider],
        "Router": {
            "default": "mock,test-model"
        },
        "API_TIMEOUT_MS": 5000
    });

    serde_json::to_string_pretty(&config).unwrap()
}

/// The routes every OpenAI-compatible surface of the router exposes, before
/// state is attached, so a test can add its own route and then attach state.
pub(crate) fn base_routes() -> Router<ccr_rust::router::AppState> {
    Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .route(
            "/v1/chat/completions",
            post(ccr_rust::router::handle_chat_completions),
        )
        .route("/v1/models", get(ccr_rust::router::list_models))
}

pub(crate) fn build_app(config: ccr_rust::config::Config) -> Router {
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    base_routes().with_state(state)
}

pub(crate) fn codex_stream_request_body() -> Value {
    json!({
        "model": "mock,test-model",
        "messages": [
            {"role": "user", "content": "Stream please"}
        ],
        "max_tokens": 100,
        "stream": true
    })
}

pub(crate) fn parse_sse_data_frames(payload: &str) -> Vec<String> {
    let normalized = payload.replace("\r\n", "\n");
    normalized
        .split("\n\n")
        .filter_map(|frame| {
            if frame.trim().is_empty() {
                return None;
            }

            let mut data_lines = Vec::new();
            for line in frame.lines() {
                if let Some(rest) = line.strip_prefix("data:") {
                    data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
                }
            }

            if data_lines.is_empty() {
                None
            } else {
                Some(data_lines.join("\n"))
            }
        })
        .collect()
}

pub(crate) async fn make_codex_stream_request(app: &Router) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("user-agent", "codex-cli/1.0.0")
                .body(Body::from(
                    serde_json::to_vec(&codex_stream_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
}
