//! Cross-track station memory and busted-call suppression.
//!
//! Two opt-in `[spot]` rules measured against B2's RBN truth (decision
//! record `docs/DECISIONS/2026-12-16-station-memory-and-bust-suppression.md`):
//!
//! * [`StationMemory`] (`station_memory_s`): a station that self-identifies
//!   (a CQ or DE frame) every few minutes is often copied once per track,
//!   and each track then falls short of the repetition requirement on its
//!   own. A self-ID withheld only for repetition is confirmed by an earlier
//!   self-ID of the same call on a *different* track within
//!   [`MEMORY_MAX_HZ`] and the memory window. The validator gates the plain
//!   arm on MASTER.SCP; `station_memory_unlisted_copies` opens a stricter
//!   arm for unlisted calls (that many distinct tracks).
//! * [`BustLedger`] (`bust_suppression`): Reverse Beacon Network's busted-
//!   call idea within one receiver. A spot whose call is one edit from a
//!   different call already spotted within [`BUST_MAX_HZ`] in the previous
//!   [`BUST_WINDOW_SECONDS`] is withheld.
//!
//! Both are keyed and swept by `sample_ts` only, and iterate `BTreeMap`s
//! and `Vec`s in insertion order (SPEC-decode-core.md §6 rules 2 and 3).

use std::collections::{BTreeMap, BTreeSet};

use crate::variant::levenshtein;

/// How far apart two self-IDs may be and still be one station.
pub const MEMORY_MAX_HZ: f64 = 100.0;
/// How far apart a bust and the call it busts may be.
pub const BUST_MAX_HZ: f64 = 100.0;
/// How long `TU <call>` sign-offs are remembered (`[spot]
/// signoff_self_id_copies`).
pub const SIGNOFF_WINDOW_SECONDS: u32 = 600;
/// How long an emitted spot can bust a later one.
pub const BUST_WINDOW_SECONDS: f64 = 300.0;

/// One self-ID occurrence: its RF span `(start, end)` in samples.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SelfId {
    span: (u64, u64),
    freq_hz: f64,
    track_id: u32,
}

/// Recent CQ/DE self-IDs by call.
#[derive(Debug, Clone)]
pub struct StationMemory {
    window_samples: u64,
    by_call: BTreeMap<String, Vec<SelfId>>,
}

impl StationMemory {
    /// A memory spanning `window_s` seconds at sample rate `fs`.
    pub fn new(fs: f64, window_s: u32) -> Self {
        Self {
            window_samples: (f64::from(window_s) * fs) as u64,
            by_call: BTreeMap::new(),
        }
    }

    /// Note a self-ID of `call` on `track_id` spanning `span` (samples).
    pub fn record(&mut self, call: &str, freq_hz: f64, track_id: u32, span: (u64, u64)) {
        let entry = SelfId {
            span,
            freq_hz,
            track_id,
        };
        let list = self.by_call.entry(call.to_string()).or_default();
        if !list.contains(&entry) {
            list.push(entry);
        }
    }

    /// Forget `call`'s occurrences on `track_id` that overlap `span`: the
    /// reading was refined to another call, so it no longer self-identifies
    /// `call`.
    pub fn forget(&mut self, call: &str, track_id: u32, span: (u64, u64)) {
        if let Some(list) = self.by_call.get_mut(call) {
            list.retain(|e| !(e.track_id == track_id && overlaps(e.span, span)));
            if list.is_empty() {
                self.by_call.remove(call);
            }
        }
    }

    /// Independent earlier transmissions of `call` on distinct other tracks
    /// within [`MEMORY_MAX_HZ`] of `freq_hz` and the memory window. The count
    /// comes from a set of mutually disjoint spans with one span per track.
    /// A bounded search can return fewer than the maximum (MAN-621).
    pub fn prior_occurrences(
        &self,
        call: &str,
        freq_hz: f64,
        track_id: u32,
        span: (u64, u64),
    ) -> usize {
        let Some(list) = self.by_call.get(call) else {
            return 0;
        };
        let (start, end) = span;
        let mut prior: Vec<&SelfId> = list
            .iter()
            .filter(|e| {
                e.track_id != track_id
                    && (e.freq_hz - freq_hz).abs() <= MEMORY_MAX_HZ
                    && e.span.1 < start
                    && end - e.span.1 <= self.window_samples
            })
            .collect();
        let tracks: BTreeSet<u32> = prior.iter().map(|e| e.track_id).collect();
        if tracks.len() <= 1 {
            return tracks.len();
        }
        let upper_bound = disjoint_count(prior.iter().map(|e| e.span).collect()).min(tracks.len());
        if upper_bound == 1 {
            return 1;
        }
        prior.sort_unstable_by_key(|e| (e.span.1, e.span.0, e.track_id));
        count_distinct_disjoint(&prior, upper_bound)
    }

