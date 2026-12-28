use axum::{
    Router,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use governor::{Quota, RateLimiter};
use sha2::{Digest, Sha256};
use std::{
    io::ErrorKind,
    net::SocketAddr,
    num::NonZeroU32,
    process::{Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{process::Command, sync::Mutex, task::JoinHandle};
use tracing::{error, info, warn};

type Limiter = RateLimiter<
    governor::state::NotKeyed,
    governor::state::InMemoryState,
    governor::clock::DefaultClock,
>;

/// How many times we retry the bind before giving up (the interface may not
/// have an address yet at boot).
const BIND_RETRY_ATTEMPTS: u32 = 10;
/// Delay between bind attempts. Together with systemd's Restart=always this
/// covers a late DHCP lease without panic-looping or dumping core.
const BIND_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Give the 202 a chance to actually reach the client socket before we start
/// doing work that may block for seconds (or kill the box).
const RESPONSE_FLUSH_DELAY: Duration = Duration::from_millis(200);
/// If `systemctl poweroff` returns success but the host is still running after
/// this long, allow another shutdown request instead of locking the endpoint
/// out forever (for example if a logind inhibitor silently blocked shutdown).
const POWEROFF_SETTLE_DELAY: Duration = Duration::from_secs(120);
const DOCKER_PS_TIMEOUT: Duration = Duration::from_secs(10);
const DOCKER_STOP_TIMEOUT: Duration = Duration::from_secs(60);
const POWEROFF_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-container grace, explicit instead of the docker default of 10s.
const DOCKER_STOP_GRACE_SECS: &str = "30";
/// Absolute path so PATH cannot influence which sudo runs.
const SUDO_BIN: &str = "/usr/bin/sudo";
/// Seconds until the global 5/min quota has a slot again (60s / 5).
const RATE_LIMIT_RETRY_AFTER_SECS: &str = "12";

#[derive(Clone, Copy, Debug)]
struct Config {
    /// When false (default), a failure in the docker phase is logged and the
    /// host is still powered off (best effort: during a UPS event the host
    /// should go down). When true, any docker failure aborts the poweroff for
    /// manual inspection.
    strict_docker_stop: bool,
}

impl Config {
    fn from_env() -> Self {
        Self {
            strict_docker_stop: env_flag("STRICT_DOCKER_STOP"),
        }
    }
}

fn env_flag(name: &str) -> bool {
    parse_flag(std::env::var(name).ok().as_deref())
}

fn parse_flag(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

struct AppState {
    // We store the SHA-256 hash of the expected token, never the raw token.
    // Comparing fixed-size hashes (instead of raw strings) means the
    // comparison itself never leaks the token's length via early exit.
    expected_token_hash: [u8; 32],
    limiter: Limiter,
    // Set while a shutdown flow is running, so a second request cannot race
    // `docker stop` / `systemctl poweroff` against the first one.
    shutdown_in_progress: AtomicBool,
    // Handle of the in-flight shutdown flow, awaited on graceful shutdown so
    // a service restart cannot kill the flow between `docker stop` and
    // `systemctl poweroff`.
    shutdown_task: Mutex<Option<JoinHandle<()>>>,
    config: Config,
}

impl AppState {
    fn new(token_hash: [u8; 32], quota: Quota, config: Config) -> Arc<Self> {
        Arc::new(Self {
            expected_token_hash: token_hash,
            limiter: RateLimiter::direct(quota),
            shutdown_in_progress: AtomicBool::new(false),
            shutdown_task: Mutex::new(None),
            config,
        })
    }
}

fn fatal(msg: impl std::fmt::Display) -> ! {
    // `panic = "abort"` means a panic dumps core; configuration and bind
    // failures should exit cleanly and let systemd handle the restart.
    error!("{msg}");
    std::process::exit(1);
}

/// Load the bearer token.
///
/// Preferred: the systemd credential `shutdown_token` (`LoadCredential=` in
/// the unit). systemd reads the root-only file at unit start and hands the
/// service a private copy in a tmpfs, so the token never enters the process
/// environment — it is not visible in `/proc/<pid>/environ` and not in
/// `systemctl show -p Environment`, and nothing needs to log it.
///
/// Fallback: `SHUTDOWN_TOKEN`, for running the binary by hand or in a
/// container.
fn load_token() -> String {
    let credential = std::env::var_os("CREDENTIALS_DIRECTORY")
        .map(std::path::PathBuf::from)
        .map(|dir| dir.join("shutdown_token"));

    let raw = match credential {
        Some(path) if path.exists() => match std::fs::read_to_string(&path) {
            Ok(contents) => {
                info!("loaded shutdown token from systemd credential");
                contents
            }
            Err(e) => fatal(format!("failed to read credential {}: {e}", path.display())),
        },
        _ => match std::env::var("SHUTDOWN_TOKEN") {
            Ok(token) => {
                info!("loaded shutdown token from SHUTDOWN_TOKEN env var");
                token
            }
            Err(_) => fatal(
                "no shutdown token available: install one with ./deploy.sh, or export \
                 SHUTDOWN_TOKEN (generate with: openssl rand -hex 32)",
            ),
        },
    };

    match validate_token(&raw) {
        Ok(token) => token,
        Err(e) => fatal(e),
    }
}

/// Trim surrounding whitespace (the credential file ends with a newline) and
/// reject tokens that could never be sent as a single Authorization header.
fn validate_token(raw: &str) -> Result<String, String> {
    let token = raw.trim();
    if token.len() < 32 {
        return Err(
            "shutdown token is too short; use at least 32 random chars (openssl rand -hex 32)"
                .to_string(),
        );
    }
    if !token.chars().all(|c| c.is_ascii_graphic()) {
        return Err(
            "shutdown token must contain only printable non-whitespace ASCII characters"
                .to_string(),
        );
    }
    Ok(token.to_string())
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let config = Config::from_env();
    let token = load_token();
    let expected_token_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();

    // 5 requests per minute, hard ceiling, shared across all callers.
    let quota = Quota::per_minute(NonZeroU32::new(5).unwrap());
    let state = AppState::new(expected_token_hash, quota, config);
    let app = build_router(Arc::clone(&state));

    // Bind on all interfaces by default: the address used to be hardcoded to a
    // DHCP lease, which meant a lease change (or a not-yet-up interface at
    // boot) panic-looped the unit. Access control belongs to firewalld.
    let addr = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8787".to_string());
    let listener = bind_with_retry(&addr).await;
    info!(
        strict_docker_stop = state.config.strict_docker_stop,
        "ups-shutdown-svc listening on {addr}"
    );

    // ConnectInfo gives handlers the peer address, which is what we log on
    // every auth outcome.
    if let Err(e) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    {
        fatal(format!("server error: {e}"));
    }

    // The server stopped (SIGTERM/Ctrl-C). If a shutdown flow was in progress
    // (for example the service was restarted mid-flow), let it finish before
    // exiting instead of leaving containers stopped and the host up.
    if let Some(handle) = state.shutdown_task.lock().await.take() {
        if let Err(e) = handle.await {
            error!("shutdown flow task failed: {e}");
        }
    }
}

fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/v1/host/poweroff", post(shutdown))
        // Anything else, including GET on the shutdown path, falls through
        // to axum's default 404 handler — no route means no attack surface.
        .with_state(state)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            warn!("failed to listen for Ctrl-C: {e}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                warn!("failed to listen for SIGTERM: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    info!("shutdown signal received, stopping HTTP server");
}

/// Bounded retry instead of `panic!`: at boot the interface may not have an
/// address yet, and a panic under `panic = "abort"` dumps core every time.
/// Malformed configuration fails fast instead of retrying for 20 seconds.
async fn bind_with_retry(addr: &str) -> tokio::net::TcpListener {
    let mut last_err = None;
    for attempt in 1..=BIND_RETRY_ATTEMPTS {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => return listener,
            Err(e) => {
                if !matches!(e.kind(), ErrorKind::AddrInUse | ErrorKind::AddrNotAvailable) {
                    fatal(format!("invalid or unusable BIND_ADDR {addr:?}: {e}"));
                }
                warn!("failed to bind {addr} (attempt {attempt}/{BIND_RETRY_ATTEMPTS}): {e}");
                last_err = Some(e);
                if attempt < BIND_RETRY_ATTEMPTS {
                    tokio::time::sleep(BIND_RETRY_DELAY).await;
                }
            }
        }
    }
    fatal(format!(
        "failed to bind {addr} after {BIND_RETRY_ATTEMPTS} attempts: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}

async fn health(State(state): State<Arc<AppState>>) -> (StatusCode, &'static str) {
    if state.shutdown_in_progress.load(Ordering::SeqCst) {
        (StatusCode::SERVICE_UNAVAILABLE, "shutting down")
    } else {
        (StatusCode::OK, "ok")
    }
}

/// Extract the bearer token from `Authorization`. The auth scheme is
/// case-insensitive per RFC 7235 (`Bearer`, `bearer`, ...).
fn parse_bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() { None } else { Some(token) }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        "unauthorized",
    )
        .into_response()
}

fn rate_limited() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, RATE_LIMIT_RETRY_AFTER_SECS)],
        "rate limited",
    )
        .into_response()
}

