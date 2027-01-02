//! MAN-680: an agreement ensemble of decoder settings, configured.
//!
//! The main config's own `[decode]`, `[detector]` and `[spot]` settings are
//! the first member, `primary`. Each other member is a profile's settings:
//! its `[decode]`, its `[detector]` and the `[spot]` tuning keys in
//! [`SpotTuning`] (plan D2). Operator lists, reference tables and every
//! other setting come from the main config and apply to every member.
//!
//! Members whose `[detector]` and `[decode]` settings match share one
//! decoder group, and so one track manager (plan D3). [`decoder_groups`]
//! assigns the groups.
//!
//! See `docs/DECISIONS` (MAN-680) and `manta_spot::ensemble` for the
//! agreement rule itself.

use crate::{track::DetectorConfig, PipelineConfig};
use manta_decode::decoder::DecodeConfig;

/// The `[spot]` keys a member profile contributes (plan D2): the validator's
/// tuning, never its lists or reference tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpotTuning {
    pub validation_level: manta_spot::ValidationLevel,
    pub repetition_fusion: bool,
    pub resegment: bool,
    pub repetition_count: manta_spot::RepetitionCount,
    pub station_memory_s: u32,
    pub station_memory_unlisted_copies: u32,
    pub bust_suppression: bool,
    pub signoff_self_id_copies: u32,
    pub known_call_copies: u32,
    /// `[spot] heard_call_copies` (MAN-618).
    pub heard_call_copies: u32,
    pub misread_hold: bool,
    pub contest_names: bool,
}

/// One ensemble member besides `primary`.
#[derive(Debug, Clone)]
pub struct EnsembleMember {
    /// The member's label in reports and metrics. Never `primary`.
    pub name: String,
    pub decode: DecodeConfig,
    pub detector: DetectorConfig,
    pub spot: SpotTuning,
}

/// The `[ensemble]` table's runtime form.
#[derive(Debug, Clone)]
pub struct EnsembleConfig {
    /// Distinct members, `primary` included, that must spot a call before it
    /// is canonical.
    pub agree: usize,
    /// Furthest a report may sit from its cluster's first report, in Hz.
    pub freq_hz: f64,
    /// Furthest a report may sit from its cluster's latest report, in
    /// seconds.
    pub window_s: u32,
    /// The members besides `primary`, in config order.
    pub members: Vec<EnsembleMember>,
}

/// The fixed label of the main config's own settings (plan D1).
pub const PRIMARY: &str = "primary";

impl PipelineConfig {
    /// The `[spot]` tuning keys this config holds (plan D2).
    pub fn spot_tuning(&self) -> SpotTuning {
        SpotTuning {
            validation_level: self.validation_level,
            repetition_fusion: self.repetition_fusion,
            resegment: self.resegment,
            repetition_count: self.repetition_count,
            station_memory_s: self.station_memory_s,
            station_memory_unlisted_copies: self.station_memory_unlisted_copies,
            bust_suppression: self.bust_suppression,
            signoff_self_id_copies: self.signoff_self_id_copies,
            known_call_copies: self.known_call_copies,
            heard_call_copies: self.heard_call_copies,
            misread_hold: self.misread_hold,
            contest_names: self.contest_names,
        }
    }

    /// This config with `tuning`'s `[spot]` keys in place of its own.
    pub fn with_spot_tuning(mut self, tuning: SpotTuning) -> Self {
        let SpotTuning {
            validation_level,
            repetition_fusion,
            resegment,
            repetition_count,
            station_memory_s,
            station_memory_unlisted_copies,
            bust_suppression,
            signoff_self_id_copies,
            known_call_copies,
            heard_call_copies,
            misread_hold,
            contest_names,
        } = tuning;
        self.validation_level = validation_level;
        self.repetition_fusion = repetition_fusion;
        self.resegment = resegment;
        self.repetition_count = repetition_count;
        self.station_memory_s = station_memory_s;
        self.station_memory_unlisted_copies = station_memory_unlisted_copies;
        self.bust_suppression = bust_suppression;
        self.signoff_self_id_copies = signoff_self_id_copies;
        self.known_call_copies = known_call_copies;
        self.heard_call_copies = heard_call_copies;
        self.misread_hold = misread_hold;
        self.contest_names = contest_names;
        self
    }

