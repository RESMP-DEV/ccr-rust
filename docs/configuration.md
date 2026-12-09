# CCR-Rust Configuration

For opt-in client launches and service operation, see [Local operation](local-operation.md).
For separate personal/corporate credentials, see [Authentication suites](auth-suites.md);
multiple provider entries in a shared fallback list do not isolate accounts.

## Config File Location

CCR-Rust reads its configuration from a JSON file. The location is determined by:

| Method | Value |
|--------|-------|
| CLI flag | `--config path/to/config.json` |
| Environment | `CCR_CONFIG=path/to/config.json` |
| Default | `~/.claude-code-router/config.json` |

## Environment Variables

CCR-Rust supports environment variable expansion in config files using `${VAR_NAME}` syntax:

```json
{
    "Providers": [
        {
            "name": "gemini",
            "api_key": "${GEMINI_API_KEY}",
            ...
        }
    ]
}
```

### Where variables come from

`${VAR_NAME}` is expanded from the **router process's environment** at config
load time. CCR-Rust does not read `.env` files itself — export the variables
in the shell that starts the router, or configure them in your service manager
(systemd `Environment=`, Docker `-e`, etc.):

```bash
export GEMINI_API_KEY=your-key-here
export DEEPSEEK_API_KEY=sk-xxx
export MINIMAX_API_KEY=mk-xxx
ccr-rust start
```

If you prefer keeping keys in a `.env` file, load it into the shell first
(e.g. `set -a; . ~/.claude-code-router/.env; set +a`) before starting CCR-Rust.

Check every required variable for a nonempty value before startup, without
printing it (for example, `: "${GEMINI_API_KEY:?Missing GEMINI_API_KEY}"`).
If expansion fails, the current loader warns and retains the raw config;
`validate` alone therefore does not prove credentials were loaded or accepted
by a provider. A sourced `.env` is executable shell code: use only a trusted,
private file.

### Security Best Practice

| Method | Security | Use Case |
|--------|----------|----------|
| `.env` file | Medium | Development (add to `.gitignore`) |
| Environment | High | Production, CI/CD |
| Hardcoded | Low | Never use in shared code |

See [Gemini Integration](gemini-integration.md) for detailed security guidance.

## Full Schema

```json
{
  "Providers": [
    {
      "name": "provider-name",
      "api_base_url": "https://api.example.com/v1/chat/completions",
      "api_key": "sk-...",
      "models": ["model-a", "model-b"],
      "modelMap": {"model-a": "model-b"},
      "pricing": {
        "input_per_million_tokens": 1.0,
        "output_per_million_tokens": 4.0
      },
      "model_pricing": {
        "model-b": {
          "input_per_million_tokens": 3.0,
          "output_per_million_tokens": 12.0
        }
      },
      "transformer": {
        "use": ["transformer-name"],
        "model-specific": { "use": ["override-transformer"] }
      }
    }
  ],
  "Router": {
    "default": "provider,model",
    "background": "provider,model",
    "think": "provider,model",
    "gpRouting": {
      "enabled": true,
      "maxCandidates": 32,
      "acquisition": "ucb"
    },
    "webSearch": "provider,model",
    "tierRetries": {
      "tier-0": {
        "max_retries": 3,
        "base_backoff_ms": 100,
        "backoff_multiplier": 2.0,
        "max_backoff_ms": 10000
      }
    }
  },
  "PORT": 3456,
  "HOST": "127.0.0.1",
  "AUTH_PORT": 3459,
  "AUTH_HOST": "127.0.0.1",
  "API_TIMEOUT_MS": 600000,
  "CLIENT_API_KEY": "${CCR_CLIENT_API_KEY}",
  "PROXY_URL": "http://proxy.example.com:8080",
  "POOL_MAX_IDLE_PER_HOST": 64,
  "POOL_IDLE_TIMEOUT_MS": 90000,
  "SSE_BUFFER_SIZE": 32,
  "Plugins": {
    "dir": "~/.claude-code-router/plugins",
    "plugins": {}
  }
}
```

