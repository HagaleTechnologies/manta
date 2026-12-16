//! MAN-100: per-track ledger of decoded, spottable-shaped words, and the
//! cross-candidate arbitration query built on it. ARCHITECTURE §6 step 4b.
//!
//! Purely subtractive: this structure can only ever *withhold* a spot the
//! rest of the pipeline would have emitted. It never enables one, so it
//! cannot create a false spot on its own -- deliberate, given that false
//! spots are what de-lists an RBN node.
//!
//! `sample_ts`-based, never wall clock (SPEC-decode-core.md §6 rule 2).
//! `BTreeMap`, never `HashMap` (rule 3) -- this state feeds directly into
//! whether a `Spot` is emitted, so its iteration order is output-affecting.

use crate::gate::{self, MIN_MESSAGE_TIME_GAP_SECONDS, WINDOW_SECONDS};
use crate::variant::{self, Relation};
use std::collections::BTreeMap;

/// One observed decode of a plausible-shaped word on a track.
struct Obs {
    word_seq: u64,
    /// MAN-200 D2: the word's first character's `sample_ts`; with
    /// `sample_ts` (its boundary) the decode's sample span.
    start_ts: u64,
    sample_ts: u64,
    /// Geometric mean of the word's per-character confidences (the same
    /// quantity `confidence::c_call` computes before its repetition
    /// factor) -- see `confidence::geo_mean`.
    geo_conf: f32,
}

/// How much evidence a candidate has accumulated on a track: message-
/// distinct repetitions (counted the same way as `RepetitionGate`, see
/// `gate::count_message_distinct`), and their summed per-occurrence
/// confidence, used only to break ties on `reps`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Support {
    pub reps: u32,
    pub conf_sum: f32,
}

impl Support {
    /// More message-distinct repetitions wins; equal reps fall back to
    /// summed per-occurrence confidence (the measured "W4KTNL 2 reps/0.885
    /// loses to W4KCL 2 reps/1.016" shape).
    pub fn strictly_better_than(&self, other: &Support) -> bool {
        if self.reps != other.reps {
            self.reps > other.reps
        } else {
            self.conf_sum > other.conf_sum
        }
    }
}

pub struct SupportLedger {
    window_samples: u64,
    time_gap_samples: u64,
    /// MAN-609: `RepetitionCount::word_gap`.
    word_gap: u64,
    seen: BTreeMap<(u32, String), Vec<Obs>>,
}

impl SupportLedger {
    pub fn new(fs: f64) -> Self {
        Self {
            window_samples: (WINDOW_SECONDS * fs) as u64,
            time_gap_samples: (MIN_MESSAGE_TIME_GAP_SECONDS * fs) as u64,
            word_gap: gate::MIN_MESSAGE_WORD_GAP,
            seen: BTreeMap::new(),
        }
    }

    /// MAN-609: count copies per `count`.
    pub fn with_repetition_count(mut self, count: gate::RepetitionCount) -> Self {
        self.word_gap = count.word_gap();
        self
    }

    /// Records one decode of a plausible-shaped word (`grammar::is_plausible`
    /// AND `cty::is_allocated` -- a form that could never be spotted must
    /// not be able to veto one that could) on `track_id` at `sample_ts`.
    pub fn observe(
        &mut self,
        track_id: u32,
        text: &str,
        word_seq: u64,
        sample_ts: u64,
        geo_conf: f32,
    ) {
        self.observe_inner(
            track_id,
            text,
            word_seq,
            (sample_ts, sample_ts),
            false,
            geo_conf,
        );
    }

    /// `observe` for a word whose sample span `(start, end)` is known
    /// (MAN-200 D2). An observation whose span overlaps one already held
    /// for the same `(track_id, text)` decodes the same samples again (a
    /// replay) and adds no support.
    pub fn observe_span(
        &mut self,
        track_id: u32,
        text: &str,
        word_seq: u64,
        span: (u64, u64),
        geo_conf: f32,
    ) {
        self.observe_inner(track_id, text, word_seq, span, true, geo_conf);
    }

