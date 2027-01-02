//! M0 pipeline: WAV -> frequency estimate -> single channel -> decoder.
//! Grows into the PFB/track-manager engine at M2 (ARCHITECTURE §4, §10).

mod block_fill;
pub mod cancel;
pub mod check;
pub mod config_file;
pub mod ensemble;
pub use ensemble::{
    decoder_groups, EnsembleConfig, EnsembleMember, EnsembleReport, MemberReport, SpotTuning,
};
pub mod gain_setup;
pub mod input_levels;
pub mod listen;
pub use listen::{
    listen, listen_with_observers, ConditioningObserver, ListenObservers, OperatorLists,
    OperatorListsUpdate, RttyObserver, SuppressionObserver,
};
pub mod latency;
pub mod live;
pub mod multi;
pub use latency::{DecodeLatencyObserver, DecodeLatencySnapshot, DECODE_LATENCY_BUCKETS_SECONDS};
pub use live::{
    BandSample, LiveRecord, LiveStateSink, TrackSnapshot, LIVE_MAX_CANDIDATES, LIVE_TEXT_CHARS,
};
pub mod lifecycle;
pub use lifecycle::{TrackLifecycleObserver, TrackLifecycleSnapshot};
pub use multi::{
    common_rate_hz, listen_inputs, open_inputs, InputEnd, InputObservers, InputOpener, InputSpec,
    OpenedInput, OpenedInputs, SessionClock, SharedObservers, SourceClock, TrackIdSpace,
    MAX_INPUTS,
};
pub mod quality;
pub mod spectrum;
pub mod thread_priority;
pub use quality::{DecodeQualityObserver, DecodeQualitySnapshot, RAIL_RATIO_BUCKETS};
pub use spectrum::{
    spectrum_span, SpectrumFrame, SpectrumSink, SpectrumSpan, SPECTRUM_HOPS_PER_FRAME,
};
pub mod beacons;
pub mod calibrate;
pub use calibrate::{calibrate, CalibrateOptions, CalibrationReport};
pub mod doctor;
pub use doctor::{doctor, DoctorReport, Verdict, MAX_DURATION, MIN_DURATION};
/// MAN-203's input-conditioning settings, for `PipelineConfig::conditioning`.
pub use manta_dsp::condition::{ConditioningConfig, StageMode};
pub mod soak;
pub use manta_spot::observation::{LossCounts, ObservationCounts};
pub use manta_spot::reference::ReferenceLists;
pub use manta_spot::{Blocklist, NotchList, ObservationPolicy, Spot, SpotType};
pub use soak::{soak, soak_passed, SoakReport};
pub mod soak_metrics;
pub use soak_metrics::{
    soak_metrics_passed, soak_with_metrics, SoakCloseCounts, SoakMetricsReport, SoakMetricsSample,
};

pub mod dataset;
mod digital_windows;
pub mod ftx;
pub mod funnel;
pub mod learned;
pub mod refine;
#[cfg(test)]
mod static_crash_tests;
mod track;
pub use manta_dsp::crash::CRASH_MIN_LIVE_CHANNELS;
/// MAN-234: the input sample guard's limit (SPEC §1.3 step 0), for the
/// CLI's wording.
pub use manta_dsp::sample_guard::MAX_SAMPLE_MAGNITUDE;
pub use track::{crash_live_channels, ChannelLevel, CrashFilter, DetectorConfig};

pub mod cw_segments;

use anyhow::{bail, Context, Result};
use manta_decode::decoder::{events_to_text, DecodeConfig};
use manta_decode::events::DecoderEvent;
use manta_decode::timing::TimingEstimates;
use manta_input::{IqSource, ReadContinuity, WavIqSource};
use num_complex::Complex32;
use std::path::Path;
use std::sync::Arc;

/// Applies the calibration factor to every event variant that carries a
/// `freq_hz` (`TrackMeta`, `TrackPromoted`), leaving every other variant
/// untouched. Used to calibrate the public-facing event stream
/// (`DecodeReport::events`, `listen()`'s `on_event` callback) -- both
/// consumed directly by `decode --json`/`listen --json` -- WITHOUT
/// touching the copy fed to `manta_spot::Validator::ingest`, which already
/// applies its own calibration internally; applying it here too would
/// double-correct the validator's spot output (MAN-29 review round 3).
/// `TrackPromoted` calibration added in round 5 of the doctor review:
/// otherwise a promoted track's first-reported frequency is raw while
/// every later `TrackMeta`/spot for the same track is calibrated.
pub(crate) fn calibrate_freq_events(ev: &DecoderEvent, factor: f64) -> DecoderEvent {
    match ev {
        DecoderEvent::TrackMeta {
            track_id,
            sample_ts,
            snr_2500_db,
            freq_hz,
            last_char_ts,
        } => DecoderEvent::TrackMeta {
            track_id: *track_id,
            sample_ts: *sample_ts,
            snr_2500_db: *snr_2500_db,
            freq_hz: freq_hz * factor,
            last_char_ts: *last_char_ts,
        },
        DecoderEvent::TrackPromoted {
            track_id,
            sample_ts,
            freq_hz,
        } => DecoderEvent::TrackPromoted {
            track_id: *track_id,
            sample_ts: *sample_ts,
            freq_hz: freq_hz * factor,
        },
        other => other.clone(),
    }
}

/// The last `TimingUpdate` in `track_events` (one track's events): the
/// sender timing `DecodeReport::timing` reports (MAN-315).
fn last_timing(track_events: &[DecoderEvent]) -> Option<TimingEstimates> {
    track_events.iter().rev().find_map(|e| match e {
        DecoderEvent::TimingUpdate { timing, .. } => Some(timing.clone()),
        _ => None,
    })
}

/// `decode_samples`'s single-track selection: the lowest track_id among
/// events that represent real decoder output. `TrackPromoted` is a
/// detector-internal diagnostic signal (added for `manta_engine::doctor()`'s
/// NoSignal check, see docs/DECISIONS/2026-09-09-doctor-track-promoted-
/// event.md) with no decoder output of its own -- excluded here so an
/// early, low-track-id candidate that was promoted and then merged/
/// evicted/reached EOF before producing any real decoder event never gets
/// selected over a later track that actually decoded something (round-5
/// review finding). `TrackClosed` is bookkeeping, not decoder output,
/// and is excluded too (MAN-174): a merge survivor that never decoded
/// still gets its own `TrackClosed`, and must not become the reported
/// track on that alone. `None` means every event in `events` was a
/// `TrackPromoted` or `TrackClosed` (or `events` was empty, already
/// handled by the caller before this is reached).
fn primary_track_id(events: &[DecoderEvent]) -> Option<u32> {
    events
        .iter()
        .filter(|e| {
            !matches!(
                e,
                DecoderEvent::TrackPromoted { .. } | DecoderEvent::TrackClosed { .. }
            )
        })
        .map(track::event_track_id)
        .min()
}

/// M0 pipeline tunables. SPEC §5.
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// Per-source CW inclusion policy.
    pub cw_policy: cw_segments::Policy,
    /// Schedule time source.
    pub cw_clock: cw_segments::Clock,
    /// Replay UTC epoch in seconds.
    pub cw_epoch: i64,
    /// Native recording epoch fraction, in nanoseconds.
    pub cw_epoch_nanoseconds: u32,
    /// Classical decoder tunables. SPEC §5.
    pub decode: DecodeConfig,
    /// Real multi-track detector tunables. SPEC §9 `[detector]` table.
    pub detector: track::DetectorConfig,
    /// Per-source frequency-calibration correction, in ppm (config key
    /// `input.freq_correction_ppm`, SPEC-decode-core.md §1.4; 0.0 = no
    /// correction). Applied to both the top-level `DecodeReport::freq_hz`
    /// and every emitted spot's `freq_hz`, so the two never disagree.
    /// Corrects a drifted source clock/LO -- distinct from
    /// `manta-spot`'s ~10 Hz decode-accuracy figure (ARCHITECTURE §6 step
    /// 5), which is decode precision (MAN-29).
    pub freq_correction_ppm: f64,
    /// Operator Watch List (ARCHITECTURE §6, MAN-28): callsigns here
    /// bypass grammar/cty validation and the repetition gate entirely in
    /// the production validator, matching CW Skimmer's Watch List.
    pub allowlist: Vec<String>,
    /// Operator's bad-callsign blocklist (MAN-31). Empty by default -- no
    /// suppression until the operator supplies one.
    pub blocklist: Blocklist,
    /// Operator's notched-frequency list (MAN-31). Empty by default -- no
    /// suppression until the operator supplies one.
    pub notch: NotchList,
    /// Operator-supplied cty.dat, parsed once. None uses the bundled table.
    pub cty: Option<Arc<manta_spot::cty::Table>>,
    /// Operator-supplied MASTER.SCP, parsed once. None uses the bundled set.
    pub scp: Option<Arc<manta_spot::scp::Set>>,
    /// Operator-supplied callsign-pattern table. None uses the bundled list.
    pub patterns: Option<Arc<manta_spot::pattern::Table>>,
    /// Repetition thresholds by callsign-pattern rarity.
    pub validation_level: manta_spot::ValidationLevel,
    /// MAN-203: the optional input-conditioning chain every decode
    /// channelizer runs after the sample guard (SPEC §1.3 step 0a). The
    /// default turns every stage off, which is bit-identical to no chain.
    /// `check` does not use it: it reports the raw receiver.
    pub conditioning: ConditioningConfig,
    /// MAN-200: let damaged copies of one station's self-ID count toward
    /// its repetition requirement (`[spot] repetition_fusion`, default
    /// off). See `manta_spot::lattice` and
    /// docs/DECISIONS/2026-11-03-man200-repetition-evidence-fusion.md.
    pub repetition_fusion: bool,
    /// MAN-607: re-segment words that split or fuse a callsign (`[spot]
    /// resegment`, default off). See
    /// docs/DECISIONS/2026-12-16-man607-resegmentation-and-spot-yield.md.
    pub resegment: bool,
    /// MAN-755 diagnostic switch, Rust-only (no `[spot]` key): pieces split
    /// from one fused word get disjoint sample spans, MAN-614's rule.
    /// Default true; `manta decode --without split-copies` clears it. See
    /// `manta_spot::Validator::with_split_copies`.
    pub split_copies: bool,
    /// MAN-825 diagnostic switch for MAN-638's K/E trailer split and its
    /// US 1x1 admission tier, Rust-only. Default true; `manta decode
    /// --without trailer-split` clears it. See
    /// `manta_spot::Validator::with_trailer_split`.
    pub trailer_split: bool,
    /// MAN-825 diagnostic switch for MAN-640's exact-pair recovery
    /// (`resegment` only), Rust-only. Default true; `manta decode --without
    /// exact-pairs` clears it. See `manta_spot::Validator::with_exact_pairs`.
    pub exact_pairs: bool,
    /// MAN-825 diagnostic switch for MAN-644's sign-off and CQ-trailer
    /// splits (`resegment` only), Rust-only. Default true; `manta decode
    /// --without contest-splits` clears it. See
    /// `manta_spot::Validator::with_contest_splits`.
    pub contest_splits: bool,
    /// MAN-765 diagnostic switch for MAN-621's distinct-track count of
    /// unlisted station-memory confirmations, Rust-only. Default true;
    /// `manta decode --without distinct-tracks` clears it. See
    /// `manta_spot::Validator::with_distinct_tracks`.
    pub distinct_tracks: bool,
    /// MAN-609: how separate copies are counted (`[spot]
    /// repetition_count`, default strict).
    pub repetition_count: manta_spot::RepetitionCount,
    /// `[spot] station_memory_s`: confirm a self-ID from the same call's
    /// self-ID on another track nearby within this many seconds; 0 (the
    /// default) is off. See
    /// docs/DECISIONS/2026-12-16-station-memory-and-bust-suppression.md.
    pub station_memory_s: u32,
    /// `[spot] station_memory_unlisted_copies`: distinct tracks an
    /// unlisted call needs for station memory; 0 (the default) keeps it to
    /// MASTER.SCP calls.
    pub station_memory_unlisted_copies: u32,
    /// `[spot] bust_suppression`: withhold one-edit busts of a call
    /// spotted nearby (default off).
    pub bust_suppression: bool,
    /// `[spot] signoff_self_id_copies`: distinct `TU <call>` sign-off
    /// transmissions within 600 s and 100 Hz before a call spots as a CQ; 0
    /// (the default) is off. See
    /// docs/DECISIONS/2026-12-16-signoff-self-id-spots.md.
    pub signoff_self_id_copies: u32,
    /// `[spot] known_call_copies` (MAN-684): separate strong (6 dB or more)
    /// CQ/DE transmissions of a MASTER.SCP call within an hour and 100 Hz
    /// that confirm it whatever its pattern tier; 0 (the default) is off.
    /// See docs/DECISIONS/2026-12-20-man684-known-call-copies.md.
    pub known_call_copies: u32,
    /// `[spot] heard_call_copies` (MAN-618): separate bare copies of a
    /// MASTER.SCP call on one track within 600 s that publish a `heard`
    /// spot capped at permissive; 0 (the default) is off. See
    /// docs/DECISIONS/2027-01-02-man618-heard-call-spots.md.
    pub heard_call_copies: u32,
    /// `[spot] misread_hold` (MAN-673): cap a probable misread of a known
    /// active call at permissive. Off by default.
    pub misread_hold: bool,
    /// `[spot] active_calls_path` (MAN-673): the loaded active-calls
    /// snapshot, read only with `misread_hold` on.
    pub active_calls: Option<Arc<manta_spot::ActiveCalls>>,
    /// MAN-712: prefix-shaped contest names after CQ; default off.
    pub contest_names: bool,
    /// MAN-680: the `[ensemble]` table's members besides `primary` (this
    /// config's own settings) and the agreement rule. `None`, the default,
    /// is a single-config decode.
    pub ensemble: Option<Arc<EnsembleConfig>>,
}

