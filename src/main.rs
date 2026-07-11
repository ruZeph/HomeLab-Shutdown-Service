use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    routing::{get, post},
    Router,
};
use governor::{Quota, RateLimiter};
use sha2::{Digest, Sha256};
use std::{num::NonZeroU32, process::Command, sync::Arc};
use subtle::ConstantTimeEq;
use tracing::{info, warn};

type Limiter = RateLimiter<
    governor::state::NotKeyed,
    governor::state::InMemoryState,
    governor::clock::DefaultClock,
>;

struct AppState {
    // We store the SHA-256 hash of the expected token, never the raw token.
    // Comparing fixed-size hashes (instead of raw strings) means the
    // comparison itself never leaks the token's length via early exit.
    expected_token_hash: [u8; 32],
    limiter: Limiter,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let token = std::env::var("SHUTDOWN_TOKEN")
        .expect("SHUTDOWN_TOKEN env var must be set (generate with: openssl rand -hex 32)");
    if token.len() < 32 {
        panic!("SHUTDOWN_TOKEN is too short; use at least 32 random hex chars (openssl rand -hex 32)");
    }
    let expected_token_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();

    // 5 requests per minute, hard ceiling, shared across all callers.
    let quota = Quota::per_minute(NonZeroU32::new(5).unwrap());
    let limiter = RateLimiter::direct(quota);

    let state = Arc::new(AppState {
        expected_token_hash,
        limiter,
    });

    let app = Router::new()
        .route("/health", get(health))
        .route("/api/v1/host/poweroff", post(shutdown))
        // Anything else, including GET on the shutdown path, falls through
        // to axum's default 404 handler — no route means no attack surface.
        .with_state(state);

    let addr = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8787".to_string());
    info!("ups-shutdown-svc listening on {addr}");

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("failed to bind {addr}: {e}"));
    axum::serve(listener, app).await.unwrap();
}

async fn health() -> &'static str {
    "ok"
}

async fn shutdown(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> (StatusCode, &'static str) {
    if state.limiter.check().is_err() {
        warn!("rate limit exceeded, request rejected");
        return (StatusCode::TOO_MANY_REQUESTS, "rate limited");
    }

    let provided = match headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        Some(t) => t,
        None => {
            warn!("request rejected: missing or malformed Authorization header");
            return (StatusCode::UNAUTHORIZED, "unauthorized");
        }
    };

    let provided_hash: [u8; 32] = Sha256::digest(provided.as_bytes()).into();

    // ct_eq compares fixed-length 32-byte arrays, so there's no length
    // side-channel regardless of what the caller sent.
    let matches: bool = provided_hash.ct_eq(&state.expected_token_hash).into();
    if !matches {
        warn!("request rejected: invalid token");
        return (StatusCode::UNAUTHORIZED, "unauthorized");
    }

    info!("valid shutdown request authenticated, stopping containers before poweroff");

    if let Err(e) = stop_all_docker_containers() {
        warn!("docker stop phase failed, aborting poweroff: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "failed to stop containers");
    }

    info!("docker stop phase completed, invoking systemctl poweroff");

    // This process must run as an unprivileged user with sudoers rules
    // scoped to only the commands it needs.
    match Command::new("sudo")
        .args(["/usr/bin/systemctl", "poweroff"])
        .status()
    {
        Ok(status) if status.success() => (StatusCode::ACCEPTED, "shutting down"),
        Ok(status) => {
            warn!("systemctl exited with non-zero status: {status}");
            (StatusCode::INTERNAL_SERVER_ERROR, "shutdown command failed")
        }
        Err(e) => {
            warn!("failed to invoke shutdown command: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "shutdown command failed")
        }
    }
}

fn stop_all_docker_containers() -> Result<(), String> {
    let ps_output = Command::new("sudo")
        .args(["/usr/bin/docker", "ps", "-q"])
        .output()
        .map_err(|e| format!("failed to invoke docker ps: {e}"))?;

    if !ps_output.status.success() {
        let stderr = String::from_utf8_lossy(&ps_output.stderr);
        return Err(format!("docker ps exited non-zero: {stderr}"));
    }

    let stdout = String::from_utf8_lossy(&ps_output.stdout);
    let ids: Vec<&str> = stdout.lines().filter(|s| !s.trim().is_empty()).collect();

    if ids.is_empty() {
        info!("no running docker containers found");
        return Ok(());
    }

    info!("stopping {} running docker container(s)", ids.len());

    let mut stop_cmd = Command::new("sudo");
    stop_cmd.args(["/usr/bin/docker", "stop"]);
    stop_cmd.args(&ids);

    let stop_status = stop_cmd
        .status()
        .map_err(|e| format!("failed to invoke docker stop: {e}"))?;

    if stop_status.success() {
        Ok(())
    } else {
        Err(format!("docker stop exited with status: {stop_status}"))
    }
}
