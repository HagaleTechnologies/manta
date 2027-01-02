//! TOML deserialization for the `[decode]` config table (SPEC v2 §7,
//! additive over v1 §9).
//!
//! `manta-server`'s `DaemonConfigFile` deliberately does not model
//! `[decode]` (nor `[detector]`/`[input]`/`[spot]`) -- `manta-server` has no
//! dependency on `manta-decode` and isn't going to grow one just to parse a
//! table it never acts on. Consumers that DO care about `[decode]` (today:
//! `manta-cli`'s `Command::Run`/`Decode`/`Oracle`, when `--config` is given)
//! parse the same TOML text a SECOND time into `DecodeConfigFile`, independent of
//! `DaemonConfigFile` -- the same pattern that file's own doc comment
//! already establishes for keeping `[server]`/`[[rbn_uplink]]` parsing
//! self-contained. MAN-261: `manta-cli`'s `config` module now parses the
//! file once, rejects unknown top-level tables there, and types `[decode]`
//! through `DecodeConfigToml`.
//!
//! This lives in `manta-decode` (not in `manta-cli`, which is the only
//! current consumer) so that every exposed key's default is sourced
//! directly from the real `EvidenceConfig`/`NoiseConfig`/`HsmmConfig`
//! `Default` impls this crate already owns, rather than a second,
//! hand-copied set of constants in a downstream crate that could silently
//! drift from them. It also keeps the mapping reusable by any other
//! `manta-decode` consumer without a new `manta-cli` dependency, and avoids
//! adding `Deserialize` (and reconciling `#[serde(deny_unknown_fields)]`
//! with the several fields neither spec's `[decode]` table exposes, e.g.
//! `EvidenceConfig::tau_a_ms`/`u_init_hops`, `NoiseConfig::tau_ms`,
//! `HsmmConfig::u_min`/`u_max`, `DemodConfig::tau_hi_init_ms`) to those
//! runtime structs themselves. `demod`/`beam: BeamConfig`/
//! `DecodeConfig::flush_gap_dits` ARE exposed, carrying SPEC v1 §9's
//! pre-existing `timing_sigma`/`beam_width`/`debounce_ms`/`hyst_frac`/
//! `tau_lo_ms`/`tau_hi_bounds_ms`/`flush_gap_dits` keys (Codex review, PR
//! #161, two rounds -- `deny_unknown_fields` had silently rejected any
//! config file still using them, contradicting v2 §7's "additive over v1"
//! claim. Round 1 only caught 5 of v1 §9's 12 keys; round 2 caught 3 more
//! that have a real, simple backing field. `hyst_frac` replaces v1's
//! `hyst_up`/`hyst_down` pair (MAN-103 changed the keying decision from a
//! multiplicative geometric-mean threshold to an additive band about the
//! linear-amplitude midpoint -- the two old keys have no equivalent under
//! the new model, so there is no value in accepting-but-ignoring them; no
//! shipped config file used them). `char_gap_dits`/`word_gap_dits`/
//! `mu_ratio_bounds`/`cluster_alpha` are still not exposed -- see
//! `DecodeConfigToml`'s own doc comment on why those four are a real
//! fast-follow, not a config-plumbing fix).
//!
//! `engine = "hsmm"` parses here without complaint. As of Task 11,
//! `manta-cli`'s `parse_engine` no longer gates `--engine hsmm` either --
//! `Hsmm` is a fully implemented, reviewed engine (Task 8) reachable like
//! `legacy`/`edge-legacy` everywhere. `merge_cli_engine` in `manta-cli`
//! still applies SPEC v2 §7's CLI-wins-when-given precedence: an explicit
//! `--engine` overrides whatever this table's `engine` key says, hsmm or
//! not.

use crate::beam::BeamConfig;
use crate::decoder::{DecodeConfig, Engine, RefineConfig};
use crate::envelope::DemodConfig;
use crate::evidence::EvidenceConfig;
use crate::hsmm::HsmmConfig;
use crate::noise::NoiseConfig;
use crate::timing::SpeedBankConfig;
use serde::Deserialize;

fn default_engine() -> Engine {
    Engine::Legacy
}

