// SPDX-License-Identifier: AGPL-3.0-or-later
//! Integration tests verifying native `/v1/responses` embedded error handling
//! and rate-limit cascade behavior.

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use support::{base_routes, load_config, skip_if_localhost_bind_unavailable};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
mod support;

fn failed_rate_limited_responses_body() -> Value {
    json!({
        "id": "resp_failed_rl",
        "object": "response",
        "created_at": 48,
        "status": "failed",
        "model": "muse-spark-1.1",
        "error": {"code": "rate_limit_exceeded", "message": "too many requests"},
        "output": []
    })
}

fn responses_provider(name: &str, url: &str, model: &str, tier_name: &str) -> Value {
    json!({
        "name": name,
        "api_base_url": url,
        "api_key": "test-key",
        "models": [model],
        "protocol": "responses",
        "tier_name": tier_name
    })
}

fn build_responses_app(config: ccr_rust::config::Config) -> Router {
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    base_routes()
        .route("/v1/responses", post(ccr_rust::router::handle_responses))
        .with_state(state)
}

async fn post_responses(app: Router) -> axum::response::Response {
    let body = serde_json::to_vec(&json!({
        "model": "auto",
        "input": "rate limited envelope probe",
        "stream": false
    }))
    .unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/v1/responses")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    app.oneshot(req).await.unwrap()
}

/// A native Responses `status: "failed"` envelope carrying a rate-limit code
/// inside HTTP 200 must not be preserved as success: it records the 429 and
/// cascades to the next tier.
#[tokio::test]
async fn native_failed_rate_limited_response_cascades_to_fallback() {
    if skip_if_localhost_bind_unavailable(
        "native_failed_rate_limited_response_cascades_to_fallback",
    ) {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(failed_rate_limited_responses_body()),
        )
        .expect(1)
        .mount(&tier0)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp_completed",
            "object": "response",
            "created_at": 47,
            "status": "completed",
            "error": null,
            "model": "muse-spark-1.1",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "served by the fallback tier"}]
            }],
            "usage": {"input_tokens": 9, "output_tokens": 5, "total_tokens": 14}
        })))
        .expect(2)
        .mount(&tier1)
        .await;

    let config = load_config(&json!({
        "Providers": [
            responses_provider("meta-muse", &tier0.uri(), "muse-spark-1.1", "ccr-meta-muse"),
            responses_provider("muse-fallback", &tier1.uri(), "fallback-spark", "ccr-muse-fallback")
        ],
        "Router": {
            "default": "meta-muse,muse-spark-1.1",
            "tiers": ["meta-muse,muse-spark-1.1", "muse-fallback,fallback-spark"],
            "strictTierOrder": true
        },
        "API_TIMEOUT_MS": 5000
    }));
    let app = build_responses_app(config);
    let response = post_responses(app.clone()).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("x-ccr-tier").unwrap(),
        "ccr-muse-fallback",
        "the rate-limited envelope must cascade to the fallback tier"
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["status"], "completed");
    assert_eq!(
        payload["output"][0]["content"][0]["text"],
        "served by the fallback tier"
    );

    // A follow-up request must skip tier0 because the embedded rate-limit
    // triggered tracker backoff rather than recording tier0 as healthy.
    let second = post_responses(app).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(
        second.headers().get("x-ccr-tier").unwrap(),
        "ccr-muse-fallback",
        "backed-off tier0 must be skipped on the follow-up request"
    );
    tier0.verify().await;
    tier1.verify().await;
}

/// When every tier reports a rate-limited failed envelope, the client gets a
/// synthesized 429 instead of an HTTP 200 with a failed tracking body.
#[tokio::test]
async fn native_failed_rate_limited_response_returns_429_when_all_tiers_limited() {
    if skip_if_localhost_bind_unavailable(
        "native_failed_rate_limited_response_returns_429_when_all_tiers_limited",
    ) {
        return;
    }
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(failed_rate_limited_responses_body()),
        )
        .expect(1)
        .mount(&upstream)
        .await;

    let config = load_config(&json!({
        "Providers": [
            responses_provider("meta-muse", &upstream.uri(), "muse-spark-1.1", "ccr-meta-muse")
        ],
        "Router": {
            "default": "meta-muse,muse-spark-1.1",
            "tiers": ["meta-muse,muse-spark-1.1"]
        },
        "API_TIMEOUT_MS": 5000
    }));
    let response = post_responses(build_responses_app(config)).await;
    assert_eq!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "a rate-limited failed envelope must surface as 429, not 200"
    );
    upstream.verify().await;
}
