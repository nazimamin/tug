# Sessions and rules

By default, Claude Code and Codex sessions share each provider's current account. Tug's rule system lets you pin a session to specific accounts, reserve an account or model family for a session or profile, hold a session on chosen models, cordon an account while existing work drains, and inspect why any request landed where it did.

Every pin, reservation, model hold, launch override, profile, and standing route uses the same rule model. Dynamic rules (pins, reservations, model holds, and launch overrides) are saved in `state.db` and survive `tug serve` restarts, while profiles (`[profiles.<name>]`) and standing rules (`[[rules]]`) live in `config.toml`. When several rules match a request, the more specific scope wins: session rules come before launch rules, launch rules come before profiles, and profiles come before standing rules from `config.toml`.

## Selecting a session

Commands that act on one session take a session selector. Inside a Claude Code or Codex terminal where `CLAUDE_CODE_SESSION_ID` or `CODEX_THREAD_ID` is set, `.` names the current session. Outside it, pass a full session ID, a unique ID prefix, or a case-insensitive substring of the session title. If a prefix or title matches more than one live session, Tug exits 2 and lists the matches.

If a string matches no live session but has a valid session ID shape, `tug pin` still saves the rule and prints a warning to standard error. That lets you pre-pin a session before resuming it.

## Pinning a session

A pin directs one session's requests to one or more accounts. By default, a pin is hard (`only`): requests stay on the listed accounts, bypassing thresholds, disabled flags, and rate-limit rest on the last remaining pinned account. Pass `--soft` for a preference that falls back to the pool when none of the named accounts can serve, and returns once one recovers.

```console
$ tug pin . work --model fable --for 2h --on-unavailable wait
$ tug pin . work spare --soft
$ tug unpin . --model fable
$ tug unpin .
```

```text snapshot=pin.txt
Pinned session 3f2a1b9c-0000-4000-8000-000000000001 to work for *fable* (rule r-101).
```

Bare family names such as `fable`, `opus`, `sonnet`, and `haiku` expand to `*fable*`, `*opus*`, `*sonnet*`, and `*haiku*`. Wildcards use `*` only and match the full model ID without case sensitivity.

Pass `--for <duration>` (for example `30m`, `2h`, or `1d`) to expire a pin on a timer, or `--until exit` to end it when the client exits. With `--on-unavailable wait`, a hard pin waits up to `pool.hold_seconds` for a quota reset or a blocking rule to end before refusing the request. Attempting to pin onto a cordoned account or onto models reserved by another holder exits 4.

## Reserving accounts and models

A reservation keeps an account, or selected models on that account, for one session, launch, or named profile. Other sessions are excluded from the reserved scope, routing to other eligible accounts or receiving an immediate 429 naming the holder and the clearing command when no unreserved account can serve. Pass `--overflow` to let other sessions use the reserved account only when no other account can serve, moving them off again once another account recovers.

Non-permanent reservations end when their session or launch exits, or after 2 idle hours (`pool.reservation_idle_seconds`). Pass `--permanent` to keep a reservation across exits, idle windows, and server restarts until you clear it.

```console
$ tug reserve work --model fable --permanent
$ tug reserve work --session 3f2a1b9c --overflow --for 2h
$ tug unreserve work --model fable
$ tug reserve work --profile main --model fable --permanent
$ tug unreserve --profile main
```

```text snapshot=reserve.txt
Reserved "work" (*fable*) for session 3f2a1b9c-0000-4000-8000-000000000001 [permanent] (rule r-102).
```

Profile reservations write `[profiles.<name>]` in `config.toml` through the running server, or edit the file directly while `tug serve` is stopped, keeping your comments intact.

## Holding and blocking models

`tug hold-model` restricts which models a session may call. Without `--never`, it holds the session's main task to the listed models while leaving subagents free to run their own models. With `--never`, it blocks the listed models across the main task, subagents, and advisor requests.

```console
$ tug hold-model . fable
$ tug hold-model . fable haiku --for 2h
$ tug hold-model . opus --never
$ tug hold-model . --clear
```

```text snapshot=hold-model.txt
Held session 3f2a1b9c-0000-4000-8000-000000000001 to *fable* (rule r-103).
```

`--clear` lifts the session's own model hold and leaves standing `model.never` rules in place.

