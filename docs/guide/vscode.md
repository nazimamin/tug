# VS Code extension

The Claude Code extension for VS Code starts its own Claude Code processes inside the chat panel. `tug claude` and shell aliases never wrap those processes, so you pass the proxy variables through VS Code's `claudeCode.environmentVariables` setting. The steps below configure MITM mode, which is the default mode `tug claude` uses.

## 1. Keep the proxy running

The extension has no automatic fallback: when Tug is stopped, its requests fail. Install Tug as a login service so it starts at sign-in and restarts if it exits:

```console
$ tug service install
$ tug service status
```

On macOS, this writes a LaunchAgent whose log goes to `~/.local/state/tug/logs/service.log` (or `<state_dir>/logs/service.log` when `TUG_STATE_DIR` or `XDG_STATE_HOME` is set). On Linux, it installs a `systemd --user` unit named `tug.service`. Read its log with `journalctl --user --unit tug.service`, and run `loginctl enable-linger $USER` if you want it running with no login session open.

Open the terminal dashboard against the running service at any time:

```console
$ tug tui
```

## 2. Print and test the proxy values

Once the service is running, ask Tug for the MITM variables:

```console
$ tug env --mitm
```

Starting `tug serve` creates the local CA under your state folder (`~/.local/state/tug/ca/ca.pem` by default). Passing `--mitm` forces MITM output even when `proxy.default_client_mode` is set to `base-url`. The output looks like this:

```bash
export HTTPS_PROXY=http://127.0.0.1:3457
export HTTP_PROXY=http://127.0.0.1:3457
export https_proxy=http://127.0.0.1:3457
export http_proxy=http://127.0.0.1:3457
export NO_PROXY='localhost,127.0.0.1,::1'
export no_proxy='localhost,127.0.0.1,::1'
export NODE_EXTRA_CA_CERTS='/Users/<you>/.local/state/tug/ca/ca.pem'
unset ANTHROPIC_BASE_URL
```

Your port or CA path can differ if you set `proxy.port`, `TUG_STATE_DIR`, or `XDG_STATE_HOME`. Copy the exact values your own command printed.

Check the proxy and CA before changing VS Code. Tug answers `www.example.org` itself without touching any upstream account:

```bash
curl --proxy http://127.0.0.1:3457 --cacert ~/.local/state/tug/ca/ca.pem https://www.example.org/
# {"tug":"mitm-proxy-ok","host":"www.example.org","path":"/"}
```

## 3. Add the variables to VS Code

Open your user settings file with the command palette entry `Preferences: Open User Settings (JSON)` and add `claudeCode.environmentVariables`:

```json
{
  "claudeCode.environmentVariables": [
    { "name": "HTTPS_PROXY", "value": "http://127.0.0.1:3457" },
    { "name": "HTTP_PROXY", "value": "http://127.0.0.1:3457" },
    { "name": "https_proxy", "value": "http://127.0.0.1:3457" },
    { "name": "http_proxy", "value": "http://127.0.0.1:3457" },
    { "name": "NO_PROXY", "value": "localhost,127.0.0.1,::1" },
    { "name": "no_proxy", "value": "localhost,127.0.0.1,::1" },
    { "name": "NODE_EXTRA_CA_CERTS", "value": "/Users/<you>/.local/state/tug/ca/ca.pem" }
  ]
}
```

Keep four details right:

- Write the full absolute path for `NODE_EXTRA_CA_CERTS`. The extension passes values straight through without expanding `~` or `${env:HOME}`.
- Put this block in User Settings, because VS Code ignores `claudeCode.environmentVariables` in workspace `.vscode/settings.json` files and does not copy it through Settings Sync.
- Keep `localhost,127.0.0.1,::1` in `NO_PROXY` so local dev servers skip the proxy, which refuses to forward to loopback. Append extra suffixes such as `.test` if needed, and never add `*`, which sends `api.anthropic.com` around Tug and stops rotation.
- Remove any `ANTHROPIC_BASE_URL` entry, and include `API_TIMEOUT_MS` if `tug env --mitm` printed it (it does when `pool.hold_seconds` is non-zero).

