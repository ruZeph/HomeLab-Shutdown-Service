# ups-shutdown-svc

Small Rust HTTP service for controlled host shutdown from a LAN client (for
example, an ESP32 UPS monitor).

On a valid shutdown request, it performs this sequence:
1. stop running Docker containers
2. power off the host

Authentication is bearer-token based, and tokens are compared as SHA-256
hashes in constant time.

## API

- `GET /health` -> `200 ok`
- `POST /api/v1/host/poweroff` with `Authorization: Bearer <token>`

Expected responses:
- `202` accepted: shutdown flow started
- `401` unauthorized: missing/wrong token
- `429` too many requests: over rate limit (global 5/min)
- `404` any other path/method

## Install (native systemd)

Run from repository root:

```bash
cd /path/to/ups-shutdown-svc

# Build binary
cargo build --release

# Service user and binary install
sudo useradd -r -s /usr/sbin/nologin shutdownsvc 2>/dev/null || true
sudo mkdir -p /opt/ups-shutdown-svc
sudo install -m 0755 target/release/ups-shutdown-svc /opt/ups-shutdown-svc/ups-shutdown-svc
sudo chown shutdownsvc:shutdownsvc /opt/ups-shutdown-svc/ups-shutdown-svc

# Sudoers (docker stop + poweroff)
sudo install -m 0440 sudoers.d_ups-shutdown-svc /etc/sudoers.d/ups-shutdown-svc
sudo visudo -c

# Install unit file
sudo install -m 0644 ups-shutdown-svc.service /etc/systemd/system/ups-shutdown-svc.service
```

Set service env values:

```bash
LAN_IP=<host-ip>
PORT=8787
TOKEN=$(openssl rand -hex 32)

sudo sed -i "s|^Environment=SHUTDOWN_TOKEN=.*|Environment=SHUTDOWN_TOKEN=${TOKEN}|" /etc/systemd/system/ups-shutdown-svc.service
sudo sed -i "s|^Environment=BIND_ADDR=.*|Environment=BIND_ADDR=${LAN_IP}:${PORT}|" /etc/systemd/system/ups-shutdown-svc.service
```

Start service:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now ups-shutdown-svc
systemctl status ups-shutdown-svc --no-pager -l
echo "TOKEN=${TOKEN}"
```

Open firewall for LAN access (Fedora firewalld example):

```bash
sudo firewall-cmd --permanent --add-rich-rule='rule family=ipv4 source address=<lan-cidr> port protocol=tcp port=8787 accept'
sudo firewall-cmd --reload
```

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

## Update After Code Changes

```bash
cd /path/to/ups-shutdown-svc
cargo build --release
sudo install -m 0755 target/release/ups-shutdown-svc /opt/ups-shutdown-svc/ups-shutdown-svc
sudo chown shutdownsvc:shutdownsvc /opt/ups-shutdown-svc/ups-shutdown-svc
sudo systemctl restart ups-shutdown-svc
systemctl status ups-shutdown-svc --no-pager -l
```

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

If service fails with bind/address errors, restore and reapply env values:

```bash
cd /path/to/ups-shutdown-svc
sudo install -m 0644 ups-shutdown-svc.service /etc/systemd/system/ups-shutdown-svc.service

LAN_IP=<host-ip>
PORT=8787
TOKEN=$(openssl rand -hex 32)

sudo sed -i "s|^Environment=SHUTDOWN_TOKEN=.*|Environment=SHUTDOWN_TOKEN=${TOKEN}|" /etc/systemd/system/ups-shutdown-svc.service
sudo sed -i "s|^Environment=BIND_ADDR=.*|Environment=BIND_ADDR=${LAN_IP}:${PORT}|" /etc/systemd/system/ups-shutdown-svc.service

sudo systemctl daemon-reload
sudo systemctl restart ups-shutdown-svc
systemctl status ups-shutdown-svc --no-pager -l
echo "TOKEN=${TOKEN}"
```