    /// Forget self-IDs that ended more than the window before `now_ts`.
    pub fn sweep(&mut self, now_ts: u64) {
        let floor = now_ts.saturating_sub(self.window_samples);
        self.by_call.retain(|_, list| {
            list.retain(|e| e.span.1 >= floor);
            !list.is_empty()
        });
    }

    /// Self-IDs currently held (tests and bounds checks).
    pub fn len(&self) -> usize {
        self.by_call.values().map(Vec::len).sum()
    }

    /// No self-IDs held.
    pub fn is_empty(&self) -> bool {
        self.by_call.is_empty()
    }
}

/// Recent `TU <call>` sign-off self-IDs by call (`[spot]
/// signoff_self_id_copies`). A contest or CWT runner signs every QSO with
/// `TU <call>` and rarely sends a CQ/DE frame, so its call is only ever
/// seen after a sign-off. Counted in distinct transmissions (turns): copies
/// whose spans overlap, on any tracks, are one transmission.
#[derive(Debug, Clone)]
pub struct SignOffMemory {
    window_samples: u64,
    by_call: BTreeMap<String, Vec<SelfId>>,
}

impl SignOffMemory {
    /// A memory spanning `window_s` seconds at sample rate `fs`.
    pub fn new(fs: f64, window_s: u32) -> Self {
        Self {
            window_samples: (f64::from(window_s) * fs) as u64,
            by_call: BTreeMap::new(),
        }
    }

    /// Note a sign-off self-ID of `call` on `track_id` spanning `span`.
    pub fn record(&mut self, call: &str, freq_hz: f64, track_id: u32, span: (u64, u64)) {
        let entry = SelfId {
            span,
            freq_hz,
            track_id,
        };
        let list = self.by_call.entry(call.to_string()).or_default();
        if !list.contains(&entry) {
            list.push(entry);
        }
    }

    /// Distinct sign-off transmissions of `call` within [`MEMORY_MAX_HZ`]
    /// of `freq_hz` that ended at or before `end` and no more than the
    /// window before it. Overlapping copies count once.
    pub fn turns(&self, call: &str, freq_hz: f64, end: u64) -> usize {
        let Some(list) = self.by_call.get(call) else {
            return 0;
        };
        let spans: Vec<(u64, u64)> = list
            .iter()
            .filter(|e| {
                (e.freq_hz - freq_hz).abs() <= MEMORY_MAX_HZ
                    && e.span.1 <= end
                    && end - e.span.1 <= self.window_samples
            })
            .map(|e| e.span)
            .collect();
        disjoint_count(spans)
    }

    /// Forget sign-offs that ended more than the window before `now_ts`.
    pub fn sweep(&mut self, now_ts: u64) {
        let floor = now_ts.saturating_sub(self.window_samples);
        self.by_call.retain(|_, list| {
            list.retain(|e| e.span.1 >= floor);
            !list.is_empty()
        });
    }

    /// Sign-offs currently held.
    pub fn len(&self) -> usize {
        self.by_call.values().map(Vec::len).sum()
    }

    /// No sign-offs held.
    pub fn is_empty(&self) -> bool {
        self.by_call.is_empty()
    }
}

/// Try spans by end time, then backtrack to try other assignments. Keep
/// the best feasible count, even if the search budget runs out.
fn count_distinct_disjoint(prior: &[&SelfId], upper_bound: usize) -> usize {
    const BACKTRACK_STEPS: usize = 4_096;
    let mut selected: Vec<usize> = Vec::new();
    let mut used_tracks = BTreeSet::new();
    let mut best = 0;
    let mut next = 0;
    // Allow one full greedy pass and a fixed amount of additional work.
    for _ in 0..prior.len().saturating_add(BACKTRACK_STEPS) {
        if best == upper_bound {
            break;
        }
        if selected.len() + (prior.len() - next) <= best {
            let Some(previous) = selected.pop() else {
                break;
            };
            used_tracks.remove(&prior[previous].track_id);
            next = previous + 1;
            continue;
        }
        let entry = prior[next];
        if selected
            .last()
            .is_none_or(|&last| prior[last].span.1 < entry.span.0)
            && used_tracks.insert(entry.track_id)
        {
            selected.push(next);
            best = best.max(selected.len());
        }
        next += 1;
    }
    best
}

