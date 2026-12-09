# Working in this repository

Tug is a local Rust proxy that pools Claude and Codex accounts and routes coding-agent sessions across them. See [ARCHITECTURE.md](ARCHITECTURE.md) for the crate map and boundaries, [CONTEXT.md](CONTEXT.md) for domain terms, [STANDARDS.md](STANDARDS.md) for full engineering standards, and [REVIEW.md](REVIEW.md) for diff-targeted review checks.

## Commands

In tool shells, ensure Cargo is on `PATH`:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
```

Common checks and generators:

```sh
cargo xtask ci              # full check: fmt, clippy, doc, tests, schemas, dependency rule, cargo-deny, typos
cargo xtask ci --linux      # full check inside a Linux container
cargo xtask bench           # release benchmark suite against performance targets (pass --save to record)
cargo xtask openapi         # regenerate schemas/openapi.json from the control API
cargo xtask schema          # regenerate schemas/config.schema.json from config types
cargo xtask tools           # install or check local CI tools (cargo-deny, typos)
cargo test -p <crate>       # run one crate's tests
```

Run `cargo xtask ci` before treating any change as done.

## Code standards

See [STANDARDS.md](STANDARDS.md) for the full engineering standards (abstraction discipline, simplification, layout, idiomatic Rust, async shutdown, performance budgets, verification layers, and review order). Core rules enforced on every change:

- `unsafe` is forbidden via `[workspace.lints.rust]` in `Cargo.toml`. No `unwrap`, `expect`, or `panic!` outside tests.
- Keep functions focused and under Clippy's cognitive complexity threshold (`<= 10`), with zero warnings under `cargo clippy --workspace --all-targets -- -D warnings` and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.
- Follow the one-way dependency rules checked by `xtask/src/rule.rs`:
  - Consumer crates (`tug-cli`, `tug-tui`, `tug-client`) never depend on `tug-core`, `tug-proxy`, or `tug-store`.
  - `tug-domain` stays pure: no async runtime, no clock reads, no network, no database, no filesystem.
  - `tug-protocol` depends on no other workspace crate.
  - Provider wire details (hostnames, headers, endpoint paths) stay in `tug-providers`.
- Any new crate, public trait, file format, or third-party dependency needs a sentence in the commit message explaining the present need it serves.
- Each crate defines its own error type. Never put secrets, tokens, email addresses, or prompt/reply text in errors, logs, or events.
- Comment invariants and why a choice exists. Keep module headers brief and factual, and skip docstrings that restate names or signatures on private helpers.
- Test behavior end-to-end or at module boundaries using fake upstreams (`tug-testkit`) and synthetic fixtures with no real credentials, account IDs, or home paths.

## Subsystem map

Read the matching entry before changing a subsystem:

| Subsystem | Code | Reference / debug tools |
| --- | --- | --- |
| Routing, quota, caps, distribution, rules | `crates/tug-domain/src/`, `tests/tests/replay.rs` | [CONTEXT.md](CONTEXT.md), [docs/guide/routing.md](docs/guide/routing.md), `tug why` |
| Providers, wire parsing, pricing, cost reports, OAuth | `crates/tug-providers/src/`, `fixtures/` | [ARCHITECTURE.md](ARCHITECTURE.md), `cargo test -p tug-providers` |
| Config parsing, validation, edits, JSON Schema | `crates/tug-config/src/`, `schemas/config.schema.json` | [crates/tug-config/src/lib.rs](crates/tug-config/src/lib.rs), `tug config check` |
| Core pool, refresh, probes, `callback.net` sync, egress | `crates/tug-core/src/` | [ARCHITECTURE.md](ARCHITECTURE.md), `cargo test -p tug-core` |
| Proxy listeners, MITM TLS, SSRF/browser guards, Codex WebSockets, relay | `crates/tug-proxy/src/`, `tests/tests/anti_detection.rs`, `tests/tests/codex_ws.rs` | [ARCHITECTURE.md](ARCHITECTURE.md), `cargo test -p tug-proxy` |
| Control API, SSE stream, OpenAPI, web dashboard | `crates/tug-protocol/src/`, `crates/tug-api/src/`, `apps/dashboard/` | [schemas/openapi.json](schemas/openapi.json), `cargo xtask openapi` |
| CLI, `tug claude`/`codex`, MCP, hooks, `/switch` and `$switch` skill | `crates/tug-cli/src/`, `skills/switch/` | [docs/guide/](docs/guide/), `tug skill`, `cargo test -p tug-cli` |
| Terminal dashboard (`tug tui`) | `crates/tug-tui/src/` | [crates/tug-tui/src/state.rs](crates/tug-tui/src/state.rs), `cargo test -p tug-tui` |
| Persistence (SQLite WAL, migrations, credentials) | `crates/tug-store/src/` | [crates/tug-store/src/schema.rs](crates/tug-store/src/schema.rs), `cargo test -p tug-store` |

## Never

- Never touch a live `tug serve` instance, port `3457`, `~/.config/tug/`, `~/.local/state/tug/`, `~/.claude`, or `~/.codex` during tests or development commands unless explicitly asked.
- Never call a real provider account without explicit approval from the owner.
- No test may hit the network or read the owner's local state.
- Never put a token, key, email address, or message text in a log, error, event, fixture, or commit.
- Never push or create a Git remote unless the owner asks. Local commits are fine once `cargo xtask ci` passes.
- Never wait on processes by grepping names (such as `pgrep -f`). Wait on the PID with a timeout and terminate every process you start before finishing.
- Never type `/model` in a Claude Code test session (it modifies the owner's default). Start test sessions with `--model`, an isolated `CLAUDE_CONFIG_DIR`, and parent `CLAUDE*` environment variables stripped.

## Checklists

### Adding a crate

1. Inherit workspace lints and shared versions from `[workspace.dependencies]` in `Cargo.toml`.
2. Obey the dependency rule in `xtask/src/rule.rs`.
3. Provide one error type and a module doc comment stating what the crate owns and must not do.

### Adding a CLI command

1. Add its variant and flags to `Command` in `crates/tug-cli/src/cli.rs` (doc comments become `--help`). Data-printing commands accept `--json` and emit the API response verbatim.
2. Implement the command in its own module under `crates/tug-cli/src/`, wired from `execute`, calling `tug-client` only. Add any shared or conflict exit mappings in `crates/tug-cli/src/exit.rs` (`0` ok, `1` failure, `2` usage, `3` server offline, `4` conflict).
3. Build terminal output with `out::Line` (`word`, `text`, `shown`, `styled`), wrapping external strings in `Text`. Primary output goes to stdout, and prompts, progress, warnings, and errors go to stderr.
4. Add deterministic text and `--json` snapshot tests under `crates/tug-cli/tests/commands/` and `crates/tug-cli/tests/snapshots/` (`TUG_UPDATE_SNAPSHOTS=1 cargo test -p tug-cli`).
5. Document the command in `docs/guide/` with verified `console` and `text snapshot=<name>` blocks (checked by `crates/tug-cli/tests/guide.rs`).

### Adding a control API route

1. Define wire types in `tug-protocol`. Wrap strings in `Text`, `Secret`, or enums, mark public enums `#[non_exhaustive]`, make enums in replies and events open (`open_enum!` or `#[serde(other)] Unknown`), and add `#[serde(default)]` to newly added fields.
2. Add the client method in `tug-client`.
3. Implement the handler under `crates/tug-api/src/routes/` with `#[utoipa::path]`, register it in `crates/tug-api/src/openapi.rs`, and announce its capability in `CAPABILITIES` in `crates/tug-api/src/routes.rs`.
4. Map core views and errors under `crates/tug-api/src/map/` (identify accounts in problem details by ID, never by name).
5. Bump `API_REVISION` in `crates/tug-protocol/src/lib.rs` when changing the wire contract, and run `cargo xtask openapi` to update `schemas/openapi.json`.
6. Add JSON round-trip tests in `crates/tug-protocol/tests/json/`, route tests in `crates/tug-api/tests/api/`, client tests in `crates/tug-client/tests/client.rs`, and secret-redaction checks in `crates/tug-api/tests/api/secrets.rs` if secrets are involved.

