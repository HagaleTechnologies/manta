//! MAN-645 (AC8, D6): greedy CTC decoding and the word selection that
//! turns a reading back into a callsign-shaped string.
//!
//! Greedy only, per D6: MAN-620's eight-prefix beam produced
//! alternatives, but `RefinedWord` has no alternatives field and the
//! classical `read_word` drops them anyway, so nothing would consume
//! them. The temperature comes from the `.mlw` header.

use crate::learned::math::det_exp;
use crate::learned::{Reading, CLASSES};

/// One greedy-decoded emission: the token, its temperature-scaled
/// softmax peak, and the frame it was emitted on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawChar {
    pub token: u32,
    pub confidence: f32,
    /// The emitting logit frame (the quarter-rate step index).
    pub frame: usize,
}

/// Greedy CTC over `logits` (`frames x 48`): the per-frame argmax,
/// repeats collapsed, blanks dropped. A character's confidence is the
/// temperature-scaled softmax peak on its emitting frame (computed with
/// the max subtracted, which changes nothing but keeps `det_exp`'s
/// domain).
pub fn greedy(logits: &[Vec<f32>], temperature: f32) -> Vec<RawChar> {
    let mut out = Vec::new();
    let mut prev: Option<u32> = None;
    for (frame, l) in logits.iter().enumerate() {
        debug_assert_eq!(l.len(), CLASSES, "one logit vector per class");
        // Argmax, ties to the lowest class index.
        let mut best = 0usize;
        for (i, v) in l.iter().enumerate() {
            if *v > l[best] {
                best = i;
            }
        }
        let token = best as u32;
        let same_as_prev = prev == Some(token);
        prev = Some(token);
        if same_as_prev || token == 0 {
            continue;
        }
        // The temperature-scaled softmax peak of the emitting frame.
        let t = temperature.max(1e-6);
        let max = l[best];
        let mut total = 0.0_f32;
        for v in l {
            total += det_exp((v - max) / t);
        }
        let confidence = det_exp(0.0) / total;
        out.push(RawChar {
            token,
            confidence,
            frame,
        });
    }
    out
}

/// The hop index an emitted frame's character sits on: `4 * frame + 3`
/// (two stride-2 convolutions quarter the hop rate, and the receptive
/// field centers late), clamped to `hops - 1` by the caller that knows
/// the window length.
pub fn char_hop(frame: usize) -> usize {
    4 * frame + 3
}

/// The runs of word characters (`A-Z`, `0-9`, `/`) in a reading, as
/// `(text, confidences, first_sample_ts, last_sample_ts)` in emission
/// order.
fn word_runs(reading: &Reading) -> Vec<(String, Vec<f32>, u64, u64)> {
    let mut runs = Vec::new();
    let mut text = String::new();
    let mut confs: Vec<f32> = Vec::new();
    let mut first: Option<u64> = None;
    let mut last = 0u64;
    for c in &reading.chars {
        if crate::learned::is_word_token(c.token) {
            if first.is_none() {
                first = Some(c.sample_ts);
            }
            last = c.sample_ts;
            text.push(crate::learned::token_char(c.token).expect("word token"));
            confs.push(c.confidence);
        } else if first.is_some() {
            runs.push((
                std::mem::take(&mut text),
                std::mem::take(&mut confs),
                first.unwrap(),
                last,
            ));
            first = None;
        }
    }
    if let Some(first) = first {
        runs.push((text, confs, first, last));
    }
    runs
}

