//! Repetition gate: count distinct messages within a 90 s window.
//! The validator applies the pattern tier requirement (2, 3 or 5). SPEC §4.6 / ARCHITECTURE
//! §6.4. `sample_ts`-based, never wall clock (SPEC-decode-core.md §6 rule
//! 2). `BTreeMap`, never `HashMap` (rule 3) -- this state feeds directly
//! into whether/when a `Spot` is emitted.
//!
//! MAN-100 Scenario 2: "distinct decodes" means distinct *messages*, not
//! distinct decoded `Word`s. SPEC's own default payload template repeats
//! a callsign back-to-back within one transmission (`CQ CQ DE <CALL>
//! <CALL> K`), which the old word-count-only accounting let satisfy this
//! gate on the strength of a single, possibly-corrupted message alone --
//! see `MIN_MESSAGE_WORD_GAP`.

use std::collections::BTreeMap;

/// Shared with `support::SupportLedger` (MAN-100 remediation C6) so the
/// gate and the ledger can never drift into arbitrating against a
/// different window than the one the repetition gate itself uses.
pub(crate) const WINDOW_SECONDS: f64 = 90.0;

/// MAN-100 Scenario 2. SPEC's payload template `CQ CQ DE <CALL> <CALL> K`
/// puts one message's two utterances a single word apart; the closest two
/// *separate* messages can put them is five (`<CALL> K CQ CQ DE
/// <CALL>`). 3 sits between the two with margin. Measured (this ticket's
/// plan): gap = 2 and gap = 3 give identical outcomes on the reference
/// pileup fixtures; 3 is the stricter reading of "a second, later message
/// must independently support the candidate", so 3 is what ships.
pub const MIN_MESSAGE_WORD_GAP: u64 = 3;

/// MAN-609: how separate copies are counted (`[spot] repetition_count`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepetitionCount {
    /// Copies must be a full message apart (`MIN_MESSAGE_WORD_GAP`): a
    /// doubled call in one message counts once.
    #[default]
    Strict,
    /// Every separate copy counts, including a doubled call in one
    /// message, as CW Skimmer counts.
    EveryCopy,
}

impl RepetitionCount {
    /// The word gap two copies need to count as separate.
    pub fn word_gap(self) -> u64 {
        match self {
            Self::Strict => MIN_MESSAGE_WORD_GAP,
            Self::EveryCopy => 1,
        }
    }
}

/// Width, in seconds of `sample_ts` (never real wall clock), beyond which
/// two occurrences of the same text cannot plausibly belong to one
/// transmission, regardless of their word_seq gap (MAN-100 remediation
/// C2). A short ID -- e.g. `DE <CALL>`, 2 words -- puts genuinely
/// separate messages below `MIN_MESSAGE_WORD_GAP`, and a pure word_seq
/// rule then has no way to tell them apart from one corrupted message's
/// double utterance (measured: "DE K5ARH" repeated 10x at 80s spacing,
/// 13 minutes total, never spotted at all under a word_seq-only rule).
/// 60s comfortably covers a full `CQ CQ DE <CALL> <CALL> K` transmission
/// even at 8 WPM (SPEC-decode-core.md's slowest supported speed, ~40s for
/// that template) with margin, while staying well under the 80s spacing
/// that must count as separate and under the 90s ledger/gate window
/// itself.
pub const MIN_MESSAGE_TIME_GAP_SECONDS: f64 = 60.0;

/// The indices into `occurrences` (word_seq, sample_ts, track_id) triples --
/// assumed ascending in `sample_ts` (and, within any one run of matching
/// `track_id`s, in `word_seq` too, since `word_seq` only resets at a track
/// boundary) -- that count toward
/// message-distinctness: an occurrence counts if it's the first, if it
/// clears `MIN_MESSAGE_WORD_GAP` word_seqs *or* `time_gap_samples`
/// sample_ts beyond the previously *counted* occurrence (same track_id
/// only -- `word_seq` isn't comparable across a differing `track_id`), or
/// if its `track_id` differs from the previously *counted* occurrence's
/// AND `is_track_active` reports that PREVIOUS occurrence's track_id as no
/// longer active (or the full `time_gap_samples` has passed regardless).
///
/// **Only safe to call with an `is_track_active` whose answer for a given
/// track_id never changes across calls** (Codex review, PR #133 round 6):
/// this function is a pure, stateless recompute over the WHOLE slice every
/// time, so calling it again later with a DIFFERENT liveness reading for
/// the same historical track_id changes that pair's verdict retroactively
/// -- correct the first time (evaluated in real time, as the occurrence
/// arrives), wrong on replay (a track's later close shouldn't reclassify
/// an already-settled historical comparison). `support::SupportLedger` is
/// safe: its entries are keyed by `(track_id, text)`, so every occurrence
/// in one call shares one `track_id` and the cross-track branch is
/// structurally unreachable -- `is_track_active` is passed as `&|_|
/// false` there and never actually queried. `RepetitionGate`, whose
/// entries span multiple track_ids and whose liveness answers genuinely
/// drift as tracks close over the life of the gate, does NOT use this
/// function -- see `classify_new_occurrence` and `GateEntry::accepted`'s
/// own doc for why it needs a different, incremental design instead.
///
/// The track_id branch exists because `word_seq` is a per-track word index
/// (it resets to 0 on every new track), so it is not comparable across two
/// different tracks at all -- without SOME cross-track allowance, a real
/// signal's confirming re-decode on a fresh `track_id` after a close+reopen
/// (MAN-166) could land on a `word_seq`/`sample_ts` pair close enough to the
/// prior track's own that it got collapsed into "the same message" and
/// never reached the repetition floor.
///
/// A differing `track_id` is NOT by itself sufficient, nor is clearing a
/// short elapsed-time threshold (Codex review, PR #133, two rounds): a
/// *genuine* "CQ CQ DE `<CALL>` `<CALL>` K" transmission's own two call
/// utterances can legitimately be several seconds apart at ordinary CW
/// speeds -- comfortably past any elapsed-time threshold short enough to
/// still recognize a fast real track reopen, yet still one message. What
/// actually distinguishes a genuine reopen (MAN-166: track A closes, THEN
/// track B opens and repeats) from two duplicate-spawn tracks splitting one
/// transmission (track A and track B are *simultaneously* open, each
/// catching a different word of the same doubled call) is whether the
/// PRIOR track has actually closed by the time the new one's occurrence
/// arrives -- not how much `sample_ts` separates them. `is_track_active` is
/// that signal, supplied by the caller (`Validator` checks its own
/// `self.tracks` map, which `TrackClosed`'s MAN-19 teardown keeps
/// authoritative). The `time_gap_samples` OR-clause is kept as a fallback
/// for a caller that can't or doesn't track liveness (e.g. a saved-report
/// replay tool) -- at 60s it's comfortably past any real transmission, so
/// it can never itself manufacture a false confirmation the way a 1s
/// threshold could. Shared logic (the same word_seq/time_gap/track_id
/// decision rule) with `classify_new_occurrence` below, which `Repetition
/// Gate` uses instead -- `support::SupportLedger::support_in_window` folds
/// `conf_sum` over exactly the occurrences this returns.
pub(crate) fn message_distinct_indices(
    occurrences: &[(u64, u64, u32)],
    time_gap_samples: u64,
    word_gap: u64,
    is_track_active: &impl Fn(u32) -> bool,
) -> Vec<usize> {
    let mut counted = Vec::new();
    let mut last_counted: Option<(u64, u64, u32)> = None;
    for (i, &(seq, ts, tid)) in occurrences.iter().enumerate() {
        let counts = match last_counted {
            None => true,
            Some((prev_seq, prev_ts, prev_tid)) => {
                let gap = ts.saturating_sub(prev_ts);
                if tid != prev_tid {
                    !is_track_active(prev_tid) || gap >= time_gap_samples
                } else {
                    seq >= prev_seq + word_gap || gap >= time_gap_samples
                }
            }
        };
        if counts {
            counted.push(i);
            last_counted = Some((seq, ts, tid));
        }
    }
    counted
}

/// The incremental counterpart to `message_distinct_indices`, for
/// `RepetitionGate` (Codex review, PR #133 round 6). Classifies exactly
/// ONE new occurrence -- decided once, right now -- and that verdict is
/// then frozen forever in the entry pushed to `accepted`. Never re-run the
/// whole-history version of this decision against `accepted` later: doing
/// so would re-read `is_track_active` for a track_id whose liveness may
/// have changed since the pair was first (correctly) compared in real
/// time, retroactively promoting an already-settled historical pair --
/// e.g. two overlapping tracks A and B, B's occurrence correctly collapsed
/// into A's while A was still active, then A closes; a later recompute
/// would see A "inactive" and wrongly count B's already-decided
/// occurrence as a second message from what was really one transmission.
///
/// Returns `(message_distinct, anchor_ts)`: `anchor_ts` identifies which
/// entry's `sample_ts` this occurrence's message is represented by -- its
/// own, if `message_distinct` is true, or (transitively, through any
/// chain of `false` entries) whichever `true` entry it ultimately defers
/// to. `promote_orphaned_leader` uses this to tell "my anchor is still
/// present, so I correctly stay collapsed" from "my anchor aged out, so I
/// need to be promoted in its place" (Codex review, PR #133 round 9 P2) --
/// see that function's own doc.
///
/// Own-track anchor first, THEN own-track last touch, THEN last-counted
/// overall (Codex review, PR #133 rounds 8-9): three tiers, each a
/// fallback for the last.
///
/// 1. This track_id's own most recent MESSAGE-DISTINCT occurrence (its
///    "anchor"), if it has one. Word_seq/time-gap collapsing must be
///    measured from the anchor specifically, not from whatever this
///    track's immediately preceding raw touch happened to be (round 9
///    P1): a station repeating "DE `<CALL>`" at an ordinary cadence
///    produces word_seqs 1, 3, 5, 7... -- comparing seq 5 against seq 3's
///    raw value (2 apart, collapses) instead of against seq 1 (the actual
///    anchor, 4 apart, distinct) chains every later repeat into the
///    first, permanently blocking the gate from ever completing.
/// 2. If this track has touched the entry before but never independently
///    started a message of its own (every prior touch deferred
///    elsewhere), compare against that most recent touch's raw values
///    using the same word_seq/time-gap rule, and inherit ITS anchor
///    (transitively) if not distinct (round 8): a still-active track B's
///    second word must recognize "I'm still the same message as my OWN
///    first word" without re-deriving whatever that first word itself
///    deferred to (a DIFFERENT, possibly since-closed track) -- avoids
///    re-querying that other track's liveness for an already-settled
///    relationship, which round 6 forbids.
/// 3. Same as tier 2, but sourced from `own_last_seen` instead of
///    `accepted` (Codex review, PR #133 round 10): a touch rejected as a
///    near-duplicate (SPEC's own near-simultaneous-track filter,
///    `MIN_OCCURRENCE_GAP_SECONDS`) never enters `accepted` at all, so a
///    track whose ENTIRE history so far was rejected has nothing tiers 1
///    or 2 can find -- even though `Validator` still remembers its most
///    recent touch (accepted or not) via `GateEntry::last_seen_by_track`,
///    now carrying the same `(seq, anchor_ts)` info. Without this tier, a
///    duplicate-spawn track B whose first copy was rejected (too close to
///    track A's accepted one) falls straight through to tier 4 on its
///    SECOND copy, comparing against A directly -- exactly as wrong as
///    round 8's bug, just one rejection away from it.
/// 4. Otherwise (no same-track history at all, or this occurrence is
///    genuinely distinct from all of the above): the entry's last
///    message-distinct occurrence overall, same/cross-track rule based on
///    its track_id -- a legitimate new real-time comparison, unaffected
///    by round 6's constraint since it's evaluated fresh, once, right now.
#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_new_occurrence(
    accepted: &[(u64, u64, u32, bool, u64)],
    own_last_seen: Option<(u64, u64, u64)>,
    seq: u64,
    ts: u64,
    tid: u32,
    time_gap_samples: u64,
    word_gap: u64,
    is_track_active: &impl Fn(u32) -> bool,
) -> (bool, u64) {
    // MAN-201: this track's newest touch, once it is a full message behind
    // this occurrence. A touch that deferred to another track's message
    // then says this word is a later message than that one, however long
    // the other track's identity stays active: a dead input's closed track
    // (the "conservatively active" no-survivor alias) would otherwise hold
    // every repeat here until the time gap.
    let own_last = accepted
        .iter()
        .rev()
        .find(|&&(_, _, t, ..)| t == tid)
        .map(|&(t_ts, t_seq, ..)| (t_ts, t_seq))
        .or(own_last_seen.map(|(t_ts, t_seq, _)| (t_ts, t_seq)));
    let past_own_touch = |prev_ts: u64| {
        own_last.is_some_and(|(t_ts, t_seq)| prev_ts <= t_ts && seq >= t_seq + word_gap)
    };
    let own_anchor = accepted
        .iter()
        .rev()
        .find(|&&(_, _, t, counted, _)| t == tid && counted);
    if let Some(&(a_ts, a_seq, _, _, _)) = own_anchor {
        let gap = ts.saturating_sub(a_ts);
        if seq < a_seq + word_gap && gap < time_gap_samples {
            return (false, a_ts);
        }
    } else if let Some(&(l_ts, l_seq, _, _, l_anchor)) =
        accepted.iter().rev().find(|&&(_, _, t, ..)| t == tid)
    {
        let gap = ts.saturating_sub(l_ts);
        if seq < l_seq + word_gap && gap < time_gap_samples {
            return (false, l_anchor);
        }
    } else if let Some((l_ts, l_seq, l_anchor)) = own_last_seen {
        let gap = ts.saturating_sub(l_ts);
        if seq < l_seq + word_gap && gap < time_gap_samples {
            return (false, l_anchor);
        }
    }

    let last_counted = accepted.iter().rev().find(|&&(.., counted, _)| counted);
    match last_counted {
        None => (true, ts),
        Some(&(prev_ts, prev_seq, prev_tid, _, _)) => {
            let gap = ts.saturating_sub(prev_ts);
            let distinct = if tid != prev_tid {
                !is_track_active(prev_tid) || gap >= time_gap_samples || past_own_touch(prev_ts)
            } else {
                seq >= prev_seq + word_gap || gap >= time_gap_samples
            };
            if distinct {
                (true, ts)
            } else {
                (false, prev_ts)
            }
        }
    }
}

