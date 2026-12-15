# Dependency security decisions

This page records temporary dependency-risk decisions that cannot be resolved
by a compatible lockfile update. Narrow OSV exceptions may point here, but they
must expire so the live graph is reviewed again. `cargo audit` and `cargo deny
check` continue to report the graph, and newly actionable vulnerabilities
remain release blockers.

## 2026-12-14 review

### `zip` eliminated

The `vendor/ndarray-npy` vendored copy no longer enables the npz/zip feature,
so `zip` is gone from both `Cargo.lock` and
`vendor/gp-routing/Cargo.lock`. The former RUSTSEC-2026-0367 through
RUSTSEC-2026-0369 exceptions were removed from `osv-scanner.toml` and
`deny.toml`.

### Exception format

OSV Scanner exceptions now use `effectiveUntil` instead of the deprecated
`ignoreUntil`. The remaining dated exceptions expire 2027-03-15.

### Advisory refresh

Semver-compatible lockfile updates cleared the actionable advisories for
`quinn-udp`, `rustix`, `rustls-webpki`, `serde_json` (both lockfiles),
`tokio`, `url`, `webpki-roots`, `zstd`, `zstd-safe`, and `zstd-sys`.

Four advisories remain accepted with no compatible fix: RUSTSEC-2026-0543
(unmaintained `chrono` 0.4.44), RUSTSEC-2026-0542 (unmaintained `humantime`
2.3.0), RUSTSEC-2026-0253 (`lru` 0.16.4 through Tantivy), and
RUSTSEC-2024-0436 (`paste` through `egobox-gp` 0.36.1 in `Cargo.lock` /
0.36.4 in `vendor/gp-routing/Cargo.lock` and Linfa PLS). The first two are
unmaintained-crate advisories with no fixed release yet; the last two remain
constrained by their upstream consumers. All four are dated 2027-03-15 in both
exception files.

`openssl = "=0.10.80"` is kept as a direct dependency: `reqwest`'s default
TLS stack (`native-tls`) pulls `openssl-sys` on the supported
`x86_64-unknown-linux-gnu` target, so the pin covers the CVE set on Linux
even though macOS uses the Secure Transport backend.

### Historical: 2026-10-19 review

Resolved in `Cargo.lock`: `rustls` 0.23.46 and `quinn-proto` 0.11.19 pins
cleared RUSTSEC-2026-0346 through RUSTSEC-2026-0349 and RUSTSEC-2026-0338
through RUSTSEC-2026-0342. The `zip` 2.4.2 exceptions described then are now
superseded by the elimination above.

## 2026-09-17 review

### `rustls` RUSTSEC-2026-0285

Resolved. `Cargo.lock` pins `rustls` 0.23.45 and its required
`rustls-webpki` 0.103.15 update. Rustls previously accepted TLS 1.3 handshake
messages across encryption-level boundaries. The locked 0.23.39 release was
affected; 0.23.45 is the advisory's fixed floor. Reqwest reaches this TLS stack
through Sindexer. The reviewed Sindexer Git revision remains unchanged.

### Local exception enforcement

A release operator installs OSV-Scanner 2.6.0 or newer and runs the local
command in the section above before building or publishing artifacts. The
explicit lockfile input also works in checkouts beneath hidden directories.
No GitHub Actions job performs this check.

GitHub Actions are disabled for this repository. Before submitting changes,
run the local validation commands:

```bash
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo audit --file Cargo.lock \
  --ignore RUSTSEC-2026-0543 \
  --ignore RUSTSEC-2026-0542 \
  --ignore RUSTSEC-2026-0253 \
  --ignore RUSTSEC-2024-0436
cargo deny check
cargo deny --manifest-path vendor/gp-routing/Cargo.toml check
osv-scanner scan source --config osv-scanner.toml --lockfile Cargo.lock
osv-scanner scan source --config osv-scanner.toml --lockfile vendor/gp-routing/Cargo.lock
```