## Providers

Each provider entry configures an upstream API endpoint.

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `name` | string | Yes | - | Unique identifier for this provider. Used in router routes. |
| `api_base_url` | string | Yes | - | Full URL to the API endpoint. |
| `api_key` | string | Yes | - | API key for authentication. |
| `models` | array | Yes | - | List of model names available from this provider. |
| `modelMap` | object | No | `{}` | Provider-level model alias map: maps a requested model id onto the upstream model id this provider serves. Applied at dispatch time, and it takes precedence over the built-in model canonicalization rules. Every target must be listed in the provider `models` list, and an entry must not map a model onto itself. |
| `pricing` | object | No | - | Provider-default input/output prices in USD per million tokens, with optional cached-input rates. |
| `model_pricing` | object | No | - | Model-keyed price overrides using the same rate fields. |
| `transformer` | object | No | - | Request/response transformation configuration. |
| `force_reasoning_effort` | string | No | - | Force `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max` on every OpenAI-protocol request. |
| `force_adaptive_thinking` | boolean | No | false | Insert `thinking: {"type":"adaptive"}` after protocol normalization. Pair it with `force_reasoning_effort: "none"` for providers whose non-thinking mode requires the adaptive marker. |
| `maxInflight` | number | No | 8 | Initial and maximum per-route in-flight attempts for AIMD admission control. Values must be from 1 through 64. A 429 halves the current route limit; a clean completion grows it by one. |
| `maxInflightTokens` | number | No | - | Optional per-route in-flight prefill-token budget. Admission defers a request (it falls to the next eligible tier without an upstream attempt) when the route's reserved in-flight token total plus the request's pre-request estimate would exceed this budget. Use for providers whose 429s are token-volume collisions rather than request-count limits (measured for MiniMax 2026-10-22). Values must be from 1,000 through 4,000,000. The budget is static; the count AIMD continues to run alongside it. |

`force_reasoning_effort` is valid only for the default `openai` provider
protocol. Configuration validation rejects unsupported values and other
protocols before the router starts. `force_adaptive_thinking` applies on the
same OpenAI-protocol path and is intended for providers that require the
adaptive marker together with `reasoning_effort: "none"` to disable reasoning.

`modelMap` is a provider-level model alias map. It maps a requested model id
onto the upstream model id that the provider actually serves, so a retired
model name can be aliased onto its successor without changing client pins.
The mapping is applied at dispatch time and takes precedence over the built-in
model canonicalization rules. Load-time validation rejects a map target the
provider does not list in its `models` list, and rejects an entry that maps a
model onto itself.

```json
{
  "name": "zai",
  "api_base_url": "https://api.z.ai/api/v1",
  "api_key": "${ZAI_API_KEY}",
  "models": ["glm-5.4"],
  "modelMap": {
    "glm-5.3": "glm-5.4",
    "glm-5.3-flash": "glm-5.4",
    "glm-5.3-flashx": "glm-5.4"
  }
}
```

### Reasoning controls across protocols

For Anthropic-compatible upstreams, CCR preserves the native `thinking` and
`output_config` objects, including numeric thinking budgets. OpenAI Chat
`reasoning_effort` and Responses `reasoning.effort` map to
`output_config.effort`; for example, `"max"` reaches the upstream as `"max"`.
A non-null `output_config.effort` takes precedence, and other members of
`output_config` remain intact. A null effort allows an explicit OpenAI effort
to fill it. Malformed native controls remain intact for Anthropic provider
validation. Requests without these controls do not acquire a reasoning setting,
including during tool-result normalization for DeepSeek-named models.

