# Optional OpenTelemetry export

CCR keeps its local logs and Prometheus endpoint when telemetry is disabled.
Build with `--features telemetry` (or `--all-features`) to include the exporter.
Default builds omit its dependencies. Only server commands initialize it.
The app uses reqwest 0.12; the exporter needs a separate pinned reqwest 0.13
alias to match `opentelemetry-otlp` 0.32. Collapse that alias only during an
app-wide reqwest upgrade.
To send minimal request spans to a local OpenTelemetry Collector, set:

```sh
CCR_OTEL_ENDPOINT=http://127.0.0.1:4318/v1/traces ccr-rust start
```

Only literal loopback HTTP endpoints ending in `/v1/traces` are accepted.
The exporter disables redirects and proxy discovery to preserve this boundary.
Configure the Collector's Azure Monitor exporter with the Application Insights
connection string; CCR does not need Azure credentials. The Collector can also
scrape `http://127.0.0.1:3456/metrics` for existing request, token, cache,
first-token, throughput, rate-limit, and estimated-cost metrics.

Exported request spans contain method (GET/POST/OPTIONS/OTHER), the matched route
template, HTTP status, and whether the body reached end of stream. They exclude
raw URLs and query strings, path parameters, headers, request/response bodies,
error strings, tool outputs, and source-file locations. Request spans last until
the response body completes or is dropped; cancelled bodies remain incomplete.
HTTP 4xx/5xx and body errors mark the span as an error. Both end-of-stream polls
and final-frame size hints record completion. Trace completion measures body production, not receipt by
the remote client.

Only the `ccr_telemetry` tracing target reaches the exporter. Local logging's
`RUST_LOG` filter remains independent. No incoming trace context is trusted or
propagated in this initial integration.

The SDK queues at most 1,024 spans, exports batches of at most 128 on its own
worker, and applies a two-second HTTP timeout. Export failures can lose telemetry;
they do not delay request handling. Successful and failed command dispatch both
attempt a bounded three-second flush off the async runtime. An invalid endpoint
or exporter initialization failure disables export and reports a fixed diagnostic
without displaying configuration.

Apply tail sampling at the Collector: retain error traces within bounded memory
and queue limits, and sample 10% of successful traces. Keep Prometheus counters
unsampled. Use a workspace ingestion cap and alerts as secondary cost controls;
daily caps can overshoot. Do not forward unrestricted application logs.

## Centralized telemetry hub

`python3 scripts/ccr_telemetry_hub.py` builds a local telemetry snapshot from
CCR configuration and listener state plus toolbelt telemetry files, using only
the Python standard library and never emitting credentials. Flags are `--json`
to print the full snapshot, `--check` to enforce error findings as an exit
code, `--write-report [PATH]` (default
`build/reports/telemetry-hub/latest.json`) or its `--output` alias to write the
report, `--ccr-root`, `--state-root`, and `--repo-root` to override input
roots, `--no-live-probes` to skip HTTP listener checks, `--minimax-usage-json`
and `--minimax-status-json` to provide external snapshots, and
`--watch-max-age-seconds` (default 3600), `--jsonl-max-age-seconds` (default
86400), and `--listener-timeout-seconds` (default 3.0) to control age and
timeout thresholds.

The snapshot has four sections: `listeners`, `dynamic_capabilities`,
`quota_and_reset_cards`, and `external_telemetry`. When a check fails, the
snapshot includes a deterministic `findings` list; each finding has `id`,
`severity` (`error` or `warn`), `section`, and `detail`. `--check` exits `1`
if any `error` finding is present, otherwise `0`.

Validation includes response preservation, secret sentinels in headers, bodies,
path parameters and query strings, error status, streaming, cancellation and
disabled-export routing. The Azure destination and Collector require separate
deployment and live verification.
Run `cargo test --locked --all-features` for the complete local validation gate;
`cargo test --locked --features telemetry` is the minimum gate for the privacy
and transport suites. No GitHub Actions telemetry test job is enabled.
Run `python3 -m unittest discover -s scripts -p 'test_ccr_telemetry_hub.py'`
for the telemetry hub suite.

References:
- https://learn.microsoft.com/azure/developer/rust/sdk/logging
- https://github.com/open-telemetry/opentelemetry-collector-contrib/tree/v0.161.0/exporter/azuremonitorexporter
