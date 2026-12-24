//! mpd-mock: an in-process MPD server that speaks just enough of the protocol
//! to exercise `mpd-client` and `mpd-api` in tests. Dev-only, never shipped.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

/// A single `key: value` field.
pub type Field = (String, String);
/// An ordered list of fields (one item group, or a flat response).
pub type FieldList = Vec<Field>;

/// Configurable server state shared across all mock connections.
#[derive(Debug, Clone)]
pub struct MockState {
    /// Fields for the `status` command.
    pub status: FieldList,
    /// Fields for the `stats` command.
    pub stats: FieldList,
    /// Paths (or empty strings) passed to the `update` command.
    pub update_paths: Vec<String>,
    /// Paths (or empty strings) passed to the `rescan` command.
    pub rescan_paths: Vec<String>,
    /// How often each command name has been received.
    pub command_counts: std::collections::HashMap<String, usize>,
    /// Fields for the current song (`currentsong`), or None for an empty playlist.
    pub currentsong: Option<FieldList>,
    /// Item groups for `playlistinfo`.
    pub playlist: Vec<FieldList>,
    /// Flat fields for `lsinfo` (directory/file groups).
    pub lsinfo: FieldList,
    /// Flat fields for `list` (e.g. repeated `artist: X` lines).
    pub list: FieldList,
    /// Item groups for `search`.
    pub search: Vec<FieldList>,
    /// Album art `(bytes, mime)` returned by `readpicture`/`albumart`, if any.
    pub art: Option<(Vec<u8>, String)>,
    /// The `changed: <kind>` to emit on the *next* `idle` call (empty = no change).
    pub next_idle_change: String,
    /// Commands reported by `commands`.
    pub commands: Vec<String>,
    /// Commands reported by `notcommands`.
    pub not_commands: Vec<String>,
    /// Expected password, if authentication is required.
    pub password: Option<String>,
    /// Emulate MPD's `connection_timeout`: close connections that send no
    /// data within this window. None disables the behavior.
    pub connection_timeout: Option<std::time::Duration>,
    /// Accept connections but never send the greeting, emulating a wedged
    /// server: MPD is single-threaded, and a stuck event loop still lets the
    /// kernel complete TCP handshakes. Exercises the client's establishment
    /// deadlines and its retry-until-recovery behavior.
    pub silent_accept: bool,
    /// Send a greeting that does not start with `OK`, emulating a non-MPD
    /// endpoint (a proxy, a wrong port, ...). The client must reject it as
    /// "not an MPD server" instead of establishing against it. Commands are
    /// still answered, so a client that wrongly accepts the greeting would
    /// serve normally — making the rejection observable.
    pub bad_greeting: bool,
    /// Next song `Id` to assign to items added to the playlist.
    pub next_id: u32,
    /// Commands to answer with an `ACK` failure, to exercise error paths.
    pub fail_commands: Vec<String>,
    /// Commands to never answer (no reply at all), to exercise client
    /// command timeouts.
    pub stall_commands: Vec<String>,
    /// Commands whose reply is delayed by a number of milliseconds, to make
    /// slow round-trips (e.g. stale-while-revalidate) deterministic.
    pub command_delays: std::collections::HashMap<String, std::time::Duration>,
    /// When non-zero, every reply is written in chunks of at most this many
    /// bytes with a short pause between chunks, emulating fragmented TCP
    /// delivery (mid-line and mid-binary splits).
    pub write_chunk_size: usize,
    /// An unexpected line (neither `changed:` nor `OK`) to emit on the *next*
    /// `idle` reply, to verify the client tolerates stray server output.
    pub next_idle_stray: String,
    /// Item groups for `outputs` (each starts with `outputid`).
    pub outputs: Vec<FieldList>,
    /// Partition names reported by `listpartitions`.
    pub partitions: Vec<String>,
    /// The client's current partition, reported in `status`.
    pub current_partition: String,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            status: Vec::new(),
            stats: Vec::new(),
            update_paths: Vec::new(),
            rescan_paths: Vec::new(),
            command_counts: std::collections::HashMap::new(),
            currentsong: None,
            playlist: Vec::new(),
            lsinfo: Vec::new(),
            list: Vec::new(),
            search: Vec::new(),
            art: None,
            next_idle_change: String::new(),
            commands: Vec::new(),
            not_commands: Vec::new(),
            password: None,
            connection_timeout: None,
            silent_accept: false,
            bad_greeting: false,
            next_id: 0,
            fail_commands: Vec::new(),
            stall_commands: Vec::new(),
            command_delays: std::collections::HashMap::new(),
            write_chunk_size: 0,
            next_idle_stray: String::new(),
            outputs: Vec::new(),
            // A plain MPD instance runs its default partition.
            partitions: vec!["default".to_string()],
            current_partition: "default".to_string(),
        }
    }
}

