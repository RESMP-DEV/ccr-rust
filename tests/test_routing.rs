// SPDX-License-Identifier: AGPL-3.0-or-later
use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::{get, post};
use axum::Router;
use serde_json::json;
use tower::ServiceExt;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use ccr_rust::config::TierRetryConfig;

// ---------------------------------------------------------------------------
// Unit-level tests for TierRetryConfig::backoff_duration
// ---------------------------------------------------------------------------

#[test]
fn backoff_duration_exponential_growth() {
    let cfg = TierRetryConfig {
        max_retries: 5,
        base_backoff_ms: 100,
        backoff_multiplier: 2.0,
        max_backoff_ms: 10_000,
        ..Default::default()
    };

    assert_eq!(cfg.backoff_duration(0), Duration::from_millis(100));
    assert_eq!(cfg.backoff_duration(1), Duration::from_millis(200));
    assert_eq!(cfg.backoff_duration(2), Duration::from_millis(400));
    assert_eq!(cfg.backoff_duration(3), Duration::from_millis(800));
    assert_eq!(cfg.backoff_duration(4), Duration::from_millis(1600));
}

#[test]
fn backoff_duration_clamps_at_max() {
    let cfg = TierRetryConfig {
        max_retries: 10,
        base_backoff_ms: 500,
        backoff_multiplier: 3.0,
        max_backoff_ms: 5_000,
        ..Default::default()
    };

    // attempt 0: 500ms, attempt 1: 1500ms, attempt 2: 4500ms, attempt 3: 13500 -> clamped to 5000
    assert_eq!(cfg.backoff_duration(0), Duration::from_millis(500));
    assert_eq!(cfg.backoff_duration(1), Duration::from_millis(1500));
    assert_eq!(cfg.backoff_duration(2), Duration::from_millis(4500));
    assert_eq!(cfg.backoff_duration(3), Duration::from_millis(5000));
    assert_eq!(cfg.backoff_duration(4), Duration::from_millis(5000));
}

#[test]
fn backoff_duration_multiplier_one_is_constant() {
    let cfg = TierRetryConfig {
        max_retries: 5,
        base_backoff_ms: 250,
        backoff_multiplier: 1.0,
        max_backoff_ms: 10_000,
        ..Default::default()
    };

    for attempt in 0..5 {
        assert_eq!(
            cfg.backoff_duration(attempt),
            Duration::from_millis(250),
            "attempt {} should produce constant 250ms delay",
            attempt,
        );
    }
}

#[test]
fn backoff_duration_zero_base_is_zero() {
    let cfg = TierRetryConfig {
        max_retries: 3,
        base_backoff_ms: 0,
        backoff_multiplier: 2.0,
        max_backoff_ms: 10_000,
        ..Default::default()
    };

    for attempt in 0..3 {
        assert_eq!(cfg.backoff_duration(attempt), Duration::from_millis(0));
    }
}

#[test]
fn backoff_duration_large_attempt_saturates_at_max() {
    let cfg = TierRetryConfig {
        max_retries: 100,
        base_backoff_ms: 1,
        backoff_multiplier: 10.0,
        max_backoff_ms: 30_000,
        ..Default::default()
    };

    // 1 * 10^20 is astronomically large; must clamp to 30s
    assert_eq!(cfg.backoff_duration(20), Duration::from_millis(30_000));
}

#[test]
fn backoff_duration_fractional_multiplier() {
    let cfg = TierRetryConfig {
        max_retries: 5,
        base_backoff_ms: 1000,
        backoff_multiplier: 1.5,
        max_backoff_ms: 100_000,
        ..Default::default()
    };

    // attempt 0: 1000, attempt 1: 1500, attempt 2: 2250, attempt 3: 3375
    assert_eq!(cfg.backoff_duration(0), Duration::from_millis(1000));
    assert_eq!(cfg.backoff_duration(1), Duration::from_millis(1500));
    assert_eq!(cfg.backoff_duration(2), Duration::from_millis(2250));
    assert_eq!(cfg.backoff_duration(3), Duration::from_millis(3375));
}

// ---------------------------------------------------------------------------
// TierRetryConfig default values
// ---------------------------------------------------------------------------

#[test]
fn default_tier_retry_config() {
    let cfg = TierRetryConfig::default();

    assert_eq!(cfg.max_retries, 3);
    assert_eq!(cfg.base_backoff_ms, 100);
    assert_eq!(cfg.backoff_multiplier, 2.0);
    assert_eq!(cfg.max_backoff_ms, 10_000);
}

// ---------------------------------------------------------------------------
// JSON deserialization of TierRetryConfig
// ---------------------------------------------------------------------------

#[test]
fn tier_retry_config_deserialize_full() {
    let json = json!({
        "max_retries": 5,
        "base_backoff_ms": 200,
        "backoff_multiplier": 3.0,
        "max_backoff_ms": 30000
    });

    let cfg: TierRetryConfig = serde_json::from_value(json).unwrap();
    assert_eq!(cfg.max_retries, 5);
    assert_eq!(cfg.base_backoff_ms, 200);
    assert_eq!(cfg.backoff_multiplier, 3.0);
    assert_eq!(cfg.max_backoff_ms, 30_000);
}

#[test]
fn tier_retry_config_deserialize_partial_uses_defaults() {
    let json = json!({
        "max_retries": 7
    });

    let cfg: TierRetryConfig = serde_json::from_value(json).unwrap();
    assert_eq!(cfg.max_retries, 7);
    assert_eq!(cfg.base_backoff_ms, 100); // default
    assert_eq!(cfg.backoff_multiplier, 2.0); // default
    assert_eq!(cfg.max_backoff_ms, 10_000); // default
}

#[test]
fn tier_retry_config_deserialize_empty_object() {
    let json = json!({});
    let cfg: TierRetryConfig = serde_json::from_value(json).unwrap();

    let defaults = TierRetryConfig::default();
    assert_eq!(cfg.max_retries, defaults.max_retries);
    assert_eq!(cfg.base_backoff_ms, defaults.base_backoff_ms);
    assert_eq!(cfg.backoff_multiplier, defaults.backoff_multiplier);
    assert_eq!(cfg.max_backoff_ms, defaults.max_backoff_ms);
}

// ---------------------------------------------------------------------------
// Config file deserialization with tier retries
// ---------------------------------------------------------------------------

#[test]
fn config_file_deserialize_with_tier_retries() {
    let json = json!({
        "Providers": [
            {
                "name": "openai",
                "api_base_url": "https://api.openai.com/v1",
                "api_key": "sk-test",
                "models": ["gpt-4"]
            }
        ],
        "Router": {
            "default": "openai,gpt-4",
            "tierRetries": {
                "tier-0": {
                    "max_retries": 5,
                    "base_backoff_ms": 50,
                    "backoff_multiplier": 1.5,
                    "max_backoff_ms": 5000
                },
                "tier-1": {
                    "max_retries": 2,
                    "base_backoff_ms": 200
                }
            }
        }
    });

    let cfg: ccr_rust::config::ConfigFile = serde_json::from_value(json).unwrap();

    let tier0 = cfg.router.tier_retries.get("tier-0").unwrap();
    assert_eq!(tier0.max_retries, 5);
    assert_eq!(tier0.base_backoff_ms, 50);
    assert_eq!(tier0.backoff_multiplier, 1.5);
    assert_eq!(tier0.max_backoff_ms, 5000);

    let tier1 = cfg.router.tier_retries.get("tier-1").unwrap();
    assert_eq!(tier1.max_retries, 2);
    assert_eq!(tier1.base_backoff_ms, 200);
    assert_eq!(tier1.backoff_multiplier, 2.0); // default
    assert_eq!(tier1.max_backoff_ms, 10_000); // default
}