This mapping does not invent thinking budgets or infer a thinking mode from
an effort label. The destination provider decides which effort strings and
thinking modes its model accepts. CCR passes effort strings through without
silently lowering them; unsupported values can therefore produce an upstream
validation error. The native-effort precedence above applies when translating
to Anthropic. Native OpenAI/Responses passthrough retains its original request
controls, including any mixed-protocol fields; it does not reconcile a supplied
Anthropic `output_config` with OpenAI reasoning controls. Use the destination
protocol's native controls on passthrough requests.

Provider-specific reasoning controls are not interchangeable. MiniMax-M3 uses
`{"thinking":{"type":"adaptive"}}`: CCR does not convert a numeric depth or
effort setting into that mode, and its signed thinking blocks must be replayed
unchanged on the next native Messages request. The Responses adapter carries
the same ordered blocks in a reasoning item's opaque `encrypted_content` and
restores them before an Anthropic provider receives tool results. GLM-5.3
accepts only the `low`, `high`, and `max` effort labels and defaults to `max`
when no control is supplied. A Chat `reasoning_effort` or Responses
`reasoning.effort` value
of `max` maps to `output_config.effort: "max"`, while a native Messages client
supplies that same `output_config` directly. Z.AI's Coding Plan accepts
additional Codex labels such as `xhigh` but normalizes them to these native
levels; do not describe such aliases as distinct GLM-5.3 model levels.

Non-streaming native Messages responses that contain JSON, including a raw
JSON fallback with a non-Anthropic schema, use `application/json`. Responses
translated from OpenAI upstreams also carry that JSON media type. Serialization
errors remain in the router error path. Malformed upstream bytes are not
relabeled as JSON.

When translating native Messages to OpenAI, an explicit
string `output_config.effort` maps back to `reasoning_effort` and overrides
model-name heuristics. A non-null, non-string effort suppresses the heuristic
and is omitted because the translated OpenAI field accepts strings only;
missing or null effort retains the existing model defaults. A Responses
`reasoning` object without `effort` leaves effort unset.

Messages-to-OpenAI translation maps only `output_config.effort`. Other members,
including `output_config.format`, are omitted; CCR does not convert the
Anthropic schema format to OpenAI `response_format`. Structured-output
constraints therefore do not survive this translation, including failover to
an OpenAI-protocol provider. For requests that require schema enforcement, keep
Messages requests on compatible Anthropic providers, or send native OpenAI
Chat requests with `response_format` through an OpenAI passthrough route.

### Provider and Model Pricing

Pricing is optional. When configured, both `input_per_million_tokens` and
`output_per_million_tokens` are required. Two more rates are individually
optional: `cache_read_per_million_tokens` (the discounted rate for cached
input reads) and `cache_creation_per_million_tokens` (the surcharged rate for
cache writes on providers that bill them). When a cached rate is unset, tokens
in that class contribute nothing to the cost estimate: the reported cost stays
an honest lower bound instead of billing cached traffic at the full input
rate. A `model_pricing` entry overrides the provider default for that model:

```json
{
  "pricing": {
    "input_per_million_tokens": 1.0,
    "output_per_million_tokens": 4.0,
    "cache_read_per_million_tokens": 0.1,
    "cache_creation_per_million_tokens": 1.25
  },
  "model_pricing": {
    "premium-model": {
      "input_per_million_tokens": 3.0,
      "output_per_million_tokens": 12.0
    }
  }
}
```

CCR-Rust estimates pre-dispatch cost from the request input estimate and the
configured output-token budget. The continuous feature is normalized relative
to the priced candidates in that request. Missing pricing remains explicitly
unknown; it is never treated as free.

### Provider Transformer Configuration

The `transformer` object defines how requests and responses are modified when routing through this provider.

```json
{
  "transformer": {
    "use": ["deepseek", "tooluse"],
    "model-name": { "use": ["alternative-transformer"] }
  }
}
```

| Subfield | Type | Description |
|----------|------|-------------|
| `use` | array | Provider-level transformer chain applied to all models. |
| `<model-name>` | object | Model-specific transformer override (key is model name). |

