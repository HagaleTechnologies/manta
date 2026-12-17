//! MAN-619: strong fading signals must not flood their tracks with noise
//! characters. The attribution scenes (isolated faded, adjacent keying at
//! +150 Hz and +93.75 Hz, impulse crashes, Watterson fading) and the
//! fast-attack/slow-decay rail candidate's gates.
//!
//! Every scene is deterministic (fixed seeds, `render_scene`/
//! `render_signal`), 96 kS/s, decoded through the real pipeline
//! (`decode_samples`, `PipelineConfig`). The unkeyed window starts when
//! the target's keyed lead-in ends (found from the target's solo
//! contribution, plus 0.25 s of edge margin) and runs to scene end. The
//! counted tracks are those whose mean `TrackMeta` frequency sits within
//! half a channel (46.875 Hz) of the target's frequency. Thresholds sit
//! far from the plan-phase measurements (isolated 0, adjacent 98/104,
//! crashes 0, Watterson 0), so small decode drift cannot flip them.
//!
//! The measured numbers behind every threshold are in
//! docs/DECISIONS/2026-12-18-man619-noise-run-attribution.md, produced by
//! `cargo run -p manta-engine --example man619_noise_runs`.

use coppa_channel::watterson::WattersonPreset;
use manta_decode::decoder::DecodeConfig;
use manta_decode::events::DecoderEvent;
use manta_engine::{decode_samples, PipelineConfig};
use manta_testkit::crash::{add_crash, crash_train};
use manta_testkit::scene::{render_scene, render_signal, QsbSine, SignalSpec, WattersonFade};
use num_complex::Complex32;

const FS: f64 = 96_000.0;
const CENTER: f64 = 14_000_000.0;
const NOISE_SEED: u64 = 7;
/// Exactly channel 128 of the 93.75 Hz grid, so +93.75 Hz is the
/// one-channel neighbour and +150 Hz the moderate leak.
const TARGET_OFFSET_HZ: f64 = 12_000.0;
/// Keyed lead-in (≈11.6 s at 20 WPM) plus 25 s of key-up.
const DURATION_S: f64 = 37.0;
const LEAD_IN: &str = "V V V CQ TEST DE W1AW K";
/// Margin after the last key-down sample before the unkeyed window is
/// counted (raised-cosine fall + a little settle).
const EDGE_MARGIN_S: f64 = 0.25;
/// Half a 93.75 Hz channel: the tracks counted as "target-frequency".
const HALF_CHANNEL_HZ: f64 = 93.75 / 2.0;
/// The candidate's measured decay tau, ms: 92 -> 0 noise characters at
/// +150 Hz in these scenes (the plan-phase probe measured 98 -> 8 at
/// 3000 ms on its uncommitted scenes; the committed scenes need 10000 for
/// a full clear). Does not clear the +93.75 Hz leak (90 -> 163).
const TAU_HI_DECAY_MS: f64 = 10_000.0;

