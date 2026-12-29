//! MAN-674: a positive clip's label, from the weak-signal report's evidence
//! (`crate::funnel`), so the dataset and `manta decode --weak-report` read
//! one rule. The label describes manta's reading of the call inside the
//! clip's window, not spot policy:
//!
//! - `decoded`: a matching leased track has the call as a whole
//!   space-separated word in its window text;
//! - `misread`: not decoded, a decoder ran on a matching track, and the
//!   fewest edits turning some part of its text (spaces dropped) into the
//!   call is at most [`Rules::misread_edits`]; a call glued to another word
//!   or split by a space is `misread` with 0 edits;
//! - `missed`: no matching track, no decoder on it, or more edits.
//!
//! A track matches within [`WeakTolerances::track_tol_hz`] (50 Hz,
//! inclusive) of the clip frequency on its birth or decoder frequency,
//! alive in the window opened [`WeakTolerances::start_slack_s`] early; text
//! counts until [`WeakTolerances::copy_tail_s`] after the window.

use super::Rules;
use crate::funnel::{
    attribute_station, chars_copied, matching_tracks, window_text, TrackFound, WeakEvidence,
    WeakStation, WeakStep, WeakTolerances, WeakTrack,
};

/// A positive clip's class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LabelClass {
    Decoded,
    Misread,
    Missed,
}

impl LabelClass {
    /// The manifest's `label` value.
    pub fn label(self) -> &'static str {
        match self {
            LabelClass::Decoded => "decoded",
            LabelClass::Misread => "misread",
            LabelClass::Missed => "missed",
        }
    }
}

/// One positive clip's label and the evidence behind it.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipLabel {
    pub class: LabelClass,
    /// The fewest edits over the matching leased tracks' window texts;
    /// `None` when no decoder ran on a matching track.
    pub edits: Option<usize>,
    pub call_len: usize,
    /// The weak report's track-start step.
    pub track_found: TrackFound,
    /// A decoder ran on a matching track.
    pub decoder: bool,
    /// The weak report's first failed step; `None` when it copied the call.
    pub lost_at: Option<WeakStep>,
    /// The window text of the track behind `edits` (fewest edits, ties to
    /// the lowest track id), word spaces kept.
    pub manta_text: Option<String>,
    /// That track's decoder frequency, calibrated.
    pub track_freq_hz: Option<f64>,
    /// The median of the matching tracks' `TrackMeta` SNR values stamped
    /// inside `[start_s, end_s]`, 2500 Hz-referenced; `None` when there
    /// are none.
    pub track_snr_db: Option<f64>,
}

/// Labels the clip of `call` at `freq_hz` (absolute, calibrated) over
/// `[start_s, end_s]` (seconds from the recording's first sample on its
/// clock, gaps included, as the evidence's times are).
pub fn label_clip(
    call: &str,
    freq_hz: f64,
    start_s: f64,
    end_s: f64,
    ev: &WeakEvidence,
    tol: &WeakTolerances,
    rules: &Rules,
) -> ClipLabel {
    let st = WeakStation {
        call: call.to_ascii_uppercase(),
        freq_hz,
        start_s,
        end_s,
        end_estimated: false,
        wpm: 0.0,
        snr_db: 0.0,
    };
    let row = attribute_station(&st, ev, tol);
    let tracks = matching_tracks(&st, ev, tol);
    let open_s = start_s - tol.start_slack_s;
    let copy_end = end_s + tol.copy_tail_s;
    let call_len = st.call.chars().count();

    // (edits, track id, whole word, text, decoder frequency) per leased track.
    let mut reads: Vec<(usize, u32, bool, String, f64)> = tracks
        .iter()
        .filter_map(|t| {
            let f = t.leased_freq_hz?;
            let text = window_text(t, open_s, copy_end);
            let whole = text
                .split_whitespace()
                .any(|w| w.eq_ignore_ascii_case(&st.call));
            let edits = call_len - chars_copied(&st.call, &text);
            Some((if whole { 0 } else { edits }, t.track_id, whole, text, f))
        })
        .collect();
    // Whole-word reads first, then fewest edits, then lowest track id.
    reads.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
    let best = reads.into_iter().next();
    let decoder = best.is_some();
    let class = match &best {
        Some((_, _, true, _, _)) => LabelClass::Decoded,
        Some((edits, _, false, _, _)) if *edits <= rules.misread_edits => LabelClass::Misread,
        _ => LabelClass::Missed,
    };
    let lost_at = if class == LabelClass::Decoded {
        None
    } else {
        row.lost_at
    };
    let (edits, manta_text, track_freq_hz) = match best {
        Some((edits, _, _, text, f)) => (Some(edits), Some(text), Some(f)),
        None => (None, None, None),
    };
    ClipLabel {
        class,
        edits,
        call_len,
        track_found: row.track,
        decoder,
        lost_at,
        manta_text,
        track_freq_hz,
        track_snr_db: median_snr(&tracks, start_s, end_s),
    }
}