#### Transformer Entry Formats

Each entry in the `use` array can be:

1. **Bare string**: Simple transformer name without options
   ```json
   "use": ["deepseek", "openrouter"]
   ```

2. **Tuple with options**: Transformer name and configuration object
   ```json
   "use": [["maxtoken", {"max_tokens": 65536}]]
   ```

#### Model Override Pattern

Model-specific overrides replace the provider-level transformers for that model:

```json
{
  "transformer": {
    "use": ["deepseek"],
    "deepseek-chat": { "use": ["tooluse"] }
  }
}
```

In this example:
- All models except `deepseek-chat` use the `deepseek` transformer
- `deepseek-chat` uses the `tooluse` transformer instead

## Router

The `Router` section configures how incoming requests are routed to providers.

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `default` | string | Yes | - | Default route format: `"provider,model"`. |
| `background` | string | No | - | Route for background tasks. |
| `think` | string | No | - | Route for reasoning/thinking models. |
| `webSearch` | string | No | - | Route for web search requests. |
| `tierRetries` | object | No | - | Per-tier retry configuration. |
| `forceNonStreaming` | boolean | No | false | Disable streaming for agent workloads. |
| `ignoreDirect` | boolean | No | false | Ignore client model targeting, enforce tier order. |
| `strictDirect` | boolean | No | false | Make explicit `provider,model` requests strict: only that route is attempted and no fallback tier can answer. Per-request opt-in is also available with `x-ccr-strict-model: true` or the `strict:` model prefix. Cannot be combined with `ignoreDirect`. |
| `strictTierOrder` | boolean | No | false | Use `tiers` as a strict preference chain: configured order is attempted verbatim and a tier only serves when every earlier tier fails. Disables EWMA latency reordering, cold-start shuffling, and GP reordering of the chain. Cannot be combined with `topK` (rejected at config load). |
| `modelAliases` | object | No | `{}` | Map exact bare client model IDs to configured `provider,model` routes. Ignored for routing when `ignoreDirect` is true. |
| `gpRouting` | object | No | disabled | GP-backed request-aware tier reranking. |

For example, `"modelAliases": {"glm-5.3": "zai,glm-5.3"}`
preserves an existing client's bare model selection while `default` and `tiers`
govern fallback. Aliases are exact and do
not chain. Targets must name a configured provider and model. Comma-qualified
requests are never remapped. The resolved route follows normal direct-routing
and fallback rules; this is not an account-isolation mechanism.

An explicit route is normally a preference, not an exclusivity guarantee: the
pinned tier moves to the front and the other tiers remain fallback candidates.
Strict model routing removes that fallback. Opt in per request with
`x-ccr-strict-model: true`, or use the model string `strict:provider,model` when
the client cannot set headers; `Router.strictDirect: true` makes every explicit
route on the listener strict. A strict request collapses the candidate list to
the resolved `provider,model` route, so a 429 or 5xx fails the request instead
of serving another model. Bare model ids still resolve through `modelAliases`
first; a strict request that names no route fails with 400. Same-tier retries
and retry sweeps still apply, but they retry the same model. `strictDirect` and
`ignoreDirect` cannot be combined because `ignoreDirect` disables the explicit
routes strict mode requires.

An alias value may instead be an object with a `route` plus optional
`display_name` and `description` metadata:

```json
"modelAliases": {
  "glm-5.3": "zai,glm-5.3",
  "claude-glm-5.3": {
    "route": "zai,glm-5.3",
    "display_name": "GLM 5.3 (Z.ai via CCR)",
    "description": "Z.ai GLM 5.3 routed through CCR"
  }
}
```

