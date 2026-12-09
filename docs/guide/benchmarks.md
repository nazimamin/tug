# Benchmarks

This page covers Tug's built-in performance targets and head-to-head comparisons against TeamClaude under the same loopback workload, both with SQLite usage history enabled on TeamClaude (matching Tug's built-in persistence) and with TeamClaude's default config.

## Test environment and setup

Both proxies were tested on the same machine across three alternating rounds (`Tug`, `TeamClaude`, `Tug`, `TeamClaude`, `Tug`, `TeamClaude`) for each configuration so background load and CPU frequency scaling affected both equally.

- Machine: Apple M4 Max (16 CPU cores), macOS 27.3.
- Tug: Release build (`cargo build --release -p tug`, 19 MB binary with LTO and jemalloc) with its built-in SQLite state and usage persistence active on every run.
- TeamClaude: v1.1.31 on Node.js v26.7.0 in headless mode (`server --headless`), tested in two configurations:
  1. `"usageHistory": true` (SQLite usage ledger enabled via `node:sqlite`, matching Tug's built-in SQLite persistence).
  2. `"usageHistory": false` (TeamClaude's default, with SQLite usage history off).
- Upstream: Local loopback `FakeAnthropic` server (`127.0.0.1`) running on a dedicated 4-thread Tokio runtime, with zero external network calls.
- Shared settings: Default MITM HTTPS forward-proxy mode (`CONNECT api.anthropic.com:443`, TLS, HTTP/1.1 keep-alive), 20 seeded OAuth accounts, `hold_seconds = 0`, storm ramp off, background probes off, keep-warm off, and `upstream_max_sockets = 256` (both defaults).
- Request payloads: Realistic 1 MiB JSON bodies containing `metadata.user_id` and paired `tool_use` and `tool_result` blocks so both proxies run their full request inspection and sanitization paths.

Memory readings use `vmmap --summary` for macOS physical footprint (the figure macOS charges the process and displays in Activity Monitor) and `ps -o rss=` for resident set size.

## Head-to-head with SQLite parity (`usageHistory: true`)

Both proxies recorded request usage to SQLite on every request (median of 3 alternating rounds; 1-minute load average 5.43 to 6.79):

| Metric | Tug (Rust) | TeamClaude (`usageHistory: true`) | Comparison |
| --- | ---: | ---: | --- |
| Warm start to listening (median, 10 starts) | 5.64 ms | 73.69 ms | Tug 13.1x faster |
| Serial 1 MiB request with 199 held (median) | 0.52 ms | 11.16 ms | Tug 21.5x faster |
| Serial 1 MiB request with 199 held (p99) | 0.62 ms | 12.51 ms | Tug 20.2x faster |
| Burst 200 x 1 MiB overhead (median, 5 waves) | 12.54 ms | 1,099.93 ms | Tug 87.7x faster |
| Burst 200 x 1 MiB overhead (p99, 5 waves) | 21.39 ms | 2,192.54 ms | Tug 102.5x faster |
| Burst wave wall time (200 MiB/wave, median) | 42.76 ms | 2,284.94 ms | Tug 53.4x faster |
| Small 2 KiB throughput (20 connections x 100 requests) | 26,992 req/s | 4,873 req/s | Tug 5.5x higher |
| Small 2 KiB latency (median / p99) | 0.28 / 0.66 ms | 2.03 / 3.66 ms | Tug 7.3x / 5.5x faster |
| SSE chunk delay through proxy (p99, 10k chunks) | 0.84 ms | 1.50 ms | Tug 1.8x faster |
| SSE added chunk delay vs direct (p99) | +0.54 ms | +1.18 ms | Tug 2.2x less |
| Memory at rest, 2s after start (footprint / RSS) | 8.9 / 16.9 MB | 41.0 / 92.6 MB | Tug 4.6x / 5.5x less |
| Peak held, 200 x 1 MiB wave 1 (footprint / RSS) | 249.7 / 258.7 MB | 682.7 / 728.7 MB | Tug 2.7x / 2.8x less |
| Peak held, 200 x 1 MiB wave 6 (footprint / RSS) | 256.3 / 265.3 MB | 463.3 / 863.2 MB | Tug 1.8x / 3.3x less |
| Overhead per request above 1 MiB, wave 6 (footprint / RSS) | 188 / 193 KB | 1,063 / 2,805 KB | Tug 5.6x / 14.5x less |
| Memory at rest, 5s after load (footprint / RSS) | 13.6 / 22.8 MB | 399.0 / 869.6 MB | Tug 29.3x / 38.1x less |

### Per-round consistency (`usageHistory: true`)

| Round | Target | Warm start | Serial 1 MiB median / p99 | Burst 200 x 1 MiB median / p99 | Small req/s | SSE added p99 | Rest footprint (start -> +5s post-load) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | Tug | 5.64 ms | 0.52 / 0.63 ms | 12.54 / 21.59 ms | 26,978 | +0.65 ms | 8.9 -> 13.6 MB |
| 1 | TeamClaude | 73.69 ms | 11.52 / 12.51 ms | 1,161.37 / 2,320.60 ms | 4,873 | +1.29 ms | 41.0 -> 399.0 MB |
| 2 | Tug | 5.39 ms | 0.53 / 0.62 ms | 13.45 / 21.39 ms | 27,521 | +0.11 ms | 8.5 -> 13.8 MB |
| 2 | TeamClaude | 68.02 ms | 10.62 / 11.98 ms | 1,099.93 / 2,190.97 ms | 4,735 | +1.18 ms | 40.6 -> 142.5 MB |
| 3 | Tug | 6.32 ms | 0.52 / 0.59 ms | 12.10 / 20.35 ms | 26,992 | +0.54 ms | 8.9 -> 13.6 MB |
| 3 | TeamClaude | 77.12 ms | 11.16 / 12.90 ms | 1,098.07 / 2,192.54 ms | 5,089 | +1.17 ms | 41.1 -> 399.0 MB |

## Head-to-head with TeamClaude defaults (`usageHistory: false`)

For comparison, the same 3-round suite was also run with TeamClaude's default `"usageHistory": false` (SQLite off on TeamClaude, SQLite still active on Tug; 1-minute load average 3.78 to 4.46):

| Metric | Tug (Rust) | TeamClaude (`usageHistory: false`) | Comparison |
| --- | ---: | ---: | --- |
| Warm start to listening (median, 10 starts) | 5.59 ms | 63.21 ms | Tug 11.3x faster |
| Serial 1 MiB request with 199 held (median / p99) | 0.49 / 0.57 ms | 10.66 / 11.73 ms | Tug 21.7x / 20.6x faster |
| Burst 200 x 1 MiB overhead (median / p99) | 11.61 / 19.71 ms | 1,066.81 / 2,113.97 ms | Tug 91.9x / 107.2x faster |
| Burst wave wall time (200 MiB/wave, median) | 41.22 ms | 2,155.53 ms | Tug 52.3x faster |
| Small 2 KiB throughput (20 connections x 100 requests) | 29,826 req/s | 5,963 req/s | Tug 5.0x higher |
| Small 2 KiB latency (median / p99) | 0.23 / 0.69 ms | 1.74 / 2.52 ms | Tug 7.5x / 3.7x faster |
| SSE chunk delay through proxy (p99, 10k chunks) | 0.93 ms | 1.36 ms | Tug 1.5x faster |
| SSE added chunk delay vs direct (p99) | +0.59 ms | +1.05 ms | Tug 1.8x less |
| Memory at rest, 2s after start (footprint / RSS) | 8.7 / 16.7 MB | 40.6 / 91.0 MB | Tug 4.7x / 5.5x less |
| Peak held, 200 x 1 MiB wave 6 (footprint / RSS) | 256.2 / 265.1 MB | 510.3 / 926.2 MB | Tug 2.0x / 3.5x less |
| Memory at rest, 5s after load (footprint / RSS) | 13.6 / 22.8 MB | 413.3 / 932.2 MB | Tug 30.3x / 40.9x less |

## What drives the differences

- Parallel native parsing under burst load: Both proxies inspect and sanitize 1 MiB JSON request bodies before forwarding. TeamClaude processes those bodies on Node.js's single JavaScript thread (~11 ms per request), so 200 simultaneous 1 MiB requests serialize into ~2.15 to 2.28 seconds per wave. Tug spreads TLS termination, HTTP/1.1 framing, and byte-level inspection across Tokio worker threads, finishing the same 200-request wave in ~41 to 43 ms.
- Asynchronous vs synchronous SQLite persistence: Enabling `usageHistory: true` in TeamClaude invokes synchronous `node:sqlite` writes on the main event loop, cutting small-request throughput by ~18% (`5,963` down to `4,873 req/s`), raising small-request p99 latency by ~45% (`2.52` to `3.66 ms`), and adding ~10 ms to warm startup. Tug batches SQLite WAL writes on a dedicated background thread so request handling stays off disk I/O.
- Per-request memory and reclamation: Holding 200 concurrent 1 MiB requests (209.7 MB of raw bodies) keeps Tug around 256 MB physical footprint (~190 KB overhead per request) from wave 1 through wave 6. Once client connections close, jemalloc returns freed pages to the OS and Tug settles back to 13.6 MB physical footprint (22.8 MB RSS). TeamClaude duplicates raw buffers, UTF-8 strings, and parsed objects on the V8 heap, peaking at 683 to 710 MB footprint (863 to 970 MB RSS) and retaining ~400 MB median footprint (870 to 932 MB RSS) five seconds after load ends.

## Running Tug's built-in benchmark suite

Tug includes a release benchmark harness (`cargo xtask bench`) that runs three full passes against the local `FakeAnthropic` server and checks six performance targets:

| Measure | Target |
| --- | --- |
| Time added before a request leaves for the provider | Under 1 ms median and 3 ms p99 (burst: under 25 ms median and 100 ms p99) |
| Delay added to a streamed chunk after the head of the stream | Under 0.5 ms at p99 |
| Choosing an account with 20 accounts and 200 rules | Under 50 microseconds at p99 |
| Memory at rest | Under 30 MB physical footprint and 60 MB RSS (Linux: under 30 MB RSS) |
| Memory per request in flight | Request body plus under 256 KB on wave 1 and 320 KB on wave 6 |
| Start to listening | Under 200 ms median |

Run the suite locally (ideally on an idle machine, as `xtask bench` flags runs whose 1-minute load average exceeds a quarter of the machine's cores):

```sh
cargo xtask bench
cargo xtask bench --save
```