async fn shutdown(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let client = peer.ip();

    let Some(provided) = parse_bearer(&headers) else {
        warn!(client = %client, "request rejected: missing or malformed Authorization header");
        return unauthorized();
    };

    let provided_hash: [u8; 32] = Sha256::digest(provided.as_bytes()).into();

    // ct_eq compares fixed-length 32-byte arrays, so there's no length
    // side-channel regardless of what the caller sent.
    let matches: bool = provided_hash.ct_eq(&state.expected_token_hash).into();
    if !matches {
        warn!(client = %client, "request rejected: invalid token");
        return unauthorized();
    }

    // Duplicate requests while a shutdown is already running do not consume
    // rate-limit quota: check the in-flight flag before the limiter.
    if state.shutdown_in_progress.load(Ordering::SeqCst) {
        info!(client = %client, "shutdown already in progress, duplicate request acknowledged");
        return (StatusCode::ACCEPTED, "already in progress").into_response();
    }

    // Only an authenticated caller may consume quota: unauthenticated LAN
    // clients must not be able to burn the global 5/min budget and lock out
    // the legitimate UPS controller.
    if state.limiter.check().is_err() {
        warn!(client = %client, "rate limit exceeded, request rejected");
        return rate_limited();
    }

    // Claim the in-flight slot. A second request (e.g. a retry 3s later)
    // must not start a second `docker stop` / `systemctl poweroff` race.
    if state.shutdown_in_progress.swap(true, Ordering::SeqCst) {
        info!(client = %client, "shutdown already in progress, duplicate request acknowledged");
        return (StatusCode::ACCEPTED, "already in progress").into_response();
    }

    info!(client = %client, "valid shutdown request authenticated, shutdown flow started");

    let task_state = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        // Answer first, work later: the caller gets its 202 well inside its
        // HTTP timeout instead of waiting ~11s for the container stops (and
        // never getting a reply at all before the host goes down).
        tokio::time::sleep(RESPONSE_FLUSH_DELAY).await;

        match run_shutdown(task_state.config).await {
            Ok(()) => {
                info!("shutdown flow completed; waiting for host to power off");
                // If the host is still alive after the settle delay (e.g. a
                // logind inhibitor silently blocked the poweroff), clear the
                // flag so a later request can retry instead of locking the
                // endpoint out forever.
                let settle_state = Arc::clone(&task_state);
                tokio::spawn(async move {
                    tokio::time::sleep(POWEROFF_SETTLE_DELAY).await;
                    if settle_state
                        .shutdown_in_progress
                        .swap(false, Ordering::SeqCst)
                    {
                        warn!(
                            host_still_up_secs = POWEROFF_SETTLE_DELAY.as_secs(),
                            "host is still up after the poweroff request; resetting shutdown state for retry"
                        );
                    }
                });
            }
            Err(e) => {
                error!("shutdown flow aborted: {e}");
                // The host is still up, so allow a later request to retry.
                task_state
                    .shutdown_in_progress
                    .store(false, Ordering::SeqCst);
            }
        }
    });
    *state.shutdown_task.lock().await = Some(handle);

    (StatusCode::ACCEPTED, "shutting down").into_response()
}

