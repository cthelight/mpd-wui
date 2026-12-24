//! Regression test for the server's runtime lifetime.
//!
//! The drain cap once wrapped the whole `serve` future, so every process
//! ended SHUTDOWN_DRAIN after startup whether or not a shutdown signal
//! arrived. Nothing in the test suite runs the binary, so the gates could
//! not see it — the first Docker smoke test did. This test keeps the
//! binary alive past the cap and requires it to still be running.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Stdio;
use std::time::Duration;

// Longer than the 5s drain cap in `main.rs`, with margin for a slow
// scheduler.
const KEEP_ALIVE: Duration = Duration::from_secs(7);

#[test]
fn server_outlives_the_drain_cap() {
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_mpd-wui"))
        // Ephemeral port: nothing is connected to it, the process staying
        // up is the whole assertion. The MPD host stays at its default
        // (nothing listens there): the server binds and serves anyway and
        // the client retries in the background.
        .env("BIND_ADDR", "127.0.0.1")
        .env("PORT", "0")
        .env("RUST_LOG", "off")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("could not start mpd-wui");

    std::thread::sleep(KEEP_ALIVE);

    // Clean up before asserting, so a failure cannot leave a server behind.
    let early_exit = child.try_wait();
    let _ = child.kill();
    let _ = child.wait();

    match early_exit {
        Ok(None) => {}
        Ok(Some(status)) => panic!("server exited on its own after start: {status}"),
        Err(e) => panic!("could not check server status: {e}"),
    }
}