/// AC8: the word the reading selected -- the run of `A-Z 0-9 /`
/// characters whose time overlaps the classical span most, with the
/// span's start extended back by 16 dits at `wpm` (one character's
/// leading dit is where a weak decode most often slips). A tie goes to
/// the earlier word. `fs` is the sample rate both the span and the
/// reading's timestamps run on.
pub fn select_word(
    reading: &Reading,
    span: (u64, u64),
    wpm: f32,
    fs: f64,
) -> Option<(String, Vec<f32>)> {
    let runs = word_runs(reading);
    if runs.is_empty() {
        return None;
    }
    // 16 dits back from the span start, at the episode speed.
    let dit_samples = if wpm.is_finite() && wpm > 0.0 {
        (1.2 / f64::from(wpm) * fs) as u64
    } else {
        0
    };
    let extend = dit_samples.saturating_mul(16);
    let lo = span.0.saturating_sub(extend);
    let hi = span.1;
    let mut best: Option<(u64, usize)> = None;
    for (i, (_, _, first, last)) in runs.iter().enumerate() {
        let a = (*first).max(lo);
        let b = (*last).min(hi);
        let overlap = if b >= a { b - a + 1 } else { 0 };
        if overlap == 0 {
            continue;
        }
        match best {
            // Strictly greater keeps the earlier word on a tie.
            Some((bo, _)) if overlap <= bo => {}
            _ => best = Some((overlap, i)),
        }
    }
    best.map(|(_, i)| (runs[i].0.clone(), runs[i].1.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learned::{ReadChar, Reading};

    /// Frames of logits where class `k` wins when `l[k]` is the max.
    fn frame(peak: usize, margin: f32) -> Vec<f32> {
        let mut v = vec![0.0_f32; CLASSES];
        v[peak] = margin;
        v
    }

    /// AC8: greedy collapses repeats and drops blanks.
    #[test]
    fn greedy_collapses_repeats_and_blanks() {
        // Frames: K K blank K T T -> K, K, T (the second K survives
        // because the blank separates it).
        let k = 2 + 10; // 'K'
        let t = 2 + 19; // 'T'
        let logits = vec![
            frame(k, 1.0),
            frame(k, 1.0),
            frame(0, 1.0),
            frame(k, 1.0),
            frame(t, 1.0),
            frame(t, 1.0),
        ];
        let out = greedy(&logits, 1.0);
        let tokens: Vec<u32> = out.iter().map(|c| c.token).collect();
        assert_eq!(tokens, vec![k as u32, k as u32, t as u32]);
        // Frames 5's repeat T is collapsed; blanks never emit.
        assert_eq!(out[0].frame, 0);
        assert_eq!(out[1].frame, 3);
        assert_eq!(out[2].frame, 4);
    }

    /// AC8: a character's confidence is the temperature-scaled softmax
    /// peak on its emitting frame.
    #[test]
    fn confidence_is_the_temperature_scaled_peak() {
        let mut v = vec![0.0_f32; CLASSES];
        v[5] = 2.0;
        v[9] = 1.0;
        let out = greedy(&[v], 1.0);
        // softmax peak = e^2 / (e^2 + e^1 + 46 * e^0)
        let e = f32::exp(1.0);
        let want = e * e / (e * e + e + 46.0);
        assert!(
            (out[0].confidence - want).abs() < 1e-5,
            "{}",
            out[0].confidence
        );
        // Temperature 0.5 sharpens it: logits double.
        let mut v2 = vec![0.0_f32; CLASSES];
        v2[5] = 2.0;
        v2[9] = 1.0;
        let out2 = greedy(&[v2], 0.5);
        let want2 = f32::exp(4.0) / (f32::exp(4.0) + f32::exp(2.0) + 46.0);
        assert!(
            (out2[0].confidence - want2).abs() < 1e-4,
            "{}",
            out2[0].confidence
        );
        assert!(out2[0].confidence > out[0].confidence);
    }

    /// AC8: an emitted frame's character time is hop `4 * frame + 3`.
    #[test]
    fn char_time_maps_to_hop_four_f_plus_three() {
        assert_eq!(char_hop(0), 3);
        assert_eq!(char_hop(1), 7);
        assert_eq!(char_hop(749), 2999);
    }

    fn rc(token: u32, ts: u64, conf: f32) -> ReadChar {
        ReadChar {
            token,
            confidence: conf,
            sample_ts: ts,
        }
    }

    /// AC8: selection prefers the run overlapping the classical span
    /// most, with the start extended back by 16 dits.
    #[test]
    fn selection_prefers_the_greatest_overlap() {
        // Token indices: 'Q' is 18, 'Z' is 27.
        let (q, z) = (18u32, 27u32);
        let mut reading = Reading::default();
        // Two words at a realistic 96 kHz scale: ZZZZ at 1_000_000..1_000_400,
        // QQQQ at 3_000_000..3_000_400; the span is 3_000_200..3_000_600.
        // 16 dits at 20 WPM is 0.96 s = 92_160 samples, so the extended
        // span 2_907_840..3_000_600 still misses ZZZZ entirely and QQQQ
        // wins on overlap.
        for (tok, ts) in [
            (z, 1_000_000),
            (z, 1_000_100),
            (z, 1_000_200),
            (z, 1_000_400),
        ] {
            reading.chars.push(rc(tok, ts, 0.9));
        }
        reading.chars.push(rc(1, 2_000_000, 0.9)); // space
        for (tok, ts) in [
            (q, 3_000_000),
            (q, 3_000_100),
            (q, 3_000_200),
            (q, 3_000_400),
        ] {
            reading.chars.push(rc(tok, ts, 0.8));
        }
        let (word, confs) = select_word(&reading, (3_000_200, 3_000_600), 20.0, 96_000.0).unwrap();
        assert_eq!(word, "QQQQ");
        assert_eq!(confs.len(), 4);
        // When the span sits on ZZZZ instead, ZZZZ dominates the overlap
        // and wins.
        let (word3, _) = select_word(&reading, (1_000_100, 1_000_300), 20.0, 96_000.0).unwrap();
        assert_eq!(word3, "ZZZZ");
        // A span covering neither word selects nothing.
        assert!(select_word(&reading, (5_000_000, 5_000_400), 20.0, 96_000.0).is_none());
    }

    /// AC8: a tie goes to the earlier word.
    #[test]
    fn selection_tie_goes_to_the_earlier_word() {
        // Token indices: 'A' is 2, 'B' is 3.
        let (a, b) = (2u32, 3u32);
        let mut reading = Reading::default();
        for (tok, ts) in [(a, 1000), (a, 1100)] {
            reading.chars.push(rc(tok, ts, 0.5));
        }
        reading.chars.push(rc(1, 1500, 0.5)); // space
        for (tok, ts) in [(b, 2000), (b, 2100)] {
            reading.chars.push(rc(tok, ts, 0.5));
        }
        // Span 1000..2100 overlaps AA by 101 and BB by 101: a tie.
        let (word, _) = select_word(&reading, (1000, 2100), 20.0, 96_000.0).unwrap();
        assert_eq!(word, "AA");
    }

    /// Non-word runs (spaces, punctuation, prosigns) never join a word,
    /// and a reading with no word characters selects nothing.
    #[test]
    fn selection_ignores_non_word_runs() {
        let mut reading = Reading::default();
        reading.chars.push(rc(1, 100, 0.9)); // space
        reading.chars.push(rc(41, 200, 0.9)); // '.'
        reading.chars.push(rc(43, 300, 0.9)); // <AR>
        assert!(select_word(&reading, (0, 1000), 20.0, 96_000.0).is_none());
        // And a word of one character still counts: '/' is a word char.
        let slash = 38;
        let mut reading2 = Reading::default();
        reading2.chars.push(rc(slash, 500, 0.9));
        let (word, _) = select_word(&reading2, (0, 1000), 20.0, 96_000.0).unwrap();
        assert_eq!(word, "/");
    }
}
