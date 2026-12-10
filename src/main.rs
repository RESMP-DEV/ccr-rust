// SPDX-License-Identifier: AGPL-3.0-or-later
use anyhow::{anyhow, Result};
use axum::{
    extract::{DefaultBodyLimit, State},
    routing::{get, post},
    Router,
};
#[cfg(feature = "telemetry")]
use ccr_rust::telemetry;
use clap::{Parser, Subcommand};
#[cfg(feature = "telemetry")]
use opentelemetry::trace::TracerProvider;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::signal::ctrl_c;
#[cfg(unix)]
use tokio::signal::unix::{signal, SignalKind};
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, Layer};

mod config {
    pub use ccr_rust::config::*;
}
#[cfg(feature = "dashboard")]
mod dashboard {
    pub use ccr_rust::dashboard::*;
}
mod frontend {
    // frontend module re-exports are used by downstream consumers
}
mod metrics {
    pub use ccr_rust::metrics::*;
}
mod router {
    pub use ccr_rust::router::*;
}
mod routing {
    pub use ccr_rust::routing::*;
}
mod transformer {
    pub use ccr_rust::transformer::*;
}

use crate::config::Config;
use ccr_rust::debug_capture::DebugCapture;
use router::AppState;
use routing::EwmaTracker;
use transformer::TransformerRegistry;

const CLI_EXAMPLES: &str = "\
Examples:
  ccr-rust start                          Start the router on 127.0.0.1:3456
  ccr-rust start --host 0.0.0.0 -p 8080   Start on a custom address and port
  ccr-rust --config /etc/ccr/config.json start
                                          Start with an alternate config file
  ccr-rust validate                       Check config syntax without starting
  ccr-rust status                         Verify the router is running
  ccr-rust dashboard                      Live terminal dashboard

Config is read from ~/.claude-code-router/config.json by default
(override with --config or CCR_CONFIG). See docs/configuration.md.";

#[derive(Parser)]
#[command(name = "ccr-rust")]
#[command(
    about = "Multi-provider LLM router with automatic failover, streaming, and observability"
)]
#[command(after_help = CLI_EXAMPLES)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Path to config file (global option)
    #[arg(short, long, env = "CCR_CONFIG", global = true)]
    config: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the CCR server (default when no subcommand is given)
    #[command(after_help = "\
Examples:
  ccr-rust start                          Start on 127.0.0.1:3456
  ccr-rust start --host 0.0.0.0 -p 8080   Listen on all interfaces, port 8080
  ccr-rust start --max-streams 0          Allow unlimited concurrent streams")]
    Start {
        /// Server host
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// Server port
        #[arg(short, long, default_value = "3456")]
        port: u16,

        /// Maximum concurrent streams (0 = unlimited)
        #[arg(long, env = "CCR_MAX_STREAMS", default_value = "512")]
        max_streams: usize,

        /// Graceful shutdown timeout in seconds
        #[arg(long, default_value = "30")]
        shutdown_timeout: u64,
    },
    /// Check if server is running
    #[command(after_help = "Example:\n  ccr-rust status --host 10.0.0.5 -p 3456")]
    Status {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(short, long, default_value = "3456")]
        port: u16,
    },
    /// Validate config file syntax and providers
    #[command(after_help = "Example:\n  ccr-rust --config examples/config.minimal.json validate")]
    Validate,
    /// List the effective transformer plugin set (built-in, config, drop-in)
    #[command(after_help = "\
Examples:
  ccr-rust plugins                        Effective plugin set for the default config
  ccr-rust --config my.json plugins       Effective plugin set for one config file
  ccr-rust plugins --json                 Machine-readable report")]
    Plugins {
        /// Emit one JSON array instead of human-readable text
        #[arg(long)]
        json: bool,
    },
    /// Diagnose config, provider credentials/catalogs, and listener health
    #[command(after_help = "\
