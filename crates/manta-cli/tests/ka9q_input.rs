//! MAN-140 acceptance: manta decodes and spots from a ka9q-radio (radiod)
//! multicast IQ channel the same way it does from any other `IqSource`.
//!
//! A fake radiod in this process sends radiod's wire format (status TLV
//! packets to `group:5006`, RTP IQ to `group:port`) over loopback multicast
//! with TTL 0, and a real `manta` child joins the group. Gated to Linux and
//! macOS (D19 in docs/DECISIONS/2026-10-13-man140-ka9q-radio-input.md):
//! loopback multicast is unverified on Windows CI.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod common;
#[path = "man570/daemon.rs"]
mod daemon;
use common::manta;
use daemon::spawn_daemon_reporting_ports;

use common::ka9q::*;

use manta_input::ka9q::wire::ChannelStatus;
use num_complex::Complex32;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The single spot of `manta run --source <wav> --source-iq --json`: its
/// call, frequency and `sampleTs`.
fn file_replay_spot(wav: &Path) -> (String, f64, u64) {
    let out = manta()
        .args(["run", "--source"])
        .arg(wav)
        .args(["--source-iq", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let spots: Vec<serde_json::Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v.get("spot").cloned())
        .collect();
    assert_eq!(spots.len(), 1, "file replay spots: {spots:?}");
    (
        spots[0]["dxCall"].as_str().unwrap().to_string(),
        spots[0]["frequency"].as_f64().unwrap(),
        spots[0]["sampleTs"].as_u64().unwrap(),
    )
}

/// Gherkin (MAN-140):
///   Given ka9q-radio is streaming IQ over an RTP multicast group
///   When manta is configured to join that group as its input source
///   Then it decodes and spots from that stream the same way it does from
///   any other IqSource
#[test]
fn ka9q_stream_spots_w1aw_like_the_file_replay() {
    // Drop the packet at 25.0 s (after the spot).
    let skip = (25.0 * RATE as f64 / PER_PACKET as f64) as usize;
    let run = run_against_fake(skip..skip + 1);
    assert_eq!(run.spot["dxCall"].as_str(), Some(run.file_call.as_str()));
    assert_eq!(run.file_call, "W1AW");
    let freq = run.spot["frequency"].as_f64().unwrap();
    assert!(
        (freq - run.file_freq).abs() <= 1.0,
        "ka9q spot at {freq} Hz, file replay at {} Hz",
        run.file_freq
    );
    assert_eq!(
        metric_value(&run.metrics, r#"manta_source_health{source="ka9q"}"#),
        Some(1),
        "{}",
        run.metrics
    );
    assert!(
        metric_value(
            &run.metrics,
            r#"manta_input_dropped_packets_total{source="ka9q"}"#
        )
        .unwrap_or(0)
            >= 1,
        "{}",
        run.metrics
    );
    assert!(
        metric_value(
            &run.metrics,
            r#"manta_input_gaps_detected_total{source="ka9q"}"#
        )
        .unwrap_or(0)
            >= 1,
        "{}",
        run.metrics
    );
    assert!(!run.stderr.contains("source ka9q lost:"), "{}", run.stderr);
}

/// Gherkin (MAN-529):
///   Given a ka9q-radio multicast source
///   When RTP sequence numbers skip
///   Then the lost samples are reported through the same interface and the
///   spot after the loss keeps its gap-free time
///
/// 33 packets (5,940 samples, about 62 ms) are dropped from 3.0 s, the span
/// protocol 2's acceptance test drops. Before MAN-529 the spot came out
/// 5,888 samples early (measured).
#[test]
fn ka9q_lost_packets_keep_the_spot_clock_true() {
    let run = run_against_fake(1600..1633);
    assert_eq!(run.spot["dxCall"].as_str(), Some("W1AW"), "{}", run.stderr);
    assert_eq!(run.file_call, "W1AW");
    let live_ts = run.spot["sampleTs"].as_u64().unwrap();
    assert!(
        live_ts.abs_diff(run.file_ts) <= 256,
        "live sampleTs {live_ts}, file replay {} (one hop is 256)",
        run.file_ts
    );
    let freq = run.spot["frequency"].as_f64().unwrap();
    assert!(
        (freq - run.file_freq).abs() <= 25.0,
        "ka9q spot at {freq} Hz, file replay at {} Hz",
        run.file_freq
    );
    assert!(
        metric_value(
            &run.metrics,
            r#"manta_input_dropped_packets_total{source="ka9q"}"#
        )
        .unwrap_or(0)
            >= 33,
        "{}",
        run.metrics
    );
    assert!(!run.stderr.contains("source ka9q lost:"), "{}", run.stderr);
}

/// One `manta run --ka9q-group ... --json` against the fake streaming V1 at
/// 2x real time with the packets in `skip` dropped, beside the file replay.
struct FakeRun {
    file_call: String,
    file_freq: f64,
    file_ts: u64,
    spot: serde_json::Value,
    metrics: String,
    stderr: String,
    status: serde_json::Value,
}

#[test]
fn reported_radio_settings_follow_the_selected_ka9q_input() {
    let run = run_against_fake(1600..1601);
    let row = &run.status["input_levels"][0];
    assert_eq!(row["name"], "ka9q");
    let settings = row["settings"].as_array().unwrap();
    for (name, value) in [("rf_gain", 12.0), ("attenuator", 6.0), ("lna_gain", 4.0)] {
        assert!(
            settings
                .iter()
                .any(|s| s["name"] == name && s["value"] == value && s["provenance"] == "reported"),
            "{settings:?}"
        );
    }
}

fn run_against_fake(skip: std::ops::Range<usize>) -> FakeRun {
    let dir = tempfile::tempdir().unwrap();
    let wav = v1_fixture(dir.path());
    let (file_call, file_freq, file_ts) = file_replay_spot(&wav);
    let samples = Arc::new(wav_samples(&wav));

    let group = unique_group();
    let data_port = free_udp_port();
    let mut radio_status = channel_status(group, data_port, false);
    radio_status.rf_gain = Some(12.0);
    radio_status.rf_atten = Some(6.0);
    radio_status.lna_gain = Some(4);
    let mut fake = FakeRadiod::status_only(group, radio_status);

    // MAN-570: port 0 on every listener; the ports the daemon really
    // bound come from its `listening:` banner.
    let cfg = dir.path().join("manta.toml");
    std::fs::write(
        &cfg,
        "[server]\nstation_callsign = \"W1AW\"\nbind_addr = \"127.0.0.1\"\nmetrics_bind_addr = \"127.0.0.1\"\ntelnet_port = 0\njson_port = 0\nmetrics_port = 0\n",
    )
    .unwrap();
    let mut cmd = manta();
    cmd.args(["run", "--ka9q-group"])
        .arg(group.to_string())
        .args(["--ka9q-port", &data_port.to_string(), "--json", "--config"])
        .arg(&cfg)
        .stdout(Stdio::piped());
    let mut daemon = spawn_daemon_reporting_ports(cmd, Duration::from_secs(30));
    let stdout = daemon.child().stdout.take().unwrap();
    let (spot_tx, spot_rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                if let Some(s) = v.get("spot") {
                    let _ = spot_tx.send(s.clone());
                }
            }
        }
    });
    // The ready line, on the stderr the helper keeps for the final check.
    daemon.next_line_containing(&[READY_MARKER], Duration::from_secs(30));

    // The source has joined and accepted the status: start RTP from sample
    // 0 at 2x real time, dropping the packets in `skip`.
    let (done_tx, done_rx) = mpsc::channel();
    fake.stream(group, data_port, samples, 2.0, Some(skip), false, done_tx);

    let spot = spot_rx
        .recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|_| panic!("no spot within 60 s; stderr:\n{}", daemon.stderr_so_far()));

    done_rx.recv_timeout(Duration::from_secs(60)).unwrap();
    // Let the last packets and a metrics tick land.
    let deadline = Instant::now() + Duration::from_secs(10);
    let body = loop {
        let body = scrape_metrics(daemon.ports.metrics).unwrap_or_default();
        let ok = metric_value(&body, r#"manta_source_health{source="ka9q"}"#) == Some(1)
            && metric_value(&body, r#"manta_input_dropped_packets_total{source="ka9q"}"#)
                .unwrap_or(0)
                >= 1
            && metric_value(&body, r#"manta_input_gaps_detected_total{source="ka9q"}"#)
                .unwrap_or(0)
                >= 1;
        if ok || Instant::now() >= deadline {
            break body;
        }
        thread::sleep(Duration::from_millis(200));
    };
    let stderr = daemon.stderr_so_far();
    let status = {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", daemon.ports.metrics)).unwrap();
        stream
            .write_all(b"GET /status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        serde_json::from_str(reply.split("\r\n\r\n").nth(1).unwrap()).unwrap()
    };
    FakeRun {
        file_call,
        file_freq,
        file_ts,
        spot,
        metrics: body,
        stderr,
        status,
    }
}

/// Runs `manta check --ka9q-group <group> --ka9q-port <port> --duration 1`
/// against a fake looping V1's first 3 s at 1x.
fn check_against_fake(agc: bool) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let wav = v1_fixture(dir.path());
    let mut samples = wav_samples(&wav);
    samples.truncate(3 * RATE as usize);
    let group = unique_group();
    let data_port = free_udp_port();
    let mut fake = FakeRadiod::status_only(group, channel_status(group, data_port, agc));
    let (done_tx, _done_rx) = mpsc::channel();
    fake.stream(
        group,
        data_port,
        Arc::new(samples),
        1.0,
        None,
        true,
        done_tx,
    );
    let out = manta()
        .args(["check", "--ka9q-group"])
        .arg(group.to_string())
        .args(["--ka9q-port", &data_port.to_string(), "--duration", "1"])
        .output()
        .unwrap();
    drop(fake);
    out
}

#[test]
fn ka9q_check_reports_the_channel_rate_frequency_and_passband() {
    let out = check_against_fake(false);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    for want in [
        "Source: ka9q",
        "Stream sample rate: 96000 Hz",
        "Center frequency: 14000000 Hz",
        "Passband offsets: -45000 to 45000 Hz",
    ] {
        assert!(stdout.contains(want), "missing {want:?} in:\n{stdout}");
    }
    assert!(!stderr.contains("has AGC on"), "{stderr}");
}

#[test]
fn ka9q_without_radiod_fails_naming_ttl() {
    let t = Instant::now();
    let out = manta()
        .args(["check", "--ka9q-group"])
        .arg(unique_group().to_string())
        .args(["--ka9q-port", &free_udp_port().to_string()])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(t.elapsed() < Duration::from_secs(20));
    assert!(stderr.contains("no ka9q-radio status from"), "{stderr}");
    assert!(stderr.contains("ttl"), "{stderr}");
}

#[test]
fn ka9q_warns_when_the_channel_has_agc_on() {
    let out = check_against_fake(true);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("has AGC on; set agc = off"), "{stderr}");
}

/// D13: a radiod retune ends `run` with exit 1, with or without
/// `--dial-freq-hz`. The override must not hide the retune from
/// `ReconnectingSource`'s reopen check, or spots would be published against
/// the old frequency.
#[test]
fn ka9q_retune_ends_run_even_with_a_dial_override() {
    for dial in [None, Some("14000000")] {
        let group = unique_group();
        let data_port = free_udp_port();
        let mut rtp = FakeRadiod {
            stop: Arc::new(AtomicBool::new(false)),
            threads: Vec::new(),
        };
        let (done_tx, _done_rx) = mpsc::channel();
        rtp.stream(
            group,
            data_port,
            Arc::new(vec![Complex32::new(0.01, 0.0); RATE as usize]),
            1.0,
            None,
            true,
            done_tx,
        );
        let status_a = FakeRadiod::status_only(group, channel_status(group, data_port, false));

        let mut cmd = manta();
        cmd.args(["run", "--ka9q-group"])
            .arg(group.to_string())
            .args(["--ka9q-port", &data_port.to_string()])
            .args(["--ka9q-ssrc", &SSRC.to_string()]);
        if let Some(hz) = dial {
            cmd.args(["--dial-freq-hz", hz]);
        }
        let mut child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut guard = ChildGuard(child);
        let err_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let (ready_tx, ready_rx) = mpsc::channel();
        let reader = {
            let err_lines = err_lines.clone();
            thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if line.contains(READY_MARKER) {
                        let _ = ready_tx.send(());
                    }
                    err_lines.lock().unwrap().push(line);
                }
            })
        };
        ready_rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| {
                panic!(
                    "dial {dial:?}: manta never printed {READY_MARKER:?}; stderr:\n{}",
                    err_lines.lock().unwrap().join("\n")
                )
            });

        // Retune the channel in "radiod": 14000.0 kHz to 14050.0 kHz.
        drop(status_a);
        let _status_b = FakeRadiod::status_only(
            group,
            ChannelStatus {
                radio_frequency_hz: Some(14_050_000.0),
                ..channel_status(group, data_port, false)
            },
        );

        let deadline = Instant::now() + Duration::from_secs(30);
        let code = loop {
            if let Some(status) = guard.0.try_wait().unwrap() {
                break status.code();
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(100));
        };
        if code.is_some() {
            let _ = reader.join();
        }
        let err = err_lines.lock().unwrap().join("\n");
        assert_eq!(code, Some(1), "dial {dial:?}: stderr:\n{err}");
        assert!(
            err.contains("retuned from 14000.0 kHz to 14050.0 kHz"),
            "dial {dial:?}: {err}"
        );
        assert!(
            err.contains("source ka9q reopened with a different center frequency"),
            "dial {dial:?}: {err}"
        );
    }
}

/// MAN-334: a ka9q-radio channel has no configured centre or passband, so
/// calibrate plans on what radiod reports once joined -- the re-plan after
/// open that every source gets.
#[test]
fn ka9q_calibrate_plans_on_the_frequency_radiod_reports() {
    let group = unique_group();
    let data_port = free_udp_port();
    let status = ChannelStatus {
        radio_frequency_hz: Some(7_030_000.0),
        ..channel_status(group, data_port, false)
    };
    let fake = FakeRadiod::status_only(group, status);
    let out = manta()
        .args(["calibrate", "--ka9q-group"])
        .arg(group.to_string())
        .args(["--ka9q-port", &data_port.to_string(), "--duration", "10"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    drop(fake);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "no known reference frequency is usable in this receiver's passband \
             (6985000.0 to 7075000.0 Hz)"
        ),
        "{stderr}"
    );
}
