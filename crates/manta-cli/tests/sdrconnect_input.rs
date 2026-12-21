#[path = "man570/daemon.rs"]
mod daemon;
#[path = "common/sdrconnect.rs"]
mod sdrconnect;
use sdrconnect::FakeSdrconnect;
use std::process::Command;

#[test]
fn sdrconnect_check_tunes_the_radio_and_reads_the_servers_rate() {
    let fake = FakeSdrconnect::start();
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("station.toml");
    std::fs::write(&cfg,format!("[input]\ntype = \"sdrconnect\"\nhost = \"127.0.0.1\"\nport = {}\nfreq_hz = 7030000\nlna_state = 4\n",fake.port)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_manta"))
        .args(["check", "--config"])
        .arg(&cfg)
        .args(["--duration", "1"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}\n{err}");
    assert!(text.contains("Source: sdrconnect"), "{text}");
    assert!(text.contains("Stream sample rate: 96000 Hz"), "{text}");
    assert!(text.contains("Center frequency: 7030000 Hz"), "{text}");
    let cmds = fake.commands.lock().unwrap();
    let tune = cmds
        .iter()
        .position(|(e, k, v)| {
            e == "set_property" && k == "device_center_frequency" && v == "7030000"
        })
        .unwrap();
    let gain = cmds
        .iter()
        .position(|(e, k, v)| e == "set_property" && k == "lna_state" && v == "4")
        .unwrap();
    let iq = cmds
        .iter()
        .position(|(e, _, _)| e == "iq_stream_enable")
        .unwrap();
    assert!(tune < gain && gain < iq);
}

#[test]
fn sdrconnect_tunes_the_radio_and_spots_w1aw_at_the_servers_rate() {
    use manta_input::IqSource;
    use num_complex::Complex32;
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let reference_dir = dir.path().join("reference");
    std::fs::create_dir(&reference_dir).unwrap();
    let live_dir = dir.path().join("live");
    std::fs::create_dir(&live_dir).unwrap();
    let base = manta_testkit::vectors::VectorSpec {
        duration_s: 30.0,
        center_freq_hz: 7_030_000.0,
        ..manta_testkit::vectors::v1()
    };
    manta_testkit::vectors::write_fixture_set(&base, &reference_dir).unwrap();
    let reference = reference_dir.join("v1.wav");
    let out = Command::new(env!("CARGO_BIN_EXE_manta"))
        .args(["run", "--source"])
        .arg(&reference)
        .args(["--source-iq", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|v| v.get("spot").cloned())
        .expect("reference W1AW spot");
    assert_eq!(expected["dxCall"], "W1AW");
    let live = manta_testkit::vectors::VectorSpec {
        fs: 125_000.0,
        ..base
    };
    manta_testkit::vectors::write_fixture_set(&live, &live_dir).unwrap();
    let mut reader = manta_input::WavIqSource::open(&live_dir.join("v1.wav")).unwrap();
    let mut samples = Vec::new();
    let mut buf = vec![Complex32::default(); 65536];
    loop {
        let n = reader.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        samples.extend_from_slice(&buf[..n]);
    }
    let fake = FakeSdrconnect::start_stream(125_000, Some(samples));
    let cfg = dir.path().join("station.toml");
    std::fs::write(&cfg,format!("[input]\ntype = \"sdrconnect\"\nhost = \"127.0.0.1\"\nport = {}\nfreq_hz = 7030000\nlna_state = 4\n",fake.port)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_manta"))
        .args(["run", "--config"])
        .arg(&cfg)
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
                    let _ = tx.send(spot.clone());
                    break;
                }
            }
        }
    });
    let got = rx.recv_timeout(Duration::from_secs(25));
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    let spot = got.unwrap_or_else(|_| {
        panic!(
            "no SDRconnect spot; {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(spot["dxCall"], "W1AW");
    assert!(
        (spot["frequency"].as_f64().unwrap() - expected["frequency"].as_f64().unwrap()).abs()
            <= 1.0,
        "{spot} vs {expected}"
    );
    assert!(
        spot["sampleTs"]
            .as_u64()
            .unwrap()
            .abs_diff(expected["sampleTs"].as_u64().unwrap())
            <= 256,
        "{spot} vs {expected}"
    );
    let cmds = fake.commands.lock().unwrap();
    let tune = cmds
        .iter()
        .position(|(e, k, _)| e == "set_property" && k == "device_center_frequency")
        .unwrap();
    let iq = cmds
        .iter()
        .position(|(e, _, _)| e == "iq_stream_enable")
        .unwrap();
    assert!(tune < iq);
}

#[test]
fn sdrconnect_reported_lna_reaches_status_page() {
    use std::time::{Duration, Instant};

    let fake = FakeSdrconnect::start_with_lna_change();
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("station.toml");
    std::fs::write(&cfg,format!("[server]\nstation_callsign = \"W1AW\"\nbind_addr = \"127.0.0.1\"\nmetrics_bind_addr = \"127.0.0.1\"\ntelnet_port = 0\njson_port = 0\nmetrics_port = 0\n[input]\ntype = \"sdrconnect\"\nhost = \"127.0.0.1\"\nport = {}\nfreq_hz = 7030000\nlna_state = 4\n",fake.port)).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_manta"));
    cmd.args(["run", "--config"]).arg(&cfg);
    let mut daemon = daemon::spawn_daemon_reporting_ports(cmd, Duration::from_secs(10));
    let addr = format!("127.0.0.1:{}", daemon.ports.metrics);
    let deadline = Instant::now() + Duration::from_secs(4);
    let status = loop {
        let out = Command::new(env!("CARGO_BIN_EXE_manta"))
            .args(["status", "--addr", &addr, "--json"])
            .output()
            .unwrap();
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
            if json["input_levels"][0]["settings"]
                .as_array()
                .is_some_and(|v| !v.is_empty())
            {
                break json;
            }
        }
        assert!(
            Instant::now() < deadline,
            "no LNA status: {}",
            daemon.stderr_so_far()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let settings = status["input_levels"][0]["settings"].as_array().unwrap();
    assert!(settings
        .iter()
        .any(|s| s["name"] == "lna_state" && s["value"] == 4 && s["provenance"] == "reported"));
    let human = Command::new(env!("CARGO_BIN_EXE_manta"))
        .args(["status", "--addr", &addr])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&human.stdout).contains("LNA state: 4 (reported)"));
    fake.request_lna_change();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let out = Command::new(env!("CARGO_BIN_EXE_manta"))
            .args(["status", "--addr", &addr, "--json"])
            .output()
            .unwrap();
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
            if json["input_levels"][0]["settings"][0]["value"] == 6 {
                break;
            }
        }
        assert!(Instant::now() < deadline, "LNA change did not reach status");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(daemon
        .stderr_so_far()
        .contains("SDRconnect LNA state changed to 6 by another client"));
    let _ = daemon.child().kill();
    let _ = daemon.child().wait();
}