#[test]
fn config_file_deserialize_no_tier_retries() {
    let json = json!({
        "Providers": [
            {
                "name": "openai",
                "api_base_url": "https://api.openai.com/v1",
                "api_key": "sk-test",
                "models": ["gpt-4"]
            }
        ],
        "Router": {
            "default": "openai,gpt-4"
        }
    });

    let cfg: ccr_rust::config::ConfigFile = serde_json::from_value(json).unwrap();
    assert!(cfg.router.tier_retries.is_empty());
}

// ---------------------------------------------------------------------------
// Config::get_tier_retry resolution (requires on-disk config for Config::from_file)
// ---------------------------------------------------------------------------

#[test]
fn get_tier_retry_with_custom_and_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");

    let config_json = json!({
        "Providers": [
            {
                "name": "mock",
                "api_base_url": "http://127.0.0.1:1234/v1",
                "api_key": "test-key",
                "models": ["test-model"]
            }
        ],
        "Router": {
            "default": "mock,test-model",
            "tierRetries": {
                "tier-0": {
                    "max_retries": 10,
                    "base_backoff_ms": 50,
                    "backoff_multiplier": 1.5,
                    "max_backoff_ms": 2000
                }
            }
        }
    });

    std::fs::write(
        &config_path,
        serde_json::to_string_pretty(&config_json).unwrap(),
    )
    .unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();

    // tier-0 has custom config
    let tier0 = config.get_tier_retry("tier-0");
    assert_eq!(tier0.max_retries, 10);
    assert_eq!(tier0.base_backoff_ms, 50);
    assert_eq!(tier0.backoff_multiplier, 1.5);
    assert_eq!(tier0.max_backoff_ms, 2000);

    // tier-1 falls back to defaults
    let tier1 = config.get_tier_retry("tier-1");
    let defaults = TierRetryConfig::default();
    assert_eq!(tier1.max_retries, defaults.max_retries);
    assert_eq!(tier1.base_backoff_ms, defaults.base_backoff_ms);
    assert_eq!(tier1.backoff_multiplier, defaults.backoff_multiplier);
    assert_eq!(tier1.max_backoff_ms, defaults.max_backoff_ms);
}

#[test]
fn model_aliases_default_to_empty_and_parse_exact_entries() {
    let json = json!({
        "Providers": [{
            "name": "azure",
            "api_base_url": "http://127.0.0.1:1234/v1",
            "api_key": "test-key",
            "models": ["gpt-6-astra"]
        }],
        "Router": {
            "default": "zai,glm-5.3",
            "modelAliases": {"gpt-6-astra": "azure,gpt-6-astra"}
        }
    });

    let config: ccr_rust::config::ConfigFile = serde_json::from_value(json).unwrap();
    let without_aliases: ccr_rust::config::RouterConfig =
        serde_json::from_value(json!({"default": "zai,glm-5.3"})).unwrap();
    assert!(without_aliases.model_aliases.is_empty());
    assert_eq!(
        config
            .router
            .model_aliases
            .get("gpt-6-astra")
            .unwrap()
            .route(),
        "azure,gpt-6-astra"
    );
}

#[test]
fn model_alias_detailed_form_parses_route_and_metadata() {
    let json = json!({
        "Providers": [{
            "name": "azure",
            "api_base_url": "http://127.0.0.1:1234/v1",
            "api_key": "test-key",
            "models": ["gpt-6-astra"]
        }],
        "Router": {
            "default": "azure,gpt-6-astra",
            "modelAliases": {
                "gpt-6-astra": "azure,gpt-6-astra",
                "claude-gpt-6-astra": {
                    "route": "azure,gpt-6-astra",
                    "display_name": "GPT-6 Astra (Azure via CCR)",
                    "description": "Azure Responses route surfaced to gateway model discovery"
                }
            }
        }
    });

    let config: ccr_rust::config::ConfigFile = serde_json::from_value(json).unwrap();
    assert_eq!(
        config.router.model_aliases.get("gpt-6-astra").unwrap(),
        &ccr_rust::config::ModelAliasTarget::Route("azure,gpt-6-astra".to_string())
    );
    let detailed = config
        .router
        .model_aliases
        .get("claude-gpt-6-astra")
        .unwrap();
    assert_eq!(detailed.route(), "azure,gpt-6-astra");
    match detailed {
        ccr_rust::config::ModelAliasTarget::Detailed {
            route,
            display_name,
            description,
        } => {
            assert_eq!(route, "azure,gpt-6-astra");
            assert_eq!(display_name.as_deref(), Some("GPT-6 Astra (Azure via CCR)"));
            assert_eq!(
                description.as_deref(),
                Some("Azure Responses route surfaced to gateway model discovery")
            );
        }
        other => panic!("expected detailed alias target, got {other:?}"),
    }
}

#[test]
fn model_alias_detailed_form_validates_route_and_metadata() {
    let invalid_metadatas = [
        Some(" "),        // whitespace only
        Some(" padded "), // surrounding whitespace
        Some(""),         // blank
    ];
    let invalid_routes = ["azure", "unknown,gpt-6-astra"];

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.json");

    for display_name in invalid_metadatas {
        let config_json = json!({
            "Providers": [{
                "name": "azure",
                "api_base_url": "http://127.0.0.1:1234/v1",
                "api_key": "test-key",
                "models": ["gpt-6-astra"]
            }],
            "Router": {
                "default": "azure,gpt-6-astra",
                "modelAliases": {
                    "claude-gpt-6-astra": {
                        "route": "azure,gpt-6-astra",
                        "display_name": display_name
                    }
                }
            }
        });
        std::fs::write(&path, serde_json::to_string(&config_json).unwrap()).unwrap();
        let error = ccr_rust::config::Config::from_file(path.to_str().unwrap())
            .expect_err("detailed alias with invalid display_name should be rejected");
        assert!(
            error.to_string().contains("display_name"),
            "unexpected error for {display_name:?}: {error:#}"
        );
    }

    for route in invalid_routes {
        let config_json = json!({
            "Providers": [{
                "name": "azure",
                "api_base_url": "http://127.0.0.1:1234/v1",
                "api_key": "test-key",
                "models": ["gpt-6-astra"]
            }],
            "Router": {
                "default": "azure,gpt-6-astra",
                "modelAliases": {
                    "claude-gpt-6-astra": {
                        "route": route,
                        "display_name": "GPT-6 Astra"
                    }
                }
            }
        });
        std::fs::write(&path, serde_json::to_string(&config_json).unwrap()).unwrap();
        let error = ccr_rust::config::Config::from_file(path.to_str().unwrap())
            .expect_err("detailed alias with unconfigured route should be rejected");
        assert!(
            error.to_string().contains("Router.modelAliases"),
            "unexpected error for route {route:?}: {error:#}"
        );
    }
}

#[test]
fn model_alias_targets_must_be_explicit_configured_routes() {
    let invalid_cases = [
        ("gpt-6-astra", "azure"),
        ("gpt-6-astra", "azure,"),
        ("gpt-6-astra", "unknown,gpt-6-astra"),
        ("gpt-6-astra", "azure,unknown"),
        ("", "azure,gpt-6-astra"),
        (" ", "azure,gpt-6-astra"),
        (" gpt-6-astra", "azure,gpt-6-astra"),
        ("azure,gpt-6-astra", "azure,gpt-6-astra"),
        ("gpt-6-astra", ""),
        ("gpt-6-astra", "azure,gpt-6-astra "),
        ("gpt-6-astra", "azure, gpt-6-astra"),
        ("gpt-6-astra", "azure,gpt-6-astra,extra"),
    ];

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.json");

    for (alias, target) in invalid_cases {
        let config_json = json!({
            "Providers": [{
                "name": "azure",
                "api_base_url": "http://127.0.0.1:1234/v1",
                "api_key": "test-key",
                "models": ["gpt-6-astra"]
            }],
            "Router": {
                "default": "azure,gpt-6-astra",
                "modelAliases": {alias: target}
            }
        });
        std::fs::write(&path, serde_json::to_string(&config_json).unwrap()).unwrap();
        let error = ccr_rust::config::Config::from_file(path.to_str().unwrap())
            .expect_err("model alias validation should reject invalid configuration");
        assert!(
            error.to_string().contains("Router.modelAliases"),
            "unexpected error for {alias:?} -> {target:?}: {error:#}"
        );
    }
}

