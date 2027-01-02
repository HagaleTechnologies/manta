//! Per-track decode glue: demod -> timing -> beam -> events. SPEC §3–§5.

use crate::beam::{class_sigma, decode_char, decode_char_readings, BeamConfig};
use crate::edge_demod::EdgeDemod;
use crate::envelope::{Demod, DemodConfig, Run};
use crate::events::DecoderEvent;
use crate::evidence::{Evidence, EvidenceConfig, HopEvidence};
use crate::hsmm::{Committed, HsmmConfig, HsmmDecoder};
use crate::noise::{NoiseConfig, NoiseTracker};
use crate::prior::WordPrior;
use crate::readings::ReadingsBeam;
use crate::timing::{
    GapClass, GapClassifier, SenderTiming, SpeedBankConfig, SpeedTracker, TimingBank, TimingClass,
};
use crate::tree::{pattern_for, Glyph};
use crate::HOP_MS;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

/// Decode engine selection (SPEC v2 §0): which timing/beam chain and which
/// keying-decision front end feeds it. `Hsmm` (`TrackDecoder::push_hop_hsmm`)
/// has been fully implemented and reviewed since Task 8; it is still
/// experimental/unmeasured for production use (that's what Tasks 11-12
/// measure), but it is reachable from every CLI command as of Task 11.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Engine {
    Legacy,
    EdgeLegacy,
    Hsmm,
}

impl std::str::FromStr for Engine {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "legacy" => Ok(Engine::Legacy),
            "edge-legacy" => Ok(Engine::EdgeLegacy),
            "hsmm" => Ok(Engine::Hsmm),
            o => Err(format!(
                "unknown decode engine '{}' (legacy | edge-legacy | hsmm)",
                o.escape_debug()
            )),
        }
    }
}

/// Tunables for one track's decode chain: demod + beam + flush threshold. SPEC §9.
#[derive(Debug, Clone)]
pub struct DecodeConfig {
    /// Enable bounded word readings. Default off until recorded and live gates pass.
    pub prior_enabled: bool,
    pub prior: Option<Arc<dyn WordPrior>>,
    pub prior_weight: f32,
    pub reading_margin: f32,
    pub held_readings: usize,
    /// MAN-645: the learned second reader's model, loaded by the CLI
    /// from `[decode.refine] learned_weights` when `learned` is
    /// `observe` or `apply`. Compared by pointer in `same_settings`,
    /// exactly like the prior. `None` (the default) runs no reader.
    pub learned_reader: Option<Arc<dyn crate::learned::Reader>>,
    pub demod: DemodConfig,
    pub beam: BeamConfig,
    /// SPEC §9 decode.flush_gap_dits
    pub flush_gap_dits: f32,
    /// SPEC v2 §0: which decode engine drives this track.
    pub engine: Engine,
    /// SPEC v2 §1: `EdgeLegacy`/`Hsmm` evidence front-end tunables.
    pub evidence: EvidenceConfig,
    /// SPEC v2 §2: `EdgeLegacy`/`Hsmm` noise-reference tunables.
    pub noise: NoiseConfig,
    /// SPEC v2 §4: `Hsmm` token-passing decoder tunables.
    pub hsmm: HsmmConfig,
    /// SPEC v2 §3/§7 `decode.refine_bw_hz`: narrowband refiner bandwidth in
    /// Hz (0 = off, the default). Live under every engine via
    /// `manta-engine`'s `TrackManager`, which runs each track through a
    /// `manta-dsp::refine::Refiner` when this is > 0 (MAN-168/MAN-194);
    /// `oracle` does not apply it.
    pub refine_bw_hz: f32,
    /// MAN-112 experimental Rust-only decoder frontend. Not a TOML option;
    /// promotion requires the carrier-offset and neighboring-signal gates.
    pub steered_frontend: bool,
    /// MAN-545 research switch: when `true`, the legacy beam engines
    /// (`legacy`, `edge-legacy`) emit their beam runner-ups as
    /// `CharDecoded::alternatives` (glyph, softmax mass times `q`), on the
    /// prior-off path only. Rust-only and default off: no TOML key or CLI
    /// flag reaches it, and off is byte-identical to the historical stream.
    /// On, winners, confidences and timestamps are unchanged, but every
    /// consumer of `alternatives` sees the runner-ups (MAN-208's refinement
    /// trigger, MAN-200 repetition fusion, the observation trace), so spots
    /// match the switch-off run only with refinement and repetition fusion
    /// off, as the MAN-545 measurement runs them.
    pub legacy_alternatives: bool,
    /// MAN-608 diagnostic switch: when `true`, the `Legacy` engine emits
    /// its demod's raw key decisions (SPEC §3.3, before debounce) as
    /// `DecoderEvent::KeyTransition`s -- the first decided hop and every
    /// change after it -- so a track's keying can be exported as timing
    /// numbers alone and replayed through `TrackDecoder::push_envelope`
    /// without the recording. Rust-only and default off (`decode
    /// --key-transitions` sets it); off is byte-identical to the historical
    /// stream, and on adds those events and changes nothing else.
    pub emit_key_transitions: bool,
    /// MAN-755 diagnostic switch for MAN-612's turn-boundary recheck.
    /// Rust-only and default `true`: no TOML key reaches it, and `manta
    /// decode --without turn-recheck` clears it. Off, a qualifying turn
    /// pause (the same two checks as on) is processed as an ordinary space
    /// and still breaks short-gap corroboration (MAN-653's gap-note break),
    /// but no fresh `SpeedTracker` is armed, so the next marks are read
    /// with the learned timing, as before MAN-612.
    pub turn_recheck: bool,
    /// MAN-820: when `true` (the default), the `Legacy` engine offers the
    /// reading a character would have with the short key-down the debounce
    /// absorbed right after it (SPEC §3.3) kept as its last element, as
    /// `CharDecoded::restored`. Winners, confidences, timing and every run
    /// are unchanged. Rust-only (no TOML key), like `legacy_alternatives`;
    /// off, every `restored` is `None`.
    pub restore_final_element: bool,
    /// MAN-825 diagnostic switch for MAN-653's callsign-prefix gap (and
    /// MAN-738's cap on it), and for MAN-698's join of a call split before
    /// its digit. Rust-only, default `true`; `manta decode --without
    /// prefix-gap` clears it. Off, a long gap after a callsign prefix ends
    /// the word as any other gap does (scale `1.0`, no flush deadline), and
    /// a word break before a call's digit (`NZ 0T`) is delivered as
    /// classified.
    pub prefix_gap: bool,
    /// MAN-825 diagnostic switch for MAN-653's short-break pairing.
    /// Rust-only, default `true`; `manta decode --without short-breaks`
    /// clears it. Off, two similar long character gaps around one word
    /// break are not turned into word breaks. The text stage still runs
    /// for MAN-698's prefix join while `prefix_gap` is on.
    pub short_breaks: bool,
    /// MAN-825 diagnostic switch for MAN-764's gap check on a fresh speed
    /// estimate after a turn pause. Rust-only, default `true`; `manta decode
    /// --without turn-gap-check` clears it. Off, the estimate is adopted on
    /// MAN-612's speed-ratio test alone. No effect with `turn_recheck` off.
    pub turn_gap_check: bool,
    /// MAN-825 diagnostic switch for MAN-627's adjacent-channel cap, read by
    /// the engine's track manager (`Legacy` engine, `refine_bw_hz <= 0`).
    /// Rust-only, default `true`; `manta decode --without adjacent-cap`
    /// clears it. Off, a track's decoder input is not capped at its noise
    /// floor while a much stronger track one channel away explains it.
    pub adjacent_cap: bool,
    /// MAN-208: the `[decode.refine]` table -- the deterministic,
    /// budget-bounded delayed-refinement scheduler's tunables. Carried on
    /// `DecodeConfig` so every consumer of a decoded `[decode]` table (the
    /// engine's listen loop above all) sees the same refinement budgets.
    pub refine: RefineConfig,
    /// MAN-544: the bounded speed/timing hypothesis bank (`Legacy` and
    /// `EdgeLegacy`). Not a TOML option (as `steered_frontend`);
    /// `width: 1`, the default, is the single-tracker decode.
    pub speed_bank: SpeedBankConfig,
}

/// MAN-645: what `[decode.refine] learned` asks the learned second
/// reader to do. `Off` (the default) is today's decode, byte for byte;
/// `Observe` reads admitted words and reports what it read without
/// changing any spot; `Apply` lets a reading replace a word when
/// `manta-spot`'s corroboration guard allows it (a counted copy of the
/// same call already supports it). Restart-only, like `prior`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LearnedMode {
    #[default]
    Off,
    Observe,
    Apply,
}

impl LearnedMode {
    /// The TOML/CLI spelling of this mode, as the config error messages
    /// and the `decode --json` report print it.
    pub fn key(self) -> &'static str {
        match self {
            LearnedMode::Off => "off",
            LearnedMode::Observe => "observe",
            LearnedMode::Apply => "apply",
        }
    }
}

/// MAN-208: the `[decode.refine]` table's runtime form. A refinement
/// re-runs a track's PRESERVED decoder inputs for a genuinely ambiguous,
/// promising episode under an alternate configuration, inside fixed
/// budgets -- admission and ordering are sample/operation counts, never
/// wall clock, so identical input explores an identical hypothesis set on
/// any hardware. `enabled = false` restores the pure causal baseline:
/// no retention, no replay, byte-identical output.
#[derive(Debug, Clone, PartialEq)]
pub struct RefineConfig {
    /// `false`: no retention, no replay, baseline output.
    pub enabled: bool,
    /// Per-track retained hops for refinement, in seconds. The decision
    /// record's experiment range is 4..=10 s; 0 disables retention.
    pub lookback_secs: f64,
    /// Refinement cap per episode (the decision record's experimental cap).
    pub max_refinements_per_episode: u32,
    /// Re-decode work per input batch, in hops (~4 s at 375 hops/s).
    pub replay_hops_per_batch: u32,
    /// Queued episodes; overflow drops deterministically (oldest first)
    /// and is counted.
    pub backlog: usize,
    /// MAN-645: the learned second reader's mode (`learned` in the
    /// table). Default `Off`: byte-identical output. `Observe` and
    /// `Apply` need `learned_weights` and classical refinement on.
    pub learned: LearnedMode,
    /// MAN-645: the `.mlw` weights file the learned reader loads
    /// (`learned_weights` in the table). Required unless `learned` is
    /// `Off`; attached to `DecodeConfig::learned_reader` by the CLI.
    pub learned_weights: Option<PathBuf>,
    /// MAN-645: a call-shaped word whose mean classical character
    /// confidence is below this is offered to the learned reader
    /// (`learned_admit_below` in the table). 0.0 reads only the
    /// ambiguous words; 1.0 reads every call-shaped word.
    pub learned_admit_below: f32,
}

impl Default for RefineConfig {
    fn default() -> Self {
        RefineConfig {
            enabled: true,
            lookback_secs: 10.0,
            max_refinements_per_episode: 2,
            replay_hops_per_batch: 1500,
            backlog: 16,
            learned: LearnedMode::Off,
            learned_weights: None,
            learned_admit_below: 0.5,
        }
    }
}

impl RefineConfig {
    /// The lookback in whole hops at the engine's 375 hops/s rate.
    pub fn lookback_hops(&self) -> usize {
        (self.lookback_secs * 375.0).round() as usize
    }

    /// Range-checks the final settings, in the repo's unchanged error
    /// style. `Ok` for the defaults and for every legal override; the note
    /// names the offending key and its legal range. A non-off `learned`
    /// needs `learned_weights` here.
    pub fn validate(&self) -> Result<(), String> {
        self.check(true)
    }

    /// MAN-868: [`validate`](Self::validate) for a table as a config file
    /// gives it, before command-line overrides. Every check but one: a
    /// non-off `learned` without `learned_weights` passes, because
    /// `--learned-weights` can still name the file and `--learned off` can
    /// still turn the reader off. The final settings get `validate`.
    pub fn validate_table(&self) -> Result<(), String> {
        self.check(false)
    }

    /// The checks behind [`validate`](Self::validate) and
    /// [`validate_table`](Self::validate_table), in one fixed order so no
    /// message or precedence differs between them. `final_settings` gates
    /// the one check a command-line flag can still satisfy.
    fn check(&self, final_settings: bool) -> Result<(), String> {
        let lookback_ok = self.lookback_secs == 0.0
            || (self.lookback_secs.is_finite() && (4.0..=10.0).contains(&self.lookback_secs));
        if !self.lookback_secs.is_finite() || !lookback_ok {
            return Err(format!(
                "invalid value: decode.refine.lookback_secs = {}\n  note: must be 0 (off) or 4.0..=10.0 seconds",
                self.lookback_secs
            ));
        }
        if !(1..=4).contains(&self.max_refinements_per_episode) {
            return Err(format!(
                "invalid value: decode.refine.max_refinements_per_episode = {}\n  note: must be in 1..=4",
                self.max_refinements_per_episode
            ));
        }
        if !(1..=15_000).contains(&self.replay_hops_per_batch) {
            return Err(format!(
                "invalid value: decode.refine.replay_hops_per_batch = {}\n  note: must be in 1..=15000",
                self.replay_hops_per_batch
            ));
        }
        if !(1..=256).contains(&self.backlog) {
            return Err(format!(
                "invalid value: decode.refine.backlog = {}\n  note: must be in 1..=256",
                self.backlog
            ));
        }
        // MAN-645: the three learned keys, in the same single-choke-point
        // style. `<origin>` is appended by the CLI's
        // `validate_decode_config`, as for every message above. MAN-868:
        // the weights check runs on the final settings only.
        if final_settings && self.learned != LearnedMode::Off && self.learned_weights.is_none() {
            return Err(format!(
                "learned = \"{}\" needs learned_weights, the path of a .mlw weights file",
                self.learned.key()
            ));
        }
        if self.learned != LearnedMode::Off
            && (!self.enabled || self.lookback_secs < MIN_LEARNED_LOOKBACK_SECS)
        {
            return Err(format!(
                "learned = \"{}\" needs enabled = true and lookback_secs of at least {:.1}",
                self.learned.key(),
                MIN_LEARNED_LOOKBACK_SECS
            ));
        }
        if !(0.0..=1.0).contains(&self.learned_admit_below) {
            return Err(format!(
                "invalid value: decode.refine.learned_admit_below = {}\n  note: must be from 0.0 through 1.0",
                self.learned_admit_below
            ));
        }
        Ok(())
    }
}

/// MAN-645: the shortest lookback the learned reader runs with. Its
/// window reaches up to 2 s before a word's span, so a shorter retention
/// than 4 s would starve the run-up the reader re-reads.
pub const MIN_LEARNED_LOOKBACK_SECS: f64 = 4.0;

impl DecodeConfig {
    /// MAN-680 (D3): true when `self` and `other` decode identically, so
    /// ensemble members holding them can share one track manager. Every
    /// field is compared by value except the language prior, which is a
    /// trait object and counts as equal only when both hold the same `Arc`
    /// (or both hold none). The destructuring below names every field, so
    /// a new field fails to compile until it is compared here.
    pub fn same_settings(&self, other: &DecodeConfig) -> bool {
        let DecodeConfig {
            prior_enabled,
            prior,
            prior_weight,
            reading_margin,
            held_readings,
            learned_reader,
            demod,
            beam,
            flush_gap_dits,
            engine,
            evidence,
            noise,
            hsmm,
            refine_bw_hz,
            steered_frontend,
            legacy_alternatives,
            emit_key_transitions,
            turn_recheck,
            restore_final_element,
            prefix_gap,
            short_breaks,
            turn_gap_check,
            adjacent_cap,
            refine,
            speed_bank,
        } = self;
        let same_prior = match (prior, &other.prior) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        // MAN-645: the learned reader is a loaded model, so like the
        // prior it is the same model only when both hold the same `Arc`.
        let same_learned = match (learned_reader, &other.learned_reader) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        same_prior
            && same_learned
            && *prior_enabled == other.prior_enabled
            && *prior_weight == other.prior_weight
            && *reading_margin == other.reading_margin
            && *held_readings == other.held_readings
            && *demod == other.demod
            && *beam == other.beam
            && *flush_gap_dits == other.flush_gap_dits
            && *engine == other.engine
            && *evidence == other.evidence
            && *noise == other.noise
            && *hsmm == other.hsmm
            && *refine_bw_hz == other.refine_bw_hz
            && *steered_frontend == other.steered_frontend
            && *legacy_alternatives == other.legacy_alternatives
            && *emit_key_transitions == other.emit_key_transitions
            && *turn_recheck == other.turn_recheck
            && *restore_final_element == other.restore_final_element
            && *prefix_gap == other.prefix_gap
            && *short_breaks == other.short_breaks
            && *turn_gap_check == other.turn_gap_check
            && *adjacent_cap == other.adjacent_cap
            && *refine == other.refine
            && *speed_bank == other.speed_bank
    }
}

// Manual impl: a derived Default would zero flush_gap_dits.
impl Default for DecodeConfig {
    fn default() -> Self {
        DecodeConfig {
            prior_enabled: false,
            prior: None,
            prior_weight: 2.0,
            reading_margin: 3.0,
            held_readings: 4,
            learned_reader: None,
            demod: DemodConfig::default(),
            beam: BeamConfig::default(),
            flush_gap_dits: 7.0,
            engine: Engine::Legacy,
            evidence: EvidenceConfig::default(),
            noise: NoiseConfig::default(),
            hsmm: HsmmConfig::default(),
            refine_bw_hz: 0.0,
            steered_frontend: false,
            legacy_alternatives: false,
            emit_key_transitions: false,
            turn_recheck: true,
            restore_final_element: true,
            prefix_gap: true,
            short_breaks: true,
            turn_gap_check: true,
            adjacent_cap: true,
            refine: RefineConfig::default(),
            speed_bank: SpeedBankConfig::default(),
        }
    }
}

/// SPEC §5: `TrackMeta` at 1 Hz cadence. `pub` (MAN-102 review round 2,
/// finding 2) so `manta-engine`'s peak-hold reset can align to this
/// boundary directly, rather than only via `TrackMeta` actually firing --
/// see `TrackDecoder::hop_count`.
pub const META_INTERVAL_HOPS: u64 = 375;
const WPM_REPORT_DELTA: f32 = 1.0; // SPEC §5: SpeedUpdate on >= 1 WPM change
/// One-character flushed words whose closed gap lengths
/// `GapClassifier::reinit_from_flushed` rebuilds the long-gap statistics
/// from (heavy Farnsworth; see that method). The same 5-sample count the
/// pair's own init uses.
const SINGLE_FLUSH_REINIT: usize = 5;

// SPEC §2.3: 10*log10(2500/93.75) -- same bandwidth correction as
// envelope::Demod's private constant of the same name/value, applied here
// to the evidence front end's mark/noise levels for EdgeLegacy/Hsmm.
const SNR_BW_CORR_DB: f32 = 14.3;

/// MAN-202: the dit, in ms, the post-gap resync measures spaces in while the
/// tracker is not ready and no mark has been seen yet: SPEC §4.1's slowest
/// dit (8 WPM), so only a long space resynchronizes.
const WARMUP_RESYNC_DIT_MS: f32 = 150.0;
/// MAN-202: the shortest dit the warm-up resync unit may take, SPEC §4.1's
/// 60 WPM clamp (`timing.rs` `DIT_CLAMP_MS`).
const WARMUP_RESYNC_MIN_DIT_MS: f32 = 20.0;

/// MAN-612: the shortest closed silence, in ms, that may be a turn boundary
/// (another station answering on the same frequency). Below every bench
/// turn pause (`scripts/spot_bench/synth.py` draws 1.5-4.0 s) and above a
/// standard-spacing 7-dit word gap from 7 WPM up. `SenderTiming::is_pause`
/// (at least 15 dits) must also call the silence a pause; below 7 WPM that
/// is the guard that keeps ordinary word gaps from arming a recheck.
const TURN_BOUNDARY_MS: f32 = 1200.0;
/// MAN-612: the most marks a turn-boundary recheck buffers before it
/// resolves on whatever the fresh tracker has (a dah-heavy opening such as
/// `TO1P` confirms its pair at mark 6; 16 bounds the buffer).
const TURN_RECHECK_MAX_MARKS: usize = 16;
/// MAN-612: the inclusive fresh/learned dit ratio band that keeps learned
/// timing. A confirmed fresh estimate outside the band replaces it.
const TURN_CORROBORATE_RATIO: (f32, f32) = (0.8, 1.25);
/// MAN-764: a buffered inter-mark gap of this many dits (half-open) reads
/// as an element gap: nearer, on a log scale, to one dit than to three or
/// to a third (the bounds are 1/sqrt(3) and sqrt(3)). An element gap lasts
/// one dit of the sender's own timing, so a correct dit estimate finds the
/// resumed turn's element gaps near 1. A fresh pair seeded by a noise blip
/// (a dit 3x too short) finds them near 3, outside the band. A learned
/// dit 1.5x too long reads a faster answerer's character gaps near 2,
/// also outside, so they do not count for it.
const TURN_ELEMENT_GAP_DITS: (f32, f32) = (0.577_35, 1.732_05);
/// MAN-653: the factor on the selected word threshold for a gap after an
/// incomplete callsign prefix (`TrackDecoder::word_tail_is_incomplete_call`).
/// The replay prototype gave the same fixture result for 1.3 to 2.0; 1.5
/// keeps a Farnsworth-scaled sender proportional. The flush still caps it,
/// and so does `SenderTiming::prefix_raise_cap_dits` (MAN-738).
const CALLSIGN_PREFIX_WORD_SCALE: f32 = 1.5;
/// MAN-653: the one-letter callsign prefixes the scale accepts (B, F, G, I,
/// K, M, N, R, W). `S9`, `Q5` and other report shapes stay outside it.
const CALLSIGN_SINGLE_PREFIX_LETTERS: &[u8] = b"BFGIKMNRW";
/// MAN-653: a short-break candidate is a closed character gap of at least
/// this many dits.
const SHORT_BREAK_MIN_DITS: f32 = 4.0;
/// MAN-653: a candidate is at least this many times the character gaps
/// beside it (the one before only when its left glyph did not start a word).
const SHORT_BREAK_CONTRAST: f32 = 1.30;
/// MAN-653: the most two paired candidates may differ, as a duration ratio.
const SHORT_BREAK_AGREEMENT: f32 = 1.20;
/// MAN-653: the most glyphs between each candidate and the word break
/// that anchors the pair.
const SHORT_BREAK_REACH: usize = 4;
/// MAN-653: the most glyphs the stage holds before releasing them as they
/// were classified.
const SHORT_BREAK_MAX_GLYPHS: usize = 10;
/// MAN-653: the longest the stage holds text, in decoder hops (3 s).
const SHORT_BREAK_DEADLINE_HOPS: u64 = 1125;
/// MAN-698: the longest the stage holds a glyph for a callsign prefix join,
/// in decoder hops (6 s). A sender's single-mark suffix (`T`) waits in the
/// demod until the next mark, so 3 s missed both December 16 copies (3.27
/// and 3.29 s).
const PREFIX_JOIN_DEADLINE_HOPS: u64 = 2250;

/// Per-track decode glue: demod -> timing -> beam -> events. SPEC §3–§5.
pub struct TrackDecoder {
    readings: ReadingsBeam,
    track_id: u32,
    cfg: DecodeConfig,
    demod: Demod,
    evidence: Evidence,
    noise: NoiseTracker,
    edge: EdgeDemod,
    hsmm: HsmmDecoder,
    tracker: SpeedTracker,
    /// MAN-544: challengers to `tracker` and their scores (the primary is
    /// `tracker` itself). Inert at `width: 1`.
    bank: TimingBank,
    gaps: GapClassifier,
    /// Runs buffered until the tracker is ready (first 5 marks). They are
    /// drained through gap classification + beam retroactively.
    pending: Vec<Run>,
    cur_marks: Vec<f32>,
    /// MAN-820: the hops of the short key-down the debounce absorbed into
    /// the space closing the pending character, set right before the
    /// `emit_char` that space triggers and taken at its entry, so it never
    /// reaches a later character.
    final_element: Option<u32>,
    word_flushed: bool,
    /// Characters (garbles included) committed since the last word
    /// boundary; tells `check_flush` its flush closes a one-character word.
    word_chars: u32,
    /// Characters actually decoded since the last word boundary (garbles
    /// excluded). Only a gap after two or more of them confirms a Farnsworth
    /// rebuild: a garble is no evidence the preceding gap was a character
    /// gap (MAN-264).
    word_decoded: u32,
    /// MAN-653: the last three text glyphs of the current word, oldest
    /// first, uppercased ASCII; 0 where there is none. Fed with the
    /// acoustic winner by every `emit_char` path, cleared by a garble, a
    /// prosign or a non-alphanumeric glyph, and with the word state at
    /// every word boundary, flush and input loss. `process_run` reads it
    /// to keep a long gap after an incomplete callsign prefix inside the
    /// call (`word_tail_is_incomplete_call`).
    word_tail: [u8; 3],
    /// MAN-653: the corroborated short-break stage between the classifier
    /// and the event stream (`deliver_text`).
    short_breaks: ShortBreaks,
    /// MAN-653: the closed gaps `process_run` classified since the last
    /// `deliver_text`, for the short-break stage.
    gap_notes: Vec<GapNote>,
    /// MAN-653: a turn pause closed since the last `deliver_text`; the
    /// short-break stage releases what it holds.
    gap_notes_break: bool,
    /// MAN-698: a speed switch or turn replay needs a break before this
    /// delivery's glyphs.
    gap_notes_break_before: bool,
    /// Set by `check_flush` when its flush closed a one-character word: the
    /// gap's length at the flush, in ms. The rest of the gap arrives later
    /// as the space run `process_run` skips.
    single_flush_ms: Option<f32>,
    /// Closed lengths, in dit units, of the latest gaps flushed after
    /// decoded one-character words (at most `SINGLE_FLUSH_REINIT`). Cleared
    /// by a word of two or more characters or by a flushed garble; a
    /// one-character word that `classify` closes leaves it as it is.
    single_flush_gaps: Vec<f32>,
    /// The sender's learned dot/dash/gap durations (MAN-315). Legacy and
    /// EdgeLegacy only; `Hsmm` keeps its own per-token speed.
    sender: SenderTiming,
    /// Set by `check_flush`/`check_flush_edge` to the flushed gap's length
    /// so far, in ms; the remainder arrives as the space run `process_run`
    /// skips, and the sum is the word gap's closed length (MAN-315 D2). A
    /// remainder under the debounce window has no run of its own: the next
    /// mark absorbs it and this length alone is learned.
    flushed_gap_ms: Option<f32>,
    /// The `SpeedTracker::regime` `sender` was learned in (MAN-315 D7).
    sender_regime: u32,
    /// `sender.total_count()` at the last `TimingUpdate` (MAN-315 D8).
    last_timing_total: u64,
    /// A drift re-init wiped timing a `TimingUpdate` had already reported,
    /// so the next one must go out even with no new observation, or the
    /// stale update would stand as the track's last (MAN-315 D8).
    timing_reset_pending: bool,
    /// Cleared by `finish` for the space the stream ends inside: its length
    /// is a truncation, not the sender's gap, so `observe_gap` skips it.
    learn_gaps: bool,
    last_reported_wpm: Option<f32>,
    /// The centroid of the hop being pushed; `manta-engine` sets it before
    /// each `push_hop` (MAN-211).
    freq_hz: f64,
    hop_count: u64,
    last_ts: u64,
    /// SPEC v2 §2.3-derived SNR for the `EdgeLegacy`/`Hsmm` engines (the
    /// `Legacy` engine keeps using `demod.snr_2500_db()` directly). Set by
    /// `snr_from_evidence`, read by `emit_char`'s `q` and by `tick_meta`.
    last_snr: Option<f32>,
    /// [Task 8 fix, review round 2] Ring buffer of `(hop, sample_ts, snr)`
    /// recorded on every real-mark hop (see `snr_from_evidence`'s doc
    /// comment) and pruned to a fixed worst-case retention window. Used by
    /// `emit_committed` to look up the SNR nearest a commit's own
    /// `sample_ts` -- the statistically correct answer to "what was the
    /// channel like when this character was actually keyed" -- rather
    /// than a single running value that either goes stale (the
    /// pre-fix bug) or, if made a running peak instead, latches onto one
    /// outlier reading for the rest of the track's life.
    snr_history: VecDeque<(u64, u64, f32)>,
    /// Decode-error counter (aborted garble characters). SPEC §4.4.
    pub garble_count: u32,
    /// SPEC §2.3's floor-based SNR for this track, supplied by the layer
    /// that owns the gate/floor state (`manta-engine`), exactly as
    /// `freq_hz` is. `None` when a `TrackDecoder` is driven standalone
    /// (manta-decode's own tests, manta-testkit's roundtrip vectors), in
    /// which case `TrackMeta` falls back to the M0 keying-rail estimate.
    /// MAN-102.
    snr_2500_db: Option<f32>,
    /// MAN-202: set by `note_input_gap`. Runs are discarded, nothing learned
    /// and nothing assembled, until a closed space of at least a character
    /// gap resynchronizes the decoder: the first mark after an unknown gap
    /// may be truncated mid-element.
    after_gap: bool,
    /// MAN-202: unknown input gaps this decoder has been told about.
    continuity_epoch: u32,
    /// MAN-199: set only inside `push_lead_in_hop`, so `tick_meta` neither
    /// counts the hop nor moves the SPEC §5 report cadence.
    lead_in: bool,
    /// MAN-117: the `Legacy` chain's per-hop run buffer, reused across hops
    /// so `Demod::push_into` does not allocate. Empty between hops.
    runs: Vec<Run>,
    /// MAN-199: a mark run has reached `on_run`. A space before it is a
    /// truncation (the decoder started inside it) and teaches nothing.
    mark_seen: bool,
    /// MAN-202: the shortest mark fed to the tracker before readiness. The
    /// tracker's dit centroid is 0 until then, so the post-gap resync
    /// measures spaces in this instead. A complete post-gap mark lowers it
    /// too, so a gap before the first mark can still resynchronize.
    warmup_min_mark_ms: Option<f32>,
    /// MAN-202: a mark has been discarded since the last gap. The first
    /// post-gap mark may be truncated and sets no scale; later ones are whole.
    post_gap_mark_seen: bool,
    /// MAN-612: the learned speed tracker, held while a turn-boundary
    /// recheck re-estimates the resumed signal's speed on a fresh one.
    /// `Some` is the buffering mode: runs go to `pending` until
    /// `resolve_turn_recheck` keeps or replaces the learned timing.
    turn_recheck: Option<SpeedTracker>,
    /// MAN-201: the newest character decoded, held or released. See
    /// `DecoderEvent::TrackMeta::last_char_ts`.
    last_char_ts: u64,
}

impl TrackDecoder {
    /// A decoder for one track, awaiting its first samples. SPEC §5.
    pub fn new(track_id: u32, cfg: DecodeConfig) -> Self {
        let mut demod = Demod::new(cfg.demod.clone());
        if cfg.emit_key_transitions {
            demod.record_key_transitions();
        }
        let evidence = Evidence::new(cfg.evidence.clone());
        let noise = NoiseTracker::new(cfg.noise.clone());
        let edge = EdgeDemod::new(cfg.demod.debounce_ms);
        let hsmm = HsmmDecoder::new(cfg.hsmm.clone());
        // SPEC v2 §0 (Task 5, timing.rs Step 6) used to split EdgeLegacy/
        // Hsmm onto the SPEC-nominal char-gap threshold while Legacy kept a
        // lowered 1.6 deviation to compensate for Demod's envelope
        // overshoot. MAN-103 fixed that overshoot at its source, so all
        // three engines now share the same nominal threshold (timing.rs's
        // CHAR_GAP_DITS doc comment).
        let gaps = GapClassifier::new();
        let bank = TimingBank::new(cfg.speed_bank);
        TrackDecoder {
            readings: ReadingsBeam::default(),
            track_id,
            cfg,
            demod,
            evidence,
            noise,
            edge,
            hsmm,
            tracker: SpeedTracker::new(),
            bank,
            gaps,
            pending: Vec::new(),
            cur_marks: Vec::new(),
            final_element: None,
            word_flushed: false,
            word_chars: 0,
            word_decoded: 0,
            word_tail: [0; 3],
            short_breaks: ShortBreaks::new(track_id),
            gap_notes: Vec::new(),
            gap_notes_break: false,
            gap_notes_break_before: false,
            single_flush_ms: None,
            single_flush_gaps: Vec::new(),
            sender: SenderTiming::new(),
            flushed_gap_ms: None,
            sender_regime: 0,
            last_timing_total: 0,
            timing_reset_pending: false,
            learn_gaps: true,
            last_reported_wpm: None,
            freq_hz: 0.0,
            hop_count: 0,
            last_ts: 0,
            last_snr: None,
            snr_history: VecDeque::new(),
            garble_count: 0,
            snr_2500_db: None,
            after_gap: false,
            continuity_epoch: 0,
            lead_in: false,
            runs: Vec::new(),
            mark_seen: false,
            warmup_min_mark_ms: None,
            post_gap_mark_seen: false,
            last_char_ts: 0,
            turn_recheck: None,
        }
    }

    /// Set the track's absolute RF frequency, reported in TrackMeta events. SPEC §5.
    /// `manta-engine` calls it before each `push_hop` with that hop's
    /// centroid, so a `TrackMeta` pairs the frequency with the same hop's
    /// `sample_ts` (MAN-211).
    pub fn set_freq_hz(&mut self, hz: f64) {
        self.freq_hz = hz;
    }

    /// Set the track's floor-based SNR in the 2500 Hz reference bandwidth,
    /// reported in TrackMeta events. SPEC §2.3/§5. See `set_freq_hz` for why
    /// this is pushed down from `manta-engine` rather than computed here:
    /// the noise floor and gate live one crate above this one. MAN-102.
    /// Consumed by every engine (see `tick_meta`) as the peak-held reported
    /// *value* -- `last_snr` (via `snr_from_evidence`) is `EdgeLegacy`/
    /// `Hsmm`'s own SPEC v2 §2.3 evidence-derived estimate, but it is a
    /// single running instantaneous reading, not peak-held, and can swing
    /// tens of dB within one message the same way `Legacy`'s keying-rail
    /// ratio does; `tick_meta` uses it only as the presence gate (Codex
    /// review, PR #134 round 2) -- `self.snr_2500_db.is_some()` on every
    /// engine once `manta-engine` has pushed at least one hop.
    pub fn set_snr_2500_db(&mut self, snr_2500_db: f32) {
        self.snr_2500_db = Some(snr_2500_db);
    }

    /// MAN-493: seed this track's speed tracker with a truth WPM, the
    /// `known-timing` oracle-bypass experiment's entry point. No
    /// production caller. Refused (`false`, no state change) under
    /// `Engine::Hsmm`, whose speed comes from `HsmmDecoder::best_u`
    /// (`feed_hsmm_hop`) and never through `SpeedTracker`. Otherwise the
    /// tracker is seeded and the demod's dit-dependent thresholds see the
    /// seed immediately -- the same push `on_run`'s warmup completion
    /// makes -- so the decoder never buffers runs against a truth it
    /// already knows.
    pub fn seed_speed_wpm(&mut self, wpm: f32) -> bool {
        if matches!(self.cfg.engine, Engine::Hsmm) {
            return false;
        }
        self.tracker.seed_wpm(wpm);
        self.bank.clear();
        self.demod.set_dit_ms(self.tracker.mu_dit_ms());
        true
    }

    /// MAN-544: the speed/timing hypothesis bank, for tests and the spike
    /// harness. Not an event field.
    #[doc(hidden)]
    pub fn speed_bank(&self) -> &TimingBank {
        &self.bank
    }

    /// Hops fed to this decoder so far. `manta-engine`'s peak-hold reset
    /// checks `hop_count() % META_INTERVAL_HOPS == 0` to detect the SPEC §5
    /// reporting boundary independent of whether it actually produced a
    /// `TrackMeta` -- it does not while `!self.demod.running()` (pre-init/
    /// retrying, SPEC §3.2), and without this the peak window was
    /// unbounded for however long init takes instead of one interval
    /// (MAN-102 review round 2, finding 2).
    pub fn hop_count(&self) -> u64 {
        self.hop_count
    }

    /// MAN-208: seeds the speed tracker with an explicit WPM estimate
    /// before the first hop, so a refinement replay under a
    /// timing-hypothesis configuration starts from the seeded scale
    /// instead of the bootstrap. Reuses MAN-493's seed
    /// (`seed_speed_wpm`: the seed stays uncorroborated, so contradicting
    /// marks can still re-anchor it). A no-op once marks have made the
    /// tracker ready -- the sender's own marks always outrank the seed --
    /// and under `Engine::Hsmm`, which never reads `SpeedTracker`.
    pub fn set_initial_wpm(&mut self, wpm: f32) {
        if !self.tracker.ready() {
            let _ = self.seed_speed_wpm(wpm);
        }
    }

    /// MAN-202: how many unknown input gaps `note_input_gap` has applied to
    /// this decoder. An internal counter for tests and diagnostics, not an
    /// event field.
    pub fn continuity_epoch(&self) -> u32 {
        self.continuity_epoch
    }

    /// MAN-202: the input stream lost samples of unknown count between the
    /// last hop pushed and the next one. Invalidates this decoder's
    /// continuity-dependent state, so no run that spans the loss is read as
    /// the sender's timing and no character or word is spliced across it:
    ///
    /// - `Demod`'s held run is debounce-confirmed before the loss, so it is
    ///   processed as a normal run first; the open run and the fade run span
    ///   the loss and are dropped; an init window restarts.
    /// - The marks of the character in progress are emitted only when the
    ///   open space had already reached a character gap before the loss;
    ///   otherwise they are dropped. The boundary must be observed, not
    ///   inferred from the gap.
    /// - A word with committed characters is closed with a `WordBoundary`
    ///   at the last pre-gap hop, as `finish` closes a trailing word.
    /// - Warm-up `pending` runs and the flushed-gap lengths are cleared, so
    ///   nothing replays or learns across the loss.
    /// - Runs after the loss are discarded until a space of at least a
    ///   character gap closes (resync).
    /// - The speed tracker, gap classifier, sender timing, rails, noise
    ///   tracker, SNR history and hop count are sender properties, not
    ///   continuity, and are kept.
    ///
    /// `EdgeLegacy` and `Hsmm` rebuild their buffered front ends (`Evidence`,
    /// `EdgeDemod`, and `HsmmDecoder` for `Hsmm`) from the config, forcing
    /// nothing; `EdgeLegacy` then applies the same run-level steps, `Hsmm`
    /// has no post-gap resync yet (MAN-202 D9).
    pub fn note_input_gap(&mut self) -> Vec<DecoderEvent> {
        let mut events = Vec::new();
        match self.cfg.engine {
            Engine::Legacy => {
                if let Some(run) = self.demod.take_held() {
                    self.on_run(run, &mut events);
                }
                let open_space = self
                    .demod
                    .open_space_hops()
                    .zip(self.demod.open_space_start_ts());
                self.break_run_level_state(open_space, &mut events);
                self.demod.break_continuity();
            }
            Engine::EdgeLegacy => {
                // `EdgeDemod` keeps its held run one flip behind `open`, as
                // `Demod` does. `finish` hands back `[held?, open]` when
                // `open` is confirmed, or `held` with a short `open` merged
                // in: the held run is confirmed and processed; an open mark
                // spans the loss and is dropped; an open space only dates
                // the character boundary.
                let open_space = self.edge.open_space();
                let mut runs = self.edge.finish();
                let mut boundary = None;
                match runs.last() {
                    Some(r) if !r.mark && open_space.is_some_and(|(_, ts)| ts == r.start_ts) => {
                        boundary = open_space;
                        runs.pop();
                    }
                    // `open` is never `None` while `held` is set, so a
                    // trailing mark with no open space is the open mark.
                    Some(r) if r.mark && open_space.is_none() => {
                        runs.pop();
                    }
                    _ => {}
                }
                for run in runs {
                    self.on_run(run, &mut events);
                }
                self.rebuild_evidence();
                self.edge = EdgeDemod::new(self.cfg.demod.debounce_ms);
                self.break_run_level_state(boundary, &mut events);
            }
            Engine::Hsmm => {
                self.rebuild_evidence();
                self.hsmm = HsmmDecoder::new(self.cfg.hsmm.clone());
                self.continuity_epoch = self.continuity_epoch.wrapping_add(1);
            }
        }
        self.deliver_text(&mut events, 0, true);
        events
    }

    /// MAN-202: a fresh `Evidence` front end. Its hop index restarts at 0, so
    /// `snr_history`, keyed and pruned by that index, restarts with it; no
    /// commit can reference a pre-gap hop once the front end is rebuilt.
    fn rebuild_evidence(&mut self) {
        self.evidence = Evidence::new(self.cfg.evidence.clone());
        self.snr_history.clear();
    }

    /// MAN-202: the run-level steps of `note_input_gap` the `Legacy` and
    /// `EdgeLegacy` engines share. `open_space` is the front end's open
    /// space `(hops, start_ts)` at the loss, if one was open.
    fn break_run_level_state(
        &mut self,
        open_space: Option<(u32, u64)>,
        events: &mut Vec<DecoderEvent>,
    ) {
        // MAN-612: a turn recheck does not span the loss; its buffered runs
        // came before it and decode as the live path would have.
        self.resolve_turn_recheck(false, events);
        if self.tracker.ready() && !self.cur_marks.is_empty() {
            if let Some((hops, ts)) = open_space {
                if self.reaches_char_gap(hops) {
                    // The boundary was observed before the loss; its
                    // truncated length teaches nothing.
                    self.emit_char(ts, events);
                }
            }
        }
        self.cur_marks.clear();
        if !self.word_flushed && self.word_chars > 0 {
            let ts = self.last_ts;
            self.settle_readings(ts, events);
            events.push(DecoderEvent::word_boundary(self.track_id, ts));
            self.word_flushed = true;
        }
        self.word_chars = 0;
        self.word_decoded = 0;
        self.word_tail = [0; 3];
        self.flushed_gap_ms = None;
        self.single_flush_ms = None;
        self.pending.clear();
        self.bank.clear();
        self.after_gap = true;
        self.post_gap_mark_seen = false;
        self.continuity_epoch = self.continuity_epoch.wrapping_add(1);
    }

    /// MAN-202: whether a space `hops` long is at least a character gap, as
    /// `GapClassifier::classify` would say, on a scratch copy: `classify`
    /// folds long gaps into the Farnsworth statistics, and a space cut by an
    /// unknown gap must teach nothing.
    /// Before readiness the tracker's centroid is 0, so the unit is the
    /// shortest whole mark seen so far, before or after the gap
    /// (`WARMUP_RESYNC_DIT_MS` with none).
    fn reaches_char_gap(&self, hops: u32) -> bool {
        let ms = hops as f32 * HOP_MS as f32;
        let unit = if self.tracker.ready() {
            self.gap_unit_ms()
        } else {
            // Clamped to SPEC §4.1's fastest dit (60 WPM): a one- or two-hop
            // noise blip seen in warm-up must not shrink the unit so far
            // that an element space reads as a character gap.
            self.warmup_min_mark_ms
                .unwrap_or(WARMUP_RESYNC_DIT_MS)
                .max(WARMUP_RESYNC_MIN_DIT_MS)
        };
        self.gaps.clone().classify(ms, unit) != GapClass::InterElement
    }

    /// MAN-118: the `Legacy` engine's keying-rail ratio (`Demod::rail_ratio`),
    /// for the daemon's `manta_track_rail_ratio` histogram. `None` before
    /// the rails initialize, and always for `EdgeLegacy`/`Hsmm`, whose front
    /// ends have no `Demod` rails.
    pub fn rail_ratio(&self) -> Option<f32> {
        if self.cfg.engine == Engine::Legacy {
            self.demod.rail_ratio()
        } else {
            None
        }
    }

    /// MAN-199: one hop recorded before this decoder's track was promoted
    /// (or, for a woken DORMANT track, before the wake). It feeds the front
    /// end, timing and character assembly exactly as `push_hop` does, but is
    /// not counted in `hop_count`: the SPEC §5 report cadence and the
    /// engine's peak-hold window stay anchored to the track's
    /// post-promotion hops.
    pub fn push_lead_in_hop(
        &mut self,
        amp: f32,
        power: f32,
        spectral_ref_power: Option<f32>,
        sample_ts: u64,
    ) -> Vec<DecoderEvent> {
        let mut events = Vec::new();
        self.push_lead_in_hop_into(amp, power, spectral_ref_power, sample_ts, &mut events);
        events
    }

    /// [`TrackDecoder::push_lead_in_hop`], appending its events to `out`.
    /// Appends; never reads or clears `out` (MAN-117).
    pub fn push_lead_in_hop_into(
        &mut self,
        amp: f32,
        power: f32,
        spectral_ref_power: Option<f32>,
        sample_ts: u64,
        out: &mut Vec<DecoderEvent>,
    ) {
        self.lead_in = true;
        self.push_hop_into(amp, power, spectral_ref_power, sample_ts, out);
        self.lead_in = false;
    }

    /// One hop: linear amplitude, linear power, optional spectral noise
    /// reference power (SPEC v2 §2.2), input sample counter.
    pub fn push_hop(
        &mut self,
        amp: f32,
        power: f32,
        spectral_ref_power: Option<f32>,
        sample_ts: u64,
    ) -> Vec<DecoderEvent> {
        let mut events = Vec::new();
        self.push_hop_into(amp, power, spectral_ref_power, sample_ts, &mut events);
        events
    }

    /// [`TrackDecoder::push_hop`], appending its events to `out` so the
    /// engine's decoder pool can reuse one buffer (MAN-117). Appends; never
    /// reads or clears `out`.
    pub fn push_hop_into(
        &mut self,
        amp: f32,
        power: f32,
        spectral_ref_power: Option<f32>,
        sample_ts: u64,
        out: &mut Vec<DecoderEvent>,
    ) {
        self.last_ts = sample_ts;
        let start = out.len();
        match self.cfg.engine {
            Engine::Legacy => self.push_envelope_legacy(amp, sample_ts, out),
            Engine::EdgeLegacy => {
                let n = self.noise.push(power, spectral_ref_power).max(1e-18).sqrt();
                // Codex review, PR #161 round 9: `push` can now return more
                // than one eligible center per input sample (a shrinking
                // hold window draining its backlog) -- see
                // `Evidence::push`'s doc comment.
                for ev in self.evidence.push(amp, n, sample_ts) {
                    self.snr_from_evidence(&ev);
                    for run in self.edge.push(&ev) {
                        self.on_run(run, out);
                    }
                    self.check_flush_edge(out);
                }
                self.tick_meta(out);
            }
            Engine::Hsmm => {
                // Task 8
                out.extend(self.push_hop_hsmm(amp, power, spectral_ref_power, sample_ts));
            }
        }
        self.short_breaks.hops = self.short_breaks.hops.wrapping_add(1);
        self.deliver_text(out, start, false);
    }

    /// Feed one envelope sample at 375 Hz; returns any events it produced. SPEC §3–§5.
    pub fn push_envelope(&mut self, a: f32, sample_ts: u64) -> Vec<DecoderEvent> {
        self.push_hop(a, a * a, None, sample_ts)
    }

    /// The `Legacy` engine's demod -> timing -> beam chain, appending to
    /// `events`. SPEC §3–§5. The runs go through the reused `self.runs`
    /// buffer (MAN-117).
    fn push_envelope_legacy(&mut self, a: f32, sample_ts: u64, events: &mut Vec<DecoderEvent>) {
        self.last_ts = sample_ts;
        let mut runs = std::mem::take(&mut self.runs);
        self.demod.push_into(a, sample_ts, &mut runs);
        if self.cfg.emit_key_transitions {
            // MAN-608: before this hop's runs, so a replay reads each
            // transition ahead of the decode it causes.
            for (ts, key_down, first) in self.demod.take_key_transitions() {
                events.push(DecoderEvent::KeyTransition {
                    track_id: self.track_id,
                    sample_ts: ts,
                    key_down,
                    first,
                });
            }
        }
        for run in runs.drain(..) {
            self.on_run(run, events);
        }
        self.runs = runs;
        self.check_flush(events);
        self.tick_meta(events);
    }

    /// The `Hsmm` engine's evidence -> token-passing -> commit chain. SPEC v2 §4.
    fn push_hop_hsmm(
        &mut self,
        amp: f32,
        power: f32,
        spectral_ref_power: Option<f32>,
        sample_ts: u64,
    ) -> Vec<DecoderEvent> {
        let n = self.noise.push(power, spectral_ref_power).max(1e-18).sqrt();
        let mut events = Vec::new();
        // Codex review, PR #161 round 11 (amended by MAN-190): round 9's
        // fix (letting `push` return multiple eligible centers per input
        // sample) eagerly materialized the whole newly-eligible batch
        // using a single, START-of-call `h` -- so even though this loop
        // calls `set_u_ref` after every returned hop, a speed change
        // mid-batch never actually affected any LATER hop already in that
        // same batch, only hops from the NEXT input sample onward. Using
        // `record` + `drain_one` instead re-checks the live `h` on every
        // single computed hop. Since MAN-190 each returned hop t was
        // computed together with its still-pending successor t+1 (whose
        // actual sign finalized t's anchor), the feedback applied here
        // first affects the computation of hop t+2 -- before the next
        // UNCOMPUTED hop, never rewriting the pending one.
        self.evidence.record(amp, n, sample_ts);
        while let Some(ev) = self.evidence.drain_one() {
            self.feed_hsmm_hop(ev, &mut events);
        }
        self.tick_meta(&mut events);
        events
    }

    /// Process one finalized evidence hop through the `Hsmm` engine and
    /// apply the per-hop speed feedback (MAN-190 factored this sequence
    /// out of `push_hop_hsmm` and `finish`'s `Engine::Hsmm` branch so the
    /// live and EOF paths cannot drift): record SNR history keyed by the
    /// hop's own timestamp, push it into the token decoder and emit any
    /// committed entries, then feed the best live speed hypothesis back
    /// into the evidence window -- which, per `set_u_ref`'s contract,
    /// first affects the next hop Evidence has not computed yet. Never
    /// move the `set_u_ref` call outside the drain loops that call this.
    ///
    /// Codex review, PR #161 round 6: the `report_wpm` half matters as
    /// much in the EOF loop as live -- `hsmm.finish()` clears the live
    /// token set (so nothing downstream can recover the speed from it)
    /// and `flush_final_speed` only ever reads the Legacy-only
    /// `SpeedTracker`, so a short recording's first usable Hsmm speed
    /// estimate (or a late change) would emit no `SpeedUpdate` at all
    /// without it.
    fn feed_hsmm_hop(&mut self, ev: HopEvidence, events: &mut Vec<DecoderEvent>) {
        self.snr_from_evidence(&ev);
        for c in self.hsmm.push(&ev) {
            self.emit_committed(c, events);
        }
        if let Some(u) = self.hsmm.best_u() {
            self.evidence.set_u_ref(u);
            self.report_wpm(450.0 / u, events);
        }
    }

    /// Translate one `hsmm::Committed` entry into a `DecoderEvent`, applying
    /// the same SPEC §4.5 `q` confidence scaling `emit_char` uses.
    ///
    /// [Task 8 fix, review round 2] Reads the `snr_history` ring buffer at
    /// `c.sample_ts` (the instant the underlying marks were actually
    /// keyed), not `self.last_snr` (the instant of this *commit*, which
    /// can land many hops later under SPEC v2 §4.8's partial traceback --
    /// see `snr_from_evidence`'s doc comment) and not a running peak
    /// (rejected: a single outlier during a `present` hop would
    /// permanently pin confidence scaling at a value the channel never
    /// sustained, for the rest of the track's life).
    fn emit_committed(&mut self, c: Committed, events: &mut Vec<DecoderEvent>) {
        let q = self
            .snr_near(c.sample_ts)
            .map(|s| (s / 20.0).clamp(0.3, 1.0))
            .unwrap_or(1.0);
        match c.glyph {
            Some(glyph) => events.push(DecoderEvent::CharDecoded {
                track_id: self.track_id,
                sample_ts: c.sample_ts,
                glyph,
                confidence: c.confidence * q,
                alternatives: c.alternatives,
                restored: None,
            }),
            None => events.push(DecoderEvent::WordBoundary {
                track_id: self.track_id,
                sample_ts: c.sample_ts,
                confidence: c.confidence * q,
            }),
        }
    }

    /// SPEC §5: SpeedUpdate on >= 1 WPM change, factored out of `process_run`
    /// so the `Hsmm` engine (whose speed comes from `HsmmDecoder::best_u`,
    /// not `SpeedTracker`) can reuse the same reporting rule.
    fn report_wpm(&mut self, w: f32, events: &mut Vec<DecoderEvent>) {
        let report = match self.last_reported_wpm {
            None => true,
            Some(prev) => (w - prev).abs() >= WPM_REPORT_DELTA,
        };
        if report {
            self.last_reported_wpm = Some(w);
            events.push(DecoderEvent::SpeedUpdate {
                track_id: self.track_id,
                wpm: w,
            });
        }
    }

    /// SPEC §5: TrackMeta at the 1 Hz cadence. Every engine prefers the
    /// engine-supplied floor-based SPEC §2.3 peak-hold estimate
    /// (`snr_2500_db`, pushed down by `manta-engine`, MAN-102) as the
    /// reported *value*; each engine's own local estimate is used only as
    /// its presence gate and standalone-driven fallback (`TrackDecoder`
    /// exercised outside `manta-engine`, e.g. this crate's own unit tests
    /// and `manta-testkit`'s roundtrip vectors, where `snr_2500_db` is
    /// never set). `EdgeLegacy`/`Hsmm`'s `last_snr` is a single running
    /// instantaneous SPEC v2 §2.3 evidence-derived reading, not peak-held,
    /// and can swing tens of dB within one message the same way `Legacy`'s
    /// keying-rail ratio does -- reporting it directly reintroduced
    /// MAN-102's own miscalibration for those two engines (Codex review,
    /// PR #134 round 2).
    fn tick_meta(&mut self, events: &mut Vec<DecoderEvent>) {
        // MAN-199: a lead-in hop is not one of the track's reporting hops.
        if self.lead_in {
            return;
        }
        self.hop_count += 1;
        if self.hop_count.is_multiple_of(META_INTERVAL_HOPS) {
            let snr = if self.cfg.engine == Engine::Legacy {
                // MAN-102 review round 1, finding 1: `self.demod.running()`
                // is the real presence gate here -- it is what used to keep
                // a never-keyed track (steady carrier, birdie, tuning note)
                // from emitting `TrackMeta` at all, since the old code read
                // presence straight off `self.demod.snr_2500_db()`, which
                // returns `None` exactly when `!running()`. Falling back to
                // `self.demod.snr_2500_db()` for the *value* without first
                // checking `running()` let an engine-supplied
                // `self.snr_2500_db` (always `Some` in production --
                // `manta-engine` calls `set_snr_2500_db` on every queued
                // hop) bypass that gate entirely. `running()` being true
                // guarantees `self.demod.snr_2500_db()` is `Some`, so the
                // `or_else` fallback always yields a value once we're past
                // this check.
                if self.demod.running() {
                    self.snr_2500_db.or_else(|| self.demod.snr_2500_db())
                } else {
                    None
                }
            } else {
                // `last_snr.is_some()` is the presence gate (evidence has
                // been seen at least once) -- same role `running()` plays
                // for `Legacy`. The reported *value* prefers the engine-
                // supplied peak-hold, falling back to the instantaneous
                // `last_snr` only when this decoder is driven standalone.
                self.last_snr.and(self.snr_2500_db.or(self.last_snr))
            };
            if let Some(snr) = snr {
                events.push(DecoderEvent::TrackMeta {
                    track_id: self.track_id,
                    sample_ts: self.last_ts,
                    snr_2500_db: snr,
                    freq_hz: self.freq_hz,
                    last_char_ts: self.last_char_ts,
                });
            }
            self.emit_timing(events);
        }
    }

    /// SPEC §5 `TimingUpdate` (MAN-315 D8): the sender's learned timing,
    /// on the `TrackMeta` cadence and at track finish, only when a class
    /// gained an observation since the last one or a drift re-init wiped
    /// timing already reported. Never for `Hsmm`, which does not feed
    /// `sender`.
    fn emit_timing(&mut self, events: &mut Vec<DecoderEvent>) {
        let total = self.sender.total_count();
        if self.cfg.engine == Engine::Hsmm
            || !self.tracker.ready()
            || (total <= self.last_timing_total && !self.timing_reset_pending)
        {
            return;
        }
        self.last_timing_total = total;
        self.timing_reset_pending = false;
        events.push(DecoderEvent::TimingUpdate {
            track_id: self.track_id,
            sample_ts: self.last_ts,
            timing: self.sender.estimates(self.tracker.dit_estimate_ms()),
        });
    }

    /// SPEC v2 §2.3: SNR from the evidence front end's own mark/noise
    /// levels, `20*log10(mark_level/noise_level) - 14.3` (same bandwidth
    /// correction as `envelope::Demod::snr_2500_db`).
    ///
    /// [Task 8 fix, execution 2026-09-09]: two follow-on findings from
    /// wiring `Hsmm`'s `emit_committed` onto this pre-existing (Task 5)
    /// estimate, both stemming from the same root cause -- `last_snr` is
    /// an *instantaneous* read, fine for `EdgeLegacy`'s synchronous
    /// `emit_char` (fired right as each character's own gap is
    /// classified, so `last_snr` is never far from a real mark) but a
    /// poor fit for `Hsmm`'s partial-traceback commit (SPEC v2 §4.8),
    /// which is *not* synchronous: a consensus or forced commit for a
    /// character can land many hops into the *following* gap or silence.
    ///
    /// 1. Only update while `ev.present` (a real mark is keyed) --
    ///    `HopEvidence::mark_level` is a legitimate, small local peak even
    ///    during a confirmed-silent hop (SPEC v2 §1.2's centered-max
    ///    window just isn't seeing a mark nearby), so an unconditionally
    ///    updated estimate reads deeply negative deep into a trailing
    ///    silence (observed: -26.9 dB by the time a final "U" committed).
    ///    This also means `last_snr` stays `None` -- and `tick_meta`
    ///    correspondingly emits no `TrackMeta` at all -- until the track's
    ///    first real mark is observed, instead of firing immediately with
    ///    a nonsensical negative-SNR reading against a still-silent
    ///    channel; `TrackMeta` still arrives normally from that point on
    ///    (never permanently suppressed, verified by
    ///    `edge_legacy_track_meta_arrives_once_evidence_exists`), and its
    ///    per-hop value keeps genuinely degrading/recovering with the
    ///    channel exactly as before, unaffected by the `snr_history` fix
    ///    below.
    /// 2. Even gated to real marks, `NoiseTracker`'s own `noise_window_ms`
    ///    (1500 ms, SPEC v2 §2's calibrated default) is far shorter than
    ///    this test's whole message: an early, fully-settled low sample
    ///    (this scene's cold-start lead-in) ages out of that rolling
    ///    window well before the message ends, and every later real gap
    ///    (13-91 hops) is too brief for the 40 ms EMA to settle back down
    ///    to the same floor -- so `last_snr` itself genuinely degrades
    ///    over the course of one message (observed: 23.5 dB for the first
    ///    two characters, ~9.6 dB by mid-message), not from a bug in this
    ///    function but from `NoiseTracker`'s window being tuned for
    ///    ongoing-track noise tracking, not for holding a single
    ///    early-message best estimate for the rest of a long message.
    ///
    /// `snr_history` (a small ring buffer of every reading taken while
    /// `present`, looked up by `emit_committed` at each commit's own
    /// `sample_ts`) fixes both for `Hsmm`'s confidence scaling without
    /// touching `last_snr` itself -- `tick_meta`'s `TrackMeta` reporting
    /// keeps reading the instantaneous `last_snr`, whose only behavior
    /// change from Task 5 is finding 1 above (no reading, hence no
    /// `TrackMeta`, before the first real mark).
    fn snr_from_evidence(&mut self, ev: &HopEvidence) {
        if !ev.present {
            return;
        }
        let snr = 20.0 * (ev.mark_level / ev.noise_level.max(1e-18)).log10() - SNR_BW_CORR_DB;
        self.last_snr = Some(snr);
        self.snr_history.push_back((ev.hop, ev.sample_ts, snr));
        // Bound retention to the largest window `HsmmDecoder`'s own anchors
        // could ever use (SPEC v2 §4.6's `80 * u_max` hops), computed from
        // the static config ceiling -- not the live, transiently-wrong
        // tracked speed -- so this always covers every `sample_ts` a
        // commit could still reference.
        let prune_hops = (80.0 * self.cfg.hsmm.u_max).ceil() as u64;
        while let Some(&(h, _, _)) = self.snr_history.front() {
            if ev.hop - h > prune_hops {
                self.snr_history.pop_front();
            } else {
                break;
            }
        }
    }

    /// The `snr_history` reading nearest `sample_ts` (SPEC v2 §4.5's `q`
    /// input for `Hsmm`, see `emit_committed`'s doc comment), or `None` if
    /// no mark has ever been observed.
    fn snr_near(&self, sample_ts: u64) -> Option<f32> {
        self.snr_history
            .iter()
            .min_by_key(|&&(_, ts, _)| ts.abs_diff(sample_ts))
            .map(|&(_, _, snr)| snr)
    }

    /// End of stream: flush the demod and any open character/word. SPEC §5.
    ///
    /// The three engines have disjoint front ends -- `Legacy`'s `demod`,
    /// `EdgeLegacy`'s `evidence` + `edge`, `Hsmm`'s `evidence` + `hsmm` --
    /// so this must branch on all three explicitly. A two-way
    /// `EdgeLegacy`-vs-`else` split (as the pre-Task-8 code had, when
    /// `Hsmm` was unreachable) silently drains `Hsmm`'s unused `demod`
    /// instead of flushing its real `evidence`/`hsmm` state, dropping
    /// every uncommitted token at end of stream.
    ///
    /// Only valid where a genuine, sustained on-air gap has actually been
    /// observed (stream EOF, or manta-engine's HangExpired/Silent
    /// closures) -- see `finish_speed_only` for closures that are pure
    /// track bookkeeping instead (Merged/Evicted), where forcing an
    /// in-progress mark sequence to resolve would fabricate content.
    /// **MAN-271:** this is also the one place the speed tracker may
    /// bootstrap its mark clusters below the 5-mark quorum -- a short
    /// single transmission (2-4 decoder marks) replays its buffered runs
    /// and decodes here instead of emitting nothing.
    /// **Engine caveat (MAN-166/MAN-169 merge, 2026-09-09):**
    /// `finish_speed_only` below was authored against `Legacy`'s
    /// `self.demod`/`self.tracker` only and does not yet branch per engine
    /// the way `finish`/`push_hop` do -- see that function's own doc
    /// comment.
    pub fn finish(&mut self) -> Vec<DecoderEvent> {
        let mut events = Vec::new();
        match self.cfg.engine {
            Engine::Legacy => {
                let runs = self.demod.finish();
                self.finish_runs(runs, &mut events);
            }
            Engine::EdgeLegacy => {
                for ev in self.evidence.flush() {
                    self.snr_from_evidence(&ev);
                    for run in self.edge.push(&ev) {
                        self.on_run(run, &mut events);
                    }
                }
                let runs = self.edge.finish();
                self.finish_runs(runs, &mut events);
            }
            Engine::Hsmm => {
                // Codex review, PR #161 round 4 (amended by MAN-190): drain
                // one hop at a time (`flush_one`, not the eager `flush()`)
                // and apply `best_u()` -> `set_u_ref()` after each, exactly
                // matching `push_hop_hsmm`'s live-path feedback loop (now
                // via the shared `feed_hsmm_hop`) -- see
                // `Evidence::flush_one`'s doc comment for why the eager
                // batch drain let the tail run against a stale hold
                // window instead of adapting to a genuine late speed
                // change. `flush_one` also releases the terminal pending
                // hop through this same sequence (base anchor only, no
                // synthetic successor), so every real hop reaches HSMM
                // before `hsmm.finish()` forces the final commitment.
                while let Some(ev) = self.evidence.flush_one() {
                    self.feed_hsmm_hop(ev, &mut events);
                }
                for c in self.hsmm.finish() {
                    self.emit_committed(c, &mut events);
                }
            }
        }
        // MAN-271 (SPEC §4.1 [DEVIATION]): a short single transmission can
        // end with the tracker still under its 5-mark quorum and every run
        // buffered in `pending` -- zero characters for a real, decodable
        // signal (a 2-character text at 34-39 WPM loses its leading
        // element(s) to promotion and arrives as 2-4 marks). At a genuine
        // end-of-signal (this function; see its doc comment) bootstrap the
        // clusters from the marks that did arrive and replay the buffer
        // through the ordinary pipeline. The stream ends inside the
        // trailing space, so that space teaches the sender timing nothing
        // -- the same `finish_runs` rule (MAN-315).
        // `finish_speed_only` never runs this.
        // MAN-612: a turn recheck still buffering at end-of-signal resolves
        // here, before the bootstrap below: the restored (or adopted)
        // tracker is ready, so a 2-4 mark resumption decodes through it.
        self.resolve_turn_recheck(true, &mut events);
        if !self.tracker.ready() && self.tracker.bootstrap() {
            let drained = std::mem::take(&mut self.pending);
            let last = drained.len().saturating_sub(1);
            for (i, r) in drained.into_iter().enumerate() {
                // MAN-315: the space the stream ends inside is a truncation.
                self.learn_gaps = !(i == last && !r.mark);
                self.process_run(r, false, &mut events);
            }
            self.learn_gaps = true;
            // As on the 5-mark readiness path (MAN-265): the bootstrap
            // seeded wpm_ema from marks alone; the replay just taught the
            // element gaps, so report the gap-corrected speed.
            self.tracker.reseed_wpm_after_warmup();
        }
        if !self.cur_marks.is_empty() && self.tracker.ready() {
            let ts = self.last_ts;
            self.emit_char(ts, &mut events);
            if !self.word_flushed {
                self.settle_readings(ts, &mut events);
                events.push(DecoderEvent::word_boundary(self.track_id, ts));
            }
        }
        self.settle_readings(self.last_ts, &mut events);
        self.flush_final_speed(&mut events);
        self.emit_timing(&mut events);
        self.deliver_text(&mut events, 0, true);
        events
    }

    /// Process the runs a demod's `finish` closed. The stream ends inside a
    /// trailing space, so that space's length teaches the sender timing
    /// nothing (MAN-315); it is still classified as before.
    fn finish_runs(&mut self, runs: Vec<Run>, events: &mut Vec<DecoderEvent>) {
        let last = runs.len().saturating_sub(1);
        for (i, run) in runs.into_iter().enumerate() {
            self.learn_gaps = !(i == last && !run.mark);
            self.on_run(run, events);
        }
        self.learn_gaps = true;
    }

    /// Codex review on PR #154, round 7: a track closed via Merged/Evicted
    /// (manta-engine::track.rs) is pure bookkeeping -- the RF signal could
    /// still be genuinely mid-character at that instant, unlike a real
    /// end-of-signal where a sustained real gap has already been
    /// observed. `finish()` forces `Demod` to close its currently-open
    /// run (mark OR space, whatever's mid-flight) and any accumulated
    /// `cur_marks` to resolve into a character -- correct for a genuine
    /// trailing gap, but fabricating one here previously let a mid-
    /// character merge/eviction manufacture a synthetic character (e.g.
    /// "T", forming the exact `<call> T` Beacon pattern from noise) out
    /// of an in-progress, unconfirmed mark. This variant reports only the
    /// speed estimate from marks ALREADY fully confirmed by ordinary
    /// `push_envelope` calls -- no forced closure of anything still open.
    ///
    /// **Engine caveat (MAN-166/MAN-169 merge, 2026-09-09):** this reads
    /// `self.demod` and `self.tracker`, both `Legacy`-only state (see
    /// `finish`'s doc comment for the full three-way engine split) --
    /// under `EdgeLegacy`/`Hsmm` this silently does nothing (no held-run
    /// flush, `self.tracker.wpm()` is always `None` since those engines
    /// never feed it) rather than reporting a genuine final speed. Zero
    /// production impact today since `decode.engine` defaults `Legacy`
    /// (MAN-169), but this needs a matching per-engine branch (the
    /// `EdgeLegacy`/`Hsmm`-appropriate notion of "already confirmed,
    /// nothing forced" -- `self.edge`'s held state / `HsmmDecoder`'s
    /// current `best_u` without forcing a token to commit) before either
    /// engine can safely go to production; the PR #154 Beacon-WPM
    /// plausibility check this exists for silently loses its Merged/
    /// Evicted-closure protection under those engines until it's added.
    /// See MAN-169's comment thread for tracking.
    pub fn finish_speed_only(&mut self) -> Vec<DecoderEvent> {
        let mut events = Vec::new();
        // `held` has already passed its own debounce confirmation --
        // genuinely observed data, unlike `open` (still accumulating,
        // could yet be an unconfirmed short blip). Safe to process
        // through the ordinary (not forcing) run pipeline once nothing
        // more will ever arrive for this decoder (round 8: without this,
        // a mark/space fully confirmed just before a merge/eviction could
        // sit unprocessed, leaving the "final" WPM stale on the wrong
        // side of a consumer's cutoff even after `pending` was drained).
        if let Some(run) = self.demod.take_held() {
            self.on_run(run, &mut events);
        }
        // MAN-612: the buffered runs of a turn recheck are closed, confirmed
        // runs the live path would already have processed.
        self.resolve_turn_recheck(false, &mut events);
        self.flush_final_speed(&mut events);
        self.emit_timing(&mut events);
        self.deliver_text(&mut events, 0, true);
        events
    }

    /// Unconditional final report, bypassing WPM_REPORT_DELTA -- a
    /// consumer that gates a decision on the track's true final speed
    /// (manta-spot's Beacon-WPM plausibility check, added PR #154) has no
    /// other event to observe it on. The live >= 1 WPM throttle exists to
    /// reduce mid-stream chatter and stays as-is; this is an addition for
    /// track finalization only, not a change to live reporting (round 4:
    /// the tracker's speed can settle across a threshold-relevant
    /// boundary the live throttle was never designed to catch, e.g.
    /// 45.6 -> 44.9 WPM, and a short single-transmission track like a
    /// beacon ID may never produce another WordBoundary to retry on
    /// naturally).
    fn flush_final_speed(&mut self, events: &mut Vec<DecoderEvent>) {
        if let Some(w) = self.tracker.wpm() {
            if self.last_reported_wpm != Some(w) {
                self.last_reported_wpm = Some(w);
                events.push(DecoderEvent::SpeedUpdate {
                    track_id: self.track_id,
                    wpm: w,
                });
            }
        }
    }

    fn on_run(&mut self, run: Run, events: &mut Vec<DecoderEvent>) {
        if self.after_gap {
            // MAN-202: a mark after an unknown gap may be truncated
            // mid-element; only a closed space of at least a character gap
            // is a boundary (`reaches_char_gap`, which also covers the
            // tracker's zero centroid before readiness).
            if run.mark {
                // Before readiness a whole post-gap mark may be the only
                // timing scale there is: with none, a fast sender's spaces
                // never reach the resync unit and the track stays silent.
                // It updates this resync unit alone, not the tracker.
                if self.post_gap_mark_seen && !self.tracker.ready() {
                    let ms = run.hops as f32 * HOP_MS as f32;
                    self.warmup_min_mark_ms =
                        Some(self.warmup_min_mark_ms.map_or(ms, |m| m.min(ms)));
                }
                self.post_gap_mark_seen = true;
            } else if self.reaches_char_gap(run.hops) {
                self.after_gap = false;
            }
            return; // nothing learned, nothing assembled
        }
        // MAN-199: the decoder started inside this space (a lead-in begins
        // at an arbitrary recorded hop), so its length is a truncation, not
        // the sender's gap: it is neither classified nor learned, as
        // `finish` treats the trailing space (MAN-315).
        if !run.mark && !self.mark_seen {
            return;
        }
        if run.mark {
            self.mark_seen = true;
            if self.flushed_gap_ms.is_some() {
                // A sub-debounce remainder can be folded into this mark.
                // Close a qualifying pause before feeding the mark.
                self.try_close_turn_pause(
                    Run {
                        mark: false,
                        hops: 0,
                        ..run
                    },
                    events,
                );
            }
        } else if self.try_close_turn_pause(run, events) {
            return;
        }
        if self.turn_recheck.is_some() {
            self.buffer_turn_run(run, events);
            return;
        }
        if !self.tracker.ready() {
            if run.mark {
                let ms = run.hops as f32 * HOP_MS as f32;
                self.warmup_min_mark_ms = Some(self.warmup_min_mark_ms.map_or(ms, |m| m.min(ms)));
                self.tracker.on_mark(ms);
                self.sync_sender_regime();
            }
            self.pending.push(run);
            if self.tracker.ready() {
                // MAN-402: a unimodal bootstrap of same-length marks under the
                // dit ceiling assumed dits; let the completed gaps between
                // them say dahs, before the replay below classifies a single
                // gap or assembles a character in the assumed scale.
                let gaps = completed_gaps_ms(&self.pending);
                self.tracker.resolve_unimodal_bootstrap(&gaps);
                // MAN-544: the other reading of an ambiguous bootstrap
                // becomes a challenger, scored from the replay on.
                if self.cfg.speed_bank.width > 1 {
                    let marks: Vec<f32> = self
                        .pending
                        .iter()
                        .filter(|r| r.mark)
                        .map(|r| r.hops as f32 * HOP_MS as f32)
                        .collect();
                    self.bank.on_ready(&self.tracker, &marks);
                }
                // Retroactively assemble the buffered runs; their marks
                // already fed the tracker, so mark updates are skipped,
                // while their element gaps are learned here (MAN-315 D3).
                let drained = std::mem::take(&mut self.pending);
                for r in drained {
                    self.process_run(r, false, events);
                }
                // MAN-265: the readiness mark seeded wpm_ema before any
                // element gap existed; replace that mark-only seed now
                // that the replayed gaps are in, so a transmission that
                // ends here reports the gap-corrected speed.
                self.tracker.reseed_wpm_after_warmup();
                self.demod.set_dit_ms(self.tracker.mu_dit_ms());
            }
            return;
        }
        self.process_run(run, true, events);
    }

    fn process_run(&mut self, run: Run, live: bool, events: &mut Vec<DecoderEvent>) {
        let dur_ms = run.hops as f32 * HOP_MS as f32;
        if run.mark {
            // A flushed gap this mark closed without a separate remainder
            // run: the demod folded a remainder shorter than its debounce
            // window into this mark, so the length at the flush is the
            // closed length, short by less than that window (MAN-315 D2).
            // The bank scores it here too: a flushed gap never reaches the
            // `classify` call below (MAN-544).
            if let Some(flushed_ms) = self.flushed_gap_ms.take() {
                self.observe_gap(GapClass::InterWord, flushed_ms);
                self.bank.on_gap(&self.tracker, flushed_ms);
            }
            if live {
                self.tracker.on_mark(dur_ms);
                if self.tracker.take_badlock_recovered() {
                    // MAN-398: the tracker just re-seeded mu_dit/mu_dah from a
                    // fragment-seeded bad lock (the gap-corroborated lone-dit
                    // trigger in `SpeedTracker::check_drift`, see
                    // docs/DECISIONS/2026-10-18-man398-gap-corroborated-badlock-recovery.md).
                    // `GapClassifier`'s own
                    // cluster pair was bootstrapped from gap/mu_dit ratios
                    // computed against the bad mu_dit and has no
                    // self-correction path of its own, so its boundary
                    // would otherwise stay wrong forever, permanently
                    // misclassifying every inter-word gap as inter-char
                    // (see SpeedTracker::badlock_recovered's doc comment).
                    // The flushed one-character-word gaps it would rebuild
                    // from were measured in the same bad unit.
                    self.gaps = GapClassifier::new();
                    self.single_flush_gaps.clear();
                }
                self.sync_sender_regime();
                self.bank.on_mark(&self.tracker, dur_ms, true);
                if self.bank.take_switch(&mut self.tracker) {
                    self.on_speed_switch();
                }
                self.demod.set_dit_ms(self.tracker.mu_dit_ms());
                if let Some(w) = self.tracker.wpm() {
                    self.report_wpm(w, events);
                }
            } else {
                self.bank.on_mark(&self.tracker, dur_ms, false);
            }
            self.cur_marks.push(dur_ms);
            self.word_flushed = false;
        } else {
            if self.word_flushed {
                // This gap was already handled by the 7-dit flush. Its
                // closed length is the sender's word gap (MAN-315 D2), and
                // the bank scores it at that length (MAN-544).
                if let Some(flushed_ms) = self.flushed_gap_ms.take() {
                    self.observe_gap(GapClass::InterWord, flushed_ms + dur_ms);
                    self.bank.on_gap(&self.tracker, flushed_ms + dur_ms);
                }
                if let Some(flushed_ms) = self.single_flush_ms.take() {
                    self.observe_single_flush(flushed_ms + dur_ms);
                }
                return;
            }
            self.bank.on_gap(&self.tracker, dur_ms);
            // MAN-653: a gap that reaches the character minimum ends the
            // pending character whatever its class, so decode it first and
            // read the word so far. After an incomplete callsign prefix
            // (`NZ0`, fused `CQDENZ0`) the sender's long gap before the
            // suffix is still inside the call: raise the word threshold,
            // never past the flush. The dit estimate is the pre-gap one;
            // `emit_char` does not move it. An element gap emits nothing.
            let unit = self.gap_unit_ms();
            let ends_char = !self.cur_marks.is_empty();
            // MAN-698: the threshold the prefix raise would select, probed
            // for every closed gap so the text stage can join a call split
            // before its digit (`NZ|0T`) only where the raise had room.
            let prefix_cap = if self.cfg.prefix_gap {
                // MAN-738: and never up to the sender's own word gap.
                self.gaps
                    .flush_threshold_dits(self.cfg.flush_gap_dits)
                    .min(self.sender.prefix_raise_cap_dits())
            } else {
                f32::INFINITY
            };
            let (scale, flush_dits) = if dur_ms / unit >= self.gaps.char_gap_dits() {
                self.final_element = self.absorbed_final_element(run.start_ts, Some(run.hops));
                self.emit_char(run.start_ts, events);
                // MAN-825: `--without prefix-gap` skips the prefix branch.
                if self.cfg.prefix_gap && self.word_tail_is_incomplete_call() {
                    (CALLSIGN_PREFIX_WORD_SCALE, prefix_cap)
                } else {
                    (1.0, f32::INFINITY)
                }
            } else {
                (1.0, f32::INFINITY)
            };
            let (class, room) = self.gaps.classify_probed(
                dur_ms,
                unit,
                scale,
                flush_dits,
                CALLSIGN_PREFIX_WORD_SCALE,
                prefix_cap,
            );
            // As for gap learning, a truncated EOF space still classifies
            // acoustically but supplies no evidence about the sender's spacing.
            if self.learn_gaps
                && class != GapClass::InterElement
                && ends_char
                && self.text_stage_active()
            {
                self.gap_notes.push(GapNote {
                    ts: run.start_ts,
                    ms: dur_ms,
                    unit,
                    word: class == GapClass::InterWord,
                    protected: scale > 1.0,
                    room: self.cfg.prefix_gap && room,
                });
            }
            // MAN-652: a gap kept inside a call by the prefix raise does not
            // train the character-gap floor.
            self.observe_gap_in_context(class, dur_ms, scale > 1.0);
            match class {
                GapClass::InterElement => {
                    // MAN-315 D3: also during the `pending` replay, whose
                    // element gaps were never fed (nothing double-counts).
                    self.tracker.on_element_gap(dur_ms);
                }
                // The character was emitted above; these calls are no-ops
                // kept so each class still ends its character on its own.
                GapClass::InterChar => self.emit_char(run.start_ts, events),
                GapClass::InterWord => {
                    self.emit_char(run.start_ts, events);
                    self.settle_readings(run.start_ts, events);
                    events.push(DecoderEvent::word_boundary(self.track_id, run.start_ts));
                    if self.word_decoded > 1 {
                        self.single_flush_gaps.clear();
                        self.gaps.confirm_rebuilt(dur_ms, self.gap_unit_ms(), None);
                    }
                    self.word_chars = 0;
                    self.word_decoded = 0;
                    self.word_tail = [0; 3];
                }
            }
        }
    }

    /// MAN-612: handle a live space that closes a qualifying turn pause.
    /// The sender's gap model is still in the learned tracker's units
    /// while a recheck buffers marks.
    fn try_close_turn_pause(&mut self, space: Run, events: &mut Vec<DecoderEvent>) -> bool {
        let closed_ms = self.flushed_gap_ms.unwrap_or(0.0) + space.hops as f32 * HOP_MS as f32;
        if !self.learn_gaps || closed_ms < TURN_BOUNDARY_MS {
            return false;
        }
        let learned = self.turn_recheck.as_ref().unwrap_or(&self.tracker);
        if !learned.ready() || !self.sender.is_pause(closed_ms / learned.dit_estimate_ms()) {
            return false;
        }
        if !self.cfg.turn_recheck {
            // MAN-755 `--without turn-recheck`: process the pause as an
            // ordinary space and keep its gap-note break (MAN-653), but arm
            // no fresh tracker. `turn_recheck` is never armed on this path.
            self.process_run(space, true, events);
            self.gap_notes_break = true;
            return true;
        }

        // A pause closes a buffered turn before the next turn contributes
        // marks to its estimate. Replay that final space with the turn it
        // closes, including any flush bookkeeping its length calls for.
        if self.turn_recheck.is_some() {
            self.pending.push(space);
            self.resolve_turn_recheck(false, events);
        } else {
            // A single final mark can still be held at the open-space
            // flush. Its gap is handled by the ordinary classification
            // path once the demod releases the mark and closes the gap.
            self.process_run(space, true, events);
        }

        // Finish the gap's bookkeeping before installing a fresh tracker.
        if self.cur_marks.is_empty() {
            let learned = std::mem::replace(&mut self.tracker, SpeedTracker::new());
            self.turn_recheck = Some(learned);
            self.pending.clear();
        }
        // Only a pause that meets both turn checks breaks short-gap
        // corroboration. An ordinary flushed word remains a usable anchor.
        self.gap_notes_break = true;
        true
    }

    /// MAN-612: buffer one run of a resumed signal while a turn recheck is
    /// armed. Marks feed the fresh tracker only. Resolves once the fresh
    /// tracker's dit/dah pair is ready and confirmed, or once
    /// `TURN_RECHECK_MAX_MARKS` marks are buffered.
    fn buffer_turn_run(&mut self, run: Run, events: &mut Vec<DecoderEvent>) {
        if run.mark {
            self.tracker.on_mark(run.hops as f32 * HOP_MS as f32);
        }
        self.pending.push(run);
        let marks = self.pending.iter().filter(|r| r.mark).count();
        if (self.tracker.ready() && self.tracker.is_confirmed()) || marks >= TURN_RECHECK_MAX_MARKS
        {
            self.resolve_turn_recheck(false, events);
        }
    }

    /// MAN-612: end a turn recheck. The fresh estimate is adopted only when
    /// its pair is ready and confirmed (a lone dit-assumed guess never
    /// replaces a learned scale) and its dit is outside
    /// `TURN_CORROBORATE_RATIO` of the learned one. Adoption clears the
    /// timing learned in the old units (`on_speed_switch`). Otherwise the
    /// learned tracker is restored. The buffered runs then replay
    /// in order -- through the live path on restore, since the restored
    /// tracker has not seen their marks, and as warm-up replays them on
    /// adopt. `at_finish`: the last buffered space is the one the stream
    /// ends inside, a truncation that teaches nothing (MAN-315).
    fn resolve_turn_recheck(&mut self, at_finish: bool, events: &mut Vec<DecoderEvent>) {
        let Some(learned) = self.turn_recheck.take() else {
            return;
        };
        self.gap_notes_break_before = true;
        let mut fresh = std::mem::replace(&mut self.tracker, learned);
        let learned_dit = self.tracker.mu_dit_ms();
        let (lo, hi) = TURN_CORROBORATE_RATIO;
        let adopt = fresh.ready()
            && fresh.is_confirmed()
            && learned_dit > 0.0
            && !(lo..=hi).contains(&(fresh.mu_dit_ms() / learned_dit))
            // MAN-825: `--without turn-gap-check` drops MAN-764's gap check.
            && (!self.cfg.turn_gap_check
                || fresh_timing_explains_gaps(&self.pending, &fresh, &self.tracker));
        if adopt {
            // The fresh tracker's own bad-lock flag concerns a classifier
            // `on_speed_switch` rebuilds anyway.
            fresh.take_badlock_recovered();
            self.tracker = fresh;
            self.bank.clear();
            // MAN-544: as at warm-up readiness, the adopted tracker's
            // bootstrap may seed a challenger.
            if self.cfg.speed_bank.width > 1 {
                let marks: Vec<f32> = self
                    .pending
                    .iter()
                    .filter(|r| r.mark)
                    .map(|r| r.hops as f32 * HOP_MS as f32)
                    .collect();
                self.bank.on_ready(&self.tracker, &marks);
            }
            self.on_speed_switch();
        }
        let drained = std::mem::take(&mut self.pending);
        let last = drained.len().saturating_sub(1);
        for (i, r) in drained.into_iter().enumerate() {
            self.learn_gaps = !(at_finish && i == last && !r.mark);
            self.replay_turn_run(r, !adopt, events);
        }
        self.learn_gaps = true;
        if adopt {
            // As on the warm-up path (MAN-265): the replay taught the
            // element gaps, so the speed is the gap-corrected one.
            self.tracker.reseed_wpm_after_warmup();
        }
        self.demod.set_dit_ms(self.tracker.mu_dit_ms());
    }

    /// MAN-612: replay one buffered run as the live path would have handled
    /// it. A space that outran the flush threshold while a word was open
    /// was flushed live by `check_flush`/`check_flush_edge` at the
    /// threshold crossing and closed later by `process_run`'s
    /// `word_flushed` arm; `classify` never saw it. Sending it through
    /// `classify` instead would starve the flush-driven Farnsworth
    /// statistics and fold a pause into the gap pair.
    fn replay_turn_run(&mut self, run: Run, live: bool, events: &mut Vec<DecoderEvent>) {
        if !run.mark && !self.word_flushed && !self.cur_marks.is_empty() && self.tracker.ready() {
            let flush_dits = self.gaps.flush_threshold_dits(self.cfg.flush_gap_dits);
            let flush_ms = flush_dits * self.gap_unit_ms();
            let flush_hops = (flush_ms / HOP_MS as f32).ceil().max(1.0) as u32;
            if run.hops >= flush_hops {
                self.replay_flush_gap(run, flush_hops, events);
                return;
            }
        }
        self.process_run(run, live, events);
    }

    /// MAN-612: `check_flush` (`check_flush_edge` for `EdgeLegacy`) at a
    /// buffered space's threshold crossing, `flush_hops` into it, statement
    /// by statement, then the space's remainder through `process_run`'s
    /// `word_flushed` arm, which learns the closed length.
    fn replay_flush_gap(&mut self, run: Run, flush_hops: u32, events: &mut Vec<DecoderEvent>) {
        let ts = run.start_ts;
        let gap_ms = flush_hops as f32 * HOP_MS as f32;
        if self.cfg.engine == Engine::EdgeLegacy {
            self.emit_char(ts, events);
        } else {
            let mu_dit_ms = self.gap_unit_ms();
            let one_char_word = self.word_chars == 0;
            let garbles = self.garble_count;
            self.emit_char(ts, events);
            if self.word_decoded > 1 {
                self.gaps
                    .confirm_rebuilt(gap_ms, mu_dit_ms, Some(self.cfg.flush_gap_dits));
            }
            self.gaps.observe_flushed(gap_ms, mu_dit_ms);
            if one_char_word && self.garble_count == garbles {
                self.single_flush_ms = Some(gap_ms);
            } else {
                self.single_flush_ms = None;
                self.single_flush_gaps.clear();
            }
        }
        if !self.word_flushed {
            self.settle_readings(ts, events);
            events.push(DecoderEvent::word_boundary(self.track_id, ts));
        }
        self.word_chars = 0;
        self.word_decoded = 0;
        self.word_tail = [0; 3];
        self.word_flushed = true;
        self.flushed_gap_ms = Some(gap_ms);
        let rest = Run {
            mark: false,
            start_ts: ts,
            hops: run.hops - flush_hops,
        };
        self.process_run(rest, false, events);
    }

    /// The dit period gaps are measured in: `SpeedTracker::dit_estimate_ms`,
    /// the symmetric mark/gap period, not the mark centroid `mu_dit_ms`. The
    /// transmitter's rise time shortens every mark and lengthens every gap
    /// by the same amount, so in mark dits every gap read long and a
    /// 4.5-dit letter gap crossed the word boundary. SPEC §4.2
    /// **[DEVIATION]** (MAN-315 D3).
    fn gap_unit_ms(&self) -> f32 {
        self.tracker.dit_estimate_ms()
    }

    /// Fold one gap of `class`, `dur_ms` long, into the sender's timing and
    /// refresh the sender word boundary the classifier uses (MAN-315 D2,
    /// D4). The training rule lives in `SenderTiming::learn_gap`: every
    /// labelled gap trains its class, and a word gap of pause length is not
    /// the sender's spacing and is not learned, so the boundary is left as
    /// it is (the classifier may have been rebuilt on its own, MAN-637 D3).
    /// A gate added here would bypass the MAN-637 long-run guard
    /// (`tests/man637_sender_long_run.rs`); change
    /// `learn_gap_in_context` instead.
    fn observe_gap(&mut self, class: GapClass, dur_ms: f32) {
        self.observe_gap_in_context(class, dur_ms, false);
    }

    /// `observe_gap`, told whether the gap was classified under the
    /// callsign-prefix raise (`protected`, MAN-653). The training rule is
    /// `SenderTiming::learn_gap_in_context`: a protected character gap
    /// trains the character class but not the character-gap floor
    /// (MAN-652). After a learned gap, both the sender boundary and the
    /// floor are refreshed; `tests/man637_sender_long_run.rs` mirrors this.
    fn observe_gap_in_context(&mut self, class: GapClass, dur_ms: f32, protected: bool) {
        if !self.learn_gaps {
            return;
        }
        if self
            .sender
            .learn_gap_in_context(class, dur_ms, self.gap_unit_ms(), protected)
        {
            self.gaps
                .set_sender_word_dits(self.sender.sender_word_dits());
            self.gaps
                .set_char_gap_floor(self.sender.char_gap_floor_dits());
        }
    }

    /// Drop the sender's timing when the tracker has rebuilt its mark
    /// scale: the statistics were learned in the old scale's dits
    /// (MAN-315 D7).
    fn sync_sender_regime(&mut self) {
        let regime = self.tracker.regime();
        if regime == self.sender_regime {
            return;
        }
        self.reset_sender_timing();
    }

    /// MAN-544: the bank replaced the primary tracker. Everything learned
    /// in the old scale's units goes: the gap classifier, the flushed
    /// one-character-word gaps and the sender timing (explicitly: the new
    /// primary's `regime()` may equal the old one's, so
    /// `sync_sender_regime` would not see the change).
    fn on_speed_switch(&mut self) {
        // MAN-653: short-break evidence does not span a timing change.
        self.gap_notes_break_before = true;
        self.gaps = GapClassifier::new();
        self.single_flush_gaps.clear();
        self.reset_sender_timing();
    }

    /// Drop the sender's timing learned in the current mark scale and
    /// adopt the tracker's regime (MAN-315 D7).
    fn reset_sender_timing(&mut self) {
        self.sender_regime = self.tracker.regime();
        // `|=`: a second re-init before the next update must not drop a
        // reset that has not been reported yet.
        self.timing_reset_pending |= self.last_timing_total > 0;
        self.sender.reset();
        self.last_timing_total = 0;
        self.gaps.set_sender_word_dits(None);
        self.gaps.set_char_gap_floor(None);
        self.tracker.set_ratio_hint(None);
    }

    /// Learn the marks of a decoded character, labelled by its pattern, and
    /// hand the tracker the sender's dash/dot ratio as its re-anchor target
    /// (MAN-315 D2, D5). Garbles, prosigns and a pattern of another length
    /// teach nothing.
    fn observe_marks(&mut self, glyph: Glyph, marks: &[f32]) {
        let Glyph::Char(c) = glyph else {
            return;
        };
        let Some(pattern) = pattern_for(c) else {
            return;
        };
        if pattern.len() != marks.len() {
            return;
        }
        let unit = self.tracker.dit_estimate_ms();
        for (e, &m) in pattern.chars().zip(marks) {
            let class = if e == '.' {
                TimingClass::Dot
            } else {
                TimingClass::Dash
            };
            self.sender.observe(class, m, unit);
        }
        self.tracker.set_ratio_hint(self.sender.dash_dot_ratio());
    }

    /// SPEC §4.2: a trailing space reaching 7*mu_dit forces char + word flush.
    ///
    /// `Demod` holds a run one flip behind `open` for debounce confirmation
    /// (SPEC §3.3): a completed run only surfaces via `push()` once a
    /// further flip evicts it. When the track has gone quiet, the mark
    /// immediately preceding this open space can be stuck in that `held`
    /// slot forever — no further flip is coming to evict it naturally. We
    /// must drain it via `finish()` before committing the character, or the
    /// last mark of the flushed char is silently dropped (and, worse,
    /// re-surfaces later as a bogus extra character when a real `finish()`
    /// eventually runs).
    fn check_flush(&mut self, events: &mut Vec<DecoderEvent>) {
        if self.word_flushed || !self.tracker.ready() || self.cur_marks.is_empty() {
            return;
        }
        if let (Some(hops), Some(ts)) = (
            self.demod.open_space_hops(),
            self.demod.open_space_start_ts(),
        ) {
            let gap_ms = hops as f32 * HOP_MS as f32;
            let flush_dits = self.gaps.flush_threshold_dits(self.cfg.flush_gap_dits);
            if gap_ms >= flush_dits * self.gap_unit_ms() {
                // This gap never reaches `classify` (it's resolved here,
                // by the safety net) -- fold it into the Farnsworth
                // long-gap statistics directly (MAN-103 D8). `gap_ms` is
                // the flush threshold, not the gap's closed length, and
                // that censoring is deliberate: observing the closed
                // length of a pause flushed here (a track survives
                // `hang_ms` of silence) would pin the word-gap cluster
                // above every real word gap and merge all later words
                // (`legacy_early_pause_does_not_merge_later_words`). It
                // covers only pauses this flush resolves: a pause that
                // reaches `classify` instead (replayed from `pending`
                // during warmup, or open while the held last mark leaves
                // `cur_marks` empty) still enters at full length -- see
                // the MAN-103 decision doc, D8 correction. Heavy
                // Farnsworth spacing, which this censoring hides, is
                // recovered separately from the closed lengths of gaps
                // flushed after one-character words (`observe_single_flush`).
                // Both are folded in below, after the final character's
                // decode is known, at the dit length measured here.
                let mu_dit_ms = self.gap_unit_ms();
                // MAN-820: read the absorbed final element before `finish`
                // closes the open space.
                let final_element = self.absorbed_final_element(ts, None);
                // Drain any held mark into cur_marks (live: it's a real
                // keyed event and should count for speed tracking); the
                // drained space itself is not separately gap-classified —
                // this forced flush already decides its fate.
                for run in self.demod.finish() {
                    if run.mark {
                        self.process_run(run, true, events);
                    }
                }
                let one_char_word = self.word_chars == 0;
                let garbles = self.garble_count;
                self.final_element = final_element;
                self.emit_char(ts, events);
                // A word of two or more decoded characters ends here, so this
                // gap can confirm such a rebuild (MAN-264) -- checked once the
                // final character's decode is known, since a garble confirms
                // nothing.
                if self.word_decoded > 1 {
                    self.gaps
                        .confirm_rebuilt(gap_ms, mu_dit_ms, Some(self.cfg.flush_gap_dits));
                }
                self.gaps.observe_flushed(gap_ms, mu_dit_ms);
                // A decoded one-character word: keep the gap's length so far
                // for `observe_single_flush` once the space closes. A longer
                // word or a garble ends the run.
                if one_char_word && self.garble_count == garbles {
                    self.single_flush_ms = Some(gap_ms);
                } else {
                    self.single_flush_ms = None;
                    self.single_flush_gaps.clear();
                }
                if !self.word_flushed {
                    self.settle_readings(ts, events);
                    events.push(DecoderEvent::word_boundary(self.track_id, ts));
                }
                self.word_chars = 0;
                self.word_decoded = 0;
                self.word_tail = [0; 3];
                self.word_flushed = true;
                self.flushed_gap_ms = Some(gap_ms);
            }
        }
    }

    /// Record the closed length of a gap `check_flush` flushed after a
    /// one-character word, and rebuild the Farnsworth long-gap statistics
    /// from the last `SINGLE_FLUSH_REINIT` of them when they show two gap
    /// clusters -- heavy Farnsworth spacing the censored `observe_flushed`
    /// cannot see (`GapClassifier::reinit_from_flushed`).
    fn observe_single_flush(&mut self, gap_ms: f32) {
        self.single_flush_gaps.push(gap_ms / self.gap_unit_ms());
        if self.single_flush_gaps.len() > SINGLE_FLUSH_REINIT {
            self.single_flush_gaps.remove(0);
        }
        if self.single_flush_gaps.len() == SINGLE_FLUSH_REINIT
            && self
                .gaps
                .reinit_from_flushed(&self.single_flush_gaps, self.cfg.flush_gap_dits)
        {
            self.single_flush_gaps.clear();
        }
    }

    /// SPEC §4.2: a trailing space reaching 7*mu_dit forces char + word
    /// flush, for the `EdgeLegacy` engine (see `check_flush`'s doc comment
    /// for the full rationale). `EdgeDemod` holds a run one flip behind
    /// `open` for debounce confirmation, same as `Demod`; `self.edge.finish()`
    /// drains it before committing the character.
    fn check_flush_edge(&mut self, events: &mut Vec<DecoderEvent>) {
        if self.word_flushed || !self.tracker.ready() || self.cur_marks.is_empty() {
            return;
        }
        if let Some((hops, ts)) = self.edge.open_space() {
            let gap_ms = hops as f32 * HOP_MS as f32;
            let flush_dits = self.gaps.flush_threshold_dits(self.cfg.flush_gap_dits);
            if gap_ms >= flush_dits * self.gap_unit_ms() {
                for run in self.edge.finish() {
                    if run.mark {
                        self.process_run(run, true, events);
                    }
                }
                self.emit_char(ts, events);
                if !self.word_flushed {
                    self.settle_readings(ts, events);
                    events.push(DecoderEvent::word_boundary(self.track_id, ts));
                }
                self.word_chars = 0;
                self.word_decoded = 0;
                self.word_tail = [0; 3];
                self.word_flushed = true;
                self.flushed_gap_ms = Some(gap_ms);
            }
        }
    }

    fn settle_readings(&mut self, sample_ts: u64, events: &mut Vec<DecoderEvent>) {
        if !self.cfg.prior_enabled {
            return;
        }
        let settlement = self
            .readings
            .settle(self.cfg.prior.as_deref(), self.cfg.prior_weight);
        let readings = settlement.readings;
        for (glyph, confidence, ts) in settlement.chars {
            events.push(DecoderEvent::char_decoded(
                self.track_id,
                ts,
                glyph,
                confidence,
            ));
        }
        if readings.len() >= 2 {
            events.push(DecoderEvent::ReadingsHeld {
                track_id: self.track_id,
                sample_ts,
                readings,
                settled: true,
            });
        }
    }

    /// MAN-820: the hops of the short key-down the demod absorbed into the
    /// space starting at `space_start_ts`, when it can be the pending
    /// character's lost final element: `Legacy` engine with
    /// `restore_final_element` on, a pending character, a mark of at least
    /// `debounce_hops - 2` hops (at least 1), a lead under a character gap
    /// (the mark sits one element gap after the last mark) and, for a closed
    /// space of `space_hops`, at least a character gap after the mark (the
    /// mark ends the character). `None` otherwise.
    fn absorbed_final_element(&self, space_start_ts: u64, space_hops: Option<u32>) -> Option<u32> {
        if self.cfg.engine != Engine::Legacy
            || !self.cfg.restore_final_element
            || self.cur_marks.is_empty()
        {
            return None;
        }
        let absorbed = self.demod.absorbed_mark(space_start_ts)?;
        let restore_min_hops = self.demod.debounce_hops().saturating_sub(2).max(1);
        if absorbed.mark_hops < restore_min_hops {
            return None;
        }
        let unit = self.gap_unit_ms();
        let char_gap_dits = self.gaps.char_gap_dits();
        let dits = |hops: u32| hops as f32 * HOP_MS as f32 / unit;
        if dits(absorbed.lead_hops) >= char_gap_dits {
            return None;
        }
        if let Some(space_hops) = space_hops {
            let rest = space_hops.saturating_sub(absorbed.lead_hops + absorbed.mark_hops);
            if dits(rest) < char_gap_dits {
                return None;
            }
        }
        Some(absorbed.mark_hops)
    }

    /// MAN-820: the glyph `marks` read as with an absorbed final mark of
    /// `mark_hops` appended, when it is an ASCII letter or digit other than
    /// `winner`. Decoded with the same timing and `q` as the winner; trains
    /// nothing.
    fn restored_glyph(
        &self,
        marks: &[f32],
        mark_hops: u32,
        q: f32,
        winner: Glyph,
    ) -> Option<Glyph> {
        let mut extended = Vec::with_capacity(marks.len() + 1);
        extended.extend_from_slice(marks);
        extended.push(mark_hops as f32 * HOP_MS as f32);
        let restored = decode_char(
            &extended,
            self.tracker.mu_dit_ms(),
            self.tracker.mu_dah_ms(),
            q,
            &self.cfg.beam,
        )?
        .glyph;
        match restored {
            Glyph::Char(c) if c.is_ascii_alphanumeric() && restored != winner => Some(restored),
            _ => None,
        }
    }

    fn emit_char(&mut self, sample_ts: u64, events: &mut Vec<DecoderEvent>) {
        // MAN-820: taken first, so a stash never outlives this character.
        let final_element = self.final_element.take();
        if self.cur_marks.is_empty() {
            return;
        }
        self.last_char_ts = self.last_char_ts.max(sample_ts);
        // SPEC §4.5: q = clamp(SNR_2500 / 20 dB, 0.3, 1.0). Legacy prefers
        // the engine-supplied floor-based estimate (§2.3 / MAN-102,
        // pushed down by `set_snr_2500_db` on every queued hop), falling
        // back to the keying-rail estimate when driven standalone;
        // EdgeLegacy/Hsmm use the evidence-derived estimate (SPEC v2
        // §2.3) stashed in `last_snr`. Same precedence `tick_meta` uses
        // for the reported value. Before MAN-106 the Legacy branch read
        // the rail estimate directly, which sits ~8 dB under the floor
        // value and pins `q` at its 0.3 floor across the operating band
        // (see docs/DECISIONS/2026-10-30-man106-q-snr-input.md).
        let snr = if self.cfg.engine == Engine::Legacy {
            self.snr_2500_db.or_else(|| self.demod.snr_2500_db())
        } else {
            self.last_snr
        };
        let q = snr.map(|snr| (snr / 20.0).clamp(0.3, 1.0)).unwrap_or(1.0);
        let marks = std::mem::take(&mut self.cur_marks);
        self.word_chars = self.word_chars.saturating_add(1);
        if self.cfg.prior_enabled {
            let timing = self.sender.estimates(self.tracker.dit_estimate_ms());
            let sigma = |estimate: Option<crate::timing::ClassEstimate>| {
                estimate.map(|e| class_sigma(&e, 8, self.cfg.beam.sigma))
            };
            let mean = |estimate: Option<crate::timing::ClassEstimate>, fallback: f32| {
                estimate
                    .filter(|e| e.n >= 8)
                    .map_or(fallback, |e| e.mean_dits * timing.dit_ms)
            };
            match decode_char_readings(
                &marks,
                mean(timing.dot, self.tracker.mu_dit_ms()),
                mean(timing.dash, self.tracker.mu_dah_ms()),
                sigma(timing.dot),
                sigma(timing.dash),
                q,
                &self.cfg.beam,
            ) {
                Some(mut candidates) => {
                    // Keep confidence comparable with prior-off for unchanged
                    // glyphs. The prior itself never increases confidence.
                    if let Some(legacy) = decode_char(
                        &marks,
                        self.tracker.mu_dit_ms(),
                        self.tracker.mu_dah_ms(),
                        q,
                        &self.cfg.beam,
                    ) {
                        for candidate in &mut candidates {
                            if candidate.glyph == legacy.glyph {
                                candidate.confidence = legacy.confidence;
                            }
                        }
                    }
                    self.word_decoded = self.word_decoded.saturating_add(1);
                    self.push_word_tail(candidates[0].glyph);
                    // Train from acoustic evidence only, never from the prior's winner.
                    self.observe_marks(candidates[0].glyph, &marks);
                    self.readings.push(
                        &candidates,
                        sample_ts,
                        self.cfg.reading_margin,
                        self.cfg.held_readings,
                    );
                    let readings = self
                        .readings
                        .snapshot(self.cfg.prior.as_deref(), self.cfg.prior_weight);
                    if readings.len() >= 2 {
                        events.push(DecoderEvent::ReadingsHeld {
                            track_id: self.track_id,
                            sample_ts,
                            readings,
                            settled: false,
                        });
                    }
                }
                None => {
                    self.garble_count += 1;
                    self.word_tail = [0; 3];
                    // A garble must not join two unrelated fragments into a listed word.
                    self.settle_readings(sample_ts, events);
                }
            }
            return;
        }
        if self.cfg.legacy_alternatives {
            // MAN-545: `decode_char` is `decode_char_readings(.., None,
            // None, ..)` plus `readings[0]`, so the winner, its confidence
            // and every timestamp match the switch-off path by construction;
            // only `alternatives` gains the beam's runner-ups.
            match decode_char_readings(
                &marks,
                self.tracker.mu_dit_ms(),
                self.tracker.mu_dah_ms(),
                None,
                None,
                q,
                &self.cfg.beam,
            ) {
                Some(readings) => {
                    let cd = readings[0];
                    self.word_decoded = self.word_decoded.saturating_add(1);
                    self.push_word_tail(cd.glyph);
                    self.observe_marks(cd.glyph, &marks);
                    let restored = final_element
                        .and_then(|hops| self.restored_glyph(&marks, hops, q, cd.glyph));
                    events.push(DecoderEvent::CharDecoded {
                        track_id: self.track_id,
                        sample_ts,
                        glyph: cd.glyph,
                        confidence: cd.confidence,
                        alternatives: readings[1..]
                            .iter()
                            .map(|r| (r.glyph, r.confidence))
                            .collect(),
                        restored,
                    });
                }
                None => {
                    self.garble_count += 1;
                    self.word_tail = [0; 3];
                }
            }
            return;
        }
        match decode_char(
            &marks,
            self.tracker.mu_dit_ms(),
            self.tracker.mu_dah_ms(),
            q,
            &self.cfg.beam,
        ) {
            Some(cd) => {
                self.word_decoded = self.word_decoded.saturating_add(1);
                self.push_word_tail(cd.glyph);
                self.observe_marks(cd.glyph, &marks);
                let mut event =
                    DecoderEvent::char_decoded(self.track_id, sample_ts, cd.glyph, cd.confidence);
                if let DecoderEvent::CharDecoded { restored, .. } = &mut event {
                    *restored = final_element
                        .and_then(|hops| self.restored_glyph(&marks, hops, q, cd.glyph));
                }
                events.push(event);
            }
            None => {
                self.garble_count += 1;
                self.word_tail = [0; 3];
            }
        }
    }

    /// MAN-653: shift one decoded glyph into `word_tail`. A prosign or a
    /// glyph that is not an ASCII letter or digit ends any callsign shape.
    fn push_word_tail(&mut self, glyph: Glyph) {
        match glyph.text_char() {
            Some(c) if c.is_ascii_alphanumeric() => {
                self.word_tail = [
                    self.word_tail[1],
                    self.word_tail[2],
                    c.to_ascii_uppercase() as u8,
                ];
            }
            _ => self.word_tail = [0; 3],
        }
    }

    /// MAN-653: whether the word so far ends in an incomplete callsign: a
    /// digit right after two letters (`NZ0`, also the suffix of a fused
    /// `CQDENZ0`), or right after one letter from `BFGIKMNRW` with no
    /// letter before it (`K4`, `W1`). Single-letter shapes outside that
    /// set (`S9`, `Q5`) are signal reports and Q-codes, not prefixes.
    fn word_tail_is_incomplete_call(&self) -> bool {
        let [a, b, c] = self.word_tail;
        c.is_ascii_digit()
            && b.is_ascii_uppercase()
            && (a.is_ascii_uppercase() || CALLSIGN_SINGLE_PREFIX_LETTERS.contains(&b))
    }

    /// MAN-653: the text stage runs for Legacy and EdgeLegacy. The opt-in
    /// held-readings prior settles on its own word boundaries and bypasses
    /// it. MAN-698: it pairs short breaks while `short_breaks` is on and
    /// joins a call split before its digit while `prefix_gap` is on; with
    /// both off (`--without short-breaks --without prefix-gap`) it is off.
    fn text_stage_active(&self) -> bool {
        self.cfg.engine != Engine::Hsmm
            && !self.cfg.prior_enabled
            && (self.cfg.short_breaks || self.cfg.prefix_gap)
    }

    /// MAN-653: pass the events this call appended (`out[start..]`) through
    /// the short-break stage. Non-text events go straight out; text is
    /// held only while a candidate short break waits for its partner.
    /// `end` (end of track, input loss) releases everything held.
    fn deliver_text(&mut self, out: &mut Vec<DecoderEvent>, start: usize, end: bool) {
        let notes = std::mem::take(&mut self.gap_notes);
        let pause = std::mem::take(&mut self.gap_notes_break);
        let break_before = std::mem::take(&mut self.gap_notes_break_before);
        if !self.text_stage_active() {
            return;
        }
        let pairs = self.cfg.short_breaks;
        let joins = self.cfg.prefix_gap;
        let sb = &mut self.short_breaks;
        sb.pairs = pairs;
        sb.joins = joins;
        if out.len() == start && notes.is_empty() && sb.held.is_empty() && !pause && !break_before {
            return;
        }
        // This call's events leave `out` before anything held is released,
        // so released text keeps its place ahead of them.
        let new: Vec<DecoderEvent> = out.drain(start..).collect();
        let regime = self.tracker.regime();
        // MAN-698: a pause may close the gap after a held join's suffix,
        // so process that glyph before releasing. A turn replay delivers
        // glyphs from the resumed turn. Release first on replay or a
        // timing change.
        let early = regime != sb.regime || break_before;
        let late_pause = pause && !early;
        if early {
            sb.release_all(out);
            sb.word_start |= matches!(sb.prev_gap, HeldGap::Word { .. });
            sb.prev_gap = HeldGap::Hard;
            sb.regime = regime;
        }
        if !new.is_empty() {
            let mut matched = 0;
            // MAN-835: the glyph stamps, and whether the last text event
            // was a word event (with its stamp), to place a garble.
            let mut char_ts = Vec::new();
            let mut last_word = None;
            for ev in new {
                match &ev {
                    DecoderEvent::CharDecoded {
                        glyph, sample_ts, ..
                    } => {
                        let ts = *sample_ts;
                        let note = notes.iter().find(|n| n.ts == ts).copied();
                        matched += usize::from(note.is_some());
                        char_ts.push(ts);
                        last_word = None;
                        let glyph = *glyph;
                        sb.push_char(ev, ts, glyph, note, out);
                    }
                    DecoderEvent::WordBoundary { sample_ts, .. } => {
                        let ts = *sample_ts;
                        last_word = Some(ts);
                        sb.push_word(ev, ts, out);
                    }
                    // The live key diagnostic is not text: it goes out at once.
                    DecoderEvent::KeyTransition { .. } => out.push(ev),
                    _ => {
                        sb.resolve(out);
                        sb.push_other(ev, out);
                    }
                }
            }
            if matched < notes.len() {
                // A classified gap with no decoded glyph: a garble. A word
                // event at or after it, with no glyph since, still starts
                // a word.
                let garble = notes
                    .iter()
                    .filter(|n| !char_ts.contains(&n.ts))
                    .map(|n| n.ts)
                    .max();
                sb.release_all(out);
                sb.prev_gap = HeldGap::Hard;
                sb.word_start = matches!((last_word, garble), (Some(w), Some(g)) if w >= g);
            }
        } else if !notes.is_empty() {
            sb.release_all(out);
            sb.prev_gap = HeldGap::Hard;
            sb.word_start = false;
        }
        sb.resolve(out);
        if late_pause {
            sb.release_all(out);
            sb.word_start |= matches!(sb.prev_gap, HeldGap::Word { .. });
            sb.prev_gap = HeldGap::Hard;
        }
        // A glyph held for a prefix join waits longer than a short-break
        // candidate: only a word gap with room keeps glyph 0 held for it.
        let deadline = if sb.held.front().is_some_and(|g| g.gap.joinable()) {
            PREFIX_JOIN_DEADLINE_HOPS
        } else {
            SHORT_BREAK_DEADLINE_HOPS
        };
        if end
            || sb.held.len() > SHORT_BREAK_MAX_GLYPHS
            || (!sb.held.is_empty() && sb.hops.wrapping_sub(sb.since) >= deadline)
        {
            sb.release_all(out);
        }
    }
}

/// MAN-653: one closed gap `process_run` classified, for the short-break
/// stage: its start sample counter (the stamp of the glyph it ends), its
/// length and dit unit, whether it was a word gap, and whether the callsign
/// rule kept it inside the word. MAN-698: `room`, whether it is shorter
/// than the threshold the callsign prefix raise would select for it (always
/// `false` with `prefix_gap` off).
#[derive(Debug, Clone, Copy)]
struct GapNote {
    ts: u64,
    ms: f32,
    unit: f32,
    word: bool,
    protected: bool,
    room: bool,
}

/// MAN-653: the gap after a held glyph.
#[derive(Debug, Clone, Copy, PartialEq)]
enum HeldGap {
    /// A closed character gap: ms, dit unit, kept by the callsign rule.
    Char { ms: f32, unit: f32, protected: bool },
    /// A word break: classified, flushed, or added by this stage.
    /// MAN-698: `join` is `Some((ms, unit))` for a classified word gap
    /// with room under the prefix raise, which a prefix join may turn into
    /// a protected character gap; flushed and added breaks carry `None`.
    Word { join: Option<(f32, f32)> },
    /// No usable evidence: a garble, prosign, end of input or unknown gap.
    Hard,
}

impl HeldGap {
    /// MAN-698: a word gap a prefix join could still drop.
    fn joinable(self) -> bool {
        matches!(self, HeldGap::Word { join: Some(_) })
    }
}

/// MAN-653: one held glyph, its trailing gap and word event, the other
/// events that followed it, and the stage hop it arrived at.
#[derive(Debug, Clone)]
struct HeldGlyph {
    char_ev: DecoderEvent,
    ts: u64,
    /// MAN-698: the glyph, upper-cased ASCII (`0` for anything else).
    ch: u8,
    letter: bool,
    gap: HeldGap,
    word_ev: Option<DecoderEvent>,
    trailing: Vec<DecoderEvent>,
    arrived: u64,
}

enum CandidateStatus {
    No,
    Pending,
    Yes,
}

enum Partner {
    Found(usize),
    Waiting,
    None,
}

/// MAN-698: whether the held text forms a call split before its digit.
enum Join {
    No,
    Pending,
    /// Join the word gaps after held glyphs `0..=k` (`k` is the digit).
    Yes(usize),
}

/// MAN-653: the corroborated short-break stage. Two character gaps of
/// similar length, each clearly longer than the character gaps beside it,
/// around one existing word break (`ANYWAY HAV A SKED`) both become word
/// breaks. Text is held only from the first plausible candidate until the
/// pair confirms or fails, at most `SHORT_BREAK_MAX_GLYPHS` glyphs or
/// `SHORT_BREAK_DEADLINE_HOPS`; unconfirmed gaps are released as they
/// were classified. Events keep their sample counters; an added word
/// break is stamped at its gap's start, as a classified one is.
#[derive(Debug)]
struct ShortBreaks {
    track_id: u32,
    held: VecDeque<HeldGlyph>,
    /// The gap after the last released glyph; `Hard` at the start.
    prev_gap: HeldGap,
    /// Hops fed, and the hop the oldest held glyph arrived at.
    hops: u64,
    since: u64,
    regime: u32,
    /// MAN-698: how many letters (1 or 2) of the current word are released
    /// while it can still start a call. `None` once released text rules
    /// the shape out. Read only while `prev_gap` is `Char`.
    frag: Option<u8>,
    /// MAN-698: the first of those letters. Read only while `frag` is `Some`.
    frag_first: u8,
    /// MAN-835: whether a word event was the last text emitted (or none
    /// yet). Read only while `prev_gap` is `Hard`: a glyph after a gap
    /// with no timing record and no word event may be inside a word
    /// (`C`|`Q W1AW`), so it cannot start a prefix join.
    word_start: bool,
    /// MAN-698: short-break pairing (`short_breaks`) and the prefix join
    /// (`prefix_gap`), set from the config each delivery.
    pairs: bool,
    joins: bool,
}

impl ShortBreaks {
    fn new(track_id: u32) -> Self {
        ShortBreaks {
            track_id,
            held: VecDeque::new(),
            prev_gap: HeldGap::Hard,
            hops: 0,
            since: 0,
            regime: 0,
            frag: None,
            frag_first: 0,
            word_start: true,
            pairs: true,
            joins: true,
        }
    }

    fn push_char(
        &mut self,
        ev: DecoderEvent,
        ts: u64,
        glyph: Glyph,
        note: Option<GapNote>,
        out: &mut Vec<DecoderEvent>,
    ) {
        let Glyph::Char(c) = glyph else {
            self.release_all(out);
            out.push(ev);
            self.prev_gap = HeldGap::Hard;
            self.word_start = false;
            return;
        };
        let gap = match note {
            Some(n) if !n.word => HeldGap::Char {
                ms: n.ms,
                unit: n.unit,
                protected: n.protected,
            },
            Some(n) => HeldGap::Word {
                join: n.room.then_some((n.ms, n.unit)),
            },
            // Its word event, if any, follows (a flush); else no evidence.
            None => HeldGap::Hard,
        };
        if self.held.is_empty() {
            self.since = self.hops;
        }
        self.held.push_back(HeldGlyph {
            char_ev: ev,
            ts,
            ch: if c.is_ascii() {
                c.to_ascii_uppercase() as u8
            } else {
                0
            },
            letter: c.is_ascii_alphabetic(),
            gap,
            word_ev: None,
            trailing: Vec::new(),
            arrived: self.hops,
        });
    }

    /// A non-text event keeps its place behind any held text.
    fn push_other(&mut self, ev: DecoderEvent, out: &mut Vec<DecoderEvent>) {
        match self.held.back_mut() {
            Some(last) => last.trailing.push(ev),
            None => out.push(ev),
        }
    }

    fn push_word(&mut self, ev: DecoderEvent, ts: u64, out: &mut Vec<DecoderEvent>) {
        match self.held.back_mut() {
            Some(last) if last.ts == ts && last.word_ev.is_none() && last.trailing.is_empty() => {
                // A classified word gap keeps its room; a flush has none.
                if !matches!(last.gap, HeldGap::Word { .. }) {
                    last.gap = HeldGap::Word { join: None };
                }
                last.word_ev = Some(ev);
            }
            _ => {
                self.release_all(out);
                out.push(ev);
                // A flush can end a garble without emitting a glyph.
                self.prev_gap = HeldGap::Hard;
                self.word_start = true;
            }
        }
    }

    /// Release the first `n` held glyphs with their word events.
    fn release(&mut self, n: usize, out: &mut Vec<DecoderEvent>) {
        for _ in 0..n {
            let Some(g) = self.held.pop_front() else {
                return;
            };
            out.push(g.char_ev);
            let word_ev = g.word_ev.is_some();
            if let Some(w) = g.word_ev {
                out.push(w);
            }
            out.extend(g.trailing);
            // MAN-698: track the word's released letters for a later join.
            self.frag = match self.prev_gap {
                HeldGap::Char { .. } => {
                    self.frag.and_then(|n| (g.letter && n < 2).then_some(n + 1))
                }
                // MAN-835: no timing record and no word event before it.
                HeldGap::Hard if !self.word_start => None,
                _ => g.letter.then_some(1),
            };
            if self.frag == Some(1) {
                self.frag_first = g.ch;
            }
            self.prev_gap = g.gap;
            self.word_start = word_ev;
        }
        self.since = self.held.front().map_or(self.hops, |g| g.arrived);
    }

    fn release_all(&mut self, out: &mut Vec<DecoderEvent>) {
        let n = self.held.len();
        self.release(n, out);
    }

    /// The gap before held glyph `i`.
    fn gap_before(&self, i: usize) -> HeldGap {
        if i == 0 {
            self.prev_gap
        } else {
            self.held[i - 1].gap
        }
    }

    /// Whether the gap after held glyph `i` is a short-break candidate.
    fn candidate(&self, i: usize) -> CandidateStatus {
        let g = &self.held[i];
        let HeldGap::Char {
            ms,
            unit,
            protected: false,
        } = g.gap
        else {
            return CandidateStatus::No;
        };
        // MAN-825/MAN-698: `--without short-breaks` turns pairing off.
        if !self.pairs {
            return CandidateStatus::No;
        }
        if !g.letter || ms < SHORT_BREAK_MIN_DITS * unit {
            return CandidateStatus::No;
        }
        match self.gap_before(i) {
            HeldGap::Word { .. } => {}
            HeldGap::Hard => return CandidateStatus::No,
            HeldGap::Char { ms: before, .. } => {
                if ms < SHORT_BREAK_CONTRAST * before {
                    return CandidateStatus::No;
                }
            }
        }
        let Some(next) = self.held.get(i + 1) else {
            return CandidateStatus::Pending;
        };
        match next.gap {
            HeldGap::Char { ms: after, .. }
                if next.letter && ms >= SHORT_BREAK_CONTRAST * after =>
            {
                CandidateStatus::Yes
            }
            _ => CandidateStatus::No,
        }
    }

    /// A partner for the candidate after held glyph 0: one word break
    /// within reach after it, then a candidate within reach after that.
    fn partner(&self) -> Partner {
        let HeldGap::Char { ms: first, .. } = self.held[0].gap else {
            return Partner::None;
        };
        let mut anchor = None;
        for k in 1..=SHORT_BREAK_REACH {
            let Some(g) = self.held.get(k) else {
                return Partner::Waiting;
            };
            match g.gap {
                HeldGap::Word { .. } => {
                    anchor = Some(k);
                    break;
                }
                HeldGap::Hard => return Partner::None,
                HeldGap::Char { .. } => {}
            }
        }
        let Some(w) = anchor else {
            return Partner::None;
        };
        for j in w + 1..=w + SHORT_BREAK_REACH {
            if j >= self.held.len() {
                return Partner::Waiting;
            }
            match self.candidate(j) {
                CandidateStatus::Pending => return Partner::Waiting,
                CandidateStatus::Yes => {
                    if let HeldGap::Char { ms: second, .. } = self.held[j].gap {
                        if first.max(second) <= SHORT_BREAK_AGREEMENT * first.min(second) {
                            return Partner::Found(j);
                        }
                    }
                }
                CandidateStatus::No => {}
            }
            if !matches!(self.held[j].gap, HeldGap::Char { .. }) {
                return Partner::None;
            }
        }
        Partner::None
    }

    fn convert(&mut self, i: usize) {
        let g = &mut self.held[i];
        g.gap = HeldGap::Word { join: None };
        g.word_ev = Some(DecoderEvent::word_boundary(self.track_id, g.ts));
    }

    /// MAN-698: whether the current word is a call split before its digit.
    /// The word starts with exactly two letters, then a digit, then a
    /// letter. A lone letter never joins: under fading a misread first
    /// letter (`N4UMU` read `I 4UMU`) would become a bogus call (`I4UMU`,
    /// SPEC §7 V8w).
    /// The gap between the two letters is a character gap, and the gaps
    /// after the second letter and after the digit are character gaps or
    /// word gaps with room, at least one a word gap. MAN-835: a word break
    /// between the letters stays, so a stray letter never joins a call
    /// (`C N8OO`). `5NN`-style reports (`N` after the digit, then `N`)
    /// never join, and a word break after `TU` or `CQ` stays: the token
    /// after it is a call of its own (`TU 9A7A`, `CQ 9A4M`).
    /// The word's start may already be released (`frag`); a
    /// gap with no timing record and no word event is not a word start.
    fn join_status(&self) -> Join {
        if !self.joins {
            return Join::No;
        }
        let mut letters = match self.prev_gap {
            HeldGap::Char { .. } => match self.frag {
                Some(n) => n,
                None => return Join::No,
            },
            HeldGap::Hard if !self.word_start => return Join::No,
            _ => 0,
        };
        let mut first = self.frag_first;
        let mut digit = false;
        let mut word = false;
        for (i, g) in self.held.iter().enumerate() {
            if digit {
                if !g.letter {
                    return Join::No;
                }
                // The report runs on inside its word: a word gap without
                // room after the `N` ends the call there.
                let ends = matches!(g.gap, HeldGap::Word { join: None } | HeldGap::Hard);
                if g.ch == b'N' && !ends {
                    match self.held.get(i + 1) {
                        None => return Join::Pending,
                        Some(next) if next.ch == b'N' => return Join::No,
                        Some(_) => {}
                    }
                }
                return if word { Join::Yes(i - 1) } else { Join::No };
            }
            if g.letter {
                if letters == 2 {
                    return Join::No;
                }
                letters += 1;
                if letters == 1 {
                    first = g.ch;
                } else if matches!((first, g.ch), (b'T', b'U') | (b'C', b'Q'))
                    && matches!(g.gap, HeldGap::Word { .. })
                {
                    return Join::No;
                }
            } else if g.ch.is_ascii_digit() {
                if letters != 2 {
                    return Join::No;
                }
                digit = true;
            } else {
                return Join::No;
            }
            match g.gap {
                HeldGap::Char { .. } => {}
                // MAN-835: never a word break after the first letter.
                HeldGap::Word { join: Some(_) } if !(g.letter && letters == 1) => word = true,
                _ => return Join::No,
            }
        }
        Join::Pending
    }

    /// Release what no pending candidate or prefix join can still change.
    fn resolve(&mut self, out: &mut Vec<DecoderEvent>) {
        while !self.held.is_empty() {
            match self.join_status() {
                Join::Yes(k) => {
                    // Every gap inside the joined call is protected, so
                    // pairing cannot cut the call again.
                    for g in self.held.iter_mut().take(k + 1) {
                        match g.gap {
                            HeldGap::Word {
                                join: Some((ms, unit)),
                            }
                            | HeldGap::Char { ms, unit, .. } => {
                                g.gap = HeldGap::Char {
                                    ms,
                                    unit,
                                    protected: true,
                                };
                                g.word_ev = None;
                            }
                            HeldGap::Word { join: None } | HeldGap::Hard => {}
                        }
                    }
                }
                Join::Pending if self.held[0].gap.joinable() => break,
                Join::Pending | Join::No => {}
            }
            match self.candidate(0) {
                CandidateStatus::No => self.release(1, out),
                CandidateStatus::Pending => break,
                CandidateStatus::Yes => match self.partner() {
                    Partner::Found(j) => {
                        self.convert(0);
                        self.convert(j);
                        // MAN-698: stop before a word gap a prefix join may
                        // still drop; the next pass decides it.
                        let n = (1..=j)
                            .find(|&i| self.held[i].gap.joinable())
                            .unwrap_or(j + 1);
                        self.release(n, out);
                    }
                    Partner::Waiting => break,
                    Partner::None => self.release(1, out),
                },
            }
        }
    }
}

/// Assemble plain text: chars joined, word boundaries as single spaces,
/// prosigns dropped (SPEC §4.4 telnet-facing convention).
pub fn events_to_text(events: &[DecoderEvent]) -> String {
    let mut s = String::new();
    for e in events {
        match e {
            DecoderEvent::CharDecoded { glyph, .. } => {
                if let Some(c) = glyph.text_char() {
                    s.push(c);
                }
            }
            DecoderEvent::WordBoundary { .. } if !s.is_empty() && !s.ends_with(' ') => {
                s.push(' ');
            }
            _ => {}
        }
    }
    s.trim().to_string()
}

/// MAN-764: whether the buffered turn's own gaps corroborate a fresh
/// speed estimate the dit ratio alone would adopt. The fresh tracker sees
/// marks only, and on a busy band one noise blip in its five-mark init
/// becomes the dit cluster: real dits then read as dahs, every element gap
/// as a character gap, and the turn decodes as a run of `T`s. Gaps are
/// the other half of the timing and the blip does not move them. Adopt
/// only when the fresh dit finds at least one element gap among the
/// completed inter-mark gaps and at least as many as the learned dit does.
fn fresh_timing_explains_gaps(runs: &[Run], fresh: &SpeedTracker, learned: &SpeedTracker) -> bool {
    let gaps = completed_gaps_ms(runs);
    let (lo, hi) = TURN_ELEMENT_GAP_DITS;
    let element_gaps = |dit_ms: f32| {
        gaps.iter()
            .filter(|&&g| (lo..hi).contains(&(g / dit_ms)))
            .count()
    };
    let fresh_n = element_gaps(fresh.dit_estimate_ms());
    fresh_n > 0 && fresh_n >= element_gaps(learned.dit_estimate_ms())
}

/// MAN-402: the durations, in ms, of the spaces in `runs` bounded by a mark
/// on both sides. Leading silence and an unfinished trailing space are not
/// gaps between elements and carry no timing evidence. Over the warmup
/// `pending` buffer (five marks) this is at most four values; over a turn
/// recheck's buffer (MAN-764), at most `TURN_RECHECK_MAX_MARKS - 1`.
fn completed_gaps_ms(runs: &[Run]) -> Vec<f32> {
    runs.windows(3)
        .filter(|w| w[0].mark && !w[1].mark && w[2].mark)
        .map(|w| w[1].hops as f32 * HOP_MS as f32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::pattern_for;

    #[derive(Debug)]
    struct NoBonus;

    impl WordPrior for NoBonus {
        fn reading_bonus(&self, _reading: &str) -> f32 {
            0.0
        }
    }

    /// MAN-868 (AC4): a table as a config file gives it may name a learned
    /// mode without weights, because a command-line flag can still supply
    /// them or turn the reader off. The final settings still need them,
    /// and every other learned check still fails on the table.
    #[test]
    fn refine_validate_table_leaves_the_weights_to_the_final_settings() {
        for mode in [LearnedMode::Observe, LearnedMode::Apply] {
            let no_weights = RefineConfig {
                learned: mode,
                ..RefineConfig::default()
            };
            assert_eq!(no_weights.validate_table(), Ok(()));
            assert!(no_weights.validate().is_err());
            let disabled = RefineConfig {
                learned: mode,
                enabled: false,
                ..RefineConfig::default()
            };
            assert_eq!(
                disabled.validate_table().unwrap_err(),
                format!(
                    "learned = \"{}\" needs enabled = true and lookback_secs of at least 4.0",
                    mode.key()
                )
            );
            let out_of_range = RefineConfig {
                learned: mode,
                learned_admit_below: 1.5,
                ..RefineConfig::default()
            };
            assert!(out_of_range.validate_table().is_err());
        }
    }

    /// MAN-645 (AC12): the `[decode.refine]` learned keys' validation
    /// errors, exactly as the CLI's `validate_decode_config` prints them
    /// (with the `[decode.refine]` prefix and ` in <origin>` suffix added
    /// there).
    #[test]
    fn refine_validate_checks_the_learned_keys() {
        assert_eq!(RefineConfig::default().validate(), Ok(()));
        // both live modes need a weights file, so a run/listen config
        // cannot ask for the reader and silently get none.
        for mode in [LearnedMode::Observe, LearnedMode::Apply] {
            let no_weights = RefineConfig {
                learned: mode,
                ..RefineConfig::default()
            };
            assert_eq!(
                no_weights.validate().unwrap_err(),
                format!(
                    "learned = \"{}\" needs learned_weights, the path of a .mlw weights file",
                    mode.key()
                )
            );
        }
        // observe and apply both need classical refinement on, with a
        // lookback deep enough for the reader's run-up.
        for mode in [LearnedMode::Observe, LearnedMode::Apply] {
            let off = RefineConfig {
                learned: mode,
                learned_weights: Some(PathBuf::from("cwn-b1.mlw")),
                enabled: false,
                ..RefineConfig::default()
            };
            assert_eq!(
                off.validate().unwrap_err(),
                format!(
                    "learned = \"{}\" needs enabled = true and lookback_secs of at least 4.0",
                    mode.key()
                )
            );
            let shallow = RefineConfig {
                learned: mode,
                learned_weights: Some(PathBuf::from("cwn-b1.mlw")),
                lookback_secs: 0.0,
                ..RefineConfig::default()
            };
            assert_eq!(
                shallow.validate().unwrap_err(),
                format!(
                    "learned = \"{}\" needs enabled = true and lookback_secs of at least 4.0",
                    mode.key()
                )
            );
        }
        // admit_below's range, in the existing invalid-value style.
        let admit = RefineConfig {
            learned: LearnedMode::Observe,
            learned_weights: Some(PathBuf::from("cwn-b1.mlw")),
            learned_admit_below: 1.5,
            ..RefineConfig::default()
        };
        assert_eq!(
            admit.validate().unwrap_err(),
            "invalid value: decode.refine.learned_admit_below = 1.5\n  note: must be from 0.0 through 1.0"
        );
        for bad in [f32::NAN, -0.5, 2.0] {
            let cfg = RefineConfig {
                learned: LearnedMode::Observe,
                learned_weights: Some(PathBuf::from("cwn-b1.mlw")),
                learned_admit_below: bad,
                ..RefineConfig::default()
            };
            assert!(cfg.validate().is_err(), "{bad} must be rejected");
        }
        // Off asks for nothing: weights and admit_below may sit unused.
        assert!(RefineConfig {
            learned: LearnedMode::Off,
            learned_weights: None,
            learned_admit_below: 1.0,
            ..RefineConfig::default()
        }
        .validate()
        .is_ok());
    }

    /// MAN-680 (AC5, D3): `same_settings` compares every field by value and
    /// the language prior by pointer.
    #[test]
    fn same_settings_compares_every_field_and_the_prior_by_pointer() {
        let base = DecodeConfig::default();
        assert!(base.same_settings(&DecodeConfig::default()));

        type Edit = fn(&mut DecodeConfig);
        let edits: [(&str, Edit); 24] = [
            ("prior_enabled", |c| c.prior_enabled = true),
            ("prior_weight", |c| c.prior_weight += 1.0),
            ("reading_margin", |c| c.reading_margin += 1.0),
            ("held_readings", |c| c.held_readings += 1),
            ("demod", |c| c.demod.hyst_frac += 0.01),
            ("beam", |c| c.beam.width += 1),
            ("flush_gap_dits", |c| c.flush_gap_dits += 1.0),
            ("engine", |c| c.engine = Engine::Hsmm),
            ("evidence", |c| c.evidence.sigma_u += 0.1),
            ("noise", |c| c.noise.tau_ms += 1.0),
            ("hsmm", |c| c.hsmm.beam += 1),
            ("refine_bw_hz", |c| c.refine_bw_hz = 100.0),
            ("steered_frontend", |c| c.steered_frontend = true),
            ("legacy_alternatives", |c| c.legacy_alternatives = true),
            ("emit_key_transitions", |c| c.emit_key_transitions = true),
            ("turn_recheck", |c| c.turn_recheck = false),
            ("restore_final_element", |c| c.restore_final_element = false),
            ("prefix_gap", |c| c.prefix_gap = false),
            ("short_breaks", |c| c.short_breaks = false),
            ("turn_gap_check", |c| c.turn_gap_check = false),
            ("adjacent_cap", |c| c.adjacent_cap = false),
            ("refine", |c| {
                c.refine = RefineConfig {
                    enabled: !c.refine.enabled,
                    ..c.refine.clone()
                }
            }),
            ("speed_bank", |c| c.speed_bank.width += 1),
            // MAN-645: a loaded reader against none differs, like the
            // prior above.
            ("learned_reader", |c| {
                let weights =
                    crate::learned::seeded_weights(crate::learned::CwnShape::S, 0x006d_616e_7461);
                c.learned_reader = crate::learned::Model::from_weights(&weights)
                    .ok()
                    .map(|m| std::sync::Arc::new(m) as std::sync::Arc<dyn crate::learned::Reader>);
            }),
        ];
        for (field, edit) in edits {
            let mut other = DecodeConfig::default();
            edit(&mut other);
            assert!(!base.same_settings(&other), "{field} change went unseen");
            assert!(!other.same_settings(&base), "{field} change went unseen");
        }

        let shared: Arc<dyn WordPrior> = Arc::new(NoBonus);
        let a = DecodeConfig {
            prior: Some(Arc::clone(&shared)),
            ..DecodeConfig::default()
        };
        let b = DecodeConfig {
            prior: Some(Arc::clone(&shared)),
            ..DecodeConfig::default()
        };
        assert!(a.same_settings(&b), "one Arc is the same prior");
        let c = DecodeConfig {
            prior: Some(Arc::new(NoBonus)),
            ..DecodeConfig::default()
        };
        assert!(
            !a.same_settings(&c),
            "an equal prior in another Arc is not shared"
        );
        assert!(!a.same_settings(&base), "a prior against none differs");
        assert!(!base.same_settings(&a), "none against a prior differs");
    }

    /// MAN-493: `seed_speed_wpm` is refused (no state change) by the hsmm
    /// engine, whose speed never passes through `SpeedTracker`, and
    /// accepted by the two legacy engines.
    #[test]
    fn seed_speed_wpm_is_refused_by_hsmm() {
        for engine in [Engine::Legacy, Engine::EdgeLegacy, Engine::Hsmm] {
            let cfg = DecodeConfig {
                engine,
                ..DecodeConfig::default()
            };
            let mut dec = TrackDecoder::new(1, cfg);
            let ok = dec.seed_speed_wpm(20.0);
            assert_eq!(ok, engine != Engine::Hsmm, "{engine:?}");
        }
        // The refused call leaves the decoder unseeded: no final speed.
        let mut hsmm = TrackDecoder::new(
            1,
            DecodeConfig {
                engine: Engine::Hsmm,
                ..DecodeConfig::default()
            },
        );
        assert!(!hsmm.seed_speed_wpm(20.0));
        assert!(!hsmm
            .finish()
            .iter()
            .any(|e| matches!(e, DecoderEvent::SpeedUpdate { .. })));
        // The accepted call leaves the tracker ready at the seed: the
        // finish-time final report carries the truth speed.
        let mut legacy = TrackDecoder::new(1, DecodeConfig::default());
        assert!(legacy.seed_speed_wpm(20.0));
        let mut saw_wpm = None;
        for e in legacy.finish() {
            if let DecoderEvent::SpeedUpdate { wpm, .. } = e {
                saw_wpm = Some(wpm);
            }
        }
        assert_eq!(saw_wpm, Some(20.0));
    }

    /// Render text as an ideal rectangular envelope at 375 Hz.
    /// 25 WPM => dit = 48 ms = 18 hops exactly (no rounding error).
    fn rect_envelope(text: &str, dit_hops: u32) -> Vec<f32> {
        let mut env = Vec::new();
        let mut push = |level: f32, hops: u32| {
            for _ in 0..hops {
                env.push(level);
            }
        };
        let words: Vec<&str> = text.split_whitespace().collect();
        for (wi, word) in words.iter().enumerate() {
            let chars: Vec<char> = word.chars().collect();
            for (ci, c) in chars.iter().enumerate() {
                let pat = pattern_for(*c).unwrap();
                let els: Vec<char> = pat.chars().collect();
                for (ei, e) in els.iter().enumerate() {
                    push(1.0, if *e == '.' { dit_hops } else { 3 * dit_hops });
                    if ei < els.len() - 1 {
                        push(0.0, dit_hops);
                    }
                }
                if ci < chars.len() - 1 {
                    push(0.0, 3 * dit_hops);
                }
            }
            if wi < words.len() - 1 {
                push(0.0, 7 * dit_hops);
            }
        }
        push(0.0, 8 * dit_hops); // tail so the last word flushes by timeout
        env
    }

    /// MAN-820: `PARIS PARIS` keyed ideally at `dit` hops per dit (so the
    /// tracker is ready), a 7-dit word gap, then `tail`'s `(level, hops)`
    /// segments.
    fn final_element_envelope(dit: u32, tail: &[(f32, u32)]) -> Vec<f32> {
        let mut env = rect_envelope("PARIS PARIS", dit);
        while env.last() == Some(&0.0) {
            env.pop();
        }
        env.extend(std::iter::repeat_n(0.0, 7 * dit as usize));
        for &(level, hops) in tail {
            env.extend(std::iter::repeat_n(level, hops as usize));
        }
        env
    }

    /// MAN-820: `C` (`-.-.`) whose final dit is a `last`-hop mark one
    /// element gap after its last dah, then `after` key-up hops and the
    /// segments in `then`.
    fn c_with_final_mark(dit: u32, last: u32, after: u32, then: &[(f32, u32)]) -> Vec<(f32, u32)> {
        let mut tail = vec![
            (1.0, 3 * dit),
            (0.0, dit),
            (1.0, dit),
            (0.0, dit),
            (1.0, 3 * dit),
            (0.0, dit),
            (1.0, last),
            (0.0, after),
        ];
        tail.extend_from_slice(then);
        tail
    }

    fn final_element_events(env: &[f32], restore: bool) -> Vec<DecoderEvent> {
        let mut dec = TrackDecoder::new(
            1,
            DecodeConfig {
                restore_final_element: restore,
                ..Default::default()
            },
        );
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        events
    }

    /// `(glyph, restored)` of every decoded character.
    fn glyphs_and_restored(events: &[DecoderEvent]) -> Vec<(Glyph, Option<Glyph>)> {
        events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded {
                    glyph, restored, ..
                } => Some((*glyph, *restored)),
                _ => None,
            })
            .collect()
    }

    const FINAL_DIT_HOPS: u32 = 14;

    /// MAN-820 AC1: a `C` whose final dit lasted 4 hops reads `K` (the
    /// debounce absorbs the mark) and offers `C` as its restored glyph, on
    /// the closed-gap path (a following character) and on the 7-dit flush
    /// path (word-final); every other character offers nothing.
    #[test]
    fn final_element_absorbed_by_the_debounce_is_offered_as_restored() {
        let d = FINAL_DIT_HOPS;
        // Closed gap: `C` then `E` in the same word.
        let closed = final_element_envelope(
            d,
            &c_with_final_mark(d, 4, 3 * d, &[(1.0, d), (0.0, 9 * d)]),
        );
        let events = final_element_events(&closed, true);
        assert_eq!(events_to_text(&events), "PARIS PARIS KE");
        let chars = glyphs_and_restored(&events);
        let (k, restored) = chars[chars.len() - 2];
        assert_eq!(k, Glyph::Char('K'));
        assert_eq!(restored, Some(Glyph::Char('C')));
        assert_eq!(chars.iter().filter(|(_, r)| r.is_some()).count(), 1);
        // 7-dit flush: `C` ends the word and the track goes quiet.
        let flushed = final_element_envelope(d, &c_with_final_mark(d, 4, 9 * d, &[]));
        let events = final_element_events(&flushed, true);
        assert_eq!(events_to_text(&events), "PARIS PARIS K");
        let chars = glyphs_and_restored(&events);
        assert_eq!(
            chars.last().copied(),
            Some((Glyph::Char('K'), Some(Glyph::Char('C'))))
        );
        assert_eq!(chars.iter().filter(|(_, r)| r.is_some()).count(), 1);
    }

    /// MAN-820 AC1: a final dit the debounce keeps (5 hops) is already the
    /// character's last element, so nothing is restored.
    #[test]
    fn a_kept_final_element_offers_no_restoration() {
        let d = FINAL_DIT_HOPS;
        let env = final_element_envelope(d, &c_with_final_mark(d, 5, 9 * d, &[]));
        let events = final_element_events(&env, true);
        assert_eq!(events_to_text(&events), "PARIS PARIS C");
        assert!(glyphs_and_restored(&events)
            .iter()
            .all(|(_, r)| r.is_none()));
    }

    /// MAN-820 AC1: a 2-hop mark is under the restore minimum
    /// (`debounce_hops - 2` = 3 hops) and offers nothing.
    #[test]
    fn a_mark_under_the_restore_minimum_offers_nothing() {
        let d = FINAL_DIT_HOPS;
        let env = final_element_envelope(d, &c_with_final_mark(d, 2, 9 * d, &[]));
        let events = final_element_events(&env, true);
        assert_eq!(events_to_text(&events), "PARIS PARIS K");
        assert!(glyphs_and_restored(&events)
            .iter()
            .all(|(_, r)| r.is_none()));
    }

    /// MAN-820 AC1: a short mark followed by less than a character gap is
    /// inside a character, not its final element.
    #[test]
    fn a_short_mark_inside_a_character_is_not_a_final_element() {
        let d = FINAL_DIT_HOPS;
        // `-` , element gap, a 4-hop blip, element gap, then `.-.`: the
        // blip's space continues for only one element gap.
        let tail = [
            (1.0, 3 * d),
            (0.0, d),
            (1.0, 4),
            (0.0, d),
            (1.0, d),
            (0.0, d),
            (1.0, 3 * d),
            (0.0, d),
            (1.0, d),
            (0.0, 9 * d),
        ];
        let env = final_element_envelope(d, &tail);
        let events = final_element_events(&env, true);
        assert!(
            glyphs_and_restored(&events)
                .iter()
                .all(|(_, r)| r.is_none()),
            "{:?}",
            glyphs_and_restored(&events)
        );
    }

    /// MAN-820 AC1: with the switch off, every `restored` is `None` and the
    /// stream equals the switch-on stream with `restored` cleared (winners,
    /// confidences and timestamps are unchanged).
    #[test]
    fn restore_off_leaves_the_event_stream_unchanged() {
        let d = FINAL_DIT_HOPS;
        let env = final_element_envelope(
            d,
            &c_with_final_mark(d, 4, 3 * d, &[(1.0, d), (0.0, 9 * d)]),
        );
        let off = final_element_events(&env, false);
        assert!(glyphs_and_restored(&off).iter().all(|(_, r)| r.is_none()));
        let mut on = final_element_events(&env, true);
        assert!(glyphs_and_restored(&on).iter().any(|(_, r)| r.is_some()));
        for e in &mut on {
            if let DecoderEvent::CharDecoded { restored, .. } = e {
                *restored = None;
            }
        }
        assert_eq!(on, off);
    }

    /// MAN-544: `n` repetitions of `text` at `from` hops per dit, a
    /// 3-dit join at `to` hops, then `m` repetitions at `to`.
    fn rect_step_envelope(text: &str, from: u32, n: usize, to: u32, m: usize) -> Vec<f32> {
        let rep = |k: usize| vec![text; k].join(" ");
        let mut env = rect_envelope(&rep(n), from);
        while env.last() == Some(&0.0) {
            env.pop();
        }
        env.extend(std::iter::repeat_n(0.0, 3 * to as usize));
        env.extend(rect_envelope(&rep(m), to));
        env
    }

    /// MAN-544: decode `env` from `skip` with `bank`; the events and the
    /// decoder.
    fn decode_with_bank(
        env: &[f32],
        skip: usize,
        bank: crate::timing::SpeedBankConfig,
    ) -> (Vec<DecoderEvent>, TrackDecoder) {
        let cfg = DecodeConfig {
            speed_bank: bank,
            ..Default::default()
        };
        let mut dec = TrackDecoder::new(1, cfg);
        let mut events = Vec::new();
        for (i, &a) in env.iter().skip(skip).enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        (events, dec)
    }

    #[test]
    fn observe_only_bank_leaves_events_identical() {
        use crate::timing::SpeedBankConfig;
        let off = SpeedBankConfig {
            width: 1,
            switching: false,
        };
        let observe = SpeedBankConfig {
            width: 3,
            switching: false,
        };
        let cq10 = ["CQ TEST W1AW"; 10].join(" ");
        let hh = ["HH"; 10].join(" ");
        let mo = ["MO"; 10].join(" ");
        let streams: Vec<(&str, Vec<f32>, usize)> = vec![
            ("cq18", rect_envelope(&cq10, 18), 0),
            ("cq9", rect_envelope(&cq10, 9), 0),
            ("hh-from-5", rect_envelope(&hh, 12), 5),
            ("mo12", rect_envelope(&mo, 12), 0),
            (
                "step30to12",
                rect_step_envelope("CQ TEST W1AW", 30, 10, 12, 20),
                0,
            ),
        ];
        for (name, env, skip) in &streams {
            let (a, _) = decode_with_bank(env, *skip, off);
            let (b, dec) = decode_with_bank(env, *skip, observe);
            assert_eq!(a, b, "{name}: observe-only changed the events");
            if *name == "step30to12" {
                let log: Vec<_> = dec.speed_bank().switch_log().copied().collect();
                assert!(
                    log.iter().any(|r| !r.applied),
                    "{name}: no would-switch recorded"
                );
                assert!(log.iter().all(|r| !r.applied), "{log:?}");
            }
        }
    }

    /// MAN-544 (Codex review, PR #544): the bank scores every closed gap
    /// once, the word gaps `check_flush` resolves included. Ten
    /// `CQ TEST W1AW` at 18 hops per dit have 270 marks, so 269 gaps between
    /// them and a trailing space; a bank fed only classified gaps scored 250
    /// of those 270, the rest being word gaps the flush resolved.
    #[test]
    fn bank_scores_flushed_word_gaps_once() {
        let observe = crate::timing::SpeedBankConfig {
            width: 3,
            switching: false,
        };
        let cq10 = ["CQ TEST W1AW"; 10].join(" ");
        let (_, dec) = decode_with_bank(&rect_envelope(&cq10, 18), 0, observe);
        let bank = dec.speed_bank();
        assert_eq!(bank.marks_seen(), 270, "27 marks per CQ TEST W1AW");
        // 269 gaps between marks, and the trailing 8-dit space the flush
        // resolved before `finish`.
        assert_eq!(bank.gaps_seen(), 270);
    }

    #[test]
    fn prior_defaults_off() {
        assert!(!DecodeConfig::default().prior_enabled);
        assert!(DecodeConfig::default().prior.is_none());
    }

    fn prior_events(enabled: bool) -> Vec<DecoderEvent> {
        let mut decoder = TrackDecoder::new(
            7,
            DecodeConfig {
                prior_enabled: enabled,
                ..Default::default()
            },
        );
        let mut events = Vec::new();
        for (i, value) in rect_envelope("CQ W1AW", 23).into_iter().enumerate() {
            events.extend(decoder.push_envelope(value, i as u64 * 256));
        }
        events.extend(decoder.finish());
        events
    }

    #[test]
    fn prior_off_stream_is_byte_identical() {
        // Explicit off and the public default must select the same path,
        // including event cadence and timestamps. Golden V1/V2/V3 lock the
        // historical output independently.
        let mut decoder = TrackDecoder::new(7, DecodeConfig::default());
        let mut events = Vec::new();
        for (i, value) in rect_envelope("CQ W1AW", 23).into_iter().enumerate() {
            events.extend(decoder.push_envelope(value, i as u64 * 256));
        }
        events.extend(decoder.finish());
        assert_eq!(
            serde_json::to_vec(&events).unwrap(),
            serde_json::to_vec(&prior_events(false)).unwrap()
        );
        assert!(!events
            .iter()
            .any(|e| matches!(e, DecoderEvent::ReadingsHeld { .. })));
    }

    fn alternatives_events(text: &str, dit_hops: u32, cfg: DecodeConfig) -> Vec<DecoderEvent> {
        let mut decoder = TrackDecoder::new(7, cfg);
        let mut events = Vec::new();
        for (i, value) in rect_envelope(text, dit_hops).into_iter().enumerate() {
            events.extend(decoder.push_envelope(value, i as u64 * 256));
        }
        events.extend(decoder.finish());
        events
    }

    fn legacy_alternatives_cfg(on: bool) -> DecodeConfig {
        DecodeConfig {
            legacy_alternatives: on,
            ..DecodeConfig::default()
        }
    }

    fn strip_alternatives(events: &[DecoderEvent]) -> Vec<DecoderEvent> {
        events
            .iter()
            .cloned()
            .map(|e| match e {
                DecoderEvent::CharDecoded {
                    track_id,
                    sample_ts,
                    glyph,
                    confidence,
                    ..
                } => DecoderEvent::char_decoded(track_id, sample_ts, glyph, confidence),
                other => other,
            })
            .collect()
    }

    fn alternatives_of(events: &[DecoderEvent]) -> Vec<(f32, Vec<(Glyph, f32)>)> {
        events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded {
                    confidence,
                    alternatives,
                    ..
                } => Some((*confidence, alternatives.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn legacy_alternatives_defaults_off() {
        assert!(!DecodeConfig::default().legacy_alternatives);
    }

    fn key_transitions_cfg(on: bool) -> DecodeConfig {
        DecodeConfig {
            emit_key_transitions: on,
            ..DecodeConfig::default()
        }
    }

    /// MAN-608: the export is off by default, and on it adds
    /// `KeyTransition`s and changes no other event.
    #[test]
    fn key_transitions_off_by_default_and_change_nothing_else() {
        assert!(!DecodeConfig::default().emit_key_transitions);
        let off = alternatives_events("CQ W1AW", 23, DecodeConfig::default());
        assert!(!off
            .iter()
            .any(|e| matches!(e, DecoderEvent::KeyTransition { .. })));
        let on = alternatives_events("CQ W1AW", 23, key_transitions_cfg(true));
        let rest: Vec<DecoderEvent> = on
            .iter()
            .filter(|e| !matches!(e, DecoderEvent::KeyTransition { .. }))
            .cloned()
            .collect();
        assert_eq!(
            serde_json::to_vec(&rest).unwrap(),
            serde_json::to_vec(&off).unwrap()
        );
    }

    /// MAN-608: the export is the clean envelope's own keying -- the first
    /// decided hop (`first`, key down at hop 0), then a change at every
    /// element edge -- and replaying it as a two-level envelope reproduces
    /// both the decisions and the decode.
    #[test]
    fn key_transitions_record_and_replay_the_keying() {
        let env = rect_envelope("CQ W1AW", 23);
        let on = alternatives_events("CQ W1AW", 23, key_transitions_cfg(true));
        let kt: Vec<(u64, bool, bool)> = on
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::KeyTransition {
                    sample_ts,
                    key_down,
                    first,
                    ..
                } => Some((sample_ts / 256, *key_down, *first)),
                _ => None,
            })
            .collect();
        let mut want = vec![(0, true, true)];
        for (i, w) in env.windows(2).enumerate() {
            if (w[0] > 0.5) != (w[1] > 0.5) {
                want.push((i as u64 + 1, w[1] > 0.5, false));
            }
        }
        assert_eq!(kt, want);
        // Replay the export at other levels: same decisions, same text.
        let mut dec = TrackDecoder::new(7, key_transitions_cfg(true));
        let mut replayed = Vec::new();
        let mut next = 0;
        let mut down = false;
        for hop in 0..env.len() as u64 {
            while next < kt.len() && kt[next].0 <= hop {
                down = kt[next].1;
                next += 1;
            }
            replayed.extend(dec.push_envelope(if down { 0.7 } else { 0.01 }, hop * 256));
        }
        replayed.extend(dec.finish());
        let text = |ev: &[DecoderEvent]| events_to_text(ev);
        assert_eq!(text(&replayed), text(&on));
        assert_eq!(text(&on), "CQ W1AW");
        assert_eq!(
            replayed
                .iter()
                .filter(|e| matches!(e, DecoderEvent::KeyTransition { .. }))
                .count(),
            kt.len()
        );
    }

    #[test]
    fn legacy_alternatives_off_stream_is_byte_identical() {
        let explicit = alternatives_events("CQ W1AW", 23, legacy_alternatives_cfg(false));
        let default = alternatives_events("CQ W1AW", 23, DecodeConfig::default());
        assert_eq!(
            serde_json::to_vec(&explicit).unwrap(),
            serde_json::to_vec(&default).unwrap()
        );
        assert!(alternatives_of(&explicit)
            .iter()
            .all(|(_, alts)| alts.is_empty()));
    }

    #[test]
    fn legacy_alternatives_on_keeps_winners_and_timestamps() {
        let off = alternatives_events("CQ W1AW", 23, legacy_alternatives_cfg(false));
        let on = alternatives_events("CQ W1AW", 23, legacy_alternatives_cfg(true));
        assert_eq!(
            serde_json::to_vec(&strip_alternatives(&on)).unwrap(),
            serde_json::to_vec(&off).unwrap()
        );
        assert_eq!(events_to_text(&on), "CQ W1AW");
    }

    #[test]
    fn legacy_alternatives_on_emits_beam_runner_ups() {
        // A longer text at a dit length that is not a whole number of
        // hops gives the beam survivors beside the winner.
        let text = "CQ CQ DE W1AW W1AW K 5NN TU";
        let on = alternatives_events(text, 7, legacy_alternatives_cfg(true));
        let off = alternatives_events(text, 7, legacy_alternatives_cfg(false));
        assert_eq!(
            serde_json::to_vec(&strip_alternatives(&on)).unwrap(),
            serde_json::to_vec(&off).unwrap()
        );
        let chars = alternatives_of(&on);
        assert!(!chars.is_empty());
        assert!(
            chars.iter().any(|(_, alts)| !alts.is_empty()),
            "no character carried a beam runner-up"
        );
        let max_alts = BeamConfig::default().width - 1;
        for (confidence, alts) in &chars {
            assert!(alts.len() <= max_alts, "{alts:?}");
            for (_, mass) in alts {
                assert!(mass.is_finite() && *mass >= 0.0, "{alts:?}");
                assert!(*mass <= *confidence, "{confidence} {alts:?}");
            }
            assert!(alts.windows(2).all(|w| w[0].1 >= w[1].1), "{alts:?}");
        }
    }

    #[test]
    fn legacy_alternatives_ignored_on_prior_path() {
        let prior = |on: bool| {
            alternatives_events(
                "CQ W1AW",
                23,
                DecodeConfig {
                    prior_enabled: true,
                    legacy_alternatives: on,
                    ..DecodeConfig::default()
                },
            )
        };
        assert_eq!(
            serde_json::to_vec(&prior(true)).unwrap(),
            serde_json::to_vec(&prior(false)).unwrap()
        );
    }

    #[test]
    fn prior_on_commits_word_at_settlement_preserving_timestamps() {
        let off = prior_events(false);
        let on = prior_events(true);
        let chars = |events: &[DecoderEvent]| {
            events
                .iter()
                .filter_map(|e| match e {
                    DecoderEvent::CharDecoded {
                        glyph, sample_ts, ..
                    } => Some((*glyph, *sample_ts)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(chars(&off), chars(&on));
        assert_eq!(events_to_text(&on), "CQ W1AW");
        // Per-word commits are adjacent even when meta/timing events occur
        // during reception of the word.
        let w = on
            .iter()
            .position(|e| {
                matches!(
                    e,
                    DecoderEvent::CharDecoded {
                        glyph: Glyph::Char('W'),
                        ..
                    }
                )
            })
            .unwrap();
        assert!(on[w..w + 4]
            .iter()
            .all(|e| matches!(e, DecoderEvent::CharDecoded { .. })));
        assert_eq!(
            serde_json::to_vec(&on).unwrap(),
            serde_json::to_vec(&prior_events(true)).unwrap()
        );
    }

    /// Rectangular envelope helper with `depth_db` keying depth (the existing
    /// `rect_envelope` is 0/1; deep keying is what breaks the legacy chain).
    /// Applies the same 4-hop linear ramp as evidence.rs's `keyed()` test
    /// helper on every edge, emulating the SPEC v2 §1.2 channel filter --
    /// without it a rectangular envelope doesn't exercise the legacy bias
    /// this test exists to catch.
    fn rect_envelope_depth(text: &str, dit_hops: u32, depth_db: f32) -> Vec<f32> {
        let lo = 10f32.powf(-depth_db / 20.0);
        let v: Vec<f32> = rect_envelope(text, dit_hops)
            .into_iter()
            .map(|v| if v > 0.5 { 1.0 } else { lo })
            .collect();
        let mut out = v.clone();
        for i in 1..v.len() {
            if (v[i] - v[i - 1]).abs() > 0.1 {
                for j in 0..4 {
                    let k = i + j;
                    if k < out.len() {
                        let f = (j as f32 + 0.5) / 4.0;
                        out[k] = v[i - 1] + f * (v[i] - v[i - 1]);
                    }
                }
            }
        }
        out
    }

    fn decode_with(engine: Engine, env: &[f32]) -> String {
        decode_with_cfg(
            DecodeConfig {
                engine,
                ..Default::default()
            },
            env,
        )
    }

    /// MAN-825: `decode_with` on an explicit config.
    fn decode_with_cfg(cfg: DecodeConfig, env: &[f32]) -> String {
        let mut dec = TrackDecoder::new(1, cfg);
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        events_to_text(&events)
    }

    /// MAN-653: an ideal envelope at `dit` hops per dit. Each `(c, gap)`
    /// keys glyph `c` (`#` and `~` are garbles) and then `gap` dits
    /// of key-up; the last gap is the tail. Also returns each gap's first
    /// sample counter at 256 samples per hop.
    fn keyed_gaps(glyphs: &[(char, f32)], dit: u32) -> (Vec<f32>, Vec<u64>) {
        let mut env = Vec::new();
        let mut starts = Vec::new();
        for &(c, gap) in glyphs {
            let pattern = match c {
                '#' => "--------",
                '~' => "-......",
                _ => pattern_for(c).unwrap(),
            };
            for (ei, e) in pattern.chars().enumerate() {
                if ei > 0 {
                    env.extend(std::iter::repeat_n(0.0, dit as usize));
                }
                let n = if e == '.' { dit } else { 3 * dit };
                env.extend(std::iter::repeat_n(1.0, n as usize));
            }
            starts.push(env.len() as u64 * 256);
            env.extend(std::iter::repeat_n(
                0.0,
                (gap * dit as f32).round() as usize,
            ));
        }
        (env, starts)
    }

    /// MAN-653: decode `env` on a `Legacy` decoder seeded at 25 WPM (18
    /// hops per dit), calling `note_input_gap` before sample `loss_at`.
    fn decode_seeded(env: &[f32], loss_at: Option<usize>) -> Vec<DecoderEvent> {
        decode_seeded_with(DecodeConfig::default(), env, loss_at)
    }

    /// MAN-825: `decode_seeded` on an explicit config.
    fn decode_seeded_with(
        cfg: DecodeConfig,
        env: &[f32],
        loss_at: Option<usize>,
    ) -> Vec<DecoderEvent> {
        let mut dec = TrackDecoder::new(1, cfg);
        assert!(dec.seed_speed_wpm(25.0));
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            if loss_at == Some(i) {
                events.extend(dec.note_input_gap());
            }
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        events
    }

    fn keyed_text(glyphs: &[(char, f32)]) -> String {
        keyed_text_with(DecodeConfig::default(), glyphs)
    }

    /// MAN-825: `keyed_text` on an explicit config.
    fn keyed_text_with(cfg: DecodeConfig, glyphs: &[(char, f32)]) -> String {
        let (env, _) = keyed_gaps(glyphs, 18);
        events_to_text(&decode_seeded_with(cfg, &env, None))
    }

    /// MAN-825 AC1: every `--without` switch on `DecodeConfig` is on by
    /// default, so a decode without the flag is unchanged.
    #[test]
    fn without_switches_are_on_by_default() {
        let cfg = DecodeConfig::default();
        assert!(cfg.turn_recheck);
        assert!(cfg.restore_final_element);
        assert!(cfg.prefix_gap);
        assert!(cfg.short_breaks);
        assert!(cfg.turn_gap_check);
        assert!(cfg.adjacent_cap);
    }

    /// MAN-825 AC3: `--without prefix-gap` restores the word break after a
    /// callsign prefix that MAN-653 removed.
    #[test]
    fn prefix_gap_off_ends_the_word_at_a_long_prefix_gap() {
        let keyed = |parts: &[(&str, f32)]| -> Vec<(char, f32)> {
            parts.iter().flat_map(|&(w, g)| word(w, g)).collect()
        };
        let off = || DecodeConfig {
            prefix_gap: false,
            ..Default::default()
        };
        for (parts, on, without) in [
            (&[("NZ0", 6.0), ("T", 10.0)][..], "NZ0T", "NZ0 T"),
            (
                &[("CQDENZ0", 6.0), ("T", 10.0)][..],
                "CQDENZ0T",
                "CQDENZ0 T",
            ),
            (&[("K4", 6.0), ("X", 10.0)][..], "K4X", "K4 X"),
            // MAN-698: the prefix join rides on the same switch.
            (&[("NZ", 6.0), ("0T", 10.0)][..], "NZ0T", "NZ 0T"),
        ] {
            assert_eq!(keyed_text(&keyed(parts)), on, "{parts:?}");
            assert_eq!(keyed_text_with(off(), &keyed(parts)), without, "{parts:?}");
        }
    }

    /// MAN-825 AC4: `--without short-breaks` delivers text as the gap
    /// classifier read it: the `TEST RIG S OK` keying of
    /// `paired_short_gaps_commit_at_original_timestamps` loses the two
    /// word breaks MAN-653's stage added.
    #[test]
    fn short_breaks_off_delivers_text_as_classified() {
        let glyphs = [
            ('T', 3.0),
            ('E', 3.0),
            ('S', 3.0),
            ('T', 4.5),
            ('R', 3.0),
            ('I', 3.0),
            ('G', 10.0),
            ('S', 4.4),
            ('O', 3.0),
            ('K', 10.0),
        ];
        let (env, starts) = keyed_gaps(&glyphs, 18);
        assert_eq!(events_to_text(&decode_seeded(&env, None)), "TEST RIG S OK");
        let cfg = DecodeConfig {
            short_breaks: false,
            ..Default::default()
        };
        let events = decode_seeded_with(cfg, &env, None);
        assert_eq!(events_to_text(&events), "TESTRIG SOK");
        let words: Vec<u64> = text_events(&events)
            .iter()
            .filter(|t| t.0.is_none())
            .map(|t| t.1)
            .collect();
        assert!(!words.contains(&starts[3]), "{words:?}");
        assert!(!words.contains(&starts[7]), "{words:?}");
        // MAN-698: pairing is off, but the prefix join still runs.
        let call: Vec<(char, f32)> = [word("NZ", 6.0), word("0T", 10.0)].concat();
        let cfg = DecodeConfig {
            short_breaks: false,
            ..Default::default()
        };
        assert_eq!(keyed_text_with(cfg, &call), "NZ0T");
    }

    /// MAN-698: feed one glyph to the text stage at `i * 1000` samples,
    /// with its trailing gap `(ms at a 1 ms dit, word, room)`, then
    /// resolve. A word gap is followed by its word event.
    fn feed_stage(
        sb: &mut ShortBreaks,
        out: &mut Vec<DecoderEvent>,
        i: u64,
        c: char,
        gap: Option<(f32, bool, bool)>,
    ) {
        let ts = i * 1000;
        let glyph = Glyph::Char(c);
        let note = gap.map(|(ms, word, room)| GapNote {
            ts,
            ms,
            unit: 1.0,
            word,
            protected: false,
            room,
        });
        sb.push_char(
            DecoderEvent::char_decoded(1, ts, glyph, 1.0),
            ts,
            glyph,
            note,
            out,
        );
        if gap.is_some_and(|g| g.1) {
            sb.push_word(DecoderEvent::word_boundary(1, ts), ts, out);
        }
        sb.resolve(out);
    }

    /// MAN-698 AC4: a call keyed with a long gap before its digit, under
    /// the threshold the prefix raise would select, decodes whole. Every
    /// character keeps its gap-start counter and no word event falls
    /// inside the call.
    #[test]
    fn prefix_join_keeps_a_call_whole_before_its_digit() {
        for (parts, want) in [
            (&[("NZ", 6.0), ("0T", 10.0)][..], "NZ0T"),
            // `NZ` 6 `0` 6 `T` needs the sender's real word gap learned
            // first: alone, its 6-dit `NZ|0` is the only learned word gap,
            // and MAN-738's cap (0.9 x 6 = 5.4 dits) leaves `0|T` no room.
            (
                &[("CQ", 7.0), ("NZ", 6.0), ("0", 6.0), ("T", 10.0)][..],
                "CQ NZ0T",
            ),
            (&[("NZ", 6.0), ("0", 5.2), ("T", 10.0)][..], "NZ0T"),
            (&[("KC", 6.0), ("4X", 10.0)][..], "KC4X"),
            // Only the break after `TU` or `CQ` stays: a call with that
            // prefix keyed close still joins after its digit.
            (&[("TU2", 6.0), ("CI", 10.0)][..], "TU2CI"),
            (&[("CQ7", 6.0), ("AA", 10.0)][..], "CQ7AA"),
            // One letter of either word is not enough.
            (&[("TA", 6.0), ("2X", 10.0)][..], "TA2X"),
            (&[("CU", 6.0), ("2X", 10.0)][..], "CU2X"),
            // A word break after the suffix `N` ends the call: the next
            // word's `N` is not a `5NN` report.
            (&[("NZ", 6.0), ("5N", 10.0), ("NA", 10.0)][..], "NZ5N NA"),
        ] {
            let glyphs: Vec<(char, f32)> = parts.iter().flat_map(|&(w, g)| word(w, g)).collect();
            let (env, starts) = keyed_gaps(&glyphs, 18);
            let events = decode_seeded(&env, None);
            assert_eq!(events_to_text(&events), want, "{parts:?}");
            assert_glyphs_once(&events, &glyphs, &starts);
            // Word events only where `want` has a space, plus the tail.
            let mut expect = Vec::new();
            let mut n = 0;
            for c in want.chars() {
                if c == ' ' {
                    expect.push(starts[n - 1]);
                } else {
                    n += 1;
                }
            }
            let last = *starts.last().unwrap();
            let words: Vec<u64> = text_events(&events)
                .iter()
                .filter(|t| t.0.is_none() && t.1 < last)
                .map(|t| t.1)
                .collect();
            assert_eq!(words, expect, "{parts:?}: word events");
        }
    }

    /// MAN-698 AC5: word breaks outside the call shape, or longer than the
    /// prefix raise allows, stay where the classifier put them.
    #[test]
    fn prefix_join_leaves_other_word_breaks() {
        for (parts, want) in [
            // MAN-738's cap: 7 dits is above 0.9 x the 7-dit word gap.
            (&[("NZ", 7.0), ("0T", 10.0)][..], "NZ 0T"),
            // Three letters before the digit.
            (&[("DE", 6.0), ("NZ0T", 10.0)][..], "DE NZ0T"),
            // No letter after the digit.
            (&[("ES", 6.0), ("73", 10.0)][..], "ES 73"),
            (&[("UR", 6.0), ("599", 10.0)][..], "UR 599"),
            // A lone letter never joins (a misread first letter of a
            // faded call), in or outside `BFGIKMNRW`.
            (&[("S", 6.0), ("9A", 10.0)][..], "S 9A"),
            (&[("K", 6.0), ("4X", 10.0)][..], "K 4X"),
            (&[("I", 6.0), ("4UMU", 10.0)][..], "I 4UMU"),
            // MAN-835: a word break between the two letters stays, so a
            // stray letter never joins a good call (owner replay, FT8-gap
            // capture), and `N Z 0T` stays split (track 16534's miss).
            (&[("C", 6.0), ("N8OO", 10.0)][..], "C N8OO"),
            (&[("T", 6.0), ("N7HRK", 10.0)][..], "T N7HRK"),
            (&[("N", 6.0), ("W5T", 10.0)][..], "N W5T"),
            (&[("N", 6.0), ("Z", 6.0), ("0T", 10.0)][..], "N Z 0T"),
            // The cut-number report.
            (&[("UR", 6.0), ("5NN", 10.0)][..], "UR 5NN"),
            (&[("TU", 6.0), ("5NN", 10.0)][..], "TU 5NN"),
            (&[("R", 6.0), ("5NN", 10.0)][..], "R 5NN"),
            // `TU` and `CQ` never join the call after them (owner replay,
            // B2), wherever else that call has a word gap.
            (&[("TU", 6.0), ("9A7A", 10.0)][..], "TU 9A7A"),
            (&[("CQ", 6.0), ("9A4M", 10.0)][..], "CQ 9A4M"),
            (&[("TU", 6.0), ("4", 5.2), ("Z5LA", 10.0)][..], "TU 4 Z5LA"),
            // A flushed word break.
            (&[("NZ", 10.0), ("0T", 10.0)][..], "NZ 0T"),
        ] {
            let glyphs: Vec<(char, f32)> = parts.iter().flat_map(|&(w, g)| word(w, g)).collect();
            assert_eq!(keyed_text(&glyphs), want, "{parts:?}");
        }
    }

    /// MAN-698 AC6: a pending join holds only the glyphs it can change and
    /// releases them exactly as classified when it cannot confirm.
    #[test]
    fn prefix_join_releases_original_events_when_unconfirmed() {
        let room = Some((6.0, true, true));
        let char_gap = Some((3.0, false, false));
        let classified = [
            (Some('N'), 0),
            (Some('Z'), 1000),
            (None, 1000),
            (Some('0'), 2000),
            (Some('T'), 3000),
        ];
        // Confirmed: the word event after `Z` is dropped, counters kept.
        let mut sb = ShortBreaks::new(1);
        let mut out = Vec::new();
        feed_stage(&mut sb, &mut out, 0, 'N', char_gap);
        assert!(sb.held.is_empty(), "a character-gapped letter is released");
        feed_stage(&mut sb, &mut out, 1, 'Z', room);
        assert_eq!(sb.held.len(), 1, "a word gap with room is held");
        feed_stage(&mut sb, &mut out, 2, '0', char_gap);
        feed_stage(&mut sb, &mut out, 3, 'T', char_gap);
        sb.release_all(&mut out);
        assert_eq!(
            text_events(&out),
            [
                (Some('N'), 0),
                (Some('Z'), 1000),
                (Some('0'), 2000),
                (Some('T'), 3000)
            ]
        );
        // A word gap without room is released at once.
        let mut sb = ShortBreaks::new(1);
        let mut out = Vec::new();
        feed_stage(&mut sb, &mut out, 0, 'N', char_gap);
        feed_stage(&mut sb, &mut out, 1, 'Z', Some((6.0, true, false)));
        assert!(sb.held.is_empty());
        feed_stage(&mut sb, &mut out, 2, '0', char_gap);
        feed_stage(&mut sb, &mut out, 3, 'T', char_gap);
        sb.release_all(&mut out);
        assert_eq!(text_events(&out), classified);
        // A garble and a prosign each release the held text and start a
        // fresh word, so the digit after them joins nothing.
        for cut in ["garble", "prosign"] {
            let mut sb = ShortBreaks::new(1);
            let mut out = Vec::new();
            feed_stage(&mut sb, &mut out, 0, 'N', char_gap);
            feed_stage(&mut sb, &mut out, 1, 'Z', room);
            if cut == "garble" {
                sb.release_all(&mut out);
                sb.prev_gap = HeldGap::Hard;
            } else {
                let ar = Glyph::Prosign(crate::tree::Prosign::Ar);
                sb.push_char(
                    DecoderEvent::char_decoded(1, 1500, ar, 1.0),
                    1500,
                    ar,
                    None,
                    &mut out,
                );
            }
            assert!(sb.held.is_empty(), "{cut}");
            feed_stage(&mut sb, &mut out, 2, '0', char_gap);
            feed_stage(&mut sb, &mut out, 3, 'T', char_gap);
            sb.release_all(&mut out);
            assert_eq!(events_to_text(&out), "NZ 0T", "{cut}");
        }
        // Through the decoder: the end of the track, an input loss, a
        // regime change and the 6 s join deadline (not the 3 s one).
        for cut in ["end", "loss", "regime", "deadline"] {
            let mut dec = TrackDecoder::new(1, DecodeConfig::default());
            let mut out = Vec::new();
            feed_stage(&mut dec.short_breaks, &mut out, 0, 'N', char_gap);
            feed_stage(&mut dec.short_breaks, &mut out, 1, 'Z', room);
            assert_eq!(dec.short_breaks.held.len(), 1, "{cut}");
            match cut {
                "end" => out.extend(dec.finish()),
                "loss" => out.extend(dec.note_input_gap()),
                "regime" => {
                    dec.short_breaks.regime = dec.tracker.regime().wrapping_add(1);
                    let start = out.len();
                    dec.deliver_text(&mut out, start, false);
                }
                _ => {
                    let since = dec.short_breaks.since;
                    dec.short_breaks.hops = since + SHORT_BREAK_DEADLINE_HOPS;
                    let start = out.len();
                    dec.deliver_text(&mut out, start, false);
                    assert_eq!(dec.short_breaks.held.len(), 1, "held past 3 s");
                    dec.short_breaks.hops = since + PREFIX_JOIN_DEADLINE_HOPS;
                    let start = out.len();
                    dec.deliver_text(&mut out, start, false);
                }
            }
            assert!(dec.short_breaks.held.is_empty(), "{cut}");
            assert_eq!(
                text_events(&out),
                [(Some('N'), 0), (Some('Z'), 1000), (None, 1000)],
                "{cut}"
            );
        }
    }

    /// MAN-835: a letter after a gap with no timing record and no word
    /// event may be inside a word, so it cannot start a prefix join (the
    /// owner replay read `CQ W1AW/1` as `CQW1AW/1`). After a word event
    /// it can.
    #[test]
    fn prefix_join_needs_a_known_word_start() {
        let room = Some((6.0, true, true));
        let char_gap = Some((3.0, false, false));
        for (flush, gaps, want) in [
            // `C`, no record, `QW` 6 `1A`: three letters before the digit.
            (false, [char_gap, room], "CQW 1A"),
            // `C`, no record, `Q` 6 `W1A`: the replay's shape.
            (false, [room, char_gap], "CQ W1A"),
            // A flushed word event after `C` starts the word at `Q`.
            (true, [char_gap, room], "C QW1A"),
        ] {
            let mut sb = ShortBreaks::new(1);
            let mut out = Vec::new();
            feed_stage(&mut sb, &mut out, 0, 'C', None);
            if flush {
                sb.push_word(DecoderEvent::word_boundary(1, 0), 0, &mut out);
            }
            feed_stage(&mut sb, &mut out, 1, 'Q', gaps[0]);
            feed_stage(&mut sb, &mut out, 2, 'W', gaps[1]);
            feed_stage(&mut sb, &mut out, 3, '1', char_gap);
            feed_stage(&mut sb, &mut out, 4, 'A', char_gap);
            sb.release_all(&mut out);
            assert_eq!(events_to_text(&out), want, "flush {flush}");
        }
    }

    /// MAN-835: a garbled character ends the word as a hard boundary. A
    /// word event after it starts the next word, so a call there still
    /// joins; with no word event it does not.
    #[test]
    fn prefix_join_after_a_garble_needs_its_word_event() {
        let room = Some((6.0, true, true));
        let char_gap = Some((3.0, false, false));
        for (word_ev, want) in [(true, "NZ0T"), (false, "NZ 0T")] {
            let mut dec = TrackDecoder::new(1, DecodeConfig::default());
            let mut out = Vec::new();
            let start = out.len();
            if word_ev {
                out.push(DecoderEvent::word_boundary(1, 1000));
            }
            dec.gap_notes.push(GapNote {
                ts: 1000,
                ms: 6.0,
                unit: 1.0,
                word: word_ev,
                protected: false,
                room: false,
            });
            dec.deliver_text(&mut out, start, false);
            assert_eq!(dec.short_breaks.prev_gap, HeldGap::Hard, "{word_ev}");
            feed_stage(&mut dec.short_breaks, &mut out, 2, 'N', char_gap);
            feed_stage(&mut dec.short_breaks, &mut out, 3, 'Z', room);
            feed_stage(&mut dec.short_breaks, &mut out, 4, '0', char_gap);
            feed_stage(&mut dec.short_breaks, &mut out, 5, 'T', char_gap);
            dec.short_breaks.release_all(&mut out);
            assert_eq!(events_to_text(&out), want, "word event {word_ev}");
        }
    }

    /// MAN-698 AC6: a turn pause that closes the gap after the suffix
    /// letter arrives with that letter; the letter is resolved first, so
    /// the held prefix still joins. A regime change still releases first.
    #[test]
    fn prefix_join_resolves_before_a_turn_pause() {
        let char_gap = Some((3.0, false, false));
        for (regime, want) in [(false, "NZ0T"), (true, "NZ 0T")] {
            let mut dec = TrackDecoder::new(1, DecodeConfig::default());
            let mut out = Vec::new();
            feed_stage(&mut dec.short_breaks, &mut out, 0, 'N', char_gap);
            feed_stage(
                &mut dec.short_breaks,
                &mut out,
                1,
                'Z',
                Some((6.0, true, true)),
            );
            feed_stage(&mut dec.short_breaks, &mut out, 2, '0', char_gap);
            assert_eq!(dec.short_breaks.held.len(), 2);
            if regime {
                dec.short_breaks.regime = dec.tracker.regime().wrapping_add(1);
            }
            let start = out.len();
            out.push(DecoderEvent::char_decoded(1, 3000, Glyph::Char('T'), 1.0));
            out.push(DecoderEvent::word_boundary(1, 3000));
            dec.gap_notes.push(GapNote {
                ts: 3000,
                ms: 40.0,
                unit: 1.0,
                word: true,
                protected: false,
                room: false,
            });
            dec.gap_notes_break = true;
            dec.deliver_text(&mut out, start, false);
            assert!(dec.short_breaks.held.is_empty(), "regime {regime}");
            if !regime {
                assert_eq!(dec.short_breaks.prev_gap, HeldGap::Hard);
            }
            assert_eq!(events_to_text(&out), want, "regime {regime}");
            let chars: Vec<u64> = text_events(&out)
                .iter()
                .filter(|t| t.0.is_some())
                .map(|t| t.1)
                .collect();
            assert_eq!(chars, [0, 1000, 2000, 3000]);
        }
    }

    /// MAN-698 AC8: the join changes text events only. Every other event
    /// matches the same keying decoded with the whole text stage off (the
    /// prefix raise never applies to `NZ` 6 `0T`).
    #[test]
    fn prefix_join_changes_text_events_only() {
        let glyphs: Vec<(char, f32)> = [word("NZ", 6.0), word("0T", 10.0)].concat();
        let (env, _) = keyed_gaps(&glyphs, 18);
        let others = |cfg: DecodeConfig| -> Vec<DecoderEvent> {
            decode_seeded_with(cfg, &env, None)
                .into_iter()
                .filter(|e| {
                    !matches!(
                        e,
                        DecoderEvent::CharDecoded { .. } | DecoderEvent::WordBoundary { .. }
                    )
                })
                .collect()
        };
        let on = decode_seeded(&env, None);
        assert_eq!(events_to_text(&on), "NZ0T");
        let off = DecodeConfig {
            prefix_gap: false,
            short_breaks: false,
            ..Default::default()
        };
        assert_eq!(
            events_to_text(&decode_seeded_with(off.clone(), &env, None)),
            "NZ 0T"
        );
        let base = others(off);
        assert!(!base.is_empty());
        assert_eq!(others(DecodeConfig::default()), base);
    }

    fn word(text: &str, gap: f32) -> Vec<(char, f32)> {
        let n = text.chars().count();
        text.chars()
            .enumerate()
            .map(|(i, c)| (c, if i + 1 == n { gap } else { 3.0 }))
            .collect()
    }

    /// MAN-653 AC7: a closed character gap above the word threshold but
    /// under the flush stays inside the word only after an incomplete
    /// callsign prefix. Other words, element gaps and flushes keep their
    /// classes, and every event keeps its gap-start sample counter.
    #[test]
    fn callsign_prefix_keeps_a_nominal_word_gap() {
        // MAN-738: the prefix raise stops below the sender's word gap, so a
        // 7-dit word gap after `R0` or `NZ0` is still a word break.
        let keyed = |parts: &[(&str, f32)]| -> Vec<(char, f32)> {
            parts.iter().flat_map(|&(w, g)| word(w, g)).collect()
        };
        assert_eq!(keyed_text(&keyed(&[("R0", 7.0), ("AA", 10.0)])), "R0 AA");
        assert_eq!(keyed_text(&keyed(&[("NZ0", 7.0), ("T", 10.0)])), "NZ0 T");
        assert_eq!(keyed_text(&keyed(&[("NZ0", 6.0), ("T", 10.0)])), "NZ0T");
    }

    #[test]
    fn callsign_prefix_extends_closed_gap_only() {
        let keyed = |parts: &[(&str, f32)]| -> Vec<(char, f32)> {
            parts.iter().flat_map(|&(w, g)| word(w, g)).collect()
        };
        // 6.0 dits: a word gap at the nominal 5.0, a character gap under
        // the prefix scale (capped at the 7.0 flush).
        assert_eq!(keyed_text(&keyed(&[("NZ0", 6.0), ("T", 10.0)])), "NZ0T");
        assert_eq!(
            keyed_text(&keyed(&[("CQDENZ0", 6.0), ("T", 10.0)])),
            "CQDENZ0T"
        );
        assert_eq!(keyed_text(&keyed(&[("K4", 6.0), ("X", 10.0)])), "K4X");
        // No digit yet, an excluded one-letter shape, an ordinary word.
        assert_eq!(keyed_text(&keyed(&[("NZE", 6.0), ("T", 10.0)])), "NZE T");
        assert_eq!(keyed_text(&keyed(&[("S9", 6.0), ("T", 10.0)])), "S9 T");
        assert_eq!(keyed_text(&keyed(&[("CQ", 6.0), ("DE", 10.0)])), "CQ DE");
        // A genuine flush still ends the word after a prefix.
        assert_eq!(keyed_text(&keyed(&[("NZ0", 10.0), ("T", 10.0)])), "NZ0 T");
        // An element gap after the prefix emits no character: `A` stays
        // one glyph, not `E` then `T`.
        assert_eq!(keyed_text(&keyed(&[("NZ0A", 10.0)])), "NZ0A");

        // Timestamps: the `0` is stamped at its gap's start, with no word
        // event between it and the `T`; without the prefix the word event
        // shares the `E`'s gap-start counter.
        let (env, starts) = keyed_gaps(&keyed(&[("NZ0", 6.0), ("T", 10.0)]), 18);
        let events = decode_seeded(&env, None);
        let texts: Vec<(Option<char>, u64)> = events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded {
                    glyph, sample_ts, ..
                } => Some((glyph.text_char(), *sample_ts)),
                DecoderEvent::WordBoundary { sample_ts, .. } => Some((None, *sample_ts)),
                _ => None,
            })
            .collect();
        let zero = texts.iter().position(|t| t.0 == Some('0')).unwrap();
        assert_eq!(texts[zero].1, starts[2], "{texts:?}");
        assert_eq!(texts[zero + 1].0, Some('T'), "{texts:?}");
        assert_eq!(texts[zero + 1].1, starts[3], "{texts:?}");

        let (env, starts) = keyed_gaps(&keyed(&[("NZE", 6.0), ("T", 10.0)]), 18);
        let events = decode_seeded(&env, None);
        let e_ts = events
            .iter()
            .find_map(|e| match e {
                DecoderEvent::CharDecoded {
                    glyph: Glyph::Char('E'),
                    sample_ts,
                    ..
                } => Some(*sample_ts),
                _ => None,
            })
            .unwrap();
        assert_eq!(e_ts, starts[2]);
        assert!(
            events.iter().any(|e| matches!(
                e,
                DecoderEvent::WordBoundary { sample_ts, .. } if *sample_ts == starts[2]
            )),
            "{events:?}"
        );
    }

    /// MAN-653 AC7: the callsign context is the current word's. A word
    /// boundary, a garble or a continuity break starts it over, so a digit
    /// keyed after one is no prefix and its long gap stays a word gap.
    #[test]
    fn callsign_prefix_context_ends_at_discontinuity() {
        // A classified word break between `NZ` and `0`.
        let glyphs: Vec<(char, f32)> = [word("NZ", 6.0), word("0", 6.0), word("T", 10.0)].concat();
        assert_eq!(keyed_text(&glyphs), "NZ 0 T");
        // A garble between `NZ` and `0`: the tail starts over at `0`.
        let glyphs = [('N', 3.0), ('Z', 3.0), ('#', 3.0), ('0', 6.0), ('T', 10.0)];
        assert_eq!(keyed_text(&glyphs), "NZ0 T");
        // An input loss inside the gap after `NZ`: the decoder breaks the
        // word there and discards keying until a character gap resyncs it
        // (MAN-202), so the `E` is dropped and the fresh `0` carries no
        // prefix. A tail kept across the loss would read `NZ0` and join
        // the `T`.
        let glyphs = [('N', 3.0), ('Z', 3.0), ('E', 3.0), ('0', 6.0), ('T', 10.0)];
        let (env, starts) = keyed_gaps(&glyphs, 18);
        let loss_at = (starts[1] / 256) as usize + 2 * 18;
        let events = decode_seeded(&env, Some(loss_at));
        assert_eq!(events_to_text(&events), "NZ 0 T");
        // Control: the same keying with no loss is one call (`ZE0`).
        assert_eq!(keyed_text(&glyphs), "NZE0T");
    }

    /// MAN-653: the text events of `events` as `(glyph, sample counter)`,
    /// `None` for a word boundary.
    fn text_events(events: &[DecoderEvent]) -> Vec<(Option<char>, u64)> {
        events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded {
                    glyph, sample_ts, ..
                } => Some((glyph.text_char(), *sample_ts)),
                DecoderEvent::WordBoundary { sample_ts, .. } => Some((None, *sample_ts)),
                _ => None,
            })
            .collect()
    }

    /// MAN-653: each glyph's character event appears once, in keying
    /// order, stamped at its gap's start.
    fn assert_glyphs_once(events: &[DecoderEvent], glyphs: &[(char, f32)], starts: &[u64]) {
        let chars: Vec<(Option<char>, u64)> = text_events(events)
            .into_iter()
            .filter(|t| t.0.is_some())
            .collect();
        let want: Vec<(Option<char>, u64)> = glyphs
            .iter()
            .zip(starts)
            .map(|(&(c, _), &ts)| (Some(c), ts))
            .collect();
        assert_eq!(chars, want);
    }

    /// MAN-653 AC8: two similar short breaks around one word break are both
    /// committed, once each, at their gaps' original sample counters and
    /// in character order. The keying is fed one hop at a time.
    #[test]
    fn paired_short_gaps_commit_at_original_timestamps() {
        // `TEST RIG S OK` keyed as `TEST` 4.5 `RIG` 10 `S` 4.4 `OK`.
        let glyphs = [
            ('T', 3.0),
            ('E', 3.0),
            ('S', 3.0),
            ('T', 4.5),
            ('R', 3.0),
            ('I', 3.0),
            ('G', 10.0),
            ('S', 4.4),
            ('O', 3.0),
            ('K', 10.0),
        ];
        let (env, starts) = keyed_gaps(&glyphs, 18);
        let events = decode_seeded(&env, None);
        assert_eq!(events_to_text(&events), "TEST RIG S OK");
        assert_glyphs_once(&events, &glyphs, &starts);
        let text = text_events(&events);
        let words: Vec<u64> = text.iter().filter(|t| t.0.is_none()).map(|t| t.1).collect();
        // One boundary per gap: the two added, the anchor and the end.
        assert_eq!(words, vec![starts[3], starts[6], starts[7], starts[9]]);
        // Each added boundary directly follows the glyph whose gap it is.
        for i in [3, 7] {
            let at = text
                .iter()
                .position(|t| t.0.is_some() && t.1 == starts[i])
                .unwrap();
            assert_eq!(text[at + 1], (None, starts[i]), "{text:?}");
        }

        // Hop by hop: the first candidate's glyph is held until the pair
        // confirms, so it and its added boundary arrive in the same batch
        // as the `O` whose gap completes the second candidate's contrast.
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        assert!(dec.seed_speed_wpm(25.0));
        let mut batch_of = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            for t in text_events(&dec.push_envelope(a, i as u64 * 256)) {
                batch_of.push((t, i));
            }
        }
        let batch = |t: (Option<char>, u64)| batch_of.iter().find(|b| b.0 == t).unwrap().1;
        let held = batch((Some('T'), starts[3]));
        assert_eq!(batch((None, starts[3])), held);
        assert_eq!(batch((Some('O'), starts[8])), held);
        assert!(batch((Some('S'), starts[2])) < held);

        // Ordinary keying with no candidate is delivered as classified.
        let plain = [word("CQ", 10.0), word("DE", 10.0), word("TEST", 10.0)].concat();
        assert_eq!(keyed_text(&plain), "CQ DE TEST");
    }

    /// A short break replayed under the restored tracker can still pair
    /// with another short break received live in the same turn.
    #[test]
    fn short_break_pair_survives_turn_recheck_restore() {
        let mut glyphs = word("TEST", 50.0);
        // The resumed turn starts with all dits. The mark limit ends the
        // recheck just after the first candidate gap has been buffered.
        let first_break = glyphs.len() + TURN_RECHECK_MAX_MARKS - 2;
        glyphs.extend(std::iter::repeat_n(('E', 3.0), TURN_RECHECK_MAX_MARKS - 2));
        glyphs.extend([
            ('E', 4.5),
            ('E', 2.3),
            ('I', 15.0),
            ('E', 4.4),
            ('E', 2.3),
            ('I', 15.0),
        ]);
        let (env, starts) = keyed_gaps(&glyphs, 18);
        for prefix_gap in [false, true] {
            let cfg = DecodeConfig {
                prefix_gap,
                ..Default::default()
            };
            let events = decode_seeded_with(cfg, &env, None);
            assert_glyphs_once(&events, &glyphs, &starts);
            let words: Vec<_> = text_events(&events)
                .into_iter()
                .filter_map(|(glyph, ts)| glyph.is_none().then_some(ts))
                .collect();
            assert_eq!(
                words,
                [
                    starts[3],
                    starts[first_break],
                    starts[first_break + 2],
                    starts[first_break + 3],
                    starts[first_break + 5]
                ],
                "prefix_gap={prefix_gap}"
            );
        }
    }

    #[test]
    fn short_break_eof_gap_cannot_confirm_pair() {
        let glyphs = [
            ('T', 3.0),
            ('E', 3.0),
            ('S', 3.0),
            ('T', 4.5),
            ('R', 3.0),
            ('I', 3.0),
            ('G', 10.0),
            ('S', 4.4),
            ('O', 3.0),
        ];
        let (env, starts) = keyed_gaps(&glyphs, 18);
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        assert!(dec.seed_speed_wpm(25.0));
        let mut live = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            live.extend(dec.push_envelope(a, i as u64 * 256));
        }
        assert_eq!(events_to_text(&live), "TES");
        let tail = dec.finish();
        assert_eq!(
            text_events(&tail),
            vec![
                (Some('T'), starts[3]),
                (Some('R'), starts[4]),
                (Some('I'), starts[5]),
                (Some('G'), starts[6]),
                (None, starts[6]),
                (Some('S'), starts[7]),
                (Some('O'), starts[8]),
            ]
        );
        assert!(text_events(&dec.finish()).is_empty());
    }

    #[test]
    fn short_break_garble_flush_cannot_anchor_pair() {
        let glyphs = [
            ('T', 3.0),
            ('E', 3.0),
            ('S', 3.0),
            ('T', 4.5),
            ('R', 3.0),
            ('I', 3.0),
            ('~', 10.0),
            ('S', 4.4),
            ('O', 3.0),
            ('K', 10.0),
        ];
        let (env, starts) = keyed_gaps(&glyphs, 9);
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        assert!(dec.seed_speed_wpm(50.0));
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        assert_eq!(events_to_text(&events), "TESTRI SOK");
        let words: Vec<_> = text_events(&events)
            .into_iter()
            .filter_map(|(glyph, ts)| glyph.is_none().then_some(ts))
            .collect();
        assert_eq!(words, [starts[6], starts[9]]);
    }

    #[test]
    fn short_break_slow_word_gap_anchors_pair_but_turn_pause_releases_it() {
        for (anchor, expected) in [
            (9.0, "IEE EI E EE"),
            (10.2, "IEE EI E EE"),
            (15.0, "IEEEI EEE"),
        ] {
            let glyphs = [
                ('I', 3.0),
                ('E', 3.0),
                ('E', 4.1),
                ('E', 2.3),
                ('I', anchor),
                ('E', 4.1),
                ('E', 2.3),
                ('E', 12.0),
            ];
            let (env, starts) = keyed_gaps(&glyphs, 45);
            let mut dec = TrackDecoder::new(1, DecodeConfig::default());
            assert!(dec.seed_speed_wpm(10.0));
            let mut events = Vec::new();
            let mut pause_batch = None;
            for (i, &a) in env.iter().enumerate() {
                let was_rechecking = dec.turn_recheck.is_some();
                let batch = dec.push_envelope(a, i as u64 * 256);
                if !was_rechecking && dec.turn_recheck.is_some() {
                    assert!(pause_batch.replace(text_events(&batch)).is_none());
                }
                events.extend(batch);
            }
            if anchor == 15.0 {
                assert_eq!(
                    pause_batch.unwrap(),
                    [
                        (Some('E'), starts[2]),
                        (Some('E'), starts[3]),
                        (Some('I'), starts[4]),
                        (None, starts[4]),
                    ],
                );
            } else {
                assert!(pause_batch.is_none());
            }
            events.extend(dec.finish());
            assert_eq!(events_to_text(&events), expected, "anchor: {anchor}");
            assert_glyphs_once(&events, &glyphs, &starts);
        }
    }

    #[test]
    fn short_break_timeout_and_input_loss_release_held_batch() {
        let glyphs = [
            ('T', 3.0),
            ('E', 3.0),
            ('S', 3.0),
            ('T', 4.5),
            ('R', 3.0),
            ('I', 3.0),
            ('G', 90.0),
        ];
        let (env, starts) = keyed_gaps(&glyphs, 18);
        let loss_at = starts[6] / 256 + 3 * 18;
        for input_loss in [false, true] {
            let mut dec = TrackDecoder::new(1, DecodeConfig::default());
            assert!(dec.seed_speed_wpm(25.0));
            let mut prefix = Vec::new();
            let mut released = None;
            for (i, &a) in env.iter().enumerate() {
                let ts = i as u64 * 256;
                if input_loss && i as u64 == loss_at {
                    assert!(!dec.short_breaks.held.is_empty());
                    released = Some((text_events(&dec.note_input_gap()), ts - 256));
                    break;
                }
                let deadline = !dec.short_breaks.held.is_empty()
                    && dec.short_breaks.hops + 1
                        == dec.short_breaks.since + SHORT_BREAK_DEADLINE_HOPS;
                let batch = dec.push_envelope(a, ts);
                if deadline {
                    released = Some((text_events(&batch), starts[6]));
                    break;
                }
                prefix.extend(batch);
            }
            assert_eq!(events_to_text(&prefix), "TES");
            let (batch, boundary_ts) = released.unwrap();
            assert_eq!(
                batch,
                [
                    (Some('T'), starts[3]),
                    (Some('R'), starts[4]),
                    (Some('I'), starts[5]),
                    (Some('G'), starts[6]),
                    (None, boundary_ts),
                ],
            );
            assert!(text_events(&dec.finish()).is_empty());
        }
    }

    /// MAN-653 AC8: a short-break candidate with no partner is released as
    /// classified, once, at its original counters: isolated, protected by
    /// the callsign rule, mismatched, timed out, cut by an input loss or by
    /// the end of the track.
    #[test]
    fn unconfirmed_short_gap_releases_original_events() {
        let check = |glyphs: &[(char, f32)], loss: Option<usize>, want: &str| {
            let (env, starts) = keyed_gaps(glyphs, 18);
            let events = decode_seeded(&env, loss.map(|g| (starts[g] / 256) as usize + 3 * 18));
            assert_eq!(events_to_text(&events), want, "{glyphs:?}");
            if loss.is_none() {
                assert_glyphs_once(&events, glyphs, &starts);
            }
            let words: Vec<u64> = text_events(&events)
                .iter()
                .filter(|t| t.0.is_none())
                .map(|t| t.1)
                .collect();
            let mut unique = words.clone();
            unique.dedup();
            assert_eq!(words, unique, "{glyphs:?}");
        };
        let c1 = [('T', 3.0), ('E', 3.0), ('S', 3.0), ('T', 4.5)];
        let rig = [('R', 3.0), ('I', 3.0), ('G', 10.0)];
        // An isolated candidate: no partner after the anchor.
        check(
            &[&c1[..], &rig[..], &word("OK", 10.0)].concat(),
            None,
            "TESTRIG OK",
        );
        // A partner too unlike the first, fed to the stage directly (the
        // acoustic word threshold sits under 5 dits): 4.2 and 5.2 dits
        // both contrast with their 3-dit neighbours but differ by 1.24.
        // The same pair at 4.2 and 4.6 (1.10) commits.
        let stage = |c2: f32| -> String {
            let mut sb = ShortBreaks::new(1);
            let mut out = Vec::new();
            let keyed = [
                ('T', Some(3.0)),
                ('E', Some(3.0)),
                ('S', Some(3.0)),
                ('T', Some(4.2)),
                ('R', Some(3.0)),
                ('I', Some(3.0)),
                ('G', None),
                ('S', Some(c2)),
                ('O', Some(3.0)),
                ('K', None),
            ];
            for (i, (c, gap)) in keyed.into_iter().enumerate() {
                let ts = i as u64 * 1000;
                let note = GapNote {
                    ts,
                    ms: gap.unwrap_or(10.0),
                    unit: 1.0,
                    word: gap.is_none(),
                    protected: false,
                    room: false,
                };
                let glyph = Glyph::Char(c);
                sb.push_char(
                    DecoderEvent::char_decoded(1, ts, glyph, 1.0),
                    ts,
                    glyph,
                    Some(note),
                    &mut out,
                );
                if gap.is_none() {
                    sb.push_word(DecoderEvent::word_boundary(1, ts), ts, &mut out);
                }
                sb.resolve(&mut out);
            }
            sb.release_all(&mut out);
            events_to_text(&out)
        };
        assert_eq!(stage(5.2), "TESTRIG SOK");
        assert_eq!(stage(4.6), "TEST RIG S OK");
        // The end of the track while the candidate waits.
        check(&[&c1[..], &rig[..]].concat(), None, "TESTRIG");
        // An input loss 3 dits into the anchor gap while the candidate
        // waits: everything held is released as classified.
        check(
            &[&c1[..], &rig[..], &word("OK", 10.0)].concat(),
            Some(6),
            "TESTRIG OK",
        );
        // The three-second hold runs out before the partner arrives.
        check(
            &[
                &c1[..],
                &rig[..],
                &word("JQY", 3.0)[..],
                &[('S', 4.4)][..],
                &word("OK", 10.0),
            ]
            .concat(),
            None,
            "TESTRIG JQYSOK",
        );
        // A gap the callsign rule kept inside `NZ0T` is no candidate.
        check(
            &[
                &word("NZ0", 6.0)[..],
                &word("T", 10.0),
                &[('S', 4.4)][..],
                &word("OK", 10.0),
            ]
            .concat(),
            None,
            "NZ0T SOK",
        );
    }

    /// MAN-653: an event that follows held text leaves after it, and the
    /// hold deadline counts from the oldest glyph still held.
    #[test]
    fn short_break_stage_keeps_event_order() {
        let mut sb = ShortBreaks::new(1);
        let mut out = Vec::new();
        let note = |ts: u64, ms: f32, word: bool| GapNote {
            ts,
            ms,
            unit: 1.0,
            word,
            protected: false,
            room: false,
        };
        let a = Glyph::Char('A');
        sb.push_char(
            DecoderEvent::char_decoded(1, 0, a, 1.0),
            0,
            a,
            Some(note(0, 9.0, true)),
            &mut out,
        );
        sb.push_word(DecoderEvent::word_boundary(1, 0), 0, &mut out);
        sb.resolve(&mut out);
        assert_eq!(out.len(), 2);
        sb.hops = 5;
        let t = Glyph::Char('T');
        sb.push_char(
            DecoderEvent::char_decoded(1, 10, t, 1.0),
            10,
            t,
            Some(note(10, 4.5, false)),
            &mut out,
        );
        sb.resolve(&mut out);
        assert_eq!(sb.held.len(), 1, "a pending candidate is held");
        assert_eq!(sb.since, 5);
        let speed = DecoderEvent::SpeedUpdate {
            track_id: 1,
            wpm: 20.0,
        };
        sb.push_other(speed.clone(), &mut out);
        assert_eq!(out.len(), 2, "the speed waits behind the held glyph");
        sb.release_all(&mut out);
        assert_eq!(out[2], DecoderEvent::char_decoded(1, 10, t, 1.0));
        assert_eq!(out[3], speed);
    }

    #[test]
    fn edge_legacy_decodes_contest_speed_deep_keying() {
        // 40 WPM = 11.25 hops/dit; use 11 hops. 45 dB depth. Legacy merges words here.
        //
        // [Finding, Task 5 execution]: as originally drafted (env starting
        // directly with the first mark, no lead-in) this test loses the
        // leading "C" entirely -- NOT the timing/beam defect this test
        // exists to catch, but a distinct, separately-diagnosed artifact of
        // `NoiseTracker`'s temporal-minimum EMA (tau_ms = 40 ms, SPEC v2
        // §2.1, Task 3, calibrated against 60 s of real-style noise)
        // starting from a stone-cold state: with no prior sample at all, its
        // very first smoothed value is initialized directly from that first
        // sample (`Evidence::push`/`NoiseTracker::push` both special-case
        // "no history yet" as `= power`, not an EMA blend), so if that first
        // sample happens to be a mark (as here), the noise estimate starts
        // pinned near the MARK level and only decays on later low samples --
        // confirmed by instrumented trace that it doesn't cross below the
        // evidence gate's `present = mark_level >= 2*noise_level` threshold
        // until ~23 hops into "C"'s own trailing 3-dit gap, well after "C"'s
        // marks are over. A real track is never this cold: `NoiseTracker`
        // has been accumulating real channel history, mark and noise alike,
        // for as long as the track has existed before its first character
        // starts keying. A tiny (4-hop) noise-floor lead-in restores that:
        // it makes the very FIRST sample ever pushed a noise-floor sample
        // instead of a mark, so `NoiseTracker`'s min and `Evidence`'s a_s
        // both init near the true floor immediately (verified: the gate is
        // open from "C"'s first element) -- without needing anywhere near
        // NoiseTracker's ~60-hop convergence time, since the min only ever
        // needs ONE low sample to seed it, not a sustained low stretch. 4
        // hops is deliberately kept under EdgeDemod's 5-hop debounce
        // (`ms_to_hops(12.0)`) so it merges into the first mark run instead
        // of surfacing as its own space `Run` -- a longer, separately-
        // surfaced lead-in space was tried first and broke word-boundary
        // detection for the REST of the message: it fed one huge (~18-dit)
        // outlier into `GapClassifier`'s Farnsworth long-gap statistics
        // before any genuine word gap did, anchoring its bimodal "hi"
        // (word-gap) cluster at that outlier and pushing the char/word
        // boundary (`sqrt(lo*hi)`) above every real 7-dit word gap in the
        // scene, merging every word after the first. This does not touch
        // any Task 2-4 code; it is a test-scene fix only.
        let lo = 10f32.powf(-45.0 / 20.0);
        let mut env: Vec<f32> = vec![lo; 4];
        env.extend(rect_envelope_depth("CQ TEST W5AU W5AU TEST", 11, 45.0));
        assert_eq!(
            decode_with(Engine::EdgeLegacy, &env),
            "CQ TEST W5AU W5AU TEST"
        );
        // The Legacy chain's old geometric-mean key threshold (SPEC v1
        // §3.2) merged words on this deep-keyed scene. MAN-103's midpoint
        // key-decision band fixed that word-merge, MAN-213's fade-tracking
        // rails kept the fix, and both engines now decode it exactly.
        assert_eq!(decode_with(Engine::Legacy, &env), "CQ TEST W5AU W5AU TEST");
    }

    #[test]
    fn edge_legacy_flush_path_confidence_is_not_crushed_on_a_clean_scene() {
        // [Task 8 fix, review round 2] `finish()`'s `EdgeLegacy` branch
        // force-closes whatever mark/space `EdgeDemod` still has open via
        // `self.edge.finish()`, then gap-classifies and commits it --
        // closing "K" without any following real mark to naturally end its
        // keying, exactly like `check_flush_edge`'s in-stream timeout path.
        //
        // [Verification note, round 2]: I could NOT reproduce the specific
        // "~3.3x improvement from the `ev.present` gate alone" delta by
        // direct A/B (gate present vs removed) comparison on this or any
        // deep-keying scene I tried, and I want to be precise about why
        // rather than just asserting the round-1 claim again. The keying
        // gate is `present = mark_level >= 2*noise_level`; the instant
        // `present` transitions to false is, by that same definition,
        // exactly where the RAW ratio crosses 2.0 (6 dB) -- which, after
        // the fixed 14.3 dB bandwidth correction, reports as ~-8.3 dB,
        // already inside `q`'s `[0.3, 1.0]` clamp floor. Gated or not,
        // `last_snr` is identical for every hop up to that transition
        // (both read the same value while `present` is true); the only
        // difference is what happens *after*, and since both an
        // unconditionally-continuing decay and a gate-frozen ~-8.3 dB
        // value clamp to the *same* `q = 0.3`, `EdgeLegacy`'s reported
        // `CharDecoded` confidence comes out byte-for-byte identical with
        // the gate removed, confirmed by direct comparison at every
        // trailing-silence length I tried (11 through 600 extra hops past
        // this scene's own marks). So for `EdgeLegacy` specifically, the
        // gate's *observable* effect is confined to suppressing
        // `TrackMeta` before the first mark (covered by the next test),
        // not to confidence scaling -- the confidence-scaling fix
        // (`snr_history`, item 6) only actually changes behavior for
        // `Hsmm`, whose commits are delayed far enough to land well past
        // a transition rather than right at one.
        //
        // What *is* true and worth pinning as a regression test: a clean,
        // deep-keyed scene's flush-closed final character must not be
        // crushed toward the 0.3 floor merely because it closed without a
        // following mark. This holds as long as the trailing gap actually
        // fed to the decoder stays comfortably short of the point where
        // the keying gate's own windowed peak-hold (SPEC v2 §1.2) decays
        // past its 6 dB threshold (empirically, a handful of dits here);
        // once it doesn't, `q`'s floor legitimately applies regardless of
        // this fix, which is expected, not a defect.
        let lo = 10f32.powf(-45.0 / 20.0);
        let mut env: Vec<f32> = vec![lo; 4];
        // Truncate rect_envelope_depth's own 8-dit synthetic tail down to a
        // short 4-dit trailing gap -- enough for `finish()` to force-close
        // "K" without a following mark, comfortably short of the keying
        // gate's own decay window.
        let full = rect_envelope_depth("CQ K", 11, 45.0);
        env.extend(&full[..full.len() - 8 * 11 + 4 * 11]);
        let cfg = DecodeConfig {
            engine: Engine::EdgeLegacy,
            ..Default::default()
        };
        let mut dec = TrackDecoder::new(1, cfg);
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        let conf = events
            .iter()
            .find_map(|e| match e {
                DecoderEvent::CharDecoded {
                    glyph: crate::tree::Glyph::Char('K'),
                    confidence,
                    ..
                } => Some(*confidence),
                _ => None,
            })
            .expect("K should have decoded, flushed by finish() without a following mark");
        assert!(
            conf > 0.9,
            "flush-path confidence should reflect the clean keying, not be \
             crushed toward the 0.3 floor: {conf}"
        );
    }

    #[test]
    fn edge_legacy_track_meta_arrives_once_evidence_exists() {
        // [Task 8 fix, review round 2] `snr_from_evidence`'s `ev.present`
        // gate means `last_snr` (hence `TrackMeta`) doesn't fire while a
        // track has never seen a mark (previously it fired immediately with
        // a nonsensical negative-SNR reading against pure silence); confirm
        // this isn't a permanent suppression -- it must still arrive once
        // real keying is observed.
        let lo = 10f32.powf(-45.0 / 20.0);
        let mut env: Vec<f32> = vec![lo; 4];
        env.extend(rect_envelope_depth("CQ TEST W5AU W5AU TEST", 11, 45.0));
        let cfg = DecodeConfig {
            engine: Engine::EdgeLegacy,
            ..Default::default()
        };
        let mut dec = TrackDecoder::new(1, cfg);
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        assert!(
            events
                .iter()
                .any(|e| matches!(e, DecoderEvent::TrackMeta { .. })),
            "TrackMeta must eventually arrive once real keying occurs: {events:?}"
        );
    }

    #[test]
    fn legacy_engine_is_untouched() {
        let env = rect_envelope("CQ CQ DE W1AW", 18);
        assert_eq!(decode_with(Engine::Legacy, &env), "CQ CQ DE W1AW");
    }

    fn decode(text: &str) -> (String, Vec<DecoderEvent>) {
        let env = rect_envelope(text, 18);
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        dec.set_freq_hz(14_012_340.0);
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        (events_to_text(&events), events)
    }

    /// MAN-6 regression, hermetic. A track promoted mid-element makes the
    /// demod's init window open mid-dah; the resulting un-anchored fragment
    /// becomes sample #1 of SpeedTracker's 5-mark bootstrap, tipping
    /// ClusterPair::initialize's largest-ratio-gap split onto a bad,
    /// self-consistent fixed point: mu_dit collapses, every mark
    /// reclassifies as a dah, every inter-element gap promotes to
    /// inter-character. Pre-fix this became an endless "TT TTT TT TTT ..."
    /// that never re-synced; `SpeedTracker`'s gap-corroborated bad-lock
    /// recovery (MAN-398) bounds it to a fixed-size garbled prefix that
    /// recovers after `DRIFT_LEN` (12) marks and never grows, however long
    /// the stream runs -- see
    /// `mid_element_start_error_does_not_grow_with_duration` below and
    /// docs/DECISIONS/2026-10-18-man398-gap-corroborated-badlock-recovery.md.
    /// (A companion fix that discarded the fabricated leading fragment in
    /// `Demod` outright was tried and reverted: it also discards genuine
    /// leading elements on ordinary decodes whenever the demod's init window
    /// happens to open on a real edge, regressing golden V1/V10 -- see that
    /// doc.) Reproduced here with ZERO noise, which is the point: this is a
    /// deterministic timing-bootstrap defect, not a noise-robustness limit.
    ///
    /// `skip_hops` starts the fresh `TrackDecoder` (simulating a
    /// track-promotion attach) partway through a real element: at
    /// `dit_hops = 25`, "A" = dit(25) gap(25) dah(75), so its dah spans
    /// hops [50, 125). `skip_hops = 125 - 7` starts 7 hops before that dah
    /// ends, leaving a 7-hop fragment: above the 5-hop debounce floor, and
    /// (66.67/18.7 ~= 3.6 > 200/66.67 = 3.0) large enough to win
    /// `ClusterPair::initialize`'s largest-ratio-gap split against the real
    /// dit/dah population.
    fn decode_from_hop(text: &str, dit_hops: u32, skip_hops: usize) -> (String, Vec<DecoderEvent>) {
        let env = rect_envelope(text, dit_hops);
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        for (i, &a) in env.iter().skip(skip_hops).enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        (events_to_text(&events), events)
    }

    #[test]
    fn mid_element_start_does_not_lock_bad_timing() {
        // 10 repetitions of "AU"; start 7 hops before the end of A's first
        // dah (see decode_from_hop's doc comment for the derivation). The
        // bad lock produces a fixed-size garbled prefix, then recovers and
        // decodes "AU" cleanly -- as its own space-bounded word, not merely
        // as a substring -- for the remainder of the stream. MAN-6 F3: a
        // `matches("AU")` substring count also passes on a run that has
        // recovered its 'T'/'E' garbling but lost every word boundary
        // (e.g. "UAUAUAUAUAUAU" contains "AU" six times too), because
        // `GapClassifier`'s own stale cluster state kept misclassifying
        // every inter-word gap as inter-char. Counting whitespace-delimited
        // "AU" tokens instead only passes once spacing is genuinely intact.
        let text = "AU AU AU AU AU AU AU AU AU AU";
        let (decoded, events) = decode_from_hop(text, 25, 125 - 7);
        let au_words = decoded.split_whitespace().filter(|&w| w == "AU").count();
        assert!(
            au_words >= 5,
            "expected clean, word-bounded recovery after the garbled prefix -- {decoded:?}"
        );
        // 25 hops/dit = 66.67 ms = 18.0 WPM.
        let wpm = events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::SpeedUpdate { wpm, .. } => Some(*wpm),
                _ => None,
            })
            .next_back()
            .expect("no SpeedUpdate emitted");
        assert!((wpm - 18.0).abs() < 2.0, "wpm {wpm}");
    }

    #[test]
    fn mid_element_start_error_does_not_grow_with_duration() {
        // The ticket's actual acceptance criterion: error must stabilize or
        // shrink as the scene lengthens, not accumulate. The bad-lock
        // recovery bounds the garbled run to a fixed-size prefix that does
        // not grow as more repetitions are appended -- it does not
        // eliminate the garbled prefix outright (that would require
        // discarding the fabricated leading fragment in `Demod`, which was
        // tried and reverted for regressing ordinary decodes; see
        // docs/DECISIONS/2026-10-18-man398-gap-corroborated-badlock-recovery.md).
        //
        // Assert against a measured baseline (reps=4, the shortest case
        // whose prefix is already complete) rather than a hard-coded count:
        // the bound is a property of where the bad-lock trigger first
        // fires on this tuple, not a number worth freezing independent of
        // the mechanism that produces it.
        let baseline_text = std::iter::repeat_n("AU", 4usize)
            .collect::<Vec<_>>()
            .join(" ");
        let (baseline_decoded, _) = decode_from_hop(&baseline_text, 25, 125 - 7);
        let baseline_t = baseline_decoded.chars().filter(|&c| c == 'T').count();
        let mut long_decoded = String::new();
        for reps in [10usize, 24, 60] {
            let text = std::iter::repeat_n("AU", reps)
                .collect::<Vec<_>>()
                .join(" ");
            let (decoded, _) = decode_from_hop(&text, 25, 125 - 7);
            let t_count = decoded.chars().filter(|&c| c == 'T').count();
            assert!(
                t_count <= baseline_t,
                "reps {reps}: garbled prefix grew past its fixed size ({t_count} > baseline {baseline_t}) -- {decoded:?}"
            );
            long_decoded = decoded;
        }
        // MAN-6 F3: the 'T' prefix staying flat is necessary but not
        // sufficient -- `GapClassifier`'s own stale cluster state could
        // still silently delete every word boundary after the recovery
        // point even while the 'T' count stayed bounded. Assert the
        // recovered tail is genuinely word-separated, not glued together
        // (`long_decoded` is the loop's last, 60-repetition, decode).
        let au_words = long_decoded
            .split_whitespace()
            .filter(|&w| w == "AU")
            .count();
        assert!(
            au_words >= 50,
            "recovered decode must keep word boundaries -- {long_decoded:?}"
        );
    }

    #[test]
    fn mid_element_start_on_homogeneous_text_does_not_grow_with_duration() {
        // MAN-6 on all-dit text: looped "HH" ("H" = 4 dits), started 7 hops
        // before the end of H's second dit (hops [50, 75) at dit_hops = 25),
        // the same trigger as the "AU" tests above. The fragment seeds
        // mu_dit and the real dits seed mu_dah, so every dit reads as a dah
        // ('T'). The streak that follows sits on its own centroid, which
        // the SPEC drift rule cannot see, so without the MAN-398 bad-lock
        // trigger this grew without bound: 'T' count 30 -> 78 -> 190
        // -> 478 at reps 4/10/24/60. Started on an edge (skip 0), the same
        // scene decodes perfectly, so the fragment is the whole cause.
        let decode_reps = |reps: usize| {
            let text = std::iter::repeat_n("HH", reps)
                .collect::<Vec<_>>()
                .join(" ");
            decode_from_hop(&text, 25, 75 - 7).0
        };
        let baseline = decode_reps(4);
        let baseline_t = baseline.chars().filter(|&c| c == 'T').count();
        let mut long = String::new();
        for reps in [10usize, 24, 60] {
            let decoded = decode_reps(reps);
            let t_count = decoded.chars().filter(|&c| c == 'T').count();
            assert!(
                t_count <= baseline_t,
                "reps {reps}: garbled prefix grew past its fixed size ({t_count} > baseline {baseline_t}) -- {decoded:?}"
            );
            long = decoded;
        }
        let hh_words = long.split_whitespace().filter(|&w| w == "HH").count();
        assert!(
            hh_words >= 50,
            "recovered decode must read the dits as dits, word-bounded -- {long:?}"
        );
    }

    #[test]
    fn genuine_opening_dit_then_dahs_decodes_cleanly() {
        // MAN-398: "E 0000" at 32 WPM (dit 37.3 ms, dah 112 ms -- under the
        // 150 ms dit ceiling) from a clean start. The bootstrap isolates the real
        // E as a lone dit and 20 dahs follow; the element gaps say they are dahs,
        // so no re-seed may turn them into dits (the MAN-6 port decoded
        // "E 0005EEEEEEEEE").
        let text = std::iter::repeat_n("E 0000", 10)
            .collect::<Vec<_>>()
            .join(" ");
        let (decoded, _) = decode_from_hop(&text, 14, 0);
        assert_eq!(decoded.matches("E 0000").count(), 10, "{decoded:?}");
    }

    #[test]
    fn mid_element_start_on_sparse_dah_text_recovers() {
        // MAN-398 (MAN-6 validation M1): dit-heavy text with a lone dah per
        // repetition. Its streak mixes dits and dahs, which the CV-gated
        // homogeneous trigger could not see; started 7 hops before the end of
        // H's second dit (as in the "HH" test above).
        for word in ["HV", "HU", "SV"] {
            let text = std::iter::repeat_n(word, 30).collect::<Vec<_>>().join(" ");
            let (decoded, _) = decode_from_hop(&text, 25, 75 - 7);
            let words = decoded.split_whitespace().filter(|&w| w == word).count();
            assert!(words >= 25, "{word}: {decoded:?}");
        }
    }

    #[test]
    fn mid_element_start_on_mixed_dit_text_recovers() {
        // MAN-398 scenario 2's shape, hermetic: "5NN" started 7 hops before the
        // end of 5's second dit.
        let text = std::iter::repeat_n("5NN", 30).collect::<Vec<_>>().join(" ");
        let (decoded, _) = decode_from_hop(&text, 25, 75 - 7);
        let words = decoded.split_whitespace().filter(|&w| w == "5NN").count();
        assert!(words >= 25, "{decoded:?}");
    }

    #[test]
    fn decodes_single_word() {
        let (text, _) = decode("PARIS");
        assert_eq!(text, "PARIS");
    }

    #[test]
    fn decodes_words_with_boundaries() {
        let (text, _) = decode("CQ CQ DE W1AW");
        assert_eq!(text, "CQ CQ DE W1AW");
    }

    #[test]
    fn first_characters_are_not_lost() {
        // Tracker init consumes the first 5 marks; the pending-run buffer must
        // decode them retroactively.
        let (text, _) = decode("CQ TEST");
        assert!(text.starts_with("CQ"), "got {text:?}");
    }

    #[test]
    fn emits_speed_and_meta_events() {
        let (_, events) = decode("CQ CQ DE W1AW W1AW K");
        assert!(events.iter().any(
            |e| matches!(e, DecoderEvent::SpeedUpdate { wpm, .. } if (*wpm - 25.0).abs() < 3.0)
        ));
        assert!(events.iter().any(
            |e| matches!(e, DecoderEvent::TrackMeta { freq_hz, .. } if *freq_hz == 14_012_340.0)
        ));
    }

    /// Codex review on PR #154, round 4: the live path (`process_run`)
    /// only reports a `SpeedUpdate` on a >= `WPM_REPORT_DELTA` change from
    /// the last REPORTED value, so a track whose true estimate settles by
    /// less than that delta never gets a correcting report -- a consumer
    /// gating a decision on the track's true final speed (manta-spot's
    /// Beacon-WPM check) has no other event to observe it on for a short,
    /// single-transmission track. `finish()` must flush the true value
    /// unconditionally.
    #[test]
    fn finish_flushes_a_final_speed_update_even_below_the_report_delta() {
        let env = rect_envelope("CQ CQ DE W1AW W1AW K", 18);
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        let wpm_now = dec.tracker.wpm().expect("tracker must be ready by now");
        // Pretend the last LIVE report already claimed a value stale by
        // less than WPM_REPORT_DELTA -- the live path would never correct
        // this on its own.
        dec.last_reported_wpm = Some(wpm_now + (WPM_REPORT_DELTA - 0.1));

        let finish_events = dec.finish();
        assert!(
            finish_events.iter().any(
                |e| matches!(e, DecoderEvent::SpeedUpdate { wpm, .. } if (*wpm - wpm_now).abs() < 0.01)
            ),
            "finish() must flush the true final wpm even when it's within \
             WPM_REPORT_DELTA of the last reported value, got {finish_events:?}"
        );
    }

    /// MAN-265: feed exactly five marks and four element gaps (the
    /// `pending`-buffered shape of a transmission that ends at the
    /// tracker's readiness boundary) through `on_run`, returning the
    /// decoder mid-flight so each test can pick its own finalization.
    /// No sixth mark or following element gap exists -- the whole point
    /// is that nothing live ever follows warmup.
    fn feed_five_marks_four_gaps(
        mark_hops: u32,
        gap_hops: u32,
    ) -> (TrackDecoder, Vec<DecoderEvent>) {
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        let mut ts = 0u64;
        for i in 0..5 {
            dec.on_run(
                Run {
                    mark: true,
                    start_ts: ts,
                    hops: mark_hops,
                },
                &mut events,
            );
            ts += mark_hops as u64 * 256;
            if i < 4 {
                dec.on_run(
                    Run {
                        mark: false,
                        start_ts: ts,
                        hops: gap_hops,
                    },
                    &mut events,
                );
                ts += gap_hops as u64 * 256;
            }
        }
        (dec, events)
    }

    /// MAN-265: the WPM seeded at the 5-mark readiness boundary is
    /// mark-only -- the element gaps between those marks only reach
    /// `mu_egap` (hence `dit_estimate_ms`) during the `pending` replay
    /// that follows, and nothing recomputed `wpm_ema` after it. A short
    /// transmission (a beacon ID, a single contest exchange) that ends
    /// there reported the biased speed forever. `(15, 21)` hops =
    /// 40 ms marks + 56 ms gaps (mark-only seed 30 WPM), `(21, 15)` the
    /// mirror bias (21.43 WPM), `(18, 18)` the symmetric control; the
    /// true dit is (40+56)/2 = 48 ms = 25 WPM in every case.
    #[test]
    fn short_warmup_transmission_reports_gap_corrected_wpm() {
        for (mark_hops, gap_hops) in [(15u32, 21u32), (21, 15), (18, 18)] {
            let (mut dec, feed_events) = feed_five_marks_four_gaps(mark_hops, gap_hops);
            assert!(
                !feed_events
                    .iter()
                    .any(|e| matches!(e, DecoderEvent::SpeedUpdate { .. })),
                "warmup readiness alone must not emit a live speed event, got {feed_events:?}"
            );
            let finish_events = dec.finish();
            assert_eq!(
                events_to_text(&finish_events),
                "5",
                "{mark_hops}/{gap_hops} hops"
            );
            let final_wpm = finish_events.iter().rev().find_map(|e| match e {
                DecoderEvent::SpeedUpdate { wpm, .. } => Some(*wpm),
                _ => None,
            });
            let final_wpm = final_wpm
                .unwrap_or_else(|| panic!("no final SpeedUpdate for {mark_hops}/{gap_hops}"));
            assert!(
                (final_wpm - 25.0).abs() < 0.01,
                "finish() reported {final_wpm} WPM for {mark_hops}/{gap_hops} hops, \
                 expected the gap-corrected 25"
            );

            // Same seed through the bookkeeping-only finalization
            // (manta-spot's Beacon-WPM check reads this path).
            let (mut dec, _) = feed_five_marks_four_gaps(mark_hops, gap_hops);
            let speed_only_wpm = dec
                .finish_speed_only()
                .into_iter()
                .find_map(|e| match e {
                    DecoderEvent::SpeedUpdate { wpm, .. } => Some(wpm),
                    _ => None,
                })
                .expect("finish_speed_only must report the corrected final speed");
            assert!(
                (speed_only_wpm - 25.0).abs() < 0.01,
                "finish_speed_only() reported {speed_only_wpm} WPM for \
                 {mark_hops}/{gap_hops} hops, expected the gap-corrected 25"
            );
        }
    }

    /// MAN-271 (Codex review, PR #338): the finish-time bootstrap seeds
    /// `wpm_ema` from its marks alone, and the replay that follows is what
    /// teaches `mu_egap`, so -- as on the 5-mark readiness path (MAN-265)
    /// -- the WPM must be reseeded after the replay. "H" is 4 marks, under
    /// the live quorum; `(15, 21)` / `(21, 15)` hops are the asymmetric
    /// biases, `(18, 18)` the control, all a 48 ms = 25 WPM true dit.
    #[test]
    fn finish_bootstrap_reports_gap_corrected_wpm() {
        for (mark_hops, gap_hops) in [(15u32, 21u32), (21, 15), (18, 18)] {
            let mut dec = TrackDecoder::new(1, DecodeConfig::default());
            let mut events = Vec::new();
            let mut ts = 0u64;
            for i in 0..4 {
                dec.on_run(
                    Run {
                        mark: true,
                        start_ts: ts,
                        hops: mark_hops,
                    },
                    &mut events,
                );
                ts += mark_hops as u64 * 256;
                if i < 3 {
                    dec.on_run(
                        Run {
                            mark: false,
                            start_ts: ts,
                            hops: gap_hops,
                        },
                        &mut events,
                    );
                    ts += gap_hops as u64 * 256;
                }
            }
            let finish_events = dec.finish();
            assert_eq!(
                events_to_text(&finish_events),
                "H",
                "{mark_hops}/{gap_hops} hops"
            );
            let final_wpm = finish_events
                .iter()
                .rev()
                .find_map(|e| match e {
                    DecoderEvent::SpeedUpdate { wpm, .. } => Some(*wpm),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no final SpeedUpdate for {mark_hops}/{gap_hops}"));
            assert!(
                (final_wpm - 25.0).abs() < 0.01,
                "finish() reported {final_wpm} WPM for {mark_hops}/{gap_hops} hops, \
                 expected the gap-corrected 25"
            );
        }
    }

    /// MAN-265: the reseed replaces the warmup seed, not the smoothing --
    /// a later live mark still takes exactly one `WPM_ALPHA = 0.1` EMA
    /// step from the corrected seed. After the `(15, 21)` warmup (seed
    /// 25), one 24-hop (64 ms) element gap moves `mu_egap` to
    /// 56 + 0.15*8 = 57.2 ms, so the next 15-hop (40 ms) mark's raw
    /// estimate is 1200/48.6 = 24.6914 WPM and the live report must be
    /// 25 + 0.1*(24.6914 - 25) = 24.9691 -- not the raw value, and not
    /// an EMA step from the old mark-only 30 WPM seed (29.4691).
    /// The replay also counts no mark twice: the warmed-up tracker equals
    /// one fed each of the five marks once (replaying the marks through
    /// `on_mark` would also fill the drift ring and fail the comparison).
    #[test]
    fn live_marks_after_warmup_smooth_from_the_corrected_seed() {
        let (mut dec, _) = feed_five_marks_four_gaps(15, 21);
        let mut once = SpeedTracker::new();
        for _ in 0..5 {
            once.on_mark(15.0 * HOP_MS as f32);
        }
        for _ in 0..4 {
            once.on_element_gap(21.0 * HOP_MS as f32);
        }
        once.reseed_wpm_after_warmup();
        assert_eq!(
            format!("{:?}", dec.tracker),
            format!("{once:?}"),
            "the warmup replay must not observe a mark twice"
        );
        let mut events = Vec::new();
        dec.on_run(
            Run {
                mark: false,
                start_ts: 159 * 256,
                hops: 24,
            },
            &mut events,
        );
        dec.on_run(
            Run {
                mark: true,
                start_ts: 183 * 256,
                hops: 15,
            },
            &mut events,
        );
        let live_wpm = events.iter().find_map(|e| match e {
            DecoderEvent::SpeedUpdate { wpm, .. } => Some(*wpm),
            _ => None,
        });
        let live_wpm = live_wpm.expect("the first live mark must report its speed");
        assert!(
            (live_wpm - 24.9691).abs() < 0.01,
            "live WPM after warmup must be the alpha-0.1 step from the \
             corrected 25 WPM seed, got {live_wpm}"
        );
    }

    /// MAN-265 end-to-end: a single "5" (five dots, 25 WPM, 40 dB keying
    /// depth) whose transmission ends before any element gap follows its
    /// fifth mark -- the last mark is force-closed by `finish()`, exactly
    /// the on-air shape of a short transmission. The final `SpeedUpdate`
    /// is the only speed a consumer ever sees, so it must carry the
    /// gap-corrected estimate, agreeing with `dit_estimate_ms` (which
    /// `TimingUpdate` reports) rather than the mark-only centroid.
    #[test]
    fn short_envelope_reports_gap_corrected_final_wpm() {
        let lo = 10f32.powf(-40.0 / 20.0);
        let mut env: Vec<f32> = vec![lo; 4];
        env.extend(rect_envelope_depth("5", 18, 40.0));
        while env.len() < 420 {
            env.push(lo);
        }
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        assert_eq!(events_to_text(&events), "5");
        let final_wpm = events
            .iter()
            .rev()
            .find_map(|e| match e {
                DecoderEvent::SpeedUpdate { wpm, .. } => Some(*wpm),
                _ => None,
            })
            .expect("a short track must report its final speed");
        let corrected = 1200.0 / dec.tracker.dit_estimate_ms();
        assert!(
            (final_wpm - corrected).abs() < 0.01,
            "final {final_wpm} WPM must match the corrected estimate {corrected}"
        );
        assert!(
            (final_wpm - 25.0).abs() < 1.0,
            "final {final_wpm} WPM must be within 1 WPM of the 25 WPM input"
        );
    }

    /// Codex review on PR #154, round 7: `finish()` forces whatever's
    /// still "open" (an in-progress mark with no real trailing gap yet
    /// observed) to resolve into a character -- correct for a genuine
    /// end-of-signal, but a fabrication when the closure is pure
    /// bookkeeping (manta-engine's Merged/Evicted). `finish_speed_only`
    /// must never do this: only marks ALREADY closed by a real observed
    /// gap (via ordinary `push_envelope` calls) may ever decode.
    #[test]
    fn finish_speed_only_does_not_fabricate_a_character_from_an_open_mark() {
        let prefix = rect_envelope("PARIS", 18);
        // A long dangling mark with NO trailing gap at all -- genuinely
        // still "open" in `Demod`'s internal state, not a real completed
        // run under any interpretation.
        let dangling_mark = vec![1.0_f32; 60];

        let mut dec_finish = TrackDecoder::new(1, DecodeConfig::default());
        let mut dec_speed_only = TrackDecoder::new(2, DecodeConfig::default());
        for (ts, &a) in prefix.iter().chain(dangling_mark.iter()).enumerate() {
            let ts = ts as u64;
            dec_finish.push_envelope(a, ts);
            dec_speed_only.push_envelope(a, ts);
        }

        let full_finish_events = dec_finish.finish();
        assert!(
            full_finish_events
                .iter()
                .any(|e| matches!(e, DecoderEvent::CharDecoded { .. })),
            "sanity check: finish() should force the dangling mark into a \
             character, got {full_finish_events:?}"
        );

        let speed_only_events = dec_speed_only.finish_speed_only();
        assert!(
            !speed_only_events.iter().any(|e| matches!(
                e,
                DecoderEvent::CharDecoded { .. } | DecoderEvent::WordBoundary { .. }
            )),
            "finish_speed_only must never fabricate a character/word from \
             an in-progress mark, got {speed_only_events:?}"
        );
    }

    /// MAN-202: feed `env` to a fresh decoder with each `(pos, lost)` span
    /// `env[pos..pos + lost]` removed and an unknown gap noted in its place.
    /// As in the engine, the clock does not move over the loss: hop `i` of
    /// what is fed is stamped `i * 256`. Returns the events, the stamp of
    /// each gap's first post-gap hop, and the decoder.
    fn decode_across_gaps(
        engine: Engine,
        env: &[f32],
        cuts: &[(usize, usize)],
    ) -> (Vec<DecoderEvent>, Vec<u64>, TrackDecoder) {
        let mut dec = TrackDecoder::new(
            1,
            DecodeConfig {
                engine,
                ..Default::default()
            },
        );
        let mut events = Vec::new();
        let mut gap_ts = Vec::new();
        let mut cuts = cuts.iter().peekable();
        let (mut i, mut fed) = (0usize, 0u64);
        while i < env.len() {
            if let Some(&&(pos, lost)) = cuts.peek() {
                if i == pos {
                    cuts.next();
                    events.extend(dec.note_input_gap());
                    gap_ts.push(fed * 256);
                    i += lost;
                    continue;
                }
            }
            events.extend(dec.push_envelope(env[i], fed * 256));
            fed += 1;
            i += 1;
        }
        events.extend(dec.finish());
        (events, gap_ts, dec)
    }

    /// `(start, len)` of every keyed run of `env`, in hops.
    fn mark_spans(env: &[f32]) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        let mut start = None;
        for (i, &a) in env.iter().chain(std::iter::once(&0.0)).enumerate() {
            match (a > 0.5, start) {
                (true, None) => start = Some(i),
                (false, Some(s)) => {
                    spans.push((s, i - s));
                    start = None;
                }
                _ => {}
            }
        }
        spans
    }

    fn chars(events: &[DecoderEvent]) -> Vec<(u64, Glyph)> {
        events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded {
                    sample_ts, glyph, ..
                } => Some((*sample_ts, *glyph)),
                _ => None,
            })
            .collect()
    }

    fn is_subsequence(text: &str, truth: &str) -> bool {
        let mut truth = truth.chars().filter(|c| !c.is_whitespace());
        text.chars()
            .filter(|c| !c.is_whitespace())
            .all(|c| truth.any(|t| t == c))
    }

    /// "PARIS PARIS" at 25 WPM: marks 0-3 are P, 4-5 A, 6-8 R.
    const R_DIT: usize = 6;
    const R_DAH: usize = 7;
    const R_LAST: usize = 8;

    #[test]
    fn input_gap_mid_mark_emits_no_character_from_the_cut_run() {
        let env = rect_envelope("PARIS PARIS", 18);
        let spans = mark_spans(&env);
        let (dah, _) = spans[R_DAH];
        let (cut, lost) = (dah + 27, 40);
        let r_end = spans[R_LAST].0 + spans[R_LAST].1;
        let (events, gaps, _) = decode_across_gaps(Engine::Legacy, &env, &[(cut, lost)]);
        let text = events_to_text(&events);
        assert!(is_subsequence(&text, "PARIS PARIS"), "{text:?}");
        let resync_ts = (r_end - lost) as u64 * 256;
        let cut_chars: Vec<_> = chars(&events)
            .into_iter()
            .filter(|&(ts, _)| ts >= gaps[0] && ts <= resync_ts)
            .collect();
        assert!(
            cut_chars.is_empty(),
            "no character may be assembled from the cut run: {cut_chars:?} in {text:?}"
        );
        assert!(text.ends_with("PARIS"), "decoding resumes: {text:?}");
    }

    #[test]
    fn input_gap_after_a_completed_character_gap_keeps_that_character() {
        // 4-dit character gaps, so the space after A is past 3 dits at the cut.
        let env = weighted_envelope("PARIS PARIS", 18, 3.0, 4.0, 7.0);
        let spans = mark_spans(&env);
        let a_end = spans[5].0 + spans[5].1;
        let reference = decode_events(Engine::Legacy, &env);
        let a_ts = chars(&reference)[1];
        assert_eq!(a_ts.1, Glyph::Char('A'), "{reference:?}");
        assert_eq!(
            a_ts.0,
            a_end as u64 * 256,
            "A is stamped at its space's start"
        );
        let (events, _, _) = decode_across_gaps(Engine::Legacy, &env, &[(a_end + 60, 80)]);
        let got = chars(&events);
        assert_eq!(
            got.first().map(|c| c.1),
            Some(Glyph::Char('P')),
            "{events:?}"
        );
        assert_eq!(
            got.get(1),
            Some(&a_ts),
            "A keeps its pre-gap stamp: {events:?}"
        );
        let text = events_to_text(&events);
        assert!(text.starts_with("PA "), "{text:?}");
        assert!(is_subsequence(&text, "PARIS PARIS"), "{text:?}");
    }

    #[test]
    fn input_gap_inside_a_word_closes_it_with_a_word_boundary() {
        let env = rect_envelope("PARIS PARIS", 18);
        let spans = mark_spans(&env);
        let cut = spans[R_DAH].0 + 27;
        let (events, gaps, _) = decode_across_gaps(Engine::Legacy, &env, &[(cut, 40)]);
        let last_pre_gap_ts = gaps[0] - 256;
        let boundaries: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::WordBoundary { sample_ts, .. } => Some(*sample_ts),
                _ => None,
            })
            .collect();
        assert_eq!(
            boundaries.first(),
            Some(&last_pre_gap_ts),
            "the gap closes PA at the last pre-gap hop: {events:?}"
        );
        let after_a = chars(&events)
            .into_iter()
            .skip(2)
            .map(|(ts, _)| ts)
            .next()
            .expect("decoding resumes after the gap");
        assert_eq!(
            boundaries.iter().filter(|&&ts| ts < after_a).count(),
            1,
            "exactly one boundary between PA and the next character: {events:?}"
        );
        let text = events_to_text(&events);
        assert!(
            text.starts_with("PA "),
            "post-gap characters never extend PA: {text:?}"
        );
    }

    #[test]
    fn input_gap_discards_runs_until_a_character_gap() {
        let env = rect_envelope("PARIS PARIS", 18);
        let spans = mark_spans(&env);
        // Cut R's first dit in half and resume exactly at its dah: the
        // post-gap runs are a whole dah and dit, which would read as `N`.
        let (cut, lost) = (spans[R_DIT].0 + 9, 27);
        assert_eq!(cut + lost, spans[R_DAH].0);
        let r_end = spans[R_LAST].0 + spans[R_LAST].1;
        let (events, gaps, _) = decode_across_gaps(Engine::Legacy, &env, &[(cut, lost)]);
        let resync_ts = (r_end - lost) as u64 * 256;
        let post: Vec<_> = chars(&events)
            .into_iter()
            .filter(|&(ts, _)| ts >= gaps[0])
            .collect();
        assert!(
            post.first()
                .is_some_and(|&(ts, g)| ts > resync_ts && g == Glyph::Char('I')),
            "nothing is assembled before a character gap closes: {post:?}"
        );
        let text = events_to_text(&events);
        assert!(is_subsequence(&text, "PARIS PARIS"), "{text:?}");
    }

    #[test]
    fn input_gap_does_not_teach_the_tracker_a_truncated_mark() {
        let text = ["PARIS"; 12].join(" ");
        let env = rect_envelope(&text, 18);
        let dahs: Vec<usize> = mark_spans(&env)
            .into_iter()
            .filter(|&(_, len)| len == 54)
            .map(|(start, _)| start)
            .collect();
        // Skip the first word's dahs, then halve every other dah.
        let cuts: Vec<(usize, usize)> = dahs
            .iter()
            .skip(4)
            .step_by(2)
            .take(20)
            .map(|&start| (start + 27, 27))
            .collect();
        assert_eq!(cuts.len(), 20);
        let reference = last_wpm(&decode_events(Engine::Legacy, &env)).unwrap();
        let (events, gaps, dec) = decode_across_gaps(Engine::Legacy, &env, &cuts);
        assert_eq!(gaps.len(), 20);
        assert_eq!(dec.continuity_epoch(), 20);
        let got = last_wpm(&events).unwrap();
        assert!(
            (got - reference).abs() <= 1.0,
            "{got} WPM after 20 cut dahs against {reference} WPM uncut"
        );
    }

    #[test]
    fn input_gap_during_warmup_replays_no_run_across_it() {
        // 15 WPM: the demod's rails initialize on P (the first 375 hops),
        // and the tracker is still under its 5-mark quorum while A keys.
        let env = rect_envelope("PARIS PARIS", 30);
        let spans = mark_spans(&env);
        let (a_dit, _) = spans[4];
        assert!(a_dit > 375, "the demod is running at the cut");
        // Cut into A's dit and resume inside its element gap.
        let (cut, lost) = (a_dit + 15, 30);
        let a_end = spans[5].0 + spans[5].1;
        let (events, gaps, _) = decode_across_gaps(Engine::Legacy, &env, &[(cut, lost)]);
        let text = events_to_text(&events);
        assert!(is_subsequence(&text, "PARIS PARIS"), "{text:?}");
        let got = chars(&events);
        assert!(
            !got.is_empty(),
            "decoding resumes after the gap: {events:?}"
        );
        let resync_ts = (a_end - lost) as u64 * 256;
        assert!(
            got.iter().all(|&(ts, _)| ts > resync_ts && ts > gaps[0]),
            "no warm-up run before the gap is replayed into a character: {got:?}"
        );
    }

    #[test]
    fn input_gap_before_the_first_mark_resyncs_on_fast_continuous_text() {
        // 40 WPM (dit 11 hops, 29 ms): even a word gap is about 205 ms, under
        // the 300 ms the no-marks-yet resync unit asks for, so only the
        // complete post-gap marks can set a scale that lets the decoder out.
        let text = ["PARIS"; 12].join(" ");
        let env = rect_envelope(&text, 11);
        let (events, gaps, _) = decode_across_gaps(Engine::Legacy, &env, &[(100, 10)]);
        assert_eq!(gaps.len(), 1);
        let decoded = events_to_text(&events);
        assert!(is_subsequence(&decoded, &text), "{decoded:?}");
        assert!(
            chars(&events).len() >= text.len() / 2,
            "a gap before the first mark must not silence the track: {decoded:?}"
        );
    }

    /// MAN-201: `TrackMeta` names the newest character decoded even while
    /// the prior holds it, which `sample_ts` and released words cannot say.
    #[test]
    fn track_meta_reports_a_character_the_prior_still_holds() {
        let mut decoder = TrackDecoder::new(
            7,
            DecodeConfig {
                prior_enabled: true,
                ..Default::default()
            },
        );
        let mut last = 0;
        let mut released = 0;
        for (i, value) in rect_envelope(&"PARIS".repeat(6), 23)
            .into_iter()
            .enumerate()
        {
            for event in decoder.push_envelope(value, i as u64 * 256) {
                match event {
                    DecoderEvent::TrackMeta { last_char_ts, .. } => last = last_char_ts,
                    DecoderEvent::CharDecoded { .. } => released += 1,
                    _ => {}
                }
            }
        }
        assert_eq!(released, 0, "one unbroken word stays held");
        assert!(last > 0, "the meta names the held characters");
    }

    #[test]
    fn input_gap_advances_the_continuity_epoch_once_per_gap() {
        for engine in [Engine::Legacy, Engine::EdgeLegacy, Engine::Hsmm] {
            let env = rect_envelope("PARIS PARIS", 18);
            let cuts = [(300, 10), (500, 3), (900, 40)];
            let mut dec = TrackDecoder::new(
                1,
                DecodeConfig {
                    engine,
                    ..Default::default()
                },
            );
            assert_eq!(dec.continuity_epoch(), 0);
            let (_, gaps, dec_after) = decode_across_gaps(engine, &env, &cuts);
            assert_eq!(gaps.len(), 3);
            assert_eq!(dec_after.continuity_epoch(), 3, "{engine:?}");
            dec.note_input_gap();
            assert_eq!(dec.continuity_epoch(), 1, "{engine:?}");
        }
    }

    #[test]
    fn input_gap_under_edge_legacy_and_hsmm_forces_nothing() {
        let lo = 10f32.powf(-40.0 / 20.0);
        let mut env = vec![lo; 4];
        env.extend(rect_envelope_depth("PARIS PARIS", 18, 40.0));
        let spans = mark_spans(&env);
        let (dah, _) = spans[R_DAH];
        let cut = dah + 27;
        for engine in [Engine::EdgeLegacy, Engine::Hsmm] {
            let mut dec = TrackDecoder::new(
                1,
                DecodeConfig {
                    engine,
                    ..Default::default()
                },
            );
            let mut events = Vec::new();
            for (i, &a) in env[..cut].iter().enumerate() {
                events.extend(dec.push_envelope(a, i as u64 * 256));
            }
            let at_gap = dec.note_input_gap();
            let forced: Vec<_> = chars(&at_gap)
                .into_iter()
                .filter(|&(ts, _)| ts >= dah as u64 * 256)
                .collect();
            assert!(
                forced.is_empty(),
                "{engine:?}: the gap forced a character from the open mark: {forced:?}"
            );
            events.extend(at_gap);
            for (i, &a) in env[cut + 40..].iter().enumerate() {
                events.extend(dec.push_envelope(a, (cut + i) as u64 * 256));
            }
            events.extend(dec.finish());
            let text = events_to_text(&events);
            assert!(
                chars(&events).iter().any(|&(ts, _)| ts > cut as u64 * 256),
                "{engine:?}: decoding resumes after the gap: {text:?}"
            );
            assert!(text.ends_with("PARIS"), "{engine:?}: {text:?}");
        }
    }

    /// MAN-271: "AI" at ~35 WPM is 4 marks (dit-dah dit-dit); the live
    /// 5-mark quorum never fills, so a genuine end-of-signal `finish()`
    /// bootstraps the tracker from them and replays the buffer.
    #[test]
    fn finish_decodes_a_four_mark_text() {
        // 13 hops/dit = 34.67 ms -> ~34.6 WPM.
        let mut env = rect_envelope("AI", 13);
        env.extend(std::iter::repeat_n(0.0, 750)); // >= 2 s of trailing silence
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        assert!(
            events
                .iter()
                .any(|e| matches!(e, DecoderEvent::CharDecoded { .. })),
            "zero CharDecoded: {events:?}"
        );
        assert_eq!(events_to_text(&events), "AI");
    }

    /// MAN-271: the bookkeeping close path must never bootstrap -- the
    /// RF signal could still be mid-character at a Merged/Evicted close.
    #[test]
    fn finish_speed_only_does_not_bootstrap() {
        let mut env = rect_envelope("AI", 13);
        env.extend(std::iter::repeat_n(0.0, 750));
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish_speed_only());
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, DecoderEvent::CharDecoded { .. })),
            "finish_speed_only fabricated: {events:?}"
        );
    }

    /// MAN-271: the bootstrap replay extends `finish_runs`'s MAN-315 rule
    /// -- the trailing space the stream ends inside is a truncation and
    /// must not be learned as the sender's word gap.
    #[test]
    fn finish_bootstrap_does_not_learn_the_trailing_space() {
        let mut env = rect_envelope("AI", 13);
        // A trailing silence far past any word gap: ~200 dits.
        env.extend(std::iter::repeat_n(0.0, 2600));
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        let word_gaps: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::TimingUpdate { timing, .. } => Some(timing.word_gap),
                _ => None,
            })
            .collect();
        // A TimingUpdate is emitted at finish (element/char gaps were
        // observed); none of them may carry a word-gap observation, whose
        // only candidate in this scene is the truncated trailing space.
        assert!(
            word_gaps.iter().all(Option::is_none),
            "the truncated trailing space was learned: {word_gaps:?}"
        );
    }

    #[test]
    fn trailing_word_flushes_by_timeout_not_eof() {
        // The 7-dit rule (SPEC §4.2) must close "K" before the stream ends.
        let env = rect_envelope("CQ K", 18);
        let cut = env.len() - 18; // stop 1 dit short of the synthetic tail's end
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        for (i, &a) in env[..cut].iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        // No finish(): the flush must already have happened via the timeout.
        assert_eq!(events_to_text(&events), "CQ K");
    }

    #[test]
    fn char_timestamp_is_end_of_last_mark() {
        // Note: a lone "E" can never decode — the tracker needs 5 marks.
        // "PARIS" gives P (.--.) = 4 marks; the 5th mark (A's dit) makes the
        // tracker ready and the pending buffer drains retroactively.
        let (_, events) = decode("PARIS");
        let ts = events
            .iter()
            .find_map(|e| match e {
                DecoderEvent::CharDecoded { sample_ts, .. } => Some(*sample_ts),
                _ => None,
            })
            .unwrap();
        // P = dit(18) g(18) dah(54) g(18) dah(54) g(18) dit(18) = ends at
        // hop 198; the closing inter-char space starts there (pinned
        // decision 11: CharDecoded ts = start of the closing space run).
        assert_eq!(ts, 198 * 256);
    }

    #[test]
    fn text_assembly_drops_prosigns_and_collapses_spaces() {
        use crate::tree::{Glyph, Prosign};
        let ev = vec![
            DecoderEvent::char_decoded(1, 0, Glyph::Char('A'), 1.0),
            DecoderEvent::word_boundary(1, 1),
            DecoderEvent::char_decoded(1, 2, Glyph::Prosign(Prosign::Ar), 1.0),
            DecoderEvent::word_boundary(1, 3),
            DecoderEvent::char_decoded(1, 4, Glyph::Char('B'), 1.0),
        ];
        assert_eq!(events_to_text(&ev), "A B");
    }

    /// 375 hops (one META_INTERVAL_HOPS/SPEC §5 reporting interval) of a
    /// keyed envelope, alternating enough to let `Demod`'s init succeed
    /// (SPEC §3.1-§3.2's E_hi/E_lo ratio check) within this same window.
    fn keyed_envelope_for_tests() -> Vec<f32> {
        let mut env = Vec::new();
        for _ in 0..12 {
            env.extend(std::iter::repeat_n(1.0f32, 15));
            env.extend(std::iter::repeat_n(0.01f32, 15));
        }
        env.extend(std::iter::repeat_n(1.0f32, 15));
        env
    }

    /// MAN-118: `rail_ratio` reports the `Legacy` demod's rails once they
    /// initialize, and nothing for an engine without them.
    #[test]
    fn rail_ratio_is_reported_under_legacy_only() {
        let feed = |engine: Engine| {
            let mut dec = TrackDecoder::new(
                1,
                DecodeConfig {
                    engine,
                    ..DecodeConfig::default()
                },
            );
            assert_eq!(dec.rail_ratio(), None, "{engine:?} before any input");
            for (i, a) in keyed_envelope_for_tests().into_iter().enumerate() {
                dec.push_envelope(a, i as u64 * 256);
            }
            dec.rail_ratio()
        };
        let legacy = feed(Engine::Legacy).expect("legacy rails initialize within one interval");
        assert!(legacy >= 2.0, "legacy rail ratio {legacy}");
        assert_eq!(feed(Engine::Hsmm), None);
    }

    #[test]
    fn track_meta_uses_the_engine_supplied_snr_when_set() {
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        dec.set_freq_hz(14_012_340.0);
        let mut events = Vec::new();
        // 375 hops of a keyed envelope is one META_INTERVAL_HOPS.
        for (i, a) in keyed_envelope_for_tests().into_iter().enumerate() {
            dec.set_snr_2500_db(19.5);
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        let meta = events.iter().find_map(|e| match e {
            DecoderEvent::TrackMeta { snr_2500_db, .. } => Some(*snr_2500_db),
            _ => None,
        });
        assert_eq!(meta, Some(19.5), "the engine-supplied value must win");
    }

    #[test]
    fn track_meta_falls_back_to_the_rail_estimate_when_unset() {
        // A TrackDecoder driven standalone (manta-decode's own tests,
        // manta-testkit's roundtrip_envelope) never calls set_snr_2500_db
        // and must keep emitting the M0 rail estimate rather than nothing
        // at all.
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        for (i, a) in keyed_envelope_for_tests().into_iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        let rail_snr = dec.demod.snr_2500_db().expect(
            "keyed_envelope_for_tests should bring the demod to Running within one interval",
        );
        let meta = events.iter().find_map(|e| match e {
            DecoderEvent::TrackMeta { snr_2500_db, .. } => Some(*snr_2500_db),
            _ => None,
        });
        assert_eq!(
            meta,
            Some(rail_snr),
            "TrackMeta must carry the rail estimate exactly when no engine-supplied SNR is set"
        );
    }

    /// MAN-106: Legacy `q` must read the engine-supplied floor-based SNR
    /// when one is set (the production path), so a 12 dB estimate yields
    /// q = 0.6 and character confidence regains dynamic range instead of
    /// pinning at the 0.3 rail floor.
    fn char_confidences_with(snr: Option<f32>) -> (Vec<f32>, Option<f32>) {
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        let env = rect_envelope("CQ TEST W5AU W5AU TEST", 18);
        for (i, a) in env.into_iter().enumerate() {
            if let Some(snr) = snr {
                dec.set_snr_2500_db(snr);
            }
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        let confs = events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded {
                    glyph: Glyph::Char(_),
                    confidence,
                    ..
                } => Some(*confidence),
                _ => None,
            })
            .collect();
        (confs, dec.demod.snr_2500_db())
    }

    #[test]
    fn legacy_q_follows_the_engine_supplied_snr() {
        let (confs, _) = char_confidences_with(Some(12.0));
        assert!(!confs.is_empty());
        // q = clamp(12/20, 0.3, 1.0) = 0.6; a clean character's softmax
        // is 1.0 for a single surviving hypothesis, so its confidence is
        // exactly q, and no character can exceed it.
        let q = 0.6f32;
        let max = confs.iter().cloned().fold(0.0f32, f32::max);
        assert!(
            (max - q).abs() < 1e-3,
            "some clean character must carry softmax*q = {q}, got max {max} of {confs:?}"
        );
        assert!(
            confs.iter().all(|c| *c <= q + 1e-3),
            "no character confidence may exceed q, got {confs:?}"
        );
    }

    #[test]
    fn legacy_q_falls_back_to_the_rail_estimate_when_standalone() {
        let (confs, rail) = char_confidences_with(None);
        let rail = rail.expect("keyed envelope brings the demod to Running");
        let q = (rail / 20.0).clamp(0.3, 1.0);
        assert!(!confs.is_empty());
        assert!(
            confs.iter().all(|c| *c <= q + 1e-3),
            "standalone confidence must follow the rail-derived q {q} (rail {rail} dB), got {confs:?}"
        );
        let max = confs.iter().cloned().fold(0.0f32, f32::max);
        assert!(
            (max - q).abs() < 1e-3,
            "rail-derived q {q} (rail {rail} dB) must be reached, got max {max} of {confs:?}"
        );
    }

    #[test]
    fn track_meta_is_not_emitted_for_a_track_whose_demod_never_initialized() {
        // MAN-102 review round 1, finding 1 (regression). A steady carrier,
        // birdie, or tuning note never lets `Demod` leave `Phase::Init`
        // (E_hi/E_lo never crosses MIN_KEYING_RATIO -- see envelope.rs's
        // `carrier_never_inits`), so `self.demod.running()` stays false
        // forever. `manta-engine` calls `set_snr_2500_db` on every queued
        // hop for every track it drives, including never-keyed ones, so a
        // TrackDecoder here sees an engine-supplied SNR on every hop just
        // like it would in production -- that must not be enough by itself
        // to emit TrackMeta.
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        dec.set_freq_hz(14_012_340.0);
        let mut events = Vec::new();
        for i in 0..3000u64 {
            dec.set_snr_2500_db(20.0);
            events.extend(dec.push_envelope(0.5, i * 256));
        }
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, DecoderEvent::TrackMeta { .. })),
            "a never-initialized demod (steady carrier) must not emit TrackMeta, got {events:?}"
        );
    }

    #[test]
    fn hsmm_decodes_clean_text_at_three_speeds() {
        // [Finding, Task 8 execution]: as originally drafted (no lead-in,
        // matching the brief's literal text) this test's very first
        // character misdecodes ("C" -> "EE") at all three speeds -- NOT an
        // `HsmmDecoder` logic defect, but the SAME `NoiseTracker`/`Evidence`
        // stone-cold-start artifact already diagnosed and fixed (via a
        // test-scene lead-in, not a decoder code change) in Task 5's
        // `edge_legacy_decodes_contest_speed_deep_keying` above: with no
        // prior sample at all, the very first smoothed noise/mark estimate
        // is initialized directly from that first sample, and since the
        // scene's first-ever sample is a mark, the noise floor starts
        // pinned near the mark level. For `EdgeLegacy` this only delayed
        // the keying gate opening; for `Hsmm` it's worse -- confirmed by
        // instrumented trace (HSMM_TRACE/HSMM_TRACE2 env-gated eprintln,
        // since removed) that the corrupted early evidence stream causes a
        // small-`u` seed to mis-segment a slice of the first (72-hop, u=24)
        // dah as a complete short dit+gap, reach a premature "glyph E"
        // conclusion, and dominate the beam before the correctly-scaled
        // seed's own (longer) dah observation completes -- purely a
        // front-end warm-up artifact of a signal that starts marking on
        // sample 0, not a real-world scenario (a live track always has
        // accumulated noise-floor history before its first character). The
        // same 4-hop noise-floor lead-in Task 5 used (short enough to merge
        // into the first mark's own debounce/hold window rather than
        // surfacing as a separate leading space run) restores a realistic
        // cold-start and is sufficient: every character, at every speed,
        // decodes correctly with it.
        for (dit_hops, label) in [(24u32, "19 WPM"), (13, "35 WPM"), (10, "45 WPM")] {
            let lo = 10f32.powf(-40.0 / 20.0);
            let mut env = vec![lo; 4];
            env.extend(rect_envelope_depth(
                "CQ TEST W5AU W5AU TEST",
                dit_hops,
                40.0,
            ));
            assert_eq!(
                decode_with(Engine::Hsmm, &env),
                "CQ TEST W5AU W5AU TEST",
                "{label}"
            );
        }
    }

    #[test]
    fn hsmm_speed_converges_from_seeds() {
        let env = rect_envelope_depth("PARIS PARIS PARIS", 13, 40.0);
        let cfg = DecodeConfig {
            engine: Engine::Hsmm,
            ..Default::default()
        };
        let mut dec = TrackDecoder::new(1, cfg);
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        let wpm = events
            .iter()
            .rev()
            .find_map(|e| match e {
                DecoderEvent::SpeedUpdate { wpm, .. } => Some(*wpm),
                _ => None,
            })
            .unwrap();
        assert!((wpm - 34.6).abs() < 2.0, "wpm {wpm}");
    }

    /// MAN-190 integration: the whole live chain through a mid-stream
    /// speed change and a short final word that only `finish()` completes.
    /// Protects the wiring and feedback order of the new one-hop-later
    /// evidence schedule (each finalized hop is processed -- SNR history,
    /// `hsmm.push`, committed events, `best_u` -> `set_u_ref` + WPM
    /// report -- before the next finalized hop is requested, and the
    /// terminal pending hop reaches HSMM before `hsmm.finish()` forces
    /// the final commitment). This is a wiring/feedback-order regression
    /// test, not a claim of an independently reproduced production miss.
    #[test]
    fn hsmm_streams_a_speed_change_and_finishes_the_final_word() {
        let lo = 10f32.powf(-40.0 / 20.0);
        let lead_in = 4usize;
        let word1 = rect_envelope_depth("CQ DE", 13, 40.0); // ~35 WPM
        let word2 = rect_envelope_depth("W5AU", 18, 40.0); // ~25 WPM
        let w2_start = lead_in + word1.len();
        let w2_end = w2_start + word2.len();
        let mut env = vec![lo; lead_in];
        env.extend(word1);
        env.extend(word2);

        let run = || {
            let cfg = DecodeConfig {
                engine: Engine::Hsmm,
                ..Default::default()
            };
            let mut dec = TrackDecoder::new(1, cfg);
            let mut events = Vec::new();
            for (i, &a) in env.iter().enumerate() {
                events.extend(dec.push_envelope(a, i as u64 * 256));
            }
            events.extend(dec.finish());
            (events, dec)
        };
        let (events, mut dec) = run();

        // Expected text across the speed change.
        assert_eq!(events_to_text(&events), "CQ DE W5AU", "{events:?}");

        // Final speed within the existing convergence tolerance
        // (`hsmm_speed_converges_from_seeds` uses +/-2 WPM): the last
        // reported speed must track the second word's 450/18 = 25 WPM.
        let wpm = events
            .iter()
            .rev()
            .find_map(|e| match e {
                DecoderEvent::SpeedUpdate { wpm, .. } => Some(*wpm),
                _ => None,
            })
            .unwrap();
        assert!((wpm - 25.0).abs() < 2.0, "final wpm {wpm}");

        // Sample-based timestamps: the final word's characters are keyed
        // inside the second envelope's own index range, at real marks.
        let final_word_chars: Vec<&DecoderEvent> = events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    DecoderEvent::CharDecoded {
                        sample_ts,
                        glyph: crate::tree::Glyph::Char('W')
                            | crate::tree::Glyph::Char('5')
                            | crate::tree::Glyph::Char('A')
                            | crate::tree::Glyph::Char('U'),
                        ..
                    } if *sample_ts >= (w2_start as u64) * 256
                )
            })
            .collect();
        assert!(
            !final_word_chars.is_empty(),
            "no characters keyed inside the final word's range"
        );
        for e in final_word_chars {
            if let DecoderEvent::CharDecoded { sample_ts, .. } = e {
                let idx = (*sample_ts / 256) as usize;
                assert!(
                    idx >= w2_start && idx < w2_end,
                    "final-word char at ts {sample_ts} (idx {idx}) keyed outside word 2 \
                     [{w2_start}, {w2_end})"
                );
                assert!(
                    env[idx] > 0.5,
                    "final-word char keyed at a space hop (idx {idx}, amp {})",
                    env[idx]
                );
            }
        }

        // A second finish() must not repeat any character or word event.
        let again = dec.finish();
        assert!(
            !again.iter().any(|e| matches!(
                e,
                DecoderEvent::CharDecoded { .. } | DecoderEvent::WordBoundary { .. }
            )),
            "second finish() repeated decode events: {again:?}"
        );

        // The streaming run must equal a reference run of the SAME
        // incremental Evidence/HSMM schedule (two fresh decoders, events
        // serialized): guards that the shared per-hop sequence stays
        // deterministic under the h+1 release latency.
        let (events_ref, _) = run();
        assert_eq!(
            serde_json::to_string(&events).unwrap(),
            serde_json::to_string(&events_ref).unwrap()
        );
        assert_eq!(events_to_text(&events_ref), "CQ DE W5AU");
    }

    /// MAN-190: `EdgeLegacy` shares the Evidence front end, so it shares
    /// the one-hop-later release too. A scene ending shortly after its
    /// final mark -- whose final evidence hops are only released by
    /// `finish()`'s terminal pending path -- must still decode fully.
    #[test]
    fn edge_legacy_tolerates_the_one_hop_evidence_release_delay() {
        let lo = 10f32.powf(-40.0 / 20.0);
        let mut env = vec![lo; 4];
        let mut keyed = rect_envelope_depth("PARIS", 13, 40.0);
        // Keep only ~4 dits of the auto-appended tail (still enough gap
        // for EdgeDemod to close the final element): the last real
        // evidence hops are released only by the terminal pending path.
        let keep = keyed.len() - 50;
        keyed.truncate(keep);
        env.extend(keyed);
        assert_eq!(decode_with(Engine::EdgeLegacy, &env), "PARIS");
    }

    #[test]
    fn hsmm_commits_within_lookahead() {
        // After "E" and a long silence, the E must be committed before 25 dits of silence pass.
        let mut env = rect_envelope_depth("E", 13, 40.0);
        env.truncate(13 + 4); // the dit plus 4 hops of space
        env.extend(std::iter::repeat_n(0.01, 13 * 40));
        let cfg = DecodeConfig {
            engine: Engine::Hsmm,
            ..Default::default()
        };
        let mut dec = TrackDecoder::new(1, cfg);
        let mut first_char_hop = None;
        let mut char_decoded_count = 0u32;
        for (i, &a) in env.iter().enumerate() {
            for e in dec.push_envelope(a, i as u64 * 256) {
                if matches!(e, DecoderEvent::CharDecoded { .. }) {
                    char_decoded_count += 1;
                    if first_char_hop.is_none() {
                        first_char_hop = Some(i);
                    }
                }
            }
        }
        let h = first_char_hop.expect("E was never committed");
        assert!(h < 13 + 13 * 25 + 60, "committed at hop {h}");
        // [Task 8 fix, review round 2] Bug 2's stale-anchor re-derivation
        // duplicated this exact commit six-fold before the `(sample_ts,
        // glyph)` seal fix -- this test originally only checked the FIRST
        // commit hop, so that regression would have sailed straight past
        // it. Pin the count too.
        assert_eq!(
            char_decoded_count, 1,
            "E must be committed exactly once, not duplicated by a stale anchor"
        );
    }

    #[test]
    fn hsmm_does_not_duplicate_commits_across_anchor_eviction() {
        use crate::tree::Glyph;
        // [Task 8 fix, review round 4] "K" at 13 hops/dit, then ~120 dits
        // of silence: long enough for the anchor that stamped K's hist
        // entry to age out of `reach_sil` while a newer, still-live
        // anchor's frozen token carries the inherited entry -- the exact
        // window round 3's anchor-history-only prune bound (removed by
        // MAN-189) could (non-structurally) fail to cover.
        let lo = 10f32.powf(-40.0 / 20.0);
        let mut env = vec![lo; 4];
        env.extend(rect_envelope_depth("K", 13, 40.0));
        env.extend(std::iter::repeat_n(0.01f32, 13 * 120));
        let cfg = DecodeConfig {
            engine: Engine::Hsmm,
            ..Default::default()
        };
        let mut dec = TrackDecoder::new(1, cfg);
        let mut seen: Vec<(u64, Glyph)> = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            for e in dec.push_envelope(a, i as u64 * 256) {
                if let DecoderEvent::CharDecoded {
                    sample_ts, glyph, ..
                } = e
                {
                    assert!(
                        !seen.contains(&(sample_ts, glyph)),
                        "duplicate commit {glyph:?}@{sample_ts} (seen {} so far)",
                        seen.len()
                    );
                    seen.push((sample_ts, glyph));
                }
            }
        }
        assert!(
            seen.iter().any(|(_, g)| *g == Glyph::Char('K')),
            "K never decoded: {seen:?}"
        );
    }

    #[test]
    fn hsmm_is_bit_deterministic() {
        let env = rect_envelope_depth("CQ TEST W5AU", 13, 40.0);
        let run = || {
            let cfg = DecodeConfig {
                engine: Engine::Hsmm,
                ..Default::default()
            };
            let mut dec = TrackDecoder::new(1, cfg);
            let mut ev = Vec::new();
            for (i, &a) in env.iter().enumerate() {
                ev.extend(dec.push_envelope(a, i as u64 * 256));
            }
            ev.extend(dec.finish());
            serde_json::to_string(&ev).unwrap()
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn hsmm_confidence_and_alternatives_are_populated() {
        // Same cold-start lead-in as `hsmm_decodes_clean_text_at_three_speeds`
        // above (see its comment): without it the misdecoded first "C"
        // pulls the mean confidence below the 0.6 clean-text bar.
        let lo = 10f32.powf(-40.0 / 20.0);
        let mut env = vec![lo; 4];
        env.extend(rect_envelope_depth("CQ TEST W5AU", 13, 40.0));
        let cfg = DecodeConfig {
            engine: Engine::Hsmm,
            ..Default::default()
        };
        let mut dec = TrackDecoder::new(1, cfg);
        let mut ev = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            ev.extend(dec.push_envelope(a, i as u64 * 256));
        }
        ev.extend(dec.finish());
        let confs: Vec<f32> = ev
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded { confidence, .. } => Some(*confidence),
                _ => None,
            })
            .collect();
        assert!(!confs.is_empty() && confs.iter().all(|c| *c > 0.0 && *c <= 1.0));
        assert!(
            confs.iter().sum::<f32>() / confs.len() as f32 > 0.6,
            "clean text should be confident: {confs:?}"
        );
    }

    #[test]
    fn hsmm_no_spurious_speed_update_on_reseed() {
        // [Task 8 fix, review round 2] `HsmmDecoder::push` resets `self.live`
        // to a completely fresh, unscored seed set on every keying re-onset
        // (present rising edge). Before the `best_u` fix, `push_hop_hsmm`'s
        // `if let Some(u) = self.hsmm.best_u()` read `live.first()` on
        // literally every such hop -- including however many hops it takes
        // before any seed has processed real evidence -- returning
        // `cfg.seed_units_hops[0]` (9.0 hops), i.e. EXACTLY 450.0/9.0 = 50.0
        // WPM (an exact float division of two exact constants, so this is a
        // precise, reproducible signature: `self.live.first()` right after
        // a reseed is always the FIRST seed in definition order, never a
        // different one, until candidate generation actually runs). This
        // scene has TWO words ("E" and "E"), so the second word's mark
        // onset re-triggers the reseed path after a real, multi-dit
        // inter-word gap.
        //
        // [Verification note] `hsmm::tests::best_u_ignores_unscored_seeds`
        // is the precise, deterministic regression test for the underlying
        // mechanism (constructing the exact reseed state directly). This
        // E2E test intentionally does NOT additionally assert a tight WPM
        // band across every `SpeedUpdate`: I verified by hand that even
        // with this fix, several seeds legitimately produce transient,
        // widely-varying `SpeedUpdate`s while multiple speed hypotheses
        // compete during a cold start (e.g. `HsmmDecoder::best_u`'s
        // `hsmm_speed_converges_from_seeds` sibling test already only
        // checks the LAST `SpeedUpdate` for exactly this reason) --
        // including some that legitimately land exactly on another seed's
        // own raw WPM (e.g. 25.0 = 450/18) via a non-speed-updating segment
        // (SPEC v2 §4.3: `WGap`/`Silence` don't call `speed_alpha`), which
        // is a real, scored token, not the zero-evidence bug. Asserting a
        // blanket plausible-WPM range would either be too loose to catch
        // anything or too strict and flag that legitimate noise; asserting
        // "never exactly 50.0" is the one check that is both precise to
        // this specific, fixed bug and free of that false-positive risk.
        let lo = 10f32.powf(-40.0 / 20.0);
        let mut env = vec![lo; 4];
        env.extend(rect_envelope_depth("E E", 13, 40.0));
        let cfg = DecodeConfig {
            engine: Engine::Hsmm,
            ..Default::default()
        };
        let mut dec = TrackDecoder::new(1, cfg);
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        for e in &events {
            if let DecoderEvent::SpeedUpdate { wpm, .. } = e {
                assert!(
                    (wpm - 50.0).abs() > 1e-3,
                    "SpeedUpdate reports exactly the raw, zero-evidence seed's WPM \
                     (450/9.0 = 50.0) -- unscored-seed reseed artifact: {events:?}"
                );
            }
        }
    }

    #[test]
    fn hsmm_alternatives_populated_on_beam_disagreement() {
        // [Task 8 fix, review round 2] `hsmm_confidence_and_alternatives_are_populated`
        // only ever exercises a clean 40 dB scene where the beam always
        // agrees, so `commit::margin`'s alternative-extraction/dedup/
        // ordering/`.take(2)` logic (SPEC v2 §4.9, the actual point of this
        // task) had zero coverage. This scene hand-crafts one 20-hop mark:
        // with the default seed set `[9, 13, 18, 26, 38]` hops, a 20-hop
        // mark is simultaneously a valid Dah for the u=9 seed (range
        // [16.2, 40.5]) and a valid Dit for the u=18/26 seeds (ranges
        // [10.8, 27] / [15.6, 39]) -- genuine, simultaneous disagreement
        // over the element itself (not just speed), each side surviving
        // merge under a different node/rounded-u key, so the eventual
        // commit for this character must carry the losing interpretation(s)
        // as `alternatives`.
        let lo = 10f32.powf(-40.0 / 20.0);
        let mut env = vec![lo; 4];
        env.extend(std::iter::repeat_n(1.0, 20)); // the ambiguous mark
        env.extend(std::iter::repeat_n(lo, 800)); // long trailing silence forces a decision
        let cfg = DecodeConfig {
            engine: Engine::Hsmm,
            ..Default::default()
        };
        let mut dec = TrackDecoder::new(1, cfg);
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        let alt_lists: Vec<&Vec<(crate::tree::Glyph, f32)>> = events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded { alternatives, .. } => Some(alternatives),
                _ => None,
            })
            .collect();
        assert!(
            !alt_lists.is_empty(),
            "expected at least one CharDecoded event: {events:?}"
        );
        assert!(
            alt_lists.iter().any(|a| !a.is_empty()),
            "expected genuine beam disagreement to populate at least one \
             CharDecoded's alternatives: {events:?}"
        );
        for a in &alt_lists {
            assert!(
                a.len() <= 2,
                "alternatives must carry at most 2 entries: {a:?}"
            );
        }
    }

    #[test]
    fn all_dah_opener_decodes_correctly() {
        // Pinned decision 20 regression, exercised end-to-end. At 24
        // hops/dit (dit = 64 ms, ~18.75 WPM), a homogeneous run of dahs
        // averages 192 ms -- unambiguously over the SPEC §4.1 150 ms dit
        // ceiling, so unimodal init must assume dahs, not the pre-fix
        // default of dits (which decoded "TTTTT" as "5").
        let env = rect_envelope("TTTTT", 24);
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        assert_eq!(events_to_text(&events), "TTTTT");
    }

    fn last_wpm(events: &[DecoderEvent]) -> Option<f32> {
        events.iter().rev().find_map(|e| match e {
            DecoderEvent::SpeedUpdate { wpm, .. } => Some(*wpm),
            _ => None,
        })
    }

    /// MAN-402: looped all-dah words keyed at 22.5, 25, 30 and 37.5 WPM. From
    /// 25 WPM up their 144-96 ms dahs sit under the 150 ms dit ceiling, so the
    /// five-mark bootstrap read them as dits ("MO" -> repeated '5'; the
    /// others decoded nothing). The completed gaps between those marks are a
    /// third of a mark long and say dahs. Dit-text controls stay exact.
    #[test]
    fn looped_dah_heavy_words_decode_at_high_speed() {
        for dit_hops in [20u32, 18, 15, 12] {
            let keyed_wpm = 1200.0 / (dit_hops as f32 * HOP_MS as f32);
            for word in ["MO", "0000", "OO", "T0M", "HH", "EE"] {
                let text = std::iter::repeat_n(word, 30).collect::<Vec<_>>().join(" ");
                let (decoded, events) = decode_from_hop(&text, dit_hops, 0);
                assert_eq!(
                    decoded.split_whitespace().collect::<Vec<_>>(),
                    vec![word; 30],
                    "{word} @ {keyed_wpm} WPM: {decoded:?}"
                );
                let wpm = last_wpm(&events).expect("no SpeedUpdate");
                assert!(
                    (wpm - keyed_wpm).abs() < 2.0,
                    "{word} @ {keyed_wpm} WPM: reported {wpm}"
                );
            }
        }
    }

    /// MAN-402: attached at the start of M's second dah, looped "MO" hands the
    /// bootstrap T | char gap | O | word gap | M: only two of its four
    /// completed gaps are element gaps, the least the rule accepts.
    #[test]
    fn dah_heavy_attach_with_two_element_gaps_decodes() {
        for dit_hops in [18u32, 15, 12] {
            let text = std::iter::repeat_n("MO", 30).collect::<Vec<_>>().join(" ");
            let skip = 4 * dit_hops as usize; // dah + element gap
            let (decoded, _) = decode_from_hop(&text, dit_hops, skip);
            let words: Vec<&str> = decoded.split_whitespace().collect();
            assert_eq!(words.first(), Some(&"TO"), "{dit_hops} hops: {decoded:?}");
            assert_eq!(
                words[1..],
                vec!["MO"; 29][..],
                "{dit_hops} hops: {decoded:?}"
            );
        }
    }

    /// MAN-402: a transmission that ends at the readiness boundary ("MO" at
    /// 30 WPM is exactly five marks) must report the keyed speed, not the
    /// one-third speed of its marks read as dits.
    #[test]
    fn dah_heavy_warmup_transmission_reports_the_keyed_speed() {
        let dit = 15u32; // 40 ms, 30 WPM
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        let mut ts = 0u64;
        for (mark, hops) in [
            (true, 3 * dit),
            (false, dit),
            (true, 3 * dit),
            (false, 3 * dit),
            (true, 3 * dit),
            (false, dit),
            (true, 3 * dit),
            (false, dit),
            (true, 3 * dit),
        ] {
            let start_ts = ts;
            ts += hops as u64 * 256;
            dec.on_run(
                Run {
                    mark,
                    start_ts,
                    hops,
                },
                &mut events,
            );
        }
        assert!(dec.tracker.ready());
        events.extend(dec.finish());
        assert_eq!(events_to_text(&events), "MO");
        let wpm = last_wpm(&events).expect("no final SpeedUpdate");
        assert!((wpm - 30.0).abs() < 0.01, "reported {wpm} WPM");
    }

    /// MAN-402: only gaps between two marks are evidence; leading silence and
    /// an unfinished trailing space are not.
    #[test]
    fn completed_gaps_exclude_leading_and_trailing_spaces() {
        let run = |mark, hops| Run {
            mark,
            start_ts: 0,
            hops,
        };
        let runs = [
            run(false, 15),
            run(true, 45),
            run(false, 14),
            run(true, 45),
            run(false, 45),
            run(true, 45),
            run(false, 300),
        ];
        let ms = |hops: u32| hops as f32 * HOP_MS as f32;
        assert_eq!(completed_gaps_ms(&runs), vec![ms(14), ms(45)]);
        assert!(completed_gaps_ms(&runs[..2]).is_empty());
    }

    /// MAN-402: a leading space of element-gap length before five 120 ms marks
    /// with only one interior element gap must not supply the second piece of
    /// evidence; and the replay learns the element gaps exactly once.
    #[test]
    fn leading_silence_is_not_bootstrap_evidence_and_gaps_are_learned_once() {
        let feed = |runs: &[(bool, u32)]| {
            let mut dec = TrackDecoder::new(1, DecodeConfig::default());
            let mut events = Vec::new();
            for &(mark, hops) in runs {
                dec.on_run(
                    Run {
                        mark,
                        start_ts: 0,
                        hops,
                    },
                    &mut events,
                );
            }
            dec
        };
        // 45 hops = 120 ms marks; a 15-hop (40 ms) leading space; interior
        // gaps 15, 45, 105, 45 hops: one element gap.
        let dec = feed(&[
            (false, 15),
            (true, 45),
            (false, 15),
            (true, 45),
            (false, 45),
            (true, 45),
            (false, 105),
            (true, 45),
            (false, 45),
            (true, 45),
        ]);
        assert!(dec.tracker.ready());
        assert!(
            (dec.tracker.mu_dit_ms() - 120.0).abs() < 1e-3,
            "flipped on leading silence: mu_dit {}",
            dec.tracker.mu_dit_ms()
        );

        // "MO" at 30 WPM with unequal element gaps (14, 16, 16 hops): flipped,
        // then the replay folds each element gap into mu_egap once.
        let dec = feed(&[
            (true, 45),
            (false, 14),
            (true, 45),
            (false, 45),
            (true, 45),
            (false, 16),
            (true, 45),
            (false, 16),
            (true, 45),
        ]);
        assert!((dec.tracker.mu_dah_ms() - 120.0).abs() < 1e-3);
        let mut once = SpeedTracker::new();
        for hops in [14u32, 16, 16] {
            once.on_element_gap(hops as f32 * HOP_MS as f32);
        }
        assert_eq!(dec.tracker.mu_egap_ms(), once.mu_egap_ms());
    }

    /// A 1.6 s pause inside the first five long gaps (a run station
    /// listening between calls) must not merge the words that follow.
    /// Guards against `check_flush` observing a flushed pause's closed
    /// length (~33 dits) instead of the flush threshold: that lifts the
    /// long-gap boundary above the 7-dit word gap, and this decodes as
    /// "W1AW W1AWTESTW1AWTEST".
    #[test]
    fn legacy_early_pause_does_not_merge_later_words() {
        let mut env = rect_envelope("W1AW", 18);
        // rect_envelope's 8-dit (144-hop) tail + 456 hops = 600 hops = 1.6 s.
        env.extend(std::iter::repeat_n(0.0, 456));
        env.extend(rect_envelope("W1AW TEST W1AW TEST", 18));
        assert_eq!(
            decode_with(Engine::Legacy, &env),
            "W1AW W1AW TEST W1AW TEST"
        );
    }

    /// MAN-612: two turns on one decoder, `pause_ms` of silence between
    /// them counted from the end of the first turn's last mark (the
    /// first envelope's 8-dit tail is part of the pause). Returns the
    /// envelope and the index of the second turn's first hop.
    fn two_turns(
        a: &str,
        a_dit_hops: u32,
        pause_ms: f32,
        b: &str,
        b_dit_hops: u32,
    ) -> (Vec<f32>, usize) {
        let mut env = rect_envelope(a, a_dit_hops);
        let pause_hops = (pause_ms / HOP_MS as f32).round() as usize;
        env.extend(std::iter::repeat_n(
            0.0,
            pause_hops - 8 * a_dit_hops as usize,
        ));
        let resume = env.len();
        env.extend(rect_envelope(b, b_dit_hops));
        (env, resume)
    }

    /// MAN-612: a 16 WPM station answering a 25 WPM one on the same
    /// frequency after a 2 s pause. Read with the first sender's timing,
    /// the answerer's 3-dit character gaps measure ~4.7 of the first
    /// sender's dits and split its words letter by letter (`T O 1 P`).
    #[test]
    fn turn_answerer_at_a_slower_speed_keeps_its_word_boundaries() {
        // 18 hops = 48 ms = 25 WPM; 28 hops = 74.7 ms = 16 WPM. The second
        // answer opens on `TO1P`, the word the first sender's timing splits
        // (`T O1P` without the recheck on these ideal envelopes).
        for answer in ["ED1P DE TO1P TO1P K", "TO1P DE ED1P ED1P K"] {
            let (env, _) = two_turns("CQ CQ CQ DE ED1P ED1P K", 18, 2000.0, answer, 28);
            assert_eq!(
                decode_with(Engine::Legacy, &env),
                format!("CQ CQ CQ DE ED1P ED1P K {answer}")
            );
        }
    }

    /// MAN-612: the reverse direction. After a 16 WPM sender, a 25 WPM
    /// answerer's character gaps (~1.9 of the first sender's dits) would
    /// read as element gaps and merge its letters.
    #[test]
    fn turn_answerer_at_a_faster_speed_does_not_merge_letters() {
        let (env, _) = two_turns(
            "CQ CQ CQ DE ED1P ED1P K",
            28,
            2000.0,
            "ED1P DE TO1P TO1P K",
            18,
        );
        assert_eq!(
            decode_with(Engine::Legacy, &env),
            "CQ CQ CQ DE ED1P ED1P K ED1P DE TO1P TO1P K"
        );
    }

    #[test]
    fn turn_answerer_at_a_faster_speed_after_a_single_mark_ending() {
        let (env, _) = two_turns(
            "CQ CQ CQ DE ED1P ED1P E",
            28,
            2000.0,
            "ED1P DE TO1P TO1P K",
            18,
        );
        assert_eq!(
            decode_with(Engine::Legacy, &env),
            "CQ CQ CQ DE ED1P ED1P E ED1P DE TO1P TO1P K"
        );
    }

    #[test]
    fn short_same_sender_turn_keeps_its_timing_before_a_slower_answer() {
        let (mut env, _) = two_turns("CQ CQ CQ DE ED1P ED1P K", 18, 3000.0, "TO", 18);
        // The short return already ends with 8 dits of silence.
        env.extend(std::iter::repeat_n(0.0, 750 - 8 * 18));
        env.extend(rect_envelope("TO1P DE ED1P ED1P K", 28));
        assert_eq!(
            decode_with(Engine::Legacy, &env),
            "CQ CQ CQ DE ED1P ED1P K TO TO1P DE ED1P ED1P K"
        );
    }

    /// MAN-612 scenario 2: the same sender after a 3 s pause resumes from
    /// its learned timing: the turn decodes exactly, the `TimingUpdate`
    /// observation counts continue across the pause rather than restart,
    /// and the reported dit stays where it was.
    #[test]
    fn same_sender_resume_after_a_pause_keeps_its_learned_timing() {
        let (env, resume) = two_turns(
            "CQ CQ CQ DE ED1P ED1P K",
            18,
            3000.0,
            "ED1P DE TO1P TO1P K",
            18,
        );
        let events = decode_events(Engine::Legacy, &env);
        assert_eq!(
            events_to_text(&events),
            "CQ CQ CQ DE ED1P ED1P K ED1P DE TO1P TO1P K"
        );
        let resume_ts = resume as u64 * 256;
        let updates: Vec<(u64, &crate::timing::TimingEstimates)> = events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::TimingUpdate {
                    sample_ts, timing, ..
                } => Some((*sample_ts, timing)),
                _ => None,
            })
            .collect();
        let before = updates
            .iter()
            .rev()
            .find(|(ts, _)| *ts < resume_ts)
            .expect("no TimingUpdate before the pause")
            .1;
        let after = updates
            .iter()
            .find(|(ts, _)| *ts >= resume_ts)
            .expect("no TimingUpdate after the resume")
            .1;
        let n = |t: &crate::timing::TimingEstimates| t.element_gap.as_ref().map_or(0, |c| c.n);
        assert!(
            n(after) > n(before),
            "element-gap count restarted: {} -> {}",
            n(before),
            n(after)
        );
        assert!(
            (after.dit_ms - before.dit_ms).abs() <= 0.2 * before.dit_ms,
            "dit moved: {} -> {}",
            before.dit_ms,
            after.dit_ms
        );
    }

    /// MAN-764: a noise blip just ahead of a resumed turn lands in the
    /// fresh tracker's five-mark init and becomes its dit cluster, so the
    /// fresh pair confirms at a third of the sender's real dit. The ratio
    /// test alone adopted it: real dits then read as dahs and every element
    /// gap as a character gap, and the turn decoded as a run of `T`s. The
    /// turn's own element gaps sit at one learned dit and three fresh ones,
    /// so the learned timing is kept and the turn decodes. (An answerer at
    /// another speed behind such a blip also keeps the learned timing, as
    /// with the recheck off; see the MAN-764 decision record.)
    #[test]
    fn noise_blip_before_a_resumed_turn_does_not_replace_the_learned_timing() {
        for (a_hops, b_hops) in [(18, 18), (28, 28)] {
            let (mut env, resume) = two_turns(
                "CQ CQ CQ DE ED1P ED1P K",
                a_hops,
                2000.0,
                "ED1P DE TO1P TO1P K",
                b_hops,
            );
            // A 6-hop (16 ms) blip, past the 12 ms debounce, 300 hops
            // (0.8 s) ahead of the turn's first mark: a word gap at both
            // speeds, too short to be a pause of its own.
            for v in &mut env[resume - 300..resume - 294] {
                *v = 1.0;
            }
            let text = decode_with(Engine::Legacy, &env);
            assert!(
                text.ends_with(" ED1P DE TO1P TO1P K"),
                "{a_hops} -> {b_hops} hops per dit: {text}"
            );
        }
    }

    /// MAN-825 AC2: `--without turn-gap-check` restores MAN-612's
    /// ratio-only adoption, so the blip-seeded estimate MAN-764 rejects is
    /// adopted again and the answer reads as a `T` run. With the recheck
    /// off as well, the gap check has no effect.
    #[test]
    fn turn_gap_check_off_adopts_a_blip_seeded_estimate() {
        for (a_hops, b_hops) in [(18, 18), (28, 28)] {
            let (mut env, resume) = two_turns(
                "CQ CQ CQ DE ED1P ED1P K",
                a_hops,
                2000.0,
                "ED1P DE TO1P TO1P K",
                b_hops,
            );
            for v in &mut env[resume - 300..resume - 294] {
                *v = 1.0;
            }
            let speeds = format!("{a_hops} -> {b_hops} hops per dit");
            assert_eq!(
                decode_with_cfg(DecodeConfig::default(), &env),
                "CQ CQ CQ DE ED1P ED1P K E ED1P DE TO1P TO1P K",
                "{speeds}"
            );
            let no_gap_check = DecodeConfig {
                turn_gap_check: false,
                ..Default::default()
            };
            assert_eq!(
                decode_with_cfg(no_gap_check, &env),
                "CQ CQ CQ DE ED1P ED1P K E T TTT TTTTT TTTT TTEE TO1P TO1P K",
                "{speeds}"
            );
            let no_recheck = DecodeConfig {
                turn_recheck: false,
                ..Default::default()
            };
            let neither = DecodeConfig {
                turn_recheck: false,
                turn_gap_check: false,
                ..Default::default()
            };
            assert_eq!(
                decode_with_cfg(neither, &env),
                decode_with_cfg(no_recheck, &env),
                "{speeds}"
            );
        }
    }

    /// MAN-755: the MAN-612 recheck is on unless `--without turn-recheck`
    /// clears it.
    #[test]
    fn turn_recheck_is_on_by_default() {
        assert!(DecodeConfig::default().turn_recheck);
    }

    /// MAN-755: with the recheck off, a qualifying pause never arms a
    /// fresh tracker, and both directions read the answer with the first
    /// sender's timing: MAN-612's documented "before" readings. MAN-835:
    /// the prefix join keeps the word break inside `T O1P`, between the
    /// two letters before the digit.
    #[test]
    fn turn_recheck_off_reads_the_answer_with_the_learned_timing() {
        for (a_hops, answer, b_hops, expected) in [
            (
                18,
                "TO1P DE ED1P ED1P K",
                28,
                "CQ CQ CQ DE ED1P ED1P K T O1P DE ED1P ED1P K",
            ),
            (
                28,
                "ED1P DE TO1P TO1P K",
                18,
                "CQ CQ CQ DE ED1P ED1P K L1P DE TO1P TO1P K",
            ),
        ] {
            let (env, _) = two_turns("CQ CQ CQ DE ED1P ED1P K", a_hops, 2000.0, answer, b_hops);
            let cfg = DecodeConfig {
                turn_recheck: false,
                ..Default::default()
            };
            let mut dec = TrackDecoder::new(1, cfg);
            let mut events = Vec::new();
            for (i, &a) in env.iter().enumerate() {
                events.extend(dec.push_envelope(a, i as u64 * 256));
                assert!(dec.turn_recheck.is_none(), "recheck armed at hop {i}");
            }
            events.extend(dec.finish());
            assert_eq!(events_to_text(&events), expected, "answer: {answer}");
        }
    }

    /// MAN-264: one-character words at ordinary spacing, two of them
    /// followed by a 1.6 s pause, fill the rebuild window with
    /// `[8, 8, 33, 33, 8]` dits. That split passes
    /// `GapClassifier::reinit_from_flushed`'s check, so the word gaps
    /// became the character cluster and every later word merged
    /// ("W1AW R R R R R W1AWTESTW1AWTESTCQDEW1AWK"), from a warm start
    /// and from a cold one.
    #[test]
    fn legacy_pauses_after_one_char_words_do_not_merge_later_words() {
        // rect_envelope("R") ends in an 8-dit tail: concatenated, 8-dit
        // word gaps that the 7-dit flush closes. 144 + 456 hops = 1.6 s.
        let tail = "W1AW TEST W1AW TEST CQ DE W1AW K";
        let mut env = rect_envelope("W1AW", 18);
        for pause in [0, 0, 456, 456, 0] {
            env.extend(rect_envelope("R", 18));
            env.extend(std::iter::repeat_n(0.0, pause));
        }
        env.extend(rect_envelope(tail, 18));
        assert_eq!(
            decode_with(Engine::Legacy, &env),
            format!("W1AW R R R R R {tail}")
        );

        let mut env = Vec::new();
        for pause in [0, 0, 456, 456, 0, 0, 0] {
            env.extend(rect_envelope("H", 18));
            env.extend(std::iter::repeat_n(0.0, pause));
        }
        env.extend(rect_envelope(tail, 18));
        let out = decode_with(Engine::Legacy, &env);
        assert!(out.ends_with(tail), "{out:?}");
    }

    /// MAN-264: five more one-character words after the false rebuild
    /// above. The rebuilt pair lifts the flush threshold to ~23 dits, so
    /// their 8-dit word gaps reach `classify`. Counted as confirmations,
    /// they locked the false rebuild in before the first ordinary
    /// character gap, and every later word merged
    /// ("…RRRRRW1AWTESTW1AWTESTCQDEW1AWK"), from a warm start and from a
    /// cold one. So did a ~0.9 s pause (19 dits) after each of them.
    #[test]
    fn legacy_one_char_words_after_a_false_rebuild_do_not_confirm_it() {
        let tail = "W1AW TEST W1AW TEST CQ DE W1AW K";
        for extra_pause in [0, 200] {
            let mut env = rect_envelope("W1AW", 18);
            for pause in [0, 0, 456, 456, 0] {
                env.extend(rect_envelope("R", 18));
                env.extend(std::iter::repeat_n(0.0, pause));
            }
            for _ in 0..5 {
                env.extend(rect_envelope("R", 18));
                env.extend(std::iter::repeat_n(0.0, extra_pause));
            }
            env.extend(rect_envelope(tail, 18));
            let out = decode_with(Engine::Legacy, &env);
            assert!(out.ends_with(tail), "{extra_pause}: {out:?}");
        }

        let mut env = Vec::new();
        for pause in [0, 0, 456, 456, 0, 0, 0, 0, 0, 0, 0] {
            env.extend(rect_envelope("H", 18));
            env.extend(std::iter::repeat_n(0.0, pause));
        }
        env.extend(rect_envelope(tail, 18));
        let out = decode_with(Engine::Legacy, &env);
        assert!(out.ends_with(tail), "{out:?}");
    }

    /// MAN-264 (Codex review, PR #217): a garble is no decoded character.
    /// After the false rebuild above, a 10-dit gap sits between the
    /// disproof bound and the rebuilt boundary, so it classifies `InterChar`
    /// without discarding the rebuild. Five words of one decoded character,
    /// that gap, and a garble (eight dahs, which `decode_char` rejects) must
    /// not confirm the rebuild as two-character words, or every later word
    /// merges.
    #[test]
    fn legacy_words_padded_with_garbles_do_not_confirm_a_false_rebuild() {
        let tail = "W1AW TEST W1AW TEST CQ DE W1AW K";
        let mut env = rect_envelope("W1AW", 18);
        for pause in [0, 0, 456, 456, 0] {
            env.extend(rect_envelope("R", 18));
            env.extend(std::iter::repeat_n(0.0, pause));
        }
        let r_marks = rect_envelope("R", 18).len() - 8 * 18;
        for _ in 0..5 {
            env.extend(rect_envelope("R", 18).into_iter().take(r_marks));
            env.extend(std::iter::repeat_n(0.0, 10 * 18));
            for i in 0..8 {
                if i > 0 {
                    env.extend(std::iter::repeat_n(0.0, 18));
                }
                env.extend(std::iter::repeat_n(1.0, 3 * 18));
            }
            env.extend(std::iter::repeat_n(0.0, 30 * 18));
        }
        env.extend(rect_envelope(tail, 18));
        let out = decode_with(Engine::Legacy, &env);
        assert!(out.ends_with(tail), "{out:?}");
    }

    /// `rect_envelope` with Farnsworth spacing: characters keyed at
    /// `char_wpm`, inter-character and word gaps stretched to the ARRL
    /// Farnsworth timing for `eff_wpm`.
    fn farnsworth_envelope(text: &str, char_wpm: f32, eff_wpm: f32) -> Vec<f32> {
        let hops = |ms: f32| (ms / HOP_MS as f32).round() as u32;
        let dit = hops(1200.0 / char_wpm);
        let t_a = (60.0 * char_wpm - 37.2 * eff_wpm) / (eff_wpm * char_wpm);
        let (cgap, wgap) = (hops(3000.0 * t_a / 19.0), hops(7000.0 * t_a / 19.0));
        let mut env = Vec::new();
        for (wi, word) in text.split_whitespace().enumerate() {
            if wi > 0 {
                env.extend(std::iter::repeat_n(0.0, wgap as usize));
            }
            for (ci, c) in word.chars().enumerate() {
                if ci > 0 {
                    env.extend(std::iter::repeat_n(0.0, cgap as usize));
                }
                for (ei, e) in pattern_for(c).unwrap().chars().enumerate() {
                    if ei > 0 {
                        env.extend(std::iter::repeat_n(0.0, dit as usize));
                    }
                    let n = if e == '.' { dit } else { 3 * dit };
                    env.extend(std::iter::repeat_n(1.0, n as usize));
                }
            }
        }
        env.extend(std::iter::repeat_n(0.0, wgap as usize));
        env
    }

    /// Heavy Farnsworth spacing (W1AW slow code practice keys 18 WPM
    /// characters at 5-13 WPM): the character gap alone outruns the 7-dit
    /// safety-net flush, so `observe_flushed` saw character and word gaps
    /// alike as ~7 dits and the Legacy chain decoded every character as its
    /// own word for the whole transmission ("C Q C Q D E G 4 X X X ...").
    /// The long-gap statistics must rebuild from the flushed gaps' closed
    /// lengths and decode every repeat after the first exactly.
    #[test]
    fn legacy_bootstraps_heavy_farnsworth() {
        let rep = "CQ CQ DE G4XXX G4XXX K";
        let text = [rep; 8].join(" ");
        let settled = [rep; 7].join(" ");
        for (char_wpm, eff_wpm) in [(18.0, 5.0), (20.0, 8.0), (25.0, 10.0), (30.0, 12.0)] {
            let out = decode_with(
                Engine::Legacy,
                &farnsworth_envelope(&text, char_wpm, eff_wpm),
            );
            assert!(
                out.ends_with(&format!(" {settled}")),
                "{char_wpm}/{eff_wpm} WPM decoded {out:?}"
            );
        }
    }

    /// MAN-264: a fade that drops a dit inside a character, after the
    /// heavy-Farnsworth rebuild has stood a while, leaves an ordinary
    /// 3-dit gap. It must split only that character ("4" as "IA"), not
    /// reset the long-gap statistics and decode the characters after it
    /// as separate words ("GIA X X X G 4 X X X K").
    #[test]
    fn legacy_heavy_farnsworth_survives_a_dropped_dit() {
        let rep = "CQ CQ DE G4XXX G4XXX K";
        let mut damaged = farnsworth_envelope(rep, 18.0, 5.0);
        let starts: Vec<usize> = (0..damaged.len())
            .filter(|&i| damaged[i] > 0.0 && (i == 0 || damaged[i - 1] == 0.0))
            .collect();
        // Mark 25 is the third dit of "4" (....-), after C Q C Q D E G's
        // 23 marks and the 4's first two.
        let dit = (1200.0 / 18.0 / HOP_MS as f32).round() as usize;
        damaged[starts[25]..starts[25] + dit].fill(0.0);
        let mut env = farnsworth_envelope(&[rep; 4].join(" "), 18.0, 5.0);
        env.extend(damaged);
        env.extend(farnsworth_envelope(&[rep; 3].join(" "), 18.0, 5.0));
        let out = decode_with(Engine::Legacy, &env);
        let expected = format!(" {rep} CQ CQ DE GIAXXX G4XXX K {}", [rep; 3].join(" "));
        assert!(out.ends_with(&expected), "{out:?}");
    }

    /// MAN-264: with `[decode] flush_gap_dits` below 5, a genuine
    /// Farnsworth character gap between the two outruns the flush and
    /// helps rebuild the pair, so it must not discard the rebuild as an
    /// ordinary character gap would. At 3.5 dits, ~4.9-dit character gaps
    /// undid two rebuilds and the second repeat decoded
    /// "C Q CQ D E G 4 X X X G4XXX K".
    #[test]
    fn legacy_low_flush_keeps_a_genuine_rebuild() {
        let rep = "CQ CQ DE G4XXX G4XXX K";
        let text = [rep; 8].join(" ");
        let settled = [rep; 7].join(" ");
        for char_wpm in [15.0, 18.0, 20.0, 22.0] {
            let eff_wpm = 0.82 * char_wpm;
            let cfg = DecodeConfig {
                flush_gap_dits: 3.5,
                ..Default::default()
            };
            let mut dec = TrackDecoder::new(1, cfg);
            let mut events = Vec::new();
            let env = farnsworth_envelope(&text, char_wpm, eff_wpm);
            for (i, &a) in env.iter().enumerate() {
                events.extend(dec.push_envelope(a, i as u64 * 256));
            }
            events.extend(dec.finish());
            let out = events_to_text(&events);
            assert!(
                out.ends_with(&format!(" {settled}")),
                "{char_wpm}/{eff_wpm} WPM decoded {out:?}"
            );
        }
    }

    /// MAN-264: with `[decode] flush_gap_dits` below 5, the flush closes a
    /// Farnsworth word gap at `flush_gap_dits * boundary / 5` dits, below
    /// the rebuilt boundary. Those flushed word gaps must still confirm
    /// the rebuild, so a dit dropped by a fade splits only its own
    /// character. Measured at 3.5 dits, they confirmed nothing, and the
    /// 3-dit gap reset the rebuild.
    #[test]
    fn legacy_low_flush_heavy_farnsworth_survives_a_dropped_dit() {
        let rep = "CQ CQ DE G4XXX G4XXX K";
        for char_wpm in [15.0, 18.0, 20.0, 22.0] {
            let eff_wpm = 0.82 * char_wpm;
            let mut damaged = farnsworth_envelope(rep, char_wpm, eff_wpm);
            let starts: Vec<usize> = (0..damaged.len())
                .filter(|&i| damaged[i] > 0.0 && (i == 0 || damaged[i - 1] == 0.0))
                .collect();
            // Mark 25 is the third dit of "4", as in
            // `legacy_heavy_farnsworth_survives_a_dropped_dit`.
            let dit = (1200.0 / char_wpm / HOP_MS as f32).round() as usize;
            damaged[starts[25]..starts[25] + dit].fill(0.0);
            let mut env = farnsworth_envelope(&[rep; 4].join(" "), char_wpm, eff_wpm);
            env.extend(damaged);
            env.extend(farnsworth_envelope(&[rep; 3].join(" "), char_wpm, eff_wpm));
            let cfg = DecodeConfig {
                flush_gap_dits: 3.5,
                ..Default::default()
            };
            let mut dec = TrackDecoder::new(1, cfg);
            let mut events = Vec::new();
            for (i, &a) in env.iter().enumerate() {
                events.extend(dec.push_envelope(a, i as u64 * 256));
            }
            events.extend(dec.finish());
            let out = events_to_text(&events);
            let expected = format!(" {rep} CQ CQ DE GIAXXX G4XXX K {}", [rep; 3].join(" "));
            assert!(
                out.ends_with(&expected),
                "{char_wpm}/{eff_wpm} WPM decoded {out:?}"
            );
        }
    }

    /// MAN-213 Scenario 1: the Legacy chain's character stream stays exact
    /// through a mid-text fade -- abrupt (-6 / -9 dB inside a word gap),
    /// gradual (-6 dB ramp) and periodic QSB (10 dB peak-to-trough, 2 s).
    #[test]
    fn legacy_decodes_through_a_mid_text_fade() {
        let text = "CQ CQ DE W1AW W1AW K CQ CQ DE W1AW W1AW K CQ CQ DE W1AW W1AW K";
        let base = rect_envelope_depth(text, 22, 30.0);
        let n = base.len();
        let lo = 10f32.powf(-30.0 / 20.0);
        let profiles: [(&str, &dyn Fn(usize) -> f32); 4] = [
            ("step -6 dB", &|i| if i < n / 3 { 1.0 } else { 0.5 }),
            ("step -9 dB", &|i| if i < n / 3 { 1.0 } else { 0.355 }),
            ("ramp -6 dB", &|i| {
                1.0 - 0.5 * ((i as f32 / n as f32 - 0.3).clamp(0.0, 0.2) / 0.2)
            }),
            ("QSB 10 dB / 2 s", &|i| {
                let t = i as f32 / 375.0;
                0.658 + 0.342 * (std::f32::consts::PI * t).cos()
            }),
        ];
        for (name, gain) in profiles {
            let env: Vec<f32> = base
                .iter()
                .enumerate()
                .map(|(i, &v)| lo + (v - lo) * gain(i))
                .collect();
            assert_eq!(decode_with(Engine::Legacy, &env), text, "{name}");
        }
    }

    /// `rect_envelope` with a `dash`-dit dash, `cgap`-dit character gap and
    /// `wgap`-dit word gap (MAN-315).
    fn weighted_envelope(text: &str, dit_hops: u32, dash: f32, cgap: f32, wgap: f32) -> Vec<f32> {
        let n = |dits: f32| (dits * dit_hops as f32).round() as usize;
        let mut env = Vec::new();
        for (wi, word) in text.split_whitespace().enumerate() {
            if wi > 0 {
                env.extend(std::iter::repeat_n(0.0, n(wgap)));
            }
            for (ci, c) in word.chars().enumerate() {
                if ci > 0 {
                    env.extend(std::iter::repeat_n(0.0, n(cgap)));
                }
                for (ei, e) in pattern_for(c).unwrap().chars().enumerate() {
                    if ei > 0 {
                        env.extend(std::iter::repeat_n(0.0, dit_hops as usize));
                    }
                    let len = if e == '.' { dit_hops as usize } else { n(dash) };
                    env.extend(std::iter::repeat_n(1.0, len));
                }
            }
        }
        env.extend(std::iter::repeat_n(0.0, n(wgap.max(8.0)) + 450));
        env
    }

    fn decode_events(engine: Engine, env: &[f32]) -> Vec<DecoderEvent> {
        let mut dec = TrackDecoder::new(
            1,
            DecodeConfig {
                engine,
                ..Default::default()
            },
        );
        let mut events = Vec::new();
        for (i, &a) in env.iter().enumerate() {
            events.extend(dec.push_envelope(a, i as u64 * 256));
        }
        events.extend(dec.finish());
        events
    }

    fn last_timing(events: &[DecoderEvent]) -> Option<&crate::timing::TimingEstimates> {
        events.iter().rev().find_map(|e| match e {
            DecoderEvent::TimingUpdate { timing, .. } => Some(timing),
            _ => None,
        })
    }

    /// MAN-315 D7: a drift re-init drops the sender timing learned in the
    /// old scale. Only dits follow the speed step, so a reset leaves the
    /// dash class empty.
    #[test]
    fn sender_timing_reset_on_drift_reinit() {
        let mut env = rect_envelope("PARIS PARIS", 22);
        env.extend(rect_envelope(&["E"; 30].join(" "), 12));
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut dashes_before_step = 0;
        let step_at = rect_envelope("PARIS PARIS", 22).len();
        for (i, &a) in env.iter().enumerate() {
            dec.push_envelope(a, i as u64 * 256);
            if i + 1 == step_at {
                dashes_before_step = dec.sender.count(TimingClass::Dash);
            }
        }
        assert!(dashes_before_step > 0);
        assert!(dec.tracker.regime() >= 1, "no drift re-init");
        assert_eq!(dec.sender_regime, dec.tracker.regime());
        assert_eq!(dec.sender.count(TimingClass::Dash), 0);
        assert!(dec.sender.count(TimingClass::Dot) > 0);
    }

    /// MAN-315 (measured on the RF heavy-dash scene): a 13 ms noise
    /// fragment seeds the dit cluster, real dits join the dash cluster and
    /// decode as dashes. With the 6.0 ratio ceiling (D5) the tracker heals
    /// within the first callsigns instead of never (dit stuck at 20 ms).
    #[test]
    fn noise_seeded_scale_recovers_within_three_callsigns() {
        let mut runs = Vec::new();
        let mut ts = 0u64;
        let mut push = |mark: bool, hops: u32| {
            runs.push(Run {
                mark,
                start_ts: ts,
                hops,
            });
            ts += hops as u64 * 256;
        };
        // [13, 51, 51, 53, 45] ms, then a word gap.
        for (i, h) in [5u32, 19, 19, 20, 17].into_iter().enumerate() {
            if i > 0 {
                push(false, 18);
            }
            push(true, h);
        }
        let calls = 8;
        for _ in 0..calls {
            push(false, 126);
            for (ci, c) in "K1ABC".chars().enumerate() {
                if ci > 0 {
                    push(false, 54);
                }
                for (ei, e) in pattern_for(c).unwrap().chars().enumerate() {
                    if ei > 0 {
                        push(false, 18);
                    }
                    push(true, if e == '.' { 18 } else { 72 });
                }
            }
        }
        push(false, 126);
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        let mut events = Vec::new();
        for r in runs {
            dec.on_run(r, &mut events);
        }
        events.extend(dec.finish());
        let text = events_to_text(&events);
        let words: Vec<&str> = text.split_whitespace().collect();
        let first = words
            .iter()
            .position(|w| *w == "K1ABC")
            .unwrap_or_else(|| panic!("no K1ABC in {text:?}"));
        let after = &words[first..];
        assert!(
            after.iter().all(|w| *w == "K1ABC"),
            "text after the first K1ABC is not exact: {text:?}"
        );
        // Measured: the 3rd callsign is the first exact one.
        assert!(
            after.len() >= calls - 2,
            "first K1ABC is not within the first 3 callsigns: {text:?}"
        );
    }

    /// MAN-315 D8 / scenario 3: the Legacy chain reports the sender's own
    /// dash length.
    #[test]
    fn legacy_emits_timing_update_after_meta_tick() {
        let text = ["CQ CQ DE K1ABC K1ABC K"; 3].join(" ");
        let events = decode_events(Engine::Legacy, &weighted_envelope(&text, 18, 4.0, 3.0, 7.0));
        assert_eq!(events_to_text(&events), text);
        let updates: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, DecoderEvent::TimingUpdate { .. }))
            .collect();
        assert!(updates.len() >= 2, "{updates:?}");
        let t = last_timing(&events).unwrap();
        let dash = t.dash.unwrap().mean_dits;
        assert!((3.6..=4.4).contains(&dash), "dash {dash} in {t:?}");
        let dot = t.dot.unwrap().mean_dits;
        assert!((0.8..=1.2).contains(&dot), "dot {dot}");
        let cg = t.char_gap.unwrap().mean_dits;
        assert!((2.6..=3.4).contains(&cg), "char gap {cg}");
        assert!(t.element_gap.is_some() && t.word_gap.is_some(), "{t:?}");
        assert!((t.dit_ms - 48.0).abs() < 5.0, "dit_ms {}", t.dit_ms);
    }

    /// MAN-315 review: the stream ends inside the trailing space, so its
    /// cut-off length is not a word gap. An ideal 7-dit sender's learned
    /// word gap stays at 7.0 with no spread (an 8-dit tail used to be
    /// learned: mean 7.15, variance 0.13).
    #[test]
    fn trailing_space_at_finish_is_not_learned() {
        let events = decode_events(Engine::Legacy, &rect_envelope("CQ CQ DE W1AW W1AW K", 18));
        let wg = last_timing(&events).unwrap().word_gap.unwrap();
        assert!((wg.mean_dits - 7.0).abs() < 0.1, "{wg:?}");
        assert!(wg.var_dits2 < 0.01, "{wg:?}");
    }

    /// MAN-315 D2: a word gap the safety flush resolves still teaches the
    /// sender's word gap when the next mark starts within the demod's
    /// debounce window of the flush, so no separate remainder space run
    /// closes it. 7.1-dit gaps cross the 7-dit flush 2 hops before the mark,
    /// which absorbs that sub-debounce remainder.
    #[test]
    fn flushed_word_gap_closed_by_the_next_mark_is_learned() {
        let env = weighted_envelope("CQ TEST W1AW TEST DE", 18, 3.0, 3.0, 7.1);
        let events = decode_events(Engine::Legacy, &env);
        assert_eq!(events_to_text(&events), "CQ TEST W1AW TEST DE");
        let wg = last_timing(&events)
            .unwrap()
            .word_gap
            .expect("no word gap learned");
        assert_eq!(wg.n, 4, "{wg:?}");
        assert!((wg.mean_dits - 7.1).abs() < 0.3, "{wg:?}");
    }

    /// MAN-315 D8 (Codex, PR #273): a drift re-init after a reported
    /// `TimingUpdate` is itself reported, once, with the wiped classes
    /// `null`, even when nothing new is observed before the track closes.
    /// Two re-inits in a row still report it.
    #[test]
    fn timing_update_reports_a_drift_reset_with_no_new_observation() {
        let mut dec = TrackDecoder::new(1, DecodeConfig::default());
        for (i, &a) in rect_envelope("PARIS PARIS", 22).iter().enumerate() {
            dec.push_envelope(a, i as u64 * 256);
        }
        let mut events = Vec::new();
        dec.emit_timing(&mut events);
        assert_eq!(events.len(), 1, "no first TimingUpdate: {events:?}");
        for _ in 0..2 {
            dec.sender_regime = dec.tracker.regime().wrapping_add(1);
            dec.sync_sender_regime();
        }
        assert_eq!(dec.sender.total_count(), 0);
        let mut events = Vec::new();
        dec.emit_timing(&mut events);
        let [DecoderEvent::TimingUpdate { timing, .. }] = events.as_slice() else {
            panic!("the reset was not reported: {events:?}");
        };
        assert!(
            timing.dot.is_none()
                && timing.dash.is_none()
                && timing.element_gap.is_none()
                && timing.char_gap.is_none()
                && timing.word_gap.is_none(),
            "{timing:?}"
        );
        let mut events = Vec::new();
        dec.emit_timing(&mut events);
        assert!(
            events.is_empty(),
            "the reset was reported twice: {events:?}"
        );
    }

    #[test]
    fn hsmm_emits_no_timing_update() {
        let events = decode_events(Engine::Hsmm, &rect_envelope("CQ CQ DE W1AW W1AW K", 18));
        assert!(!events_to_text(&events).is_empty());
        assert!(!events
            .iter()
            .any(|e| matches!(e, DecoderEvent::TimingUpdate { .. })));
    }

    // ---- MAN-199: lead-in entry point and the leading-space rule ----

    /// MAN-199: lead-in hops feed the decoder but do not advance
    /// `hop_count`, so every `TrackMeta`/`TimingUpdate` still lands on a
    /// live hop's reporting boundary.
    #[test]
    fn lead_in_hops_do_not_advance_the_report_cadence() {
        let env = rect_envelope("PARIS PARIS", 20);
        let lead = 64u64;
        let live_ts = |i: usize| lead + i as u64;
        let mut a = TrackDecoder::new(1, DecodeConfig::default());
        let mut b = TrackDecoder::new(2, DecodeConfig::default());
        let mut a_events = Vec::new();
        let mut b_events = Vec::new();
        for i in 0..lead {
            a_events.extend(a.push_lead_in_hop(0.0, 0.0, None, i));
        }
        for (i, &x) in env.iter().enumerate() {
            a_events.extend(a.push_hop(x, x * x, None, live_ts(i)));
            b_events.extend(b.push_hop(x, x * x, None, live_ts(i)));
        }
        assert_eq!(a.hop_count(), env.len() as u64);
        assert_eq!(a.hop_count(), b.hop_count());
        let boundaries: Vec<u64> = (1..=env.len())
            .filter(|j| (*j as u64).is_multiple_of(META_INTERVAL_HOPS))
            .map(|j| live_ts(j - 1))
            .collect();
        assert!(
            boundaries.len() >= 2,
            "the envelope spans two reporting boundaries"
        );
        let report_ts = |events: &[DecoderEvent]| -> Vec<u64> {
            events
                .iter()
                .filter_map(|e| match e {
                    DecoderEvent::TrackMeta { sample_ts, .. }
                    | DecoderEvent::TimingUpdate { sample_ts, .. } => Some(*sample_ts),
                    _ => None,
                })
                .collect()
        };
        assert!(
            !report_ts(&b_events).is_empty(),
            "control reports: {b_events:?}"
        );
        for ts in report_ts(&a_events) {
            assert!(
                boundaries.contains(&ts),
                "report at {ts} is off the live cadence {boundaries:?}"
            );
        }
    }

    /// MAN-199: a space before the decoder's first mark is a truncation
    /// (the decoder started inside it). It teaches the tracker and gap
    /// classifier nothing and emits nothing, whatever its length.
    #[test]
    fn a_space_before_the_first_mark_teaches_nothing() {
        let body: Vec<(bool, u32)> = vec![
            (true, 15),
            (false, 15),
            (true, 45),
            (false, 45),
            (true, 45),
            (false, 15),
            (true, 15),
            (false, 105),
            (true, 15),
            (false, 15),
            (true, 15),
            (false, 45),
            (true, 45),
            (false, 15),
            (true, 15),
            (false, 105),
        ];
        let feed = |lead: Option<u32>| {
            let mut dec = TrackDecoder::new(1, DecodeConfig::default());
            let mut events = Vec::new();
            for (mark, hops) in lead.map(|h| (false, h)).into_iter().chain(body.clone()) {
                dec.on_run(
                    Run {
                        mark,
                        start_ts: 0,
                        hops,
                    },
                    &mut events,
                );
            }
            (dec, events)
        };
        let (control, control_events) = feed(None);
        assert!(
            control.tracker.ready(),
            "fixture: the body bootstraps the tracker"
        );
        for lead in [15u32, 45, 120] {
            let (dec, events) = feed(Some(lead));
            assert_eq!(events, control_events, "lead {lead}");
            assert_eq!(
                dec.tracker.mu_dit_ms(),
                control.tracker.mu_dit_ms(),
                "lead {lead}"
            );
            assert_eq!(
                dec.tracker.mu_dah_ms(),
                control.tracker.mu_dah_ms(),
                "lead {lead}"
            );
            assert_eq!(
                dec.tracker.mu_egap_ms(),
                control.tracker.mu_egap_ms(),
                "lead {lead}"
            );
            for probe in [15.0f32, 45.0, 105.0, 300.0] {
                let ms = probe * HOP_MS as f32;
                assert_eq!(
                    dec.gaps.clone().classify(ms, dec.gap_unit_ms()),
                    control.gaps.clone().classify(ms, control.gap_unit_ms()),
                    "lead {lead}, probe {probe} hops"
                );
            }
        }
    }

    /// MAN-199: a lead-in of noise ahead of the text decodes exactly as the
    /// text alone; without the leading-space rule a 120-hop leading space
    /// at a 12-hop dit reads as a word gap.
    #[test]
    fn lead_in_noise_then_text_decodes_like_the_text_alone() {
        let text = |dec: &mut TrackDecoder, lead: usize| -> String {
            let env = rect_envelope("CQ DE W1AW", 12);
            let mut events = Vec::new();
            for i in 0..lead {
                events.extend(dec.push_lead_in_hop(0.0, 0.0, None, i as u64));
            }
            for (i, &x) in env.iter().enumerate() {
                events.extend(dec.push_hop(x, x * x, None, (lead + i) as u64));
            }
            events.extend(dec.finish());
            events
                .iter()
                .filter_map(|e| match e {
                    DecoderEvent::CharDecoded { glyph, .. } => glyph.text_char(),
                    DecoderEvent::WordBoundary { .. } => Some(' '),
                    _ => None,
                })
                .collect()
        };
        let alone = text(&mut TrackDecoder::new(1, DecodeConfig::default()), 0);
        assert_eq!(alone.trim(), "CQ DE W1AW");
        let led = text(&mut TrackDecoder::new(1, DecodeConfig::default()), 120);
        assert_eq!(led, alone);
    }

    // ---- MAN-208: deterministic scratch replay and the speed seed ----

    /// A refinement replay: a fresh `TrackDecoder` fed the same recorded
    /// envelope, optionally under a seeded speed hypothesis.
    fn replay_events(seed_wpm: Option<f32>, dit_hops: u32) -> Vec<DecoderEvent> {
        let mut decoder = TrackDecoder::new(9, DecodeConfig::default());
        if let Some(wpm) = seed_wpm {
            decoder.set_initial_wpm(wpm);
        }
        let mut events = Vec::new();
        for (i, value) in rect_envelope("CQ DE W1AW K", dit_hops)
            .into_iter()
            .enumerate()
        {
            events.extend(decoder.push_envelope(value, i as u64 * 256));
        }
        events.extend(decoder.finish());
        events
    }

    #[test]
    fn replay_of_the_same_hops_is_event_identical() {
        let a = serde_json::to_vec(&replay_events(None, 23)).unwrap();
        let b = serde_json::to_vec(&replay_events(None, 23)).unwrap();
        assert_eq!(
            a, b,
            "two fresh decoders on the same hops must agree exactly"
        );
        let seeded_a = serde_json::to_vec(&replay_events(Some(25.0), 23)).unwrap();
        let seeded_b = serde_json::to_vec(&replay_events(Some(25.0), 23)).unwrap();
        assert_eq!(seeded_a, seeded_b, "a seeded replay is deterministic too");
    }

    #[test]
    fn replayed_events_carry_the_preserved_sample_ts() {
        let hops = rect_envelope("CQ DE W1AW K", 23);
        let last_ts = (hops.len() as u64 - 1) * 256;
        let events = replay_events(None, 23);
        assert!(events
            .iter()
            .any(|e| matches!(e, DecoderEvent::WordBoundary { .. })));
        for event in &events {
            match event {
                DecoderEvent::CharDecoded { sample_ts, .. }
                | DecoderEvent::WordBoundary { sample_ts, .. } => {
                    assert_eq!(sample_ts % 256, 0, "hop-aligned RF time, got {sample_ts}");
                    assert!(
                        *sample_ts <= last_ts,
                        "replayed event at {sample_ts} beyond the preserved hops ({last_ts})"
                    );
                }
                _ => {}
            }
        }
    }

    #[test]
    fn a_seeded_wpm_changes_timing_hypotheses_deterministically() {
        // A fixture whose true speed (24 ms dits, ~50 WPM) differs from the
        // seeded 25 WPM hypothesis: the seeded replay must be stable across
        // runs and must differ from the unseeded bootstrap's reading.
        let seeded_1 = serde_json::to_vec(&replay_events(Some(25.0), 9)).unwrap();
        let seeded_2 = serde_json::to_vec(&replay_events(Some(25.0), 9)).unwrap();
        assert_eq!(seeded_1, seeded_2, "the seeded hypothesis is deterministic");
        let unseeded = serde_json::to_vec(&replay_events(None, 9)).unwrap();
        assert_ne!(
            seeded_1, unseeded,
            "a seed off the true speed must change the timing reading"
        );
    }
}
