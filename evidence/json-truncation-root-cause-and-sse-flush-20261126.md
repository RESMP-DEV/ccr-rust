# JSON truncation: root cause and SSE end-of-stream flush, 2026-11-26

The question was whether tool-call JSON truncation ("EOF while parsing an
object") can be made less common, on the theory that it is deterministic once
a request is in flight. Answer: it is not a model that emits invalid JSON, and
it is not deterministic in the replay sense. The dominant cause is a router
that drops the last SSE frame, and that is fixed.

Agent: Codex on `zai,glm-5.4` through CCR. Analysis
`build/reports/toolcall-census/truncation-analysis.md`; router map
`build/reports/prompt-distill/router-json-repair-surface.md`.

## What the corpus shows

| Measure | Value |
| --- | --- |
| Anchored events, all dates | 714 |
| Raw substring matches at cutoff | 779 (65 were echoes of the census report itself) |
| glm-5.3 | 180 (25.5%) |
| minimax-m3.1-flash | 530 (74.5%) |
| glm-5.4 | 0 |
| Clean JSON prefix | 714 of 714 |
| Cut inside a string value | 0 |
| Missing only closing containers | 520 (72.8%) |
| Cut after a number token | 194 (27.2%) |
| Median cut position | 240 characters |
| Median turn output tokens | 207.5 |

Two hypotheses die here. The escaping hypothesis is dead: 0 of 714 payloads
contain an unescaped quote, raw newline, control character, or backslash
anomaly, so the model never emitted invalid JSON. The output-limit hypothesis
is dead too: the failing records carry `fallback_token_limit_override` values
of 12000 (544) and 3000 (170), but the median failing turn emitted 207.5
output tokens, far under either limit.

What remains is a lost tail. Every event is at container depth 1, and 520 are
missing nothing but `}` and `]`. Both failing models fail the same way, which
points at the component they share.

## Root cause in the router

`SseFrameDecoder::push` in `src/sse.rs` emits only frames terminated by a
blank line, and the type had no finish or flush method. Bytes still buffered
when the upstream stream ended were never parsed, so a provider that closes
the stream without a trailing blank line loses its final frame. For a tool
call that frame carries the closing brace and the finish reason, which is
exactly the observed signature: arguments truncated at depth 1, and
`finish_reason` left as `None` so `create_stream_stop_events` synthesizes a
clean-looking `message_stop` with `end_turn`.

## The fix

- `src/sse.rs:142` adds `SseFrameDecoder::finish()`. It returns nothing and
  clears the buffer when `discard_until_boundary` is set or the tail ends
  mid-line; otherwise it parses the newline-terminated pending buffer. A
  genuinely partial read stays discarded, matching prior behavior.
- `src/router/streaming.rs:241` and `:607` call `finish()` after each read
  loop, feed recovered frames through the same per-frame macros as `push()`,
  and run the clean-completion check after the flush so a recovered terminal
  frame counts.
- Six new tests: four decoder tests, plus
  `flush_recovers_final_openai_tool_call_without_blank_line` and
  `flush_recovers_final_anthropic_tool_call_without_blank_line`. With both
  flush calls replaced by `push(&[])`, both streaming tests fail; restored,
  both pass.

## Deployment

- Built from a clean HEAD worktree, `.worktrees/deploy-eof-flush`, because the
  main checkout is dirty with other agents' in-flight work and its tree has 6
  failing tests that do not exist at HEAD.
- Full suite in that worktree: 30 test binaries ok, 0 failed.
  `cargo fmt --check` and `cargo clippy --all-features --locked --lib
  --tests` exit 0.
- `cargo install --path . --force` exited 0; previous binary kept at
  `~/.cargo/bin/ccr-rust.bak-20261126`.
- `ccr-service-restart main --wait 5m` exited 0: pid 25321 → 52758, idle wait
  1.3 s, health true. A real tool round trip through the new binary printed
  `DEPLOY_OK` with 0 failed commands.

## Determinism and retry

The corpus cannot show determinism by replay: no two events share a
conversation prefix, so a retry is a new sample, not a replay. Of 512
observed retries, 396 parsed successfully (77.3%), 33 cut at the same
position, and 83 at a different one. So retry is a real mitigation for the
residual, and the failure is not a deterministic stuck state.

## Repairability, for the residual

A mechanical repair closes open containers and parses. It recovers 520 of 714
(72.8%) with no value changed, which is exact. It would silently change a
value in 181 cases (25.4%), all in the after-number class where the number may
be a prefix, and 13 (1.8%) would not match the tool's argument names. Repair
was not implemented: the flush addresses the cause, and repair belongs behind
a retry for the cases it cannot fix exactly.

## Non-claims

- No post-change window has been measured. The pre-deploy census baseline is
  449 GLM sessions, 71,177 calls, 4,449 failed, 192 in the `json_truncation`
  class by the census predicate; the anchored analysis counts 714 because it
  includes MiniMax sessions and uses a different predicate.
- The corpus records no provider finish reason and no SSE chunk boundary, so
  it cannot directly show a stream that ended without a finish reason. The
  diagnosis rests on the code path plus the cut signature.
- The repair and retry paths are measured, not built.
- The main checkout still carries the same source change alongside other
  agents' uncommitted work; its 6 failing tests
  (`config_entry_point_rejects_model_map_with_unknown_target`,
  `provider_model_map_aliases_retired_model_for_upstream`,
  `qoder_lane_fields_are_exposed_in_list_show_and_human_output`, and three
  others) are absent at HEAD and are not caused by this change.
