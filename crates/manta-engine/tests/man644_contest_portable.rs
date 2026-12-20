//! MAN-644: common contest and portable sending patterns are spotted as the
//! call actually sent, end to end from keyed audio.
//!
//! Each scene keys its text at 25 WPM, 96 kS/s, centre 14 060 000 Hz, the
//! signal at 14 052 000 Hz, AWGN at 20 dB (2500 Hz) with noise seed 7, and
//! repeats it 8 times with the stated pause after each copy (MAN-638's
//! scene, `man638_one_by_one_trailer.rs`). "Canonical" is `resegment` and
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
/// The second station in the two-station pile-up scene.
const CALLER_HZ: f64 = 14_052_300.0;
const WPM: f32 = 25.0;
const SNR_2500_DB: f32 = 20.0;
const NOISE_SEED: u64 = 7;
const CYCLES: usize = 8;
/// The caller answers this long after the runner's last element.
const ANSWER_S: f64 = 0.8;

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

/// Decode `CYCLES` copies of `text` at `SIGNAL_HZ`, each followed by
/// `pause_s` seconds of silence.
fn decode_scene(text: &str, pause_s: f64, cfg: &PipelineConfig) -> DecodeReport {
    let copy = key(text);
    let pause = silence(pause_s);
    let mut env = Vec::new();
    for _ in 0..CYCLES {
        env.extend_from_slice(&copy);
        env.extend_from_slice(&pause);
    }
    decode(&[(&env, SIGNAL_HZ)], cfg)
}

