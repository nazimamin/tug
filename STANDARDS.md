# Engineering standards

These rules apply to all code, tests, and documentation in this repository. `cargo xtask ci` enforces the automated checks, and [REVIEW.md](REVIEW.md) lists diff-targeted review checks. When a rule and a tool disagree, update the tool's configuration in the same change and explain why.

## What may be added and simplification

- A new crate, public trait, file format, or third-party dependency requires one sentence in the commit message stating the present need it serves and the simpler alternative. Do not add it without that sentence.
- A trait exists when two implementations exist, or when the real dependency cannot run in a test. Delete a trait with one implementation and no test double.
- A setting with a single value does not belong on a type. Add the field when the second value is built. Do not commit unused database tables, dead builders, or speculative abstractions for future work.
- A reviewer's suggestion is not automatic scope. Fix what breaks a stated property and bring optional changes to the owner as a choice.
- Simplify toward net less code when revisiting a subsystem. Drop over-defensive checks already enforced upstream or safely handled downstream, inline small one-time-use helpers and overly general functions, and trim redundant tests while keeping every unique invariant.

## Structure and boundaries

- Each crate has one job and a name that states it. Dependencies flow in one direction and are checked by `xtask/src/rule.rs` with `--all-features`:
  - Consumer crates (`tug-cli`, `tug-tui`, `tug-client`) never depend on `tug-core`, `tug-proxy`, or `tug-store`.
  - `tug-domain` stays pure across normal, build, and dev dependencies: no async runtime, clock reads, network stack, database, or filesystem access. Pass time as an argument.
  - Provider wire details (hostnames, headers, endpoint paths, model IDs, and plan names) live only in `tug-providers` (and in tests, fixtures, and docs).
  - `tug-protocol` depends on no other workspace crate.
- External wire types, such as provider JSON payloads, stay inside the crate that parses them.
- Routine extensions (a new provider, CLI command, API route, setting, or stored record) should touch only the crates listed in [AGENTS.md](AGENTS.md). When a change leaks into more crates, fix the boundary before adding an abstraction to hide it.

## Crate and module layout

- Keep `src/lib.rs` focused on the crate doc comment, public re-exports, and top-level crate types. Put implementation logic in submodules.
- Keep one concept per module. Start as a single file (`chooser.rs`) and split into `chooser.rs` beside a `chooser/` folder only when needed. Do not use `mod.rs`.
- Keep items private or `pub(crate)` unless another crate uses them. Every `pub` item is a promise.
- Place unit tests in a `tests` module beside the code, cross-module or process tests in the crate's `tests/` folder, and sanitized fixtures in `fixtures/`.
- Keep tables of facts (path lists, header names, error codes, and pricing tables) as `const` data with tests. Do not spread them through `if` chains.

## Functions, types, and idiomatic Rust

- Write Rust edition 2024 on the toolchain pinned in `rust-toolchain.toml`, formatted with `rustfmt.toml` (`max_width = 100`).
- Define workspace lints once in `Cargo.toml`. Every workspace member inherits `[lints] workspace = true` (checked by `xtask/src/rule.rs`), and all warnings fail CI.
- `unsafe` is forbidden (`unsafe_code = "forbid"`). Do not use `unwrap`, `expect`, or `panic!` outside tests. Avoid lint suppressions in shipped code, and use `#[expect(..., reason = "...")]` when one is genuinely needed.
- Keep Clippy cognitive complexity at or below 10 (`clippy.toml`). There is no line-count limit: a clear function that reads from top to bottom is better than five one-use helpers created to satisfy a length cap.
- Match internal enums without a wildcard arm (`wildcard_enum_match_arm = "warn"`) so adding a variant makes the compiler flag every place that must handle it.
- Make invalid states impossible to build. Use distinct newtype IDs (`AccountId` cannot pass for `SessionId`), enums in place of flag pairs or strings, and `Option` in place of sentinel values. Parse and sanitize external input once where it enters and do not re-check it further in.
- Keep fields private behind validated constructors on public types with invariants. Plain view and DTO structs without invariants may use public fields to avoid getter boilerplate.
- Follow the [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/checklist.html):
  - Name conversions `as_` when cheap and borrowed, `to_` when costly, and `into_` when consuming. Omit `get_` on getters, provide `iter`, `iter_mut`, and `into_iter` for iterators, and drop redundant module-name prefixes on types.
  - Implement `Debug` on every public type (`missing_debug_implementations = "warn"`), and derive `Clone`, `PartialEq`, `Eq`, `Hash`, and `Default` when each has one obvious meaning. Use standard conversion traits (`From`, `TryFrom`, `FromStr`, `AsRef`).
  - Borrow general forms (`&str`, `&[T]`) in parameters and avoid `&String` or `&Vec<T>`. Pass ownership along. A `.clone()` written only to satisfy the borrow checker points to the wrong owner. Mark easy-to-drop results `#[must_use]`.
  - Use iterator chains when they read more clearly than index loops, and use early returns to keep nesting shallow.

