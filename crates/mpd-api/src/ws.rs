//! One-way WebSocket: server pushes player snapshots and database notices.

use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use serde_json::json;

use mpd_client::{MpdEvent, Snapshot};

use crate::AppState;

/// WebSocket keepalive. Proxies and NATs silently drop idle connections; a
/// periodic ping (the browser answers with a pong, which the recv branch
/// absorbs) keeps the link warm and surfaces dead peers — a failed ping send
/// ends the session and the frontend reconnects.
const WS_PING_INTERVAL: Duration = Duration::from_secs(30);

/// App-level liveness beat, sent on every ping tick alongside the protocol
/// ping. Browsers answer `Message::Ping` with a pong below JavaScript, so page
/// code never sees the ping — and a client whose TCP link died silently (phone
/// locked, network switch) gets no `close` event from it either, leaving the
/// socket object "open" forever. This text frame is the heartbeat the frontend
/// watchdog measures link freshness against.
const HEARTBEAT: &str = r#"{"type":"heartbeat"}"#;

pub async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let mut events = state.client.events();

    // Fetch a fresh snapshot for the initial message: the cached
    // `snapshot()` is stale between `changed:` events (e.g. `elapsed`
    // during playback), which made the first WS message revert the UI
    // to an older state right after a fresh `GET /status` painted it.
    let initial = state
        .client
        .fresh_snapshot()
        .await
        .unwrap_or_else(|_| state.client.snapshot());
    if let Some(message) = encode_snapshot(&initial) {
        if send(&mut socket, message).await.is_err() {
            return;
        }
    }

    let mut ping = tokio::time::interval(WS_PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await; // skip the interval's immediate first tick

    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(event) => {
                    if let Some(message) = encode_event(&event) {
                        if send(&mut socket, message).await.is_err() {
                            return;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | None => return,
                Some(Ok(Message::Ping(payload))) => {
                    if socket.send(Message::Pong(payload)).await.is_err() {
                        return;
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(_)) => return,
            },
            _ = ping.tick() => {
                if socket.send(Message::Ping(Bytes::new())).await.is_err() {
                    return;
                }
                if socket.send(Message::Text(HEARTBEAT.into())).await.is_err() {
                    return;
                }
            }
        }
    }
}

async fn send(socket: &mut WebSocket, value: serde_json::Value) -> Result<(), ()> {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .map_err(|_| ())
}

pub fn encode_snapshot(snapshot: &Snapshot) -> Option<serde_json::Value> {
    Some(json!({
        "type": "status",
        "snapshot": snapshot,
    }))
}

pub fn encode_event(event: &MpdEvent) -> Option<serde_json::Value> {
    match event {
        MpdEvent::Snapshot(snapshot) => Some(json!({
            "type": "status",
            "snapshot": **snapshot,
        })),
        MpdEvent::DatabaseChanged => Some(json!({ "type": "database-changed" })),
        MpdEvent::Disconnected => Some(json!({ "type": "disconnected" })),
        MpdEvent::Reconnected => Some(json!({ "type": "reconnected" })),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mpd_client::Status;

    #[test]
    fn heartbeat_is_typed_json() {
        // The frontend watchdog keys its liveness check off this exact shape;
        // a typo would silently strand clients on "stale" links.
        let value: serde_json::Value = serde_json::from_str(HEARTBEAT).expect("valid JSON");
        assert_eq!(value["type"], "heartbeat");
    }

    #[test]
    fn encodes_snapshot_events() {
        let snapshot = Snapshot {
            status: Status {
                state: mpd_client::PlayState::Play,
                ..Default::default()
            },
            song: None,
        };
        let value = encode_snapshot(&snapshot).expect("value");
        assert_eq!(value["type"], "status");
        assert_eq!(value["snapshot"]["status"]["state"], "play");

        let value = encode_event(&MpdEvent::Snapshot(Box::new(snapshot))).expect("value");
        assert_eq!(value["type"], "status");

        assert_eq!(
            encode_event(&MpdEvent::DatabaseChanged).unwrap()["type"],
            "database-changed"
        );
        assert_eq!(
            encode_event(&MpdEvent::Disconnected).unwrap()["type"],
            "disconnected"
        );
        assert_eq!(
            encode_event(&MpdEvent::Reconnected).unwrap()["type"],
            "reconnected"
        );
    }
}
