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
//!   arm for unlisted calls (that many distinct tracks, or once per
//!   separate transmission with MAN-765's `Validator::distinct_tracks`
//!   off, `manta decode --without distinct-tracks`).
//! * [`BustLedger`] (`bust_suppression`): Reverse Beacon Network's busted-
//!   call idea within one receiver. A spot whose call is one edit from a
//!   different call already spotted within [`BUST_MAX_HZ`] in the previous
//!   [`BUST_WINDOW_SECONDS`] is withheld.
//! * [`KnownCallMemory`] (`known_call_copies`, MAN-684, decision record
//!   `docs/DECISIONS/2026-12-20-man684-known-call-copies.md`): a strong
//!   (at least [`KNOWN_CALL_MIN_SNR_DB`]) CQ/DE self-ID of a MASTER.SCP
//!   call is confirmed once that many separate transmissions of it were
//!   copied exactly within [`MEMORY_MAX_HZ`] and the last
//!   [`KNOWN_CALL_WINDOW_SECONDS`], on any track. Transmissions are counted
//!   with the repetition gate's own message rule.
//! * [`ActivityLedger`] (`misread_hold`, MAN-673, decision record
//!   `docs/DECISIONS/2026-12-22-man673-probable-misreads.md`): this node's
//!   canonical spots over the last [`MISREAD_WINDOW_SECONDS`]. An unknown
//!   call one edit from one of them within [`MISREAD_MAX_HZ`], copied
//!   fewer than [`MISREAD_RELEASE_REPS`] times with its differing character
//!   below [`MISREAD_CLEAR_CONFIDENCE`], is capped at permissive.
//!
//! All are keyed and swept by `sample_ts` only, and iterate `BTreeMap`s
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
/// How long strong self-IDs of a known call are remembered (`[spot]
/// known_call_copies`, MAN-684).
pub const KNOWN_CALL_WINDOW_SECONDS: u32 = 3600;

