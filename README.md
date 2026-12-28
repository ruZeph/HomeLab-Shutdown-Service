# ups-shutdown-svc

Small Rust HTTP service for controlled host shutdown from a LAN client (for
example, an ESP32 UPS monitor).

On a valid shutdown request, it performs this sequence:

1. reply `202` immediately and continue in the background
2. stop running Docker containers (`docker stop -t 30`, 60s hard timeout)
3. power off the host

Authentication is bearer-token based, and tokens are compared as SHA-256
hashes in constant time. The rate limiter is only consumed by *authenticated*
requests, so an unauthenticated LAN client cannot exhaust the quota and lock
out the UPS controller. Duplicate requests while a shutdown is already in
progress are acknowledged without consuming quota.

## API

| Endpoint | Purpose |
|---|---|
| `GET /health` | `200 ok` when idle, `503 shutting down` while a shutdown flow is in progress |
| `POST /api/v1/host/poweroff` | Requires `Authorization: Bearer <token>` (scheme is case-insensitive) |

Expected responses from `POST /api/v1/host/poweroff`:

- `202 accepted`: shutdown flow started (`shutting down`), or a shutdown is
  already running (`already in progress`)
- `401 unauthorized`: missing/wrong token; includes `WWW-Authenticate: Bearer`
- `429 too many requests`: over rate limit (global 5/min, authenticated only);
  includes `Retry-After`
- `404` any other path/method

`202` is returned before any container is touched. Each auth outcome is logged
with the caller's peer address.

## Configuration

| Env var | Default | Meaning |
|---|---|---|
| `BIND_ADDR` | `0.0.0.0:8787` | Listen address. Malformed values fail fast; transient bind failures (`AddrInUse`, `AddrNotAvailable`) are retried up to 10 times, 2s apart. |
| `SHUTDOWN_TOKEN` | (none) | Bearer token fallback for manual/container runs. Under systemd the token is read from a credential instead (see below). |
| `CREDENTIALS_DIRECTORY` | (systemd sets it) | If `$CREDENTIALS_DIRECTORY/shutdown_token` exists, it is preferred over `SHUTDOWN_TOKEN`. |
| `STRICT_DOCKER_STOP` | `0` | Set to `1`/`true` to abort poweroff on any Docker failure. Default is best-effort: log the failure and still power off, so a UPS event cannot leave the host running on battery because one container misbehaved. |
| `RUST_LOG` | `info` | `tracing` filter for the service logs. |

## Prerequisites

- Linux with systemd (>= 247 for `LoadCredential=`), running `deploy.sh`
- `bash`, `sudo`, `visudo`, `systemctl`, `useradd`
- Docker CLI at `/usr/bin/docker`, `systemctl` at `/usr/bin/systemctl`
  (the sudoers rule uses absolute paths)
- Rust >= 1.85 to build from source (`edition = "2024"`), or pass
  `--no-build` with a prebuilt `target/release/ups-shutdown-svc`
- `curl` (optional, used for the post-install health check)
- `openssl` or `/dev/urandom` (for generating a token; `--token-file` can supply one)

## Install (native systemd)

Run from the repository root:

```bash
./deploy.sh
```

The script prompts for a bearer token on your terminal (press Enter to have one
generated), then elevates with `sudo` and takes care of the rest:

1. `cargo build --release` (as *you*, not as root)
2. creates the `shutdownsvc` system user
3. installs the binary to `/opt/ups-shutdown-svc/ups-shutdown-svc`
4. validates and installs `/etc/sudoers.d/ups-shutdown-svc`
5. writes the token to `/etc/ups-shutdown-svc.token` (`0400 root:root`)
6. installs the unit, `daemon-reload`, `enable`, (re)start
7. waits for the unit's `/health` URL (derived from `BIND_ADDR`) to pass

Options:

| flag | effect |
|---|---|
| `--token-file PATH` | read the token from the first line of `PATH` (`-` = stdin) instead of prompting |
| `--rotate` | generate a new token even if one is already installed |
| `--no-build` | reuse `target/release/ups-shutdown-svc` |
| `--help` | usage |

Re-running is safe: the installed token is kept unless you pass `--rotate`.
Do not run `deploy.sh` directly with `sudo` without `--no-build`: it refuses to
build as root so cargo cannot leave root-owned files in your checkout.

### Token handling

The unit carries no secret. It uses a systemd credential:

```ini
LoadCredential=shutdown_token:/etc/ups-shutdown-svc.token
```

systemd reads that root-only file when the unit starts and hands the service a
private `0400` copy in a tmpfs (`$CREDENTIALS_DIRECTORY`). Consequences:

- the token is **not** in the process environment — not in
  `/proc/<pid>/environ`, not in `systemctl show -p Environment`;
- the token is **not** in the unit file, so it is not in `journalctl -u
  ups-shutdown-svc` or any unit dump;
- the token is **never** on a command line, so `sudo`, `auditd` and `ps`
  cannot capture it;
- `deploy.sh` writes it to `/dev/tty` only (never stdout/stderr), so
  redirecting or piping the script's output cannot capture it. It prints
  nothing if no terminal is attached. Re-running reprints the stored token;
  pass `--rotate` to replace it.

To read or rotate it later:

```bash
sudo cat /etc/ups-shutdown-svc.token   # shows it on your terminal only
./deploy.sh --rotate                   # generate a new one, then update the client
```