fn default_sigma_u() -> f32 {
    EvidenceConfig::default().sigma_u
}
fn default_llr_clip() -> f32 {
    EvidenceConfig::default().llr_clip
}
fn default_hold_dits() -> f32 {
    EvidenceConfig::default().hold_dits
}
fn default_fallback_hops() -> u32 {
    EvidenceConfig::default().fallback_hops
}
fn default_noise_window_ms() -> f64 {
    NoiseConfig::default().noise_window_ms
}
fn default_noise_min_bias_db() -> f32 {
    NoiseConfig::default().noise_min_bias_db
}
fn default_spectral_min_bias_db() -> f32 {
    NoiseConfig::default().spectral_min_bias_db
}
fn default_spectral_beta() -> f32 {
    NoiseConfig::default().spectral_beta
}
/// SPEC v2 §3's narrowband refiner bandwidth in Hz (0 = off). Not sourced
/// from any `Default` impl. Live under every engine via `manta-engine`'s
/// `TrackManager`, which builds a `manta-dsp::refine::Refiner` per track
/// when this is > 0 (MAN-168/MAN-194); `oracle` does not apply it.
fn default_refine_bw_hz() -> f32 {
    0.0
}
fn default_dur_sigma() -> f32 {
    HsmmConfig::default().dur_sigma
}
fn default_mark_insert_penalty() -> f32 {
    HsmmConfig::default().mark_insert_penalty
}
fn default_hsmm_beam() -> usize {
    HsmmConfig::default().beam
}
fn default_lookahead_dits() -> f32 {
    HsmmConfig::default().lookahead_dits
}
fn default_speed_alpha() -> f32 {
    HsmmConfig::default().speed_alpha
}
fn default_seed_units_hops() -> Vec<f32> {
    HsmmConfig::default().seed_units_hops
}
fn default_conf_kappa() -> f32 {
    HsmmConfig::default().conf_kappa
}
// SPEC v1 §9's pre-existing `[decode]` keys (Codex review, PR #161): this
// table's `#[serde(deny_unknown_fields)]` otherwise silently rejects any
// config file still using these -- v2 §7 says its keys are additive over
// v1, not a replacement for it.
fn default_timing_sigma() -> f32 {
    BeamConfig::default().sigma
}
fn default_beam_width() -> usize {
    BeamConfig::default().width
}
fn default_debounce_ms() -> f64 {
    DemodConfig::default().debounce_ms
}
fn default_hyst_frac() -> f32 {
    DemodConfig::default().hyst_frac
}
fn default_tau_lo_ms() -> f64 {
    DemodConfig::default().tau_lo_ms
}
fn default_tau_hi_bounds_ms() -> [f64; 2] {
    let (lo, hi) = DemodConfig::default().tau_hi_bounds_ms;
    [lo, hi]
}
/// MAN-619: `E_hi`'s downward time constant, ms. `None` (unset) is the
/// documented default: the symmetric rail, bit-identical decode. A `f64`
/// with no `default = ...` fn parses `Option<f64>` as `None` when the key
/// is absent, exactly `#[serde(default)]`'s behaviour.
fn default_tau_hi_decay_ms() -> Option<f64> {
    DemodConfig::default().tau_hi_decay_ms
}
fn default_flush_gap_dits() -> f32 {
    DecodeConfig::default().flush_gap_dits
}

