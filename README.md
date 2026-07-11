# ups-shutdown-svc

A single-endpoint Rust HTTP service that lets an ESP32 (UPS battery monitor)
trigger a graceful poweroff of the host, authenticated by bearer token.

## Design decisions vs. the original proposal

- **Runs natively via systemd, not in Docker.** The service's only job is
  powering off the host it runs on. Containerizing it means building a
  second hop back out to the host (Unix socket + host daemon, or a mounted
  script) just to undo the isolation Docker gave you. That's an extra
  moving part in the one workflow that must not silently fail — e.g. during
  a power outage when you're not around to debug it. A static binary run by
  systemd, restricted to one user and one sudoers rule, gets you the same
  minimal footprint with one less layer.
- **Token is compared as a SHA-256 hash, not raw bytes.** `subtle`'s
  constant-time comparison protects against a timing attack on the *bytes*,
  but if you compare raw strings of different lengths, an early
  length-mismatch return still leaks how long the real token is. Hashing
  both sides to a fixed 32 bytes first removes that leak entirely.
- **Rate limit is global (5/min), not per-IP**, since this only listens on
  LAN and the goal is just to blunt a compromised/misbehaving client, not
  defend against distributed abuse.
## Setup (native, recommended)

```bash
# Generate a strong token
openssl rand -hex 32

# Build
cargo build --release

# Install
sudo useradd -r -s /usr/sbin/nologin shutdownsvc
sudo mkdir -p /opt/ups-shutdown-svc
sudo cp target/release/ups-shutdown-svc /opt/ups-shutdown-svc/
sudo chown -R shutdownsvc:shutdownsvc /opt/ups-shutdown-svc

# Sudoers rule (exactly one command, no password)
sudo install -m 0440 sudoers.d_ups-shutdown-svc /etc/sudoers.d/ups-shutdown-svc
sudo visudo -c

# systemd unit (copy from repo root)
sudo cp ups-shutdown-svc.service /etc/systemd/system/ups-shutdown-svc.service

# Edit unit env vars before start (recommended: open editor, avoid sed mistakes):
#  - SHUTDOWN_TOKEN=...  (use the token from openssl rand -hex 32)
#  - BIND_ADDR=<host-ip>:8787  (set your real host IP)
sudo editor /etc/systemd/system/ups-shutdown-svc.service

# Start + enable on boot
sudo systemctl daemon-reload
sudo systemctl enable --now ups-shutdown-svc

# Check logs/status
systemctl status ups-shutdown-svc --no-pager
journalctl -u ups-shutdown-svc -n 50 --no-pager
```

### Full step-by-step from a fresh Linux host

1. Install Rust toolchain (if needed):

  ```bash
  curl https://sh.rustup.rs -sSf | sh
  source "$HOME/.cargo/env"
  rustc --version
  cargo --version
  ```

2. Build the binary from this repository:

  ```bash
  cd /path/to/ups-shutdown-svc
  cargo build --release
  ```

3. Validate the code locally before touching systemd:

  ```bash
  TOKEN=$(openssl rand -hex 32)
  export SHUTDOWN_TOKEN="$TOKEN"
  export BIND_ADDR="127.0.0.1:8787"

  # Run in foreground; keep this terminal open
  ./target/release/ups-shutdown-svc
  ```

  In another terminal, test:

  ```bash
  curl -i http://127.0.0.1:8787/health
  ```

  Stop the foreground process with Ctrl+C.

4. Create a dedicated service account and install binary:

  ```bash
  sudo useradd -r -s /usr/sbin/nologin shutdownsvc
  sudo mkdir -p /opt/ups-shutdown-svc
  sudo cp target/release/ups-shutdown-svc /opt/ups-shutdown-svc/
  sudo chown -R shutdownsvc:shutdownsvc /opt/ups-shutdown-svc
  sudo chmod 0755 /opt/ups-shutdown-svc/ups-shutdown-svc
  ```

5. Install sudoers rule so only poweroff is allowed without password:

  ```bash
  sudo install -m 0440 sudoers.d_ups-shutdown-svc /etc/sudoers.d/ups-shutdown-svc
  sudo visudo -c
  ```