Examples:
  ccr-rust doctor                        Probe default listener on 127.0.0.1:3456
  ccr-rust doctor --json                 Machine-readable report
  ccr-rust doctor --skip-providers       Config + listener only, no network probes
  ccr-rust doctor -p 3457                Probe a specific listener port")]
    Doctor {
        /// Listener host to probe
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// Listener port to probe
        #[arg(short, long, default_value = "3456")]
        port: u16,

        /// Per-probe timeout in seconds
        #[arg(long, default_value = "10")]
        timeout: u64,

        /// Skip live provider credential/catalog probes (config + listener only)
        #[arg(long)]
        skip_providers: bool,

        /// Emit one JSON report instead of human-readable text
        #[arg(long)]
        json: bool,
    },
    /// Inspect saved worker runs without loading full transcripts
    Workers(ccr_rust::workers::WorkerArgs),
    #[cfg(feature = "dashboard")]
    /// Launch interactive TUI dashboard
    #[command(after_help = "\
Examples:
  ccr-rust dashboard                      Dashboard for a local router
  ccr-rust dashboard --host 10.0.0.5      Dashboard for a remote router
                                          (also: CCR_DASHBOARD_HOST/CCR_DASHBOARD_PORT)")]
    Dashboard {
        /// Tracker host (override with CCR_DASHBOARD_HOST env var)
        #[arg(long, env = "CCR_DASHBOARD_HOST", default_value = "127.0.0.1")]
        host: String,

        /// Tracker port (override with CCR_DASHBOARD_PORT env var)
        #[arg(short, long, env = "CCR_DASHBOARD_PORT", default_value = "3456")]
        port: u16,
    },
    /// Show version and build info
    Version,
    /// Clear persisted CCR stats in Redis for a prefix.
    #[command(after_help = "\
Examples:
  ccr-rust clear-stats                    Use Persistence settings from config
  ccr-rust clear-stats --redis-url redis://127.0.0.1:6379/0 --redis-prefix ccr-rust:persistence:v1")]
    ClearStats {
        /// Redis URL override (defaults to Persistence.redis_url or CCR_REDIS_URL)
        #[arg(long, env = "CCR_REDIS_URL")]
        redis_url: Option<String>,

        /// Redis key prefix override (defaults to Persistence.redis_prefix)
        #[arg(long)]
        redis_prefix: Option<String>,
    },
    /// Run as an MCP (Model Context Protocol) server
    Mcp {
        #[arg(long, default_value = "low")]
        level: String,
        #[arg(long = "wrap", num_args = 1)]
        backends: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        include: Option<Vec<String>>,
        #[arg(long, value_delimiter = ',')]
        exclude: Option<Vec<String>>,
    },
    /// Run as a shared MCP daemon (HTTP transport, native tools)
    #[command(after_help = "\
Examples:
  export CCR_MCP_AUTH_TOKEN=\"a-private-random-token\"
  ccr-rust mcp-daemon                     Serve on 127.0.0.1:3457 with bearer auth
  ccr-rust mcp-daemon --pyright-root /path/to/project \\
    --pyright-workspace-dir ~/.cache/ccr-rust/pyright-workspaces")]
    McpDaemon {
        /// Daemon port
        #[arg(short, long, default_value = "3457")]
        port: u16,

        /// Listen address
        #[arg(long, default_value = "127.0.0.1", env = "CCR_MCP_DAEMON_HOST")]
        host: String,

        /// Bearer token required by the health and MCP endpoints
        #[arg(long, env = "CCR_MCP_AUTH_TOKEN", hide_env_values = true)]
        auth_token: String,

        /// Directory for memory graph persistence
        #[arg(long, env = "CCR_MCP_MEMORY_DIR")]
        memory_dir: Option<String>,

        /// Project root for Pyright type-checking
        #[arg(long, env = "PYRIGHT_PROJECT_ROOT")]
        pyright_root: Option<String>,

        /// Private directory for ephemeral Pyright request workspaces
        #[arg(long, env = "CCR_MCP_PYRIGHT_WORKSPACE_DIR")]
        pyright_workspace_dir: Option<String>,
    },
    /// List and analyze debug captures.
    #[command(after_help = "\