/// Decode `CYCLES` exchanges: the runner keys `runner` at `SIGNAL_HZ`, the
/// caller keys `caller` at `caller_hz` `ANSWER_S` after the runner's last
/// element, then both are silent for `pause_s` seconds. The two stations
/// key into separate envelopes, mixed at their own offsets.
fn decode_exchange(
    runner: &str,
    caller: &str,
    caller_hz: f64,
    pause_s: f64,
    cfg: &PipelineConfig,
) -> DecodeReport {
    let run = key(runner);
    let call = key(caller);
    let answer = silence(ANSWER_S);
    let pause = silence(pause_s);
    let mut run_env = Vec::new();
    let mut call_env = Vec::new();
    for _ in 0..CYCLES {
        run_env.extend_from_slice(&run);
        call_env.extend(std::iter::repeat_n(0.0f32, run.len()));
        run_env.extend_from_slice(&answer);
        call_env.extend_from_slice(&answer);
        run_env.extend(std::iter::repeat_n(0.0f32, call.len()));
        call_env.extend_from_slice(&call);
        run_env.extend_from_slice(&pause);
        call_env.extend_from_slice(&pause);
    }
    if (caller_hz - SIGNAL_HZ).abs() < 1.0 {
        let one: Vec<f32> = run_env.iter().zip(&call_env).map(|(a, b)| a + b).collect();
        decode(&[(&one, SIGNAL_HZ)], cfg)
    } else {
        decode(&[(&run_env, SIGNAL_HZ), (&call_env, caller_hz)], cfg)
    }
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

/// `call` is never spotted as a CQ.
fn assert_never_cq(report: &DecodeReport, scene: &str, call: &str) {
    assert!(
        report
            .spots
            .iter()
            .all(|s| !(s.callsign == call && s.spot_type == SpotType::Cq)),
        "{scene}: {call} was spotted as CQ: {:?}",
        calls(report)
    );
}

/// AC1: `TU ES 73 DE K5XX`, spaced or with the sign-off run together,
/// spots `K5XX` as a DE (RBN `DX`) spot and never `ES73DE`.
#[test]
fn signoff_run_together_spots_the_call_after_de() {
    for text in ["TU ES 73 DE K5XX", "TU ES73DE K5XX"] {
        for (profile, cfg) in canonical_profiles() {
            let scene = format!("{text} / {profile}");
            let report = decode_scene(text, 2.0, &cfg);
            assert_spots(&report, &scene, "K5XX", SpotType::De, SIGNAL_HZ);
            assert_absent(&report, &scene, &["ES73DE"]);
        }
    }
}

/// AC2: `TU K5XX CQ`, and the same with the `CQ` keyed onto the call,
/// spots `K5XX` as a CQ and never `K5XXCQ`.
#[test]
fn tu_call_cq_spots_the_call_as_cq() {
    for text in ["TU K5XX CQ", "TU K5XXCQ"] {
        for (profile, cfg) in canonical_profiles() {
            let scene = format!("{text} / {profile}");
            let report = decode_scene(text, 2.0, &cfg);
            assert_spots(&report, &scene, "K5XX", SpotType::Cq, SIGNAL_HZ);
            assert_absent(&report, &scene, &["K5XXCQ"]);
        }
    }
}

/// AC3: a pile-up caller is spotted as a DE spot and never as a CQ.
#[test]
fn pile_up_caller_spots_as_de_and_never_as_cq() {
    let cfg = canonical();

    // (a) The caller's own turn: `K5XX W1ABC`, 6 s pauses.
    let scene = "K5XX W1ABC / 6 s";
    let report = decode_scene("K5XX W1ABC", 6.0, &cfg);
    assert_spots(&report, scene, "W1ABC", SpotType::De, SIGNAL_HZ);
    assert_never_cq(&report, scene, "W1ABC");
    assert_absent(&report, scene, &["K5XX"]);

    // (b) One frequency: the runner's `TU K5XX CQ`, the caller's `W1ABC`
    // 0.8 s later, then 6 s of silence.
    let scene = "TU K5XX CQ + W1ABC, one frequency";
    let report = decode_exchange("TU K5XX CQ", "W1ABC", SIGNAL_HZ, 6.0, &cfg);
    assert_spots(&report, scene, "K5XX", SpotType::Cq, SIGNAL_HZ);
    assert_never_cq(&report, scene, "W1ABC");

    // (c) Two stations: the runner at 14 052.0 kHz, the caller's
    // `K5XX W1ABC` at 14 052.3 kHz 0.8 s later.
    let scene = "TU K5XX CQ + K5XX W1ABC, two stations";
    let report = decode_exchange("TU K5XX CQ", "K5XX W1ABC", CALLER_HZ, 6.0, &cfg);
    assert_spots(&report, scene, "K5XX", SpotType::Cq, SIGNAL_HZ);
    assert_spots(&report, scene, "W1ABC", SpotType::De, CALLER_HZ);
    assert!(
        report
            .spots
            .iter()
            .all(|s| !(s.spot_type == SpotType::Cq && (s.freq_hz - CALLER_HZ).abs() < 100.0)),
        "{scene}: a CQ was spotted at the caller's frequency: {:?}",
        calls(&report)
    );
}

/// AC4: a portable suffix stays on the call, sent whole or with a pause
/// before the stroke.
#[test]
fn portable_suffix_stays_on_the_call() {
    let text = "CQ DE W5AU/P W5AU/P K";
    let report = decode_scene(text, 2.0, &canonical());
    assert_spots(&report, text, "W5AU/P", SpotType::Cq, SIGNAL_HZ);
    assert_absent(&report, text, &["W5AU"]);

    let text = "CQ DE W5AU /P W5AU /P K";
    for (profile, cfg) in [
        ("canonical", canonical()),
        ("default", PipelineConfig::default()),
    ] {
        let scene = format!("{text} / {profile}");
        let report = decode_scene(text, 2.0, &cfg);
        assert_spots(&report, &scene, "W5AU/P", SpotType::Cq, SIGNAL_HZ);
        assert_absent(&report, &scene, &["W5AU"]);
    }
}

/// AC5: a DXCC-prefixed call stays whole, sent whole or with a pause after
/// the stroke.
#[test]
fn prefixed_call_stays_whole() {
    for text in ["CQ DE 9H/W5AU 9H/W5AU K", "CQ DE 9H/ W5AU 9H/ W5AU K"] {
        let report = decode_scene(text, 2.0, &canonical());
        assert_spots(&report, text, "9H/W5AU", SpotType::Cq, SIGNAL_HZ);
        assert_absent(&report, text, &["W5AU"]);
    }
}
