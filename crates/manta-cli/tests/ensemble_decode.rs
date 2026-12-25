//! MAN-729: `manta decode --config` with an `[ensemble]` table, through the
//! built binary. The scene is the plan's (probe 5) and the engine test's
//! (`crates/manta-engine/tests/ensemble.rs`): 60 s at 96 kS/s, K9JB calling
//! CQ throughout at -10 kHz and W6RIF sending one CQ at +5 kHz, 22 WPM,
//! 12 dB, seed `0x5EED_0681`. The profiles are the station's `v10dw` and
//! `v11dw` settings.

#[path = "common/launch.rs"]
mod launch;

use launch::manta;
use manta_testkit::scene::{render_scene, SignalSpec};
use std::path::Path;
use std::process::Output;

const MAIN_WITH_ENSEMBLE: &str = "[ensemble]\nagree = 2\nfreq_hz = 150.0\nwindow_s = 120\n\
    [[ensemble.member]]\nname = \"v10dw\"\nprofile = \"v10dw.toml\"\n\
    [[ensemble.member]]\nname = \"v11dw\"\nprofile = \"v11dw.toml\"\n";

const V10DW: &str = "[spot]\nresegment = true\nrepetition_fusion = true\n\
    [detector]\nneighbour_mask = true\n";

const V11DW: &str = "[spot]\nresegment = true\nrepetition_fusion = true\n\
    repetition_count = \"every_copy\"\nstation_memory_s = 600\nbust_suppression = true\n\
    known_call_copies = 2\n[detector]\nneighbour_mask = true\n";

fn station(text: &str, offset_hz: f64, loop_text: bool) -> SignalSpec {
    SignalSpec {
        dit_units: 1.0,
        element_gap_units: 1.0,
        text: text.into(),
        loop_text,
        wpm: 22.0,
        offset_hz,
        snr_2500_db: 12.0,
        jitter: None,
        qsb: None,
        watterson: None,
        char_wpm: None,
        weight: 3.0,
        char_gap_units: 3.0,
        word_gap_units: 7.0,
        rise_ms: 5.0,
    }
}

/// The scene, as a cf32 file in `dir`.
fn write_scene(dir: &Path) -> std::path::PathBuf {
    let signals = [
        station("CQ CQ DE K9JB K9JB K ", -10_000.0, true),
        station("CQ CQ DE W6RIF W6RIF K", 5_000.0, false),
    ];
    let samples = render_scene(&signals, 96_000.0, 60.0, Some(0x5EED_0681))
        .unwrap()
        .0;
    let mut bytes = Vec::with_capacity(samples.len() * 8);
    for s in &samples {
        bytes.extend_from_slice(&s.re.to_le_bytes());
        bytes.extend_from_slice(&s.im.to_le_bytes());
    }
    let path = dir.join("scene.cf32");
    std::fs::write(&path, bytes).unwrap();
    path
}

fn decode(dir: &Path, scene: &Path, config: &str, extra: &[&str]) -> Output {
    manta()
        .current_dir(dir)
        .args(["decode"])
        .arg(scene)
        .args([
            "--iq-format",
            "cf32",
            "--sample-rate-hz",
            "96000",
            "--center-freq-hz",
            "14000000",
            "--config",
            config,
        ])
        .args(extra)
        .output()
        .unwrap()
}

