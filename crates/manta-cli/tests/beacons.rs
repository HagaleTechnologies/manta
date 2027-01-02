//! MAN-734: `manta beacons` end to end, on synthetic NCDXF recordings.
//!
//! F20 is the ticket's scenario fixture: 184 s at 24 kS/s, centred 2 kHz
//! below 14.100 MHz with a 14.090 to 14.110 MHz passband, starting 2 s
//! before a 3-minute mark, with every roster beacon except W6WX in its 20 m
//! slot at +8 dB and nominal dash levels. F20-late is the same payload with
//! the header's start time 5 s late.

#[path = "common/launch.rs"]
mod launch;

use launch::manta;
use manta_testkit::beacon::{self, RecordingSpec};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::OnceLock;

const FS: f64 = 24_000.0;
const DURATION_S: f64 = 184.0;
const CENTER_HZ: f64 = 14_098_000.0;
/// A 3-minute mark: 1_797_399_900 = 180 x 9_985_555 (2026-12-16 05:45 UTC).
const MARK: i64 = 1_797_399_900;
const SEED: u64 = 0x4E43_4458;

fn spec(start_unix_seconds: i64, center_freq_hz: f64) -> RecordingSpec {
    RecordingSpec {
        sample_rate_hz: FS,
        center_freq_hz,
        start_unix_seconds,
        start_nanoseconds: 0,
        rf_passband_hz: [-8_000.0, 12_000.0],
        trusted_band_hz: None,
    }
}

/// F20 and F20-late, written once per test binary under
/// `CARGO_TARGET_TMPDIR`, staged under a process-unique name and renamed
/// into place, like `man120_beacon_fading.rs`.
fn fixtures() -> &'static (PathBuf, PathBuf) {
    static FIXTURES: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
    FIXTURES.get_or_init(|| {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("man734-f20-v1-{SEED:x}"));
        let f20 = root.join("beacons-20m.cf32");
        let late = root.join("beacons-20m-late.cf32");
        if !late.exists() {
            let staging = root.with_extension(format!("staging.{}", std::process::id()));
            std::fs::create_dir_all(&staging).unwrap();
            let calls: Vec<&str> = manta_spot::ncdxf::ROSTER
                .iter()
                .copied()
                .filter(|c| *c != "W6WX")
                .collect();
            let tx = beacon::slots(0, 2.0, DURATION_S, &calls, 14_100_000.0 - CENTER_HZ, 8.0);
            let samples = beacon::render(&tx, FS, DURATION_S, SEED);
            beacon::write_recording(
                &staging.join("beacons-20m.cf32"),
                &samples,
                &spec(MARK - 2, CENTER_HZ),
                &[],
            )
            .unwrap();
            beacon::write_recording(
                &staging.join("beacons-20m-late.cf32"),
                &samples,
                &spec(MARK + 3, CENTER_HZ),
                &[],
            )
            .unwrap();
            // Loser of a rename race: another process already published one.
            if std::fs::rename(&staging, &root).is_err() {
                let _ = std::fs::remove_dir_all(&staging);
            }
        }
        (f20, late)
    })
}

fn beacons(args: &[&str], path: &Path) -> Output {
    manta()
        .arg("beacons")
        .args(args)
        .arg(path)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

fn json(path: &Path) -> serde_json::Value {
    let o = beacons(&["--json"], path);
    assert!(o.status.success(), "{}", stderr(&o));
    serde_json::from_slice(&o.stdout).unwrap()
}

fn cell<'a>(r: &'a serde_json::Value, call: &str, band: &str) -> &'a serde_json::Value {
    r["cells"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["call"] == call && c["band"] == band)
        .unwrap_or_else(|| panic!("no cell {call} {band}"))
}

