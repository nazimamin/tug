# Quota

Claude and Codex subscription accounts have quota windows, and each provider reports how much of each window is used in the headers of every reply. Tug reads those numbers from each reply, keeps them, and chooses accounts by them. This page shows how to read them in `tug status` and `tug quota`, how to see where each session runs with `tug sessions`, and what the pool's own 429 means.

## The windows

Tug tracks quota and rate-limit buckets reported in provider headers and zero-spend quota probes:

- Claude OAuth accounts track a 5-hour window (`Session`), a shared weekly window (`Weekly`), and model-family weekly buckets (`Sonnet`, `Fable`) when reported. Plans with no 5-hour window omit the `Session` bar.
- Codex OAuth accounts track 5-hour and weekly windows plus any named Codex model-family weekly buckets (`Bucket`).
- Anthropic API-key accounts track per-minute `RPM`, `TPM`, `ITPM`, and `OTPM` headroom alongside optional prepaid credit or pay-as-you-go spend under `[accounts.<name>.credit]`.

An account that has not served or probed yet shows `Quota unknown`. Once a window's reset timestamp passes, Tug treats that window as reset even before the next provider reply arrives.

## Read `tug status`

```console
$ tug status
```

```text snapshot=status.txt
Tug status
Active       work
Switch at    98%
Next         Opus on work, Fable on alt
Sessions     2 active / 3 known
Server       up 3h12m, version 0.1.0, pid 4242, proxy 127.0.0.1:3457

> work (anthropic, prio 0) active  Acme
  Plan     Claude Max (default_claude_max_20x)
  Session  [█████████░░░░░░░░░] 52% reset 2h13m
  Weekly   [████████████████░░] 88.5% reset 3d4h
  Fable    [██████████████████] 100% reset 3d4h
  Models   Opus ✓   Fable ✗
  Sessions 4f0c2a9e fix the login page, 9a7e3b10 (no title)
  Login    refresh token expires in 12 days

  alt (anthropic, prio 1) error  Personal
  Quota    unknown
  Blocked  needs a new sign-in: the provider refused its refresh token (400); run: tug login
```

The header summarizes the current account (adding `(chosen with tug switch)` when set manually), pool switch thresholds, next target per model family, session counts (a session stays active while a request is open and for 2 minutes after its last one), and server uptime and proxy address.

Accounts follow in priority order, with `>` marking the current account. Each bar spans 18 cells; `?` cells and `-` indicate an unknown reading. Rows such as `Plan`, `Fable`, `Models`, `Sessions` (up to five titles), `Login` (adding `run: tug login` during the final 5 days before refresh expiry), and `Blocked` appear only when relevant.

Pass `--color always` or `--color never` to override automatic TTY coloring (which also respects `NO_COLOR`), or `--json` to print the raw `server`, `accounts`, `sessions`, `rules`, `reservations`, and 7-day `usage` control API responses.

### When something needs attention

```text snapshot=status-trouble.txt
Tug status
Active       work (chosen with tug switch; cannot serve: refused for its organization for now)
Switch at    95%, unified7d 90%
Next         Opus on team, Fable on no account
Narrowed     advisor claude-fable-5 leaves 1 of 6 accounts
Sessions     0 active / 0 known
Server       up 3h12m, version 0.1.0, pid 4242, proxy 127.0.0.1:3457
Config       the file is not in force: `pool.hold_seconds` must be a whole number of seconds from 0 to 2147423, not -5
Warning      testing = true: test settings are in force
Warning      3 records of change were dropped
Warning      1 account has renewed tokens that are not on disk yet
Warning      a restart from 2026-12-08 makes a new certificate chain, and clients started before it must be started again

> work (anthropic, prio 0) active / entitlement cooldown 40m  Acme
  Plan     Claude Max (default_claude_max_20x)
  Session  [█████░░░░░░░░░░░░░] 30% reset 1h
  Weekly   [███████████░░░░░░░] 60% reset 2d
  Switch   switch at 100%
  Blocked  the provider refused this account for its organization (cooldown)
  Denied   OAuth authentication is currently not allowed for this organization. (3 in a row, first 2h ago)
  Login    refresh token expires in 3 days; run: tug login; renewals wait 4m after a failure; renewed tokens are not on disk yet

  team (anthropic, prio 1) active / billing cooldown 3m
  Quota    unknown
  Blocked  the provider refused billing (cooldown); check billing or buy credits

  spare (anthropic, prio 2) active
  Plan     Claude Pro (default_claude_ai)
  Session  [??????????????????] -
  Weekly   [████░░░░░░░░░░░░░░] 20% reset 5d
  Fable    [██░░░░░░░░░░░░░░░░] 10% reset 5d
  Models   Opus ✓   Fable ⊘ needs credits
  Credits  Fable not in plan (usage credits required; checked again in 20h)

  busy (anthropic, prio 3) resting 4m
  Session  [██████████████████] 100% reset 4m
  Weekly   [??????????????????] -
  Blocked  resting after a 429 from the provider

  alt (anthropic, prio 4) error  Personal
  Quota    unknown
  Blocked  refused by the provider: This organization has been disabled.; once resolved, run: tug login

  old (anthropic, prio 5) disabled / error
  Quota    unknown
  Blocked  disabled by the operator
```