Examples:
  ccr-rust captures --stats               Aggregate capture statistics
  ccr-rust captures -p minimax -l 10      10 most recent captures for 'minimax'
  ccr-rust captures --full                Include full request/response bodies")]
    Captures {
        /// Filter by provider name (e.g., "minimax")
        #[arg(short, long)]
        provider: Option<String>,

        /// Maximum number of captures to list
        #[arg(short, long, default_value = "20")]
        limit: usize,

        /// Show statistics instead of individual captures
        #[arg(long)]
        stats: bool,

        /// Output capture directory (override config)
        #[arg(long)]
        output_dir: Option<String>,

        /// Show full response body (by default truncated)
        #[arg(long)]
        full: bool,
    },
}

fn show_version() {
    println!("ccr-rust {}", env!("CARGO_PKG_VERSION"));
    #[cfg(debug_assertions)]
    println!("Build: debug");
    #[cfg(not(debug_assertions))]
    println!("Build: release");
    println!("Features: streaming, ewma-routing, transformers, rate-limiting");
}

fn resolve_redis_target(
    config_path: &str,
    redis_url_override: Option<String>,
    redis_prefix_override: Option<String>,
) -> anyhow::Result<(String, String)> {
    let config = Config::from_file(config_path)?;
    let persistence = config.persistence();

    let redis_url = redis_url_override
        .or_else(|| persistence.redis_url.clone())
        .or_else(|| std::env::var("CCR_REDIS_URL").ok())
        .ok_or_else(|| {
            anyhow!(
                "No Redis URL configured. Set Persistence.redis_url, CCR_REDIS_URL, or pass --redis-url."
            )
        })?;

    let redis_prefix = redis_prefix_override.unwrap_or_else(|| persistence.redis_prefix.clone());

    Ok((redis_url, redis_prefix))
}

fn clear_stats(
    config_path: &str,
    redis_url_override: Option<String>,
    redis_prefix_override: Option<String>,
) -> anyhow::Result<()> {
    let (redis_url, redis_prefix) =
        resolve_redis_target(config_path, redis_url_override, redis_prefix_override)?;
    let deleted = metrics::clear_redis_persistence(&redis_url, &redis_prefix)?;
    println!(
        "Cleared {} Redis key(s) for prefix '{}'",
        deleted, redis_prefix
    );
    Ok(())
}

