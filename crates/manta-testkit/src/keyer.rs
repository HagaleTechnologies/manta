//! Text -> keyed CW envelope: raised-cosine edges, optional timing jitter.
//! SPEC §7 preamble.

use crate::gaussian_pair;
use anyhow::{bail, Result};
use manta_decode::tree::pattern_for;
use rand_chacha::ChaCha8Rng;
use rand_core::SeedableRng;

/// Per-segment timing jitter for the keyer. SPEC §7.
#[derive(Debug, Clone, Copy)]
pub struct Jitter {
    /// Fractional sigma per timing segment (SPEC §7: 8 % where stated).
    pub sigma: f32,
    pub seed: u64,
}

/// Keying parameters: speed, edge shape, optional jitter. SPEC §7.
#[derive(Debug, Clone, Copy)]
pub struct KeyerSpec {
    /// Effective/word speed. With `char_wpm: None`, this is also the
    /// character speed (the pre-Farnsworth behavior). With `char_wpm:
    /// Some(_)`, this is the *slower* overall pace (SPEC §7 V10).
    pub wpm: f32,
    /// Farnsworth character speed (SPEC §7 V10: characters keyed faster
    /// than the overall word-boundary pacing). `None` = no Farnsworth
    /// stretching; `wpm` alone sets both content and spacing timing.
    pub char_wpm: Option<f32>,
    /// Raised-cosine rise/fall, contained inside the element. SPEC §7: 5 ms.
    pub rise_ms: f64,
    pub jitter: Option<Jitter>,
    /// Dah:dit duration ratio. Standard Morse is 3.0; SPEC v2 §8.2 VR6
    /// exercises non-standard operator "weighting" (2.6/3.4) that a
    /// classical decoder's 3:1-tuned thresholds must still tolerate.
    pub weight: f32,
    /// Inter-character gap, in dit units (of `gap_unit`). Standard Morse is
    /// 3.0; SPEC v2 §8.2 VR7 tightens this to 2.5 (Farnsworth-free tight
    /// spacing).
    pub char_gap_units: f32,
    /// Inter-word gap, in dit units (of `gap_unit`). Standard Morse is 7.0;
    /// SPEC v2 §8.2 VR7 tightens this to 5.0.
    pub word_gap_units: f32,
    /// Dot mark length, in dit units. Standard Morse is 1.0; MAN-315's
    /// VW3/VW4 key bug-key (short) and heavy hand-key (long) dots.
    pub dit_units: f32,
    /// Gap between the elements of one character, in dit units. Standard
    /// Morse is 1.0 (MAN-315 VW3/VW4).
    pub element_gap_units: f32,
}

impl KeyerSpec {
    /// A clean keyer at `wpm` with 5 ms raised-cosine edges, no jitter, and
    /// standard 3:1 weighting / 3-dit char gap / 7-dit word gap. SPEC §7.
    pub fn new(wpm: f32) -> Self {
        KeyerSpec {
            wpm,
            char_wpm: None,
            rise_ms: 5.0,
            jitter: None,
            weight: 3.0,
            char_gap_units: 3.0,
            word_gap_units: 7.0,
            dit_units: 1.0,
            element_gap_units: 1.0,
        }
    }
}

/// SPEC §7 V10 Farnsworth timing, standard PARIS-reference derivation:
/// content (dits/dahs + intra-character element gaps) run at `char_wpm`'s
/// unit; inter-character/inter-word gaps are stretched to a slower
/// `gap_unit_ms` so the overall pace matches `word_wpm`. The reference word
/// "PARIS " = 31 content units + 19 spacing units = 50 units total (the
/// standard definition of WPM in Morse), giving:
/// `gap_unit = (50 * 1200/word_wpm - 31 * content_unit) / 19`.
fn units_ms(word_wpm: f32, char_wpm: Option<f32>) -> (f64, f64) {
    let content_wpm = char_wpm.unwrap_or(word_wpm);
    let content_unit = 1200.0 / content_wpm as f64;
    let gap_unit = match char_wpm {
        None => content_unit,
        Some(_) => {
            let target_word_ms = 50.0 * 1200.0 / word_wpm as f64;
            (target_word_ms - 31.0 * content_unit) / 19.0
        }
    };
    (content_unit, gap_unit)
}