/// The table's cells for `call`'s row, split on the two-space column gap.
fn row(table: &str, call: &str) -> Vec<String> {
    let line = table
        .lines()
        .find(|l| l.split_whitespace().next() == Some(call))
        .unwrap_or_else(|| panic!("no row for {call} in\n{table}"));
    line.split("  ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn a_beacon_is_reported_with_its_lowest_heard_power() {
    let (f20, _) = fixtures();
    let o = beacons(&[], f20);
    assert!(o.status.success(), "{}", stderr(&o));
    let table = stdout(&o);
    let cells = row(&table, "4U1UN");
    assert_eq!(cells.len(), 6, "{cells:?}");
    let parts: Vec<&str> = cells[1].split(", ").collect();
    assert_eq!(parts.len(), 3, "{cells:?}");
    assert_eq!(parts[0], "heard (call)");
    let snr: i64 = parts[1].trim_end_matches(" dB").parse().unwrap();
    assert!((snr - 8).abs() <= 1, "{snr}");
    assert_eq!(parts[2], "1 W");

    let r = json(f20);
    let c = cell(&r, "4U1UN", "20m");
    assert_eq!(c["state"], "heard");
    assert_eq!(c["evidence"], "call");
    assert_eq!(c["lowestStepWatts"], 1.0);
    assert_eq!(c["steps"], "clear");
    assert_eq!(c["snrRefHz"], 2500);
    let snr = c["snrDb"].as_f64().unwrap();
    assert!((snr - 8.0).abs() <= 1.0, "{snr}");
    assert_eq!(r["clock"]["state"], "matches");
}

#[test]
fn silence_is_reported_as_not_heard() {
    let (f20, _) = fixtures();
    let o = beacons(&[], f20);
    let table = stdout(&o);
    assert_eq!(row(&table, "W6WX")[1], "not heard");
    assert!(
        table.contains("A beacon can be off the air, so it does not prove the band was closed.")
    );
    let r = json(f20);
    assert_eq!(cell(&r, "W6WX", "20m")["state"], "notHeard");
    for c in r["cells"].as_array().unwrap() {
        if c["call"] == "W6WX" {
            assert_ne!(c["state"], "heard", "{c}");
        }
    }
}

#[test]
fn uncovered_bands_are_not_called_silent() {
    let (f20, _) = fixtures();
    let table = stdout(&beacons(&[], f20));
    for call in manta_spot::ncdxf::ROSTER {
        let cells = row(&table, call);
        assert_eq!(cells[2..], ["not covered"; 4], "{call}: {cells:?}");
        assert_ne!(cells[1], "not covered", "{call}");
    }
    let r = json(f20);
    let bands = r["bands"].as_array().unwrap();
    assert_eq!(bands.len(), 5);
    assert_eq!(bands[0]["covered"], true);
    for b in &bands[1..] {
        assert_eq!(b["covered"], false, "{b}");
    }
    let other: Vec<&serde_json::Value> = r["cells"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["band"] != "20m")
        .collect();
    assert_eq!(other.len(), 72);
    for c in other {
        assert_eq!(c["state"], "notCovered", "{c}");
    }
}

#[test]
fn a_wrong_clock_is_not_trusted() {
    let (_, late) = fixtures();
    let o = beacons(&[], late);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stderr(&o)
        .contains("warning: the recording's clock does not match the NCDXF beacon schedule"));
    let table = stdout(&o);
    assert!(table
        .lines()
        .any(|l| l.starts_with("Clock: does not match the beacon schedule")));
    for call in manta_spot::ncdxf::ROSTER {
        for text in row(&table, call) {
            for power in ["100 W", "10 W", "1 W", "0.1 W"] {
                assert!(!text.contains(power), "{call}: {text}");
            }
        }
    }

    let r = json(late);
    assert_eq!(r["clock"]["state"], "mismatch");
    let off = r["clock"]["offsetSeconds"].as_f64().unwrap();
    assert!((off - 5.0).abs() <= 0.3, "{off}");
    for c in r["cells"].as_array().unwrap() {
        assert!(c["lowestStepWatts"].is_null(), "{c}");
        assert!(c["snrDb"].is_null(), "{c}");
        if c["state"] == "heard" {
            assert_eq!(c["steps"], "withheld", "{c}");
        }
    }
}

#[test]
fn json_report_has_ninety_cells_and_is_byte_identical_across_runs() {
    let (f20, _) = fixtures();
    let a = beacons(&["--json"], f20);
    let b = beacons(&["--json"], f20);
    assert!(a.status.success(), "{}", stderr(&a));
    assert_eq!(a.stdout, b.stdout);
    let text = stdout(&a);
    assert_eq!(text.lines().count(), 1);
    let r: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(r["schema"], "manta-beacons.v1");
    assert_eq!(r["bands"].as_array().unwrap().len(), 5);
    assert_eq!(r["cells"].as_array().unwrap().len(), 90);
    assert_eq!(r["startUnixSeconds"], MARK - 2);
}

