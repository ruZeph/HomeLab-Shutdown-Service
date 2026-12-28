#!/usr/bin/env bash
#
# deploy.sh — build and install ups-shutdown-svc on this host.
#
# Idempotent: re-running keeps the already-installed token unless you pass
# --rotate.
#
# Secret handling here is deliberate, please don't "simplify" it:
#   * the token never goes on a command line — sudo, auditd and ps all record
#     command lines, and `sudo sed -i "…TOKEN…"` is exactly how a token ends
#     up in the journal;
#   * the token never goes to stdout/stderr, only to the controlling terminal,
#     so `> log` or `| tee` cannot capture it;
#   * no `set -x`, ever.
#
set -Eeuo pipefail
umask 077

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
SERVICE=ups-shutdown-svc
SVC_USER=shutdownsvc
SVC_DIR=/opt/ups-shutdown-svc
BIN_SRC="$SCRIPT_DIR/target/release/$SERVICE"
BIN_DST="$SVC_DIR/$SERVICE"
UNIT_SRC="$SCRIPT_DIR/$SERVICE.service"
UNIT_DST="/etc/systemd/system/$SERVICE.service"
SUDOERS_SRC="$SCRIPT_DIR/sudoers.d_$SERVICE"
SUDOERS_DST="/etc/sudoers.d/$SERVICE"
TOKEN_FILE=/etc/ups-shutdown-svc.token
LEGACY_ENV=/etc/ups-shutdown-svc.env
MIN_TOKEN_LEN=32

TOKEN=""
TOKEN_FILE_IN=""
ROTATE=0
NO_BUILD=0
TMPFILES=()

# ---------------------------------------------------------------- utilities

log() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33mwarn\033[0m %s\n' "$*" >&2; }
die() {
	printf '\033[1;31merror\033[0m %s\n' "$*" >&2
	exit 1
}
have() { command -v "$1" >/dev/null 2>&1; }

# `-r /dev/tty` is not a reliable test: the device node always exists and is
# world-readable even when the process has no controlling terminal, in which
# case opening it fails. Actually open it.
has_tty() { { : </dev/tty; } 2>/dev/null; }

cleanup() {
	local f
	for f in ${TMPFILES+"${TMPFILES[@]}"}; do rm -f -- "$f"; done
}
trap cleanup EXIT

usage() {
	cat <<'EOF'
Usage: ./deploy.sh [options]

Builds and installs ups-shutdown-svc on this host.

Options:
  --token-file PATH   Take the bearer token from the first line of PATH
                      ("-" reads stdin). Otherwise an installed token is
                      reused, or you are prompted on the terminal.
  --rotate            Generate a new token even if one is already installed.
  --no-build          Skip `cargo build --release`.
  -h, --help          Show this help.

The token is never accepted as an argument and never printed to stdout.
EOF
}

# -------------------------------------------------------------- build phase

build_binary() {
	have cargo || die "cargo not found; install a Rust toolchain or pass --no-build"
	log "building release binary"
	cargo build --release --manifest-path "$SCRIPT_DIR/Cargo.toml"
}

# --------------------------------------------------------------- token I/O

gen_token() {
	if have openssl; then
		openssl rand -hex 32
	elif [[ -r /dev/urandom ]]; then
		od -An -tx1 -N32 /dev/urandom | tr -d ' \n'
	else
		die "need openssl or /dev/urandom to generate a token"
	fi
}

# Sets the global TOKEN. All user-facing output goes to the tty or stderr so
# this can never leak into a captured stdout.
obtain_token() {
	if [[ -n $TOKEN_FILE_IN ]]; then
		if [[ $TOKEN_FILE_IN == - ]]; then
			IFS= read -r TOKEN || die "no token on stdin"
		else
			[[ -r $TOKEN_FILE_IN ]] || die "cannot read token file: $TOKEN_FILE_IN"
			IFS= read -r TOKEN <"$TOKEN_FILE_IN" || true
		fi
	elif ((ROTATE == 0)) && [[ -s $TOKEN_FILE ]]; then
		IFS= read -r TOKEN <"$TOKEN_FILE" || true
		log "reusing the token already installed in $TOKEN_FILE (--rotate replaces it)"
	elif has_tty; then
		printf 'Bearer token for %s — paste it, or press Enter to generate one: ' \
			"$SERVICE" >/dev/tty
		IFS= read -rs TOKEN </dev/tty || true
		printf '\n' >/dev/tty
		[[ -n $TOKEN ]] || TOKEN=$(gen_token)
	else
		die "no terminal to prompt on; pass --token-file PATH"
	fi

	[[ $TOKEN =~ ^[[:graph:]]+$ ]] ||
		die "token must be one line of printable characters with no spaces"
	((${#TOKEN} >= MIN_TOKEN_LEN)) ||
		die "token is ${#TOKEN} chars; need at least $MIN_TOKEN_LEN (openssl rand -hex 32)"
}

write_token_file() {
	local tmp
	tmp=$(mktemp -- "$TOKEN_FILE.XXXXXX")
	TMPFILES+=("$tmp")
	# Shell redirection only: the token stays out of every argv.
	printf '%s\n' "$TOKEN" >"$tmp"
	chown root:root "$tmp"
	chmod 0400 "$tmp"
	mv -f -- "$tmp" "$TOKEN_FILE" # atomic replace, keeps 0400
	log "wrote token to $TOKEN_FILE (0400 root:root)"
}

announce_token() {
	if has_tty; then
		{
			printf '\nBearer token for %s (not written to the journal, not printed again):\n' "$SERVICE"
			printf '  %s\n' "$TOKEN"
			printf 'Stored root-only in %s. Rotate with: ./deploy.sh --rotate\n\n' "$TOKEN_FILE"
		} >/dev/tty
	else
		log "token stored in $TOKEN_FILE (root-only); not printed, no terminal attached"
	fi
}

# ------------------------------------------------------------------ install

bind_addr_from_unit() {
	sed -n 's/^Environment=BIND_ADDR=\(.*\)$/\1/p' "$UNIT_SRC" | head -n1
}

port_from_unit() {
	local addr=${1:-} port
	[[ -n $addr ]] || addr=$(bind_addr_from_unit)
	port=${addr##*:}
	[[ $port =~ ^[0-9]{1,5}$ ]] || port=8787
	printf '%s' "$port"
}

# Probe the address the service actually listens on, not a hardcoded loopback:
# if BIND_ADDR is a specific LAN IP, 127.0.0.1 is not listening.
health_url_for_unit() {
	local addr host port
	addr=$(bind_addr_from_unit)
	port=$(port_from_unit "$addr")

	if [[ $addr == \[*\]:* ]]; then
		host=${addr%]:*}
		host=${host#[}
	elif [[ $addr == *:* && ${addr%:*} != *:* ]]; then
		host=${addr%:*}
	else
		host=127.0.0.1
	fi

	case "$host" in
	"" | 0.0.0.0) host=127.0.0.1 ;;
	::) host=::1 ;;
	esac

	if [[ $host == *:* && $host != \[*\] ]]; then
		host="[$host]"
	fi
	printf 'http://%s:%s/health' "$host" "$port"
}

wait_for_health() {
	local url
	url=$(health_url_for_unit)
	if ! have curl; then
		warn "curl not found; skipping health check"
		return 0
	fi
	log "waiting for $url"
	for _ in $(seq 1 20); do
		# Expected to fail for the first moment after a restart; keep it quiet.
		if curl -fsS -o /dev/null --max-time 2 "$url" 2>/dev/null; then
			log "health check passed ($url)"
			return 0
		fi
		sleep 0.5
	done
	warn "health check failed for $url"
	systemctl is-active "$SERVICE" >&2 || true
	journalctl -u "$SERVICE" -n 20 --no-pager >&2 || true
	return 1
}

install_service() {
	local t p
	local BACKUP_NOTE=""
	for t in install systemctl visudo useradd mktemp; do
		have "$t" || die "missing required command: $t"
	done

	for p in /usr/bin/sudo /usr/bin/docker /usr/bin/systemctl; do
		[[ -x $p ]] || warn "$p not found; the service and sudoers rule expect it there"
	done

	# Refuse to ship a unit that carries a secret.
	if grep -q 'SHUTDOWN_TOKEN' "$UNIT_SRC"; then
		die "$UNIT_SRC contains SHUTDOWN_TOKEN; the unit must stay secret-free"
	fi

	if [[ -f $UNIT_DST ]] && grep -q 'SHUTDOWN_TOKEN' "$UNIT_DST"; then
		warn "the installed unit carried the token in a world-readable file;"
		warn "that token is compromised — this run replaces it with a new one."
	fi

	id -u "$SVC_USER" >/dev/null 2>&1 || {
		log "creating system user $SVC_USER"
		useradd --system --no-create-home --shell /usr/sbin/nologin "$SVC_USER"
	}

	[[ -x $BIN_SRC ]] || die "no binary at $BIN_SRC"
	log "installing binary to $BIN_DST"
	install -d -m 0755 -o root -g root "$SVC_DIR"
	install -m 0755 -o root -g root "$BIN_SRC" "$BIN_DST"

	# Validate sudoers before touching /etc/sudoers.d.
	visudo -c -f "$SUDOERS_SRC" >/dev/null ||
		die "syntax error in $SUDOERS_SRC"
	log "installing sudoers rule to $SUDOERS_DST"
	install -m 0440 -o root -g root "$SUDOERS_SRC" "$SUDOERS_DST"
	visudo -c >/dev/null || {
		rm -f -- "$SUDOERS_DST"
		die "installed sudoers file is invalid; removed it again"
	}

	obtain_token
	write_token_file

	if [[ -f $UNIT_DST ]]; then
		if grep -q 'SHUTDOWN_TOKEN' "$UNIT_DST"; then
			# Never copy a secret into a backup file.
			warn "not backing up the previous unit: it contains a token"
			BACKUP_NOTE="the previous unit was not backed up because it contained a secret"
		else
			install -m 0600 -o root -g root "$UNIT_DST" "$UNIT_DST.bak"
			log "backed up previous unit to $UNIT_DST.bak"
			BACKUP_NOTE="previous unit is at $UNIT_DST.bak"
		fi
	fi
	log "installing unit to $UNIT_DST"
	install -m 0644 -o root -g root "$UNIT_SRC" "$UNIT_DST"

	if grep -q 'SHUTDOWN_TOKEN' "$UNIT_DST"; then
		die "installed unit unexpectedly contains a token"
	fi

	if [[ -e $LEGACY_ENV ]]; then
		log "removing legacy $LEGACY_ENV (the token now lives in $TOKEN_FILE)"
		rm -f -- "$LEGACY_ENV"
	fi

	log "reloading systemd"
	systemctl daemon-reload
	if ! systemctl enable "$SERVICE" >/dev/null; then
		warn "systemctl enable $SERVICE failed; the service will not start automatically at boot"
	fi
	if systemctl is-active --quiet "$SERVICE"; then
		systemctl restart "$SERVICE"
	else
		systemctl start "$SERVICE"
	fi

	announce_token
	if ! wait_for_health; then
		local fail_msg="service did not become healthy"
		if [[ -n $BACKUP_NOTE ]]; then
			fail_msg+="; $BACKUP_NOTE"
		fi
		die "$fail_msg"
	fi

	log "done: $(systemctl is-active "$SERVICE") | $(stat -c '%a %U:%G' "$TOKEN_FILE") | $(systemctl show -p Environment --value "$SERVICE" | tr '\n' ' ')"
}

# --------------------------------------------------------------------- main

run() {
	ORIG_ARGS=("$@")
	while (($#)); do
		case "$1" in
		--token-file)
			TOKEN_FILE_IN=${2:-}
			[[ -n $TOKEN_FILE_IN ]] || die "--token-file needs a value"
			shift
			;;
		--rotate) ROTATE=1 ;;
		--no-build) NO_BUILD=1 ;;
		-h | --help)
			usage
			exit 0
			;;
		*) die "unknown option: $1 (see --help)" ;;
		esac
		shift
	done

	if ((EUID != 0)); then
		have sudo || die "sudo not found; install sudo or run as root"
		((NO_BUILD)) || build_binary
		[[ -x $BIN_SRC ]] || die "no binary at $BIN_SRC"
		log "elevating with sudo (the token is only prompted for after this point)"
		exec sudo -- "$SCRIPT_DIR/$(basename -- "$0")" --no-build ${ORIG_ARGS+"${ORIG_ARGS[@]}"}
	fi

	# Never build as root: cargo would leave root-owned files in the checkout.
	if ((NO_BUILD == 0)); then
		die "do not run deploy.sh with sudo: run ./deploy.sh as your user so cargo builds unprivileged"
	fi

	install_service
	unset TOKEN
}

# Executed: install. Sourced (e.g. by a test): only define the functions.
if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
	run "$@"
fi
