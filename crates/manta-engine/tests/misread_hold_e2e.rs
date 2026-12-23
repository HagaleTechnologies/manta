//! MAN-673: `[spot] misread_hold` end to end on synthesized IQ.
//!
//! K9JB, added to the bundled MASTER.SCP, sends `CQ CQ DE K9JB K9JB K`
//! twice 3 s apart at +9 dB and 20 WPM (96 kS/s), then 300 s of silence,
//! then `CQ CQ DE K9JBX K9JBX K` twice 3 s apart on the same offset. K9JBX
//! is one edit from K9JB, unknown, copied twice, and its X is copied at a
//! +9 dB confidence (well below 0.80), so with `misread_hold` it is a
//! probable misread: permissive, never canonical. The default config spots
//! it canonically. Decision record
//! `docs/DECISIONS/2026-12-22-man673-probable-misreads.md`.

use std::sync::Arc;

use manta_engine::{decode_samples, PipelineConfig};
use manta_spot::{Spot, SpotPolicy};
use manta_testkit::keyer::{key_text, KeyerSpec};
use manta_testkit::scene::{mix, place_envelope};

const FS: f64 = 96_000.0;
const CENTER_HZ: f64 = 14_000_000.0;
const OFFSET_HZ: f64 = 5_000.0;
const SNR_2500_DB: f32 = 9.0;
const TURN: &str = "CQ CQ DE K9JB K9JB K";
const MISREAD_TURN: &str = "CQ CQ DE K9JBX K9JBX K";
const BUNDLED_SCP: &str = include_str!("../../manta-spot/data/master.scp");

/// The bundled MASTER.SCP plus `extra`.
fn scp_with(extra: &[&str]) -> Arc<manta_spot::scp::Set> {
    let mut text = BUNDLED_SCP.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    for call in extra {
        text.push_str(call);
        text.push('\n');
    }
    Arc::new(manta_spot::scp::Set::parse(&text))
}

/// `text`'s keyed envelope, trimmed to its first and last key-down.
fn keyed(text: &str) -> Vec<f32> {
    let (env, _) = key_text(text, &KeyerSpec::new(20.0), FS).unwrap();
    let first = env.iter().position(|&a| a != 0.0).unwrap_or(0);
    let last = env
        .iter()
        .rposition(|&a| a != 0.0)
        .map_or(env.len(), |i| i + 1);
    env[first..last].to_vec()
}

/// `TURN` twice 3 s apart, 300 s of silence, then `MISREAD_TURN` twice
/// 3 s apart, at +9 dB with noise `seed`.
fn call_then_misread(seed: u64) -> Vec<num_complex::Complex32> {
    let turn = keyed(TURN);
    let misread = keyed(MISREAD_TURN);
    let silence = |s: f64| std::iter::repeat_n(0.0f32, (s * FS) as usize);
    let mut scene: Vec<f32> = silence(2.0).collect();
    scene.extend_from_slice(&turn);
    scene.extend(silence(3.0));
    scene.extend_from_slice(&turn);
    scene.extend(silence(300.0));
    scene.extend_from_slice(&misread);
    scene.extend(silence(3.0));
    scene.extend_from_slice(&misread);
    scene.extend(silence(8.0));
    let sig = place_envelope(&scene, OFFSET_HZ, SNR_2500_DB, FS);
    mix(&[&sig], sig.len(), Some(seed))
}

fn at_level(spots: &[Spot], call: &str, level: SpotPolicy) -> usize {
    spots
        .iter()
        .filter(|s| {
            s.callsign == call
                && s.policy_level == level
                && (s.freq_hz - (CENTER_HZ + OFFSET_HZ)).abs() < 100.0
        })
        .count()
}

#[test]
fn misread_hold_keeps_a_keyed_misread_off_canonical_end_to_end() {
    let scp = scp_with(&["K9JB"]);
    for seed in [1, 2] {
        let iq = call_then_misread(seed);
        let base = PipelineConfig {
            scp: Some(scp.clone()),
            ..Default::default()
        };
        let report = decode_samples(&iq, FS, CENTER_HZ, &base).unwrap();
        // The default config: K9JBX reaches canonical output.
        assert!(
            at_level(&report.spots, "K9JB", SpotPolicy::Canonical) >= 1,
            "seed {seed}: no canonical K9JB, got {:?}",
            report.spots
        );
        assert!(
            at_level(&report.spots, "K9JBX", SpotPolicy::Canonical) >= 1,
            "seed {seed}: the default config should spot K9JBX canonically, got {:?}",
            report.spots
        );

        // Replay the same decoder events through a validator with the key.
        let on = PipelineConfig {
            scp: Some(scp.clone()),
            misread_hold: true,
            ..Default::default()
        };
        let mut v = on.validator(FS).unwrap();
        let spots: Vec<Spot> = report.events.iter().flat_map(|e| v.ingest(e)).collect();
        assert!(
            at_level(&spots, "K9JB", SpotPolicy::Canonical) >= 1,
            "seed {seed}: misread_hold: no canonical K9JB, got {spots:?}"
        );
        assert_eq!(
            at_level(&spots, "K9JBX", SpotPolicy::Canonical),
            0,
            "seed {seed}: misread_hold: K9JBX must not be canonical, got {spots:?}"
        );
        assert!(
            at_level(&spots, "K9JBX", SpotPolicy::Permissive) >= 1,
            "seed {seed}: misread_hold: K9JBX must stay at permissive, got {spots:?}"
        );
    }
}
