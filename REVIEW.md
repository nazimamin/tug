# Code review guidelines

This file defines what automated and human code reviews check on pull requests. Reviewers should read it from the default branch so a pull request cannot soften the rules that judge it.

## Priorities

Flag defects that can cause data loss, security or privacy leaks, routing errors, wire or config regressions, or silent test weakening. Skip formatting, lint, spelling, and import-order comments already enforced by `cargo xtask ci`.

## Generated and fixture files

Do not review `schemas/openapi.json`, `schemas/config.schema.json`, `Cargo.lock`, `crates/tug-cli/tests/snapshots/`, or `fixtures/` line by line. Only verify that generated schemas and snapshots match the accompanying code changes and contain no real credentials, account IDs, or local home paths.

## Targeted checks by changed path

Check only the sections below whose paths appear in the diff.

### Proxy and SSRF boundaries (`crates/tug-proxy/`)

- Verify host and IP parsing handles non-canonical IPv4 spellings (decimal, octal, hex, shortened forms, trailing dots) and IPv4-mapped or IPv4-compatible IPv6 addresses without falling through to `Host::Name`.
- Verify every resolved IP address is checked against `policy` before dialing, and dialing uses only the checked socket addresses.
- Verify browser-origin and local-`Host` guards still run on unauthenticated base-URL HTTP requests (`guard::check_browser`) and WebSocket upgrades (`guard::check_ws_browser`).
- Verify request bodies stay bounded by `max_body_bytes` and drain or close cleanly on early refusals so HTTP/1.1 connections do not desynchronize.
- Verify hop-by-hop headers are stripped and client-visible wire behavior stays covered by `tests/tests/anti_detection.rs` and `tests/tests/codex_ws.rs`.

### Providers and secret redaction (`crates/tug-providers/`, `crates/tug-core/`, `crates/tug-api/`, `crates/tug-cli/`, `crates/tug-proxy/`)

- Verify no token, API key, proxy password, launch token, email address, or prompt/reply text appears in logs, errors, events, `Debug` output, fixtures, or snapshots.
- Verify provider hostnames, endpoint paths, and provider-specific headers remain isolated inside `tug-providers`.
- Verify changes to request or stream scanners preserve parity with `serde_json` and remain invariant across arbitrary chunk boundaries.

### Domain state machine (`crates/tug-domain/`)

- Verify `tug-domain` stays pure with no async runtime, clock reads, network calls, or filesystem access.
- Verify new routing, cap, rule, cordon, or distribution invariants hold across restarts (replaying emitted `Record`s rebuilds an equal `Pool`).
- Verify stateful changes update or extend the deterministic property suites (`properties.rs` and `extended_properties.rs`) instead of relying only on happy-path unit tests.

### Storage and migrations (`crates/tug-store/`)

- Verify any schema change adds a numbered migration with a migration test covering upgrade from the previous version.
- Verify credential and state files keep restrictive `0600` permissions and atomic writes, and errors never include stored secret values.

### Wire protocol, control API, and config (`crates/tug-protocol/`, `crates/tug-api/`, `crates/tug-config/`)

- Verify public reply and event enums stay `#[non_exhaustive]` and open (`Unknown`), newly added fields carry `#[serde(default)]`, and wire-contract changes bump `API_REVISION` and regenerate `schemas/openapi.json`.
- Verify problem details identify accounts by ID, never by name, and expose no internal secrets.
- Verify config schema changes regenerate `schemas/config.schema.json` and preserve comments and formatting during atomic edits.

### Verifier and policy files (`xtask/src/rule.rs`, `xtask/src/ci.rs`, `deny.toml`, `REVIEW.md`, `.github/workflows/ci.yml`, `Cargo.toml`)

- Treat any edit that weakens dependency rules, lints, secret-redaction checks, reachability floors, or CI gates as high risk.
- Require explicit justification when a test assertion, reachability floor, or guardrail is loosened in the same pull request as the code it checks.
