# Local operation and agent use

Use CCR as an **opt-in launch option**. Keep ordinary `claude` and `codex`
commands on their existing providers; select CCR explicitly for a session.
For separate personal and corporate accounts, read [Authentication suites](auth-suites.md)
before adding credentials or fallback routes.
See [Switching plans](switching-plans.md) for Kimi/GLM commands and the
configuration needed for Codex tool calls through Kimi.
Use [Shared fallback policy](shared-fallback-policy.md) when several local
listeners should reuse one approved fallback chain.
Use [Configuration recovery](config-recovery.md) before and after changing the
routing surface, launchd jobs, or Codex model catalog.
Use [Qwen Token Plan](qwen-token-plan.md) when adding the live `sk-sp-`
credit-plan provider or choosing its day/night lane.
Use [Worker inspection](worker-inspection.md) for bounded, offline summaries
and incremental event inspection instead of loading full subagent transcripts.

## Existing workstation setup

These helpers were installed on the maintainer's Mac on September 17, 2026.
They are local scripts, **not commands installed by `cargo install`**. Check
availability before using them:

```bash
command -v ccr-rust ccr-local codex-ccr
ccr-local status
ccr-local validate
```

| Command | Purpose |
| --- | --- |
| `claude-ccr` | Retired stub (October 19, 2026): exits 2 with a routing map and launches nothing. Do not use it as an active launcher; on the maintainer's Mac native `claude` uses the Anthropic subscription login |
| `codex-ccr` | Start the local service if needed, launch Codex with the `ccr` profile |
| `ccr-local start` / `stop` / `restart` / `restart-now` | Control the launchd service; `restart` waits for idle, `restart-now` is the emergency override |
| `ccr-local status` / `validate` | Check the listener or load and validate its configuration |
| `ccr-wait-idle` | Require two consecutive samples with zero active requests and streams |
| `ccr-recovery` | Snapshot, verify, restore, and detect file or in-memory route drift |
| `ccr-recovery activate --listener <name>` | Snapshot, verify, idle-gate, restart, and runtime-check main, worker, auth, or OCR |
| `ccr-catalog-sync` | Align Codex CCR route metadata with the approved primary and fallback routes |

The main listener is `http://127.0.0.1:3456`; the governed worker, OCR, and
authenticated listeners are on 3457, 3458, and 3461 respectively (`3459` is an
example account-suite port in [Authentication suites](auth-suites.md), not the
default auth listener).

Per live `ccr-fallback-policy check --json` (2026-12-15), the active chain for
`config.json` and `config-auth.json` is `zai,glm-5.4` → `zai,glm-5.3-flash` →
`minimax,MiniMax-M4` (tier-gated: `tierGates` with `promoteToFront` move it to
the front for headroom-gated main requests while the MiniMax promote thresholds
hold) → `minimax,MiniMax-M3.1-Flash` → `gemini-api,gemini-4-hydrogen` (last
cloud fallback, paid per query). The keyed B550 Strata Coder left the automatic
chain on 2026-12-04 to uplift the sub-agent floor; it and the `local27` model
are registered but unrouted, not part of the active chain, and remain available
for explicit pins. Worker sessions use the governed MiniMax-first CCR chain for
every task, including scoped writes with declared `--owned-path` entries:
`glm-workers.json` routes `minimax,MiniMax-M3.1-Flash` → `zai,glm-5.3-flash` →
`zai,glm-5.4` → `gemini-api,gemini-4-hydrogen`, with `minimax,MiniMax-M4` and
`sensenova-vision,sensenova-6.8-flash-lite` direct-only. OCR reviewers keep
`zai,glm-5.4` as primary over
`zai,glm-5.3-flash`, `minimax,MiniMax-M3.1-Flash`, and
`gemini-api,gemini-4-hydrogen`, plus an OpenRouter direct-only seat. FlashX remains absent after its coding-plan
trial expired. Inspect the active config, worker receipt, and live route
counters before claiming which backend served a request.

