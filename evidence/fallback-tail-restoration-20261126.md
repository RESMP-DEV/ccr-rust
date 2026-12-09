# Fallback tail restoration, 2026-11-26

**Agent.** Codex (parent) with two read-only `codex-ccr-worker` audits
(`20261126-170409-ut0qmxzz`, `20261126-171701-mf8fpgfh`).

**Scope.** Restore the two cloud-independent tail tiers of the shared CCR
chain after a chain audit found both down: `strata-b550,qwen3.8-flash-next-coder`
and `local27,qwen3.8-27b-mxfp4`. No routing policy, tier order, or provider
registration was changed.

## State before

- Both tail tiers were absent from service. The B550 unit
  `~/.config/systemd/user/strata-ccr.service` was `enabled` and in a
  `Restart=on-failure` loop, 7,386 engine starts, last 11.0 s each.
- `local27` on the Mac had no launchd job loaded (`dev.resmp.local27-mxfp4`
  reported "Could not find service") and no listener on 8080 or 8081. The
  server log's last line was 2026-10-22 10:23:08 with no shutdown marker, which
  is an un-restored eviction rather than a documented takedown; the model is
  documented to stay resident and to be restored after any eviction.
- The chain therefore had four of six tiers dead at the tail plus two billing
  refusals in the middle: `deepseek` returns 402 `Insufficient Balance`
  (`is_available: false`, `total_balance: -0.00` from
  `GET /user/balance`, while `GET /models` still returns 200 and
  `deepseek-flash` = DeepSeek-V4.1-Flash) and `meta` returns 402
  `Billing verification failed` while `GET /v1/models` returns 200.

## Root causes

**strata-b550.** Not a cordon and not a routing fault: a hardware-ownership
boundary plus a stale two-GPU config. `/proc/driver/nvidia/gpus/` contains only
`0000:04:00.0`; `nvidia-smi -L` lists one GPU. `NVRM: GPU 0000:08:00.0 is
already bound to vfio-pci` and `NVRM: The NVIDIA probe routine was not called
for 1 device(s)`. The device is passed through to the running `win11-gaming`
libvirt domain (`-device vfio-pci,host=0000:08:00.0`). The service's config
still read `"gpu": [1, 0]` with `"layer_split": "30"`, so the engine tried to
place layers on GPU 1 and died at
`native embedding: cannot pin 322 MiB: no CUDA-capable device is detected`.
That boundary is recorded as intentional: the 2026-10-23 attempt stopped the
restart loop and preserved the VM boundary
(`/Users/kearm/Strata/evidence/b550-gpu1-vfio-service-boundary-2026-10-23.json`,
`/Users/kearm/Strata/docs/architecture.md`).

**local27.** An eviction whose documented restore was never run. The restore
is `/Users/kearm/mlx-stack/scripts/local27_mxfp4_service.sh restore`.

## Actions

1. B550: backed up `server.json` to
   `/home/kearm/strata-scratch/strata-ccr-fallback/server.json.bak-20261126-pre-single-gpu`,
   set `"gpu": [0]` and `"layer_split": "auto"`, mode 0600. With one GPU,
   `layer_split_of()` is false in `serve/server.py:2159-2163`, so no
   `--layer-split` is passed and the split logic is inert.
2. B550: rotated the service credential in the same edit. The old value had
   been printed into the parent terminal during diagnosis, so it is treated as
   compromised. Old sha256 prefix `737065824f19`, new `b7af4f1be785`; the
   Mac's `CCR_STRATA_B550_API_KEY` in `~/.claude-code-router/runtime-credentials.json`
   was updated to match (backup `runtime-credentials.json.bak-20261126-pre-strata-key-rotation`,
   mode 0600, 12 keys preserved).
3. B550: `systemctl --user restart strata-ccr.service`.
4. Mac: `bash scripts/local27_mxfp4_service.sh restore` (the documented
   restore), which bootstraps `dev.resmp.local27-mxfp4`,
   `dev.resmp.local27-admission`, `dev.resmp.local27-metrics-watch`.
5. Mac: `ccr-service-restart main --wait 5m` (pid 52758 -> 72570, idle 0.0 s,
   health true) and `ccr-service-restart worker --wait 5m` (pid 25422 -> 74057,
   idle 46.7 s, health true) so both listeners load the rotated credential.

## Verification

- B550 engine became ready at 2026-11-26 17:30:11: `ready: http://127.0.0.1:18080/v1`
  with context 16384, after loading the pack. VRAM 23,646 MiB of 24,564 MiB.
  `--pipeline-windows 2 is off: it needs a layer split on two GPUs` is the
  expected single-GPU degradation, not a failure.
- Tunnel path from the Mac: `GET http://127.0.0.1:18081/v1/models` -> 200,
  `qwen3.8-flash-next-coder-strata-ccr-fallback`; chat completion -> 200 in
  1.06 s, content `OK`, 31.2 tok/s, draft acceptance 21 of 24 (MTP working).