    /// MAN-208: re-reads one already-observed occurrence (`word_seq` on
    /// `track_id`, spanning `span`): its observation leaves `old_text`'s
    /// entry and, when the refined reading `new` -- `(text, geo_conf)` --
    /// is given (the caller passes it only for a spottable-shaped text,
    /// the same gate `observe_span`'s callers apply), joins that text's
    /// entry under the same span rules: an overlap with a held observation
    /// adds nothing. A move, never an addition: the arbitration evidence
    /// follows the refined reading exactly as the repetition gate's
    /// support does (`RepetitionGate::move_occurrence`).
    pub fn revise_occurrence(
        &mut self,
        track_id: u32,
        word_seq: u64,
        old_text: &str,
        span: (u64, u64),
        new: Option<(&str, f32)>,
    ) {
        let key = (track_id, old_text.to_string());
        if let Some(entry) = self.seen.get_mut(&key) {
            entry.retain(|o| o.word_seq != word_seq);
            if entry.is_empty() {
                self.seen.remove(&key);
            }
        }
        if let Some((text, geo_conf)) = new {
            self.observe_span(track_id, text, word_seq, span, geo_conf);
        }
    }

    fn observe_inner(
        &mut self,
        track_id: u32,
        text: &str,
        word_seq: u64,
        span: (u64, u64),
        check_overlap: bool,
        geo_conf: f32,
    ) {
        let (start_ts, sample_ts) = (span.0.min(span.1), span.1);
        let entry = self.seen.entry((track_id, text.to_string())).or_default();
        let replay = check_overlap
            && entry
                .iter()
                .any(|o| crate::gate::overlaps((o.start_ts, o.sample_ts), (start_ts, sample_ts)));
        if !replay {
            // Chronological order, which the shared greedy message-gap
            // helper assumes. Live decodes arrive in order (this is a
            // push); a MAN-208 revision re-inserts an older occurrence.
            let at = entry.partition_point(|o| o.sample_ts <= sample_ts);
            entry.insert(
                at,
                Obs {
                    word_seq,
                    start_ts,
                    sample_ts,
                    geo_conf,
                },
            );
        }
        let cutoff = sample_ts.saturating_sub(self.window_samples);
        entry.retain(|o| o.sample_ts >= cutoff);
        self.evict_aged_out(track_id, cutoff);
    }

    /// Drops every `(track_id, *)` entry whose newest observation has
    /// aged out of the window (MAN-100 remediation C6). Without this,
    /// `seen` grows one entry per distinct plausible-shaped garble ever
    /// decoded on a long-lived track: `observe`'s own `retain` only
    /// prunes the ONE entry it just touched, so a text never observed
    /// again keeps its last (now-stale) observations, and its key,
    /// forever -- `forget_track` only helps once the whole track closes,
    /// which the 24h-soak shape MAN-19 exists for never does mid-run.
    /// Swept on every `observe` call rather than lazily, so both the
    /// per-track key count and the O(keys) cost `better_supported_rival`
    /// pays per candidate evaluation stay bounded by what's live in the
    /// window, not by track history.
    fn evict_aged_out(&mut self, track_id: u32, cutoff: u64) {
        let stale: Vec<(u32, String)> = self
            .seen
            .range((track_id, String::new())..)
            .take_while(|(k, _)| k.0 == track_id)
            .filter(|(_, obs)| obs.iter().all(|o| o.sample_ts < cutoff))
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale {
            self.seen.remove(&k);
        }
    }

    /// Folds `obs` into `Support` by calling the SAME shared greedy
    /// message-gap helper as `RepetitionGate` (`gate::message_distinct_indices`,
    /// word_seq gap OR sample_ts gap -- MAN-100 remediation C2) and, critically,
    /// summing `geo_conf` only for the occurrences that helper actually
    /// returns (the first of each message), not every raw observation.
    /// Confidence must be scoped to the same message-distinct occurrences
    /// `reps` reflects: summing every raw repeat would let a candidate
    /// whose fading corruption happens to repeat verbatim several times
    /// WITHIN one message accumulate a higher `conf_sum` than a genuinely
    /// better-supported rival at equal reps, exactly inverting the
    /// tie-break this exists for (caught by an end-to-end run against the
    /// real V8w fixture during development -- summing every raw
    /// observation left one bogus call, W4KTNL, winning its tie against
    /// W4KCL on raw occurrence count alone). Calling the shared helper
    /// (rather than re-implementing the greedy loop, as this used to)
    /// also guarantees this can never drift from `RepetitionGate`'s own
    /// counting rule (MAN-100 remediation C4).
    fn support_in_window(
        track_id: u32,
        obs: &[Obs],
        now: u64,
        window_samples: u64,
        time_gap_samples: u64,
        word_gap: u64,
    ) -> Support {
        let cutoff = now.saturating_sub(window_samples);
        let windowed: Vec<&Obs> = obs.iter().filter(|o| o.sample_ts >= cutoff).collect();
        // Every `Obs` here comes from one `(track_id, text)` entry, so
        // `track_id` is the same for all of them -- the shared helper's
        // cross-track branch (and its `is_track_active` query) is
        // structurally unreachable in this caller: there is never a
        // `track_id` change to compare across, so the closure passed here
        // is never actually called.
        let occurrences: Vec<(u64, u64, u32)> = windowed
            .iter()
            .map(|o| (o.word_seq, o.sample_ts, track_id))
            .collect();
        let counted =
            gate::message_distinct_indices(&occurrences, time_gap_samples, word_gap, &|_| false);
        let reps = counted.len() as u32;
        let conf_sum = counted.iter().map(|&i| windowed[i].geo_conf).sum();
        Support { reps, conf_sum }
    }