/// The `[decode]` TOML table, exactly SPEC v2 §7's key list. Every key
/// defaults to its real `Default` impl's value (or, for `refine_bw_hz`,
/// SPEC v2 §3's stated off-value) so an absent key is indistinguishable
/// from one explicitly set to the default -- and so a missing `[decode]`
/// table entirely (`DecodeConfigFile`'s own `#[serde(default)]`) parses to
/// the same `DecodeConfigToml::default()`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecodeConfigToml {
    #[serde(default = "default_engine")]
    pub engine: Engine,
    // SPEC v2 §1 (EvidenceConfig)
    #[serde(default = "default_sigma_u")]
    pub sigma_u: f32,
    #[serde(default = "default_llr_clip")]
    pub llr_clip: f32,
    #[serde(default = "default_hold_dits")]
    pub hold_dits: f32,
    #[serde(default = "default_fallback_hops")]
    pub fallback_hops: u32,
    // SPEC v2 §2 (NoiseConfig)
    #[serde(default = "default_noise_window_ms")]
    pub noise_window_ms: f64,
    #[serde(default = "default_noise_min_bias_db")]
    pub noise_min_bias_db: f32,
    #[serde(default = "default_spectral_min_bias_db")]
    pub spectral_min_bias_db: f32,
    #[serde(default = "default_spectral_beta")]
    pub spectral_beta: f32,
    // SPEC v2 §3 (narrowband refiner; live under every engine via
    // `manta-engine`'s `TrackManager`, 0 = off; `oracle` does not apply it)
    #[serde(default = "default_refine_bw_hz")]
    pub refine_bw_hz: f32,
    // SPEC v2 §4 (HsmmConfig)
    #[serde(default = "default_dur_sigma")]
    pub dur_sigma: f32,
    #[serde(default = "default_mark_insert_penalty")]
    pub mark_insert_penalty: f32,
    #[serde(default = "default_hsmm_beam")]
    pub beam: usize,
    #[serde(default = "default_lookahead_dits")]
    pub lookahead_dits: f32,
    #[serde(default = "default_speed_alpha")]
    pub speed_alpha: f32,
    #[serde(default = "default_seed_units_hops")]
    pub seed_units_hops: Vec<f32>,
    #[serde(default = "default_conf_kappa")]
    pub conf_kappa: f32,
    // SPEC v1 §9 (preserved additively over v2 -- see the default_* fns above)
    #[serde(default = "default_timing_sigma")]
    pub timing_sigma: f32,
    #[serde(default = "default_beam_width")]
    pub beam_width: usize,
    #[serde(default)]
    pub prior: PriorSwitch,
    #[serde(default = "default_prior_weight")]
    pub prior_weight: f32,
    #[serde(default = "default_reading_margin")]
    pub reading_margin: f32,
    #[serde(default = "default_held_readings")]
    pub held_readings: usize,

    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: f64,
    #[serde(default = "default_hyst_frac")]
    pub hyst_frac: f32,
    #[serde(default = "default_tau_lo_ms")]
    pub tau_lo_ms: f64,
    #[serde(default = "default_tau_hi_bounds_ms")]
    pub tau_hi_bounds_ms: [f64; 2],
    /// MAN-619: `E_hi`'s downward time constant, ms; above 0. Unset keeps
    /// the symmetric rail (bit-identical decode). Live: legacy only.
    #[serde(default = "default_tau_hi_decay_ms")]
    pub tau_hi_decay_ms: Option<f64>,
    #[serde(default = "default_flush_gap_dits")]
    pub flush_gap_dits: f32,
    /// MAN-208: the `[decode.refine]` sub-table (delayed refinement of
    /// ambiguous decodes). Absent means the documented defaults.
    #[serde(default)]
    pub refine: RefineConfigToml,
    // NOT exposed here despite being in SPEC v1 §9's table --
    // `char_gap_dits`, `word_gap_dits`, `mu_ratio_bounds`, `cluster_alpha`
    // are hardcoded constants in `crates/manta-decode/src/timing.rs`
    // (`CHAR_GAP_DITS`/`WORD_GAP_DITS`/`RATIO_MIN`+`RATIO_MAX`/
    // `CLUSTER_ALPHA`), not fields on any `DecodeConfig`-reachable struct.
    // Making these four genuinely configurable is real engineering in
    // `manta-decode`'s core timing/gap-classification logic, not a config-
    // plumbing fix -- tracked as a fast-follow rather than attempted here
    // (Codex review, PR #161).
}

/// Language evidence is opt-in until recorded and live regression gates pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PriorSwitch {
    #[default]
    Off,
    On,
}
fn default_prior_weight() -> f32 {
    2.0
}
fn default_reading_margin() -> f32 {
    3.0
}
fn default_held_readings() -> usize {
    4
}

impl Default for DecodeConfigToml {
    fn default() -> Self {
        DecodeConfigToml {
            engine: default_engine(),
            sigma_u: default_sigma_u(),
            llr_clip: default_llr_clip(),
            hold_dits: default_hold_dits(),
            fallback_hops: default_fallback_hops(),
            noise_window_ms: default_noise_window_ms(),
            noise_min_bias_db: default_noise_min_bias_db(),
            spectral_min_bias_db: default_spectral_min_bias_db(),
            spectral_beta: default_spectral_beta(),
            refine_bw_hz: default_refine_bw_hz(),
            dur_sigma: default_dur_sigma(),
            mark_insert_penalty: default_mark_insert_penalty(),
            beam: default_hsmm_beam(),
            lookahead_dits: default_lookahead_dits(),
            speed_alpha: default_speed_alpha(),
            seed_units_hops: default_seed_units_hops(),
            conf_kappa: default_conf_kappa(),
            timing_sigma: default_timing_sigma(),
            beam_width: default_beam_width(),
            prior: PriorSwitch::Off,
            prior_weight: default_prior_weight(),
            reading_margin: default_reading_margin(),
            held_readings: default_held_readings(),
            debounce_ms: default_debounce_ms(),
            hyst_frac: default_hyst_frac(),
            tau_lo_ms: default_tau_lo_ms(),
            tau_hi_bounds_ms: default_tau_hi_bounds_ms(),
            tau_hi_decay_ms: default_tau_hi_decay_ms(),
            flush_gap_dits: default_flush_gap_dits(),
            refine: RefineConfigToml::default(),
        }
    }
}