fn list_captures(
    config_path: &str,
    provider: Option<String>,
    limit: usize,
    stats: bool,
    output_dir_override: Option<String>,
    full: bool,
) -> anyhow::Result<()> {
    let config = Config::from_file(config_path)?;
    let mut debug_config = config.debug_capture().clone();

    // Override output directory if specified
    if let Some(dir) = output_dir_override {
        debug_config.output_dir = dir;
    }

    // Create a capture manager to read existing captures
    debug_config.enabled = true; // Enable to read directory
    let capture = DebugCapture::new(debug_config)?;

    if stats {
        // Show statistics
        let stats = capture.get_stats()?;
        println!("Debug Capture Statistics");
        println!("========================");
        println!("Total captures: {}", stats.total_captures);
        println!("Successful: {}", stats.success_count);
        println!("Errors: {}", stats.error_count);
        println!("Avg latency: {}ms", stats.avg_latency_ms);
        println!("\nBy provider:");
        for (prov, count) in &stats.by_provider {
            println!("  {}: {}", prov, count);
        }
    } else {
        // List individual captures
        let captures = capture.list_captures(provider.as_deref(), limit)?;

        if captures.is_empty() {
            println!(
                "No captures found{}",
                provider
                    .as_ref()
                    .map(|p| format!(" for provider '{}'", p))
                    .unwrap_or_default()
            );
            return Ok(());
        }

        println!(
            "Recent Captures{} ({} found)",
            provider
                .as_ref()
                .map(|p| format!(" for '{}'", p))
                .unwrap_or_default(),
            captures.len()
        );
        println!("{}", "=".repeat(60));

        for cap in captures {
            println!(
                "\n[{}] {} @ {}",
                cap.request_id, cap.provider, cap.timestamp
            );
            println!("  Tier: {}, Model: {}", cap.tier_name, cap.model);
            println!(
                "  Status: {} ({}) - {}ms",
                cap.response_status,
                if cap.success { "OK" } else { "FAILED" },
                cap.latency_ms
            );
            println!("  URL: {}", cap.url);

            if let Some(ref error) = cap.error {
                println!("  Error: {}", error);
            }

            if full {
                println!("  Request:");
                if let Ok(pretty) = serde_json::to_string_pretty(&cap.request_body) {
                    for line in pretty.lines() {
                        println!("    {}", line);
                    }
                }
                println!(
                    "  Response ({} bytes{}):",
                    cap.response_body.len(),
                    if cap.response_truncated {
                        ", truncated"
                    } else {
                        ""
                    }
                );
                // Try to pretty-print if it's JSON
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&cap.response_body) {
                    if let Ok(pretty) = serde_json::to_string_pretty(&json) {
                        for line in pretty.lines() {
                            println!("    {}", line);
                        }
                    }
                } else {
                    // Print as-is
                    for line in cap.response_body.lines().take(20) {
                        println!("    {}", line);
                    }
                }
            } else {
                // Show truncated response preview
                let preview: String = cap.response_body.chars().take(200).collect();
                if !preview.is_empty() {
                    println!(
                        "  Response preview: {}{}",
                        preview.replace('\n', " "),
                        if cap.response_body.len() > 200 {
                            "..."
                        } else {
                            ""
                        }
                    );
                }
            }
        }
    }

    Ok(())
}

