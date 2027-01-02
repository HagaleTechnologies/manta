//! MAN-804: a KiwiSDR receiver that stalls mid-handshake, mid-frame or
//! mid-write is dropped on a deadline, so the input reconnects and shutdown
//! still works.
//!
//! Before MAN-804 three waits in `kiwi.rs` had no overall bound: a handshake
//! that only pinged never ended, a frame trickled one byte at a time held one
//! `socket.read()` inside tungstenite's frame loop for hours, and a receiver
//! that stopped reading blocked the client's next write for ever. While the
//! driver waited, the stall report, the reconnect and the stop flag waited
//! with it. `kiwi.rs`'s unit tests pin each bound with shortened knobs; these
//! tests drive the real `manta listen` binary against a scripted loopback
//! fake receiver (the harness `kiwi_adversarial.rs` uses) at production
//! durations, and assert what an operator sees: a named startup error, a
//! logged loss and reconnect, or a clean exit on one SIGTERM.
//!
//! CI runs this binary with the rest of `cargo test --workspace`, tests in
//! parallel and no thread control, and the SND pacing is real-time, so the
//! scenarios must tolerate a loaded machine: every upper bound carries
//! seconds of slack. Each fake holds its connection until the client hangs
//! up or `done` is set (MAN-411/418), and no fake gates serving a reconnect
//! on a failed send to the connection the daemon dropped.

mod common;

use common::{
    accept_kiwi_session, expect_line, expect_line_all, line_channel, send_snd_frames, wait_bounded,
    KillOnDrop,
};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use tungstenite::Message;

/// Generous bound for a line that should arrive within seconds: startup
/// calibration alone can outlast a slow machine's first seconds.
const WAIT: Duration = Duration::from_secs(60);
/// How long the fake receiver streams valid frames before misbehaving.
const STREAM_FOR: Duration = Duration::from_secs(2);

/// Runs `manta listen` against a fake KiwiSDR on `kiwi_port`, stderr piped.
fn spawn_manta(kiwi_port: u16) -> KillOnDrop {
    KillOnDrop(
        common::manta()
            .args([
                "listen",
                "--kiwi-host",
                "127.0.0.1",
                "--kiwi-port",
                &kiwi_port.to_string(),
                "--kiwi-freq-hz",
                "14025000",
            ])
            .env("RUST_LOG", "info")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn manta"),
    )
}