`deny.toml` declares the same dated exceptions as `osv-scanner.toml`, because
cargo-deny does not read the OSV Scanner configuration. The vendored GP
surrogate has its own lockfile and is checked separately.

cargo-deny 0.20 has no expiry field for advisory ignores, so the dated
expiry is enforced by the OSV Scanner configuration alone. A matching
`deny.toml` entry must be removed by hand when that date passes; the OSV
Scanner fails first and names the expired entry.

Historical enforcement note from 2026-09-17: OSV-Scanner 2.6.0 honored
`IgnoredVulns.ignoreUntil`, and a probe with an already-expired `paste`
exception failed as intended. That expiry behavior remains the enforcement
contract; those 2026-10-01 and 2026-11-19 dates are now historical and
superseded by the `effectiveUntil` (`2027-03-15`) entries in the 2026-12-14
review above.

### Historical remaining-migration note

The September refresh found Ratatui Core 0.1.2 support for `lru` 0.18 while
Tantivy 0.26.2 still required the 0.16 line, and Egobox GP 0.36.3 still
required `paste`. The October recheck above supersedes those version
observations without changing the need to recheck every dependency refresh. Redis 1.7.0 is available, but requires
the separately tested persistence migration described below.

## 2026-08-23 review

### `h2` RUSTSEC-2026-0258

Resolved. `Cargo.lock` pins `h2` 0.4.18, above the advisory's fixed floor of
0.4.16. The dependency is reachable through Hyper, Reqwest, Axum, Sindexer,
and test-only Wiremock paths, so both router clients and servers required the
update.

### `lru` RUSTSEC-2026-0253

Temporarily accepted until the upstream consumers support `lru` 0.18.2 or
later. The locked 0.16.4 release is reached through both `ratatui-core` 0.1.0
and `tantivy` 0.26.1 via Sindexer; both constrain the dependency to the 0.16
line, where no patched release exists.

The unsafe state requires `LruCache::pop()` to unwind while dropping a key and
then requires later cache mutation. The reachable caches use `usize` keys in
Tantivy and `(Rect, Layout)` keys in Ratatui, not application-defined keys with
panicking `Drop` implementations. CCR-Rust does not catch an unwind around
these caches. This makes the advisory preconditions unreachable in the
reviewed graph, but it does not make the affected crate sound.

Owner: CCR-Rust maintainers. Follow-up: recheck Ratatui, Tantivy, and Sindexer
on every dependency refresh and migrate as soon as both inbound paths accept
`lru >= 0.18.2`. If either path begins using a key with custom `Drop` behavior,
the temporary acceptance expires immediately.

### `paste` RUSTSEC-2024-0436

Temporarily accepted as an unmaintained build-time procedural macro. It is
reached through `egobox-gp` 0.36.1 and `linfa-pls` 0.8.1 in the optional GP
feature. The live crates.io API reports 0.36.1 as the newest `egobox-gp`
release, and the advisory provides no patched `paste` version. The macro runs
while compiling the GP graph and adds no runtime request-processing surface.

Owner: CCR-Rust maintainers. Follow-up: replace `paste` with a maintained fork
at the vendored GP boundary or consume an upstream `egobox-gp`/`linfa-pls`
release that removes it. Reassess before modifying the vendored surrogate or
publishing the GP package independently.

### Redis client migration

The lockfile now uses Redis 0.24.1, which clears the Rust never-type fallback
future-incompatibility warning emitted by 0.24.0. Redis remains a direct
dependency used by metrics persistence and administrative cleanup. The
compatible 0.24 line is substantially behind the 1.6.0 release reported by the
live crates.io API, so a major upgrade remains separate from this HTTP/2
security lockfile repair.

Owner: CCR-Rust maintainers. Follow-up: upgrade to the current Redis client in
a dedicated change, exercise snapshot load/write/cleanup against a disposable
Redis server, run all persistence tests, and require a warning-free release
build on both supported targets before merging.
