<p align="center">
  <img src="docs/assets/logo.svg" alt="Tug" width="280">
</p>

# Tug

Tug is a local proxy in Rust that pools your Claude and Codex accounts and controls which session runs on which account.

Claude Code and Codex CLI send requests through Tug. When an account approaches a quota limit, hits a rate limit, or fails authentication, Tug moves traffic to another eligible account so sessions keep running.

![Tug terminal dashboard showing held requests, quota bars with clock ticks, account states, and live activity](docs/assets/tui-bad-night.png)

## Quick start

Install with Homebrew (macOS Apple silicon and Linux):

```sh
brew install nazimamin/tap/tug
```

Or install the latest prebuilt binary directly with the shell installer (verifies `SHA256SUMS.txt` and installs to `~/.local/bin`):

```sh
curl -fsSL https://raw.githubusercontent.com/nazimamin/tug/main/install.sh | sh
```

You can also download a tarball directly from [GitHub Releases](https://github.com/nazimamin/tug/releases), or build from source (requires Rust via [rustup](https://rustup.rs) and a C compiler for jemalloc):

```sh
cargo install --locked --git https://github.com/nazimamin/tug --tag v0.2.0 tug
```

You also need Claude Code (`claude`) or Codex CLI (`codex`) on your `PATH`.

Run the interactive setup wizard to start the background service, sign in or import your accounts, and install shell aliases, hooks, and the `/switch` skill:

```sh
tug setup
```

Or run the steps manually (a config file is optional because every setting has a default; create `~/.config/tug/config.toml` only to override defaults):

```sh
tug serve
tug login
tug login --codex
tug claude
tug codex
tug tui
```

## What Tug does

- Multi-provider account pool: Claude OAuth subscriptions, long-lived Claude tokens, direct Anthropic API keys, Codex OAuth subscriptions, and custom OpenAI/Anthropic-compatible upstreams.
- Native Codex WebSocket pooling: keeps Codex CLI on its persistent Responses WebSocket transport by default with warm connection reuse, live in-band quota tracking, mid-turn interrupts, transparent failover, lossless mid-conversation account switching, and standard HTTP SSE fallback.
- Quota and rate-limit routing: 5-hour and weekly quota windows (including model-family buckets), Anthropic per-minute RPM/TPM/ITPM/OTPM headers, prepaid credit balances, and pay-as-you-go spend. Runs periodic zero-spend quota probes, forecasts burn rates, paces failover storms, and supports multi-session distribution (`off`, `even`, `adaptive`, `load`).
- Session control and rules: pin sessions to accounts (`tug pin`), reserve accounts or model families (`tug reserve`), hold models (`tug hold-model`), restrict accounts to chosen models (`tug accounts models`), configure standing rules (`tug rules`), and inspect routing decisions (`tug why`, `tug sessions timeline`).
- Surfaces over one versioned Unix-socket control API (`schemas/openapi.json`): CLI (`tug status`, `tug quota`, `tug accounts`, `tug sessions`, `tug usage`, `tug statusline`, `tug doctor`, `tug api`, `tug callback`, `tug hook`, `tug skill`), interactive terminal dashboard (`tug tui`), opt-in TCP control API and static web dashboard (`tug serve --control`, `tug dashboard`), and a stdio MCP server (`tug mcp`).
- Operations: per-account egress proxies (`tug accounts routing`), cross-machine OAuth token sync (`tug callback`), graceful drain (`tug drain` / `tug undrain`), redacted per-request logs (`--log-to`), remote client keys with weekly USD caps, shell aliases (`tug alias`), login services (`tug service`), and a multi-stage `Dockerfile`.

## Performance

Measured in default MITM HTTPS mode on an Apple M4 Max against TeamClaude v1.1.31 (Node.js v26.7.0, with `usageHistory: true` so both proxies write SQLite usage history) across three alternating loopback rounds with 20 seeded accounts and realistic 1 MiB request bodies (median of 3 rounds):

| Metric | Tug (Rust) | TeamClaude (Node) | Comparison |
| --- | ---: | ---: | --- |
| Warm start to listening | 5.6 ms | 73.7 ms | 13.1x faster |
| Serial 1 MiB request with 199 held (median / p99) | 0.52 / 0.62 ms | 11.16 / 12.51 ms | 21.5x / 20.2x faster |
| Burst 200 x 1 MiB requests (median / p99) | 12.54 / 21.39 ms | 1,099.9 / 2,192.5 ms | 87.7x / 102.5x faster |
| Small 2 KiB sustained throughput | 26,992 req/s | 4,873 req/s | 5.5x higher |
| SSE chunk delay added vs direct (p99) | +0.54 ms | +1.18 ms | 2.2x less |
| Memory at rest, after start (footprint / RSS) | 8.9 / 16.9 MB | 41.0 / 92.6 MB | 4.6x / 5.5x less |
| Memory at rest, 5s after load (footprint / RSS) | 13.6 / 22.8 MB | 399.0 / 869.6 MB | 29.3x / 38.1x less |

See [Benchmarks](docs/guide/benchmarks.md) for the full methodology, per-round results, TeamClaude default (`usageHistory: false`) comparison, and `cargo xtask bench` targets.

## Guides

- [Install and quick start](docs/guide/install.md)
- [Accounts, API keys, imports, and sync](docs/guide/accounts.md)
- [Routing and configuration](docs/guide/routing.md)
- [Quota, status, and sessions](docs/guide/quota.md)
- [Sessions, rules, and usage](docs/guide/sessions-and-rules.md)
- [Benchmarks](docs/guide/benchmarks.md)
- [VS Code extension](docs/guide/vscode.md)
- [Running in a container](docs/guide/container.md)

## Development

```sh
cargo xtask ci              # fmt, clippy, doc, workspace tests, generated schemas, dependency checks, cargo-deny, typos
cargo xtask ci --linux      # run the full CI suite in a Linux container
cargo xtask bench           # release benchmark suite against performance targets
cargo xtask openapi         # regenerate schemas/openapi.json from the API routes
cargo xtask schema          # regenerate schemas/config.schema.json from config types
```

See [ARCHITECTURE.md](ARCHITECTURE.md) for the crate layout, [CONTEXT.md](CONTEXT.md) for domain terms, [STANDARDS.md](STANDARDS.md) for engineering standards, [REVIEW.md](REVIEW.md) for review checks, [AGENTS.md](AGENTS.md) for contributor guidelines, [CHANGELOG.md](CHANGELOG.md) for release notes, and [SECURITY.md](SECURITY.md) for vulnerability reporting.

## Scope

Tug is built for an individual developer managing their own accounts with Claude Code and Codex CLI on their own machine. It is not a multi-tenant or hosted service.

## Credits

Tug is heavily inspired by [TeamClaude](https://github.com/KarpelesLab/teamclaude).

## License

Tug is licensed under the [MIT License](LICENSE). Third-party notices are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
