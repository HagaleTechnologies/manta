//! MAN-638: a sender who keys the go-ahead `K` (or a dit `E`) about 2.5
//! dits after a 1x1 special-event call must be spotted as the call
//! (`W2T`), not with the trailer glued on (`W2TK`, `W2TE`).
//!
//! The scene: `CQ POTA CQ DE W2T`, a gap of `gap_dits` dits, the trailer,
//! then a 2 s pause, looped 8 times; 20 WPM, 96 kS/s, centre 14 060 000 Hz,
//! the signal at 14 052 000 Hz, AWGN at 20 dB with noise seed 7. Each
//! scene decodes under the default `PipelineConfig` and the canonical
//! profile (`resegment` and `repetition_fusion` on).
use manta_engine::{decode_samples, DecodeReport, PipelineConfig};
use manta_spot::{SpotPolicy, SpotType};
use manta_testkit::keyer::{key_text, KeyerSpec};
use manta_testkit::scene::{mix, place_envelope};

const FS: f64 = 96_000.0;
const CENTER_HZ: f64 = 14_060_000.0;
const SIGNAL_HZ: f64 = 14_052_000.0;
const WPM: f32 = 20.0;
const SNR_2500_DB: f32 = 20.0;
const NOISE_SEED: u64 = 7;
const CYCLES: usize = 8;
const PAUSE_S: f64 = 2.0;
const CALL_TEXT: &str = "CQ POTA CQ DE W2T";

/// One dit at `WPM`, in samples (PARIS timing: 1200 ms / WPM).
fn dit_samples() -> usize {
    (1.2 / WPM as f64 * FS).round() as usize
}

/// Decode `CYCLES` cycles of `CALL_TEXT`, then for each cycle the gap from
/// `gaps_dits` (cycling) and `trailer`, then the pause.
fn decode_scene(trailer: &str, gaps_dits: &[f64], cfg: &PipelineConfig) -> DecodeReport {
    let spec = KeyerSpec::new(WPM);
    let (call_env, _) = key_text(CALL_TEXT, &spec, FS).unwrap();
    let (trailer_env, _) = key_text(trailer, &spec, FS).unwrap();
    let pause = (PAUSE_S * FS).round() as usize;
    let mut env = Vec::new();
    for cycle in 0..CYCLES {
        let gap = (gaps_dits[cycle % gaps_dits.len()] * dit_samples() as f64).round() as usize;
        env.extend_from_slice(&call_env);
        env.extend(std::iter::repeat_n(0.0f32, gap));
        env.extend_from_slice(&trailer_env);
        env.extend(std::iter::repeat_n(0.0f32, pause));
    }
    let sig = place_envelope(&env, SIGNAL_HZ - CENTER_HZ, SNR_2500_DB, FS);
    let iq = mix(&[&sig], sig.len(), Some(NOISE_SEED));
    decode_samples(&iq, FS, CENTER_HZ, cfg).unwrap()
}

fn profiles() -> [(&'static str, PipelineConfig); 2] {
    let canonical = PipelineConfig {
        resegment: true,
        repetition_fusion: true,
        ..PipelineConfig::default()
    };
    [
        ("default", PipelineConfig::default()),
        ("canonical", canonical),
    ]
}

fn calls(report: &DecodeReport) -> Vec<&str> {
    report.spots.iter().map(|s| s.callsign.as_str()).collect()
}

/// `W2T` is spotted as a canonical Cq spot near 14 052.0 kHz, and none of
/// `forbidden` is spotted.
fn assert_spots_w2t(report: &DecodeReport, profile: &str, forbidden: &[&str]) {
    let hit = report
        .spots
        .iter()
        .find(|s| s.callsign == "W2T")
        .unwrap_or_else(|| panic!("{profile}: no W2T spot, got {:?}", calls(report)));
    assert_eq!(hit.spot_type, SpotType::Cq, "{profile}");
    assert_eq!(hit.policy_level, SpotPolicy::Canonical, "{profile}");
    assert!(
        (hit.freq_hz - SIGNAL_HZ).abs() < 100.0,
        "{profile}: W2T at {} Hz",
        hit.freq_hz
    );
    for call in forbidden {
        assert!(
            report.spots.iter().all(|s| s.callsign != *call),
            "{profile}: {call} was spotted: {:?}",
            calls(report)
        );
    }
}

/// AC1, the ticket scenario: `CQ POTA CQ DE W2T K` with the `K` keyed
/// 2.5 dits after the call.
#[test]
fn w2t_with_a_tight_k_is_spotted_as_w2t() {
    for (profile, cfg) in profiles() {
        let report = decode_scene("K", &[2.5], &cfg);
        assert_spots_w2t(&report, profile, &["W2TK", "W2TEE"]);
    }
}

/// AC2: the same scene with a dit `E` 2.5 dits after the call.
#[test]
fn w2t_with_a_tight_e_is_spotted_as_w2t() {
    for (profile, cfg) in profiles() {
        let report = decode_scene("E", &[2.5], &cfg);
        assert_spots_w2t(&report, profile, &["W2TE"]);
    }
}

/// AC3: a sender whose `K` gap varies (2.5, 2.5 and 7 dits per cycle) is
/// spotted only as `W2T`.
#[test]
fn mixed_k_gaps_spot_only_w2t() {
    for (profile, cfg) in profiles() {
        let report = decode_scene("K", &[2.5, 2.5, 7.0], &cfg);
        assert_spots_w2t(&report, profile, &["W2TK"]);
        assert_eq!(
            calls(&report),
            vec!["W2T"],
            "{profile}: W2T should be the only spot"
        );
    }
}