impl DecodeConfigToml {
    /// Builds a real `DecodeConfig` from this table. `demod`/`beam`/
    /// `flush_gap_dits` carry SPEC v1 §9's pre-existing keys (Codex review,
    /// PR #161 -- v2 §7's keys are additive over v1, not a replacement;
    /// `hyst_frac` is MAN-103's replacement for v1's `hyst_up`/`hyst_down`).
    /// Every field neither spec exposes (`evidence.tau_a_ms`/`u_init_hops`,
    /// `noise.tau_ms`, `hsmm.u_min`/`u_max`, `demod.tau_hi_init_ms`) is
    /// left at `DecodeConfig::default()`'s value.
    pub fn into_decode_config(self) -> DecodeConfig {
        DecodeConfig {
            engine: self.engine,
            prior_enabled: self.prior == PriorSwitch::On,
            prior: None,
            learned_reader: None,
            prior_weight: self.prior_weight,
            reading_margin: self.reading_margin,
            held_readings: self.held_readings,
            demod: DemodConfig {
                hyst_frac: self.hyst_frac,
                debounce_ms: self.debounce_ms,
                tau_lo_ms: self.tau_lo_ms,
                tau_hi_bounds_ms: (self.tau_hi_bounds_ms[0], self.tau_hi_bounds_ms[1]),
                tau_hi_decay_ms: self.tau_hi_decay_ms,
                ..DemodConfig::default()
            },
            beam: BeamConfig {
                width: self.beam_width,
                sigma: self.timing_sigma,
            },
            flush_gap_dits: self.flush_gap_dits,
            evidence: EvidenceConfig {
                sigma_u: self.sigma_u,
                llr_clip: self.llr_clip,
                hold_dits: self.hold_dits,
                fallback_hops: self.fallback_hops,
                ..EvidenceConfig::default()
            },
            noise: NoiseConfig {
                noise_window_ms: self.noise_window_ms,
                noise_min_bias_db: self.noise_min_bias_db,
                spectral_min_bias_db: self.spectral_min_bias_db,
                spectral_beta: self.spectral_beta,
                ..NoiseConfig::default()
            },
            hsmm: HsmmConfig {
                dur_sigma: self.dur_sigma,
                mark_insert_penalty: self.mark_insert_penalty,
                beam: self.beam,
                lookahead_dits: self.lookahead_dits,
                speed_alpha: self.speed_alpha,
                seed_units_hops: self.seed_units_hops,
                conf_kappa: self.conf_kappa,
                ..HsmmConfig::default()
            },
            refine_bw_hz: self.refine_bw_hz,
            steered_frontend: false,
            legacy_alternatives: false,
            emit_key_transitions: false,
            // MAN-755: Rust-only diagnostic switch, on unless `manta decode
            // --without turn-recheck` clears it; no TOML key.
            turn_recheck: true,
            // MAN-820: Rust-only, on by default; no TOML key.
            restore_final_element: true,
            // MAN-825: Rust-only diagnostic switches, on unless `manta
            // decode --without <value>` clears one; no TOML key.
            prefix_gap: true,
            short_breaks: true,
            turn_gap_check: true,
            adjacent_cap: true,
            refine: self.refine.into_refine_config(),
            // MAN-544: not a TOML option; a config file keeps the runtime
            // default, never a literal off value.
            speed_bank: SpeedBankConfig::default(),
        }
    }
}

