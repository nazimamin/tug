# Routing

Tug chooses an account for every request Claude Code and Codex CLI send through it. This page explains which account the next request goes to, what moves the pool from one account to another, what happens when no account can serve, how configuration reloads work, and what survives a restart.

## The current account

The pool has one current account, and every request goes to it while it can serve that request. All your sessions share it. When the pool moves, every session goes to the new account and builds its prompt cache there again, so Tug moves the pool only for the reasons below.

An account can serve a request when all of these hold:

- It is enabled and not in error.
- It is not resting after a quota refusal, and not sitting out a cooldown after another kind of refusal.
- Its plan serves the request's model.
- It is under its switch threshold in every quota window the request counts in.
- The provider's last quota status for it, if under 30 minutes old, is not `rejected`.

A request counts in the account's 5-hour window and in its shared weekly window. A Fable request also counts in Fable's own weekly bucket, so the fuller of the two weekly readings decides for Fable. The weekly reading is held to the threshold of the model's own key, as the table under [The switch threshold](#the-switch-threshold) shows. [Quota](quota.md) says how to read these windows in `tug status`.

Each pooled account uses its own upstream TCP connections and TLS session cache. On pooled traffic, Tug strips `Cookie`, `Set-Cookie`, `anthropic-organization-id`, and `anthropic-ratelimit-unified-overage-*` by default, and rewrites `account_uuid` in `metadata.user_id` to match the account serving the request. Claude Code's session and device identifiers stay intact across account switches so an active session can continue without losing local state.

## When the pool moves

The pool moves to another account when the current account can no longer serve, or when another account is a better choice. To pick the next account, Tug ranks the accounts that can serve the request:

1. The lower priority number.
2. The sooner weekly reset. An account with no weekly reading yet counts as the soonest, so it is tried once and its quota becomes known.
3. The order the accounts were added in.

These move the pool:

- The current account reaches its switch threshold. The next request goes to the best ranked account.
- An account with a lower priority number can serve. It takes the traffic on the next request.
- With `pool.prefer_soonest_weekly_reset = true`, an account of the same priority whose weekly reset is at least a minute sooner takes the traffic, on any request. Quota that resets soon is spent first, so less of it goes unused.
- With that setting off, the move happens only at the moment an account's 5-hour window resets, and only while `pool.switch_on_session_reset` is on, as it is by default. That account then takes the traffic when its priority is the same or better and its weekly reset is sooner than the current account's.
- The current account gets its first weekly reading. Tug then ranks the pool again, whatever `pool.prefer_soonest_weekly_reset` says, unless you chose the account with `tug switch`. In a new pool this sends the traffic once to each account, and each move builds the prompt cache again.
- `tug switch <account>` makes an account the current one by your choice. Priority and the sooner reset do not move the pool off a chosen account. The choice ends when the pool moves off it for any other reason, such as its threshold or a refusal.

When the pool moves to an account, Tug lets requests onto it slowly at first, so the first replies show how much quota the account really has before every session commits to it. This is the storm ramp. One request at a time may wait for a reply's first bytes, one more is allowed every 250 milliseconds, and after 30 seconds there is no limit. The keys under `pool.storm_ramp` change it. A move made by `tug switch` starts no ramp.

## The switch threshold

The switch threshold is the share of a window at which Tug stops sending requests to an account. It is 0.98 by default, which is 98% of the window. A value of 1 means the account serves until the provider refuses it.

```console
$ tug threshold
$ tug threshold 95
$ tug threshold unified7d=90
$ tug threshold unified7d=default
```

With no argument, `tug threshold` shows the thresholds in force and how to set them:

```text snapshot=threshold.txt
Switch threshold: 98%
  unified7d: 90%
Set with: tug threshold <1-100>   for example: tug threshold 90
For one bucket: tug threshold unified7d=90   (=default drops it again)
```

A single percent from 1 to 100 sets one threshold for every window, and tenths are kept, as in `tug threshold 97.5`. It replaces a table of thresholds, and the command says which entries it dropped. `<key>=<percent>` sets the threshold of one window, and `<key>=default` takes that entry out again. The keys are:

