# Install Tug and run it

Tug is a proxy that runs on your own machine and pools your Claude and Codex subscription accounts. Claude Code and Codex CLI send their requests through it, and Tug chooses the account that serves each one. When an account runs low on quota, the next request goes to another account and your session carries on.

This page takes you to a first session: you install `tug`, write a config file, start the server, sign an account in, and start Claude Code or Codex through the pool.

## What you need

- macOS on Apple silicon, or Linux. Tug does not run on Windows.
- Claude Code (`claude`), Codex CLI (`codex`), or both on your `PATH`.
- At least one Claude subscription account (such as Pro or Max), Anthropic API key, or Codex subscription account (such as Plus or Pro).
- Only if building from source: Rust via [rustup](https://rustup.rs) (`rust-toolchain.toml` pins the version) and a C compiler (`xcode-select --install` on macOS, or `gcc` / `clang` on Linux) for bundled SQLite and jemalloc.

## Build and install

Install a prebuilt binary for macOS (Apple silicon) or Linux (`x86_64` and `arm64`) with Homebrew:

```sh
brew install nazimamin/tap/tug
```

Or run the shell installer, which detects your platform, verifies `SHA256SUMS.txt`, and installs `tug` into `~/.local/bin` (override with `TUG_INSTALL_DIR` or pin a release with `TUG_VERSION=v0.1.0`):

```sh
curl -fsSL https://raw.githubusercontent.com/nazimamin/tug/main/install.sh | sh
```

You can also download the release tarball and `SHA256SUMS.txt` directly from [GitHub Releases](https://github.com/nazimamin/tug/releases), or build from source (`cargo install --locked --git https://github.com/nazimamin/tug --tag v0.1.0 tug`). From a local clone of the repository:

```console
$ cargo install --path crates/tug
$ tug --version
```

`cargo install` builds the program in release mode and puts `tug` in `~/.cargo/bin`, which rustup adds to your `PATH`. The second command prints `tug` and its version.

## Interactive setup

After installing `tug`, run the interactive setup wizard:

```console
$ tug setup
```

`tug setup` scans for installed `claude` and `codex` CLIs, offers to install the background login service (`launchd` on macOS or `systemd --user` on Linux) or keep manual mode, imports or signs in your accounts, installs shell aliases, hooks, status bar, and the `/switch` skill, configures multi-account session distribution, and runs `tug doctor` at the end. Pass `tug setup --token` or `tug setup --no-browser` when running over SSH or without a local browser. You can re-run `tug setup` at any time to add more accounts or change integrations without overwriting existing settings.

The sections below cover the same steps individually if you prefer manual or scripted configuration.

## Where Tug keeps its files

| What | Where |
| --- | --- |
| The config file, with your settings | `~/.config/tug/config.toml` |
| The state database: accounts, quota readings, the current account, launches | `~/.local/state/tug/state.db` |
| The credentials file, with each account's tokens | `~/.local/state/tug/credentials.json` |
| The certificates for MITM mode | `~/.local/state/tug/ca/` |
| The socket of the control API, which every `tug` command talks to | `~/.local/state/tug/tug.sock` |

The last four are in one state folder, which only your user can open. The server writes everything in it. The config file is yours: the server writes to it only when a command asks for a change, such as `tug threshold` or `tug accounts rename`, and it keeps your comments and layout when it does.

Four variables move these files:

- `TUG_CONFIG` names the config file itself.
- `TUG_STATE_DIR` names the state folder itself.
- Without those two, `XDG_CONFIG_HOME` and `XDG_STATE_HOME` are used when they are set, as `$XDG_CONFIG_HOME/tug/config.toml` and `$XDG_STATE_HOME/tug`.

Every `tug` command reads the same variables, and finds the server through the socket in its state folder. A second copy of Tug running beside the first needs its own `TUG_CONFIG`, its own `TUG_STATE_DIR` and its own port. Running `tug serve` on a state folder already in use stops the running server and starts in its place.

## Write a config file

Every setting has a default, so Tug runs without a config file. A first file can be this short:

```toml
# Tug's settings. A key you leave out keeps its default.

[proxy]
# The proxy's port on 127.0.0.1.
port = 3457

[pool]
# Move to another account once the current one has used 95% of a quota window.
switch_threshold = 0.95
```

Save it as `~/.config/tug/config.toml`. The server checks the whole file each time it reads it. A key it does not know is an error that names the nearest key it knows, and a value out of range is an error that says what the key may hold. [Routing](routing.md) summarizes the sections, and `tug config schema` prints the full JSON Schema.

## Start the server

```console
$ tug serve
```

The server runs in that terminal until you stop it, and writes its log to standard error. `TUG_LOG` sets the log level (`off`, `error`, `warn`, `info`, `debug`, or `trace`), defaulting to `info`.

If `config.toml` fails validation, `tug serve` prints the error on one line (masking account names as `accounts.<an account>`) and exits before binding. A warning that says `testing = true: test settings are in force` means test-only config options are active, which a normal setup does not need.

On its first start, the server creates the state folder and a local certificate authority for MITM mode, starting with an empty pool. In another terminal:

```console
$ tug status
```

With no account yet, the screen ends with `No accounts. Run tug setup (or tug login) to add one.`.

## Sign in one account

```console
$ tug login
```

The sign-in runs in the server, so the server must be running. On an interactive terminal with no mode flags, `tug login` first shows a four-option menu (defaulting to choice 1, Claude subscription, or pass `--oauth` to skip the menu). Choosing Claude subscription opens your browser at the provider's sign-in page, and prints a link that works from any device:

```text snapshot=login.txt
Opening the browser to sign in.
If it does not open, visit this link on any device and paste the code it shows:
  https://sign-in.example/oauth/authorize?code=true&client_id=made-up&response_type=code&redirect_uri=https%3A%2F%2Fsign-in.example%2Fcode&state=made-up-state

Paste the code here, or wait for the browser: 
Exchanging the code for tokens.
Detected a Claude Max account.
Added account "ada@example.com".
```

The link above is made up. Approve the sign-in in the browser, and the browser hands the answer back to Tug on this machine. If the browser shows the wrong account, or does not open, open the printed link anywhere, sign in there, and paste the code that page shows at the prompt. Whichever answer arrives first is used. A sign-in gives up after two minutes, and you then run `tug login` again.

The account is named by its email address. `tug login --name work` gives it a name of your own. [Accounts](accounts.md) has the rest: what can go wrong, how to read the list of accounts, and how to import the login Claude Code already has.

### From another machine

When Tug runs over SSH (`SSH_CONNECTION`, `SSH_CLIENT`, or `SSH_TTY` set), on headless Linux (no `DISPLAY` or `WAYLAND_DISPLAY`), or with `TUG_REMOTE=1`, `tug login` detects the remote session automatically. It skips opening a browser and skips starting a local callback listener, prints a paste-only sign-in link, and waits five minutes for you to open that link on any device and paste the code (or the redirect URL for Codex) back at the prompt. Pass `tug login --token` to force the same five-minute copy/paste flow on a local machine.

## Start Claude Code through the pool

```console
$ tug claude
$ tug claude -- --continue
```

`tug claude` registers a launch with the server, starts `claude` with an environment that points it at the proxy, and exits with Claude Code's own exit code when it ends. Everything after `--` goes to `claude` as it is. Because of the launch, `tug sessions` shows the folder you started the session in.

There are two ways to point Claude Code at the proxy:

- MITM mode, the default. Every request Claude Code makes goes through the proxy. For the provider's hosts the proxy answers with a certificate from Tug's local authority, and `tug claude` tells Claude Code to trust that authority. Requests for other hosts pass through untouched.
- Base-URL mode, with `tug claude --no-mitm`. Only Claude Code's API address points at the proxy, and the rest of its traffic goes direct.

The key `proxy.default_client_mode` in the config chooses the mode for a `tug claude` with neither flag.

Claude Code checks a login of its own before it sends anything, so it needs one even though the pool's accounts serve its requests. When `claude` exits with an error within 20 seconds of its start, `tug claude` prints a hint: if Claude Code reported a login error, sign it in with `claude auth login`, then start again.

When the server is not running, `tug claude` prints `tug: the server is not running.` and exits with code 3. `tug claude --auto-fallback` starts `claude` without the pool in that case.

## Point a shell at the pool

```console
$ eval "$(tug env)"
$ eval "$(tug env --no-mitm)"
$ eval "$(tug env --codex)"
```

`tug env` prints `export` lines for the mode you choose, and comments on standard error, so `eval` runs only the exports. After `eval "$(tug env)"`, plain `claude` started from that shell goes through the pool in MITM mode, and so does every other program started there that reads `HTTPS_PROXY`. Pass `--codex` to emit the Codex variables (`SSL_CERT_FILE` and `CODEX_CA_CERTIFICATE` pointing at the combined CA bundle in MITM mode, or `OPENAI_BASE_URL` and `CHATGPT_BASE_URL` in base-URL mode). Requests for hosts other than the provider's pass through untouched. Bare `tug env` creates no launch, so `tug sessions` omits a folder for those sessions. Passing `--account`, `--prefer`, `--profile`, or setting `TC_ACCT` registers a detached launch that records the working directory.

`tug env` reads the proxy's address from the server. With the server down it takes the address from the config file. With `proxy.port = 0`, the system chooses the port at each start, so `tug env` can print the address only while the server runs.

## Start Codex CLI and the terminal dashboard

```console
$ tug codex
$ tug codex -- --help
$ tug tui
```

`tug codex` registers a Codex launch with the server, sets `SSL_CERT_FILE`, `CODEX_CA_CERTIFICATE`, and `NODE_EXTRA_CA_CERTS` in MITM mode (or `OPENAI_BASE_URL` and `CHATGPT_BASE_URL` with `--no-mitm`), prepends `--no-daemon` (unless you pass `--help`, `--version`, `--no-daemon`, or `--remote`) so `codex` stays in-process and uses Tug's proxy environment, and runs `codex`.

Tug pools Codex Responses API traffic over its native WebSocket transport by default in both MITM and base-URL modes, reusing warm upstream sockets, tracking live in-band quota events, forwarding mid-turn interrupts, and switching accounts mid-conversation without losing thread state. Standard HTTP SSE requests to Codex also remain supported as fallback.

`tug tui` attaches the interactive dashboard to the running server. Inside the TUI, press `Enter` or `s` to switch traffic, `a` to add an account, `d` to disable or enable, `c` to cordon or uncordon, `p` to run a quota probe, `w` to warm idle accounts, `r` to inspect or redeem banked resets, `1`/`2`/`3` to switch the bottom feed between activity, sessions, and rules, `g` for settings, and `?` for the full key list. Both `tug serve` and `tug tui` accept `--activity-log <file>` to append sanitized activity lines (`0600`) to a file.

To start `tug serve` at login, wrap `claude` or `codex` with shell aliases, generate shell completions, or check your setup, run `tug service install`, `tug alias --install`, `tug completions`, `tug config`, and `tug doctor`.

## Stop the server

Press Ctrl-C in the terminal that runs `tug serve`, or send the process `SIGTERM`. Closing that terminal sends `SIGHUP`, which stops it too. The server stops taking new connections, gives open streams two seconds to finish, and waits for any token it is still writing to disk. A second signal cuts every connection at once, and a third ends the process where it stands.

Once it has stopped, every command that needs the server prints `tug: the server is not running.` and exits with code 3. Config-editing and local commands (`tug threshold`, `tug accounts priority`, `tug accounts ends`, `tug accounts models`, `tug accounts routing` without `--check`, `tug reserve --profile`, `tug unreserve --profile`, `tug distribute`, `tug probe` except `now`, `tug warmup` except `now`, `tug config`, and bare `tug env`) still work offline against `config.toml`. [Routing](routing.md) lists what a restart keeps.

To restart, run `tug serve` again on the same state folder. The new process checks the config file first. If the config fails its check, the running server stays up; otherwise the new process sends `SIGTERM`, waits for the old server to release the state folder, and starts in its place.

## Drain, request logging, and client keys

Before restarting a busy server, enter drain mode so new proxy requests receive HTTP 503 with `Retry-After: 5` while open streams finish. Cancel drain mode with `tug undrain`.

```console
$ tug drain
$ tug undrain
```

```text snapshot=drain.txt
Draining: 2 requests in flight. New proxy requests receive 503.
```

```text snapshot=undrain.txt
Drain lifted. Accepting new proxy requests.
```

Set `proxy.drain_timeout_seconds` to make `SIGINT`, `SIGTERM`, and `SIGHUP` enter drain mode and wait up to that limit before cutting open streams. Set `TUG_HOST` or `proxy.host` to listen beyond loopback, configure `proxy.api_key` or `[[proxy.client_keys]]` to require credentials on remote callers, and pass `--log-to DIR` to write redacted per-request logs (`0600`) to a folder.

```console
$ tug serve --log-to /tmp/tug-logs
```

```toml
[proxy]
drain_timeout_seconds = 30
api_key = "operator-secret-value"
trust_loopback = true
log_level = "body"
log_max_body_bytes = 262144
log_retention_hours = 72

[[proxy.client_keys]]
name = "alice"
key = "alice-secret-value"
scope = "full"
weekly_usd = 25.0

[[proxy.usage_dimensions]]
name = "project"
header = "x-project"
```

## Web dashboard and TCP control listener

The TCP control listener is off by default, so `tug serve` binds only the proxy port and its local Unix socket. Enable it with `--control` or `[control]` in `config.toml` to serve `/v1/*`, the static web dashboard (`/` and `/dashboard`), and optional read-only CLIProxyAPI usage endpoints (`/v0/management/*`). Binding beyond loopback requires `proxy.api_key` or `[[proxy.client_keys]]`.

```console
$ tug serve --control
$ tug dashboard --no-open
```

```text snapshot=dashboard.txt
http://127.0.0.1:3458/
```

```toml
[control]
enabled = true
host = "127.0.0.1"
port = 3458

[proxy]
cliproxy_api = "read"
```

## MCP server

Run `tug mcp` to expose the local pool over stdio JSON-RPC 2.0 for Claude Code or another MCP client. It starts in read-only mode (`--scope read`) so an agent can inspect status, quota, settings, sessions, rules, and usage without modifying the pool. Pass `--scope full` when you want write tools and session-rule tools (`pin_session`, `reserve_account`, `hold_model`), which log every call to standard error.

```console
$ tug mcp
$ tug mcp --scope full
```

## What this page leaves out

- Adding Claude and Codex accounts, importing logins, and naming, ordering, and repairing accounts are in [Accounts](accounts.md).
- How Tug chooses an account and a configuration overview are in [Routing](routing.md).
- Reading `tug status`, `tug quota`, and `tug sessions` is in [Quota](quota.md).
- Pins, reservations, model holds, cordoning, and usage totals are in [Sessions and rules](sessions-and-rules.md).
- Using the Claude Code extension for VS Code with Tug is in [VS Code extension](vscode.md).
- Building and running the Docker image is in [Running Tug in a container](container.md).