/// `[spot] heard_call_copies` (MAN-618): the window, in seconds, within
/// which separate bare copies of a MASTER.SCP call on one track count
/// toward a permissive `heard` spot. Inclusive: copies whose ends span
/// exactly 600 s still count together. Fixed, with no key, like
/// [`SIGNOFF_WINDOW_SECONDS`].
pub const HEARD_WINDOW_SECONDS: u32 = 600;
/// The weakest track SNR (dB, 2500 Hz reference) at which a known call's
/// self-ID counts toward `[spot] known_call_copies` (MAN-684).
pub const KNOWN_CALL_MIN_SNR_DB: f32 = 6.0;
/// How long a canonical spot keeps its call active for `[spot]
/// misread_hold`, and how long an active-calls entry stays in effect
/// (MAN-673).
pub const MISREAD_WINDOW_SECONDS: f64 = 3600.0;
/// How far a probable misread may be from the active call it misreads.
pub const MISREAD_MAX_HZ: f64 = 100.0;
/// Separate copies (the repetition gate's message-distinct reps) at which a
/// call is never held as a misread.
pub const MISREAD_RELEASE_REPS: usize = 3;
/// Confidence of the differing character at or above which a copy counts
/// as heard clearly and is never held as a misread.
pub const MISREAD_CLEAR_CONFIDENCE: f32 = 0.80;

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

    /// The call's earlier self-IDs on other tracks within
    /// [`MEMORY_MAX_HZ`] of `freq_hz` that ended before `span` starts and
    /// no more than the memory window before `span` ends. Empty for an
    /// unknown call.
    fn prior_entries(
        &self,
        call: &str,
        freq_hz: f64,
        track_id: u32,
        span: (u64, u64),
    ) -> Vec<&SelfId> {
        let Some(list) = self.by_call.get(call) else {
            return Vec::new();
        };
        let (start, end) = span;
        list.iter()
            .filter(|e| {
                e.track_id != track_id
                    && (e.freq_hz - freq_hz).abs() <= MEMORY_MAX_HZ
                    && e.span.1 < start
                    && end - e.span.1 <= self.window_samples
            })
            .collect()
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
        let mut prior = self.prior_entries(call, freq_hz, track_id, span);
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

    /// Earlier separate transmissions of `call` on other tracks within
    /// [`MEMORY_MAX_HZ`] of `freq_hz` and the memory window, counted once
    /// per transmission however many tracks copied it: mutually disjoint
    /// spans, several allowed per track. This is the count before MAN-621
    /// (which made `prior_occurrences` need one span per track); the
    /// validator uses it with `Validator::with_distinct_tracks(false)`
    /// (MAN-765).
    pub fn prior_transmissions(
        &self,
        call: &str,
        freq_hz: f64,
        track_id: u32,
        span: (u64, u64),
    ) -> usize {
        let prior = self.prior_entries(call, freq_hz, track_id, span);
        disjoint_count(prior.iter().map(|e| e.span).collect())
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

/// One exact copy of a known call's self-ID.
#[derive(Debug, Clone, Copy, PartialEq)]
struct KnownCopy {
    span: (u64, u64),
    freq_hz: f64,
    track_id: u32,
    word_seq: u64,
}

/// Recent strong CQ/DE self-IDs of MASTER.SCP calls by call (`[spot]
/// known_call_copies`, MAN-684). Counts separate transmissions with
/// `gate::message_distinct_indices`: same-track copies need the configured
/// word gap or [`crate::gate::MIN_MESSAGE_TIME_GAP_SECONDS`], and copies on
/// different tracks need the time gap, so a second track on one
/// transmission never counts.
#[derive(Debug, Clone)]
pub struct KnownCallMemory {
    window_samples: u64,
    time_gap_samples: u64,
    word_gap: u64,
    by_call: BTreeMap<String, Vec<KnownCopy>>,
}

impl KnownCallMemory {
    /// A memory spanning `window_s` seconds at sample rate `fs`, counting
    /// same-track copies `word_gap` words apart as separate.
    pub fn new(fs: f64, window_s: u32, word_gap: u64) -> Self {
        Self {
            window_samples: (f64::from(window_s) * fs) as u64,
            time_gap_samples: (crate::gate::MIN_MESSAGE_TIME_GAP_SECONDS * fs) as u64,
            word_gap,
            by_call: BTreeMap::new(),
        }
    }

    /// The same memory counting same-track copies `word_gap` words apart.
    pub fn with_word_gap(mut self, word_gap: u64) -> Self {
        self.word_gap = word_gap;
        self
    }

    /// Note a copy of `call` on `track_id` at `word_seq` spanning `span`.
    /// Recording the same copy twice is a no-op.
    pub fn record(
        &mut self,
        call: &str,
        freq_hz: f64,
        track_id: u32,
        word_seq: u64,
        span: (u64, u64),
    ) {
        let entry = KnownCopy {
            span,
            freq_hz,
            track_id,
            word_seq,
        };
        let list = self.by_call.entry(call.to_string()).or_default();
        if !list.contains(&entry) {
            list.push(entry);
        }
    }

    /// Separate transmissions of `call` within [`MEMORY_MAX_HZ`] of
    /// `freq_hz` whose copies ended at or before `end` and no more than the
    /// window before it.
    pub fn transmissions(&self, call: &str, freq_hz: f64, end: u64) -> usize {
        let Some(list) = self.by_call.get(call) else {
            return 0;
        };
        let mut copies: Vec<&KnownCopy> = list
            .iter()
            .filter(|e| {
                (e.freq_hz - freq_hz).abs() <= MEMORY_MAX_HZ
                    && e.span.1 <= end
                    && end - e.span.1 <= self.window_samples
            })
            .collect();
        copies.sort_unstable_by_key(|e| (e.span.1, e.track_id, e.word_seq));
        let occurrences: Vec<(u64, u64, u32)> = copies
            .iter()
            .map(|e| (e.word_seq, e.span.1, e.track_id))
            .collect();
        crate::gate::message_distinct_indices(
            &occurrences,
            self.time_gap_samples,
            self.word_gap,
            &|_| true,
        )
        .len()
    }

    /// Forget `call`'s copies on `track_id` that overlap `span`: the
    /// reading was refined to another call.
    pub fn forget(&mut self, call: &str, track_id: u32, span: (u64, u64)) {
        if let Some(list) = self.by_call.get_mut(call) {
            list.retain(|e| !(e.track_id == track_id && overlaps(e.span, span)));
            if list.is_empty() {
                self.by_call.remove(call);
            }
        }
    }

    /// Forget copies that ended more than the window before `now_ts`.
    pub fn sweep(&mut self, now_ts: u64) {
        let floor = now_ts.saturating_sub(self.window_samples);
        self.by_call.retain(|_, list| {
            list.retain(|e| e.span.1 >= floor);
            !list.is_empty()
        });
    }

    /// Copies currently held.
    pub fn len(&self) -> usize {
        self.by_call.values().map(Vec::len).sum()
    }

    /// No copies held.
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

/// This node's canonical spots over the last hour, for `[spot]
/// misread_hold` (MAN-673). Keyed and swept by `sample_ts`; a `Vec` in
/// insertion order.
#[derive(Debug, Clone)]
pub struct ActivityLedger {
    window_samples: u64,
    spots: Vec<Emitted>,
}

impl ActivityLedger {
    /// A ledger spanning [`MISREAD_WINDOW_SECONDS`] at sample rate `fs`.
    pub fn new(fs: f64) -> Self {
        Self {
            window_samples: (MISREAD_WINDOW_SECONDS * fs) as u64,
            spots: Vec::new(),
        }
    }

    /// Note a canonical spot.
    pub fn record(&mut self, call: &str, freq_hz: f64, sample_ts: u64) {
        self.spots.push(Emitted {
            call: call.to_string(),
            freq_hz,
            sample_ts,
        });
    }

    fn in_window(&self, e: &Emitted, sample_ts: u64) -> bool {
        e.sample_ts <= sample_ts && sample_ts - e.sample_ts <= self.window_samples
    }

    /// The earliest-recorded active call `call` may misread: a different
    /// call one edit away, within [`MISREAD_MAX_HZ`] (inclusive), spotted at
    /// or before `sample_ts` and no more than the window before it.
    pub fn rival(&self, call: &str, freq_hz: f64, sample_ts: u64) -> Option<&str> {
        self.spots
            .iter()
            .find(|e| {
                e.call != call
                    && (e.freq_hz - freq_hz).abs() <= MISREAD_MAX_HZ
                    && self.in_window(e, sample_ts)
                    && levenshtein(&e.call, call) == 1
            })
            .map(|e| e.call.as_str())
    }

    /// Whether `call` itself was spotted at any frequency within the window
    /// before `sample_ts`.
    pub fn spotted(&self, call: &str, sample_ts: u64) -> bool {
        self.spots
            .iter()
            .any(|e| e.call == call && self.in_window(e, sample_ts))
    }

    /// Forget spots older than the window before `oldest_ts`, the oldest
    /// candidate timestamp still to be decided (the validator passes its
    /// dedupe floor, so a settled occurrence keeps its whole hour).
    pub fn sweep(&mut self, oldest_ts: u64) {
        let floor = oldest_ts.saturating_sub(self.window_samples);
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

    /// MAN-765: `prior_transmissions` counts separate transmissions, not
    /// tracks (the pre-MAN-621 count); `prior_occurrences` is unchanged.
    #[test]
    fn prior_transmissions_counts_separate_transmissions_not_tracks() {
        // One other track heard twice: one track, two transmissions.
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, at(60));
        m.record("KJ9X", 14_054_500.0, 1, at(240));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_540.0, 2, at(300)), 1);
        assert_eq!(m.prior_transmissions("KJ9X", 14_054_540.0, 2, at(300)), 2);
        // The query's own track never counts.
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_540.0, 1, at(300)), 0);
        assert_eq!(m.prior_transmissions("KJ9X", 14_054_540.0, 1, at(300)), 0);

        // An overlapping pair on two tracks then a repeat: two either way.
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, (10_000, 12_000));
        m.record("KJ9X", 14_054_500.0, 2, (10_500, 12_100));
        m.record("KJ9X", 14_054_500.0, 1, (50_000, 52_000));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_500.0, 3, at(100)), 2);
        assert_eq!(m.prior_transmissions("KJ9X", 14_054_500.0, 3, at(100)), 2);

        // Three overlapping tracks plus two same-track repeats.
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, (10_000, 12_000));
        m.record("KJ9X", 14_054_510.0, 2, (10_200, 12_050));
        m.record("KJ9X", 14_054_520.0, 3, (10_400, 12_100));
        m.record("KJ9X", 14_054_500.0, 1, at(60));
        m.record("KJ9X", 14_054_500.0, 1, at(120));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_500.0, 4, at(180)), 2);
        assert_eq!(m.prior_transmissions("KJ9X", 14_054_500.0, 4, at(180)), 3);
        m.record("KJ9X", 14_054_520.0, 3, at(90));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_500.0, 4, at(180)), 3);
        assert_eq!(m.prior_transmissions("KJ9X", 14_054_500.0, 4, at(180)), 4);

        // More than 100 Hz away: neither count sees it.
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, at(60));
        assert_eq!(m.prior_occurrences("KJ9X", 14_054_601.0, 2, at(300)), 0);
        assert_eq!(m.prior_transmissions("KJ9X", 14_054_601.0, 2, at(300)), 0);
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

    const KFS: f64 = 96_000.0;
    const KF: f64 = 14_012_340.0;

    /// A 1 s copy ending at `end_s` seconds at 96 kS/s.
    fn kat(end_s: u64) -> (u64, u64) {
        let end = end_s * KFS as u64;
        (end - 96_000, end)
    }

    fn known(word_gap: u64) -> KnownCallMemory {
        KnownCallMemory::new(KFS, KNOWN_CALL_WINDOW_SECONDS, word_gap)
    }

    #[test]
    fn known_call_doubled_call_in_one_message_counts_once_when_strict() {
        let mut m = known(crate::gate::MIN_MESSAGE_WORD_GAP);
        m.record("W5ABC", KF, 1, 3, kat(10));
        m.record("W5ABC", KF, 1, 4, kat(11));
        assert_eq!(m.transmissions("W5ABC", KF, kat(11).1), 1);
    }

    #[test]
    fn known_call_doubled_call_counts_twice_with_every_copy() {
        let mut m = known(1);
        m.record("W5ABC", KF, 1, 3, kat(10));
        m.record("W5ABC", KF, 1, 4, kat(11));
        assert_eq!(m.transmissions("W5ABC", KF, kat(11).1), 2);
    }

    #[test]
    fn known_call_two_messages_on_one_track_count_twice() {
        let mut m = known(crate::gate::MIN_MESSAGE_WORD_GAP);
        m.record("KB5GA", KF, 1, 3, kat(10));
        m.record("KB5GA", KF, 1, 9, kat(16));
        assert_eq!(m.transmissions("KB5GA", KF, kat(16).1), 2);
    }

    #[test]
    fn known_call_copies_on_two_tracks_within_60_s_count_once() {
        let mut m = known(crate::gate::MIN_MESSAGE_WORD_GAP);
        m.record("W5ABC", KF, 1, 3, kat(10));
        m.record("W5ABC", KF + 30.0, 2, 3, kat(20));
        assert_eq!(m.transmissions("W5ABC", KF, kat(20).1), 1);
    }

    #[test]
    fn known_call_copies_on_two_tracks_60_s_apart_count_twice() {
        let mut m = known(crate::gate::MIN_MESSAGE_WORD_GAP);
        m.record("W5ABC", KF, 1, 3, kat(10));
        m.record("W5ABC", KF, 2, 3, kat(70));
        assert_eq!(m.transmissions("W5ABC", KF, kat(70).1), 2);
    }

    #[test]
    fn known_call_ignores_copies_over_100_hz_away() {
        let mut m = known(crate::gate::MIN_MESSAGE_WORD_GAP);
        m.record("W5ABC", KF + 150.0, 1, 3, kat(10));
        m.record("W5ABC", KF, 2, 3, kat(200));
        assert_eq!(m.transmissions("W5ABC", KF, kat(200).1), 1);
    }

    #[test]
    fn known_call_counts_only_copies_ended_by_the_given_end() {
        let mut m = known(crate::gate::MIN_MESSAGE_WORD_GAP);
        m.record("W5ABC", KF, 1, 3, kat(10));
        m.record("W5ABC", KF, 2, 3, kat(200));
        assert_eq!(m.transmissions("W5ABC", KF, kat(10).1), 1);
        assert_eq!(m.transmissions("W5ABC", KF, kat(200).1), 2);
    }

    #[test]
    fn known_call_window_expires_after_an_hour() {
        let mut m = known(crate::gate::MIN_MESSAGE_WORD_GAP);
        m.record("W5ABC", KF, 1, 3, kat(10));
        m.record("W5ABC", KF, 2, 3, kat(10 + 3601));
        // The first copy ended 3601 s before the second: out of the window.
        assert_eq!(m.transmissions("W5ABC", KF, kat(10 + 3601).1), 1);
        // A copy 3500 s before the end is inside it.
        m.record("W5ABC", KF, 3, 3, kat(10 + 101));
        assert_eq!(m.transmissions("W5ABC", KF, kat(10 + 3601).1), 2);
    }

    #[test]
    fn known_call_record_ignores_the_same_copy_twice() {
        let mut m = known(1);
        m.record("W5ABC", KF, 1, 3, kat(10));
        m.record("W5ABC", KF, 1, 3, kat(10));
        assert_eq!(m.len(), 1);
        assert_eq!(m.transmissions("W5ABC", KF, kat(10).1), 1);
    }

    #[test]
    fn known_call_forget_drops_a_refined_copy() {
        let mut m = known(crate::gate::MIN_MESSAGE_WORD_GAP);
        m.record("W5ABC", KF, 1, 3, kat(10));
        m.record("W5ABC", KF, 2, 3, kat(200));
        m.forget("W5ABC", 1, kat(10));
        assert_eq!(m.len(), 1);
        assert_eq!(m.transmissions("W5ABC", KF, kat(200).1), 1);
        m.forget("W5ABC", 2, kat(200));
        assert!(m.is_empty());
    }

    #[test]
    fn known_call_sweep_frees_old_copies() {
        let mut m = known(crate::gate::MIN_MESSAGE_WORD_GAP);
        m.record("W5ABC", KF, 1, 3, kat(10));
        m.record("W5ABC", KF, 2, 3, kat(3000));
        m.sweep(kat(10 + 3601).1);
        assert_eq!(m.len(), 1);
        m.sweep(kat(3000 + 3601).1);
        assert!(m.is_empty());
    }

    /// Sample time `s` seconds in.
    fn ts(s: u64) -> u64 {
        s * FS as u64
    }

    #[test]
    fn activity_rival_is_one_edit_within_100_hz_and_the_hour() {
        let mut a = ActivityLedger::new(FS);
        a.record("K9JB", 14_025_000.0, ts(10));
        assert_eq!(a.rival("K9JBX", 14_025_012.0, ts(70)), Some("K9JB"));
        // Inclusive boundaries: exactly 100 Hz and exactly 3600 s.
        assert_eq!(a.rival("K9JBX", 14_025_100.0, ts(10)), Some("K9JB"));
        assert_eq!(a.rival("K9JD", 14_024_900.0, ts(3610)), Some("K9JB"));
        assert!(a.spotted("K9JB", ts(3610)));
        assert!(!a.spotted("K9JBX", ts(70)));
    }

    #[test]
    fn activity_ignores_far_late_old_and_two_edit_calls() {
        let mut a = ActivityLedger::new(FS);
        a.record("K9JB", 14_025_000.0, ts(100));
        // More than 100 Hz away.
        assert_eq!(a.rival("K9JBX", 14_025_100.5, ts(200)), None);
        // Spotted after the candidate.
        assert_eq!(a.rival("K9JBX", 14_025_000.0, ts(50)), None);
        // More than 3600 s before.
        assert_eq!(a.rival("K9JBX", 14_025_000.0, ts(3701)), None);
        assert!(!a.spotted("K9JB", ts(3701)));
        // Two edits away; the same call is never its own rival.
        assert_eq!(a.rival("K9JBXY", 14_025_000.0, ts(200)), None);
        assert_eq!(a.rival("K9JB", 14_025_000.0, ts(200)), None);
    }

    #[test]
    fn activity_sweep_frees_old_spots() {
        let mut a = ActivityLedger::new(FS);
        a.record("K9JB", 14_025_000.0, ts(10));
        a.record("W5ZZ", 7_026_400.0, ts(3000));
        a.sweep(ts(10 + 3601));
        assert_eq!(a.len(), 1);
        a.sweep(ts(3000 + 3601));
        assert!(a.is_empty());
    }
}
