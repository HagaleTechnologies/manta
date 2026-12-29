//! MAN-674: quiet passband cells for negative clips (decision D10).
//!
//! A candidate cell is one offset on a grid from the recording centre,
//! crossed with one window from a back-to-back tiling of each gap-free
//! stretch. A cell is quiet when, in the weak-signal report's evidence,
//! no track born or leased within the guard distance lived during the
//! window widened by the guard time, no refused rise within the guard
//! distance fell in that span, and no RBN row of any kind (beacons and
//! RTTY too) lies within the report distance and report time. Quiet cells
//! are chosen by a stable hash, so the same inputs give the same cells.

use super::timeline::Timeline;
use super::transmissions::RbnReport;
use super::{day_start, stable_hash, Rules};
use crate::funnel::WeakEvidence;

const NS_PER_S: i128 = 1_000_000_000;

/// One quiet cell: a negative clip's frequency and window.
#[derive(Debug, Clone, PartialEq)]
pub struct QuietCell {
    /// Offset from the recording centre, Hz, on the calibrated scale.
    pub offset_hz: f64,
    /// Absolute frequency, Hz, calibrated.
    pub freq_hz: f64,
    /// Window start, Unix seconds (a whole UTC second).
    pub start_unix_s: i64,
    /// Window end, Unix seconds; `start_unix_s + negative_s`.
    pub end_unix_s: i64,
    /// The stored sample holding the window start.
    pub stored_start: u64,
    /// Exclusive: `stored_start` plus the window's length in samples.
    pub stored_end: u64,
    /// Distance to the nearest track, refused rise or RBN row in the
    /// cell's time spans (tracks and rises: the window widened by the
    /// guard time; RBN rows: the window widened by the report time), else
    /// `None`.
    pub nearest_activity_hz: Option<f64>,
}

/// One candidate window inside a gap-free stretch.
#[derive(Debug, Clone, Copy)]
struct CandidateWindow {
    start_unix_s: i64,
    stored_start: u64,
    /// Recording seconds of the window widened by the guard time.
    span_s: (f64, f64),
}

/// Up to `count` quiet cells, chosen in rounds so they spread over the
/// recording's time: each round takes the next cell of every window, and
/// inside a window and a round cells go by
/// `stable_hash("<recording id>:<offset Hz>:<start sample>")` (ties by
/// start, then offset). Returned in `(start, frequency)` order. Fewer come
/// back when fewer cells qualify.
///
/// `center_hz` and `usable_hz` are calibrated; `rbn_rows` should hold
/// every RBN row with a readable time and frequency, whatever its mode.
#[allow(clippy::too_many_arguments)]
pub fn quiet_cells(
    recording_id: &str,
    timeline: &Timeline,
    center_hz: f64,
    usable_hz: (f64, f64),
    ev: &WeakEvidence,
    rbn_rows: &[RbnReport],
    count: usize,
    rules: &Rules,
) -> Vec<QuietCell> {
    if count == 0 || rules.negative_grid_hz <= 0.0 {
        return Vec::new();
    }
    let offsets = candidate_offsets(center_hz, usable_hz, rules);
    let windows = candidate_windows(timeline, rules);
    let samples = (rules.negative_s as f64 * timeline.fs).round() as u64;

    let mut picked: Vec<(u64, QuietCell)> = Vec::new();
    for w in &windows {
        for &offset_hz in &offsets {
            let freq_hz = center_hz + offset_hz;
            if !is_quiet(freq_hz, w, ev, rbn_rows, rules) {
                continue;
            }
            let key = format!(
                "{recording_id}:{}:{}",
                offset_hz.round() as i64,
                w.stored_start
            );
            picked.push((
                stable_hash(&key),
                QuietCell {
                    offset_hz,
                    freq_hz,
                    start_unix_s: w.start_unix_s,
                    end_unix_s: w.start_unix_s + rules.negative_s,
                    stored_start: w.stored_start,
                    stored_end: w.stored_start + samples,
                    nearest_activity_hz: nearest_activity(freq_hz, w, ev, rbn_rows, rules),
                },
            ));
        }
    }
    let by_hash = |a: &(u64, QuietCell), b: &(u64, QuietCell)| {
        a.0.cmp(&b.0)
            .then(a.1.start_unix_s.cmp(&b.1.start_unix_s))
            .then(a.1.offset_hz.total_cmp(&b.1.offset_hz))
    };
    // Each cell's round: its rank in hash order inside its window.
    picked.sort_by(|a, b| a.1.stored_start.cmp(&b.1.stored_start).then(by_hash(a, b)));
    let mut ranked: Vec<(usize, u64, QuietCell)> = Vec::with_capacity(picked.len());
    let mut rank = 0usize;
    let mut window: Option<u64> = None;
    for (h, c) in picked {
        rank = if window == Some(c.stored_start) {
            rank + 1
        } else {
            0
        };
        window = Some(c.stored_start);
        ranked.push((rank, h, c));
    }
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.start_unix_s.cmp(&b.2.start_unix_s))
            .then(a.2.offset_hz.total_cmp(&b.2.offset_hz))
    });
    ranked.truncate(count);
    let mut cells: Vec<QuietCell> = ranked.into_iter().map(|(_, _, c)| c).collect();
    cells.sort_by(|a, b| {
        a.start_unix_s
            .cmp(&b.start_unix_s)
            .then(a.freq_hz.total_cmp(&b.freq_hz))
    });
    cells
}