/// A running mock MPD server bound to an ephemeral localhost port.
pub struct MockMpd {
    addr: SocketAddr,
    state: Arc<Mutex<MockState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockMpd {
    /// Start listening on 127.0.0.1 with an OS-chosen port.
    pub async fn start(state: MockState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|e| panic!("bind mock mpd: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("bound listener has an address: {e}"));
        let state = Arc::new(Mutex::new(state));
        let accept_state = state.clone();
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let s = accept_state.clone();
                tokio::spawn(handle_conn(stream, s));
            }
        });
        Self {
            addr,
            state,
            handle,
        }
    }

    /// The `(host, port)` to point a client at.
    pub fn host_port(&self) -> (String, u16) {
        (self.addr.ip().to_string(), self.addr.port())
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    // -- state mutators (await to lock the shared state) --------------------

    pub async fn set_status(&self, fields: FieldList) {
        self.state.lock().await.status = fields;
    }

    pub async fn set_stats(&self, fields: FieldList) {
        self.state.lock().await.stats = fields;
    }

    pub async fn update_paths(&self) -> Vec<String> {
        self.state.lock().await.update_paths.clone()
    }

    pub async fn rescan_paths(&self) -> Vec<String> {
        self.state.lock().await.rescan_paths.clone()
    }

    pub async fn command_count(&self, command: &str) -> usize {
        self.state
            .lock()
            .await
            .command_counts
            .get(command)
            .copied()
            .unwrap_or(0)
    }

    pub async fn set_currentsong(&self, fields: Option<FieldList>) {
        self.state.lock().await.currentsong = fields;
    }

    pub async fn set_playlist(&self, items: Vec<FieldList>) {
        let mut st = self.state.lock().await;
        st.playlist = items;
        st.next_id = st
            .playlist
            .iter()
            .flatten()
            .find(|(k, _)| k == "Id")
            .and_then(|(_, v)| v.parse::<u32>().ok())
            .map(|id| id + 1)
            .unwrap_or(0);
    }

    pub async fn set_lsinfo(&self, fields: FieldList) {
        self.state.lock().await.lsinfo = fields;
    }

    pub async fn set_list(&self, fields: FieldList) {
        self.state.lock().await.list = fields;
    }

    pub async fn set_search(&self, items: Vec<FieldList>) {
        self.state.lock().await.search = items;
    }

    pub async fn set_art(&self, bytes: Vec<u8>, mime: &str) {
        self.state.lock().await.art = Some((bytes, mime.to_string()));
    }

    /// Queue a `changed: <kind>` to be emitted on the next `idle`.
    pub async fn set_next_idle_change(&self, kind: &str) {
        self.state.lock().await.next_idle_change = kind.to_string();
    }

    pub async fn set_commands(&self, cmds: Vec<String>) {
        self.state.lock().await.commands = cmds;
    }

    pub async fn set_password(&self, pw: Option<String>) {
        self.state.lock().await.password = pw;
    }

    pub async fn set_fail_commands(&self, cmds: Vec<String>) {
        self.state.lock().await.fail_commands = cmds;
    }

    pub async fn set_stall_commands(&self, cmds: Vec<String>) {
        self.state.lock().await.stall_commands = cmds;
    }

    /// Flip the "accepts but never greets" emulation at runtime, so a test
    /// can wedge the server and then let it recover.
    pub async fn set_silent_accept(&self, silent: bool) {
        self.state.lock().await.silent_accept = silent;
    }

    /// Delay replies to `command` (e.g. `"search"`) by `ms` milliseconds.
    pub async fn set_command_delay(&self, command: &str, ms: u64) {
        self.state
            .lock()
            .await
            .command_delays
            .insert(command.to_string(), std::time::Duration::from_millis(ms));
    }

    /// Queue an unexpected line to be emitted alongside the next `idle` reply.
    pub async fn set_next_idle_stray(&self, line: &str) {
        self.state.lock().await.next_idle_stray = line.to_string();
    }

    pub async fn set_outputs(&self, items: Vec<FieldList>) {
        self.state.lock().await.outputs = items;
    }

    /// Set the partition list; if the current partition is no longer in the
    /// list it falls back to the first one (a real MPD would error, but the
    /// mock keeps its state consistent for follow-up commands).
    pub async fn set_partitions(&self, names: Vec<String>) {
        let mut st = self.state.lock().await;
        st.partitions = names;
        if !st.partitions.iter().any(|p| p == &st.current_partition) {
            st.current_partition = st
                .partitions
                .first()
                .cloned()
                .unwrap_or_else(|| "default".to_string());
        }
    }

    pub async fn current_partition(&self) -> String {
        self.state.lock().await.current_partition.clone()
    }

    /// The `outputenabled` value for an output id, if present (test helper).
    pub async fn output_enabled(&self, id: u32) -> Option<bool> {
        let st = self.state.lock().await;
        st.outputs
            .iter()
            .find(|group| {
                group
                    .iter()
                    .any(|(k, v)| k == "outputid" && v == &id.to_string())
            })
            .and_then(|group| {
                group
                    .iter()
                    .find(|(k, _)| k == "outputenabled")
                    .map(|(_, v)| v == "1")
            })
    }
}

