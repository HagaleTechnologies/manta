//! MAN-729: the agreement ensemble in an offline decode
//! (`decode_source_observed` with `[ensemble]`).
//!
//! The scene is the MAN-729 plan's (probe 5): 60 s at 96 kS/s, K9JB calling
//! CQ throughout at -10 kHz and W6RIF sending one CQ at +5 kHz, 22 WPM,
//! 12 dB, seed `0x5EED_0681`. The members are `primary` (the default
//! config) and stand-ins for the station's `v10dw` and `v11dw` profiles.

use manta_engine::{
    decode_samples, decoder_groups, DecodeReport, EnsembleConfig, EnsembleMember, PipelineConfig,
};
use manta_spot::{RepetitionCount, SpotPolicy as PolicyLevel};
use manta_testkit::scene::{render_scene, SignalSpec};
use num_complex::Complex32;
use std::sync::OnceLock;

const FS: f64 = 96_000.0;
const CENTER: f64 = 14_000_000.0;
const BLOCK: u32 = 500_000_000;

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

fn scene() -> &'static [Complex32] {
    static S: OnceLock<Vec<Complex32>> = OnceLock::new();
    S.get_or_init(|| {
        let signals = [
            station("CQ CQ DE K9JB K9JB K ", -10_000.0, true),
            station("CQ CQ DE W6RIF W6RIF K", 5_000.0, false),
        ];
        render_scene(&signals, FS, 60.0, Some(0x5EED_0681))
            .unwrap()
            .0
    })
}

fn member(name: &str, edit: impl FnOnce(&mut PipelineConfig)) -> EnsembleMember {
    let mut cfg = PipelineConfig::default();
    edit(&mut cfg);
    EnsembleMember {
        name: name.to_string(),
        decode: cfg.decode.clone(),
        detector: cfg.detector,
        spot: cfg.spot_tuning(),
    }
}

fn v10dw(c: &mut PipelineConfig) {
    c.resegment = true;
    c.repetition_fusion = true;
    c.detector.neighbour_mask = true;
}

fn v11dw(c: &mut PipelineConfig) {
    v10dw(c);
    c.repetition_count = RepetitionCount::EveryCopy;
    c.station_memory_s = 600;
    c.bust_suppression = true;
    c.known_call_copies = 2;
}

/// `primary`, `v10dw` and `v11dw` stand-ins, `agree = 2`, 150 Hz, 120 s.
fn ensemble_config(extra: Vec<EnsembleMember>) -> PipelineConfig {
    let mut members = vec![member("v10dw", v10dw), member("v11dw", v11dw)];
    members.extend(extra);
    PipelineConfig {
        ensemble: Some(
            EnsembleConfig {
                agree: 2,
                freq_hz: 150.0,
                window_s: 120,
                members,
            }
            .into(),
        ),
        ..PipelineConfig::default()
    }
}

fn ensemble_report() -> &'static DecodeReport {
    static R: OnceLock<DecodeReport> = OnceLock::new();
    R.get_or_init(|| decode_samples(scene(), FS, CENTER, &ensemble_config(Vec::new())).unwrap())
}

fn levels(spots: &[manta_spot::Spot]) -> Vec<(String, PolicyLevel)> {
    spots
        .iter()
        .map(|s| (s.callsign.clone(), s.policy_level))
        .collect()
}

/// AC1 (MAN-680 AC3, the ticket's scenarios 1 and 2).
#[test]
fn ensemble_decode_spots_an_agreed_call_canonically_once_and_a_single_member_call_permissively() {
    let report = ensemble_report();
    let ens = report.ensemble.as_ref().expect("an ensemble report");
    for m in &ens.members {
        eprintln!("{} g{}: {:?}", m.name, m.decoder_group, levels(&m.spots));
    }
    assert_eq!(
        levels(&report.spots),
        vec![
            ("W6RIF".to_string(), PolicyLevel::Permissive),
            ("K9JB".to_string(), PolicyLevel::Permissive),
            ("K9JB".to_string(), PolicyLevel::Canonical),
        ],
        "{:#?}",
        report.spots
    );
    assert!(
        ens.members[2].spots.iter().any(|s| s.callsign == "W6RIF"),
        "v11dw spots W6RIF itself"
    );
    assert!(
        ens.members[..2]
            .iter()
            .all(|m| m.spots.iter().all(|s| s.callsign != "W6RIF")),
        "only v11dw spots W6RIF"
    );
}

