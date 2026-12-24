//! Async MPD client: a serialized command connection, an idle connection that
//! pushes events, and ephemeral connections for binary album-art reads.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{RwLock, broadcast, mpsc, oneshot, watch};

use crate::protocol::{
    Response, build_search_filters, list_command, parse_art, parse_currentsong, parse_list,
    parse_lsinfo, parse_outputs, parse_partitions, parse_song_list, parse_stats, parse_status,
    parse_text, quote_arg, sniff_mime,
};
use crate::types::{AudioOutput, Browse, Capabilities, DbStats, MpdEvent, Snapshot, Song, Status};

/// Upper bound for the accumulated bytes of one album-art fetch. Real
/// embedded cover art is far below this; the cap exists so a buggy or hostile
/// server cannot exhaust memory through the art path.
const ART_MAX_BYTES: usize = 32 * 1024 * 1024;

/// TCP connect deadline for the ephemeral art connection: establishing a
/// connection should be fast, while the (longer) command timeout covers the
/// I/O that follows.
const ART_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// `binary:` payload cap for the command connection. No command returns
/// binary data on it (album art uses the ephemeral connection), so anything
/// at or beyond this size is a malformed or hostile response.
const COMMAND_MAX_BINARY: usize = 1024 * 1024;

/// Connection settings for an MPD server.
#[derive(Debug, Clone)]
pub struct MpdConfig {
    pub host: String,
    pub port: u16,
    pub password: Option<String>,
    /// How often the command connection sends a `noop`. MPD closes any
    /// connection that sends no data within `connection_timeout` (default
    /// 60s) unless the client is awaiting `idle`; the command connection
    /// never idles, so without a keepalive MPD reaps it after every
    /// quiet period.
    pub keepalive: Duration,
    /// How long a command may wait for its reply before it is considered
    /// hung. A wedged MPD (e.g. stuck in a long database scan) must not
    /// leave the user's request pending forever.
    pub command_timeout: Duration,
    /// Deadline for each step of establishing a persistent connection: TCP
    /// connect, MPD greeting and password handshake. A server that accepts
    /// but never answers — MPD is single-threaded, and a wedged event loop
    /// still lets the kernel complete TCP handshakes — must not wedge the
    /// reconnect loops on a read that never completes.
    pub establish_timeout: Duration,
}

impl MpdConfig {
    pub fn new(host: impl Into<String>, port: u16, password: Option<String>) -> Self {
        Self {
            host: host.into(),
            port,
            password,
            keepalive: Duration::from_secs(30),
            command_timeout: Duration::from_secs(60),
            establish_timeout: Duration::from_secs(10),
        }
    }
}

/// A single request routed through the serialized command connection.
struct Request {
    /// The exact protocol command text to write (always a single line).
    /// A trailing newline is appended by the sender.
    cmd: String,
    reply: oneshot::Sender<Result<String, String>>,
}

/// A user-supplied value that cannot be represented on the protocol wire.
///
/// Callers distinguish this from a server failure: it is a *client* error
/// (the value should never have been sent), which `mpd-api` maps to HTTP 400
/// instead of 502.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidArgument {
    pub message: String,
}

impl std::fmt::Display for InvalidArgument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for InvalidArgument {}

/// Reject values that would corrupt the line-based MPD protocol.
///
/// [`quote_arg`] escapes `\\` and `\"` — the only escapes the protocol
/// defines — but a raw `\n` or `\r` inside an argument terminates the command
/// line and injects a second one. Newlines are legal in Linux filenames (and
/// can arrive in any query parameter), so every user-supplied string is
/// checked here, at the chokepoint where protocol lines are built, instead of
/// being silently mangled onto the wire.
fn ensure_protocol_safe(value: &str) -> anyhow::Result<()> {
    if value.contains(['\n', '\r']) {
        return Err(anyhow::Error::new(InvalidArgument {
            message: "value contains a newline, which the MPD protocol cannot represent".into(),
        }));
    }
    Ok(())
}

/// TCP keepalive probe schedule for MPD connections.
///
/// Both persistent connections are silent for long stretches between
/// exchanges (the idle one indefinitely), so a silently partitioned peer —
/// host suspend, router/NAT blackhole, a remote MPD vanishing — produces no
/// retransmissions that could fail: reads block forever and the reconnect
/// loops never run. Kernel keepalive probes turn that silence into a socket
/// error within ~`IDLE + RETRIES * INTERVAL` seconds. Linux defaults (first
/// probe after two hours, then 9 probes at 75s) are far too slow here.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const KEEPALIVE_RETRIES: u32 = 3;

/// Enable aggressive TCP keepalive on a freshly connected MPD stream.
///
/// tokio exposes no keepalive API, so the stream takes a short round trip
/// through std and socket2 to set the options; the raw fd — and its
/// nonblocking flag, which tokio requires — survives the trip. Failure here
/// is fatal to the connection: callers treat it like a connect error and
/// retry, rather than serving on a link they cannot vouch for.
fn with_keepalive(stream: TcpStream) -> tokio::io::Result<TcpStream> {
    let params = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL)
        .with_retries(KEEPALIVE_RETRIES);
    let std_stream = stream.into_std()?;
    let socket = socket2::Socket::from(std_stream);
    socket.set_keepalive(true)?;
    socket.set_tcp_keepalive(&params)?;
    let std_stream = std::net::TcpStream::from(socket);
    std_stream.set_nonblocking(true)?;
    TcpStream::from_std(std_stream)
}

