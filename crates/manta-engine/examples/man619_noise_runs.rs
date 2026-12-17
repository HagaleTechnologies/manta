//! MAN-619 measurement harness: the per-cause noise-run attribution scenes
//! (isolated faded target, adjacent keying at +150 Hz and +93.75 Hz,
//! impulse crash train) plus the Watterson-Poor copy-cost scene, each
//! decoded under every A/B leg (unset / slicer / blanker observe / blanker
//! apply), printing the per-cause table the decision record quotes.
//!
//! Run: `cargo run -p manta-engine --example man619_noise_runs`
//!
//! The scenes are the same deterministic 96 kS/s fixtures
//! `tests/man619_noise_runs.rs` pins; this example adds the legs and the
//! copy-quality side of the A/B. The numbers land in
//! docs/DECISIONS/2026-12-18-man619-noise-run-attribution.md.

use coppa_channel::watterson::WattersonPreset;
use manta_decode::events::DecoderEvent;
use manta_engine::{
    decode_samples, ConditioningConfig, PipelineConfig, StageMode as CondStageMode,
};
use manta_testkit::crash::{add_crash, crash_train};
use manta_testkit::scene::{render_scene, render_signal, QsbSine, SignalSpec, WattersonFade};
use num_complex::Complex32;

const FS: f64 = 96_000.0;
const CENTER: f64 = 14_000_000.0;
const NOISE_SEED: u64 = 7;
const TARGET_OFFSET_HZ: f64 = 12_000.0;
const DURATION_S: f64 = 37.0;
const LEAD_IN: &str = "V V V CQ TEST DE W1AW K";
const NEIGHBOUR_TEXT: &str = "CQ CQ DE W1AW K";
const TAU_HI_DECAY_MS: f64 = 10_000.0;
/// Watterson-Poor copy-cost scene: 25 dB looping signal, 60 s.
const COPY_TEXT: &str = "CQ TEST DE W1AW K";
const COPY_DURATION_S: f64 = 60.0;
const HALF_CHANNEL_HZ: f64 = 93.75 / 2.0;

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

fn target() -> SignalSpec {
    signal(LEAD_IN, false, TARGET_OFFSET_HZ, 25.0)
}

/// The last key-down sample of the target's own contribution.
fn target_key_up_samples(target: &SignalSpec) -> u64 {
    let (c, _) = render_signal(target, FS, DURATION_S).unwrap();
    let peak = c.iter().map(|x| x.norm()).fold(0.0f32, f32::max);
    let mut last = 0usize;
    for (i, x) in c.iter().enumerate() {
        if x.norm() > 0.01 * peak {
            last = i;
        }
    }
    last as u64
}

fn leg_config(leg: &str) -> PipelineConfig {
    let mut cfg = PipelineConfig::default();
    match leg {
        "unset" => {}
        "slicer" => {
            cfg.decode.demod.tau_hi_decay_ms = Some(TAU_HI_DECAY_MS);
        }
        "blanker-observe" => {
            cfg.conditioning = ConditioningConfig {
                impulse: CondStageMode::Observe,
                ..Default::default()
            };
        }
        "blanker-apply" => {
            cfg.conditioning = ConditioningConfig {
                impulse: CondStageMode::Apply,
                ..Default::default()
            };
        }
        _ => unreachable!("unknown leg {leg}"),
    }
    cfg
}

/// (unkeyed-window characters on target-frequency tracks, the text).
fn unkeyed_noise(report: &manta_engine::DecodeReport, key_up: u64) -> (usize, String) {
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
    let start = key_up + (0.25 * FS) as u64;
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
                if let manta_decode::tree::Glyph::Char(c) = glyph {
                    text.push(*c);
                }
            }
        }
    }
    (chars, text)
}

/// Copy quality for the looping scene: total decoded characters on the
/// target-frequency track, and how many of the keyed payload's characters
/// survive in order in the decoded text (greedy subsequence match).
fn copy_quality(report: &manta_engine::DecodeReport, keyed: &str) -> (usize, usize) {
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
    let mut decoded = String::new();
    for e in &report.events {
        if let DecoderEvent::CharDecoded {
            track_id, glyph, ..
        } = e
        {
            let on_target = freq
                .get(track_id)
                .is_some_and(|v| ((v.0 / v.1.max(1) as f64) - want).abs() <= HALF_CHANNEL_HZ);
            if on_target {
                if let manta_decode::tree::Glyph::Char(c) = glyph {
                    decoded.push(*c);
                }
            }
        }
    }
    let keyed: Vec<char> = keyed.chars().filter(|c| *c != ' ').collect();
    let decoded: Vec<char> = decoded.chars().filter(|c| *c != ' ').collect();
    let mut matched = 0usize;
    let mut ki = 0usize;
    for &d in &decoded {
        // In-order match: each decoded character claims the next equal
        // keyed character at or after the last claim. A decoded character
        // with no remaining match is simply unmatched -- the scan position
        // stays put so later characters can still match.
        if let Some(j) = keyed[ki..].iter().position(|&k| k == d) {
            matched += 1;
            ki += j + 1;
        }
    }
    (decoded.len(), matched)
}

