//! MAN-645 (D7, D8, AC10, AC11): the learned scheduler pass
//! `RefineScheduler::step` runs after its classical loop. Its own
//! candidate list (the validator's `learned_candidates`), its own
//! read-once set, its own CPU budgets -- the classical queue, caps and
//! eight counters are untouched.
//!
//! Everything is sample counts, never wall clock, so two decodes of one
//! input re-read the same words in the same order (the repository's
//! determinism rule).

use crate::learned::{LearnedAttempt, LearnedRun, LearnedTotals};
use crate::refine::{RefineBuffers, ReplayEntry};
use manta_decode::decoder::{LearnedMode, RefineConfig};
use manta_decode::learned::{select_word, Hop, Reader};
use manta_spot::{RefinedWord, Validator, LEARNED_HYPOTHESIS};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

/// A candidate is eligible once the stream is this far past its span
/// end (D7): one second of look-ahead, so the reading can see what the
/// classical decoder saw.
pub const ELIGIBLE_AFTER_SECS: f64 = 1.0;

/// The longest window the reader is ever handed (D7).
pub const WINDOW_MAX_SECS: f64 = 10.0;

/// The longest look-ahead after the span (D7).
pub const LOOKAHEAD_SECS: f64 = 1.0;

/// The budget window: charges roll off after this much stream time.
pub const BUDGET_WINDOW_SECS: f64 = 60.0;

/// The global cap: at most this many seconds of reader window per 60 s
/// of stream time, across every track (MAN-620's CPU budget).
pub const GLOBAL_WINDOW_CAP_SECS: f64 = 120.0;

/// The per-track cap: at most this many seconds of reader window per
/// 60 s of one track's stream time (D7: a lone track with every word
/// admitted could otherwise buy back the whole global budget).
pub const TRACK_WINDOW_CAP_SECS: f64 = 30.0;

/// The rolling CPU budget: `(charge sample ts, window seconds)`.
type Spends = VecDeque<(u64, f64)>;

/// One attempt's plan and outcome, before it becomes a report record.
struct AttemptRecord {
    track_id: u32,
    span: (u64, u64),
    window: (u64, u64),
    hops: u64,
    admitted_by: &'static str,
    classical: String,
    classical_confidence: f32,
    reading: String,
    reading_confidence: f32,
    outcome: &'static str,
    applied: bool,
}

/// The learned pass: admission, the read-once set, the window, the CPU
/// budgets and the report state for one decode run.
pub struct LearnedPass {
    reader: Arc<dyn Reader>,
    mode: LearnedMode,
    admit_below: f32,
    fs: f64,
    /// `(track_id, word_seq)` already taken on, whatever the outcome,
    /// with its span end: a word is read at most once (AC10). A key
    /// leaves once its span end falls behind the lookback window, where
    /// `learned_candidates` can no longer offer that word.
    read_once: BTreeMap<(u32, u64), u64>,
    /// Window seconds charged to the global budget, oldest first.
    global: Spends,
    /// Window seconds charged per track, oldest first. A track leaves
    /// once every charge has rolled off the budget window.
    per_track: BTreeMap<u32, Spends>,
    totals: LearnedTotals,
    attempts: Vec<LearnedAttempt>,
    /// D10: attempts are collected only when the offline decode asked.
    collecting: bool,
}

impl LearnedPass {
    /// A pass over `reader` in `mode`, admitting call-shaped words whose
    /// mean classical confidence is below `admit_below`.
    pub fn new(reader: Arc<dyn Reader>, mode: LearnedMode, admit_below: f32, fs: f64) -> Self {
        LearnedPass {
            reader,
            mode,
            admit_below,
            fs,
            read_once: BTreeMap::new(),
            global: Spends::new(),
            per_track: BTreeMap::new(),
            totals: LearnedTotals::default(),
            attempts: Vec::new(),
            collecting: false,
        }
    }

    /// D10: whether attempt records are kept.
    pub fn collect_attempts(&mut self, on: bool) {
        self.collecting = on;
    }

    /// Drains the run: the totals reset (the caller folds segments),
    /// the attempts hand over. The read-once set and the budgets stay.
    pub fn take_run(&mut self) -> LearnedRun {
        LearnedRun {
            totals: std::mem::take(&mut self.totals),
            attempts: std::mem::take(&mut self.attempts),
        }
    }

    /// The bookkeeping still held: `(read-once keys, tracks with budget
    /// charges)`. Both stay within the lookback and budget windows.
    pub fn retained(&self) -> (usize, usize) {
        (self.read_once.len(), self.per_track.len())
    }