#[derive(Debug, Clone, Copy)]
struct Segment {
    on: bool,
    dur_ms: f64,
}

struct SegmentBuilder {
    segs: Vec<Segment>,
    rng: Option<(ChaCha8Rng, f64)>,
}

impl SegmentBuilder {
    fn new(jitter: Option<Jitter>) -> Self {
        let rng = jitter.map(|j| (ChaCha8Rng::seed_from_u64(j.seed), j.sigma as f64));
        SegmentBuilder {
            segs: Vec::new(),
            rng,
        }
    }

    fn push(&mut self, on: bool, nominal_ms: f64) {
        let dur_ms = match &mut self.rng {
            None => nominal_ms,
            Some((rng, sigma)) => {
                let (z, _) = gaussian_pair(rng);
                nominal_ms * (1.0 + *sigma * z.clamp(-3.0, 3.0))
            }
        };
        self.segs.push(Segment { on, dur_ms });
    }
}

fn normalize(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

/// Append one word's segments. `unit` = dit ms (content/char speed).
/// `gap_unit` = inter-character gap ms (spacing speed; equals `unit` unless
/// Farnsworth is active). From `spec`: `weight` = dah:dit ratio (3.0
/// nominal), `dit_units` = dot length and `element_gap_units` = element gap,
/// in `unit`s (1.0 nominal), `char_gap_units` = inter-character gap, in
/// `gap_unit`s (3.0 nominal). Returns Err on unknown chars.
fn push_word(
    b: &mut SegmentBuilder,
    word: &str,
    unit: f64,
    gap_unit: f64,
    spec: &KeyerSpec,
) -> Result<()> {
    let chars: Vec<char> = word.chars().collect();
    for (ci, c) in chars.iter().enumerate() {
        let Some(pattern) = pattern_for(*c) else {
            bail!("character '{}' has no Morse encoding", c.escape_debug());
        };
        let els: Vec<char> = pattern.chars().collect();
        for (ei, e) in els.iter().enumerate() {
            b.push(
                true,
                if *e == '.' {
                    spec.dit_units as f64 * unit
                } else {
                    spec.weight as f64 * unit
                },
            );
            if ei < els.len() - 1 {
                b.push(false, spec.element_gap_units as f64 * unit);
            }
        }
        if ci < chars.len() - 1 {
            b.push(false, spec.char_gap_units as f64 * gap_unit);
        }
    }
    Ok(())
}

fn render(segs: &[Segment], rise_ms: f64, fs: f64, total_samples: Option<usize>) -> Vec<f32> {
    let total_ms: f64 = segs.iter().map(|s| s.dur_ms).sum();
    let n = total_samples.unwrap_or((total_ms / 1000.0 * fs).round() as usize);
    let mut env = vec![0.0f32; n];
    let mut seg_idx = 0usize;
    let mut seg_start_ms = 0.0f64;
    for (i, v) in env.iter_mut().enumerate() {
        let t_ms = i as f64 * 1000.0 / fs;
        while seg_idx < segs.len() && t_ms >= seg_start_ms + segs[seg_idx].dur_ms {
            seg_start_ms += segs[seg_idx].dur_ms;
            seg_idx += 1;
        }
        if seg_idx >= segs.len() {
            break; // zero tail
        }
        let seg = segs[seg_idx];
        if !seg.on {
            continue;
        }
        let t_in = t_ms - seg_start_ms;
        let rise = rise_ms.min(seg.dur_ms / 2.0);
        let up = if t_in < rise {
            0.5 * (1.0 - (std::f64::consts::PI * t_in / rise).cos())
        } else {
            1.0
        };
        let t_rem = seg.dur_ms - t_in;
        let down = if t_rem < rise {
            0.5 * (1.0 - (std::f64::consts::PI * t_rem / rise).cos())
        } else {
            1.0
        };
        *v = up.min(down) as f32;
    }
    env
}

/// Key `text` once. Returns (envelope at fs, normalized keyed text). SPEC §7.
pub fn key_text(text: &str, spec: &KeyerSpec, fs: f64) -> Result<(Vec<f32>, String)> {
    let norm = normalize(text);
    let (unit, gap_unit) = units_ms(spec.wpm, spec.char_wpm);
    let mut b = SegmentBuilder::new(spec.jitter);
    let words: Vec<&str> = norm.split(' ').collect();
    for (wi, w) in words.iter().enumerate() {
        push_word(&mut b, w, unit, gap_unit, spec)?;
        if wi < words.len() - 1 {
            b.push(false, spec.word_gap_units as f64 * gap_unit);
        }
    }
    let env = render(&b.segs, spec.rise_ms, fs, None);
    Ok((env, norm))
}

/// Key `text` repeatedly (7-dit gaps between repetitions) until `duration_s`.
/// Characters are keyed only if they fit entirely (pinned decision 13). SPEC §7.
pub fn key_text_loop(
    text: &str,
    spec: &KeyerSpec,
    fs: f64,
    duration_s: f64,
) -> Result<(Vec<f32>, String)> {
    let norm = normalize(text);
    let (unit, gap_unit) = units_ms(spec.wpm, spec.char_wpm);
    let budget_ms = duration_s * 1000.0;
    let mut b = SegmentBuilder::new(spec.jitter);
    let mut keyed = String::new();
    let mut elapsed = 0.0f64;
    'outer: loop {
        let words: Vec<&str> = norm.split(' ').collect();
        for (wi, w) in words.iter().enumerate() {
            let chars: Vec<char> = w.chars().collect();
            for (ci, c) in chars.iter().enumerate() {
                // Try the character into a scratch builder to measure it.
                let mut scratch = SegmentBuilder {
                    segs: Vec::new(),
                    rng: b.rng.take(),
                };
                push_word(&mut scratch, &c.to_string(), unit, gap_unit, spec)?;
                let char_ms: f64 = scratch.segs.iter().map(|s| s.dur_ms).sum();
                b.rng = scratch.rng.take();
                if elapsed + char_ms > budget_ms {
                    break 'outer;
                }
                b.segs.extend(scratch.segs);
                elapsed += char_ms;
                keyed.push(*c);
                if ci < chars.len() - 1 {
                    b.push(false, spec.char_gap_units as f64 * gap_unit);
                    elapsed += b.segs.last().unwrap().dur_ms;
                }
            }
            if wi < words.len() - 1 {
                b.push(false, spec.word_gap_units as f64 * gap_unit);
                elapsed += b.segs.last().unwrap().dur_ms;
                keyed.push(' ');
            }
        }
        b.push(false, spec.word_gap_units as f64 * gap_unit);
        elapsed += b.segs.last().unwrap().dur_ms;
        keyed.push(' ');
        if elapsed >= budget_ms {
            break;
        }
    }
    let n = (duration_s * fs).round() as usize;
    let env = render(&b.segs, spec.rise_ms, fs, Some(n));
    Ok((env, keyed.trim().to_string()))
}

