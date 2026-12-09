# Running Tug in a container

The repository ships a multi-stage `Dockerfile` and `docker-entrypoint.sh` for running `tug serve` in Docker or another OCI container runtime.

## Build the image

From the root of the repository:

```bash
docker build -t tug:local .
```

The builder stage compiles `tug` in release mode on `rust:1.100-trixie` (`ARG RUST_VERSION=1.100`). The runtime stage is `debian:trixie-slim` with `ca-certificates`, `gosu`, `tini`, and the `tug` binary at `/usr/local/bin/tug`.

## Data volume and permissions

Mount one persistent volume at `/data`. The image sets these defaults and recognizes these runtime variables:

| Variable | Default | Purpose |
| --- | --- | --- |
| `TUG_HOST` | `0.0.0.0` | Listen on all interfaces inside the container |
| `TUG_CONFIG` | `/data/config.toml` | Configuration file path |
| `TUG_STATE_DIR` | `/data/state` | State database, credentials file, local CA, and Unix socket |
| `TUG_UID` | unset | User ID the entrypoint drops privileges to (fallback `1000`) |
| `TUG_GID` | unset | Group ID paired with `TUG_UID` (defaults to `TUG_UID`, fallback `1000`) |
| `TUG_SPLIT_STDERR` | unset | Keep stderr separate instead of merging into stdout |

When started as root, `docker-entrypoint.sh` checks `TUG_UID` first (using `TUG_GID` if set, otherwise matching `TUG_UID`), then the owner of `/data/config.toml`, then the owner of `/data`, falling back to UID and GID `1000` (`tug`). Setting `TUG_GID` without `TUG_UID` has no effect. It adjusts ownership on `/data` and `/data/state` when possible, sets `HOME=/data`, and starts `tug` through `gosu` under `tini` so `SIGTERM` reaches `tug serve` cleanly.

## Configure remote access and graceful drain

Because the container listens on `0.0.0.0`, configure authentication before exposing either the proxy port (`3457`) or the optional TCP control port (`3458`). Tug refuses to bind the TCP control listener on a non-loopback address unless `proxy.api_key` or `[[proxy.client_keys]]` is set.

Save a config file at `/data/config.toml`:

```toml
[proxy]
host = "0.0.0.0"
port = 3457
api_key = "replace-with-operator-secret"
trust_loopback = false
drain_timeout_seconds = 30

[[proxy.client_keys]]
name = "alice"
key = "replace-with-alice-secret"
scope = "inference"
weekly_usd = 25.0

[control]
enabled = true
host = "0.0.0.0"
port = 3458
```

With `proxy.drain_timeout_seconds = 30`, `docker stop` sends `SIGTERM` through `tini`, Tug enters drain mode, new proxy requests receive HTTP `503` with `Retry-After: 5`, and in-flight streams get up to 30 seconds to finish before exit.

## Start the container

Run the proxy on port `3457` (and optionally publish `3458` when `[control]` is enabled):

```bash
docker run -d \
  --name tug \
  --restart unless-stopped \
  -p 127.0.0.1:3457:3457 \
  -p 127.0.0.1:3458:3458 \
  -v tug-data:/data \
  tug:local
```

Publish ports to `127.0.0.1` on the host unless you put TLS in front of them or run on a private overlay network such as Tailscale or WireGuard.

You can also pass extra flags to `tug serve` by overriding `CMD`, for example to enable per-request logging or enable the TCP control listener from the command line:

```bash
docker run -d --name tug -p 127.0.0.1:3457:3457 -p 127.0.0.1:3458:3458 \
  -v tug-data:/data tug:local \
  serve --control 0.0.0.0:3458 --log-to /data/state/logs
```

## Manage accounts and inspect health

Run CLI commands inside the container through `docker exec` so they talk to `/data/state/tug.sock` directly:

```bash
docker exec -it tug tug login --no-browser
docker exec tug tug status
docker exec tug tug drain
```

The image's `HEALTHCHECK` runs `tug status --json` against the local Unix socket every 30 seconds, so container health stays green even when the TCP control listener is off.

From a host outside the container, call the TCP control API on port `3458` over HTTP with `Authorization: Bearer <key>` or open the web dashboard in a browser at `http://127.0.0.1:3458/` (`tug` CLI commands always connect over the local Unix socket). Pass `x-api-key: <key>` (or `Proxy-Authorization: Bearer <key>` on `CONNECT`) to the proxy on port `3457`.

```console
$ tug serve --control 0.0.0.0:3458 --log-to /data/state/logs
$ tug status --json
$ tug drain
$ tug undrain
```
