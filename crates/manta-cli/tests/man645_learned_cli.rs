//! MAN-645 acceptance: the `--learned`/`--learned-weights` flags, their
//! config-table equivalents, the four validation errors, and the `learned`
//! object of `decode --json`. Real binary, a 30 s synthetic fixture
//! rendered at test time (testkit, seed 7), and a seeded S-shape model
//! written through the Phase 1 weights writer: no trained weights exist
//! yet (Phase 8), and the report's shape does not depend on them.

#[path = "common/launch.rs"]
mod launch;

use launch::manta;
use manta_testkit::scene::{render_signal, SignalSpec, MASTER_SCALE};
use manta_testkit::sensitivity::{payload, CHAR_GAP_UNITS, RISE_MS, WEIGHT, WORD_GAP_UNITS};
use num_complex::Complex32;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Output;

const FS: f64 = 96_000.0;
const CENTER_HZ: f64 = 14_000_000.0;
const DURATION_S: f64 = 30.0;
const SEED: u64 = 7;

/// The seeded S-shape model's bytes: deterministic, loadable, and small
/// enough that the kernel cost stays trivial.
fn weights_bytes() -> Vec<u8> {
    let w =
        manta_decode::learned::seeded_weights(manta_decode::learned::CwnShape::S, 0x006d_616e_7461);
    w.to_bytes()
}

/// `path` with the seeded weights written, and their SHA-256.
fn write_weights(dir: &Path) -> (PathBuf, String) {
    let path = dir.join("cwn-s.mlw");
    let bytes = weights_bytes();
    let sha = {
        let mut h = Sha256::new();
        h.update(&bytes);
        h.finalize()
    };
    let hex: String = sha.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::write(&path, &bytes).unwrap();
    (path, hex)
}