/// Stop every running container, then power the host off.
///
/// In strict mode (`STRICT_DOCKER_STOP=1`) any docker failure aborts the
/// poweroff. In the default best-effort mode a docker failure is logged and
/// the host is still powered off: during a UPS event the host must not stay
/// running on battery because one container misbehaved.
async fn run_shutdown(config: Config) -> Result<(), String> {
    if let Err(e) = stop_all_docker_containers().await {
        if config.strict_docker_stop {
            error!("docker stop phase failed, aborting poweroff (strict mode): {e}");
            return Err(format!("docker stop phase failed: {e}"));
        }
        error!(
            "docker stop phase failed (continuing to poweroff in best-effort mode; set \
             STRICT_DOCKER_STOP=1 to abort instead): {e}"
        );
    } else {
        info!("docker stop phase completed, invoking systemctl poweroff");
    }

    let output = match run_sudo(
        &["/usr/bin/systemctl", "poweroff"],
        POWEROFF_TIMEOUT,
        "systemctl poweroff",
    )
    .await
    {
        Ok(output) => output,
        Err(e) => {
            error!(
                "{e}. Containers may still be stopped, the host is still up, and manual recovery \
                 may be required: run `sudo /usr/bin/systemctl poweroff` or restart containers \
                 with `sudo /usr/bin/docker start <id>`"
            );
            return Err(e);
        }
    };

    if output.status.success() {
        info!("systemctl poweroff invoked successfully");
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    error!(
        "systemctl poweroff exited with {}: {}. Containers may still be stopped, the host is \
         still up, and manual recovery may be required: run `sudo /usr/bin/systemctl poweroff` \
         or restart containers with `sudo /usr/bin/docker start <id>`",
        output.status,
        stderr.trim()
    );
    Err(format!(
        "systemctl poweroff exited with {}: {}",
        output.status,
        stderr.trim()
    ))
}

async fn stop_all_docker_containers() -> Result<(), String> {
    let ps_output = run_sudo(
        &["/usr/bin/docker", "ps", "-q"],
        DOCKER_PS_TIMEOUT,
        "docker ps",
    )
    .await?;

    if !ps_output.status.success() {
        let stderr = String::from_utf8_lossy(&ps_output.stderr);
        return Err(format!("docker ps exited non-zero: {}", stderr.trim()));
    }

    let stdout = String::from_utf8_lossy(&ps_output.stdout);
    let ids: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    if ids.is_empty() {
        info!("no running docker containers found");
        return Ok(());
    }

    info!("stopping {} running docker container(s)", ids.len());

    // The docker CLI stops multiple containers concurrently, so an explicit
    // per-container grace of 30s fits inside the 60s overall budget.
    let mut args: Vec<&str> = vec!["/usr/bin/docker", "stop", "-t", DOCKER_STOP_GRACE_SECS];
    args.extend(ids.iter().copied());

    let output = run_sudo(&args, DOCKER_STOP_TIMEOUT, "docker stop").await?;

    if output.status.success() {
        info!("all containers stopped");
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "docker stop exited with {}: {}",
            output.status,
            stderr.trim()
        ))
    }
}