impl PipelineConfig {
    /// The resolved country table, shared with the daemon's geography lookup.
    pub fn cty_table(&self) -> Arc<manta_spot::cty::Table> {
        self.cty
            .clone()
            .unwrap_or_else(|| Arc::new(manta_spot::cty::Table::bundled()))
    }
    /// The resolved known-callsign set.
    pub fn scp_set(&self) -> Arc<manta_spot::scp::Set> {
        self.scp
            .clone()
            .unwrap_or_else(|| Arc::new(manta_spot::scp::Set::bundled()))
    }
    /// The resolved callsign-pattern table.
    pub fn pattern_table(&self) -> Arc<manta_spot::pattern::Table> {
        self.patterns
            .clone()
            .unwrap_or_else(|| Arc::new(manta_spot::pattern::Table::bundled()))
    }
    /// Builds the validator used by every production decode path.
    pub fn validator(&self, fs: f64) -> Result<manta_spot::Validator> {
        // Keep the checked ppm constructor so callers cannot supply an
        // unchecked raw calibration factor (MAN-29).
        let mut validator =
            manta_spot::Validator::from_tables(fs, self.cty_table(), Some(self.scp_set()))
                .with_freq_correction_ppm(self.freq_correction_ppm)
                .map_err(|e| anyhow::anyhow!(e))?
                .with_blocklist(self.blocklist.clone())
                .with_notch(self.notch.clone())
                .with_patterns(self.pattern_table())
                .with_validation_level(self.validation_level)
                .with_repetition_count(self.repetition_count)
                .with_repetition_fusion(self.repetition_fusion)
                .with_resegment(self.resegment)
                .with_split_copies(self.split_copies)
                .with_trailer_split(self.trailer_split)
                .with_exact_pairs(self.exact_pairs)
                .with_contest_splits(self.contest_splits)
                .with_station_memory(self.station_memory_s)
                .with_station_memory_unlisted_copies(self.station_memory_unlisted_copies)
                .with_distinct_tracks(self.distinct_tracks)
                .with_bust_suppression(self.bust_suppression)
                .with_signoff_self_id_copies(self.signoff_self_id_copies)
                .with_known_call_copies(self.known_call_copies)
                .with_heard_call_copies(self.heard_call_copies)
                .with_misread_hold(self.misread_hold)
                .with_active_calls(self.active_calls.clone())
                .with_contest_names(self.contest_names);
        for call in &self.allowlist {
            validator.allowlist(call);
        }
        Ok(validator)
    }
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            cw_policy: cw_segments::Policy::default(),
            cw_clock: cw_segments::Clock::Samples,
            cw_epoch: 0,
            cw_epoch_nanoseconds: 0,
            decode: DecodeConfig::default(),
            detector: track::DetectorConfig::default(),
            freq_correction_ppm: 0.0,
            allowlist: Vec::new(),
            blocklist: Blocklist::default(),
            notch: NotchList::default(),
            cty: None,
            scp: None,
            patterns: None,
            validation_level: manta_spot::ValidationLevel::default(),
            conditioning: ConditioningConfig::default(),
            repetition_fusion: false,
            resegment: false,
            split_copies: true,
            trailer_split: true,
            exact_pairs: true,
            contest_splits: true,
            distinct_tracks: true,
            repetition_count: manta_spot::RepetitionCount::Strict,
            station_memory_s: 0,
            station_memory_unlisted_copies: 0,
            bust_suppression: false,
            signoff_self_id_copies: 0,
            known_call_copies: 0,
            heard_call_copies: 0,
            misread_hold: false,
            active_calls: None,
            contest_names: false,
            ensemble: None,
        }
    }
}

/// Result of decoding one signal from an IQ scene. SPEC §5.
///
/// `decode --json` prints it; its keys are camelCase (MAN-139,
/// docs/CLI-JSON.md).
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodeReport {
    /// Absolute spot frequency (center + estimated offset), full precision.
    /// SPEC §1.4: full Hz precision belongs to the JSON surface.
    /// `frequency` in JSON (MAN-139).
    #[serde(rename = "frequency")]
    pub freq_hz: f64,
    /// Most recently reported speed, if any.
    pub wpm: Option<f32>,
    /// Assembled plain text (see events_to_text).
    pub text: String,
    /// The full decoder event stream, for JSON output.
    pub events: Vec<DecoderEvent>,
    /// Validated spots (`manta-spot::Validator`, ARCHITECTURE §6), run
    /// over the full multi-track event stream above.
    pub spots: Vec<Spot>,
    /// The primary track's last `TimingUpdate` (its learned dot, dash and
    /// gap timing), or `None` when it emitted none (MAN-315).
    pub timing: Option<TimingEstimates>,
    /// MAN-314: every RTTY signal the detector marked (SPEC §2.6); empty
    /// for input without RTTY or with `rtty_filter` off.
    pub rtty: Vec<RttySignalReport>,
    /// MAN-234: input samples replaced with silence (SPEC §1.3 step 0).
    /// `badSamples` in JSON, omitted when 0.
    #[serde(skip_serializing_if = "is_zero")]
    pub bad_samples: u64,
    /// MAN-496: what the input-conditioning chain did, `inputConditioning`
    /// in JSON, omitted when every stage is off (the default), so a
    /// clean run's JSON keeps its pre-MAN-496 shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_conditioning: Option<ConditioningReport>,
    /// MAN-729: the agreement ensemble's rule and every member's own
    /// spots, `ensemble` in JSON; omitted without `[ensemble]`, so a
    /// single-config report keeps its shape byte for byte.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ensemble: Option<EnsembleReport>,
    /// MAN-755: the decoder changes this decode ran without (`manta decode
    /// --without`), each once, in the flag's declaration order (MAN-825:
    /// `turn-recheck`, `split-copies`, `trailer-split`, `prefix-gap`,
    /// `short-breaks`, `exact-pairs`, `contest-splits`, `adjacent-cap`,
    /// `turn-gap-check`, `final-element`, `distinct-tracks` (MAN-765)).
    /// `without` in JSON, omitted when empty, so a default report keeps its
    /// shape. The engine leaves it empty; the CLI fills it from the flag
    /// before printing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub without: Vec<&'static str>,
    /// MAN-645: what the learned second reader did, `learned` in JSON,
    /// omitted when learned is off (the default) or no reader ran, so a
    /// default report keeps its shape byte for byte. The engine fills the
    /// mode, the admission threshold, the totals and any collected
    /// attempts; the CLI adds the weights file's SHA-256.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub learned: Option<crate::learned::LearnedReport>,
    /// Input sample rate, for turning `rtty` sample timestamps into
    /// seconds; not serialized.
    #[serde(skip)]
    pub sample_rate_hz: f64,
}

/// `skip_serializing_if` predicate for the MAN-234 `bad_samples` report
/// fields: a clean run's JSON keeps its pre-MAN-234 shape.
pub(crate) fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// MAN-496: a conditioning stage mode as it is written in config and JSON.
fn stage_mode_str(mode: manta_dsp::condition::StageMode) -> String {
    match mode {
        manta_dsp::condition::StageMode::Off => "off",
        manta_dsp::condition::StageMode::Observe => "observe",
        manta_dsp::condition::StageMode::Apply => "apply",
    }
    .to_string()
}

/// MAN-496: what one conditioning stage did during a decode. The impulse
/// stage's half of `ConditioningReport`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImpulseConditioning {
    /// The stage's configured mode: `off`, `observe` or `apply`.
    pub mode: String,
    /// Samples judged impulsive and left unchanged (an `observe` stage, a
    /// run too long to repair, or a run in a paused block).
    pub flagged_samples: u64,
    /// Samples replaced by interpolation (`apply` only).
    pub repaired_samples: u64,
    /// Flagged runs longer than the repair limit.
    pub long_runs: u64,
    /// Samples marked uncertain because the stage held back.
    pub paused_samples: u64,
}

/// MAN-496: the DC-removal stage's half of `ConditioningReport`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DcConditioning {
    /// The stage's configured mode: `off`, `observe` or `apply`.
    pub mode: String,
    /// The stage's final DC estimate in dBFS (full scale 1.0), or nothing
    /// while the stage is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level_dbfs: Option<f64>,
    /// MAN-495: how far `level_dbfs` sits above the median channel noise
    /// floor, in dB, from doctor's own bounded floor pre-pass. Doctor-only:
    /// decode has no floor reference, so it never sets this and its JSON
    /// keeps #514's shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub over_channel_noise_db: Option<f64>,
    /// Samples the stage changed (`apply` only).
    pub corrected_samples: u64,
}