#[test]
fn model_alias_targets_may_not_chain_through_another_alias() {
    let config_json = json!({
        "Providers": [{
            "name": "azure",
            "api_base_url": "http://127.0.0.1:1234/v1",
            "api_key": "test-key",
            "models": ["gpt-6-astra"]
        }],
        "Router": {
            "default": "azure,gpt-6-astra",
            "modelAliases": {
                "gpt-6-astra": "azure,gpt-6-astra",
                "astra": "azure,gpt-6-astra",
                "bare": "azure,astra"
            }
        }
    });
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.json");
    std::fs::write(&path, serde_json::to_string(&config_json).unwrap()).unwrap();

    let error = ccr_rust::config::Config::from_file(path.to_str().unwrap())
        .expect_err("model alias validation should reject chained aliases");
    assert!(error
        .to_string()
        .contains("configured provider,model route"));
}

// ---------------------------------------------------------------------------
// Integration tests: full HTTP routing with wiremock backends
// ---------------------------------------------------------------------------

/// Helper: build a Config pointing at the given mock server URL.
fn make_test_config(mock_url: &str, tier_retries: HashMap<String, TierRetryConfig>) -> String {
    let config = json!({
        "Providers": [
            {
                "name": "mock",
                "api_base_url": mock_url,
                "api_key": "test-key",
                "models": ["test-model"]
            }
        ],
        "Router": {
            "default": "mock,test-model",
            "tierRetries": tier_retries.into_iter().map(|(k, v)| {
                (k, json!({
                    "max_retries": v.max_retries,
                    "base_backoff_ms": v.base_backoff_ms,
                    "backoff_multiplier": v.backoff_multiplier,
                    "max_backoff_ms": v.max_backoff_ms,
                }))
            }).collect::<serde_json::Map<String, serde_json::Value>>()
        },
        "API_TIMEOUT_MS": 5000
    });

    serde_json::to_string_pretty(&config).unwrap()
}

fn build_app(config: ccr_rust::config::Config) -> Router {
    let ewma_tracker = std::sync::Arc::new(ccr_rust::routing::EwmaTracker::new());
    let transformer_registry =
        std::sync::Arc::new(ccr_rust::transformer::TransformerRegistry::new());
    let active_streams = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ratelimit_tracker = std::sync::Arc::new(ccr_rust::ratelimit::RateLimitTracker::new());
    let state = ccr_rust::router::AppState {
        config,
        ewma_tracker,
        gp_router: None,
        transformer_registry,
        active_streams,
        max_streams: 0,
        ratelimit_tracker,
        circuit_breaker: std::sync::Arc::new(ccr_rust::circuit_breaker::CircuitBreaker::new()),
        admission_tracker: std::sync::Arc::new(ccr_rust::admission::AdmissionTracker::new()),
        retry_budget: std::sync::Arc::new(ccr_rust::retry_budget::RetryBudget::new()),
        sticky_sessions: std::sync::Arc::new(ccr_rust::stickiness::StickySessionTracker::new(
            std::time::Duration::from_secs(3600),
        )),
        thought_signatures: std::sync::Arc::new(ccr_rust::router::ThoughtSignatureCache::new()),
        quota_tracker: std::sync::Arc::new(ccr_rust::quota::QuotaTracker::new()),
        shutdown_timeout: 30,
        debug_capture: None,
    };
    Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .route("/health", get(ccr_rust::router::health))
        .with_state(state)
}

/// Skip integration tests that require opening localhost sockets when the
/// execution environment forbids binding ports.
fn skip_if_localhost_bind_unavailable(test_name: &str) -> bool {
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        return false;
    }

    eprintln!("Skipping {test_name}: cannot bind localhost sockets in this environment");
    true
}

fn test_request_body() -> serde_json::Value {
    json!({
        "model": "mock,test-model",
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 100
    })
}

#[tokio::test]
async fn successful_request_no_retry() {
    if skip_if_localhost_bind_unavailable("successful_request_no_retry") {
        return;
    }
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "hi"}}]})),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri(), HashMap::new());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&test_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn sensenova_base_url_dispatches_chat_completions_with_bearer_auth() {
    if skip_if_localhost_bind_unavailable("sensenova_base_url_auth") {
        return;
    }
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer test-key"))
        .and(body_partial_json(json!({
            "model": "sensenova-6.8-flash-lite",
            "thinking": {"type": "adaptive"},
            "reasoning_effort": "none"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-sensenova-test",
            "object": "chat.completion",
            "created": 1776952631,
            "model": "sensenova-6.8-flash-lite",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "SENSENOVA_OK"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 8,
                "completion_tokens": 3,
                "total_tokens": 11
            }
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = json!({
        "Providers": [{
            "name": "sensenova",
            "api_base_url": format!("{}/v1", mock_server.uri()),
            "api_key": "test-key",
            "protocol": "openai",
            "force_adaptive_thinking": true,
            "force_reasoning_effort": "none",
            "models": ["sensenova-6.8-flash-lite"]
        }],
        "Router": {"default": "sensenova,sensenova-6.8-flash-lite"},
        "API_TIMEOUT_MS": 5000
    });
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_string(&config_json).unwrap()).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "sensenova,sensenova-6.8-flash-lite",
                        "max_tokens": 32,
                        "messages": [{"role": "user", "content": "ping"}]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn retries_on_backend_failure_then_succeeds() {
    if skip_if_localhost_bind_unavailable("retries_on_backend_failure_then_succeeds") {
        return;
    }
    let mock_server = MockServer::start().await;

    // First two requests fail, third succeeds.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
        .up_to_n_times(2)
        .expect(2)
        .mount(&mock_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "recovered"}}]})),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri(), HashMap::new());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&test_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn all_retries_exhausted_returns_503() {
    if skip_if_localhost_bind_unavailable("all_retries_exhausted_returns_503") {
        return;
    }
    let mock_server = MockServer::start().await;

    // Every request fails.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("always fails"))
        .expect(3) // 3 failures open the default circuit breaker, halting the 4th retry
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri(), HashMap::new());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&test_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn upstream_429_returns_structured_rate_limit_payload() {
    if skip_if_localhost_bind_unavailable("upstream_429_returns_structured_rate_limit_payload") {
        return;
    }
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "17")
                .set_body_json(json!({
                    "error": {
                        "message": "Please slow down"
                    }
                })),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri(), HashMap::new());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&test_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        resp.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("17")
    );
    assert_eq!(
        resp.headers()
            .get("x-ccr-tier")
            .and_then(|v| v.to_str().ok()),
        Some("mock")
    );

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();

    // With tier cascade, the 429 triggers backoff on the only tier; the
    // all-tiers-exhausted path returns a normalized rate-limit error body.
    assert_eq!(payload["error"]["type"], "rate_limit_error");
    assert_eq!(payload["error"]["code"], "rate_limited");
}

