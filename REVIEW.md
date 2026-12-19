<!-- openrabbit:review-template v1 -->
# Review rules for RESMP-DEV/ccr-rust

## What matters

- Provider support stays config-first: a new provider is a config entry plus its translation, and `Router.tiers` alone governs provider selection.
- A change to streaming, retry or rate-limit handling keeps the client protocol, CLI, metrics and persistence behavior stable.
- When entries are pinned at the front, `pinned_prefix_len` stays correct and reranking never moves the pinned prefix.
- A change to a provider translation adds or updates a test under `tests/` that pins the translated request.

## Blocking

- A change that puts a credential-shaped literal (a key or token in its real shape) in a source file, a config example or a log line.
- A change to pinned-entry selection or reranking that can move or drop a pinned prefix.

## Accepted

- Test fixtures under `tests/` that carry fake keys in the usual key shape.
- A translation layer that exists only because two providers name the same field differently.

## Severity calibration

- **critical:** A credential or token body reaching a log, a commit or a response.
- **high:** A routing, retry or streaming change that alters which provider or which bytes a client receives.
- **medium:** A clippy error on a changed line, or a routing behavior change with no test under `tests/`.
- **low:** Naming, comments and organization with no behavioral effect.

## Verification

- `python3 scripts/quality` passes on the change, with its exit code in the PR body.
- A change to provider translation or routing names the test under `tests/` that pins it.

```openrabbit
rules:
  - id: no-credential-literals
    paths: ["src/**"]
    forbid: '(sk-[A-Za-z0-9]{20,}|ghp_[A-Za-z0-9]{30,}|xox[bp]-[0-9A-Za-z-]{20,})'
    severity: critical
    message: A credential-shaped literal is being added under src/.
```
