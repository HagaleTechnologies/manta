//! MAN-742 acceptance: `manta decode FILE --weak-report KEY` prints one row
//! per answer-key station naming the step that lost it (track start,
//! decoder, copy), then totals per 3 dB SNR band, and leaves stdout and the
//! spots unchanged. Real binary, a 45 s synthetic fixture rendered at test
//! time with testkit's public API (seed 42), no hardware.

#[path = "common/launch.rs"]
mod launch;

use launch::manta;
use manta_testkit::scene::{render_signal, SignalSpec, MASTER_SCALE};
use manta_testkit::sensitivity::{
    accumulate, payload, CHAR_GAP_UNITS, RISE_MS, WEIGHT, WORD_GAP_UNITS,
};
use num_complex::Complex32;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Output;

const FS: f64 = 96_000.0;
const CENTER_HZ: f64 = 14_000_000.0;
const DURATION_S: f64 = 45.0;
const SEED: u64 = 42;
const WPM: f32 = 20.0;
/// The key quotes SNR in 500 Hz; testkit renders it in 2500 Hz.
const HZ500_TO_2500_DB: f32 = 6.9897;

/// The answer key's seven lines (`json!` writes fields in name order). The
/// unknown `sends` field is ignored; the second W1AW line falls inside the
/// first one's track, so it is credited as `pre-existing`.
fn key_lines() -> Vec<serde_json::Value> {
    use serde_json::json;
    vec![
        json!({"call":"W1AW","freq_hz":14012340,"start_s":0,"end_s":45,"wpm":20,"snr_db":20}),
        json!({"call":"AB2KLK","freq_hz":13964000,"start_s":8,"wpm":20,"snr_db":12}),
        json!({"call":"N0XYZ","freq_hz":13972009.375,"start_s":8,"duration_s":14.58,"wpm":20,"snr_db":12,"sends":"K1KBC"}),
        json!({"call":"K9CAR","freq_hz":13980018.75,"start_s":10,"end_s":25,"wpm":20,"snr_db":12}),
        json!({"call":"AC3AGO","freq_hz":13988028.125,"start_s":12,"end_s":26.82,"wpm":20,"snr_db":-12}),
        json!({"call":"K2NIL","freq_hz":13996037.5,"start_s":12,"end_s":22,"wpm":20,"snr_db":3}),
        json!({"call":"W1AW","freq_hz":14012340,"start_s":30,"end_s":40,"wpm":20,"snr_db":20}),
    ]
}

/// One keyed station at standard 1:3:7 timing.
fn station(text: String, loop_text: bool, freq_hz: f64, snr_500_db: f32) -> SignalSpec {
    SignalSpec {
        text,
        loop_text,
        wpm: WPM,
        offset_hz: freq_hz - CENTER_HZ,
        snr_2500_db: snr_500_db - HZ500_TO_2500_DB,
        jitter: None,
        qsb: None,
        watterson: None,
        char_wpm: None,
        weight: WEIGHT,
        char_gap_units: CHAR_GAP_UNITS,
        word_gap_units: WORD_GAP_UNITS,
        rise_ms: RISE_MS,
        dit_units: 1.0,
        element_gap_units: 1.0,
    }
}

fn sample(t_s: f64) -> usize {
    (t_s * FS).round() as usize
}

/// Renders `sig` from `start_s` to the end of the recording into `acc`.
fn add_station(acc: &mut [Complex32], sig: &SignalSpec, start_s: f64) {
    let (part, _) = render_signal(sig, FS, DURATION_S - start_s).unwrap();
    accumulate(&mut acc[sample(start_s)..], &part);
}

