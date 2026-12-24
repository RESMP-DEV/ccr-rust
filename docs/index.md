# CCR-Rust Documentation

Task-oriented index for all CCR-Rust documentation.

Start with [Local operation and agent use](local-operation.md) for opt-in
launches, the existing workstation helpers, portable setup, and verification.
For separate personal and corporate plans, use [Authentication suites](auth-suites.md).
Repository agents also read [AGENTS.md](../AGENTS.md).

To choose Kimi or GLM for a session, see [Switching coding plans](switching-plans.md)
for launch commands, Codex profiles, presets, direct connections, and fallback.

## Setup

1. [CLI commands](cli.md) — start, status, validate, dashboard, captures, mcp, mcp-daemon, and more
2. [Configuration](configuration.md) — providers, API keys, environment variables, full schema
3. [Plugins](plugins.md) — runtime-loadable transformer plugins: wire protocol, config, failure semantics
4. [Examples](../examples/README.md) — copy-paste minimal and multi-tier configs, plus a smoke-test script
5. [Presets](presets.md) — one-command setups for common scenarios
6. [Deployment](deployment.md) — multi-machine, systemd/launchd, Docker
7. [Troubleshooting](troubleshooting.md) — common issues, debug tips, logs

## Client Integrations

- [Z.AI Setup](zai_minimax_setup.md) — coding-plan endpoints, GLM-5.3, and protocol choices
- [SenseNova Token Plan](sensenova-token-plan.md) — OpenAI-compatible endpoint, reasoning-field handling, and key-safe verification
- [Qwen Token Plan](qwen-token-plan.md) — credit-plan endpoint, exact model routes, off-peak timezone table, and lane selection
- [OpenRouter](openrouter.md) — current free-inference routes, account-wide limits, agent-header caveats, and tool verification
- [MiniMax Setup and Operations](minimax.md) — exact M3.1 model ID, mandatory transformer, custom provider names, validation, and fallback-policy runbook
- [Meta Model API](meta-model-api.md) — Muse Spark Anthropic-compatible endpoint, key format, always-on reasoning with redacted thinking blocks, and output-limit injection
- [Claude Code](claude_code_setup.md) — opt-in routing, provider credentials, and tool verification
- [Codex](codex_setup.md) — Codex CLI routing
- [OpenAI SDK](openai_sdk_setup.md) — Python/JavaScript OpenAI client setup
- [Remote API](remote-api.md) — client API keys and Cloudflare Tunnel ingress
- [Kimi](kimi_setup.md) — Kimi Code keys, current model IDs, and Claude/Codex requirements
- [Gemini](gemini-integration.md) — Google Gemini routing
- [Z.AI Anthropic endpoint](zai_anthropic_endpoint.md) — verified wire contract, image handling, vision caveats, and the credential-safe restart runbook

## Operations

- [Local operation](local-operation.md) — launchers, service files, setup, and dated live-client acceptance
- [Authentication suites](auth-suites.md) — separate API plans and native Claude/ChatGPT logins
- [Switching plans](switching-plans.md) — Kimi/GLM selection, profiles, presets, and fallback
- [Observability](observability.md) — Prometheus metrics, TUI dashboard, token/latency tracking
- [JSON contract audit](json-contract-audit.md) — prove whether a CCR route enforces `response_format: json_schema`, and scan client code for prompt-only JSON contracts
- [Per-model benchmark harness](observability.md#per-model-benchmark-harness) — fixed task suite, per-route scorecards, and what the numbers do not prove
- [Configuration recovery](config-recovery.md) — snapshots, verified restore, drift checks, and secret-free replication
- [Quality matrix](quality-matrix.md) — offline quality checks, coverage/mutation modes, and receipts
- [Idle restarts](idle-restart.md) — listener drain gate for preserving live LLM turns
- [Dependency security](dependency-security.md) — resolved advisories and temporary transitive-risk decisions
- [Debug capture](debug_capture.md) — capture requests/responses for troubleshooting
- [Streaming design](streaming_incremental_design.md) — how streaming responses are handled
- [Failover architecture](failover_architecture.md) — failover v2 design and phased execution plan: failure classification, AIMD admission, retry budgets, stickiness
- [Shared fallback policy](shared-fallback-policy.md) — shared fallback policy and tier-order contract
- [Token optimization](token_optimization.md) — KimiTransformer, output_compress, semantic hints
- [Telemetry](telemetry.md) — routing telemetry, request correlation, and diagnostics
- [Worker inspection](worker-inspection.md) — `ccr-rust workers` list/show/events/detail contract and cursor paging

## Reference

- [Behavioral oracle](behavioral-oracle.md) — canonical invariant contract across routing, rate limits, streaming, translation, transforms, config, metrics, and CLI
- [Architecture](architecture.md) — repository module structure and runtime dataflow
- [Claude Code API research](claude_code_api_research.md) — Anthropic Messages wire-format notes
- [Codex API research](codex_api_research.md) — OpenAI/Codex wire-format notes
- [Test suite audit](test-suite-audit.md) — test coverage and gap audit
- [Lessons learned](lessons_learned.md) — past issues, fixes, gotchas