fn decode(samples: &[Complex32], cfg: &PipelineConfig) -> manta_engine::DecodeReport {
    decode_samples(samples, FS, CENTER, cfg).unwrap()
}

fn main() {
    let key_up = target_key_up_samples(&target());

    // ---- The four attribution scenes ----
    let mut isolated = target();
    isolated.qsb = Some(QsbSine {
        rate_hz: 0.1,
        depth_db: 10.0,
    });
    let (scene_isolated, _) = render_scene(
        std::slice::from_ref(&isolated),
        FS,
        DURATION_S,
        Some(NOISE_SEED),
    )
    .unwrap();

    let neighbour150 = signal(NEIGHBOUR_TEXT, true, TARGET_OFFSET_HZ + 150.0, 35.0);
    let (scene_150, _) =
        render_scene(&[target(), neighbour150], FS, DURATION_S, Some(NOISE_SEED)).unwrap();

    let neighbour9375 = signal(NEIGHBOUR_TEXT, true, TARGET_OFFSET_HZ + 93.75, 35.0);
    let (scene_9375, _) =
        render_scene(&[target(), neighbour9375], FS, DURATION_S, Some(NOISE_SEED)).unwrap();

    let (mut scene_crash, _) = render_scene(
        std::slice::from_ref(&target()),
        FS,
        DURATION_S,
        Some(NOISE_SEED),
    )
    .unwrap();
    for c in crash_train(0x3333, 13.0, DURATION_S - 1.0) {
        add_crash(&mut scene_crash, FS, &c);
    }

    // ---- The Watterson-Poor copy-cost scene ----
    let mut poor = signal(COPY_TEXT, true, TARGET_OFFSET_HZ, 25.0);
    poor.watterson = Some(WattersonFade {
        preset: WattersonPreset::Poor,
        seed: 619,
    });
    let (scene_poor, texts) = render_scene(
        std::slice::from_ref(&poor),
        FS,
        COPY_DURATION_S,
        Some(NOISE_SEED),
    )
    .unwrap();
    let keyed = texts.first().cloned().unwrap_or_default();

    let legs = ["unset", "slicer", "blanker-observe", "blanker-apply"];
    let scenes: [(&str, &Vec<Complex32>); 5] = [
        ("isolated+qsb10db", &scene_isolated),
        ("adjacent+150hz", &scene_150),
        ("adjacent+93.75hz", &scene_9375),
        ("crash-train", &scene_crash),
        ("watterson-poor-copy", &scene_poor),
    ];

    println!("MAN-619 per-cause table (chars in the unkeyed window on target-frequency tracks)");
    println!("scene                  leg               chars   sample");
    for (name, samples) in scenes {
        for leg in legs {
            let cfg = leg_config(leg);
            let report = decode(samples, &cfg);
            if name == "watterson-poor-copy" {
                let (total, matched) = copy_quality(&report, &keyed);
                println!(
                    "{name:22} {leg:17} {total:6} (matched {matched} of keyed {})",
                    keyed.chars().filter(|c| *c != ' ').count()
                );
            } else {
                let (chars, text) = unkeyed_noise(&report, key_up);
                let sample: String = text.chars().take(20).collect();
                println!("{name:22} {leg:17} {chars:6}   {sample:?}");
            }
        }
    }
    println!(
        "\nscenes: {} kS/s, duration {} s (copy scene {} s), target {} dB at +{} Hz, \
         neighbour {} dB looping, crash train seed 0x3333",
        FS as i64 / 1000,
        DURATION_S,
        COPY_DURATION_S,
        25,
        TARGET_OFFSET_HZ,
        35
    );
    println!(
        "slicer leg: [decode] tau_hi_decay_ms = {TAU_HI_DECAY_MS}; blanker legs: \
         [input] impulse_suppress observe/apply"
    );
}
