// SPDX-License-Identifier: AGPL-3.0-or-later

//! Zero-restart hot-reload coordinator (`ReloadCoordinator`), `SIGHUP` signal
//! loop, and local-only `POST /admin/reload` handler with loopback CSRF
//! protection.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use axum::extract::State;
use axum::http::header::ORIGIN;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
#[cfg(unix)]
use tokio_util::sync::CancellationToken;

use crate::config::policy::ReloadError;
use crate::config::RuntimePolicy;
use crate::quota::QuotaPollerSupervisor;
use crate::router::AppState;

/// Absolutize a config path against `std::env::current_dir()` without calling
/// `fs::canonicalize`, so symlink-swapping deployments and atomic rename writes
/// resolve cleanly to the updated target on subsequent reloads.
pub fn resolve_reload_path(raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    }
}

/// Structured summary returned on a successful hot-reload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReloadReport {
    pub status: String,
    pub generation: u64,
    pub providers: usize,
    pub tiers: Vec<String>,
    pub quota_sources: Vec<String>,
    pub gp_router_reused: bool,
    pub warnings: Vec<String>,
    pub duration_ms: u64,
}

/// Serialized hot-reload coordinator shared between `SIGHUP`, `POST /admin/reload`,
/// and graceful server shutdown.
pub struct ReloadCoordinator {
    inner: Arc<ReloadInner>,
}

struct ReloadInner {
    config_path: PathBuf,
    state: AppState,
    reload_lock: Mutex<()>,
    generation: AtomicU64,
    closed: AtomicBool,
    quota_supervisor: Mutex<Option<QuotaPollerSupervisor>>,
}

impl ReloadCoordinator {
    /// Construct a [`ReloadCoordinator`] and spawn the initial
    /// [`QuotaPollerSupervisor`] for `state`'s active configuration.
    pub fn new(config_path: PathBuf, state: AppState) -> Self {
        let initial_supervisor = {
            let policy = state.policy_snapshot();
            QuotaPollerSupervisor::spawn(&policy.config, state.quota_tracker.clone())
        };
        Self {
            inner: Arc::new(ReloadInner {
                config_path,
                state,
                reload_lock: Mutex::new(()),
                generation: AtomicU64::new(0),
                closed: AtomicBool::new(false),
                quota_supervisor: Mutex::new(Some(initial_supervisor)),
            }),
        }
    }

    /// Return the resolved config path watched by this coordinator.
    pub fn config_path(&self) -> &Path {
        &self.inner.config_path
    }

    /// Return the current successful reload generation counter (0 at boot).
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// Reload configuration from disk, atomically swap `AppState.policy`,
    /// drain and respawn background quota pollers, and return a [`ReloadReport`].
    ///
    /// Any disk, parse, validation, build-support, or auth-invariant error fails
    /// closed before mutating `ArcSwap<RuntimePolicy>`, `QuotaPollerSupervisor`,
    /// or `QuotaTracker`.
    ///
    /// Runs inside an independent Tokio task so dropping the returned future
    /// mid-flight (for example on client disconnect or `SIGHUP` shutdown race)
    /// never abandons the post-publish poller swap.
    pub async fn reload(&self) -> Result<ReloadReport, ReloadError> {
        let inner = self.inner.clone();
        match tokio::spawn(async move { inner.reload_serialized().await }).await {
            Ok(result) => result,
            Err(join_err) => Err(ReloadError::ConfigLoad(
                std::io::Error::other(format!("reload coordinator task failed: {join_err}")).into(),
            )),
        }
    }

    /// Stop and drain the active [`QuotaPollerSupervisor`] during server shutdown.
    pub async fn shutdown(&self) {
        self.inner.shutdown().await;
    }
}

impl ReloadInner {
    async fn reload_serialized(&self) -> Result<ReloadReport, ReloadError> {
        let _guard = self.reload_lock.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Err(ReloadError::ConfigLoad(
                std::io::Error::other("reload coordinator has shut down").into(),
            ));
        }
        let started = Instant::now();

        let current = self.state.policy.load_full();
        let http_client = current.config.http_client().clone();
        let path = self.config_path.clone();
        let boot_infra = self.state.boot_infra.clone();
        let prev_for_blocking = current.clone();

        let join_res = tokio::task::spawn_blocking(move || {
            RuntimePolicy::reload_from_file(&path, http_client, &boot_infra, &prev_for_blocking)
        })
        .await;

        let (next_policy, warnings) = match join_res {
            Ok(Ok(result)) => result,
            Ok(Err(err)) => return Err(err),
            Err(join_err) => {
                return Err(ReloadError::ConfigLoad(
                    std::io::Error::other(format!("reload blocking task failed: {join_err}"))
                        .into(),
                ));
            }
        };