## 4. Open a new conversation

The extension reads `claudeCode.environmentVariables` only when spawning a new Claude Code process. Conversations that were already open keep their old environment until you close and reopen them. Start a fresh chat and ask Claude:

```text
Run env | grep -iE '_proxy|NODE_EXTRA_CA', then curl -sS -o /dev/null -w '%{http_code}\n' https://api.github.com, then git ls-remote origin HEAD in this repository, and tell me whether the ToolSearch tool is available.
```

You should see the seven variables from step 3, HTTP `200` from GitHub (non-provider hosts pass through a blind tunnel), a commit hash from your remote, and `ToolSearch` available. On Tug's side, `tug status` and `tug tui` list the session and increment the account that served it.

## 5. Optional: expose Tug over MCP

To let Claude Code inspect fleet quota and sessions from inside VS Code, register `tug mcp` as a local stdio MCP server. It starts in read-only mode by default (`--scope read`); add `"--scope", "full"` only when you want the agent to switch accounts, edit rotation settings, or pin and reserve sessions:

```json
{
  "mcpServers": {
    "tug": {
      "command": "tug",
      "args": ["mcp"]
    }
  }
}
```

## Why MITM mode over a base URL

`tug env --no-mitm` prints `ANTHROPIC_BASE_URL=http://127.0.0.1:3457` alongside loopback `NO_PROXY` entries (plus `API_TIMEOUT_MS` when `pool.hold_seconds` is set) and unsets any shell proxy variables pointing at Tug, and the extension accepts it. However, Claude Code treats a non-Anthropic base URL as a gateway: MCP tool search defaults to off, Remote Control turns off, and features that dial `api.anthropic.com` directly bypass the pool.

In MITM mode the API host remains `api.anthropic.com`, so those features stay active. Tug terminates TLS only for Anthropic's host (and `chatgpt.com` when Codex accounts are in the pool and `proxy.terminal_only` is `false`). Every other host, including `claude.ai`, passes through untouched. Sign-in, token refresh, Remote Control, and OAuth account endpoints on `api.anthropic.com` keep using the extension's own login rather than a pooled account. Only processes receiving `NODE_EXTRA_CA_CERTS` trust Tug's local CA, so your system trust store stays clean.

## Notes

- Claude Code still checks its own login before sending requests, so sign in to the extension normally.
- If you enable `claudeCode.useTerminal`, the extension runs `claude` in VS Code's integrated terminal instead of reading `claudeCode.environmentVariables`. Install the shell alias with `tug alias --install` so terminal sessions route through Tug as well.
- Subprocesses that Claude runs inherit the proxy variables. Traffic to non-provider hosts tunnels untouched, though a non-Node tool that calls `api.anthropic.com` directly ignores `NODE_EXTRA_CA_CERTS` and rejects the local certificate.
- Background agents (`/background`) run in a separate supervisor that may not see VS Code's variables. To cover them, put the same entries in the `env` block of `~/.claude/settings.json`. Because CLI sessions read that file too, every `claude` process then expects Tug to be running.

## Upgrading and CA renewal

Rebuilding `tug` does not restart the background service. Re-run `tug service install` between tasks so the service picks up the new binary. Compare `tug version` with `server.version` in `tug status --json` to check whether a restart is due.

Restart the service as well if `tug env`, `tug status`, `tug doctor`, or the `tug serve` log warns that the MITM certificate is close to expiry, or after changing a custom global `proxy.upstream` hostname. A fresh start renews or updates the certificate, and any VS Code chat that started before the renewal should be reopened.

## Turning it off

Remove `claudeCode.environmentVariables` from User Settings and open a new conversation so the extension talks to Anthropic directly. To stop and remove the login service:

```console
$ tug service uninstall
```
