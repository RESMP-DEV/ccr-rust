# Shared fallback policy

Several CCR listeners can share one fallback policy while retaining their own
primary model, protocol, client aliases and retry hold limits. The optional
Python helper in `scripts/ccr_fallback_policy.py` derives ordinary CCR JSON
configuration files. It is a local operator tool, not a new router protocol or
a command installed by Cargo. Python 3.10 or newer is required.

Use one policy only within an authorized account suite. Keep personal and
corporate suites separate as described in [Authentication suites](auth-suites.md).
The policy deliberately authorizes requests to cross its provider tiers.

## Define and synchronize

Keep `fallback-policy.json` beside the existing listener configurations. For
example, with `zai` and `minimax` already defined in both consumers and
advertising the model IDs below:

```json
{
  "version": 1,
  "routes": [
    "minimax,MiniMax-M4",
    "zai,glm-5.3-flash",
    "zai,glm-5.4",
    "kimi,k3-256k"
  ],
  "providers": [{
    "name": "kimi",
    "api_base_url": "https://api.kimi.com/coding/v1",
    "api_key": "${CCR_KIMI_API_KEY}",
    "protocol": "anthropic",
    "models": ["k3-256k"],
    "transformer": {"use": [["maxtoken", {"max_tokens": 32768}]]}
  }],
  "consumers": {
    "workers.json": {
      "primary": "zai,glm-5.3-flash",
      "additional_routes": ["zai,glm-5.4"]
    },
    "config.json": {"primary": "zai,glm-5.4"}
  }
}
```

The consumer's primary and any `additional_routes` go first, followed by the
shared chain with duplicates removed. By default the final shared route stays
last. A consumer may instead set `tiers` to an exact order; the helper rejects
an explicit list that adds or drops a route, so `tiers` can only reorder the
configured set. The workers consumer uses this to place the M3.1-Flash reserve
fallback last while keeping the shared route set.
Those providers must be defined in that consumer. Shared provider definitions
replace providers with the same name. Other provider definitions remain local,
so one listener can use native Responses while another uses Anthropic for Z.ai.
A consumer must not define the same provider name twice, and the shared list
must not either; duplicates are rejected instead of silently keeping the last
entry. Consumer names must be plain JSON basenames: path components, glob
metacharacters and the two policy file names are all rejected at load.

Each consumer must already enable `Router.retrySweeps`. The helper preserves its
cooldown and hold limits and sets `strictTierOrder: true` and `ignoreDirect: false`.
Remove any `Router.topK` setting first; CCR rejects it with strict ordering.
CCR still promotes an explicitly requested tier to the front. Explicit routes
outside the tier list retain CCR's single-provider behavior. The final fallback
is therefore last for normal primary requests, not a restriction on an explicit
user selection of that model. There is no new retry loop in the helper: CCR's
existing per-tier backoff, Retry-After handling and retry sweeps remain in charge.

From the source checkout:

```bash
uv run --no-project python scripts/ccr_fallback_policy.py check --json
uv run --no-project python scripts/ccr_fallback_policy.py sync --json
```

Use `--root /path/to/suite` for another configuration directory. `check` exits
0 for matching files, 1 for drift and 2 for invalid policy or an I/O error.
`check` never modifies anything. `sync` validates all registered consumers
before writing and replaces each changed file atomically, preserving its file
mode and writing through symlinked consumers. Updates across multiple files are
not a transaction; if an I/O failure interrupts a sync, run `check` and sync
again before restart. An interrupted run can strand a dot-prefixed staging file;
both commands report leftover staging files beside registered consumers —
including beside the symlink-resolved target when a consumer is a link — and
never delete anything, so remove reported leftovers manually. The reported hash
identifies the policy, not the state of a running listener.

Back up existing configurations before the first sync. Keep credential values
in private runtime storage, never in the policy. Shared providers require an
environment-variable reference. The catalog and config only establish route
availability in configuration; verify account access with a live request.