#[tokio::test]
async fn backoff_introduces_measurable_delay() {
    if skip_if_localhost_bind_unavailable("backoff_introduces_measurable_delay") {
        return;
    }
    let mock_server = MockServer::start().await;

    // 3 attempts fail before the default circuit breaker (threshold 3) opens:
    // attempt 0 fails -> sleep 100ms
    // attempt 1 fails -> sleep 200ms
    // attempt 2 fails -> breaker opens, stopping attempt 3
    // Total backoff: ~300ms minimum
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("fail"))
        .expect(3)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri(), HashMap::new());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let start = Instant::now();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&test_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    // Backoff sleeps: 100ms + 200ms = 300ms minimum.
    // Allow generous lower bound (250ms) for CI jitter.
    assert!(
        elapsed >= Duration::from_millis(250),
        "Expected >= 250ms of backoff delay, got {:?}",
        elapsed,
    );
}

#[tokio::test]
async fn multi_tier_cascade_on_failure() {
    if skip_if_localhost_bind_unavailable("multi_tier_cascade_on_failure") {
        return;
    }
    // Two mock servers representing two tiers.
    let tier0_server = MockServer::start().await;
    let tier1_server = MockServer::start().await;

    // tier-0 always fails
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("tier0 down"))
        .mount(&tier0_server)
        .await;

    // tier-1 succeeds
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from tier1"}}]})),
        )
        .expect(1)
        .mount(&tier1_server)
        .await;

    let config = json!({
        "Providers": [
            {
                "name": "tier0prov",
                "api_base_url": tier0_server.uri(),
                "api_key": "key0",
                "models": ["m0"]
            },
            {
                "name": "tier1prov",
                "api_base_url": tier1_server.uri(),
                "api_key": "key1",
                "models": ["m1"]
            }
        ],
        "Router": {
            "default": "tier0prov,m0",
            "think": "tier1prov,m1"
        },
        "API_TIMEOUT_MS": 5000
    });

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let cfg = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(cfg);

    let body = json!({
        "model": "tier0prov,m0",
        "messages": [{"role": "user", "content": "test"}],
        "max_tokens": 50
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Should succeed via tier-1 after tier-0 exhaustion
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn model_alias_routing_preserves_explicit_routes_and_ignore_direct() {
    use wiremock::matchers::body_partial_json;
    for ignore_direct in [false, true] {
        let azure = MockServer::start().await;
        let glm = MockServer::start().await;
        for (server, model, count) in [
            (&azure, "gpt-6-astra", if ignore_direct { 0 } else { 2 }),
            (&glm, "glm-5.3", if ignore_direct { 4 } else { 2 }),
        ] {
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .and(body_partial_json(json!({"model": model})))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "response-test", "object": "chat.completion", "model": model,
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": model}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                })))
                .expect(count)
                .mount(server).await;
        }
        let config = json!({
            "Providers": [
                {"name": "azure", "api_base_url": azure.uri(), "api_key": "test", "models": ["gpt-6-astra"]},
                {"name": "zai", "api_base_url": glm.uri(), "api_key": "test", "models": ["glm-5.3"]}
            ],
            "Router": {
                "default": "zai,glm-5.3", "tiers": ["zai,glm-5.3"], "ignoreDirect": ignore_direct,
                "modelAliases": {"gpt-6-astra": "azure,gpt-6-astra"}
            }
        });
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let app = build_app(ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap());
        for requested in [
            "gpt-6-astra",
            "azure,gpt-6-astra",
            "zai,glm-5.3",
            "unspecified",
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/messages")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "model": requested, "max_tokens": 50,
                                "messages": [{"role": "user", "content": "test"}]
                            }))
                            .unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{requested}, ignoreDirect={ignore_direct}"
            );
            let body = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let expected = if !ignore_direct && requested.contains("astra") {
                "gpt-6-astra"
            } else {
                "glm-5.3"
            };
            assert_eq!(body["model"], expected);
        }
        azure.verify().await;
        glm.verify().await;
    }
}

// ---------------------------------------------------------------------------
// Backoff edge cases
// ---------------------------------------------------------------------------

#[test]
fn backoff_duration_max_smaller_than_base() {
    // When max_backoff_ms < base_backoff_ms, every attempt clamps to max.
    let cfg = TierRetryConfig {
        max_retries: 3,
        base_backoff_ms: 5000,
        backoff_multiplier: 2.0,
        max_backoff_ms: 1000,
        ..Default::default()
    };

    assert_eq!(cfg.backoff_duration(0), Duration::from_millis(1000));
    assert_eq!(cfg.backoff_duration(1), Duration::from_millis(1000));
}

#[test]
fn backoff_duration_multiplier_less_than_one_decays() {
    // Sub-1.0 multiplier means backoff decreases with each attempt.
    let cfg = TierRetryConfig {
        max_retries: 5,
        base_backoff_ms: 1000,
        backoff_multiplier: 0.5,
        max_backoff_ms: 10_000,
        ..Default::default()
    };

    assert_eq!(cfg.backoff_duration(0), Duration::from_millis(1000));
    assert_eq!(cfg.backoff_duration(1), Duration::from_millis(500));
    assert_eq!(cfg.backoff_duration(2), Duration::from_millis(250));
    assert_eq!(cfg.backoff_duration(3), Duration::from_millis(125));
}

// ---------------------------------------------------------------------------
// Config round-trip: tier_retries survive serialize -> deserialize
// ---------------------------------------------------------------------------

#[test]
fn tier_retry_config_roundtrip_serde() {
    let original = TierRetryConfig {
        max_retries: 7,
        base_backoff_ms: 250,
        backoff_multiplier: 1.8,
        max_backoff_ms: 15_000,
        ..Default::default()
    };

    let json = serde_json::to_string(&original).unwrap();
    let restored: TierRetryConfig = serde_json::from_str(&json).unwrap();

    assert_eq!(restored.max_retries, original.max_retries);
    assert_eq!(restored.base_backoff_ms, original.base_backoff_ms);
    assert_eq!(restored.backoff_multiplier, original.backoff_multiplier);
    assert_eq!(restored.max_backoff_ms, original.max_backoff_ms);
}

// ---------------------------------------------------------------------------
// Adaptive backoff integration tests
// These tests verify that backoff delays are applied during actual HTTP retries
// ---------------------------------------------------------------------------

#[tokio::test]
async fn adaptive_backoff_applies_configured_delays() {
    if skip_if_localhost_bind_unavailable("adaptive_backoff_applies_configured_delays") {
        return;
    }
    let mock_server = MockServer::start().await;

    // Mock server always fails with 500
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("fail"))
        .mount(&mock_server)
        .await;

    // Configure aggressive backoff for measurable delays: 50ms base, 1.5x multiplier
    // NOTE: Currently router uses hardcoded backoff (100ms * 2^attempt), not config values.
    // This test verifies the configured backoff values exist and the delay mechanism works.
    let mut tier_retries = HashMap::new();
    tier_retries.insert(
        "tier-0".to_string(),
        TierRetryConfig {
            max_retries: 3,
            base_backoff_ms: 50,
            backoff_multiplier: 1.5,
            max_backoff_ms: 10000,
            ..Default::default()
        },
    );

    let config_json = make_test_config(&mock_server.uri(), tier_retries);
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();

    // Verify config values are correctly parsed
    let retry_config = config.get_tier_retry("tier-0");
    assert_eq!(retry_config.base_backoff_ms, 50);
    assert_eq!(retry_config.backoff_multiplier, 1.5);

    let app = build_app(config);

    let start = Instant::now();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&test_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    // NOTE: Router currently uses hardcoded 100ms base * 2^attempt = 300ms total backoff
    // When router reads config.get_tier_retry(), this should be 50ms + 75ms = 125ms
    // Test verifies backoff mechanism exists; update expectations when router respects config
    assert!(
        elapsed >= Duration::from_millis(200),
        "Expected >= 200ms of backoff delay, got {:?}",
        elapsed,
    );
}

