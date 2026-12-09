# Accounts

An account in Tug is a Claude or Codex subscription login, or an Anthropic API key. Each account has a name you choose, an ID that Tug gives it and never changes, a priority, and a state. This page shows how to add accounts, read the list, name an account in a command, change one, and repair one that is in error.

Every command on this page talks to the running server, apart from `tug threshold`, `tug accounts priority`, `tug accounts ends`, `tug accounts models`, and `tug accounts routing` (without `--check`), which edit the config file themselves while the server is down.

## Sign an account in

```console
$ tug login
$ tug login --name work
$ tug login --token
$ tug login --long-lived --name long-work
$ tug login --codex
$ tug login --codex --no-browser --name gpt
```

`tug login` starts a Claude OAuth sign-in in the server, opens your browser at the provider's sign-in page, and prints a link and a prompt for a code. On an interactive terminal with no mode flags, `tug login` shows a four-option menu for Claude subscription, Anthropic API key, Codex subscription, and Claude long-lived login. Pass `--codex` to sign in a Codex (ChatGPT) subscription account on localhost callback port 1455, `--no-browser` to print the link without opening a browser automatically, or `--token` to run the copy/paste flow without starting a local callback listener. On remote or headless terminals (`TUG_REMOTE=1`, SSH sessions, or Linux without `DISPLAY` and `WAYLAND_DISPLAY`), `tug login` switches to the copy/paste flow automatically. On interactive terminal stderr (and outside `--json`), it writes an OSC-8 hyperlink and an OSC-52 clipboard sequence (with tmux passthrough when `TMUX` is set). Approve the sign-in in the browser, or open the link on any device and paste the code (or the redirect URL for Codex) at the prompt. The first answer to arrive is used, and the sign-in gives up after two minutes (five minutes for paste-only and long-lived flows). [Install](install.md#sign-in-one-account) shows the lines it prints.

Pass `--long-lived --name <name>` to request a one-year, inference-only Claude token via copy/paste. Long-lived accounts carry no refresh token and never call the profile or usage endpoints, so Tug reads quota from inference response headers and warns 14 days before the token expires.

The new account gets its name from `--name` when you give one, and from the email address of the account's profile otherwise. With `--name`, the account is added even when its profile cannot be read, and `tug login` then prints a warning before the other lines. When the profile cannot be read and an account in the pool has the name you gave, that account takes the new login, even if another person signed in, and the warning says that Tug could not check whose login it is.

When the account is in the pool already, the sign-in updates it. The account keeps its name and its ID, takes the new tokens and leaves any error behind. The last line then says `Updated account "<name>".`, after a warning when `--name` gave it another name. Signing in again is also how you repair an account whose sign-in has lapsed.

One email address can hold accounts in several organizations. A sign-in to a second organization with no `--name` is named `<email> (<organization>)`, and the account that was there first keeps its name.

Each line you type at the prompt is a paste. An invalid paste is refused with the reason and re-prompted; Ctrl-C or Ctrl-D cancels the sign-in. `tug login --json` prints the result as JSON, and `tug login --oauth` is an alias for `tug login`.

If a sign-in times out, fails token exchange, or cannot read the provider profile without `--name`, `tug login` writes the reason to standard error and exits 1 (or exit 4 if the name is already taken or four sign-ins are already in progress, and exit 3 if the server stops). A failed or cancelled sign-in leaves nothing on disk.

## Add an Anthropic API key

```console
$ tug login --api-key
$ tug login --api-key --name prod --priority 10
$ tug accounts set-key api-1
$ tug threshold --tokens 90 --requests 85
```

`tug login --api-key` (or `tug login --api`) adds an Anthropic API-key account to the pool. Pass `--backend <URL>` (alias `--upstream <URL>`) to point the key at a custom Anthropic-compatible gateway immediately. It prompts for the key on the terminal with echo turned off, or reads one line from standard input when piped. Tug stores the key in `credentials.json` with `0600` permissions, never writes it to `config.toml`, and never prints the key or any prefix of it.

Without `--name`, Tug picks the first free `api-<n>` name. Without `--priority`, it writes priority `100` to `config.toml` before adding the account so the key acts as a last resort behind OAuth accounts:

```text snapshot=login-api-key.txt
Added API-key account "api-2" (priority 100).
Last-resort priority (100): used only after OAuth accounts are exhausted. Change with: tug accounts priority api-2 <n>
```

API-key accounts send `x-api-key` to Anthropic and track per-minute `tokens` and `requests` limits from Anthropic's response headers. You can set switch thresholds for those buckets with `tug threshold --tokens <1-100|default>` and `tug threshold --requests <1-100|default>`:

