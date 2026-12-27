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
//! MAN-627: the one-channel (+93.75 Hz) scenes identify the target by
//! track ID instead (`Census`): the track promoted near the target before
//! its key-up that carries the keyed lead-in, plus any replacement track
//! whose promotion or contemporaneous `TrackMeta` sits nearer the target
//! than the neighbour. The legacy feed's adjacent-leakage limiter keeps
//! that census below five characters with either rail setting, while the
//! neighbour keeps copying on its own track.
//!
//! The measured numbers behind every threshold are in
//! docs/DECISIONS/2026-12-18-man619-noise-run-attribution.md and
//! docs/DECISIONS/2026-12-22-man627-adjacent-track-selectivity.md, produced
//! by `cargo run -p manta-engine --example man619_noise_runs`.

use coppa_channel::watterson::WattersonPreset;
use manta_decode::decoder::DecodeConfig;
use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_engine::{decode_samples, PipelineConfig};
use manta_testkit::crash::{add_crash, crash_train};
use manta_testkit::scene::{mix, render_scene, render_signal, QsbSine, SignalSpec, WattersonFade};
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

/// MAN-627 AC1: a key-up target beside a keyed one-channel (93.75 Hz)
/// neighbour. Before MAN-627 the leaked neighbour keying decoded on the
/// target's track (90 characters). With the default pipeline the target's
/// track now stays below five characters while unkeyed, still carries its
/// keyed lead-in, and the neighbour keeps copying on its own track.
#[test]
fn one_channel_adjacent_keying_stays_below_five() {
    let report = decode(&one_channel_scene(), None);
    one_channel_census(&report).assert_quiet_target("default rail");
}