- local27 direct: `GET http://127.0.0.1:8081/v1/models` -> 200; completion ->
  200 in 0.73 s, content `OK`, 2 tokens. Admission proxy
  `GET http://127.0.0.1:8080/healthz` -> `{"accepted":0,"active":0,"waiting":0,"backend_errors":0}`.
- CCR pinned round trips on both listeners: `qwen3.8-flash-next-coder` -> 200
  (3456 in 0.53 s, 3457 in 0.17 s), `qwen3.8-27b-mxfp4` -> 200 (3456 in
  0.49 s, 3457 in 0.29 s), each returning the tier's own served model id.
- Tier counters after the round trips on both listeners:
  `strata-b550` requests 1 / failures 0, `local27` requests 1 / failures 0.
- `ccr-fallback-policy check --json` after the work: `changed: []`,
  `restart_required: []`, `stale_staging: []`,
  `policy_sha256: 7dd4d9ad8d646f7aa9f5a4cd39858f702741d6c5efddd42b902f13a94b9852b3`,
  identical to the pre-work value, so no policy drift was introduced.
- `/health?details=1` tier order on both listeners is unchanged and correct:
  `zai,glm-5.4`, `minimax,MiniMax-M3.1-Flash`, `deepseek,deepseek-flash`,
  `meta,muse-spark-1.3`, `strata-b550,qwen3.8-flash-next-coder`,
  `local27,qwen3.8-27b-mxfp4`.

## Non-claims

- The chain still carries two dead middle tiers. `deepseek` and `meta` are
  authenticated and their catalogs answer, but both refuse on billing; they were
  reported, not repaired, and no completion was issued to either.
- `openrouter` has a credential in `runtime-credentials.json` that returns 401
  on `GET /api/v1/keys`, so the OpenRouter direct-only seat in
  `ocr-reviewers.json` is unpowered. No OpenRouter completion was attempted.
- The strata engine is now single-GPU and therefore has no layer split and no
  pipeline windows; throughput under concurrency was not measured, only
  single-request latency.
- `win11-gaming` was not touched. The restoration deliberately keeps GPU 1
  with the VM and runs the engine on GPU 0 only.
- The MiniMax reset-card guard remains broken for a separate reason: the
  `*/2 * * * *` cron entry fails on every tick with
  `platform token rejected (not login)`, 11,098 consecutive `rc=1` ticks since
  the log began 2026-11-11 06:06, because the `_token` session cookie staged at
  `~/.config/modelctl/minimax_platform_token` (2026-10-17) has expired. That
  needs a human login at `platform.minimax.io` and was not repaired here.

## Was the tail load-bearing? Measured after the restoration

**Method.** Scanned the full router log for terminal exhaustion (`ERROR ...
All tiers exhausted`), for the recovery path (`INFO ... All tiers exhausted;
holding request open and re-sweeping`), and for per-tier failure minutes, then
intersected the MiniMax and Z.AI failure-minute sets.

**Result.** The restoration was correct but the dead tail was not load-bearing
in the window it was dead. On 2026-11-24, 25 and 26 the router served 7,961,
4,022 and 3,840 successful requests (15,823 total) with **zero** terminal
exhaustion errors and **zero** holds. The last terminal exhaustion error in the
log is 2026-11-23.

**The resilience mechanism is hold-and-resweep, not tier redundancy.** Over the
log's life: 215,206 successes, 15,716 holds, 1,097 terminal exhaustion errors.
So 15,716 of 16,813 exhaustion states (93.5%) were recovered by holding the
request open and re-sweeping, and the terminal failure rate is
1,097 / 216,303 = 0.51%.

**The cost of that resilience is latency, and it is not small.** Hold
durations: <1s 125, 1-5s 587, 5-30s 4,104, 30-60s 4,255, >60s 6,645. Maximum
observed hold 6,709 s (1 h 51 m). So the stack does not fail fast, it fails
slowly: 69% of holds exceed 30 s.

**Where a third lane does earn its keep.** MiniMax had 204 distinct
failure-minutes and Z.AI 597, with 64 minutes of co-occurrence. That is 31% of
MiniMax's failure-minutes also carrying a Z.AI failure, so the two live lanes
are not independent. A correlated outage is the case the tail tiers insure
against, and it simply did not occur between 2026-11-24 and 2026-11-26.

**Non-claims.** The zero-failure window is 2.5 days and 15,823 requests, which
is evidence against correlated failure in that window, not proof against it.
The 0.51% terminal rate spans a period when the chain composition changed
several times, so it is a lifetime average, not a current steady-state rate.
The 1,097 terminal errors concentrate in October (628 between 2026-10-20 and
2026-10-30) and fall to 187 across 2026-11-07 to 2026-11-23.