```text snapshot=threshold-api.txt
Switch threshold: 98%
  tokens: 90%
  requests: 85%
```

If Anthropic rejects an API key with HTTP 401, Tug puts the account into an escalating cooldown (1m, 5m, 15m, 1h) and routes traffic to other accounts. To rotate a key in place while keeping the account's ID, settings, and rules, run `tug accounts set-key <account>`:

```text snapshot=accounts-set-key.txt
Updated API key for "api-1".
```

To restrict an account so it only serves chosen models, set `accounts.<name>.allowed_models` with `tug accounts models`:

```console
$ tug accounts models fable-api fable
$ tug accounts models fable-api --clear
```

```text snapshot=accounts-models.txt
Restricted account "fable-api" to models: *fable*.
```

Bare family words expand to globs such as `*fable*`. Any request for another model skips the account even when the rest of the pool is spent or a session is hard-pinned to it. With default priority 100, a Fable-only API key acts as a fallback for Fable while Opus, Sonnet, and Haiku stay on your OAuth accounts.

### API credit and spend tracking

For an API-key account, add `[accounts.<name>.credit]` in `config.toml` to track prepaid budget remaining or pay-as-you-go spend in `tug status`, `tug tui`, and the web dashboard. Omit `amount` to track pay-as-you-go spend without a fixed cap. Supplying an Anthropic `admin_key` (and optional `workspace_id`) reconciles spend against Anthropic Admin Cost Reports every `refresh_minutes`; without an admin key, Tug estimates spend from its local usage ledger.

```toml
[accounts.api-1.credit]
amount = 100.0
currency = "USD"
cycle_start = "2026-12-01"
admin_key = "replace-with-admin-key"
workspace_id = "wrkspc_01example"
refresh_minutes = 15
```

### Custom upstreams

To point an account at an OpenAI- or Anthropic-compatible gateway, set `upstream` under `[accounts.<name>]`. You can remap requested model IDs with `model_map`, strip incompatible fields (`field`, `content.<block_type>`, or `cache_control.<subfield>`) with `strip_request_fields`, and control whether Anthropic message-thread continue payloads (`"thread": { "type": "continue" }`) are forwarded to a custom upstream with `message_threads` (`false` by default):

```toml
[accounts.gateway]
upstream = "https://gateway.example.com/v1"
model_map = { "claude-opus-5" = "gateway-opus" }
strip_request_fields = ["context_management"]
message_threads = false
```

## Import Claude Code's login

```console
$ tug import claude-code
$ tug import claude-code --name work
$ tug import claude-code --from ~/backup/credentials.json
$ tug import claude-code --json < login.json
```

`tug import claude-code` adds the account Claude Code is signed in to, with the tokens Claude Code already holds, or updates that account when the pool has it already. On macOS it reads the Keychain item `Claude Code-credentials`, and the file `~/.claude/.credentials.json` when the Keychain has no login. Elsewhere it reads that file. `--from` reads the file you name, where `~` is your home folder. `--json` reads the same JSON document from standard input, so no token appears on a command line.

With `CLAUDE_CONFIG_DIR` set, Claude Code keeps its login in a Keychain item named after that folder, which `tug import claude-code` does not look for, and `--from` reads a login file wherever it is.

The import needs the running server, as `tug login` does, and names the account the same way. It asks for the server before it reads any login, so with the server down nothing is read and no Keychain dialog appears. It reads 64 KiB of a login at most, and refuses a path that is no regular file, such as a named pipe. When Tug holds a newer login for that account already, the import is refused and changes nothing. `--name` names a new account: an account the pool has keeps its name, and a warning says so.

### What importing does to Claude Code

Importing copies Claude Code's existing tokens without signing in again or writing renewed tokens back. Because each OAuth refresh retires the previous refresh token, whichever of Tug and Claude Code renews first signs the other out. Running Claude Code through `tug claude` does not prevent this, since Claude Code checks its own login before sending requests.

```text snapshot=import.txt
Detected a Claude Max account.
Added account "ada@example.com".
Tug and Claude Code now share this login. The first of them to renew it signs the other out.
Tug renews it in about 52m. To stop sharing, sign one of them in again: tug login, or claude /login
```

Tug renews a token on the first request within five minutes of expiry. If the imported token had already expired, Tug renews it immediately to identify the account, signing Claude Code out right away:

```text snapshot=import-renewed.txt
Detected a Claude Max account.
Added account "ada@example.com".
The login had expired, and Tug renewed it to read the account. Claude Code is signed out now.
Sign Claude Code in again: claude /login
```