Every alias key is also listed by `GET /v1/models`, carrying the alias's
`display_name` and `description` when configured. Clients with gateway model
discovery (such as Claude Code, which keeps only `/v1/models` ids matching
`claude` or `anthropic`) can therefore discover and select aliased routes with
truthful labels; alias ids without such a prefix are skipped by that client's
filter but remain listed for other clients. Metadata on an alias whose id
collides with a listed provider model id enriches that existing entry instead
of creating a duplicate.

Aliases select routes, not display metadata. CCR preserves upstream-reported
response model IDs, but clients can still display their requested model or
local catalog name. Verify the response model and `x-ccr-tier`, and configure
client model catalogs separately when accurate labels and limits are needed.

### Cost-Aware GP Routing

The standard CCR-Rust build includes GP support. Set `gpRouting.enabled` to
activate it. The encoder supports up to 32 configured provider/model routes;
routes beyond that bound remain available in their configured fallback order.

Cost does not use a fixed scalar penalty. CCR-Rust first forms a posterior
quality credible set: a candidate remains eligible when its upper confidence
bound overlaps the best candidate's lower confidence bound. It then prefers
lower estimated cost only within that statistically indistinguishable set. If
any credible candidate lacks pricing, acquisition order is retained for the
whole set so incomplete metadata cannot bias routing.

### Route Format

Routes use the format `"provider,model"`:
- `provider`: Must match a provider's `name` field
- `model`: Must be listed in that provider's `models` array

Example:
```json
{
  "Router": {
    "default": "deepseek,deepseek-chat",
    "think": "deepseek,deepseek-reasoner"
  }
}
```

### Ignore Direct Routing

By default, if a client sends a request with an explicit `model` in `provider,model` format (e.g., `openrouter,inclusionai/ling-2.6-flash:free`), CCR-Rust will prioritize that tier and move it to the front of the cascade.

This behavior exists because some clients cache the last successful model. However, this can cause problems:

- **Tier bypass**: Cheaper/faster tiers get skipped entirely
- **Load imbalance**: All requests funnel to one provider
- **Unexpected costs**: Expensive fallback tiers become the default

To disable this behavior and strictly enforce your configured tier order:

```json
{
  "Router": {
    "ignoreDirect": true
  }
}
```

With `ignoreDirect: true`, all requests start from tier 0 regardless of what model the client requests.

### Per-Tier Retry Config

The `tierRetries` object defines retry behavior for each backend tier.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `max_retries` | number | 3 | Maximum retry attempts per request. |
| `base_backoff_ms` | number | 100 | Initial backoff delay in milliseconds. |
| `backoff_multiplier` | number | 2.0 | Exponential backoff multiplier. |
| `max_backoff_ms` | number | 10000 | Maximum backoff delay in milliseconds. |

Example:
```json
{
  "Router": {
    "tierRetries": {
      "tier-0": { "max_retries": 3, "base_backoff_ms": 100 },
      "tier-1": { "max_retries": 2, "base_backoff_ms": 200 }
    }
  }
}
```

#### Backoff Calculation

The backoff delay for attempt `n` (0-indexed) is:

```
delay = min(base_backoff_ms * multiplier^n, max_backoff_ms)
```

With defaults (100ms base, 2.0 multiplier, 10000ms max):
- Attempt 0: 100ms
- Attempt 1: 200ms
- Attempt 2: 400ms
- Attempt 3: 800ms
- ...

### Retry Sweeps (hold-the-request-open mode)

By default, once every tier in the cascade has failed, the router immediately
synthesizes a 429 (all rate-limited) or 503 (other failures). The client
harness (Claude Code, Codex, ...) then runs its own retry loop, which
eventually gives up and kills the session's message.

