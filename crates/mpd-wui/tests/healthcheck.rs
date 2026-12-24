//! Integration tests for the container health story: the `/api/health`
//! liveness endpoint and the `healthcheck` subcommand the image's
//! HEALTHCHECK runs (a scratch image has no shell or curl to probe with).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_mpd-wui");

/// A port nobody is listening on yet, chosen by binding :0 and letting go.
/// (The app cannot be started with PORT=0 and then probed — the probe reads
/// PORT from the environment — so the test has to know the number.)
fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = l.local_addr().expect("local addr").port();
    drop(l);
    port
}

fn server(port: u16) -> Child {
    Command::new(BIN)
        .env("BIND_ADDR", "127.0.0.1")
        .env("PORT", port.to_string())
        .env("RUST_LOG", "off")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("could not start mpd-wui")
}

fn healthcheck(port: u16) -> ExitStatus {
    Command::new(BIN)
        .arg("healthcheck")
        .env("BIND_ADDR", "127.0.0.1")
        .env("PORT", port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("could not run healthcheck")
}

/// Raw HTTP GET — the test crates carry no HTTP client dependency, and the
/// probe itself is raw HTTP, so testing the endpoint through the same
/// primitive keeps the test honest about what travels the wire.
fn get(port: u16, path: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    write!(stream, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").expect("write request");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).expect("read response");
    String::from_utf8_lossy(&buf).into_owned()
}

/// Wait until something accepts connections on the port. Binding takes
/// milliseconds, but a loaded CI box deserves a retry loop.
fn wait_until_listening(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            Instant::now() < deadline,
            "server never started listening on port {port}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn healthcheck_passes_against_a_running_server() {
    let port = free_port();
    let mut srv = server(port);
    wait_until_listening(port);

    // The probe must pass while no MPD listens anywhere: health is about the
    // web server, not the backend (see the /api/health handler).
    let probe = healthcheck(port);
    let early_exit = srv.try_wait().ok().flatten();
    let _ = srv.kill();
    let _ = srv.wait();

    assert!(
        probe.success(),
        "healthcheck failed against a running server: {probe}"
    );
    assert!(
        early_exit.is_none(),
        "server died on its own during the probe: {early_exit:?}"
    );
}

#[test]
fn healthcheck_fails_when_nothing_listens() {
    // Nothing was started on this port; the refused connection must surface
    // as a failing exit code — Docker's unhealthy state follows it.
    let port = free_port();
    assert!(
        !healthcheck(port).success(),
        "healthcheck passed with no server listening"
    );
}

#[test]
fn health_endpoint_returns_ok() {
    let port = free_port();
    let mut srv = server(port);
    wait_until_listening(port);

    let resp = get(port, "/api/health");
    let _ = srv.kill();
    let _ = srv.wait();

    // The response version mirrors the request (HTTP/1.0 here), so assert
    // on the status code, not the full status line.
    let code = resp
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .unwrap_or_default();
    assert_eq!(code, "200", "unexpected response: {resp}");
    assert!(
        resp.contains(r#"{"status":"ok"}"#),
        "unexpected body: {resp}"
    );
}