## Launch flags, `TC_ACCT`, and `tug env`

You can attach a profile or rule at startup with `tug claude` or `tug codex` flags placed before `--`:

```console
$ tug claude --profile main -- --model claude-opus-5-5
$ tug claude --account work --hold-model fable -- --model claude-opus-5-5
$ tug claude --reserve work --reserve-model fable --overflow -- --model claude-opus-5-5
$ tug codex --profile main
$ tug env --account work
```

`tug claude`, `tug codex`, and `tug env` also read `TC_ACCT` when `--account` and `--prefer` are not passed, turn it into a hard launch rule on a registered launch token, and unset `TC_ACCT` for the child process or shell. A later `tug pin` on the running session overrides its launch rule without restarting the agent.

## Standing rules and profiles in `config.toml`

Standing rules (`[[rules]]`) and named profiles (`[profiles.<name>]`) live in `~/.config/tug/config.toml`. Standing rules can route matching models to chosen accounts, override the weekly quota bucket, or block models across the whole pool. Profiles bundle account choices, model holds, and optional reservations for `tug claude --profile <name>`, `tug codex --profile <name>`, and `tug env --profile <name>`.

```toml
[pool]
reservation_idle_seconds = 7200
rule_idle_days = 7
decision_retention_days = 14
usage_retention_days = 90

[profiles.main]
accounts = { prefer = ["work", "spare"] }
model = { only = ["*fable*"] }
reserve = { account = "work", models = ["*fable*"], others = "never", permanent = true }

[[rules]]
name = "fable-pool"
when = { provider = "anthropic", models = ["*fable*"] }
accounts = { only = ["work"] }
bucket = "unified7d_fable"

[[rules]]
name = "block-haiku"
model = { never = ["*haiku*"] }
```

Use `tug rules` to list active rules across all scopes, inspect one rule, or add and remove standing rules without editing TOML by hand. Pass `--provider anthropic` or `--provider codex` to limit a standing rule to one provider:

```console
$ tug rules
$ tug rules show r-101
$ tug rules add fable-pool --provider anthropic --match fable --accounts work --bucket unified7d_fable
$ tug rules rm r-101
$ tug rules rm fable-pool
```

```text snapshot=rules-list.txt
r-101  session 3f2a1b9c-0000-4000-8000-000000000001 | when *fable* | only work  (ends in 2h)
r-102  session 3f2a1b9c-0000-4000-8000-000000000001 | when *fable* | reserve work (*fable*) [permanent]
standing:fable-pool  standing fable-pool | when *fable* | only work | -> work
standing:block-haiku  standing block-haiku | model never *haiku*
standing:haiku-route  standing haiku-route | when *haiku* | only spare | [shadowed]
```

```text snapshot=rules-show.txt
Rule r-101
  Scope:    session 3f2a1b9c-0000-4000-8000-000000000001
  When:     *fable*
  Accounts: only work
  On unav:  wait
  Ends:     ends in 2h
  Created:  10m ago
```

## Cordoning and releasing accounts

Cordoning drains an account cleanly before you disable or remove it. A cordoned account keeps serving conversations already placed on it and pins created before the cordon, while refusing new conversations and new pins. `tug accounts release` drops an account's conversation placements right away so those conversations rerank on their next request, leaving manual pins and in-flight streams untouched.

```console
$ tug accounts cordon work
$ tug accounts release work
$ tug accounts uncordon work
```

```text snapshot=cordon.txt
Cordoned account "work" (2 remaining).
```

When `remaining` reaches 0, no active conversation or open request sits on the account. If cordoning leaves zero accounts in service for a provider, Tug prints a warning to standard error.

## Inspecting decisions, timelines, status, and usage

Every routing decision and pooled request is recorded in `state.db` (`decisions` for 14 days and `usage_ledger` for 90 days by default).

`tug why` explains the last decision for a session, showing active rules and every account passed over with its reason:

```console
$ tug why
```

```text snapshot=why.txt
Session 3f2a1b9c-0000-4000-8000-000000000001  fix auth
Active rules:
  r-101  session 3f2a1b9c-0000-4000-8000-000000000001 | when *fable* | only work  (ends in 2h)
  Decision served on work (pinned) — 1m ago
  Model    claude-fable-4-5 (main)
  Moved    spare -> work
  Reason   session pinned to work
  Matched  r-101
Passed over:
  spare: excluded by rule r-101
```