#[cfg(unix)]
#[test]
fn sdrconnect_restart_reconnects_within_30_s_and_records_the_gap() {
    use manta_input::recording_format::MetadataRecord;
    use std::time::Duration;
    let fake = FakeSdrconnect::start_restarting();
    let dir = tempfile::tempdir().unwrap();
    let recording = dir.path().join("capture.cf32");
    let cfg = dir.path().join("station.toml");
    std::fs::write(&cfg,format!("[server]\nstation_callsign = \"W1AW\"\nbind_addr = \"127.0.0.1\"\nmetrics_bind_addr = \"127.0.0.1\"\ntelnet_port = 0\njson_port = 0\nmetrics_port = 0\n[input]\ntype = \"sdrconnect\"\nhost = \"127.0.0.1\"\nport = {}\nfreq_hz = 7030000\nrecord_iq = \"{}\"\n",fake.port,recording.display())).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_manta"));
    cmd.args(["run", "--config"]).arg(&cfg);
    let mut daemon = daemon::spawn_daemon_reporting_ports(cmd, Duration::from_secs(10));
    daemon.next_line_containing(&["source sdrconnect lost:"], Duration::from_secs(10));
    daemon.next_line_containing(
        &["source sdrconnect reconnected after"],
        Duration::from_secs(20),
    );
    let enabled = fake.iq_enabled_at.lock().unwrap().clone();
    assert_eq!(enabled.len(), 2);
    assert!(enabled[1].duration_since(enabled[0]) < Duration::from_secs(30));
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
        .find(|r| r["name"] == "sdrconnect")
        .unwrap();
    assert_eq!(row["healthy"], true);
    assert_eq!(row["losses_total"], 1);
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
    // Exactly one record: the SIGINT that stops the run is not a second
    // loss (it once left a zero-length gap record at shutdown).
    assert_eq!(gaps.len(), 1, "{metadata}");
    assert!(gaps[0].0 > 0 && !gaps[0].1, "{metadata}");
    let closed = fake.closed_at.lock().unwrap().unwrap();
    let measured = (enabled[1].duration_since(closed).as_secs_f64() * 96_000.0).round() as u64;
    assert!(
        gaps[0].0.abs_diff(measured) <= 96_000,
        "recorded {} vs measured {measured}; {metadata}",
        gaps[0].0
    );
}
