//! MAN-735 against the real `manta decode` binary: a W1AW CW bulletin on
//! 21.0675 MHz, with no CQ and no exchange, is spotted only at
//! `permissive` (MAN-635), so a canonical (RBN-style) output never sends
//! it, while a CQ in the same passband is spotted at `canonical`.
#[path = "common/launch.rs"]
mod launch;

use std::path::{Path, PathBuf};

/// 60 s at 48 kS/s centred on 21.050 MHz. W1AW loops a bulletin preamble
/// at 18 WPM on 21.0675 MHz; K5ARH loops a CQ on 21.030 MHz.
fn bulletin_fixture(dir: &Path) -> PathBuf {
    let base = manta_testkit::vectors::v1();
    let mut bulletin = base.signals[0].clone();
    bulletin.text = "QST QST QST DE W1AW W1AW W1AW AR".into();
    bulletin.offset_hz = 17_500.0;
    bulletin.wpm = 18.0;
    let mut cq = base.signals[0].clone();
    cq.text = "CQ CQ DE K5ARH K5ARH K".into();
    cq.offset_hz = -20_000.0;
    let spec = manta_testkit::vectors::VectorSpec {
        name: "w1aw15",
        fs: 48_000.0,
        duration_s: 60.0,
        center_freq_hz: 21_050_000.0,
        signals: vec![bulletin, cq],
        ..base
    };
    manta_testkit::vectors::write_fixture_set(&spec, dir).unwrap();
    dir.join("w1aw15.wav")
}

fn spots_of<'a>(spots: &'a [serde_json::Value], call: &str) -> Vec<&'a serde_json::Value> {
    spots.iter().filter(|s| s["dxCall"] == call).collect()
}

#[test]
fn a_15m_w1aw_bulletin_spots_only_at_permissive() {
    let dir = tempfile::tempdir().unwrap();
    let wav = bulletin_fixture(dir.path());
    let obs = dir.path().join("obs.jsonl");
    let out = launch::manta()
        .arg("decode")
        .arg(&wav)
        .arg("--json")
        .arg("--observations")
        .arg(&obs)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let spots = report["spots"].as_array().unwrap();

    // AC1: no canonical W1AW spot. AC2: exactly one permissive `de` spot
    // of W1AW near 21.0675 MHz, which CLI and permissive outputs carry.
    let w1aw = spots_of(spots, "W1AW");
    assert_eq!(w1aw.len(), 1, "{spots:#?}");
    assert_eq!(w1aw[0]["policyLevel"], "permissive", "{spots:#?}");
    assert_eq!(w1aw[0]["spotType"], "de", "{spots:#?}");
    let freq = w1aw[0]["frequency"].as_f64().unwrap();
    assert!((freq - 21_067_500.0).abs() <= 100.0, "{freq}");
    assert!(
        w1aw.iter().all(|s| s["policyLevel"] != "canonical"),
        "{spots:#?}"
    );

    // AC3: the cap follows the call. The CQ in the same recording is
    // canonical.
    let k5arh = spots_of(spots, "K5ARH");
    assert!(!k5arh.is_empty(), "{spots:#?}");
    assert!(
        k5arh.iter().all(|s| s["policyLevel"] == "canonical"),
        "{spots:#?}"
    );
    let freq = k5arh[0]["frequency"].as_f64().unwrap();
    assert!((freq - 21_030_000.0).abs() <= 100.0, "{freq}");

    // AC1: the observation file records W1AW withheld once for the W1AW
    // rule and never spotted.
    let records: Vec<serde_json::Value> = std::fs::read_to_string(&obs)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let w1aw_records: Vec<&serde_json::Value> = records
        .iter()
        .filter(|r| r["kind"] == "observation" && r["call"] == "W1AW")
        .collect();
    let capped = w1aw_records
        .iter()
        .filter(|r| r["decision"] == "withheld" && r["reason"] == "w1aw")
        .count();
    assert_eq!(capped, 1, "{w1aw_records:#?}");
    assert!(
        w1aw_records.iter().all(|r| r["decision"] != "spotted"),
        "{w1aw_records:#?}"
    );
}