/// Handle to a running MPD client. Cheap to clone the pieces out of; the
/// background tasks live for the process lifetime.
#[derive(Clone)]
pub struct MpdClient {
    config: MpdConfig,
    cmd_tx: mpsc::Sender<Request>,
    /// The last real snapshot, or `None` until the server has served one —
    /// a `Snapshot::default()` seed would be indistinguishable from a real
    /// "stopped, volume 0" state and could be pushed to clients as fact.
    snap_rx: watch::Receiver<Option<Snapshot>>,
    events: broadcast::Sender<MpdEvent>,
    caps: Arc<RwLock<Capabilities>>,
}

impl MpdClient {
    /// Connect and spawn the command + idle background tasks.
    pub async fn connect(config: MpdConfig) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        let (snap_tx, snap_rx) = watch::channel(None);
        let events = broadcast::channel(128).0;
        let caps = Arc::new(RwLock::new(Capabilities::default()));

        let c1 = config.clone();
        let e1 = events.clone();
        let s1 = snap_tx.clone();
        let caps1 = caps.clone();
        tokio::spawn(command_loop(c1, cmd_rx, e1, s1, caps1));

        let c2 = config.clone();
        let e2 = events.clone();
        let s2 = snap_tx.clone();
        tokio::spawn(idle_loop(c2, cmd_tx.clone(), e2, s2));