/// An unkeyed carrier (a plain NCO) from `start_s` to `end_s`.
fn add_carrier(acc: &mut [Complex32], freq_hz: f64, snr_500_db: f32, start_s: f64, end_s: f64) {
    let amp = manta_testkit::noise::amplitude_for_snr_2500(snr_500_db - HZ500_TO_2500_DB, FS);
    let step = std::f64::consts::TAU * (freq_hz - CENTER_HZ) / FS;
    let part: Vec<Complex32> = (0..sample(end_s) - sample(start_s))
        .map(|n| {
            Complex32::from_polar(
                amp,
                (step * n as f64).rem_euclid(std::f64::consts::TAU) as f32,
            )
        })
        .collect();
    accumulate(&mut acc[sample(start_s)..], &part);
}

/// The plan's Phase 3 fixture: `weak.wav` (with its `weak.json` centre
/// sidecar) and `weak.key.jsonl` in `dir`. 45 s at 96 kS/s around
/// 14.000 MHz, 20 WPM, seed 42.
fn weak_fixture(dir: &Path) -> (PathBuf, PathBuf) {
    let mut acc = vec![Complex32::new(0.0, 0.0); sample(DURATION_S)];
    // W1AW, looped for the whole file, strong.
    add_station(
        &mut acc,
        &station(payload("W1AW"), true, 14_012_340.0, 20.0),
        0.0,
    );
    // AB2KLK once at 8 s: a full copy.
    add_station(
        &mut acc,
        &station(payload("AB2KLK"), false, 13_964_000.0, 12.0),
        8.0,
    );
    // K1KBC once at 8 s, keyed in the answer key as N0XYZ: a copy loss.
    add_station(
        &mut acc,
        &station(payload("K1KBC"), false, 13_972_009.375, 12.0),
        8.0,
    );
    // An unkeyed carrier (key call K9CAR): a track, but no decoder.
    add_carrier(&mut acc, 13_980_018.75, 12.0, 10.0, 25.0);
    // AC3AGO once at 12 s, far below the noise: no track.
    add_station(
        &mut acc,
        &station(payload("AC3AGO"), false, 13_988_028.125, -12.0),
        12.0,
    );
    // Nothing at 13996037.5 Hz (key call K2NIL): no track.
    manta_testkit::noise::add_unit_awgn(&mut acc, SEED);
    for s in acc.iter_mut() {
        *s *= MASTER_SCALE;
    }
    let wav = manta_testkit::wav::write_fixture(dir, "weak", &acc, FS, CENTER_HZ).unwrap();
    let key = dir.join("weak.key.jsonl");
    write_key(&key, &key_lines());
    (wav, key)
}

fn write_key(path: &Path, lines: &[serde_json::Value]) {
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(path, text).unwrap();
}

/// A 1.5 s recording of W1AW at +20 dB from 0 s: shorter than the live
/// runner's 2 s startup calibration, which `manta decode` itself has no
/// trouble with.
fn short_fixture(dir: &Path) -> (PathBuf, PathBuf) {
    use serde_json::json;
    let duration_s = 1.5;
    let mut acc = vec![Complex32::new(0.0, 0.0); sample(duration_s)];
    let (part, _) = render_signal(
        &station(payload("W1AW"), true, 14_012_340.0, 20.0),
        FS,
        duration_s,
    )
    .unwrap();
    accumulate(&mut acc, &part);
    manta_testkit::noise::add_unit_awgn(&mut acc, SEED);
    for s in acc.iter_mut() {
        *s *= MASTER_SCALE;
    }
    let wav = manta_testkit::wav::write_fixture(dir, "short", &acc, FS, CENTER_HZ).unwrap();
    let key = dir.join("short.key.jsonl");
    write_key(
        &key,
        &[json!({"call":"W1AW","freq_hz":14012340,"start_s":0,"end_s":1.5,"wpm":20,"snr_db":20})],
    );
    (wav, key)
}