        #[cfg(feature = "gp")]
        let gp_router_reused = match (&current.gp_router, &next_policy.gp_router) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        #[cfg(not(feature = "gp"))]
        let gp_router_reused = false;

        let next_arc = Arc::new(next_policy);
        let providers = next_arc.config.providers().len();
        let tiers = next_arc.config.backend_tiers();
        let mut quota_sources: Vec<String> = next_arc
            .config
            .router()
            .quota_sources
            .keys()
            .cloned()
            .collect();
        quota_sources.sort();

        // Publish the new policy atomically before draining/swapping pollers.
        self.state.policy.store(next_arc.clone());

        {
            let mut sup_guard = self.quota_supervisor.lock().await;
            if let Some(old_sup) = sup_guard.take() {
                old_sup.stop().await;
            }
            let active: HashSet<&str> = next_arc
                .config
                .router()
                .quota_sources
                .keys()
                .map(String::as_str)
                .collect();
            self.state.quota_tracker.retain_sources(&active);
            *sup_guard = Some(QuotaPollerSupervisor::spawn(
                &next_arc.config,
                self.state.quota_tracker.clone(),
            ));
        }

        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let duration_ms = started.elapsed().as_millis() as u64;

        tracing::info!(
            generation,
            providers,
            tiers = ?tiers,
            quota_sources = ?quota_sources,
            gp_router_reused,
            duration_ms,
            "Configuration hot-reloaded"
        );
        for warning in &warnings {
            tracing::warn!(generation, warning = %warning, "Hot-reload boot-only warning");
        }

        Ok(ReloadReport {
            status: "reloaded".to_string(),
            generation,
            providers,
            tiers,
            quota_sources,
            gp_router_reused,
            warnings,
            duration_ms,
        })
    }

    async fn shutdown(&self) {
        let _guard = self.reload_lock.lock().await;
        self.closed.store(true, Ordering::Release);
        let old_sup = self.quota_supervisor.lock().await.take();
        if let Some(sup) = old_sup {
            sup.stop().await;
        }
    }
}

fn is_loopback_http_origin(raw: &HeaderValue) -> bool {
    let Ok(s) = raw.to_str() else {
        return false;
    };
    if s.is_empty() || s.contains('#') {
        return false;
    }
    let Ok(uri) = s.parse::<Uri>() else {
        return false;
    };
    if !uri
        .scheme_str()
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http"))
    {
        return false;
    }
    if uri.query().is_some() {
        return false;
    }
    if !uri.path().is_empty() && uri.path() != "/" {
        return false;
    }
    let Some(authority) = uri.authority() else {
        return false;
    };
    if authority.as_str().contains('@') {
        return false;
    }
    let host = authority.host();
    host == "127.0.0.1" || host == "[::1]" || host.eq_ignore_ascii_case("localhost")
}

/// Reject cross-origin browser requests to `POST /admin/reload` when `local_app`
/// carries a permissive CORS layer.
///
/// Requests with no `Origin` header (local CLI scripts, `curl`) are allowed.
/// Any present `Origin` header must strictly use `http://` and resolve to
/// `127.0.0.1`, `localhost`, or `[::1]` (with optional `:port`).
pub fn is_allowed_reload_origin(headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(ORIGIN).iter().peekable();
    if origins.peek().is_none() {
        return true;
    }
    origins.all(is_loopback_http_origin)
}

/// Axum handler for local-only `POST /admin/reload`.
pub async fn handle_admin_reload(
    State(coordinator): State<Arc<ReloadCoordinator>>,
    headers: HeaderMap,
) -> Response {
    if !is_allowed_reload_origin(&headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": {
                    "type": "forbidden",
                    "message": "cross-origin reload requests are rejected"
                }
            })),
        )
            .into_response();
    }

    match coordinator.reload().await {
        Ok(report) => (StatusCode::OK, Json(report)).into_response(),
        Err(err) => {
            let (status, kind) = match &err {
                ReloadError::ConfigLoad(inner)
                    if inner.chain().any(|cause| cause.is::<std::io::Error>()) =>
                {
                    (StatusCode::INTERNAL_SERVER_ERROR, "io_error")
                }
                ReloadError::ConfigLoad(_) => (StatusCode::BAD_REQUEST, "config_load"),
                ReloadError::BuildSupport(_) => (StatusCode::BAD_REQUEST, "build_support"),
                ReloadError::AuthInvariant(_) => (StatusCode::BAD_REQUEST, "auth_invariant"),
            };
            (
                status,
                Json(json!({
                    "error": {
                        "type": "reload_error",
                        "kind": kind,
                        "message": err.to_string()
                    }
                })),
            )
                .into_response()
        }
    }
}

