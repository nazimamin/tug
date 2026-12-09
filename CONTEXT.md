# Context

Core terms used across Tug's codebase, CLI, TUI, control API, and guides. Use these names consistently so surfaces and logs agree.

## Accounts and credentials

**Account**:
One pooled identity (Claude OAuth, Claude long-lived token, Anthropic API key, Codex OAuth, or a custom upstream) with a stable numeric ID, a name, a priority, and a provider.
_Avoid_: profile (a named routing preset in `config.toml`), credential (only the secret material).

**Credential**:
The secret tokens or API key stored in `credentials.json` (`0600`) for one account. Never stored in `config.toml` or `state.db`, and never printed or logged.

**Pool**:
The accounts managed by one `tug serve` instance, partitioned by provider (`anthropic`, `codex`) and chosen by `tug-domain`'s pure routing functions.

**Current account**:
The default account serving unpinned traffic for a provider when session distribution is off. Persists across restarts in `state.db`.
_Avoid_: active account (ambiguous when sessions spread across several accounts).

## Quota and billing

**Bucket**:
One tracked quota or rate-limit dimension on an account (`unified5h`, `unified7d`, `unified7d_sonnet`, `unified7d_fable`, `tokens`, `requests`). Split Anthropic input and output per-minute token rate limits (ITPM and OTPM) are sub-dimensions checked against the `tokens` threshold.
_Avoid_: window (a single bucket's reading and reset time).

**Window**:
One observed utilization share and reset timestamp for a bucket, read from provider response headers, in-band Codex WebSocket quota events (`codex.rate_limits` and `codex.response.metadata`), or a zero-spend quota probe.

**Credit**:
Prepaid budget or pay-as-you-go spend tracking under `[accounts.<name>.credit]` for an API-key account, fed by Anthropic Admin Cost Reports or local ledger estimates.

## Sessions and rules

**Session**:
One coding-agent conversation identified by its client session ID. Tracks model-to-account placement, prompt-cache affinity, token totals, and routing decisions.
_Avoid_: launch (the parent `tug claude` or `tug codex` process).

**Launch**:
One `tug claude` or `tug codex` process registered with the server (or a detached launch registered by `tug env` when given `--account`, `--prefer`, `--profile`, or `TC_ACCT`), carrying the working directory, launch token, and any launch-scoped pin or profile.

**Rule**:
A persisted routing constraint in `state.db` or `config.toml` (`[[rules]]`) that narrows or prefers accounts, limits models, or overrides a bucket for matching traffic.

**Pin**:
A session-scoped rule binding a session (optionally per model and time-limited) to chosen accounts, either hard (`accounts.only`) or soft (`accounts.prefer`).

**Reservation**:
A rule reserving an account (or chosen models on it) for a session or profile, keeping other sessions off (`others = "never"`) or using it only as a last resort (`others = "overflow"`).

**Model hold**:
A session-scoped rule restricting a session's main task to chosen models (`model.only`) or blocking models across every role (`model.never`).

**Profile**:
A named routing preset under `[profiles.<name>]` in `config.toml` applied by a launch (`tug claude --profile` or `tug codex --profile`) or shell (`tug env --profile`).

## Health and failover

**Cordon**:
Marks an account off-limits to new sessions while letting existing sessions finish (`tug accounts cordon`).
_Avoid_: disable (disabling pulls the account from all traffic immediately).

**Rest**:
An automatic temporary cooldown on an account or model family after a provider refusal (`429`, billing error, transient auth failure, or egress error) until its deadline or reset passes.
_Avoid_: error (a permanent block cleared only by re-login or `tug accounts enable`).

**Switch**:
Moving a provider's current account manually (`tug switch`) or automatically when the current account crosses `switch_threshold`, hits `max_usage` or `max_spend`, or fails upstream.