/// After pruning, promotes an orphaned message's earliest surviving entry
/// to message-distinct (Codex review, PR #133 round 7). A `message_
/// distinct: false` entry's `anchor_ts` identifies which entry represents
/// its message -- if THAT entry has since aged out of the window via
/// `retain`, the message's own representative is gone, and the earliest
/// surviving entry that deferred to it must be promoted in its place, or
/// a station repeating at a cadence straddling the window boundary (its
/// first message's own representative ages out first) can never
/// re-establish a message of its own and stops being spotted even though
/// it never actually stopped repeating.
///
/// Checks each orphaned entry's OWN specific `anchor_ts`, not merely
/// "does some message-distinct entry exist anywhere" (Codex review, PR
/// #133 round 9 P2): a deferred out-of-order replay (`resolve_pending_
/// beacons` can push an older `sample_ts` after newer ones already
/// landed -- see `GateEntry::most_recent`'s doc) can leave a `false`
/// entry with the SMALLEST `sample_ts` in the vector even though its
/// actual dependency (a different, `true` entry with a LARGER `sample_ts`,
/// because it arrived first in push order) is still very much present --
/// promoting by "smallest timestamp, unconditionally" would count that
/// pair as two messages despite neither message-separation threshold
/// being cleared. Entries sharing the same now-missing `anchor_ts` are
/// promoted and re-pointed together, as one group, so the group stays
/// internally consistent for any future orphaning.
///
/// Unlike `message_distinct` itself, which must never be revisited using
/// a track's current liveness (Codex round 6), this is always safe to
/// redo: it depends only on whether an entry still EXISTS in the window
/// -- a monotonic, purely time-based fact for a given `now_ts` that never
/// flickers, not on any external mutable state like `is_track_active`.
pub(crate) fn promote_orphaned_leader(accepted: &mut [(u64, u64, u32, bool, u64)]) {
    let present: std::collections::BTreeSet<u64> = accepted.iter().map(|&(ts, ..)| ts).collect();
    let mut orphan_groups: std::collections::BTreeMap<u64, Vec<usize>> = Default::default();
    for (i, &(_, _, _, counted, anchor_ts)) in accepted.iter().enumerate() {
        if !counted && !present.contains(&anchor_ts) {
            orphan_groups.entry(anchor_ts).or_default().push(i);
        }
    }
    for indices in orphan_groups.into_values() {
        let leader_idx = indices
            .iter()
            .copied()
            .min_by_key(|&i| accepted[i].0)
            .expect("orphan_groups entries are always non-empty");
        let leader_ts = accepted[leader_idx].0;
        accepted[leader_idx].3 = true;
        accepted[leader_idx].4 = leader_ts;
        for i in indices {
            if i != leader_idx {
                accepted[i].4 = leader_ts;
            }
        }
    }
}

/// Width of a frequency bucket, in Hz (MAN-166). See `RepetitionGate`'s
/// doc for why bucketing exists at all, and `record`'s doc for why a
/// bucket alone isn't sufficient identity.
/// MAN-200 D2: whether two closed sample spans `(start, end)` share a
/// sample. A span runs from a word's first character's `sample_ts` to its
/// `WordBoundary`'s; two decodes of the same keying (a replay, a second
/// track on one signal) overlap, two separate utterances never do.
pub(crate) fn overlaps(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 <= b.1 && b.0 <= a.1
}

const FREQ_BUCKET_HZ: f64 = 100.0;

/// Furthest, in Hz, a decode may sit from a neighbor bucket's entry's
/// anchor frequency (`GateEntry::anchor_freq_hz`) and still join it as the
/// same signal (MAN-175). One PFB channel: a local copy of
/// `manta_dsp::channelizer::CHANNEL_SPACING_HZ` (SPEC §1.1), which this
/// crate doesn't depend on. It matches the track layer's own same-signal
/// rule -- `merge_converged` merges two live tracks only when their
/// channel centers are less than one channel apart -- so the gate never
/// joins, across a bucket boundary, two tracks the track layer keeps
/// apart. Bucket adjacency alone allowed up to ~200 Hz (e.g. 13,999,950.1
/// Hz and 14,000,149.9 Hz round to adjacent buckets 140000 and 140001).
pub const SAME_SIGNAL_MAX_HZ: f64 = 93.75;

/// Minimum gap, in seconds, between two *different tracks'* decodes for
/// the later one to count as a genuinely distinct occurrence rather than
/// a near-duplicate (Codex review, PR #152). Bucketing by frequency alone
/// (see `record`'s doc) can't tell a duplicate-spawn track decoding the
/// SAME over-the-air transmission as another track -- a known real
/// phenomenon (spectral splatter spawning more than one candidate for one
/// signal) that `merge_converged` doesn't always catch before both reach
/// a full decode -- from a genuine, later re-transmission. Two duplicate
/// tracks' `WordBoundary`s land within roughly one word's keying duration
/// of each other; a real re-transmission (the operator re-keying) is a
/// real pause later. 1.0s sits below any realistic contest CQ repeat
/// cadence while comfortably exceeding a single word's decode duration --
/// a reasoned choice, not yet measured against real data the way
/// `on_snr_db`/`CHAR_GAP_DITS` were. Only applies across *different*
/// track_ids: the same track decoding two words close together (a real
/// pattern -- a CQing station double-calling its own callsign
/// back-to-back within one transmission, e.g. "CQ K5ARH K5ARH K",
/// specifically so the transmission carries its own two confirmations)
/// is always genuine, since one continuous decode stream can't decode the
/// same instant twice.
pub(crate) const MIN_OCCURRENCE_GAP_SECONDS: f64 = 1.0;

/// Clamps well inside `i64`'s range so `record`'s `b - 1..=b + 1` neighbor
/// arithmetic can never overflow (Codex review, PR #152) -- a non-finite
/// or astronomically large `freq_hz` (e.g. a corrupted `center_freq_hz` in
/// a WAV sidecar, `crates/manta-input/src/lib.rs`) would otherwise let the
/// cast saturate to `i64::MAX`/`MIN`, and `b + 1`/`b - 1` on that panics in
/// debug builds or wraps in release. No real RF frequency comes anywhere
/// close to this bound.
const SAFE_BUCKET_BOUND: f64 = (i64::MAX / 2) as f64;

fn bucket(freq_hz: f64) -> i64 {
    if !freq_hz.is_finite() {
        return 0;
    }
    (freq_hz / FREQ_BUCKET_HZ)
        .clamp(-SAFE_BUCKET_BOUND, SAFE_BUCKET_BOUND)
        .round() as i64
}

struct GateEntry {
    /// `freq_hz` of this entry's latest touch by `sample_ts` (the one
    /// `most_recent` reports; on a tie, the later `record` call), accepted
    /// or rejected as a near-duplicate (MAN-175). A deferred Beacon replay
    /// (`Validator::resolve_pending_beacons`) older than that touch moves
    /// neither this anchor nor the entry's map key (Codex review, PR
    /// #255), just as it can't rewind `most_recent` or
    /// `last_seen_by_track`. Every touch that does move the anchor also
    /// moves the key to its own `bucket(freq_hz)`, so
    /// `bucket(anchor_freq_hz)` is always this entry's own bucket, and the
    /// anchor follows a drifting signal forward hop by hop the same way
    /// the key does. `record`'s neighbor search only joins this entry from
    /// an adjacent bucket when the new decode is within
    /// `SAME_SIGNAL_MAX_HZ` of it.
    anchor_freq_hz: f64,
    /// `(sample_ts, word_seq, track_id, message_distinct, anchor_ts)` of
    /// every *accepted* (distinct, non-near-duplicate) occurrence. The
    /// returned repetition count is not simply this vec's length:
    /// MAN-100 Scenario 2 requires accepted occurrences to also be
    /// message-distinct, since SPEC's own default payload template
    /// repeats a callsign back-to-back within one transmission and both
    /// utterances land here as separate *accepted* occurrences (they're
    /// minutes, not `MIN_OCCURRENCE_GAP_SECONDS`, apart) despite being one
    /// message's worth of evidence.
    ///
    /// `message_distinct` is decided ONCE, by `classify_new_occurrence`,
    /// at the moment this occurrence is pushed -- and never revisited
    /// afterward (Codex review, PR #133 round 6): earlier revisions
    /// recomputed this flag fresh across the WHOLE vector on every
    /// `record` call, which let a track's liveness changing later (e.g.
    /// closing) retroactively flip an already-settled historical pair's
    /// verdict, manufacturing a false confirmation from what both times
    /// was really one transmission. See `classify_new_occurrence`'s doc.
    ///
    /// `anchor_ts` (round 9) identifies which entry's `sample_ts`
    /// represents this occurrence's message: its own, if
    /// `message_distinct`, or (transitively) whichever `true` entry it
    /// ultimately defers to. `promote_orphaned_leader` uses it to tell a
    /// genuinely orphaned entry (its specific anchor aged out) from one
    /// whose anchor is merely a different, still-present entry.
    accepted: Vec<(u64, u64, u32, bool, u64)>,
    /// Every track_id that has touched this entry -- accepted *or*
    /// rejected as a near-duplicate -- with `(sample_ts, word_seq,
    /// anchor_ts)` of its most recent touch (Codex review, PR #152 round
    /// 6; extended with word_seq/anchor_ts in PR #133 round 10). Without
    /// the base map, a track whose first decode was rejected as a
    /// near-duplicate of a *different* track's could never establish its
    /// own identity here, so its own later, genuinely distinct repeat
    /// would keep being compared against the other track's timestamp
    /// instead of recognizing itself. Without the word_seq/anchor_ts
    /// extension, a track whose ENTIRE history so far was rejected (never
    /// once entering `accepted`) leaves `classify_new_occurrence`'s
    /// same-track tiers with nothing to find, so its next (accepted)
    /// touch falls through to comparing against a DIFFERENT track's
    /// current liveness instead of correctly inheriting whatever it was
    /// rejected as a duplicate of -- see `classify_new_occurrence`'s tier
    /// 3 doc.
    last_seen_by_track: BTreeMap<u32, (u64, u64, u64)>,
    /// MAN-200 D2/D3: `(start, end, anchor_ts)` of every touch made through
    /// `RepetitionGate::record_span`, counted or not, pruned with
    /// `accepted` (`end >= cutoff`). A new touch whose span overlaps one of
    /// these decodes the same samples, so it is never another repetition.
    /// Checked within this one (bucket, callsign) entry only: two stations
    /// keying at once on one channel are different calls, both real.
    spans: Vec<(u64, u64, u64)>,
}

impl GateEntry {
    fn new(anchor_freq_hz: f64) -> Self {
        Self {
            anchor_freq_hz,
            accepted: Vec::new(),
            last_seen_by_track: BTreeMap::new(),
            spans: Vec::new(),
        }
    }

    /// Most recent activity of any kind (accepted or merely seen),
    /// `None` if this entry has nothing at all -- used to pick the
    /// *freshest* eligible neighbor bucket in `record` (Codex review, PR
    /// #152) rather than always the lowest-numbered one, which could
    /// otherwise select a not-yet-swept but effectively-expired entry
    /// (sweeps are throttled to a periodic interval, not run on every
    /// call) ahead of a genuinely fresher one a different neighbor bucket
    /// away.
    ///
    /// Uses `accepted`'s actual maximum, not `.last()` (Codex review, PR
    /// #152, round 13): `Validator::resolve_pending_beacons` can replay a
    /// deferred candidate's older `sample_ts` well after a newer one
    /// already landed on the same entry (a long-lived track's Beacon
    /// candidate is only judged at track close, which can happen long
    /// after other, more recent activity already touched this entry
    /// through the ordinary path) -- `accepted` is not guaranteed to stay
    /// in timestamp order, so `.last()` (the most-recently-*pushed*
    /// element) can be older than the true latest occurrence, wrongly
    /// reporting this entry as stale and letting `record`'s expired-home
    /// check delete still-live repetition credit.
    fn most_recent(&self) -> Option<u64> {
        self.accepted
            .iter()
            .map(|&(ts, ..)| ts)
            .max()
            .into_iter()
            .chain(self.last_seen_by_track.values().map(|&(ts, _, _)| ts))
            .max()
    }
}

/// One occurrence the gate holds for a call within its window
/// (`RepetitionGate::record_traced`, MAN-207). Only the `message_distinct`
/// ones count toward the call's repetitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateOccurrence {
    pub track_id: u32,
    pub word_seq: u64,
    pub sample_ts: u64,
    pub message_distinct: bool,
}

pub struct RepetitionGate {
    window_samples: u64,
    min_occurrence_gap_samples: u64,
    /// MAN-100 remediation C2: `MIN_MESSAGE_TIME_GAP_SECONDS` in samples.
    time_gap_samples: u64,
    /// MAN-609: `RepetitionCount::word_gap`.
    word_gap: u64,
    /// Keyed by a frequency bucket (not `track_id`, MAN-166): a real
    /// signal's `track_id` changes every time its track closes and
    /// reopens (e.g. `CloseReason::HangExpired`'s 5s silence timer), so
    /// keying repetition memory by `track_id` defeated this gate's own
    /// 90s window the instant a track churned, regardless of whether the
    /// same callsign was still genuinely repeating. A frequency bucket
    /// survives that churn.
    seen: BTreeMap<(i64, String), GateEntry>,
    /// Cumulative count of `record()` calls, for life. MAN-19 round 3:
    /// the only direct evidence that this gate's state was ever touched
    /// at all -- a soak whose decoding regressed to metadata-only output
    /// (TrackMeta/SpeedUpdate, no CharDecoded ever reaching a candidate
    /// word) could still open/close tracks and pass every other
    /// workload-activity check while never calling `record`, leaving
    /// `sweep`'s half of the leak fix completely unexercised.
    records_total: u64,
    /// MAN-118: what every `record()` call returned, as non-cumulative
    /// counts over `REPETITION_BUCKETS` (`le`-inclusive, last slot the
    /// overflow), plus their sum. See `repetition_counts`.
    repetitions: RepetitionCounts,
    /// MAN-208: refinements whose source occurrence was no longer held by
    /// its entry (expired, swept, or never counted under that call). A
    /// lost source touch makes `move_occurrence` an idempotent no-op, and
    /// each one is counted here rather than silently dropped
    /// (ARCHITECTURE §8: no silent loss).
    lost_moves: u64,
}

/// MAN-208: where a refined candidate's repetition support stands after a
/// refinement, read without recording anything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SupportSnapshot {
    /// The message-distinct occurrences still inside the window -- the
    /// count a fresh `record` of this call would return.
    pub counted: Vec<GateOccurrence>,
    /// Every accepted occurrence still inside the window, counted or not.
    pub accepted: Vec<GateOccurrence>,
}

/// MAN-118: upper bounds of the `manta_candidate_repetitions` histogram's
/// buckets, over the counts `RepetitionGate::record` returns. A candidate
/// needs 2, 3 or 5 to spot by its pattern tier; each has its own bucket.
pub const REPETITION_BUCKETS: [u32; 10] = [1, 2, 3, 4, 5, 6, 8, 10, 15, 20];

/// MAN-118: cumulative distribution of `RepetitionGate::record`'s return
/// values. `bucket_counts` is non-cumulative, one slot per
/// `REPETITION_BUCKETS` bound (`le`-inclusive) plus a final overflow slot;
/// `sum` adds every returned value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepetitionCounts {
    pub bucket_counts: [u64; REPETITION_BUCKETS.len() + 1],
    pub sum: u64,
}

impl RepetitionCounts {
    fn observe(&mut self, reps: usize) {
        let idx = REPETITION_BUCKETS
            .iter()
            .position(|&bound| reps <= bound as usize)
            .unwrap_or(REPETITION_BUCKETS.len());
        self.bucket_counts[idx] += 1;
        self.sum += reps as u64;
    }
}