        Self {
            config,
            cmd_tx,
            snap_rx,
            events,
            caps,
        }
    }

    // -- low-level ----------------------------------------------------------

    async fn send_raw(&self, command: &str) -> anyhow::Result<String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Request {
                cmd: command.to_string(),
                reply: tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("mpd command channel closed"))?;
        match tokio::time::timeout(self.config.command_timeout, rx).await {
            Ok(reply) => reply
                .map_err(|_| anyhow::anyhow!("mpd command dropped"))
                .and_then(|r| r.map_err(|e| anyhow::anyhow!(e))),
            Err(_) => Err(anyhow::anyhow!(
                "mpd command timed out after {:?}",
                self.config.command_timeout
            )),
        }
    }

    async fn cmd(&self, command: &str) -> anyhow::Result<Response> {
        tracing::debug!(command = %command, "mpd ->");
        let raw = self.send_raw(command).await?;
        let resp = parse_text(&raw);
        if let Some(ack) = &resp.ack {
            tracing::error!(command = %command, ack = %ack, "mpd command failed");
        }
        resp.check().map_err(|a| anyhow::anyhow!("{a}"))?;
        Ok(resp)
    }

    // -- queries ------------------------------------------------------------

    pub async fn status(&self) -> anyhow::Result<Status> {
        Ok(parse_status(&self.cmd("status").await?))
    }

    pub async fn stats(&self) -> anyhow::Result<DbStats> {
        Ok(parse_stats(&self.cmd("stats").await?))
    }

    /// Ask the server to update its database, optionally limited to a directory.
    ///
    /// Returns the `updating_db` id reported by the server; while the server is
    /// updating, [`Self::status`] reports `updating == true`.
    pub async fn update(&self, path: Option<&str>) -> anyhow::Result<u32> {
        let cmd = match path {
            Some(p) => {
                ensure_protocol_safe(p)?;
                format!("update {}", quote_arg(p))
            }
            None => "update".to_string(),
        };
        let resp = self.cmd(&cmd).await?;
        Ok(resp
            .get("updating_db")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }

    /// Ask the server to rescan its database, re-parsing metadata (MPD ≥ 0.22).
    ///
    /// Returns the `scanning_db` id reported by the server.
    pub async fn rescan(&self, path: Option<&str>) -> anyhow::Result<u32> {
        let cmd = match path {
            Some(p) => {
                ensure_protocol_safe(p)?;
                format!("rescan {}", quote_arg(p))
            }
            None => "rescan".to_string(),
        };
        let resp = self.cmd(&cmd).await?;
        Ok(resp
            .get("scanning_db")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }

    pub async fn currentsong(&self) -> anyhow::Result<Option<Song>> {
        Ok(parse_currentsong(&self.cmd("currentsong").await?))
    }

    /// The full playlist. MPD's ranged `playlistinfo start [end]` form is
    /// rejected by some builds (e.g. 0.23.5 answers
    /// `too many arguments for "playlistinfo"`), so the range is never sent.
    pub async fn playlist(&self) -> anyhow::Result<Vec<Song>> {
        Ok(parse_song_list(&self.cmd("playlistinfo").await?))
    }

    pub async fn lsinfo(&self, path: &str) -> anyhow::Result<Browse> {
        ensure_protocol_safe(path)?;
        let cmd = format!("lsinfo {}", quote_arg(path));
        Ok(parse_lsinfo(&self.cmd(&cmd).await?))
    }

    /// `list type [filter]` → values for `type`, optionally scoped by
    /// artist/album-artist. The scopes ride as a filter expression rather than
    /// the legacy positional arguments — see [`list_command`] for why.
    pub async fn list(
        &self,
        tag: &str,
        artist: Option<&str>,
        albumartist: Option<&str>,
    ) -> anyhow::Result<Vec<String>> {
        // `tag` lands unquoted in command position; the scope values are
        // quoted inside the filter, but none of them may carry a
        // protocol-breaking newline.
        ensure_protocol_safe(tag)?;
        if let Some(a) = artist {
            ensure_protocol_safe(a)?;
        }
        if let Some(aa) = albumartist {
            ensure_protocol_safe(aa)?;
        }
        let resp = self.cmd(&list_command(tag, artist, albumartist)).await?;
        Ok(parse_list(&resp, tag))
    }

    /// Dump the entire music database — every song with its full metadata — in
    /// a single round-trip, for local (in-process) search.
    ///
    /// MPD's filter grammar cannot express "match any tag" (there is no `OR`),
    /// so broad search is done by pulling the whole library and filtering in
    /// this process. `(File contains '')` matches every song.
    pub async fn library(&self) -> anyhow::Result<Vec<Song>> {
        let filters = "(File contains '')";
        let cmd = format!("search {}", quote_arg(filters));
        Ok(parse_song_list(&self.cmd(&cmd).await?))
    }

    pub async fn count(&self, pairs: &[(&str, &str)], op: &str) -> anyhow::Result<(u32, u32)> {
        for (tag, value) in pairs {
            ensure_protocol_safe(tag)?;
            ensure_protocol_safe(value)?;
        }
        let filters = build_search_filters(pairs, op);
        if filters.is_empty() {
            return Ok((0, 0));
        }
        let cmd = format!("count {}", quote_arg(&filters));
        let resp = self.cmd(&cmd).await?;
        let songs = resp.get("songs").and_then(|v| v.parse().ok()).unwrap_or(0);
        let playtime = resp
            .get("playtime")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        Ok((songs, playtime))
    }

    /// Number of songs currently in the playlist.
    ///
    /// Read from `status` (`playlistlength`), not `count playlist`: modern MPD's
    /// `count` only accepts a filter expression, so the bare `playlist` argument
    /// is rejected with "Incorrect number of filter arguments".
    pub async fn playlist_count(&self) -> anyhow::Result<u32> {
        Ok(self.status().await?.songs)
    }

    /// All audio outputs of the *current* partition (`outputs`).
    ///
    /// MPD only lists the outputs of the partition this client is connected
    /// to, and the ids may change between MPD executions — always re-fetch
    /// before acting on an id.
    pub async fn outputs(&self) -> anyhow::Result<Vec<AudioOutput>> {
        Ok(parse_outputs(&self.cmd("outputs").await?))
    }

    /// Enable or disable an audio output by id.
    ///
    /// `enableoutput`/`disableoutput` require admin permission for the
    /// connected MPD user; a permission-less user gets an ACK error.
    pub async fn set_output(&self, id: u32, enabled: bool) -> anyhow::Result<()> {
        let cmd = if enabled {
            format!("enableoutput {id}")
        } else {
            format!("disableoutput {id}")
        };
        self.cmd(&cmd).await.map(|_| ())
    }

    /// All partition names (`listpartitions`, MPD ≥ 0.21).
    pub async fn list_partitions(&self) -> anyhow::Result<Vec<String>> {
        Ok(parse_partitions(&self.cmd("listpartitions").await?))
    }

    /// Switch this client to another partition (`partition NAME`).
    ///
    /// The partition is per-connection: switching moves this client's whole
    /// view (queue, player, outputs) to the named partition and errors when
    /// the partition does not exist.
    pub async fn set_partition(&self, name: &str) -> anyhow::Result<()> {
        ensure_protocol_safe(name)?;
        self.cmd(&format!("partition {}", quote_arg(name)))
            .await
            .map(|_| ())
    }

    // -- playback -----------------------------------------------------------

    pub async fn play(&self, pos: Option<u32>) -> anyhow::Result<()> {
        match pos {
            Some(p) => self.cmd(&format!("play {p}")).await,
            None => self.cmd("play").await,
        }
        .map(|_| ())
    }

    /// Play the track with the given (stable) playlist id. Unlike
    /// `play <pos>` this is immune to concurrent queue changes.
    pub async fn play_id(&self, id: u32) -> anyhow::Result<()> {
        self.cmd(&format!("playid {id}")).await.map(|_| ())
    }

    pub async fn pause(&self, state: Option<bool>) -> anyhow::Result<()> {
        let cmd = match state {
            Some(true) => "pause 1",
            Some(false) => "pause 0",
            None => "pause",
        };
        self.cmd(cmd).await.map(|_| ())
    }

    pub async fn stop(&self) -> anyhow::Result<()> {
        self.cmd("stop").await.map(|_| ())
    }

    pub async fn next(&self) -> anyhow::Result<()> {
        self.cmd("next").await.map(|_| ())
    }

    pub async fn previous(&self) -> anyhow::Result<()> {
        self.cmd("previous").await.map(|_| ())
    }

    pub async fn seek(&self, time: f32) -> anyhow::Result<()> {
        // `inf`/`NaN` would format onto the command line and be rejected by
        // MPD as a generic error; a request carrying them is a client error.
        // Negative values stay legal: the protocol defines them as a seek
        // relative to the current position (`seekcur -5`).
        if !time.is_finite() {
            return Err(anyhow::Error::new(InvalidArgument {
                message: "seek time must be a finite number".into(),
            }));
        }
        self.cmd(&format!("seekcur {time}")).await.map(|_| ())
    }

    pub async fn set_volume(&self, vol: u32) -> anyhow::Result<()> {
        self.cmd(&format!("setvol {vol}")).await.map(|_| ())
    }

    pub async fn set_options(
        &self,
        random: Option<bool>,
        repeat: Option<bool>,
        single: Option<bool>,
        consume: Option<bool>,
    ) -> anyhow::Result<()> {
        // Sent as individual commands: `command_list_*` was removed in
        // MPD 0.22, and a desynchronized reply stream corrupts the
        // cached snapshot (e.g. "Nothing playing" while a song plays).
        if let Some(v) = random {
            self.cmd(&format!("random {}", u32::from(v))).await?;
        }
        if let Some(v) = repeat {
            self.cmd(&format!("repeat {}", u32::from(v))).await?;
        }
        if let Some(v) = single {
            self.cmd(&format!("single {}", u32::from(v))).await?;
        }
        if let Some(v) = consume {
            self.cmd(&format!("consume {}", u32::from(v))).await?;
        }
        Ok(())
    }

    // -- queue --------------------------------------------------------------

    pub async fn add(&self, file: &str) -> anyhow::Result<()> {
        ensure_protocol_safe(file)?;
        self.cmd(&format!("add {}", quote_arg(file)))
            .await
            .map(|_| ())
    }

    pub async fn searchadd(&self, pairs: &[(&str, &str)], op: &str) -> anyhow::Result<()> {
        for (tag, value) in pairs {
            ensure_protocol_safe(tag)?;
            ensure_protocol_safe(value)?;
        }
        let filters = build_search_filters(pairs, op);
        if filters.is_empty() {
            return Ok(());
        }
        self.cmd(&format!("searchadd {}", quote_arg(&filters)))
            .await
            .map(|_| ())
    }

    pub async fn clear(&self) -> anyhow::Result<()> {
        self.cmd("clear").await.map(|_| ())
    }

    /// Remove the songs at positions `start..end` (end exclusive, per MPD's
    /// `delete start:end`) from the playlist. MPD clamps `end` to the
    /// playlist length; `start` beyond the length is an error.
    ///
    /// Position-based (`delete`) rather than id-based (`clearid`): callers
    /// remove a contiguous run of positions (the old prefix or the just
    /// appended suffix), and `delete` is supported by far more MPD builds
    /// than the id-based `clearid`, which some servers reject as unknown.
    pub async fn delete_range(&self, start: u32, end: u32) -> anyhow::Result<()> {
        self.cmd(&format!("delete {start}:{end}")).await.map(|_| ())
    }

    pub async fn delete_ids(&self, ids: &[u32]) -> anyhow::Result<()> {
        // Individual `deleteid` commands: `command_list_*` was removed in
        // MPD 0.22 (see `set_options`).
        for id in ids {
            self.cmd(&format!("deleteid {id}")).await?;
        }
        Ok(())
    }

    pub async fn move_id(&self, id: u32, to: u32) -> anyhow::Result<()> {
        self.cmd(&format!("moveid {id} {to}")).await.map(|_| ())
    }

    /// Move the songs at positions `start..end` (end exclusive, per MPD's
    /// `move start:end pos`) so the block's first song lands at `pos`.
    /// An empty range is a no-op; out-of-range indices are rejected.
    /// Used to place freshly appended songs after the current one without
    /// needing their ids.
    pub async fn move_range(&self, start: u32, end: u32, pos: u32) -> anyhow::Result<()> {
        self.cmd(&format!("move {start}:{end} {pos}"))
            .await
            .map(|_| ())
    }

    pub async fn shuffle(&self) -> anyhow::Result<()> {
        self.cmd("shuffle").await.map(|_| ())
    }

    // -- album art (ephemeral connection) -----------------------------------

    /// Fetch album art for a song: embedded picture (`readpicture`) first, then
    /// folder cover (`albumart`). Returns `(bytes, mime)` or None if absent.
    pub async fn read_picture(&self, uri: &str) -> Option<(Vec<u8>, String)> {
        // The HTTP route rejects newline-bearing uris earlier (with a 400);
        // this guard keeps every other caller from putting one on the wire.
        ensure_protocol_safe(uri).ok()?;
        if let Some(a) = self.read_art("readpicture", uri).await {
            return Some(a);
        }
        self.read_art("albumart", uri).await
    }

    async fn read_art(&self, kind: &str, uri: &str) -> Option<(Vec<u8>, String)> {
        // Every step on this ephemeral connection is bounded: a server that
        // accepts and then stalls must not wedge the caller (an HTTP request
        // handler) forever, and a server that streams unbounded data must not
        // exhaust memory. Any timeout, I/O error or oversize refusal collapses
        // into `None` — the same verdict as "no art".
        let stream = tokio::time::timeout(
            ART_CONNECT_TIMEOUT,
            TcpStream::connect((self.config.host.as_str(), self.config.port)),
        )
        .await
        .ok()?
        .ok()?;
        let _ = stream.set_nodelay(true);
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);

        let mut greeting = String::new();
        within(self.config.command_timeout, reader.read_line(&mut greeting)).await?;
        if let Some(pw) = &self.config.password {
            let line = format!("password {}\n", quote_arg(pw));
            within(self.config.command_timeout, w.write_all(line.as_bytes())).await?;
            within(self.config.command_timeout, w.flush()).await?;
            let mut resp = String::new();
            within(self.config.command_timeout, reader.read_line(&mut resp)).await?;
            if !resp.trim().starts_with("OK") {
                return None;
            }
        }

        let mut data: Vec<u8> = Vec::new();
        let mut offset: u32 = 0;
        let mut declared: Option<String> = None;
        loop {
            let cmd = format!("{kind} {} {offset}", quote_arg(uri));
            within(self.config.command_timeout, w.write_all(cmd.as_bytes())).await?;
            within(self.config.command_timeout, w.write_all(b"\n")).await?;
            within(self.config.command_timeout, w.flush()).await?;
            // A single chunk may not push the total past the cap.
            let remaining = ART_MAX_BYTES.saturating_sub(data.len());
            let raw = within(
                self.config.command_timeout,
                read_response(&mut reader, remaining),
            )
            .await?;
            let art = parse_art(&raw)?;
            if art.data.is_empty() {
                return None;
            }
            // Refuse a transfer whose declared total exceeds the cap before
            // accumulating it.
            if art.total as usize > ART_MAX_BYTES {
                return None;
            }
            if declared.is_none() {
                declared = art.mime;
            }
            data.extend_from_slice(&art.data);
            if data.len() > ART_MAX_BYTES {
                return None;
            }
            offset += art.data.len() as u32;
            if art.total == 0 || data.len() as u32 >= art.total {
                break;
            }
        }
        let mime = declared.unwrap_or_else(|| art_mime(&data));
        Some((data, mime))
    }

    // -- observers ----------------------------------------------------------

    /// The last snapshot the server served, or `None` when it never has
    /// (MPD unreachable since startup). Stale between `changed:` events —
    /// see [`Self::fresh_snapshot`] for a live read.
    pub fn snapshot(&self) -> Option<Snapshot> {
        self.snap_rx.borrow().clone()
    }

    /// A fresh snapshot fetched over the command connection, as opposed to
    /// `snapshot()` which returns the last cached value (stale between
    /// `changed:` events, e.g. `elapsed` during continuous playback).
    pub async fn fresh_snapshot(&self) -> anyhow::Result<Snapshot> {
        let status = self.status().await?;
        let song = self.currentsong().await?;
        Ok(Snapshot { status, song })
    }

    /// Fetch a fresh snapshot and broadcast it to event subscribers.
    ///
    /// MPD only delivers `changed:` idle notifications to an idle connection
    /// that is awaiting an `idle` response at the moment the change happens.
    /// The idle connection is not idle while it fetches the snapshot for a
    /// previous change, so a change made in that window is never announced
    /// (and the earlier, stale snapshot may even overwrite the UI afterwards).
    /// Mutating commands therefore push their own post-command snapshot so
    /// subscribers (the WebSocket) always observe the new state.
    pub async fn refresh(&self) -> anyhow::Result<()> {
        let snapshot = self.fresh_snapshot().await?;
        let _ = self.events.send(MpdEvent::Snapshot(Box::new(snapshot)));
        Ok(())
    }

    pub fn events(&self) -> broadcast::Receiver<MpdEvent> {
        self.events.subscribe()
    }

    pub async fn capabilities(&self) -> Capabilities {
        let caps = self.caps.read().await.clone();
        if !caps.commands.is_empty() {
            return caps;
        }
        // Force the serialized command connection to complete its startup
        // handshake (which fetches `commands`) before reading again.
        let _ = self.cmd("noop").await;
        self.caps.read().await.clone()
    }
}

