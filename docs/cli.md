# CLI Reference

## Overview

`ccr-rust` is the Claude Code Router server written in Rust. It provides request routing, rate limiting, and metrics collection for multiple LLM API backends.

## Usage

```bash
ccr-rust [GLOBAL_OPTIONS] <COMMAND> [COMMAND_OPTIONS]
```

## Global Options

| Option | Short | Environment | Default | Description |
|--------|-------|-------------|---------|-------------|
| `--config` | `-c` | `CCR_CONFIG` | `~/.claude-code-router/config.json` | Path to CCR config file |

## Commands

### `workers`
Inspect saved `codex-ccr-worker` runs offline, without contacting a model or
loading router credentials. See [Worker inspection](worker-inspection.md) for
the low-context agent workflow, output contract, and failure semantics.

```bash
ccr-rust workers list --limit 5
ccr-rust workers show latest --json
ccr-rust workers events RUN --after 0 --limit 10 --json
ccr-rust workers detail RUN CURSOR --max-chars 2000
```

`--runs-dir PATH` (or `CCR_WORKER_RUNS_DIR`) overrides
`~/.cache/ccr-worker-runs`. `--json` and `--runs-dir` work before or after the
subcommand. Runs can be selected by directory name, directory path, JSON
receipt path, or `latest`. Limits are validated: 1–100 events/runs, 1–16000
characters per preview. Inspection exits 0 on successful reads even when the
worker failed; invalid arguments exit 2 and operational errors exit 1.

### `start` (default)
Start the CCR server. This is the default command if no subcommand is specified.

```bash
ccr-rust start [OPTIONS]
```

| Option | Short | Environment | Default | Description |
|--------|-------|-------------|---------|-------------|
| `--host` | - | - | `127.0.0.1` | Server host to bind to |
| `--port` | `-p` | - | `3456` | Server port |
| `--max-streams` | - | `CCR_MAX_STREAMS` | `512` | GP feature normalizer scale for stream capacity (not an enforced concurrent stream cap; `0` sets the normalization capacity to the active stream count plus one, so 9 active streams give an idle ratio of 0.1) |
| `--shutdown-timeout` | - | - | `30` | Graceful shutdown timeout in seconds |

### `status`
Check if the CCR server is running.

```bash
ccr-rust status [OPTIONS]
```

| Option | Short | Environment | Default | Description |
|--------|-------|-------------|---------|-------------|
| `--host` | - | - | `127.0.0.1` | Server host to check |
| `--port` | `-p` | - | `3456` | Server port to check |
| `--client-api-key` | - | `CCR_CLIENT_API_KEY` | - | Client API key for authenticated observability endpoints |
| `--liveness-only` | - | - | `false` | Only check the unauthenticated `/health` liveness endpoint |

### `validate`
Validate configuration file syntax and providers.

```bash
ccr-rust validate
```

### `doctor`
Diagnose the full runtime in one read-only pass: config validity, per-provider
credential/catalog probes, and listener health. Unlike `validate` (config
syntax only) and `status` (liveness only), `doctor` contacts each provider's
model-listing endpoint with the same auth headers the dispatch path uses and
flags any configured model id that the live catalog no longer lists, so a
rotated or unlisted id (for example a vendor dropping a `-Preview` suffix) is
surfaced before a request silently serves a different deployment. Catalog
matching honors dispatch model canonicalization (including legacy MiniMax M3
aliases), provider `extra_headers` such as a required `User-Agent` are
preserved, and configuration checks include feature-dependent GP routing
support.

```bash
ccr-rust doctor                    # probe default listener on 127.0.0.1:3456
ccr-rust doctor --json             # machine-readable report
ccr-rust doctor --skip-providers   # config + listener only, no network probes
ccr-rust doctor -p 3457            # probe a specific listener port
```

| Option | Short | Default | Description |
|--------|-------|---------|-------------|
| `--host` | - | `127.0.0.1` | Listener host to probe |
| `--port` | `-p` | `3456` | Listener port to probe |
| `--timeout` | - | `10` | Per-probe timeout in seconds |
| `--skip-providers` | - | `false` | Skip live provider catalog probes |
| `--json` | - | `false` | Emit one JSON report instead of text |