/// MAN-208: the `[decode.refine]` sub-table (SPEC-style additive sub-table
/// of `[decode]`; every key defaults to its runtime `RefineConfig`'s
/// value, so an absent sub-table is indistinguishable from an explicitly
/// default one). Range validation lives on the runtime
/// `manta_decode::decoder::RefineConfig::validate`, which the CLI runs at
/// the one place a `[decode]` table from disk enters the process.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineConfigToml {
    #[serde(default = "default_refine_enabled")]
    pub enabled: bool,
    #[serde(default = "default_refine_lookback_secs")]
    pub lookback_secs: f64,
    #[serde(default = "default_refine_max_refinements")]
    pub max_refinements_per_episode: u32,
    #[serde(default = "default_refine_replay_hops")]
    pub replay_hops_per_batch: u32,
    #[serde(default = "default_refine_backlog")]
    pub backlog: usize,
    /// MAN-645: the learned second reader's mode, `off` (the default),
    /// `observe` or `apply`.
    #[serde(default)]
    pub learned: crate::decoder::LearnedMode,
    /// MAN-645: the `.mlw` weights file for the learned reader; required
    /// unless `learned = "off"`. No default.
    #[serde(default)]
    pub learned_weights: Option<std::path::PathBuf>,
    /// MAN-645: a call-shaped word whose mean classical character
    /// confidence is below this is offered to the learned reader. 0.0
    /// through 1.0; default 0.5.
    #[serde(default = "default_refine_learned_admit_below")]
    pub learned_admit_below: f32,
}

fn default_refine_enabled() -> bool {
    RefineConfig::default().enabled
}
fn default_refine_lookback_secs() -> f64 {
    RefineConfig::default().lookback_secs
}
fn default_refine_max_refinements() -> u32 {
    RefineConfig::default().max_refinements_per_episode
}
fn default_refine_replay_hops() -> u32 {
    RefineConfig::default().replay_hops_per_batch
}
fn default_refine_backlog() -> usize {
    RefineConfig::default().backlog
}
fn default_refine_learned_admit_below() -> f32 {
    RefineConfig::default().learned_admit_below
}

impl Default for RefineConfigToml {
    fn default() -> Self {
        RefineConfigToml {
            enabled: default_refine_enabled(),
            lookback_secs: default_refine_lookback_secs(),
            max_refinements_per_episode: default_refine_max_refinements(),
            replay_hops_per_batch: default_refine_replay_hops(),
            backlog: default_refine_backlog(),
            learned: crate::decoder::LearnedMode::default(),
            learned_weights: None,
            learned_admit_below: default_refine_learned_admit_below(),
        }
    }
}

impl RefineConfigToml {
    /// The runtime form. Values pass through unclamped; the CLI's
    /// `validate_decode_config` rejects out-of-range ones at load.
    pub fn into_refine_config(self) -> RefineConfig {
        RefineConfig {
            enabled: self.enabled,
            lookback_secs: self.lookback_secs,
            max_refinements_per_episode: self.max_refinements_per_episode,
            replay_hops_per_batch: self.replay_hops_per_batch,
            backlog: self.backlog,
            learned: self.learned,
            learned_weights: self.learned_weights,
            learned_admit_below: self.learned_admit_below,
        }
    }
}