async fn run_server(
    config_path: &str,
    host: String,
    port: u16,
    max_streams: usize,
    shutdown_timeout: u64,
    telemetry_enabled: bool,
) -> anyhow::Result<()> {
    let config = Config::from_file(config_path)?;
    config.validate_build_support()?;
    tracing::info!("Loaded config from {}", config_path);
    tracing::info!("Tier order: {:?}", config.backend_tiers());
    tracing::info!("Max concurrent streams: {}", max_streams);
    tracing::info!("Shutdown timeout: {}s", shutdown_timeout);

    let ewma_tracker = std::sync::Arc::new(EwmaTracker::new());
    metrics::init_persistence(config.persistence(), &ewma_tracker)?;

    // Initialize debug capture if enabled
    let debug_capture = if config.debug_capture().enabled {
        match DebugCapture::new(config.debug_capture().clone()) {
            Ok(capture) => Some(Arc::new(capture)),
            Err(e) => {
                tracing::warn!("Failed to initialize debug capture: {}", e);
                None
            }
        }
    } else {
        None
    };

    let auth_host = config.auth_host().to_string();
    let auth_port = config.auth_port();
    validate_boot_auth_listener(auth_port, config.client_api_key().is_some(), port)?;

    let state = AppState::from_config(config)?
        .with_ewma_tracker(ewma_tracker)
        .with_max_streams(max_streams)
        .with_shutdown_timeout(shutdown_timeout)
        .with_debug_capture(debug_capture);
    let max_request_body_bytes = state.max_request_body_bytes;
    let abs_config_path = ccr_rust::reload::resolve_reload_path(config_path);
    let reload_coordinator = Arc::new(ccr_rust::reload::ReloadCoordinator::new(
        abs_config_path,
        state.clone(),
    ));
    let shutdown_token = tokio_util::sync::CancellationToken::new();
    #[cfg(unix)]
    let sighup_handle =
        ccr_rust::reload::spawn_sighup_handler(reload_coordinator.clone(), shutdown_token.clone());

    let addr = SocketAddr::from((host.parse::<std::net::IpAddr>()?, port));
    let auth_addr = auth_port.map(|auth_port| {
        SocketAddr::from((
            auth_host
                .parse::<std::net::IpAddr>()
                .expect("validated AUTH_HOST"),
            auth_port,
        ))
    });

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let auth_listener = match auth_addr {
        Some(addr) => {
            let listener = tokio::net::TcpListener::bind(addr).await?;
            tracing::info!(
                "CCR-Rust authenticated API listener on {addr}; present CLIENT_API_KEY as a \
                 Bearer token or x-api-key"
            );
            Some(listener)
        }
        None => None,
    };
    tracing::info!("CCR-Rust local listener on {addr}; client API key is not required here");

    let local_reload = local_reload_coordinator(addr, &reload_coordinator);

    let local_app = build_router(
        state.clone(),
        false,
        max_request_body_bytes,
        telemetry_enabled,
        local_reload,
    );
    let local_server =
        axum::serve(listener, local_app).with_graceful_shutdown(shutdown_signal(shutdown_timeout));
    let serve_result = if let Some(auth_listener) = auth_listener {
        let auth_app = build_router(state, true, max_request_body_bytes, telemetry_enabled, None);
        let auth_server = axum::serve(auth_listener, auth_app)
            .with_graceful_shutdown(shutdown_signal(shutdown_timeout));
        tokio::try_join!(local_server, auth_server).map(|_| ())
    } else {
        local_server.await
    };

    let drain_timeout = std::time::Duration::from_secs(shutdown_timeout.clamp(1, 5));
    shutdown_token.cancel();
    #[cfg(unix)]
    if let Some(handle) = sighup_handle {
        if tokio::time::timeout(drain_timeout, handle).await.is_err() {
            tracing::warn!(
                timeout_secs = drain_timeout.as_secs(),
                "SIGHUP handler did not finish within shutdown drain timeout"
            );
        }
    }
    if tokio::time::timeout(drain_timeout, reload_coordinator.shutdown())
        .await
        .is_err()
    {
        tracing::warn!(
            timeout_secs = drain_timeout.as_secs(),
            "Reload coordinator shutdown exceeded drain timeout; forcing exit"
        );
    }
    serve_result?;

    Ok(())
}

fn local_reload_coordinator(
    addr: SocketAddr,
    coordinator: &Arc<ccr_rust::reload::ReloadCoordinator>,
) -> Option<Arc<ccr_rust::reload::ReloadCoordinator>> {
    if addr.ip().is_loopback() {
        Some(coordinator.clone())
    } else {
        tracing::warn!(
            %addr,
            "Disabling unauthenticated POST /admin/reload on non-loopback listener; use SIGHUP instead"
        );
        None
    }
}

fn validate_boot_auth_listener(
    auth_port: Option<u16>,
    has_client_api_key: bool,
    port: u16,
) -> anyhow::Result<()> {
    if auth_port.is_some() && !has_client_api_key {
        anyhow::bail!(
            "AUTH_PORT is configured without CLIENT_API_KEY; refusing to bind an authenticated \
             listener that would reject all traffic"
        );
    }
    if auth_port == Some(port) {
        anyhow::bail!("AUTH_PORT must differ from the local PORT {port}");
    }
    Ok(())
}

