//! MAN-674 acceptance: `manta dataset export RECORDING --rbn CSV --out DIR`
//! writes one labelled clip per RBN-spotted call heard within 50 Hz, quiet
//! negative clips, a manifest, and a day-based train/test split. Real
//! binary, synthetic recordings rendered at test time with testkit's
//! public API (seed 42), no hardware.

#[path = "common/launch.rs"]
mod launch;

use launch::manta;
use manta_testkit::beacon::{write_recording, RecordingSpec};
use manta_testkit::scene::{render_signal, SignalSpec, MASTER_SCALE};
use manta_testkit::sensitivity::{
    accumulate, payload, CHAR_GAP_UNITS, RISE_MS, WEIGHT, WORD_GAP_UNITS,
};
use num_complex::Complex32;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Output;

const FS: f64 = 48_000.0;
const CENTER_HZ: f64 = 14_000_000.0;
const SEED: u64 = 42;
/// RBN quotes SNR in 500 Hz; testkit renders it in 2500 Hz.
const HZ500_TO_2500_DB: f32 = 6.9897;
/// 2026-12-17 13:00:00 UTC.
const T0: i64 = 1_797_512_400;
const ID: &str = "20261217T130000Z-rx1_1300";

fn station(text: String, loop_text: bool, freq_hz: f64, snr_500_db: f32) -> SignalSpec {
    SignalSpec {
        text,
        loop_text,
        wpm: 20.0,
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

/// Renders `sig` from stored second `from_s` to stored second `to_s`.
fn add(acc: &mut [Complex32], sig: &SignalSpec, from_s: f64, to_s: f64) {
    let (part, _) = render_signal(sig, FS, to_s - from_s).unwrap();
    let end = sample(to_s).min(acc.len());
    let n = (end - sample(from_s)).min(part.len());
    accumulate(&mut acc[sample(from_s)..sample(from_s) + n], &part[..n]);
}

fn finish(acc: &mut [Complex32]) {
    manta_testkit::noise::add_unit_awgn(acc, SEED);
    for s in acc.iter_mut() {
        *s *= MASTER_SCALE;
    }
}

fn spec(start: i64) -> RecordingSpec {
    RecordingSpec {
        sample_rate_hz: FS,
        center_freq_hz: CENTER_HZ,
        start_unix_seconds: start,
        start_nanoseconds: 0,
        rf_passband_hz: [-24_000.0, 24_000.0],
        trusted_band_hz: None,
    }
}

/// The acceptance hour, shortened: 150 s stored at 48 kS/s from
/// 2026-12-17 13:00:00 UTC, with a 10 s break after stored 70 s
/// (13:01:10 to 13:01:20).
fn hour_fixture(dir: &Path) -> (PathBuf, PathBuf) {
    let stored_s = 150.0;
    let mut acc = vec![Complex32::new(0.0, 0.0); sample(stored_s)];
    add(
        &mut acc,
        &station(payload("W1AW"), true, 14_005_000.0, 20.0),
        0.0,
        stored_s,
    );
    add(
        &mut acc,
        &station(payload("K1KBD"), false, 13_995_000.0, 15.0),
        15.0,
        stored_s,
    );
    add(
        &mut acc,
        &station(payload("AC3AGO"), false, 14_010_000.0, -12.0),
        20.0,
        stored_s,
    );
    add(
        &mut acc,
        &station(payload("N1GAP"), true, 13_990_000.0, 20.0),
        95.0,
        stored_s,
    );
    finish(&mut acc);
    let rec_dir = dir.join("20261217");
    std::fs::create_dir_all(&rec_dir).unwrap();
    let rec = rec_dir.join("rx1_1300.cf32");
    write_recording(&rec, &acc, &spec(T0), &[(3_360_000, 480_000)]).unwrap();
    let rows = [
        "K5TR,K,NA,14005.0,20m,W1AW,K,NA,CQ,18,2026-12-17 13:00:30,20,CW",
        "W3LPL,K,NA,14005.0,20m,W1AW,K,NA,CQ,24,2026-12-17 13:00:35,21,CW",
        "VE7CC,VE,NA,14005.2,20m,W1AW,K,NA,CQ,15,2026-12-17 13:00:36,20,CW",
        "N0DE,K,NA,14005.0,20m,W1AW,K,NA,CQ,30,2026-12-17 13:00:40,20,CW",
        "K5TR,K,NA,13995.0,20m,K1KBC,K,NA,CQ,12,2026-12-17 13:00:32,20,CW",
        "W3LPL,K,NA,13995.0,20m,K1KBC,K,NA,CQ,14,2026-12-17 13:00:34,22,CW",
        "K5TR,K,NA,14010.0,20m,AC3AGO,K,NA,CQ,6,2026-12-17 13:00:40,20,CW",
        "K5TR,K,NA,14001.0,20m,K9GAP,K,NA,CQ,10,2026-12-17 13:01:15,20,CW",
        "K5TR,K,NA,13990.0,20m,N1GAP,K,NA,CQ,20,2026-12-17 13:02:05,20,CW",
        "W3LPL,K,NA,13990.0,20m,N1GAP,K,NA,DX,22,2026-12-17 13:02:08,20,CW",
        "K5TR,K,NA,14023.5,20m,N0XYZ,K,NA,CQ,9,2026-12-17 13:00:50,18,CW",
        "K5TR,K,NA,14007.0,20m,W9OLD,K,NA,CQ,11,2026-12-17 12:58:20,25,CW",
        "K5TR,K,NA,14030.0,20m,K5FAR,K,NA,CQ,10,2026-12-17 13:01:00,20,CW",
        "K5TR,K,NA,14015.0,20m,K6FO/B,K,NA,BEACON,20,2026-12-17 13:00:10,22,CW",
        "K5TR,K,NA,14018.0,20m,K1RTY,K,NA,CQ,15,2026-12-17 13:01:30,45,RTTY",
        "K5TR,K,NA,13999.0,20m,ABCDEFGHIJKLM,K,NA,CQ,5,2026-12-17 13:00:20,20,CW",
        "K5TR,K,NA,14012.0,20m,W9LATE,K,NA,CQ,10,2026-12-17 13:20:00,20,CW",
    ];
    let csv = dir.join("rbn-20261217.csv");
    write_csv(&csv, &rows);
    (rec, csv)
}

fn write_csv(path: &Path, rows: &[&str]) {
    let mut body = String::from(
        "callsign,de_pfx,de_cont,freq,band,dx,dx_pfx,dx_cont,mode,db,date,speed,tx_mode\n",
    );
    for r in rows {
        body.push_str(r);
        body.push('\n');
    }
    body.push_str(&format!("({} rows)\n", rows.len()));
    std::fs::write(path, body).unwrap();
}

/// A 50 s split recording of W1AW at 13:00:00 UTC on `day` (Unix seconds
/// of that 13:00), written to `<dir>/<YYYYMMDD>/rx1_1300.cf32`.
fn split_recording(dir: &Path, start: i64, ymd: &str) -> PathBuf {
    let mut acc = vec![Complex32::new(0.0, 0.0); sample(50.0)];
    add(
        &mut acc,
        &station(payload("W1AW"), true, 14_005_000.0, 20.0),
        0.0,
        50.0,
    );
    finish(&mut acc);
    let d = dir.join(ymd);
    std::fs::create_dir_all(&d).unwrap();
    let rec = d.join("rx1_1300.cf32");
    write_recording(&rec, &acc, &spec(start), &[]).unwrap();
    rec
}

fn export(rec: &Path, csv: &Path, out: &Path, extra: &[&str]) -> Output {
    manta()
        .args(["dataset", "export"])
        .arg(rec)
        .arg("--rbn")
        .arg(csv)
        .arg("--out")
        .arg(out)
        .args(extra)
        .output()
        .unwrap()
}

fn ok(o: &Output) -> String {
    assert!(
        o.status.success(),
        "exit {:?}\nstderr: {}",
        o.status,
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn manifest(out: &Path, id: &str) -> Vec<Value> {
    std::fs::read_to_string(out.join(format!("manifest/{id}.jsonl")))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn clips<'a>(lines: &'a [Value], kind: &str) -> Vec<&'a Value> {
    lines
        .iter()
        .filter(|l| l["type"] == "clip" && l["kind"] == kind)
        .collect()
}

fn hour_export(dir: &Path, extra: &[&str]) -> (PathBuf, String) {
    let (rec, csv) = hour_fixture(dir);
    let out = dir.join("ds");
    let mut args = vec!["--exclude-spotter", "N0DE"];
    args.extend_from_slice(extra);
    let stdout = ok(&export(&rec, &csv, &out, &args));
    (out, stdout)
}

fn utc(t: &str) -> String {
    format!("2026-12-17T{t}Z")
}

#[test]
fn a_graded_hour_becomes_one_clip_per_spotted_call() {
    let dir = tempfile::tempdir().unwrap();
    let (out, _) = hour_export(dir.path(), &[]);
    let lines = manifest(&out, ID);
    assert_eq!(lines.len(), 10, "{lines:#?}");
    assert_eq!(lines[0]["type"], "header");
    assert_eq!(lines[9]["type"], "summary");
    // Positives first, then negatives (docs/CLI-JSON.md, plan AC1).
    let kinds: Vec<&Value> = lines[1..9].iter().map(|l| &l["kind"]).collect();
    assert_eq!(
        kinds,
        [
            "positive", "positive", "positive", "positive", "negative", "negative", "negative",
            "negative"
        ],
        "{lines:#?}"
    );
    let pos = clips(&lines, "positive");
    let want = [
        (
            "p0001",
            "W1AW",
            14_005_000.0,
            "13:00:10",
            "13:00:55",
            20.5,
            21.0,
            2,
            "13:00:30",
            480_000,
            2_640_000,
            67_500,
        ),
        (
            "p0002",
            "K1KBC",
            13_995_000.0,
            "13:00:12",
            "13:00:54",
            21.0,
            13.0,
            2,
            "13:00:32",
            576_000,
            2_592_000,
            63_000,
        ),
        (
            "p0003",
            "AC3AGO",
            14_010_000.0,
            "13:00:20",
            "13:01:00",
            20.0,
            6.0,
            1,
            "13:00:40",
            960_000,
            2_880_000,
            60_000,
        ),
        (
            "p0004",
            "N1GAP",
            13_990_000.0,
            "13:01:45",
            "13:02:28",
            20.0,
            21.0,
            2,
            "13:02:05",
            4_560_000,
            6_624_000,
            64_500,
        ),
    ];
    assert_eq!(pos.len(), want.len());
    for (l, w) in pos.iter().zip(want) {
        assert_eq!(l["clipId"], format!("{ID}-{}", w.0));
        assert_eq!(l["call"], w.1);
        assert_eq!(l["freqHz"], w.2);
        assert_eq!(l["startUtc"], utc(w.3));
        assert_eq!(l["endUtc"], utc(w.4));
        assert_eq!(l["rbnWpm"], w.5);
        assert_eq!(l["rbnSnrDb"], w.6);
        assert_eq!(l["spotters"], w.7);
        assert_eq!(l["reports"], w.7);
        assert_eq!(l["firstReportUtc"], utc(w.8));
        assert_eq!(l["sourceStartSample"], w.9);
        assert_eq!(l["sourceEndSample"], w.10);
        assert_eq!(l["clipSamples"], w.11);
        assert_eq!(l["day"], "2026-12-17");
    }
    let text = serde_json::to_string(&lines[1..9]).unwrap();
    for call in [
        "N0XYZ", "K9GAP", "W9OLD", "K5FAR", "K6FO/B", "K1RTY", "W9LATE",
    ] {
        assert!(!text.contains(call), "{call} has a clip");
    }
}

#[test]
fn the_summary_counts_every_report_and_transmission() {
    let dir = tempfile::tempdir().unwrap();
    let (out, stdout) = hour_export(dir.path(), &[]);
    let lines = manifest(&out, ID);
    let want = serde_json::json!({"type":"summary","recordingId":ID,"reports":{"used":11,"notCw":2,"excluded":1,"outsideRecording":2,"badCall":1,"offFrequency":1,"spotters":3},"transmissions":{"total":7,"clipped":4,"outsidePassband":1,"notInRecording":1,"cutShort":1,"acrossMidnight":0},"labels":{"decoded":2,"misread":1,"missed":1},"negatives":4,"clips":8,"days":["2026-12-17"],"manifest":format!("manifest/{ID}.jsonl"),"split":{"status":"needsThreeDays","days":1,"train":0,"test":0,"thisRecording":[{"day":"2026-12-17","side":null}]}});
    assert_eq!(lines[9], want);
    let text: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        text,
        vec![
            "recording: 20261217T130000Z-rx1_1300, 2026-12-17 13:00:00 UTC, 160.0 s, gaps 1 (10.0 s), 13976.0 to 14024.0 kHz",
            "RBN reports: used 11 from 3 spotters, not CW CQ/DX 2, excluded 1, outside the recording 2, bad call 1, more than 50 Hz off 1",
            "transmissions: 7, clipped 4, outside the usable passband 1, not starting here 1, cut short 1, across midnight 0",
            "labels: decoded 2, misread 1, missed 1",
            "negative clips: 4",
            "split: waiting for 3 days (this dataset holds 1)",
            "wrote 8 clips under clips/2026-12-17 and manifest/20261217T130000Z-rx1_1300.jsonl",
        ]
    );
    // --json prints the manifest's summary line, byte for byte.
    let (rec, csv) = (
        dir.path().join("20261217/rx1_1300.cf32"),
        dir.path().join("rbn-20261217.csv"),
    );
    let o = export(
        &rec,
        &csv,
        &dir.path().join("ds2"),
        &["--exclude-spotter", "N0DE", "--json"],
    );
    let json = ok(&o);
    assert!(
        o.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let manifest_text = std::fs::read_to_string(out.join(format!("manifest/{ID}.jsonl"))).unwrap();
    assert_eq!(json, format!("{}\n", manifest_text.lines().last().unwrap()));
}

#[test]
fn each_clip_is_labelled_decoded_misread_or_missed() {
    let dir = tempfile::tempdir().unwrap();
    let (out, _) = hour_export(dir.path(), &[]);
    let lines = manifest(&out, ID);
    let pos = clips(&lines, "positive");
    for (l, call) in [(pos[0], "W1AW"), (pos[3], "N1GAP")] {
        assert_eq!(l["label"], "decoded", "{l}");
        assert_eq!(l["edits"], 0);
        assert_eq!(l["decoder"], true);
        assert!(l["lostAt"].is_null());
        assert!(l["trackFound"] == "born" || l["trackFound"] == "pre-existing");
        let text = l["mantaText"].as_str().unwrap();
        assert!(text.split(' ').any(|w| w == call), "{text}");
        assert!(!l["trackSnrDb"].is_null());
    }
    let k = pos[1];
    assert_eq!(k["label"], "misread", "{k}");
    assert_eq!(k["edits"], 1);
    assert_eq!(k["callLen"], 5);
    assert_eq!(k["decoder"], true);
    assert_eq!(k["lostAt"], "copy");
    assert!(k["mantaText"].as_str().unwrap().contains("K1KBD"));
    let a = pos[2];
    assert_eq!(a["label"], "missed", "{a}");
    assert_eq!(a["trackFound"], "no");
    assert_eq!(a["decoder"], false);
    assert_eq!(a["lostAt"], "track-start");
    for key in ["edits", "mantaText", "trackFreqHz", "trackSnrDb"] {
        assert!(a[key].is_null(), "{key}");
    }
}

#[test]
fn clips_are_decodable_iq_and_listenable_audio() {
    let dir = tempfile::tempdir().unwrap();
    let (out, _) = hour_export(dir.path(), &[]);
    let iq = out.join(format!("clips/2026-12-17/{ID}-p0001.cf32"));
    let s = manta_input::read_recording_summary(&iq).unwrap();
    assert_eq!(s.header.sample_rate_hz, 1500.0);
    assert_eq!(s.header.center_freq_hz, 14_005_000.0);
    assert_eq!(s.header.start_unix_seconds, 1_797_512_410);
    assert!(
        s.header.start_nanoseconds < 1_000_000,
        "{}",
        s.header.start_nanoseconds
    );
    assert_eq!(s.header.rf_passband_hz, [-678.9, 678.9]);
    assert_eq!(s.sample_count, 67_500);
    for (clip, call) in [("p0001", "W1AW"), ("p0004", "N1GAP")] {
        let path = out.join(format!("clips/2026-12-17/{ID}-{clip}.cf32"));
        let o = manta()
            .arg("decode")
            .arg(&path)
            .arg("--json")
            .output()
            .unwrap();
        let stdout = ok(&o);
        let v: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
        let calls: Vec<&str> = v["spots"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["dxCall"].as_str())
            .collect();
        assert!(calls.contains(&call), "{clip}: {calls:?}");
    }
    let wav = out.join(format!("clips/2026-12-17/{ID}-p0001.wav"));
    let mut r = hound::WavReader::open(&wav).unwrap();
    let spec = r.spec();
    assert_eq!(
        (spec.channels, spec.bits_per_sample, spec.sample_rate),
        (1, 16, 3000)
    );
    assert_eq!(spec.sample_format, hound::SampleFormat::Int);
    let x: Vec<Complex32> = r
        .samples::<i16>()
        .map(|v| Complex32::new(f32::from(v.unwrap()), 0.0))
        .collect();
    assert_eq!(x.len(), 135_000);
    let reading = manta_dsp::tone::ToneMeter::new()
        .reading(&x, 3000.0, 750.0, 300.0)
        .unwrap();
    assert!(
        (reading.offset_hz - 750.0).abs() <= 20.0,
        "{}",
        reading.offset_hz
    );
}

#[test]
fn quiet_passband_becomes_negative_clips() {
    let dir = tempfile::tempdir().unwrap();
    let (out, _) = hour_export(dir.path(), &[]);
    let lines = manifest(&out, ID);
    let usable = &lines[0]["usableHz"];
    let (lo, hi) = (usable[0].as_f64().unwrap(), usable[1].as_f64().unwrap());
    let neg = clips(&lines, "negative");
    assert_eq!(neg.len(), 4);
    let windows = ["13:00:01", "13:00:31", "13:01:21", "13:01:51"].map(utc);
    let starts: Vec<&str> = neg
        .iter()
        .map(|n| n["startUtc"].as_str().unwrap())
        .collect();
    assert_eq!(
        starts,
        windows.iter().map(String::as_str).collect::<Vec<_>>()
    );
    let csv = std::fs::read_to_string(dir.path().join("rbn-20261217.csv")).unwrap();
    for (i, n) in neg.iter().enumerate() {
        assert_eq!(n["clipId"], format!("{ID}-n{:04}", i + 1));
        assert_eq!(n["label"], "quiet");
        assert!(n["call"].is_null());
        assert_eq!(n["trackFound"], "no");
        assert_eq!(n["decoder"], false);
        assert_eq!(n["clipSamples"], 45_000);
        let start = n["startUtc"].as_str().unwrap();
        assert!(windows.iter().any(|w| w == start), "{start}");
        let f = n["freqHz"].as_f64().unwrap();
        for keyed in [14_005_000.0, 13_995_000.0, 14_010_000.0, 13_990_000.0] {
            assert!((f - keyed).abs() > 600.0, "{f} near {keyed}");
        }
        assert!((f - CENTER_HZ).abs() >= 1000.0);
        assert!(f - 400.0 >= lo && f + 400.0 <= hi);
        let t0 = chrono_free_unix(start);
        for row in csv.lines().skip(1).filter(|r| !r.starts_with('(')) {
            let c: Vec<&str> = row.split(',').collect();
            let rf = c[3].parse::<f64>().unwrap() * 1000.0;
            let rt = chrono_free_unix(&format!("{}Z", c[10].replace(' ', "T")));
            if rt >= t0 - 300 && rt <= t0 + 30 + 300 {
                assert!((f - rf).abs() > 1000.0, "{f} near RBN {rf}");
            }
        }
        // Never across the gap (13:01:10 to 13:01:20).
        assert!(t0 + 30 <= T0 + 70 || t0 >= T0 + 80, "{start}");
    }
}

/// Unix seconds of `2026-12-17THH:MM:SSZ` (any day in December 2026).
fn chrono_free_unix(s: &str) -> i64 {
    let day: i64 = s[8..10].parse().unwrap();
    let h: i64 = s[11..13].parse().unwrap();
    let m: i64 = s[14..16].parse().unwrap();
    let sec: i64 = s[17..19].parse().unwrap();
    T0 - 13 * 3600 + (day - 17) * 86_400 + h * 3600 + m * 60 + sec
}

/// Every file under `dir` as (relative path, bytes), sorted.
fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, d: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[test]
fn the_export_is_byte_identical_on_a_second_run() {
    let dir = tempfile::tempdir().unwrap();
    let (rec, csv) = hour_fixture(dir.path());
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    ok(&export(&rec, &csv, &a, &["--exclude-spotter", "N0DE"]));
    ok(&export(&rec, &csv, &b, &["--exclude-spotter", "N0DE"]));
    let (ta, tb) = (tree(&a), tree(&b));
    assert_eq!(
        ta.iter().map(|f| &f.0).collect::<Vec<_>>(),
        tb.iter().map(|f| &f.0).collect::<Vec<_>>()
    );
    assert!(ta == tb, "the two exports differ");
    assert!(!ta.iter().any(|f| f.0 == "export.lock"));
}

#[test]
fn the_export_never_overwrites_and_refuses_a_git_work_tree() {
    let dir = tempfile::tempdir().unwrap();
    let rec = split_recording(dir.path(), T0, "20261217");
    let csv = dir.path().join("rbn.csv");
    write_csv(
        &csv,
        &["K5TR,K,NA,14005.0,20m,W1AW,K,NA,CQ,20,2026-12-17 13:00:25,20,CW"],
    );
    let out = dir.path().join("ds");
    ok(&export(&rec, &csv, &out, &[]));
    let before = tree(&out);
    let o = export(&rec, &csv, &out, &[]);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("already exists; this recording is already in the dataset"),
        "{err}"
    );
    assert!(tree(&out) == before, "a refused export changed the dataset");

    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let o = export(&rec, &csv, &repo.join("ds"), &[]);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("is inside a git work tree"), "{err}");
    assert!(!repo.join("ds").exists());

    let locked = dir.path().join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("export.lock"), "").unwrap();
    let o = export(&rec, &csv, &locked, &[]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("export.lock"));
    assert_eq!(tree(&locked).len(), 1);
}