impl Drop for MockMpd {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

// ---------------------------------------------------------------------------
// Connection handling
// ---------------------------------------------------------------------------

async fn handle_conn(stream: TcpStream, state: Arc<Mutex<MockState>>) {
    let _ = stream.set_nodelay(true);
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let st = state.lock().await;
    let idle_timeout = st.connection_timeout;
    let chunk = st.write_chunk_size;
    let silent = st.silent_accept;
    let bad_greeting = st.bad_greeting;
    drop(st);

    // A wedged server: the kernel completed the handshake (the client's
    // `connect` succeeded) but no greeting ever arrives. The read loop below
    // still runs, so the connection ends cleanly when the client's
    // establishment deadline expires and it hangs up.
    if silent {
        // No greeting at all.
    } else if bad_greeting {
        // A non-MPD endpoint: the first line is not an `OK MPD ...` greeting,
        // but every command after it is still answered.
        let _ = write_all_chunked(&mut w, b"HELLO\n", chunk).await;
        let _ = w.flush().await;
    } else {
        let _ = write_all_chunked(&mut w, b"OK MPD 0.23.0\n", chunk).await;
        let _ = w.flush().await;
    }

    let mut line = String::new();
    loop {
        line.clear();
        let read = match idle_timeout {
            Some(d) => tokio::time::timeout(d, reader.read_line(&mut line)).await,
            None => Ok(reader.read_line(&mut line).await),
        };
        let n = match read {
            Ok(Ok(n)) => n,
            // Data arrived too late (idle timeout) or the stream broke:
            // close, like MPD's `connection_timeout`.
            Ok(Err(_)) | Err(_) => break,
        };
        if n == 0 {
            break;
        }
        let cmd = line.trim().to_string();
        if cmd.is_empty() {
            continue;
        }
        let chunk = state.lock().await.write_chunk_size;
        if handle_cmd(&cmd, &mut w, &state, chunk).await.is_err() {
            return;
        }
    }
}

/// Write `bytes`, optionally split into chunks of at most `chunk` bytes with
/// a short pause between chunks (0 disables chunking). The pauses force the
/// client to reassemble responses across TCP segment boundaries.
async fn write_all_chunked(
    w: &mut tokio::net::tcp::OwnedWriteHalf,
    bytes: &[u8],
    chunk: usize,
) -> std::io::Result<()> {
    if chunk == 0 {
        w.write_all(bytes).await?;
        return Ok(());
    }
    for piece in bytes.chunks(chunk) {
        w.write_all(piece).await?;
        w.flush().await?;
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    Ok(())
}

async fn handle_cmd(
    cmd: &str,
    w: &mut tokio::net::tcp::OwnedWriteHalf,
    state: &Arc<Mutex<MockState>>,
    chunk: usize,
) -> std::io::Result<()> {
    let (name, rest) = match cmd.split_once(' ') {
        Some((n, r)) => (n, r.trim()),
        None => (cmd, ""),
    };

    // Bookkeeping and the simulated-failure short-circuit run under the lock;
    // the failure *write* happens after the guard is dropped.
    let fail_ack = {
        let mut st = state.lock().await;
        *st.command_counts.entry(name.to_string()).or_insert(0) += 1;
        if st.fail_commands.iter().any(|c| c == name) {
            Some("ACK [5@1] simulated failure\n".to_string())
        } else if st.stall_commands.iter().any(|c| c == name) {
            return Ok(()); // stalled: never answer
        } else {
            None
        }
    };
    if let Some(ack) = fail_ack {
        write_all_chunked(w, ack.as_bytes(), chunk).await?;
        let _ = w.flush().await;
        return Ok(());
    }

    // The artificial delay is applied *outside* the state lock so other
    // connections stay responsive.
    let delay = {
        let st = state.lock().await;
        st.command_delays.get(name).copied()
    };
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }

    // Each arm computes its response (and mutates state) under a short-lived
    // guard, then the response is written with no lock held. The state machine
    // is never observed mid-write by another connection.
    let response = match name {
        "password" => {
            let accept = {
                let st = state.lock().await;
                st.password.as_deref() == Some(unquote(rest))
            };
            if accept {
                b"OK\n".to_vec()
            } else {
                b"ACK [50@1] password not set\n".to_vec()
            }
        }
        "status" => {
            {
                let st = state.lock().await;
                let mut buf = fields_bytes(&st.status);
                // Real MPD always reports `playlistlength`; mirror it so callers
                // that read it (e.g. `playlist_count`) observe the live playlist
                // size when a test has not pinned an explicit value.
                if !st.status.iter().any(|(k, _)| k == "playlistlength") {
                    buf.extend_from_slice(format!("playlistlength: {}\n", st.playlist.len()).as_bytes());
                }
                // Real MPD (>= 0.21) always reports the client's current partition.
                if !st.status.iter().any(|(k, _)| k == "partition") {
                    buf.extend_from_slice(format!("partition: {}\n", st.current_partition).as_bytes());
                }
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        "currentsong" => {
            {
                let st = state.lock().await;
                let mut buf = Vec::new();
                if let Some(song) = &st.currentsong {
                    buf.extend_from_slice(&fields_bytes(song));
                }
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        "stats" => {
            {
                let st = state.lock().await;
                let mut buf = fields_bytes(&st.stats);
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        "outputs" => {
            {
                let st = state.lock().await;
                let mut buf = Vec::new();
                for item in &st.outputs {
                    buf.extend_from_slice(&fields_bytes(item));
                }
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        // Mirrors MPD's `handle_enableoutput`/`handle_disableoutput`/
        // `handle_toggleoutput`: the id must name an existing output, else
        // `ACK [2@..] No such audio output`.
        "enableoutput" | "disableoutput" | "toggleoutput" => {
            {
                let mut st = state.lock().await;
                let id = rest.trim().parse::<u32>().ok();
                let mut buf = Vec::new();
                if let Some(id) = id {
                    if let Some(group) = st.outputs.iter_mut().find(|g| {
                        g.iter().any(|(k, v)| k == "outputid" && v == &id.to_string())
                    }) {
                        let next = match name {
                            "enableoutput" => "1",
                            "disableoutput" => "0",
                            _ => {
                                let cur = group
                                    .iter()
                                    .find(|(k, _)| k == "outputenabled")
                                    .map(|(_, v)| v.as_str())
                                    .unwrap_or("1");
                                if cur == "1" { "0" } else { "1" }
                            }
                        };
                        set_field(group, "outputenabled", next);
                        buf.extend_from_slice(b"OK\n");
                    } else {
                        let ack = format!("ACK [2@0] {{{name}}} No such audio output\n");
                        buf.extend_from_slice(ack.as_bytes());
                    }
                } else {
                    let ack = format!("ACK [2@0] {{{name}}} No such audio output\n");
                    buf.extend_from_slice(ack.as_bytes());
                }
                buf
            }
        }
        "listpartitions" => {
            {
                let st = state.lock().await;
                let mut buf = Vec::new();
                for p in &st.partitions {
                    buf.extend_from_slice(format!("partition: {p}\n").as_bytes());
                }
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        // Mirrors MPD's `handle_partition`: an unknown name is an error.
        "partition" => {
            {
                let mut st = state.lock().await;
                let target = unquote(rest);
                if st.partitions.iter().any(|p| p == target) {
                    st.current_partition = target.to_string();
                    b"OK\n".to_vec()
                } else {
                    b"ACK [2@0] {partition} partition does not exist\n".to_vec()
                }
            }
        }
        "update" => {
            {
                let mut st = state.lock().await;
                st.update_paths.push(unquote(rest).to_string());
                set_field(&mut st.status, "updating_db", "1");
                b"updating_db: 1\nOK\n".to_vec()
            }
        }
        "rescan" => {
            {
                let mut st = state.lock().await;
                st.rescan_paths.push(unquote(rest).to_string());
                set_field(&mut st.status, "updating_db", "1");
                b"scanning_db: 1\nOK\n".to_vec()
            }
        }
        "playlistinfo" => {
            {
                let st = state.lock().await;
                let mut buf = Vec::new();
                for item in &st.playlist {
                    buf.extend_from_slice(&fields_bytes(item));
                }
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        "lsinfo" => {
            {
                let st = state.lock().await;
                let mut buf = fields_bytes(&st.lsinfo);
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        "list" => {
            {
                let st = state.lock().await;
                let mut buf = fields_bytes(&st.list);
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        "search" => {
            {
                let st = state.lock().await;
                let mut buf = Vec::new();
                for item in &st.search {
                    buf.extend_from_slice(&fields_bytes(item));
                }
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        "count" => {
            {
                let st = state.lock().await;
                let rest = unquote(rest);
                if rest.starts_with('(') {
                    // Filtered count: report the number of matching search results.
                    let n = filter_tag(rest)
                        .map(|t| count_tagged(&st.search, t))
                        .unwrap_or(st.search.len());
                    format!("songs: {n}\nplaytime: 0\nOK\n").into_bytes()
                } else {
                    // Real MPD's `count` only accepts a filter expression; a bare
                    // word (e.g. `count playlist`) is rejected.
                    b"ACK [2@0] {count} Incorrect number of filter arguments\n".to_vec()
                }
            }
        }
        "commands" => {
            {
                let st = state.lock().await;
                let mut buf = Vec::new();
                for c in &st.commands {
                    buf.extend_from_slice(format!("command: {c}\n").as_bytes());
                }
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        "notcommands" => {
            {
                let st = state.lock().await;
                let mut buf = Vec::new();
                for c in &st.not_commands {
                    buf.extend_from_slice(format!("command: {c}\n").as_bytes());
                }
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        "idle" => {
            {
                let mut st = state.lock().await;
                let kind = if st.next_idle_change.is_empty() {
                    None
                } else {
                    Some(std::mem::take(&mut st.next_idle_change))
                };
                let stray = std::mem::take(&mut st.next_idle_stray);
                let mut buf = Vec::new();
                if let Some(k) = kind {
                    buf.extend_from_slice(format!("changed: {k}\n").as_bytes());
                }
                if !stray.is_empty() {
                    buf.extend_from_slice(format!("{stray}\n").as_bytes());
                }
                buf.extend_from_slice(b"OK\n");
                buf
            }
        }
        "readpicture" | "albumart" => {
            {
                let st = state.lock().await;
                match &st.art {
                    Some((bytes, mime)) => {
                        let n = bytes.len();
                        let mut buf = format!("size: {n}\ntype: {mime}\nbinary: {n}\n").into_bytes();
                        buf.extend_from_slice(bytes);
                        buf.extend_from_slice(b"\nOK\n");
                        buf
                    }
                    None => b"ACK [34@1] No such file or directory\n".to_vec(),
                }
            }
        }
        // MPD 0.22 removed the command_list_* commands; a real server
        // answers them with an "unknown command" ACK.
        "command_list_start" | "command_list_end" => {
            format!("ACK [5@0] {{}} unknown command \"{name}\"\n").into_bytes()
        }
        "add" => {
            {
                let mut st = state.lock().await;
                let file = unquote(rest);
                let id = st.next_id;
                st.next_id += 1;
                st.playlist.push(vec![
                    ("file".to_string(), file.to_string()),
                    ("Id".to_string(), id.to_string()),
                ]);
                b"OK\n".to_vec()
            }
        }
        "searchadd" => {
            {
                let mut st = state.lock().await;
                let tag = filter_tag(unquote(rest));
                let groups = st.search.clone();
                let mut items = Vec::new();
                for group in &groups {
                    if tag
                        .map(|t| group.iter().any(|(k, _)| k == t))
                        .unwrap_or(true)
                    {
                        let mut item = group.clone();
                        let id = st.next_id;
                        st.next_id += 1;
                        if let Some(pos) = item.iter().position(|(k, _)| k == "Id") {
                            item[pos].1 = id.to_string();
                        } else {
                            item.push(("Id".to_string(), id.to_string()));
                        }
                        items.push(item);
                    }
                }
                st.playlist.append(&mut items);
                b"OK\n".to_vec()
            }
        }
        "clear" => {
            {
                let mut st = state.lock().await;
                st.playlist.clear();
            }
            b"OK\n".to_vec()
        }
        "delete" => {
            {
                let mut st = state.lock().await;
                remove_range(&mut st.playlist, rest);
                b"OK\n".to_vec()
            }
        }
        "deleteid" => {
            {
                let mut st = state.lock().await;
                if let Ok(pos) = rest.parse::<usize>() {
                    if pos < st.playlist.len() {
                        st.playlist.remove(pos);
                    }
                }
                b"OK\n".to_vec()
            }
        }
        "moveid" => {
            {
                let mut st = state.lock().await;
                if let Some((a, b)) = rest.split_once(' ') {
                    if let (Ok(from), Ok(to)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                        if from < st.playlist.len() {
                            let item = st.playlist.remove(from);
                            let to = to.min(st.playlist.len());
                            st.playlist.insert(to, item);
                        }
                    }
                }
                b"OK\n".to_vec()
            }
        }
        "move" => {
            // `move [start:]end pos`: move the exclusive range [start, end) so
            // its first song lands at `pos`.
            {
                let mut st = state.lock().await;
                let mut parts = rest.split_whitespace();
                let range = parts.next().unwrap_or("");
                let pos = parts
                    .next()
                    .and_then(|p| p.parse::<usize>().ok())
                    .unwrap_or(0);
                let (start, end) = match range.split_once(':') {
                    Some((a, b)) => (
                        a.trim().parse::<usize>().unwrap_or(0),
                        b.trim().parse::<usize>().unwrap_or(0),
                    ),
                    None => {
                        let n = range.parse::<usize>().unwrap_or(0);
                        (n, n + 1)
                    }
                };
                let len = st.playlist.len();
                let count = end.saturating_sub(start);
                let error = if count > 0 && pos > len.saturating_sub(count) {
                    Some(format!("Number too large: {pos}"))
                } else if start >= len || end > len {
                    Some("Bad song index".to_string())
                } else {
                    None
                };
                if let Some(msg) = error {
                    let ack = format!("ACK [2@0] {{move}} {msg}\n");
                    ack.into_bytes()
                } else if start < end {
                    let songs: Vec<FieldList> = st.playlist.drain(start..end).collect();
                    st.playlist.splice(pos..pos, songs);
                    b"OK\n".to_vec()
                } else {
                    // Empty range: MPD accepts it and changes nothing.
                    b"OK\n".to_vec()
                }
            }
        }
        "play" => {
            {
                let mut st = state.lock().await;
                if !rest.is_empty() {
                    if let Ok(pos) = rest.trim().parse::<usize>() {
                        if pos < st.playlist.len() {
                            st.currentsong = Some(st.playlist[pos].clone());
                        }
                    }
                }
                b"OK\n".to_vec()
            }
        }
        "playid" => {
            {
                let mut st = state.lock().await;
                if let Ok(id) = rest.trim().parse::<usize>() {
                    let id = id.to_string();
                    if let Some(item) = st
                        .playlist
                        .iter()
                        .find(|item| item.iter().any(|(k, v)| k == "Id" && *v == id))
                    {
                        st.currentsong = Some(item.clone());
                    }
                }
                b"OK\n".to_vec()
            }
        }
        // pause, stop, next, previous, seekcur, setvol, random, repeat,
        // single, consume, shuffle, and anything else: accept.
        _ => {
            b"OK\n".to_vec()
        }
    };

    write_all_chunked(w, &response, chunk).await?;
    let _ = w.flush().await;
    // `idle` gets a gentle pause so tests don't hot-loop.
    if name == "idle" {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Ok(())
}

/// Build the wire bytes for one field list (`key: value\n` per field).
/// Pure function — the lock is always released before these bytes are written.
fn fields_bytes(fields: &FieldList) -> Vec<u8> {
    let mut buf = Vec::new();
    for (k, v) in fields {
        buf.extend_from_slice(format!("{k}: {v}\n").as_bytes());
    }
    buf
}


/// Replace a `key: value` field in a field list, appending it if absent.
fn set_field(fields: &mut FieldList, key: &str, value: &str) {
    if let Some(entry) = fields.iter_mut().find(|(k, _)| k == key) {
        entry.1 = value.to_string();
    } else {
        fields.push((key.to_string(), value.to_string()));
    }
}

/// Parse an MPD positional spec (`N`, `a:b`, `a:` for "to the end") and
/// remove the exclusive range [start, end) from the playlist, clamping
/// `end` to its length. Mirrors MPD's `playlist::DeleteRange`: `RangeArg`
/// is exclusive-end, so `delete N` is [N, N+1) and `delete a:b` is [a, b).
fn remove_range(playlist: &mut Vec<FieldList>, spec: &str) {
    let spec = spec.trim();
    let (start, end) = if let Some((a, b)) = spec.split_once(':') {
        (
            a.trim().parse::<usize>().unwrap_or(0),
            if b.trim().is_empty() {
                playlist.len() // `a:` means "to the end"
            } else {
                b.trim().parse::<usize>().unwrap_or(playlist.len())
            },
        )
    } else {
        let i = spec.parse::<usize>().unwrap_or(0);
        (i, i + 1) // single: [i, i+1)
    };
    let end = end.min(playlist.len());
    if start < end {
        playlist.drain(start..end);
    }
}

/// The tag name of the filter's first clause, e.g. `(Artist == "A")`.
/// Compound filters wrap each clause in its own parens —
/// `((Album == 'X') AND (AlbumArtist == 'Y'))` — so the first clause's
/// leading paren is trimmed too.
fn filter_tag(rest: &str) -> Option<&str> {
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    inner.trim_start_matches(['(', ' ']).split(' ').next()
}

/// Number of item groups carrying a field with the given tag.
fn count_tagged(groups: &[FieldList], tag: &str) -> usize {
    groups
        .iter()
        .filter(|group| group.iter().any(|(k, _)| k == tag))
        .count()
}

/// Strip a matching pair of surrounding double quotes from a protocol argument,
/// mirroring how MPD unquotes command arguments.
fn unquote(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        &s[1..s.len() - 1]
    } else {
        s
    }
}