On the main workstation, `scripts/ccr_fallback_policy.py` additionally pins the
route order, registered listener files and consumer primaries in source. The
JSON policy remains derived operator state, not the approval authority. This is
deliberate: an agent may repair credentials or resynchronize consumers, but
cannot expand routing by editing `fallback-policy.json`. A route expansion
requires a reviewed source-policy change, tests and a live credential preflight.
Derived consumers also remove providers and model aliases whose routes are not
active, preventing a dormant provider from becoming an accidental future tier.
Each unambiguous tier model additionally gets a derived bare-id alias
(`<model>` → `<provider>,<model>`): the `/v1/models` listing advertises bare
ids that the router otherwise silently dispatches to `Router.default` (a
requested `MiniMax-M3.1-Flash-Preview` was measured serving `zai,glm-5.3`
before the alias existed). An operator alias entry is never overridden, and a
model name offered by two providers stays unaliased rather than guessing.
The approved main-machine shared chain is three routes: `zai,glm-5.3-flash`,
`minimax,MiniMax-M3.1-Flash`, and `zai,glm-5.4`. `minimax,MiniMax-M4` is not in
the automatic shared chain: live calibration measured the legacy Token Plan Max
M4 budget at ~$3.20/5h (~$32/week), which parallel worker bursts exhausted in
about 40 minutes. On `config.json` and `config-auth.json` it sits in
`additional_routes` behind both Z.AI tiers (`zai,glm-5.4` →
`zai,glm-5.3-flash` → `minimax,MiniMax-M4`), with a tier gate
(`maxPromptTokens: 1000000`, the published 1M-token model context window;
since 2026-12-17 the prompt ceiling no longer shrinks with remaining quota, so
the reserve floors alone decide whether the seat may serve) whose reserve
floors are `minIntervalRemainingPct: 15.0` (5h interval) and
`minWeeklyRemainingPct: 10.0` (weekly), tapering to
`minIntervalRemainingPctAtReset: 5.0` inside the
`intervalResetTaperWindowMs: 3600000` reset window, and whose promote
thresholds are `promoteMinIntervalRemainingPct: 50.0` (25.0 in the off-peak
`15:00`–`01:00` UTC window) and `promoteMinWeeklyRemainingPct: 20.0`. The
`promoteToFront: true` gate moves it to the front for friendly-alias main
requests while that headroom holds, so short/fresh primary turns consume the
idle MiniMax bar without starving the workers; explicit `provider,model` pins
and `strict:` requests stay pinned.

`workers.json` is the scoped-worker consumer. Since 2026-12-22 it defaults to
`zai,glm-5.3-flash` and sets an explicit `Router.tiers` order:
`zai,glm-5.3-flash` → `minimax,DeepSeek-Flash` → `zai,glm-5.4` →
`minimax,MiniMax-M3.1-Flash`. The M3.1-Flash seat is the reserve fallback
rather than the primary, so the shared chain's final-fallback-last rule does
not apply to that explicit list; the helper still rejects an explicit list
that adds or drops a route. `minimax,MiniMax-M4` remains a direct-only first
judgment seat on `workers.json`, never an automatic fallback tier.
`config.json`, `config-auth.json`, and `reviewers.json` keep `zai,glm-5.4` as
their primary. GLM-5.4 is still the main, auth, and reviewers primary and the
Z.AI vision head: it reads images, while the superseded GLM-5.3 is text-only.

`gemini-api,gemini-4-hydrogen` is registered but not routed. Its prepayment
is unfunded, so every attempt answered HTTP 402 and was counted as a tracked
failure that pushed each 429 cascade on to a 503; it left the shared chain on
2026-12-14. `gemini-api` stays registered so funding restores the provider
without rewiring credentials. The B550 Strata lanes and the resident local35
server are also registered-not-routed. `zai-alt` was removed because the
backup account had no active coding plan and answered HTTP 429
insufficient_quota. DeepSeek `deepseek-flash` and Meta Model API
`meta,muse-spark-1.3` are registered but unrouted for noise reduction.

`Provider.models` is an advertisement, not an access control: an explicit
client pin such as `zai,glm-5.3` was dispatched to that provider with that
model id on the wire and the retired model answered it. The `zai` provider
therefore carries a provider-level `modelMap` that rewrites `glm-5.3` and
`glm-5.3-flashx` onto `glm-5.4` at dispatch time, so a stale client pin is
served the successor; `glm-5.3-flash` left that map because it is a real route
in the shared chain. The `minimax` provider gained the same kind of map for
the removed M3.1 model: dispatch matches provider names rather than model
membership, so an explicit `minimax,MiniMax-M3.1-Flash` pin still reached the
upstream and the retired model answered it, and the provider's `modelMap` now
rewrites that pin onto `MiniMax-M4`. A dispatch-level guard in
`src/router/dispatch.rs` closes the remaining alias hole: an M3-family request
resolves to `MiniMax-M3.1-Flash` only when the provider lists that id in
`models`, otherwise to the provider's first configured model, or to the
requested name when the provider has no models. On the governed provider that
means `MiniMax-M3`, `minimax-m3`, `MiniMax-M3.1`, and
`MiniMax-M3.1-Flash-Preview` all resolve to `MiniMax-M4`. Evidence:
`evidence/glm54-cutover-20261123.md` and
`evidence/routing-per-use-redesign-20261204.md`.