/// MAN-496: one retained span of the conditioning log, as JSON.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConditioningSpan {
    /// The stage that marked the span: `impulse` or `dc`.
    pub stage: String,
    /// What it did: `repaired`, `flagged`, `corrected` or `uncertain`.
    pub mark: String,
    /// The first marked sample's channelizer-input index.
    pub start_sample: u64,
    /// The number of samples in the span.
    pub samples: u64,
}

/// MAN-496: what the input-conditioning chain did during one decode, for
/// `decode --json`'s `inputConditioning` (docs/CLI-JSON.md). Both stage
/// objects are always present, their `mode` saying `off`; the report exists
/// at all only when a stage is not off. Counts are exact (never bounded by
/// the span rings); `spans`/`spansDropped` carry the final segment's rings.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConditioningReport {
    /// The impulse-suppression stage.
    pub impulse: ImpulseConditioning,
    /// The DC-removal stage.
    pub dc: DcConditioning,
    /// The retained span log, oldest first.
    pub spans: Vec<ConditioningSpan>,
    /// Spans dropped from full rings.
    pub spans_dropped: u64,
}

impl ConditioningReport {
    /// A report for a decode whose channelizers ran `cfg`.
    fn for_config(cfg: &ConditioningConfig) -> Self {
        ConditioningReport {
            impulse: ImpulseConditioning {
                mode: stage_mode_str(cfg.impulse),
                ..ImpulseConditioning::default()
            },
            dc: DcConditioning {
                mode: stage_mode_str(cfg.dc),
                ..DcConditioning::default()
            },
            spans: Vec::new(),
            spans_dropped: 0,
        }
    }

    /// Fold one segment's log in: counts and long runs sum across segments,
    /// the DC level is the last one seen, and the bounded span rings carry
    /// the final segment's.
    pub(crate) fn add(&mut self, log: &manta_dsp::condition::ConditioningLog) {
        use manta_dsp::condition::{Mark, Stage};
        self.impulse.flagged_samples += log.count(Stage::Impulse, Mark::Flagged);
        self.impulse.repaired_samples += log.count(Stage::Impulse, Mark::Repaired);
        self.impulse.paused_samples += log.count(Stage::Impulse, Mark::Uncertain);
        self.impulse.long_runs += log.impulse_long_runs();
        self.dc.corrected_samples += log.count(Stage::Dc, Mark::Corrected);
        self.dc.level_dbfs = log.dc_level().and_then(|l| {
            let mag = (l.re * l.re + l.im * l.im).sqrt();
            (mag > 0.0).then(|| 20.0 * mag.log10())
        });
        self.spans = log
            .spans()
            .map(|s| ConditioningSpan {
                stage: match s.stage {
                    Stage::Impulse => "impulse",
                    Stage::Dc => "dc",
                    Stage::Iq => "iq",
                }
                .to_string(),
                mark: match s.mark {
                    Mark::Repaired => "repaired",
                    Mark::Flagged => "flagged",
                    Mark::Corrected => "corrected",
                    Mark::Uncertain => "uncertain",
                }
                .to_string(),
                start_sample: s.start_sample,
                samples: s.len,
            })
            .collect();
        self.spans_dropped = log.spans_dropped();
    }
}

/// MAN-234: the suffix `decode_samples` adds to its "no signal found"
/// errors when the channelizer replaced any input samples, so an input
/// that was all bad samples says so instead of only "no signal".
fn bad_samples_suffix(n: u64) -> String {
    if n == 0 {
        return String::new();
    }
    let (noun, verb) = if n == 1 {
        ("sample", "was")
    } else {
        ("samples", "were")
    };
    format!(
        "; {n} bad input {noun} (NaN, infinite, or larger than {:e} in magnitude) {verb} \
         replaced with silence",
        MAX_SAMPLE_MAGNITUDE
    )
}

/// MAN-204: `decode_source`'s "no signal found" error, typed so a caller
/// can tell "nothing decodable" from a real failure without matching the
/// message. Its `Display` text is the exact pre-MAN-204 message:
/// `no signal found ({reason})` plus the MAN-234 bad-samples suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoSignal {
    reason: &'static str,
    suffix: String,
}

impl NoSignal {
    fn new(reason: &'static str, bad_samples: u64) -> Self {
        NoSignal {
            reason,
            suffix: bad_samples_suffix(bad_samples),
        }
    }

    /// The parenthesised reason, e.g. "no keyed CW signal in the input".
    pub fn reason(&self) -> &'static str {
        self.reason
    }
}

impl std::fmt::Display for NoSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no signal found ({}){}", self.reason, self.suffix)
    }
}

impl std::error::Error for NoSignal {}

/// MAN-314: one marked RTTY signal (SPEC §2.6), frequencies calibrated
/// like `TrackMeta::freq_hz`. `marked_sample_ts`/`cleared_sample_ts` are
/// stream sample timestamps; `cleared_sample_ts` is `None` while marked.
/// JSON keys are camelCase (MAN-139).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RttySignalReport {
    /// Bounded diagnostic text decoded after recognition. This is not a spot.
    #[serde(default)]
    pub decoded_text: String,
    /// Upper tone.
    pub mark_hz: f64,
    /// Lower tone.
    pub space_hz: f64,
    /// Nearest standard shift (170/200/425/450/850 Hz).
    pub shift_hz: f64,
    /// Measured `mark_hz - space_hz`, uncalibrated.
    pub measured_shift_hz: f64,
    pub marked_sample_ts: u64,
    pub cleared_sample_ts: Option<u64>,
    /// Detector id, stable while marked; not serialized.
    #[serde(skip)]
    pub id: u32,
}

impl RttySignalReport {
    /// `entry` with its frequencies multiplied by `calibration_factor`.
    pub(crate) fn from_entry(entry: &track::RttyLogEntry, calibration_factor: f64) -> Self {
        RttySignalReport {
            mark_hz: entry.mark_hz * calibration_factor,
            space_hz: entry.space_hz * calibration_factor,
            shift_hz: entry.shift_hz,
            measured_shift_hz: entry.measured_shift_hz,
            decoded_text: entry.decoded_text.clone(),
            marked_sample_ts: entry.marked_sample_ts,
            cleared_sample_ts: entry.cleared_sample_ts,
            id: entry.id,
        }
    }
}

/// M0 pipeline: estimate frequency, extract one channel, decode. SPEC
/// §1.3–§1.4, §3–§5.
pub fn decode_samples(
    iq: &[Complex32],
    fs: f64,
    center_freq_hz: f64,
    cfg: &PipelineConfig,
) -> Result<DecodeReport> {
    decode_source(
        &mut SliceSource {
            iq,
            fs,
            center_freq_hz,
        },
        cfg,
    )
}

/// An in-memory `IqSource` over a sample slice, for `decode_samples`.
struct SliceSource<'a> {
    iq: &'a [Complex32],
    fs: f64,
    center_freq_hz: f64,
}

impl IqSource for SliceSource<'_> {
    fn sample_rate(&self) -> f64 {
        self.fs
    }

    fn center_freq_hz(&self) -> f64 {
        self.center_freq_hz
    }

    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        let n = buf.len().min(self.iq.len());
        buf[..n].copy_from_slice(&self.iq[..n]);
        self.iq = &self.iq[n..];
        Ok(n)
    }
}

/// One gap-free stretch of an offline decode (MAN-309): its own channelizer
/// and track manager, as `listen`'s `Segment`, whose sample clock starts at
/// `base` on the source's timeline.
struct OfflineSegment {
    held: listen::HeldLosses,
    ch: manta_dsp::channelizer::Channelizer,
    tm: track::TrackManager,
    hop: u64,
    pad_hops: u64,
    pad_samples: usize,
    base: u64,
}

/// The source's passband, trusted band and analytic guard, read once and
/// applied to every offline segment (MAN-309), as `listen` applies them.
#[derive(Clone, Copy)]
struct SourceBands {
    fs: f64,
    center_freq_hz: f64,
    rf_passband_hz: (f64, f64),
    trusted_band_hz: Option<(f64, f64)>,
    guard_hz: f64,
    analytic: bool,
}

impl SourceBands {
    fn of(src: &dyn IqSource, cfg: &PipelineConfig) -> Self {
        SourceBands {
            fs: src.sample_rate(),
            center_freq_hz: src.center_freq_hz(),
            rf_passband_hz: src.rf_passband_hz(),
            trusted_band_hz: src.trusted_band_hz(),
            guard_hz: cfg.detector.guard_hz.max(src.analytic_guard_hz()),
            analytic: src.analytic_guard_hz() > 0.0,
        }
    }

    /// A fresh segment starting at `base`, numbering tracks from `next_id`.
    /// The band setters are no-ops for a plain complex source (full
    /// Nyquist, no trusted band, zero guard), so a WAV or slice decode is
    /// unchanged while `DetectorConfig::guard_hz` is 0 (the config loader
    /// rejects `[detector] guard_hz`, so only code can raise it).
    fn segment(&self, cfg: &PipelineConfig, base: u64, next_id: u32) -> Result<OfflineSegment> {
        self.segment_in(cfg, base, next_id, None)
    }

    /// [`SourceBands::segment`], numbering tracks in `space` when given
    /// (MAN-729: an ensemble's decoder group 0).
    fn segment_in(
        &self,
        cfg: &PipelineConfig,
        base: u64,
        next_id: u32,
        space: Option<multi::TrackIdSpace>,
    ) -> Result<OfflineSegment> {
        let ch = manta_dsp::channelizer::Channelizer::with_conditioning(
            self.fs,
            self.center_freq_hz,
            &cfg.conditioning,
        )
        .map_err(|e| anyhow::anyhow!(e))
        .context("channelizer")?;
        let hop = ch.hop() as u64;
        debug_assert!(
            (self.fs / hop as f64 - manta_decode::FO_HZ).abs() < 0.01,
            "channelizer hop rate {} Hz diverges from manta_decode::FO_HZ {}",
            self.fs / hop as f64,
            manta_decode::FO_HZ
        );
        let pad_samples = ch.filter_len();
        let pad_hops = (pad_samples as u64).div_ceil(hop);
        let tm = self.track_manager(cfg, ch.n_channels(), pad_hops, space, next_id);
        Ok(OfflineSegment {
            held: Default::default(),
            ch,
            tm,
            hop,
            pad_hops,
            pad_samples,
            base,
        })
    }
}

impl SourceBands {
    /// One segment's track manager over `n_channels` channels, configured
    /// as [`SourceBands::segment`] configures it. MAN-729: `space` numbers
    /// an ensemble decoder group's tracks from its own id block; `None`
    /// keeps today's numbering. Ids then resume from `next_id`.
    fn track_manager(
        &self,
        cfg: &PipelineConfig,
        n_channels: usize,
        pad_hops: u64,
        space: Option<multi::TrackIdSpace>,
        next_id: u32,
    ) -> track::TrackManager {
        let mut tm = track::TrackManager::new(
            n_channels,
            self.fs,
            self.center_freq_hz,
            cfg.detector,
            cfg.decode.clone(),
        );
        tm.set_cw_policy(cfg);
        if let Some(space) = space {
            tm.set_track_id_space(space);
        }
        tm.resume_track_ids_from(next_id);
        tm.skip_preroll_hops(pad_hops);
        tm.set_rf_passband_hz(self.rf_passband_hz.0, self.rf_passband_hz.1);
        if let Some((lo, hi)) = self.trusted_band_hz {
            tm.set_trusted_band_hz(lo, hi);
        }
        if self.guard_hz > 0.0 {
            tm.set_guard_hz(self.guard_hz);
        }
        tm.set_mirror_image_guard(self.analytic);
        // MAN-314: `DecodeReport::rtty` lists every marked signal, so the
        // streaming cap on the RTTY log does not apply to a file decode.
        tm.keep_full_rtty_history();
        tm
    }
}