With `retrySweeps` enabled, the router instead keeps the client's HTTP
request in flight and re-cascades the entire tier list after a cooldown. The
harness never observes the failure — it only sees elevated latency. This
trades strict fail-fast semantics for maximum message survival, which is the
right trade for long-lived agent sessions.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | bool | false | Enable held-request re-cascading. |
| `maxSweeps` | number | 0 | Additional full-cascade sweeps after the first before giving up. 0 = unlimited. |
| `sweepCooldownMs` | number | 2000 | Minimum cooldown between sweeps; must be > 0 when enabled (rejected at config load). Stretched to the strongest of: the sweep's Retry-After hints, or the rate-limit tracker's live backoff window for tiers skipped while still cooling down from a 429 (both capped at 60s, the backoff ceiling). The same value becomes the `Retry-After` header on the synthesized 429 when sweeps give up while tiers are still rate-limited. |
| `maxHoldMs` | number | 60000 | Wall-clock cap on holding one request open. 0 is an explicit unlimited opt-in. Enforced at sweep boundaries; the inter-sweep sleep is clamped to the remaining budget. A sweep already in flight when the deadline passes still completes. |

### Retry amplification budget

`Router.retryBudgetPercent` (default 20, range 0..100) bounds global retry
attempts to a percentage of active client requests, with a floor of three.
The budget applies to retries of a tier that already attempted; the first
attempt on each fallback tier is not charged, so budget saturation cannot end
the cascade before a later tier is tried. Once the budget rejects a retry,
CCR completes the current cascade but does not start additional retry sweeps.
Tail-latency hedges remain budget-controlled because they intentionally add a
parallel upstream attempt. Zero disables same-tier retries. Rejected retries
increment `ccr_retry_budget_overflow_total`.

### Conversation stickiness

`Router.stickySessions` is disabled by default while live behavior is
qualified. When enabled, the successful provider family for a conversation
key is remembered for `ttlMs` (default 3600000). On later turns CCR performs
a stable partition: the direct-routing/web-search pinned prefix stays in
place, remembered-family tiers come next in their configured order, and all
  other eligible tiers follow in their configured order. Cross-family movement
  still occurs after the remembered family is exhausted.

### Tail-latency hedging

`Router.hedging` is disabled by default. When enabled,
`ttftThresholdMs` must be greater than zero. If the primary attempt has not
produced a usable upstream result before that threshold, CCR launches the next
eligible tier once and races the two futures. The first usable result wins and
the loser is cancelled. A hedge consumes retry-budget and admission permits,
so a saturated fallback or exhausted budget does not amplify traffic.

Metrics:

- `ccr_hedges_launched_total`
- `ccr_hedge_wins_total{tier}`
- `ccr_primary_hedge_wins_total{tier}`

```json
{
  "Router": {
    "retrySweeps": {
      "enabled": true,
      "maxSweeps": 0,
      "sweepCooldownMs": 2000,
      "maxHoldMs": 60000
    }
  }
}
```

Behavioral details:

- **Tier order is fixed for the lifetime of a held request**; sweeps re-run
  the same cascade rather than re-sorting by EWMA.
- **Deterministic rejections are attempted once per request.** A tier that
  fails with 401/402/403/404 is failed immediately and skipped in all later
  sweeps, since retrying cannot change the outcome. If *every* tier failed
  deterministically, the 503 is surfaced without sweeping at all.
- **Raw upstream 429s are cascaded instead of passed through.** The normal
  429 passthrough path returns the upstream response to the client directly;
  with sweeps enabled it is tracked in the rate-limit backoff tracker and the
  cascade continues.
- Sweeps are counted in the `ccr_retry_sweeps_total` Prometheus metric, and
  each sweep logs `All tiers exhausted; holding request open and re-sweeping`
  with the sweep index and cooldown.
- **A client disconnect cancels the held request.** Hyper drops the handler
  future when the connection closes, which stops the sweep loop and its
  cooldown sleep; abandoned requests do not keep retrying upstream (pinned
  by `client_disconnect_cancels_retry_sweeps`).
- With unlimited sweeps and no hold cap, a request whose client stays
  connected is retried until it succeeds. Make sure the client's own timeout
  (Claude Code / Anthropic SDK default: 10 minutes) matches your tolerance.

## Plugins

