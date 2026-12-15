# Z.AI Anthropic endpoint: empirical contract

Everything below was verified live against `https://api.z.ai/api/anthropic/v1`
on 2026-09-23 through CCR-Rust, probing with generated PNGs (solid colors and
a structured red/blue split image). Where official Z.AI documentation and
observed behavior could differ, this file records observed behavior.

The 2026-09-23 results are kept as dated observations. The model guidance
changed on 2026-11-23: GLM-5.4 superseded GLM-5.3 and GLM-5.3-Flash as the
Z.AI coding-plan model and the Z.AI vision head. See
[Model behavior observed](#model-behavior-observed).

## Endpoint and authentication

- Base URL: `https://api.z.ai/api/anthropic/v1`, messages route
  `/v1/messages` (CCR appends `/messages` to the base).
- Auth: `Authorization: Bearer <key>` (configure `"auth_header":
  "authorization"` on the provider; CCR's default is `x-api-key`, which this
  endpoint does not accept).
- 401 body: `{"error":{"message":"token expired or incorrect","type":"401"}}`.
- The OpenAI-compatible sibling `https://api.z.ai/api/v1` (chat completions)
  takes the same key with `Authorization: Bearer`.

Provider block used locally (`~/.claude-code-router/config.json`):

```json
{
  "name": "zai",
  "api_base_url": "https://api.z.ai/api/anthropic/v1",
  "api_key": "${CCR_ZAI_API_KEY}",
  "protocol": "anthropic",
  "auth_header": "authorization",
  "models": ["glm-5.4"],
  "honor_ratelimit_headers": false
}
```

## Content blocks

- Native Anthropic blocks (`text`, `image`, `tool_use`, `tool_result`,
  `thinking`) are accepted as-is. CCR passes `messages[].content` through
  verbatim when no normalization is needed.
- **OpenAI-style blocks are silently ignored.** A `{"type":"image_url",...}`
  block in message content does not error; the model just never sees the
  image. CCR-Rust converts `image_url` to Anthropic `image` blocks at its
  internal boundary (commit `24260ee`), so Responses/chat clients are
  protected from this, but raw API callers must send native blocks.
- Images: both `{"type":"base64","media_type":...,"data":...}` and
  `{"type":"url","url":...}` sources are processed. A 64x64 PNG added roughly
  150-160 input tokens in probes.

## Streaming

Standard Anthropic SSE: `message_start`, `ping`, `content_block_start`
(`thinking` blocks carry `signature` and stream via `thinking_delta`; text
via `text_delta`), `content_block_stop`, `message_delta`, `message_stop`.
Reasoning models emit `thinking` blocks first; clients that discard them
still receive the final text.

## Model behavior observed

- **Vision policy: use glm-5.4 for image workloads, never glm-5.3.** The
  2026-11-23 qualification probed the Responses endpoint CCR dispatches to for
  the `zai` provider (`https://api.z.ai/api/v1`, `POST /responses`) and read a
  two-color PNG correctly (`left=red, right=blue`, then `left=green,
  right=yellow` on a second pair), so glm-5.4 is the Z.AI vision head as well
  as the coding-plan primary. The identical probe sent to glm-5.3 returned
  "I can't see any image content here": glm-5.3 is text-only, so an image
  request pinned to it is refused instead of answered.
- Dated 2026-09-23 observation, superseded for routing: glm-5.3 flash (flashx)
  had native (offloaded) vision and read structured probes correctly, while
  glm-5.3 standard segmented image layout reliably (it answered with the
  correct left/right structure) but misread colors, solid blue as
  "green"/"purple" and red as "blue", across both zai endpoint styles. Both
  models are registered but unrouted.
- Solid single-color tiny images (1x1) are misclassified even by otherwise
  accurate models; use structured probes when verifying image transport.

## Verifying image transport (reusable probes)

Generate a two-color PNG, send it as an Anthropic image block, and expect
`left=red, right=blue`:

```bash
python3 - <<'EOF'
import zlib, struct, base64, json
def chunk(t, d):
    c = t + d
    return struct.pack('>I', len(d)) + c + struct.pack('>I', zlib.crc32(c) & 0xffffffff)
w, h = 256, 128
raw = b''.join(b'\x00' + (bytes((255,0,0))* (w//2) + bytes((0,0,255))*(w//2)) for _ in range(h))
png = b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', w, h, 8, 2, 0, 0, 0)) \
    + chunk(b'IDAT', zlib.compress(raw)) + chunk(b'IEND', b'')
body = {"model":"glm-5.4","max_tokens":1024,"stream":False,"messages":[{"role":"user","content":[
    {"type":"text","text":"Two colored halves. Reply exactly as left=<color>, right=<color>"},
    {"type":"image","source":{"type":"base64","media_type":"image/png","data":base64.b64encode(png).decode()}}]}]}
open('/tmp/image-probe.json','w').write(json.dumps(body))
EOF
curl -s http://127.0.0.1:3456/v1/messages -H 'content-type: application/json' \
  -H 'anthropic-version: 2023-06-01' --data-binary @/tmp/image-probe.json
```

Input-token inflation (roughly +150 tokens versus the text-only prompt)
confirms the image was processed; a model claiming "no image attached" means
transport dropped it, while a plain text-only refusal means the model cannot
see images at all.

## Operations: restart with credentials (do not bypass)

The local configs reference `api_key: "${CCR_ZAI_API_KEY}"` and the other
provider references approved by the shared fallback policy. Those variables are
injected only by the governed `serve*.py` launchers, which read `runtime-credentials.json`
(mode 0600) and `execve`s the router. Starting `ccr-rust` directly from a shell
without those variables normally fails startup validation because the literal
placeholders remain unexpanded. If `CCR_ALLOW_UNEXPANDED_CREDENTIALS=true` is
also set, the providers return 401 with the placeholder string as the key; the
failure looks exactly like an expired credential. This happened on 2026-09-23
after a manual restart and was misdiagnosed as key expiry before the env loss
was found.

Canonical restarts on this workstation go through `ccr-service-restart`
(which wraps Arbiter's idle-gated service protocol around launchd), not manual
shells or bare `launchctl kickstart -k`:
the main, worker, OCR, and authenticated LaunchAgents all run the governed
`serve*.py` launchers with
`KeepAlive`, so a manually started listener fights the agent (recurring
"Address already in use") and the agent reclaims the port within seconds of
any manual process exiting.

```bash
ccr-service-restart main --wait 5m
ccr-service-restart worker --wait 5m
ccr-service-restart ocr --wait 5m
ccr-service-restart auth --wait 5m
```

Service logs land under `~/.claude-code-router/logs/`, not the manual
`ccr-34xx.log` files. The launchers read
`runtime-credentials.json` (mode 0600; entries limited to the references in the
governed configs, such as `CCR_ZAI_API_KEY`, `CCR_DEEPSEEK_API_KEY`, and
`CCR_MINIMAX_API_KEY`) and injects them before exec, so
launchd-spawned processes always carry credentials. If you must start
manually, use `serve.py` the same way — never raw `ccr-rust start`.

Check for in-flight `codex exec` workers before restarting the 3457 service;
drain first. Verify after restart: `curl -s http://127.0.0.1:PORT/health`,
one cheap completion per provider, and
`ps eww <pid> | tr ' ' '\n' | grep '^CCR_' | sed 's/=.*/=<set>/'` must show
the injected variable names (the `sed` redaction keeps values out of the
terminal and any captured logs).

CCR-Rust also refuses to start (`unexpanded credential references: ...`) when
a provider `api_key` or `extra_headers` value still contains a `${VAR}`
placeholder after environment expansion, so a raw `ccr-rust start` without
the launcher fails immediately instead of serving placeholder-key 401s.
`CCR_ALLOW_UNEXPANDED_CREDENTIALS=true` overrides for intentionally keyless
setups, and any 401 that still occurs with a placeholder key carries a
restart hint in the router log.

## Related

- [Debug capture](debug_capture.md) for wire-level request/response records.
- [Configuration](configuration.md) for provider schema and env expansion.
- Image routing matrix and the conversion fix: commit `24260ee`; request
  body limits: commit `e106d12` and `MAX_REQUEST_BODY_BYTES`.
