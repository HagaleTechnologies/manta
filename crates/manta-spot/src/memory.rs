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

use std::collections::BTreeMap;

use crate::variant::levenshtein;

/// How far apart two self-IDs may be and still be one station.
pub const MEMORY_MAX_HZ: f64 = 100.0;
/// How far apart a bust and the call it busts may be.
pub const BUST_MAX_HZ: f64 = 100.0;
/// How long an emitted spot can bust a later one.
pub const BUST_WINDOW_SECONDS: f64 = 300.0;

#[derive(Debug, Clone, Copy, PartialEq)]
struct SelfId {
    sample_ts: u64,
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

    /// Note a self-ID of `call` on `track_id`.
    pub fn record(&mut self, call: &str, freq_hz: f64, track_id: u32, sample_ts: u64) {
        let entry = SelfId {
            sample_ts,
            freq_hz,
            track_id,
        };
        let list = self.by_call.entry(call.to_string()).or_default();
        if !list.contains(&entry) {
            list.push(entry);
        }
    }

    /// Distinct tracks other than `track_id` that self-identified `call`
    /// within [`MEMORY_MAX_HZ`] of `freq_hz`, strictly before `sample_ts`
    /// and no more than the window before it.
    pub fn prior_tracks(&self, call: &str, freq_hz: f64, track_id: u32, sample_ts: u64) -> usize {
        let Some(list) = self.by_call.get(call) else {
            return 0;
        };
        let mut tracks: Vec<u32> = list
            .iter()
            .filter(|e| {
                e.track_id != track_id
                    && (e.freq_hz - freq_hz).abs() <= MEMORY_MAX_HZ
                    && e.sample_ts < sample_ts
                    && sample_ts - e.sample_ts <= self.window_samples
            })
            .map(|e| e.track_id)
            .collect();
        tracks.sort_unstable();
        tracks.dedup();
        tracks.len()
    }

    /// Forget self-IDs older than the window before `now_ts`.
    pub fn sweep(&mut self, now_ts: u64) {
        let floor = now_ts.saturating_sub(self.window_samples);
        self.by_call.retain(|_, list| {
            list.retain(|e| e.sample_ts >= floor);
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

    #[test]
    fn another_tracks_earlier_self_id_nearby_counts() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, 60_000);
        assert_eq!(m.prior_tracks("KJ9X", 14_054_560.0, 2, 300_000), 1);
    }

    #[test]
    fn the_same_track_does_not_confirm_itself() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, 60_000);
        assert_eq!(m.prior_tracks("KJ9X", 14_054_500.0, 1, 300_000), 0);
    }

    #[test]
    fn a_self_id_more_than_100_hz_away_does_not_count() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, 60_000);
        assert_eq!(m.prior_tracks("KJ9X", 14_054_601.0, 2, 300_000), 0);
    }

    #[test]
    fn a_self_id_outside_the_window_does_not_count() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, 60_000);
        assert_eq!(m.prior_tracks("KJ9X", 14_054_500.0, 2, 660_001), 0);
        assert_eq!(m.prior_tracks("KJ9X", 14_054_500.0, 2, 660_000), 1);
    }

    #[test]
    fn a_later_self_id_does_not_confirm_an_earlier_one() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, 300_000);
        assert_eq!(m.prior_tracks("KJ9X", 14_054_500.0, 2, 60_000), 0);
    }

    #[test]
    fn prior_tracks_counts_distinct_tracks() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, 10_000);
        m.record("KJ9X", 14_054_500.0, 1, 20_000);
        m.record("KJ9X", 14_054_510.0, 3, 30_000);
        assert_eq!(m.prior_tracks("KJ9X", 14_054_500.0, 4, 40_000), 2);
    }

    #[test]
    fn sweep_forgets_old_self_ids() {
        let mut m = StationMemory::new(FS, 600);
        m.record("KJ9X", 14_054_500.0, 1, 10_000);
        m.record("W3VD", 14_054_500.0, 2, 700_000);
        m.sweep(700_000);
        assert_eq!(m.len(), 1);
        assert_eq!(m.prior_tracks("KJ9X", 14_054_500.0, 3, 700_001), 0);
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