/// The most mutually disjoint spans (greedy by end), so simultaneous copies
/// of one transmission count once.
fn disjoint_count(mut spans: Vec<(u64, u64)>) -> usize {
    spans.sort_unstable_by_key(|&(s, e)| (e, s));
    let mut count = 0;
    let mut last_end: Option<u64> = None;
    for (s, e) in spans {
        if last_end.is_none_or(|l| s > l) {
            count += 1;
            last_end = Some(e);
        }
    }
    count
}

/// Closed-interval overlap, as `gate::overlaps`.
fn overlaps(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 <= b.1 && b.0 <= a.1
}

#[derive(Debug, Clone, PartialEq)]
struct Emitted {
    call: String,
    freq_hz: f64,
    sample_ts: u64,
}

/// Recently emitted spots, for busted-call suppression.
#[derive(Debug, Clone)]
pub struct BustLedger {
    window_samples: u64,
    spots: Vec<Emitted>,
}

impl BustLedger {
    /// A ledger spanning [`BUST_WINDOW_SECONDS`] at sample rate `fs`.
    pub fn new(fs: f64) -> Self {
        Self {
            window_samples: (BUST_WINDOW_SECONDS * fs) as u64,
            spots: Vec::new(),
        }
    }

    /// Note an emitted spot.
    pub fn record(&mut self, call: &str, freq_hz: f64, sample_ts: u64) {
        self.spots.push(Emitted {
            call: call.to_string(),
            freq_hz,
            sample_ts,
        });
    }

    /// The earliest-recorded emitted call that `call` would bust: a
    /// different call one edit away, within [`BUST_MAX_HZ`], spotted at or
    /// before `sample_ts` and no more than the window before it.
    pub fn rival(&self, call: &str, freq_hz: f64, sample_ts: u64) -> Option<&str> {
        self.spots
            .iter()
            .find(|e| {
                e.call != call
                    && (e.freq_hz - freq_hz).abs() <= BUST_MAX_HZ
                    && e.sample_ts <= sample_ts
                    && sample_ts - e.sample_ts <= self.window_samples
                    && levenshtein(&e.call, call) == 1
            })
            .map(|e| e.call.as_str())
    }

    /// Forget spots older than the window before `now_ts`.
    pub fn sweep(&mut self, now_ts: u64) {
        let floor = now_ts.saturating_sub(self.window_samples);
        self.spots.retain(|e| e.sample_ts >= floor);
    }

    /// Spots currently held.
    pub fn len(&self) -> usize {
        self.spots.len()
    }

