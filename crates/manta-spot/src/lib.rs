#![forbid(unsafe_code)]

//! Callsign/CQ-DE validation, cty.dat/SCP cross-check, repetition gate,
//! dedupe. ARCHITECTURE §6. Plus operator suppression overrides
//! (bad-call blocklist, notched frequencies -- MAN-31) orthogonal to
//! that pipeline.

pub mod activity;
pub mod blocklist;
pub mod confidence;
pub mod context;
pub mod cty;
pub mod decision;
pub mod dedupe;
pub mod ensemble;
pub mod exchange;
pub mod gate;
pub mod grammar;
pub mod lattice;
pub mod lookup;
pub mod memory;
pub mod message;
pub mod ncdxf;
pub mod notch;
pub mod observation;
pub mod pattern;
pub mod prior;
pub mod reference;
pub mod resegment;
pub mod scp;
pub mod support;
pub mod validator;
pub mod variant;

pub use activity::ActiveCalls;
pub use blocklist::Blocklist;
pub use context::SpotType;
pub use decision::{CandidateSupport, Confirmation, Decision, Reason, Rival, Verdict};
pub use ensemble::{Agreement, AgreementConfig, AgreementCounts};
pub use gate::{RepetitionCount, RepetitionCounts, REPETITION_BUCKETS};
pub use lookup::{CallsignLookup, Existence, LookupStatus};
pub use notch::{FreqRange, NotchList};
pub use observation::{Detail, Observation, ObservationId, ObservationLog, ObservationPolicy};
pub use pattern::{PatternTier, ValidationLevel};
pub use support::Support;
pub use validator::{
    calibration_factor_from_ppm, round_ppm, EmissionState, InvalidCalibration, LearnedAdmission,
    LearnedCandidate, RefineCandidate, RefinedWord, RefinementOutcome, Spot, SpotMode, SpotPolicy,
    SuppressionCounts, Validator, LEARNED_HYPOTHESIS, MAX_ABS_PPM, STABLE_SPEED_WORDS,
};

/// AD1C's `cty.dat` country/prefix table, vendored under `data/` -- see
/// `data/SOURCES.md` for provenance and refresh instructions. Override with `--cty`.
pub const CTY_DAT: &str = include_str!("../data/cty.dat");

/// The `MASTER.SCP` super-check-partial callsign list, vendored under
/// `data/` -- see `data/SOURCES.md` for provenance and refresh
/// instructions. Override with `--scp`.
pub const MASTER_SCP: &str = include_str!("../data/master.scp");

/// Per-entity ADIF DXCC entity numbers keyed on `cty.dat`'s primary-prefix
/// field, vendored under `data/` -- see `data/SOURCES.md` for provenance and
/// `scripts/gen-dxcc-table.sh` for regeneration. Separate from `cty.dat`
/// because AD1C's `cty.dat` carries no ADIF entity numbers at all (MAN-136,
/// broad-review decision D10).
pub const DXCC_TSV: &str = include_str!("../data/dxcc.tsv");

pub mod vintage;

/// Callsign-pattern rarity list derived from `MASTER.SCP`; see `data/SOURCES.md`.
pub const PATTERNS_LST: &str = include_str!("../data/patterns.lst");