/// MAN-544: a keyed transmission whose sender changes speed between
/// segments. `steps[i]` is the first sample of segment `i + 1` (its first
/// nonzero sample); `texts[i]` is segment `i`'s keyed text.
#[derive(Debug, Clone)]
pub struct KeyedSteps {
    pub env: Vec<f32>,
    pub steps: Vec<usize>,
    pub texts: Vec<String>,
}

/// MAN-544: keyed speed steps. Each segment is `key_text_loop(text, spec,
/// fs, secs)`. A join trims the previous segment's trailing exact-zero
/// samples (the raised-cosine fall sits inside the element, so no edge is
/// cut) and the next segment's leading exact-zero samples, then inserts one
/// character gap of the NEXT segment's own timing (`char_gap_units` x its
/// gap unit, Farnsworth included), so no word gap hides the step.
pub fn key_text_steps(text: &str, segments: &[(KeyerSpec, f64)], fs: f64) -> Result<KeyedSteps> {
    if segments.is_empty() {
        bail!("key_text_steps needs at least one segment");
    }
    let mut env: Vec<f32> = Vec::new();
    let mut steps = Vec::with_capacity(segments.len() - 1);
    let mut texts = Vec::with_capacity(segments.len());
    for (i, (spec, secs)) in segments.iter().enumerate() {
        let (seg, keyed) = key_text_loop(text, spec, fs, *secs)?;
        if i == 0 {
            env.extend_from_slice(&seg);
        } else {
            let last = env.iter().rposition(|&v| v != 0.0).map_or(0, |p| p + 1);
            env.truncate(last);
            let (_, gap_unit) = units_ms(spec.wpm, spec.char_wpm);
            let join = (spec.char_gap_units as f64 * gap_unit * fs / 1000.0).round() as usize;
            env.resize(env.len() + join, 0.0);
            let first = seg.iter().position(|&v| v != 0.0).unwrap_or(seg.len());
            steps.push(env.len());
            env.extend_from_slice(&seg[first..]);
        }
        texts.push(keyed);
    }
    Ok(KeyedSteps { env, steps, texts })
}