/// Appends `tm`'s marked RTTY signals to `rtty` (MAN-309): each segment's
/// detector numbers its signals from 1, so a later segment's ids continue
/// after the largest already reported. One segment's ids are unchanged.
/// At a discontinuity, active marks clear where the segment's samples end.
fn append_rtty(
    rtty: &mut Vec<RttySignalReport>,
    tm: &track::TrackManager,
    calibration_factor: f64,
    gap_end: Option<u64>,
) {
    let base = rtty.iter().map(|r| r.id).max().unwrap_or(0);
    rtty.extend(tm.rtty_signals().iter().map(|e| {
        let mut row = RttySignalReport::from_entry(e, calibration_factor);
        row.id += base;
        row.cleared_sample_ts = row.cleared_sample_ts.or(gap_end);
        row
    }));
}

/// `decode_samples` over a source (MAN-119): reads `src` to EOF in
/// `CHUNK_SAMPLES` chunks of the zero-padded stream and holds no copy of the
/// input, so memory does not grow with the recording. Its output is identical
/// to `decode_samples` over the same samples, whatever sizes `src`'s reads
/// return. SPEC §1.3–§1.4, §3–§5.
///
/// MAN-309: a discontinuity the source reports (`take_discontinuity`, as a
/// replayed IQ recording's gaps) closes the current segment as `listen`
/// does -- `finish_for_discontinuity`, not an end of signal -- and starts a
/// fresh channelizer and track manager whose clock is advanced past the
/// missing samples and whose track ids continue. Missing samples are never
/// synthesized; the validator spans every segment. A gap-free source
/// decodes exactly as before.
pub fn decode_source(src: &mut dyn IqSource, cfg: &PipelineConfig) -> Result<DecodeReport> {
    decode_source_observed(src, cfg, ObservationPolicy::summary()).map(|(report, _)| report)
}

/// MAN-207: what an offline decode's observation record kept.
#[derive(Debug, Clone, Default)]
pub struct ObservedRun {
    /// Every record appended during the decode, in `seq` order.
    pub records: Vec<manta_spot::Observation>,
    pub counts: ObservationCounts,
    pub losses: LossCounts,
}

/// MAN-207: `decode_source`, with the validator keeping observation
/// records at `policy`. The report is identical to `decode_source`'s.
/// Each MAN-309 segment after the first starts a new observation epoch.
pub fn decode_source_observed(
    src: &mut dyn IqSource,
    cfg: &PipelineConfig,
    policy: ObservationPolicy,
) -> Result<(DecodeReport, ObservedRun)> {
    // Validated up front so a bad config value (NaN, infinite, or ppm so
    // negative it flips the factor negative/zero) fails fast rather than
    // after the channelizer/decoder work below (MAN-29).
    let calibration_factor = manta_spot::calibration_factor_from_ppm(cfg.freq_correction_ppm)
        .map_err(|e| anyhow::anyhow!(e))?;
    // MAN-729: an `[ensemble]` decodes through its own loop; without one
    // the code below runs exactly as before.
    if cfg.ensemble.is_some() {
        return decode_source_ensemble(src, cfg, policy, calibration_factor);
    }

    let bands = SourceBands::of(src, cfg);
    let fs = bands.fs;
    let center_freq_hz = bands.center_freq_hz;
    let mut seg = bands.segment(cfg, 0, 1)?;
    // MAN-645 (D10): this is the one path that collects attempt
    // records; each later segment's manager is switched on below at
    // its own gap handling.
    seg.tm.set_learned_collect(true);
    // MAN-208: the validator consumes each batch as it is produced, as
    // `listen`'s `emit` does, so the refinement scheduler can run after
    // every batch while the batch's tracks still hold their retained
    // decoder inputs. The validator sees the same events in the same
    // order as a whole-file pass would; with `[decode.refine] enabled =
    // false` the output is unchanged.
    let mut validator = cfg.validator(fs)?.with_observations(policy);
    let mut spots = Vec::new();
    let mut records = Vec::new();
    // MAN-645 (D10): attempts are collected only here, by the offline
    // decode the report belongs to; live and ensemble paths keep only
    // the fixed-size totals.
    let mut learned: Option<crate::learned::LearnedRun> = None;
    let mut validate = |batch: &[DecoderEvent],
                        tm: &mut track::TrackManager,
                        validator: &mut manta_spot::Validator| {
        for ev in batch {
            spots.extend(validator.ingest(ev));
            if validator.observations().keeps_records() {
                records.extend(validator.observations_mut().take_appended());
            }
        }
        spots.extend(tm.refine_step(validator));
        if validator.observations().keeps_records() {
            records.extend(validator.observations_mut().take_appended());
        }
        // Folded per batch, so a gapped recording reports one object
        // covering every segment.
        if let Some(run) = tm.take_learned_run() {
            match &mut learned {
                Some(acc) => acc.merge(run),
                None => learned = Some(run),
            }
        }
    };
    // Feed the channelizer/track-manager in bounded chunks rather than one
    // `ch.process(&whole_input)` + one `tm.process_hops(...)` call over the
    // whole file. `Channelizer::process` is chunk-size-invariant (proved by
    // `channelizer_chunking_determinism.rs`/`chunking_determinism.rs`), so
    // this doesn't change any hop's numeric output -- but `TrackManager`'s
    // SPEC §2.4 GC/silent-timer reset (`Lifecycle::note_char_decoded`) only
    // runs *after* `process_hops`'s `drain_pool()` call, once per call, for
    // whatever `CharDecoded` events that call's batch produced. Every hop in
    // between is driven by `step_hop` with `char_emitted = false` (the pool
    // hasn't run yet -- see `step_hop`'s doc), so a single whole-file
    // `process_hops` call lets `silent_count` climb unchecked for the
    // *entire* file before the one and only GC-timer reset ever happens;
    // any file longer than `gc_hops` (30 s default) force-closes its own
    // track partway through as `CloseReason::Silent`, even though the
    // signal never stopped -- discovered via a 120 s golden-vector decode
    // silently truncating to ~30 s of text. Chunking keeps `process_hops`
    // (and so `note_char_decoded`) running frequently enough that a
    // continuously-decoding track's GC timer never falsely expires. The
    // chunks are those of each segment's zero-padded stream, whatever sizes
    // `src`'s reads return (MAN-119).
    const CHUNK_SAMPLES: usize = 4096;
    let mut events = Vec::new();
    let mut rtty: Vec<RttySignalReport> = Vec::new();
    let mut bad_samples = 0u64;
    // MAN-496: the conditioning report exists only when a stage is on; each
    // segment's log folds in as it closes, like `bad_samples`.
    let mut input_conditioning = (cfg.conditioning.impulse != manta_dsp::condition::StageMode::Off
        || cfg.conditioning.dc != manta_dsp::condition::StageMode::Off)
        .then(|| ConditioningReport::for_config(&cfg.conditioning));
    let mut note_conditioning = |seg: &OfflineSegment| {
        if let (Some(report), Some(log)) = (input_conditioning.as_mut(), seg.ch.conditioning()) {
            report.add(log);
        }
    };
    let mut any_hops = false;
    // MAN-527: the channelizer recycles these hop buffers on every call.
    let mut hops = Vec::new();
    let mut chunk = vec![Complex32::new(0.0, 0.0); CHUNK_SAMPLES];
    // Samples read after a gap, held for the next segment while the
    // previous one processes its partial chunk (MAN-309).
    let mut carry: Vec<Complex32> = Vec::new();
    let mut carry_at = 0usize;
    let (mut pad_left, mut nonzero, mut eof) = (seg.pad_samples, false, false);
    let mut consumed = 0u64;
    loop {
        // The segment's zero pre-roll first, then held samples, then the
        // source's.
        let mut filled = pad_left.min(CHUNK_SAMPLES);
        chunk[..filled].fill(Complex32::new(0.0, 0.0));
        pad_left -= filled;
        let held = (carry.len() - carry_at).min(CHUNK_SAMPLES - filled);
        chunk[filled..filled + held].copy_from_slice(&carry[carry_at..carry_at + held]);
        carry_at += held;
        filled += held;
        consumed += held as u64;
        if carry_at == carry.len() {
            carry.clear();
            carry_at = 0;
        }
        let mut gap = None;
        while !eof && filled < CHUNK_SAMPLES && carry.is_empty() {
            let n = src.read(&mut chunk[filled..])?;
            if n == 0 {
                // MAN-201: a stall is not an end of stream.
                if src.take_stalled() {
                    continue;
                }
                eof = true;
                break;
            }
            nonzero |= chunk[filled..filled + n]
                .iter()
                .any(|s| s.re != 0.0 || s.im != 0.0);
            let cont = ReadContinuity::take(src);
            // Scheduled source clocks include spliced losses just as the live
            // front end does. Preserve the legacy unscheduled decode path.
            if cfg.cw_policy.scheduled() {
                if let Some(k) = cont.missing_samples {
                    seg.base = seg
                        .base
                        .checked_add(k)
                        .context("input loss overflows sample clock")?;
                    seg.held
                        .record(consumed, k, consumed, seg.ch.filter_len() as u64);
                }
            }
            if let Some(missing) = cont.discontinuity {
                // These samples follow the outage: they open the next
                // segment, after this one's partial chunk.
                carry.extend_from_slice(&chunk[filled..filled + n]);
                gap = Some(missing);
                break;
            }
            if cont.unknown_gap {
                // MAN-202: an unknown-length loss before data sample
                // `consumed` of this segment; see `listen`'s main loop.
                seg.tm
                    .note_input_gap(track::first_hop_after_gap(consumed, seg.hop));
            }
            filled += n;
            consumed += n as u64;
        }
        if filled > 0 {
            seg.ch.process_into(&chunk[..filled], &mut hops);
            any_hops |= !hops.is_empty();
            let (base, pad_hops, hop) = (seg.base, seg.pad_hops, seg.hop);
            let batch = seg
                .tm
                .process_hops(&hops, |m| seg.held.hop_ts(base, pad_hops, hop, m));
            validate(&batch, &mut seg.tm, &mut validator);
            events.extend(batch);
        }
        let Some(missing) = gap else {
            if eof || filled == 0 {
                break;
            }
            continue;
        };
        // Not `finish()`: an outage is not an end of signal (MAN-73).
        let end = seg
            .base
            .checked_add(consumed)
            .context("input discontinuity overflows the sample clock")?;
        let batch = seg.tm.finish_for_discontinuity();
        validate(&batch, &mut seg.tm, &mut validator);
        events.extend(batch);
        append_rtty(&mut rtty, &seg.tm, calibration_factor, Some(end));
        bad_samples += seg.ch.bad_samples();
        note_conditioning(&seg);
        let base = end
            .checked_add(missing)
            .context("input discontinuity overflows the sample clock")?;
        seg = bands.segment(cfg, base, seg.tm.next_track_id())?;
        seg.tm.set_learned_collect(true);
        // MAN-207: each later segment starts a new observation epoch.
        validator.observations_mut().note_discontinuity();
        pad_left = seg.pad_samples;
        consumed = 0;
    }
    // MAN-258: a stream that ended during an outage is not an end of signal.
    // MAN-202: nor one that ended with an unknown gap pending (both taken).
    let terminal_gap = src.take_discontinuity().is_some() | src.take_unknown_gap();
    if !nonzero {
        bail!("input is digital silence");
    }
    bad_samples += seg.ch.bad_samples();
    note_conditioning(&seg);
    if !any_hops {
        return Err(
            NoSignal::new("input shorter than one filter length or empty", bad_samples).into(),
        );
    }
    let end = seg
        .base
        .checked_add(consumed)
        .context("input sample clock overflows")?;
    let batch = if terminal_gap {
        seg.tm.finish_for_discontinuity()
    } else {
        seg.tm.finish()
    };
    validate(&batch, &mut seg.tm, &mut validator);
    events.extend(batch);
    append_rtty(
        &mut rtty,
        &seg.tm,
        calibration_factor,
        terminal_gap.then_some(end),
    );

    // MAN-314: a marked RTTY signal is a finding on its own, so input with
    // RTTY but no CW decoder output still returns a report (empty CW
    // fields, `rtty` filled) instead of "no signal found". MAN-313: hops
    // were produced, so the input was long enough; with `non_cw_filter` on
    // an input of only speech, data or swept carriers lands here.
    if events.is_empty() && rtty.is_empty() {
        return Err(NoSignal::new("no keyed CW signal in the input", bad_samples).into());
    }
    let min_track_id = primary_track_id(&events);
    if min_track_id.is_none() && rtty.is_empty() {
        return Err(NoSignal::new(
            "only detector promotion events, no decoder output",
            bad_samples,
        )
        .into());
    }
    let this_track: Vec<DecoderEvent> = events
        .iter()
        .filter(|e| Some(track::event_track_id(e)) == min_track_id)
        .cloned()
        .collect();
    let freq_hz = this_track
        .iter()
        .rev()
        .find_map(|e| match e {
            DecoderEvent::TrackMeta { freq_hz, .. } => Some(*freq_hz),
            _ => None,
        })
        .unwrap_or(center_freq_hz)
        * calibration_factor;
    let wpm = this_track.iter().rev().find_map(|e| match e {
        DecoderEvent::SpeedUpdate { wpm, .. } => Some(*wpm),
        _ => None,
    });
    let text = events_to_text(&this_track);
    let timing = last_timing(&this_track);
    let observed = ObservedRun {
        records,
        counts: validator.observation_counts(),
        losses: validator.observations().losses(),
    };
    // Mutated in place, after the validator above has already ingested the
    // raw values (validator.ingest() applied its own correction to its
    // internal spot output, so this must not run before that loop) --
    // collecting into a second `Vec` here would clone every event while
    // Rust keeps the original alive until this function returns, doubling
    // peak memory on a long/dense offline decode for no reason (MAN-29
    // review round 4).
    for ev in events.iter_mut() {
        match ev {
            DecoderEvent::TrackMeta { freq_hz, .. }
            | DecoderEvent::TrackPromoted { freq_hz, .. } => {
                *freq_hz *= calibration_factor;
            }
            _ => {}
        }
    }
    // MAN-645: the `learned` object exists exactly when a pass ran
    // (`observe` or `apply` with a reader); `off` (the default) keeps the
    // report's shape byte for byte.
    let learned = learned.map(|run| {
        crate::learned::LearnedReport::from_run(
            cfg.decode.refine.learned.key(),
            cfg.decode.refine.learned_admit_below,
            run,
        )
    });
    let report = DecodeReport {
        freq_hz,
        wpm,
        text,
        events,
        spots,
        timing,
        rtty,
        bad_samples,
        input_conditioning,
        ensemble: None,
        without: Vec::new(),
        learned,
        sample_rate_hz: fs,
    };
    Ok((report, observed))
}

