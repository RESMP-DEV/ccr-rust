// SPDX-License-Identifier: AGPL-3.0-or-later

//! Hot-reloadable routing policy bundle (`RuntimePolicy`), boot-only config
//! diff detection (`BootInfraSummary`), and typed reload failures.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;

use super::types::PersistenceConfig;
use super::{Config, PluginsConfig};
use crate::debug_capture::DebugCaptureConfig;
#[cfg(feature = "gp")]
use crate::gp_router::GpRequestRouter;
use crate::transformer::TransformerRegistry;

/// Failure returned when reloading a [`RuntimePolicy`] from disk.
#[derive(Debug)]
pub enum ReloadError {
    /// Reading, parsing, env-expanding, or validating the config file failed.
    ConfigLoad(anyhow::Error),
    /// Build-feature validation (e.g. `gp` feature or `kplsDim` bounds) failed.
    BuildSupport(anyhow::Error),
    /// Hot-reload attempted to break an active listener authentication invariant.
    AuthInvariant(String),
}

impl fmt::Display for ReloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigLoad(err) => write!(f, "failed to load config: {err}"),
            Self::BuildSupport(err) => write!(f, "unsupported build configuration: {err}"),
            Self::AuthInvariant(msg) => write!(f, "auth invariant violated: {msg}"),
        }
    }
}

impl std::error::Error for ReloadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ConfigLoad(err) | Self::BuildSupport(err) => Some(err.as_ref()),
            Self::AuthInvariant(_) => None,
        }
    }
}

/// Snapshot of boot-time process infrastructure settings that cannot be
/// reconfigured without restarting listeners or process-level pools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootInfraSummary {
    pub host: String,
    pub port: u16,
    pub auth_host: String,
    pub auth_port: Option<u16>,
    pub api_timeout_ms: u64,
    pub proxy_url: Option<String>,
    pub max_request_body_bytes: usize,
    pub pool_max_idle_per_host: usize,
    pub pool_idle_timeout_ms: u64,
    pub persistence: PersistenceConfig,
    pub debug_capture: DebugCaptureConfig,
    pub sticky_sessions_ttl_ms: u64,
}

impl BootInfraSummary {
    /// Capture the boot-only settings from a loaded [`Config`].
    pub fn from_config(config: &Config) -> Self {
        let file = &config.inner.file;
        Self {
            host: file.host.clone(),
            port: file.port,
            auth_host: file.auth_host.clone(),
            auth_port: file.auth_port,
            api_timeout_ms: file.api_timeout_ms,
            proxy_url: file.proxy_url.clone(),
            max_request_body_bytes: config.max_request_body_bytes(),
            pool_max_idle_per_host: file.pool_max_idle_per_host,
            pool_idle_timeout_ms: file.pool_idle_timeout_ms,
            persistence: file.persistence.clone(),
            debug_capture: file.debug_capture.clone(),
            sticky_sessions_ttl_ms: file.router.sticky_sessions.ttl_ms,
        }
    }