    /// The D7 window around a span: run-up then look-ahead, together at
    /// most [`WINDOW_MAX_SECS`], `None` for a span too long to window.
    fn window_around(&self, span: (u64, u64)) -> Option<(u64, u64)> {
        let span_s = span.1.saturating_sub(span.0) as f64 / self.fs;
        if !(span_s.is_finite() && span_s > 0.0) || span_s > WINDOW_MAX_SECS {
            return None;
        }
        // D7: runup = min(2, (10 - span) * 2/3), then the look-ahead
        // takes what is left, at most 1 s.
        let runup = ((WINDOW_MAX_SECS - span_s) * 2.0 / 3.0).min(2.0);
        let lookahead = (WINDOW_MAX_SECS - span_s - runup).min(LOOKAHEAD_SECS);
        let runup_samples = (runup * self.fs) as u64;
        let lookahead_samples = (lookahead * self.fs) as u64;
        Some((
            span.0.saturating_sub(runup_samples),
            span.1.saturating_add(lookahead_samples),
        ))
    }

    /// Drops charges older than the budget window, then sums what is
    /// left.
    fn spend(s: &mut Spends, now_ts: u64, fs: f64) -> f64 {
        let cutoff = now_ts.saturating_sub((BUDGET_WINDOW_SECS * fs) as u64);
        while let Some((t, _)) = s.front().copied() {
            if t <= cutoff {
                s.pop_front();
            } else {
                break;
            }
        }
        s.iter().map(|(_, secs)| *secs).sum()
    }

    /// One pass over the validator's learned candidates, after the
    /// classical loop. `apply` mode returns the spots a guard-passed
    /// reading produced; `observe` returns none and records what
    /// `apply` would have done.
    pub fn run(
        &mut self,
        buffers: &RefineBuffers,
        validator: &mut Validator,
        cfg: &RefineConfig,
        now_ts: u64,
    ) -> Vec<manta_spot::Spot> {
        let mut spots = Vec::new();
        let lookback_samples = (cfg.lookback_secs * self.fs) as u64;
        let eligible_after = (ELIGIBLE_AFTER_SECS * self.fs) as u64;
        // Bound a long-running decode by the lookback and budget windows,
        // not its uptime: a word whose span ended before the cutoff is
        // never a candidate again (`learned_candidates` uses the same
        // cutoff), and a track with no charge left spends nothing.
        let cutoff = now_ts.saturating_sub(lookback_samples);
        self.read_once.retain(|_, end_ts| *end_ts >= cutoff);
        let fs = self.fs;
        self.per_track.retain(|_, s| {
            Self::spend(s, now_ts, fs);
            !s.is_empty()
        });
        let candidates = validator.learned_candidates(now_ts, lookback_samples, self.admit_below);
        for cand in &candidates {
            let key = (cand.track_id, cand.word_seq);
            if self.read_once.contains_key(&key) {
                continue;
            }
            // A word is read only once the stream is 1 s past its span
            // end; before that it stays a candidate, unread.
            if now_ts < cand.span.1.saturating_add(eligible_after) {
                continue;
            }
            // Budgets first (D7): an over-budget candidate is marked read
            // and never retried.
            let Some(window) = self.window_around(cand.span) else {
                // A span over 10 s is skipped: not an attempt, not read.
                continue;
            };
            let window_s = window.1.saturating_sub(window.0) as f64 / self.fs;
            Self::spend(&mut self.global, now_ts, self.fs);
            let global = self.global.iter().map(|(_, s)| *s).sum::<f64>();
            let track_spend = self.per_track.entry(cand.track_id).or_default();
            Self::spend(track_spend, now_ts, self.fs);
            let track = track_spend.iter().map(|(_, s)| *s).sum::<f64>();
            let over_budget = global + window_s > GLOBAL_WINDOW_CAP_SECS
                || track + window_s > TRACK_WINDOW_CAP_SECS;
            if over_budget {
                self.read_once.insert(key, cand.span.1);
                self.record(AttemptRecord {
                    track_id: cand.track_id,
                    span: cand.span,
                    window,
                    hops: 0,
                    admitted_by: admitted_by_label(cand.admitted_by),
                    classical: cand.call.clone(),
                    classical_confidence: cand.mean_confidence,
                    reading: String::new(),
                    reading_confidence: 0.0,
                    outcome: "budget",
                    applied: false,
                });
                self.totals.attempts += 1;
                self.totals.budget += 1;
                continue;
            }
            // Charge the window before reading, so this attempt's cost
            // counts against the next one.
            self.global.push_back((now_ts, window_s));
            self.per_track
                .entry(cand.track_id)
                .or_default()
                .push_back((now_ts, window_s));
            self.read_once.insert(key, cand.span.1);
            // The window must be retained; the margins are best effort.
            let entries: Option<Vec<ReplayEntry>> =
                buffers.window(cand.track_id, cand.span, window.0, window.1);
            let Some(entries) = entries else {
                self.record(AttemptRecord {
                    track_id: cand.track_id,
                    span: cand.span,
                    window,
                    hops: 0,
                    admitted_by: admitted_by_label(cand.admitted_by),
                    classical: cand.call.clone(),
                    classical_confidence: cand.mean_confidence,
                    reading: String::new(),
                    reading_confidence: 0.0,
                    outcome: "bufferMiss",
                    applied: false,
                });
                self.totals.attempts += 1;
                self.totals.buffer_miss += 1;
                continue;
            };
            let hops: Vec<Hop> = entries
                .iter()
                .map(|e| Hop {
                    amp: e.0,
                    power: e.1,
                    spectral_ref: e.2,
                    sample_ts: e.3,
                    snr_db: e.4,
                })
                .collect();
            let reading = self.reader.read(&hops);
            let selected = select_word(&reading, cand.span, cand.wpm, self.fs);
            self.totals.attempts += 1;
            self.totals.read += 1;
            let (word, word_confidence, outcome_label, applied) = match &selected {
                None => (String::new(), 0.0, "noReading", false),
                Some((word, confs)) => {
                    let conf = if confs.is_empty() {
                        0.0
                    } else {
                        // The geometric mean, as RefinedWord's contract
                        // asks; every factor is a softmax peak, so the
                        // product cannot run to zero.
                        confs.iter().product::<f32>().powf(1.0 / confs.len() as f32)
                    };
                    let refined = RefinedWord {
                        call: word.clone(),
                        confidences: confs.clone(),
                        span: cand.span,
                        word_confidence: conf,
                        hypothesis: LEARNED_HYPOTHESIS,
                    };
                    match self.mode {
                        LearnedMode::Apply => {
                            let (rescued, outcome) = validator.apply_refinement_with_outcome(
                                cand.track_id,
                                cand.word_seq,
                                refined,
                                now_ts,
                            );
                            spots.extend(rescued);
                            let applied = outcome == manta_spot::RefinementOutcome::Changed;
                            (word.clone(), conf, outcome_label(outcome), applied)
                        }
                        // Observe: what apply would have done, decided
                        // by the read-only verdict, changing nothing.
                        _ => {
                            let outcome = validator.learned_verdict(
                                cand.track_id,
                                cand.word_seq,
                                &refined,
                                now_ts,
                            );
                            (word.clone(), conf, outcome_label(outcome), false)
                        }
                    }
                }
            };
            match outcome_label {
                "changed" => self.totals.changed += 1,
                "unchanged" => self.totals.unchanged += 1,
                "uncorroborated" => self.totals.uncorroborated += 1,
                "rejected" => self.totals.rejected += 1,
                "orphaned" => self.totals.orphaned += 1,
                "noReading" => self.totals.no_reading += 1,
                _ => {}
            }
            // Every read attempt's planned window, charged at read time.
            self.totals.window_seconds += window_s;
            self.record(AttemptRecord {
                track_id: cand.track_id,
                span: cand.span,
                window,
                hops: hops.len() as u64,
                admitted_by: admitted_by_label(cand.admitted_by),
                classical: cand.call.clone(),
                classical_confidence: cand.mean_confidence,
                reading: word,
                reading_confidence: word_confidence,
                outcome: outcome_label,
                applied,
            });
        }
        spots
    }