| Key | Window |
| --- | --- |
| `default` | Every window the table does not name |
| `unified5h` | The 5-hour window |
| `unified7d` | The shared weekly window, for every model but Fable and Sonnet |
| `unified7d_fable` | Fable's own weekly bucket, and the shared weekly window for Fable |
| `unified7d_sonnet` | Sonnet's own weekly bucket (read by quota probes), and the shared weekly window for Sonnet |
| `tokens` | Per-minute token rate-limit utilization on Anthropic API-key accounts (including split ITPM and OTPM) |
| `requests` | Per-minute request rate-limit utilization on Anthropic API-key accounts |

`tug threshold` changes the config file. In the file the same settings look like this:

```toml
[pool]
switch_threshold = { default = 0.95, unified7d = 0.9 }
```

With this file, an account at 92% of the shared week stops taking Opus, and still takes Fable and Sonnet up to 95%.

An account can have thresholds of its own, which come before the pool's. `tug status` shows them on the account's `Switch` row.

```toml
[accounts.spare]
switch_threshold = 0.8
```

## Priorities

```console
$ tug accounts priority work 0
$ tug accounts priority spare 5
$ tug accounts priority spare --last
```

Every account has a priority, 0 unless you set one, and a lower number is preferred. Accounts of the same priority form a tier. The pool stays in the best tier that can serve, and moves to a worse tier only when no account of a better one can, unless you chose an account with `tug switch`. The command writes the number into the account's table in the config file:

```toml
[accounts.work]
priority = 0

[accounts.spare]
priority = 5
```

## How Fable goes around an account

Fable has a weekly bucket of its own on each account, apart from the shared weekly window. An account can therefore have Fable spent and still serve Opus.

When the current account's Fable bucket is over its threshold, a Fable request goes to another account and the current account stays. Every other request still goes to the current account, so the other models keep their prompt cache there. Tug remembers where Fable went and sends later Fable requests there. Once the current account can serve Fable again, Fable comes back to it.

The `Next` line of `tug status` shows where the next request of each family goes, and the `Models` row of each account shows whether it can serve Opus and Fable.

## What a refusal does

The provider can refuse a request in several ways. Each kind changes what Tug knows about the account, and the request then goes to another account when one can take it.

