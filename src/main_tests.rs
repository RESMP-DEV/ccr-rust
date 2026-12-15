use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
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
async fn local_listener_remains_unauthenticated_and_auth_listener_gates_api() {
    let (local_router, _local_dir) = app(false);
    let local = local_router
        .oneshot(Request::get("/v1/models").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(local.status(), StatusCode::OK);

    let (auth_router, _auth_dir) = app(true);
    let authenticated = auth_router
        .clone()
        .oneshot(Request::get("/v1/models").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(authenticated.status(), StatusCode::UNAUTHORIZED);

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
