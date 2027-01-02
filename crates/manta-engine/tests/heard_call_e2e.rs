//! MAN-618: `[spot] heard_call_copies` end to end on synthesized IQ.
//!
//! The ticket's caller: W3VD, added to the bundled MASTER.SCP (which lacks
//! it), at +9 dB and 22 WPM, sends its bare call four times, 8 s apart, as a
//! station answering a POTA activator does (96 kS/s). No copy is framed by
//! CQ or DE, so the default config spots nothing; with `repetition_count =
//! "every_copy"` and `heard_call_copies = 4` the fourth copy publishes one
//! permissive `heard` spot. Decision record
//! `docs/DECISIONS/2027-01-02-man618-heard-call-spots.md`.

use std::collections::BTreeSet;
use std::sync::Arc;

use manta_engine::{decode_samples, PipelineConfig};
use manta_spot::{EmissionState, RepetitionCount, Spot, SpotPolicy, SpotType};
use manta_testkit::keyer::{key_text, KeyerSpec};
use manta_testkit::scene::{mix, place_envelope};
use manta_testkit::vectors;

const FS: f64 = 96_000.0;
const CENTER_HZ: f64 = 14_000_000.0;
const OFFSET_HZ: f64 = 5_000.0;
const SNR_2500_DB: f32 = 9.0;
const CALL: &str = "W3VD";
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

/// `CALL` sent bare four times, 8 s apart, at +9 dB with noise `seed`.
fn four_bare_sends(seed: u64) -> Vec<num_complex::Complex32> {
    let (env, _) = key_text(CALL, &KeyerSpec::new(22.0), FS).unwrap();
    let first = env.iter().position(|&a| a != 0.0).unwrap_or(0);
    let last = env
        .iter()
        .rposition(|&a| a != 0.0)
        .map_or(env.len(), |i| i + 1);
    let send = &env[first..last];
    let silence = |s: f64| std::iter::repeat_n(0.0f32, (s * FS) as usize);
    let mut scene: Vec<f32> = silence(2.0).collect();
    for i in 0..4 {
        if i > 0 {
            scene.extend(silence(8.0));
        }
        scene.extend_from_slice(send);
    }
    scene.extend(silence(8.0));
    let sig = place_envelope(&scene, OFFSET_HZ, SNR_2500_DB, FS);
    mix(&[&sig], sig.len(), Some(seed))
}

fn config(scp: &Arc<manta_spot::scp::Set>, heard: u32) -> PipelineConfig {
    PipelineConfig {
        scp: Some(scp.clone()),
        repetition_count: RepetitionCount::EveryCopy,
        heard_call_copies: heard,
        ..Default::default()
    }
}

fn call_spots(spots: &[Spot]) -> Vec<&Spot> {
    spots.iter().filter(|s| s.callsign == CALL).collect()
}

#[test]
fn heard_call_four_bare_copies_spot_end_to_end() {
    let scp = scp_with(&[CALL.to_string()]);
    for seed in [1, 2] {
        let iq = four_bare_sends(seed);

        let report = decode_samples(&iq, FS, CENTER_HZ, &config(&scp, 4)).unwrap();
        let hits = call_spots(&report.spots);
        assert_eq!(
            hits.len(),
            1,
            "seed {seed}: exactly one {CALL} spot with heard_call_copies = 4, got {:?}",
            report.spots
        );
        let spot = hits[0];
        assert_eq!(spot.spot_type, SpotType::Heard, "seed {seed}: {spot:?}");
        assert_eq!(
            spot.policy_level,
            SpotPolicy::Permissive,
            "seed {seed}: {spot:?}"
        );
        assert_eq!(
            spot.emission_state,
            EmissionState::Confirmed,
            "seed {seed}: {spot:?}"
        );
        assert!(
            (spot.freq_hz - (CENTER_HZ + OFFSET_HZ)).abs() < 100.0,
            "seed {seed}: {spot:?}"
        );
        // The fourth send ends about 2 + 4 x 2.3 + 3 x 8 = 35 s in: the
        // spot is the fourth copy's, not an earlier one's.
        let at_s = spot.sample_ts as f64 / FS;
        assert!(at_s > 30.0, "seed {seed}: spot at {at_s} s: {spot:?}");
        // The CLI JSON line the operator reads.
        let json = serde_json::to_value(spot).unwrap();
        assert_eq!(json["dxCall"], CALL, "seed {seed}: {json}");
        assert_eq!(json["spotType"], "heard", "seed {seed}: {json}");
        assert_eq!(json["policyLevel"], "permissive", "seed {seed}: {json}");

        // Four copies are not enough at 5, and the default spots nothing.
        for copies in [0, 5] {
            let report = decode_samples(&iq, FS, CENTER_HZ, &config(&scp, copies)).unwrap();
            assert!(
                call_spots(&report.spots).is_empty(),
                "seed {seed}: heard_call_copies = {copies} must not spot {CALL}, got {:?}",
                report.spots
            );
        }
    }
}

/// The false-spot proxy and the no-change invariant: on the V8 50-signal
/// pileup, with its 50 calls on MASTER.SCP, `heard_call_copies` at 3 and 4
/// leaves every non-heard spot exactly as the key off publishes it, and
/// spots no call outside the scene as heard.
#[test]
fn heard_call_copies_leave_v8_spots_unchanged() {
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

    let replay = |count: RepetitionCount, copies: u32| -> Vec<Spot> {
        let cfg = PipelineConfig {
            scp: Some(scp.clone()),
            repetition_count: count,
            heard_call_copies: copies,
            ..Default::default()
        };
        let mut v = cfg.validator(spec.fs).unwrap();
        report.events.iter().flat_map(|e| v.ingest(e)).collect()
    };
    for count in [RepetitionCount::Strict, RepetitionCount::EveryCopy] {
        let off = replay(count, 0);
        assert!(
            off.iter().all(|s| s.spot_type != SpotType::Heard),
            "{count:?}, key off: {off:?}"
        );
        for copies in [3, 4] {
            let on = replay(count, copies);
            let non_heard: Vec<Spot> = on
                .iter()
                .filter(|s| s.spot_type != SpotType::Heard)
                .cloned()
                .collect();
            assert_eq!(
                non_heard, off,
                "{count:?}, heard_call_copies = {copies}: non-heard spots changed"
            );
            let bogus: Vec<&Spot> = on
                .iter()
                .filter(|s| s.spot_type == SpotType::Heard && !scene.contains(&s.callsign))
                .collect();
            assert!(
                bogus.is_empty(),
                "{count:?}, heard_call_copies = {copies}: bogus heard spots {bogus:?}"
            );
            assert!(
                on.iter()
                    .filter(|s| s.spot_type == SpotType::Heard)
                    .all(|s| s.policy_level == SpotPolicy::Permissive),
                "{count:?}, heard_call_copies = {copies}: {on:?}"
            );
        }
    }
}
