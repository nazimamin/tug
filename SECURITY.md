# Security policy

## Reporting a vulnerability

Do not open a public GitHub issue for security vulnerabilities. Report them privately through [GitHub Private Vulnerability Reporting](https://github.com/nazimamin/tug/security/advisories/new).

Include your `tug --version` output, operating system, reproduction steps or a minimal proof of concept, and the impact.

## Scope

Security-sensitive areas in Tug include:

- Credential storage and redaction (`credentials.json`, OAuth tokens, API keys, admin keys, logs, errors, and SSE events).
- Proxy and SSRF boundaries (IP parsing, DNS rebinding and browser origin checks, non-loopback control API authentication, and `0700`/`0600` local file and socket permissions).
- Local MITM certificate authority handling (`~/.local/state/tug/ca/`).

## Supported versions

Security fixes apply to the latest release on `main`. Reports will be acknowledged as soon as possible and coordinated before public disclosure.