fn art_mime(data: &[u8]) -> String {
    sniff_mime(data)
}

// ---------------------------------------------------------------------------
// Command connection
// ---------------------------------------------------------------------------

enum SessionOutcome {
    Closed,
    /// The connection ended. `established` is true when the session had
    /// completed its handshake: that is a transient drop (retry quickly),
    /// whereas a never-established session means MPD is down (back off).
    Lost {
        error: String,
        established: bool,
    },
}

async fn command_loop(
    config: MpdConfig,
    mut rx: mpsc::Receiver<Request>,
    events: broadcast::Sender<MpdEvent>,
    snap: watch::Sender<Option<Snapshot>>,
    caps: Arc<RwLock<Capabilities>>,
) {
    let mut backoff = Duration::from_millis(250);
    loop {
        match run_command_session(&config, &mut rx, &events, &snap, &caps).await {
            SessionOutcome::Closed => return,
            SessionOutcome::Lost { error, established } => {
                tracing::warn!(
                    error = %error,
                    established,
                    "mpd command connection lost; reconnecting"
                );
                let _ = events.send(MpdEvent::Disconnected);
                if established {
                    // The session was serving commands; a quick retry is the
                    // right response, not an escalating backoff. Reset the
                    // escalation too (the idle loop resets on `Served` the
                    // same way): otherwise a later outage — after hours of
                    // healthy service — would start from the cap an earlier
                    // outage escalated it to, not from the baseline.
                    backoff = Duration::from_millis(250);
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
        }
    }
}

async fn run_command_session(
    config: &MpdConfig,
    rx: &mut mpsc::Receiver<Request>,
    events: &broadcast::Sender<MpdEvent>,
    snap: &watch::Sender<Option<Snapshot>>,
    caps: &Arc<RwLock<Capabilities>>,
) -> SessionOutcome {
    // False until the handshake succeeds; see `SessionOutcome::Lost`.
    let mut established = false;
    // Every establishment step is bounded (see `MpdConfig::establish_timeout`):
    // a server that accepts but never answers must not wedge the reconnect
    // loop on a read that never completes.
    let stream = match tokio::time::timeout(
        config.establish_timeout,
        TcpStream::connect((config.host.as_str(), config.port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return SessionOutcome::Lost {
                error: e.to_string(),
                established,
            };
        }
        Err(_) => {
            return SessionOutcome::Lost {
                error: format!("connect timed out after {:?}", config.establish_timeout),
                established,
            };
        }
    };
    let stream = match with_keepalive(stream) {
        Ok(s) => s,
        Err(e) => {
            return SessionOutcome::Lost {
                error: e.to_string(),
                established,
            };
        }
    };
    let _ = stream.set_nodelay(true);
    let (r, w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut writer = w;

    // `Ok(0)` is EOF, not a greeting: an empty one must fail the session
    // rather than continue with a version-less "OK MPD". The line must also
    // start with `OK`, as the idle session requires: any other first line
    // means the peer is not speaking MPD, and treating it as a server would
    // mark the session established, swallow the priming failures below, and
    // retry in a tight loop against an endpoint that will never serve.
    let mut greeting = String::new();
    match tokio::time::timeout(config.establish_timeout, reader.read_line(&mut greeting)).await {
        Ok(Ok(n)) if n > 0 && greeting.trim().starts_with("OK") => {}
        Ok(Ok(_)) => {
            return SessionOutcome::Lost {
                error: format!("greeting is not an MPD greeting: {:?}", greeting.trim()),
                established,
            };
        }
        _ => {
            return SessionOutcome::Lost {
                error: "no greeting".into(),
                established,
            };
        }
    }
    let version = greeting.split_whitespace().last().unwrap_or("").to_string();

    if let Some(pw) = &config.password {
        let line = format!("password {}\n", quote_arg(pw));
        if within(config.establish_timeout, writer.write_all(line.as_bytes()))
            .await
            .is_none()
        {
            return SessionOutcome::Lost {
                error: "write password".into(),
                established,
            };
        }
        if within(config.establish_timeout, writer.flush())
            .await
            .is_none()
        {
            return SessionOutcome::Lost {
                error: "flush".into(),
                established,
            };
        }
        let mut resp = String::new();
        match tokio::time::timeout(config.establish_timeout, reader.read_line(&mut resp)).await {
            Ok(Ok(n)) if n > 0 => {}
            _ => {
                return SessionOutcome::Lost {
                    error: "read auth response".into(),
                    established,
                };
            }
        }
        if !resp.trim().starts_with("OK") {
            return SessionOutcome::Lost {
                error: format!("auth failed: {}", resp.trim()),
                established,
            };
        }
    }
    established = true;

    // The post-greeting priming below is deliberately unbounded. A peer that
    // is *alive but silent* — the kernel keeps ACKing TCP keepalive probes
    // while a single-threaded MPD wedged mid-rescan answers nothing — parks
    // the session here with no `Disconnected` event. That is the lesser evil:
    // tearing down and reconnecting cannot help (the next connection hits the
    // same wedged event loop, greeting included), the UI's outage signal is
    // the client-side probe rather than this session, and TCP keepalive still
    // errors a genuinely dead peer in ~25s. When the server unsticks, the
    // priming replies flush and the session serves — no reconnect churn.
    {
        caps.write().await.version = version;
        if let Ok(raw) = send_one(&mut reader, &mut writer, "commands").await {
            let r = parse_text(&raw);
            caps.write().await.commands =
                r.get_all("command").into_iter().map(String::from).collect();
        }
        if let Ok(raw) = send_one(&mut reader, &mut writer, "notcommands").await {
            let r = parse_text(&raw);
            caps.write().await.not_commands =
                r.get_all("command").into_iter().map(String::from).collect();
        }
    }

    let _ = events.send(MpdEvent::Reconnected);
    // Prime the snapshot now that we're connected, using this same connection.
    let status_raw = send_one(&mut reader, &mut writer, "status").await.ok();
    let song_raw = send_one(&mut reader, &mut writer, "currentsong").await.ok();
    if let (Some(sr), Some(cr)) = (status_raw, song_raw) {
        let status = parse_status(&parse_text(&sr));
        let song = parse_currentsong(&parse_text(&cr));
        let s = Snapshot { status, song };
        let _ = snap.send(Some(s.clone()));
        let _ = events.send(MpdEvent::Snapshot(Box::new(s)));
    }

    // MPD reaps connections that send no data within `connection_timeout`
    // (default 60s); only clients awaiting `idle` are exempt. This
    // connection never idles, so ping it to stay under the limit. A failed
    // ping also surfaces a dead connection before the user's next command
    // would.
    let mut keepalive = tokio::time::interval(config.keepalive);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await;
    loop {
        tokio::select! {
            req = rx.recv() => match req {
                Some(req) => match send_one(&mut reader, &mut writer, &req.cmd).await {
                    Ok(text) => {
                        let _ = req.reply.send(Ok(text));
                    }
                    Err(e) => {
                        let _ = req.reply.send(Err(e.clone()));
                        return SessionOutcome::Lost {
                            error: e,
                            established,
                        };
                    }
                },
                None => return SessionOutcome::Closed,
            },
            _ = keepalive.tick() => {
                if let Err(e) = send_one(&mut reader, &mut writer, "noop").await {
                    return SessionOutcome::Lost {
                        error: e,
                        established,
                    };
                }
            }
        }
    }
}

/// Fetch a fresh status+song snapshot over a fresh command channel (used by the
/// idle loop and at (re)connect). `snap` is only used to keep the borrow simple.
async fn fetch_snapshot(cmd_tx: &mpsc::Sender<Request>, timeout: Duration) -> Option<Snapshot> {
    let status_raw = send_cmd(cmd_tx, "status", timeout).await.ok()?;
    let status = parse_status(&parse_text(&status_raw));
    let song_raw = send_cmd(cmd_tx, "currentsong", timeout).await.ok()?;
    let song = parse_currentsong(&parse_text(&song_raw));
    Some(Snapshot { status, song })
}

async fn send_cmd(
    cmd_tx: &mpsc::Sender<Request>,
    cmd: &str,
    timeout: Duration,
) -> Result<String, String> {
    let (tx, rx) = oneshot::channel();
    cmd_tx
        .send(Request {
            cmd: cmd.to_string(),
            reply: tx,
        })
        .await
        .map_err(|e| e.to_string())?;
    // Bound the wait explicitly: a wedged command connection is eventually
    // torn down by its keepalive, but an explicit deadline keeps snapshot
    // fetches — and with them the idle loop's change handling — from stalling
    // indefinitely on a hung server.
    match tokio::time::timeout(timeout, rx).await {
        Ok(reply) => reply.map_err(|e| e.to_string())?,
        Err(_) => Err(format!("mpd command timed out after {timeout:?}")),
    }
}

async fn send_one<R, W>(reader: &mut R, writer: &mut W, cmd: &str) -> Result<String, String>
where
    R: AsyncBufReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    writer
        .write_all(cmd.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    writer.write_all(b"\n").await.map_err(|e| e.to_string())?;
    writer.flush().await.map_err(|e| e.to_string())?;
    let raw = read_response(reader, COMMAND_MAX_BINARY)
        .await
        .map_err(|e| e.to_string())?;
    String::from_utf8(raw).map_err(|e| e.to_string())
}

/// Run an I/O operation under a deadline, collapsing both timeouts and I/O
/// errors into `None`. Used by the album-art path, where every failure has
/// the same verdict ("no art"), and by the persistent sessions' establishment
/// reads, where `None` means "this attempt failed; retry with backoff".
async fn within<T>(
    dur: Duration,
    op: impl std::future::Future<Output = std::io::Result<T>>,
) -> Option<T> {
    tokio::time::timeout(dur, op).await.ok()?.ok()
}

/// Read a full response (text, or text + inline binary) up to and including
/// `OK`/`ACK`. Returns the raw bytes.
/// Header lines are also capped: `read_response` otherwise reads a single
/// never-terminating line into an unbounded `String`. Protocol lines are
/// tiny (tag lines, status lines); 8 KiB is generous headroom.
const MAX_LINE: usize = 8192;

///
/// `max_binary` bounds the `binary:` payload a single response may declare:
/// the length line is server-controlled, so without a cap a malformed or
/// hostile server could make the client allocate an arbitrary amount of
/// memory from one line.
async fn read_response<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    max_binary: usize,
) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed",
            ));
        }
        if line.len() > MAX_LINE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "header line exceeds limit",
            ));
        }
        buf.extend_from_slice(line.as_bytes());
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed == "OK" || trimmed.starts_with("ACK") {
            return Ok(buf);
        }
        if let Some(rest) = trimmed.strip_prefix("binary:") {
            // Unparseable lengths are treated as maximal, so they are
            // rejected by the cap below rather than silently read as empty.
            let n: usize = rest.trim().parse().unwrap_or(usize::MAX);
            if n > max_binary {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "binary payload exceeds limit",
                ));
            }
            let mut payload = vec![0u8; n];
            reader.read_exact(&mut payload).await?;
            buf.extend_from_slice(&payload);
            let mut nl = [0u8; 1];
            reader.read_exact(&mut nl).await?;
            buf.push(b'\n');
        }
    }
}

