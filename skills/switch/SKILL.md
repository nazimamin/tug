---
name: switch
description: Pin this Claude Code or Codex session to another tug account, unpin it, inspect move advice, decline advice, or check pool quota.
argument-hint: "[account | unpin | decline]"
disable-model-invocation: true
allowed-tools: Bash(tug pin . *), Bash(tug unpin .), Bash(tug unpin . *), Bash(tug why .), Bash(tug why . *), Bash(tug advice *), Bash(tug status *)
---

Current state of this session:

!`tug why .`

Move advice for this session:

!`tug advice show .`

Pool status:

!`tug status --color never`

Arguments: $ARGUMENTS

Never move the session without the user's answer.

If `tug serve` is offline or `.` cannot resolve the current session (`CLAUDE_CODE_SESSION_ID` or `CODEX_THREAD_ID` is unset), report the error verbatim and stop instead of guessing another session ID.

If the user passed an explicit action or account name (via `$ARGUMENTS` in Claude Code or directly after `$switch` in Codex):

- If the argument is `decline` or `stay` (case-insensitive), run `tug advice decline .` to quiet move advice for this session's cooldown window and report its output verbatim. Do nothing else.
- If the argument is `unpin` (case-insensitive), run `tug unpin .` to return this session to pool routing and report its output verbatim. Do nothing else.
- If the user named a specific account (not a general request to check status or options), treat the account name as one argument, spaces included. Run `tug pin . -- '<account>'`, keeping the single quotes so the whole name is one word (write a `'` inside the name as `'\''`). Do nothing else.

Otherwise (if no account or action was given, `$ARGUMENTS` was not substituted, or the user only asked to inspect status or switch options), show the session's current placement, move advice, active rules, and per-account usage above. If the `!` command blocks above were not pre-expanded or produced empty output, run `tug why .`, `tug advice show .`, and `tug status --color never` with your shell tool and use their output. When listing accounts to switch to, offer only accounts for this session's provider (Claude/Anthropic accounts for Claude Code, or Codex accounts for Codex). Then ask the user to choose one:

1. Pin this session to the recommended or named account (`tug pin . -- '<account>'`).
2. Decline move advice and keep this session on its current account (`tug advice decline .`).
3. Unpin this session and return it to pool routing (`tug unpin .`).
4. Keep the current placement without changing rules or cooldowns.

Ask with the AskUserQuestion tool. If it is not available, list the choices as plain text and wait for the reply.

If the user names an account, run `tug pin . -- '<account>'`, single-quoted as above. If the user chooses to decline advice, run `tug advice decline .`. If the user chooses to unpin, run `tug unpin .`.

Report each command's output verbatim. Say the session was pinned only when `tug pin` exits 0 and prints `Pinned session`, and surface any warning it prints (such as the session not having sent traffic recently) alongside the result. Otherwise say it did not move, and show why.