    /// Return human-readable warnings for any boot-only fields that differ
    /// between `self` (the active boot config) and `next` (the reloaded config).
    pub fn diff_warnings(&self, next: &Self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.host != next.host {
            warnings.push(format!(
                "boot-only field HOST changed ({} -> {}); restart required for listener change to take effect",
                self.host, next.host
            ));
        }
        if self.port != next.port {
            warnings.push(format!(
                "boot-only field PORT changed ({} -> {}); restart required for listener change to take effect",
                self.port, next.port
            ));
        }
        if self.auth_host != next.auth_host {
            warnings.push(format!(
                "boot-only field AUTH_HOST changed ({} -> {}); restart required for listener change to take effect",
                self.auth_host, next.auth_host
            ));
        }
        if self.auth_port != next.auth_port {
            warnings.push(format!(
                "boot-only field AUTH_PORT changed ({:?} -> {:?}); restart required for listener change to take effect",
                self.auth_port, next.auth_port
            ));
        }
        if self.api_timeout_ms != next.api_timeout_ms {
            warnings.push(format!(
                "boot-only field API_TIMEOUT_MS changed ({} -> {}); restart required for HTTP client timeout change to take effect",
                self.api_timeout_ms, next.api_timeout_ms
            ));
        }
        if self.proxy_url != next.proxy_url {
            warnings.push(
                "boot-only field PROXY_URL changed; restart required for HTTP proxy change to take effect"
                    .to_string(),
            );
        }
        if self.max_request_body_bytes != next.max_request_body_bytes {
            warnings.push(format!(
                "boot-only field MAX_REQUEST_BODY_BYTES changed ({} -> {}); restart required for request limit change to take effect",
                self.max_request_body_bytes, next.max_request_body_bytes
            ));
        }
        if self.pool_max_idle_per_host != next.pool_max_idle_per_host {
            warnings.push(format!(
                "boot-only field POOL_MAX_IDLE_PER_HOST changed ({} -> {}); restart required for HTTP pool change to take effect",
                self.pool_max_idle_per_host, next.pool_max_idle_per_host
            ));
        }
        if self.pool_idle_timeout_ms != next.pool_idle_timeout_ms {
            warnings.push(format!(
                "boot-only field POOL_IDLE_TIMEOUT_MS changed ({} -> {}); restart required for HTTP pool change to take effect",
                self.pool_idle_timeout_ms, next.pool_idle_timeout_ms
            ));
        }
        if self.persistence != next.persistence {
            warnings.push(
                "boot-only field Persistence changed; restart required for persistence backend change to take effect"
                    .to_string(),
            );
        }
        if self.debug_capture != next.debug_capture {
            warnings.push(
                "boot-only field DebugCapture changed; restart required for debug capture change to take effect"
                    .to_string(),
            );
        }
        if self.sticky_sessions_ttl_ms != next.sticky_sessions_ttl_ms {
            warnings.push(format!(
                "boot-only field Router.stickySessions.ttlMs changed ({} -> {}); restart required for sticky-session TTL change to take effect",
                self.sticky_sessions_ttl_ms, next.sticky_sessions_ttl_ms
            ));
        }
        warnings
    }
}

/// Atomic hot-reloadable routing policy snapshot shared across requests.
#[derive(Clone)]
pub struct RuntimePolicy {
    pub config: Arc<Config>,
    pub transformer_registry: Arc<TransformerRegistry>,
    #[cfg(feature = "gp")]
    pub gp_router: Option<Arc<GpRequestRouter>>,
    #[cfg(not(feature = "gp"))]
    pub gp_router: Option<()>,
}

impl fmt::Debug for RuntimePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimePolicy")
            .field("providers", &self.config.providers().len())
            .field("tiers", &self.config.backend_tiers())
            .field("gp_enabled", &self.gp_router.is_some())
            .finish()
    }
}

impl RuntimePolicy {
    /// Build an initial [`RuntimePolicy`] from a validated [`Config`].
    pub fn from_config(config: Config) -> Result<Self> {
        config.validate_build_support()?;
        let transformer_registry = build_transformer_registry(config.plugins());
        let gp_router = build_gp_router(&config, None);
        Ok(Self {
            config: Arc::new(config),
            transformer_registry,
            gp_router,
        })
    }

    /// Reload configuration from `path` while reusing `http_client`, enforcing
    /// boot-time listener invariants and diffing boot-only settings against
    /// `boot_infra`, and preserving the GP surrogate from `previous` when both
    /// `gp_routing` and `backend_tiers()` are unchanged.
    pub fn reload_from_file(
        path: &Path,
        http_client: reqwest::Client,
        boot_infra: &BootInfraSummary,
        previous: &RuntimePolicy,
    ) -> std::result::Result<(Self, Vec<String>), ReloadError> {
        Self::load_from_file(path, http_client, Some(boot_infra), Some(previous))
    }