`tug sessions show` combines live session metadata, persisted per-model usage with estimated API-equivalent USD cost, active rules, and the last decision. `tug sessions timeline` walks the session's decision history newest first, with cursor pagination via `--before`:

```console
$ tug sessions show .
$ tug sessions timeline .
```

```text snapshot=sessions-show.txt
Session 3f2a1b9c-0000-4000-8000-000000000001  fix auth
  Client   claude-code
  Launch   1795858200009
  Folder   /home/ada/app
  PID      4219
  Seen     active, 1 request open, 14 requests, 2 conversations
  Models   claude-fable-4-5 on work (in 12.0k, out 3.0k, cache read 40.0k, cache write 2.5k)
  Usage    claude-fable-4-5 — 14 requests, 57.5k tok (in 12.0k, out 3.0k, cache read 40.0k, cache write 2.5k), est. $1.25
  Rules    r-101  session 3f2a1b9c-0000-4000-8000-000000000001 | when *fable* | only work  (ends in 2h)
  Decision served on work (pinned) — 1m ago
  Model    claude-fable-4-5 (main)
  Moved    spare -> work
  Reason   session pinned to work
  Matched  r-101
Passed over:
  spare: excluded by rule r-101
```

```text snapshot=sessions-timeline.txt
Timeline for session 3f2a1b9c-0000-4000-8000-000000000001
  served on work (pinned) — 1m ago  claude-fable-4-5  [moved spare -> work]  session pinned to work
  served on work (pinned) — 12m ago  claude-fable-4-5

More entries available: pass --before 90
```

`tug usage` aggregates persisted requests, input and output tokens, prompt-cache reads and writes, and estimated API-equivalent USD cost by account, session, model, or client across `5h`, `7d`, `30d`, or `all`:

```console
$ tug usage --by account --window 7d
```

```text snapshot=usage.txt
Usage (7d, by account)
Totals: 20 requests, 80.0k tok (in 18.0k, out 5.0k, cache read 52.0k, cache write 5.0k), est. $1.82

  work  14 requests, 57.5k tok (in 12.0k, out 3.0k, cache read 40.0k, cache write 2.5k), est. $1.25
  spare  6 requests, 22.5k tok (in 6.0k, out 2.0k, cache read 12.0k, cache write 2.5k), est. $0.57
```

When permanent reservations, standing blocks, standing routes, session pins, cordoned accounts, or 7-day usage exist, `tug status` shows them in the header and under each account:

```text snapshot=status-rules.txt
Tug status
Active       work
Switch at    98%
Next         Opus on work, Fable on alt
Reserved     work (*fable*) for session 3f2a1b9c-0000-4000-8000-000000000001 (last seen 1m ago)
Blocked      *haiku*
Routing      fable-pool (*fable*) -> work, haiku-route (*haiku*) [shadowed]
Pinned       3f2a1b9c -> work (*fable*)
Sessions     2 active / 3 known
Server       up 3h12m, version 0.1.0, pid 4242, proxy 127.0.0.1:3457

> work (anthropic, prio 0) active  Acme
  Plan     Claude Max (default_claude_max_20x)
  Session  [█████████░░░░░░░░░] 52% reset 2h13m
  Weekly   [████████████████░░] 88.5% reset 3d4h
  Fable    [██████████████████] 100% reset 3d4h
  Models   Opus ✓   Fable ✗
  Usage    7d: 14 requests, 57.5k tok, est. $1.25
  Sessions 4f0c2a9e fix the login page, 9a7e3b10 (no title)
  Login    refresh token expires in 12 days

  alt (anthropic, prio 1) cordoned / error  Personal
  Quota    unknown
  Cordoned cordoned 10m ago, 0 remaining (safe to disable or remove)
  Blocked  needs a new sign-in: the provider refused its refresh token (400); run: tug login
```

## Session move advice, status line, Stop hook, and `/switch` skill

When `pool.expiry_routing.enabled = true` and `pool.session_advice.enabled = true`, Tug checks whether a running session sits on an account outside the top expiry-pressure band and whether its last observed context is at or below `max_context_tokens` (default `150000`). If a better account is available, Tug recommends moving the session without moving it automatically.