impl RepetitionGate {
    pub fn new(fs: f64) -> Self {
        Self {
            window_samples: (WINDOW_SECONDS * fs) as u64,
            min_occurrence_gap_samples: (MIN_OCCURRENCE_GAP_SECONDS * fs) as u64,
            time_gap_samples: (MIN_MESSAGE_TIME_GAP_SECONDS * fs) as u64,
            word_gap: MIN_MESSAGE_WORD_GAP,
            seen: BTreeMap::new(),
            records_total: 0,
            repetitions: RepetitionCounts::default(),
            lost_moves: 0,
        }
    }

    /// MAN-609: count copies per `count`.
    pub fn with_repetition_count(mut self, count: RepetitionCount) -> Self {
        self.word_gap = count.word_gap();
        self
    }

    /// Records one decode of `callsign` by `track_id` at `freq_hz` at
    /// `sample_ts`, originating from the track's `word_seq`-numbered
    /// `Word` (MAN-100 Scenario 2). Returns the number of
    /// *message*-distinct decodes within the trailing window (including
    /// this one) -- two accepted occurrences fewer than
    /// `MIN_MESSAGE_WORD_GAP` words apart *and* less than
    /// `MIN_MESSAGE_TIME_GAP_SECONDS` apart in sample_ts count as one,
    /// since SPEC's own default payload template repeats a callsign
    /// back-to-back within a single transmission.
    ///
    /// A single `bucket(freq_hz)` lookup isn't sufficient identity on its
    /// own: two decodes of the same real signal can round to *different*
    /// buckets if the centroid happens to drift across a bucket boundary
    /// between them (Codex review, PR #152 -- e.g. 14,000,049 Hz then
    /// 14,000,051 Hz round to buckets 140000 and 140001 despite being 2 Hz
    /// apart). So a new decode whose own home bucket has never been
    /// touched checks both neighbors for an existing entry under the same
    /// callsign, and *moves* (renames) that one in if found, rather than
    /// always keying strictly by its own freshly-computed bucket -- this
    /// keeps a drifting signal's anchor following it forward across
    /// successive hops, each individually within the +-1 tolerance, so a
    /// later hop's own neighbor search can still find it. A deferred
    /// replay older than the found entry's latest touch joins that entry
    /// where it is instead (MAN-175, Codex review PR #255): moving it
    /// would drag the key back to where the signal used to be. Bucket
    /// adjacency is necessary but not sufficient (MAN-175): a neighbor's
    /// entry is only joined when this decode lies within
    /// `SAME_SIGNAL_MAX_HZ` (one channel) of that entry's
    /// `anchor_freq_hz`. Adjacent buckets alone span up to ~200 Hz --
    /// 13,999,950.1 Hz and 14,000,149.9 Hz round to buckets 140000 and
    /// 140001 -- which is two distinct real signals, not one drifting
    /// one. The home bucket itself is not distance-checked: its entry's
    /// anchor is always in the same bucket, so already under 100 Hz away.
    /// Two signals 93.75-100 Hz apart that share one bucket can therefore
    /// still share an entry; closing that would need more than one entry
    /// per bucket, and is out of MAN-175's scope. But a home
    /// bucket that already HAS an entry always uses that entry directly,
    /// never a neighbor's, however fresh (Codex review, PR #152, round 9):
    /// two adjacent buckets can each independently hold a genuinely
    /// distinct real signal's own history, and letting a fresher neighbor
    /// outrank an already-established home identity could import that
    /// DIFFERENT signal's history into this one -- worse, chaining that
    /// across successive calls could transitively combine two entries
    /// that were never actually the same signal. A neighbor is only ever
    /// moved into an empty home, never merged into one that already holds
    /// its own history.
    ///
    /// That widened net cuts the other way too (same review): two
    /// genuinely different, simultaneous tracks decoding the same real
    /// transmission (a known duplicate-candidate phenomenon
    /// `merge_converged` doesn't always catch in time) could land in the
    /// same bucket -- the exact one, not just a neighbor -- and both
    /// credit the same entry within milliseconds of each other. `track_id`
    /// is what actually distinguishes that from a real pattern (a CQing
    /// station double-calling its own callsign back-to-back within one
    /// transmission): see `MIN_OCCURRENCE_GAP_SECONDS`'s doc. A track's
    /// own first decode, even if rejected as a near-duplicate of a
    /// different track's, must not block that same track's own later,
    /// genuinely distinct repeat -- but that exemption only applies when
    /// the track's own *previous* touch was itself recent (Codex review,
    /// PR #152, round 8: bare historical presence, no matter how old,
    /// must not grant a blanket bypass -- a long-lived duplicate-spawn
    /// track touching this entry once, long ago, and then touching it
    /// again right next to a DIFFERENT track's brand-new decode must
    /// still be checked against that other track's near-simultaneous
    /// activity, or an old rejected identity can manufacture a second
    /// confirmation for what both times was really the same one
    /// over-the-air occurrence).
    ///
    /// A non-finite `freq_hz` (NaN/±infinity -- should never happen from
    /// the real DSP pipeline, but a defensive guard, Codex review PR
    /// #152) is rejected outright: no entry is touched, and this returns
    /// 0 (below every tier requirement, so it can never itself satisfy the repetition
    /// gate). Silently mapping it to some fallback bucket instead would
    /// risk cross-contaminating repetition credit with whatever a real
    /// signal happens to already occupy there -- bucket 0 in particular
    /// is already a live sentinel elsewhere in this codebase for "unknown
    /// center frequency" (`WavIqSource`'s missing-sidecar default).
    ///
    /// MAN-118: every returned value, including that 0, is also counted
    /// into `repetition_counts`.
    pub fn record(
        &mut self,
        track_id: u32,
        freq_hz: f64,
        callsign: &str,
        sample_ts: u64,
        word_seq: u64,
        is_track_active: impl Fn(u32) -> bool,
    ) -> usize {
        let (reps, _) = self.record_inner(
            track_id,
            freq_hz,
            callsign,
            sample_ts,
            None,
            word_seq,
            is_track_active,
        );
        self.repetitions.observe(reps);
        reps
    }

    /// `record` for a decode whose sample span `(start, end)` is known
    /// (MAN-200 D2): `end` is its `WordBoundary` `sample_ts`. A span that
    /// overlaps a span this entry already holds is the same samples
    /// decoded again (a replay, a second track on one signal): it is not
    /// counted, even a whole message later in word numbers, and its
    /// track's watermark takes the overlapped touch's anchor under the
    /// never-regress rule. Overlap is checked within one entry only (D3).
    pub fn record_span(
        &mut self,
        track_id: u32,
        freq_hz: f64,
        callsign: &str,
        span: (u64, u64),
        word_seq: u64,
        is_track_active: impl Fn(u32) -> bool,
    ) -> usize {
        let span = (span.0.min(span.1), span.1);
        let (reps, _) = self.record_inner(
            track_id,
            freq_hz,
            callsign,
            span.1,
            Some(span.0),
            word_seq,
            is_track_active,
        );
        self.repetitions.observe(reps);
        reps
    }

    /// `record`, plus the occurrences the entry holds after it, counted or
    /// not (MAN-207's evidence links). Same effects as `record`; the
    /// occurrences are read after the update.
    pub fn record_traced(
        &mut self,
        track_id: u32,
        freq_hz: f64,
        callsign: &str,
        sample_ts: u64,
        word_seq: u64,
        is_track_active: impl Fn(u32) -> bool,
    ) -> (usize, Vec<GateOccurrence>) {
        self.record_traced_inner(
            track_id,
            freq_hz,
            callsign,
            sample_ts,
            None,
            word_seq,
            is_track_active,
        )
    }

    /// `record_span`, plus the occurrences the entry holds after it, as
    /// `record_traced` reads them (MAN-200 with MAN-207). Same effects as
    /// `record_span`.
    pub fn record_span_traced(
        &mut self,
        track_id: u32,
        freq_hz: f64,
        callsign: &str,
        span: (u64, u64),
        word_seq: u64,
        is_track_active: impl Fn(u32) -> bool,
    ) -> (usize, Vec<GateOccurrence>) {
        let span = (span.0.min(span.1), span.1);
        self.record_traced_inner(
            track_id,
            freq_hz,
            callsign,
            span.1,
            Some(span.0),
            word_seq,
            is_track_active,
        )
    }

    /// `record_traced` and `record_span_traced`'s shared body.
    #[allow(clippy::too_many_arguments)]
    fn record_traced_inner(
        &mut self,
        track_id: u32,
        freq_hz: f64,
        callsign: &str,
        sample_ts: u64,
        span_start: Option<u64>,
        word_seq: u64,
        is_track_active: impl Fn(u32) -> bool,
    ) -> (usize, Vec<GateOccurrence>) {
        let (reps, key) = self.record_inner(
            track_id,
            freq_hz,
            callsign,
            sample_ts,
            span_start,
            word_seq,
            is_track_active,
        );
        self.repetitions.observe(reps);
        let counted = key
            .and_then(|key| self.seen.get(&key))
            .map(|entry| {
                entry
                    .accepted
                    .iter()
                    .map(
                        |&(sample_ts, word_seq, track_id, message_distinct, _)| GateOccurrence {
                            track_id,
                            word_seq,
                            sample_ts,
                            message_distinct,
                        },
                    )
                    .collect()
            })
            .unwrap_or_default();
        (reps, counted)
    }

    /// `record`'s body; split out so its several early returns all pass
    /// through `record`'s MAN-118 counting.
    #[allow(clippy::too_many_arguments)]
    fn record_inner(
        &mut self,
        track_id: u32,
        freq_hz: f64,
        callsign: &str,
        sample_ts: u64,
        span_start: Option<u64>,
        word_seq: u64,
        is_track_active: impl Fn(u32) -> bool,
    ) -> (usize, Option<(i64, String)>) {
        self.records_total += 1;
        if !freq_hz.is_finite() {
            return (0, None);
        }
        let b = bucket(freq_hz);
        let home_key = (b, callsign.to_string());
        let cutoff = sample_ts.saturating_sub(self.window_samples);
        // Codex review, PR #152, round 10: a home entry that's aged past
        // the trailing window but hasn't been swept yet (sweeps are
        // throttled, not run on every call) must not block a genuinely
        // fresh neighbor -- discard it before the "prefer home" rule
        // below gets a chance to pin a decode to dead history.
        if let Some(existing) = self.seen.get(&home_key) {
            let home_expired = existing.most_recent().is_none_or(|ts| ts < cutoff);
            if home_expired {
                self.seen.remove(&home_key);
            }
        }
        // Codex review, PR #152, round 9: this call's own home bucket, if
        // it already has an entry, is ALWAYS used directly -- never
        // superseded by a neighbor, however fresh. Two adjacent buckets
        // can each independently hold a genuinely distinct real signal's
        // own history; letting a fresher neighbor outrank an already-
        // established home identity (round 7/8's behavior) could import
        // that DIFFERENT signal's history into this one, and worse,
        // chaining that across successive calls could transitively merge
        // two entries that were never actually the same signal at all.
        // Neighbor search is strictly a fallback for when home has NEVER
        // been touched (or was just discarded as expired above) -- the
        // genuine boundary-drift case -- and even then it only ever
        // *moves* (renames) a neighbor's entry into an empty home, never
        // merges two already-populated entries together.
        let mut entry_key = home_key;
        if !self.seen.contains_key(&entry_key) {
            // Among both neighbors, join whichever existing entry is
            // *freshest* (see `GateEntry::most_recent`), not just the
            // lowest-numbered one that happens to still exist -- sweeps
            // are throttled, so a stale-but-not-yet-swept neighbor must
            // not be preferred over a genuinely fresher one. Only a
            // neighbor whose anchor is within one channel of this decode
            // is eligible (MAN-175): an adjacent bucket alone can be up
            // to ~200 Hz away, i.e. a different real signal. Filtering
            // here, before the freshest pick, gates the move below too.
            let matched = (b - 1..=b + 1)
                .filter(|&candidate| candidate != b)
                .map(|candidate| (candidate, callsign.to_string()))
                .filter_map(|k| {
                    let neighbor = self.seen.get(&k)?;
                    if (freq_hz - neighbor.anchor_freq_hz).abs() >= SAME_SIGNAL_MAX_HZ {
                        return None;
                    }
                    let ts = neighbor.most_recent()?;
                    Some((k, ts))
                })
                .max_by_key(|(_, ts)| *ts);
            if let Some((found_key, found_latest)) = matched {
                // MAN-175 (Codex review, PR #255): a deferred replay older
                // than the neighbor's latest touch joins it in place. The
                // key stays with that latest touch, as the anchor does
                // below.
                if sample_ts >= found_latest {
                    let moved = self.seen.remove(&found_key).unwrap();
                    self.seen.insert(entry_key.clone(), moved);
                } else {
                    entry_key = found_key;
                }
            }
        }
        let entry = self
            .seen
            .entry(entry_key.clone())
            .or_insert_with(|| GateEntry::new(freq_hz));
        // MAN-175: the anchor follows this call only when it is the
        // entry's latest touch (Codex review, PR #255) -- see
        // `GateEntry::anchor_freq_hz`. Read before this call updates the
        // entry below.
        if entry.most_recent().is_none_or(|latest| sample_ts >= latest) {
            entry.anchor_freq_hz = freq_hz;
        }
        // MAN-200 D2: the same samples decoded again count once.
        let span = span_start.map(|start| (start, sample_ts));
        if let Some(span) = span {
            let overlapped = entry
                .spans
                .iter()
                .find(|&&(s, e, _)| overlaps((s, e), span))
                .map(|&(.., anchor)| anchor);
            if let Some(anchor_ts) = overlapped {
                entry
                    .last_seen_by_track
                    .entry(track_id)
                    .and_modify(|existing| {
                        if sample_ts >= existing.0 {
                            *existing = (sample_ts, word_seq, anchor_ts);
                        }
                    })
                    .or_insert((sample_ts, word_seq, anchor_ts));
                entry.spans.push((span.0, span.1, anchor_ts));
                entry.accepted.retain(|&(ts, ..)| ts >= cutoff);
                entry
                    .last_seen_by_track
                    .retain(|_, &mut (ts, _, _)| ts >= cutoff);
                entry.spans.retain(|&(_, e, _)| e >= cutoff);
                promote_orphaned_leader(&mut entry.accepted);
                let reps = entry
                    .accepted
                    .iter()
                    .filter(|&&(_, _, _, counted, _)| counted)
                    .count();
                return (reps, Some(entry_key));
            }
        }
        // Codex review, PR #152, round 8: a track's own previous touch
        // only exempts a NEW touch from the cross-track near-duplicate
        // check when that previous touch is itself recent -- a genuine
        // rapid double-call, per this gate's own documented intent ("well
        // under a second apart"). Bare historical presence in
        // `last_seen_by_track`, no matter how old, must NOT grant a
        // blanket bypass: a long-lived duplicate-spawn track that touched
        // this entry once, long ago, and then touches it again right next
        // to a DIFFERENT track's brand-new decode must still be checked
        // against that other track's near-simultaneous activity -- an old
        // rejected identity must not be able to manufacture a second
        // confirmation for what both times was really the same one
        // over-the-air occurrence.
        let is_rapid_own_repeat =
            entry
                .last_seen_by_track
                .get(&track_id)
                .is_some_and(|&(last, _, _)| {
                    sample_ts.saturating_sub(last) < self.min_occurrence_gap_samples
                });
        // Codex review, PR #152, round 10: the cross-track gap check
        // compares against the entry's MOST RECENT activity overall
        // (`GateEntry::most_recent` -- accepted or merely seen), not just
        // the last *accepted* timestamp. With three or more duplicate
        // tracks staggered just under the gap threshold from each other
        // (A accepted at 0, B rejected at 0.9s, C at 1.1s), comparing only
        // against A's accepted timestamp lets C clear the gap (1.1s) even
        // though C is only 0.2s after B's rejected touch -- still very
        // likely the same over-the-air occurrence. Using the latest touch
        // from ANY track keeps the exclusion window extending as long as
        // near-duplicate touches keep arriving, closing that gap.
        let is_distinct_occurrence = if is_rapid_own_repeat {
            true
        } else {
            match entry.most_recent() {
                Some(last) => sample_ts.saturating_sub(last) >= self.min_occurrence_gap_samples,
                None => true,
            }
        };
        // MAN-100 Scenario 2 (remediation C2, extended for cross-track
        // pairs, Codex review PR #133 round 6): classified ONCE, right
        // now -- see `classify_new_occurrence`'s doc for why this must
        // never be re-derived later using a track's then-current
        // (possibly since-changed) liveness. Computed regardless of
        // `is_distinct_occurrence` (round 10): even a touch about to be
        // REJECTED as a near-duplicate still needs its own anchor_ts
        // recorded into `last_seen_by_track` below, so a LATER touch by
        // this same track -- if its own entire history so far was
        // rejected -- has something to inherit from (tier 3) instead of
        // falling through to a different track's current liveness. Reads
        // `entry.last_seen_by_track` BEFORE this call's own update just
        // below, so it sees this track's PRIOR state, not itself.
        let own_last_seen = entry.last_seen_by_track.get(&track_id).copied();
        let (message_distinct, anchor_ts) = classify_new_occurrence(
            &entry.accepted,
            own_last_seen,
            word_seq,
            sample_ts,
            track_id,
            self.time_gap_samples,
            self.word_gap,
            &is_track_active,
        );
        // Codex review, PR #152, round 13: never regress a track's own
        // watermark. `Validator::resolve_pending_beacons` can call
        // `record` with an older, deferred `sample_ts` well after a newer
        // one already landed for the same track_id on this entry --
        // overwriting unconditionally would move that track's own
        // last-seen time backward, corrupting `is_rapid_own_repeat`'s
        // read on any later call.
        entry
            .last_seen_by_track
            .entry(track_id)
            .and_modify(|existing| {
                if sample_ts >= existing.0 {
                    *existing = (sample_ts, word_seq, anchor_ts);
                }
            })
            .or_insert((sample_ts, word_seq, anchor_ts));
        if is_distinct_occurrence {
            entry
                .accepted
                .push((sample_ts, word_seq, track_id, message_distinct, anchor_ts));
        }
        if let Some(span) = span {
            entry.spans.push((span.0, span.1, anchor_ts));
        }
        entry.spans.retain(|&(_, e, _)| e >= cutoff);
        entry.accepted.retain(|&(ts, ..)| ts >= cutoff);
        entry
            .last_seen_by_track
            .retain(|_, &mut (ts, _, _)| ts >= cutoff);
        promote_orphaned_leader(&mut entry.accepted);
        // Tally the frozen per-occurrence verdicts still inside the
        // window -- never re-derive them (see `accepted`'s own doc).
        let reps = entry
            .accepted
            .iter()
            .filter(|&&(_, _, _, counted, _)| counted)
            .count();
        // MAN-207: the entry key, for `record_traced` to read it back.
        (reps, Some(entry_key))
    }