    /// Load a [`RuntimePolicy`] from `path`, reusing `http_client`, optionally
    /// enforcing boot-time invariants and collecting boot-only diff warnings
    /// relative to `boot_infra`, and preserving unchanged GP state from
    /// `prev_policy`.
    pub fn load_from_file(
        path: &Path,
        http_client: reqwest::Client,
        boot_infra: Option<&BootInfraSummary>,
        prev_policy: Option<&RuntimePolicy>,
    ) -> std::result::Result<(Self, Vec<String>), ReloadError> {
        let new_config =
            Config::from_file_reusing_client(path, http_client).map_err(ReloadError::ConfigLoad)?;
        new_config
            .validate_build_support()
            .map_err(ReloadError::BuildSupport)?;

        if let Some(boot) = boot_infra {
            if boot.auth_port.is_some() && new_config.client_api_key().is_none() {
                return Err(ReloadError::AuthInvariant(
                    "active authenticated listener (AUTH_PORT) cannot drop CLIENT_API_KEY on hot-reload without restarting"
                        .to_string(),
                ));
            }
        }

        let warnings = boot_infra
            .map(|boot| boot.diff_warnings(&BootInfraSummary::from_config(&new_config)))
            .unwrap_or_default();

        let transformer_registry = build_transformer_registry(new_config.plugins());
        let gp_router = build_gp_router(&new_config, prev_policy);

        Ok((
            Self {
                config: Arc::new(new_config),
                transformer_registry,
                gp_router,
            },
            warnings,
        ))
    }
}

fn build_transformer_registry(plugins: &PluginsConfig) -> Arc<TransformerRegistry> {
    let mut registry = TransformerRegistry::new();
    let registered = registry.register_plugins(plugins);
    tracing::info!(
        "Transformer registry: {} external plugin(s) registered",
        registered.len()
    );
    Arc::new(registry)
}

#[cfg(feature = "gp")]
fn build_gp_router(
    config: &Config,
    prev_policy: Option<&RuntimePolicy>,
) -> Option<Arc<GpRequestRouter>> {
    if !config.router().gp_routing.enabled {
        return None;
    }
    let tiers = config.backend_tiers();
    if let Some(prev) = prev_policy {
        if prev.config.router().gp_routing == config.router().gp_routing
            && prev.config.backend_tiers() == tiers
        {
            if let Some(existing) = &prev.gp_router {
                return Some(existing.clone());
            }
        }
    }
    Some(Arc::new(GpRequestRouter::new(
        config.router().gp_routing.clone(),
        &tiers,
    )))
}

