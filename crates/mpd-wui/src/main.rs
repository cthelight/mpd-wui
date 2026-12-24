//! mpd-wui: single-binary MPD web UI.
//!
//! Wires the MPD client, the HTTP/WS API and the embedded frontend together
//! and serves them on one port.

use std::env;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, bail};
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use mpd_api::{AppState, router, spawn_cache_invalidation};
use mpd_client::{MpdClient, MpdConfig};
use mpd_web::WebConfig;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Container health probe (the Dockerfile's HEALTHCHECK). Handled before
    // any startup work: the probe must not depend on MPD, on config
    // validity beyond its own address, or on the logging setup — and it
    // must not interfere with the server's own concerns.
    if env::args().nth(1).as_deref() == Some("healthcheck") {
        return healthcheck().await;
    }

    let mpd_host = env::var("MPD_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let mpd_port: u16 = env::var("MPD_PORT")
        .unwrap_or_else(|_| "6600".into())
        .parse()
        .context("MPD_PORT must be a valid port")?;
    let mpd_password = match env::var("MPD_PASSWORD") {
        Ok(value) if !value.is_empty() => Some(value),
        _ => None,
    };

    let bind_addr: IpAddr = env::var("BIND_ADDR")
        .unwrap_or_else(|_| "0.0.0.0".into())
        .parse()
        .context("BIND_ADDR must be a valid IP address")?;
    let port: u16 = env::var("PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse()
        .context("PORT must be a valid port")?;
    let cache_ttl: u64 = env::var("CACHE_TTL")
        .unwrap_or_else(|_| "300".into())
        .parse()
        .context("CACHE_TTL must be a whole number of seconds")?;

    // Display name for the wordmark and tab title. Defaults to the MPD host
    // (no port) so the tab identifies which server is being controlled.
    let app_title = env::var("APP_TITLE").unwrap_or_else(|_| format!("MPD: {mpd_host}"));

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = MpdConfig::new(mpd_host.clone(), mpd_port, mpd_password);
    tracing::info!(mpd_host = %mpd_host, mpd_port, "connecting to MPD");
    let client = MpdClient::connect(config).await;
    let state = AppState::new(client, Duration::from_secs(cache_ttl));
    spawn_cache_invalidation(state.clone());

    // The API router and the static-frontend fallback carry different state,
    // so the fallback gets its own state and is merged in (only it has a
    // fallback, so the merged router keeps the static handler as its own).
    let web_config = WebConfig { title: app_title };
    let app = router(state).merge(Router::new().fallback(fallback).with_state(web_config));
    let addr = SocketAddr::from((bind_addr, port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "serving MPD web UI");

    // Graceful shutdown: stop accepting and let in-flight requests drain,
    // instead of dropping the server future (which kills them mid-request).
    // The drain is capped: open WebSocket connections never close on their
    // own, so an unbounded drain would only end in SIGKILL after the
    // container's grace period anyway.
    //
    // The cap arms when the shutdown signal arrives, not around the server
    // as a whole: a timeout wrapping `serve` itself would end a healthy
    // server's life SHUTDOWN_DRAIN after every start (it once did — the
    // process exited five seconds in, signal or not). The watchdog exits
    // outright when the cap expires: the remaining connections are being
    // abandoned anyway, and an exit call cannot be held up by connection
    // tasks that outlive the serve future.
    let shutdown = async {
        // A signal-setup failure is logged and the server runs without an
        // explicit shutdown path rather than killing the process at startup.
        if let Err(e) = shutdown_signal().await {
            tracing::error!(%e, "signal setup failed; running without graceful shutdown");
        }
        tracing::info!("shutdown signal received; draining in-flight requests");
        tokio::spawn(async {
            tokio::time::sleep(SHUTDOWN_DRAIN).await;
            tracing::warn!(
                "drain timed out after {SHUTDOWN_DRAIN:?}; closing remaining connections"
            );
            std::process::exit(0);
        });
    };
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    tracing::info!("stopped");

    Ok(())
}

/// How long in-flight requests may keep running after a shutdown signal.
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(5);

/// Resolves on SIGINT or SIGTERM.
///
/// `docker stop` sends SIGTERM (not SIGINT), so both must be handled for the
/// container to exit gracefully within its stop grace period instead of being
/// force-killed.
async fn shutdown_signal() -> anyhow::Result<()> {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .context("install SIGTERM handler")?;
        tokio::select! {
            _ = ctrl_c => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    ctrl_c.await.context("listen for SIGINT")?;
    Ok(())
}

/// Deadline for the health probe's single attempt. Docker's `--timeout` (5s)
/// is deliberately longer, so a wedged probe records this binary's own error
/// message in the health log instead of a bare Docker timeout.
const HEALTHCHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// The container's health probe (the Dockerfile `HEALTHCHECK` runs it).
///
/// A scratch image has no shell and no curl, so the binary carries its own
/// probe: a bare HTTP GET to `/api/health` over loopback with a hard
/// deadline, exiting 0 on a 2xx answer and 1 otherwise — Docker turns the
/// exit code into the container's health state. The probe is independent of
/// MPD (see the `/api/health` handler for why).
async fn healthcheck() -> anyhow::Result<()> {
    // Dial the loopback face of the configured bind address: 0.0.0.0 and ::
    // are bind-any addresses, not dial targets.
    let bind = env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0".into());
    let host = match bind.as_str() {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        other => other,
    };
    let port: u16 = env::var("PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse()
        .context("PORT must be a valid port")?;
    let addr = SocketAddr::from((
        host.parse::<IpAddr>()
            .context("BIND_ADDR must be a valid IP address")?,
        port,
    ));

    let response = tokio::time::timeout(HEALTHCHECK_TIMEOUT, async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .with_context(|| format!("healthcheck: cannot reach {addr}"))?;
        // Connection: close — the server answers and hangs up, so reading to
        // EOF collects the whole (tiny) response in one go. The byte cap is
        // only insurance against something else answering on the port.
        stream
            .write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut buf = Vec::new();
        stream.take(64 * 1024).read_to_end(&mut buf).await?;
        Ok::<_, anyhow::Error>(buf)
    })
    .await
    .with_context(|| {
        format!("healthcheck: no answer from {addr} within {HEALTHCHECK_TIMEOUT:?}")
    })??;

    let text = String::from_utf8_lossy(&response);
    let status = text.lines().next().unwrap_or_default();
    let code: Option<u16> = status
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok());
    match code {
        Some(c) if (200..300).contains(&c) => Ok(()),
        _ => bail!(
            "healthcheck failed: {addr} answered with {:?}",
            if text.is_empty() {
                "<no response>"
            } else {
                status
            }
        ),
    }
}

/// Static assets for the frontend; unknown `/api/` paths get a JSON 404
/// instead of the index.html fallback (the SPA would swallow them silently).
async fn fallback(State(config): State<WebConfig>, req: Request) -> Response {
    if req.uri().path().starts_with("/api/") {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"error":"not found"}"#,
        )
            .into_response();
    }
    mpd_web::static_handler(&config.title, req).await
}