Runtime-loadable transformer plugins: executable programs that transform
requests and responses without recompiling the router. Referenced from a
provider's transformer `use` list exactly like built-ins.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `Plugins.dir` | string | `~/.claude-code-router/plugins` | Directory scanned for executable drop-in plugins (plugin name = file stem). A missing directory is not an error. |
| `Plugins.plugins` | object | `{}` | Named plugin declarations (`command`, `args`, `timeout_ms`, `env`, `stages`, `on_error`) that override same-named drop-ins. Built-in transformer names always win. |

Declared plugins are validated at config load, so `start`, `validate`, and
`doctor` fail fast on a broken command. Inspect the effective set with
`ccr-rust plugins` (add `--json` for machine-readable output). Full wire
protocol, failure semantics, and examples: [plugins.md](plugins.md) and
[examples/plugins/](../examples/plugins/).

## Server Configuration

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `PORT` | number | 3456 | HTTP server port. |
| `HOST` | string | `127.0.0.1` | Bind address. |
| `API_TIMEOUT_MS` | number | 600000 | Request timeout in milliseconds (10 minutes). |
| `PROXY_URL` | string | null | Optional HTTP proxy URL. |

## Connection Pool Configuration

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `POOL_MAX_IDLE_PER_HOST` | number | 64 | Maximum idle connections per host. |
| `POOL_IDLE_TIMEOUT_MS` | number | 90000 | Idle connection timeout in milliseconds (90s). |

## SSE Configuration

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `SSE_BUFFER_SIZE` | number | 32 | SSE channel buffer size (number of chunks). |

## Complete Example

```json
{
  "Providers": [
    {
      "name": "zai",
      "api_base_url": "https://api.z.ai/api/coding/paas/v4",
      "api_key": "${ZAI_API_KEY}",
      "models": ["glm-5.2", "glm-5.1", "glm-5-turbo"],
      "transformer": {
        "use": ["anthropic", "glm"]
      },
      "tier_name": "ccr-glm"
    },
    {
      "name": "minimax",
      "api_base_url": "https://api.minimax.io/anthropic/v1",
      "api_key": "${MINIMAX_API_KEY}",
      "models": ["MiniMax-M3", "MiniMax-M2.7"],
      "transformer": {
        "use": ["minimax"]
      },
      "protocol": "anthropic",
      "tier_name": "ccr-mm"
    },
    {
      "name": "deepseek",
      "api_base_url": "https://api.deepseek.com/chat/completions",
      "api_key": "${DEEPSEEK_API_KEY}",
      "models": ["deepseek-chat", "deepseek-reasoner"],
      "transformer": {
        "use": ["deepseek"],
        "deepseek-chat": { "use": ["tooluse"] }
      }
    },
    {
      "name": "gemini",
      "api_base_url": "https://generativelanguage.googleapis.com/v1beta/openai",
      "api_key": "${GEMINI_API_KEY}",
      "models": ["gemini-3-flash-preview"],
      "transformer": { "use": ["anthropic"] }
    }
  ],
  "Router": {
    "default": "zai,glm-5.2",
    "think": "zai,glm-5.2",
    "tiers": [
      "zai,glm-5.2",
      "minimax,MiniMax-M3",
      "deepseek,deepseek-chat"
    ],
    "tierRetries": {
      "tier-0": { "max_retries": 3, "base_backoff_ms": 100 },
      "tier-1": { "max_retries": 2, "base_backoff_ms": 200 }
    }
  },
  "Presets": {
    "coding": { "route": "zai,glm-5.2" },
    "reasoning": { "route": "zai,glm-5.2" },
    "fast": { "route": "minimax,MiniMax-M2.7-highspeed" },
    "documentation": { "route": "gemini,gemini-3-flash-preview" }
  },
  "PORT": 3456,
  "HOST": "127.0.0.1",
  "API_TIMEOUT_MS": 600000
}
```