    /// Support for `text` on `track_id` as of `now` (a `sample_ts`).
    /// `Support::default()` (0 reps, 0.0 confidence) for a track/text pair
    /// never observed.
    pub fn support(&self, track_id: u32, text: &str, now: u64) -> Support {
        match self.seen.get(&(track_id, text.to_string())) {
            Some(obs) => Self::support_in_window(
                track_id,
                obs,
                now,
                self.window_samples,
                self.time_gap_samples,
                self.word_gap,
            ),
            None => Support::default(),
        }
    }

    /// The best confusable rival to `candidate` observed on `track_id`
    /// that beats it, if any -- the cross-candidate arbitration query
    /// (MAN-100 Scenario 1). Compares against every OTHER observed,
    /// plausible-shaped word on the same track inside the same window,
    /// not against already-emitted spots: a genuine rival can win this
    /// comparison well before it has itself been spotted.
    pub fn better_supported_rival(
        &self,
        track_id: u32,
        candidate: &str,
        now: u64,
    ) -> Option<(String, Support)> {
        self.better_supported_rival_except(track_id, candidate, now, &[])
    }

    /// `better_supported_rival` that never considers a text in `ignored`
    /// (MAN-200 D8: a fused winner's own episode copies). Skipping them in
    /// the search, not after it, lets the strongest remaining rival still
    /// win (Codex review, PR #500).
    pub fn better_supported_rival_except(
        &self,
        track_id: u32,
        candidate: &str,
        now: u64,
        ignored: &[String],
    ) -> Option<(String, Support)> {
        self.better_supported_rival_where(track_id, candidate, now, ignored, |_| true)
    }