#[test]
fn a_failed_export_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let rec = split_recording(dir.path(), T0, "20261217");
    let out = dir.path().join("ds");
    let o = export(&rec, &dir.path().join("missing.csv"), &out, &[]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("missing.csv"));
    assert!(
        !out.exists() || tree(&out).is_empty(),
        "{:?}",
        tree(&out).iter().map(|f| &f.0).collect::<Vec<_>>()
    );
}

#[test]
fn whole_days_go_to_one_side_and_never_move() {
    let dir = tempfile::tempdir().unwrap();
    let days = [
        ("2026-12-16", "20261216", 1_797_426_000),
        ("2026-12-17", "20261217", 1_797_512_400),
        ("2026-12-18", "20261218", 1_797_598_800),
        ("2026-12-14", "20261214", 1_797_253_200),
        ("2026-12-19", "20261219", 1_797_685_200),
        ("2026-12-20", "20261220", 1_797_771_600),
    ];
    let rows: Vec<String> = days
        .iter()
        .map(|(d, _, _)| format!("K5TR,K,NA,14005.0,20m,W1AW,K,NA,CQ,20,{d} 13:00:25,20,CW"))
        .collect();
    let csv = dir.path().join("rbn.csv");
    write_csv(&csv, &rows.iter().map(String::as_str).collect::<Vec<_>>());
    let out = dir.path().join("ds");
    let split = || -> Value {
        serde_json::from_str(&std::fs::read_to_string(out.join("split.json")).unwrap()).unwrap()
    };
    let sides = |v: &Value| -> Vec<(String, Value, Value)> {
        v["days"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| {
                (
                    d["day"].as_str().unwrap().to_string(),
                    d["side"].clone(),
                    d["why"].clone(),
                )
            })
            .collect()
    };
    let s = |x: &str| Value::String(x.into());
    let mut prev: Vec<(String, Value, Value)> = Vec::new();
    for (step, (day, ymd, start)) in days.iter().enumerate() {
        let rec = split_recording(dir.path(), *start, ymd);
        let extra: Vec<&str> = match step {
            4 => vec!["--test-day", "2026-12-19"],
            5 => vec!["--test-day", "2026-12-17"],
            _ => vec![],
        };
        let before = std::fs::read(out.join("split.json")).ok();
        let o = export(&rec, &csv, &out, &extra);
        if step == 5 {
            assert_eq!(o.status.code(), Some(1));
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(err.contains("2026-12-17 is already a train day"), "{err}");
            assert_eq!(std::fs::read(out.join("split.json")).ok(), before);
            assert!(!out
                .join("manifest/20261220T130000Z-rx1_1300.jsonl")
                .exists());
            assert!(!out.join("clips/2026-12-20").exists());
            break;
        }
        let stdout = ok(&o);
        let v = split();
        let now = sides(&v);
        match step {
            0 | 1 => {
                assert_eq!(v["status"], "needsThreeDays");
                assert!(now.iter().all(|d| d.1.is_null() && d.2.is_null()));
                assert!(stdout.contains(&format!(
                    "split: waiting for 3 days (this dataset holds {})",
                    step + 1
                )));
            }
            2 => {
                assert_eq!(v["status"], "assigned");
                assert_eq!(
                    now,
                    vec![
                        ("2026-12-16".into(), s("test"), s("forced")),
                        ("2026-12-17".into(), s("train"), s("hash")),
                        ("2026-12-18".into(), s("train"), s("hash")),
                    ]
                );
                assert!(
                    stdout.contains("split: 2026-12-18 is train (days 3: train 2, test 1)"),
                    "{stdout}"
                );
            }
            3 => assert!(now.contains(&("2026-12-14".into(), s("test"), s("hash")))),
            4 => {
                assert!(now.contains(&("2026-12-19".into(), s("test"), s("named"))));
                assert_eq!(v["namedTestDays"], serde_json::json!(["2026-12-19"]));
            }
            _ => unreachable!(),
        }
        if step >= 3 {
            for p in &prev {
                assert!(now.contains(p), "{} moved", p.0);
            }
        }
        let _ = day;
        prev = now;
    }
    // Every clip line's day has one side, and no transmission is on both.
    let v = split();
    let mut train = BTreeSet::new();
    let mut test = BTreeSet::new();
    for e in std::fs::read_dir(out.join("manifest")).unwrap() {
        let body = std::fs::read_to_string(e.unwrap().path()).unwrap();
        for l in body.lines() {
            let l: Value = serde_json::from_str(l).unwrap();
            if l["type"] != "clip" {
                continue;
            }
            let side = v["days"]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["day"] == l["day"])
                .map(|d| d["side"].clone())
                .unwrap();
            assert!(!side.is_null());
            let key = (l["call"].to_string(), l["firstReportUtc"].to_string());
            if side == "train" {
                train.insert(key);
            } else {
                test.insert(key);
            }
        }
    }
    assert!(train
        .iter()
        .filter(|k| k.0 != "null")
        .all(|k| !test.contains(k)));
}