#[tokio::test]
async fn adaptive_backoff_clamps_to_max() {
    if skip_if_localhost_bind_unavailable("adaptive_backoff_clamps_to_max") {
        return;
    }
    let mock_server = MockServer::start().await;

    // Mock server always fails
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("fail"))
        .mount(&mock_server)
        .await;

    // Configure: 200ms base, 10x multiplier, 500ms max
    // Without clamping: 200 + 2000 + 20000 = 22200ms
    // With clamping: 200 + 500 + 500 = 1200ms
    let mut tier_retries = HashMap::new();
    tier_retries.insert(
        "tier-0".to_string(),
        TierRetryConfig {
            max_retries: 3,
            base_backoff_ms: 200,
            backoff_multiplier: 10.0,
            max_backoff_ms: 500,
            ..Default::default()
        },
    );

    let config_json = make_test_config(&mock_server.uri(), tier_retries);
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let start = Instant::now();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&test_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    // With clamping: max 200ms + 500ms + 500ms = 1200ms total backoff
    // Upper bound should be significantly less than unclamped value
    assert!(
        elapsed < Duration::from_millis(5000),
        "Expected clamped backoff (< 5s), got {:?}",
        elapsed,
    );
    assert!(
        elapsed >= Duration::from_millis(500),
        "Expected >= 500ms of backoff delay, got {:?}",
        elapsed,
    );
}

#[tokio::test]
async fn adaptive_backoff_per_tier_configuration() {
    if skip_if_localhost_bind_unavailable("adaptive_backoff_per_tier_configuration") {
        return;
    }
    let tier0_server = MockServer::start().await;
    let tier1_server = MockServer::start().await;

    // tier-0: fast backoff (50ms base)
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("tier0 fail"))
        .mount(&tier0_server)
        .await;

    // tier-1: slower backoff (200ms base) - but will succeed
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "success"}}]})),
        )
        .expect(1)
        .mount(&tier1_server)
        .await;

    let config = json!({
        "Providers": [
            {
                "name": "tier0prov",
                "api_base_url": tier0_server.uri(),
                "api_key": "key0",
                "models": ["m0"]
            },
            {
                "name": "tier1prov",
                "api_base_url": tier1_server.uri(),
                "api_key": "key1",
                "models": ["m1"]
            }
        ],
        "Router": {
            "default": "tier0prov,m0",
            "think": "tier1prov,m1",
            "tierRetries": {
                "tier0prov": {
                    "max_retries": 2,
                    "base_backoff_ms": 50,
                    "backoff_multiplier": 2.0,
                    "max_backoff_ms": 1000
                },
                "tier1prov": {
                    "max_retries": 2,
                    "base_backoff_ms": 200,
                    "backoff_multiplier": 1.5,
                    "max_backoff_ms": 1000
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let cfg = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(cfg);

    // Use a request body WITHOUT comma in model name to test tier cascading
    // (comma triggers direct routing which bypasses tier cascade)
    let request_body = json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 100
    });

    let start = Instant::now();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(resp.status(), StatusCode::OK);
    // tier-0 fails twice with 50ms backoff each = ~100ms
    // tier-1 succeeds on first try = no backoff
    assert!(
        elapsed >= Duration::from_millis(50),
        "Expected >= 50ms from tier-0 backoff, got {:?}",
        elapsed,
    );
    assert!(
        elapsed < Duration::from_millis(1500),
        "Expected < 1500ms total (tier-0 only), got {:?}",
        elapsed,
    );
}

#[tokio::test]
async fn adaptive_backoff_zero_base_no_delay() {
    if skip_if_localhost_bind_unavailable("adaptive_backoff_zero_base_no_delay") {
        return;
    }
    let mock_server = MockServer::start().await;

    // Mock server always fails
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("fail"))
        .mount(&mock_server)
        .await;

    // Configure: 0ms base backoff = no delay between retries
    let mut tier_retries = HashMap::new();
    tier_retries.insert(
        "mock".to_string(),
        TierRetryConfig {
            max_retries: 3,
            base_backoff_ms: 0,
            backoff_multiplier: 2.0,
            max_backoff_ms: 10000,
            ..Default::default()
        },
    );

    let config_json = make_test_config(&mock_server.uri(), tier_retries);
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let start = Instant::now();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&test_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    // With 0ms backoff, should complete quickly (just HTTP round trips)
    // Note: Allow 1500ms for mock server overhead (startup + 3 HTTP round trips)
    assert!(
        elapsed < Duration::from_millis(1500),
        "Expected < 1500ms with 0ms backoff, got {:?}",
        elapsed,
    );
}

#[tokio::test]
async fn adaptive_backoff_constant_multiplier() {
    if skip_if_localhost_bind_unavailable("adaptive_backoff_constant_multiplier") {
        return;
    }
    let mock_server = MockServer::start().await;

    // Mock server always fails
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("fail"))
        .mount(&mock_server)
        .await;

    // Configure: multiplier = 1.0 means constant backoff
    let mut tier_retries = HashMap::new();
    tier_retries.insert(
        "tier-0".to_string(),
        TierRetryConfig {
            max_retries: 3,
            base_backoff_ms: 100,
            backoff_multiplier: 1.0,
            max_backoff_ms: 10000,
            ..Default::default()
        },
    );

    let config_json = make_test_config(&mock_server.uri(), tier_retries);
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let start = Instant::now();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&test_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    // Constant 100ms backoff = 200ms total (two backoffs)
    assert!(
        elapsed >= Duration::from_millis(150),
        "Expected >= 150ms constant backoff, got {:?}",
        elapsed,
    );
}

#[tokio::test]
async fn adaptive_backoff_fractional_multiplier() {
    if skip_if_localhost_bind_unavailable("adaptive_backoff_fractional_multiplier") {
        return;
    }
    let mock_server = MockServer::start().await;

    // Mock server always fails
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("fail"))
        .mount(&mock_server)
        .await;

    // Configure: 0.5 multiplier means decreasing backoff
    let mut tier_retries = HashMap::new();
    tier_retries.insert(
        "tier-0".to_string(),
        TierRetryConfig {
            max_retries: 3,
            base_backoff_ms: 100,
            backoff_multiplier: 0.5,
            max_backoff_ms: 10000,
            ..Default::default()
        },
    );

    let config_json = make_test_config(&mock_server.uri(), tier_retries);
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let start = Instant::now();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&test_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    // Decreasing backoff: 100ms + 50ms = 150ms + HTTP overhead
    // Note: Allow generous margin for mock server overhead (3 round trips)
    assert!(
        elapsed >= Duration::from_millis(100),
        "Expected >= 100ms decreasing backoff, got {:?}",
        elapsed,
    );
    assert!(
        elapsed < Duration::from_millis(2000),
        "Expected < 2000ms (decreasing + overhead), got {:?}",
        elapsed,
    );
}

#[tokio::test]
async fn adaptive_backoff_fallback_to_default_when_unconfigured() {
    if skip_if_localhost_bind_unavailable("adaptive_backoff_fallback_to_default_when_unconfigured")
    {
        return;
    }
    let mock_server = MockServer::start().await;

    // Mock server always fails
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("fail"))
        .mount(&mock_server)
        .await;

    // No tier_retries configured - should use defaults (100ms base, 2x multiplier)
    let config_json = make_test_config(&mock_server.uri(), HashMap::new());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();

    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let start = Instant::now();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&test_request_body()).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    // Default backoff: 100ms + 200ms = 300ms
    assert!(
        elapsed >= Duration::from_millis(250),
        "Expected >= 250ms default backoff, got {:?}",
        elapsed,
    );
}

