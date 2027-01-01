//! MAN-645: the engine side of the learned second reader -- the pass
//! `RefineScheduler::step` runs after its classical loop, and the
//! `learned` object a `decode --json` report carries. The reader core
//! (features, kernel, CTC, the `Reader` trait) is
//! [`manta_decode::learned`]; the validator's corroboration guard is
//! `manta_spot`'s. This module owns scheduling: admission, the read-once
//! set, the window, the CPU budgets, and the report.
//!
//! With `[decode.refine] learned = "off"` (the default) none of this
//! runs: `RefineScheduler` holds no pass, and every output is
//! byte-identical to a decode without it.

// MAN-645: `pass.rs` (the scheduler pass) lands with Phase 1's reader
// core (`manta_decode::learned`); until then the report types below are
// all that exists, and nothing produces a run.

use serde::Serialize;

/// MAN-645 (D10): one learned read attempt, as the `decode --json`
/// report's `learned.attempts[]` prints it. Collected only when the
/// offline decode asked for them; live paths keep only the fixed-size
/// [`LearnedTotals`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LearnedAttempt {
    /// The track the re-read word belongs to.
    pub track_id: u32,
    /// The occurrence's sample span `(start, end)`.
    pub span: (u64, u64),
    /// The window actually handed to the reader: run-up before the span,
    /// look-ahead after it, at most 10 s in total.
    pub window: (u64, u64),
    /// How many hops the window held.
    pub hops: u64,
    /// Which admission rule offered the word: `ambiguous` or
    /// `lowConfidence`.
    pub admitted_by: &'static str,
    /// The word's classical reading (empty for a word that never
    /// decoded one; the pass re-reads weak readings, so usually set).
    pub classical: String,
    /// The mean classical character confidence of that reading.
    pub classical_confidence: f32,
    /// What the reader read, or the empty string when it emitted no word.
    pub reading: String,
    /// The reading's whole-word confidence, 0.0 when it read no word.
    pub reading_confidence: f32,
    /// What happened: `changed`, `unchanged`, `uncorroborated`,
    /// `rejected`, `orphaned`, `budget`, `bufferMiss` or `noReading`.
    pub outcome: &'static str,
    /// `true` only in `apply` mode when the outcome is `changed`.
    pub applied: bool,
}

/// MAN-645 (D10): the learned pass's cumulative totals, in the report's
/// `learned.totals`. Fixed-size state, so a 24-hour `listen` with learned
/// on grows nothing. `attempts` counts every candidate the pass took on
/// (read or refused); the per-outcome counts partition those attempts
/// except `read`, which counts the attempts that reached the reader.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LearnedTotals {
    /// Candidates the pass took on, in every outcome.
    pub attempts: u64,
    /// Attempts whose window reached the reader.
    pub read: u64,
    /// Attempts refused by a CPU budget (never retried).
    pub budget: u64,
    /// Attempts whose span was no longer retained.
    pub buffer_miss: u64,
    /// Reads that emitted no word over the span.
    pub no_reading: u64,
    /// Readings the guard applied, changing the word (apply mode).
    pub changed: u64,
    /// Readings equal to the word's decoded text.
    pub unchanged: u64,
    /// Readings no counted copy supported.
    pub uncorroborated: u64,
    /// Readings that would unspot a spottable call.
    pub rejected: u64,
    /// Readings whose occurrence was no longer retained.
    pub orphaned: u64,
    /// Window seconds charged to the budgets, the sum of every read
    /// attempt's planned window.
    pub window_seconds: f64,
}

/// MAN-645 (D10): what one decode's learned pass produced: the totals,
/// plus the attempt records when the caller asked to collect them.
/// Drained per segment and folded, so a gapped recording reports one
/// object covering every segment.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LearnedRun {
    pub totals: LearnedTotals,
    pub attempts: Vec<LearnedAttempt>,
}

impl LearnedRun {
    /// Folds a later segment's run into this one: totals add, attempts
    /// append in emission order.
    pub fn merge(&mut self, later: LearnedRun) {
        let (a, b) = (&mut self.totals, later.totals);
        a.attempts += b.attempts;
        a.read += b.read;
        a.budget += b.budget;
        a.buffer_miss += b.buffer_miss;
        a.no_reading += b.no_reading;
        a.changed += b.changed;
        a.unchanged += b.unchanged;
        a.uncorroborated += b.uncorroborated;
        a.rejected += b.rejected;
        a.orphaned += b.orphaned;
        a.window_seconds += b.window_seconds;
        self.attempts.extend(later.attempts);
    }
}

/// MAN-645 (AC13): the `decode --json` report's `learned` object, present
/// only when the mode is `observe` or `apply`. The engine fills
/// `totals`/`attempts` and the mode and admission threshold it ran with;
/// `weights_sha256` names the weights file and is filled by the CLI, the
/// only place that can read it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LearnedReport {
    /// `observe` or `apply`.
    pub mode: String,
    /// The weights file's SHA-256, filled by the CLI at attach time;
    /// omitted when the engine alone ran the pass.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weights_sha256: Option<String>,
    /// The admission threshold in force.
    pub admit_below: f32,
    pub totals: LearnedTotals,
    pub attempts: Vec<LearnedAttempt>,
}

impl LearnedReport {
    /// Builds the report object for a run, naming the mode and threshold
    /// it ran with. `weights_sha256` is the CLI's to fill.
    pub fn from_run(mode: &str, admit_below: f32, run: LearnedRun) -> Self {
        LearnedReport {
            mode: mode.to_string(),
            weights_sha256: None,
            admit_below,
            totals: run.totals,
            attempts: run.attempts,
        }
    }
}