If the profile cannot be read after renewal, Tug still saves the login and warns (naming it `account-<n>` when `--name` is omitted). To stop sharing tokens, sign one side in separately with `tug login` or `claude /login`.

## Import Codex CLI's login

```console
$ tug import codex
$ tug import codex --name gpt
$ tug import codex --from ~/backup/auth.json
```

`tug import codex` reads `~/.codex/auth.json` (or the file named by `--from`), extracts the OAuth tokens and Codex account metadata from its JWT, and adds or updates the account in the running server. You can also import Codex's stored login from the Add account popup inside `tug tui`.

To keep an account synchronized automatically from an external Claude Code or Codex credentials file, set `import_from` under `[accounts.<name>]` in `config.toml`:

```toml
[accounts.external-claude]
import_from = "~/.claude/.credentials.json"
```

Tug reads `import_from` entries at startup, on `tug reload`, and on a two-second file watcher. On macOS, when `import_from` points to the default `~/.claude/.credentials.json` path, Tug checks the macOS Keychain first (every 30 seconds, plus on startup, reload, and file change) and falls back to the file when the Keychain has no usable login. Tug keeps newer tokens already on file, clears error states when fresher tokens arrive, and never writes back to the source file.

## List the accounts

```console
$ tug accounts
```

```text snapshot=accounts.txt
> work (Claude Max, login)  prio 0
       Email: ada@example.com
       Org:   Acme
       ID:    1795858200001
  spare (Claude Pro, import)  prio 5  disabled
       ID:    1795858200002
```

Each account starts with a line of its own:

- `>` marks the current account, the one that requests go to now.
- Then the name, and in parentheses the plan (such as `Claude Max`, `Claude Pro`, `Codex plus`, `Codex pro`, or `plan unknown`) and how the account was added (`login` or `import`, with `, long-lived` for long-lived Claude tokens), or `(anthropic, api_key)` for Anthropic API-key accounts.
- `prio` and the priority. A lower number is preferred.
- A state, when the account is not active: `disabled`, `cordoned`, `resting`, `error`, or `unidentified`, with ` / ` between several states.

The lines under it show any relevant metadata: email address (when it differs from the name), organization, workspace (`WS`), account ID, allowed models (`Models`), custom upstream (`Up`), per-account egress proxy (`Route`), and watched import path (`Import`).

```console
$ tug accounts -v
```

```text snapshot=accounts-verbose.txt
> work (Claude Max, login)  prio 0
       Email: ada@example.com
       Org:   Acme
       ID:    1795858200001
       Token: expires in 5h 40m
       UUID:  0d1e2f3a-4b5c-4d6e-8f70-81a2b3c4d5e6
  spare (Claude Pro, import)  prio 5  disabled
       ID:    1795858200002
       Token: expires in 3h 12m
```

`-v` adds auth and token details (when each access token expires, `long-lived`, or `Auth: API key`) and provider identifiers (`UUID` for Claude, `Codex` account ID for Codex). Tug renews an access token by itself when a request finds it within five minutes of its end, so an expired token on this line is no fault. With no account, the list says `No accounts.` and `Add one with: tug login, or tug import claude-code`. `tug accounts --json` prints the server's reply as it came.

## Name an account in a command

A command that takes an account takes one word, which is one of these:

- Tug's ID for the account, such as `1795858200001`. It never changes, even when you rename the account.
- The account's name, matched exactly.
- Its email address, compared without regard to case, when no account has that word as its name.

```console
$ tug switch 1795858200001
$ tug switch work
$ tug switch ada@example.com --org Acme
```

`--org` narrows an email address that holds accounts in several organizations. It takes the organization's name, its UUID, or the start of the UUID.

A word that fits no account prints `tug: no account is named "<word>".` and the names you can use. A word that fits several prints each of them with its organization and ID, and asks you to narrow it with `--org` or to use an ID. Both exit with code 1. A position in the list is never accepted, because it changes when an account is removed.

## Change an account

```console
$ tug accounts rename ada@example.com work
$ tug accounts disable spare
$ tug accounts enable spare
$ tug accounts priority work 1
$ tug accounts priority spare --last
$ tug accounts ends work 2026-12-05T09:30:00Z
$ tug accounts ends work --clear
$ tug accounts routing work socks5h://alice:s3cret@10.0.0.5:1080
$ tug accounts routing work --check
$ tug accounts routing work none
$ tug accounts remove spare
```

