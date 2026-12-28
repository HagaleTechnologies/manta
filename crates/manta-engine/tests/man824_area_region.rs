//! MAN-824: special-event calls that sign a call area plus a state, such as
//! `W1AW/4FL`, are spotted as the call actually sent, end to end from keyed
//! audio.
//!
//! Each scene keys its text at 25 WPM, 96 kS/s, centre 14 060 000 Hz, the
//! signal at 14 052 000 Hz, AWGN at 20 dB (2500 Hz) with noise seed 7, and
//! repeats it `CYCLES` times with the stated pause after each copy
//! (`man644_contest_portable.rs`'s scene). "Canonical" is `resegment` and
//! `repetition_fusion` on with the detector's `neighbour_mask`. The
//! sign-off profile adds `signoff_self_id_copies = 3` to canonical, the
//! measured value from docs/DECISIONS/2026-12-16-signoff-self-id-spots.md.
use manta_engine::{decode_samples, DecodeReport, PipelineConfig};
use manta_spot::{EmissionState, SpotPolicy, SpotType};
use manta_testkit::keyer::{key_text, KeyerSpec};
use manta_testkit::scene::{mix, place_envelope};

const FS: f64 = 96_000.0;
const CENTER_HZ: f64 = 14_060_000.0;
const SIGNAL_HZ: f64 = 14_052_000.0;
const WPM: f32 = 25.0;
const SNR_2500_DB: f32 = 20.0;
const NOISE_SEED: u64 = 7;
const CYCLES: usize = 3;

fn key(text: &str) -> Vec<f32> {
    key_text(text, &KeyerSpec::new(WPM), FS).unwrap().0
}

fn silence(seconds: f64) -> Vec<f32> {
    vec![0.0; (seconds * FS).round() as usize]
}

fn decode(envelopes: &[(&[f32], f64)], cfg: &PipelineConfig) -> DecodeReport {
    let len = envelopes.iter().map(|(e, _)| e.len()).max().unwrap();
    let placed: Vec<_> = envelopes
        .iter()
        .map(|(env, hz)| place_envelope(env, hz - CENTER_HZ, SNR_2500_DB, FS))
        .collect();
    let refs: Vec<&[_]> = placed.iter().map(Vec::as_slice).collect();
    let iq = mix(&refs, len, Some(NOISE_SEED));
    decode_samples(&iq, FS, CENTER_HZ, cfg).unwrap()
}

/// Decode `cycles` copies of `text` at `SIGNAL_HZ`, each followed by
/// `pause_s` seconds of silence.
fn decode_scene(text: &str, pause_s: f64, cycles: usize, cfg: &PipelineConfig) -> DecodeReport {
    let copy = key(text);
    let pause = silence(pause_s);
    let mut env = Vec::new();
    for _ in 0..cycles {
        env.extend_from_slice(&copy);
        env.extend_from_slice(&pause);
    }
    decode(&[(&env, SIGNAL_HZ)], cfg)
}

fn canonical() -> PipelineConfig {
    let mut cfg = PipelineConfig {
        resegment: true,
        repetition_fusion: true,
        ..PipelineConfig::default()
    };
    cfg.detector.neighbour_mask = true;
    cfg
}

fn canonical_signoff() -> PipelineConfig {
    PipelineConfig {
        signoff_self_id_copies: 3,
        ..canonical()
    }
}

fn canonical_profiles() -> [(&'static str, PipelineConfig); 2] {
    [
        ("canonical", canonical()),
        ("canonical + sign-off", canonical_signoff()),
    ]
}

fn calls(report: &DecodeReport) -> Vec<(&str, SpotType, f64)> {
    report
        .spots
        .iter()
        .map(|s| (s.callsign.as_str(), s.spot_type, s.freq_hz))
        .collect()
}

/// `call` is spotted as `kind`, confirmed at canonical policy, within
/// 100 Hz of `near_hz`.
fn assert_spots(report: &DecodeReport, scene: &str, call: &str, kind: SpotType, near_hz: f64) {
    let hit = report
        .spots
        .iter()
        .find(|s| s.callsign == call && s.spot_type == kind && (s.freq_hz - near_hz).abs() < 100.0)
        .unwrap_or_else(|| {
            panic!(
                "{scene}: no {call} {kind:?} spot near {near_hz} Hz, got {:?}",
                calls(report)
            )
        });
    assert_eq!(hit.policy_level, SpotPolicy::Canonical, "{scene}");
    assert_eq!(hit.emission_state, EmissionState::Confirmed, "{scene}");
}

/// None of `forbidden` is spotted, as any type.
fn assert_absent(report: &DecodeReport, scene: &str, forbidden: &[&str]) {
    for call in forbidden {
        assert!(
            report.spots.iter().all(|s| s.callsign != *call),
            "{scene}: {call} was spotted: {:?}",
            calls(report)
        );
    }
}

/// AC7: `CQ CQ DE W1AW/4FL W1AW/4FL K` keyed three times at 25 WPM spots
/// `W1AW/4FL` as a canonical, confirmed CQ near 14 052 000 Hz, under
/// canonical and canonical + sign-off.
#[test]
fn area_region_call_spots_from_keyed_audio() {
    for (profile, cfg) in canonical_profiles() {
        let scene = format!("CQ CQ DE W1AW/4FL W1AW/4FL K / 6 s / {profile}");
        let report = decode_scene("CQ CQ DE W1AW/4FL W1AW/4FL K", 6.0, CYCLES, &cfg);
        assert_spots(&report, &scene, "W1AW/4FL", SpotType::Cq, SIGNAL_HZ);
    }
}

/// AC7: `CQ DE W1AW/45` keyed once spots nothing -- the busted suffix is
/// still withheld as grammar.
#[test]
fn busted_suffix_does_not_spot_from_keyed_audio() {
    let cfg = canonical();
    let report = decode_scene("CQ DE W1AW/45", 6.0, 1, &cfg);
    assert_absent(&report, "CQ DE W1AW/45 / 1 copy", &["W1AW/45"]);
}