/// MAN-729 (plan P7): whether an ensemble decode found a signal. It finds
/// none only when no decoder group produced decoder output and the
/// detector marked no RTTY; a group other than `primary`'s may decode what
/// `primary`'s detector settings miss.
fn ensemble_signal_found(groups_have_events: &[bool], rtty_empty: bool) -> bool {
    groups_have_events.iter().any(|&g| g) || !rtty_empty
}

/// MAN-729: one ensemble member's own validator and refinement state in an
/// offline decode.
struct OfflineMember {
    group: usize,
    /// Whether this member is its group's first, which refines through
    /// the group's track manager's own scheduler.
    first_of_group: bool,
    validator: manta_spot::Validator,
    /// Every other member of a group refines through its own scheduler
    /// on the group's retention (plan P1); rebuilt with each segment.
    scheduler: Option<refine::RefineScheduler>,
    decode_cfg: manta_decode::decoder::DecodeConfig,
    spots: Vec<Spot>,
}

/// MAN-729: `decode_source_observed` for a config carrying `[ensemble]`.
///
/// One channelizer feeds one track manager per decoder group
/// ([`decoder_groups`]); each group's manager is configured from its first
/// member's settings and numbers its tracks from the group's id block
/// (`TrackIdSpace::for_group(0, 1, g)`). Each member has its own validator
/// fed its group's events, and refines on its group's retention (plan P1).
/// After every batch each member's new spots are offered, in member order,
/// to one `Agreement`, whose output is the report's `spots`. Events, text,
/// timing and RTTY come from `primary`'s group, so they equal a
/// single-config decode of the main config; observation records come from
/// `primary`'s validator only.
fn decode_source_ensemble(
    src: &mut dyn IqSource,
    cfg: &PipelineConfig,
    policy: ObservationPolicy,
    calibration_factor: f64,
) -> Result<(DecodeReport, ObservedRun)> {
    let ensemble = cfg
        .ensemble
        .as_ref()
        .context("decode_source_ensemble needs an [ensemble]")?;
    // The config loader refuses these first; a library caller gets an
    // error here rather than `Agreement::new`'s panic.
    let member_count = cfg.member_count();
    if member_count > manta_spot::ensemble::MAX_MEMBERS {
        bail!(
            "[ensemble] allows at most {} members besides the main config (found {})",
            manta_spot::ensemble::MAX_MEMBERS - 1,
            member_count - 1
        );
    }
    if ensemble.agree < 1 || ensemble.agree > member_count {
        bail!(
            "[ensemble] agree = {} must be between 1 and {member_count}",
            ensemble.agree
        );
    }
    if !(ensemble.freq_hz.is_finite() && ensemble.freq_hz > 0.0) {
        bail!("[ensemble] freq_hz must be a finite number above 0");
    }
    let bands = SourceBands::of(src, cfg);
    let fs = bands.fs;
    let center_freq_hz = bands.center_freq_hz;
    let groups = decoder_groups(cfg);
    let n_groups = groups.iter().copied().max().unwrap_or(0) + 1;
    let member_cfgs: Vec<PipelineConfig> =
        (0..groups.len()).map(|k| cfg.member_config(k)).collect();
    // Each group's track manager follows its first member's settings.
    let group_cfg: Vec<&PipelineConfig> = (0..n_groups)
        .map(|g| {
            let k = groups.iter().position(|&m| m == g).unwrap_or(0);
            &member_cfgs[k]
        })
        .collect();
    let space = |g: usize| multi::TrackIdSpace::for_group(0, 1, g);
    // Group 0 is the segment's own manager; groups 1 and up ride along on
    // its channelizer.
    let build = |base: u64, next: &[u32]| -> Result<(OfflineSegment, Vec<track::TrackManager>)> {
        let seg = bands.segment_in(group_cfg[0], base, next[0], Some(space(0)))?;
        let extra = (1..n_groups)
            .map(|g| {
                bands.track_manager(
                    group_cfg[g],
                    seg.ch.n_channels(),
                    seg.pad_hops,
                    Some(space(g)),
                    next[g],
                )
            })
            .collect();
        Ok((seg, extra))
    };
    let firsts: Vec<u32> = (0..n_groups).map(|g| space(g).first).collect();
    let (mut seg, mut extra) = build(0, &firsts)?;
    let mut members = Vec::with_capacity(groups.len());
    for (k, &g) in groups.iter().enumerate() {
        let mut validator = member_cfgs[k].validator(fs)?;
        if k == 0 {
            validator = validator.with_observations(policy);
        }
        let first_of_group = groups.iter().position(|&m| m == g) == Some(k);
        let decode_cfg = member_cfgs[k].decode.clone();
        members.push(OfflineMember {
            group: g,
            first_of_group,
            validator,
            scheduler: (!first_of_group).then(|| refine::RefineScheduler::new(&decode_cfg, fs)),
            decode_cfg,
            spots: Vec::new(),
        });
    }
    let mut agreement = manta_spot::ensemble::Agreement::new(
        manta_spot::ensemble::AgreementConfig {
            members: groups.len(),
            agree: ensemble.agree,
            freq_hz: ensemble.freq_hz,
            window_s: ensemble.window_s,
        },
        fs,
    );
    let mut spots = Vec::new();
    let mut records = Vec::new();
    let mut group_output = vec![false; n_groups];
    // One batch per group, then every member in member order: ingest its
    // group's batch, refine, then offer its new spots to the agreement.
    let mut validate = |batches: &[&[DecoderEvent]],
                        seg_tm: &mut track::TrackManager,
                        extra: &mut [track::TrackManager],
                        members: &mut [OfflineMember]| {
        for (g, batch) in batches.iter().enumerate() {
            group_output[g] |= primary_track_id(batch).is_some();
        }
        let mut fresh: Vec<Vec<Spot>> = Vec::with_capacity(members.len());
        for m in members.iter_mut() {
            let mut new = Vec::new();
            let keep = m.validator.observations().keeps_records();
            for ev in batches[m.group] {
                new.extend(m.validator.ingest(ev));
                if keep {
                    records.extend(m.validator.observations_mut().take_appended());
                }
            }
            let tm: &mut track::TrackManager = if m.group == 0 {
                &mut *seg_tm
            } else {
                &mut extra[m.group - 1]
            };
            if m.first_of_group {
                new.extend(tm.refine_step(&mut m.validator));
            } else if let Some(scheduler) = m.scheduler.as_mut() {
                new.extend(tm.refine_step_with(scheduler, &mut m.validator));
            }
            if keep {
                records.extend(m.validator.observations_mut().take_appended());
            }
            fresh.push(new);
        }
        for (k, new) in fresh.into_iter().enumerate() {
            for spot in new {
                members[k].spots.push(spot.clone());
                if let Some(out) = agreement.offer(k, spot, 0) {
                    spots.push(out);
                }
            }
        }
    };
    // As `decode_source_observed`: see its comment on chunking.
    const CHUNK_SAMPLES: usize = 4096;
    let mut events = Vec::new();
    let mut rtty: Vec<RttySignalReport> = Vec::new();
    let mut bad_samples = 0u64;
    let mut input_conditioning = (cfg.conditioning.impulse != manta_dsp::condition::StageMode::Off
        || cfg.conditioning.dc != manta_dsp::condition::StageMode::Off)
        .then(|| ConditioningReport::for_config(&cfg.conditioning));
    let mut note_conditioning = |seg: &OfflineSegment| {
        if let (Some(report), Some(log)) = (input_conditioning.as_mut(), seg.ch.conditioning()) {
            report.add(log);
        }
    };
    let mut any_hops = false;
    let mut hops = Vec::new();
    let mut chunk = vec![Complex32::new(0.0, 0.0); CHUNK_SAMPLES];
    let mut carry: Vec<Complex32> = Vec::new();
    let mut carry_at = 0usize;
    let (mut pad_left, mut nonzero, mut eof) = (seg.pad_samples, false, false);
    let mut consumed = 0u64;
    loop {
        let mut filled = pad_left.min(CHUNK_SAMPLES);
        chunk[..filled].fill(Complex32::new(0.0, 0.0));
        pad_left -= filled;
        let held = (carry.len() - carry_at).min(CHUNK_SAMPLES - filled);
        chunk[filled..filled + held].copy_from_slice(&carry[carry_at..carry_at + held]);
        carry_at += held;
        filled += held;
        consumed += held as u64;
        if carry_at == carry.len() {
            carry.clear();
            carry_at = 0;
        }
        let mut gap = None;
        while !eof && filled < CHUNK_SAMPLES && carry.is_empty() {
            let n = src.read(&mut chunk[filled..])?;
            if n == 0 {
                if src.take_stalled() {
                    continue;
                }
                eof = true;
                break;
            }
            nonzero |= chunk[filled..filled + n]
                .iter()
                .any(|s| s.re != 0.0 || s.im != 0.0);
            let cont = ReadContinuity::take(src);
            if cfg.cw_policy.scheduled() {
                if let Some(k) = cont.missing_samples {
                    seg.base = seg
                        .base
                        .checked_add(k)
                        .context("input loss overflows sample clock")?;
                    seg.held
                        .record(consumed, k, consumed, seg.ch.filter_len() as u64);
                }
            }
            if let Some(missing) = cont.discontinuity {
                carry.extend_from_slice(&chunk[filled..filled + n]);
                gap = Some(missing);
                break;
            }
            if cont.unknown_gap {
                let at = track::first_hop_after_gap(consumed, seg.hop);
                seg.tm.note_input_gap(at);
                for tm in extra.iter_mut() {
                    tm.note_input_gap(at);
                }
            }
            filled += n;
            consumed += n as u64;
        }
        if filled > 0 {
            seg.ch.process_into(&chunk[..filled], &mut hops);
            any_hops |= !hops.is_empty();
            let (base, pad_hops, hop) = (seg.base, seg.pad_hops, seg.hop);
            let held = &seg.held;
            let batch = seg
                .tm
                .process_hops(&hops, |m| held.hop_ts(base, pad_hops, hop, m));
            let others: Vec<Vec<DecoderEvent>> = extra
                .iter_mut()
                .map(|tm| tm.process_hops(&hops, |m| held.hop_ts(base, pad_hops, hop, m)))
                .collect();
            let batches: Vec<&[DecoderEvent]> = std::iter::once(batch.as_slice())
                .chain(others.iter().map(Vec::as_slice))
                .collect();
            validate(&batches, &mut seg.tm, &mut extra, &mut members);
            events.extend(batch);
        }
        let Some(missing) = gap else {
            if eof || filled == 0 {
                break;
            }
            continue;
        };
        let end = seg
            .base
            .checked_add(consumed)
            .context("input discontinuity overflows the sample clock")?;
        let batch = seg.tm.finish_for_discontinuity();
        let others: Vec<Vec<DecoderEvent>> = extra
            .iter_mut()
            .map(|tm| tm.finish_for_discontinuity())
            .collect();
        let batches: Vec<&[DecoderEvent]> = std::iter::once(batch.as_slice())
            .chain(others.iter().map(Vec::as_slice))
            .collect();
        validate(&batches, &mut seg.tm, &mut extra, &mut members);
        events.extend(batch);
        append_rtty(&mut rtty, &seg.tm, calibration_factor, Some(end));
        bad_samples += seg.ch.bad_samples();
        note_conditioning(&seg);
        let base = end
            .checked_add(missing)
            .context("input discontinuity overflows the sample clock")?;
        let next: Vec<u32> = std::iter::once(seg.tm.next_track_id())
            .chain(extra.iter().map(|tm| tm.next_track_id()))
            .collect();
        (seg, extra) = build(base, &next)?;
        // A fresh segment's managers start fresh schedulers, so each
        // member's does too, as a single-config decode's would.
        for m in members.iter_mut() {
            if let Some(s) = m.scheduler.as_mut() {
                *s = refine::RefineScheduler::new(&m.decode_cfg, fs);
            }
        }
        members[0].validator.observations_mut().note_discontinuity();
        pad_left = seg.pad_samples;
        consumed = 0;
    }
    let terminal_gap = src.take_discontinuity().is_some() | src.take_unknown_gap();
    if !nonzero {
        bail!("input is digital silence");
    }
    bad_samples += seg.ch.bad_samples();
    note_conditioning(&seg);
    if !any_hops {
        return Err(
            NoSignal::new("input shorter than one filter length or empty", bad_samples).into(),
        );
    }
    let end = seg
        .base
        .checked_add(consumed)
        .context("input sample clock overflows")?;
    let finish = |tm: &mut track::TrackManager| {
        if terminal_gap {
            tm.finish_for_discontinuity()
        } else {
            tm.finish()
        }
    };
    let batch = finish(&mut seg.tm);
    let others: Vec<Vec<DecoderEvent>> = extra.iter_mut().map(finish).collect();
    let batches: Vec<&[DecoderEvent]> = std::iter::once(batch.as_slice())
        .chain(others.iter().map(Vec::as_slice))
        .collect();
    validate(&batches, &mut seg.tm, &mut extra, &mut members);
    events.extend(batch);
    append_rtty(
        &mut rtty,
        &seg.tm,
        calibration_factor,
        terminal_gap.then_some(end),
    );

    if !ensemble_signal_found(&group_output, rtty.is_empty()) {
        return Err(NoSignal::new("no keyed CW signal in the input", bad_samples).into());
    }
    // P7: without a primary track the report keeps the centre frequency,
    // no speed, no text and no timing, with every spot present.
    let min_track_id = primary_track_id(&events);
    let this_track: Vec<DecoderEvent> = events
        .iter()
        .filter(|e| min_track_id.is_some() && Some(track::event_track_id(e)) == min_track_id)
        .cloned()
        .collect();
    let freq_hz = this_track
        .iter()
        .rev()
        .find_map(|e| match e {
            DecoderEvent::TrackMeta { freq_hz, .. } => Some(*freq_hz),
            _ => None,
        })
        .unwrap_or(center_freq_hz)
        * calibration_factor;
    let wpm = this_track.iter().rev().find_map(|e| match e {
        DecoderEvent::SpeedUpdate { wpm, .. } => Some(*wpm),
        _ => None,
    });
    let text = events_to_text(&this_track);
    let timing = last_timing(&this_track);
    let observed = ObservedRun {
        records,
        counts: members[0].validator.observation_counts(),
        losses: members[0].validator.observations().losses(),
    };
    for ev in events.iter_mut() {
        match ev {
            DecoderEvent::TrackMeta { freq_hz, .. }
            | DecoderEvent::TrackPromoted { freq_hz, .. } => {
                *freq_hz *= calibration_factor;
            }
            _ => {}
        }
    }
    let report_members = members
        .into_iter()
        .enumerate()
        .map(|(k, m)| MemberReport {
            name: cfg.member_name(k).to_string(),
            decoder_group: m.group,
            spots: m.spots,
        })
        .collect();
    let report = DecodeReport {
        freq_hz,
        wpm,
        text,
        events,
        spots,
        timing,
        rtty,
        bad_samples,
        input_conditioning,
        ensemble: Some(EnsembleReport {
            agree: ensemble.agree,
            freq_hz: ensemble.freq_hz,
            window_s: ensemble.window_s,
            members: report_members,
        }),
        without: Vec::new(),
        learned: None,
        sample_rate_hz: fs,
    };
    Ok((report, observed))
}

