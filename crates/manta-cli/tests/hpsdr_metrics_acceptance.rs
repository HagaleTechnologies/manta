//! MAN-56 acceptance:
//!   Given manta is running with an HPSDR/Hermes input source
//!   When packets are dropped, gapped, or discarded as malformed
//!   Then those counts are visible on the Prometheus /metrics endpoint
//!     without needing to attach a debugger or read gap_stats() from code
//!
//! No hardware is used: a fake HPSDR device on a loopback UDP socket drips
//! malformed datagrams at a real `manta run` child process, and this
//! test scrapes the real `/metrics` HTTP endpoint. Feasible without a
//! valid Metis packet (which would mean duplicating `manta-input`'s
//! private protocol-framing test helpers): `MAX_CONSECUTIVE_MALFORMED` is
//! 10 000 and `MAX_CONSECUTIVE_TIMEOUTS` is 40 * 250 ms
//! (`crates/manta-input/src/hpsdr.rs`), and a `recv()` that returns a
//! malformed datagram is not a timeout, so a drip of one garbage datagram
//! every 100 ms keeps the daemon alive for tens of minutes -- orders of
//! magnitude more headroom than this test needs.

#[path = "man570/daemon.rs"]
mod daemon;
#[path = "common/launch.rs"]
mod launch;
use daemon::spawn_daemon_reporting_ports;
use launch::manta;