    /// See `records_total`'s doc.
    pub fn records_total(&self) -> u64 {
        self.records_total
    }

    /// MAN-118: the distribution of every `record()` return value so far.
    pub fn repetition_counts(&self) -> RepetitionCounts {
        self.repetitions
    }

    /// Count of distinct (frequency bucket, callsign) entries currently
    /// held, for tests and future observability (ARCHITECTURE §8) -- the
    /// direct way to confirm `sweep` is actually keeping this bounded
    /// under sustained real-world churn, as opposed to `records_total`
    /// (which only ever grows).
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// See `len`.
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// Prunes every entry down to its timestamps within the trailing 90s
    /// window as of `now_ts`, dropping any entry left empty. MAN-166:
    /// this is the gate's *only* forgetting mechanism -- purely
    /// time-based, matching the 90s window's own intent, rather than tied
    /// to a track's ephemeral lifecycle (that was the MAN-19 fix's bug:
    /// forgetting on every `TrackClosed` discarded genuinely-live
    /// repetition memory the instant a real signal's track churned).
    /// Still bounds memory the way MAN-19 needed: without a periodic
    /// sweep, an entry whose bucket+callsign is never recorded again
    /// would sit in `seen` forever, since `record`'s own `retain` only
    /// prunes an entry's timestamps when that same key is recorded again.
    /// Call periodically -- `Validator::ingest` calls this once per
    /// `TrackClosed`, which fires often enough under real track churn to
    /// keep `seen` bounded without needing a dedicated timer.
    pub fn sweep(&mut self, now_ts: u64) {
        let cutoff = now_ts.saturating_sub(self.window_samples);
        self.seen.retain(|_, entry| {
            entry.accepted.retain(|&(ts, ..)| ts >= cutoff);
            entry
                .last_seen_by_track
                .retain(|_, &mut (ts, _, _)| ts >= cutoff);
            entry.spans.retain(|&(_, e, _)| e >= cutoff);
            promote_orphaned_leader(&mut entry.accepted);
            !entry.accepted.is_empty() || !entry.last_seen_by_track.is_empty()
        });
    }

    /// MAN-208: moves one counted occurrence of `from` -- the touch whose
    /// span is exactly `span` on `track_id` -- to `to`'s entry, keeping the
    /// same bucket and anchor frequency so the support stays on the same
    /// signal. A refinement is a re-decode of the SAME samples
    /// (`ObservationLog::revise`'s "a re-decode adds no repetition"
    /// contract): the occurrence's repetition support MOVES to the refined
    /// call, it is never duplicated, and the losing call loses it.
    ///
    /// The destination is reconciled first, exactly as `record_span`
    /// reconciles a fresh decode (Codex review, PR #520): if `to`'s entry
    /// already holds the same samples (two overlapping tracks decoding one
    /// RF occurrence as different calls) or another touch of the same
    /// message (adjacent words of one message that initially read
    /// differently), the destination already counts that evidence under
    /// its own verdicts, and the moved occurrence joins as accepted,
    /// UNCOUNTED evidence of theirs -- never as a second counted touch.
    /// `message_distinct` verdicts already frozen in the destination are
    /// never revisited (the rule in `accepted`'s doc); only the moved
    /// touch is classified, once, against what the destination holds now.
    ///
    /// Returns whether the source touch was still retained; a lost source
    /// touch (expired, swept, or never counted under `from`) is an
    /// idempotent no-op counted in `lost_moves`, never an invented count.
    pub fn move_occurrence(
        &mut self,
        from: &str,
        to: &str,
        track_id: u32,
        span: (u64, u64),
        is_track_active: impl Fn(u32) -> bool,
    ) -> bool {
        let span = (span.0.min(span.1), span.1);
        // Find the entry holding this occurrence: a `from` entry whose
        // `spans` list holds exactly this span (the span is the occurrence's
        // identity under MAN-200 D2) and whose `accepted` list still holds
        // the touch. BTreeMap order makes the search deterministic.
        let mut source_key = None;
        let mut touch = None;
        for (key, entry) in self.seen.iter() {
            if key.1 != from
                || !entry
                    .spans
                    .iter()
                    .any(|&(s, e, _)| s == span.0 && e == span.1)
            {
                continue;
            }
            if let Some(found) = entry
                .accepted
                .iter()
                .copied()
                .find(|&(ts, _, tid, _, _)| tid == track_id && ts == span.1)
            {
                source_key = Some(key.clone());
                touch = Some(found);
                break;
            }
        }
        let (Some(key), Some(found)) = (source_key, touch) else {
            self.lost_moves += 1;
            return false;
        };
        let (anchor_freq_hz, anchor_ts) = {
            let entry = self.seen.get(&key).expect("key just found");
            (entry.anchor_freq_hz, found.4)
        };
        {
            let entry = self.seen.get_mut(&key).expect("key just found");
            entry.accepted.retain(|&t| t != found);
            entry
                .spans
                .retain(|&(s, e, _)| !(s == span.0 && e == span.1));
        }
        let dest_key = (key.0, to.to_string());
        let dest = self
            .seen
            .entry(dest_key)
            .or_insert_with(|| GateEntry::new(anchor_freq_hz));
        // MAN-200 D2, at the destination: a span overlapping one this
        // entry already holds is the same samples decoded again -- not
        // another repetition, and not a new accepted occurrence (the
        // same treatment `record_span` gives a re-decode).
        if let Some(overlapped) = dest
            .spans
            .iter()
            .find(|&&(s, e, _)| overlaps((s, e), span))
            .map(|&(.., anchor)| anchor)
        {
            dest.last_seen_by_track
                .entry(track_id)
                .and_modify(|existing| {
                    if found.0 >= existing.0 {
                        *existing = (found.0, found.1, overlapped);
                    }
                })
                .or_insert((found.0, found.1, overlapped));
            dest.spans.push((span.0, span.1, overlapped));
            return true;
        }
        // Shared-message reconciliation: `classify_new_occurrence`'s
        // same-track and cross-track message rules, made symmetric -- a
        // moved touch is usually EARLIER than the destination's existing
        // touches (a refinement revisits an older span), and whether two
        // touches are one message does not depend on arrival order.
        let shares_a_message = |o: &(u64, u64, u32, bool, u64)| {
            if o.2 == track_id {
                found.1.abs_diff(o.1) < self.word_gap
                    && found.0.abs_diff(o.0) < self.time_gap_samples
            } else {
                is_track_active(o.2) && found.0.abs_diff(o.0) < self.time_gap_samples
            }
        };
        let (counted, anchor_ts) = match dest.accepted.iter().find(|o| shares_a_message(o)) {
            // The destination already counts this message (its
            // representative may itself be a deferred touch; `o.4`
            // chains to it): the moved occurrence joins as accepted,
            // uncounted evidence of the same message.
            Some(o) => (false, o.4),
            // Nothing at the destination shares this occurrence's
            // evidence: the touch's own frozen verdict moves with it.
            None => (found.3, anchor_ts),
        };
        dest.last_seen_by_track
            .entry(track_id)
            .and_modify(|existing| {
                if found.0 >= existing.0 {
                    *existing = (found.0, found.1, anchor_ts);
                }
            })
            .or_insert((found.0, found.1, anchor_ts));
        dest.accepted
            .push((found.0, found.1, track_id, counted, anchor_ts));
        dest.spans.push((span.0, span.1, anchor_ts));
        true
    }

    /// MAN-208: the occurrences `callsign`'s entry holds at `freq_hz`,
    /// pruned to the window ending at `now_ts`, without recording
    /// anything. Entry selection mirrors `record`'s (home bucket first,
    /// then the freshest adjacent-bucket neighbor within one channel), so
    /// the snapshot reads the entry a fresh decode would have joined.
    pub fn support_snapshot(
        &self,
        freq_hz: f64,
        callsign: &str,
        now_ts: u64,
    ) -> Option<SupportSnapshot> {
        if !freq_hz.is_finite() {
            return None;
        }
        let cutoff = now_ts.saturating_sub(self.window_samples);
        let b = bucket(freq_hz);
        let home_key = (b, callsign.to_string());
        let mut entry = self.seen.get(&home_key);
        if entry.is_none() {
            let matched = (b - 1..=b + 1)
                .filter(|&candidate| candidate != b)
                .map(|candidate| (candidate, callsign.to_string()))
                .filter_map(|k| {
                    let neighbor = self.seen.get(&k)?;
                    if (freq_hz - neighbor.anchor_freq_hz).abs() >= SAME_SIGNAL_MAX_HZ {
                        return None;
                    }
                    neighbor.most_recent().map(|ts| (k, ts))
                })
                .max_by_key(|(_, ts)| *ts);
            entry = matched.and_then(|(k, _)| self.seen.get(&k));
        }
        entry.map(|e| SupportSnapshot {
            counted: e
                .accepted
                .iter()
                .filter(|&&(ts, ..)| ts >= cutoff)
                .filter(|&&(_, _, _, distinct, _)| distinct)
                .map(|&(sample_ts, word_seq, track_id, _, _)| GateOccurrence {
                    track_id,
                    word_seq,
                    sample_ts,
                    message_distinct: true,
                })
                .collect(),
            accepted: e
                .accepted
                .iter()
                .filter(|&&(ts, ..)| ts >= cutoff)
                .map(
                    |&(sample_ts, word_seq, track_id, message_distinct, _)| GateOccurrence {
                        track_id,
                        word_seq,
                        sample_ts,
                        message_distinct,
                    },
                )
                .collect(),
        })
    }

    /// See `lost_moves`' doc.
    pub fn lost_moves(&self) -> u64 {
        self.lost_moves
    }