Each provider reports `ok` (credential authenticated and catalog compared),
`no_catalog` (provider has no listing endpoint, e.g. HTTP 404/405, credential
not exercised), or `error` (rejected or unreachable). Stale models are a
warning, not a hard failure. An absent listener is also a warning so offline
config/provider diagnosis remains useful; `ok=false` is reserved for
credential errors, unsupported or invalid configuration, unresolved tiers, a
listener that answers `/health` with an HTTP error, or a listener whose
in-memory tier order is stale (restart pending). `doctor` never issues a
completion and never prints credentials or response bodies. Exit code is 0
when healthy and 1 when problems are found.

### `plugins`
List the effective transformer plugin set: built-in plugins plus the ones
contributed by the config file and by drop-in plugin directories.

```bash
ccr-rust plugins                        # effective plugin set for the default config
ccr-rust --config my.json plugins       # effective plugin set for one config file
ccr-rust plugins --json                 # machine-readable report
```

| Option | Environment | Description |
|--------|-------------|-------------|
| `--json` | none | Emit one JSON array of plugin rows instead of human-readable text |

Human-readable output names each plugin with its source (`builtin`, config, or
drop-in), its stages and `on_error` behavior, timeout, and command; `--json`
serializes the same rows (name, source, command, stages, on_error,
timeout_ms) as pretty-printed JSON.

### `dashboard`
Launch the interactive TUI dashboard (requires the default `dashboard` feature).

```bash
ccr-rust dashboard [OPTIONS]
```

| Option | Short | Environment | Default | Description |
|--------|-------|-------------|---------|-------------|
| `--host` | - | `CCR_DASHBOARD_HOST` | `127.0.0.1` | Router host to connect to |
| `--port` | `-p` | `CCR_DASHBOARD_PORT` | `3456` | Router port to connect to |

### `version`
Show version and build information.

```bash
ccr-rust version
```

### `captures`
List and analyze debug captures (requires `DebugCapture.enabled=true` in config).

```bash
ccr-rust captures [OPTIONS]
```

| Option | Short | Default | Description |
|--------|-------|---------|-------------|
| `--provider` | `-p` | - | Filter by provider name |
| `--limit` | `-l` | `20` | Maximum captures to list |
| `--stats` | - | `false` | Show aggregate statistics instead of individual captures |
| `--output-dir` | - | config value | Capture directory override |
| `--full` | - | `false` | Show full request/response bodies |

### `mcp`
Run as a stdio MCP (Model Context Protocol) server, optionally wrapping other MCP backends.

```bash
ccr-rust mcp [OPTIONS]
```

| Option | Description |
|--------|-------------|
| `--level` | Compression level (`none`, `low`, `medium`/`light`, `minimal`/`min`/`high`/`aggressive`; default `low`). `none` clears each tool's description and input schema; `low` preserves both. The client receives these altered fields in `tools/list`. |
| `--wrap <backend>` | Wrap another MCP backend (repeatable; `num_args = 1`) |
| `--include <tools>` | Comma-separated tool allowlist |
| `--exclude <tools>` | Comma-separated tool denylist |

### `mcp-daemon`
Run as a shared MCP daemon over HTTP with native tools. Requires a bearer token.

```bash
ccr-rust mcp-daemon [OPTIONS] --auth-token <TOKEN>
```

| Option | Short | Environment | Default | Description |
|--------|-------|-------------|---------|-------------|
| `--port` | `-p` | - | `3457` | Daemon port |
| `--host` | - | `CCR_MCP_DAEMON_HOST` | `127.0.0.1` | Listen address |
| `--auth-token` | - | `CCR_MCP_AUTH_TOKEN` | - | Required bearer token (prefer the env var) |
| `--memory-dir` | - | `CCR_MCP_MEMORY_DIR` | - | Directory for memory graph persistence |
| `--pyright-root` | - | `PYRIGHT_PROJECT_ROOT` | - | Project root for Pyright type-checking |
| `--pyright-workspace-dir` | - | `CCR_MCP_PYRIGHT_WORKSPACE_DIR` | - | Private directory for ephemeral Pyright workspaces |