/// Grid offsets at least the minimum offset from the centre whose
/// clip band lies inside the usable band, ascending.
fn candidate_offsets(center_hz: f64, usable_hz: (f64, f64), rules: &Rules) -> Vec<f64> {
    let grid = rules.negative_grid_hz;
    let hw = rules.clip_half_width_hz;
    let lo = ((usable_hz.0 + hw - center_hz) / grid).ceil();
    let hi = ((usable_hz.1 - hw - center_hz) / grid).floor();
    if !lo.is_finite() || !hi.is_finite() || lo > hi {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut k = lo as i64;
    while k as f64 <= hi {
        let offset = k as f64 * grid;
        let freq = center_hz + offset;
        if offset.abs() >= rules.negative_min_offset_hz
            && freq - hw >= usable_hz.0
            && freq + hw <= usable_hz.1
        {
            out.push(offset);
        }
        k += 1;
    }
    out
}

/// Back-to-back windows tiling each stretch from its first whole UTC
/// second at least the margin in, ending at least the margin before its
/// end, skipping any window that crosses 00:00 UTC.
fn candidate_windows(timeline: &Timeline, rules: &Rules) -> Vec<CandidateWindow> {
    let mut out = Vec::new();
    if rules.negative_s <= 0 {
        return out;
    }
    let margin_ns = i128::from(rules.margin_s) * NS_PER_S;
    let guard = rules.negative_guard_s as f64;
    for s in &timeline.stretches {
        let (from_ns, to_ns) = timeline.stretch_span_ns(s);
        let first_ns = from_ns + margin_ns;
        let mut t = first_ns.div_euclid(NS_PER_S) as i64;
        if i128::from(t) * NS_PER_S < first_ns {
            t += 1;
        }
        while i128::from(t + rules.negative_s) * NS_PER_S <= to_ns - margin_ns {
            let end = t + rules.negative_s;
            let next_midnight = day_start(t) + 86_400;
            if next_midnight < end {
                t = end;
                continue;
            }
            let start_ns = i128::from(t) * NS_PER_S;
            if let Some(stored_start) = timeline.stored_at(start_ns) {
                out.push(CandidateWindow {
                    start_unix_s: t,
                    stored_start,
                    span_s: (
                        timeline.seconds_at(start_ns) - guard,
                        timeline.seconds_at(i128::from(end) * NS_PER_S) + guard,
                    ),
                });
            }
            t = end;
        }
    }
    out
}

/// The frequencies a track stands on: its birth and its decoder lease.
fn track_freqs(t: &crate::funnel::WeakTrack) -> impl Iterator<Item = f64> {
    std::iter::once(t.birth_freq_hz).chain(t.leased_freq_hz)
}

/// Whether a track's life overlaps `[a, b]` recording seconds.
fn alive_in(t: &crate::funnel::WeakTrack, (a, b): (f64, f64)) -> bool {
    t.born_s <= b && t.closed_s.is_none_or(|c| c >= a)
}

/// Whether a census second `[t_s, t_s + 1)` overlaps `[a, b]`.
fn rise_in(t_s: f64, (a, b): (f64, f64)) -> bool {
    t_s + 1.0 > a && t_s <= b
}

/// Whether an RBN row's time lies within the report time of the window.
fn row_in(row: &RbnReport, w: &CandidateWindow, rules: &Rules) -> bool {
    row.unix_s >= w.start_unix_s - rules.negative_report_s
        && row.unix_s <= w.start_unix_s + rules.negative_s + rules.negative_report_s
}

fn is_quiet(
    freq_hz: f64,
    w: &CandidateWindow,
    ev: &WeakEvidence,
    rbn_rows: &[RbnReport],
    rules: &Rules,
) -> bool {
    let guard = rules.negative_guard_hz;
    let track_near = ev
        .tracks
        .iter()
        .any(|t| alive_in(t, w.span_s) && track_freqs(t).any(|f| (f - freq_hz).abs() <= guard));
    if track_near {
        return false;
    }
    let rise_near = ev
        .vetoes
        .iter()
        .any(|v| rise_in(v.t_s, w.span_s) && (v.freq_hz - freq_hz).abs() <= guard);
    if rise_near {
        return false;
    }
    !rbn_rows
        .iter()
        .any(|r| row_in(r, w, rules) && (r.freq_hz - freq_hz).abs() <= rules.negative_report_hz)
}

fn nearest_activity(
    freq_hz: f64,
    w: &CandidateWindow,
    ev: &WeakEvidence,
    rbn_rows: &[RbnReport],
    rules: &Rules,
) -> Option<f64> {
    let tracks = ev
        .tracks
        .iter()
        .filter(|t| alive_in(t, w.span_s))
        .flat_map(track_freqs);
    let rises = ev
        .vetoes
        .iter()
        .filter(|v| rise_in(v.t_s, w.span_s))
        .map(|v| v.freq_hz);
    let rows = rbn_rows
        .iter()
        .filter(|r| row_in(r, w, rules))
        .map(|r| r.freq_hz);
    tracks
        .chain(rises)
        .chain(rows)
        .map(|f| (f - freq_hz).abs())
        .min_by(f64::total_cmp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::funnel::{SpawnVeto, VetoFact, WeakTrack};

    /// 13:00:00 UTC on 2026-12-17.
    const T0: i64 = 1_797_512_400;
    const CENTER: f64 = 14_000_000.0;
    const USABLE: (f64, f64) = (13_978_400.0, 14_021_600.0);

    /// The export fixture's clock: 48 kS/s, 150 s stored, a 10 s break
    /// 70 s in (13:01:10 to 13:01:20).
    fn timeline() -> Timeline {
        Timeline::new(
            48_000.0,
            T0,
            0,
            150 * 48_000,
            &[(3_360_000, 480_000, false)],
        )
    }

    fn track(id: u32, freq: f64, born_s: f64, closed_s: Option<f64>) -> WeakTrack {
        WeakTrack {
            track_id: id,
            birth_freq_hz: freq,
            born_s,
            closed_s,
            close: None,
            confirmed: true,
            leased_freq_hz: None,
            text: Vec::new(),
            snr_db: Vec::new(),
        }
    }

    fn evidence(tracks: Vec<WeakTrack>, vetoes: Vec<VetoFact>) -> WeakEvidence {
        WeakEvidence {
            tracks,
            vetoes,
            passband_hz: (13_976_000.0, 14_024_000.0),
        }
    }

    fn row(freq_hz: f64, unix_s: i64) -> RbnReport {
        RbnReport {
            spotter: "K5TR".into(),
            call: "K6FO/B".into(),
            freq_hz,
            unix_s,
            snr_db: None,
            wpm: None,
        }
    }

    fn all(ev: &WeakEvidence, rows: &[RbnReport]) -> Vec<QuietCell> {
        quiet_cells(
            "rec",
            &timeline(),
            CENTER,
            USABLE,
            ev,
            rows,
            usize::MAX,
            &Rules::default(),
        )
    }

    fn has(cells: &[QuietCell], freq: f64, start_unix_s: i64) -> bool {
        cells
            .iter()
            .any(|c| c.freq_hz == freq && c.start_unix_s == start_unix_s)
    }

    #[test]
    fn a_track_or_rise_within_600_hz_refuses_a_cell() {
        let ev = evidence(
            vec![
                // Alive throughout, 600 Hz from 14_005_000 (inclusive).
                track(1, 14_005_600.0, 0.0, None),
                // 601 Hz from 14_010_000, 399 Hz from 14_011_000.
                track(2, 14_010_601.0, 0.0, None),
                // Closed at 20 s: the 13:00:31 window widened by 10 s
                // starts at 21 s, so only the 13:00:01 window is refused.
                track(3, 13_990_000.0, 0.0, Some(20.0)),
                // Born at 71 s, the widened 13:00:31 window's last second.
                track(4, 13_985_000.0, 71.0, None),
            ],
            vec![VetoFact {
                // Second 50 falls in the widened 13:00:31 window
                // ([21, 71] s) only.
                t_s: 50.0,
                freq_hz: 14_015_600.0,
                veto: SpawnVeto::Warmup,
                count: 3,
            }],
        );
        let mut leased = track(5, 13_995_000.0, 0.0, None);
        leased.birth_freq_hz = 13_980_000.0;
        leased.leased_freq_hz = Some(14_018_000.0);
        let mut ev2 = ev.clone();
        ev2.tracks.push(leased);
        let cells = all(&ev2, &[]);
        for start in [T0 + 1, T0 + 31, T0 + 81, T0 + 111] {
            assert!(
                !has(&cells, 14_005_000.0, start),
                "600 Hz is inside the guard"
            );
            assert!(!has(&cells, 14_006_000.0, start));
            assert!(has(&cells, 14_004_000.0, start), "1600 Hz is outside");
            assert!(has(&cells, 14_010_000.0, start), "601 Hz is outside");
            assert!(!has(&cells, 14_011_000.0, start));
            assert!(
                !has(&cells, 14_018_000.0, start),
                "a leased frequency counts"
            );
        }
        assert!(!has(&cells, 13_990_000.0, T0 + 1));
        assert!(has(&cells, 13_990_000.0, T0 + 31), "closed before the span");
        assert!(has(&cells, 13_985_000.0, T0 + 1), "born after the span");
        assert!(
            !has(&cells, 13_985_000.0, T0 + 31),
            "born at the span's end"
        );
        assert!(
            has(&cells, 14_016_000.0, T0 + 1),
            "the rise is after the span"
        );
        assert!(!has(&cells, 14_016_000.0, T0 + 31), "a rise refuses");
        assert!(!has(&cells, 14_015_000.0, T0 + 31), "600 Hz from a rise");
        assert!(
            has(&cells, 14_016_000.0, T0 + 81),
            "the rise is before the span"
        );
    }

    #[test]
    fn any_rbn_row_within_1_khz_and_300_s_refuses_a_cell() {
        let ev = evidence(Vec::new(), Vec::new());
        let rows = [
            // 1000 Hz from 14_015_000 and 14_017_000, 0 from 14_016_000.
            row(14_016_000.0, T0 + 60),
            // 1001 Hz from 14_008_000, 999 Hz from 14_010_000.
            row(14_009_001.0, T0 + 60),
            // 300 s before the 13:00:01 window: refused there only.
            row(13_985_000.0, T0 + 1 - 300),
            // 301 s before it: refuses nothing.
            row(13_995_000.0, T0 + 1 - 301),
        ];
        let cells = all(&ev, &rows);
        for start in [T0 + 1, T0 + 31, T0 + 81, T0 + 111] {
            assert!(!has(&cells, 14_015_000.0, start), "1000 Hz is inside");
            assert!(!has(&cells, 14_016_000.0, start));
            assert!(!has(&cells, 14_017_000.0, start));
            assert!(has(&cells, 14_014_000.0, start));
            assert!(has(&cells, 14_008_000.0, start), "1001 Hz is outside");
            assert!(!has(&cells, 14_010_000.0, start), "999 Hz is inside");
            assert!(has(&cells, 13_995_000.0, start), "301 s is outside");
        }
        assert!(!has(&cells, 13_985_000.0, T0 + 1));
        assert!(has(&cells, 13_985_000.0, T0 + 31));
    }

    #[test]
    fn cells_stay_off_dc_inside_the_usable_band_and_inside_one_stretch() {
        let ev = evidence(Vec::new(), Vec::new());
        let t = timeline();
        let cells = all(&ev, &[]);
        assert!(!cells.is_empty());
        let mut starts: Vec<i64> = cells.iter().map(|c| c.start_unix_s).collect();
        starts.dedup();
        // 13:00:01 and 13:00:31 before the break; 13:01:21 and 13:01:51
        // after it (stored 80 s after the break: the next window would end
        // at 13:02:51, past 13:02:39).
        assert_eq!(starts, vec![T0 + 1, T0 + 31, T0 + 81, T0 + 111]);
        for c in &cells {
            assert!(c.offset_hz.abs() >= 1000.0, "off DC");
            assert_eq!(c.freq_hz, CENTER + c.offset_hz);
            assert!(c.freq_hz - 400.0 >= USABLE.0 && c.freq_hz + 400.0 <= USABLE.1);
            assert_eq!(c.end_unix_s - c.start_unix_s, 30);
            assert_eq!(c.stored_end - c.stored_start, 30 * 48_000);
            let s = t
                .stretch_holding(
                    i128::from(c.start_unix_s - 1) * NS_PER_S,
                    i128::from(c.end_unix_s + 1) * NS_PER_S,
                )
                .expect("inside one stretch, 1 s in");
            assert!(c.stored_start >= s.stored_start && c.stored_end <= s.stored_end);
            assert!(c.nearest_activity_hz.is_none());
        }
        // 14 offsets either side of the centre, 1 to 21 kHz less the
        // clip band: -21 kHz's lower edge 13_978_600 is inside.
        let offsets: Vec<f64> = cells
            .iter()
            .filter(|c| c.start_unix_s == T0 + 1)
            .map(|c| c.offset_hz)
            .collect();
        assert_eq!(offsets.len(), 42);
        assert_eq!(offsets.first(), Some(&-21_000.0));
        assert_eq!(offsets.last(), Some(&21_000.0));

        // A recording across midnight: no window straddles 00:00 UTC.
        let midnight = 1_797_552_000; // 2026-12-18 00:00:00 UTC
        let t = Timeline::new(48_000.0, midnight - 50, 0, 120 * 48_000, &[]);
        let cells = quiet_cells(
            "rec",
            &t,
            CENTER,
            USABLE,
            &ev,
            &[],
            usize::MAX,
            &Rules::default(),
        );
        let mut starts: Vec<i64> = cells.iter().map(|c| c.start_unix_s).collect();
        starts.dedup();
        // Tiling from 23:59:11: [23:59:11, 23:59:41] fits, the next
        // window crosses midnight and is skipped, 00:00:11 fits, and
        // 00:00:41's window would end after 00:01:09.
        assert_eq!(starts, vec![midnight - 49, midnight + 11]);
    }

    #[test]
    fn selection_is_by_stable_hash_and_repeatable() {
        let ev = evidence(Vec::new(), Vec::new());
        let t = timeline();
        let rules = Rules::default();
        let pick = |n: usize| quiet_cells("rec", &t, CENTER, USABLE, &ev, &[], n, &rules);
        let every = pick(usize::MAX);
        assert_eq!(every.len(), 4 * 42);
        let four = pick(4);
        assert_eq!(four, pick(4), "the same on every call");
        assert_eq!(four.len(), 4);
        let hash = |c: &QuietCell| {
            stable_hash(&format!(
                "rec:{}:{}",
                c.offset_hz.round() as i64,
                c.stored_start
            ))
        };
        // Four windows, four cells: the lowest-hash cell of each window.
        let starts: std::collections::BTreeSet<u64> =
            every.iter().map(|c| c.stored_start).collect();
        assert_eq!(starts.len(), 4);
        let mut want: Vec<QuietCell> = starts
            .iter()
            .map(|s| {
                every
                    .iter()
                    .filter(|c| c.stored_start == *s)
                    .min_by_key(|c| hash(c))
                    .cloned()
                    .unwrap()
            })
            .collect();
        want.sort_by(|a, b| {
            a.start_unix_s
                .cmp(&b.start_unix_s)
                .then(a.freq_hz.total_cmp(&b.freq_hz))
        });
        assert_eq!(four, want);
        // Fewer qualify than asked: all of them come back.
        assert_eq!(pick(10_000).len(), every.len());
        // Another recording id picks other cells.
        let other = quiet_cells("other", &t, CENTER, USABLE, &ev, &[], 4, &rules);
        assert_ne!(other, four);
    }

    #[test]
    fn nearest_activity_is_reported() {
        let ev = evidence(
            vec![track(1, 14_002_000.0, 0.0, None)],
            vec![VetoFact {
                t_s: 100.0,
                freq_hz: 13_990_300.0,
                veto: SpawnVeto::Warmup,
                count: 1,
            }],
        );
        let rows = [row(14_018_200.0, T0 + 10)];
        let cells = all(&ev, &rows);
        let at = |freq: f64, start: i64| {
            cells
                .iter()
                .find(|c| c.freq_hz == freq && c.start_unix_s == start)
                .map(|c| c.nearest_activity_hz)
        };
        // 1000 Hz from the track.
        assert_eq!(at(14_003_000.0, T0 + 1), Some(Some(1000.0)));
        // The rise at 100 s is in the widened 13:01:21 window (span from
        // 81 + 10 = 91 s recording to 121 + 10 s).
        assert_eq!(at(13_989_000.0, T0 + 81), Some(Some(1300.0)));
        // The RBN row is 1800 Hz from 14_020_000; the track is 18 kHz away.
        assert_eq!(at(14_020_000.0, T0 + 1), Some(Some(1800.0)));
        // With nothing anywhere, no distance.
        let quiet = all(&evidence(Vec::new(), Vec::new()), &[]);
        assert!(quiet.iter().all(|c| c.nearest_activity_hz.is_none()));
    }
}
