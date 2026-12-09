# Architecture

Tug ships as one binary (`tug`) built as a Rust workspace with one-way dependencies.

## Runtime layout

`tug serve` runs two servers around one shared core:

- The proxy (`tug-proxy`) handles HTTP/1.1 base-URL traffic, pooled Codex Responses WebSockets, and HTTPS MITM `CONNECT` tunnels (HTTP/1.1 and HTTP/2) on `127.0.0.1:3457` by default. For each request or WebSocket turn, it asks the core for a `Flight`, forwards traffic to the chosen provider or custom upstream, streams responses back, and reports headers, in-band quota readings, usage, and errors to the core. The proxy listener serves no control routes.
- The control API (`tug-api`) serves versioned JSON endpoints under `/v1` (revision 15) and a replayable server-sent events stream (`GET /v1/events`) over a `0600` Unix domain socket (`~/.local/state/tug/tug.sock`). An opt-in TCP control listener (`--control` or `[control]` in `config.toml`) can expose `/v1/*`, the static web dashboard (`apps/dashboard/`), and read-only CLIProxyAPI usage routes (`/v0/management/*`).
- The core (`tug-core`) owns live pool state behind a lock, delegates routing decisions to pure functions in `tug-domain`, manages OAuth refresh and sign-in flows, tracks sessions and launches, runs background probes and upkeep, and publishes state changes to `tug-store` and SSE subscribers.

All surfaces (`tug-cli`, `tug-tui`, `tug statusline`, `tug hook stop`, `tug mcp`) talk to `tug serve` only through `tug-client` over the control API.

## Workspace crates

| Crate | Responsibility |
| --- | --- |
| `tug-domain` | Domain vocabulary and pure routing, quota, cap, burn-rate, distribution, and rule logic. Takes time as an input; no async runtime, network, or file I/O. |
| `tug-providers` | Wire formats for Anthropic, Codex, custom upstreams, billing/cost reports, OAuth sign-in, and stored credential files. Opens no network connections. |
| `tug-config` | `config.toml` types, validation, diffing, JSON Schema generation, and comment-preserving file edits. |
| `tug-store` | Persistent storage: SQLite state database (`state.db`, WAL mode, schema v8) and `0600` credentials file (`credentials.json`). |
| `tug-core` | Live account pool, request routing, OAuth refresh, sessions, launches, events, background probes, `callback.net` sync, and outbound HTTP/SOCKS connectors. |
| `tug-proxy` | Proxy listeners, local MITM CA and leaf certificates, destination and SSRF guards, browser origin checks, auth, draining, and streaming relay. |
| `tug-protocol` | Serializable control API request, response, and event types. Depends on no other workspace crate. |
| `tug-api` | `axum` control API handlers, SSE event stream, static dashboard serving, and OpenAPI generation (`schemas/openapi.json`). |
| `tug-client` | Typed HTTP client for the control API over Unix socket or TCP, including reconnecting SSE streams. |
| `tug-cli` | CLI parsing (`clap`), command handlers, exit codes, and `tug claude` / `tug codex` / `tug mcp` / `tug statusline` / `tug hook`. |
| `tug-tui` | Interactive terminal dashboard built on `ratatui` and `tug-client`. |
| `tug` | Binary entry point wiring config, store, core, proxy, API, TUI, signal handling, and `jemalloc`. |
| `tug-testkit` | In-process fake Anthropic and Codex provider servers, paused clocks, and test helpers. |
| `tug-tests` | Cross-crate integration tests, MITM and anti-detection checks, domain replay of golden routing tables, compiled-binary smoke tests, and load benchmarks (`tests/`). |
| `xtask` | Workspace automation: `ci`, `ci --linux`, `bench`, `openapi`, `schema`, and static dependency/wire-literal checks. |

## Dependency rules

Dependencies flow in one direction and are enforced by `cargo xtask ci`:

1. Consumer crates (`tug-cli`, `tug-tui`, `tug-client`) never depend on `tug-core`, `tug-proxy`, or `tug-store`.
2. `tug-domain` never depends on an async runtime, network stack, or filesystem.
3. `tug-protocol` depends on no other workspace crate.
4. Provider wire literals (hostnames, headers, URL paths) live only in `tug-providers` (and test suites).

## State on disk

| File | Location | Notes |
| --- | --- | --- |
| Configuration | `~/.config/tug/config.toml` | User-owned TOML. Edited only on explicit commands with comment preservation and file locking. |
| State database | `~/.local/state/tug/state.db` | SQLite WAL (schema v8): accounts, quota readings, rests, current accounts, launches, rules, decisions, and usage ledger. |
| Credentials | `~/.local/state/tug/credentials.json` | Mode `0600`. OAuth tokens and API keys. Never written to `config.toml` or logs. |
| Sync session | `~/.local/state/tug/callback.json` | Mode `0600`. Created only when signed in to `callback.net`. |
| MITM CA | `~/.local/state/tug/ca/` | Local certificate authority and leaf certs for intercepted provider hosts. |
| Control socket | `~/.local/state/tug/tug.sock` | Local Unix socket inside the `0700` state directory. |

Set `TUG_CONFIG` and `TUG_STATE_DIR` (or `XDG_CONFIG_HOME` / `XDG_STATE_HOME`) to relocate these paths for isolated instances or tests.

## Trust boundaries

- Both proxy and optional TCP control listeners default to `127.0.0.1`. Binding the TCP control listener to a non-loopback address is rejected unless `proxy.api_key` or `[[proxy.client_keys]]` is set.
- Base-URL proxy endpoints and the TCP control listener reject cross-origin browser requests (`Sec-Fetch-Site`, `Origin`) and unexpected `Host` headers to block DNS rebinding.
- Outbound traffic blocks loopback, unspecified, link-local, and cloud metadata IP ranges while allowing public and private LAN destinations. Loopback targets are allowed only when `[test] allow_loopback = true` is set with `testing = true`. Direct `tug api` calls are restricted to known provider hosts.
- Tokens, API keys, admin keys, and raw message text stay wrapped in redacted types (`Secret`) and never appear in logs, errors, events, or JSON snapshots.
