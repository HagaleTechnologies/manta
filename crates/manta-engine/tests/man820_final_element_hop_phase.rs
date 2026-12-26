//! MAN-820: a weak call whose copy lost the final dit of a character to the
//! 12 ms debounce is spotted whatever the analysis hop grid's phase.
//!
//! The scene is the research's two-copy testkit scene (seed 4, the ticket's
//! analogue): `CQ DE DL3ABC DL3ABC K` at 31 WPM, -4 dB (2500 Hz referenced)
//! at +1,400 Hz, two copies 72 s apart start to start, independent noise
//! between, 6 s before and 8 s after, 12 kS/s. On `main` the second copy's
//! first call word reads `DL3ABK` in three of the four quarter-hop phases
//! (the last `C` loses its final dit to the debounce) and the call is spotted
//! in one phase. With the decoder's restored final element and the
//! validator's re-read (`restore_final_element`, the default) it is spotted
//! in every phase. See
//! `docs/DECISIONS/2026-12-26-man820-final-element-reread.md`.
//!
//! ```text
//! cargo test --release -p manta-engine --test man820_final_element_hop_phase -- --nocapture
//! ```

use manta_decode::events::DecoderEvent;
use manta_decode::tree::Glyph;
use manta_engine::{decode_samples, PipelineConfig};
use manta_testkit::scene::{render_scene, SignalSpec};
use num_complex::Complex32;

const FS: f64 = 12_000.0;
const CENTER_HZ: f64 = 14_014_600.0;
const CALL: &str = "DL3ABC";
const SEED: u64 = 4;
/// A quarter of the 2.67 ms hop at 12 kS/s.
const QUARTER_HOP: usize = 8;

fn signal(text: &str) -> SignalSpec {
    SignalSpec {
        text: text.to_string(),
        loop_text: false,
        wpm: 31.0,
        offset_hz: 1_400.0,
        snr_2500_db: -4.0,
        qsb: None,
        jitter: None,
        watterson: None,
        char_wpm: None,
        weight: 3.0,
        char_gap_units: 3.0,
        word_gap_units: 7.0,
        rise_ms: 5.0,
        dit_units: 1.0,
        element_gap_units: 1.0,
    }
}

/// The research appendix's generator in `gap` mode with two copies: noise
/// seeds count up from `0x820_0000 + SEED * 1000`, one per rendered piece.
fn two_copy_scene() -> Vec<Complex32> {
    let body = format!("CQ DE {CALL} {CALL} K");
    let mut nseed = 0x820_0000u64 + SEED * 1000;
    let mut all = Vec::new();
    let noise = |secs: f64, nseed: &mut u64, all: &mut Vec<Complex32>| {
        *nseed += 1;
        let (n, _) = render_scene(&[], FS, secs, Some(*nseed)).expect("noise renders");
        all.extend(n);
    };
    let one = 10.0f64;
    let period_s = 72.0f64;
    noise(6.0, &mut nseed, &mut all);
    for copy in 0..2 {
        nseed += 1;
        let (iq, _) =
            render_scene(&[signal(&body)], FS, one, Some(nseed)).expect("the copy renders");
        all.extend(iq);
        if copy == 0 {
            noise(period_s - one, &mut nseed, &mut all);
        }
    }
    noise(8.0, &mut nseed, &mut all);
    all
}

struct Phase {
    spotted: bool,
    other_calls: Vec<String>,
    restored_c: bool,
}

fn decode_phase(iq: &[Complex32], shift: usize, cfg: &PipelineConfig) -> Phase {
    let report = decode_samples(&iq[shift..], FS, CENTER_HZ, cfg).expect("the scene decodes");
    let spotted = report.spots.iter().any(|s| s.callsign == CALL);
    let other_calls = report
        .spots
        .iter()
        .filter(|s| s.callsign != CALL)
        .map(|s| s.callsign.clone())
        .collect();
    let restored_c = report.events.iter().any(|e| {
        matches!(
            e,
            DecoderEvent::CharDecoded {
                restored: Some(Glyph::Char('C')),
                ..
            }
        )
    });
    Phase {
        spotted,
        other_calls,
        restored_c,
    }
}

fn phases(iq: &[Complex32], cfg: &PipelineConfig) -> Vec<Phase> {
    (0..4)
        .map(|k| decode_phase(iq, k * QUARTER_HOP, cfg))
        .collect()
}

/// MAN-820 AC6: spotted in at least 3 of 4 phases with the restored final
/// element (measured 4), strictly fewer without it (measured 1), no other
/// call spotted in any phase, and the decoder offered `C` as a restored
/// glyph in at least one phase.
#[test]
fn a_weak_call_copied_at_every_hop_phase_is_spotted_at_most_phases() {
    let iq = two_copy_scene();
    let on = PipelineConfig::default();
    assert!(on.decode.restore_final_element, "on by default");
    let mut off = PipelineConfig::default();
    off.decode.restore_final_element = false;

    let with = phases(&iq, &on);
    let without = phases(&iq, &off);
    let count = |p: &[Phase]| p.iter().filter(|p| p.spotted).count();
    println!(
        "MAN-820 {CALL}: restore on {}/4 phases, off {}/4",
        count(&with),
        count(&without)
    );
    for p in with.iter().chain(&without) {
        assert!(p.other_calls.is_empty(), "other calls: {:?}", p.other_calls);
    }
    assert!(count(&with) >= 3, "on: {}/4", count(&with));
    assert!(
        count(&without) < count(&with),
        "off {} vs on {}",
        count(&without),
        count(&with)
    );
    assert!(with.iter().any(|p| p.restored_c), "no restored C offered");
    assert!(
        without.iter().all(|p| !p.restored_c),
        "restore off offers nothing"
    );
}