Dated checkpoint, 2026-12-24: Z.AI publishes GLM-5.3-Flash at one quarter of
the GLM-5.4 credit rate until 2026-12-24 and one half of that rate after that
date, on one shared pool. The `zai,glm-5.3-flash` route stays in the shared
chain and in the workers explicit tier order. The workers dynamic order
encodes the switch as an all-day `effectiveFromUtc: "2026-12-24T00:00:00Z"`
window with `baseCostOverride: 0.50`; the schedule windows continue to supply
exactly one 1.0 (peak) or 0.5 (off-peak) multiplier, so `effective_unit_cost`
is 0.25/0.125 before the cutover and 0.50/0.25 after it. Re-examine the route
on 2026-12-24 and keep it unless that re-examination says otherwise, because
half the GLM-5.4 rate is still expected to be worth it. There is no hard stop
or scheduled removal.

## Dynamic worker ordering, stickiness, and telemetry

`workers.json` enables `Router.dynamicOrder`. The scorer reorders only the
unpinned tail of each request's candidate list: explicit `provider,model` pins
and `strict:` requests stay in front, and missing or stale quota telemetry is
neutral rather than a fail-closed gate. The order carries one entry per worker
tier:

| route | quotaSource | baseWeight | baseCost | cacheReadDiscount | cost windows |
| --- | --- | --- | --- | --- | --- |
| `zai,glm-5.3-flash` | `zai` | 1.4 | 0.25 | 0.7609 | Mon-Fri 06:00-10:00Z peak 1.0; weekday/weekend off-peak 0.5; all-day `baseCostOverride: 0.50` from `2026-12-24T00:00:00Z` |
| `minimax,DeepSeek-Flash` | `minimax` | 1.2 | 1.0 | 0.80 | Mon-Fri 01:00-04:00Z and 06:00-10:00Z peak 1.0; other weekday hours and the continuous Fri 10:00Z → Mon 01:00Z weekend 0.5 |
| `zai,glm-5.4` | `zai` | 1.0 | 1.0 | 0.7609 | Mon-Fri 06:00-10:00Z peak 1.0; weekday/weekend off-peak 0.5 |
| `minimax,MiniMax-M3.1-Flash` | `minimax` | 0.6 | 1.0 | 0.80 | none; reserve fallback at cost 1.0 |

`weights` uses the documented scorer defaults: `costExponent` 1.0,
`headroomWeight` 1.0, `weeklyScarcityPower` 1.0, `urgencyBoostWeight` 0.5,
`targetUrgencyPctPerHour` 20.0, `burnRatePenaltyWeight` 0.5,
`maxBurnRatePctPerHour` 50.0, `stickyBonusMax` 0.35, and `stickyFullTokens`
150000. `targetUrgencyPctPerHour` may also be overridden per tier.

Cost windows use canonical `daysOfWeek` names (`mon`..`sun`, case-insensitive),
a half-open `[startHourUtc, endHourUtc)` hour range, and optional
`effectiveFromUtc` / `effectiveUntilUtc` RFC-3339 bounds. A window whose start
is greater than its end wraps past midnight: post-midnight hours belong to the
weekday on which the window started, so `mon..fri` with `10:00`–`06:00`
covers Monday 10:00Z through Saturday 06:00Z. `allDay: true` ignores the hour
bounds. Matching windows multiply their `multiplier` values, while the last
matching `baseCostOverride` replaces the tier's base cost; the final effective
cost is that base cost times the accumulated multiplier. The worker schedule
is therefore partitioned into non-overlapping windows: the Friday 10:00Z
off-peak window ends at 24:00Z (written as `endHourUtc: 0`) and the weekend is
all-day, so the Saturday 00:00-06:00Z tail is covered exactly once instead of
multiplying 0.5 twice. For the same reason the DeepSeek weekday overnight
window ends at Friday 01:00Z and Friday 10:00Z starts the continuous weekend;
the weekend all-day window and the Monday 00:00-01:00Z tail keep the whole
Friday 10:00Z → Monday 01:00Z span at 0.5 without a double discount.