/// The median of the tracks' SNR values stamped inside `[from_s, to_s]`;
/// the mean of the middle two for an even count.
fn median_snr(tracks: &[&WeakTrack], from_s: f64, to_s: f64) -> Option<f64> {
    let mut v: Vec<f64> = tracks
        .iter()
        .flat_map(|t| t.snr_db.iter())
        .filter(|(s, _)| *s >= from_s && *s <= to_s)
        .map(|&(_, x)| f64::from(x))
        .collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const F: f64 = 14_005_000.0;

    fn track(id: u32, freq: f64, born_s: f64) -> WeakTrack {
        WeakTrack {
            track_id: id,
            birth_freq_hz: freq,
            born_s,
            closed_s: None,
            close: None,
            confirmed: true,
            leased_freq_hz: None,
            text: Vec::new(),
            snr_db: Vec::new(),
        }
    }

    /// A leased track at `freq` whose characters are spread one per 0.1 s
    /// from `t0`.
    fn leased(id: u32, freq: f64, t0: f64, text: &str) -> WeakTrack {
        WeakTrack {
            leased_freq_hz: Some(freq),
            text: text
                .chars()
                .enumerate()
                .map(|(i, c)| (t0 + i as f64 * 0.1, c))
                .collect(),
            ..track(id, freq, 1.0)
        }
    }

    fn evidence(tracks: Vec<WeakTrack>) -> WeakEvidence {
        WeakEvidence {
            tracks,
            vetoes: Vec::new(),
            passband_hz: (13_976_000.0, 14_024_000.0),
        }
    }

    fn label(call: &str, tracks: Vec<WeakTrack>) -> ClipLabel {
        label_clip(
            call,
            F,
            2.0,
            20.0,
            &evidence(tracks),
            &WeakTolerances::default(),
            &Rules::default(),
        )
    }

    #[test]
    fn a_whole_word_on_any_matching_track_is_decoded() {
        let l = label(
            "W1AW",
            vec![
                leased(1, F, 5.0, "CQ W1AWX"),
                leased(2, F + 10.0, 6.0, "DE W1AW K"),
            ],
        );
        assert_eq!(l.class, LabelClass::Decoded);
        assert_eq!(l.edits, Some(0));
        assert_eq!(l.manta_text.as_deref(), Some("DE W1AW K"));
        assert_eq!(l.track_freq_hz, Some(F + 10.0));
        assert!(l.decoder);
        assert_eq!(l.lost_at, None);
        assert_eq!(l.track_found, TrackFound::PreExisting);
    }

    #[test]
    fn a_glued_or_split_call_is_misread_with_zero_edits() {
        for text in ["CQ W1 AW K", "CQ W1AWX K"] {
            let l = label("W1AW", vec![leased(1, F, 5.0, text)]);
            assert_eq!(l.class, LabelClass::Misread, "{text}");
            assert_eq!(l.edits, Some(0), "{text}");
            assert_eq!(l.manta_text.as_deref(), Some(text));
        }
    }

    #[test]
    fn two_edits_are_misread_and_three_are_missed() {
        for (text, edits, class) in [
            ("DE K1KBD K", 1, LabelClass::Misread),
            ("DE K1KXD K", 2, LabelClass::Misread),
            ("DE K7KXD K", 3, LabelClass::Missed),
        ] {
            let l = label("K1KBC", vec![leased(1, F, 5.0, text)]);
            assert_eq!(l.class, class, "{text}");
            assert_eq!(l.edits, Some(edits), "{text}");
            assert_eq!(l.call_len, 5);
            assert_eq!(l.lost_at, Some(WeakStep::Copy), "{text}");
            assert!(l.decoder);
        }
    }

    #[test]
    fn a_track_without_a_decoder_is_missed() {
        let l = label("W1AW", vec![track(1, F, 5.0)]);
        assert_eq!(l.class, LabelClass::Missed);
        assert_eq!(l.edits, None);
        assert_eq!(l.lost_at, Some(WeakStep::Decoder));
        assert_eq!(l.track_found, TrackFound::Born);
        assert!(!l.decoder);
        assert_eq!(l.manta_text, None);
        assert_eq!(l.track_freq_hz, None);

        let none = label("W1AW", vec![]);
        assert_eq!(none.class, LabelClass::Missed);
        assert_eq!(none.track_found, TrackFound::None);
        assert_eq!(none.lost_at, Some(WeakStep::TrackStart));
        assert_eq!(none.track_snr_db, None);
    }

    #[test]
    fn the_track_match_is_inclusive_at_50_hz() {
        let far = label("W1AW", vec![leased(1, F + 51.0, 5.0, "DE W1AW")]);
        assert_eq!(far.class, LabelClass::Missed);
        assert_eq!(far.track_found, TrackFound::None);
        assert_eq!(far.edits, None);
        let near = label("W1AW", vec![leased(1, F - 50.0, 5.0, "DE W1AW")]);
        assert_eq!(near.class, LabelClass::Decoded);
        assert_eq!(near.track_freq_hz, Some(F - 50.0));
    }

    #[test]
    fn text_counts_until_three_seconds_after_the_window() {
        let at = |t: f64| WeakTrack {
            text: "W1AW".chars().map(|c| (t, c)).collect(),
            ..leased(1, F, 5.0, "")
        };
        assert_eq!(label("W1AW", vec![at(23.0)]).class, LabelClass::Decoded);
        let late = label("W1AW", vec![at(23.1)]);
        assert_eq!(late.class, LabelClass::Missed);
        assert_eq!(late.edits, Some(4));
        assert_eq!(late.manta_text.as_deref(), Some(""));
    }

    #[test]
    fn track_snr_is_the_median_inside_the_window() {
        let a = WeakTrack {
            snr_db: vec![(1.0, -50.0), (5.0, 4.0), (7.0, 9.0), (30.0, 100.0)],
            ..leased(1, F, 5.0, "DE W1AW")
        };
        let b = WeakTrack {
            snr_db: vec![(6.0, 6.0)],
            ..leased(2, F + 20.0, 5.0, "DE W1AW")
        };
        let far = WeakTrack {
            snr_db: vec![(6.0, 40.0)],
            ..leased(3, F + 400.0, 5.0, "DE W1AW")
        };
        let l = label("W1AW", vec![a.clone(), b, far]);
        assert_eq!(l.track_snr_db, Some(6.0));
        assert_eq!(label("W1AW", vec![a]).track_snr_db, Some(6.5));
    }
}