    /// Selects among eligible texts inside the scan so an excluded winner
    /// cannot hide an eligible runner-up.
    pub(crate) fn better_supported_rival_where(
        &self,
        track_id: u32,
        candidate: &str,
        now: u64,
        ignored: &[String],
        eligible: impl Fn(&str) -> bool,
    ) -> Option<(String, Support)> {
        let mine = self.support(track_id, candidate, now);
        let mut best: Option<(String, Support)> = None;
        for ((tid, text), obs) in self.seen.range((track_id, String::new())..) {
            if *tid != track_id {
                break;
            }
            if text == candidate || ignored.contains(text) || !eligible(text) {
                continue;
            }
            let Some(rel) = variant::relation(candidate, text) else {
                continue;
            };
            let s = Self::support_in_window(
                *tid,
                obs,
                now,
                self.window_samples,
                self.time_gap_samples,
                self.word_gap,
            );
            if s.reps == 0 {
                continue;
            }
            // Prefix containment is decided by shape, not by support:
            // across two measured 50-signal pileup scenes, a plausible
            // decoded word that is a strict prefix of the track's true
            // call occurred 25 times, and a word of which the true call is
            // a strict prefix occurred 0 times -- truncation is the
            // failure mode, a tail merge is not. The *head*-merge case
            // ("DE" glued onto a call) makes the true call a strict
            // SUFFIX of the artifact, which is why this arm is
            // prefix-only: it must never fire in the other direction, or
            // a genuine call would lose to a merge artifact that happened
            // to decode first (see `variant::relation`'s docs and the
            // MAN-100 decision record for the measured 25:0 split). Any
            // rival that reached this point already cleared the `s.reps
            // == 0` guard above, so shape alone decides once the rival has
            // been observed at all -- deliberately NOT also gated on the
            // rival independently clearing the >= 2-rep bare spot gate
            // (MAN-100 remediation C5 tried that: measured end to end
            // against the real V8w fixture, it re-suppressed the ticket's
            // own headline case, "W6JQ" beating its genuine 1-observation
            // rival "W6JQA" 3 reps to 1 -- see the decision record's third
            // remediation round). The accepted trade-off this reopens --
            // a single stray, garbled decode that happens to be a textual
            // prefix-extension of a well-supported genuine call can veto
            // it -- has no known occurrence in either measured pileup
            // scene; the ticket's real, measured regression takes
            // priority over an unmeasured, synthetic one.
            let longer_containment = rel == Relation::Containment
                && text.len() > candidate.len()
                && text.starts_with(candidate);
            // The reverse must also be shape-decided, not support-decided
            // (MAN-100 remediation C1): when the CANDIDATE is the longer
            // form and `text` is a strict prefix of it, `text` is the
            // truncation artifact and must never be allowed to win this
            // comparison, however many reps it has racked up. Without
            // this, a truncation that simply arrives first and reaches 2
            // reps before the real call has any could suppress the real
            // call forever after (measured: "CQ DE W6JQ K" x3 then "CQ DE
            // W6JQA K" x2 on one track spotted only the truncation).
            // Prefix-only for the same reason `longer_containment` is: a
            // head-merge rival (`DEN3NXI` vs `N3NXI`) is a SUFFIX
            // relationship, not a prefix one, so it's untouched by this
            // arm and the ordinary support comparison still decides it.
            let shorter_prefix_of_candidate = rel == Relation::Containment
                && candidate.len() > text.len()
                && candidate.starts_with(text.as_str());
            if shorter_prefix_of_candidate {
                continue;
            }
            if !longer_containment && !s.strictly_better_than(&mine) {
                continue;
            }
            let better = match &best {
                None => true,
                Some((_, b)) => s.strictly_better_than(b),
            };
            if better {
                best = Some((text.clone(), s));
            }
        }
        best
    }

    /// MAN-324: every text observed on `track_id` with at least one
    /// message of support inside the window ending at `now`, strongest
    /// first (`Support::strictly_better_than`), ties by text ascending.
    /// The same range scan and support values `better_supported_rival`
    /// and `support` use.
    pub fn candidates(&self, track_id: u32, now: u64) -> Vec<(String, Support)> {
        let mut out: Vec<(String, Support)> = self
            .seen
            .range((track_id, String::new())..)
            .take_while(|((tid, _), _)| *tid == track_id)
            .map(|((tid, text), obs)| {
                let s = Self::support_in_window(
                    *tid,
                    obs,
                    now,
                    self.window_samples,
                    self.time_gap_samples,
                    self.word_gap,
                );
                (text.clone(), s)
            })
            .filter(|(_, s)| s.reps >= 1)
            .collect();
        out.sort_by(|(ta, a), (tb, b)| {
            b.reps
                .cmp(&a.reps)
                .then(b.conf_sum.total_cmp(&a.conf_sum))
                .then_with(|| ta.cmp(tb))
        });
        out
    }

    /// Retains only eligible texts, across all tracks.
    pub(crate) fn retain_texts(&mut self, eligible: impl Fn(&str) -> bool) {
        self.seen.retain(|(_, text), _| eligible(text));
    }

