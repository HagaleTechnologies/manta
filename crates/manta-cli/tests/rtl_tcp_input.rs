//! MAN-732: the ticket's scenarios against a fake rtl_tcp server.
#[path = "man570/daemon.rs"]
mod daemon;
#[path = "common/rtl_tcp.rs"]
mod rtl_tcp;
use num_complex::Complex32;
use rtl_tcp::{command, FakeRtlTcp, Script};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// "CQ CQ DE W1AW W1AW" at -20 kHz from a 14,050,000 Hz centre, 240 kS/s.
fn w1aw(duration_s: f64) -> Vec<Complex32> {
    let mut spec = manta_testkit::vectors::VectorSpec {
        fs: 240_000.0,
        duration_s,
        center_freq_hz: 14_050_000.0,
        ..manta_testkit::vectors::v1()
    };
    spec.signals[0].text = "CQ CQ DE W1AW W1AW".into();
    spec.signals[0].offset_hz = -20_000.0;
    manta_testkit::vectors::render(&spec).unwrap().samples
}

fn config(dir: &std::path::Path, port: u16, extra: &str) -> std::path::PathBuf {
    let cfg = dir.join("station.toml");
    std::fs::write(
        &cfg,
        format!(
            "[input]\ntype = \"rtl_tcp\"\nhost = \"127.0.0.1\"\nport = {port}\nfreq_hz = 14050000\nrate_hz = 240000\n{extra}"
        ),
    )
    .unwrap();
    cfg
}

/// The scenario's commands: direct sampling off, 240,000 S/s, 14,050,000 Hz,
/// manual gain mode and 30.0 dB.
fn scenario_commands() -> Vec<u8> {
    let bytes = [
        0x09, 0, 0, 0, 0, 0x02, 0x00, 0x03, 0xa9, 0x80, 0x01, 0x00, 0xd6, 0x62, 0xd0, 0x03, 0, 0,
        0, 1, 0x04, 0, 0, 0x01, 0x2c,
    ];
    let mut built = command(0x09, 0);
    built.extend(command(0x02, 240_000));
    built.extend(command(0x01, 14_050_000));
    built.extend(command(0x03, 1));
    built.extend(command(0x04, 300));
    assert_eq!(built, bytes);
    bytes.to_vec()
}

/// `manta run --config <cfg> --json`, collecting spots until `done` says
/// stop or `timeout` passes; returns the spots and stderr.
fn run_collecting(
    cfg: &std::path::Path,
    timeout: Duration,
    done: impl Fn(&[serde_json::Value]) -> bool,
) -> (Vec<serde_json::Value>, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_manta"))
        .args(["run", "--config"])
        .arg(cfg)
        .arg("--json")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                if let Some(spot) = v.get("spot") {
                    if tx.send(spot.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let end = Instant::now() + timeout;
    let mut spots = Vec::new();
    while !done(&spots) {
        let left = end.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(spot) => spots.push(spot),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    (spots, String::from_utf8_lossy(&output.stderr).into_owned())
}

fn near(spot: &serde_json::Value, hz: f64) -> bool {
    spot["dxCall"] == "W1AW" && (spot["frequency"].as_f64().unwrap() - hz).abs() <= 50.0
}

#[test]
fn rtl_tcp_spots_w1aw_within_50_hz_of_14030000() {
    let mut fake = FakeRtlTcp::start(Script {
        samples: w1aw(30.0),
        speed: 2.0,
        ..Script::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), fake.port, "gain_db = 30.0\n");
    let (spots, stderr) = run_collecting(&cfg, Duration::from_secs(30), |s| !s.is_empty());
    fake.finish();
    let spot = spots
        .first()
        .unwrap_or_else(|| panic!("no rtl_tcp spot; {stderr}"));
    assert_eq!(spot["dxCall"], "W1AW", "{spot}");
    assert!(near(spot, 14_030_000.0), "{spot}");
    let sessions = fake.sessions.lock().unwrap().clone();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].commands, scenario_commands(), "{sessions:?}");
    assert!(
        stderr.contains(&format!(
            "rtl_tcp 127.0.0.1:{} (tuner R820T, 29 gain steps)",
            fake.port
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains("tuned to 14050000 Hz; IQ at 240000 S/s, resampled to 192000 S/s"),
        "{stderr}"
    );
}

#[test]
fn rtl_tcp_check_reports_the_rf_frequency_behind_an_upconverter() {
    let mut fake = FakeRtlTcp::start(Script {
        silence_s: 30.0,
        expected_commands: 15,
        ..Script::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), fake.port, "freq_offset_hz = 125000000\n");
    let out = Command::new(env!("CARGO_BIN_EXE_manta"))
        .args(["check", "--config"])
        .arg(&cfg)
        .args(["--duration", "2"])
        .output()
        .unwrap();
    fake.finish();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}\n{err}");
    assert!(text.contains("Source: rtl_tcp"), "{text}");
    assert!(text.contains("Center frequency: 14050000 Hz"), "{text}");
    assert!(text.contains("Stream sample rate: 192000 Hz"), "{text}");
    let mut expected = command(0x09, 0);
    expected.extend(command(0x02, 240_000));
    expected.extend(command(0x01, 139_050_000));
    let sessions = fake.sessions.lock().unwrap().clone();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].commands, expected, "{sessions:?}");
    assert!(
        err.contains("tuner at 139050000 Hz for 14050000 Hz (freq_offset_hz 125000000)"),
        "{err}"
    );
}

