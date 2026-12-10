// SPDX-License-Identifier: AGPL-3.0-or-later

//! Hot-reloadable routing policy bundle (`RuntimePolicy`), boot-only config
//! diff detection (`BootInfraSummary`), and typed reload failures.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;

use super::types::PersistenceConfig;
use super::Config;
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
}

impl fmt::Display for ReloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigLoad(err) => write!(f, "failed to load config: {err}"),
            Self::BuildSupport(err) => write!(f, "unsupported build configuration: {err}"),
        }
    }
}

impl std::error::Error for ReloadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ConfigLoad(err) | Self::BuildSupport(err) => Some(err.as_ref()),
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
    pub max_request_body_bytes: usize,
    pub pool_max_idle_per_host: usize,
    pub pool_idle_timeout_ms: u64,
    pub persistence: PersistenceConfig,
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
            max_request_body_bytes: config.max_request_body_bytes(),
            pool_max_idle_per_host: file.pool_max_idle_per_host,
            pool_idle_timeout_ms: file.pool_idle_timeout_ms,
            persistence: file.persistence.clone(),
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
        let transformer_registry =
            Arc::new(TransformerRegistry::new_with_plugins(config.plugins()));
        let gp_router = build_gp_router(&config, None);
        Ok(Self {
            config: Arc::new(config),
            transformer_registry,
            gp_router,
        })
    }

    /// Reload configuration from `path` while reusing `http_client`, diffing
    /// boot-only settings against `previous`, and preserving the GP surrogate
    /// when both `gp_routing` and `backend_tiers()` are unchanged.
    pub fn reload_from_file(
        path: &Path,
        http_client: reqwest::Client,
        previous: &RuntimePolicy,
    ) -> std::result::Result<(Self, Vec<String>), ReloadError> {
        Self::load_from_file(path, http_client, Some(previous))
    }

    /// Load a [`RuntimePolicy`] from `path`, reusing `http_client` and
    /// optionally preserving unchanged GP state and collecting boot-only diff
    /// warnings relative to `prev_policy`.
    pub fn load_from_file(
        path: &Path,
        http_client: reqwest::Client,
        prev_policy: Option<&RuntimePolicy>,
    ) -> std::result::Result<(Self, Vec<String>), ReloadError> {
        let new_config =
            Config::from_file_reusing_client(path, http_client).map_err(ReloadError::ConfigLoad)?;
        new_config
            .validate_build_support()
            .map_err(ReloadError::BuildSupport)?;

        let warnings = prev_policy
            .map(|prev| {
                BootInfraSummary::from_config(&prev.config)
                    .diff_warnings(&BootInfraSummary::from_config(&new_config))
            })
            .unwrap_or_default();

        let transformer_registry =
            Arc::new(TransformerRegistry::new_with_plugins(new_config.plugins()));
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
        write_config(&path, &base_config_json(true, vec!["p1,m1", "p2,m2"]));

        let custom_client = reqwest::Client::builder()
            .user_agent("ccr-reload-pool-test/1.0")
            .build()
            .unwrap();
        let initial_config =
            Config::from_file_reusing_client(&path, custom_client.clone()).unwrap();
        let prev = RuntimePolicy::from_config(initial_config).unwrap();

        // Update provider base URL and add a model alias while keeping tiers and gpRouting identical.
        let mut updated = base_config_json(true, vec!["p1,m1", "p2,m2"]);
        updated["Providers"][0]["api_base_url"] = json!("http://127.0.0.1:9999/v1");
        updated["Router"]["modelAliases"] = json!({ "alias-m2": "p2,m2" });
        write_config(&path, &updated);

        let (next, warnings) =
            RuntimePolicy::reload_from_file(&path, custom_client, &prev).expect("reload succeeds");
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
        write_config(&path, &base_config_json(true, vec!["p2,m2", "p1,m1"]));
        let (reordered, _) =
            RuntimePolicy::reload_from_file(&path, next.config.http_client().clone(), &next)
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
        let prev = RuntimePolicy::from_config(initial_config).unwrap();

        let mut updated = base_config_json(false, vec!["p1,m1", "p2,m2"]);
        updated["PORT"] = json!(4567);
        updated["MAX_REQUEST_BODY_BYTES"] = json!(2_097_152);
        updated["Router"]["stickySessions"] = json!({ "enabled": true, "ttlMs": 120_000 });
        write_config(&path, &updated);

        let (next, warnings) =
            RuntimePolicy::reload_from_file(&path, prev.config.http_client().clone(), &prev)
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
        let prev = RuntimePolicy::from_config(initial_config).unwrap();
        let client = prev.config.http_client().clone();

        // Broken JSON
        std::fs::write(&path, b"{not valid json").unwrap();
        let err = RuntimePolicy::reload_from_file(&path, client.clone(), &prev)
            .expect_err("invalid JSON must fail");
        assert!(matches!(err, ReloadError::ConfigLoad(_)), "{err}");

        // Invalid router invariants (strictDirect + ignoreDirect)
        let mut invalid_router = base_config_json(false, vec!["p1,m1"]);
        invalid_router["Router"]["strictDirect"] = json!(true);
        invalid_router["Router"]["ignoreDirect"] = json!(true);
        write_config(&path, &invalid_router);
        let err = RuntimePolicy::reload_from_file(&path, client.clone(), &prev)
            .expect_err("conflicting router flags must fail");
        assert!(matches!(err, ReloadError::ConfigLoad(_)), "{err}");

        // Missing env var in credential
        let mut missing_env = base_config_json(false, vec!["p1,m1"]);
        missing_env["Providers"][0]["api_key"] = json!("${CCR_MISSING_POLICY_TEST_KEY}");
        write_config(&path, &missing_env);
        let err = RuntimePolicy::reload_from_file(&path, client.clone(), &prev)
            .expect_err("unexpanded credential must fail");
        assert!(matches!(err, ReloadError::ConfigLoad(_)), "{err}");

        // Invalid GP kplsDim (when `gp` feature is enabled)
        #[cfg(feature = "gp")]
        {
            let mut invalid_gp = base_config_json(true, vec!["p1,m1"]);
            invalid_gp["Router"]["gpRouting"]["kplsDim"] = json!(0);
            write_config(&path, &invalid_gp);
            let err = RuntimePolicy::reload_from_file(&path, client, &prev)
                .expect_err("kplsDim=0 must fail build support validation");
            assert!(matches!(err, ReloadError::BuildSupport(_)), "{err}");
        }
    }
}