### Adding a provider

1. Add the variant to `Provider` and `Provider::ALL` in `crates/tug-domain/src/model.rs`.
2. Implement the `Provider` trait in `crates/tug-providers/src/` (host/path rules, auth, quota, reply, and stream parsing) and register its wire literals in `xtask/src/rule.rs`.
3. Add config keywords and validation in `crates/tug-config/src/`, then run `cargo xtask schema` to update `schemas/config.schema.json`.
4. Add SQLite codec mappings and a numbered schema migration in `crates/tug-store/src/` with a migration test.
5. Keep sign-in and token refresh endpoints isolated in `crates/tug-core/` so credentials never cross providers.
6. Update `tug-protocol`, `tug-api`, and `schemas/openapi.json`.
7. Add sanitized fixtures under `fixtures/`, secret-redaction tests in `crates/tug-providers/tests/no_secret_prints.rs`, and a fake upstream in `tug-testkit`.

## Writing

For prose written or edited in this repository (`README.md`, `ARCHITECTURE.md`, `CONTEXT.md`, `STANDARDS.md`, `REVIEW.md`, `AGENTS.md`, `CHANGELOG.md`, `SECURITY.md`, `THIRD_PARTY_NOTICES.md`, and `docs/guide/`):

Keep prose plain, direct, and factual. Avoid em or en dashes, heavy semicolons, decorative bold bullet labels, and filler. Leave quotations, code, commands, identifiers, paths, URLs, and structured data untouched.