- `rename` gives the account a new name, in the pool and in the config file, where its table `[accounts.<name>]` is renamed with it. It prints `Renamed "<old>" to "<new>".` A name another account has is refused, with exit code 4. A name no account may have, such as digits alone or one with a control character, is refused as wrong usage, with exit code 2, by `rename`, `tug login --name` and `tug import claude-code --name` alike.
- `disable` takes the account out of rotation and prints `Disabled account "<name>".`
- `enable` puts it back, ends an error it is in, and prints `Enabled account "<name>".`
- `priority` writes the number into the config file as `priority` in the account's table. A lower number is preferred, and an account without one has 0. `--first` writes one below the lowest priority in the file, and `--last` one above the highest. It prints `Set priority of "<name>" to <n> (lower is preferred).`
- `ends` sets or clears `ends_at` in the account's table so the pool spends that account before its subscription or trial ends. The time is an ISO 8601 date (`2026-12-05`, local midnight), an ISO 8601 date-time (`2026-12-05T09:30:00Z`), or epoch milliseconds. `--clear` removes it:

```text snapshot=accounts-ends.txt
Account "work" ends 2026-12-05 09:30 (in 7 days).
```

- `routing` shows, sets, or clears `accounts.<name>.routing` so every upstream connection for that account (completions, token refresh, profile reads, and quota probes) tunnels through its own HTTP `CONNECT` or SOCKS proxy (`http`, `socks4`, `socks4a`, `socks5`, or `socks5h`). Before saving a new proxy URL, Tug tests the tunnel and TLS handshake to the provider unless you pass `--no-check`:

```text snapshot=accounts-routing.txt
Routing proxy OK: reached upstream.example through socks5h://alice:***@10.0.0.5:1080 in 42ms
Routing "work" via socks5h://alice:***@10.0.0.5:1080.
```

  Pass `none`, `off`, or `-` to clear the account back to fleet egress, or `--check` with no URL to test the stored proxy. `tug login`, `tug import claude-code`, and `tug import codex` also accept `--routing` and `--no-check` so the initial sign-in uses the proxy too.
- `remove` takes the account out of the pool, deletes its tokens, takes its table out of the config file, and prints `Removed account "<name>".` When the table cannot be taken out, such as while another program holds the file's lock, a warning line says that it stayed. The next account given that name then takes its settings.

Each takes `--json`, which prints the server's reply in place of the sentence.

With the server down, `tug accounts priority`, `tug accounts ends`, `tug accounts models`, and `tug accounts routing` (without `--check`) edit `config.toml` directly. Because the server is not running to look up accounts, they treat the argument as the literal account name and refuse `--org` or numeric IDs with exit code 3. Config-editing commands wait up to 5 seconds if another process holds the config lock, then leave the file unchanged and exit 4.

## Caps and extra usage

You can cap an account's usage or allow paid extra-usage fallback in its `[accounts.<name>]` table:

```toml
[accounts.work]
ends_at = "2026-12-05T09:30:00Z"
max_usage = { unified7d = 0.80 }
max_spend = 50.0
allow_extra_usage = true
prefer_extra_usage = false
```

- `ends_at` tells the pool when a cancelled plan or trial ends, so it uses that account before accounts that last longer. Once the time passes, it has no effect.
- `max_usage` is a hard stop, either one number for every bucket (`0.8`) or a per-bucket table (`default`, `unified5h`, `unified7d`, `unified7d_sonnet`, `unified7d_fable`, `tokens`, `requests`). Unlike `switch_threshold`, a cap allows `0` (stop even with no reading) and values above `1` (cap paid overage), and blocks pinned requests too.
- `max_spend` sets a monthly extra-usage spend cap in major currency units (such as dollars). It checks the spend reported by quota probes, so Tug logs a warning at start if `pool.quota_probe_seconds` is `0` while an account sets `max_spend`.
- `allow_extra_usage` lets the pool fall back to an account after every normal account is spent or resting. Free headroom past a switch threshold is used before paid overage. Setting `prefer_extra_usage = true` uses that account's paid overage ahead of metered API capacity.

## Choose the current account

```console
$ tug switch
$ tug switch spare
```

With no account, `tug switch` lists them:

```text snapshot=switch.txt
> work
  spare  (disabled)

Switch with: tug switch <name>
```

`>` marks the current account, and `(disabled)`, `(cordoned)`, `(error)`, or `(resting)` follows a name that has that state.

`tug switch spare` makes `spare` the current account for every session and prints `Switched to "spare".` The choice holds while `spare` can serve, so a better priority or a sooner weekly reset elsewhere does not move the pool off it. Once `spare` reaches its threshold or the provider refuses it, the pool moves on and the choice ends.