## Errors

- Give each library crate one error type whose variants describe what failed in caller terms. A crate with distinct failure domains (such as startup, transport, and persistence in `tug-core`) may keep one focused error type per domain.
- Error types implement `std::error::Error + Send + Sync + 'static`. Start error messages in lowercase with no trailing period so they compose cleanly inside outer errors.
- Never put tokens, API keys, passwords, email addresses, or prompt/reply text in an error. Identify accounts in wire problem details by ID, never by name.
- Keep unrecognized records or fields from external upstreams as unknown and report them once. Never fail the caller over them.

## Async, tasks, and shutdown

- Use Tokio for async I/O. Run blocking work through `spawn_blocking` or on a dedicated thread as plain synchronous code.
- Track every spawned task and pass it a cancellation token. Graceful shutdown closes the tracker, cancels the token, and waits up to a limit. Do not spawn detached tasks or idle thread-spawning loops.
- Never hold a lock across an `.await`. Keep shared-state locks as plain synchronous mutexes held for a single short computation.
- Any future raced in `select!` must be safe to drop at any await point, or carry a comment explaining why losing it is harmless.
- Bound every channel so waiting applies backpressure instead of growing queues without limit. Give every network wait a timeout, or pair long-lived streams with TCP keepalive and explicit cancellation.

## Performance and dependencies

- Treat the targets in `xtask/src/bench.rs` as budgets, measured on a quiet machine (`load <= cores / 4`) with `cargo xtask bench`.
- Allocate per request, never per streamed chunk. Slice reference-counted byte buffers (`Bytes`) instead of copying bodies, and relay streams chunk by chunk.
- Scan request bodies for routing fields instead of parsing full JSON trees on the hot path, and verify parity with `serde_json` through differential tests.
- Log with structured fields so disabled log levels do no formatting.
- Never place disk writes in front of a proxied model request.
- Do not add a lock, channel, or allocation to the request path without measuring it. Any claim that a change is faster needs a benchmark number.
- Pin shared dependency versions once under `[workspace.dependencies]` in `Cargo.toml`, disable unused defaults (`default-features = false`), and keep `cargo deny check` passing (`deny.toml`).

## Wire contracts, config, and storage

- Keep `/v1` wire changes strictly additive in `tug-protocol`: mark public enums `#[non_exhaustive]`, keep reply and event enums open (`Unknown` fallback) and request enums closed, add `#[serde(default)]` to newly added fields, advertise capabilities explicitly, bump `API_REVISION`, and regenerate `schemas/openapi.json`.
- Model states and error reasons as typed enums, format timestamps as UTC RFC 3339, keep numeric IDs below `2^53`, and return RFC 9457 `Problem` documents on non-2xx responses.
- Derive `schemas/config.schema.json` from `tug-config` types, keep user-owned config edits atomic, locked, and comment-preserving, and regenerate the schema whenever config types change.
- Every SQLite schema change adds a numbered migration in `tug-store` with a test upgrading from the previous version.
- CLI commands write primary data to stdout (with `--json` emitting the API response verbatim), write prompts, warnings, progress, and errors to stderr, and follow the exit codes in `crates/tug-cli/src/exit.rs`.

## Security and privacy

