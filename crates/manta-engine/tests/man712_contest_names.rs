//! MAN-712: keyed audio with a prefix-shaped contest name after CQ.
use manta_engine::{decode_samples, DecodeReport, PipelineConfig};
use manta_spot::{EmissionState, SpotPolicy, SpotType};
use manta_testkit::keyer::{key_text, KeyerSpec};
use manta_testkit::scene::{mix, place_envelope};

const FS: f64 = 96_000.0;
const CENTER: f64 = 14_060_000.0;
const SIGNAL: f64 = 14_052_000.0;

fn key_word(word: &str) -> Vec<f32> {
    let samples = key_text(word, &KeyerSpec::new(25.0), FS).unwrap().0;
    let first = samples.iter().position(|s| *s != 0.0).unwrap();
    let last = samples.iter().rposition(|s| *s != 0.0).unwrap();
    samples[first..=last].to_vec()
}
fn scene(words: &[&str], gaps: &[u32], cfg: &PipelineConfig) -> DecodeReport {
    assert_eq!(gaps.len(), words.len() - 1);
    let mut copy = Vec::new();
    for (i, word) in words.iter().enumerate() {
        copy.extend(key_word(word));
        if i < gaps.len() {
            copy.extend(vec![0.0; (gaps[i] as f64 * 1.2 / 25.0 * FS) as usize]);
        }
    }
    let mut env = Vec::new();
    for _ in 0..8 {
        env.extend(&copy);
        env.extend(vec![0.0; (2.0 * FS) as usize]);
    }
    let placed = place_envelope(&env, SIGNAL - CENTER, 20.0, FS);
    let iq = mix(&[&placed], placed.len(), Some(7));
    decode_samples(&iq, FS, CENTER, cfg).unwrap()
}
fn canonical(names: bool) -> PipelineConfig {
    let mut cfg = PipelineConfig {
        resegment: true,
        repetition_fusion: true,
        contest_names: names,
        ..Default::default()
    };
    cfg.detector.neighbour_mask = true;
    cfg
}
fn check(report: &DecodeReport, call: &str, absent: &str) {
    let spots = &report.spots;
    let hit = spots
        .iter()
        .find(|s| s.callsign == call && s.spot_type == SpotType::Cq)
        .unwrap_or_else(|| panic!("missing {call}: {spots:?}"));
    assert_eq!(hit.emission_state, EmissionState::Confirmed);
    assert_eq!(hit.policy_level, SpotPolicy::Canonical);
    assert!((hit.freq_hz - SIGNAL).abs() < 100.0);
    assert!(spots.iter().all(|s| s.callsign != absent), "{spots:?}");
}
#[test]
fn man712_keyed_contest_scenes_spot_the_real_call() {
    check(
        &scene(
            &["CQ", "9A", "TEST", "9A3SMS", "9A3SMS"],
            &[4, 7, 7, 7],
            &canonical(true),
        ),
        "9A3SMS",
        "CQ9A",
    );
    check(
        &scene(
            &["CQ", "9A", "TEST", "9A3SMS", "9A3SMS"],
            &[7, 4, 7, 7],
            &canonical(true),
        ),
        "9A3SMS",
        "9ATEST",
    );
    check(
        &scene(&["CQ", "9A3J", "9A3J"], &[4, 7], &canonical(true)),
        "9A3J",
        "CQ9A3J",
    );
    check(
        &scene(
            &["CQ", "TEST", "9A1A", "9A1A"],
            &[7, 7, 7],
            &canonical(true),
        ),
        "9A1A",
        "CQ9A1A",
    );
    check(
        &scene(
            &["CQ", "TEST", "CQ9A", "CQ9A"],
            &[7, 7, 7],
            &canonical(true),
        ),
        "CQ9A",
        "9ATEST",
    );
}
#[test]
fn man712_keyed_default_profile_with_the_key() {
    check(
        &scene(
            &["CQ", "9A", "TEST", "9A3SMS", "9A3SMS"],
            &[4, 7, 7, 7],
            &PipelineConfig {
                contest_names: true,
                ..Default::default()
            },
        ),
        "9A3SMS",
        "CQ9A",
    );
}
#[test]
fn man712_keyed_scene_reproduces_without_the_key() {
    check(
        &scene(
            &["CQ", "9A", "TEST", "9A3SMS", "9A3SMS"],
            &[4, 7, 7, 7],
            &canonical(false),
        ),
        "CQ9A",
        "9A3SMS",
    );
}