use std::io::{Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// A Metis packet's wire length (`manta_input::hpsdr`'s
/// `METIS_HEADER_LEN` + `USB_FRAMES_PER_PACKET` * `USB_FRAME_LEN` = 8 + 2 *
/// 512), mirrored here as a literal rather than imported: those constants
/// are private to `manta-input`, and this test only needs a datagram the
/// same size as a real one -- any content that fails the USB sync-byte
/// check at that length is equally "malformed" to the framing validator.
const FAKE_METIS_PACKET_LEN: usize = 1032;

/// Stops and joins the fake-device thread on drop, so a failing assert
/// never leaks it into the CI runner.
struct DeviceGuard {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for DeviceGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// The value trailing a Prometheus sample line whose text starts with
/// `metric_with_labels` (e.g. `manta_input_malformed_packets_total{source="hpsdr"}`).
fn metric_value(body: &str, metric_with_labels: &str) -> Option<u64> {
    let prefix = format!("{metric_with_labels} ");
    body.lines()
        .find(|l| l.starts_with(prefix.as_str()))
        .and_then(|l| l.strip_prefix(prefix.as_str()))
        .and_then(|v| v.trim().parse().ok())
}

fn scrape_metrics(port: u16) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .ok()?;
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .ok()?;
    let mut body = String::new();
    stream.read_to_string(&mut body).ok()?;
    Some(body)
}

#[test]
fn malformed_hpsdr_datagrams_are_visible_on_the_metrics_endpoint() {
    // 1. Fake device: a loopback UDP socket that discards whatever the
    //    daemon sends it (the initial C&C/start-command burst, ongoing
    //    keepalives) and drips one 1032-byte garbage datagram back every
    //    100 ms until stopped. Never sends a valid Metis packet, so
    //    `manta_source_health{source="hpsdr"}` must stay 0 for the life of
    //    the test -- asserted below as a bonus MAN-55 regression guard.
    let device_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    device_socket
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let device_port = device_socket.local_addr().unwrap().port();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let handle = thread::spawn(move || {
        let mut client_addr = None;
        // First drip fires as soon as a client address is known -- see the
        // unconditional `>= Duration::from_millis(100)` check below, which
        // an elapsed() of ~0 immediately satisfies on the very first loop
        // iteration once `client_addr` is `Some`.
        let mut last_drip = Instant::now() - Duration::from_millis(100);
        let mut buf = [0u8; 65536];
        while !stop_thread.load(Ordering::Relaxed) {
            if let Ok((_, addr)) = device_socket.recv_from(&mut buf) {
                client_addr = Some(addr);
            }
            if let Some(addr) = client_addr {
                if last_drip.elapsed() >= Duration::from_millis(100) {
                    let garbage = [0xFFu8; FAKE_METIS_PACKET_LEN];
                    let _ = device_socket.send_to(&garbage, addr);
                    last_drip = Instant::now();
                }
            }
        }
    });
    let _device_guard = DeviceGuard {
        stop,
        handle: Some(handle),
    };

    // 2. Config: port 0 on every listener, the ports the daemon really
    //    bound come from its `listening:` banner (MAN-570: a released
    //    port number can be claimed by another process first).
    let mut cfg_file = tempfile::NamedTempFile::new().unwrap();
    cfg_file
        .write_all(
            r#"
        [server]
        station_callsign = "W1AW"
        bind_addr = "127.0.0.1"
        telnet_port = 0
        json_port = 0
        metrics_port = 0
        "#
            .as_bytes(),
        )
        .unwrap();
    cfg_file.flush().unwrap();

    // 3. Spawn the daemon as a real child process against the fake device,
    //    and wait for the banner that names the ports it bound.
    let mut cmd = manta();
    cmd.arg("run")
        .arg("--hpsdr-host")
        .arg("127.0.0.1")
        .arg("--hpsdr-port")
        .arg(device_port.to_string())
        .arg("--hpsdr-freq")
        .arg("14025000")
        .arg("--hpsdr-rate")
        .arg("192000")
        .arg("--config")
        .arg(cfg_file.path())
        .stdout(Stdio::null());
    let _daemon = spawn_daemon_reporting_ports(cmd, Duration::from_secs(20));
    let metrics_port = _daemon.ports.metrics;

    // 4. Poll /metrics for up to 20 s, succeeding as soon as the
    //    malformed-packet counter is observed > 0. Polling a monotonic
    //    counter to a threshold (rather than asserting an exact value
    //    once) is what keeps this non-flaky under CI scheduling jitter --
    //    the test should finish in ~1-2s; the 20s budget is headroom, not
    //    the expected runtime.
    let malformed_metric = r#"manta_input_malformed_packets_total{source="hpsdr"}"#;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last_body = String::new();
    loop {
        if let Some(body) = scrape_metrics(metrics_port) {
            let malformed = metric_value(&body, malformed_metric);
            last_body = body;
            if malformed.unwrap_or(0) > 0 {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "malformed packets never became visible on /metrics within 20s; last scrape:\n{last_body}"
        );
        thread::sleep(Duration::from_millis(100));
    }

    // 5. Assert on the winning body.
    assert!(
        metric_value(&last_body, malformed_metric).unwrap_or(0) > 0,
        "body: {last_body}"
    );
    assert_eq!(
        metric_value(
            &last_body,
            r#"manta_input_dropped_packets_total{source="hpsdr"}"#
        ),
        Some(0),
        "the series must exist (eager publish, MAN-56 D6) even at zero -- \
         no valid Metis packet ever arrived, so nothing should be flagged \
         dropped/gapped: {last_body}"
    );
    assert_eq!(
        metric_value(
            &last_body,
            r#"manta_input_gaps_detected_total{source="hpsdr"}"#
        ),
        Some(0),
        "body: {last_body}"
    );
    assert_eq!(
        metric_value(&last_body, r#"manta_source_health{source="hpsdr"}"#),
        Some(0),
        "no valid Metis packet was ever sent -- MAN-55's semantics must still hold: {last_body}"
    );
}

/// One valid protocol-1 Metis IQ packet (the multi-input fake radio's
/// `iq_packet` shape, MAN-634): the IQ endpoint 6 header, `seq` in the
/// counter bytes 4-7, and both USB frames' sync words. Sample payload is
/// zeros -- this test reads counters, not IQ.
fn metis_iq_packet(seq: u32) -> [u8; FAKE_METIS_PACKET_LEN] {
    let mut packet = [0u8; FAKE_METIS_PACKET_LEN];
    packet[..4].copy_from_slice(&[0xEF, 0xFE, 0x01, 0x06]);
    packet[4..8].copy_from_slice(&seq.to_be_bytes());
    for base in [8, 8 + 512] {
        packet[base..base + 3].fill(0x7F);
    }
    packet
}

/// MAN-634 acceptance:
///   Given manta is running with an HPSDR/Hermes input source
///   When Metis packets are lost between two received packets
///   Then the lost samples are visible on the Prometheus /metrics endpoint
/// No hardware: a loopback fake radio drips valid packets whose sequence
/// counter jumps by 2 (one datagram lost per arrival), and this test
/// scrapes the real `/metrics` HTTP endpoint of a real `manta run`.
#[test]
fn lost_hpsdr_samples_are_visible_on_the_metrics_endpoint() {
    let device_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    device_socket
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let device_port = device_socket.local_addr().unwrap().port();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let handle = thread::spawn(move || {
        let mut client_addr = None;
        let mut seq = 0u32;
        let mut last_drip = Instant::now() - Duration::from_millis(100);
        let mut buf = [0u8; 65536];
        while !stop_thread.load(Ordering::Relaxed) {
            if let Ok((_, addr)) = device_socket.recv_from(&mut buf) {
                client_addr = Some(addr);
            }
            if let Some(addr) = client_addr {
                if last_drip.elapsed() >= Duration::from_millis(100) {
                    // Each arrival jumps the counter by 2: one datagram
                    // (126 samples at the 192 kHz single-DDC rate) lost.
                    seq = seq.wrapping_add(2);
                    let _ = device_socket.send_to(&metis_iq_packet(seq), addr);
                    last_drip = Instant::now();
                }
            }
        }
    });
    let _device_guard = DeviceGuard {
        stop,
        handle: Some(handle),
    };

    let mut cfg_file = tempfile::NamedTempFile::new().unwrap();
    cfg_file
        .write_all(
            r#"
        [server]
        station_callsign = "W1AW"
        bind_addr = "127.0.0.1"
        telnet_port = 0
        json_port = 0
        metrics_port = 0
        "#
            .as_bytes(),
        )
        .unwrap();
    cfg_file.flush().unwrap();

    let mut cmd = manta();
    cmd.arg("run")
        .arg("--hpsdr-host")
        .arg("127.0.0.1")
        .arg("--hpsdr-port")
        .arg(device_port.to_string())
        .arg("--hpsdr-freq")
        .arg("14025000")
        .arg("--hpsdr-rate")
        .arg("192000")
        .arg("--config")
        .arg(cfg_file.path())
        .stdout(Stdio::null());
    let _daemon = spawn_daemon_reporting_ports(cmd, Duration::from_secs(20));
    let metrics_port = _daemon.ports.metrics;

    // Poll /metrics for up to 20 s: the lost-samples counter must rise
    // past zero (10 gaps/s x 126 samples at the drip's cadence).
    let lost_metric = r#"manta_input_lost_samples_total{source="hpsdr"}"#;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last_body = String::new();
    loop {
        if let Some(body) = scrape_metrics(metrics_port) {
            last_body = body;
            if metric_value(&last_body, lost_metric).unwrap_or(0) > 0 {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "lost samples never became visible on /metrics within 20s; last scrape:\n{last_body}"
        );
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        metric_value(&last_body, lost_metric).unwrap_or(0) > 0,
        "body: {last_body}"
    );
    // The loss is sequence-proven, so the dropped-packet counter rose too.
    assert!(
        metric_value(
            &last_body,
            r#"manta_input_dropped_packets_total{source="hpsdr"}"#
        )
        .unwrap_or(0)
            > 0,
        "body: {last_body}"
    );
    assert_eq!(
        metric_value(&last_body, r#"manta_source_health{source="hpsdr"}"#),
        Some(1),
        "valid Metis packets arrived, so the source is healthy: {last_body}"
    );
}