Enable session move advice in `config.toml`:

```toml
[pool.expiry_routing]
enabled = true

[pool.session_advice]
enabled = true
max_context_tokens = 150000
cooldown_minutes = 60
ask = true
```

Inspect move advice for the current session or decline it for the cooldown window:

```console
$ tug advice
$ tug advice decline .
```

```text snapshot=advice.txt
Session: 4f0c2a9e-6b1d-4c3a-9e7f-2d5b8a1c0e93  on work (affinity)
Reason:  out_of_band
Context: 42000 tokens
Move to: alt (re-reads ~42000 tokens)
Run:     tug pin . alt   or   tug advice decline .
```

`tug statusline` prints one plain, ANSI-free line for Claude Code's status bar (or any script that passes `session_id` or `thread_id` on standard input) and always exits 0, even when `tug serve` is down. It reads at most 256 KiB from standard input within 1 second, bounds its control API calls to 1 second (`TUG_SURFACE_TIMEOUT_MS` overrides it), shows each model's account when a session spans multiple accounts, appends `move to <account>` or `pinned account unavailable` when advice applies, and prints `tug offline` if the server cannot be reached.

```console
$ tug statusline
$ tug hook stop
```

`tug hook stop` handles Claude Code's and Codex's Stop hook under the same 1-second timeout and 256 KiB stdin cap, resolving the active session from stdin (`session_id` or `thread_id`), `CLAUDE_CODE_SESSION_ID`, or `CODEX_THREAD_ID`. It persists once-only notice state in `state.db` before emitting JSON, so an out-of-band suggestion fires once per episode: with `ask = true` it prints `{"decision":"block","reason":...}` so the agent asks before moving, and with `ask = false` it prints a non-blocking `{"systemMessage":...}`. A `pinned_unavailable` notice always prints a non-blocking `systemMessage`. Whenever advice is disabled, no new notice applies, or the server is unreachable, `tug hook stop` prints nothing and exits 0.

Tug leaves Claude Code's `~/.claude/settings.json` and Codex's `~/.codex/hooks.json` alone until you opt in. Install or remove Tug's entries safely with `tug hook`, or print the JSON snippet without editing any file:

```console
$ tug hook install
$ tug hook install --codex
$ tug hook install --all
$ tug hook install --stop
$ tug hook print
$ tug hook uninstall --all
```

`tug hook install` merges into existing JSON without disturbing unrelated settings or other hooks, refuses malformed JSON, and exits 4 instead of overwriting an existing non-Tug `statusLine` unless you pass `--force`.

The repository also includes a switch skill at `skills/switch/SKILL.md` (invoked as `/switch` in Claude Code or `$switch` in Codex) for reading move advice, declining it (`/switch decline`), or pinning and unpinning (`/switch unpin`) the active session. Print the embedded skill with `tug skill`, or install and remove it in Claude Code (`~/.claude/skills/switch/SKILL.md`), Codex (`~/.codex/skills/switch/` with `agents/openai.yaml`), or a custom directory (such as `--dir ~/.agents/skills`):

```console
$ tug skill
$ tug skill --install
$ tug skill --install --codex
$ tug skill --install --all
$ tug skill --uninstall --all
```

`tug skill --install` respects `CLAUDE_CONFIG_DIR` and `CODEX_HOME`, writes `agents/openai.yaml` (`allow_implicit_invocation: false`) for Codex and `--dir` targets so Codex only runs the skill when explicitly invoked, writes atomically, and exits 4 if a target is a symlink or has local edits unless you pass `--force`.

## Client keys and usage dimensions

When `[[proxy.client_keys]]` or `[[proxy.usage_dimensions]]` are configured, run `tug usage --clients` to inspect per-client request and token totals, custom dimension tables, and weekly USD spending caps.

```console
$ tug usage --clients
```

```text snapshot=usage-clients.txt
Client usage

Clients:
  alice  12 requests, 1 connection, 5.5k tok (in 4.0k, out 1.5k)

Dimension project:
  tug  5 requests, 1.8k tok (in 1.2k, out 600)

Weekly limits:
  alice  $4.50 / $25.00 (remaining $20.50, resets 2026-12-01T09:30:00.000Z)
```