/// decode_samples, sourced from a WAV file via manta-input. ARCHITECTURE
/// §3; SPEC §3–§5. `center_freq_hz` overrides the sidecar's centre
/// frequency, and the sidecar is then not read (MAN-131, `decode
/// --center-freq-hz`); `None` keeps the sidecar's value, `0.0` without one.
pub fn decode_wav(
    path: &Path,
    center_freq_hz: Option<f64>,
    cfg: &PipelineConfig,
) -> Result<DecodeReport> {
    decode_wav_observed(path, center_freq_hz, cfg, ObservationPolicy::summary())
        .map(|(report, _)| report)
}

/// MAN-207: `decode_wav`, with observation records at `policy` (see
/// `decode_source_observed`).
pub fn decode_wav_observed(
    path: &Path,
    center_freq_hz: Option<f64>,
    cfg: &PipelineConfig,
    policy: ObservationPolicy,
) -> Result<(DecodeReport, ObservedRun)> {
    let mut src = match center_freq_hz {
        Some(hz) => WavIqSource::open_with_center_freq_hz(path, hz)?,
        None => WavIqSource::open(path)?,
    };
    decode_source_observed(&mut src, cfg, policy)
}

/// A JSON object's top-level keys in document order (the workspace's
/// `serde_json` has no `preserve_order`, so `Map` sorts them).
#[cfg(test)]
pub(crate) fn json_keys_in_order(json: &str) -> Vec<String> {
    struct Keys(Vec<String>);
    impl<'de> serde::Deserialize<'de> for Keys {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = Keys;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a JSON object")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Keys, A::Error> {
                    let mut keys = Vec::new();
                    while let Some((k, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                        keys.push(k);
                    }
                    Ok(Keys(keys))
                }
            }
            d.deserialize_map(V)
        }
    }
    serde_json::from_str::<Keys>(json).unwrap().0
}

pub use track::CloseCounts;

#[cfg(test)]
mod tests {
    use super::*;

    /// MAN-825 AC1: every `--without` switch is on by default, so a decode
    /// without the flag is unchanged.
    #[test]
    fn pipeline_without_switches_are_on_by_default() {
        let cfg = PipelineConfig::default();
        assert!(cfg.split_copies);
        assert!(cfg.trailer_split);
        assert!(cfg.exact_pairs);
        assert!(cfg.contest_splits);
        assert!(cfg.distinct_tracks);
        assert!(cfg.decode.turn_recheck);
        assert!(cfg.decode.restore_final_element);
        assert!(cfg.decode.prefix_gap);
        assert!(cfg.decode.short_breaks);
        assert!(cfg.decode.turn_gap_check);
        assert!(cfg.decode.adjacent_cap);
    }

