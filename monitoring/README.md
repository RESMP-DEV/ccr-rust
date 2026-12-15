# Monitoring ccr-rust

CCR exports Prometheus metrics on `/metrics`. The names in this document match
the metrics registered by `src/metrics/mod.rs` and `src/ratelimit.rs`. The
`tier` label values are the tier identifiers in the configured routing chain.

## Requests and latency

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `ccr_requests_total` | Counter | `tier` | Total requests routed through a tier. |
| `ccr_request_duration_seconds` | Histogram | `tier` | End-to-end request duration in seconds. |
| `ccr_frontend_requests_total` | Counter | `frontend` | Total requests received by frontend. |
| `ccr_frontend_request_duration_seconds` | Histogram | `frontend` | Request duration by frontend. |
| `ccr_served_model_requests_total` | Counter | `tier`, `served_model` | Requests by the model that actually served them. |
| `ccr_tier_ewma_latency_seconds` | Gauge | `tier` | Exponentially weighted average latency per tier. |
| `ccr_ttft_seconds` | Histogram | `tier` | Time to first token for streamed responses. |
| `ccr_output_tokens_per_second` | Histogram | `tier` | Output-token throughput. |
| `ccr_active_requests` | Gauge | none | In-flight requests, streaming and non-streaming. |
| `ccr_active_streams` | Gauge | none | Currently active SSE streams. |
| `ccr_peak_active_streams` | Gauge | none | High-water mark for concurrent SSE streams. |

`frontend` is `codex` or `claude_code`. The request-duration histogram uses
0.1, 0.5, 1, 2, 5, 10, 30, and 60 second buckets. The TTFT histogram uses
0.1 through 30 second buckets, and the throughput histogram uses 1 through 200
tokens per second.

## Failures, retries, and admission control

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `ccr_failures_total` | Counter | `tier`, `reason` | Terminal failures by cause. |
| `ccr_deterministic_rejections_total` | Counter | `tier` | Deterministic upstream rejections. |
| `ccr_rate_limit_hits_total` | Counter | `tier` | HTTP 429 responses received. |
| `ccr_rate_limit_backoffs_total` | Counter | `tier` | Rate-limit backoffs started. |
| `ccr_retry_sweeps_total` | Counter | none | Retry sweeps performed while holding exhausted requests open. |
| `ccr_retry_budget_overflow_total` | Counter | none | Retries rejected by the process-wide retry budget. |
| `ccr_tier_inflight` | Gauge | `tier` | Current in-flight upstream attempts. |
| `ccr_tier_limit` | Gauge | `tier` | Current AIMD admission limit. |
| `ccr_tier_inflight_tokens` | Gauge | `tier` | Current in-flight estimated prompt tokens. |
| `ccr_admission_defers_total` | Counter | `tier` | Attempts deferred at an AIMD admission limit. |
| `ccr_hedges_launched_total` | Counter | none | Hedge fallback attempts launched. |
| `ccr_hedge_wins_total` | Counter | `tier` | Hedge attempts that won the race. |
| `ccr_primary_hedge_wins_total` | Counter | `tier` | Primary attempts that won after a hedge launched. |
| `ccr_hold_wait_seconds` | Histogram | none | Wall-clock time exhausted requests were held before a terminal response. |

## Tokens and cost

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `ccr_input_tokens_total` | Counter | `tier` | Input tokens consumed. |
| `ccr_output_tokens_total` | Counter | `tier` | Output tokens generated. |
| `ccr_reasoning_tokens_total` | Counter | `tier` | Reasoning tokens, a labeled subset of output tokens. |
| `ccr_cache_read_tokens_total` | Counter | `tier` | Cache read tokens. |
| `ccr_cache_creation_tokens_total` | Counter | `tier` | Cache creation tokens. |
| `ccr_pre_request_tokens_total` | Counter | `tier`, `component` | Estimated pre-send input tokens by component. |
| `ccr_pre_request_tokens` | Histogram | `tier` | Distribution of estimated pre-send input tokens. |
| `ccr_cost_usd_total` | Counter | `tier` | Estimated USD cost for priced tiers. |
| `ccr_token_drift_absolute` | Gauge | `tier` | Absolute input-token estimate drift. |
| `ccr_token_drift_pct` | Gauge | `tier` | Percentage input-token estimate drift. |
| `ccr_token_drift_alerts_total` | Counter | `tier`, `severity` | Token-drift threshold alerts. |

The drift gauges measure `local_estimate - upstream_reported`. Reasoning
tokens are already included in output tokens; do not subtract them.

## Streaming and reasoning policy

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `ccr_stream_backpressure_total` | Counter | none | Times an SSE producer blocked on a full channel buffer. |
| `ccr_rejected_streams_total` | Counter | none | Streams rejected by the concurrency limit. |
| `ccr_reasoning_policy_evaluations_total` | Counter | `tier`, `protocol`, `outcome`, `reason`, `requested_effort`, `effective_effort`, `attempt`, `request_kind` | Reasoning-policy evaluations. |
| `ccr_reasoning_policy_changes_total` | Counter | `tier`, `protocol`, `change`, `reason`, `request_kind` | Reasoning-policy wire changes. |

For reasoning-policy labels, `requested_effort` is the client-requested effort,
`effective_effort` is the effort selected after policy evaluation, `attempt`
distinguishes initial requests from retry attempts, and `request_kind`
distinguishes the request class. The remaining labels carry the policy outcome,
decision reason, protocol, and wire-change type.

## Dashboard Setup

Merge the contents of `prometheus-snippet.yml` into your Prometheus
configuration. The supplied snippet scrapes `/metrics` from every active CCR
listener port: 3456, 3457, 3458, and 3461.

## Example Queries

Request rate by tier:

```promql
sum by (tier) (rate(ccr_requests_total[5m]))
```

Request latency by tier:

```promql
histogram_quantile(0.95, sum by (tier, le) (rate(ccr_request_duration_seconds_bucket[5m])))
```

Failure rate by tier and reason:

```promql
sum by (tier, reason) (rate(ccr_failures_total[5m]))
```

Current concurrency:

```promql
ccr_active_requests
```

Request rate by actually served model:

```promql
sum by (tier, served_model) (rate(ccr_served_model_requests_total[5m]))
```