/// MAN-825 AC5: `manta decode --without adjacent-cap` clears
/// `decode.adjacent_cap`, and the one-channel leak MAN-627 closed (90
/// characters before it) decodes on the key-up target's track again; the
/// default keeps the target quiet.
#[test]
fn adjacent_cap_off_lets_the_neighbour_leak_back() {
    let samples = one_channel_scene();
    let on = one_channel_census(&decode(&samples, None));
    let cfg = PipelineConfig {
        decode: DecodeConfig {
            adjacent_cap: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let off = one_channel_census(&decode_samples(&samples, FS, CENTER, &cfg).unwrap());
    eprintln!("default: {}", on.describe());
    eprintln!("adjacent-cap off: {}", off.describe());
    assert_eq!(on.window_chars, 0, "default: {}", on.describe());
    assert!(
        off.window_chars > 0,
        "the leak should come back with the cap off: {}",
        off.describe()
    );
}

/// MAN-627 AC2: the same scene with the slow-decay rail (MAN-619's
/// candidate measured 163 characters here) also stays below five.
#[test]
fn one_channel_adjacent_keying_stays_below_five_with_slow_rail() {
    let report = decode(&one_channel_scene(), Some(TAU_HI_DECAY_MS));
    one_channel_census(&report).assert_quiet_target("slow rail");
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

// ---------------------------------------------------------------------------
// MAN-627: one-channel adjacent keying, by track identity.
// ---------------------------------------------------------------------------

/// The one-channel neighbour: exactly one 93.75 Hz channel above the
/// target.
const ONE_CHANNEL_HZ: f64 = 93.75;
/// The MAN-619 neighbour's looping text.
const NEIGHBOUR_TEXT: &str = "CQ CQ DE W1AW K";
/// The AC4/AC5 calls.
const PAIR_TARGET_TEXT: &str = "V V V CQ TEST DE K1ABC K";
const PAIR_NEIGHBOUR_TEXT: &str = "CQ CQ DE W1XYZ K";
const RETURN_TARGET_TEXT: &str = "V V V CQ TEST DE N1AA K";
/// AC4's equal-power pair length, s.
const PAIR_DURATION_S: f64 = 18.0;
/// AC5: the neighbour starts this far into the scene, s.
const RETURN_NEIGHBOUR_START_S: f64 = 4.0;
/// AC5: quiet interval between the target's transmissions, s.
const RETURN_PAUSE_S: f64 = 3.0;
/// AC5: padding after the second transmission's last keyed sample, s.
const RETURN_TAIL_S: f64 = 3.0;

/// The MAN-619 +93.75 Hz scene: the 25 dB target's lead-in then key-up,
/// beside the looping 35 dB neighbour.
fn one_channel_scene() -> Vec<Complex32> {
    let neighbour = signal(
        NEIGHBOUR_TEXT,
        true,
        TARGET_OFFSET_HZ + ONE_CHANNEL_HZ,
        35.0,
    );
    render_scene(&[target(), neighbour], FS, DURATION_S, Some(NOISE_SEED))
        .unwrap()
        .0
}

/// The first and last samples of `c` above one percent of its peak.
fn keyed_span(c: &[Complex32]) -> (usize, usize) {
    let peak = c.iter().map(|x| x.norm()).fold(0.0f32, f32::max);
    assert!(peak > 0.0, "the contribution is silent");
    let keyed = |x: &Complex32| x.norm() > 0.01 * peak;
    let first = c.iter().position(keyed).unwrap();
    let last = c.iter().rposition(keyed).unwrap();
    (first, last)
}

/// `c` delayed by `by` samples into a buffer of `n`.
fn delayed(c: &[Complex32], by: usize, n: usize) -> Vec<Complex32> {
    let mut out = vec![Complex32::new(0.0, 0.0); n];
    if by < n {
        let len = (n - by).min(c.len());
        out[by..by + len].copy_from_slice(&c[..len]);
    }
    out
}

fn glyph_text(glyph: &manta_decode::tree::Glyph) -> String {
    match glyph {
        manta_decode::tree::Glyph::Char(c) => c.to_string(),
        manta_decode::tree::Glyph::Prosign(p) => p.token().to_string(),
    }
}

/// Whether `f` sits within half a channel of `want` and nearer it than
/// `other`.
fn nearer(f: f64, want: f64, other: f64) -> bool {
    (f - want).abs() <= HALF_CHANNEL_HZ && (f - want).abs() < (f - other).abs()
}

/// One scene's target and neighbour tracks, by identity.
struct Census {
    target_hz: f64,
    neighbour_hz: f64,
    /// The original target track: promoted near the target before
    /// `window.0`, with the most characters before it.
    target: Option<u32>,
    /// The neighbour's track: promoted near the neighbour, with the most
    /// characters in the window.
    neighbour: Option<u32>,
    /// Target-track text up to `window.0`.
    lead_in: String,
    /// Characters in the window on the target ID or a replacement ID.
    window_chars: usize,
    window_text: String,
    /// Replacement IDs counted in the window.
    replacements: Vec<u32>,
    /// Neighbour-track text in the window.
    neighbour_text: String,
    /// Per ID: promotion frequency and mean `TrackMeta` frequency.
    freqs: Vec<(u32, Option<f64>, Option<f64>)>,
}

impl Census {
    fn new(
        report: &manta_engine::DecodeReport,
        target_hz: f64,
        neighbour_hz: f64,
        window: (u64, Option<u64>),
    ) -> Self {
        use std::collections::BTreeMap;
        let (start, end) = window;
        let in_window = |ts: u64| ts > start && end.is_none_or(|e| ts < e);
        let mut promo: BTreeMap<u32, (u64, f64)> = BTreeMap::new();
        let mut meta: BTreeMap<u32, Vec<(u64, f64)>> = BTreeMap::new();
        let mut before: BTreeMap<u32, String> = BTreeMap::new();
        let mut during: BTreeMap<u32, String> = BTreeMap::new();
        let mut during_count: BTreeMap<u32, usize> = BTreeMap::new();
        for e in &report.events {
            match e {
                DecoderEvent::TrackPromoted {
                    track_id,
                    sample_ts,
                    freq_hz,
                } => {
                    promo.entry(*track_id).or_insert((*sample_ts, *freq_hz));
                }
                DecoderEvent::TrackMeta {
                    track_id,
                    sample_ts,
                    freq_hz,
                    ..
                } => meta
                    .entry(*track_id)
                    .or_default()
                    .push((*sample_ts, *freq_hz)),
                DecoderEvent::CharDecoded {
                    track_id,
                    sample_ts,
                    glyph,
                    ..
                } => {
                    if *sample_ts <= start {
                        before
                            .entry(*track_id)
                            .or_default()
                            .push_str(&glyph_text(glyph));
                    } else if in_window(*sample_ts) {
                        during
                            .entry(*track_id)
                            .or_default()
                            .push_str(&glyph_text(glyph));
                        *during_count.entry(*track_id).or_default() += 1;
                    }
                }
                _ => {}
            }
        }
        let chars_before = |id: &u32| before.get(id).map_or(0, |t| t.chars().count());
        let target = promo
            .iter()
            .filter(|(_, (ts, f))| *ts <= start && nearer(*f, target_hz, neighbour_hz))
            .max_by_key(|(id, _)| (chars_before(id), std::cmp::Reverse(**id)))
            .map(|(id, _)| *id);
        let neighbour = promo
            .iter()
            .filter(|(id, (_, f))| Some(**id) != target && nearer(*f, neighbour_hz, target_hz))
            .max_by_key(|(id, _)| {
                (
                    during_count.get(id).copied().unwrap_or(0),
                    std::cmp::Reverse(**id),
                )
            })
            .map(|(id, _)| *id);
        let replacements: Vec<u32> = during_count
            .keys()
            .copied()
            .filter(|id| Some(*id) != target && Some(*id) != neighbour)
            .filter(|id| {
                promo
                    .get(id)
                    .is_some_and(|(_, f)| nearer(*f, target_hz, neighbour_hz))
                    || meta.get(id).is_some_and(|m| {
                        m.iter()
                            .any(|(ts, f)| in_window(*ts) && nearer(*f, target_hz, neighbour_hz))
                    })
            })
            .collect();
        let mut window_chars = 0;
        let mut window_text = String::new();
        for e in &report.events {
            if let DecoderEvent::CharDecoded {
                track_id,
                sample_ts,
                glyph,
                ..
            } = e
            {
                let counted = Some(*track_id) == target || replacements.contains(track_id);
                if counted && in_window(*sample_ts) {
                    window_chars += 1;
                    window_text.push_str(&glyph_text(glyph));
                }
            }
        }
        let ids: std::collections::BTreeSet<u32> =
            promo.keys().chain(meta.keys()).copied().collect();
        let freqs = ids
            .into_iter()
            .map(|id| {
                let p = promo.get(&id).map(|(_, f)| *f);
                let m = meta
                    .get(&id)
                    .map(|v| v.iter().map(|(_, f)| f).sum::<f64>() / v.len() as f64);
                (id, p, m)
            })
            .collect();
        Self {
            target_hz,
            neighbour_hz,
            lead_in: target
                .and_then(|id| before.get(&id).cloned())
                .unwrap_or_default(),
            neighbour_text: neighbour
                .and_then(|id| during.get(&id).cloned())
                .unwrap_or_default(),
            target,
            neighbour,
            window_chars,
            window_text,
            replacements,
            freqs,
        }
    }

    /// Everything a failure message needs: IDs, lead-in, window glyphs and
    /// measured frequencies.
    fn describe(&self) -> String {
        format!(
            "target {:?} (want {:.2} Hz), neighbour {:?} (want {:.2} Hz), replacements \
             {:?}; lead-in {:?}; {} window chars {:?}; neighbour copy {:?}; per-ID \
             (promotion Hz, mean TrackMeta Hz): {:?}",
            self.target,
            self.target_hz,
            self.neighbour,
            self.neighbour_hz,
            self.replacements,
            self.lead_in,
            self.window_chars,
            self.window_text,
            self.neighbour_text,
            self.freqs
        )
    }

    /// AC1/AC2: the target track exists and carries its lead-in, the
    /// neighbour copies on a distinct track during the pause, and the
    /// target census stays below five characters.
    fn assert_quiet_target(&self, leg: &str) {
        let d = self.describe();
        eprintln!("{leg}: {d}");
        assert!(self.target.is_some(), "{leg}: no target track: {d}");
        assert!(
            self.lead_in.contains("CQTESTDEW1AW"),
            "{leg}: the target's keyed lead-in must still copy: {d}"
        );
        assert!(
            self.neighbour.is_some() && self.neighbour != self.target,
            "{leg}: the neighbour needs its own track: {d}"
        );
        assert!(
            self.neighbour_text.contains("W1AW"),
            "{leg}: the neighbour must keep copying during the target's pause: {d}"
        );
        assert!(
            self.window_chars < 5,
            "{leg}: a key-up target must not decode its neighbour's keying: {d}"
        );
    }
}

fn one_channel_census(report: &manta_engine::DecodeReport) -> Census {
    Census::new(
        report,
        CENTER + TARGET_OFFSET_HZ,
        CENTER + TARGET_OFFSET_HZ + ONE_CHANNEL_HZ,
        (unkeyed_start(), None),
    )
}

/// MAN-627 AC4: two independently keyed 25 dB on-bin signals one channel
/// apart keep distinct tracks and copy their own calls while both key.
#[test]
fn independent_one_channel_pair_copies_both_calls() {
    let target = signal(PAIR_TARGET_TEXT, false, TARGET_OFFSET_HZ, 25.0);
    let neighbour = signal(
        PAIR_NEIGHBOUR_TEXT,
        true,
        TARGET_OFFSET_HZ + ONE_CHANNEL_HZ,
        25.0,
    );
    let (solo, _) = render_signal(&target, FS, PAIR_DURATION_S).unwrap();
    let (_, key_up) = keyed_span(&solo);
    let (samples, _) =
        render_scene(&[target, neighbour], FS, PAIR_DURATION_S, Some(NOISE_SEED)).unwrap();
    let report = decode(&samples, None);
    // The lead-in window: everything up to the target's key-up. The
    // neighbour's copy over the same interval is what `before` holds for it.
    let start = key_up as u64;
    let c = Census::new(
        &report,
        CENTER + TARGET_OFFSET_HZ,
        CENTER + TARGET_OFFSET_HZ + ONE_CHANNEL_HZ,
        (start, None),
    );
    let neighbour_lead = report
        .events
        .iter()
        .filter_map(|e| match e {
            DecoderEvent::CharDecoded {
                track_id,
                sample_ts,
                glyph,
                ..
            } if Some(*track_id) == c.neighbour && *sample_ts <= start => Some(glyph_text(glyph)),
            _ => None,
        })
        .collect::<String>();
    let d = c.describe();
    eprintln!("pair: {d}; neighbour lead-in copy {neighbour_lead:?}");
    assert!(
        c.target.is_some() && c.neighbour.is_some(),
        "both tracks: {d}"
    );
    assert_ne!(c.target, c.neighbour, "distinct track IDs: {d}");
    assert!(
        c.lead_in.contains("K1ABC"),
        "the target copies its own call before its key-up: {d}"
    );
    assert!(
        neighbour_lead.contains("W1XYZ"),
        "the neighbour copies its own call while the target keys; neighbour \
         text {neighbour_lead:?}: {d}"
    );
}

/// AC5's scene and its windows: the target's first transmission, a 3 s
/// quiet interval, its second transmission at the same frequency and
/// level, and the 35 dB neighbour looping from 4 s in. Returns the samples,
/// the pause window `(first key-up + margin, second first key-down)` and
/// the second transmission's last keyed sample.
fn return_scene() -> (Vec<Complex32>, (u64, u64), u64) {
    let first = signal(PAIR_TARGET_TEXT, false, TARGET_OFFSET_HZ, 25.0);
    let second = signal(RETURN_TARGET_TEXT, false, TARGET_OFFSET_HZ, 25.0);
    let neighbour = signal(
        PAIR_NEIGHBOUR_TEXT,
        true,
        TARGET_OFFSET_HZ + ONE_CHANNEL_HZ,
        35.0,
    );
    let (first_c, _) = render_signal(&first, FS, DURATION_S).unwrap();
    let (second_c, _) = render_signal(&second, FS, DURATION_S).unwrap();
    let (_, first_up) = keyed_span(&first_c);
    let (second_lead, second_up) = keyed_span(&second_c);
    // The second transmission's first keyed sample lands the pause after
    // the first one's last.
    let second_down = first_up + (RETURN_PAUSE_S * FS) as usize;
    let shift = second_down - second_lead;
    let second_end = shift + second_up;
    let n = second_end + (RETURN_TAIL_S * FS) as usize;
    let duration = n as f64 / FS;
    let neighbour_start = (RETURN_NEIGHBOUR_START_S * FS) as usize;
    let (neighbour_c, _) = render_signal(&neighbour, FS, duration).unwrap();
    let a = delayed(&first_c, 0, n);
    let b = delayed(&second_c, shift, n);
    let c = delayed(&neighbour_c, neighbour_start, n);
    let samples = mix(&[&a, &b, &c], n, Some(NOISE_SEED));
    let pause = (
        first_up as u64 + (EDGE_MARGIN_S * FS) as u64,
        second_down as u64,
    );
    (samples, pause, second_end as u64)
}

/// MAN-627 AC5: after a 3 s pause beside the keying neighbour, the
/// target's second call copies on its original track; the pause stays
/// below five characters; the neighbour copies; and no bookkeeping close
/// merges the target into the neighbour.
#[test]
fn one_channel_target_resumes_on_its_original_track() {
    let (samples, pause, second_end) = return_scene();
    let report = decode(&samples, None);
    let target_hz = CENTER + TARGET_OFFSET_HZ;
    let neighbour_hz = target_hz + ONE_CHANNEL_HZ;
    let c = Census::new(&report, target_hz, neighbour_hz, (pause.0, Some(pause.1)));
    let d = c.describe();
    eprintln!("return: {d}");
    let target = c.target.expect("a target track before the pause");
    assert!(
        c.lead_in.contains("K1ABC"),
        "the target's first call copies before the pause: {d}"
    );
    assert!(
        c.window_chars < 5,
        "the pause beside the keying neighbour must stay quiet: {d}"
    );
    let after: String = report
        .events
        .iter()
        .filter_map(|e| match e {
            DecoderEvent::CharDecoded {
                track_id,
                sample_ts,
                glyph,
                ..
            } if *track_id == target && *sample_ts >= pause.1 => Some(glyph_text(glyph)),
            _ => None,
        })
        .collect();
    assert!(
        after.contains("N1AA"),
        "the second call must copy on the original target track {target} \
         (second transmission ends at sample {second_end}); after-pause text \
         {after:?}: {d}"
    );
    let neighbour_copy: String = report
        .events
        .iter()
        .filter_map(|e| match e {
            DecoderEvent::CharDecoded {
                track_id, glyph, ..
            } if Some(*track_id) == c.neighbour => Some(glyph_text(glyph)),
            _ => None,
        })
        .collect();
    assert!(
        c.neighbour.is_some_and(|nb| nb != target) && neighbour_copy.contains("W1XYZ"),
        "the neighbour copies its call on its own track; neighbour text \
         {neighbour_copy:?}: {d}"
    );
    let merged = report.events.iter().any(|e| {
        matches!(
            e,
            DecoderEvent::TrackClosed {
                track_id,
                closure: ClosureKind::Bookkeeping { survivor_track_id },
                ..
            } if *track_id == target && survivor_track_id.is_some() && *survivor_track_id == c.neighbour
        )
    });
    assert!(!merged, "the target must not merge into the neighbour: {d}");
}

/// MAN-627 AC6: the limiter keeps the decode deterministic: replaying the
/// default +93.75 Hz scene yields identical ordered events and identical
/// serialized spots.
#[test]
fn one_channel_selectivity_is_deterministic() {
    let samples = one_channel_scene();
    let a = decode(&samples, None);
    let b = decode(&samples, None);
    assert_eq!(a.events, b.events, "events must replay identically");
    assert_eq!(
        serde_json::to_string(&a.spots).unwrap(),
        serde_json::to_string(&b.spots).unwrap(),
        "spots must serialize identically"
    );
}