/// MAN-612: a keyed exchange of turns on one frequency. `steps[i]` is the
/// first sample of turn `i + 1` (its first nonzero sample); `texts[i]` is
/// turn `i`'s keyed text.
#[derive(Debug, Clone)]
pub struct KeyedTurns {
    pub env: Vec<f32>,
    pub steps: Vec<usize>,
    pub texts: Vec<String>,
}

/// MAN-612: keyed turns, as two stations taking turns on one frequency.
/// Each turn is `key_text_loop(text, spec, fs, secs)`. Turns are joined as
/// `key_text_steps` joins segments (trailing and leading exact-zero samples
/// trimmed), but with `pause_ms` of exact zeros between the previous turn's
/// last nonzero sample and the next turn's first: a turn boundary, not a
/// speed step inside one transmission.
pub fn key_text_turns(
    text: &str,
    turns: &[(KeyerSpec, f64)],
    pause_ms: f64,
    fs: f64,
) -> Result<KeyedTurns> {
    if turns.is_empty() {
        bail!("key_text_turns needs at least one turn");
    }
    if !pause_ms.is_finite() || pause_ms < 0.0 {
        bail!("key_text_turns needs a finite, non-negative pause, got {pause_ms} ms");
    }
    let mut env: Vec<f32> = Vec::new();
    let mut steps = Vec::with_capacity(turns.len() - 1);
    let mut texts = Vec::with_capacity(turns.len());
    for (i, (spec, secs)) in turns.iter().enumerate() {
        let (seg, keyed) = key_text_loop(text, spec, fs, *secs)?;
        if i == 0 {
            env.extend_from_slice(&seg);
        } else {
            let last = env.iter().rposition(|&v| v != 0.0).map_or(0, |p| p + 1);
            env.truncate(last);
            let join = (pause_ms * fs / 1000.0).round() as usize;
            env.resize(env.len() + join, 0.0);
            let first = seg.iter().position(|&v| v != 0.0).unwrap_or(seg.len());
            steps.push(env.len());
            env.extend_from_slice(&seg[first..]);
        }
        texts.push(keyed);
    }
    Ok(KeyedTurns { env, steps, texts })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn last_nonzero(env: &[f32]) -> usize {
        env.iter().rposition(|&v| v != 0.0).expect("a mark")
    }

    #[test]
    fn key_text_turns_joins_with_exact_zeros_of_the_pause() {
        let a = KeyerSpec::new(25.0);
        let b = KeyerSpec::new(16.0);
        let k = key_text_turns("TO1P DE ED1P K", &[(a, 6.0), (b, 12.0)], 2000.0, 96_000.0).unwrap();
        assert_eq!(k.steps.len(), 1);
        let end = last_nonzero(&k.env[..k.steps[0]]) + 1;
        assert_eq!(k.steps[0] - end, 192_000, "2 s at 96 kS/s");
        assert!(k.env[end..k.steps[0]].iter().all(|&v| v == 0.0));
        assert!(k.env[k.steps[0]] > 0.0, "turn 2 starts with a mark");
        assert_eq!(k.texts.len(), 2);
        assert!(k.texts[1].starts_with("TO1P DE ED1P K"), "{}", k.texts[1]);
        assert!(key_text_turns("K", &[], 2000.0, FS).is_err());
        assert!(key_text_turns("K", &[(a, 2.0), (b, 2.0)], -1.0, FS).is_err());
    }

    #[test]
    fn key_text_turns_is_deterministic_and_matches_key_text_loop_per_turn() {
        let a = KeyerSpec::new(25.0);
        let b = KeyerSpec::new(16.0);
        let turns = [(a, 6.0), (b, 8.0)];
        let k1 = key_text_turns("CQ K", &turns, 3000.0, FS).unwrap();
        let k2 = key_text_turns("CQ K", &turns, 3000.0, FS).unwrap();
        assert_eq!(k1.env, k2.env);
        assert_eq!(k1.steps, k2.steps);
        let (seg2, text2) = key_text_loop("CQ K", &b, FS, 8.0).unwrap();
        let first = seg2.iter().position(|&v| v != 0.0).unwrap();
        assert_eq!(&k1.env[k1.steps[0]..], &seg2[first..]);
        assert_eq!(k1.texts[1], text2);
        let (seg1, _) = key_text_loop("CQ K", &a, FS, 6.0).unwrap();
        let end1 = last_nonzero(&seg1) + 1;
        assert_eq!(&k1.env[..end1], &seg1[..end1]);
    }

    #[test]
    fn key_text_steps_joins_with_the_next_segments_char_gap() {
        let a = KeyerSpec::new(20.0);
        let b = KeyerSpec::new(32.0);
        let k = key_text_steps("CQ TEST W1AW", &[(a, 16.0), (b, 60.0)], 96_000.0).unwrap();
        assert_eq!(k.steps.len(), 1);
        // The samples before the step end in silence one 32 WPM char gap
        // long (within one sample of rounding): exact zeros after the last
        // nonzero sample.
        let gap = k.steps[0] - last_nonzero(&k.env[..k.steps[0]]) - 1;
        assert!(
            gap.abs_diff((3.0 * 37.5e-3 * 96_000.0f64).round() as usize) <= 1,
            "{gap}"
        );
        assert!(k.env[k.steps[0]] > 0.0, "segment 2 starts with a mark");
        assert_eq!(k.texts.len(), 2);
        assert!(k.texts[1].starts_with("CQ TEST W1AW"), "{}", k.texts[1]);
    }

    #[test]
    fn key_text_steps_is_deterministic_and_matches_key_text_loop_per_segment() {
        let a = KeyerSpec::new(25.0);
        let b = KeyerSpec::new(40.0);
        let segs = [(a, 6.0), (b, 8.0)];
        let k1 = key_text_steps("CQ K", &segs, FS).unwrap();
        let k2 = key_text_steps("CQ K", &segs, FS).unwrap();
        assert_eq!(k1.env, k2.env);
        assert_eq!(k1.steps, k2.steps);
        let (seg2, text2) = key_text_loop("CQ K", &b, FS, 8.0).unwrap();
        let first = seg2.iter().position(|&v| v != 0.0).unwrap();
        assert_eq!(&k1.env[k1.steps[0]..], &seg2[first..]);
        assert_eq!(k1.texts[1], text2);
        let (seg1, _) = key_text_loop("CQ K", &a, FS, 6.0).unwrap();
        let end1 = last_nonzero(&seg1) + 1;
        assert_eq!(&k1.env[..end1], &seg1[..end1]);
    }

    #[test]
    fn key_text_steps_uses_the_farnsworth_gap_unit_at_the_join() {
        // Ticket scene: content at 32 WPM (37.5 ms), gap unit 40 ms.
        let wpm = (60_000.0 / (31.0 * 37.5 + 19.0 * 40.0)) as f32;
        let b = KeyerSpec {
            char_wpm: Some(32.0),
            ..KeyerSpec::new(wpm)
        };
        let (_, gap_unit) = units_ms(b.wpm, b.char_wpm);
        assert!((gap_unit - 40.0).abs() < 1e-3, "{gap_unit}");
        let k =
            key_text_steps("CQ TEST W1AW", &[(KeyerSpec::new(20.0), 6.0), (b, 6.0)], FS).unwrap();
        let gap = k.steps[0] - last_nonzero(&k.env[..k.steps[0]]) - 1;
        assert!(
            gap.abs_diff((0.120 * FS).round() as usize) <= 1,
            "join {gap} samples, expected 120 ms"
        );
    }

    const FS: f64 = 96_000.0;

    fn on_runs_ms(env: &[f32], fs: f64) -> Vec<f64> {
        // Durations of contiguous >0.5 stretches, in ms.
        let mut runs = Vec::new();
        let mut count = 0usize;
        for &v in env {
            if v > 0.5 {
                count += 1;
            } else if count > 0 {
                runs.push(count as f64 * 1000.0 / fs);
                count = 0;
            }
        }
        if count > 0 {
            runs.push(count as f64 * 1000.0 / fs);
        }
        runs
    }

    #[test]
    fn paris_mark_durations_at_20wpm() {
        // PARIS = .--. .- .-. .. ... => 10 dits, 4 dahs.
        let (env, text) = key_text("PARIS", &KeyerSpec::new(20.0), FS).unwrap();
        assert_eq!(text, "PARIS");
        let runs = on_runs_ms(&env, FS);
        assert_eq!(runs.len(), 14);
        // Above-half-amplitude width of a raised-cosine-edged element equals
        // its nominal duration minus rise_ms (5 ms lost at half-height).
        let dits = runs.iter().filter(|&&r| r < 100.0).count();
        let dahs = runs.iter().filter(|&&r| r >= 100.0).count();
        assert_eq!((dits, dahs), (10, 4));
        for r in &runs {
            let nominal = if *r < 100.0 { 60.0 } else { 180.0 };
            assert!(
                (r - (nominal - 5.0)).abs() < 1.0,
                "run {r} vs nominal {nominal}"
            );
        }
    }

    #[test]
    fn edges_are_raised_cosine_not_clicks() {
        let (env, _) = key_text("E", &KeyerSpec::new(20.0), FS).unwrap();
        // No sample-to-sample step exceeds what a 5 ms raised cosine allows.
        let max_step = (std::f64::consts::PI / (0.005 * FS) / 2.0) as f32 * 1.1;
        for w in env.windows(2) {
            assert!(
                (w[1] - w[0]).abs() <= max_step,
                "click: {} -> {}",
                w[0],
                w[1]
            );
        }
    }

    #[test]
    fn word_gap_is_seven_dits() {
        let (env, _) = key_text("E E", &KeyerSpec::new(20.0), FS).unwrap();
        // envelope: dit, 7-dit gap, dit => total 9 dits = 540 ms
        assert_eq!(env.len(), (0.540 * FS) as usize);
    }

    #[test]
    fn loop_pads_to_duration_and_truncates_whole_chars() {
        // "CQ K" at 20 WPM = 43 dit units = 2.58 s per repetition, +7u gap:
        // two full repetitions end at 5.58 s, so 6 s holds exactly "CQ K CQ K"
        // and a truncated start of the third.
        let (env, text) = key_text_loop("CQ K", &KeyerSpec::new(20.0), FS, 6.0).unwrap();
        assert_eq!(env.len(), (6.0 * FS) as usize);
        assert!(text.starts_with("CQ K CQ K"), "{text}");
        // Truncation is at character granularity: no empty words.
        for word in text.split(' ') {
            assert!(!word.is_empty());
        }
    }

    #[test]
    fn jitter_is_deterministic_and_bounded() {
        let spec = KeyerSpec {
            wpm: 20.0,
            char_wpm: None,
            rise_ms: 5.0,
            jitter: Some(Jitter {
                sigma: 0.08,
                seed: 42,
            }),
            weight: 3.0,
            char_gap_units: 3.0,
            word_gap_units: 7.0,
            dit_units: 1.0,
            element_gap_units: 1.0,
        };
        let (a, _) = key_text("PARIS", &spec, FS).unwrap();
        let (b, _) = key_text("PARIS", &spec, FS).unwrap();
        assert_eq!(a, b, "same seed must give identical envelopes");
        let runs = on_runs_ms(&a, FS);
        for r in &runs {
            let nominal = if *r < 100.0 { 60.0 } else { 180.0 };
            // 8 % sigma clamped at 3 sigma => within 24 % + edge loss
            assert!((r - (nominal - 5.0)).abs() < nominal * 0.25, "run {r}");
        }
        let (c, _) = key_text(
            "PARIS",
            &KeyerSpec {
                jitter: Some(Jitter {
                    sigma: 0.08,
                    seed: 43,
                }),
                ..spec
            },
            FS,
        )
        .unwrap();
        assert_ne!(a, c, "different seed must differ");
    }

    #[test]
    fn farnsworth_stretches_only_gaps_not_marks() {
        // 25 WPM chars / 15 WPM effective: dit/dah durations must match a
        // plain 25 WPM keyer; the inter-character gap must be longer than
        // a plain 25 WPM keyer's 3-unit gap.
        let fast = KeyerSpec::new(25.0);
        let farnsworth = KeyerSpec {
            wpm: 15.0,
            char_wpm: Some(25.0),
            rise_ms: 5.0,
            jitter: None,
            weight: 3.0,
            char_gap_units: 3.0,
            word_gap_units: 7.0,
            dit_units: 1.0,
            element_gap_units: 1.0,
        };
        let (env_fast, _) = key_text("E", &fast, FS).unwrap();
        let (env_fw, _) = key_text("E", &farnsworth, FS).unwrap();
        assert_eq!(
            env_fast.len(),
            env_fw.len(),
            "a lone character's mark duration must be identical"
        );

        let (env_fast_pair, _) = key_text("EE", &fast, FS).unwrap();
        let (env_fw_pair, _) = key_text("EE", &farnsworth, FS).unwrap();
        assert!(
            env_fw_pair.len() > env_fast_pair.len(),
            "Farnsworth inter-character gap must be longer than plain 25 WPM"
        );
    }

    #[test]
    fn unknown_character_errors() {
        assert!(key_text("A#B", &KeyerSpec::new(20.0), FS).is_err());
    }

    #[test]
    fn weight_and_gap_units_change_segment_lengths() {
        let mut spec = KeyerSpec::new(30.0);
        spec.weight = 2.6;
        spec.char_gap_units = 2.5;
        spec.word_gap_units = 5.0;
        // Zero the raised-cosine rise for this test: with the default 5 ms
        // rise, `render`'s edge smoothing (see `paris_mark_durations_at_20wpm`
        // and `edges_are_raised_cosine_not_clicks` above, which already cover
        // edge shape) crosses the >0.5 threshold `rise_ms` late/early at each
        // mark boundary -- at this test's 3 kHz rate that is 15 samples,
        // enough to shift run indices and blow the assertions' +/-2 sample
        // tolerance. This test is about segment *lengths* responding to
        // `weight`/`char_gap_units`/`word_gap_units`, not edge shape, so
        // isolate it from that interaction.
        spec.rise_ms = 0.0;
        let (env, _) = key_text("E T", &spec, 3000.0).unwrap(); // 3 kHz render for cheap counting
                                                                // dit = 40 ms = 120 samples; dah = 2.6 dits = 312; word gap = 5 dits = 600
        let on: Vec<bool> = env.iter().map(|&v| v > 0.5).collect();
        let mut runs = vec![];
        let mut cur = on[0];
        let mut n: i32 = 0;
        for &v in &on {
            if v == cur {
                n += 1
            } else {
                runs.push((cur, n));
                cur = v;
                n = 1;
            }
        }
        runs.push((cur, n));
        assert!((runs[0].1 - 120).abs() <= 2, "dit {runs:?}");
        assert!((runs[1].1 - 600).abs() <= 2, "word gap {runs:?}");
        assert!((runs[2].1 - 312).abs() <= 2, "dah {runs:?}");
    }

    /// MAN-315 D9: `dit_units` scales the dot only and `element_gap_units`
    /// the gap inside a character; the dash stays `weight` units.
    #[test]
    fn dit_and_element_gap_units_change_segment_lengths() {
        let mut spec = KeyerSpec::new(30.0);
        spec.dit_units = 0.85;
        spec.element_gap_units = 0.8;
        spec.weight = 4.5;
        spec.rise_ms = 0.0; // see weight_and_gap_units_change_segment_lengths
        let (env, _) = key_text("A", &spec, 3000.0).unwrap();
        // dit = 40 ms = 120 samples: dot 0.85 -> 102, gap 0.8 -> 96, dash 4.5 -> 540
        let on: Vec<bool> = env.iter().map(|&v| v > 0.5).collect();
        let mut runs = vec![];
        let mut cur = on[0];
        let mut n: i32 = 0;
        for &v in &on {
            if v == cur {
                n += 1
            } else {
                runs.push((cur, n));
                cur = v;
                n = 1;
            }
        }
        runs.push((cur, n));
        assert_eq!(runs.len(), 3, "{runs:?}");
        assert!((runs[0].1 - 102).abs() <= 2, "dot {runs:?}");
        assert!((runs[1].1 - 96).abs() <= 2, "element gap {runs:?}");
        assert!((runs[2].1 - 540).abs() <= 2, "dash {runs:?}");
    }
}
