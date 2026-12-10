// SPDX-License-Identifier: AGPL-3.0-or-later

//! Zero-restart hot-reload coordinator (`ReloadCoordinator`), `SIGHUP` signal
//! loop, and local-only `POST /admin/reload` handler with loopback CSRF
//! protection.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
    config_path: PathBuf,
    state: AppState,
    reload_lock: Mutex<()>,
    generation: AtomicU64,
    quota_supervisor: Mutex<Option<QuotaPollerSupervisor>>,
}

impl ReloadCoordinator {
    /// Construct a [`ReloadCoordinator`] and spawn the initial
    /// [`QuotaPollerSupervisor`] for `state`'s active configuration.
    pub fn new(config_path: PathBuf, state: AppState) -> Self {
        let initial_supervisor = {
            let policy = state.policy();
            QuotaPollerSupervisor::spawn(&policy.config, state.quota_tracker.clone())
        };
        Self {
            config_path,
            state,
            reload_lock: Mutex::new(()),
            generation: AtomicU64::new(0),
            quota_supervisor: Mutex::new(Some(initial_supervisor)),
        }
    }

    /// Return the resolved config path watched by this coordinator.
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Return the current successful reload generation counter (0 at boot).
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Reload configuration from disk, atomically swap `AppState.policy`,
    /// drain and respawn background quota pollers, and return a [`ReloadReport`].
    ///
    /// Any disk, parse, validation, build-support, or auth-invariant error fails
    /// closed before mutating `ArcSwap<RuntimePolicy>`, `QuotaPollerSupervisor`,
    /// or `QuotaTracker`.
    pub async fn reload(&self) -> Result<ReloadReport, ReloadError> {
        let _guard = self.reload_lock.lock().await;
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
                return Err(ReloadError::ConfigLoad(anyhow::anyhow!(
                    "reload blocking task failed: {join_err}"
                )));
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

    /// Stop and drain the active [`QuotaPollerSupervisor`] during server shutdown.
    pub async fn shutdown(&self) {
        let _guard = self.reload_lock.lock().await;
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
            let kind = match &err {
                ReloadError::ConfigLoad(_) => "config_load",
                ReloadError::BuildSupport(_) => "build_support",
                ReloadError::AuthInvariant(_) => "auth_invariant",
            };
            (
                StatusCode::BAD_REQUEST,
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

/// Spawn a Unix `SIGHUP` handler task that triggers serialized reloads until
/// `shutdown` is cancelled.
#[cfg(unix)]
pub fn spawn_sighup_handler(
    coordinator: Arc<ReloadCoordinator>,
    shutdown: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
        Ok(mut sighup) => Some(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    res = sighup.recv() => {
                        if res.is_none() {
                            break;
                        }
                        match coordinator.reload().await {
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
}