fn decode(wav: &Path, extra: &[&std::ffi::OsStr]) -> Output {
    manta().arg("decode").arg(wav).args(extra).output().unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

/// The whitespace-split lines of the table whose header's first token is
/// `first`, up to the next blank line.
fn table<'a>(text: &'a str, first: &str) -> (Vec<&'a str>, Vec<Vec<&'a str>>) {
    let mut lines = text
        .lines()
        .skip_while(|l| l.split_whitespace().next() != Some(first));
    let header = lines
        .next()
        .unwrap_or_else(|| panic!("no table headed `{first}` in:\n{text}"))
        .split_whitespace()
        .collect();
    let rows = lines
        .take_while(|l| !l.trim().is_empty())
        .map(|l| l.split_whitespace().collect())
        .collect();
    (header, rows)
}

#[test]
fn the_report_names_the_step_that_lost_each_station() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, key) = weak_fixture(dir.path());
    let args = ["--weak-report".as_ref(), key.as_os_str()];
    let first = decode(&wav, &args);
    let second = decode(&wav, &args);
    let err = stderr(&first);
    assert!(first.status.success(), "decode failed:\n{err}");
    assert!(
        second.status.success(),
        "second decode failed:\n{}",
        stderr(&second)
    );
    assert_eq!(err, stderr(&second), "the report is not deterministic");

    // The header names the key by file name and digest, never by path.
    let sha: String = Sha256::digest(std::fs::read(&key).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let report: Vec<&str> = err
        .lines()
        .filter(|l| l.starts_with("weak-signal report"))
        .collect();
    assert_eq!(report.len(), 3, "three report header lines:\n{err}");
    assert_eq!(
        report[0],
        format!("weak-signal report: 7 stations from weak.key.jsonl (sha256 {sha})")
    );
    let root = dir.path().to_str().unwrap();
    for line in &report {
        assert!(!line.contains(root), "absolute path in {line:?}");
    }
    assert!(
        report[2].starts_with("weak-signal report: the report's pass emitted")
            && report[2].contains("identical to the decode's"),
        "{:?}",
        report[2]
    );

    let (header, rows) = table(&err, "call");
    assert_eq!(
        header,
        [
            "call",
            "freq_khz",
            "start_s",
            "end_s",
            "wpm",
            "snr_db",
            "births",
            "track",
            "confirmed",
            "decoder",
            "copied",
            "lost_at",
            "note",
        ]
    );
    assert_eq!(rows.len(), 7, "one row per key line:\n{err}");
    // (call, track, decoder, copied, lost_at), in (start_s, freq_hz, call) order.
    let expected = [
        ("W1AW", "born", "yes", Some("4/4"), "-"),
        ("AB2KLK", "born", "yes", Some("6/6"), "-"),
        ("N0XYZ", "born", "yes", None, "copy"),
        ("K9CAR", "born", "no", Some("-"), "decoder"),
        ("AC3AGO", "no", "-", Some("-"), "track-start"),
        ("K2NIL", "no", "-", Some("-"), "track-start"),
        ("W1AW", "pre-existing", "yes", Some("4/4"), "-"),
    ];
    for (row, (call, track, decoder, copied, lost_at)) in rows.iter().zip(expected) {
        assert!(row.len() >= 12, "short row {row:?}:\n{err}");
        let cells = (row[0], row[7], row[9], row[10], row[11]);
        let want_copied = copied.unwrap_or(row[10]);
        assert_eq!(
            cells,
            (call, track, decoder, want_copied, lost_at),
            "row {row:?}:\n{err}"
        );
        if copied.is_none() {
            // A wrong call keyed: fewer than all five characters copied.
            let (n, len) = row[10].split_once('/').unwrap();
            assert_eq!(len, "5", "row {row:?}");
            assert!(n.parse::<usize>().unwrap() < 5, "row {row:?}");
        }
    }

    let (header, bands) = table(&err, "snr_band");
    assert_eq!(
        header,
        [
            "snr_band",
            "stations",
            "track",
            "decoder",
            "copied",
            "lost_track_start",
            "lost_decoder",
            "lost_copy",
            "pre_existing",
        ]
    );
    let expected: Vec<Vec<&str>> = [
        "[-12,-9) 1 0 0 0 1 0 0 0",
        "[3,6) 1 0 0 0 1 0 0 0",
        "[12,15) 3 3 2 1 0 1 1 0",
        "[18,21) 2 2 2 2 0 0 0 1",
        "all 7 5 4 3 2 1 1 1",
    ]
    .iter()
    .map(|l| l.split_whitespace().collect())
    .collect();
    assert_eq!(bands, expected, "band table:\n{err}");
}

