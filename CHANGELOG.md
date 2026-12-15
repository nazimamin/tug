# Changelog

Notable user-facing changes, newest first.

## 0.2.0, 2026-12-15

- Interactive onboarding wizard (`tug setup`): detects installed `claude` and `codex` CLIs, offers login service installation (`launchd` / `systemd --user`) or manual mode, imports or signs in accounts, installs shell aliases, hooks, status bar, and the `/switch` skill, configures multi-account session distribution, and runs `tug doctor`.
- Added `--no-session-persistence` to Claude keep-warm runs so periodic warm-ups do not save `"hi"` `.jsonl` session files under `~/.claude/projects/`.
- Added `install.sh` and Homebrew tap installation (`brew install nazimamin/tap/tug`).

## 0.1.0, 2026-12-09

Initial release of Tug, a local Rust proxy for pooling Claude and Codex accounts across coding-agent sessions.

- Multi-provider account pool supporting Claude OAuth subscriptions (`tug login`), long-lived Claude tokens (`tug login --long-lived`), paste-only and automatic SSH or headless sign-in (`tug login --token`), direct Anthropic API keys (`tug login --api-key`, `tug accounts set-key`), Codex OAuth subscriptions (`tug login --codex`), custom OpenAI- and Anthropic-compatible upstreams (`accounts.<name>.upstream`, `--backend`, `model_map`, `strip_request_fields`, `message_threads`), and `sx.org` fallback (`[sx]`).
- Local HTTP/1.1 base-URL proxy and HTTPS MITM `CONNECT` proxy (HTTP/1.1 and HTTP/2) on `127.0.0.1:3457` with local CA generation, SSRF and DNS-rebinding guards, per-account egress proxies (`tug accounts routing`), and fleet upstream proxy settings.
- Native Codex Responses WebSocket pooling with warm upstream connection reuse and prewarm, in-band quota tracking, mid-turn interrupts, transparent full-turn failover, connection-limit redial, lossless mid-conversation account handoff, and standard HTTP SSE fallback.
- Quota, rate-limit, and billing routing across 5-hour and weekly quota windows (including Sonnet and Fable buckets), Anthropic per-minute RPM, TPM, ITPM, and OTPM headers, prepaid API credits, and pay-as-you-go spend with optional Anthropic Admin Cost Reports (`accounts.<name>.credit`). Includes zero-spend quota probing every 5 minutes by default (`tug probe`), burn-rate forecasts (`tug quota --forecast`), hard usage and spend caps, extra-usage fallback, local compaction before switching, failover storm pacing, multi-session distribution (`tug distribute`), expiry-pressure routing, Claude and Codex keep-warm sweeps (`tug warmup`), banked resets (`tug resets`), and move advice (`tug advice`).
- Session control, rules, and launchers: `tug claude`, `tug codex`, `tug env`, `tug pin` and `tug unpin`, `tug reserve` and `tug unreserve`, `tug hold-model`, `tug rules`, `tug accounts models`, `tug accounts cordon`, `uncordon`, and `release`, `tug accounts priority`, `tug accounts ends`, `tug switch`, `tug threshold`, `tug why`, `tug sessions`, and `tug usage`.
- Surfaces over one versioned Unix-socket control API (revision 15, `schemas/openapi.json`): CLI commands, interactive terminal dashboard (`tug tui`, including probe `p`, keep-warm `w`, and banked-reset `r` actions), replayable SSE stream (`tug events`), opt-in TCP control listener (`--control`) with embedded web dashboard (`tug dashboard`) and read-only CLIProxyAPI usage routes, stdio MCP server (`tug mcp`), `tug statusline`, and direct authenticated `tug api`.
- Opt-in add-on installers for Claude Code and Codex: `tug skill --install/--uninstall` (writing both `SKILL.md` and `agents/openai.yaml` for `/switch` and `$switch`) and `tug hook install/uninstall/print` for Stop hooks and statusline integration.
- Operations and packaging: comment-preserving TOML configuration with JSON Schema (`schemas/config.schema.json`, `tug config`), SQLite WAL state database (schema v8), `0600` credential storage, external credential import and watching (`tug import`, `import_from`), cross-machine OAuth sync via `callback.net` (`tug callback`), graceful drain (`tug drain`, `tug undrain`), redacted per-request logs (`--log-to`), remote proxy authentication and scoped client keys with weekly USD caps, shell aliases (`tug alias`), login services (`tug service`), `tug doctor`, shell completions (`tug completions`), multi-stage `Dockerfile`, and prebuilt macOS and Linux release binaries.