#[test]
fn search_ppm_is_validated_and_reported() {
    let (f20, _) = fixtures();
    let o = beacons(&["--json", "--search-ppm", "30"], f20);
    assert!(o.status.success(), "{}", stderr(&o));
    let r: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(r["searchPpm"], 30.0);
    let o = beacons(&["--search-ppm", "0"], f20);
    assert_eq!(o.status.code(), Some(2), "{}", stderr(&o));
    assert!(stderr(&o).contains("--search-ppm"), "{}", stderr(&o));
}

#[test]
fn a_file_without_recording_metadata_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("capture.wav");
    std::fs::write(&path, b"RIFF").unwrap();
    let o = beacons(&[], &path);
    assert_eq!(o.status.code(), Some(1));
    let err = stderr(&o);
    assert!(err.starts_with("error: "), "{err}");
    assert!(err.contains("is not a manta IQ recording"), "{err}");
    assert!(err.contains("manta run --record-iq"), "{err}");
    assert!(o.stdout.is_empty());
}

#[test]
fn a_recording_without_a_centre_frequency_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rig-audio.cf32");
    let samples = beacon::render(&[], FS, 2.0, SEED);
    beacon::write_recording(&path, &samples, &spec(MARK, 0.0), &[]).unwrap();
    let o = beacons(&[], &path);
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    let err = stderr(&o);
    assert!(err.contains("has no centre frequency"), "{err}");
}

#[test]
fn a_recording_with_no_beacon_band_is_all_not_covered() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("40m.cf32");
    let samples = beacon::render(&[], FS, 12.0, SEED);
    beacon::write_recording(&path, &samples, &spec(MARK, 7_030_000.0), &[]).unwrap();
    let o = beacons(&["--json"], &path);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert!(stderr(&o).contains(
        "note: the recording covers no NCDXF beacon frequency (14100, 18110, 21150, 24930 or 28200 kHz)"
    ));
    let r: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    for c in r["cells"].as_array().unwrap() {
        assert_eq!(c["state"], "notCovered", "{c}");
    }
    assert_eq!(r["clock"]["state"], "unverified");
}

#[test]
fn decode_still_spots_nothing_on_the_beacon_fixture() {
    let (f20, _) = fixtures();
    let o = manta()
        .args(["decode", "--json"])
        .arg(f20)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    let r: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(
        r["spots"].as_array().map(Vec::len),
        Some(0),
        "{}",
        r["spots"]
    );
}

/// MAN-625 (AC10): an unfinished recording (partial sidecar, no end record,
/// a ragged payload tail and a gap past its payload) gets the same beacon
/// report, apart from its path, as a finalized copy of the same prefix with
/// the same in-range gap.
#[test]
fn beacons_reads_the_unfinished_recording_timeline() {
    use manta_input::recording_format::MetadataRecord;
    let (f20, _) = fixtures();
    let dir = tempfile::tempdir().unwrap();
    let text = std::fs::read_to_string(manta_input::metadata_path(f20)).unwrap();
    let header = text.lines().next().unwrap();
    let payload = std::fs::read(f20).unwrap();
    let count = payload.len() as u64 / 8;
    let gap = MetadataRecord::Gap {
        before_sample: 24_000,
        missing_samples: 2_400,
        spliced: true,
    }
    .to_line();
    let control = dir.path().join("control.cf32");
    std::fs::write(&control, &payload).unwrap();
    let end = MetadataRecord::End {
        sample_count: count,
        reason: manta_input::EndReason::Stopped,
    }
    .to_line();
    std::fs::write(
        manta_input::metadata_path(&control),
        format!("{header}\n{gap}{end}"),
    )
    .unwrap();
    let crash = dir.path().join("crash.cf32");
    let mut ragged = payload.clone();
    ragged.extend_from_slice(&[1, 2, 3]);
    std::fs::write(&crash, ragged).unwrap();
    let ahead = MetadataRecord::Gap {
        before_sample: count + 100,
        missing_samples: 48_000,
        spliced: false,
    }
    .to_line();
    std::fs::write(
        manta_input::partial_metadata_path(&crash),
        format!("{header}\n{gap}{ahead}"),
    )
    .unwrap();
    let mut a = json(&crash);
    let mut b = json(&control);
    for r in [&mut a, &mut b] {
        r.as_object_mut().unwrap().remove("path");
    }
    assert_eq!(a, b);
}