`Router.stickySessions` is enabled on `workers.json` with `ttlMs: 3600000`, so
a conversation stays on its last successful provider family for one hour while
that tier remains eligible. Other consumers are untouched.

The worker `minimax,DeepSeek-Flash` and `zai,glm-5.4` tier gates drop static
`promoteToFront` promotion so `Router.dynamicOrder` owns dynamic promotion
cleanly across all worker tiers; `DeepSeek-Flash` keeps its reserve floors
(`minIntervalRemainingPct` 20.0 peak / 10.0 off-peak,
`minWeeklyRemainingPct` 15.0 peak / 10.0 off-peak, the 1M-token
`maxPromptTokens` guard, and the reset taper). Its window overrides
carry `daysOfWeek`: `["mon","tue","wed","thu","fri"]` for the 04:00-06:00Z
weekday off-peak, `["mon","tue","wed","thu"]` for the weekday overnight
window, and `["sat","sun"]` for the weekend, plus the Friday 10:00-24:00Z and
Monday 00:00-01:00Z boundary windows needed to keep every UTC hour
non-overlapping. The main/auth DeepSeek gate is unchanged and keeps its static
promotion, because those consumers do not run `dynamicOrder`.

Every derived consumer carries `Router.policySha256`, the SHA-256 of
`json.dumps(policy, sort_keys=True)`. It matches the top-level `policy_sha256`
returned by `check` / `sync`. `GET /health?details=1` exposes the same digest
as `policy_sha256`, and `GET /v1/routing/state` exposes it alongside quota
source freshness, per-tier score breakdowns, cumulative routing counters, and
a bounded ring of recent decisions. The health and routing-state routes use
the same `AUTH_PORT` middleware as `/v1/usage`.

Unknown keys are rejected at config load and by `ccr-rust validate` at every
dotted path, including `Router.dynamicOrder.tiers[].costWindows[]`,
`Router.tierGates.<route>.windowOverrides[]`, and `Router.stickySessions`. The
helper emits only the camelCase serde fields above, so a typo fails closed
instead of being silently flattened.

`check` and `sync` validate each generated consumer config by running
`ccr-rust --config <generated-file> validate` with
`CCR_ALLOW_UNEXPANDED_CREDENTIALS=true` (the generated configs intentionally
keep `${VAR}` credential references; the hook checks schema and route wiring,
not credential presence). The binary is resolved from `CCR_RUST_BIN` when set,
otherwise from `PATH`. A nonzero validator exit fails closed before any file
is written. When no binary is available, the result records
`validator_unavailable` instead of failing silently. Both commands also attest
each registered listener's live `/health?details=1` digest using a 1.5 s
timeout: `match`, `mismatch`, `unreachable`, or `not_checked` when the consumer
has no registered port. A health mismatch is reported but does not change the
exit code; `check` still exits 1 only for file drift, and `sync` still reports
`restart_required` for the consumers it rewrote.