When `spare` cannot take requests at the moment, the switch is still made, and a warning says why, such as `tug: warning: "spare" is disabled, so requests will not go to it until that changes.` Run inside a Claude Code or Codex session (`CLAUDE_CODE_SESSION_ID` or `CODEX_THREAD_ID` set), the command adds `This moved every session. To move this session alone, run: tug pin . <account>`.

## Repair an account in error

An account goes into error when the provider refuses it in a way that waiting cannot fix: its refresh token was refused, its credentials were rejected, or its organization was disabled. The pool stops sending requests to it. `tug status` gives the reason on the account's `Blocked` row, such as `needs a new sign-in: the provider refused its refresh token (400); run: tug login`, and the row ends with the command that repairs it.

- A row that starts `needs a new sign-in` asks for `tug login`. Sign in as that same account. The sign-in finds the account, replaces its tokens, keeps its name and ID, and ends the error.
- A row that starts `refused by the provider` means the provider refused the account itself, for example because its organization was disabled. It ends `once resolved, run: tug login`. Settle the cause with the provider first, using the link on the row when there is one, then run `tug login`.
- `tug accounts enable <account>` ends an error without a sign-in. Use it once the cause has passed. If the cause is still there, the next request that reaches the account puts it back in error.

A refresh token also lapses with time. When its date is known, `tug status` shows it on the `Login` row, and in its last five days the row adds `run: tug login`. A sign-in before that date keeps the account working. [Quota](quota.md) explains every row of `tug status`.

## Call a provider API directly

`tug api` sends one authenticated request to a provider endpoint through the running server and prints the reply:

```console
$ tug api /v1/models
$ tug api /v1/models --account work --method GET
$ tug api /v1/messages/count_tokens --account api-1 --method POST --data '{"model":"claude-opus-5"}'
```

The command prints the status line and sanitized response headers to standard error, then prints the body to standard output (pretty-printed when it is JSON):

```text snapshot=api-get.txt
{
  "data": [
    {
      "id": "claude-opus-5"
    }
  ]
}
```

Pass `--json` to print the structured response (status, headers, and raw body) on standard output instead. Any HTTP reply received from the provider exits `0`, including `4xx` and `5xx`, so scripts can inspect the response body.

The server runs the request over the control socket, refreshes expiring OAuth tokens before sending, and limits targets to relative `/...` paths and the known provider hosts (`api.anthropic.com` and `chatgpt.com`). Without `--account`, a relative path picks the first Claude OAuth login (falling back to the first account in the pool), and an absolute provider URL picks an OAuth login of that provider. Cross-provider requests and arbitrary hosts are refused.

## Sync tokens across machines

Tug can sync OAuth tokens across machines through `callback.net` so multiple installs share renewed tokens without signing one another out.

```console
$ tug callback login
$ tug callback status
$ tug callback sync
$ tug callback logout
```

`tug callback login` starts a sign-in in the running server, prints an approval link, and opens your browser unless you pass `--no-browser` or run over SSH. Once you approve the link, the server saves the session in `<state_dir>/callback.json` with `0600` permissions and runs a sync pass.

```text snapshot=callback-status.txt
Signed in to callback.net as Ada Lovelace <ada@example.com>.
Sync: 3 accounts in the store, last pass 5m ago.
```

The server syncs at startup, after config reloads, after account sign-ins or imports, and once every 24 hours. To start a pass right away, run `tug callback sync`:

```text snapshot=callback-sync.txt
Synced with callback.net: 3 accounts in the store (1 adopted, 1 pushed).
```

Only OAuth tokens and account identity travel through `callback.net`. Priorities, caps, rules, reservations, and API-key accounts stay local to each machine. Before refreshing a synced OAuth token, Tug takes a 30-second lock on the remote row so one machine renews the token and any other machine adopts the new pair. Removing a synced account writes a 7-day tombstone so other machines drop it and do not push it back.

`tug callback logout` asks `callback.net` to revoke the token and removes the local session file:

```text snapshot=callback-logout.txt
Signed out of callback.net.
```

## What this page leaves out

- Building Tug, starting the server, and the first sign-in are in [Install](install.md).
- How the priority, the threshold, and a `tug switch` choice decide which account serves a request is in [Routing](routing.md).
- Reading the quota and the state of each account in `tug status` and `tug quota` is in [Quota](quota.md).
- Cordoning, releasing, pins, and reservations are in [Sessions and rules](sessions-and-rules.md).