fn json_of(o: &Output) -> serde_json::Value {
    assert!(
        o.status.success(),
        "decode failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    serde_json::from_slice(&o.stdout).unwrap()
}

fn levels(spots: &serde_json::Value) -> Vec<(String, String)> {
    spots
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["dxCall"].as_str().unwrap().to_string(),
                s["policyLevel"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn pair(call: &str, level: &str) -> (String, String) {
    (call.to_string(), level.to_string())
}

/// Writes the main config with the table, a plain config without it, and
/// both profiles into `dir`.
fn write_configs(dir: &Path) {
    std::fs::write(dir.join("main.toml"), MAIN_WITH_ENSEMBLE).unwrap();
    std::fs::write(dir.join("plain.toml"), "").unwrap();
    std::fs::write(dir.join("v10dw.toml"), V10DW).unwrap();
    std::fs::write(dir.join("v11dw.toml"), V11DW).unwrap();
}

fn decoder_groups(report: &serde_json::Value) -> Vec<u64> {
    report["ensemble"]["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["decoderGroup"].as_u64().unwrap())
        .collect()
}

/// AC1 (the ticket's scenarios 1 and 2) and AC3's groups through the
/// binary: K9JB, which both stand-ins spot, is canonical once; W6RIF, which
/// one member spots, stays permissive.
#[test]
fn decode_ensemble_spots_k9jb_canonically_once_and_w6rif_permissively() {
    let dir = tempfile::tempdir().unwrap();
    let scene = write_scene(dir.path());
    write_configs(dir.path());

    let report = json_of(&decode(dir.path(), &scene, "main.toml", &["--json"]));
    assert_eq!(
        levels(&report["spots"]),
        vec![
            pair("W6RIF", "permissive"),
            pair("K9JB", "permissive"),
            pair("K9JB", "canonical"),
        ],
        "K9JB is canonical once; W6RIF, which one member spotted, stays permissive"
    );
    let ensemble = &report["ensemble"];
    assert_eq!(ensemble["agree"], 2);
    let names: Vec<&str> = ensemble["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["primary", "v10dw", "v11dw"]);
    assert_eq!(
        decoder_groups(&report),
        [0, 1, 1],
        "v10dw and v11dw share one track manager"
    );

    // The text summary counts spots by level only with the table.
    let text = decode(dir.path(), &scene, "main.toml", &[]);
    assert!(text.status.success());
    let stderr = String::from_utf8_lossy(&text.stderr);
    assert!(
        stderr.contains("spots: 3 (1 canonical, 2 permissive)"),
        "{stderr}"
    );
}

/// AC12: without the table the report has no `ensemble` key, every spot is
/// canonical as before, and the text summary has no level counts.
#[test]
fn decode_without_ensemble_prints_no_ensemble_key() {
    let dir = tempfile::tempdir().unwrap();
    let scene = write_scene(dir.path());
    write_configs(dir.path());

    let plain = json_of(&decode(dir.path(), &scene, "plain.toml", &["--json"]));
    assert!(plain.get("ensemble").is_none(), "{plain}");
    let spots = levels(&plain["spots"]);
    assert!(!spots.is_empty(), "{plain}");
    assert!(
        spots.iter().all(|(_, level)| level == "canonical"),
        "{spots:?}"
    );

    let text = decode(dir.path(), &scene, "plain.toml", &[]);
    assert!(text.status.success());
    let stderr = String::from_utf8_lossy(&text.stderr);
    assert!(stderr.contains("spots: "), "{stderr}");
    assert!(!stderr.contains(" canonical, "), "{stderr}");
}

/// AC8: `--key-transitions` applies to every member, so no decoder group
/// splits.
#[test]
fn key_transitions_keep_members_in_their_decoder_groups() {
    let dir = tempfile::tempdir().unwrap();
    let scene = write_scene(dir.path());
    write_configs(dir.path());

    let keyed = json_of(&decode(
        dir.path(),
        &scene,
        "main.toml",
        &["--json", "--key-transitions"],
    ));
    assert_eq!(decoder_groups(&keyed), [0, 1, 1]);
}

/// AC2: each member's spots equal a single-config decode of that member's
/// profile on the same recording, once `trackId` has its decoder group's
/// offset (`group × 500000000` for one input) removed; the report's events
/// and text equal the default single-config decode's.
#[test]
fn decode_ensemble_members_match_single_profile_decodes() {
    let dir = tempfile::tempdir().unwrap();
    let scene = write_scene(dir.path());
    write_configs(dir.path());
    let report = json_of(&decode(dir.path(), &scene, "main.toml", &["--json"]));
    let members = report["ensemble"]["members"].as_array().unwrap();

    // The report's events and text are the default single-config decode's,
    // and primary's own spots are that decode's spots.
    let plain = json_of(&decode(dir.path(), &scene, "plain.toml", &["--json"]));
    assert_eq!(plain["events"], report["events"], "events are primary's");
    assert_eq!(plain["text"], report["text"]);
    assert_eq!(plain["spots"], members[0]["spots"], "primary's own spots");

    let mut compared = 0;
    for member in &members[1..] {
        let name = member["name"].as_str().unwrap();
        let offset = member["decoderGroup"].as_u64().unwrap() * 500_000_000;
        let mut own = member["spots"].clone();
        for spot in own.as_array_mut().unwrap() {
            let id = spot["trackId"].as_u64().unwrap();
            spot["trackId"] = (id - offset).into();
        }
        let single = json_of(&decode(
            dir.path(),
            &scene,
            &format!("{name}.toml"),
            &["--json"],
        ));
        assert_eq!(own, single["spots"], "{name}");
        compared += own.as_array().unwrap().len();
    }
    assert!(compared >= 3, "only {compared} member spots compared");
}

/// AC7: a profile that sets an operator list fails before any decode work,
/// and leaves no observations file behind.
#[test]
fn decode_refuses_a_profile_setting_a_list_key() {
    let dir = tempfile::tempdir().unwrap();
    let scene = dir.path().join("scene.cf32");
    std::fs::write(&scene, [0u8; 64]).unwrap();
    std::fs::write(dir.path().join("main.toml"), MAIN_WITH_ENSEMBLE).unwrap();
    std::fs::write(dir.path().join("v10dw.toml"), V10DW).unwrap();
    std::fs::write(
        dir.path().join("v11dw.toml"),
        "[spot]\nscp_path = \"MASTER.SCP\"\nresegment = true\n",
    )
    .unwrap();

    let o = decode(
        dir.path(),
        &scene,
        "main.toml",
        &["--json", "--observations", "obs.jsonl"],
    );
    assert_eq!(o.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&o.stderr);
    // The profile path prints natively: `.\v11dw.toml` on Windows.
    let profile = std::path::Path::new(".").join("v11dw.toml");
    assert!(
        stderr.contains(&format!(
            "error: [[ensemble.member]] \"v11dw\": {} sets [spot] scp_path; operator \
             lists and reference tables come from the main config",
            profile.display()
        )),
        "{stderr}"
    );
    assert!(!dir.path().join("obs.jsonl").exists());
}
