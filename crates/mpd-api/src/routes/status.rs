use axum::Json;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;

use mpd_client::{Capabilities, Snapshot, Song};

use crate::AppState;
use crate::error::ApiError;

pub async fn status(State(state): State<AppState>) -> Result<Json<Snapshot>, ApiError> {
    let status = state.client.status().await?;
    let song = state.client.currentsong().await?;
    Ok(Json(Snapshot { status, song }))
}

/// Liveness probe for orchestrators (the container `HEALTHCHECK` reaches it
/// through the binary's `healthcheck` subcommand).
///
/// Deliberately answers without touching MPD: an MPD outage self-heals (the
/// client reconnects with backoff) and restarting the UI would not fix it,
/// so the probe must only fail when the HTTP server itself is broken.
pub async fn health() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"status":"ok"}"#,
    )
}

pub async fn playlist(State(state): State<AppState>) -> Result<Json<Vec<Song>>, ApiError> {
    Ok(Json(state.client.playlist().await?))
}

pub async fn capabilities(State(state): State<AppState>) -> Result<Json<Capabilities>, ApiError> {
    Ok(Json(state.client.capabilities().await))
}