The scoped-worker primary had moved to MiniMax on 2026-10-21 by user
authorization: the Z.AI GLM plan kept exhausting its monthly utilization
window, so GLM Flash moved behind MiniMax instead of burning that window first
on every scoped-worker dispatch. The launcher-level Qoder lane that preceded
this HTTP chain for fresh offline briefs and offline read-only resumes was
removed on 2026-12-07. It requested `DeepSeek-Flash` (`dfmodel`, DeepSeek V4.1
Flash) at maximum reasoning, exposed only Read/Glob/Grep to read-only briefs,
and ran `--write-workspace` briefs with declared `--owned-path` entries in an
isolated git worktree. It was owned by `ccr-worker-launcher` and deliberately
had no `Router.tiers` entry, provider definition, credential placeholder,
catalog slug, or listener restart. Every worker now uses the governed dynamic
worker chain above. Both GLM tiers were cordoned 2026-10-18 after the
Z.AI monthly tool quota reported 4000/4000 used, then restored the same day by
user direction once that premise was disproved: Z.AI meters usage without
distinguishing model sessions from tool use, the router kept completing GLM
calls (by the thousand) after the probe read zero, as did the ZCode app on the
same plan, and the observed completion limits are the rolling 5-hour prompt
window and concurrency caps, so the cordon's guaranteed-refusal rationale did
not apply. The Qwen Token Plan lane was removed from the chain, and from the
main/auth `qwen,qwen3.8-max` seat, on 2026-10-19: its monthly utilization
window was exhausted, so every dispatch paid one guaranteed refusal before
reaching a tier that could still serve. An exhausted window is not something
routing can optimize around; the lane is skipped until it recovers. Qwen and
native GMI stay registered but unrouted, as do the superseded GLM-5.3 and
former FlashX heads, so a dated re-approval restores them without rewiring
credentials; GLM-5.3-Flash left that group on 2026-12-04 when it became a real
route. DeepSeek returned to the chain on 2026-10-21 after its balance was
topped up and a live request passed. The B550 Strata service is single-flight
with a 16384-token context; it left the automatic chain on 2026-12-04
(registered but unrouted), and local35, the resident 35B-A3B server, was the
final free tier until 2026-12-09, when it left the chain because its endpoint
refused every connection; it stays registered but unrouted. MiniMax resolves
M3-family and legacy preview requests through
a dispatch-level guard: `MiniMax-M3.1-Flash` is sent only when the provider
lists that id in `models`, otherwise the provider's first configured model is
sent, and a provider with no models keeps the requested name. `MiniMax-M4`
requests keep the `MiniMax-M4` ID. On the governed `minimax` provider the
provider-level `modelMap` rewrites an explicit `MiniMax-M3.1-Flash` request
onto `MiniMax-M4`, and the guard resolves every other M3-family name to that
same first configured model, so the removed model is not served on the wire.
Tetra stays registered but unrouted as of 2026-11-23, now pending a dated
re-approval of its model list. On 2026-12-11 the user authorized tapping the
loopback path, so `com.kearm.tetra-vllm-tunnel` is installed and forwards
`127.0.0.1:18317` to Tetra `127.0.0.1:30001`, where the live vLLM serves
`Qwen/Qwen4-35B-A3B`. The provider entry still names
`deepseek-ai/DeepSeek-V4.1-Flash`, the model served on the retired `:8317`
service, so routing it would request a model the server no longer serves. Its
provider remains single-flight, forces `reasoning_effort: none`, and injects a
missing 32768-token output limit. The harmless bearer credential exists because
shared providers require an environment-backed reference; the remote service
itself remains unauthenticated and must stay reachable only through the SSH
tunnel. Tetra is not a normal local tier because Elliot may reclaim or stop the
guest service at any time; CCR never manages the remote engine.

