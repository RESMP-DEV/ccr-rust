# Tetra vLLM loopback tunnel activation, 2026-12-11

Agent: Codex. This receipt records the activation of the prepared Tetra vLLM
loopback forward and its repointing to the port the live server uses. The
`tetra-vllm` provider is unchanged and remains registered but unrouted.

## Authorization and scope

On 2026-12-11 the user asked to tap the Tetra vLLM through the existing
loopback capability. That supplies the host authorization the
2026-11-13 receipt (`tetra-vllm-last-resort-20261113.md`) and the
2026-11-23 cordon (`glm54-tetra-cordon-20261123.md`) were waiting on. It does
not re-approve the route, so no policy JSON, credential file, or CCR listener
was touched.

## Why the forward had to change

The prepared forward targeted Tetra loopback `127.0.0.1:8317`, where a
vLLM TP4 service for `deepseek-ai/DeepSeek-V4.1-Flash` listened in November.
That service is gone. A read-only guest probe on 2026-12-11 found:

- Tetra exposes four RTX PRO 6000 Blackwell GPUs; GPU 2 holds
  `VLLM::EngineCore` PID 1242517 with 76,022 MiB resident.
- The engine runs in Docker container `qwen4-nvfp4-serve-live`
  (`vllm/vllm-openai:qwen4`, `DeviceIDs ["2"]`, started
  `2026-12-08T03:00:07Z`), as `vllm serve /models/Qwen--Qwen4-35B-A3B-FP8
  --served-model-name Qwen/Qwen4-35B-A3B --host 127.0.0.1 --port 30001`.
- `GET http://127.0.0.1:30001/v1/models` on Tetra returns exactly
  `Qwen/Qwen4-35B-A3B`.

So the remote half of the forward moves to `:30001`. The local half stays
`127.0.0.1:18317`, which is the base URL the registered provider names.

## Changes

- `scripts/tetra_vllm_tunnel.sh`: forward `127.0.0.1:18317:127.0.0.1:30001`.
- `scripts/test_ccr_fallback_policy.py`: pin the new forward and reject the
  retired `:8317` target.
- `scripts/ccr_fallback_policy.py`: comment only. The provider body is
  unchanged, so the policy integrity pin is unchanged.
- `docs/local-operation.md`, `docs/shared-fallback-policy.md`, `CHANGELOG.md`:
  describe the installed state.
- this receipt.

## Deployment on the M4

Installed as byte-identical copies, the same way as the Strata B550 tunnel:

- `scripts/tetra_vllm_tunnel.sh` to
  `/Users/kearm/.local/share/ccr-routing/tetra_vllm_tunnel.sh` (mode `0700`).
- `deploy/com.kearm.tetra-vllm-tunnel.plist` to
  `/Users/kearm/Library/LaunchAgents/` (mode `0644`).
- `launchctl bootstrap gui/501 <plist>`: exit 0.

Observed after bootstrap: `com.kearm.tetra-vllm-tunnel` state `running`,
`runs = 1`, never exited; `ssh` PID 70459 listening on `127.0.0.1:18317`.

## Live proof through the tunnel

From the M4 against `http://127.0.0.1:18317/v1` (the only path to that port is
the SSH forward):

- `GET /v1/models`: HTTP 200 in 0.20 s, ids `["Qwen/Qwen4-35B-A3B"]`.
- `POST /chat/completions` (`max_tokens 32`, `temperature 0`, prompt "Reply
  with exactly the single word: pong"): HTTP 200 in 0.35 s, served model
  `Qwen/Qwen4-35B-A3B`, `finish_reason stop`, content `pong`, usage
  `prompt_tokens 30`, `completion_tokens 17` (14 reasoning), `total_tokens 47`.

## Validation

- `shellcheck scripts/tetra_vllm_tunnel.sh`: exit 0.
- `shfmt -i 4 -d scripts/tetra_vllm_tunnel.sh`: exit 0.
- `python3 scripts/test_ccr_fallback_policy.py`: 63 tests, OK.
- `PYTHONPATH=scripts python3 -m unittest` on
  `test_tetra_tunnel_agent_owns_named_ssh_forward` and
  `test_tetra_vllm_is_registered_but_unrouted`: 2 tests, OK.
- `python3 scripts/quality.py`: 10 of 12 checks pass (format, python-lint,
  rust-sloc-ratchet, shellcheck, clippy, rust-tests, no-default-features,
  debug-binary, python-helpers, vendored-gp-routing); the overall exit is 1.
  `python-format` and `python-typecheck` fail identically on `main` at
  `249a74b` (2 files would be reformatted, 5 diagnostics, all outside the
  hunks changed here), so they are pre-existing and not addressed.
- `plutil -lint deploy/com.kearm.tetra-vllm-tunnel.plist`: OK.
- `git diff --check`: exit 0.

## Non-claims

- Nothing is routed to Tetra. `tetra-vllm` stays out of
  `MACHINE_ROUTE_CHAIN`, and the live CCR policy, credentials, and listeners
  were not changed.
- The provider's model list still names
  `deepseek-ai/DeepSeek-V4.1-Flash`, which the live server does not serve.
  Routing it as registered would send requests for a missing model; changing
  that list needs its own dated approval.
- `CCR_TETRA_VLLM_API_KEY` was not resolved or inspected. The live server
  answered without authentication over the forward.
- Tetra is guest-owned: Elliot can stop or reclaim the service. This receipt
  proves one request at one moment, not availability.
- Nothing was written, restarted, or signalled on Tetra; the only Tetra-side
  effect is one inbound SSH session from the guest account.