The daemon's memory tools persist a JSON knowledge graph under `--memory-dir`.
An opt-in `memory-graph` build feature adds the `open_related_nodes` tool,
which opens the named entities plus every entity reachable within `depth` hops
(default 1) along relation direction (`from` -> `to`). The traversal is a
bounded breadth-first search inside the memory tool over the same entities and
relations the other memory tools read and write: unknown start names are
ignored, repeated names add nothing, and `depth: 0` returns exactly the
`open_nodes` payload. Relations incident to any returned entity are included,
including relations whose other endpoint is not a stored entity; cycles and
self-loops terminate at any depth.

```bash
cargo build --release --features memory-graph
cargo install --path . --force --features memory-graph
```

Without the feature the daemon exposes the existing memory tools only.

### `clear-stats`
Delete persisted CCR observability stats from Redis for one prefix.

```bash
ccr-rust clear-stats [OPTIONS]
```

| Option | Environment | Default | Description |
|--------|-------------|---------|-------------|
| `--redis-url` | `CCR_REDIS_URL` | `Persistence.redis_url` | Redis URL to connect to |
| `--redis-prefix` | - | `Persistence.redis_prefix` | Prefix namespace to delete |

## Examples

```bash
# Start with default settings
ccr-rust start

# Start with custom host and port
ccr-rust start --host 0.0.0.0 --port 8080

# Start with GP stream-capacity scale 0 (not a stream cap)
ccr-rust start --max-streams 0

# Start with extended shutdown timeout
ccr-rust start --shutdown-timeout 60

# Use custom config file
ccr-rust -c /etc/ccr/config.json start

# Check server status
ccr-rust status

# Validate an alternate config file
ccr-rust --config ~/custom-config.json validate

# Show version
ccr-rust version

# Dashboard against a remote router
ccr-rust dashboard --host 10.0.0.5 --port 3456

# Recent captures for one provider, with full bodies
ccr-rust captures --provider minimax --limit 10 --full

# MCP daemon with bearer auth via env var
CCR_MCP_AUTH_TOKEN="a-private-random-token" ccr-rust mcp-daemon

# Clear persisted stats using config persistence settings
ccr-rust clear-stats

# Clear with explicit Redis target
ccr-rust clear-stats --redis-url redis://127.0.0.1:6379/0 --redis-prefix ccr-rust:persistence:v1
```

## Redis Persistence

To keep observability data across CCR restarts (dashboard usage, token drift, and restored histogram offsets), add:

```json
"Persistence": {
  "mode": "redis",
  "redis_url": "redis://127.0.0.1:6379/0",
  "redis_prefix": "ccr-rust:persistence:v1"
}
```

Notes:
- `mode`: `none` (default) or `redis`
- `redis_url`: required when `mode=redis` (or set `CCR_REDIS_URL`)
- `redis_prefix`: Redis key namespace for CCR persistence records

## HTTP Endpoints

Once running, the server exposes the following endpoints:

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/v1/messages` | POST | Messages API (Anthropic-compatible) |
| `/v1/chat/completions` | POST | Chat completions API (OpenAI-compatible) |
| `/v1/responses` | POST | Responses API (OpenAI-compatible, streaming) |
| `/v1/models` | GET | List configured models |
| `/v1/presets` | GET | List available routing presets |
| `/preset/:preset_name/v1/messages` | POST | Messages using a specific preset |
| `/v1/latencies` | GET | Latency metrics per backend |
| `/v1/usage` | GET | Usage statistics |
| `/v1/token-drift` | GET | Token drift metrics |
| `/v1/token-audit` | GET | Recent pre-request token audit entries |
| `/v1/throughput` | GET | Throughput statistics |
| `/v1/frontend-metrics` | GET | Per-frontend request/latency metrics |
| `/health` | GET | Content-free liveness check; `?details=1` returns JSON default/tier state |
| `/metrics` | GET | Prometheus-style metrics |

## Signals

- `SIGINT` (Ctrl+C): Triggers graceful shutdown
- `SIGTERM` (Unix): Triggers graceful shutdown

The server will drain existing connections up to the `--shutdown-timeout` limit before exiting.