fn build_router(
    state: AppState,
    authenticated: bool,
    max_request_body_bytes: usize,
    telemetry_enabled: bool,
    reload_coordinator: Option<Arc<ccr_rust::reload::ReloadCoordinator>>,
) -> Router {
    let app = Router::new()
        .route("/v1/messages", post(router::handle_messages))
        .route(
            "/v1/chat/completions",
            post(router::handle_chat_completions),
        )
        .route("/v1/responses", post(router::handle_responses))
        .route("/v1/models", get(router::list_models))
        .route(
            "/preset/:name/v1/messages",
            post(router::handle_preset_messages),
        )
        .route("/v1/presets", get(router::list_presets))
        .route("/v1/latencies", get(latencies_handler))
        .route("/v1/usage", get(metrics::usage_handler))
        .route("/v1/token-drift", get(metrics::token_drift_handler))
        .route("/v1/token-audit", get(metrics::token_audit_handler))
        .route("/v1/throughput", get(metrics::throughput_handler))
        .route(
            "/v1/frontend-metrics",
            get(metrics::frontend_metrics_handler),
        )
        .route("/v1/tool-metrics", get(metrics::tool_metrics_handler))
        .route("/health", get(router::health))
        .route("/metrics", get(metrics::metrics_handler));
    let app = if authenticated {
        app.route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            router::require_client_auth,
        ))
    } else if let Some(coordinator) = reload_coordinator {
        app.route(
            "/admin/reload",
            post(ccr_rust::reload::handle_admin_reload).with_state(coordinator),
        )
    } else {
        app
    };
    let app = app
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .layer(DefaultBodyLimit::max(max_request_body_bytes))
        .with_state(state);
    #[cfg(feature = "telemetry")]
    return telemetry::instrument(app, telemetry_enabled);
    #[cfg(not(feature = "telemetry"))]
    {
        let _ = telemetry_enabled;
        app
    }
}

fn validate_config(config_path: &str) -> anyhow::Result<()> {
    println!("Validating: {}", config_path);

    let config = Config::from_file(config_path)?;
    config.validate_build_support()?;

    let providers = config.providers();
    println!("✓ {} provider(s)", providers.len());
    for p in providers {
        println!("  - {}: {} model(s)", p.name, p.models.len());
    }

    let tiers = config.backend_tiers();
    if config.client_api_key().is_some() {
        println!("✓ Client API key authentication enabled");
    }
    println!("✓ {} tier(s)", tiers.len());
    for tier in &tiers {
        println!("  - {}", tier);
    }

    // retrySweeps invariants (sweepCooldownMs > 0 when enabled) are enforced
    // in Config::from_file, shared by every entry point.

    println!("\n✓ Configuration valid");
    Ok(())
}

/// Report the effective transformer plugin set for a config: built-in
/// transformers plus the external plugins resolved from `Plugins`
/// (declarations and the drop-in directory). The same resolution registers
/// plugins at server start, so this listing is what the router runs.
fn list_plugins(config_path: &str, json: bool) -> anyhow::Result<()> {
    let config = Config::from_file(config_path)?;

    let registry = TransformerRegistry::new();
    let mut rows: Vec<PluginRow> = registry
        .reserved_names()
        .into_iter()
        .map(|name| PluginRow {
            name,
            source: "builtin".to_string(),
            command: String::new(),
            stages: String::new(),
            on_error: String::new(),
            timeout_ms: None,
        })
        .collect();

    let builtin_names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
    for plugin in transformer::resolve_plugins(config.plugins(), &builtin_names) {
        rows.push(PluginRow {
            name: plugin.name,
            source: plugin.source.label().to_string(),
            command: plugin.spec.command.clone(),
            stages: plugin.spec.stages.label().to_string(),
            on_error: plugin.spec.on_error.label().to_string(),
            timeout_ms: Some(plugin.spec.timeout_ms),
        });
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));

    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    println!("Plugins for {} ({} entries):", config_path, rows.len());
    for row in &rows {
        if row.source == "builtin" {
            println!("  {:<24} builtin", row.name);
        } else {
            println!(
                "  {:<24} {:<9} stages={} on_error={} timeout={}ms  {}",
                row.name,
                row.source,
                row.stages,
                row.on_error,
                row.timeout_ms.unwrap_or_default(),
                row.command
            );
        }
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct PluginRow {
    name: String,
    source: String,
    command: String,
    stages: String,
    on_error: String,
    timeout_ms: Option<u64>,
}

async fn run_doctor(
    config_path: &str,
    host: &str,
    port: u16,
    timeout: std::time::Duration,
    skip_providers: bool,
    json: bool,
) -> anyhow::Result<()> {
    let report = ccr_rust::doctor::run(config_path, host, port, timeout, skip_providers).await?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        render_doctor(&report);
    }

    if !report.ok {
        anyhow::bail!("doctor found one or more problems");
    }
    Ok(())
}