/// Text between a `## <heading>` and the next `## ` heading
/// (docs_consistency.rs's `section`).
fn section<'a>(md: &'a str, heading: &str) -> &'a str {
    let start = md
        .find(&format!("\n## {heading}"))
        .unwrap_or_else(|| panic!("no `## {heading}` section"));
    let rest = &md[start + 1..];
    let end = rest[3..].find("\n## ").map(|i| i + 4).unwrap_or(rest.len());
    &rest[..end]
}

/// The first code span of every `` | `name` | … `` table row in `md`.
fn documented_keys(md: &str) -> BTreeSet<String> {
    md.lines()
        .filter(|l| l.starts_with("| `"))
        .map(|l| {
            let cell = l.split('|').nth(1).unwrap().trim();
            let start = cell.find('`').unwrap() + 1;
            let len = cell[start..].find('`').unwrap();
            cell[start..start + len].to_string()
        })
        .collect()
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object()
        .unwrap_or_else(|| panic!("not an object: {v}"))
        .keys()
        .cloned()
        .collect()
}

#[test]
fn cli_json_md_documents_every_dataset_key_both_ways() {
    let md = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/CLI-JSON.md"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (out, _) = hour_export(dir.path(), &[]);
    let lines = manifest(&out, ID);
    let header = &lines[0];
    let summary = lines.last().unwrap();
    let split: Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("split.json")).unwrap()).unwrap();
    let pos = clips(&lines, "positive")[0];
    let neg = clips(&lines, "negative")[0];
    let objects: [(&str, &Value); 12] = [
        ("`dataset export` manifest header", header),
        ("`dataset export` manifest `rules`", &header["rules"]),
        ("`dataset export` manifest clip lines", pos),
        ("`dataset export` manifest clip lines", neg),
        ("`dataset export --json` summary", summary),
        ("summary `reports`", &summary["reports"]),
        ("summary `transmissions`", &summary["transmissions"]),
        ("summary `labels`", &summary["labels"]),
        ("summary `split`", &summary["split"]),
        (
            "summary `split.thisRecording` entries",
            &summary["split"]["thisRecording"][0],
        ),
        ("`split.json` file", &split),
        ("`split.json` `days` entries", &split["days"][0]),
    ];
    for (heading, v) in objects {
        let documented = documented_keys(section(&md, heading));
        let written = keys(v);
        for k in &written {
            assert!(
                documented.contains(k),
                "CLI-JSON.md `## {heading}` has no `{k}` row"
            );
        }
        for k in &documented {
            assert!(
                written.contains(k),
                "CLI-JSON.md `## {heading}` documents `{k}`, which is not written"
            );
        }
    }
}