#[cfg(not(feature = "gp"))]
fn build_gp_router(_config: &Config, _prev_policy: Option<&RuntimePolicy>) -> Option<()> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_config(path: &Path, value: &serde_json::Value) {
        std::fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
    }

    fn base_config_json(gp_enabled: bool, tiers: Vec<&str>) -> serde_json::Value {
        json!({
            "Providers": [
                {
                    "name": "p1",
                    "api_base_url": "http://127.0.0.1:9001/v1",
                    "api_key": "k1",
                    "models": ["m1"]
                },
                {
                    "name": "p2",
                    "api_base_url": "http://127.0.0.1:9002/v1",
                    "api_key": "k2",
                    "models": ["m2"]
                }
            ],
            "Router": {
                "default": "p1,m1",
                "tiers": tiers,
                "gpRouting": {
                    "enabled": gp_enabled
                }
            }
        })
    }

    #[tokio::test]
    async fn reload_swaps_providers_reuses_client_and_preserves_unchanged_gp_router() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let gp_enabled = cfg!(feature = "gp");
        write_config(&path, &base_config_json(gp_enabled, vec!["p1,m1", "p2,m2"]));

        let custom_client = reqwest::Client::builder()
            .user_agent("ccr-reload-pool-test/1.0")
            .build()
            .unwrap();
        let initial_config =
            Config::from_file_reusing_client(&path, custom_client.clone()).unwrap();
        let boot_infra = BootInfraSummary::from_config(&initial_config);
        let prev = RuntimePolicy::from_config(initial_config).unwrap();

        // Update provider base URL and add a model alias while keeping tiers and gpRouting identical.
        let mut updated = base_config_json(gp_enabled, vec!["p1,m1", "p2,m2"]);
        updated["Providers"][0]["api_base_url"] = json!("http://127.0.0.1:9999/v1");
        updated["Router"]["modelAliases"] = json!({ "alias-m2": "p2,m2" });
        write_config(&path, &updated);

        let (next, warnings) =
            RuntimePolicy::reload_from_file(&path, custom_client, &boot_infra, &prev)
                .expect("reload succeeds");
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(
            next.config.providers()[0].api_base_url,
            "http://127.0.0.1:9999/v1"
        );
        assert!(next.config.router().model_aliases.contains_key("alias-m2"));

        #[cfg(feature = "gp")]
        {
            let prev_gp = prev.gp_router.as_ref().expect("initial gp router");
            let next_gp = next.gp_router.as_ref().expect("reused gp router");
            assert!(
                Arc::ptr_eq(prev_gp, next_gp),
                "unchanged gp_routing and tiers must preserve the GpRequestRouter Arc"
            );
        }

        // Verify the passed reqwest::Client instance was preserved rather than rebuilt.
        if let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await {
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = tokio::sync::oneshot::channel::<String>();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let _ = tx.send(req);
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .await;
                }
            });
            let _ = next
                .config
                .http_client()
                .get(format!("http://{addr}/ping"))
                .send()
                .await
                .unwrap();
            let raw_req = rx.await.unwrap();
            assert!(
                raw_req
                    .to_ascii_lowercase()
                    .contains("user-agent: ccr-reload-pool-test/1.0"),
                "expected reused reqwest::Client user-agent, got: {raw_req}"
            );
        }

        // Changing tiers must rebuild GpRequestRouter rather than reusing stale indices.
        write_config(&path, &base_config_json(gp_enabled, vec!["p2,m2", "p1,m1"]));
        let (reordered, _) = RuntimePolicy::reload_from_file(
            &path,
            next.config.http_client().clone(),
            &boot_infra,
            &next,
        )
        .expect("reload with reordered tiers succeeds");
        #[cfg(feature = "gp")]
        {
            let prev_gp = next.gp_router.as_ref().unwrap();
            let new_gp = reordered.gp_router.as_ref().unwrap();
            assert!(
                !Arc::ptr_eq(prev_gp, new_gp),
                "changed backend_tiers must rebuild GpRequestRouter"
            );
        }
        let _ = reordered;
    }

    #[test]
    fn reload_warns_on_boot_only_diffs_while_succeeding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        write_config(&path, &base_config_json(false, vec!["p1,m1", "p2,m2"]));

        let initial_config = Config::from_file(path.to_str().unwrap()).unwrap();
        let boot_infra = BootInfraSummary::from_config(&initial_config);
        let prev = RuntimePolicy::from_config(initial_config).unwrap();

        let mut updated = base_config_json(false, vec!["p1,m1", "p2,m2"]);
        updated["PORT"] = json!(4567);
        updated["MAX_REQUEST_BODY_BYTES"] = json!(2_097_152);
        updated["Router"]["stickySessions"] = json!({ "enabled": true, "ttlMs": 120_000 });
        write_config(&path, &updated);

        let (next, warnings) = RuntimePolicy::reload_from_file(
            &path,
            prev.config.http_client().clone(),
            &boot_infra,
            &prev,
        )
        .expect("boot-only changes should warn rather than fail");

        assert!(warnings.iter().any(|w| w.contains("PORT")), "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("MAX_REQUEST_BODY_BYTES")),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("Router.stickySessions.ttlMs")),
            "{warnings:?}"
        );
        assert_eq!(next.config.backend_tiers(), vec!["p1,m1", "p2,m2"]);
    }

    #[test]
    fn reload_fails_closed_on_invalid_json_or_validation_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        write_config(&path, &base_config_json(false, vec!["p1,m1"]));

        let initial_config = Config::from_file(path.to_str().unwrap()).unwrap();
        let boot_infra = BootInfraSummary::from_config(&initial_config);
        let prev = RuntimePolicy::from_config(initial_config).unwrap();
        let client = prev.config.http_client().clone();

        // Broken JSON
        std::fs::write(&path, b"{not valid json").unwrap();
        let err = RuntimePolicy::reload_from_file(&path, client.clone(), &boot_infra, &prev)
            .expect_err("invalid JSON must fail");
        assert!(matches!(err, ReloadError::ConfigLoad(_)), "{err}");

        // Invalid router invariants (strictDirect + ignoreDirect)
        let mut invalid_router = base_config_json(false, vec!["p1,m1"]);
        invalid_router["Router"]["strictDirect"] = json!(true);
        invalid_router["Router"]["ignoreDirect"] = json!(true);
        write_config(&path, &invalid_router);
        let err = RuntimePolicy::reload_from_file(&path, client.clone(), &boot_infra, &prev)
            .expect_err("conflicting router flags must fail");
        assert!(matches!(err, ReloadError::ConfigLoad(_)), "{err}");

        // Missing env var in credential
        let mut missing_env = base_config_json(false, vec!["p1,m1"]);
        missing_env["Providers"][0]["api_key"] = json!("${CCR_MISSING_POLICY_TEST_KEY}");
        write_config(&path, &missing_env);
        let err = RuntimePolicy::reload_from_file(&path, client.clone(), &boot_infra, &prev)
            .expect_err("unexpanded credential must fail");
        assert!(matches!(err, ReloadError::ConfigLoad(_)), "{err}");

        // Invalid GP kplsDim (when `gp` feature is enabled)
        #[cfg(feature = "gp")]
        {
            let mut invalid_gp = base_config_json(true, vec!["p1,m1"]);
            invalid_gp["Router"]["gpRouting"]["kplsDim"] = json!(0);
            write_config(&path, &invalid_gp);
            let err = RuntimePolicy::reload_from_file(&path, client, &boot_infra, &prev)
                .expect_err("kplsDim=0 must fail build support validation");
            assert!(matches!(err, ReloadError::BuildSupport(_)), "{err}");
        }
    }

    #[test]
    fn reload_rejects_dropping_client_api_key_when_auth_listener_booted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut booted = base_config_json(false, vec!["p1,m1"]);
        booted["PORT"] = json!(3456);
        booted["AUTH_PORT"] = json!(3457);
        booted["CLIENT_API_KEY"] = json!("key-1");
        write_config(&path, &booted);

        let initial_config = Config::from_file(path.to_str().unwrap()).unwrap();
        let boot_infra = BootInfraSummary::from_config(&initial_config);
        let prev = RuntimePolicy::from_config(initial_config).unwrap();
        let client = prev.config.http_client().clone();

        // Removing both AUTH_PORT and CLIENT_API_KEY passes static config validation,
        // but must fail closed on hot-reload because the booted AUTH_PORT listener is still live.
        let mut dropped = base_config_json(false, vec!["p1,m1"]);
        dropped["PORT"] = json!(3456);
        write_config(&path, &dropped);

        let err = RuntimePolicy::reload_from_file(&path, client.clone(), &boot_infra, &prev)
            .expect_err("dropping CLIENT_API_KEY while AUTH_PORT booted must fail closed");
        assert!(matches!(err, ReloadError::AuthInvariant(_)), "{err}");
        assert!(err.to_string().contains("AUTH_PORT"), "{err}");
        assert!(err.to_string().contains("CLIENT_API_KEY"), "{err}");
        assert!(std::error::Error::source(&err).is_none());

        // Rotating CLIENT_API_KEY while AUTH_PORT stays active must succeed.
        let mut rotated = base_config_json(false, vec!["p1,m1"]);
        rotated["PORT"] = json!(3456);
        rotated["AUTH_PORT"] = json!(3457);
        rotated["CLIENT_API_KEY"] = json!("key-2");
        write_config(&path, &rotated);

        let (next, warnings) = RuntimePolicy::reload_from_file(&path, client, &boot_infra, &prev)
            .expect("rotating CLIENT_API_KEY while AUTH_PORT is active must succeed");
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        let mut new_headers = axum::http::HeaderMap::new();
        new_headers.insert("x-api-key", "key-2".parse().unwrap());
        let mut old_headers = axum::http::HeaderMap::new();
        old_headers.insert("x-api-key", "key-1".parse().unwrap());
        let rotated_key = next.config.client_api_key().expect("rotated key");
        assert!(rotated_key.authorizes(&new_headers));
        assert!(!rotated_key.authorizes(&old_headers));
    }

    #[test]
    fn reload_diffs_against_boot_infra_not_previous_policy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut booted = base_config_json(false, vec!["p1,m1"]);
        booted["PORT"] = json!(3456);
        booted["API_TIMEOUT_MS"] = json!(30_000);
        write_config(&path, &booted);

        let initial_config = Config::from_file(path.to_str().unwrap()).unwrap();
        let boot_infra = BootInfraSummary::from_config(&initial_config);
        let prev = RuntimePolicy::from_config(initial_config).unwrap();
        let client = prev.config.http_client().clone();

        // Reload 1: change PORT, API_TIMEOUT_MS, PROXY_URL, and DebugCapture -> all warn.
        let mut drifted = base_config_json(false, vec!["p1,m1"]);
        drifted["PORT"] = json!(4567);
        drifted["API_TIMEOUT_MS"] = json!(45_000);
        drifted["PROXY_URL"] = json!("http://secret-user:secret-pass@127.0.0.1:8888");
        drifted["DebugCapture"] = json!({ "enabled": true });
        write_config(&path, &drifted);

        let (after_one, warnings_one) =
            RuntimePolicy::reload_from_file(&path, client.clone(), &boot_infra, &prev)
                .expect("reload 1 succeeds");
        assert!(
            warnings_one.iter().any(|w| w.contains("PORT")),
            "{warnings_one:?}"
        );
        assert!(
            warnings_one.iter().any(|w| w.contains("API_TIMEOUT_MS")),
            "{warnings_one:?}"
        );
        let proxy_warning = warnings_one
            .iter()
            .find(|w| w.contains("PROXY_URL"))
            .expect("expected PROXY_URL warning");
        assert!(
            !proxy_warning.contains("secret-pass"),
            "PROXY_URL warning must not leak credentials: {proxy_warning}"
        );
        assert!(
            warnings_one.iter().any(|w| w.contains("DebugCapture")),
            "{warnings_one:?}"
        );

        // Reload 2: keep the drifted values unchanged -> still warns relative to boot_infra!
        let (after_two, warnings_two) =
            RuntimePolicy::reload_from_file(&path, client.clone(), &boot_infra, &after_one)
                .expect("reload 2 succeeds");
        assert!(
            warnings_two.iter().any(|w| w.contains("PORT")),
            "ongoing PORT drift must keep warning: {warnings_two:?}"
        );
        assert!(
            warnings_two.iter().any(|w| w.contains("API_TIMEOUT_MS")),
            "ongoing API_TIMEOUT_MS drift must keep warning: {warnings_two:?}"
        );
        assert!(
            warnings_two.iter().any(|w| w.contains("PROXY_URL")),
            "ongoing PROXY_URL drift must keep warning: {warnings_two:?}"
        );
        assert!(
            warnings_two.iter().any(|w| w.contains("DebugCapture")),
            "ongoing DebugCapture drift must keep warning: {warnings_two:?}"
        );

        // Reload 3: revert everything back to the live boot values -> zero warnings!
        write_config(&path, &booted);
        let (_after_three, warnings_three) =
            RuntimePolicy::reload_from_file(&path, client, &boot_infra, &after_two)
                .expect("reload 3 succeeds");
        assert!(
            warnings_three.is_empty(),
            "reverting to live boot values must clear all warnings: {warnings_three:?}"
        );
    }

    #[test]
    fn runtime_policy_logs_aggregate_external_plugin_count() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct BufWriter(Arc<Mutex<Vec<u8>>>);

        struct Guard<'a>(&'a Mutex<Vec<u8>>);
        impl Write for Guard<'_> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
            type Writer = Guard<'a>;
            fn make_writer(&'a self) -> Self::Writer {
                Guard(&self.0)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        write_config(&path, &base_config_json(false, vec!["p1,m1"]));
        let config = Config::from_file(path.to_str().unwrap()).unwrap();

        let writer = BufWriter::default();
        // Register two active scoped subscribers so tracing-core leaves its
        // `has_just_one` fast path (`LOCKED_DISPATCHERS.len() > 1`); otherwise a
        // concurrent test thread with `NoSubscriber` registering this callsite
        // first can cache `Interest::never()` globally.
        let _multi_dispatch_guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_writer(std::io::sink)
                .finish(),
        );
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            let _policy = RuntimePolicy::from_config(config).unwrap();
        });

        let logged = String::from_utf8(writer.0.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("Transformer registry: 0 external plugin(s) registered"),
            "expected aggregate external plugin count log, got: {logged}"
        );
    }
}