/// Serves every connection after the first until `done` (no new accept
/// once `WAIT` has passed), streaming real-time `SND`, so the daemon's
/// reconnect never waits on this side noticing its hang-up. A connection
/// that fails the handshake (an attempt the daemon already abandoned) is
/// skipped, never fatal. As `kiwi_adversarial.rs`'s acceptor (MAN-411).
fn serve_reconnects(listener: &TcpListener, done: &AtomicBool) -> Result<(), String> {
    let deadline = Instant::now() + WAIT;
    let mut served = 0;
    let mut skipped = Vec::new();
    while !done.load(Ordering::Relaxed) && Instant::now() < deadline {
        match accept_kiwi_session(listener, done) {
            Ok(mut ws) => {
                served += 1;
                send_snd_frames(&mut ws, || done.load(Ordering::Relaxed));
            }
            Err(_) if done.load(Ordering::Relaxed) => break,
            Err(e) => {
                // Printed as it happens: a failing test never joins this.
                eprintln!("fake KiwiSDR: skipped a reconnect connection: {e}");
                skipped.push(e);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    if served == 0 {
        return Err(format!(
            "the fake KiwiSDR never served a reconnect; skipped: {skipped:?}"
        ));
    }
    Ok(())
}

/// Starts `serve_reconnects` on a clone of `listener`. Called only after
/// the first session is accepted, so it cannot race the daemon's startup
/// connection.
fn start_acceptor(
    listener: &TcpListener,
    done: &Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<Result<(), String>>, String> {
    let listener = listener
        .try_clone()
        .map_err(|e| format!("cloning the listener: {e}"))?;
    let done = done.clone();
    Ok(std::thread::spawn(move || {
        serve_reconnects(&listener, &done)
    }))
}

/// A loopback listener whose accepted connections have a small receive
/// buffer, so a fake that stops reading fills the client's send path
/// within seconds. 4096 rather than 1, so macOS accepts it.
fn small_buffer_listener() -> TcpListener {
    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
        .expect("create socket");
    sock.set_recv_buffer_size(4096).expect("set SO_RCVBUF");
    let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    sock.bind(&addr.into()).expect("bind");
    sock.listen(8).expect("listen");
    sock.into()
}

/// Stops reading and floods `MSG audio_rate=12000` until `done` or a send
/// fails with anything but its own write timeout, i.e. until the client
/// hangs up. Each message asks the client for a `SET AR OK` ack.
fn flood_audio_rate(ws: &mut tungstenite::WebSocket<TcpStream>, done: &AtomicBool) {
    let _ = ws
        .get_ref()
        .set_write_timeout(Some(Duration::from_millis(500)));
    while !done.load(Ordering::Relaxed) {
        match ws.send(Message::binary(b"MSG audio_rate=12000".to_vec())) {
            Ok(()) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    }
}

/// AC2: a receiver that completes the upgrade, pings every 3 s and never
/// sends `sample_rate` ends `manta listen` at startup with the named error,
/// well inside 35 s. Before MAN-804 each ping reset the handshake's timeout
/// count, and the daemon was still running, silent, at 40 s.
#[test]
fn a_handshake_that_only_pings_fails_startup_with_the_named_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let kiwi_port = listener.local_addr().unwrap().port();
    let done = Arc::new(AtomicBool::new(false));
    let fake = std::thread::spawn({
        let done = done.clone();
        move || -> Result<(), String> {
            listener.set_nonblocking(true).map_err(|e| e.to_string())?;
            let deadline = Instant::now() + WAIT;
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if done.load(Ordering::Relaxed) || Instant::now() >= deadline {
                            return Err("manta never connected to the fake KiwiSDR".into());
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(e) => return Err(format!("accept: {e}")),
                }
            };
            // BSD/macOS sockets inherit the listener's non-blocking mode.
            stream.set_nonblocking(false).map_err(|e| e.to_string())?;
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .map_err(|e| e.to_string())?;
            let mut ws =
                tungstenite::accept(stream).map_err(|e| format!("WebSocket handshake: {e}"))?;
            ws.read().map_err(|e| format!("reading SET auth: {e}"))?;
            // Ping every 3 s and never send sample_rate.
            'session: while !done.load(Ordering::Relaxed) {
                if ws.send(Message::Ping(Vec::new().into())).is_err() {
                    break;
                }
                let next = Instant::now() + Duration::from_secs(3);
                while Instant::now() < next {
                    if done.load(Ordering::Relaxed) {
                        break 'session;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            Ok(())
        }
    });

    let launched = Instant::now();
    let mut child = spawn_manta(kiwi_port);
    let stderr = line_channel(child.0.stderr.take().expect("stderr piped"));
    let status = wait_bounded(&mut child.0, Duration::from_secs(35));
    let took = launched.elapsed();
    done.store(true, Ordering::Relaxed);
    let status = status.unwrap_or_else(|| {
        panic!(
            "manta listen was still running {took:?} after launch, at a handshake that only pings"
        )
    });
    assert!(
        !status.success(),
        "a handshake with no sample_rate must fail startup, got {status:?}"
    );
    // The process exited, so the channel drains to EOF promptly.
    expect_line(
        &stderr,
        &["KiwiSDR handshake timed out"],
        Duration::from_secs(10),
    );
    drop(child);
    fake.join().expect("the fake KiwiSDR panicked").unwrap();
}

/// AC7: a 64 KiB frame trickled one byte every 200 ms mid-stream is dropped
/// at the 10 s stall bound as a lost connection, and the input reconnects.
/// Before MAN-804 the one frame held the read, with no stall report and no
/// reconnect, for as long as the trickle lasted.
#[test]
fn a_frame_trickled_one_byte_at_a_time_is_dropped_and_reconnected() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let kiwi_port = listener.local_addr().unwrap().port();
    let done = Arc::new(AtomicBool::new(false));
    let (start_tx, start_rx) = mpsc::channel::<Instant>();
    let fake = std::thread::spawn({
        let done = done.clone();
        move || -> Result<(), String> {
            let mut ws = accept_kiwi_session(&listener, &done)?;
            let acceptor = start_acceptor(&listener, &done)?;
            let until = Instant::now() + STREAM_FOR;
            send_snd_frames(&mut ws, || {
                done.load(Ordering::Relaxed) || Instant::now() >= until
            });
            let tcp = ws.get_mut();
            tcp.set_nodelay(true).map_err(|e| e.to_string())?;
            // FIN, binary, 64-bit length 65,536, unmasked: at the
            // client's frame bound, so only the trickle can end it.
            if tcp.write_all(&[0x82, 0x7F, 0, 0, 0, 0, 0, 1, 0, 0]).is_ok() {
                let _ = start_tx.send(Instant::now());
                while !done.load(Ordering::Relaxed) {
                    if tcp.write_all(&[0]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            drop(ws);
            acceptor
                .join()
                .map_err(|_| "the reconnect acceptor panicked".to_string())?
        }
    });

    let mut child = spawn_manta(kiwi_port);
    let stderr = line_channel(child.0.stderr.take().expect("stderr piped"));

    let trickle_started = start_rx
        .recv_timeout(WAIT)
        .expect("the fake KiwiSDR never started the trickle");
    let lost = expect_line(
        &stderr,
        &["source kiwi lost", "KiwiSDR connection stalled"],
        WAIT,
    );
    let after = trickle_started.elapsed();
    assert!(
        after >= Duration::from_secs(9) && after <= Duration::from_secs(20),
        "the trickled connection was dropped {after:?} after the trickle began: {lost}"
    );
    expect_line_all(&stderr, &["source kiwi reconnected"], WAIT);
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "the daemon must still be running after the reconnect"
    );

    done.store(true, Ordering::Relaxed);
    drop(child);
    fake.join().expect("the fake KiwiSDR panicked").unwrap();
}

/// AC10: a receiver that stops reading and floods `audio_rate` makes the
/// client's `SET AR OK` write time out; the connection is lost with a
/// `send SET` error and the input reconnects. Before MAN-804 no write
/// timeout was set and the write blocked for ever.
#[test]
fn a_receiver_that_stops_reading_is_dropped_and_reconnected() {
    let listener = small_buffer_listener();
    let kiwi_port = listener.local_addr().unwrap().port();
    let done = Arc::new(AtomicBool::new(false));
    let (start_tx, start_rx) = mpsc::channel::<Instant>();
    let fake = std::thread::spawn({
        let done = done.clone();
        move || -> Result<(), String> {
            let mut ws = accept_kiwi_session(&listener, &done)?;
            let acceptor = start_acceptor(&listener, &done)?;
            let until = Instant::now() + STREAM_FOR;
            send_snd_frames(&mut ws, || {
                done.load(Ordering::Relaxed) || Instant::now() >= until
            });
            let _ = start_tx.send(Instant::now());
            flood_audio_rate(&mut ws, &done);
            drop(ws);
            acceptor
                .join()
                .map_err(|_| "the reconnect acceptor panicked".to_string())?
        }
    });

    let mut child = spawn_manta(kiwi_port);
    let stderr = line_channel(child.0.stderr.take().expect("stderr piped"));

    let flood_started = start_rx
        .recv_timeout(WAIT)
        .expect("the fake KiwiSDR never started the flood");
    let lost = expect_line(&stderr, &["source kiwi lost", "send SET"], WAIT);
    let after = flood_started.elapsed();
    assert!(
        after <= Duration::from_secs(20),
        "the blocked connection was dropped {after:?} after the flood began: {lost}"
    );
    expect_line_all(&stderr, &["source kiwi reconnected"], WAIT);
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "the daemon must still be running after the reconnect"
    );

    done.store(true, Ordering::Relaxed);
    drop(child);
    fake.join().expect("the fake KiwiSDR panicked").unwrap();
}

/// AC11: one SIGTERM sent 1 s into an `audio_rate` flood from a receiver
/// that stopped reading ends `manta listen` with status 0 within 15 s.
/// Before MAN-804 the blocked write held the source, and the daemon was
/// still running 30 s after the signal.
#[test]
#[cfg(unix)]
fn one_sigterm_ends_a_daemon_whose_receiver_stopped_reading() {
    let listener = small_buffer_listener();
    let kiwi_port = listener.local_addr().unwrap().port();
    let done = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let (start_tx, start_rx) = mpsc::channel::<Instant>();
    let fake = std::thread::spawn({
        let done = done.clone();
        let release = release.clone();
        move || -> Result<(), String> {
            // No reconnect acceptor: the signal, not a reconnect, must end
            // this run, and the listener stays open until the fake returns.
            let mut ws = accept_kiwi_session(&listener, &done)?;
            // Stream real SND until the test releases the flood, so the
            // daemon never sees a gap before it.
            send_snd_frames(&mut ws, || {
                done.load(Ordering::Relaxed) || release.load(Ordering::Relaxed)
            });
            if !done.load(Ordering::Relaxed) {
                let _ = start_tx.send(Instant::now());
                flood_audio_rate(&mut ws, &done);
            }
            drop(ws);
            Ok(())
        }
    });

    let mut child = spawn_manta(kiwi_port);
    let stderr = line_channel(child.0.stderr.take().expect("stderr piped"));
    // Printed after the stop handlers are installed (run_cmd.rs).
    expect_line(&stderr, &["manta: listening;"], WAIT);
    release.store(true, Ordering::Relaxed);
    let flood_started = start_rx
        .recv_timeout(WAIT)
        .expect("the fake KiwiSDR never started the flood");
    std::thread::sleep(
        (flood_started + Duration::from_secs(1)).saturating_duration_since(Instant::now()),
    );
    // SAFETY: `kill` has no memory-safety preconditions; the pid is our
    // own live child, which `KillOnDrop` has not yet reaped.
    let rc = unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(rc, 0, "kill(SIGTERM) failed");
    let signalled = Instant::now();
    let status = wait_bounded(&mut child.0, Duration::from_secs(15));
    let took = signalled.elapsed();
    done.store(true, Ordering::Relaxed);
    let status = status.unwrap_or_else(|| {
        panic!("manta listen was still running {took:?} after one SIGTERM, at a blocked write")
    });
    assert!(
        status.success(),
        "one SIGTERM must drain and exit 0, got {status:?} after {took:?}"
    );
    drop(child);
    fake.join().expect("the fake KiwiSDR panicked").unwrap();
}
