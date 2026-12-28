# ups-shutdown-svc

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square)](LICENSE)
![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-orange.svg?style=flat-square)
![systemd 247+](https://img.shields.io/badge/systemd-%E2%89%A5247-555.svg?style=flat-square)

Small Rust HTTP service that turns an authenticated POST into a host shutdown:
stop running Docker containers, then call `systemctl poweroff`. It replies `202`
before doing the slow work, for LAN clients such as an ESP32 UPS monitor.

**Contents:** [How it works](#how-it-works) · [API](#api) · [Configuration](#configuration) · [Install with systemd](#install-with-systemd) · [Security notes](#security-notes) · [Operations](#operations) · [Build and test](#build-and-test) · [License](#license)

## How it works

Requests need `Authorization: Bearer <token>`. Only the token's SHA-256 hash is
kept in memory and compared in constant time. The rate limiter runs after auth
succeeds, so unauthenticated traffic cannot burn the 5 requests/minute budget.

1. Return `202` with body `shutting down`.
2. Wait 200 ms so the reply leaves the socket, then start the shutdown task.
3. Run `sudo -n /usr/bin/docker ps -q`, then `sudo -n /usr/bin/docker stop -t 30 <ids>` if containers are running.
4. Run `sudo -n /usr/bin/systemctl poweroff`.

Each privileged command runs in its own process group; on timeout the whole
group (`sudo` plus `docker`/`systemctl`) gets `SIGKILL`. Docker failures are
logged and poweroff still runs by default; `STRICT_DOCKER_STOP=1` makes them
abort instead. A failed `systemctl poweroff` logs recovery commands and resets
state immediately. After a successful poweroff, state stays busy until the host
goes down or 120 s pass (then it logs a warning and allows retries). On
`SIGTERM`/Ctrl-C the HTTP server stops and waits for any in-flight shutdown.

| Timing / limit | Value |
| --- | --- |
| Reply flush delay | 200 ms |
| `docker ps` timeout | 10 s |
| `docker stop` grace / timeout | 30 s per container / 60 s overall |
| `systemctl poweroff` timeout | 30 s |
| Retry window after successful poweroff | 120 s |
| Bind retries (`AddrInUse`, `AddrNotAvailable`) | 10 attempts, 2 s apart |
| Rate limit / `Retry-After` | 5/min global, authenticated only / 12 s |
| systemd `RestartSec` | 5 s |

## API

Plain-text responses. No request body is read. Auth scheme is case-insensitive
(`bearer` works) and the token is trimmed. Auth outcomes are logged with the
caller's peer IP; the token is never logged.

| Request | Status | Body | Headers / notes |
| --- | --- | --- | --- |
| `GET /health` | `200` | `ok` | idle, no auth |
| `GET /health` | `503` | `shutting down` | shutdown accepted until failure, or until 120 s after successful poweroff |
| `POST /api/v1/host/poweroff` | `202` | `shutting down` | valid token, shutdown started |
| `POST /api/v1/host/poweroff` | `202` | `already in progress` | shutdown active; no quota used |
| `POST /api/v1/host/poweroff` | `401` | `unauthorized` | `WWW-Authenticate: Bearer`; missing/malformed header, wrong scheme, or bad token |
| `POST /api/v1/host/poweroff` | `429` | `rate limited` | `Retry-After: 12`; over the 5/min limit |
| Unknown path / wrong method | `404` / `405` | axum default | e.g. `GET /api/v1/host/poweroff` returns `405` |

There is no second response after `202`.

## Configuration

| Variable | Default | Notes |
| --- | --- | --- |
| `BIND_ADDR` | `0.0.0.0:8787` | Syntax/permission errors exit 1; only `AddrInUse` and `AddrNotAvailable` are retried. |
| `CREDENTIALS_DIRECTORY` | set by systemd | If `$CREDENTIALS_DIRECTORY/shutdown_token` exists, it wins over `SHUTDOWN_TOKEN`. |
| `SHUTDOWN_TOKEN` | unset | Fallback token for manual/container runs. Trimmed; 32+ printable non-whitespace ASCII characters. |
| `STRICT_DOCKER_STOP` | false | True for `1`, `true`, `yes`, `on` (trimmed, case-insensitive). |
| `RUST_LOG` | `info` | `tracing` filter. |

A missing/invalid token or malformed `BIND_ADDR` exits 1. With
`Restart=always` and `StartLimitIntervalSec=0`, systemd retries every 5 s.

## Install with systemd

Requires Linux with systemd >= 247 (`LoadCredential=`), `bash`, `sudo`,
`visudo`, `systemctl`, `useradd`, `install`, `mktemp`, and Rust >= 1.85 to
build. The sudoers rule and service call `/usr/bin/sudo`, `/usr/bin/docker`, and
`/usr/bin/systemctl`. `curl` is optional for the health check; token generation
uses `openssl` or `/dev/urandom`.

```bash
./deploy.sh
```

Run it as your user, not `sudo ./deploy.sh`: it builds as you, then re-execs
through `sudo` with `--no-build`. Running as root without `--no-build` is
refused so cargo cannot leave root-owned files in the checkout.

It creates system user `shutdownsvc` (no home, `nologin`) and installs:

| Path | Mode | Purpose |
| --- | --- | --- |
| `/opt/ups-shutdown-svc/ups-shutdown-svc` | `0755` | binary |
| `/etc/systemd/system/ups-shutdown-svc.service` | `0644` | unit |
| `/etc/sudoers.d/ups-shutdown-svc` | `0440` | sudoers rule |
| `/etc/ups-shutdown-svc.token` | `0400` | token, `root:root` |
| `/etc/systemd/system/ups-shutdown-svc.service.bak` | `0600` | backup of the previous unit on reinstall |

`visudo` validates the rule before and after install. Installed rule:

```text
shutdownsvc ALL=(root) NOPASSWD: /usr/bin/docker ps -q, /usr/bin/docker stop *, /usr/bin/systemctl poweroff
```

| Flag | Effect |
| --- | --- |
| `--token-file PATH` | Read first line of `PATH` (`-` = stdin) instead of reusing or prompting. |
| `--rotate` | Don't reuse the installed token; prompt (paste or Enter to generate) or use `--token-file`. |
| `--no-build` | Skip `cargo build --release`; reuse `target/release/ups-shutdown-svc`. |
| `-h`, `--help` | Usage. |

Token handling:

- On a terminal, `deploy.sh` prompts on `/dev/tty` and prints the token there only, never stdout/stderr. Without a terminal it reuses the token file if present, otherwise it needs `--token-file`.
- Generate manually with `openssl rand -hex 32` (64 hex chars); tokens need 32+ printable non-whitespace ASCII chars.
- Re-runs reuse `/etc/ups-shutdown-svc.token` and print it again on the terminal; `--rotate` replaces it. Read it with `sudo cat /etc/ups-shutdown-svc.token`.
- The token never goes on a command line or into the journal.

The unit uses a systemd credential instead of an environment variable:

```ini
LoadCredential=shutdown_token:/etc/ups-shutdown-svc.token
```

systemd copies the root-only file into a private tmpfs credential directory, so
the token is not in `/proc/<pid>/environ`, `systemctl show -p Environment`, the
unit file, or `journalctl`. `SHUTDOWN_TOKEN` is only a fallback for
manual/container runs.

| Unit setting | Value |
| --- | --- |
| `User` / `Group` | `shutdownsvc` / `shutdownsvc` |
| `ExecStart` | `/opt/ups-shutdown-svc/ups-shutdown-svc` |
| `Environment` | `BIND_ADDR=0.0.0.0:8787` |
| `Restart` / `RestartSec` | `always` / `5` |
| `StartLimitIntervalSec` | `0` |
| `Wants` / `After` | `network-online.target` |

Hardening: `ProtectSystem=strict`, `ProtectHome=true`, `PrivateTmp=true`,
kernel/control-group/clock/hostname protections, `RestrictNamespaces=true`,
`RestrictRealtime=true`, `LockPersonality=true`, and
`RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX`.
`NoNewPrivileges=false` is intentional because the service needs `sudo`.

The post-install health check probes the host and port from the unit's
`BIND_ADDR` (wildcards map to loopback): 20 tries, 0.5 s apart, 2 s curl timeout
each. Without `curl` it logs a warning and skips the check.

## Security notes

- Anyone with the token who can reach the port can stop containers and power off the host. Treat it as a shutdown credential.
- Plain HTTP, bound to `0.0.0.0:8787` by default. Restrict port 8787 to your LAN or VPN; do not expose it to the internet without TLS/tunnel termination.
- `/health` is unauthenticated and only reports `ok` or `shutting down`.
- The service runs as unprivileged `shutdownsvc` with a narrow sudoers rule. `deploy.sh` runs as root from your checkout, so only run a copy you trust.

```bash
sudo firewall-cmd --permanent --add-rich-rule='rule family=ipv4 source address=<lan-cidr> port protocol=tcp port 8787 accept'
sudo firewall-cmd --reload
```

## Operations

```bash
# Trigger shutdown
curl -i -X POST "http://<host-ip>:8787/api/v1/host/poweroff" -H "Authorization: Bearer <token>"
# Health check
curl -i "http://<host-ip>:8787/health"

# Logs: current boot, previous boot, follow
journalctl -u ups-shutdown-svc -b --no-pager -l
journalctl -u ups-shutdown-svc -b -1 --no-pager -l
journalctl -u ups-shutdown-svc -f
```

Recovery after a failed poweroff: run `sudo /usr/bin/systemctl poweroff`, or
restart containers with `sudo docker start <id>`. Re-running `./deploy.sh`
restores the managed binary, unit, sudoers rule, and token file.

```bash
systemctl status ups-shutdown-svc --no-pager -l
journalctl -u ups-shutdown-svc -n 30 --no-pager -l
stat -c '%a %U:%G %n' /etc/ups-shutdown-svc.token   # must be 0400 root:root
sudo visudo -c
```

## Build and test

```text
src/main.rs                    service + 10 unit tests
deploy.sh                      build/install helper
ups-shutdown-svc.service       systemd unit
sudoers.d_ups-shutdown-svc     sudoers rule
.github/workflows/ci.yml       CI
Cargo.toml / Cargo.lock        manifest + locked versions
```

```bash
cargo fmt --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --locked
cargo build --release --locked
bash -n deploy.sh && shellcheck deploy.sh
```

CI runs the same checks. Tests cover auth parsing/rejection, duplicate requests
and quota, rate limiting, `/health`, token validation, and flag parsing.

Rust edition 2024, minimum Rust 1.85. Release profile: `opt-level = "z"`, LTO,
1 codegen unit, stripped, `panic = "abort"`. Direct deps resolved in
`Cargo.lock`: `axum` 0.8.9, `tokio` 1.52.3 (`rt-multi-thread`, `macros`,
`signal`, `net`, `process`, `time`), `governor` 0.10.4, `sha2` 0.11.0,
`subtle` 2.6.1, `tracing` 0.1.44, `tracing-subscriber` 0.3.23 (`env-filter`),
`libc` 0.2.186.

## License

MIT. See [LICENSE](LICENSE).