fn signal(text: &str, loop_text: bool, offset_hz: f64, snr_2500_db: f32) -> SignalSpec {
    SignalSpec {
        dit_units: 1.0,
        element_gap_units: 1.0,
        text: text.into(),
        loop_text,
        wpm: 20.0,
        offset_hz,
        snr_2500_db,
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

/// The ticket's target: 25 dB, keyed lead-in once, then key-up.
fn target() -> SignalSpec {
    signal(LEAD_IN, false, TARGET_OFFSET_HZ, 25.0)
}

/// The last key-down sample of the target's own contribution.
fn target_key_up_samples(target: &SignalSpec) -> u64 {
    let (c, _) = render_signal(target, FS, DURATION_S).unwrap();
    let peak = c.iter().map(|x| x.norm()).fold(0.0f32, f32::max);
    assert!(peak > 0.0);
    let mut last = 0usize;
    for (i, x) in c.iter().enumerate() {
        if x.norm() > 0.01 * peak {
            last = i;
        }
    }
    last as u64
}

/// Unkeyed window start, in input samples.
fn unkeyed_start() -> u64 {
    target_key_up_samples(&target()) + (EDGE_MARGIN_S * FS) as u64
}

/// Characters decoded on target-frequency tracks in the unkeyed window,
/// and the text they spell (for failure messages).
fn unkeyed_noise(report: &manta_engine::DecodeReport) -> (usize, String) {
    // Mean TrackMeta frequency per track.
    let mut freq: std::collections::HashMap<u32, (f64, u64)> = Default::default();
    for e in &report.events {
        if let DecoderEvent::TrackMeta {
            track_id, freq_hz, ..
        } = e
        {
            let e = freq.entry(*track_id).or_insert((0.0, 0));
            e.0 += *freq_hz;
            e.1 += 1;
        }
    }
    let want = CENTER + TARGET_OFFSET_HZ;
    let start = unkeyed_start();
    let mut chars = 0;
    let mut text = String::new();
    for e in &report.events {
        if let DecoderEvent::CharDecoded {
            track_id,
            sample_ts,
            glyph,
            ..
        } = e
        {
            let on_target = freq
                .get(track_id)
                .is_some_and(|v| ((v.0 / v.1.max(1) as f64) - want).abs() <= HALF_CHANNEL_HZ);
            if on_target && *sample_ts > start {
                chars += 1;
                text.push(match glyph {
                    manta_decode::tree::Glyph::Char(c) => *c,
                    manta_decode::tree::Glyph::Prosign(p) => {
                        p.token().chars().next().unwrap_or('?')
                    }
                });
            }
        }
    }
    (chars, text)
}

fn decode(samples: &[Complex32], tau_hi_decay_ms: Option<f64>) -> manta_engine::DecodeReport {
    let cfg = PipelineConfig {
        decode: DecodeConfig {
            demod: manta_decode::envelope::DemodConfig {
                tau_hi_decay_ms,
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    decode_samples(samples, FS, CENTER, &cfg).unwrap()
}

/// The ticket's Gherkin: a 25 dB signal with 10 dB power-depth slow QSB,
/// keyed lead-in then unkeyed, emits fewer than 5 characters while key-up.
#[test]
fn isolated_faded_signal_emits_fewer_than_5_chars_unkeyed() {
    let mut target = target();
    target.qsb = Some(QsbSine {
        rate_hz: 0.1,
        depth_db: 10.0,
    });
    let (samples, _) = render_scene(
        std::slice::from_ref(&target),
        FS,
        DURATION_S,
        Some(NOISE_SEED),
    )
    .unwrap();
    let report = decode(&samples, None);
    let (chars, text) = unkeyed_noise(&report);
    assert!(
        chars < 5,
        "the ticket scenario must not flood: {chars} chars in the unkeyed window: {text:?}"
    );
}

/// The reproduced ticket symptom: a 35 dB neighbour keying at +150 Hz while
/// the target is key-up floods the target-frequency track with noise
/// characters (plan-phase measurement: 98).
#[test]
fn adjacent_keying_floods_the_unkeyed_window() {
    let neighbour = signal("CQ CQ DE W1AW K", true, TARGET_OFFSET_HZ + 150.0, 35.0);
    let (samples, _) =
        render_scene(&[target(), neighbour], FS, DURATION_S, Some(NOISE_SEED)).unwrap();
    let report = decode(&samples, None);
    let (chars, text) = unkeyed_noise(&report);
    assert!(
        chars >= 5,
        "the +150 Hz leak should still flood the unkeyed window (the defect this ticket \
         measures); only {chars} chars: {text:?}"
    );
}

/// The one-channel (93.75 Hz) neighbour leak: stronger still (plan-phase
/// measurement: 104). The discriminator the demod lacks is frequency.
#[test]
fn one_channel_adjacent_keying_floods_the_unkeyed_window() {
    let neighbour = signal("CQ CQ DE W1AW K", true, TARGET_OFFSET_HZ + 93.75, 35.0);
    let (samples, _) =
        render_scene(&[target(), neighbour], FS, DURATION_S, Some(NOISE_SEED)).unwrap();
    let report = decode(&samples, None);
    let (chars, text) = unkeyed_noise(&report);
    assert!(
        chars >= 5,
        "the one-channel leak should flood the unkeyed window; only {chars} chars: {text:?}"
    );
}

/// MAN-312's band-wide crash detector already holds decoder input through
/// impulse crashes: a crash train during the unkeyed window must not
/// produce characters (plan-phase measurement: 0).
#[test]
fn impulse_train_does_not_flood_the_unkeyed_window() {
    let (mut samples, _) = render_scene(
        std::slice::from_ref(&target()),
        FS,
        DURATION_S,
        Some(NOISE_SEED),
    )
    .unwrap();
    // Crashes start after the keyed lead-in ends, through scene end:
    // widths 1-10 ms, +20..+60 dB, every 1-4 s.
    for c in crash_train(0x3333, 13.0, DURATION_S - 1.0) {
        add_crash(&mut samples, FS, &c);
    }
    let report = decode(&samples, None);
    let (chars, text) = unkeyed_noise(&report);
    assert!(
        chars < 5,
        "impulses are already held by the crash detector; {chars} chars: {text:?}"
    );
}

/// Fading alone does not flood the unkeyed window: a Watterson-Moderate
/// faded target, keyed lead-in then key-up, stays quiet (plan-phase
/// measurement: 0).
#[test]
fn faded_keyed_signal_does_not_flood_between_copy() {
    let mut target = target();
    target.watterson = Some(WattersonFade {
        preset: WattersonPreset::Moderate,
        seed: 619,
    });
    let (samples, _) = render_scene(
        std::slice::from_ref(&target),
        FS,
        DURATION_S,
        Some(NOISE_SEED),
    )
    .unwrap();
    let report = decode(&samples, None);
    let (chars, text) = unkeyed_noise(&report);
    assert!(
        chars < 5,
        "fading alone must not flood the unkeyed window; {chars} chars: {text:?}"
    );
}

/// Candidate 1, the win: with `tau_hi_decay_ms` set (10000 ms measured on
/// these scenes), the +150 Hz leak flood drops from 92 to 0 characters --
/// under the 5-character bound the ticket's scenario states.
#[test]
fn asymmetric_rail_cuts_the_leak_flood() {
    let neighbour = signal("CQ CQ DE W1AW K", true, TARGET_OFFSET_HZ + 150.0, 35.0);
    let (samples, _) =
        render_scene(&[target(), neighbour], FS, DURATION_S, Some(NOISE_SEED)).unwrap();
    let report = decode(&samples, Some(TAU_HI_DECAY_MS));
    let (chars, text) = unkeyed_noise(&report);
    assert!(
        chars < 5,
        "the asymmetric rail should cut the +150 Hz leak below the bound; {chars} chars \
         remain: {text:?}"
    );
}

/// Candidate 1, the documented limit: a one-channel (93.75 Hz) neighbour is
/// a strong in-band keyed signal by the time it reaches the target's
/// channel, and the fast-attack arm captures it. This test pins the
/// residual flood so a later selectivity/merge fix fails it loudly and
/// updates it.
#[test]
fn one_channel_leak_is_the_documented_limit() {
    let neighbour = signal("CQ CQ DE W1AW K", true, TARGET_OFFSET_HZ + 93.75, 35.0);
    let (samples, _) =
        render_scene(&[target(), neighbour], FS, DURATION_S, Some(NOISE_SEED)).unwrap();
    let report = decode(&samples, Some(TAU_HI_DECAY_MS));
    let (chars, text) = unkeyed_noise(&report);
    assert!(
        chars >= 5,
        "the one-channel leak is the documented limit of the slicer candidate; if this \
         now passes, update docs/DECISIONS/2026-12-18-man619-noise-run-attribution.md \
         and this test. {chars} chars: {text:?}"
    );
}

/// Determinism guard: the key unset, the decode is unchanged -- an
/// explicitly-`None` `tau_hi_decay_ms` (what a config file without the key
/// parses to) yields the identical event stream `PipelineConfig::default()`
/// produces, and a repeat run is byte-identical.
#[test]
fn default_config_decode_is_unchanged() {
    let neighbour = signal("CQ CQ DE W1AW K", true, TARGET_OFFSET_HZ + 150.0, 35.0);
    let (samples, _) =
        render_scene(&[target(), neighbour], FS, DURATION_S, Some(NOISE_SEED)).unwrap();
    let a = decode_samples(&samples, FS, CENTER, &PipelineConfig::default()).unwrap();
    let b = decode(&samples, None);
    assert_eq!(
        a.events, b.events,
        "an unset tau_hi_decay_ms must not change the decode"
    );
    let c = decode(&samples, None);
    assert_eq!(b.events, c.events, "decode must stay deterministic");
}