/// AC2 (MAN-680 AC4): each member's spots equal a single-config decode of
/// its settings, once the group's track-id offset is removed; events,
/// text, timing and RTTY equal the default decode's.
#[test]
fn each_member_matches_its_own_single_config_decode() {
    let report = ensemble_report();
    let ens = report.ensemble.as_ref().unwrap();
    let cfg = ensemble_config(Vec::new());
    for (k, m) in ens.members.iter().enumerate() {
        let single = decode_samples(scene(), FS, CENTER, &cfg.member_config(k)).unwrap();
        let offset = m.decoder_group as u32 * BLOCK;
        let mapped: Vec<String> = m
            .spots
            .iter()
            .map(|s| {
                let mut s = s.clone();
                s.track_id -= offset;
                format!("{s:?}")
            })
            .collect();
        let expected: Vec<String> = single.spots.iter().map(|s| format!("{s:?}")).collect();
        assert_eq!(mapped, expected, "member {}", m.name);
        if k == 0 {
            assert_eq!(
                format!("{:?}", report.events),
                format!("{:?}", single.events)
            );
            assert_eq!(report.text, single.text);
            assert_eq!(
                format!("{:?}", report.timing),
                format!("{:?}", single.timing)
            );
            assert_eq!(format!("{:?}", report.rtty), format!("{:?}", single.rtty));
            assert_eq!(report.freq_hz.to_bits(), single.freq_hz.to_bits());
            assert_eq!(report.wpm, single.wpm);
        }
    }
}

/// AC3 (MAN-680 AC5, the shared track-manager half).
#[test]
fn spot_only_members_share_one_track_manager() {
    let report = ensemble_report();
    let ens = report.ensemble.as_ref().unwrap();
    let groups: Vec<usize> = ens.members.iter().map(|m| m.decoder_group).collect();
    assert_eq!(groups, vec![0, 1, 1]);
    assert_eq!(
        decoder_groups(&ensemble_config(Vec::new())),
        groups,
        "the report's groups are decoder_groups'"
    );
    let k9jb = |k: usize| -> Vec<u32> {
        ens.members[k]
            .spots
            .iter()
            .filter(|s| s.callsign == "K9JB")
            .map(|s| s.track_id)
            .collect()
    };
    let (v10, v11) = (k9jb(1), k9jb(2));
    assert!(!v10.is_empty() && !v11.is_empty(), "{v10:?} {v11:?}");
    assert!(
        v10.iter().all(|id| v11.contains(id)),
        "one shared manager decoded K9JB once for both: {v10:?} {v11:?}"
    );
    assert!(
        v10.iter().all(|&id| id > BLOCK),
        "group 1's id block: {v10:?}"
    );

    // A fourth member identical to `primary` joins group 0.
    let four = ensemble_config(vec![member("same", |_| {})]);
    let report = decode_samples(scene(), FS, CENTER, &four).unwrap();
    let ens = report.ensemble.as_ref().unwrap();
    let groups: Vec<usize> = ens.members.iter().map(|m| m.decoder_group).collect();
    assert_eq!(groups, vec![0, 1, 1, 0]);
    assert!(!ens.members[3].spots.is_empty());
    assert!(ens.members[3].spots.iter().all(|s| s.track_id <= BLOCK));
    assert_eq!(
        format!("{:?}", ens.members[3].spots),
        format!("{:?}", ens.members[0].spots),
        "an identical member in group 0 spots exactly what primary does"
    );
}

/// AC12 (MAN-680 AC13): without `[ensemble]` the report has no ensemble
/// and its JSON no `ensemble` key.
#[test]
fn no_ensemble_report_without_members() {
    let report = decode_samples(scene(), FS, CENTER, &PipelineConfig::default()).unwrap();
    assert!(report.ensemble.is_none());
    let json = serde_json::to_value(&report).unwrap();
    assert!(json.get("ensemble").is_none());
    assert!(json.get("spots").is_some());
    let ens = serde_json::to_value(ensemble_report()).unwrap();
    let e = ens.get("ensemble").expect("an ensemble key with members");
    assert_eq!(e["agree"], 2);
    assert_eq!(e["members"][1]["name"], "v10dw");
    assert_eq!(e["members"][1]["decoderGroup"], 1);
}

/// A bad ensemble built through the library API is an error, not a panic:
/// the config loader refuses each case first, but the engine checks too.
#[test]
fn a_bad_ensemble_is_an_error_not_a_panic() {
    let iq = vec![Complex32::new(0.0, 0.0); 4096];
    let mut cfg = ensemble_config(Vec::new());
    let ens = std::sync::Arc::make_mut(cfg.ensemble.as_mut().unwrap());
    ens.agree = 4;
    let err = decode_samples(&iq, FS, CENTER, &cfg).unwrap_err();
    assert!(
        err.to_string()
            .contains("agree = 4 must be between 1 and 3"),
        "{err:#}"
    );
    let mut cfg = ensemble_config(Vec::new());
    std::sync::Arc::make_mut(cfg.ensemble.as_mut().unwrap()).freq_hz = f64::NAN;
    let err = decode_samples(&iq, FS, CENTER, &cfg).unwrap_err();
    assert!(err.to_string().contains("freq_hz"), "{err:#}");
    let many = (0..8).map(|k| member(&format!("m{k}"), |_| {})).collect();
    let err = decode_samples(&iq, FS, CENTER, &ensemble_config(many)).unwrap_err();
    assert!(err.to_string().contains("at most 7 members"), "{err:#}");
}