6. Install and configure systemd unit:

  ```bash
  sudo cp ups-shutdown-svc.service /etc/systemd/system/ups-shutdown-svc.service
  ```

  Set your LAN address variables in shell (no spaces around `=`):

  ```bash
  LAN_IP=<host-ip>
  PORT=8787
  TOKEN=$(openssl rand -hex 32)
  ```

  Generate token (if not already set above):

  ```bash
  openssl rand -hex 32
  ```

  Edit unit file safely:

  ```bash
  sudo editor /etc/systemd/system/ups-shutdown-svc.service
  ```

  Set exactly these lines:

  ```ini
  Environment=SHUTDOWN_TOKEN=<paste-generated-token>
  Environment=BIND_ADDR=<your-host-lan-ip>:8787
  ```

  Quick non-interactive option (safe if your unit has one SHUTDOWN_TOKEN line and one BIND_ADDR line):

  ```bash
  sudo sed -i "s|^Environment=SHUTDOWN_TOKEN=.*|Environment=SHUTDOWN_TOKEN=${TOKEN}|" /etc/systemd/system/ups-shutdown-svc.service
  sudo sed -i "s|^Environment=BIND_ADDR=.*|Environment=BIND_ADDR=${LAN_IP}:${PORT}|" /etc/systemd/system/ups-shutdown-svc.service
  ```

7. Start service and enable at boot:

  ```bash
  sudo systemctl daemon-reload
  sudo systemctl enable --now ups-shutdown-svc
  systemctl status ups-shutdown-svc --no-pager
  ```

8. Firewall (if enabled) allow TCP 8787 from your LAN only:

  ```bash
  # Ubuntu UFW example
  sudo ufw allow from <lan-cidr> to any port 8787 proto tcp
  ```

9. Test endpoints:

  ```bash
  curl -i http://<your-host-lan-ip>:8787/health

  curl -i -X POST http://<your-host-lan-ip>:8787/api/v1/host/poweroff \
    -H "Authorization: Bearer <your-token>"
  ```

Expected behavior:
- `GET /health` returns `200` and `ok`
- Missing/wrong token returns `401`
- More than 5 requests per minute returns `429`
- Valid shutdown request returns `202`

### Recovery: if unit file got mangled by bad sed/paste

Symptoms include logs like `failed to bind :8787` or `invalid socket address syntax`.

Fix by restoring a clean unit file and setting env vars again:

```bash
sudo cp ups-shutdown-svc.service /etc/systemd/system/ups-shutdown-svc.service

LAN_IP=<host-ip>
PORT=8787
TOKEN=$(openssl rand -hex 32)

sudo sed -i "s|^Environment=SHUTDOWN_TOKEN=.*|Environment=SHUTDOWN_TOKEN=${TOKEN}|" /etc/systemd/system/ups-shutdown-svc.service
sudo sed -i "s|^Environment=BIND_ADDR=.*|Environment=BIND_ADDR=${LAN_IP}:${PORT}|" /etc/systemd/system/ups-shutdown-svc.service

sudo systemctl daemon-reload
sudo systemctl restart ups-shutdown-svc
systemctl status ups-shutdown-svc --no-pager
journalctl -u ups-shutdown-svc -n 50 --no-pager

echo "TOKEN=${TOKEN}"
```

### Updating the service after code changes

```bash
cd /path/to/ups-shutdown-svc
cargo build --release
sudo cp target/release/ups-shutdown-svc /opt/ups-shutdown-svc/
sudo chown shutdownsvc:shutdownsvc /opt/ups-shutdown-svc/ups-shutdown-svc
sudo systemctl restart ups-shutdown-svc
systemctl status ups-shutdown-svc --no-pager
```

## Test it

```bash
curl -i http://<host-ip>:8787/health

curl -i -X POST http://<host-ip>:8787/api/v1/host/poweroff \
  -H "Authorization: Bearer <your-token>"
```

Wrong or missing token → `401`. More than 5 requests/min → `429`.
Anything other than `POST /api/v1/host/poweroff` or `GET /health` → `404`.

## ESP32 side

Keep it dumb: on low-battery signal, fire one POST with the bearer header,
retry with backoff (e.g. 1s, 2s, 4s, cap at 3 tries), and treat any `2xx`
as success. Don't loop indefinitely — if the host is down or unreachable
there's nothing more the ESP32 can usefully do beyond a few tries.

## Note

The Rust code here has been reviewed carefully but not compiled in a
sandbox (no Rust toolchain available). Run `cargo build --release`
yourself before relying on it — standard `axum`/`governor`/`subtle`
patterns, but verify before trusting it with production shutdown control.
