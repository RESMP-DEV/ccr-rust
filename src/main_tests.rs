use super::*;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

fn app(authenticated: bool) -> (Router, tempfile::TempDir) {
    let config_json = serde_json::json!({
        "CLIENT_API_KEY": "test-client-key",
        "AUTH_HOST": "127.0.0.1",
        "AUTH_PORT": 3459,
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "upstream-key",
            "models": ["test-model"]
        }],
        "Router": {"default": "mock,test-model"}
    });
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.json");
    std::fs::write(&path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let config = Config::from_file(path.to_str().unwrap()).unwrap();
    let state = AppState::from_config(config).unwrap();
    let coordinator = if authenticated {
        None
    } else {
        Some(Arc::new(ccr_rust::reload::ReloadCoordinator::new(
            path,
            state.clone(),
        )))
    };
    (
        build_router(state, authenticated, 1024 * 1024, false, coordinator),
        directory,
    )
}

#[tokio::test]
async fn health_details_adds_build_schema_and_policy_metadata() {
    let (router, _directory) = app(false);
    let plain_router = router.clone();
    let response = router
        .oneshot(
            Request::get("/health?details=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    assert!(json["build_sha"].is_string());
    assert_eq!(json["config_schema_version"], 1);
    assert!(json.get("policy_sha256").is_some());

    let plain = plain_router
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(plain.status(), StatusCode::OK);
    let plain_body = axum::body::to_bytes(plain.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(plain_body.as_ref(), b"ok");
}

#[tokio::test]
async fn local_listener_remains_unauthenticated_and_auth_listener_gates_api() {
    let (local_router, _local_dir) = app(false);
    let local = local_router
        .clone()
        .oneshot(Request::get("/v1/models").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(local.status(), StatusCode::OK);
    let local_routing = local_router
        .oneshot(
            Request::get("/v1/routing/state")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(local_routing.status(), StatusCode::OK);
    let routing_body = axum::body::to_bytes(local_routing.into_body(), usize::MAX)
        .await
        .unwrap();
    let routing_json: serde_json::Value = serde_json::from_slice(&routing_body).unwrap();
    assert!(routing_json.get("live_tier_scores").is_some());
    assert_eq!(routing_json["config_schema_version"], 1);

    let (auth_router, _auth_dir) = app(true);
    let authenticated = auth_router
        .clone()
        .oneshot(Request::get("/v1/models").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(authenticated.status(), StatusCode::UNAUTHORIZED);
    let authenticated_routing = auth_router
        .clone()
        .oneshot(
            Request::get("/v1/routing/state")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(authenticated_routing.status(), StatusCode::UNAUTHORIZED);

    let admin_reload = auth_router
        .oneshot(
            Request::post("/admin/reload")
                .header("authorization", "Bearer test-client-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_reload.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn local_listener_mounts_admin_reload_only_on_loopback_bind() {
    let config_json = serde_json::json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "upstream-key",
            "models": ["test-model"]
        }],
        "Router": {"default": "mock,test-model"}
    });
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.json");
    std::fs::write(&path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let config = Config::from_file(path.to_str().unwrap()).unwrap();
    let state = AppState::from_config(config).unwrap();
    let coordinator = Arc::new(ccr_rust::reload::ReloadCoordinator::new(
        path,
        state.clone(),
    ));

    let non_loopback_addr: SocketAddr = "0.0.0.0:3456".parse().unwrap();
    let non_loopback_coord = local_reload_coordinator(non_loopback_addr, &coordinator);
    assert!(non_loopback_coord.is_none());
    let non_loopback_router =
        build_router(state.clone(), false, 1024 * 1024, false, non_loopback_coord);
    let non_loopback_resp = non_loopback_router
        .oneshot(Request::post("/admin/reload").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(non_loopback_resp.status(), StatusCode::NOT_FOUND);

    let loopback_addr: SocketAddr = "127.0.0.1:3456".parse().unwrap();
    let loopback_coord = local_reload_coordinator(loopback_addr, &coordinator);
    assert!(loopback_coord.is_some());
    let loopback_router = build_router(state, false, 1024 * 1024, false, loopback_coord);
    let loopback_resp = loopback_router
        .oneshot(Request::post("/admin/reload").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(loopback_resp.status(), StatusCode::OK);

    coordinator.shutdown().await;
}

#[test]
fn boot_auth_listener_rejects_auth_port_without_client_api_key() {
    let err = validate_boot_auth_listener(Some(3459), false, 3456).unwrap_err();
    assert!(
        err.to_string()
            .contains("AUTH_PORT is configured without CLIENT_API_KEY"),
        "{err}"
    );
    validate_boot_auth_listener(Some(3459), true, 3456).unwrap();
    validate_boot_auth_listener(None, false, 3456).unwrap();
}

/// `--version` and `-V` must print the version and exit successfully
/// instead of falling through to a usage error.
#[test]
fn version_flag_reports_display_version() {
    let Err(err) = Cli::try_parse_from(["ccr-rust", "--version"]) else {
        panic!("--version must produce a display error");
    };
    assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
    let Err(err) = Cli::try_parse_from(["ccr-rust", "-V"]) else {
        panic!("-V must produce a display error");
    };
    assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
}

/// The reported feature list must mirror the enabled Cargo features.
///
/// This is a compile-time consistency regression guard: it checks that
/// `enabled_feature_summary()` agrees with the `cfg!(feature = ...)` flags of
/// this build. It is not a multi-feature permutation test.
#[test]
fn enabled_feature_summary_matches_cfg() {
    let summary = enabled_feature_summary();
    let features = [
        ("dashboard", cfg!(feature = "dashboard")),
        ("gp", cfg!(feature = "gp")),
        ("memory-graph", cfg!(feature = "memory-graph")),
        ("sindexer", cfg!(feature = "sindexer")),
        ("telemetry", cfg!(feature = "telemetry")),
    ];
    let any_enabled = features.iter().any(|(_, enabled)| *enabled);
    if !any_enabled {
        assert_eq!(
            summary, "(none)",
            "no features enabled: summary must be the \"(none)\" placeholder"
        );
    }
    for (name, enabled) in features {
        assert_eq!(
            summary.split(',').any(|f| f.trim() == name),
            enabled,
            "feature {name} reported as enabled={enabled} in {summary:?}"
        );
    }
    assert!(
        summary.split(',').all(|f| !f.trim().is_empty()),
        "summary must not contain empty entries: {summary:?}"
    );
}

/// Serve a fake router whose `/v1/latencies` answers `latencies_status`.
///
/// `/health` always answers 200, matching the real unauthenticated liveness
/// route, so these tests exercise the post-liveness authentication check.
/// When `expected_key` is set, the latency route accepts either supported
/// header form and rejects anything else with 401, so the tests prove the
/// client key is actually sent rather than being ignored by a rubber-stamp
/// server. Every received request's headers are recorded for assertions.
async fn status_test_server(
    latencies_status: StatusCode,
    expected_key: Option<&str>,
) -> (String, Arc<Mutex<Vec<HeaderMap>>>) {
    let expected_key = expected_key.map(str::to_owned);
    let captured = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&captured);
    let app = Router::new()
        .route("/health", axum::routing::get(|| async { StatusCode::OK }))
        .route(
            "/v1/latencies",
            axum::routing::get(move |headers: HeaderMap| {
                let record = Arc::clone(&record);
                async move {
                    record.lock().unwrap().push(headers.clone());
                    let authorized = expected_key.as_deref().is_none_or(|key| {
                        let bearer = format!("Bearer {key}");
                        headers
                            .get(reqwest::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            == Some(bearer.as_str())
                            || headers
                                .get("x-api-key")
                                .and_then(|value| value.to_str().ok())
                                == Some(key)
                    });
                    let status = if authorized {
                        latencies_status
                    } else {
                        StatusCode::UNAUTHORIZED
                    };
                    let body = serde_json::json!({
                        "error": {"message": "missing or invalid client API key"}
                    });
                    (status, axum::Json(body))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("127.0.0.1:{}", address.port()), captured)
}

fn split_host_port(address: &str) -> (String, u16) {
    let (host, port) = address.rsplit_once(':').unwrap();
    (host.to_string(), port.parse().unwrap())
}

#[tokio::test]
async fn probe_classifies_401_as_reachable_but_unauthorized() {
    let (address, captured) = status_test_server(StatusCode::OK, Some("client-key")).await;
    let client = reqwest::Client::new();
    let probe = probe_authenticated_endpoint(
        &client,
        &format!("http://{address}/v1/latencies"),
        Some("wrong-key"),
    )
    .await
    .unwrap();

    assert_eq!(
        probe,
        EndpointProbe::Unauthorized(reqwest::StatusCode::UNAUTHORIZED),
        "a 401 latency response must be classified as an auth failure, not a payload"
    );

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 1, "the latency route must be probed once");
    assert_eq!(
        captured[0]
            .get(reqwest::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer wrong-key"),
        "the fake listener must reject the presented key, not ignore headers"
    );
}

#[tokio::test]
async fn probe_returns_the_payload_on_2xx() {
    let (address, captured) = status_test_server(StatusCode::OK, Some("client-key")).await;
    let client = reqwest::Client::new();
    let probe = probe_authenticated_endpoint(
        &client,
        &format!("http://{address}/v1/latencies"),
        Some("client-key"),
    )
    .await
    .unwrap();

    assert!(matches!(probe, EndpointProbe::Authorized(_)));

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 1, "the latency route must be probed once");
    assert_eq!(
        captured[0]
            .get(reqwest::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer client-key"),
        "the probe must present the client key as a bearer token"
    );
    assert_eq!(
        captured[0]
            .get("x-api-key")
            .and_then(|value| value.to_str().ok()),
        Some("client-key"),
        "the probe must also present the client key in the x-api-key header"
    );
}

#[tokio::test]
async fn check_status_fails_when_latency_endpoint_is_unauthenticated() {
    let (address, captured) = status_test_server(StatusCode::OK, Some("client-key")).await;
    let (host, port) = split_host_port(&address);

    let error = check_status(&host, port, None, false)
        .await
        .expect_err("a 401 from /v1/latencies must fail the status check");
    assert!(
        error.to_string().contains("401"),
        "the failure must name the HTTP status: {error}"
    );

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 1, "the latency route must be probed once");
    assert!(
        !captured[0].contains_key(reqwest::header::AUTHORIZATION),
        "without a client key no bearer header may be sent"
    );
}

#[tokio::test]
async fn check_status_succeeds_with_a_valid_client_key() {
    let (address, captured) = status_test_server(StatusCode::OK, Some("client-key")).await;
    let (host, port) = split_host_port(&address);

    check_status(&host, port, Some("client-key"), false)
        .await
        .expect("a 2xx latency response must pass the status check");

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 1, "the latency route must be probed once");
    assert_eq!(
        captured[0]
            .get(reqwest::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer client-key"),
        "check_status must present --client-api-key / CCR_CLIENT_API_KEY as a bearer token"
    );
    assert_eq!(
        captured[0]
            .get("x-api-key")
            .and_then(|value| value.to_str().ok()),
        Some("client-key"),
        "check_status must also present the key in the x-api-key header"
    );
}

#[tokio::test]
async fn check_status_liveness_only_skips_the_authenticated_probe() {
    let (address, captured) =
        status_test_server(StatusCode::UNAUTHORIZED, Some("client-key")).await;
    let (host, port) = split_host_port(&address);

    check_status(&host, port, None, true)
        .await
        .expect("--liveness-only must ignore the authenticated API status");

    assert!(
        captured.lock().unwrap().is_empty(),
        "--liveness-only must not call the authenticated latency route"
    );
}