    /// Member `k`'s whole config: `primary` (k = 0) is this config, and
    /// member `k >= 1` is this config with `ensemble.members[k - 1]`'s
    /// decode, detector and tuning. The clone carries no ensemble, so a
    /// member decodes as a single config would.
    ///
    /// # Panics
    ///
    /// When `k` is past the last member, or `k >= 1` without an ensemble.
    pub fn member_config(&self, k: usize) -> PipelineConfig {
        let mut cfg = self.clone();
        cfg.ensemble = None;
        if k == 0 {
            return cfg;
        }
        let ensemble = self
            .ensemble
            .as_ref()
            .expect("member_config: members past primary need an ensemble");
        let member = &ensemble.members[k - 1];
        cfg.decode = member.decode.clone();
        cfg.detector = member.detector;
        cfg.with_spot_tuning(member.spot)
    }

    /// Members, `primary` included: 1 without an ensemble.
    pub fn member_count(&self) -> usize {
        1 + self.ensemble.as_ref().map_or(0, |e| e.members.len())
    }

    /// Member `k`'s label: `primary` for k = 0.
    ///
    /// # Panics
    ///
    /// When `k` is past the last member.
    pub fn member_name(&self, k: usize) -> &str {
        if k == 0 {
            return PRIMARY;
        }
        let ensemble = self
            .ensemble
            .as_ref()
            .expect("member_name: members past primary need an ensemble");
        &ensemble.members[k - 1].name
    }
}

/// A decoder group index per member, `primary` first (plan D3). Members
/// whose `[detector]` settings are equal and whose `[decode]` settings are
/// [`DecodeConfig::same_settings`] share a group, so they share one track
/// manager. Groups are numbered in order of first appearance, so `primary`
/// is always group 0. Without an ensemble the result is `[0]`.
pub fn decoder_groups(cfg: &PipelineConfig) -> Vec<usize> {
    let mut firsts: Vec<(DetectorConfig, &DecodeConfig)> = Vec::new();
    let mut groups = Vec::with_capacity(cfg.member_count());
    let members = std::iter::once((cfg.detector, &cfg.decode)).chain(
        cfg.ensemble
            .iter()
            .flat_map(|e| e.members.iter().map(|m| (m.detector, &m.decode))),
    );
    for (detector, decode) in members {
        let found = firsts
            .iter()
            .position(|(d, c)| *d == detector && c.same_settings(decode));
        groups.push(found.unwrap_or_else(|| {
            firsts.push((detector, decode));
            firsts.len() - 1
        }));
    }
    groups
}

/// MAN-729: one member's part of an ensemble decode's report.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberReport {
    /// The member's label: `primary` for the main config's own settings.
    pub name: String,
    /// The member's decoder group ([`decoder_groups`]); members of one
    /// group share one track manager, so their spots share track ids.
    pub decoder_group: usize,
    /// The member's own validator output, in the order it emitted it,
    /// before agreement. Equal to a single-config decode of the member's
    /// settings, except that `trackId` carries the group's id offset.
    pub spots: Vec<manta_spot::Spot>,
}