fn render_doctor(report: &ccr_rust::doctor::DoctorReport) {
    use ccr_rust::doctor::ProviderStatus;
    println!("Doctor: {}", report.config_path);
    println!(
        "{} config parsed; {} unresolved tier(s)",
        if report.config_valid {
            "\u{2713}"
        } else {
            "\u{2717}"
        },
        report.unresolved_tiers.len()
    );
    for tier in &report.unresolved_tiers {
        println!("  \u{2717} tier '{tier}' names no configured provider/model");
    }
    if report.providers.is_empty() {
        println!("\u{2022} provider probes skipped");
    } else {
        println!("Providers:");
        for p in &report.providers {
            let mark = match p.status {
                ProviderStatus::Ok => "\u{2713}",
                ProviderStatus::NoCatalog => "\u{25cb}",
                ProviderStatus::Error => "\u{2717}",
            };
            println!(
                "  {mark} {} ({}){}",
                p.name,
                p.protocol,
                p.http_status
                    .map(|c| format!(" HTTP {c}"))
                    .unwrap_or_default()
            );
            println!("      {}", p.detail);
            if !p.stale_models.is_empty() {
                println!(
                    "      \u{26a0} pinned but absent from live catalog: {}",
                    p.stale_models.join(", ")
                );
            }
        }
    }
    println!("Listener: {}", report.listener.url);
    println!(
        "  {} {}",
        if report.listener.healthy {
            "\u{2713}"
        } else if !report.listener.reachable {
            "\u{25cb}"
        } else {
            "\u{2717}"
        },
        report.listener.detail
    );
    if !report.warnings.is_empty() {
        println!("Warnings:");
        for w in &report.warnings {
            println!("  \u{26a0} {w}");
        }
    }
    println!(
        "\n{} doctor {}",
        if report.ok { "\u{2713}" } else { "\u{2717}" },
        if report.ok {
            "healthy"
        } else {
            "found problems"
        }
    );
}