// ---------------------------------------------------------------------------
// Idle connection
// ---------------------------------------------------------------------------

/// How an idle session ended.
enum IdleOutcome {
    /// The session never became usable (connect, greeting or auth failed):
    /// MPD is down or refusing connections — back off.
    NotEstablished,
    /// The session established but died before serving a single idle batch —
    /// a server that accepts and immediately drops. Retrying in a tight loop
    /// would only hammer it, so back off like [`IdleOutcome::NotEstablished`].
    Dropped,
    /// The session served at least one idle batch before dying: a transient
    /// drop after real service — retry quickly.
    Served,
}

async fn idle_loop(
    config: MpdConfig,
    cmd_tx: mpsc::Sender<Request>,
    events: broadcast::Sender<MpdEvent>,
    snap: watch::Sender<Option<Snapshot>>,
) {
    let mut backoff = Duration::from_millis(250);
    loop {
        match idle_session(&config, &cmd_tx, &events, &snap).await {
            IdleOutcome::Served => {
                backoff = Duration::from_millis(250);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            IdleOutcome::NotEstablished | IdleOutcome::Dropped => {
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
        }
    }
}

/// Run one idle session: connect, handshake, then keep issuing `idle` until the
/// connection dies.
async fn idle_session(
    config: &MpdConfig,
    cmd_tx: &mpsc::Sender<Request>,
    events: &broadcast::Sender<MpdEvent>,
    snap: &watch::Sender<Option<Snapshot>>,
) -> IdleOutcome {
    // Same bounded-establishment contract as the command session (see
    // `run_command_session`): a server that accepts but never answers must
    // not wedge this loop's reconnect machinery either.
    let stream = match tokio::time::timeout(
        config.establish_timeout,
        TcpStream::connect((config.host.as_str(), config.port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        _ => return IdleOutcome::NotEstablished,
    };
    let stream = match with_keepalive(stream) {
        Ok(s) => s,
        Err(_) => return IdleOutcome::NotEstablished,
    };
    let _ = stream.set_nodelay(true);
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);

    let mut greeting = String::new();
    match tokio::time::timeout(config.establish_timeout, reader.read_line(&mut greeting)).await {
        Ok(Ok(n)) if n > 0 && greeting.trim().starts_with("OK") => {}
        _ => return IdleOutcome::NotEstablished,
    }
    if let Some(pw) = &config.password {
        let line = format!("password {}\n", quote_arg(pw));
        if within(config.establish_timeout, w.write_all(line.as_bytes()))
            .await
            .is_none()
            || within(config.establish_timeout, w.flush()).await.is_none()
        {
            return IdleOutcome::NotEstablished;
        }
        let mut resp = String::new();
        match tokio::time::timeout(config.establish_timeout, reader.read_line(&mut resp)).await {
            Ok(Ok(n)) if n > 0 && resp.trim().starts_with("OK") => {}
            _ => return IdleOutcome::NotEstablished,
        }
    }

    // Connected; keep issuing idle until the connection dies. `served`
    // distinguishes a session that died before any exchange (a server that
    // accepts and drops must not be retried in a tight loop) from one that
    // provided real service and then dropped (retry quickly).
    let mut served = false;
    let outcome = |served: bool| {
        if served {
            IdleOutcome::Served
        } else {
            IdleOutcome::Dropped
        }
    };
    loop {
        // `output` and `partition` (MPD ≥ 0.21) notify output/partition
        // changes made by other clients, which the status snapshot alone
        // would not surface.
        let idle_cmd = "idle player mixer options playlist database output partition\n";
        if w.write_all(idle_cmd.as_bytes()).await.is_err() || w.flush().await.is_err() {
            return outcome(served);
        }
        let mut line = String::new();
        loop {
            // `read_line` appends; without clearing, a batch's `OK` is glued
            // to the preceding `changed:` line and never matches, so the loop
            // would never re-issue `idle` after the first change.
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => return outcome(served),
                Ok(_) => {
                    served = true;
                    let t = line.trim();
                    if t == "OK" {
                        break; // batch done; re-issue idle
                    }
                    if let Some(kind) = t.strip_prefix("changed: ") {
                        handle_change(kind, cmd_tx, events, snap, config.command_timeout).await;
                    }
                }
                Err(_) => return outcome(served),
            }
        }
    }
}

async fn handle_change(
    kind: &str,
    cmd_tx: &mpsc::Sender<Request>,
    events: &broadcast::Sender<MpdEvent>,
    snap: &watch::Sender<Option<Snapshot>>,
    timeout: Duration,
) {
    let kind = kind.trim();
    // `changed: database` fires both when a database update starts and when it
    // finishes. The "is updating" flag lives in `status` (`updating_db`), so the
    // finish is only observable by re-reading status: without a snapshot here the
    // WebSocket never delivers the `updating` true→false transition and the UI's
    // "Updating…" indicator stays stuck. Push one alongside the notice.
    if kind == "database" {
        let _ = events.send(MpdEvent::DatabaseChanged);
    }
    match kind {
        "database" | "player" | "playlist" | "options" | "mixer" | "output" | "partition" => {
            if let Some(s) = fetch_snapshot(cmd_tx, timeout).await {
                let _ = snap.send(Some(s.clone()));
                let _ = events.send(MpdEvent::Snapshot(Box::new(s)));
            }
        }
        _ => {}
    }
}
