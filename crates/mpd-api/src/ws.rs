//! One-way WebSocket: server pushes player snapshots and database notices.

use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use serde_json::json;

use mpd_client::{MpdEvent, Snapshot};

use crate::AppState;

/// WebSocket keepalive / liveness tick. Proxies and NATs silently drop idle
/// connections; a periodic ping keeps the link warm. Each tick also sends
/// the app-level [`HEARTBEAT`] and counts as an unanswered probe until a
/// pong arrives (see [`MAX_MISSED_PONGS`]). A field on [`crate::AppState`]
/// so tests can shorten the tick; production uses this default.
pub(crate) const WS_PING_INTERVAL: Duration = Duration::from_secs(30);

/// How many consecutive unanswered ticks a peer may accumulate before the
/// handler reclaims itself.
///
/// When a client dies silently (the scenario the heartbeat exists for), the
/// server learns of it only through TCP: ping/heartbeat writes succeed into
/// the kernel buffer, and retransmissions fail only after the default
/// `tcp_retries2` timeout — ~15 minutes, pinning a handler task and its
/// broadcast receiver the whole time. Browsers answer protocol pings with
/// pongs below JavaScript, and RFC 6455 obliges any conforming endpoint to
/// do so; this channel is one-way (server→client), so a pong is the only
/// traffic expected from the client. Three consecutive silent ticks
/// (~90 s at the default interval) therefore mean the peer is gone or
/// unreachable, and closing it reclaims the handler ~10x faster than TCP.
///
/// This complements — does not replace — the client-side watchdog: a peer
/// whose *downlink* died but whose uplink still works keeps ponging, so the
/// handler stays; the client replaces its own socket once heartbeats go
/// stale.
const MAX_MISSED_PONGS: u32 = 3;

/// App-level liveness beat, sent on every ping tick alongside the protocol
/// ping. Browsers answer `Message::Ping` with a pong below JavaScript, so page
/// code never sees the ping — and a client whose TCP link died silently (phone
/// locked, network switch) gets no `close` event from it either, leaving the
/// socket object "open" forever. This text frame is the heartbeat the frontend
/// watchdog measures link freshness against (see `HEARTBEAT_TIMEOUT_MS` in
/// `web/js/app.js`).
const HEARTBEAT: &str = r#"{"type":"heartbeat"}"#;

/// Deadline for the first snapshot a new connection receives. `fresh_snapshot`
/// runs two MPD commands and each may take the full command timeout (60s) on a
/// wedged server — and the heartbeat loop only starts after this fetch, so an
/// unbounded one would leave new clients on a blank, heartbeat-less connection
/// for up to a minute. The cached snapshot may be stale, but it beats nothing:
/// the loop delivers a fresh one on the next MPD event.
const FIRST_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);

/// Deadline for a single frame write. A browser that stopped reading (a
/// suspended client whose TCP is still up) applies backpressure, and without
/// this a `send` blocks forever, pinning the handler task and its broadcast
/// receiver. Thirty seconds is generous for any healthy client.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let mut events = state.client.events();

    // Fetch a fresh snapshot for the initial message: the cached
    // `snapshot()` is stale between `changed:` events (e.g. `elapsed`
    // during playback), which made the first WS message revert the UI
    // to an older state right after a fresh `GET /status` painted it.
    // Bounded by `FIRST_SNAPSHOT_TIMEOUT`: a wedged MPD must not leave the
    // new connection blank (and heartbeat-less) for up to a minute. On
    // failure, fall back to the cached snapshot only if one exists — with
    // MPD never having served (down since startup) there is nothing honest
    // to push, and the loop delivers a fresh snapshot on the first MPD
    // event anyway.
    let initial =
        match tokio::time::timeout(FIRST_SNAPSHOT_TIMEOUT, state.client.fresh_snapshot()).await {
            Ok(Ok(snapshot)) => Some(snapshot),
            Ok(Err(_)) | Err(_) => state.client.snapshot(),
        };
    if let Some(message) = initial.and_then(|s| encode_snapshot(&s)) {
        if send(&mut socket, message).await.is_err() {
            return;
        }
    }

    let mut ping = tokio::time::interval(state.ws_ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await; // skip the interval's immediate first tick

    // Consecutive liveness ticks without a pong from the peer; see
    // `MAX_MISSED_PONGS` for why a silent peer is reclaimed rather than
    // left to the kernel's ~15-minute retransmit timeout.
    let mut missed_pongs = 0u32;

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
                    if send_frame(&mut socket, Message::Pong(payload)).await.is_err() {
                        return;
                    }
                }
                // A pong proves the peer's link is alive in both directions:
                // clear the reclamation budget.
                Some(Ok(Message::Pong(_))) => {
                    missed_pongs = 0;
                }
                Some(Ok(_)) => {}
                Some(Err(_)) => return,
            },
            _ = ping.tick() => {
                missed_pongs += 1;
                if missed_pongs >= MAX_MISSED_PONGS {
                    return;
                }
                if send_frame(&mut socket, Message::Ping(Bytes::new())).await.is_err() {
                    return;
                }
                if send_frame(&mut socket, Message::Text(HEARTBEAT.into())).await.is_err() {
                    return;
                }
            }
        }
    }
}

async fn send(socket: &mut WebSocket, value: serde_json::Value) -> Result<(), ()> {
    send_frame(socket, Message::Text(value.to_string().into())).await
}

/// Send one frame under [`SEND_TIMEOUT`]; a timeout (or write error) ends the
/// session — the client reconnects — rather than pinning the task on a
/// stalled peer.
async fn send_frame(socket: &mut WebSocket, frame: Message) -> Result<(), ()> {
    tokio::time::timeout(SEND_TIMEOUT, socket.send(frame))
        .await
        .map_err(|_| ())?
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