/// One keyed station at standard 1:3:7 timing, looped, at a workable SNR.
fn station(call: &str, freq_hz: f64, snr_500_db: f32) -> SignalSpec {
    SignalSpec {
        text: payload(call),
        loop_text: true,
        wpm: 20.0,
        offset_hz: freq_hz - CENTER_HZ,
        snr_2500_db: snr_500_db - 6.9897,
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

/// The fixture: `man645.wav` plus its centre sidecar, one looping W1AW at
/// +20 dB and one looping AB2KLK at +6 dB (a weak copy).
fn fixture(dir: &Path) -> PathBuf {
    let mut acc = vec![Complex32::new(0.0, 0.0); (DURATION_S * FS) as usize];
    for (call, freq, snr) in [("W1AW", 14_012_340.0, 20.0), ("AB2KLK", 13_964_000.0, 6.0)] {
        let (part, _) = render_signal(&station(call, freq, snr), FS, DURATION_S).unwrap();
        for (a, p) in acc.iter_mut().zip(part) {
            *a += p;
        }
    }
    manta_testkit::noise::add_unit_awgn(&mut acc, SEED);
    for s in acc.iter_mut() {
        *s *= MASTER_SCALE;
    }
    manta_testkit::wav::write_fixture(dir, "man645", &acc, FS, CENTER_HZ).unwrap()
}

fn decode(wav: &Path, extra: &[&std::ffi::OsStr]) -> Output {
    manta().arg("decode").arg(wav).args(extra).output().unwrap()
}

fn json(out: &Output) -> serde_json::Value {
    assert!(
        out.status.success(),
        "decode failed: {}",
        String::from_utf8(out.stderr.clone()).unwrap()
    );
    let text = String::from_utf8(out.stdout.clone()).unwrap();
    serde_json::from_str(text.trim()).expect("one JSON object on stdout")
}

/// AC1: with `learned` off (the default), the report carries no `learned`
/// key at all, even with weights and `learned_admit_below = 1.0` set in
/// the file.
#[test]
fn default_report_has_no_learned_key() {
    let dir = std::env::temp_dir().join(format!("man645-default-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = fixture(&dir);
    let (weights, _) = write_weights(&dir);
    let cfg = dir.join("off.toml");
    std::fs::write(
        &cfg,
        format!(
            "[decode.refine]\nlearned = \"off\"\nlearned_weights = \"{}\"\n\
             learned_admit_below = 1.0\n",
            weights.display()
        ),
    )
    .unwrap();
    let out = decode(
        &wav,
        &["--json".as_ref(), "--config".as_ref(), cfg.as_os_str()],
    );
    let report = json(&out);
    assert!(
        report.get("learned").is_none(),
        "the default report must not carry `learned`: {}",
        report
            .get("learned")
            .map(|l| l.to_string())
            .unwrap_or_default()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// AC12: `--learned` overrides the file's `learned` key, and the report
/// names the mode it ran with.
#[test]
fn learned_flags_override_config() {
    let dir = std::env::temp_dir().join(format!("man645-flags-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = fixture(&dir);
    let (weights, sha) = write_weights(&dir);
    let cfg = dir.join("off.toml");
    std::fs::write(
        &cfg,
        format!(
            "[decode.refine]\nlearned = \"off\"\nlearned_weights = \"{}\"\n",
            weights.display()
        ),
    )
    .unwrap();
    let out = decode(
        &wav,
        &[
            "--json".as_ref(),
            "--config".as_ref(),
            cfg.as_os_str(),
            "--learned".as_ref(),
            "observe".as_ref(),
        ],
    );
    let report = json(&out);
    let learned = report.get("learned").expect("observe fills `learned`");
    assert_eq!(learned["mode"], "observe");
    assert_eq!(learned["weightsSha256"], serde_json::json!(sha));
    assert_eq!(learned["admitBelow"], serde_json::json!(0.5));
    let _ = std::fs::remove_dir_all(&dir);
}

/// AC12: apply without weights is a config error with the documented text.
#[test]
fn learned_without_weights_is_a_config_error() {
    let dir = std::env::temp_dir().join(format!("man645-noweights-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = fixture(&dir);
    let out = decode(
        &wav,
        &["--json".as_ref(), "--learned".as_ref(), "apply".as_ref()],
    );
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr.clone()).unwrap();
    assert!(
        err.contains(
            "[decode.refine] learned = \"apply\" needs learned_weights, the path of a .mlw weights file"
        ),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// AC12: observe with classical refinement disabled is a config error
/// with the documented text.
#[test]
fn learned_with_refinement_disabled_is_a_config_error() {
    let dir = std::env::temp_dir().join(format!("man645-off-refine-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = fixture(&dir);
    let (weights, _) = write_weights(&dir);
    let cfg = dir.join("norefine.toml");
    std::fs::write(
        &cfg,
        format!(
            "[decode.refine]\nenabled = false\nlearned = \"observe\"\n\
             learned_weights = \"{}\"\n",
            weights.display()
        ),
    )
    .unwrap();
    let out = decode(
        &wav,
        &["--json".as_ref(), "--config".as_ref(), cfg.as_os_str()],
    );
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr.clone()).unwrap();
    assert!(
        err.contains("needs enabled = true and lookback_secs of at least 4.0"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// AC12: `learned_admit_below` out of range is refused in the
/// invalid-value style.
#[test]
fn admit_below_out_of_range_is_rejected() {
    let dir = std::env::temp_dir().join(format!("man645-admit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = fixture(&dir);
    let (weights, _) = write_weights(&dir);
    let cfg = dir.join("admit.toml");
    std::fs::write(
        &cfg,
        format!(
            "[decode.refine]\nlearned = \"observe\"\nlearned_weights = \"{}\"\n\
             learned_admit_below = 1.5\n",
            weights.display()
        ),
    )
    .unwrap();
    let out = decode(
        &wav,
        &["--json".as_ref(), "--config".as_ref(), cfg.as_os_str()],
    );
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr.clone()).unwrap();
    assert!(
        err.contains("invalid value: decode.refine.learned_admit_below = 1.5")
            && err.contains("must be from 0.0 through 1.0"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// AC12: a corrupt weights file is named in the error, with the
/// checksum text.
#[test]
fn corrupt_weights_file_is_named_in_the_error() {
    let dir = std::env::temp_dir().join(format!("man645-corrupt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = fixture(&dir);
    let mut bytes = weights_bytes();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    let corrupt = dir.join("corrupt.mlw");
    std::fs::write(&corrupt, &bytes).unwrap();
    let out = decode(
        &wav,
        &[
            "--json".as_ref(),
            "--learned".as_ref(),
            "observe".as_ref(),
            "--learned-weights".as_ref(),
            corrupt.as_os_str(),
        ],
    );
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr.clone()).unwrap();
    assert!(
        err.contains("cannot load learned weights")
            && err.contains(corrupt.display().to_string().as_str())
            && err
                .contains("checksum mismatch (the file is damaged or is not a manta weights file)"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// AC13: the `learned` object carries exactly the documented fields, the
/// attempts are in emission order, and `totals` equals the per-outcome
/// counts of `attempts`.
#[test]
fn learned_report_object_matches_the_documented_fields() {
    let dir = std::env::temp_dir().join(format!("man645-report-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = fixture(&dir);
    let (weights, sha) = write_weights(&dir);
    let out = decode(
        &wav,
        &[
            "--json".as_ref(),
            "--learned".as_ref(),
            "observe".as_ref(),
            "--learned-weights".as_ref(),
            weights.as_os_str(),
        ],
    );
    let report = json(&out);
    let learned = report.get("learned").expect("observe fills `learned`");
    // serde_json's object keys come out sorted; the documented set is
    // what matters.
    let mut keys: Vec<&str> = learned
        .as_object()
        .expect("`learned` is an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["admitBelow", "attempts", "mode", "totals", "weightsSha256"]
    );

    assert_eq!(learned["mode"], "observe");
    assert_eq!(learned["weightsSha256"], serde_json::json!(sha));
    assert_eq!(learned["admitBelow"], serde_json::json!(0.5));
    let totals = &learned["totals"];
    let attempts = learned["attempts"]
        .as_array()
        .expect("attempts is an array");
    // A real weak station is in the fixture, so the pass took candidates
    // on: the seeded model's readings are garbage, but admission and the
    // guard verdicts are what this object records.
    assert!(
        !attempts.is_empty(),
        "the learned pass saw no candidates; the fixture went stale"
    );
    // totals equals the per-outcome counts of attempts, plus read and
    // windowSeconds, which the attempts cannot express alone.
    assert_eq!(totals["attempts"], serde_json::json!(attempts.len()));
    let mut counted = std::collections::BTreeMap::<&str, usize>::new();
    for a in attempts {
        let outcome = a["outcome"].as_str().expect("an outcome label");
        *counted.entry(outcome).or_default() += 1;
        // Every read attempt carries a guard outcome and never applied.
        assert!(
            [
                "changed",
                "unchanged",
                "uncorroborated",
                "rejected",
                "orphaned",
                "noReading",
                "budget",
                "bufferMiss",
            ]
            .contains(&outcome),
            "unexpected outcome {outcome}"
        );
        assert_eq!(
            a["applied"],
            serde_json::json!(false),
            "observe never applies"
        );
        for key in [
            "trackId",
            "span",
            "window",
            "hops",
            "admittedBy",
            "classical",
            "classicalConfidence",
            "reading",
            "readingConfidence",
            "outcome",
            "applied",
        ] {
            assert!(a.get(key).is_some(), "attempt field {key} missing");
        }
    }
    for (outcome, n) in counted {
        let field = match outcome {
            "changed" => "changed",
            "unchanged" => "unchanged",
            "uncorroborated" => "uncorroborated",
            "rejected" => "rejected",
            "orphaned" => "orphaned",
            "noReading" => "noReading",
            "budget" => "budget",
            "bufferMiss" => "bufferMiss",
            _ => continue,
        };
        assert_eq!(
            totals[field],
            serde_json::json!(n),
            "totals.{field} must count the {field} attempts"
        );
    }
    // Attempts are in emission order: strictly increasing track ids then
    // spans.
    let mut order = Vec::new();
    for a in attempts {
        order.push((
            a["trackId"].as_u64().expect("trackId"),
            a["span"][0].as_u64().expect("span start"),
        ));
    }
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(order, sorted, "attempts must be in emission order");
    let _ = std::fs::remove_dir_all(&dir);
}

/// AC13: two runs of the same input and flags print byte-identical
/// reports.
#[test]
fn learned_report_is_byte_identical_across_runs() {
    let dir = std::env::temp_dir().join(format!("man645-determinism-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = fixture(&dir);
    let (weights, _) = write_weights(&dir);
    let mut outs: Vec<Vec<u8>> = Vec::new();
    for _ in 0..2 {
        let out = decode(
            &wav,
            &[
                "--json".as_ref(),
                "--learned".as_ref(),
                "observe".as_ref(),
                "--learned-weights".as_ref(),
                weights.as_os_str(),
            ],
        );
        assert!(out.status.success());
        outs.push(out.stdout);
    }
    assert_eq!(outs[0], outs[1]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// AC1: `learned = "off"` with the other keys set prints the same
/// bytes as a default decode with no config at all.
#[test]
fn learned_off_output_is_byte_identical_to_default() {
    let dir = std::env::temp_dir().join(format!("man645-identity-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = fixture(&dir);
    let (weights, _) = write_weights(&dir);
    let plain = decode(&wav, &["--json".as_ref()]);
    assert!(plain.status.success());
    let cfg = dir.join("off.toml");
    std::fs::write(
        &cfg,
        format!(
            "[decode.refine]\nlearned = \"off\"\nlearned_weights = \"{}\"\n\
             learned_admit_below = 1.0\n",
            weights.display()
        ),
    )
    .unwrap();
    let off = decode(
        &wav,
        &["--json".as_ref(), "--config".as_ref(), cfg.as_os_str()],
    );
    assert!(off.status.success());
    assert_eq!(
        plain.stdout, off.stdout,
        "learned = \"off\" must keep the report byte-identical to the default"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// MAN-645 code review: the live paths share the decode path's config
/// seam, so `run` (and `listen`, the same `prepare` core, and every
/// SIGHUP reload of it) loads the weights file too. A run config with
/// `learned = "apply"` and a missing weights file fails before the
/// source opens, instead of validating and then quietly running with
/// no second reader.
#[test]
fn run_config_with_learned_mode_loads_the_weights() {
    let dir = std::env::temp_dir().join(format!("man645-run-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = fixture(&dir);
    let missing = dir.join("missing.mlw");
    let cfg = dir.join("run-learned.toml");
    std::fs::write(
        &cfg,
        format!(
            "[decode.refine]\nlearned = \"apply\"\nlearned_weights = \"{}\"\n",
            missing.display()
        ),
    )
    .unwrap();
    let out = manta()
        .args(["run", "--source"])
        .arg(&wav)
        .args(["--json", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "a run config naming a missing weights file must fail, not run without the reader"
    );
    let err = String::from_utf8(out.stderr.clone()).unwrap();
    assert!(
        err.contains("cannot read learned weights") && err.contains("missing.mlw"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// MAN-645 self-review: a relative `learned_weights` in a config file
/// names the file beside that config, as every other path key does, so
/// a command started from another directory (a daemon's `/`) loads the
/// same weights `config check` loaded.
#[test]
fn relative_learned_weights_resolve_beside_the_config() {
    let dir = std::env::temp_dir().join(format!("man645-relative-{}", std::process::id()));
    let cfg_dir = dir.join("etc");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let wav = fixture(&dir);
    let (_, sha) = write_weights(&cfg_dir);
    let cfg = cfg_dir.join("learned.toml");
    std::fs::write(
        &cfg,
        "[decode.refine]\nlearned = \"observe\"\nlearned_weights = \"cwn-s.mlw\"\n",
    )
    .unwrap();
    // The working directory holds no cwn-s.mlw; only the config's does.
    let out = manta()
        .current_dir(&dir)
        .arg("decode")
        .arg(&wav)
        .args(["--json", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    let report = json(&out);
    assert_eq!(report["learned"]["weightsSha256"], sha.as_str());
    let _ = std::fs::remove_dir_all(&dir);
}