    /// Keeps the attempt record when the run collects them.
    fn record(&mut self, rec: AttemptRecord) {
        if !self.collecting {
            return;
        }
        self.attempts.push(LearnedAttempt {
            track_id: rec.track_id,
            span: rec.span,
            window: rec.window,
            hops: rec.hops,
            admitted_by: rec.admitted_by,
            classical: rec.classical,
            classical_confidence: rec.classical_confidence,
            reading: rec.reading,
            reading_confidence: rec.reading_confidence,
            outcome: rec.outcome,
            applied: rec.applied,
        });
    }
}

/// The report label of an admission rule.
fn admitted_by_label(a: manta_spot::LearnedAdmission) -> &'static str {
    match a {
        manta_spot::LearnedAdmission::Ambiguous => "ambiguous",
        manta_spot::LearnedAdmission::LowConfidence => "lowConfidence",
    }
}

/// The report label of a guard outcome.
fn outcome_label(o: manta_spot::RefinementOutcome) -> &'static str {
    match o {
        manta_spot::RefinementOutcome::Changed => "changed",
        manta_spot::RefinementOutcome::Unchanged => "unchanged",
        manta_spot::RefinementOutcome::Uncorroborated => "uncorroborated",
        manta_spot::RefinementOutcome::Rejected => "rejected",
        manta_spot::RefinementOutcome::Orphaned => "orphaned",
    }
}