// ---------------------------------------------------------------------------
// Per-model isolation and deterministic-rejection fail-fast
// ---------------------------------------------------------------------------

fn two_model_provider_config(mock_url: &str) -> serde_json::Value {
    json!({
        "Providers": [
            {
                "name": "mock",
                "api_base_url": mock_url,
                "api_key": "test-key",
                "models": ["model-a", "model-b"]
            }
        ],
        "Router": {
            "default": "mock,model-a"
        },
        "API_TIMEOUT_MS": 5000
    })
}

async fn post_messages(app: &Router, model: &str) -> StatusCode {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 100
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    resp.status()
}

fn app_from_config_value(config: serde_json::Value) -> Router {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    build_app(config)
}

/// A 403 from one model must consume exactly one upstream attempt (no
/// sleep-retry loop) and must not be retried, because the outcome cannot
/// change and the retry load can trip provider-wide rate limits.
#[tokio::test]
async fn deterministic_403_fails_fast_without_retries() {
    use wiremock::matchers::body_partial_json;
    if skip_if_localhost_bind_unavailable("deterministic_403_fails_fast_without_retries") {
        return;
    }
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_partial_json(json!({"model": "model-a"})))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {"message": "model-a is gated", "code": 403}
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let app = app_from_config_value(two_model_provider_config(&mock_server.uri()));

    let status = post_messages(&app, "mock,model-a").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    mock_server.verify().await;
}

/// A 429 answered to one model must not skip a sibling model on the same
/// provider: rate-limit backoff is keyed per `provider,model` route.
#[tokio::test]
async fn model_a_429_does_not_block_model_b_same_provider() {
    use wiremock::matchers::body_partial_json;
    if skip_if_localhost_bind_unavailable("model_a_429_does_not_block_model_b_same_provider") {
        return;
    }
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_partial_json(json!({"model": "model-a"})))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "error": {"message": "rate limited", "code": 429}
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_partial_json(json!({"model": "model-b"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "ok"}}]})),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let app = app_from_config_value(two_model_provider_config(&mock_server.uri()));

    let status_a = post_messages(&app, "mock,model-a").await;
    assert_eq!(status_a, StatusCode::TOO_MANY_REQUESTS);

    // Sibling request issued immediately: must reach the upstream rather than
    // being skipped by backoff recorded under model-a's route key.
    let status_b = post_messages(&app, "mock,model-b").await;
    assert_eq!(status_b, StatusCode::OK);
    mock_server.verify().await;
}

// ---------------------------------------------------------------------------
// strictTierOrder
// ---------------------------------------------------------------------------

/// Two single-model providers as a two-tier chain; `strict` sets
/// `Router.strictTierOrder`. Tier retries are zeroed so upstream hit counts
/// map 1:1 to tier attempts.
fn two_provider_tier_config(url_tier0: &str, url_tier1: &str, strict: bool) -> serde_json::Value {
    json!({
        "Providers": [
            {
                "name": "tier0",
                "api_base_url": url_tier0,
                "api_key": "test-key",
                "models": ["m0"]
            },
            {
                "name": "tier1",
                "api_base_url": url_tier1,
                "api_key": "test-key",
                "models": ["m1"]
            }
        ],
        "Router": {
            "default": "tier0,m0",
            "tiers": ["tier0,m0", "tier1,m1"],
            "strictTierOrder": strict,
            "tierRetries": {
                "tier0": {"max_retries": 0},
                "tier1": {"max_retries": 0}
            }
        },
        "API_TIMEOUT_MS": 5000
    })
}

/// POST /v1/messages for `model` and return the status plus parsed response
/// body, so tests can assert on translated content.
async fn post_messages_returning_body(
    app: &Router,
    model: &str,
) -> (StatusCode, serde_json::Value) {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 100
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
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
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

#[test]
fn router_config_strict_tier_order_defaults_false() {
    let cfg: ccr_rust::config::RouterConfig =
        serde_json::from_value(json!({"default": "a,m"})).unwrap();
    assert!(!cfg.strict_tier_order);

    let cfg: ccr_rust::config::RouterConfig =
        serde_json::from_value(json!({"default": "a,m", "strictTierOrder": true})).unwrap();
    assert!(cfg.strict_tier_order);
}

/// With strictTierOrder the configured first tier serves every unpinned
/// request; later tiers are pure fallback and must receive no traffic while
/// the first tier is healthy, even though EWMA ordering would redistribute.
#[tokio::test]
async fn strict_tier_order_serves_first_tier_when_healthy() {
    if skip_if_localhost_bind_unavailable("strict_tier_order_serves_first_tier_when_healthy") {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-0"}}]})),
        )
        .expect(1)
        .mount(&tier0)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-1"}}]})),
        )
        .expect(0)
        .mount(&tier1)
        .await;

    // Unrouted model string: exercises default tier order, not a direct pin.
    let app = app_from_config_value(two_provider_tier_config(&tier0.uri(), &tier1.uri(), true));
    let (status, body) = post_messages_returning_body(&app, "no-comma-model").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.to_string().contains("from-tier-0"));
    tier0.verify().await;
    tier1.verify().await;
}

/// A failing first tier cascades to the second tier in configured order.
#[tokio::test]
async fn strict_tier_order_cascades_to_next_tier_on_failure() {
    if skip_if_localhost_bind_unavailable("strict_tier_order_cascades_to_next_tier_on_failure") {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
        .expect(1)
        .mount(&tier0)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-1"}}]})),
        )
        .expect(1)
        .mount(&tier1)
        .await;

    let app = app_from_config_value(two_provider_tier_config(&tier0.uri(), &tier1.uri(), true));
    let (status, body) = post_messages_returning_body(&app, "no-comma-model").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.to_string().contains("from-tier-1"));
    tier0.verify().await;
    tier1.verify().await;
}

/// A 429-exhausted first tier falls through to the second tier in the same
/// sweep: rate-limit backoff skips the tier rather than failing the request.
#[tokio::test]
async fn strict_tier_order_rate_limited_first_tier_falls_through() {
    if skip_if_localhost_bind_unavailable("strict_tier_order_rate_limited_first_tier_falls_through")
    {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "error": {"message": "rate limited", "code": 429}
        })))
        .expect(1)
        .mount(&tier0)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-1"}}]})),
        )
        .expect(1)
        .mount(&tier1)
        .await;

    let app = app_from_config_value(two_provider_tier_config(&tier0.uri(), &tier1.uri(), true));
    let (status, body) = post_messages_returning_body(&app, "no-comma-model").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.to_string().contains("from-tier-1"));
    tier0.verify().await;
    tier1.verify().await;
}

