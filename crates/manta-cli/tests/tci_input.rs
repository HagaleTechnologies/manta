//! MAN-733: the ticket's scenarios against a fake TCI server.
#[path = "common/tci.rs"]
mod tci;
use num_complex::Complex32;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tci::{FakeTci, Script};

/// "CQ CQ DE W1AW W1AW" at -20 kHz from a 14,050,000 Hz centre, 96 kS/s.
fn w1aw(duration_s: f64) -> Vec<Complex32> {
    let mut spec = manta_testkit::vectors::VectorSpec {
        fs: 96_000.0,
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
        format!("[input]\ntype = \"tci\"\nhost = \"127.0.0.1\"\nport = {port}\n{extra}"),
    )
    .unwrap();
    cfg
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
fn tci_spots_w1aw_within_50_hz_of_14030000() {
    let mut fake = FakeTci::start(Script {
        samples: w1aw(30.0),
        speed: 2.0,
        ..Script::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), fake.port, "");
    let (spots, stderr) = run_collecting(&cfg, Duration::from_secs(30), |s| !s.is_empty());
    fake.finish();
    let spot = spots
        .first()
        .unwrap_or_else(|| panic!("no TCI spot; {stderr}"));
    assert_eq!(spot["dxCall"], "W1AW", "{spot}");
    assert!(near(spot, 14_030_000.0), "{spot}");
    let texts = fake.texts.lock().unwrap().clone();
    assert_eq!(
        texts.first().map(String::as_str),
        Some("iq_start:0;"),
        "{texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.starts_with("iq_samplerate")),
        "{texts:?}"
    );
    assert!(
        stderr.contains(&format!("TCI 127.0.0.1:{}", fake.port)),
        "{stderr}"
    );
    assert!(
        stderr.contains("centre 14050000 Hz; IQ at 96000 S/s as found"),
        "{stderr}"
    );
}

#[test]
fn tci_follows_a_dial_turn_and_no_spot_mixes_the_two_centres() {
    const SETTLE: u64 = 9_600;
    let half = w1aw(24.0);
    let mut samples = half.clone();
    samples.extend_from_slice(&half);
    let mut fake = FakeTci::start(Script {
        samples,
        speed: 4.0,
        turn: Some((half.len(), 7_030_000)),
        ..Script::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), fake.port, "");
    let (spots, stderr) = run_collecting(&cfg, Duration::from_secs(45), |s| {
        s.iter().any(|spot| near(spot, 7_010_000.0))
    });
    fake.finish();
    let turn = fake
        .turn_sent_at
        .lock()
        .unwrap()
        .unwrap_or_else(|| panic!("the turn was not sent; {stderr}"));
    assert!(
        spots.iter().any(|s| near(s, 14_030_000.0)),
        "no 14 MHz spot: {spots:?}\n{stderr}"
    );
    assert!(
        spots.iter().any(|s| near(s, 7_010_000.0)),
        "no 7 MHz spot: {spots:?}\n{stderr}"
    );
    for spot in &spots {
        let f = spot["frequency"].as_f64().unwrap();
        let ts = spot["sampleTs"].as_u64().unwrap();
        let in_14 = (f - 14_050_000.0).abs() <= 48_000.0;
        let in_7 = (f - 7_030_000.0).abs() <= 48_000.0;
        assert!(in_14 != in_7, "{spot}");
        if in_14 {
            assert!(ts <= turn + SETTLE, "{spot} after the turn at {turn}");
        } else {
            assert!(ts >= turn, "{spot} before the turn at {turn}");
        }
    }
    assert!(
        stderr.contains("the radio program moved its centre from 14050000 Hz to 7030000 Hz; spots follow the new centre"),
        "{stderr}"
    );
}

// Not on Windows: a peer that closes with unread data resets the
// connection there, and Windows discards what the fake had not read yet.
#[cfg(not(windows))]
#[test]
fn tci_soak_sends_only_iq_rate_start_and_stop() {
    let mut fake = FakeTci::start(Script {
        samples: w1aw(12.0),
        speed: 1.0,
        looped: true,
        ..Script::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), fake.port, "rate_hz = 96000\n");
    let out = Command::new(env!("CARGO_BIN_EXE_manta"))
        .args(["soak", "--config"])
        .arg(&cfg)
        .args(["--duration", "10"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    fake.finish_after_close(Duration::from_secs(5));
    let texts: Vec<String> = fake
        .texts
        .lock()
        .unwrap()
        .iter()
        .map(|t| t.to_ascii_lowercase())
        .collect();
    assert_eq!(
        texts,
        vec!["iq_samplerate:96000;", "iq_start:0;", "iq_stop:0;"]
    );
    assert!(!fake.binary_seen.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn tci_drops_a_frame_whose_length_exceeds_it_counts_it_and_keeps_decoding() {
    let mut fake = FakeTci::start(Script {
        samples: w1aw(30.0),
        speed: 2.0,
        bad_frame_at: Some(4),
        ..Script::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), fake.port, "");
    let (spots, stderr) = run_collecting(&cfg, Duration::from_secs(30), |s| !s.is_empty());
    fake.finish();
    assert!(
        spots.iter().any(|s| near(s, 14_030_000.0)),
        "no spot after the malformed frame: {spots:?}\n{stderr}"
    );
    let warning = "sent an IQ frame manta cannot read (header declares 4098 float values, 16456 bytes, but the frame has 16448 bytes); manta drops such frames and counts them in manta_input_malformed_packets_total";
    assert_eq!(stderr.matches(warning).count(), 1, "{stderr}");
    assert!(!stderr.contains("source tci lost"), "{stderr}");
}