/// Run a privileged command asynchronously, with a hard timeout.
///
/// `sudo -n` fails fast instead of blocking forever on a password prompt. The
/// child runs in its own process group; on timeout the whole group is killed
/// so `docker`/`systemctl` grandchildren cannot outlive the timeout.
async fn run_sudo(args: &[&str], timeout: Duration, label: &str) -> Result<Output, String> {
    let mut command = Command::new(SUDO_BIN);
    command
        .arg("-n")
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let child = command
        .spawn()
        .map_err(|e| format!("failed to invoke {label}: {e}"))?;
    #[cfg(unix)]
    let pgid = child.id().map(|pid| pid as i32);

    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(format!("failed to wait for {label}: {e}")),
        Err(_) => {
            #[cfg(unix)]
            if let Some(pgid) = pgid {
                // kill_on_drop only kills `sudo`; signal the whole process
                // group so docker/systemctl children do not survive.
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
            Err(format!("{label} timed out after {timeout:?}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn test_state(quota: Quota, in_progress: bool) -> Arc<AppState> {
        let hash: [u8; 32] = Sha256::digest(TEST_TOKEN.as_bytes()).into();
        let state = AppState::new(
            hash,
            quota,
            Config {
                strict_docker_stop: false,
            },
        );
        state
            .shutdown_in_progress
            .store(in_progress, Ordering::SeqCst);
        state
    }

    fn quota(n: u32) -> Quota {
        Quota::per_minute(NonZeroU32::new(n).unwrap())
    }

    fn auth_headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, value.parse().unwrap());
        headers
    }

    fn peer() -> ConnectInfo<SocketAddr> {
        ConnectInfo("127.0.0.1:12345".parse().unwrap())
    }

    async fn body_text(resp: Response) -> String {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn health_is_ok_when_idle() {
        let (status, body) = health(State(test_state(quota(5), false))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "ok");
    }

    #[tokio::test]
    async fn health_is_503_during_shutdown() {
        let (status, body) = health(State(test_state(quota(5), true))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, "shutting down");
    }

    #[tokio::test]
    async fn missing_auth_is_401_with_bearer_challenge() {
        let resp = shutdown(State(test_state(quota(5), false)), peer(), HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Bearer"
        );
        assert_eq!(body_text(resp).await, "unauthorized");
    }

    #[tokio::test]
    async fn wrong_token_is_401() {
        let state = test_state(quota(5), false);
        let headers = auth_headers("Bearer definitely-not-the-right-token-00000000000000000000");
        let resp = shutdown(State(state), peer(), headers).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Bearer"
        );
    }

    #[tokio::test]
    async fn non_bearer_scheme_is_401() {
        let state = test_state(quota(5), false);
        let headers = auth_headers(&format!("Basic {TEST_TOKEN}"));
        let resp = shutdown(State(state), peer(), headers).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn bearer_scheme_is_case_insensitive() {
        // Flag pre-set so a valid request returns "already in progress"
        // without spawning the real shutdown flow.
        let state = test_state(quota(5), true);
        let headers = auth_headers(&format!("bEaReR {TEST_TOKEN}"));
        let resp = shutdown(State(state), peer(), headers).await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert_eq!(body_text(resp).await, "already in progress");
    }

    #[tokio::test]
    async fn duplicate_request_does_not_consume_quota() {
        let state = test_state(quota(1), true);
        for _ in 0..5 {
            let headers = auth_headers(&format!("Bearer {TEST_TOKEN}"));
            let resp = shutdown(State(Arc::clone(&state)), peer(), headers).await;
            assert_eq!(resp.status(), StatusCode::ACCEPTED);
            assert_eq!(body_text(resp).await, "already in progress");
        }
        assert!(
            state.limiter.check().is_ok(),
            "duplicate requests must not consume quota"
        );
    }

    #[tokio::test]
    async fn rate_limit_is_429_with_retry_after() {
        let state = test_state(quota(1), false);
        // Exhaust the limiter directly so the handler returns 429 before
        // spawning the shutdown flow.
        assert!(state.limiter.check().is_ok());
        let headers = auth_headers(&format!("Bearer {TEST_TOKEN}"));
        let resp = shutdown(State(state), peer(), headers).await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.headers().get(header::RETRY_AFTER).unwrap(), "12");
        assert_eq!(body_text(resp).await, "rate limited");
    }

    #[test]
    fn token_validation_rules() {
        assert!(validate_token(&"a".repeat(31)).is_err());
        assert!(validate_token(&format!("{}\nsecond", "a".repeat(32))).is_err());
        assert!(validate_token(&format!("{} b", "a".repeat(32))).is_err());
        let valid = validate_token(&format!("  {}\n", "a".repeat(32))).unwrap();
        assert_eq!(valid, "a".repeat(32));
    }

    #[test]
    fn flag_parsing() {
        for truthy in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(parse_flag(Some(truthy)), "{truthy:?} should be true");
        }
        for falsy in [None, Some(""), Some("0"), Some("false"), Some("off")] {
            assert!(!parse_flag(falsy), "{falsy:?} should be false");
        }
    }
}