- A spent quota window. A refusal for the 5-hour or the shared weekly window rests the whole account for the reply's `retry-after`, an hour at most, and after that its reading keeps it out until the window resets. A refusal for Fable's bucket alone sets no rest. The reading now shows the bucket spent, and that keeps Fable off the account. Unless a reply confirms that reading, Tug drops it after 30 minutes, and Fable may go there again. In both cases the request chooses again without the refused account, and that moves the pool.
- A 401. Tug first renews the account's token and sends the request again on it. A second 401 sends the request to another account.
- A refusal of the account itself, such as a token the provider rejected or an organization that was disabled. The account goes into error and stays out of the pool until you repair it, as [Accounts](accounts.md#repair-an-account-in-error) says. Claude Code drops its own login when it sees a 401 or a 403, so Tug passes one on only for a usage-credits refusal, or for a request it sent again on Claude Code's own token. When every enabled account refused this same request, Claude Code gets a 502. When an enabled account was out already, such as one in error from before, the answer is the one that [When no account can serve](#when-no-account-can-serve) describes.
- A denial for the account's organization, such as `OAuth authentication is currently not allowed for this organization.` The account sits out for 5 minutes, then 15 minutes after a second denial in a row, and an hour after each later one. The `Denied` row of `tug status` shows the provider's words.
- A billing refusal. The account sits out for 5 minutes.
- Usage credits required for a model family. That family stays off the account for a day when the plan does not include it, and for an hour when its included allowance is spent, and is then tried again.
- A server error from the provider, a 5xx. The request makes one detour to another account, and the pool stays where it is.

Apart from a resend on the same account, as after a 401, a request tries each account once at most before it has to wait.

## What a per-minute limit does

A 429 that leaves every quota window open is a per-minute rate limit. The request makes one detour to another idle account, and the pool stays where it is. When no other account can take it, the request waits out the limit on the same account, for 60 seconds at most, and goes again. Other requests to that account wait out the same pause, and then go back onto it slowly, as after a move.

A limit longer than 60 seconds goes to Claude Code as Tug's own 429, with the provider's `retry-after` cut to 300 seconds at most. A 429 with no rate-limit headers at all gets one detour and one more try after two seconds. A 429 that the provider marks as not to be retried goes to Claude Code as it came.

## When no account can serve

When every account is spent, out of rotation or refused, the answer depends on `pool.hold_seconds`.

With `hold_seconds = 0`, the default, a request waits once when the soonest reset is at most 15 seconds away, and otherwise gets the pool's own 429 at once. [Quota](quota.md#the-pools-own-429) says what that reply holds.

With a number above 0, the request is held for up to that many seconds in all. It wakes when the pool changes, such as at a reset or when you enable an account, and asks again. When the hold runs out, it gets the 429. At most `pool.max_held` requests are held at once, 256 by default, and one more gets a 503 with `Retry-After`. `tug claude` raises Claude Code's `API_TIMEOUT_MS` to the hold plus a minute, so that Claude Code waits as long as the hold does. `pool.hold_seconds` takes 2147423 at most, just under 25 days, the longest hold that `API_TIMEOUT_MS` can carry with that minute added.

```toml
[pool]
hold_seconds = 3600
```

A reading can be stale. So while the whole pool is over its threshold, Tug sends one request a minute to the least used account of the best tier anyway, and makes that account the current one. If the account serves the request, the pool goes on from there. The other requests take the ordinary answer meanwhile: they are held, or get the 429.

## Requests with an advisor

A request can name an advisor, a second model that the provider runs inside the same request and counts against the same account. `pool.advisor_eligibility` says how Tug treats one:

- `"strict"`, the default. The account must be able to serve both models. When no account can, the request's own model alone decides.
- `"prefer"`. When the advisor's model would leave out accounts that could serve the request's own model, the request's model alone decides.

The `Narrowed` line of `tug status` says when the advisor's model has left fewer accounts than the request's model alone would have.

## Spreading sessions across accounts

By default, `pool.distribute_sessions` is `"off"`, so all sessions share the single current account. When you run several Claude Code sessions at once across accounts of equal priority, you can spread new conversations across them so each session keeps its prompt cache on one account instead of sending every session through one account.

```console
$ tug distribute
$ tug distribute even
$ tug distribute adaptive
$ tug distribute load
$ tug distribute off
```

With no argument, `tug distribute` prints the active mode, any active expiry routing settings, and in `adaptive` mode the candidate scores the router is using:

```text snapshot=distribute.txt
Session distribution: adaptive
Expiry routing:       on (tolerance 1.5x, preempt, reclaim 24h)
Adaptive candidates:
  > work  pressure  used 62%  headroom 36%  sess 1  in-flight 0  cap 3.0  score 1.890 (63%)
    alt  pressure  used 35%  headroom 63%  sess 2  in-flight 1  cap 3.0  score 1.110 (37%)
Set with: tug distribute <off|even|adaptive|load>
```

The four modes are:

- `"off"`: New conversations follow the single current account. When you turn distribution off, conversations already pinned stay on their accounts until they go idle, move, or get preempted.
- `"even"`: New conversations go to the eligible top-priority account with the fewest active sessions, breaking ties by in-flight requests, expiry pressure, and reset time.
- `"adaptive"`: New conversations go to the account with the highest adaptive score. With `scoring = "burndown"` (the default), the router finishes accounts with less remaining weekly headroom while tapering off near the switch threshold and backing off through an AIMD concurrency cap when an account throttles. With `scoring = "pressure"`, the router scores accounts by expiry placement pressure and optional 5-hour headroom.
- `"load"`: New conversations go to the eligible top-priority account that served the fewest requests in the last ten minutes, then by active session count.

Untagged requests without a conversation ID round-robin across eligible top-priority accounts while distribution is active.

By default, conversation pins live only in memory. Set `pool.persist_session_affinity = true` to save them and the 10-minute routed request counts in `state.db` so restarts keep active conversations on the same accounts.

```toml
[pool]
distribute_sessions = "adaptive"
persist_session_affinity = true

[pool.adaptive_distribution]
scoring = "pressure"
pressure_five_hour = true
```

Tug checks every key under `[pool.adaptive_distribution]` at startup, and changes take effect on restart.

## Expiry-aware pressure routing

When two equal-priority accounts reset on different days with different amounts of weekly quota left, picking the soonest reset alone can miss an account whose leftover quota has to be spent faster. Setting `pool.expiry_routing.enabled = true` ranks top-priority accounts by expiry pressure: remaining spendable weekly fraction divided by seconds until reset (or `ends_at`, when earlier).

Accounts whose pressure is within `tolerance` (1.5 by default) of the highest known pressure form an active band. Accounts with no weekly reading yet join the band so Tug can read their quota.

```toml
[pool.expiry_routing]
enabled = true
tolerance = 1.5
preempt = true
reclaim_hours = 24
reclaim_across_organizations = false
```

Two optional rules work inside the band:

- `preempt = true` watches for weekly window rollovers (a reset jump of more than one hour). When an account rolls over to a fresh week and drops out of the band, Tug moves new traffic to an in-band account and holds that move until the destination serves a request.
- `reclaim_hours` (0 by default) moves distributed conversations off out-of-band accounts onto an in-band account of the same priority whose deadline falls within that window. By default, reclaim stays within the same organization; set `reclaim_across_organizations = true` to allow moves across organizations. Hard pins, route pins, cordoned accounts, and draining sessions are never reclaimed.

## Compacting before switching

Switching a long Claude Code conversation to another account drops its upstream prompt cache and forces the new account to re-read the full context. When `pool.compact_before_switch` is enabled and an unpinned request body is at least `min_body_bytes` while the current account sits within `margin` of its `switch_threshold`, Tug can return a synthetic context-limit reply once per `cooldown_seconds` so Claude Code compacts the conversation before moving accounts.

```toml
[pool.compact_before_switch]
enabled = true
margin = 0.05
min_body_bytes = 262144
cooldown_seconds = 300
```

## Configuration overview

Every setting in `~/.config/tug/config.toml` has a built-in default, and unknown or out-of-range keys fail validation with the line, column, and nearest known key. The file is organized into these sections:

| Table | What it configures |
| --- | --- |
| `[pool]` | Switch thresholds, hold time and `max_held`, reset and rollover preferences, advisor eligibility, `compact_before_switch`, session distribution (`off`, `even`, `adaptive`, `load`), `[pool.adaptive_distribution]`, `[pool.expiry_routing]`, `[pool.storm_ramp]`, `[pool.session_advice]`, probes, keep-warm schedules, automatic reset redemption, and SQLite retention days |
| `[proxy]` | Bind host and port, client mode (`mitm` or `base-url`), global custom `upstream` and `message_threads`, `terminal_only`, `http1_only`, `max_body_bytes`, `drain_timeout_seconds`, upstream timeouts and socket limits, `event_logging`, header/cookie forwarding, `synthesize_quota_headers` / `pool_quota_headers`, session titles, `upstream_proxy` / `no_proxy`, per-request logging (`log_*`), `trust_loopback`, remote `api_key`, `[[proxy.client_keys]]`, `[[proxy.usage_dimensions]]`, and `cliproxy_api` |
| `[control]` | Optional TCP control listener (`enabled`, `host`, `port`) serving `/v1/*` and the web dashboard |
| `[sx]` | Optional `sx.org` residential proxy fallback (`api_key`, `mode`: `off`, `429`, or `always`) |
| `[display]` | Dashboard account sort order (`arranged`, `session-reset`, `weekly-reset`, `sonnet-reset`, `fable-reset`) and bar compatibility flags |
| `[accounts.<name>]` | Per-account priority, display order, thresholds, `ends_at`, `max_usage`, `max_spend`, `allow_extra_usage` / `prefer_extra_usage`, `auto_redeem_reset`, `allowed_models`, `routing`, `import_from`, custom `upstream` (`model_map`, `strip_request_fields`, `message_threads`), and `[accounts.<name>.credit]` |
| `[profiles.<name>]` and `[[rules]]` | Named launch profiles and standing routing rules (account choice, model blocks, bucket overrides, reservations, and dashboard marker colors) |

For the complete list of keys, types, defaults, and reload vs. restart behavior, inspect the live config or the generated JSON Schema (`schemas/config.schema.json`):

```console
$ tug config path
$ tug config show
$ tug config check
$ tug config schema
$ tug doctor
```

The top-level `testing` key and `[test]` table exist only for Tug's automated test suite and are never needed in a normal config.

The server watches `config.toml` every two seconds and reloads saved changes automatically once writes settle. Run `tug reload` to apply edits right away:

```console
$ tug reload
```

It prints `Reloaded the config file.`, and then `These settings wait for a restart:` with the keys whose new values wait for the next start. When a reload succeeds, from `tug reload` or a saved change to `config.toml`, the server also runs a zero-spend quota probe. A file that fails its check leaves the settings in force as they were. `tug reload` then prints the fault and exits with code 1, and `tug status` shows a `Config` line until the file is fixed.

## Egress proxies and `sx.org`

By default, Tug connects straight to the provider. You can route traffic through an upstream proxy at three levels, applied in order:

1. Per-account `accounts.<name>.routing` pins every connection for that account (completions, token refresh, profile reads, and quota probes) to its own `http`, `socks4`, `socks4a`, `socks5`, or `socks5h` proxy. A routed account bypasses both `sx.org` and `proxy.upstream_proxy`. If its proxy cannot be reached, the account cools down for 30 seconds and traffic fails over to another account.
2. `[sx]` provisions a residential port from `sx.org` for unrouted pooled inference requests. Set `mode = "always"` to send every unrouted pooled request through it, or `mode = "429"` to retry through `sx.org` after a non-quota rate limit.
3. `proxy.upstream_proxy` sets a fleet HTTP `CONNECT` proxy for unrouted traffic, skipping hosts matched by `proxy.no_proxy`. Leave it unset to read `HTTPS_PROXY` or `ALL_PROXY` from the environment, or set `proxy.upstream_proxy = false` to connect directly and ignore those variables.

```toml
[proxy]
upstream_proxy = "http://proxy.example.com:8080"
no_proxy = "localhost,127.0.0.1,.internal.example"

[sx]
mode = "429"

[accounts.work]
routing = "socks5h://proxy.example.com:1080"
```

Tug refuses any routing or upstream proxy address that points back at its own listener, and masks proxy passwords in every log, API reply, and command output.

## Keep-warm schedules

Keep-warm starts the 5-hour session clock on idle Claude and Codex OAuth accounts before you need them. It is off by default (`pool.warmup_seconds = 0`).

When a sweep runs, Tug registers an ephemeral single-account launch in memory for each eligible idle account whose 5-hour window is not running and sends one short turn through the local proxy, one account at a time: `claude -p --bare --no-session-persistence --model haiku --output-format text hi` for Claude accounts, and `codex --no-daemon exec --ephemeral --skip-git-repo-check --ignore-user-config --ignore-rules --sandbox read-only --color never hi` inside a temporary `CODEX_HOME` for Codex accounts. Accounts whose 5-hour window is already running, that use a weekly-only plan, or that are disabled, resting, or in error are skipped.

Inspect the scheduler, trigger an immediate sweep, or set a periodic or calendar schedule:

```console
$ tug warmup
$ tug warmup now
$ tug warmup 1800
$ tug warmup reset 09:00 --timezone America/New_York
$ tug warmup rolling 09:00 --timezone UTC
$ tug warmup off
```

```text snapshot=warmup.txt
Keep-warm:   rolling 5h anchored 14:00 UTC
Last run:    3h ago
Next run:    in 2h
  work  ok  3420ms  3h ago
  alt  n/a
```

`reset` warms accounts 5 hours before a daily local wall time in the chosen IANA timezone, skipping nonexistent spring-forward times and choosing the earlier instant on fall-back folds. `rolling` repeats every 5 hours from an anchored reset instant and defers accounts whose 5-hour window resets within 2 minutes until 10 seconds after the reset.

You can also write the schedule directly in `config.toml`:

```toml
[pool.warmup_schedule]
mode = "reset"
reset_time = "09:00"
timezone = "America/New_York"
```

## Banked resets and reset credits

Claude accounts can hold banked usage-limit resets and Codex accounts can hold rate-limit reset credits. `tug resets` shows cached grant details, active fleet holds, and Codex automatic redemption standing without sending any upstream request:

```console
$ tug resets
```

```text snapshot=resets.txt
Auto-redeem: on
Codex 24h:   1 redeemed
Claude hold: active for 45m
work (anthropic)
  last read 5m ago
  grant-wk-1  [weekly]  2 left/3  expires in 10d
alt (codex)  auto-redeem armed
  not read yet (fetch with: tug resets read alt)
```

Fetch live grants for one account, or spend a specific grant by ID:

```console
$ tug resets read work
$ tug resets redeem work grant-wk-1
$ tug resets redeem work grant-wk-1 --force
```

Upstream reads honor a 2-minute per-account floor and any upstream `Retry-After` header. Grant IDs stay in memory and are never written to `state.db`, `config.toml`, logs, or events.

Automatic redemption is off by default (`pool.auto_redeem_resets = false`). When enabled, Tug spends one banked reset only when no account can serve a request, after checking with a fresh usage read that no account has recovered on its own. A fleet hold prevents back-to-back automatic spends across accounts, and `--force` overrides an active hold on a manual redeem.

Configure automatic redemption and Codex strategy guards in `config.toml`:

```toml
[pool]
auto_redeem_resets = true
auto_redeem_min_days_to_reset = 2.0
auto_redeem_max_share = 0.5
auto_redeem_max_per_day = 2

[accounts.work]
auto_redeem_reset = false
```

## What a restart keeps

The server saves its state as it runs, and a restart, or a start after a crash, brings back:

- The accounts, with their names, enabled/disabled and cordoned states, and plans.
- Every account's credentials in `credentials.json`.
- Quota readings, rests, errors, cooldowns, usage-credit holds, and saved session or launch rules.
- The active Claude fleet reset hold and persisted Stop-hook once-only notice state.
- Each provider's current account, including any manual `tug switch` choice.
- Open `tug claude` and `tug codex` launches, so running sessions keep their working directories.
- Persisted routing history and analytics in `state.db`: decision timelines (`tug sessions timeline`, 14 days by default), token and spend ledgers (`tug usage`, 90 days), burn-rate and quota series (`tug quota --forecast`), client key spend, and API credit ledgers.

A change a command reported as done is on disk before the command hears so. After a crash, at most about the last second of quota readings, and of the moves the pool made on its own, is missing.

These start fresh:

- The live `tug sessions` list. A session appears again with its next request, and its live session token counters start at zero (persisted history in `tug usage` and `tug sessions timeline` is kept).
- Cached banked reset grant IDs. Run `tug resets read <account>` again after a restart before redeeming manually.
- Where each session's conversations were placed (unless `pool.persist_session_affinity = true`), and where a family such as Fable was sent around the current account.

The settings come from the config file at every start.

## What this page leaves out

- Building Tug, starting it, and the files it keeps are in [Install](install.md).
- Adding, naming, and repairing Claude and Codex accounts are in [Accounts](accounts.md).
- Reading the quota bars, the rows of `tug status`, `tug quota`, and `tug sessions` is in [Quota](quota.md).
- Session pins, reservations, model holds, move advice, `tug rules`, and `tug why` are in [Sessions and rules](sessions-and-rules.md).