Both GPU seats are dormant as of mid-December 2026: B550's
`strata-qwen4.service` stopped on 2026-12-15 (`strata-qwen4-b.service`
disabled) and Tetra's `qwen4-nvfp4-serve-live` was cleanly stopped on
2026-12-14 while its GPUs serve training and phonon work. Their tunnel
LaunchAgents remain loaded for auto-reconnect, but no engine answers behind
`:18081`/`:18082` or `:18317`; see
[Local operation](local-operation.md#existing-workstation-setup).

A mixed task splits along the lane boundary instead of becoming one broad
network-authorized or broad-write worker. The split is internal launch context:
it belongs in the briefs and the project receipt, never in the conversation,
and no decomposition ledger or policy markup is emitted as an artifact. The
parent or a separately authorized network worker fetches the primary evidence
first; an offline read-only worker launched with `--no-network` then digests,
compares, or synthesizes it, or generates a scoped patch; a
`--write-workspace` brief with `--no-network` names the exact task-owned paths
through `--owned-path`; and the parent runs the acceptance
command and inspects the diff only as the final accept/reject step. A worker
never writes production configuration, model routing, credentials, git remotes,
or live services, and a worker result is evidence for parent acceptance, never
acceptance itself.

Delegation is not optional for discovery. Path, symbol, and entry-point
discovery is a bounded discovery worker brief, not parent exploration, and
source audit, patch authoring, test running, log and evidence collection, and
drafting findings are worker work. Every actionable user turn starts a fresh
split before progress-making tools. Provider failure changes the selected
worker tier, never the decision to delegate: a command-requiring verify or
repair brief runs on the governed worker chain, and offline source audits and
scoped patch generation use that chain. `create_thread` and native Codex child
tasks are never a delegation mechanism; `Workers:` means a `codex-ccr-worker`
or Antigravity `agy-ccr-worker` run, or the named judgment tier.

Before changing or restarting a shared provider route, run:

```bash
uv run --no-project python scripts/ccr_fallback_policy.py preflight --json
```

`preflight` resolves the same private credential material used by service
launch and sends one read-only model-list request directly to each shared
provider using CCR's protocol-specific authorization header. It generates no
completion and never prints credentials or response bodies. A non-2xx/3xx
response, transport failure or unresolved credential is a failed preflight;
the route change or restart must stop there and report the exact provider.
Useful model listing is only an authorization check, not a model-quality or
throughput claim.

## Reuse at startup

Install a single copy of the module and import it from each service launcher.
For example, after making that installed directory importable:

```python
from ccr_fallback_policy import ROOT, serve

serve(ROOT / "workers.json", ["start", "--host", "127.0.0.1", "--port", "3457"])
```

`serve` derives that registered consumer at startup, resolves every variable
its derived configuration references from `runtime-credentials.json` in the
policy directory or the inherited environment, and only then rewrites the
consumer configuration and executes the installed `ccr-rust`, resolved from
`CCR_TEST_BINARY`, `CARGO_HOME` or `PATH`. The binary and every referenced
credential value are verified before the configuration is rewritten, so a
failed launch never leaves a rewritten file behind. The credential file must
be private (mode 0600) when present; explicit inherited environment variables
can supply references absent from the file, and the file itself is optional
when they cover every reference. Credentials are injected only for registered
consumers; launching an arbitrary configuration outside the policy directory
runs with the inherited environment alone. Other client settings and
filesystem/network permissions are unchanged.
Worker launchers can use `load_policy` and `derive` to validate approved routes
instead of maintaining their own allowed-model list. A requested model in a
worker receipt is not proof of the upstream used; inspect actual router logs or
per-tier counters.

Mixed tasks keep the governed worker chain usable. When a task needs
live web or account access, the parent or a separately authorized network
worker fetches the primary evidence, then an offline read-only worker launched
with `--no-network` performs source digestion, comparison, or synthesis. For
implementation work, a discovery worker maps the exact files, then a write
worker with `--no-network` generates a scoped patch with declared owned paths;
the parent replays only the named acceptance
command. Do not turn a whole mixed task into one network-authorized or
broad-write worker merely because one component needs that privilege.

Delegation is not optional for discovery. Path, symbol, and entry-point
discovery is a bounded discovery worker brief, and source audit, patch
authoring, test running, log/evidence collection, and drafting findings are
worker work. Every actionable user turn starts a fresh
`Workers:`/`Parent-only:`/`Terminal budget:` ledger. Provider failure changes
the selected worker tier, never the decision to delegate: command-bearing
verify or repair briefs run on the governed worker chain, and offline audits and
scoped patch generation use that chain. `create_thread` and native Codex child
tasks are never a delegation mechanism; `Workers:` means a `codex-ccr-worker`
or Antigravity `agy-ccr-worker` run, or the named judgment tier. This changes
no provider policy: provider selection is
governed solely by `Router.tiers` or the shared fallback chain.

The module is validated against `MACHINE_SHARED_PROVIDERS` on every load, so an
installed copy of `ccr_fallback_policy.py` that predates a source change will
refuse to start its listeners. After editing this script, copy it to the
launcher's import directory and clear its stale bytecode before restarting.
A launcher that fails with `Machine shared provider definitions do not match
the approved source policy` has a provider-definition mismatch. Check both the
installed module and policy configuration. Update the module and clear stale
bytecode when the installed module is outdated.

For the MiniMax-specific model ID, transformer, validation, and idle-restart
sequence, see
[MiniMax setup and operations](minimax.md#governed-fallback-runbook).

Sync edits files only. CCR loads configuration at startup, so inspect
`ccr_active_requests` and coordinate an idle restart for each affected listener.
Do not interrupt active work to make an updated file appear live. The result's
`restart_required` lists consumers this run actually rewrote; it is empty under
`check`, where the drift appears in `changed` and no file was touched.

## Verification

```bash
uv run --no-project python -m unittest discover -s scripts -p 'test_ccr_fallback_*.py'
```

The policy tests cover cross-consumer updates, primary and limit retention,
invalid configurations and private credential loading. Runtime tests require
`ccr-rust` on PATH (or `CCR_TEST_BINARY`) and exercise the installed binary against
local Responses and Anthropic fixtures: primary success, each successive
fallback, preserved max reasoning requests, and all-tier rate limiting with
backoff. These are deterministic protocol checks, not live model quality tests.
Qualify a real client tool round trip separately after adding a provider.