/// Top-level wrapper for the `[decode]` table alone. Deliberately NOT
/// `#[serde(deny_unknown_fields)]` -- see `manta_server::config::
/// DaemonConfigFile`'s doc comment for why: a real `--server-config` file
/// has `[server]`, `[[rbn_uplink]]`, and potentially `[detector]`/`[input]`/
/// `[spot]` tables alongside `[decode]`, and this struct is parsed from the
/// SAME file text a second time, independently of `DaemonConfigFile` --
/// denying unknown fields at this level would reject every one of those
/// other real, valid tables. MAN-261: the strict top-level check lives once
/// in `manta-cli`'s `config` module, which types `[decode]` through
/// `DecodeConfigToml` directly.
#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
pub struct DecodeConfigFile {
    #[serde(default)]
    pub decode: DecodeConfigToml,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MAN-545: the legacy runner-up switch is a Rust-only research knob;
    /// `deny_unknown_fields` keeps a config file from reaching it.
    #[test]
    fn legacy_alternatives_is_not_a_toml_key() {
        let err = toml::from_str::<DecodeConfigFile>("[decode]\nlegacy_alternatives = true\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("legacy_alternatives"), "{err}");
    }

    #[test]
    fn toml_decode_config_keeps_legacy_alternatives_off() {
        let file: DecodeConfigFile = toml::from_str("").unwrap();
        assert!(!file.decode.into_decode_config().legacy_alternatives);
    }

    #[test]
    fn absent_decode_table_parses_to_all_defaults() {
        let file: DecodeConfigFile = toml::from_str("").unwrap();
        assert_eq!(file.decode, DecodeConfigToml::default());
    }

    #[test]
    fn explicit_keys_override_only_themselves() {
        let file: DecodeConfigFile = toml::from_str(
            r#"
            [decode]
            sigma_u = 0.25
            beam = 8
            "#,
        )
        .unwrap();
        let expected = DecodeConfigToml {
            sigma_u: 0.25,
            beam: 8,
            ..DecodeConfigToml::default()
        };
        assert_eq!(file.decode, expected);
    }

    #[test]
    fn every_spec_v2_section7_key_round_trips() {
        let file: DecodeConfigFile = toml::from_str(
            r#"
            [decode]
            engine = "edge-legacy"
            sigma_u = 0.31
            llr_clip = 9.0
            hold_dits = 5.0
            fallback_hops = 9
            noise_window_ms = 1600.0
            noise_min_bias_db = 2.0
            spectral_min_bias_db = 1.4
            spectral_beta = 0.6
            refine_bw_hz = 30.0
            dur_sigma = 0.25
            mark_insert_penalty = -1.4
            beam = 10
            lookahead_dits = 20.0
            speed_alpha = 0.25
            seed_units_hops = [8.0, 12.0, 17.0, 25.0, 37.0]
            conf_kappa = 5.5
            "#,
        )
        .unwrap();
        assert_eq!(
            file.decode,
            DecodeConfigToml {
                engine: Engine::EdgeLegacy,
                sigma_u: 0.31,
                llr_clip: 9.0,
                hold_dits: 5.0,
                fallback_hops: 9,
                noise_window_ms: 1600.0,
                noise_min_bias_db: 2.0,
                spectral_min_bias_db: 1.4,
                spectral_beta: 0.6,
                refine_bw_hz: 30.0,
                dur_sigma: 0.25,
                mark_insert_penalty: -1.4,
                beam: 10,
                lookahead_dits: 20.0,
                speed_alpha: 0.25,
                seed_units_hops: vec![8.0, 12.0, 17.0, 25.0, 37.0],
                conf_kappa: 5.5,
                ..DecodeConfigToml::default()
            }
        );
    }

    #[test]
    fn spec_v1_section9_keys_still_parse_and_are_not_rejected_as_unknown() {
        // Codex review, PR #161 (two rounds): `deny_unknown_fields` had
        // silently rejected any config file still using SPEC v1 §9's
        // pre-existing keys, even though v2 §7 documents its own keys as
        // additive over v1, not a replacement. Round 1 covered 5 keys;
        // round 2 added the 3 more that have a real, simple backing field
        // (`char_gap_dits`/`word_gap_dits`/`mu_ratio_bounds`/
        // `cluster_alpha` remain unexposed -- see `DecodeConfigToml`'s doc
        // comment). `hyst_frac` is MAN-103's replacement for v1's
        // `hyst_up`/`hyst_down` (no equivalent under the new additive-band
        // keying model, so the old pair is not accepted here).
        let file: DecodeConfigFile = toml::from_str(
            r#"
            [decode]
            timing_sigma = 0.30
            beam_width = 6
            debounce_ms = 15.0
            hyst_frac = 0.2
            tau_lo_ms = 450.0
            tau_hi_bounds_ms = [120.0, 380.0]
            flush_gap_dits = 9.0
            "#,
        )
        .unwrap();
        let expected = DecodeConfigToml {
            timing_sigma: 0.30,
            beam_width: 6,
            debounce_ms: 15.0,
            hyst_frac: 0.2,
            tau_lo_ms: 450.0,
            tau_hi_bounds_ms: [120.0, 380.0],
            flush_gap_dits: 9.0,
            ..DecodeConfigToml::default()
        };
        assert_eq!(file.decode, expected);

        let cfg = file.decode.into_decode_config();
        assert_eq!(cfg.beam.sigma, 0.30);
        assert_eq!(cfg.beam.width, 6);
        assert_eq!(cfg.demod.debounce_ms, 15.0);
        assert_eq!(cfg.demod.hyst_frac, 0.2);
        assert_eq!(cfg.demod.tau_lo_ms, 450.0);
        assert_eq!(cfg.demod.tau_hi_bounds_ms, (120.0, 380.0));
        assert_eq!(cfg.flush_gap_dits, 9.0);
    }

    /// MAN-619: the key parses, stays `None` by default (bit-identical
    /// decode), and flows into `DemodConfig` when set.
    #[test]
    fn tau_hi_decay_ms_parses_defaults_to_none_and_flows_through() {
        let absent: DecodeConfigFile = toml::from_str("").unwrap();
        assert_eq!(absent.decode.tau_hi_decay_ms, None);
        assert_eq!(
            absent
                .decode
                .clone()
                .into_decode_config()
                .demod
                .tau_hi_decay_ms,
            None
        );
        let set: DecodeConfigFile = toml::from_str("[decode]\ntau_hi_decay_ms = 3000.0\n").unwrap();
        assert_eq!(set.decode.tau_hi_decay_ms, Some(3000.0));
        let cfg = set.decode.into_decode_config();
        assert_eq!(cfg.demod.tau_hi_decay_ms, Some(3000.0));
        // An explicit `tau_hi_decay_ms` in an otherwise-default table does
        // not disturb the neighbouring demod keys.
        let default = DecodeConfig::default();
        assert_eq!(cfg.demod.tau_hi_bounds_ms, default.demod.tau_hi_bounds_ms);
        assert_eq!(cfg.demod.tau_lo_ms, default.demod.tau_lo_ms);
    }

    #[test]
    fn hsmm_engine_parses_permissively_at_this_layer() {
        // Engine::Hsmm has no CLI-level gate anywhere as of Task 11, but
        // this layer never depended on that gate to begin with -- it just
        // parses whatever `engine` value is given, letting the CALLER
        // (manta-cli's merge_cli_engine) apply SPEC v2 §7's
        // CLI-wins-when-given precedence over this file's value.
        let file: DecodeConfigFile = toml::from_str(
            r#"
            [decode]
            engine = "hsmm"
            "#,
        )
        .unwrap();
        assert_eq!(file.decode.engine, Engine::Hsmm);
    }

    #[test]
    fn unknown_key_in_decode_table_is_rejected() {
        let result: Result<DecodeConfigFile, _> = toml::from_str(
            r#"
            [decode]
            sigma_u = 0.25
            sigma_you = 0.25
            "#,
        );
        assert!(result.is_err(), "a typo'd key must not silently no-op");
    }

    #[test]
    fn into_decode_config_leaves_non_exposed_fields_at_their_defaults() {
        let cfg = DecodeConfigToml {
            sigma_u: 0.31,
            beam: 10,
            ..DecodeConfigToml::default()
        }
        .into_decode_config();
        let default = DecodeConfig::default();
        assert_eq!(cfg.evidence.sigma_u, 0.31);
        assert_eq!(cfg.hsmm.beam, 10);
        assert_eq!(cfg.evidence.tau_a_ms, default.evidence.tau_a_ms);
        assert_eq!(cfg.evidence.u_init_hops, default.evidence.u_init_hops);
        assert_eq!(cfg.noise.tau_ms, default.noise.tau_ms);
        assert_eq!(cfg.hsmm.u_min, default.hsmm.u_min);
        assert_eq!(cfg.hsmm.u_max, default.hsmm.u_max);
        assert_eq!(cfg.demod.tau_hi_init_ms, default.demod.tau_hi_init_ms);
        // flush_gap_dits/beam.width are exposed now (Codex review, PR #161)
        // but weren't overridden in this instance -- still equal defaults.
        assert_eq!(cfg.flush_gap_dits, default.flush_gap_dits);
        assert_eq!(cfg.beam.width, default.beam.width);
    }

    #[test]
    fn into_decode_config_keeps_the_runtime_speed_bank() {
        let file: DecodeConfigFile = toml::from_str("[decode]\n").unwrap();
        assert_eq!(
            file.decode.into_decode_config().speed_bank,
            DecodeConfig::default().speed_bank
        );
        let result: Result<DecodeConfigFile, _> = toml::from_str(
            r#"
            [decode]
            speed_bank = 3
            "#,
        );
        assert!(result.is_err(), "speed_bank is not a TOML option");
    }

    // ---- MAN-208: the [decode.refine] sub-table ----

    #[test]
    fn refine_defaults_round_trip() {
        // An absent sub-table is indistinguishable from the documented
        // defaults, on both the TOML and the runtime side.
        let absent: DecodeConfigFile = toml::from_str("").unwrap();
        assert_eq!(absent.decode.refine, RefineConfigToml::default());
        assert_eq!(
            absent.decode.into_decode_config().refine,
            RefineConfig::default()
        );
        let explicit: DecodeConfigFile = toml::from_str(
            "[decode.refine]\nenabled = true\nlookback_secs = 10.0\n\
             max_refinements_per_episode = 2\nreplay_hops_per_batch = 1500\nbacklog = 16\n",
        )
        .unwrap();
        assert_eq!(explicit.decode.refine, RefineConfigToml::default());
        // `enabled = false` parses and flows through: the causal baseline.
        let off: DecodeConfigFile = toml::from_str("[decode.refine]\nenabled = false\n").unwrap();
        assert!(!off.decode.into_decode_config().refine.enabled);
    }

    #[test]
    fn refine_section_parses_and_rejects_out_of_range() {
        let cfg: DecodeConfigFile = toml::from_str(
            "[decode.refine]\nenabled = true\nlookback_secs = 8.0\n\
             max_refinements_per_episode = 2\nreplay_hops_per_batch = 750\nbacklog = 8\n",
        )
        .unwrap();
        let refine = cfg.decode.into_decode_config().refine;
        assert_eq!(
            refine,
            RefineConfig {
                enabled: true,
                lookback_secs: 8.0,
                max_refinements_per_episode: 2,
                replay_hops_per_batch: 750,
                backlog: 8,
                learned: crate::decoder::LearnedMode::Off,
                learned_weights: None,
                learned_admit_below: 0.5,
            }
        );
        assert_eq!(refine.validate(), Ok(()));
        // The plan's documented out-of-range shape and note.
        let bad = RefineConfig {
            lookback_secs: 0.5,
            ..RefineConfig::default()
        };
        assert_eq!(
            bad.validate().unwrap_err(),
            "invalid value: decode.refine.lookback_secs = 0.5\n  note: must be 0 (off) or 4.0..=10.0 seconds"
        );
        assert!(RefineConfig {
            lookback_secs: 0.0,
            ..RefineConfig::default()
        }
        .validate()
        .is_ok());
        for bad in [
            RefineConfig {
                max_refinements_per_episode: 5,
                ..RefineConfig::default()
            },
            RefineConfig {
                replay_hops_per_batch: 0,
                ..RefineConfig::default()
            },
            RefineConfig {
                backlog: 0,
                ..RefineConfig::default()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?} must be rejected");
        }
        // An unknown key in the sub-table fails as every unknown key does.
        assert!(toml::from_str::<DecodeConfigFile>("[decode.refine]\nnope = 1\n").is_err());
    }

    /// MAN-645 (AC12): the three learned keys default to off/none/0.5, and
    /// parse with their values flowing through to the runtime table.
    #[test]
    fn learned_keys_default_to_off() {
        let absent: DecodeConfigFile = toml::from_str("").unwrap();
        assert_eq!(
            absent.decode.refine,
            RefineConfigToml {
                learned: crate::decoder::LearnedMode::Off,
                learned_weights: None,
                learned_admit_below: 0.5,
                ..RefineConfigToml::default()
            }
        );
        assert_eq!(
            absent.decode.into_decode_config().refine,
            RefineConfig::default()
        );
        let set: DecodeConfigFile = toml::from_str(
            "[decode.refine]\nlearned = \"observe\"\n\
             learned_weights = \"/opt/manta/models/cwn-b1.mlw\"\n\
             learned_admit_below = 0.7\n",
        )
        .unwrap();
        assert_eq!(
            set.decode.refine,
            RefineConfigToml {
                learned: crate::decoder::LearnedMode::Observe,
                learned_weights: Some("/opt/manta/models/cwn-b1.mlw".into()),
                learned_admit_below: 0.7,
                ..RefineConfigToml::default()
            }
        );
        let refine = set.decode.into_decode_config().refine;
        assert_eq!(refine.learned, crate::decoder::LearnedMode::Observe);
        assert_eq!(
            refine.learned_weights,
            Some("/opt/manta/models/cwn-b1.mlw".into())
        );
        assert_eq!(refine.learned_admit_below, 0.7);
        // `learned = "off"` with weights set still parses: the keys are
        // independent, and only `validate` couples apply to weights.
        let off: DecodeConfigFile = toml::from_str(
            "[decode.refine]\nlearned = \"off\"\n\
             learned_weights = \"/opt/manta/models/cwn-b1.mlw\"\n\
             learned_admit_below = 1.0\n",
        )
        .unwrap();
        assert_eq!(
            off.decode.into_decode_config().refine,
            RefineConfig {
                learned_weights: Some("/opt/manta/models/cwn-b1.mlw".into()),
                learned_admit_below: 1.0,
                ..RefineConfig::default()
            }
        );
    }

    /// MAN-645 (AC12): an unknown `learned` variant is refused with
    /// serde's own message naming the legal ones.
    #[test]
    fn learned_mode_rejects_unknown_values() {
        let err = toml::from_str::<DecodeConfigFile>("[decode.refine]\nlearned = \"on\"\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("unknown variant `on`, expected one of `off`, `observe`, `apply`"),
            "{err}"
        );
    }
}