    /// MAN-208: the total number of message-distinct occurrences held
    /// across every entry -- the conservation quantity a refinement must
    /// preserve (moves support, never adds it). A move onto a
    /// destination that already counts the same samples or message
    /// removes that duplicate rather than preserving both (see
    /// `move_occurrence`). Entries are pruned lazily, so this counts
    /// what the entries currently hold, exactly as a fresh `record` on
    /// each would see.
    pub fn counted_total(&self) -> usize {
        self.seen
            .values()
            .map(|e| {
                e.accepted
                    .iter()
                    .filter(|&&(_, _, _, counted, _)| counted)
                    .count()
            })
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 96_000.0;

    /// Every test below that doesn't care whether some OTHER track_id is
    /// still "active" (either it's single-track throughout, or the
    /// cross-track pair it exercises is already decided by something else,
    /// e.g. the near-duplicate-time rejection) passes this.
    fn always_active(_: u32) -> bool {
        true
    }

    /// MAN-207: the traced record names the occurrences it holds.
    #[test]
    fn record_traced_returns_the_counted_occurrences() {
        let mut gate = RepetitionGate::new(FS);
        let (first, _) = gate.record_traced(1, 7_080_000.0, "K5ARH", 0, 2, always_active);
        assert_eq!(first, 1);
        let (reps, counted) =
            gate.record_traced(1, 7_080_000.0, "K5ARH", 300_000, 9, always_active);
        assert_eq!(reps, 2);
        assert_eq!(
            counted,
            vec![
                GateOccurrence {
                    track_id: 1,
                    word_seq: 2,
                    sample_ts: 0,
                    message_distinct: true,
                },
                GateOccurrence {
                    track_id: 1,
                    word_seq: 9,
                    sample_ts: 300_000,
                    message_distinct: true,
                },
            ]
        );
    }

    /// MAN-207: tracing changes nothing the gate decides or counts.
    #[test]
    fn record_traced_has_the_same_effects_as_record() {
        let calls: [(u32, f64, &str, u64, u64); 6] = [
            (1, 7_080_000.0, "K5ARH", 0, 0),
            (1, 7_080_000.0, "K5ARH", 1_000, 1),
            (2, 7_080_010.0, "K5ARH", 300_000, 0),
            (1, 7_080_000.0, "K5ARH", 600_000, 4),
            (3, 14_020_000.0, "W1AW", 0, 0),
            (4, f64::NAN, "N0CALL", 0, 0),
        ];
        let mut plain = RepetitionGate::new(FS);
        let mut traced = RepetitionGate::new(FS);
        for (t, f, c, ts, seq) in calls {
            let a = plain.record(t, f, c, ts, seq, always_active);
            let (b, counted) = traced.record_traced(t, f, c, ts, seq, always_active);
            assert_eq!(a, b);
            assert_eq!(counted.iter().filter(|o| o.message_distinct).count(), b);
        }
        assert_eq!(plain.records_total(), traced.records_total());
        assert_eq!(plain.repetition_counts(), traced.repetition_counts());
        assert_eq!(plain.len(), traced.len());
    }

    /// MAN-200 with MAN-207: tracing a span-aware record changes nothing it
    /// decides, including an overlapping replay counted once.
    #[test]
    fn record_span_traced_has_the_same_effects_as_record_span() {
        let calls = [
            (1, 7_080_000.0, "W1AW", (100, 400), 0),
            (1, 7_080_000.0, "W1AW", (150, 420), 9),
            (2, 7_080_010.0, "W1AW", (300_000, 300_400), 0),
            (3, 14_020_000.0, "K5ARH", (0, 50), 0),
            (4, f64::NAN, "N0CALL", (0, 50), 0),
        ];
        let mut plain = RepetitionGate::new(FS);
        let mut traced = RepetitionGate::new(FS);
        let mut reps = Vec::new();
        for (t, f, c, span, seq) in calls {
            let a = plain.record_span(t, f, c, span, seq, always_active);
            let (b, counted) = traced.record_span_traced(t, f, c, span, seq, always_active);
            assert_eq!(a, b);
            assert_eq!(counted.iter().filter(|o| o.message_distinct).count(), b);
            reps.push(b);
        }
        // [150, 420] overlaps [100, 400]: the same samples, still one.
        assert_eq!(reps[..2], [1, 1]);
        assert_eq!(plain.records_total(), traced.records_total());
        assert_eq!(plain.repetition_counts(), traced.repetition_counts());
        assert_eq!(plain.len(), traced.len());
    }

    #[test]
    fn an_overlapping_replay_on_one_track_counts_once() {
        // MAN-200 ticket scenario 2: [100, 400] then [150, 420], a whole
        // message later in word numbers. `record` returns 1 then 2.
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "W1AW", (100, 400), 1, always_active),
            1
        );
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "W1AW", (150, 420), 4, always_active),
            1
        );
    }

    #[test]
    fn an_overlapping_decode_by_a_closed_tracks_successor_counts_once() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "W1AW", (100, 400), 1, |_| false),
            1
        );
        assert_eq!(
            gate.record_span(2, 14_000_000.0, "W1AW", (150, 420), 1, |_| false),
            1
        );
    }

    #[test]
    fn separate_spans_still_count_as_separate_messages() {
        let mut gate = RepetitionGate::new(FS);
        gate.record_span(1, 14_000_000.0, "W1AW", (100, 400), 1, always_active);
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "W1AW", (500, 800), 4, always_active),
            2
        );
    }

    #[test]
    fn spans_sharing_one_sample_count_once() {
        // MAN-614: spans are closed, so two spans that share exactly one
        // boundary sample are the same samples decoded again, even under
        // `every_copy`. `split_word` keeps its pieces off this case
        // whenever the word spans at least one sample per character.
        let mut gate = RepetitionGate::new(FS).with_repetition_count(RepetitionCount::EveryCopy);
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "IO0A", (1000, 1400), 1, always_active),
            1
        );
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "IO0A", (1400, 1800), 2, always_active),
            1
        );
    }

    #[test]
    fn a_replay_of_disjoint_pieces_still_counts_once() {
        // MAN-614: two disjoint pieces of one fused word count as two
        // copies; a replay of the first, exact or shifted, adds nothing.
        let mut gate = RepetitionGate::new(FS).with_repetition_count(RepetitionCount::EveryCopy);
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "IO0A", (1000, 1399), 1, always_active),
            1
        );
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "IO0A", (1400, 1799), 2, always_active),
            2
        );
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "IO0A", (1000, 1399), 3, always_active),
            2,
            "an exact replay of the first piece"
        );
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "IO0A", (1040, 1439), 4, always_active),
            2,
            "a shifted replay of the first piece"
        );
    }

    #[test]
    fn a_duplicate_does_not_move_its_tracks_anchor_backwards() {
        // A replay of an older span after a newer message keeps the
        // track's watermark at the newer message: a third message still
        // needs its own word gap from it.
        let mut gate = RepetitionGate::new(FS);
        gate.record_span(1, 14_000_000.0, "W1AW", (100, 400), 1, always_active);
        gate.record_span(1, 14_000_000.0, "W1AW", (500, 800), 4, always_active);
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "W1AW", (150, 420), 5, always_active),
            2
        );
        assert_eq!(
            gate.record_span(1, 14_000_000.0, "W1AW", (900, 1_200), 6, always_active),
            2,
            "seq 6 is one word past the counted seq 4's message"
        );
    }

    #[test]
    fn first_decode_counts_as_one() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(gate.record(1, 7_080_000.0, "K5ARH", 0, 0, always_active), 1);
    }

    /// MAN-118: every `record` result lands in its `le`-inclusive bucket,
    /// the non-finite-frequency 0 included, and the sum adds them all.
    #[test]
    fn repetition_counts_bucket_every_record_result() {
        let mut gate = RepetitionGate::new(FS);
        let returned = vec![
            gate.record(1, 7_080_000.0, "K5ARH", 0, 0, always_active),
            gate.record(1, 7_080_000.0, "K5ARH", 300_000, 10, always_active),
            gate.record(1, 7_080_000.0, "K5ARH", 600_000, 20, always_active),
            gate.record(2, 14_020_000.0, "W1AW", 0, 0, always_active),
            gate.record(3, f64::NAN, "N0CALL", 0, 0, always_active),
        ];
        assert_eq!(returned, vec![1, 2, 3, 1, 0]);

        let counts = gate.repetition_counts();
        let mut expected = [0u64; REPETITION_BUCKETS.len() + 1];
        expected[0] = 3; // le="1": the two first decodes and the NaN's 0
        expected[1] = 1; // le="2"
        expected[2] = 1; // le="3"
        assert_eq!(counts.bucket_counts, expected);
        assert_eq!(
            counts.bucket_counts.iter().sum::<u64>(),
            gate.records_total()
        );
        assert_eq!(counts.sum, returned.iter().sum::<usize>() as u64);
    }

    /// MAN-118: a count past every bound lands in the overflow slot.
    #[test]
    fn repetition_counts_overflow_past_the_last_bound() {
        let mut counts = RepetitionCounts::default();
        counts.observe(20);
        counts.observe(21);
        assert_eq!(counts.bucket_counts[REPETITION_BUCKETS.len() - 1], 1);
        assert_eq!(counts.bucket_counts[REPETITION_BUCKETS.len()], 1);
        assert_eq!(counts.sum, 41);
    }

    #[test]
    fn second_decode_within_window_counts_as_two() {
        let mut gate = RepetitionGate::new(FS);
        gate.record(1, 7_080_000.0, "K5ARH", 0, 0, always_active);
        assert_eq!(
            gate.record(1, 7_080_000.0, "K5ARH", 300_000, 10, always_active),
            2
        );
    }

    #[test]
    fn decode_outside_window_resets_the_count() {
        let mut gate = RepetitionGate::new(FS);
        gate.record(1, 7_080_000.0, "K5ARH", 0, 0, always_active);
        let window_samples = (WINDOW_SECONDS * FS) as u64;
        assert_eq!(
            gate.record(
                1,
                7_080_000.0,
                "K5ARH",
                window_samples + 1,
                10,
                always_active
            ),
            1
        );
    }

    #[test]
    fn different_frequencies_and_callsigns_are_independent() {
        let mut gate = RepetitionGate::new(FS);
        gate.record(1, 7_080_000.0, "K5ARH", 0, 0, always_active);
        // Far enough apart (>1 bucket width) to land outside neighbor matching.
        assert_eq!(gate.record(1, 7_081_000.0, "K5ARH", 0, 0, always_active), 1);
        assert_eq!(gate.record(1, 7_080_000.0, "W1AW", 0, 0, always_active), 1);
    }

    /// MAN-100 Scenario 2: two occurrences fewer than `MIN_MESSAGE_WORD_GAP`
    /// words apart -- e.g. the two adjacent utterances in one "CQ CQ DE
    /// <CALL> <CALL> K" transmission -- are one message's worth of
    /// evidence, not two.
    #[test]
    fn adjacent_words_are_one_message_not_two() {
        let mut gate = RepetitionGate::new(FS);
        gate.record(1, 7_080_000.0, "K5ARH", 0, 4, always_active);
        assert_eq!(
            gate.record(1, 7_080_000.0, "K5ARH", 10_000, 5, always_active),
            1,
            "seq 4 and 5 are one message"
        );
    }

    /// MAN-100 Scenario 2: the flip side -- occurrences at least
    /// `MIN_MESSAGE_WORD_GAP` words apart are genuinely separate messages
    /// and both count.
    #[test]
    fn words_three_apart_are_two_messages() {
        let mut gate = RepetitionGate::new(FS);
        gate.record(1, 7_080_000.0, "K5ARH", 0, 4, always_active);
        assert_eq!(
            gate.record(1, 7_080_000.0, "K5ARH", 100_000, 7, always_active),
            2
        );
    }

    /// MAN-100 remediation C2: a short "DE <CALL>" ID puts the callsign
    /// only 2 words apart even across genuinely separate transmissions --
    /// below `MIN_MESSAGE_WORD_GAP`. The time-based OR clears it instead:
    /// 80s of sample_ts is well past `MIN_MESSAGE_TIME_GAP_SECONDS`, so
    /// this must still count as two messages despite the short word gap.
    #[test]
    fn a_short_id_repeated_with_a_wide_time_gap_counts_as_two_messages() {
        let mut gate = RepetitionGate::new(FS);
        gate.record(1, 7_080_000.0, "K5ARH", 0, 4, always_active);
        let eighty_seconds_samples = (80.0 * FS) as u64;
        assert_eq!(
            gate.record(
                1,
                7_080_000.0,
                "K5ARH",
                eighty_seconds_samples,
                6,
                always_active
            ),
            2,
            "word gap is only 2, but 80s of sample_ts must still separate \
             two genuinely distinct transmissions of a short ID"
        );
    }

    /// The flip side of the above: a short word gap AND a short time gap
    /// together still mean one message -- the time-based OR must not fire
    /// spuriously on ordinary adjacent-word repeats.
    #[test]
    fn a_short_word_gap_and_a_short_time_gap_together_still_count_as_one_message() {
        let mut gate = RepetitionGate::new(FS);
        gate.record(1, 7_080_000.0, "K5ARH", 0, 4, always_active);
        assert_eq!(
            gate.record(1, 7_080_000.0, "K5ARH", 10_000, 5, always_active),
            1,
            "10 000 samples (~0.1s) is nowhere near \
             MIN_MESSAGE_TIME_GAP_SECONDS, so the word-gap rule alone \
             should decide, same as before this change"
        );
    }

    /// Codex review, PR #133 (P1, both rounds): a differing `track_id`
    /// alone must NOT be sufficient for message-distinctness -- what
    /// actually distinguishes a genuine track reopen from two duplicate-
    /// spawn tracks splitting one transmission is whether the PRIOR track
    /// has genuinely closed, not how much `sample_ts` separates them (round
    /// 2 found round 1's elapsed-time-only fix still insufficient: a real
    /// transmission's own two call utterances can legitimately be several
    /// seconds apart). Reproduces the exact failure mode: two duplicate-
    /// spawn tracks (A, B), BOTH still active, decoding one doubled-call
    /// transmission ("CQ CQ DE K5ARH K5ARH K") near-simultaneously. Track
    /// A's first copy is accepted; track B's own near-simultaneous first
    /// copy is rejected as a near-duplicate; track B's adjacent SECOND
    /// copy is then accepted anyway via its own rapid-own-repeat
    /// exemption, landing a second, different-track_id, still-close-in-
    /// time occurrence in `accepted`. Since track A is still active
    /// (`always_active`), this must not count as a second message.
    #[test]
    fn a_duplicate_spawn_tracks_second_copy_does_not_manufacture_a_second_message() {
        let mut gate = RepetitionGate::new(FS);
        // Track 1's first copy of the doubled call.
        assert_eq!(gate.record(1, 7_080_000.0, "K5ARH", 0, 1, always_active), 1);
        // Track 2 (duplicate spawn of the same over-the-air signal) decodes
        // its OWN first copy 0.3s later -- within MIN_OCCURRENCE_GAP_SECONDS
        // of track 1's touch, so rejected as a near-duplicate (still 1).
        assert_eq!(
            gate.record(2, 7_080_000.0, "K5ARH", 30_000, 1, always_active),
            1
        );
        // Track 2's adjacent second copy, 0.3s after ITS OWN first touch --
        // accepted via its own rapid-own-repeat exemption. Track 1 is
        // still active (this is the whole point of the duplicate-spawn
        // scenario: both tracks alive at once), so this must still read 1,
        // not 2.
        assert_eq!(
            gate.record(2, 7_080_000.0, "K5ARH", 60_000, 2, always_active),
            1,
            "track 2's own doubled utterance of the SAME transmission must \
             not manufacture a false second confirmation just because it \
             landed on a different track_id, while track 1 is still active"
        );
    }

    /// Codex review, PR #133 (P1, round 2): the deeper failure round 1's
    /// fix missed. Two duplicate-spawn tracks (A, B), BOTH still active the
    /// whole time, split the TWO call utterances of one doubled-call
    /// transmission between them -- A catches the first "K5ARH", B catches
    /// the second, ~3.4s later (a plausible real word-plus-gap duration at
    /// ordinary CW speed, comfortably past `MIN_OCCURRENCE_GAP_SECONDS` but
    /// nowhere near `MIN_MESSAGE_TIME_GAP_SECONDS`). A round-1 fix keyed
    /// purely on elapsed time would have counted this as 2 genuine
    /// messages; since track A never actually closes, it must still read 1.
    #[test]
    fn a_transmission_split_across_two_still_active_tracks_is_one_message() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(gate.record(1, 7_080_000.0, "K5ARH", 0, 1, always_active), 1);
        let three_point_four_seconds = (3.4 * FS) as u64;
        assert_eq!(
            gate.record(
                2,
                7_080_000.0,
                "K5ARH",
                three_point_four_seconds,
                1,
                always_active
            ),
            1,
            "track A is still active, so track B's copy of the SAME \
             transmission's second utterance must not manufacture a false \
             second confirmation just because several real seconds \
             separate the two words"
        );
    }

    /// Codex review, PR #133 (round 6): a message-distinctness verdict,
    /// once decided for a specific occurrence, must never be revisited
    /// later using a track's CURRENT (possibly since-changed) liveness.
    /// Track 1 (A) is open when track 2 (B) decodes the same callsign --
    /// B's occurrence is correctly collapsed into A's message while A is
    /// still active. A later, unrelated `record` call touching the SAME
    /// entry, after A has since closed, must not retroactively flip B's
    /// already-settled verdict -- inspected directly on the frozen
    /// `accepted` entries, not just the returned count (which, taken
    /// alone, can't distinguish "B correctly stayed collapsed" from "B was
    /// wrongly promoted but something else happened to net out the same
    /// total").
    #[test]
    fn a_settled_message_distinct_verdict_is_never_revisited_after_the_fact() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(gate.record(1, 7_080_000.0, "K5ARH", 0, 0, always_active), 1);
        let three_point_four_seconds = (3.4 * FS) as u64;
        assert_eq!(
            gate.record(
                2,
                7_080_000.0,
                "K5ARH",
                three_point_four_seconds,
                0,
                always_active
            ),
            1,
            "B's occurrence must collapse into A's message while A is active"
        );

        let key = (70_800i64, "K5ARH".to_string());
        let entry = gate.seen.get(&key).expect("entry must exist");
        assert_eq!(
            entry.accepted.len(),
            2,
            "both occurrences must be accepted (non-near-duplicate)"
        );
        assert!(
            entry.accepted[0].3,
            "A's occurrence must be message-distinct"
        );
        assert!(
            !entry.accepted[1].3,
            "B's occurrence must be collapsed, not message-distinct"
        );

        // A later `record` call touching the SAME entry, comfortably past
        // the near-duplicate gap, now reporting track 1 (A) as inactive --
        // simulating A having closed in the meantime. This must NOT
        // retroactively flip B's already-settled verdict.
        let ten_seconds = (10.0 * FS) as u64;
        gate.record(3, 7_080_000.0, "K5ARH", ten_seconds, 0, |tid| tid != 1);

        let entry = gate.seen.get(&key).expect("entry must exist");
        assert!(
            entry.accepted[0].3,
            "A's occurrence must still be message-distinct"
        );
        assert!(
            !entry.accepted[1].3,
            "B's already-settled verdict must never be revisited using A's \
             NOW-changed liveness"
        );
    }

    /// Codex review, PR #133 (round 7): a `message_distinct: false` entry
    /// defers to whatever entry preceded it -- if THAT entry ages out of
    /// the 90s window before the deferring one does, the survivor must be
    /// promoted to message-distinct, or a station repeating at a cadence
    /// straddling the window boundary (its first message's own
    /// representative ages out first) can never re-establish a message of
    /// its own and silently undercounts, even though it never stopped
    /// repeating. A doubled utterance at t=0/t=5s collapses to one message
    /// (t=0 the representative); a genuinely later message at t=91s (past
    /// the 90s window relative to t=0) must read as a real second
    /// confirmation once t=0 ages out, promoting t=5s in its place.
    #[test]
    fn an_orphaned_occurrence_is_promoted_when_its_anchor_ages_out_of_the_window() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(gate.record(1, 7_080_000.0, "K5ARH", 0, 0, always_active), 1);
        let five_seconds = (5.0 * FS) as u64;
        assert_eq!(
            gate.record(1, 7_080_000.0, "K5ARH", five_seconds, 1, always_active),
            1,
            "t=5s collapses into t=0's message (word_seq gap of only 1)"
        );

        let ninety_one_seconds = (91.0 * FS) as u64;
        assert_eq!(
            gate.record(
                1,
                7_080_000.0,
                "K5ARH",
                ninety_one_seconds,
                10,
                always_active
            ),
            2,
            "t=0 has aged out of the 90s window, so t=5s must be promoted \
             to its own message -- the station never actually stopped \
             repeating"
        );
    }

    /// Codex review, PR #133 (round 8): a still-active track's own second
    /// word must be judged against ITS OWN prior word, never against a
    /// DIFFERENT track's (possibly since-closed) entry. Track A (tid 1)
    /// decodes once, counted. Track B (tid 2) decodes the same callsign
    /// while A is still active -- correctly collapsed into A's message.
    /// A then closes, but B never does: B decodes its OWN second word
    /// (word_seq close to its own first, comfortably past the 1s
    /// near-duplicate gap so it's accepted) with a closure reporting A
    /// inactive. Before this fix, `classify_new_occurrence` skipped B's
    /// own uncounted first word and compared this new one against A
    /// instead, via the cross-track branch -- `!is_track_active(A)`
    /// counted it as distinct purely because A had closed, even though B
    /// itself never did and B's two words were really one message.
    #[test]
    fn a_still_active_tracks_own_second_word_is_judged_against_itself_not_a_closed_track() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(gate.record(1, 7_080_000.0, "K5ARH", 0, 0, always_active), 1);
        let three_point_four_seconds = (3.4 * FS) as u64;
        assert_eq!(
            gate.record(
                2,
                7_080_000.0,
                "K5ARH",
                three_point_four_seconds,
                0,
                always_active
            ),
            1,
            "B's first word collapses into A's message while A is active"
        );

        // B's OWN second word, 2s later (past the near-duplicate gap),
        // same track, word_seq close to B's own first -- with A now
        // reported inactive.
        let five_point_four_seconds = (5.4 * FS) as u64;
        assert_eq!(
            gate.record(
                2,
                7_080_000.0,
                "K5ARH",
                five_point_four_seconds,
                1,
                |tid| tid != 1
            ),
            1,
            "B's second word is the same message as B's own first word -- \
             A closing must not manufacture a false second confirmation \
             from what is still B's own single, still-active message"
        );
    }

    /// Codex review, PR #133 (round 10): a touch REJECTED as a near-
    /// duplicate never enters `accepted` at all, so a track whose ENTIRE
    /// history so far consists of rejected touches leaves both
    /// `classify_new_occurrence`'s same-track tiers (which only search
    /// `accepted`) empty -- even though `Validator` still remembers it via
    /// `last_seen_by_track`. Track A's first word is accepted; track B's
    /// near-simultaneous first word is rejected as a duplicate of A's
    /// (still recorded in `last_seen_by_track`, never in `accepted`). A
    /// then closes, but B never does: B decodes its OWN second word
    /// (close to its own rejected first, comfortably past the 1s near-
    /// duplicate gap so THIS one is accepted) with a closure reporting A
    /// inactive. Before this fix, B's second word had nothing same-track
    /// to compare against and fell through to comparing against A
    /// directly -- exactly round 8's bug, just one rejection away.
    #[test]
    fn a_rejected_touchs_history_still_anchors_the_tracks_own_later_word() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(gate.record(1, 7_080_000.0, "K5ARH", 0, 0, always_active), 1);

        // Track B's near-simultaneous first word -- rejected as a
        // near-duplicate of A's (well under the 1s gap), while A is
        // still active. Never enters `accepted`.
        let zero_point_three_seconds = (0.3 * FS) as u64;
        assert_eq!(
            gate.record(
                2,
                7_080_000.0,
                "K5ARH",
                zero_point_three_seconds,
                0,
                always_active
            ),
            1,
            "B's first word is rejected as a near-duplicate of A's"
        );

        // B's OWN second word, comfortably past the 1s near-duplicate gap
        // from B's own (rejected) first touch, word_seq close to it --
        // with A now reported inactive.
        let zero_point_nine_four_seconds = (0.94 * FS) as u64;
        assert_eq!(
            gate.record(
                2,
                7_080_000.0,
                "K5ARH",
                zero_point_nine_four_seconds,
                1,
                |tid| tid != 1
            ),
            1,
            "B's second word must still recognize it's the same message as \
             B's own (rejected) first word, inherited via last_seen_by_track \
             -- A closing must not manufacture a false second confirmation"
        );
    }

    /// Codex review, PR #133 (round 9, P1): word_seq/time-gap collapsing
    /// must be measured from a track's own last MESSAGE-DISTINCT
    /// occurrence (its anchor), never from whatever its immediately
    /// preceding raw touch happened to be. A short ID ("DE `<CALL>`")
    /// repeating on one track at an ordinary cadence produces word_seqs
    /// 1, 3, 5, 7... -- comparing seq 5 against seq 3's raw value (2
    /// apart, collapses) instead of against seq 1 (the real anchor, 4
    /// apart, distinct) chains every later repeat into the first message
    /// forever, permanently blocking the gate from ever completing again.
    #[test]
    fn same_track_collapsing_measures_from_the_anchor_not_the_immediate_predecessor() {
        let mut gate = RepetitionGate::new(FS);
        let twenty_seconds = (20.0 * FS) as u64;

        assert_eq!(gate.record(1, 7_080_000.0, "K5ARH", 0, 1, always_active), 1);
        assert_eq!(
            gate.record(1, 7_080_000.0, "K5ARH", twenty_seconds, 3, always_active),
            1,
            "seq 3 collapses into seq 1's message (gap of 2)"
        );
        assert_eq!(
            gate.record(
                1,
                7_080_000.0,
                "K5ARH",
                2 * twenty_seconds,
                5,
                always_active
            ),
            2,
            "seq 5 must be measured against seq 1 (the anchor, gap of 4, \
             distinct), not seq 3 (gap of only 2) -- otherwise this cadence \
             can never complete the repetition gate again"
        );
        assert_eq!(
            gate.record(
                1,
                7_080_000.0,
                "K5ARH",
                3 * twenty_seconds,
                7,
                always_active
            ),
            2,
            "seq 7 collapses into seq 5's message (gap of 2), same pattern \
             repeating"
        );
    }

    /// Codex review, PR #133 (round 9, P2): `promote_orphaned_leader` must
    /// check each orphaned entry's OWN specific anchor, not merely "does
    /// some message-distinct entry exist anywhere." A deferred out-of-
    /// order replay (`resolve_pending_beacons`) can push an OLDER
    /// `sample_ts` after a newer one already landed -- e.g. a deferred
    /// Beacon at t=0 arriving after the same call already recorded at
    /// t=20 -- so the entry with the SMALLEST timestamp is not always the
    /// chronologically-original one; here it's actually the one that
    /// deferred to the other. Promoting "smallest timestamp,
    /// unconditionally" would count this pair as two messages despite
    /// neither message-separation threshold being cleared.
    #[test]
    fn promotion_checks_each_orphans_own_anchor_not_just_smallest_timestamp() {
        let mut gate = RepetitionGate::new(FS);
        // t=20 arrives first (e.g. an ordinary decode).
        assert_eq!(
            gate.record(1, 7_080_000.0, "K5ARH", 20 * FS as u64, 5, always_active),
            1
        );
        // A deferred replay then pushes t=0, word_seq close to t=20's --
        // arrives SECOND in call order despite its smaller sample_ts.
        assert_eq!(
            gate.record(1, 7_080_000.0, "K5ARH", 0, 3, always_active),
            1,
            "t=0 defers to t=20 (word_seq gap of only 2) -- its dependency \
             (t=20) is still present, so nothing should be orphaned or \
             promoted just because t=0 happens to have the smaller \
             timestamp"
        );
    }

    /// A real signal's track closing and reopening under a new `track_id`
    /// (e.g. `CloseReason::HangExpired`) must not reset its repetition
    /// count -- that's the whole point of keying by frequency bucket
    /// instead of `track_id` (MAN-166). Two `record` calls for the same
    /// bucket+callsign under *different* track_ids (simulating the close
    /// and reopen -- track 1 reported no longer active), with a `sweep`
    /// between them (as `Validator::ingest` does on every `TrackClosed`),
    /// still accumulate to 2.
    #[test]
    fn sweep_between_two_records_does_not_reset_the_count() {
        let mut gate = RepetitionGate::new(FS);
        gate.record(1, 7_080_000.0, "K5ARH", 0, 0, always_active);
        gate.sweep(0);
        assert_eq!(
            gate.record(2, 7_080_000.0, "K5ARH", 300_000, 10, |tid| tid != 1),
            2
        );
    }

    /// `sweep` prunes only entries whose timestamps have fully aged out of
    /// the trailing 90s window as of `now_ts` -- a still-live entry must
    /// survive.
    #[test]
    fn sweep_prunes_only_entries_older_than_the_window() {
        let mut gate = RepetitionGate::new(FS);
        let window_samples = (WINDOW_SECONDS * FS) as u64;

        gate.record(1, 7_080_000.0, "K5ARH", 0, 0, always_active); // will age out, never refreshed
        gate.record(2, 7_090_000.0, "W1AW", 0, 0, always_active);
        // A genuine later occurrence (comfortably past both the
        // minimum-occurrence gap and, eventually, `now`'s cutoff) keeps
        // W1AW's entry alive.
        gate.record(
            2,
            7_090_000.0,
            "W1AW",
            window_samples + 1,
            10,
            always_active,
        );

        gate.sweep(window_samples * 2);

        assert_eq!(
            gate.len(),
            1,
            "K5ARH's only decode is older than the window and must have been pruned; W1AW's later occurrence must survive"
        );
    }

    /// Codex review, PR #152: two decodes of the same real signal 2 Hz
    /// apart (14,000,049 Hz then 14,000,051 Hz) round to *different*
    /// 100 Hz buckets (140000 vs 140001) despite being the same signal --
    /// the exact centroid-drift-across-a-boundary case this bucketing
    /// exists to tolerate. Both must still count toward the same
    /// repetition total (different track_ids, simulating the track that
    /// drifted closing -- reported inactive -- and reopening).
    #[test]
    fn a_decode_just_across_a_bucket_boundary_still_counts_toward_the_same_signal() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(
            gate.record(1, 14_000_049.0, "K5ARH", 0, 0, always_active),
            1
        );
        assert_eq!(
            gate.record(2, 14_000_051.0, "K5ARH", 300_000, 10, |tid| tid != 1),
            2
        );
    }

    /// MAN-175: two genuinely distinct signals 199.8 Hz apart -- more
    /// than two PFB channels -- whose frequencies happen to round into
    /// adjacent 100 Hz buckets (13,999,950.1 Hz -> 140000, 14,000,149.9
    /// Hz -> 140001) must never be credited as one repeating signal.
    /// Bucket adjacency alone used to move the first decode's entry into
    /// the second's home and count `reps == 2`, bypassing the repetition
    /// gate for what dense QRM can easily produce as two real tracks.
    #[test]
    fn two_distinct_signals_straddling_adjacent_buckets_are_never_one_signal() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(
            gate.record(1, 13_999_950.1, "K5ARH", 0, 0, always_active),
            1
        );
        assert_eq!(
            gate.record(2, 14_000_149.9, "K5ARH", 2 * FS as u64, 10, |tid| {
                tid != 1
            }),
            1,
            "a decode two channels away must not join the neighbor bucket's entry"
        );
        assert_eq!(
            gate.len(),
            2,
            "the first signal's entry must stay where it is, not be moved into the second's bucket"
        );
    }

    /// MAN-175: the same pair as above, but with track 1 still active and
    /// the second decode arriving after `MIN_MESSAGE_TIME_GAP_SECONDS` --
    /// the path where message-distinctness across tracks is decided by
    /// elapsed time rather than the prior track having closed. Still two
    /// signals, so still one occurrence each.
    #[test]
    fn a_distinct_signal_across_a_boundary_stays_separate_even_after_the_message_gap() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(
            gate.record(1, 13_999_950.1, "K5ARH", 0, 0, always_active),
            1
        );
        assert_eq!(
            gate.record(2, 14_000_149.9, "K5ARH", 61 * FS as u64, 10, always_active),
            1,
            "a decode two channels away must not join the neighbor bucket's entry"
        );
    }

    /// MAN-175: a neighbor bucket's entry is joined only when the new
    /// decode lies strictly within one channel (`SAME_SIGNAL_MAX_HZ`) of
    /// that entry's anchor frequency. 14,000,093 Hz and 14,000,094 Hz both
    /// round to bucket 140001, one bucket above the 14,000,000 Hz anchor;
    /// only the first is inside the 93.75 Hz bound.
    #[test]
    fn neighbor_matching_is_bounded_by_one_channel_of_the_anchor() {
        let mut inside = RepetitionGate::new(FS);
        inside.record(1, 14_000_000.0, "K5ARH", 0, 0, always_active);
        assert_eq!(
            inside.record(2, 14_000_093.0, "K5ARH", 300_000, 10, |tid| tid != 1),
            2,
            "93 Hz from the anchor is within one channel: same signal"
        );

        let mut outside = RepetitionGate::new(FS);
        outside.record(1, 14_000_000.0, "K5ARH", 0, 0, always_active);
        assert_eq!(
            outside.record(2, 14_000_094.0, "K5ARH", 300_000, 10, |tid| tid != 1),
            1,
            "94 Hz from the anchor is beyond one channel: a different signal"
        );
    }

    /// MAN-175 (Codex review, PR #255): `Validator::resolve_pending_beacons`
    /// can replay a deferred candidate whose `sample_ts` is older than the
    /// entry's latest touch. That replay must not rewind the entry's
    /// spatial identity (map key or anchor frequency), just as it can't
    /// rewind its time watermarks (`most_recent`, `last_seen_by_track`).
    /// A signal decoded at 14,000,100 Hz (t=10 s), replayed from
    /// 14,000,049 Hz (t=5 s), then decoded at 14,000,149 Hz (t=20 s) is
    /// 49 Hz from its latest position, so it is still one signal. When the
    /// replay moved the entry to its own bucket and anchor, that last
    /// decode was 100 Hz away and its count restarted at 1.
    #[test]
    fn an_older_deferred_replay_does_not_restart_a_drifting_signals_count() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(
            gate.record(2, 14_000_100.0, "K5ARH", 10 * FS as u64, 0, always_active),
            1
        );
        // The deferred replay: an older sample_ts, arriving last in call
        // order.
        gate.record(1, 14_000_049.0, "K5ARH", 5 * FS as u64, 0, always_active);
        assert_eq!(
            gate.record(3, 14_000_149.0, "K5ARH", 20 * FS as u64, 10, |tid| {
                tid != 2
            }),
            2,
            "49 Hz from the chronologically latest decode is the same signal"
        );
    }

    /// MAN-175 (Codex review, PR #255): the same older replay must not move
    /// the entry's map key back to the replay's bucket either. The key and
    /// the anchor both stay with the latest touch. Moved back to bucket
    /// 140000, the entry would take a decode at 13,999,960 Hz through the
    /// home-bucket path, which checks no distance, though that decode is
    /// 140 Hz from the signal's latest position.
    #[test]
    fn an_older_deferred_replay_does_not_move_the_entry_back_to_its_bucket() {
        let mut gate = RepetitionGate::new(FS);
        gate.record(2, 14_000_100.0, "K5ARH", 10 * FS as u64, 0, always_active);
        gate.record(1, 14_000_049.0, "K5ARH", 5 * FS as u64, 0, always_active);
        assert_eq!(gate.len(), 1, "the replay joins the existing entry");
        assert_eq!(
            gate.record(3, 13_999_960.0, "K5ARH", 20 * FS as u64, 10, |tid| {
                tid != 2
            }),
            1,
            "140 Hz from the chronologically latest decode is a different signal"
        );
    }

    /// MAN-175 (Codex review, PR #255): an older replay that lands in the
    /// entry's own bucket must not rewind its anchor either. The entry sits
    /// at 14,000,140 Hz (t=10 s) and the replay at 14,000,051 Hz (t=5 s),
    /// both in bucket 140001. A decode at 14,000,220 Hz (t=20 s, bucket
    /// 140002) is 80 Hz from the latest touch, so it joins as a neighbor.
    /// It would be 169 Hz from the rewound anchor and start a new entry.
    #[test]
    fn an_older_deferred_replay_does_not_rewind_the_entrys_anchor() {
        let mut gate = RepetitionGate::new(FS);
        gate.record(2, 14_000_140.0, "K5ARH", 10 * FS as u64, 0, always_active);
        gate.record(1, 14_000_051.0, "K5ARH", 5 * FS as u64, 0, always_active);
        assert_eq!(
            gate.record(3, 14_000_220.0, "K5ARH", 20 * FS as u64, 10, |tid| {
                tid != 2
            }),
            2,
            "80 Hz from the chronologically latest decode is the same signal"
        );
    }

    /// Codex review, PR #152 (both rounds): two genuinely *different*,
    /// simultaneous tracks decoding the same real over-the-air
    /// transmission (a known real phenomenon `merge_converged` doesn't
    /// always catch in time) must not both credit the same entry --
    /// whether they land in the exact same bucket or a neighbor one. A
    /// different track_id within `MIN_OCCURRENCE_GAP_SECONDS` of the
    /// entry's latest timestamp must not count as a distinct occurrence;
    /// a genuine later re-transmission still does.
    #[test]
    fn near_simultaneous_decodes_from_a_different_track_do_not_double_count() {
        let mut gate = RepetitionGate::new(FS);
        // Same exact bucket, different (duplicate-spawn) track, same instant.
        assert_eq!(
            gate.record(1, 14_000_000.0, "K5ARH", 0, 0, always_active),
            1
        );
        assert_eq!(
            gate.record(2, 14_000_000.0, "K5ARH", 1_000, 1, always_active),
            1
        );
        // Neighbor bucket, yet another track, still the same instant.
        assert_eq!(
            gate.record(3, 14_000_060.0, "K5ARH", 1_500, 2, always_active),
            1
        );
        // A real, later re-transmission on track 1's OWN track_id -- both
        // accepted occurrences share track_id 1, so message-distinctness
        // never crosses tracks here at all (tracks 2/3's touches were
        // rejected, not accepted); `always_active` is inert.
        assert_eq!(
            gate.record(1, 14_000_000.0, "K5ARH", 300_000, 10, always_active),
            2
        );
    }

    /// The minimum-gap check above must never apply *within* a single
    /// track: a real CQing station double-calling its own callsign
    /// back-to-back within one transmission ("CQ K5ARH K5ARH K", a
    /// deliberate real practice so the transmission carries its own two
    /// confirmations) decodes both instances on the same track, often
    /// well under a second apart, and must still count as two -- one
    /// continuous decode stream can't decode the same instant twice. Uses
    /// `word_seq`s >= `MIN_MESSAGE_WORD_GAP` apart (MAN-100) so this test
    /// isolates the near-duplicate-time mechanism it names, rather than
    /// colliding with the separate message-gap rule that would otherwise
    /// also collapse two genuinely adjacent words to one message.
    #[test]
    fn rapid_same_track_repeats_are_never_rejected_as_near_simultaneous() {
        let mut gate = RepetitionGate::new(FS);
        assert_eq!(
            gate.record(1, 14_000_000.0, "K5ARH", 0, 0, always_active),
            1
        );
        assert_eq!(
            gate.record(1, 14_000_000.0, "K5ARH", 500, 10, always_active),
            2
        );
    }

    /// Codex review, PR #152: a non-finite `freq_hz` (NaN/±infinity) must
    /// be rejected outright -- no entry touched, `records_total` still
    /// increments (it's a real call), but the returned count is always 0
    /// and `seen` stays empty. An astronomically large but *finite*
    /// `freq_hz` (e.g. `f64::MAX`, a corrupted sidecar `center_freq_hz`)
    /// must instead never panic or wrap via `bucket`'s `± 1` neighbor
    /// arithmetic -- it's clamped to a safe bucket and recorded normally.
    #[test]
    fn non_finite_and_extreme_frequencies_do_not_panic() {
        let mut gate = RepetitionGate::new(FS);
        for freq in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(gate.record(1, freq, "K5ARH", 0, 0, always_active), 0);
        }
        assert!(
            gate.is_empty(),
            "non-finite frequencies must never create an entry"
        );
        for freq in [f64::MAX, f64::MIN] {
            gate.record(1, freq, "K5ARH", 0, 0, always_active);
        }
    }

    /// Codex review, PR #152, round 7: among the home bucket and both
    /// neighbors, `record` must join whichever existing entry is
    /// *freshest*, not just the lowest-numbered bucket that happens to
    /// still exist. Bucket `b-1` holds an old entry; bucket `b+1` holds a
    /// more recent one. A naive "first matching neighbor" search would
    /// join `b-1` (it sorts first regardless of recency) instead of the
    /// entry a real drifting signal actually continued into.
    #[test]
    fn record_prefers_the_freshest_matching_neighbor_over_the_stale_one() {
        let mut gate = RepetitionGate::new(FS);

        // Bucket b-1 (14_999_940 Hz): an old decode.
        gate.record(1, 14_999_940.0, "K5ARH", 0, 0, always_active);
        // Bucket b+1 (15_000_060 Hz): a more recent decode, different track.
        // Both neighbors sit 60 Hz from the home decode below, inside one
        // channel of it (MAN-175), so both are eligible and only recency
        // decides.
        gate.record(2, 15_000_060.0, "K5ARH", 500_000, 0, always_active);

        // A new decode at the home bucket (15_000_000 Hz), on a track that
        // reports track 2 (the freshest neighbor's own toucher) as no
        // longer active -- a genuine later occurrence, not a duplicate
        // spawn -- must join the freshest neighbor (b+1) -- becoming its
        // second occurrence -- not the older, lowest-numbered one (b-1).
        assert_eq!(
            gate.record(3, 15_000_000.0, "K5ARH", 700_000, 10, |tid| tid != 2),
            2,
            "must join the freshest neighbor entry, not the stale lowest-numbered one"
        );
    }

    /// Codex review, PR #152, round 6: a track's own decode, even if its
    /// *first* appearance in an entry gets rejected as a near-duplicate of
    /// a *different* track's, must still be able to establish its own
    /// identity for a later, genuinely distinct repeat -- rejected
    /// occurrences must not be forgotten outright, or the rejected
    /// track's own next attempt gets compared against the wrong track's
    /// timestamp again and is wrongly rejected a second time.
    ///
    /// Track 1 reported inactive on the deciding call (Codex review, PR
    /// #133, round 2): message-distinctness across a `track_id` change now
    /// keys off whether the PRIOR track has genuinely closed, not elapsed
    /// time -- this test's own concern (track 2's rejected first attempt
    /// does not block its own later acceptance) is orthogonal to that, so
    /// track 1's liveness is set to whatever makes the return value
    /// defensible: closed, consistent with "track 2 decodes AGAIN" reading
    /// as a genuinely later, distinct signal rather than a duplicate spawn
    /// still racing track 1.
    #[test]
    fn a_tracks_own_repeat_counts_even_after_its_first_attempt_was_rejected() {
        let mut gate = RepetitionGate::new(FS);
        // Track 1 establishes the entry.
        assert_eq!(
            gate.record(1, 14_000_000.0, "K5ARH", 0, 0, always_active),
            1
        );
        // Track 2's near-simultaneous decode is correctly rejected as a
        // likely duplicate of track 1's. `always_active` is inert here --
        // this occurrence is rejected before message-distinctness is ever
        // evaluated.
        assert_eq!(
            gate.record(2, 14_000_000.0, "K5ARH", 500, 1, always_active),
            1
        );
        // Track 2 decodes AGAIN, shortly after its own (rejected) first
        // attempt -- this is track 2's own second word, not a duplicate
        // of anyone else, and must count as a second distinct occurrence.
        // Track 1 reported inactive: a genuine later signal, not a
        // duplicate spawn still racing it.
        assert_eq!(
            gate.record(2, 14_000_000.0, "K5ARH", 600, 10, |tid| tid != 1),
            2
        );
    }

    /// MAN-19's original concern (unbounded growth under sustained track
    /// churn) still holds with the new key: many distinct frequency
    /// buckets, each recorded once and then aged out, must not accumulate
    /// forever once swept.
    #[test]
    fn sustained_churn_stays_bounded_once_swept_past_the_window() {
        let mut gate = RepetitionGate::new(FS);
        let window_samples = (WINDOW_SECONDS * FS) as u64;
        // 1 kHz apart: far outside neighbor-bucket matching range, so each
        // gets its own entry.
        for i in 0..10_000i64 {
            gate.record(i as u32, i as f64 * 1000.0, "K5ARH", 0, 0, always_active);
        }
        gate.sweep(window_samples + 1);
        assert_eq!(
            gate.seen.len(),
            0,
            "seen must not accumulate one entry per historical bucket once swept past the window"
        );
    }

    /// Codex review, PR #152, round 8: a long-lived duplicate-spawn track
    /// that touched an entry once, long ago, and was rejected then, must
    /// NOT get a blanket "always distinct" pass on a much later touch just
    /// because it has *some* historical presence. Track A accepts at t=0;
    /// track B's near-simultaneous duplicate at t=0.5s is rejected. Both
    /// tracks stay alive (no sweep ever fully clears B's identity). Track
    /// A decodes again far later (a genuine new occurrence, correctly
    /// distinct). Track B then decodes again *immediately after* -- a
    /// fresh near-duplicate of A's new occurrence, not a continuation of
    /// B's own ancient first touch -- and must still be rejected by the
    /// cross-track gap check, not waved through because B "has touched
    /// this before."
    #[test]
    fn an_old_rejected_identity_does_not_exempt_a_fresh_near_duplicate() {
        let mut gate = RepetitionGate::new(FS);
        let one_second = FS as u64;

        assert_eq!(
            gate.record(1, 14_000_000.0, "K5ARH", 0, 0, always_active),
            1
        );
        // Track B's near-simultaneous duplicate of A's first decode is
        // correctly rejected -- but B's identity is now on record.
        // `always_active` is inert: this occurrence is rejected before
        // message-distinctness is evaluated.
        assert_eq!(
            gate.record(2, 14_000_000.0, "K5ARH", one_second / 2, 1, always_active),
            1
        );

        // Much later, but still inside the trailing 90s window: track A's
        // genuine second occurrence -- same track_id as the first, so
        // message-distinctness never crosses tracks here (B's touch was
        // never accepted); `always_active` is inert.
        let later = 89 * one_second;
        assert_eq!(
            gate.record(1, 14_000_000.0, "K5ARH", later, 10, always_active),
            2
        );

        // Immediately after: track B decodes again. This is near-
        // simultaneous with A's fresh occurrence above, not with B's own
        // ancient first touch (88+ seconds earlier) -- must be rejected
        // as a likely duplicate of A's just-accepted occurrence, not
        // waved through as "B's own repeat." Rejected before
        // message-distinctness runs, so `always_active` is inert.
        assert_eq!(
            gate.record(2, 14_000_000.0, "K5ARH", later + one_second / 20, 20, always_active),
            2,
            "an old rejected identity must not exempt a fresh near-duplicate of a DIFFERENT track's brand-new occurrence"
        );
    }

    /// Codex review, PR #152, round 8: a signal drifting across more than
    /// one bucket boundary over successive occurrences -- each individual
    /// hop within the +-1 neighbor tolerance and within one channel of the
    /// previous hop (MAN-175) -- must still be recognized
    /// as the same signal throughout. occurrence 1 lands in bucket b;
    /// occurrence 2 (a near-duplicate, rejected) lands in bucket b+1;
    /// occurrence 3 (a genuine later occurrence) lands in bucket b+2 --
    /// adjacent to occurrence 2's bucket, but two buckets from occurrence
    /// 1's original bucket. Without moving the entry's anchor forward on
    /// each join, occurrence 3's neighbor search (b+1..=b+3) would miss
    /// the entry entirely (still pinned at b) and wrongly start a fresh
    /// count of 1 instead of continuing to 2.
    #[test]
    fn record_follows_a_signal_that_drifts_across_multiple_bucket_boundaries() {
        let mut gate = RepetitionGate::new(FS);

        // Occurrence 1: bucket 140000 (14_000_000 Hz).
        assert_eq!(
            gate.record(1, 14_000_000.0, "K5ARH", 0, 0, always_active),
            1
        );
        // Occurrence 2: bucket 140001 (14_000_070 Hz, 70 Hz from the
        // anchor, inside one channel -- MAN-175) -- a near-simultaneous
        // duplicate from a different track, rejected, but it joins (and
        // should move the anchor to) bucket 140001.
        // `always_active` is inert: rejected before message-distinctness
        // runs.
        assert_eq!(
            gate.record(2, 14_000_070.0, "K5ARH", 100, 1, always_active),
            1
        );
        // Occurrence 3: bucket 140002 (14_000_155 Hz, 85 Hz from the
        // moved anchor but 155 Hz from the original one) -- adjacent to
        // bucket 140001, two away from the original bucket 140000. A
        // genuine later occurrence on a track that reports track 1 (the
        // only track that's actually been accepted so far) as no longer
        // active -- not a duplicate spawn still racing it.
        assert_eq!(
            gate.record(3, 14_000_155.0, "K5ARH", 300_000, 10, |tid| tid != 1),
            2,
            "must follow the anchor across successive adjacent bucket hops, not stay pinned to the original bucket"
        );
    }

    /// Codex review, PR #152, round 9: two entries at b-1 and b+1 each
    /// independently accumulate their OWN single occurrence (two
    /// genuinely distinct real signals, not one drifting one). A
    /// near-simultaneous rejected decode at the empty home bucket b moves
    /// b+1's entry in (a legitimate move, since b was empty). A SECOND
    /// near-simultaneous rejected decode at b-1 must NOT then import b's
    /// entry just because it's fresher -- b-1 already has its own
    /// established identity, and combining the two would silently union
    /// two unrelated signals' histories, manufacturing `reps == 2` when
    /// neither frequency ever produced two distinct occurrences.
    #[test]
    fn record_never_merges_two_independently_established_entries() {
        let mut gate = RepetitionGate::new(FS);

        // b-1 (13_999_900 Hz): a one-off decode, its own entry.
        assert_eq!(
            gate.record(1, 13_999_900.0, "K5ARH", 0, 0, always_active),
            1
        );
        // b+1 (14_000_050 Hz): a separate one-off decode, its own entry.
        assert_eq!(
            gate.record(2, 14_000_050.0, "K5ARH", 0, 0, always_active),
            1
        );
        // A near-simultaneous rejected decode at home bucket b (empty) --
        // legitimately moves the fresher neighbor (b+1) into b.
        // `always_active` is inert: rejected before message-distinctness
        // runs.
        assert_eq!(
            gate.record(3, 14_000_000.0, "K5ARH", 100, 5, always_active),
            1
        );
        // Another near-simultaneous rejected decode, this time at b-1 --
        // which already has its OWN entry. Must use that entry directly,
        // never importing b's (now more recently touched) entry. Rejected
        // (near-duplicate of track 1's own touch), so `always_active` is
        // inert.
        assert_eq!(
            gate.record(4, 13_999_900.0, "K5ARH", 150, 5, always_active),
            1,
            "must never combine two independently-established entries just because one neighbor is fresher"
        );
        assert_eq!(
            gate.len(),
            2,
            "b-1's and b's entries must remain two separate entries, not merged into one"
        );
    }

    /// Codex review, PR #152, round 10: a home entry that's aged past the
    /// trailing window but hasn't been swept yet must be discarded, not
    /// allowed to block a genuinely fresh neighbor -- otherwise round 9's
    /// "always prefer home" rule can pin a decode to dead history and
    /// suppress a valid spot.
    #[test]
    fn an_expired_home_does_not_block_a_fresh_neighbor() {
        let mut gate = RepetitionGate::new(FS);
        let window_samples = (WINDOW_SECONDS * FS) as u64;

        // Home bucket (140000): a stale entry, its only touch at t=0.
        let mut stale = GateEntry::new(14_000_000.0);
        stale.accepted.push((0, 0, 1, true, 0));
        stale.last_seen_by_track.insert(1, (0, 0, 0));
        gate.seen.insert((140000, "K5ARH".to_string()), stale);

        // Neighbor bucket b+1 (140001): a fresh entry, comfortably within
        // the window as of the decisive call below, anchored 60 Hz from
        // the decisive decode (inside one channel, MAN-175).
        let fresh_ts = window_samples - 200_000;
        let mut fresh = GateEntry::new(14_000_060.0);
        fresh.accepted.push((fresh_ts, 0, 2, true, fresh_ts));
        fresh.last_seen_by_track.insert(2, (fresh_ts, 0, fresh_ts));
        gate.seen.insert((140001, "K5ARH".to_string()), fresh);

        // A decode arrives at home (b) just past the window boundary
        // relative to the stale entry (t=0), but still well within the
        // window relative to the fresh neighbor -- on a track that
        // reports track 2 (the fresh neighbor's own toucher) as no longer
        // active, a genuine later occurrence rather than a duplicate spawn.
        let now = window_samples + 1;
        assert_eq!(
            gate.record(3, 14_000_000.0, "K5ARH", now, 10, |tid| tid != 2),
            2,
            "an expired home must be discarded, not block a fresh neighbor's history"
        );
    }

    /// Codex review, PR #152, round 10: with three or more duplicate
    /// tracks reporting one transmission, each staggered just under the
    /// minimum-occurrence gap from the PREVIOUS one but not from the
    /// first accepted occurrence, comparing only against the last
    /// *accepted* timestamp lets the later ones slip through. Track A
    /// accepted at 0s, track B rejected at 0.9s (a near-duplicate of A),
    /// track C at 1.1s -- 1.1s clears the 1.0s gap from A's accepted
    /// timestamp, but C is only 0.2s after B's rejected touch. Must
    /// compare against the entry's most recent activity overall, not just
    /// the last accepted occurrence.
    /// MAN-201: a track that deferred to another track's message is its own
    /// later message once it is a full message past that touch, even while
    /// the other track's identity stays active (a dead input's closed track).
    #[test]
    fn a_repeat_past_its_deferred_touch_counts_while_the_other_track_stays_active() {
        let mut g = RepetitionGate::new(FS);
        assert_eq!(g.record(2, 14_012_340.0, "K5ARH", 1_000, 3, |_| true), 1);
        assert_eq!(g.record(1, 14_012_340.0, "K5ARH", 1_000, 3, |_| true), 1);
        assert_eq!(g.record(1, 14_012_340.0, "K5ARH", 2_000, 4, |_| true), 1);
        assert_eq!(g.record(1, 14_012_340.0, "K5ARH", 9_000, 9, |_| true), 2);
    }

    #[test]
    fn near_duplicate_gap_is_measured_from_the_latest_touch_not_just_the_last_accepted() {
        let mut gate = RepetitionGate::new(FS);
        let one_second = FS as u64;

        assert_eq!(
            gate.record(1, 14_000_000.0, "K5ARH", 0, 0, always_active),
            1
        );
        assert_eq!(
            gate.record(
                2,
                14_000_000.0,
                "K5ARH",
                9 * one_second / 10,
                1,
                always_active
            ),
            1,
            "B is a near-duplicate of A, correctly rejected"
        );
        assert_eq!(
            gate.record(
                3,
                14_000_000.0,
                "K5ARH",
                11 * one_second / 10,
                2,
                always_active
            ),
            1,
            "C is only 0.2s after B's rejected touch -- still a likely duplicate of the same occurrence, must not clear the gap just because it's 1.1s past A's accepted timestamp"
        );
    }

    /// Codex review, PR #152, round 13: `Validator::resolve_pending_beacons`
    /// can call `record` with an older, deferred `sample_ts` for a track
    /// well after a newer touch from that same track already landed on
    /// this entry (a long-lived track's Beacon candidate is only judged at
    /// track close). `accepted` is not guaranteed to stay in timestamp
    /// order once that happens -- `most_recent()` must still find the true
    /// latest activity (via `.iter().max()`, not `.last()`), and the
    /// out-of-order replay must never regress the track's own watermark in
    /// `last_seen_by_track`. Without both fixes, a later genuinely-live
    /// touch at the same home bucket can be wrongly judged "expired" and
    /// discarded, destroying real, still-live repetition credit.
    #[test]
    fn an_out_of_order_deferred_replay_does_not_corrupt_the_entrys_recency() {
        let mut gate = RepetitionGate::new(FS);
        let window_samples = (WINDOW_SECONDS * FS) as u64;

        assert_eq!(
            gate.record(1, 14_000_000.0, "K5ARH", 8_000_000, 0, always_active),
            1
        );
        assert_eq!(
            gate.record(1, 14_000_000.0, "K5ARH", 8_100_000, 10, always_active),
            2
        );

        // The deferred replay: the SAME track's own much older pending
        // sample_ts, arriving last in call order (simulating
        // resolve_pending_beacons firing at track close). Its own
        // word_seq doesn't matter -- its sample_ts (500) is pruned by the
        // very next call's retain, before message-distinctness is ever
        // computed over it.
        gate.record(1, 14_000_000.0, "K5ARH", 500, 5, always_active);

        // A later, genuinely live touch on a track that reports track 1 as
        // no longer active -- a genuine later signal, not a duplicate
        // spawn. Relative to the old replayed timestamp (500) this looks
        // expired (comfortably past the window), but relative to the
        // entry's TRUE most recent activity (8,100,000) it's still well
        // within the window -- the entry must be recognized as live, not
        // discarded and restarted from 1.
        let now = 8_700_000;
        assert!(
            now - 500 >= window_samples,
            "sanity check: must look expired relative to the stale replayed timestamp"
        );
        assert!(
            now - 8_100_000 < window_samples,
            "sanity check: must still be genuinely live relative to the true latest activity"
        );
        assert_eq!(
            gate.record(4, 14_000_000.0, "K5ARH", now, 20, |tid| tid != 1),
            3,
            "an out-of-order deferred replay must not make a genuinely live entry look expired and discard its real history"
        );
    }

    /// MAN-208 remediation (Codex review, PR #520): two overlapping
    /// tracks decode the same RF occurrence as different calls, so each
    /// entry counts its own first occurrence. Moving one reading to the
    /// other must not leave the destination holding TWO counted touches
    /// for the same samples -- the entry's own "same samples is never
    /// another repetition" rule (`record_span`, MAN-200 D2) applies at
    /// the destination of a move exactly as it does to a fresh decode.
    #[test]
    fn moving_occurrence_support_onto_the_same_samples_never_counts_twice() {
        let mut gate = RepetitionGate::new(FS);
        // Both spans cover the same keying (a second track on one
        // signal), so they overlap -- but each reading sits in its own
        // (bucket, callsign) entry, where overlap is not checked (D3).
        assert_eq!(
            gate.record_span(
                1,
                7_080_000.0,
                "K3ABC",
                (1_000_000, 1_010_000),
                7,
                always_active
            ),
            1
        );
        assert_eq!(
            gate.record_span(
                2,
                7_080_000.0,
                "K3ABD",
                (1_000_200, 1_010_200),
                3,
                always_active
            ),
            1
        );
        assert_eq!(gate.counted_total(), 2);

        assert!(gate.move_occurrence("K3ABD", "K3ABC", 2, (1_000_200, 1_010_200), always_active));
        assert_eq!(
            gate.counted_total(),
            1,
            "one over-the-air occurrence counts once under the refined call"
        );
        let snapshot = gate
            .support_snapshot(7_080_000.0, "K3ABC", 1_010_200)
            .expect("K3ABC entry");
        assert_eq!(
            snapshot.counted.len(),
            1,
            "the same samples must not report two repetitions"
        );
    }

    /// MAN-208 remediation (Codex review, PR #520): adjacent words of one
    /// message that initially read as different calls each count their
    /// own entry's first occurrence. A refinement that unifies the
    /// readings must reconcile the shared message at the destination:
    /// one message of support, never two (`classify_new_occurrence`'s
    /// same-track rule, made symmetric for the earlier-arriving move).
    #[test]
    fn moving_occurrence_support_into_a_shared_message_never_counts_twice() {
        let mut gate = RepetitionGate::new(FS);
        // One transmission, the callsign keyed twice back-to-back: word 7
        // mis-read as K3ABC, adjacent word 8 read as K3ABD. Separate
        // keyings, so the spans do not overlap.
        assert_eq!(
            gate.record_span(
                1,
                7_080_000.0,
                "K3ABC",
                (1_000_000, 1_010_000),
                7,
                always_active
            ),
            1
        );
        assert_eq!(
            gate.record_span(
                1,
                7_080_000.0,
                "K3ABD",
                (1_010_200, 1_020_200),
                8,
                always_active
            ),
            1
        );
        assert_eq!(gate.counted_total(), 2);

        assert!(gate.move_occurrence("K3ABC", "K3ABD", 1, (1_000_000, 1_010_000), always_active));
        assert_eq!(
            gate.counted_total(),
            1,
            "one message of support, not one per reading"
        );
        let snapshot = gate
            .support_snapshot(7_080_000.0, "K3ABD", 1_020_200)
            .expect("K3ABD entry");
        assert_eq!(snapshot.counted.len(), 1);
        assert_eq!(
            snapshot.accepted.len(),
            2,
            "the moved occurrence stays as accepted evidence of the message"
        );
    }
}