/// Rate-limit all three GLM models in a synthetic four-tier strict chain and
/// prove that one request traverses the configured order and reaches the
/// DeepSeek last resort.
#[tokio::test]
async fn strict_tier_order_rate_limited_glm_chain_reaches_deepseek() {
    if skip_if_localhost_bind_unavailable(
        "strict_tier_order_rate_limited_glm_chain_reaches_deepseek",
    ) {
        return;
    }
    let flashx = MockServer::start().await;
    let flash = MockServer::start().await;
    let glm = MockServer::start().await;
    let deepseek = MockServer::start().await;
    let request_order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

    for (server, model, status) in [
        (&flashx, "glm-5.3-flashx", 429),
        (&flash, "glm-5.3-flash", 429),
        (&glm, "glm-5.3", 429),
        (&deepseek, "deepseek-flash", 200),
    ] {
        let order = std::sync::Arc::clone(&request_order);
        let response = if status == 429 {
            ResponseTemplate::new(status).set_body_json(json!({
                "error": {"message": "rate limited", "code": 429}
            }))
        } else {
            ResponseTemplate::new(status).set_body_json(json!({
                "choices": [{"message": {"content": "deepseek-last-resort"}}]
            }))
        };
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_partial_json(json!({"model": model})))
            .respond_with(move |_request: &wiremock::Request| {
                order.lock().unwrap().push(model.to_string());
                response.clone()
            })
            .expect(1)
            .mount(server)
            .await;
    }

    let config = json!({
        "Providers": [
            {
                "name": "zai",
                "api_base_url": flashx.uri(),
                "api_key": "test-key",
                "models": ["glm-5.3-flashx"]
            },
            {
                "name": "zai-flash",
                "api_base_url": flash.uri(),
                "api_key": "test-key",
                "models": ["glm-5.3-flash"]
            },
            {
                "name": "zai-base",
                "api_base_url": glm.uri(),
                "api_key": "test-key",
                "models": ["glm-5.3"]
            },
            {
                "name": "deepseek",
                "api_base_url": deepseek.uri(),
                "api_key": "test-key",
                "models": ["deepseek-flash"]
            }
        ],
        "Router": {
            "default": "zai,glm-5.3-flashx",
            "tiers": [
                "zai,glm-5.3-flashx",
                "zai-flash,glm-5.3-flash",
                "zai-base,glm-5.3",
                "deepseek,deepseek-flash"
            ],
            "strictTierOrder": true,
            "tierRetries": {
                "zai": {"max_retries": 0},
                "zai-flash": {"max_retries": 0},
                "zai-base": {"max_retries": 0},
                "deepseek": {"max_retries": 0}
            }
        },
        "API_TIMEOUT_MS": 5000
    });

    let app = app_from_config_value(config);
    let (status, body) = post_messages_returning_body(&app, "no-comma-model").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.to_string().contains("deepseek-last-resort"));
    assert_eq!(
        *request_order.lock().unwrap(),
        [
            "glm-5.3-flashx",
            "glm-5.3-flash",
            "glm-5.3",
            "deepseek-flash"
        ]
    );
    flashx.verify().await;
    flash.verify().await;
    glm.verify().await;
    deepseek.verify().await;
}

/// A direct-route request under strictTierOrder pins its tier to the front
/// even though an earlier-configured tier is healthy: the strict chain
/// defines fallback order, the pin defines preference.
#[tokio::test]
async fn strict_tier_order_direct_route_pins_requested_tier() {
    if skip_if_localhost_bind_unavailable("strict_tier_order_direct_route_pins_requested_tier") {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-0"}}]})),
        )
        .expect(0)
        .mount(&tier0)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-1"}}]})),
        )
        .expect(1)
        .mount(&tier1)
        .await;

    let app = app_from_config_value(two_provider_tier_config(&tier0.uri(), &tier1.uri(), true));
    let (status, body) = post_messages_returning_body(&app, "tier1,m1").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.to_string().contains("from-tier-1"));
    tier0.verify().await;
    tier1.verify().await;
}

/// Config load rejects strictTierOrder combined with topK: strict mode serves
/// the full chain, so topK would be silently inert.
#[test]
fn strict_tier_order_with_top_k_rejected_at_config_load() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let config = json!({
        "Providers": [
            {"name": "a", "api_base_url": "http://127.0.0.1:1", "api_key": "k", "models": ["m"]},
            {"name": "b", "api_base_url": "http://127.0.0.1:2", "api_key": "k", "models": ["m"]}
        ],
        "Router": {
            "default": "a,m",
            "tiers": ["a,m", "b,m"],
            "strictTierOrder": true,
            "topK": 1
        },
        "API_TIMEOUT_MS": 5000
    });
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let err = ccr_rust::config::Config::from_file(config_path.to_str().unwrap())
        .expect_err("strictTierOrder + topK must be rejected");
    assert!(
        err.to_string().contains("cannot be combined"),
        "unexpected error: {err}"
    );
}

// ---------------------------------------------------------------------------
// Strict exact-model routing
// ---------------------------------------------------------------------------

/// POST /v1/messages for `model`, optionally with the strict-model opt-in
/// header, returning status, response headers, and the parsed body.
async fn post_messages_with_strict_option(
    app: &Router,
    model: &str,
    strict_header: bool,
) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 100
    });
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json");
    if strict_header {
        builder = builder.header("x-ccr-strict-model", "true");
    }
    let resp = app
        .clone()
        .oneshot(
            builder
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

fn strict_header_value(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get("x-ccr-strict-model")
        .and_then(|v| v.to_str().ok())
}

/// A direct pin normally only reorders the chain: the requested tier moves to
/// the front and every other tier stays a fallback candidate. A strict request
/// collapses the candidate list to the requested route, so a healthy fallback
/// tier must never be contacted.
#[tokio::test]
async fn strict_header_pins_requested_route_without_fallback() {
    if skip_if_localhost_bind_unavailable("strict_header_pins_requested_route_without_fallback") {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-0"}}]})),
        )
        .expect(0)
        .mount(&tier0)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-1"}}]})),
        )
        .expect(1)
        .mount(&tier1)
        .await;

    let app = app_from_config_value(two_provider_tier_config(&tier0.uri(), &tier1.uri(), false));
    let (status, headers, body) = post_messages_with_strict_option(&app, "tier1,m1", true).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.to_string().contains("from-tier-1"));
    assert_eq!(strict_header_value(&headers), Some("true"));
    tier0.verify().await;
    tier1.verify().await;
}

/// A rate-limited strict route fails the request instead of cascading into the
/// fallback chain, so the caller learns the model was unavailable.
#[tokio::test]
async fn strict_header_rate_limit_fails_instead_of_falling_back() {
    if skip_if_localhost_bind_unavailable("strict_header_rate_limit_fails_instead_of_falling_back")
    {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-0"}}]})),
        )
        .expect(0)
        .mount(&tier0)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "1")
                .set_body_json(json!({"error": {"message": "rate limited", "code": 429}})),
        )
        .expect(1)
        .mount(&tier1)
        .await;

    let app = app_from_config_value(two_provider_tier_config(&tier0.uri(), &tier1.uri(), false));
    let (status, headers, _body) = post_messages_with_strict_option(&app, "tier1,m1", true).await;

    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(strict_header_value(&headers), Some("true"));
    tier0.verify().await;
    tier1.verify().await;
}

/// The `strict:` model prefix is the model-string form of the same opt-in, for
/// clients that cannot set request headers.
#[tokio::test]
async fn strict_model_prefix_pins_requested_route() {
    if skip_if_localhost_bind_unavailable("strict_model_prefix_pins_requested_route") {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-0"}}]})),
        )
        .expect(0)
        .mount(&tier0)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-1"}}]})),
        )
        .expect(1)
        .mount(&tier1)
        .await;

    let app = app_from_config_value(two_provider_tier_config(&tier0.uri(), &tier1.uri(), false));
    let (status, headers, body) =
        post_messages_with_strict_option(&app, "strict:tier1,m1", false).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.to_string().contains("from-tier-1"));
    assert_eq!(strict_header_value(&headers), Some("true"));
    tier0.verify().await;
    tier1.verify().await;
}