For running the binary by hand or in a container, `SHUTDOWN_TOKEN` is still
accepted as a fallback.

## Security model

This service can power off the host and stop its containers. Treat the bearer
token as a shutdown credential.

- **Network scope**: the service binds all interfaces by default; restrict
  port 8787 to your LAN (or a VPN) with the host firewall. It speaks plain
  HTTP — do not expose it to the internet without a TLS-terminating tunnel or
  reverse proxy.
- **Token**: generated random and at least 32 characters; only hashes are
  kept in memory; comparison is constant-time (`subtle`); tokens with
  whitespace/non-printable characters are rejected at startup.
- **Least privilege**: the service runs as the unprivileged `shutdownsvc`
  user; `/etc/sudoers.d/ups-shutdown-svc` allows only `docker ps -q`,
  `docker stop *`, and `systemctl poweroff` without a password.
- **Rate limiting**: global 5 authenticated requests/minute; unauthenticated
  requests never consume that budget.
- **Deploy script**: `deploy.sh` runs as root and installs files from your
  checkout, so only run it from a checkout you trust.

## Trigger Shutdown

Use the shutdown endpoint with the configured token:

```bash
curl -i -X POST "http://<host-ip>:8787/api/v1/host/poweroff" \
  -H "Authorization: Bearer <your-token>"
```

Health check:

```bash
curl -i "http://<host-ip>:8787/health"
```

Open the firewall for your LAN (Fedora firewalld example):

```bash
sudo firewall-cmd --permanent --add-rich-rule='rule family=ipv4 source address=<lan-cidr> port protocol=tcp port=8787 accept'
sudo firewall-cmd --reload
```

## Migrating a host that used the old unit

A unit that carried `Environment=SHUTDOWN_TOKEN=...` in a mode-0644 file leaked
the token to every local user, so treat it as compromised. Just run
`./deploy.sh` on that host: it notices the old secret, refuses to back it up,
installs the credential-based unit, removes the legacy
`/etc/ups-shutdown-svc.env`, and issues a fresh token. Push the token the
script prints to the UPS client.

## Update After Code Changes

```bash
./deploy.sh --no-build     # or plain ./deploy.sh to rebuild first
```

The token is preserved across deploys; the script restarts the service and
waits for `/health` before reporting success.

## Development and tests

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
bash -n deploy.sh
shellcheck deploy.sh   # if installed
```

GitHub Actions runs the same checks on push and pull request.

## Operation notes

- The `202` is sent before any container work; the shutdown then runs in the
  background (`docker stop -t 30` per container, 60s overall budget, 30s for
  `systemctl poweroff`). Callers should not wait for a second reply.
- On timeout, the entire child process group (`sudo` + `docker`/`systemctl`)
  is killed so grandchildren do not outlive the timeout.
- A second authenticated request while a shutdown is running gets
  `202 already in progress` instead of starting a competing shutdown, and does
  not consume rate-limit quota.
- **Docker failures**: by default the service logs the error and still powers
  off (best effort), because during a UPS event the host should not stay on
  battery due to one misbehaving container. Set `STRICT_DOCKER_STOP=1` (for
  example with `Environment=STRICT_DOCKER_STOP=1` in the unit) to abort
  poweroff on any Docker failure for manual inspection.
- If `systemctl poweroff` fails, the service logs an `error!` describing manual
  recovery (`sudo /usr/bin/systemctl poweroff`, or restarting containers) and
  re-enables the endpoint for a retry.
- If `systemctl poweroff` returns success but the host is still up after 120s
  (for example a logind inhibitor silently blocked shutdown), the service logs
  a warning and resets its in-progress flag so a retry is possible.
- On `SIGTERM`/Ctrl-C (including `systemctl restart ups-shutdown-svc`), the
  HTTP server stops gracefully and any in-flight shutdown flow is allowed to
  finish before the process exits.
- `/health` returns `503 shutting down` while the shutdown flow is running.
- If the token is missing/invalid or the bind address is malformed, the
  service exits non-zero and systemd restarts it every 5s — no core dumps.
  Transient bind failures (`AddrInUse`, `AddrNotAvailable`) are retried up to
  10 times (2s apart) so a late DHCP lease resolves itself.
- Nothing the service logs contains the token: it is loaded from a systemd
  credential and never printed, so `journalctl -u ups-shutdown-svc` is safe to
  share when reconstructing an incident.

## Logs

Current boot logs:

```bash
journalctl -u ups-shutdown-svc -b --no-pager -l
```

Previous boot logs (useful after a poweroff event):

```bash
journalctl -u ups-shutdown-svc -b -1 --no-pager -l
```

Live tail:

```bash
journalctl -u ups-shutdown-svc -f
```

## Recovery (bad unit edits)

Re-run the deploy script — it reinstalls the unit, the sudoers rule, the token
file and the binary, and refuses to install a unit that contains a secret:

```bash
./deploy.sh
```

If the service will not start, check what it is complaining about:

```bash
systemctl status ups-shutdown-svc --no-pager -l
journalctl -u ups-shutdown-svc -n 30 --no-pager -l
stat -c '%a %U:%G %n' /etc/ups-shutdown-svc.token   # must be 0400 root:root
sudo visudo -c
```

The previous unit, when it did not contain a token, is kept at
`/etc/systemd/system/ups-shutdown-svc.service.bak`.

## License

MIT — see [LICENSE](LICENSE).