/// MAN-729: what an ensemble decode adds to its report (`ensemble` in its
/// JSON, listed in docs/CLI-JSON.md). The report's top-level `spots` are
/// the agreement stage's output; this holds the rule and every member's
/// own spots.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnsembleReport {
    pub agree: usize,
    pub freq_hz: f64,
    pub window_s: u32,
    /// `primary` first, then the members in config order.
    pub members: Vec<MemberReport>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn member(name: &str, edit: impl FnOnce(&mut PipelineConfig)) -> EnsembleMember {
        let mut cfg = PipelineConfig::default();
        edit(&mut cfg);
        EnsembleMember {
            name: name.to_string(),
            decode: cfg.decode.clone(),
            detector: cfg.detector,
            spot: cfg.spot_tuning(),
        }
    }

    /// The plan's stand-ins: `v10dw` changes `[spot]` keys and the
    /// detector's neighbour mask; `v11dw` changes only more `[spot]` keys.
    fn stand_ins() -> PipelineConfig {
        let v10 = |c: &mut PipelineConfig| {
            c.resegment = true;
            c.repetition_fusion = true;
            c.detector.neighbour_mask = true;
        };
        let v11 = |c: &mut PipelineConfig| {
            v10(c);
            c.repetition_count = manta_spot::RepetitionCount::EveryCopy;
            c.station_memory_s = 600;
            c.bust_suppression = true;
            c.known_call_copies = 2;
        };
        PipelineConfig {
            ensemble: Some(Arc::new(EnsembleConfig {
                agree: 2,
                freq_hz: 150.0,
                window_s: 120,
                members: vec![member("v10dw", v10), member("v11dw", v11)],
            })),
            ..PipelineConfig::default()
        }
    }

    /// MAN-680 (AC5, D3): members that differ only in `[spot]` keys share a
    /// decoder group, and a member identical to `primary` shares group 0.
    #[test]
    fn spot_only_members_share_one_decoder_group() {
        let mut cfg = stand_ins();
        assert_eq!(decoder_groups(&cfg), vec![0, 1, 1]);

        let mut ensemble = (**cfg.ensemble.as_ref().unwrap()).clone();
        ensemble.members.push(member("same", |_| {}));
        ensemble.members.push(member("hsmm", |c| {
            c.decode.engine = manta_decode::decoder::Engine::Hsmm;
        }));
        cfg.ensemble = Some(Arc::new(ensemble));
        assert_eq!(decoder_groups(&cfg), vec![0, 1, 1, 0, 2]);

        assert_eq!(decoder_groups(&PipelineConfig::default()), vec![0]);
    }

    /// MAN-680 (D2): a member's config is the main config with the member's
    /// decode, detector and tuning, and carries no ensemble of its own.
    #[test]
    fn member_config_takes_the_members_settings_and_keeps_the_rest() {
        let mut cfg = stand_ins();
        cfg.allowlist = vec!["K9JB".to_string()];
        cfg.freq_correction_ppm = 1.5;

        let primary = cfg.member_config(0);
        assert!(primary.ensemble.is_none());
        assert_eq!(primary.spot_tuning(), cfg.spot_tuning());
        assert_eq!(primary.detector, cfg.detector);

        let v11 = cfg.member_config(2);
        assert!(v11.ensemble.is_none());
        assert!(v11.detector.neighbour_mask);
        assert_eq!(v11.station_memory_s, 600);
        assert_eq!(v11.repetition_count, manta_spot::RepetitionCount::EveryCopy);
        assert_eq!(
            v11.allowlist, cfg.allowlist,
            "lists come from the main config"
        );
        assert_eq!(v11.freq_correction_ppm, cfg.freq_correction_ppm);

        assert_eq!(cfg.member_count(), 3);
        assert_eq!(
            (0..3).map(|k| cfg.member_name(k)).collect::<Vec<_>>(),
            vec!["primary", "v10dw", "v11dw"]
        );
        assert_eq!(PipelineConfig::default().member_count(), 1);
    }

    /// MAN-680 (D2): `with_spot_tuning` round-trips every tuning key.
    #[test]
    fn spot_tuning_round_trips_every_key() {
        let tuning = SpotTuning {
            validation_level: manta_spot::ValidationLevel::default(),
            repetition_fusion: true,
            resegment: true,
            repetition_count: manta_spot::RepetitionCount::EveryCopy,
            station_memory_s: 600,
            station_memory_unlisted_copies: 3,
            bust_suppression: true,
            signoff_self_id_copies: 2,
            known_call_copies: 2,
            heard_call_copies: 4,
            misread_hold: true,
            contest_names: true,
        };
        let cfg = PipelineConfig::default().with_spot_tuning(tuning);
        assert_eq!(cfg.spot_tuning(), tuning);
        assert_ne!(PipelineConfig::default().spot_tuning(), tuning);
    }
}