    /// No spots held.
    pub fn is_empty(&self) -> bool {
        self.spots.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 1000.0;

    /// A 2 s self-ID ending at `end_s` seconds.
    fn at(end_s: u64) -> (u64, u64) {
        let end = end_s * FS as u64;
        (end - 2_000, end)
    }

    #[test]
    fn another_tracks_earlier_self_id_nearby_counts() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, at(60));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_560.0, 2, at(300)), 1);
    }

    #[test]
    fn the_same_track_does_not_confirm_itself() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, at(60));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_500.0, 1, at(300)), 0);
    }

    #[test]
    fn a_second_track_on_the_same_transmission_does_not_count() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, (10_000, 12_000));
        assert_eq!(
            m.prior_occurrences("KJ9X", 14_054_510.0, 2, (10_500, 12_100)),
            0
        );
    }

    #[test]
    fn overlapping_earlier_copies_count_as_one_occurrence() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, (10_000, 12_000));
        m.record("KJ9X", 14_054_510.0, 3, (10_500, 12_100));
        m.record("KJ9X", 14_054_500.0, 4, (50_000, 52_000));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_500.0, 5, at(100)), 2);
    }

    #[test]
    fn the_same_other_track_heard_twice_counts_once() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, at(60));
        m.record("KJ9X", 14_054_500.0, 1, at(240));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_540.0, 2, at(300)), 1);
    }

    #[test]
    fn an_overlapping_pair_then_a_repeat_on_one_track_counts_two() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, (10_000, 12_000));
        m.record("KJ9X", 14_054_500.0, 2, (10_500, 12_100));
        m.record("KJ9X", 14_054_500.0, 1, (50_000, 52_000));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_500.0, 3, at(100)), 2);
    }

    #[test]
    fn repeats_cannot_make_three_overlapping_tracks_independent() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, (10_000, 12_000));
        m.record("KJ9X", 14_054_510.0, 2, (10_200, 12_050));
        m.record("KJ9X", 14_054_520.0, 3, (10_400, 12_100));
        m.record("KJ9X", 14_054_500.0, 1, at(60));
        m.record("KJ9X", 14_054_500.0, 1, at(120));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_500.0, 4, at(180)), 2);

        m.record("KJ9X", 14_054_520.0, 3, at(90));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_500.0, 4, at(180)), 3);
    }

    #[test]
    fn a_self_id_more_than_100_hz_away_does_not_count() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, at(60));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_601.0, 2, at(300)), 0);
    }

    #[test]
    fn a_self_id_outside_the_window_does_not_count() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, at(60));
        assert_eq!(
            m.prior_occurrences("KJ9X", 14_054_500.0, 2, (659_000, 660_001)),
            0
        );
        assert_eq!(
            m.prior_occurrences("KJ9X", 14_054_500.0, 2, (659_000, 660_000)),
            1
        );
    }

    #[test]
    fn a_later_self_id_does_not_confirm_an_earlier_one() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, at(300));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_500.0, 2, at(60)), 0);
    }

    #[test]
    fn a_refined_away_reading_is_forgotten() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, (10_000, 12_000));
        m.forget("KJ9X", 1, (11_000, 12_000));
        assert!(m.is_empty());
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_500.0, 2, at(100)), 0);
    }

    #[test]
    fn sweep_forgets_old_self_ids() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, at(10));
        m.record("W3VD", 14_054_500.0, 2, at(700));
        m.sweep(700_000);
        assert_eq!(m.len(), 1);
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_500.0, 3, at(701)), 0);
    }

    #[test]
    fn sign_off_turns_count_distinct_transmissions_on_any_track() {
        let mut m = SignOffMemory::new(FS, 600);
        m.record("K3WW", 14_030_000.0, 1, at(30));
        m.record("K3WW", 14_030_010.0, 2, at(60));
        m.record("K3WW", 14_030_000.0, 1, at(90));
        assert_eq!(m.turns("K3WW", 14_030_000.0, at(90).1), 3);
        assert_eq!(m.turns("K3WW", 14_030_000.0, at(60).1), 2);
    }

    #[test]
    fn overlapping_sign_off_copies_are_one_turn() {
        let mut m = SignOffMemory::new(FS, 600);
        m.record("K3WW", 14_030_000.0, 1, (10_000, 12_000));
        m.record("K3WW", 14_030_020.0, 2, (10_400, 12_200));
        assert_eq!(m.turns("K3WW", 14_030_000.0, 12_200), 1);
    }

    #[test]
    fn sign_offs_more_than_100_hz_apart_do_not_combine() {
        let mut m = SignOffMemory::new(FS, 600);
        m.record("K3WW", 14_030_000.0, 1, at(30));
        m.record("K3WW", 14_030_150.0, 2, at(60));
        assert_eq!(m.turns("K3WW", 14_030_150.0, at(60).1), 1);
    }

    #[test]
    fn sign_offs_outside_the_window_are_forgotten() {
        let mut m = SignOffMemory::new(FS, 600);
        m.record("K3WW", 14_030_000.0, 1, at(30));
        m.record("K3WW", 14_030_000.0, 1, at(700));
        assert_eq!(m.turns("K3WW", 14_030_000.0, at(700).1), 1);
        m.sweep(at(700).1);
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn a_one_edit_call_near_an_earlier_spot_is_a_bust() {
        let mut b = BustLedger::new(FS);
        b.record("N2AA", 7_052_380.0, 100_000);
        assert_eq!(b.rival("N2TA", 7_052_382.0, 134_000), Some("N2AA"));
    }

    #[test]
    fn a_two_edit_call_is_not_a_bust() {
        let mut b = BustLedger::new(FS);
        b.record("N2AA", 7_052_380.0, 100_000);
        assert_eq!(b.rival("N3TA", 7_052_380.0, 134_000), None);
    }

    #[test]
    fn a_later_spot_does_not_bust_an_earlier_one() {
        let mut b = BustLedger::new(FS);
        b.record("N2AA", 7_052_380.0, 134_000);
        assert_eq!(b.rival("N2TA", 7_052_380.0, 100_000), None);
    }

    #[test]
    fn a_bust_needs_the_rival_within_100_hz_and_the_window() {
        let mut b = BustLedger::new(FS);
        b.record("N2AA", 7_052_380.0, 100_000);
        assert_eq!(b.rival("N2TA", 7_052_481.0, 134_000), None);
        assert_eq!(b.rival("N2TA", 7_052_380.0, 400_001), None);
        assert_eq!(b.rival("N2AA", 7_052_380.0, 134_000), None);
    }
}
