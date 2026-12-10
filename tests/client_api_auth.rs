// SPDX-License-Identifier: AGPL-3.0-or-later
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::middleware;
use axum::routing::{get, post};
use axum::Router;
use serde_json::json;
use tower::ServiceExt;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn build_app_with_state(config: ccr_rust::config::Config) -> (Router, ccr_rust::router::AppState) {
    let state = ccr_rust::router::AppState::from_config(config).unwrap();

    let router = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .route("/v1/models", get(ccr_rust::router::list_models))
        .route("/health", get(|| async { "ok" }))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            ccr_rust::router::require_client_auth,
        ))
        .with_state(state.clone());
    (router, state)
}

fn build_app(config: ccr_rust::config::Config) -> Router {
    build_app_with_state(config).0
}

#[tokio::test]
async fn client_api_key_gates_routes_but_not_health() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_partial_json(json!({"model": "test-model"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "auth-test",
            "object": "chat.completion",
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .expect(2)
        .mount(&upstream)
        .await;

    let config_json = json!({
        "CLIENT_API_KEY": "test-client-key",
        "AUTH_HOST": "127.0.0.1",
        "AUTH_PORT": 3459,
        "Providers": [{
            "name": "mock",
            "api_base_url": upstream.uri(),
            "api_key": "upstream-key",
            "models": ["test-model"]
        }],
        "Router": {"default": "mock,test-model"}
    });
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let health = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    let body = serde_json::to_vec(&json!({
        "model": "mock,test-model",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": "hello"}]
    }))
    .unwrap();

    let unauthorized = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let bearer = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("content-type", "application/json")
                .header("authorization", "Bearer test-client-key")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bearer.status(), StatusCode::OK);

    let anthropic_key = app
        .oneshot(
            Request::post("/v1/messages")
                .header("content-type", "application/json")
                .header("x-api-key", "test-client-key")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anthropic_key.status(), StatusCode::OK);

    upstream.verify().await;
}

#[tokio::test]
async fn require_client_auth_fails_closed_when_client_api_key_is_none() {
    let config_json = json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "upstream-key",
            "models": ["test-model"]
        }],
        "Router": {"default": "mock,test-model"}
    });
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    assert!(config.client_api_key().is_none());
    let app = build_app(config);

    let health = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    let unauth_models = app
        .clone()
        .oneshot(Request::get("/v1/models").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauth_models.status(), StatusCode::UNAUTHORIZED);

    let bearer_models = app
        .clone()
        .oneshot(
            Request::get("/v1/models")
                .header("authorization", "Bearer any-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bearer_models.status(), StatusCode::UNAUTHORIZED);

    let x_api_key_messages = app
        .oneshot(
            Request::post("/v1/messages")
                .header("content-type", "application/json")
                .header("x-api-key", "any-key")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "mock,test-model",
                        "max_tokens": 16,
                        "messages": [{"role": "user", "content": "hi"}]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(x_api_key_messages.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn policy_swap_rotates_client_api_key_and_routes_live_without_rebuilding_router() {
    let upstream_a = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_partial_json(json!({"model": "model-a"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "swap-a",
            "object": "chat.completion",
            "created": 1234567890,
            "model": "model-a",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "from-a"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .expect(1)
        .mount(&upstream_a)
        .await;

    let upstream_b = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_partial_json(json!({"model": "model-b"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "swap-b",
            "object": "chat.completion",
            "created": 1234567890,
            "model": "model-b",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "from-b"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .expect(1)
        .mount(&upstream_b)
        .await;

    let directory = tempfile::tempdir().unwrap();
    let config_a_path = directory.path().join("config-a.json");
    std::fs::write(
        &config_a_path,
        serde_json::to_vec(&json!({
            "CLIENT_API_KEY": "key-a",
            "AUTH_HOST": "127.0.0.1",
            "AUTH_PORT": 3459,
            "Providers": [{
                "name": "mock-a",
                "api_base_url": upstream_a.uri(),
                "api_key": "upstream-a",
                "models": ["model-a"]
            }],
            "Router": {"default": "mock-a,model-a"}
        }))
        .unwrap(),
    )
    .unwrap();
    let config_a = ccr_rust::config::Config::from_file(config_a_path.to_str().unwrap()).unwrap();
    let (app, state) = build_app_with_state(config_a);

    let body = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": "hello"}]
    }))
    .unwrap();

    let first_resp = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("content-type", "application/json")
                .header("authorization", "Bearer key-a")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first_resp.status(), StatusCode::OK);
    let first_bytes = axum::body::to_bytes(first_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let first_json: serde_json::Value = serde_json::from_slice(&first_bytes).unwrap();
    assert_eq!(first_json["content"][0]["text"], "from-a");

    let config_b_path = directory.path().join("config-b.json");
    std::fs::write(
        &config_b_path,
        serde_json::to_vec(&json!({
            "CLIENT_API_KEY": "key-b",
            "AUTH_HOST": "127.0.0.1",
            "AUTH_PORT": 3459,
            "Providers": [{
                "name": "mock-b",
                "api_base_url": upstream_b.uri(),
                "api_key": "upstream-b",
                "models": ["model-b"]
            }],
            "Router": {"default": "mock-b,model-b"}
        }))
        .unwrap(),
    )
    .unwrap();
    let config_b = ccr_rust::config::Config::from_file(config_b_path.to_str().unwrap()).unwrap();
    let next_policy = ccr_rust::config::RuntimePolicy::from_config(config_b).unwrap();
    state.policy.store(std::sync::Arc::new(next_policy));

    let stale_key_resp = app
        .clone()
        .oneshot(
            Request::post("/v1/messages")
                .header("content-type", "application/json")
                .header("authorization", "Bearer key-a")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stale_key_resp.status(), StatusCode::UNAUTHORIZED);

    let rotated_resp = app
        .oneshot(
            Request::post("/v1/messages")
                .header("content-type", "application/json")
                .header("authorization", "Bearer key-b")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rotated_resp.status(), StatusCode::OK);
    let rotated_bytes = axum::body::to_bytes(rotated_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let rotated_json: serde_json::Value = serde_json::from_slice(&rotated_bytes).unwrap();
    assert_eq!(rotated_json["content"][0]["text"], "from-b");

    upstream_a.verify().await;
    upstream_b.verify().await;
}
