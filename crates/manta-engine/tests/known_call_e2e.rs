//! MAN-684: `[spot] known_call_copies` end to end on synthesized IQ.
//!
//! The ticket's station: W5ABC, added to the bundled MASTER.SCP, at +9 dB
//! and 20 WPM, sends `CQ CQ DE W5ABC W5ABC K`, then 120 s of silence, then
//! the same CQ again (96 kS/s). Each CQ's doubled call is one message to the
//! repetition gate, and the two CQs are more than its 90 s window apart, so
//! the default config spots nothing; with `known_call_copies = 2` the two
//! strong transmissions confirm the known call. Decision record
//! `docs/DECISIONS/2026-12-20-man684-known-call-copies.md`.

use std::collections::BTreeSet;
use std::sync::Arc;

use manta_engine::{decode_samples, PipelineConfig};
use manta_spot::{EmissionState, Spot, SpotPolicy, SpotType};
use manta_testkit::keyer::{key_text, KeyerSpec};
use manta_testkit::scene::{mix, place_envelope};
use manta_testkit::vectors;

const FS: f64 = 96_000.0;
const CENTER_HZ: f64 = 14_000_000.0;
const OFFSET_HZ: f64 = 5_000.0;
const SNR_2500_DB: f32 = 9.0;
const TURN: &str = "CQ CQ DE W5ABC W5ABC K";
const BUNDLED_SCP: &str = include_str!("../../manta-spot/data/master.scp");

/// The bundled MASTER.SCP plus `extra`.
fn scp_with(extra: &[String]) -> Arc<manta_spot::scp::Set> {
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

/// `TURN`, 120 s of silence, `TURN` again, at +9 dB with noise `seed`.
fn two_cqs_two_minutes_apart(seed: u64) -> Vec<num_complex::Complex32> {
    let (env, _) = key_text(TURN, &KeyerSpec::new(20.0), FS).unwrap();
    let first = env.iter().position(|&a| a != 0.0).unwrap_or(0);
    let last = env
        .iter()
        .rposition(|&a| a != 0.0)
        .map_or(env.len(), |i| i + 1);
    let turn = &env[first..last];
    let silence = |s: f64| std::iter::repeat_n(0.0f32, (s * FS) as usize);
    let mut scene: Vec<f32> = silence(2.0).collect();
    scene.extend_from_slice(turn);
    scene.extend(silence(120.0));
    scene.extend_from_slice(turn);
    scene.extend(silence(8.0));
    let sig = place_envelope(&scene, OFFSET_HZ, SNR_2500_DB, FS);
    mix(&[&sig], sig.len(), Some(seed))
}

fn w5abc_spots(spots: &[Spot]) -> Vec<&Spot> {
    spots.iter().filter(|s| s.callsign == "W5ABC").collect()
}

#[test]
fn known_call_two_cqs_two_minutes_apart_spot_end_to_end() {
    let scp = scp_with(&["W5ABC".to_string()]);
    for seed in [1, 2] {
        let iq = two_cqs_two_minutes_apart(seed);
        let on = PipelineConfig {
            scp: Some(scp.clone()),
            known_call_copies: 2,
            ..Default::default()
        };
        let report = decode_samples(&iq, FS, CENTER_HZ, &on).unwrap();
        let hits = w5abc_spots(&report.spots);
        assert!(
            hits.iter().any(|s| s.spot_type == SpotType::Cq
                && s.emission_state == EmissionState::Confirmed
                && s.policy_level == SpotPolicy::Canonical
                && (s.freq_hz - (CENTER_HZ + OFFSET_HZ)).abs() < 100.0),
            "seed {seed}: no canonical confirmed W5ABC spot with known_call_copies = 2, \
             got {:?}",
            report.spots
        );

        let off = PipelineConfig {
            scp: Some(scp.clone()),
            known_call_copies: 0,
            ..Default::default()
        };
        let report = decode_samples(&iq, FS, CENTER_HZ, &off).unwrap();
        assert!(
            w5abc_spots(&report.spots).is_empty(),
            "seed {seed}: the default config must not spot W5ABC, got {:?}",
            report.spots
        );
    }
}

/// The false-spot proxy: on the V8 50-signal pileup, with its 50 calls on
/// MASTER.SCP so the route can fire, `known_call_copies = 2` spots no call
/// outside the scene and validates at least as many scene calls as the
/// default.
#[test]
fn known_call_copies_keeps_v8_at_zero_bogus() {
    let spec = vectors::v8();
    let rendered = vectors::render(&spec).unwrap();
    let scene: BTreeSet<String> = rendered
        .keyed_texts
        .iter()
        .filter_map(|t| t.split_whitespace().nth(3).map(str::to_string))
        .collect();
    assert_eq!(scene.len(), 50, "{scene:?}");
    let extra: Vec<String> = scene.iter().cloned().collect();
    let scp = scp_with(&extra);
    let base = PipelineConfig {
        scp: Some(scp.clone()),
        ..Default::default()
    };
    let report = decode_samples(&rendered.samples, spec.fs, spec.center_freq_hz, &base).unwrap();

    let replay = |copies: u32| -> (usize, Vec<String>) {
        let cfg = PipelineConfig {
            scp: Some(scp.clone()),
            known_call_copies: copies,
            ..Default::default()
        };
        let mut v = cfg.validator(spec.fs).unwrap();
        let spots: Vec<Spot> = report.events.iter().flat_map(|e| v.ingest(e)).collect();
        let calls: BTreeSet<String> = spots.iter().map(|s| s.callsign.clone()).collect();
        let validated = calls.iter().filter(|c| scene.contains(*c)).count();
        let bogus = calls.into_iter().filter(|c| !scene.contains(c)).collect();
        (validated, bogus)
    };
    let (validated_off, bogus_off) = replay(0);
    let (validated_on, bogus_on) = replay(2);
    assert!(bogus_off.is_empty(), "default: bogus {bogus_off:?}");
    assert!(
        bogus_on.is_empty(),
        "known_call_copies = 2: bogus {bogus_on:?}"
    );
    assert!(
        validated_on >= validated_off,
        "known_call_copies = 2 validated {validated_on}, default {validated_off}"
    );
}