    /// MAN-765 AC6: `PipelineConfig.distinct_tracks` reaches the validator
    /// production decodes use. `DE K9QZX K` on track 1 at 0 s and 180 s,
    /// then on track 2 (+40 Hz) at 300 s; `K9QZX` is not on the bundled
    /// MASTER.SCP, so only the unlisted station-memory arm can spot it.
    #[test]
    fn pipeline_distinct_tracks_reaches_the_validator() {
        use manta_decode::tree::Glyph;
        const FS: f64 = 96_000.0;
        let spots = |distinct_tracks: bool| -> Vec<Spot> {
            let mut v = PipelineConfig {
                station_memory_s: 600,
                station_memory_unlisted_copies: 3,
                distinct_tracks,
                ..Default::default()
            }
            .validator(FS)
            .unwrap();
            let mut spots = Vec::new();
            for (track, freq, at_s) in [
                (1u32, 14_054_500.0, 0u64),
                (1, 14_054_500.0, 180),
                (2, 14_054_540.0, 300),
            ] {
                let start = at_s * FS as u64;
                v.ingest(&DecoderEvent::TrackMeta {
                    track_id: track,
                    sample_ts: start,
                    snr_2500_db: 20.0,
                    freq_hz: freq,
                    last_char_ts: start,
                });
                let mut ts = start + 1;
                for word in ["DE", "K9QZX", "K"] {
                    for c in word.chars() {
                        spots.extend(v.ingest(&DecoderEvent::char_decoded(
                            track,
                            ts,
                            Glyph::Char(c),
                            0.95,
                        )));
                        ts += 100;
                    }
                    spots.extend(v.ingest(&DecoderEvent::word_boundary(track, ts)));
                    ts += 100;
                }
            }
            spots
        };
        assert!(spots(true).is_empty(), "the default withholds it");
        let off = spots(false);
        assert_eq!(off.len(), 1, "{off:?}");
        assert_eq!(off[0].callsign, "K9QZX");
        assert_eq!(off[0].track_id, 2);
    }

    #[test]
    fn pipeline_config_passes_repetition_fusion_to_the_validator() {
        let off = PipelineConfig::default().validator(96_000.0).unwrap();
        assert!(off.lattice_counts().is_none());
        let on = PipelineConfig {
            repetition_fusion: true,
            ..Default::default()
        }
        .validator(96_000.0)
        .unwrap();
        assert!(on.lattice_counts().is_some());
    }
    /// The QQ9ZZZ fixture `cli.rs`'s allowlist test uses: V1, 30 s, an
    /// unallocated-prefix call.
    fn qq9zzz_spec() -> manta_testkit::vectors::VectorSpec {
        let mut spec = manta_testkit::vectors::v1();
        spec.duration_s = 50.0;
        spec.signals[0].text = "CQ CQ DE QQ9ZZZ QQ9ZZZ K".into();
        spec
    }

    fn cty_with_qq9() -> Arc<manta_spot::cty::Table> {
        Arc::new(manta_spot::cty::Table::parse(&format!(
            "{}Test DXpedition:  14:  27:  EU:  50.0:  -5.0:  0.0:  QQ9:\n    QQ9;\n",
            manta_spot::CTY_DAT
        )))
    }

    #[test]
    fn decode_samples_spots_a_call_only_an_override_cty_allocates() {
        let spec = qq9zzz_spec();
        let rendered = manta_testkit::vectors::render(&spec).unwrap();
        let calls = |cfg: &PipelineConfig| -> Vec<String> {
            decode_samples(&rendered.samples, spec.fs, spec.center_freq_hz, cfg)
                .unwrap()
                .spots
                .into_iter()
                .map(|s| s.callsign)
                .collect()
        };
        assert!(!calls(&PipelineConfig::default()).contains(&"QQ9ZZZ".to_string()));
        let cfg = PipelineConfig {
            cty: Some(cty_with_qq9()),
            patterns: Some(Arc::new(
                manta_spot::pattern::Table::parse("+QQ9@@@\n").unwrap(),
            )),
            ..Default::default()
        };
        assert!(
            calls(&cfg).contains(&"QQ9ZZZ".to_string()),
            "override must let QQ9ZZZ spot"
        );
    }

    #[test]
    fn default_pipeline_config_uses_the_built_in_tables() {
        let cfg = PipelineConfig::default();
        assert!(cfg.cty_table().is_allocated("W1AW"));
        assert!(!cfg.cty_table().is_allocated("QQ9ZZZ"));
        assert_eq!(cfg.scp_set().len(), manta_spot::scp::Set::bundled().len());
    }

    #[test]
    fn an_override_table_is_shared_not_copied() {
        let table = cty_with_qq9();
        let cfg = PipelineConfig {
            cty: Some(table.clone()),
            ..Default::default()
        };
        assert!(Arc::ptr_eq(&cfg.cty_table(), &table));
    }

    #[test]
    fn pipeline_config_debug_stays_short_with_tables_loaded() {
        let cfg = PipelineConfig {
            cty: Some(Arc::new(manta_spot::cty::Table::bundled())),
            scp: Some(Arc::new(manta_spot::scp::Set::bundled())),
            ..Default::default()
        };
        // Loaded tables add a size summary, not ~50k callsigns.
        let baseline = format!("{:?}", PipelineConfig::default()).len();
        assert!(format!("{cfg:?}").len() < baseline + 200);
    }

    /// Regression (round-5 review, P1): an early low-track-id candidate
    /// that only ever produced a `TrackPromoted` (promoted, then merged/
    /// evicted/EOF'd before any real decoder output) must never be
    /// selected over a later track that actually decoded something.
    #[test]
    fn primary_track_id_skips_a_promotion_only_track() {
        let events = vec![
            DecoderEvent::TrackPromoted {
                track_id: 1,
                sample_ts: 0,
                freq_hz: 14_000_100.0,
            },
            DecoderEvent::TrackPromoted {
                track_id: 2,
                sample_ts: 10,
                freq_hz: 14_012_340.0,
            },
            DecoderEvent::TrackMeta {
                track_id: 2,
                sample_ts: 15,
                snr_2500_db: 20.0,
                freq_hz: 14_012_340.0,
                last_char_ts: 0,
            },
            DecoderEvent::CharDecoded {
                track_id: 2,
                sample_ts: 20,
                glyph: manta_decode::tree::Glyph::Char('W'),
                confidence: 1.0,
                alternatives: Vec::new(),
                restored: None,
            },
        ];
        assert_eq!(primary_track_id(&events), Some(2));
    }

    /// MAN-174: a merge survivor that never decoded still gets its own
    /// `TrackClosed`. That bookkeeping event must not make it the
    /// reported track over a higher-id track with real decoder output.
    /// MAN-729 (plan P7): an ensemble decode finds a signal when any
    /// decoder group produced decoder output or the detector marked RTTY;
    /// only when neither holds is it "no keyed CW signal".
    #[test]
    fn ensemble_signal_found_looks_at_every_group() {
        assert!(!ensemble_signal_found(&[false], true));
        assert!(!ensemble_signal_found(&[false, false, false], true));
        assert!(ensemble_signal_found(&[true, false], true));
        assert!(
            ensemble_signal_found(&[false, true], true),
            "a group other than primary's counts"
        );
        assert!(ensemble_signal_found(&[false, false], false), "RTTY counts");
    }

    #[test]
    fn primary_track_id_ignores_track_closed() {
        let events = vec![
            DecoderEvent::TrackClosed {
                track_id: 2,
                closure: manta_decode::events::ClosureKind::SignalEnded,
            },
            DecoderEvent::word_boundary(5, 10),
        ];
        assert_eq!(primary_track_id(&events), Some(5));
    }

    /// MAN-315: `DecodeReport::timing` is the primary track's last
    /// `TimingUpdate`, never another track's.
    #[test]
    fn decode_report_timing_is_primary_tracks_last() {
        use manta_decode::timing::ClassEstimate;
        let update = |track_id, sample_ts, dash: f32| DecoderEvent::TimingUpdate {
            track_id,
            sample_ts,
            timing: TimingEstimates {
                dit_ms: 48.0,
                dot: None,
                dash: Some(ClassEstimate {
                    mean_dits: dash,
                    var_dits2: 0.0,
                    n: 1,
                }),
                element_gap: None,
                char_gap: None,
                word_gap: None,
            },
        };
        let events = vec![
            update(2, 10, 3.0),
            update(3, 11, 2.6),
            update(2, 20, 4.0),
            update(3, 21, 2.7),
        ];
        let primary = primary_track_id(&events).unwrap();
        assert_eq!(primary, 2);
        let this_track: Vec<DecoderEvent> = events
            .iter()
            .filter(|e| track::event_track_id(e) == primary)
            .cloned()
            .collect();
        let t = last_timing(&this_track).unwrap();
        assert_eq!(t.dash.unwrap().mean_dits, 4.0);
        assert_eq!(last_timing(&[]), None);
    }

    #[test]
    fn primary_track_id_is_none_when_only_promotions_occurred() {
        let events = vec![
            DecoderEvent::TrackPromoted {
                track_id: 1,
                sample_ts: 0,
                freq_hz: 14_000_100.0,
            },
            DecoderEvent::TrackPromoted {
                track_id: 2,
                sample_ts: 5,
                freq_hz: 14_012_340.0,
            },
        ];
        assert_eq!(primary_track_id(&events), None);
    }

    /// MAN-31: `decode_samples` is one of the two production call sites
    /// that must apply an operator-supplied suppression list -- proves the
    /// `PipelineConfig` fields actually reach the `Validator`, not just the
    /// crate-level builders in isolation (those are already covered by
    /// `manta-spot`'s own golden_v16_v17 tests).
    #[test]
    fn decode_samples_suppresses_a_blocklisted_callsign() {
        let spec = manta_testkit::vectors::v1();
        let rendered = manta_testkit::vectors::render(&spec).unwrap();
        let cfg = PipelineConfig {
            blocklist: manta_spot::Blocklist::parse("W1AW\n"),
            ..Default::default()
        };
        let report = decode_samples(&rendered.samples, spec.fs, spec.center_freq_hz, &cfg).unwrap();
        assert!(
            report.spots.is_empty(),
            "blocklisted callsign must never be spotted, got {:?}",
            report.spots
        );
    }

    /// MAN-234: V1 cut to 12 s, rendered once per test.
    fn v1_12s() -> (manta_testkit::vectors::VectorSpec, Vec<Complex32>) {
        let spec = manta_testkit::vectors::VectorSpec {
            duration_s: 12.0,
            ..manta_testkit::vectors::v1()
        };
        let samples = manta_testkit::vectors::render(&spec).unwrap().samples;
        (spec, samples)
    }

    #[test]
    fn decode_samples_survives_a_bad_sample_mid_track() {
        // MAN-234 scenario 1: before the channelizer guard this panicked
        // at `track.rs`'s `select_channel` `partial_cmp(..).unwrap()`.
        let (spec, clean) = v1_12s();
        let cfg = PipelineConfig::default();
        let want = decode_samples(&clean, spec.fs, spec.center_freq_hz, &cfg).unwrap();
        assert_eq!(want.bad_samples, 0);
        let mut corrupt = clean.clone();
        corrupt[576_000].re = f32::NAN; // t = 6 s
        let got = decode_samples(&corrupt, spec.fs, spec.center_freq_hz, &cfg).unwrap();
        assert_eq!(got.bad_samples, 1);
        assert_eq!(got.text, want.text);
    }