Judgment sub-agents are separate from these chains: launch them through the
Antigravity CLI (`agy`) pinned to `gemini-4-neon-high` or
`claude-opus-5-5-high`, which have their own quotas and no automatic fallback.
Argon is not a routing target. Check `command -v agy`; the model, timeout, and
worktree controls are in
[Worker inspection](worker-inspection.md#judgment-tier-sub-agents). OpenRabbit uses the
:3458 CCR reviewer gateway, not Antigravity models.

For MiniMax, follow [MiniMax setup and operations](minimax.md). Its transformer
must be explicitly configured, source-policy changes must also update the
installed launcher module, and busy listeners must wait for an idle restart.

| Local file | Responsibility |
| --- | --- |
| `~/.claude-code-router/config.json` | Providers and routing; `${ENV_VAR}` credential placeholders |
| `~/.claude-code-router/runtime-credentials.json` | Private credential values, mode `0600`; never print or commit |
| `~/.claude-code-router/serve*.py` | Load allowed credentials and execute governed CCR listeners |
| `~/Library/LaunchAgents/com.kearm.ccr-rust.plist` | Start at login and restart after exit |
| `~/Library/LaunchAgents/com.kearm.strata-b550-tunnel.plist` | Forward `127.0.0.1:18081` and `127.0.0.1:18082` to the keyed B550 Strata services through the ZeroTier-first `strata_b550_tunnel.sh` fallback sequence |
| `~/Library/LaunchAgents/com.kearm.tetra-vllm-tunnel.plist` | Forward `127.0.0.1:18317` to Tetra's loopback vLLM on `127.0.0.1:30001` through the named `tetra` SSH alias; installed 2026-12-11 with user authorization, while the `tetra-vllm` provider itself stays registered but unrouted |
| `~/.claude-code-router/logs/` | Service logs; inspect locally, redact before sharing |
| `~/.local/bin/{ccr-local,claude-ccr,codex-ccr}` | Service and opt-in client launchers; `claude-ccr` is a retired exit-2 stub (recorded in `RETIRED_BIN_FILES` in `scripts/ccr_recovery.py` so restores never resurrect it) |
| `~/.codex/ccr.config.toml` | CCR provider profile for the installed Codex fork |
| `~/.codex/ccr-live-model-catalog.json` | Codex model metadata; an unlisted slug falls back to generic metadata |
| `~/.claude-code-router/LOCAL_SETUP.md` | Machine-specific setup and acceptance receipt |

Both GPU tunnel LaunchAgents (`com.kearm.strata-b550-tunnel` for `:18081`/`:18082`
and `com.kearm.tetra-vllm-tunnel` for `:18317`) remain loaded so the forwards
reconnect automatically, but the seats behind them are dormant and unrouted:
B550's `strata-qwen4.service` stopped on 2026-12-15 and
`strata-qwen4-b.service` is disabled, while Tetra's
`qwen4-nvfp4-serve-live` was cleanly stopped on 2026-12-14 so its GPUs serve
training and phonon work. A listening local port therefore does not mean the
remote engine is serving.

On the maintainer's Mac, Claude Code itself is deliberately not routed through
CCR: it uses the native Anthropic subscription login, so no `apiKeyHelper`,
localhost base URL, or CCR model pin belongs in its global settings.

The service loads `runtime-credentials.json`, not older `.env` files. Changes
to a file do not change a running process until it is restarted. Coordinate a
restart with other active work: build/install first, then use the idle-gated
`restart` verb rather than `launchctl kickstart -k`. The local Codex fork's
`--ignore-user-config`
also skips named profiles; do not combine it with `--profile ccr`.

## Set up another machine

The local helpers above are optional. The portable path is:

1. Build and install from the intended checkout:

   ```bash
   git status --short --branch
   git rev-parse HEAD
   cargo build --release --locked
   cargo install --path . --force --locked
   command -v ccr-rust
   ```

   Add `--all-features` to both Cargo commands when you need the optional
   features. Compare the built and installed binary hashes after installation
   (`shasum -a 256` on macOS, `sha256sum` on Linux).

2. Follow [Configuration](configuration.md) to create a minimal config outside
   the repository, retaining only providers you actually use. Back up an
   existing config before changing it. Load its credential variables into the
   **router process**. CCR expands placeholders at startup but does not load
   `.env` automatically. See [suite startup](auth-suites.md#start-one-api-suite)
   for a guarded launch example.

3. Validate and start on loopback, in a separate terminal:

   ```bash
   ccr-rust --config "$HOME/.claude-code-router/config.json" validate
   ccr-rust --config "$HOME/.claude-code-router/config.json" start --host 127.0.0.1 --port 3456
   ```

   Use explicit `--host` and `--port` when running multiple instances. A passing
   `validate` checks configuration structure; it does not authenticate to the
   upstream or prove that every environment variable expanded.

4. Use the command-scoped instructions for [Claude Code](claude_code_setup.md)
   or [Codex](codex_setup.md). For persistent service management, see
   [Deployment](deployment.md); preserve the same config, environment, binary,
   and port when moving from a foreground process to a service.

## Prove the selected path

```bash
curl --fail --silent http://127.0.0.1:3456/health
curl --fail --silent http://127.0.0.1:3456/v1/models
curl --fail --silent http://127.0.0.1:3456/v1/frontend-metrics
curl --fail --silent http://127.0.0.1:3456/v1/usage
```

Health proves reachability; `/v1/models` lists configured routes, not live
provider entitlement. Compare frontend and per-tier counters before and after
a client request. To verify tools, create a temporary file containing a random
marker and ask the client to **read the file with a tool** and return its exact
contents. Inspect the client trace for the tool call and result. Do not include
the marker in the prompt. A text completion alone does not test tool use.

Use a disposable directory without private project content. External MCPs and
project instructions can change the test, so record whether they were enabled.
The optional CCR MCP daemon is not needed for Claude's built-in `Read` tool or
Codex's shell tool.

## Recorded acceptance, September 17, 2026

At source commit `ee0fec7c8091cbef85d38de392c7ea18e2f5e514`, the all-feature
release build and installed binary matched SHA-256
`98a21d177989b5f61b578a5efb1cebc2a4008a3e9972e05c65a6bdc94345a7cf`.
Actual Claude Code **2.1.276** and the local Codex development build **0.0.0**
each completed a file-reading tool round trip through CCR and a live upstream:
Claude used `Read` through Z.AI; Codex used its shell through Azure. Exact random
file contents, client traces, and CCR counters agreed. Each used two upstream
requests; both exited successfully. External MCPs and repository instructions
were isolated for this test.

The private local receipt is `~/.cache/ccr-live-20260917/acceptance.json`.
The earlier 560-test repository run used mocked upstreams. These are distinct
forms of evidence; neither guarantees every future client version or long
interactive session. Recheck the installed hash and runtime after another
checkout installs a binary. This record is not a claim about the binary
currently installed on every machine.