#[test]
fn the_docs_name_the_command() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../");
    let read = |p: &str| std::fs::read_to_string(format!("{root}{p}")).unwrap();
    let guide = read("docs/GUIDES/iq-recording.md");
    let s = section(&guide, "Export labelled clips for a learned reader");
    assert!(
        s.starts_with("## Export labelled clips for a learned reader\n"),
        "{s}"
    );
    for needle in ["manta dataset export", "--test-day", "split.json"] {
        assert!(
            s.contains(needle),
            "the guide's section does not name {needle}"
        );
    }
    let changelog = read("CHANGELOG.md");
    let unreleased = section(&changelog, "[Unreleased]");
    let added_at = unreleased
        .find("\n### Added")
        .expect("no ### Added under [Unreleased]");
    let added = &unreleased[added_at + 1..];
    let added = &added[..added[4..]
        .find("\n### ")
        .map(|i| i + 4)
        .unwrap_or(added.len())];
    assert!(
        added
            .lines()
            .any(|l| l.starts_with("- ") && l.contains("manta dataset export")),
        "no ### Added bullet names manta dataset export"
    );
    assert!(read("wiki/INDEX.md")
        .contains("docs/DECISIONS/2026-12-29-man674-learned-reader-clip-set.md"));
}

/// MAN-625 (AC10, AC11): an unfinished recording (partial sidecar with no
/// end record, a ragged payload tail and a gap past its payload) exports
/// the same clips and timing as a finalized copy with the same in-range
/// gap, and its manifest's `recordingMetaSha256` digests the partial
/// sidecar's bytes.
#[test]
fn dataset_export_reads_the_unfinished_recording() {
    use manta_input::recording_format::MetadataRecord;
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let control = split_recording(&dir.path().join("a"), T0, "20261217");
    let text = std::fs::read_to_string(manta_input::metadata_path(&control)).unwrap();
    let header = text.lines().next().unwrap();
    let payload = std::fs::read(&control).unwrap();
    let count = payload.len() as u64 / 8;
    let gap = MetadataRecord::Gap {
        before_sample: 480_000,
        missing_samples: 48_000,
        spliced: false,
    }
    .to_line();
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
    let crash_dir = dir.path().join("b/20261217");
    std::fs::create_dir_all(&crash_dir).unwrap();
    let crash = crash_dir.join("rx1_1300.cf32");
    let mut ragged = payload.clone();
    ragged.extend_from_slice(&[9; 5]);
    std::fs::write(&crash, ragged).unwrap();
    let ahead = MetadataRecord::Gap {
        before_sample: count + 10,
        missing_samples: 96_000,
        spliced: false,
    }
    .to_line();
    let partial_text = format!("{header}\n{gap}{ahead}{{\"type\":\"gap\"");
    std::fs::write(manta_input::partial_metadata_path(&crash), &partial_text).unwrap();
    let csv = dir.path().join("rbn.csv");
    write_csv(
        &csv,
        &["K5TR,K,NA,14005.0,20m,W1AW,K,NA,CQ,18,2026-12-17 13:00:30,20,CW"],
    );
    let out_a = dir.path().join("ds-a");
    let out_b = dir.path().join("ds-b");
    ok(&export(&control, &csv, &out_a, &[]));
    let stdout_b = export(&crash, &csv, &out_b, &[]);
    ok(&stdout_b);
    let mut a = manifest(&out_a, ID);
    let mut b = manifest(&out_b, ID);
    let digest: String = Sha256::digest(partial_text.as_bytes())
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect();
    assert_eq!(b[0]["recordingMetaSha256"], digest.as_str());
    for m in [&mut a, &mut b] {
        let h = m[0].as_object_mut().unwrap();
        h.remove("recordingMetaSha256");
        h.remove("payloadBytes");
    }
    assert_eq!(a[0]["gaps"], 1);
    assert_eq!(a, b);
}