#[cfg(unix)]
trait SighupSource {
    fn poll_recv(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<()>>;
}

#[cfg(unix)]
impl SighupSource for tokio::signal::unix::Signal {
    fn poll_recv(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<()>> {
        tokio::signal::unix::Signal::poll_recv(self, cx)
    }
}

#[cfg(all(unix, test))]
impl SighupSource for tokio::sync::mpsc::Receiver<()> {
    fn poll_recv(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<()>> {
        tokio::sync::mpsc::Receiver::poll_recv(self, cx)
    }
}

#[cfg(unix)]
async fn run_sighup_loop<S: SighupSource>(
    coordinator: Arc<ReloadCoordinator>,
    shutdown: CancellationToken,
    mut source: S,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            res = std::future::poll_fn(|cx| source.poll_recv(cx)) => {
                if res.is_none() {
                    break;
                }
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    reload_res = coordinator.reload() => {
                        match reload_res {
                            Ok(report) => {
                                tracing::info!(
                                    generation = report.generation,
                                    providers = report.providers,
                                    duration_ms = report.duration_ms,
                                    "SIGHUP configuration reload succeeded"
                                );
                            }
                            Err(err) => {
                                tracing::error!(
                                    error = %err,
                                    "SIGHUP configuration reload failed; keeping prior policy"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Spawn a Unix `SIGHUP` handler task that triggers serialized reloads until
/// `shutdown` is cancelled.
#[cfg(unix)]
pub fn spawn_sighup_handler(
    coordinator: Arc<ReloadCoordinator>,
    shutdown: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
        Ok(sighup) => Some(tokio::spawn(async move {
            run_sighup_loop(coordinator, shutdown, sighup).await;
        })),
        Err(err) => {
            tracing::error!(error = %err, "Failed to install SIGHUP signal handler");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn resolve_reload_path_absolutizes_relative_without_canonicalizing() {
        let cwd = std::env::current_dir().unwrap();
        let rel = resolve_reload_path("config.json");
        assert_eq!(rel, cwd.join("config.json"));

        let abs = resolve_reload_path("/tmp/ccr-nonexistent-symlink/config.json");
        assert_eq!(
            abs,
            PathBuf::from("/tmp/ccr-nonexistent-symlink/config.json")
        );
    }

    #[test]
    fn origin_guard_allows_absent_and_loopback_http_only() {
        let empty = HeaderMap::new();
        assert!(is_allowed_reload_origin(&empty));

        for allowed in [
            "http://127.0.0.1",
            "http://127.0.0.1:3456",
            "http://localhost",
            "http://localhost:3456",
            "http://[::1]",
            "http://[::1]:3456",
            "HTTP://LOCALHOST:8080",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(ORIGIN, HeaderValue::from_static(allowed));
            assert!(
                is_allowed_reload_origin(&headers),
                "expected allowed origin: {allowed}"
            );
        }

        for rejected in [
            "https://evil.example",
            "http://evil.example",
            "http://localhost.evil.com",
            "http://127.0.0.1.evil.com:3456",
            "https://127.0.0.1:3456",
            "https://localhost:3456",
            "http://localhost@evil.com",
            "http://127.0.0.2:3456",
            "http://localhost:3456/admin",
            "http://localhost:3456?a=1",
            "http://localhost:3456#frag",
            "null",
            "",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(ORIGIN, HeaderValue::from_static(rejected));
            assert!(
                !is_allowed_reload_origin(&headers),
                "expected rejected origin: {rejected}"
            );
        }

        let mut non_utf8 = HeaderMap::new();
        non_utf8.insert(ORIGIN, HeaderValue::from_bytes(b"http://\xff").unwrap());
        assert!(!is_allowed_reload_origin(&non_utf8));
    }

    #[tokio::test]
    async fn reload_completes_atomically_when_caller_future_is_dropped_mid_flight() {
        use std::future::Future;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let snap_a_path = dir.path().join("snap_a.json");
        let snap_b_path = dir.path().join("snap_b.json");
        std::fs::write(
            &snap_a_path,
            serde_json::to_vec(&json!({
                "interval_remaining_pct": 70.0,
                "weekly_remaining_pct": 85.0
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &snap_b_path,
            serde_json::to_vec(&json!({
                "interval_remaining_pct": 33.0,
                "weekly_remaining_pct": 50.0
            }))
            .unwrap(),
        )
        .unwrap();

        let mut slow_quota_sources = json!({
            "src_a": {
                "kind": "file_snapshot",
                "snapshotFile": snap_a_path.to_str().unwrap(),
                "pollIntervalMs": 60000,
                "staleAfterMs": 120000,
                "requestTimeoutMs": 1000
            }
        });
        let _slow_http_task = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => {
                let addr = listener.local_addr().unwrap();
                slow_quota_sources["slow_http"] = json!({
                    "kind": "minimax_remains_percent",
                    "url": format!("http://{addr}/slow"),
                    "pollIntervalMs": 60000,
                    "staleAfterMs": 120000,
                    "requestTimeoutMs": 30000
                });
                Some(tokio::spawn(async move {
                    let mut held = Vec::new();
                    while let Ok((stream, _)) = listener.accept().await {
                        held.push(stream);
                    }
                }))
            }
            Err(_) => None,
        };

        let config_path = dir.path().join("config.json");
        std::fs::write(
            &config_path,
            serde_json::to_vec(&json!({
                "Providers": [{
                    "name": "p1",
                    "api_base_url": "http://127.0.0.1:9",
                    "api_key": "k1",
                    "models": ["m1"]
                }],
                "Router": {
                    "default": "p1,m1",
                    "quotaSources": slow_quota_sources
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let config = crate::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
        let state = AppState::from_config(config).unwrap();
        let coordinator = Arc::new(ReloadCoordinator::new(config_path.clone(), state.clone()));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while state
            .quota_tracker
            .snapshot_if_fresh("src_a", Duration::from_secs(60))
            .is_none()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "src_a initial poll did not complete"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        std::fs::write(
            &config_path,
            serde_json::to_vec(&json!({
                "Providers": [{
                    "name": "p1",
                    "api_base_url": "http://127.0.0.1:9",
                    "api_key": "k1",
                    "models": ["m2"]
                }],
                "Router": {
                    "default": "p1,m2",
                    "quotaSources": {
                        "src_b": {
                            "kind": "file_snapshot",
                            "snapshotFile": snap_b_path.to_str().unwrap(),
                            "pollIntervalMs": 60000,
                            "staleAfterMs": 120000,
                            "requestTimeoutMs": 1000
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // Poll reload() once so the spawned coordinator transaction begins, then drop
        // the caller future mid-flight.
        let mut reload_fut = Box::pin(coordinator.reload());
        let was_pending = std::future::poll_fn(|cx| {
            let poll = reload_fut.as_mut().poll(cx);
            std::task::Poll::Ready(poll.is_pending())
        })
        .await;
        assert!(was_pending, "reload future should be pending on first poll");
        drop(reload_fut);

        let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while coordinator.generation() == 0 {
            assert!(
                tokio::time::Instant::now() < wait_deadline,
                "spawned reload did not finish after caller future drop"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(coordinator.generation(), 1);
        assert_eq!(
            state.policy_snapshot().config.backend_tiers(),
            vec!["p1,m2"]
        );
        assert!(
            coordinator.inner.quota_supervisor.lock().await.is_some(),
            "quota_supervisor must remain populated after mid-flight caller cancellation"
        );
        assert!(
            state
                .quota_tracker
                .snapshot_if_fresh("src_a", Duration::from_secs(60))
                .is_none(),
            "removed src_a must be pruned by detached reload"
        );

        let b_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while state
            .quota_tracker
            .snapshot_if_fresh("src_b", Duration::from_secs(60))
            .is_none()
        {
            assert!(
                tokio::time::Instant::now() < b_deadline,
                "replacement src_b poller did not populate"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        coordinator.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sighup_handler_exits_promptly_on_shutdown_cancel() {
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        std::fs::write(
            &config_path,
            serde_json::to_vec(&json!({
                "Providers": [{
                    "name": "mock",
                    "api_base_url": "http://127.0.0.1:9",
                    "api_key": "k1",
                    "models": ["m1"]
                }],
                "Router": {"default": "mock,m1"}
            }))
            .unwrap(),
        )
        .unwrap();

        let config = crate::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
        let state = AppState::from_config(config).unwrap();
        let coordinator = Arc::new(ReloadCoordinator::new(config_path, state));

        let shutdown = CancellationToken::new();
        let handle = spawn_sighup_handler(coordinator.clone(), shutdown.clone())
            .expect("SIGHUP handler must register on Unix");
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("spawn_sighup_handler must exit promptly on shutdown")
            .expect("spawn_sighup_handler must not panic");

        // Also prove an in-flight SIGHUP reload does not block shutdown cancellation.
        let shutdown_inflight = CancellationToken::new();
        let (tx, rx) = tokio::sync::mpsc::channel::<()>(1);
        let lock_guard = coordinator.inner.reload_lock.lock().await;
        let loop_handle = tokio::spawn({
            let coordinator = coordinator.clone();
            let shutdown = shutdown_inflight.clone();
            async move {
                run_sighup_loop(coordinator, shutdown, rx).await;
            }
        });

        tx.send(()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        shutdown_inflight.cancel();
        tokio::time::timeout(Duration::from_secs(1), loop_handle)
            .await
            .expect("in-flight SIGHUP loop must exit promptly when shutdown cancels")
            .expect("SIGHUP loop task must not panic");

        drop(lock_guard);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while coordinator.generation() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "detached SIGHUP reload did not complete after lock release"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(coordinator.inner.quota_supervisor.lock().await.is_some());
        coordinator.shutdown().await;
    }
}
