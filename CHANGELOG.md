# Changelog

Notable user-facing changes, newest first.

## Unreleased

- Added opt-in installers for Claude Code and Codex add-ons: `tug skill --install/--uninstall` (`--codex`, `--all`, `--dir`, `--force`) and `tug hook install/uninstall/print` (`--stop`, `--statusline`, `--codex`, `--all`, `--force`), merging safely into Claude `settings.json` and Codex `hooks.json` with conflict checks and atomic writes.
- Added interactive quota probe (`p`), keep-warm (`w`), and banked resets (`r` sheet to inspect, refresh, and confirm redemptions, including fleet-hold overrides) actions to `tug tui`, with non-blocking status indicators and SSE activity notices.
- Extended Codex CLI parity: keep-warm sweeps (`tug warmup`) now warm idle Codex 5-hour subscription accounts through an isolated `codex --no-daemon exec` run; `.` selectors, `tug statusline`, `tug hook stop`, `tug switch`, and `/switch` now recognize `CODEX_THREAD_ID` and `thread_id`; and Codex sessions and `tug env --codex` record `codex` as their launch client.
- Renamed `tug run` to `tug claude` to match `tug codex`, and updated `tug alias` to wrap `claude` through `tug claude --`.
- Direct Anthropic API-key billing and telemetry improvements (control API revision 15, SQLite schema v8):
  - Added pricing entries for `claude-fable-5-2` / `claude-mythos-5-2` with automatic startup backfill of previously unpriced ledger rows.
  - Preserved per-minute rate-limit ceilings across short token-bucket resets and added split input/output token rate-limit tracking (ITPM/OTPM) alongside RPM/TPM.
  - Added pay-as-you-go spend tracking (without a fixed credit cap) and optional workspace-scoped Admin Cost Reports (`accounts.<name>.credit.workspace_id`), plus automatic `anthropic-organization-id` and `anthropic-workspace-id` header capture.
  - Updated `tug tui`, the web dashboard, and `tug statusline` to show `API` plan tags, API-key login labels, credit/spend bars, per-account usage totals, and live RPM/TPM/ITPM/OTPM headroom.
- Custom OpenAI- and Anthropic-compatible upstreams (`accounts.<name>.upstream`, `model_map`, `strip_request_fields`, `message_threads`), prepaid API credit tracking (`accounts.<name>.credit`), external credential file watching (`import_from`), per-account egress proxies (`tug accounts routing`), fleet upstream proxies (`proxy.upstream_proxy`, `proxy.no_proxy`), and `sx.org` fallback (`[sx]`).
- Per-account model allowlists (`accounts.<name>.allowed_models`, `tug accounts models`) and `tug rules add --provider <anthropic|codex>`.
- Zero-spend quota probing every 5 minutes by default (`pool.quota_probe_seconds = 300`) with `429 Retry-After` backoff on both Anthropic and Codex cycles.
- Graceful drain and undrain (`tug drain`, `tug undrain`, `SIGTERM` drain), redacted per-request logging (`--log-to`), remote proxy authentication and scoped client keys with weekly USD caps (`tug usage --clients`), opt-in TCP control API (`--control`), static web dashboard (`tug dashboard`), read-only CLIProxyAPI usage routes, stdio MCP server (`tug mcp`), and multi-stage `Dockerfile`.
- Anthropic API-key accounts (`tug login --api-key`, `tug accounts set-key`, `tug threshold --tokens/--requests`), direct authenticated `tug api` calls, and cross-machine OAuth token sync via `callback.net` (`tug callback`).
- Quota tracking and scheduling: `tug probe`, burn-rate forecasts (`tug quota --forecast`), account end times (`tug accounts ends`), hard usage and spend caps, extra-usage fallback, local compaction before switching, session distribution (`tug distribute`), expiry-pressure routing, keep-warm schedules (`tug warmup`), banked resets (`tug resets`), and move advice (`tug advice`, `tug hook stop`, `tug skill`).
- Codex CLI support (`tug codex`, `tug login --codex`, `tug import codex`), interactive terminal dashboard (`tug tui`), replayable SSE events (`tug events`), login services (`tug service`), shell aliases (`tug alias`), `tug config`, `tug doctor`, `tug quota`, and `tug completions`.
- Unified rule model (`tug pin`, `tug reserve`, `tug hold-model`, `tug rules`, `tug why`), account cordoning (`tug accounts cordon/release`), persisted decision timelines and usage ledger (`tug sessions show/timeline`, `tug usage`), and `tug statusline`.

## 0.1.0, 2026-11-28

- Initial release with `tug serve`, `tug run`, `tug login`, `tug import claude-code`, `tug status`, `tug accounts`, `tug switch`, `tug threshold`, `tug sessions`, `tug env`, `tug reload`, and `tug version`.
- Local HTTP/1.1 and HTTPS MITM proxy, Unix-socket control API with OpenAPI specification (`schemas/openapi.json`), TOML configuration with comment-preserving edits, and SQLite state persistence.