    #[test]
    fn decode_samples_survives_a_finite_overflow_sample_at_start() {
        // MAN-234 D2: a finite `f32::MAX` latched the floor/gate EMAs at
        // NaN and the decode failed "no signal found".
        let (spec, clean) = v1_12s();
        let cfg = PipelineConfig::default();
        let want = decode_samples(&clean, spec.fs, spec.center_freq_hz, &cfg).unwrap();
        let mut corrupt = clean.clone();
        corrupt[96].re = f32::MAX; // t = 1 ms
        let got = decode_samples(&corrupt, spec.fs, spec.center_freq_hz, &cfg).unwrap();
        assert_eq!(got.bad_samples, 1);
        assert_eq!(got.text, want.text);
    }

    #[test]
    fn clean_decode_report_json_has_no_bad_samples_key() {
        let (spec, clean) = v1_12s();
        let mut report = decode_samples(
            &clean,
            spec.fs,
            spec.center_freq_hz,
            &PipelineConfig::default(),
        )
        .unwrap();
        let v = serde_json::to_value(&report).unwrap();
        assert!(v.get("badSamples").is_none(), "clean JSON: {v}");
        report.bad_samples = 3;
        let s = serde_json::to_string(&report).unwrap();
        assert!(s.contains("\"badSamples\":3"), "{s}");
    }

    /// MAN-496: a default decode reports no `inputConditioning`, and a
    /// report built from the summed logs of two conditioners keeps their
    /// exact counts and camelCase shape.
    #[test]
    fn conditioning_report_sums_two_logs_and_serializes_camel_case() {
        use manta_dsp::condition::{ConditioningConfig, InputConditioner, StageMode};
        let (spec, clean) = v1_12s();
        let default = decode_samples(
            &clean,
            spec.fs,
            spec.center_freq_hz,
            &PipelineConfig::default(),
        )
        .unwrap();
        assert!(default.input_conditioning.is_none());
        assert!(serde_json::to_value(&default)
            .unwrap()
            .get("inputConditioning")
            .is_none());

        let cfg = ConditioningConfig {
            impulse: StageMode::Apply,
            dc: StageMode::Apply,
            ..Default::default()
        };
        let conditioned = |samples: &[Complex32]| -> InputConditioner {
            let mut c = InputConditioner::new(96_000.0, &cfg).expect("a stage is on");
            c.condition(&mut samples.to_vec());
            c
        };
        let logs: Vec<InputConditioner> = vec![
            conditioned(&clean[..8192.min(clean.len())]),
            conditioned(&clean[..8192.min(clean.len())]),
        ];
        let mut report = ConditioningReport::for_config(&cfg);
        for log in &logs {
            report.add(log.log());
        }
        use manta_dsp::condition::{Mark, Stage};
        let flagged: u64 = logs
            .iter()
            .map(|c| c.log().count(Stage::Impulse, Mark::Flagged))
            .sum();
        let repaired: u64 = logs
            .iter()
            .map(|c| c.log().count(Stage::Impulse, Mark::Repaired))
            .sum();
        let corrected: u64 = logs
            .iter()
            .map(|c| c.log().count(Stage::Dc, Mark::Corrected))
            .sum();
        assert_eq!(report.impulse.flagged_samples, flagged);
        assert_eq!(report.impulse.repaired_samples, repaired);
        assert_eq!(report.dc.corrected_samples, corrected);
        assert!(corrected > 0, "the apply DC stage marks its writes");
        assert_eq!(report.impulse.mode, "apply");
        assert_eq!(report.dc.mode, "apply");
        assert!(report.dc.level_dbfs.is_some());
        // The bounded rings carry the final log's spans.
        assert_eq!(report.spans.len(), logs[1].log().spans().count());
        assert_eq!(report.spans_dropped, logs[1].log().spans_dropped());
        let json = serde_json::to_string(&report).unwrap();
        for key in [
            "\"mode\":\"apply\"",
            "\"flaggedSamples\"",
            "\"repairedSamples\"",
            "\"longRuns\"",
            "\"pausedSamples\"",
            "\"levelDbfs\"",
            "\"correctedSamples\"",
            "\"spans\"",
            "\"spansDropped\"",
            "\"startSample\"",
        ] {
            assert!(json.contains(key), "{key} missing from {json}");
        }
    }

    /// MAN-139: `decode --json`'s top-level and `rtty[]` keys are camelCase,
    /// with the stream's `frequency` for the spot frequency.
    #[test]
    fn decode_report_json_is_camel_case() {
        let report = DecodeReport {
            freq_hz: 14_012_341.5,
            wpm: Some(20.0),
            text: "CQ".into(),
            events: Vec::new(),
            spots: Vec::new(),
            timing: Some(TimingEstimates {
                dit_ms: 60.0,
                dot: None,
                dash: None,
                element_gap: None,
                char_gap: None,
                word_gap: None,
            }),
            rtty: vec![RttySignalReport {
                mark_hz: 14_080_170.0,
                space_hz: 14_080_000.0,
                shift_hz: 170.0,
                measured_shift_hz: 170.5,
                decoded_text: String::new(),
                marked_sample_ts: 96_000,
                cleared_sample_ts: None,
                id: 7,
            }],
            bad_samples: 1,
            input_conditioning: None,
            ensemble: None,
            without: Vec::new(),
            learned: None,
            sample_rate_hz: 96_000.0,
        };
        let s = serde_json::to_string(&report).unwrap();
        assert_eq!(
            json_keys_in_order(&s),
            [
                "frequency",
                "wpm",
                "text",
                "events",
                "spots",
                "timing",
                "rtty",
                "badSamples"
            ]
        );
        let rtty = serde_json::to_string(&report.rtty[0]).unwrap();
        assert_eq!(
            json_keys_in_order(&rtty),
            [
                "decodedText",
                "markHz",
                "spaceHz",
                "shiftHz",
                "measuredShiftHz",
                "markedSampleTs",
                "clearedSampleTs"
            ]
        );
    }

    #[test]
    fn no_signal_errors_keep_their_text_and_downcast() {
        let cfg = PipelineConfig::default();
        let noise = manta_testkit::scene::render_scene(&[], 96_000.0, 10.0, Some(204))
            .unwrap()
            .0;
        let err = decode_samples(&noise, 96_000.0, 14_000_000.0, &cfg).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("no signal found (no keyed CW signal in the input)"),
            "{err}"
        );
        let typed = err.downcast_ref::<NoSignal>().expect("typed NoSignal");
        assert_eq!(typed.reason(), "no keyed CW signal in the input");
        let silence = vec![Complex32::new(0.0, 0.0); 96_000];
        let err = decode_samples(&silence, 96_000.0, 14_000_000.0, &cfg).unwrap_err();
        assert!(err.downcast_ref::<NoSignal>().is_none(), "{err}");
    }

    #[test]
    fn no_signal_error_names_replaced_samples() {
        let cfg = PipelineConfig::default();
        let all_nan = vec![Complex32::new(f32::NAN, f32::NAN); 96_000];
        let err = decode_samples(&all_nan, 96_000.0, 14_000_000.0, &cfg)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("no signal found"), "{err}");
        assert!(
            err.contains(
                "96000 bad input samples (NaN, infinite, or larger than 1e17 in magnitude) \
                 were replaced with silence"
            ),
            "{err}"
        );
        let silence = vec![Complex32::new(0.0, 0.0); 96_000];
        let err = decode_samples(&silence, 96_000.0, 14_000_000.0, &cfg)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "input is digital silence");
        assert_eq!(
            bad_samples_suffix(1),
            "; 1 bad input sample (NaN, infinite, or larger than 1e17 in magnitude) was \
             replaced with silence"
        );
        assert_eq!(bad_samples_suffix(0), "");
    }

    #[test]
    fn decode_samples_suppresses_a_notched_frequency() {
        let spec = manta_testkit::vectors::v1();
        let rendered = manta_testkit::vectors::render(&spec).unwrap();
        let signal_freq_hz = spec.center_freq_hz + spec.signals[0].offset_hz;
        let cfg = PipelineConfig {
            notch: manta_spot::NotchList::parse(&format!(
                "{}-{}\n",
                signal_freq_hz - 50.0,
                signal_freq_hz + 50.0
            )),
            ..Default::default()
        };
        let report = decode_samples(&rendered.samples, spec.fs, spec.center_freq_hz, &cfg).unwrap();
        assert!(
            report.spots.is_empty(),
            "signal inside a notched range must never be spotted, got {:?}",
            report.spots
        );
    }

    /// MAN-208 validate round 2: a fixed scene whose last call is withheld
    /// against a better-supported rival -- three message-distinct `K3ABD`s,
    /// then two `K3ABC`s, the second withheld as a `Variant` of `K3ABD` --
    /// so the refinement scheduler admits it (ambiguity trigger: a rival).
    /// HSMM base engine: its seeded-timing hypothesis re-reads the word.
    pub(crate) fn man208_rival_scene() -> (manta_testkit::vectors::VectorSpec, Vec<Complex32>) {
        let mut spec = manta_testkit::vectors::v1();
        spec.duration_s = 50.0;
        spec.noise_seed = 1;
        spec.signals[0].loop_text = false;
        spec.signals[0].text =
            "DE K3ABD K TU DE K3ABD K TU DE K3ABD K TU DE K3ABC K TU DE K3ABC K".into();
        let samples = manta_testkit::vectors::render(&spec).unwrap().samples;
        (spec, samples)
    }

    pub(crate) fn man208_hsmm_config(refine: bool) -> PipelineConfig {
        let mut cfg = PipelineConfig::default();
        cfg.decode.engine = manta_decode::decoder::Engine::Hsmm;
        cfg.decode.refine.enabled = refine;
        cfg
    }

    /// Validate round 2 (MAN-208, PR #520): the offline decode
    /// (`manta decode`, `decode_source_observed`) runs the refinement
    /// scheduler after every batch, so a refinement shows up in the
    /// observation record as a `Refined` revision of the SAME occurrence
    /// -- before, the offline loop never ran the scheduler at all.
    /// Disabled, the run is the causal baseline: no refined record, and
    /// the same events.
    #[test]
    fn offline_decode_runs_refinement_and_records_the_revision() {
        use manta_spot::observation::Cause;
        let (spec, samples) = man208_rival_scene();
        let run = |refine: bool| {
            decode_source_observed(
                &mut SliceSource {
                    iq: &samples,
                    fs: spec.fs,
                    center_freq_hz: spec.center_freq_hz,
                },
                &man208_hsmm_config(refine),
                ObservationPolicy::records(),
            )
            .unwrap()
        };
        let (on, on_obs) = run(true);
        let (off, off_obs) = run(false);
        let refined: Vec<_> = on_obs
            .records
            .iter()
            .filter(|o| o.draft.cause == Cause::Refined)
            .collect();
        assert!(!refined.is_empty(), "no refined record offline");
        for r in &refined {
            let original = on_obs
                .records
                .iter()
                .find(|o| Some(o.seq) == r.supersedes)
                .expect("a refined record supersedes an earlier one");
            assert_eq!(
                original.draft.id, r.draft.id,
                "a refinement revises the same occurrence, never a new one"
            );
        }
        assert!(off_obs
            .records
            .iter()
            .all(|o| o.draft.cause != Cause::Refined));
        assert_eq!(on.events, off.events, "refinement never alters events");
        assert_eq!(
            on.spots.iter().map(|s| &s.callsign).collect::<Vec<_>>(),
            off.spots.iter().map(|s| &s.callsign).collect::<Vec<_>>(),
            "the rival-withheld K3ABC stays withheld; nothing is fabricated"
        );
    }
}