#[test]
fn the_report_leaves_stdout_and_the_spots_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, key) = weak_fixture(dir.path());
    let flag = ["--weak-report".as_ref(), key.as_os_str()];

    let json = decode(&wav, &["--json".as_ref()]);
    let json_report = decode(&wav, &["--json".as_ref(), flag[0], flag[1]]);
    assert!(json.status.success(), "{}", stderr(&json));
    assert!(json_report.status.success(), "{}", stderr(&json_report));
    assert_eq!(
        json.stdout, json_report.stdout,
        "--weak-report changed the JSON report"
    );
    let parsed: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    let spots = parsed["spots"].as_array().unwrap();
    assert!(!spots.is_empty(), "no spots in {parsed}");
    assert!(
        spots.iter().any(|s| s["dxCall"] == "W1AW"),
        "no W1AW spot in {spots:?}"
    );
    assert!(!stderr(&json).contains("weak-signal report"));
    let err = stderr(&json_report);
    assert!(
        err.lines().any(
            |l| l.starts_with("weak-signal report: the report's pass emitted")
                && l.contains("identical to the decode's")
        ),
        "the report's pass disagreed with the decode:\n{err}"
    );

    let text = decode(&wav, &[]);
    let text_report = decode(&wav, &flag);
    assert!(text.status.success(), "{}", stderr(&text));
    assert!(text_report.status.success(), "{}", stderr(&text_report));
    assert_eq!(
        text.stdout, text_report.stdout,
        "--weak-report changed the decoded text"
    );
    assert!(!stderr(&text).contains("weak-signal report"));
    assert!(stderr(&text_report).contains("weak-signal report"));
}

#[test]
fn the_report_runs_on_a_recording_shorter_than_the_startup_calibration() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, key) = short_fixture(dir.path());

    // The decode itself succeeds on a short file.
    let plain = decode(&wav, &[]);
    assert!(
        plain.status.success(),
        "the decode failed on a short file:\n{}",
        stderr(&plain)
    );

    // So the report's pass must too, not turn a successful decode into
    // exit 1 after the output is already printed.
    let out = decode(&wav, &["--weak-report".as_ref(), key.as_os_str()]);
    let err = stderr(&out);
    assert!(out.status.success(), "the report failed:\n{err}");
    assert!(err.contains("weak-signal report: 1 station"), "{err}");
    let (_, rows) = table(&err, "call");
    assert_eq!(rows.len(), 1, "one row per key line:\n{err}");
    assert_eq!(rows[0][0], "W1AW", "row:\n{err}");
    assert_eq!(rows[0][7], "born", "row:\n{err}");
}

#[test]
fn a_bad_key_fails_before_decoding() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, _) = weak_fixture(dir.path());
    let mut lines = key_lines();
    lines[1].as_object_mut().unwrap().remove("start_s");
    let key = dir.path().join("bad.key.jsonl");
    write_key(&key, &lines);

    let out = decode(&wav, &["--weak-report".as_ref(), key.as_os_str()]);
    let err = stderr(&out);
    assert!(!out.status.success(), "a bad key decoded:\n{err}");
    assert!(out.stdout.is_empty(), "stdout: {:?}", out.stdout);
    assert!(err.contains(":2:") && err.contains("start_s"), "{err}");
    assert!(
        !err.lines().any(|l| l.starts_with("frequency:")),
        "a decode ran:\n{err}"
    );
}