#[cfg(unix)]
#[test]
fn rtl_tcp_restart_reconnects_within_30_s_configures_again_and_records_one_gap() {
    use manta_input::recording_format::MetadataRecord;
    let fake = FakeRtlTcp::start(Script {
        silence_s: 60.0,
        restart: true,
        ..Script::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let recording = dir.path().join("capture.cf32");
    let cfg = dir.path().join("station.toml");
    std::fs::write(&cfg,format!("[server]\nstation_callsign = \"W1AW\"\nbind_addr = \"127.0.0.1\"\nmetrics_bind_addr = \"127.0.0.1\"\ntelnet_port = 0\njson_port = 0\nmetrics_port = 0\n[input]\ntype = \"rtl_tcp\"\nhost = \"127.0.0.1\"\nport = {}\nfreq_hz = 14050000\nrate_hz = 240000\ngain_db = 30.0\nrecord_iq = \"{}\"\n",fake.port,recording.display())).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_manta"));
    cmd.args(["run", "--config"]).arg(&cfg);
    let mut daemon = daemon::spawn_daemon_reporting_ports(cmd, Duration::from_secs(10));
    daemon.next_line_containing(&["source rtl_tcp lost:"], Duration::from_secs(10));
    daemon.next_line_containing(
        &["source rtl_tcp reconnected after"],
        Duration::from_secs(20),
    );
    let sessions = fake.sessions.lock().unwrap().clone();
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    assert_eq!(sessions[0].commands, scenario_commands(), "{sessions:?}");
    assert_eq!(sessions[1].commands, scenario_commands(), "{sessions:?}");
    let closed = fake.closed_at.lock().unwrap().unwrap();
    let configured = sessions[1].configured_at.unwrap();
    assert!(configured.duration_since(closed) < Duration::from_secs(30));
    let addr = format!("127.0.0.1:{}", daemon.ports.metrics);
    let out = Command::new(env!("CARGO_BIN_EXE_manta"))
        .args(["status", "--addr", &addr, "--json"])
        .output()
        .unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let row = doc["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "rtl_tcp")
        .unwrap_or_else(|| panic!("no rtl_tcp row: {doc}"));
    assert_eq!(row["healthy"], true, "{row}");
    assert_eq!(row["losses_total"], 1, "{row}");
    assert_eq!(
        unsafe { libc::kill(daemon.child().id() as i32, libc::SIGINT) },
        0
    );
    let status = daemon.child().wait().unwrap();
    assert!(status.success(), "{}", daemon.stderr_so_far());
    let metadata = std::fs::read_to_string(manta_input::metadata_path(&recording)).unwrap();
    let gaps: Vec<_> = metadata
        .lines()
        .filter_map(|line| serde_json::from_str::<MetadataRecord>(line).ok())
        .filter_map(|record| match record {
            MetadataRecord::Gap {
                missing_samples,
                spliced,
                ..
            } => Some((missing_samples, spliced)),
            _ => None,
        })
        .collect();
    assert_eq!(gaps.len(), 1, "{metadata}");
    assert!(gaps[0].0 > 0 && !gaps[0].1, "{metadata}");
    // The outage the fake saw, at the 192,000 S/s manta decodes at.
    let measured = (configured.duration_since(closed).as_secs_f64() * 192_000.0).round() as u64;
    assert!(
        gaps[0].0.abs_diff(measured) <= 192_000,
        "recorded {} vs measured {measured}; {metadata}",
        gaps[0].0
    );
}

#[test]
fn rtl_tcp_refuses_a_server_that_is_not_rtl_tcp() {
    let mut fake = FakeRtlTcp::start_foreign(b"SSH-2.0-OpenSSH_9.6\r\n");
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), fake.port, "gain_db = 30.0\n");
    let mut child = Command::new(env!("CARGO_BIN_EXE_manta"))
        .args(["run", "--config"])
        .arg(&cfg)
        .arg("--json")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(15);
    let exited = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= end {
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if exited.is_none() {
        let _ = child.kill();
    }
    let output = child.wait_with_output().unwrap();
    fake.finish();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let status = exited.unwrap_or_else(|| panic!("manta did not exit within 15 s; {stderr}"));
    assert_eq!(status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!(
            "rtl_tcp server 127.0.0.1:{} is not an rtl_tcp server: it sent \"SSH-\" (53 53 48 2d) where rtl_tcp sends \"RTL0\"; check host and port",
            fake.port
        )),
        "{stderr}"
    );
    assert!(!stdout.contains("\"spot\""), "{stdout}");
    let received = fake.received.lock().unwrap().clone();
    assert!(received.is_empty(), "manta sent {received:02x?}");
}