Header diagnostics appear only when something needs attention: `Narrowed` when an advisor model reduces eligible accounts ([Routing](routing.md#requests-with-an-advisor)), `Config` when `config.toml` has a syntax or validation error (the previous valid config stays active until fixed), and `Warning` lines for `testing = true`, dropped batched persistence records, renewed tokens still pending disk write, or a MITM CA certificate chain nearing rotation (shown during the final 14 days so you know to restart clients after restarting the server).

Under each account, cooldowns (`entitlement cooldown`, `billing cooldown`), custom per-account `Switch` thresholds, `Denied` organization refusal counts, `Credits` family holds, and `Blocked` reasons with their repair command (`tug login` or `tug accounts enable`) explain why an account is currently skipped. See [Accounts](accounts.md#repair-an-account-in-error) for recovery steps.

## Read `tug quota` and mixed pools

`tug quota` prints a compact readout of every Claude and Codex account's buckets alongside the pool's weighted totals:

```console
$ tug quota
$ tug quota --json
```

```text snapshot=quota.txt
work  [claude · default_claude_max_20x]
  5h 52% (2h13m) | 7d 88.5% (3d4h) | fable 100% (3d4h)
gpt  [codex · plus]
  5h 25% (3h) | 7d 40% (5d) | GPT-5.3-Codex-Spark 62% (4d)

Pool: 5h 52% used (1 account, weight 20) | 7d 88.5% used (1 account, weight 20)
```

When your pool holds both Claude and Codex accounts, `tug status` lists both active accounts on the `Active` line, renders named Codex weekly buckets under `Bucket`, and shows models refused by a Codex subscription plan under `Refused`:

```text snapshot=status-mixed.txt
Tug status
Active       anthropic: work, codex: gpt
Switch at    98%
Next         Opus on work, Fable on alt
Sessions     2 active / 3 known
Server       up 3h12m, version 0.1.0, pid 4242, proxy 127.0.0.1:3457

> work (anthropic, prio 0) active  Acme
  Plan     Claude Max (default_claude_max_20x)
  Session  [█████████░░░░░░░░░] 52% reset 2h13m
  Weekly   [████████████████░░] 88.5% reset 3d4h
  Fable    [██████████████████] 100% reset 3d4h
  Models   Opus ✓   Fable ✗
  Login    refresh token expires in 12 days

> gpt (codex, prio 1) active
  Plan     Codex plus
  Session  [█████░░░░░░░░░░░░░] 25% reset 3h
  Weekly   [███████░░░░░░░░░░░] 40% reset 5d
  Bucket   GPT-5.3-Codex-Spark [███████████░░░░░░░] 62% reset 4d
  Refused  gpt-5.3-codex-pro (20m)
```

## Probe quota without sending a turn

By default, `tug serve` runs a zero-spend quota probe every 5 minutes (`300` seconds), plus once at startup and whenever the config reloads. Probing refreshes idle accounts, paid overage spend, banked reset counts, and family weekly buckets such as Fable and Sonnet without spending a model turn. Run `tug probe now` to probe immediately, `tug probe <seconds>` (`30` to `604800`) to change the interval, or `tug probe off` to stop the timer and rely on startup probes, reloads, and proxied replies:

```console
$ tug probe
$ tug probe now
$ tug probe 300
$ tug probe off
```

```text snapshot=probe.txt
Quota probe: every 5m (300s)
Last run:    2m ago
Next run:    in 3m
  work  ok  145ms  2m ago
  spare  timeout  10000ms  (timed out)
```

You can also set the probe interval in `config.toml`:

```toml
[pool]
quota_probe_seconds = 300
probe_disabled_accounts = false
```

As Tug observes weekly readings, it learns each account's burn rate, tracks usage spent outside the proxy, and saves 15-minute quota samples locally. Run `tug quota --forecast` to see per-window burn rates and, once 48 hours of history exist, projected fleet outages at 1.0x and 1.25x load. Add `--refresh` to run a probe before reading the summary:

```console
$ tug quota --refresh --forecast
```

```text snapshot=quota-forecast.txt
work  [claude · default_claude_max_20x]
  5h 52% (2h13m) | 7d 88.5% (3d4h) | sonnet 22% (3d4h)
  warning: Max subscription not detected on last profile check
  spend: $2.50 / $50.00
  resets: 2 banked, 1 fable-only, expires in 10d
  outside: unified7d 12%
  forecast: unified7d 2.4%/h, cap in 4h

Pool: 5h 52% used (1 account, weight 20) | 7d 88.5% used (1 account, weight 20)
Fleet forecast: all out in 4h (bound by 7d, 42%/day); first back in 3d4h
7d outages (1.0x): in 4h for 3d
7d outages (1.25x): in 3h for 3d1h
```

## Read `tug sessions`

```console
$ tug sessions
$ tug sessions --account work
```

```text snapshot=sessions.txt
4f0c2a9e  fix the login page
  Folder   /Users/ada/work/site
  Seen     active, 1 request open, 14 requests, 3 conversations
  Models   claude-opus-5-5 on work (in 41.2k, out 1.8k, cache read 310.4k, cache write 12.0k)
           claude-haiku-4-5 on work (in 1.2k, out 96, cache read 0, cache write 0)
  Last     served on work, the current account

9a7e3b10  (no title)
  Seen     4m ago, 2 requests, 1 conversation
  Models   claude-fable-5 on no account
  Last     refused: no account can serve it (work: at its switch threshold, alt: in error)
```

Each session is a block, newest first. It starts with the first eight characters of the session's ID and its title, which Tug reads from Claude Code's transcript, or `(no title)`.

- `Folder` is the working directory recorded by `tug claude`, `tug codex`, or `tug env` when given `--account`, `--prefer`, `--profile`, or `TC_ACCT`. A session started through bare `tug env` has no launch record and omits this line.
- `Seen` says `active`, or how long ago the last request came. Then how many requests are open now, how many there were in all, and how many conversations: the main task and each subagent count as one each.
- `Models` has a line for each model the session used: the account it is on, and its tokens in, out, read from the cache and written to it. Opus and Haiku count in the shared weekly window, so they are on the same account. Fable has a bucket of its own and can be on another.
- `Last` puts the last decision for the session in words. `served on <account>` states how the account was chosen, such as `the current account`, `the pool moved to it`, `around the current account`, `a rule pin`, `its own reservation`, `an overflow reservation`, `distributed to this account`, `reclaimed to a sooner-expiring account`, `moved off a rolled-over account`, `kept on a cordoned account`, `draining its pinned account`, `extra-usage fallback`, `round-robin for an untagged request`, `the recheck`, `a detour for one request`, `the same account again`, or `the usage-credits recheck`. A held request reads `waiting` and how long is left, or `waited until` and how long ago once the wait is over. `refused:` gives the pool's answer. Parentheses then name the accounts passed over, each with its reason. After a decision that served, they name only the accounts the pool would have preferred and could not use.

On the `Models` and `Last` lines, an account the pool no longer has reads `an account since removed`.

In the example, the second session asked for Fable while `work` had no Fable left and `alt` was in error, so no account could serve it.

`--account` keeps the sessions with a model on that account, named as [Accounts](accounts.md#name-an-account-in-a-command) says. `tug sessions --json` prints the server's reply. With no session, the command says `No session has sent a request in the last hour.`

## The pool's own 429

When no account can serve a request, and the request has no hold left to wait in, Tug answers it itself with a 429. Claude Code shows the message, which starts `No account can serve this request` and says why:

- every account is at its quota or rate limit, and how long until the first of them resets;
- which accounts need a new sign-in, with `run: tug login`, or were refused by the provider, with `see: tug status`;
- every account that could serve the request is disabled.

The reply's `retry-after` header gives the seconds until an account can serve again. Its body has `error.details`, with `error_code` set to `pool_exhausted`, `retry_after_seconds`, and `resets_at`, the time of that reset. A program can tell it from a 429 of the provider by that code. When every account that could serve is disabled, the code is `no_eligible_account` and `resets_at` is null.

The 429 ends when an account can serve again: at the reset that `retry-after` names, or sooner when you enable an account or sign one in, or when the request Tug sends once a minute to recheck finds that a reading was out of date. `pool.hold_seconds` makes requests wait for that moment before they get the 429, as [Routing](routing.md#when-no-account-can-serve) says.

Tug writes a few other answers itself:

- A 503 with `Retry-After: 5` while the server is draining, `Retry-After: 1` when the upstream queue is full, or a retry delay when `pool.max_held` requests are held or every tried account's expired token could not be renewed.
- A 429 (`x-should-retry: false`) when a reservation or rule blocks every eligible account.
- A 400 when a model hold, allowlist, provider mismatch, `compact_before_switch` trigger, or disabled custom-upstream `message_threads` refuses the request.
- A 404 when a hard-pinned account was removed.
- A 402 when every account is in its billing cooldown.
- A 502 when every enabled account refused this same request.

## What this page leaves out

- Building Tug and starting it are in [Install](install.md).
- Adding accounts and repairing one in error are in [Accounts](accounts.md).
- How the readings decide which account serves a request is in [Routing](routing.md).
- Pins, reservations, `tug usage`, and `tug sessions timeline` are in [Sessions and rules](sessions-and-rules.md).
- Installing login services, shell aliases, and starting the terminal or web dashboard are in [Install](install.md).
