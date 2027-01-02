//! MAN-739: a KiwiSDR listed under KiwiSDR's reverse proxy
//! (`<NNNNN>.proxy.kiwisdr.com`, port 80) answers the WebSocket upgrade with
//! a 307 to the receiver's real port. Before MAN-739 `manta` stopped at
//! startup with `KiwiSDR WebSocket handshake: HTTP error: 307 Temporary
//! Redirect`.
//!
//! These tests drive the real `manta listen` binary against a loopback fake
//! proxy that answers every upgrade with a 307, in front of
//! `common::fake_kiwi_streaming`, and assert what an operator sees: startup
//! reaching `ready: decoding` with the receiver behind the proxy serving IQ,
//! or a redirect loop ending startup
//! with an error that names the configured host. `kiwi.rs`'s unit tests pin the hop
//! limit, the statuses followed and the refused targets.
//! (docs/DECISIONS/2027-01-02-man739-kiwi-proxy-redirect.md)

mod common;

use common::{expect_line, line_channel, wait_bounded, KillOnDrop};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Generous bound for a line that should arrive within seconds: startup
/// calibration alone can outlast a slow machine's first seconds.
const WAIT: Duration = Duration::from_secs(60);

/// Runs `manta listen` against the fake proxy on `kiwi_port`, stderr piped.
fn spawn_manta(kiwi_port: u16, config: Option<&Path>) -> KillOnDrop {
    let mut command = common::manta();
    command.args([
        "listen",
        "--kiwi-host",
        "127.0.0.1",
        "--kiwi-port",
        &kiwi_port.to_string(),
        "--kiwi-freq-hz",
        "14025000",
    ]);
    if let Some(config) = config {
        command.arg("--config").arg(config);
    }
    KillOnDrop(
        command
            .env("RUST_LOG", "info")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn manta"),
    )
}

/// Reads an HTTP request head and returns its request path.
fn read_request_path(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&head)
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_string()
}

/// A fake KiwiSDR proxy: answers every upgrade request with a 307 to
/// `127.0.0.1:{target(own_port)}` at the same path, until `done`. Returns
/// its port and a count of the requests it answered.
fn spawn_redirecting_proxy(
    done: &Arc<AtomicBool>,
    target: impl Fn(u16) -> u16 + Send + 'static,
) -> (u16, Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let thread = {
        let (done, requests) = (Arc::clone(done), Arc::clone(&requests));
        std::thread::spawn(move || {
            let deadline = Instant::now() + WAIT;
            while !done.load(Ordering::Relaxed) && Instant::now() < deadline {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                };
                // BSD/macOS sockets inherit the listener's non-blocking mode.
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let path = read_request_path(&mut stream);
                requests.fetch_add(1, Ordering::SeqCst);
                let answer = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\n\
                     Location: http://127.0.0.1:{}{path}\r\n\
                     Content-Length: 0\r\n\r\n",
                    target(port)
                );
                let _ = stream.write_all(answer.as_bytes());
            }
        })
    };
    (port, requests, thread)
}

/// AC2: `manta listen` pointed at a proxy that 307s the upgrade to a
/// receiver reaches its first decode batch. The spot server must be enabled
/// for the daemon to report `ready: decoding`.
#[test]
fn manta_connects_through_a_redirecting_kiwi_proxy() {
    let receiver = TcpListener::bind("127.0.0.1:0").unwrap();
    let receiver_port = receiver.local_addr().unwrap().port();
    let done = Arc::new(AtomicBool::new(false));
    let fake_receiver = {
        let done = Arc::clone(&done);
        std::thread::spawn(move || common::fake_kiwi_streaming(receiver, done))
    };
    let (proxy_port, requests, proxy) = spawn_redirecting_proxy(&done, move |_| receiver_port);

    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("manta.toml");
    std::fs::write(
        &config,
        "[server]\nstation_callsign = \"W1AW\"\nbind_addr = \"127.0.0.1\"\n\
         metrics_bind_addr = \"127.0.0.1\"\ntelnet_port = 0\njson_port = 0\nmetrics_port = 0\n",
    )
    .unwrap();
    let mut child = spawn_manta(proxy_port, Some(&config));
    let stderr = line_channel(child.0.stderr.take().expect("stderr piped"));
    expect_line(&stderr, &["ready: decoding", "source=kiwi"], WAIT);
    done.store(true, Ordering::Relaxed);
    drop(child);
    // `Err` when manta never completed the Kiwi handshake with it.
    fake_receiver
        .join()
        .expect("the fake KiwiSDR panicked")
        .unwrap();
    proxy.join().expect("the fake proxy panicked");
    assert!(
        requests.load(Ordering::SeqCst) >= 1,
        "manta never asked the proxy"
    );
}

/// AC3: a proxy that redirects to itself for ever ends `manta listen` at
/// startup with an error naming the configured host and port, after 6
/// requests (1 initial + 5 followed redirects).
#[test]
fn a_redirect_loop_stops_startup_with_the_named_error() {
    let done = Arc::new(AtomicBool::new(false));
    let (proxy_port, requests, proxy) = spawn_redirecting_proxy(&done, |own_port| own_port);

    let mut child = spawn_manta(proxy_port, None);
    let stderr = line_channel(child.0.stderr.take().expect("stderr piped"));
    let status = wait_bounded(&mut child.0, WAIT);
    done.store(true, Ordering::Relaxed);
    let status = status.expect("manta listen was still running at a redirect loop");
    assert!(
        !status.success(),
        "a redirect loop must fail startup, got {status:?}"
    );
    // The process exited, so the channel drains to EOF promptly.
    let line = expect_line(
        &stderr,
        &[
            &format!("127.0.0.1:{proxy_port}"),
            "redirected too many times",
        ],
        Duration::from_secs(10),
    );
    assert!(line.contains("more than 5 redirects"), "{line}");
    drop(child);
    proxy.join().expect("the fake proxy panicked");
    assert_eq!(requests.load(Ordering::SeqCst), 6);
}