- Wrap sensitive strings in `Secret` so `Debug` prints `[redacted]`. Keep credentials write-only and never emit tokens, keys, passwords, email addresses, or prompt/reply text in logs, errors, events, snapshots, or fixtures.
- Sanitize untrusted external display text with `Text` where it enters so ANSI/C1 control sequences and Unicode bidirectional overrides never reach a terminal, log, or JSON response.
- Bind listeners to `127.0.0.1` by default, require authentication when binding the opt-in TCP control listener off loopback, create state directories as `0700`, write credential and config files atomically as `0600`, and set Unix control sockets to `0600`.
- Enforce proxy and SSRF boundaries: parse non-canonical IPv4 spellings and IPv4-mapped IPv6 addresses strictly, check every resolved IP before dialing, dial only checked addresses, reject cross-origin browser and unexpected `Host` requests on local endpoints, and bound request bodies with clean draining on refusal.

## Testing and verification

- Every test is hermetic and deterministic: no live network access, no reads or writes to the owner's config, state, `~/.claude`, or `~/.codex`, and no wall-clock sleeps. Synchronize on observable events or gates using injected clocks and in-process fakes from `tug-testkit`.
- Tests prove behavior across scenarios, edge cases, and failure modes. Every bug fix starts with the test that would have caught it.
- Match verification depth to risk:
  - Stateful deterministic property suites (`properties.rs`, `extended_properties.rs`) with printable replay seeds, restart replay equivalence, and generator reachability floors that fail if coverage drifts.
  - Differential tests checking custom scanners against `serde_json` across thousands of generated inputs, plus exhaustive chunk-boundary tests for stream parsers.
  - End-to-end compiled-binary security and durability tests covering canary-marked secret redaction (`crates/tug/tests/secrets.rs`), hostile terminal/bidi sanitization (`crates/tug/tests/hostile.rs`), and `SIGKILL` crash recovery (`crates/tug/tests/kill.rs`).
  - Deterministic CLI text and `--json` snapshots alongside executable guide checks (`crates/tug-cli/tests/guide.rs`) confirming documented commands parse, outputs match snapshots, and TOML snippets validate.
- Tests that run real `claude` or `codex` against a local fake provider stay `#[ignore]` and note what they need. Checks against real provider accounts are never automated tests and require explicit owner approval.

## Documentation and comments

- Document public items with idiomatic Rustdoc (`missing_docs = "warn"` and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`). Functions returning `Result` document failure conditions under `# Errors`.
- Each crate's `src/lib.rs` doc comment states what the crate owns, what it must never do, and shows one short example. Crates do not carry separate README files.
- Comments give reasons, invariants, or external facts. Skip docstrings that restate names or signatures on private helpers. Remove commented-out code, internal planning jargon, and task notes without a reason.
- Update living top-level docs (`README.md`, `ARCHITECTURE.md`, `CONTEXT.md`, `STANDARDS.md`, `REVIEW.md`, `AGENTS.md`, `CHANGELOG.md`, `SECURITY.md`, `THIRD_PARTY_NOTICES.md`) in the same commit as code changes that affect them. Do not commit stage logs, scratch notes, or exploration files.
- Use the domain terms from [CONTEXT.md](CONTEXT.md) across code, CLI, TUI, API, and docs. Keep prose plain and direct without em or en dashes, heavy semicolons, decorative bold labels, or filler.

## CI parity and review

- `cargo xtask ci` runs formatting, Clippy, Rustdoc, workspace tests, generated schema checks, dependency and isolation rules, `cargo deny`, and `typos` locally and identically on macOS and Linux in `.github/workflows/ci.yml`. No change is done until it passes.
- Keep verifiers honest: never loosen a lint, test assertion, reachability floor, dependency rule, or CI check to make a change pass. If a check fails three times in a row, stop and rethink the root cause or escalate to the owner. Treat edits to verifier or policy files (`REVIEW.md`, `Cargo.toml`, `deny.toml`, `.github/workflows/ci.yml`, `xtask/src/ci.rs`, `xtask/src/rule.rs`) as high risk.
- Review and self-review changes in this order alongside [REVIEW.md](REVIEW.md):
  1. Boundaries: does each piece of knowledge live in its owning crate, and does the dependency rule hold?
  2. State: does every state change go through pure domain functions with time passed in?
  3. Failure cases: what does a caller see when this step fails or crashes, and what stays on disk?
  4. Request path: what latency, lock, or allocation cost does this add per request?
  5. Verification: do the tests prove the invariants that could break without weakening existing checks?
  6. Scope: was anything added that the task did not ask for?