    /// Drops every recorded observation for `track_id`. Mirrors
    /// `RepetitionGate::forget_track` (MAN-19) -- without this, `seen`'s
    /// key space grows forever under sustained track churn.
    pub fn forget_track(&mut self, track_id: u32) {
        let keys: Vec<(u32, String)> = self
            .seen
            .range((track_id, String::new())..)
            .take_while(|(k, _)| k.0 == track_id)
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            self.seen.remove(&k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn man531_retention_preserves_other_support_and_order() {
        let mut ledger = SupportLedger::new(FS);
        for track in [1, 2] {
            for call in ["K5ARH", "K5ARG", "K5ARX"] {
                ledger.observe(track, call, 1, 100, 0.9);
            }
        }
        let expected: Vec<_> = ledger
            .seen
            .keys()
            .filter(|(_, text)| text != "K5ARH")
            .cloned()
            .collect();
        let kept = ledger.support(1, "K5ARG", 100);
        ledger.retain_texts(|text| text != "K5ARH");
        assert_eq!(ledger.seen.keys().cloned().collect::<Vec<_>>(), expected);
        for track in [1, 2] {
            assert_eq!(ledger.support(track, "K5ARH", 100).reps, 0);
            assert_eq!(ledger.support(track, "K5ARG", 100), kept);
            assert_eq!(ledger.support(track, "K5ARX", 100), kept);
        }
    }

    #[test]
    fn man531_filter_selects_runner_up_and_combines_exclusions() {
        let mut ledger = SupportLedger::new(FS);
        for (call, reps) in [("K5ARG", 2), ("K5ARH", 4), ("K5ARX", 3)] {
            for i in 0..reps {
                ledger.observe(1, call, i * 10, i * 10_000, 0.9);
            }
        }
        let eligible = |text: &str| text != "K5ARH";
        let rival = ledger
            .better_supported_rival_where(1, "K5ARG", 40_000, &[], eligible)
            .unwrap();
        assert_eq!(rival.0, "K5ARX");
        assert_eq!(rival.1.reps, 3);
        assert!(ledger
            .better_supported_rival_where(1, "K5ARG", 40_000, &["K5ARX".into()], eligible)
            .is_none());
    }

    #[test]
    fn an_overlapping_same_track_observation_adds_no_support() {
        let mut ledger = SupportLedger::new(96_000.0);
        ledger.observe_span(1, "W1AW", 1, (100, 400), 0.9);
        ledger.observe_span(1, "W1AW", 4, (150, 420), 0.5);
        let support = ledger.support(1, "W1AW", 420);
        assert_eq!(support.reps, 1);
        assert!((support.conf_sum - 0.9).abs() < 1e-6, "{support:?}");
    }

    const FS: f64 = 96_000.0;

    #[test]
    fn candidates_enumerates_only_this_tracks_keys_within_the_window() {
        let mut ledger = SupportLedger::new(FS);
        let window_samples = (WINDOW_SECONDS * FS) as u64;
        ledger.observe(1, "K5OLD", 0, 0, 1.0);
        ledger.observe(1, "K5ARH", 10, window_samples, 0.9);
        ledger.observe(1, "K5ARH", 13, window_samples + 10_000, 0.8);
        ledger.observe(1, "K5ARX", 16, window_samples + 20_000, 0.7);
        ledger.observe(2, "W1AW", 1, window_samples + 20_000, 1.0);
        let now = window_samples + 20_000;
        let got = ledger.candidates(1, now);
        let calls: Vec<&str> = got.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(
            calls,
            ["K5ARH", "K5ARX"],
            "aged-out and other tracks' words are absent"
        );
        for (call, s) in &got {
            assert_eq!(*s, ledger.support(1, call, now));
        }
        assert_eq!(got[0].1.reps, 2);
        assert!(ledger.candidates(3, now).is_empty());
    }

    #[test]
    fn an_unobserved_call_has_no_support() {
        let ledger = SupportLedger::new(FS);
        assert_eq!(ledger.support(1, "K5ARH", 0), Support::default());
    }

    #[test]
    fn adjacent_observations_are_one_message_of_support() {
        let mut ledger = SupportLedger::new(FS);
        ledger.observe(1, "K5ARH", 4, 0, 1.0);
        ledger.observe(1, "K5ARH", 5, 10_000, 1.0);
        assert_eq!(ledger.support(1, "K5ARH", 10_000).reps, 1);
    }

    #[test]
    fn observations_three_words_apart_are_two_messages() {
        let mut ledger = SupportLedger::new(FS);
        ledger.observe(1, "K5ARH", 4, 0, 1.0);
        ledger.observe(1, "K5ARH", 7, 10_000, 1.0);
        assert_eq!(ledger.support(1, "K5ARH", 10_000).reps, 2);
    }

    #[test]
    fn observations_outside_the_90s_window_do_not_count() {
        let mut ledger = SupportLedger::new(FS);
        ledger.observe(1, "K5ARH", 0, 0, 1.0);
        let window_samples = (WINDOW_SECONDS * FS) as u64;
        assert_eq!(
            ledger.support(1, "K5ARH", window_samples + 1).reps,
            0,
            "an observation must age out of the same window the gate uses"
        );
    }

    /// The measured track-86 shape: W4KTNL 2 reps/0.885 loses to W4KCL 2
    /// reps/1.016 -- a plain "more reps wins" rule can't separate them, so
    /// the summed-confidence tiebreak decides.
    #[test]
    fn ties_on_reps_are_broken_by_summed_confidence() {
        let mut ledger = SupportLedger::new(FS);
        ledger.observe(1, "W4KTNL", 9, 0, 0.4);
        ledger.observe(1, "W4KTNL", 22, 10_000, 0.485);
        ledger.observe(1, "W4KCL", 0, 0, 0.5);
        ledger.observe(1, "W4KCL", 10, 10_000, 0.516);

        let rival = ledger
            .better_supported_rival(1, "W4KTNL", 10_000)
            .expect("W4KCL must beat W4KTNL on tied reps via summed confidence");
        assert_eq!(rival.0, "W4KCL");
    }

    /// The measured track-90 shape: W6JQ 3 reps beats W6JQA's single
    /// observation (1 rep) on plain support, but W6JQ is a strict prefix
    /// of W6JQA -- the containment asymmetry must still let the longer
    /// form win, however few reps it has, once it's been observed at
    /// all. This is the ticket's own headline regression (MAN-100
    /// remediation round 3): a support-floor gate on the rival
    /// (`MIN_RIVAL_REPS_FOR_SHAPE_OVERRIDE`, remediation C5) previously
    /// required the rival to independently reach 2 reps, which excluded
    /// exactly this pair and let "W6JQ" spot as a bogus callsign end to
    /// end against the real V8w fixture.
    #[test]
    fn a_strict_prefix_loses_to_a_longer_form_even_with_more_reps() {
        let mut ledger = SupportLedger::new(FS);
        ledger.observe(1, "W6JQ", 12, 0, 0.3);
        ledger.observe(1, "W6JQ", 19, 10_000, 0.3);
        ledger.observe(1, "W6JQ", 47, 20_000, 0.3);
        ledger.observe(1, "W6JQA", 30, 15_000, 0.3);

        let rival = ledger
            .better_supported_rival(1, "W6JQ", 20_000)
            .expect("W6JQA must beat W6JQ via the prefix-containment asymmetry");
        assert_eq!(rival.0, "W6JQA");
    }

    /// MAN-100 remediation round 3: a lone, single-observation confusable
    /// rival that is a textual prefix-extension of a well-supported
    /// candidate DOES veto it via the shape asymmetry above -- this is
    /// the accepted trade-off, not a bug. A support-floor gate on the
    /// rival (MAN-100 remediation C5) once excluded exactly this case,
    /// motivated by a synthetic, hand-built scenario ("K5ARHT", present
    /// in no real fixture) that has no measured occurrence in either
    /// pileup scene; that floor was reverted because it re-suppressed the
    /// ticket's own real, measured "W6JQ"/"W6JQA" case, which has the
    /// identical shape (see `a_strict_prefix_loses_to_a_longer_form_even_with_more_reps`).
    /// The two cases are numerically indistinguishable from the ledger
    /// alone; the real, measured one takes priority.
    #[test]
    fn a_lone_single_observation_rival_still_overrides_by_shape() {
        let mut ledger = SupportLedger::new(FS);
        ledger.observe(1, "K5ARH", 4, 0, 0.3);
        ledger.observe(1, "K5ARHT", 6, 5_000, 0.3);
        ledger.observe(1, "K5ARH", 8, 10_000, 0.3);

        let rival = ledger.better_supported_rival(1, "K5ARH", 10_000).expect(
            "a single-observation prefix-extension rival must still \
                 override by shape -- the accepted trade-off for catching \
                 the ticket's own real 1-rep-rival case",
        );
        assert_eq!(rival.0, "K5ARHT");
    }

    /// MAN-100 remediation C1: the truncation-arrives-first ordering. The
    /// truncation reaches 2 reps (enough to itself beat `Support::default`)
    /// before the longer, genuine form has any support at all -- a pure
    /// support comparison for the LONGER form's own arbitration call would
    /// let the truncation win. The prefix-containment asymmetry must fire
    /// in this direction too, not just when arbitrating the shorter form.
    #[test]
    fn a_truncation_that_arrives_first_still_loses_to_the_longer_form() {
        let mut ledger = SupportLedger::new(FS);
        ledger.observe(1, "W6JQ", 4, 0, 0.3);
        ledger.observe(1, "W6JQ", 10, 10_000, 0.3);
        ledger.observe(1, "W6JQA", 20, 20_000, 0.3);

        assert!(
            ledger.better_supported_rival(1, "W6JQA", 20_000).is_none(),
            "a 2-rep truncation that arrived first must not suppress the \
             longer, genuine form once it appears, even though the \
             truncation's rep count is still ahead (2 vs the genuine \
             form's 1)"
        );
    }

    /// The measured V8 shape: N3NXI 6 reps must beat the DEN3NXI 1-rep
    /// merge artifact. N3NXI is a strict SUFFIX of DEN3NXI (a framing "DE"
    /// glued onto the call), so the containment asymmetry must NOT fire in
    /// this direction -- only the ordinary support comparison applies, and
    /// N3NXI's 6 reps beats DEN3NXI's 1.
    #[test]
    fn a_strict_suffix_does_not_lose_to_a_longer_form_on_length_alone() {
        let mut ledger = SupportLedger::new(FS);
        for i in 0..6u64 {
            ledger.observe(1, "N3NXI", i * 4, i * 5_000, 0.3);
        }
        ledger.observe(1, "DEN3NXI", 2, 5_000, 0.3);

        assert!(
            ledger.better_supported_rival(1, "N3NXI", 25_000).is_none(),
            "the well-supported real call must not lose to a 1-rep merge \
             artifact that happens to be textually longer"
        );
    }

    /// The flip side: the 1-rep merge artifact itself must lose to the
    /// well-supported real call it was glued onto.
    #[test]
    fn a_head_merge_artifact_loses_to_the_well_supported_real_call() {
        let mut ledger = SupportLedger::new(FS);
        for i in 0..6u64 {
            ledger.observe(1, "N3NXI", i * 4, i * 5_000, 0.3);
        }
        ledger.observe(1, "DEN3NXI", 2, 5_000, 0.3);

        let rival = ledger
            .better_supported_rival(1, "DEN3NXI", 25_000)
            .expect("DEN3NXI must lose to the far-better-supported N3NXI");
        assert_eq!(rival.0, "N3NXI");
    }

    #[test]
    fn unrelated_candidates_on_the_same_track_never_arbitrate_against_each_other() {
        let mut ledger = SupportLedger::new(FS);
        ledger.observe(1, "K5ARH", 0, 0, 0.5);
        ledger.observe(1, "K5ARH", 10, 10_000, 0.5);
        ledger.observe(1, "W1AW", 0, 0, 0.9);
        ledger.observe(1, "W1AW", 10, 10_000, 0.9);
        assert!(ledger.better_supported_rival(1, "K5ARH", 10_000).is_none());
        assert!(ledger.better_supported_rival(1, "W1AW", 10_000).is_none());
    }

    #[test]
    fn forget_track_drops_every_entry_for_that_track_only() {
        let mut ledger = SupportLedger::new(FS);
        ledger.observe(1, "K5ARH", 0, 0, 0.5);
        ledger.observe(2, "K5ARH", 0, 0, 0.5);
        ledger.forget_track(1);
        assert_eq!(ledger.support(1, "K5ARH", 0), Support::default());
        assert_eq!(ledger.support(2, "K5ARH", 0).reps, 1);
    }

    #[test]
    fn sustained_track_churn_stays_bounded() {
        let mut ledger = SupportLedger::new(FS);
        for track_id in 0..10_000u32 {
            ledger.observe(track_id, "K5ARH", 0, 0, 0.5);
            ledger.forget_track(track_id);
        }
        assert_eq!(
            ledger.seen.len(),
            0,
            "seen must not accumulate one entry per historical track_id"
        );
    }

    /// MAN-100 remediation C6: reproduces the 24h-soak shape MAN-19 exists
    /// for, but WITHOUT track churn -- a single, long-lived track that
    /// keeps decoding new, never-repeated garbled words well outside each
    /// other's 90s window. `forget_track` (MAN-19's fix) never fires here
    /// since the track never closes; only `observe`'s own aging-out
    /// eviction can bound growth.
    #[test]
    fn a_single_long_lived_track_stays_bounded_as_its_garbles_age_out() {
        let mut ledger = SupportLedger::new(FS);
        let window_samples = (WINDOW_SECONDS * FS) as u64;
        for i in 0..10_000u64 {
            let text = format!("K{i}AB");
            ledger.observe(1, &text, i, i * (window_samples + 1), 0.5);
        }
        assert_eq!(
            ledger.seen.len(),
            1,
            "seen must not accumulate one entry per historical garble on a \
             single long-lived track once each ages out of the window"
        );
    }
}