async fn check_status(host: &str, port: u16) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let url = format!("http://{}:{}/health", host, port);

    match client
        .get(&url)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            println!("✓ CCR-Rust running on {}:{}", host, port);

            // Fetch latencies
            let lat_url = format!("http://{}:{}/v1/latencies", host, port);
            if let Ok(lat_resp) = client.get(&lat_url).send().await {
                if let Ok(json) = lat_resp.json::<serde_json::Value>().await {
                    println!("Latencies: {}", serde_json::to_string_pretty(&json)?);
                }
            }
            Ok(())
        }
        Ok(resp) => {
            eprintln!("✗ Server returned: {}", resp.status());
            anyhow::bail!("server returned {}", resp.status());
        }
        Err(e) => {
            eprintln!("✗ Not running: {}", e);
            Err(anyhow!("not running: {e}"))
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    #[cfg(feature = "telemetry")]
    let telemetry_provider = if matches!(&cli.command, None | Some(Commands::Start { .. })) {
        telemetry::initialize_provider(telemetry::provider_from_env).await
    } else {
        None
    };
    #[cfg(feature = "telemetry")]
    let telemetry_layer = telemetry_provider.as_ref().map(|provider| {
        tracing_opentelemetry::layer()
            .with_tracer(provider.tracer("ccr-rust"))
            .with_location(false)
            .with_threads(false)
            .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                metadata.target() == "ccr_telemetry"
            }))
    });
    #[cfg(feature = "telemetry")]
    let telemetry_enabled = telemetry_provider.is_some();
    #[cfg(not(feature = "telemetry"))]
    let telemetry_enabled = false;
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "ccr_rust=info,tower_http=info".into()),
            ),
    );
    #[cfg(feature = "telemetry")]
    let subscriber = subscriber.with(telemetry_layer);
    subscriber.init();
    let config_path = cli
        .config
        .map(|p| shellexpand::tilde(&p).to_string())
        .unwrap_or_else(|| shellexpand::tilde("~/.claude-code-router/config.json").to_string());

    let dispatch_result: Result<()> = async {
        match cli.command {
            Some(Commands::Start {
                host,
                port,
                max_streams,
                shutdown_timeout,
            }) => {
                run_server(
                    &config_path,
                    host,
                    port,
                    max_streams,
                    shutdown_timeout,
                    telemetry_enabled,
                )
                .await?;
            }
            None => {
                run_server(
                    &config_path,
                    "127.0.0.1".into(),
                    3456,
                    512,
                    30,
                    telemetry_enabled,
                )
                .await?;
            }
            Some(Commands::Status { host, port }) => {
                check_status(&host, port).await?;
            }
            Some(Commands::Validate) => {
                validate_config(&config_path)?;
            }
            Some(Commands::Plugins { json }) => {
                list_plugins(&config_path, json)?;
            }
            Some(Commands::Doctor {
                host,
                port,
                timeout,
                skip_providers,
                json,
            }) => {
                run_doctor(
                    &config_path,
                    &host,
                    port,
                    std::time::Duration::from_secs(timeout),
                    skip_providers,
                    json,
                )
                .await?;
            }
            Some(Commands::Workers(args)) => ccr_rust::workers::run(args)?,
            #[cfg(feature = "dashboard")]
            Some(Commands::Dashboard { host, port }) => {
                dashboard::run_dashboard(host, port)?;
            }
            Some(Commands::Version) => {
                show_version();
            }
            Some(Commands::ClearStats {
                redis_url,
                redis_prefix,
            }) => {
                clear_stats(&config_path, redis_url, redis_prefix)?;
            }
            Some(Commands::Mcp {
                level,
                backends,
                include,
                exclude,
            }) => {
                ccr_rust::mcp::server::run(ccr_rust::mcp::server::McpArgs {
                    level,
                    backends,
                    include,
                    exclude,
                })
                .await?;
            }
            Some(Commands::McpDaemon {
                port,
                host,
                auth_token,
                memory_dir,
                pyright_root,
                pyright_workspace_dir,
            }) => {
                ccr_rust::mcp::daemon::run(ccr_rust::mcp::daemon::DaemonArgs {
                    port,
                    host,
                    auth_token,
                    memory_dir: memory_dir.map(std::path::PathBuf::from),
                    pyright_root: pyright_root.map(std::path::PathBuf::from),
                    pyright_workspace_dir: pyright_workspace_dir.map(std::path::PathBuf::from),
                    jina_api_key: None,
                    jina_search_base: None,
                    jina_reader_base: None,
                })
                .await?;
            }
            Some(Commands::Captures {
                provider,
                limit,
                stats,
                output_dir,
                full,
            }) => {
                list_captures(&config_path, provider, limit, stats, output_dir, full)?;
            }
        }
        Ok(())
    }
    .await;

    #[cfg(feature = "telemetry")]
    {
        telemetry::finish_command(telemetry_provider, dispatch_result).await
    }
    #[cfg(not(feature = "telemetry"))]
    {
        dispatch_result
    }
}

async fn shutdown_signal(timeout: u64) {
    let ctrl_c = async { ctrl_c().await.expect("failed to listen for ctrl+c") };
    #[cfg(unix)]
    let terminate = async {
        signal(SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("Received SIGINT"),
        _ = terminate => tracing::info!("Received SIGTERM"),
    }
    tracing::info!(
        "Received shutdown signal, draining connections (timeout {}s)...",
        timeout
    );
}

async fn latencies_handler(State(state): State<AppState>) -> impl axum::response::IntoResponse {
    axum::Json(metrics::get_latency_entries(&state.ewma_tracker))
}

#[cfg(test)]
mod client_listener_tests {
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
}