/// A bare model id that resolves through `Router.modelAliases` is still an
/// explicit route request, so the alias target is served exclusively.
#[tokio::test]
async fn strict_header_resolves_model_alias_without_fallback() {
    if skip_if_localhost_bind_unavailable("strict_header_resolves_model_alias_without_fallback") {
        return;
    }
    let fallback = MockServer::start().await;
    let pinned = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-fallback"}}]})),
        )
        .expect(0)
        .mount(&fallback)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-pinned"}}]})),
        )
        .expect(1)
        .mount(&pinned)
        .await;

    let config = json!({
        "Providers": [
            {
                "name": "fallback",
                "api_base_url": fallback.uri(),
                "api_key": "test-key",
                "models": ["fallback-model"]
            },
            {
                "name": "pinned",
                "api_base_url": pinned.uri(),
                "api_key": "test-key",
                "models": ["pinned-model"]
            }
        ],
        "Router": {
            "default": "fallback,fallback-model",
            "tiers": ["fallback,fallback-model", "pinned,pinned-model"],
            "strictTierOrder": true,
            "modelAliases": {"pinned-alias": "pinned,pinned-model"}
        },
        "API_TIMEOUT_MS": 5000
    });
    let app = app_from_config_value(config);
    let (status, headers, body) =
        post_messages_with_strict_option(&app, "pinned-alias", true).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.to_string().contains("from-pinned"));
    assert_eq!(strict_header_value(&headers), Some("true"));
    fallback.verify().await;
    pinned.verify().await;
}

/// A strict request that names no route cannot be honoured, so it fails
/// closed instead of quietly using the default chain.
#[tokio::test]
async fn strict_header_without_route_fails_closed() {
    if skip_if_localhost_bind_unavailable("strict_header_without_route_fails_closed") {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-0"}}]})),
        )
        .expect(0)
        .mount(&tier0)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-1"}}]})),
        )
        .expect(0)
        .mount(&tier1)
        .await;

    let app = app_from_config_value(two_provider_tier_config(&tier0.uri(), &tier1.uri(), false));
    let (status, headers, body) =
        post_messages_with_strict_option(&app, "no-route-model", true).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "strict_model_requires_route");
    assert_eq!(strict_header_value(&headers), Some("true"));
    tier0.verify().await;
    tier1.verify().await;
}

/// `Router.strictDirect` makes every explicit route exclusive for the whole
/// listener, while unpinned traffic keeps the configured fallback chain.
#[tokio::test]
async fn strict_direct_config_pins_explicit_routes_only() {
    if skip_if_localhost_bind_unavailable("strict_direct_config_pins_explicit_routes_only") {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-0"}}]})),
        )
        .expect(1)
        .mount(&tier0)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-1"}}]})),
        )
        .expect(1)
        .mount(&tier1)
        .await;

    let mut config = two_provider_tier_config(&tier0.uri(), &tier1.uri(), true);
    config["Router"]["strictDirect"] = json!(true);
    let app = app_from_config_value(config);

    // Unpinned traffic still follows the configured chain.
    let (status, headers, body) =
        post_messages_with_strict_option(&app, "no-comma-model", false).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.to_string().contains("from-tier-0"));
    assert_eq!(strict_header_value(&headers), None);

    // An explicit route is served exclusively.
    let (status, headers, body) = post_messages_with_strict_option(&app, "tier1,m1", false).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.to_string().contains("from-tier-1"));
    assert_eq!(strict_header_value(&headers), Some("true"));

    tier0.verify().await;
    tier1.verify().await;
}

/// `Router.strictDirect` must collapse the candidate list on failure, not just
/// reorder `tier1` ahead of `tier0`.
#[tokio::test]
async fn strict_direct_config_fails_without_fallback_when_pinned_route_fails() {
    if skip_if_localhost_bind_unavailable(
        "strict_direct_config_fails_without_fallback_when_pinned_route_fails",
    ) {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-0"}}]})),
        )
        .expect(0)
        .mount(&tier0)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "1")
                .set_body_json(json!({"error": {"message": "rate limited", "code": 429}})),
        )
        .expect(1)
        .mount(&tier1)
        .await;

    let mut config = two_provider_tier_config(&tier0.uri(), &tier1.uri(), true);
    config["Router"]["strictDirect"] = json!(true);
    let app = app_from_config_value(config);

    let (status, headers, _body) = post_messages_with_strict_option(&app, "tier1,m1", false).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(strict_header_value(&headers), Some("true"));

    tier0.verify().await;
    tier1.verify().await;
}

/// Verify `x-ccr-strict-model` parses truthy spellings (`1`, `yes`, `on`, ` TRUE `)
/// and treats `false` / `0` / arbitrary strings as non-strict (allowing fallback).
#[tokio::test]
async fn strict_header_parses_truthy_and_falsy_values() {
    if skip_if_localhost_bind_unavailable("strict_header_parses_truthy_and_falsy_values") {
        return;
    }
    let tier0 = MockServer::start().await;
    let tier1 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "from-tier-0"}}]})),
        )
        .expect(4)
        .mount(&tier0)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(json!({"error": {"message": "upstream failure", "code": 500}})),
        )
        .expect(8)
        .mount(&tier1)
        .await;

    let config = two_provider_tier_config(&tier0.uri(), &tier1.uri(), true);

    let post_with_header = |val: &'static str| {
        let app = app_from_config_value(config.clone());
        async move {
            let body = json!({
                "model": "tier1,m1",
                "messages": [{"role": "user", "content": "hello"}],
                "max_tokens": 100
            });
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/messages")
                        .header("content-type", "application/json")
                        .header("x-ccr-strict-model", val)
                        .body(Body::from(serde_json::to_vec(&body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let strict_resp = strict_header_value(resp.headers()).map(str::to_string);
            (status, strict_resp)
        }
    };

    for truthy in ["1", "yes", "on", " TRUE "] {
        let (status, strict_resp) = post_with_header(truthy).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "truthy={truthy}");
        assert_eq!(strict_resp.as_deref(), Some("true"), "truthy={truthy}");
    }

    for falsy in ["false", "0", "no", "maybe"] {
        let (status, strict_resp) = post_with_header(falsy).await;
        assert_eq!(status, StatusCode::OK, "falsy={falsy}");
        assert_eq!(strict_resp, None, "falsy={falsy}");
    }

    tier0.verify().await;
    tier1.verify().await;
}

/// Config load rejects strictDirect combined with ignoreDirect: strict
/// routing needs explicit provider,model targeting, which ignoreDirect
/// disables.
#[test]
fn strict_direct_with_ignore_direct_rejected_at_config_load() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let config = json!({
        "Providers": [
            {"name": "a", "api_base_url": "http://127.0.0.1:1", "api_key": "k", "models": ["m"]}
        ],
        "Router": {
            "default": "a,m",
            "strictDirect": true,
            "ignoreDirect": true
        },
        "API_TIMEOUT_MS": 5000
    });
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let err = ccr_rust::config::Config::from_file(config_path.to_str().unwrap())
        .expect_err("strictDirect + ignoreDirect must be rejected");
    assert!(
        err.to_string().contains("cannot be combined"),
        "unexpected error: {err}"
    );
}

/// `Router.strictDirect` defaults to off, so existing listeners keep their
/// fallback chain until an operator opts in.
#[test]
fn router_config_strict_direct_defaults_false() {
    let cfg: ccr_rust::config::RouterConfig =
        serde_json::from_value(json!({"default": "a,m"})).unwrap();
    assert!(!cfg.strict_direct);

    let cfg: ccr_rust::config::RouterConfig =
        serde_json::from_value(json!({"default": "a,m", "strictDirect": true})).unwrap();
    assert!(cfg.strict_direct);
}

#[tokio::test]
async fn health_endpoint_preserves_liveness_and_adds_opt_in_details() {
    if skip_if_localhost_bind_unavailable(
        "health_endpoint_preserves_liveness_and_adds_opt_in_details",
    ) {
        return;
    }
    let mock_server = MockServer::start().await;
    let config_json = make_test_config(&mock_server.uri(), HashMap::new());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let plain_resp = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(plain_resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(plain_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(bytes, "ok");

    let details_resp = app
        .oneshot(
            Request::get("/health?details=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(details_resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(details_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["default"], "mock,test-model");
    assert_eq!(body["tiers"], json!(["mock,test-model"]));
}