#[cfg(unix)]
#[test]
fn dataset_digest_stays_with_the_timeline_when_the_sidecar_is_published() {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let rec = dir.path().join("rx1_1300.cf32");
    write_recording(
        &rec,
        &vec![Complex32::default(); sample(1.0)],
        &spec(T0),
        &[],
    )
    .unwrap();
    let final_path = manta_input::metadata_path(&rec);
    let partial = manta_input::partial_metadata_path(&rec);
    let complete = std::fs::read_to_string(&final_path).unwrap();
    std::fs::remove_file(&final_path).unwrap();
    let (header, end) = complete.split_once('\n').unwrap();
    let prefix = format!("{header}\n{}", &end[..end.len() / 2]);
    std::fs::write(&partial, &prefix).unwrap();
    let csv = dir.path().join("rbn.csv");
    write_csv(&csv, &[]);
    let body = std::fs::read(&csv).unwrap();
    std::fs::remove_file(&csv).unwrap();
    assert!(Command::new("mkfifo").arg(&csv).status().unwrap().success());

    let out = dir.path().join("dataset");
    let mut child = manta()
        .args(["dataset", "export"])
        .arg(rec)
        .arg("--rbn")
        .arg(&csv)
        .arg("--out")
        .arg(&out)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Export reads the CSV after opening the timeline. Hold it there while
    // the writer finishes the end record and publishes the final name.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut writer = loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&csv)
        {
            Ok(writer) => break writer,
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) && Instant::now() < deadline => {
                if child.try_wait().unwrap().is_some() {
                    panic!(
                        "export exited before reading the CSV: {:?}",
                        child.wait_with_output()
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("export did not open the CSV: {e}");
            }
        }
    };
    std::fs::OpenOptions::new()
        .append(true)
        .open(&partial)
        .unwrap()
        .write_all(&complete.as_bytes()[prefix.len()..])
        .unwrap();
    std::fs::rename(partial, final_path).unwrap();
    std::fs::remove_file(&csv).unwrap();
    std::fs::write(&csv, &body).unwrap();
    writer.write_all(&body).unwrap();
    drop(writer);

    ok(&child.wait_with_output().unwrap());
    let digest: String = Sha256::digest(prefix.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(manifest(&out, ID)[0]["recordingMetaSha256"], digest);
}
