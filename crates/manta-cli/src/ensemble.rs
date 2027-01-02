//! MAN-729: the `[ensemble]` table's member profiles. `config::load` checks
//! the table itself and never opens a profile (plan P4); the commands that
//! apply the table (`decode` and `config check`) read the profiles here,
//! after the main config's own prior exists (plan P3).

use crate::config::{EnsembleFile, Loaded};
use crate::resolve::SpotResolved;
use anyhow::{anyhow, bail, Context, Result};
use manta_decode::decoder::DecodeConfig;
use manta_engine::ensemble::{EnsembleConfig, EnsembleMember, SpotTuning};
use manta_engine::{DetectorConfig, PipelineConfig};

/// The `[spot]` keys naming operator lists and reference tables. A profile
/// may not set them: every member uses the main config's (plan D2).
const LIST_KEYS: &[&str] = &[
    "allowlist",
    "blocklist_path",
    "notch_path",
    "cty_path",
    "scp_path",
    "calls_heard_path",
    "refresh_lists",
    "list_cache_dir",
    "cty_url",
    "scp_url",
    "pattern_url",
    "cty_sha256",
    "scp_sha256",
    "pattern_path",
    // MAN-673: the active-calls snapshot is a reference list, read from
    // the main config (and loaded for every member that sets misread_hold).
    "active_calls_path",
];

/// The tables a profile contributes; any other table it holds is noted.
const PROFILE_TABLES: &[&str] = &["decode", "detector", "spot"];

/// One member's settings, read from its profile.
#[derive(Debug, Clone)]
pub(crate) struct MemberProfile {
    pub name: String,
    pub decode: DecodeConfig,
    pub detector: DetectorConfig,
    pub spot: SpotTuning,
}

/// The `[spot]` tuning keys a loaded profile holds.
fn spot_tuning(loaded: &Loaded) -> SpotTuning {
    let spot = &loaded.spot;
    SpotTuning {
        validation_level: spot.validation_level,
        repetition_fusion: spot.repetition_fusion,
        resegment: spot.resegment,
        repetition_count: spot.repetition_count,
        station_memory_s: spot.station_memory_s,
        station_memory_unlisted_copies: spot.station_memory_unlisted_copies,
        bust_suppression: spot.bust_suppression,
        signoff_self_id_copies: spot.signoff_self_id_copies,
        known_call_copies: spot.known_call_copies,
        misread_hold: spot.misread_hold,
        contest_names: spot.contest_names,
    }
}

/// Reads every member's profile (plan P4, P6). `None` without `[ensemble]`.
/// A profile's own load errors keep their text behind a
/// `[[ensemble.member]] "<name>": ` prefix; a profile's tables other than
/// `[decode]`, `[detector]` and `[spot]` are noted on stderr.
pub(crate) fn load_profiles(loaded: &Loaded) -> Result<Option<Vec<MemberProfile>>> {
    let Some(file) = &loaded.ensemble else {
        return Ok(None);
    };
    let mut profiles = Vec::with_capacity(file.members.len());
    for member in &file.members {
        let (profile, note) = load_profile(&member.name, &member.profile)?;
        if let Some(note) = note {
            crate::errln!("{note}");
        }
        profiles.push(profile);
    }
    Ok(Some(profiles))
}

/// One profile and its "ignores" note, if any.
fn load_profile(name: &str, path: &std::path::Path) -> Result<(MemberProfile, Option<String>)> {
    let context = format!("[[ensemble.member]] {}", crate::fmt::quoted(name));
    let loaded = crate::config::load(Some(path), crate::config::Env::Ignore)
        .with_context(|| context.clone())?;
    let shown = path.display();
    if loaded.ensemble.is_some() || loaded.present.contains("ensemble") {
        bail!("{context}: {shown} has its own [ensemble] table; profiles cannot nest");
    }
    if let Some(spot) = loaded.raw.get("spot").and_then(toml::Value::as_table) {
        if let Some(key) = LIST_KEYS.iter().find(|k| spot.contains_key(**k)) {
            bail!(
                "{context}: {shown} sets [spot] {key}; operator lists and reference tables come \
                 from the main config"
            );
        }
    }
    let ignored: Vec<&str> = loaded
        .present
        .iter()
        .map(String::as_str)
        .filter(|t| !PROFILE_TABLES.contains(t))
        .collect();
    let note = (!ignored.is_empty()).then(|| {
        format!(
            "note: {context} ignores [{}] from {shown}",
            ignored.join("], [")
        )
    });
    let decode = crate::merge_cli_prior(None, loaded.decode.clone(), &shown.to_string())
        .with_context(|| context.clone())?;
    // MAN-868: no command-line flag reaches a member's `[decode.refine]`,
    // so its learned keys are final here and get the full check.
    decode
        .refine
        .validate()
        .map_err(|note| anyhow!("[decode.refine] {note} in {}", loaded.origin))
        .with_context(|| context.clone())?;
    Ok((
        MemberProfile {
            name: name.to_string(),
            decode,
            detector: loaded.detector,
            spot: spot_tuning(&loaded),
        },
        note,
    ))
}

/// Builds `cfg.ensemble` from the table and its profiles (plan P3). Run it
/// after the main config's prior, `emit_key_transitions` and the
/// `--without` switches are final: a member copies `emit_key_transitions`
/// and the decode switches `turn_recheck` (MAN-755), `prefix_gap`,
/// `short_breaks`, `adjacent_cap`, `turn_gap_check` and
/// `restore_final_element` (MAN-825), and holds the main config's prior
/// `Arc` when both have the prior on with the same weight, so equal
/// settings share a decoder group. Any other enabled prior is built from
/// the same reference lists and calls-heard file, once per distinct
/// `[decode]` setting: members whose `[decode]` matches share that prior
/// `Arc`, so they share a decoder group too (`same_settings` compares the
/// prior by pointer).
pub(crate) fn attach(
    cfg: &mut PipelineConfig,
    file: &EnsembleFile,
    profiles: Vec<MemberProfile>,
    spot: &SpotResolved,
    lists: Option<std::sync::Arc<manta_engine::ReferenceLists>>,
) -> Result<()> {
    let mut members = Vec::with_capacity(profiles.len());
    // Each built prior, keyed by its member's `[decode]` without the prior.
    let mut built: Vec<(DecodeConfig, DecodeConfig)> = Vec::new();
    // MAN-645: each learned reader a member loaded, keyed by its weights
    // path, so members naming one file share one reader.
    type Readers = Vec<(
        Option<std::path::PathBuf>,
        std::sync::Arc<dyn manta_decode::learned::Reader>,
    )>;
    let mut readers: Readers = Vec::new();
    for profile in profiles {
        let mut decode = profile.decode;
        decode.emit_key_transitions = cfg.decode.emit_key_transitions;
        // MAN-755: `--without turn-recheck` reaches every member too.
        decode.turn_recheck = cfg.decode.turn_recheck;
        // MAN-825: and so does every other decode switch. The validator
        // switches reach members through `PipelineConfig::member_config`,
        // which clones the main config.
        decode.prefix_gap = cfg.decode.prefix_gap;
        decode.short_breaks = cfg.decode.short_breaks;
        decode.adjacent_cap = cfg.decode.adjacent_cap;
        decode.turn_gap_check = cfg.decode.turn_gap_check;
        decode.restore_final_element = cfg.decode.restore_final_element;
        decode.prior = None;
        if decode.prior_enabled {
            if cfg.decode.prior_enabled && cfg.decode.prior_weight == decode.prior_weight {
                decode.prior = cfg.decode.prior.clone();
            } else if let Some((_, earlier)) =
                built.iter().find(|(key, _)| key.same_settings(&decode))
            {
                decode.prior = earlier.prior.clone();
            } else {
                let key = decode.clone();
                let mut own = cfg.clone();
                own.ensemble = None;
                own.decode = decode.clone();
                crate::attach_language_prior(&mut own, spot, lists.clone()).with_context(|| {
                    format!("[[ensemble.member]] {}", crate::fmt::quoted(&profile.name))
                })?;
                decode.prior = own.decode.prior;
                built.push((key, decode.clone()));
            }
        }
        // MAN-645: a member's own `[decode.refine] learned` gets its
        // reader here, beside its prior, so no member's scheduler runs a
        // learned mode with no reader. The main config's reader, or an
        // earlier member's, is shared when the weights file is the same,
        // so equal settings still share a decoder group (`same_settings`
        // compares the reader by pointer).
        decode.learned_reader = None;
        if decode.refine.learned != manta_decode::decoder::LearnedMode::Off {
            let path = decode.refine.learned_weights.clone();
            let shared = if cfg.decode.learned_reader.is_some()
                && cfg.decode.refine.learned_weights == path
            {
                cfg.decode.learned_reader.clone()
            } else {
                readers
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map(|(_, r)| r.clone())
            };
            match shared {
                Some(reader) => decode.learned_reader = Some(reader),
                None => {
                    let origin =
                        format!("[[ensemble.member]] {}", crate::fmt::quoted(&profile.name));
                    crate::attach_learned_reader(&mut decode, &origin)
                        .with_context(|| origin.clone())?;
                    if let Some(reader) = &decode.learned_reader {
                        readers.push((path, reader.clone()));
                    }
                }
            }
        }
        members.push(EnsembleMember {
            name: profile.name,
            decode,
            detector: profile.detector,
            spot: profile.spot,
        });
    }
    // MAN-673: the main config reads the active-calls snapshot only with its
    // own `misread_hold` on; a member that turns `misread_hold` on needs it
    // too, from the main config's `active_calls_path`.
    if cfg.active_calls.is_none() && members.iter().any(|m| m.spot.misread_hold) {
        if let Some(path) = &spot.active_calls_path {
            cfg.active_calls = manta_spot::ActiveCalls::load(path)
                .with_context(|| format!("reading active calls file {}", path.display()))?
                .map(std::sync::Arc::new);
        }
    }
    cfg.ensemble = Some(std::sync::Arc::new(EnsembleConfig {
        agree: file.agree,
        freq_hz: file.freq_hz,
        window_s: file.window_s,
        members,
    }));
    Ok(())
}

/// MAN-729 (P5): `[ensemble]` runs on the multi-input runner only. One
/// `[input]` table, a one-entry `[[input]]` array, or a source flag over
/// several entries all resolve to the single-input runner.
pub(crate) fn refuse_single_input(
    loaded: &Loaded,
    resolved: &crate::resolve::Resolved,
) -> Result<()> {
    if loaded.ensemble.is_some() && resolved.inputs.is_empty() {
        bail!("[ensemble] runs only with two or more inputs; a single input runs without it");
    }
    Ok(())
}

/// `manta config check`'s `ensemble:` line for `cfg` (built by [`attach`]).
pub(crate) fn summary_line(cfg: &PipelineConfig, file: &EnsembleFile) -> String {
    let groups = manta_engine::ensemble::decoder_groups(cfg);
    let distinct = groups.iter().max().map_or(1, |g| g + 1);
    let members: Vec<String> = std::iter::once(manta_engine::ensemble::PRIMARY.to_string())
        .chain(
            file.members
                .iter()
                .map(|m| format!("{}({})", m.name, m.profile.display())),
        )
        .collect();
    format!(
        "ensemble: agree={} freq_hz={} window_s={} members={} decoder_groups={distinct}",
        file.agree,
        file.freq_hz,
        file.window_s,
        members.join(",")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    fn main_with(dir: &std::path::Path, profile_body: Option<&str>) -> Loaded {
        if let Some(body) = profile_body {
            write(dir, "v11dw.toml", body);
        }
        let main = write(
            dir,
            "main.toml",
            "[ensemble]\nmember = [{ name = \"v11dw\", profile = \"v11dw.toml\" }]\n",
        );
        crate::config::load(Some(&main), crate::config::Env::Ignore).unwrap()
    }

    fn err_of(loaded: &Loaded) -> String {
        format!("{:#}", load_profiles(loaded).unwrap_err())
    }

    #[test]
    fn a_missing_profile_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = main_with(dir.path(), None);
        let err = err_of(&loaded);
        let path = dir.path().join("v11dw.toml");
        assert!(
            err.starts_with(&format!(
                "[[ensemble.member]] \"v11dw\": reading config file {}",
                path.display()
            )),
            "{err}"
        );
    }

    /// MAN-868 (AC5): no flag reaches a member's `[decode.refine]`, so a
    /// member profile that names a learned mode without weights is still
    /// refused when it loads, with the text it had before.
    #[test]
    fn a_profile_with_a_learned_mode_and_no_weights_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = main_with(dir.path(), Some("[decode.refine]\nlearned = \"observe\"\n"));
        let err = err_of(&loaded);
        assert!(
            err.starts_with(
                "[[ensemble.member]] \"v11dw\": [decode.refine] learned = \"observe\" needs \
                 learned_weights, the path of a .mlw weights file in "
            ),
            "{err}"
        );
        assert!(err.ends_with("v11dw.toml"), "{err}");
    }

    #[test]
    fn a_profile_setting_a_list_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = main_with(dir.path(), Some("[spot]\nscp_path = \"MASTER.SCP\"\n"));
        let path = dir.path().join("v11dw.toml");
        assert_eq!(
            err_of(&loaded),
            format!(
                "[[ensemble.member]] \"v11dw\": {} sets [spot] scp_path; operator lists and \
                 reference tables come from the main config",
                path.display()
            )
        );
    }

    /// Every `[spot]` key the loader accepts is either a list key or one
    /// of the eleven tuning keys, so no profile key is silently dropped.
    #[test]
    fn a_profile_setting_any_list_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = main_with(dir.path(), Some("[spot]\nrefresh_lists = false\n"));
        assert!(
            err_of(&loaded).contains("sets [spot] refresh_lists; operator lists"),
            "{}",
            err_of(&loaded)
        );
        let probe = crate::test_support::write_temp_file(b"[spot]\n__probe__ = 1\n");
        let err = format!(
            "{:#}",
            crate::config::load(Some(probe.path()), crate::config::Env::Ignore).unwrap_err()
        );
        let accepted: std::collections::BTreeSet<String> = regex::Regex::new(r"`([a-z0-9_]+)`")
            .unwrap()
            .captures_iter(err.split_once("expected one of").unwrap().1)
            .map(|c| c[1].to_string())
            .collect();
        let tuning = [
            "validation_level",
            "repetition_fusion",
            "resegment",
            "repetition_count",
            "station_memory_s",
            "station_memory_unlisted_copies",
            "bust_suppression",
            "signoff_self_id_copies",
            "known_call_copies",
            "misread_hold",
            "contest_names",
        ];
        let covered: std::collections::BTreeSet<String> = LIST_KEYS
            .iter()
            .chain(tuning.iter())
            .map(|k| k.to_string())
            .collect();
        assert_eq!(covered, accepted);
    }

    #[test]
    fn a_profile_with_its_own_ensemble_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "inner.toml", "");
        let loaded = main_with(
            dir.path(),
            Some("[ensemble]\nmember = [{ name = \"x\", profile = \"inner.toml\" }]\n"),
        );
        let path = dir.path().join("v11dw.toml");
        assert_eq!(
            err_of(&loaded),
            format!(
                "[[ensemble.member]] \"v11dw\": {} has its own [ensemble] table; profiles \
                 cannot nest",
                path.display()
            )
        );
    }

    #[test]
    fn a_profiles_other_tables_are_noted() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "v11dw.toml",
            "[server]\nstation_callsign = \"W1AW\"\n[input]\ntype = \"audio\"\n\
             [spot]\nresegment = true\n[detector]\nneighbour_mask = true\n",
        );
        let (profile, note) = load_profile("v11dw", &path).unwrap();
        assert_eq!(
            note.as_deref(),
            Some(
                format!(
                    "note: [[ensemble.member]] \"v11dw\" ignores [input], [server] from {}",
                    path.display()
                )
                .as_str()
            )
        );
        assert!(profile.spot.resegment);
        let (_, none) = load_profile("v10dw", &write(dir.path(), "v10dw.toml", "")).unwrap();
        assert_eq!(none, None);
    }

    fn main_config(prior: bool) -> (PipelineConfig, SpotResolved) {
        let loaded = crate::test_support::loaded_from(if prior {
            "[decode]\nprior = \"on\"\n"
        } else {
            ""
        });
        let spot =
            crate::resolve::resolve_spot(Vec::new(), None, None, None, None, None, &loaded.spot);
        let (mut cfg, _) =
            crate::build_pipeline_config(0.0, &spot, loaded.detector, loaded.decode.engine)
                .unwrap();
        cfg.decode = loaded.decode.clone();
        crate::attach_language_prior(&mut cfg, &spot, None).unwrap();
        (cfg, spot)
    }

    fn file(names: &[&str]) -> EnsembleFile {
        EnsembleFile {
            agree: 2,
            freq_hz: 150.0,
            window_s: 120,
            members: names
                .iter()
                .map(|n| crate::config::EnsembleMemberFile {
                    name: n.to_string(),
                    profile: std::path::PathBuf::from(format!("{n}.toml")),
                })
                .collect(),
        }
    }

    fn profile(name: &str, decode: DecodeConfig, cfg: &PipelineConfig) -> MemberProfile {
        MemberProfile {
            name: name.to_string(),
            decode,
            detector: cfg.detector,
            spot: cfg.spot_tuning(),
        }
    }

    #[test]
    fn a_member_with_the_main_configs_prior_settings_reuses_its_prior() {
        let (mut cfg, spot) = main_config(true);
        let main_prior = cfg.decode.prior.clone().expect("the main config's prior");
        assert!(cfg.decode.prior_enabled);
        let same = DecodeConfig {
            prior: None,
            ..cfg.decode.clone()
        };
        let heavier = DecodeConfig {
            prior: None,
            prior_weight: cfg.decode.prior_weight * 2.0,
            ..cfg.decode.clone()
        };
        let off = DecodeConfig {
            prior: None,
            prior_enabled: false,
            ..cfg.decode.clone()
        };
        let profiles = vec![
            profile("same", same, &cfg),
            profile("heavier", heavier, &cfg),
            profile("off", off, &cfg),
        ];
        attach(
            &mut cfg,
            &file(&["same", "heavier", "off"]),
            profiles,
            &spot,
            None,
        )
        .unwrap();
        let members = &cfg.ensemble.as_ref().unwrap().members;
        assert!(std::sync::Arc::ptr_eq(
            members[0].decode.prior.as_ref().unwrap(),
            &main_prior
        ));
        assert!(!std::sync::Arc::ptr_eq(
            members[1].decode.prior.as_ref().unwrap(),
            &main_prior
        ));
        assert!(members[2].decode.prior.is_none());
        assert_eq!(
            manta_engine::ensemble::decoder_groups(&cfg),
            vec![0, 0, 1, 2]
        );
    }

    /// Two members with the same `[decode]`, the prior on at a weight the
    /// main config does not use, share one built prior and so one decoder
    /// group; a third with another weight gets its own.
    #[test]
    fn members_with_equal_prior_settings_share_one_built_prior() {
        let (mut cfg, spot) = main_config(false);
        assert!(!cfg.decode.prior_enabled);
        let on = DecodeConfig {
            prior: None,
            prior_enabled: true,
            ..cfg.decode.clone()
        };
        let heavier = DecodeConfig {
            prior_weight: on.prior_weight * 2.0,
            ..on.clone()
        };
        let profiles = vec![
            profile("v10dw", on.clone(), &cfg),
            profile("v11dw", on, &cfg),
            profile("heavier", heavier, &cfg),
        ];
        attach(
            &mut cfg,
            &file(&["v10dw", "v11dw", "heavier"]),
            profiles,
            &spot,
            None,
        )
        .unwrap();
        let members = &cfg.ensemble.as_ref().unwrap().members;
        assert!(std::sync::Arc::ptr_eq(
            members[0].decode.prior.as_ref().unwrap(),
            members[1].decode.prior.as_ref().unwrap()
        ));
        assert!(!std::sync::Arc::ptr_eq(
            members[0].decode.prior.as_ref().unwrap(),
            members[2].decode.prior.as_ref().unwrap()
        ));
        assert_eq!(
            manta_engine::ensemble::decoder_groups(&cfg),
            vec![0, 1, 1, 2]
        );
    }

    #[test]
    fn members_copy_the_main_configs_key_transitions() {
        let (mut cfg, spot) = main_config(false);
        let own = DecodeConfig {
            emit_key_transitions: false,
            ..cfg.decode.clone()
        };
        cfg.decode.emit_key_transitions = true;
        let profiles = vec![profile("v10dw", own, &cfg)];
        attach(&mut cfg, &file(&["v10dw"]), profiles, &spot, None).unwrap();
        let members = &cfg.ensemble.as_ref().unwrap().members;
        assert!(members[0].decode.emit_key_transitions);
        assert_eq!(manta_engine::ensemble::decoder_groups(&cfg), vec![0, 0]);
    }

    /// MAN-825 AC10: every decode switch `--without` clears reaches each
    /// member's `DecodeConfig`, and member pipelines inherit the validator
    /// switches from the main `PipelineConfig`.
    #[test]
    fn members_copy_the_without_switches() {
        let (mut cfg, spot) = main_config(false);
        let own = cfg.decode.clone();
        cfg.decode.turn_recheck = false;
        cfg.decode.prefix_gap = false;
        cfg.decode.short_breaks = false;
        cfg.decode.adjacent_cap = false;
        cfg.decode.turn_gap_check = false;
        cfg.decode.restore_final_element = false;
        cfg.split_copies = false;
        cfg.trailer_split = false;
        cfg.exact_pairs = false;
        cfg.contest_splits = false;
        cfg.distinct_tracks = false;
        let profiles = vec![
            profile("v10dw", own.clone(), &cfg),
            profile("v11dw", own, &cfg),
        ];
        attach(&mut cfg, &file(&["v10dw", "v11dw"]), profiles, &spot, None).unwrap();
        let members = &cfg.ensemble.as_ref().unwrap().members;
        for m in members {
            assert!(!m.decode.turn_recheck);
            assert!(!m.decode.prefix_gap);
            assert!(!m.decode.short_breaks);
            assert!(!m.decode.adjacent_cap);
            assert!(!m.decode.turn_gap_check);
            assert!(!m.decode.restore_final_element);
        }
        for k in 0..cfg.member_count() {
            let member = cfg.member_config(k);
            assert!(!member.split_copies, "member {k}");
            assert!(!member.trailer_split, "member {k}");
            assert!(!member.exact_pairs, "member {k}");
            assert!(!member.contest_splits, "member {k}");
            assert!(!member.distinct_tracks, "member {k}");
            assert!(!member.decode.prefix_gap, "member {k}");
            assert!(!member.decode.turn_gap_check, "member {k}");
        }
        // The members decode as the main config does, so they share its
        // decoder group.
        assert_eq!(manta_engine::ensemble::decoder_groups(&cfg), vec![0, 0, 0]);
    }

    #[test]
    fn the_summary_line_names_members_and_decoder_groups() {
        let (mut cfg, spot) = main_config(false);
        let mut tuned = cfg.decode.clone();
        tuned.beam.width += 1;
        let profiles = vec![
            profile("v10dw", tuned.clone(), &cfg),
            profile("v11dw", tuned, &cfg),
        ];
        let file = file(&["v10dw", "v11dw"]);
        attach(&mut cfg, &file, profiles, &spot, None).unwrap();
        assert_eq!(
            summary_line(&cfg, &file),
            "ensemble: agree=2 freq_hz=150 window_s=120 \
             members=primary,v10dw(v10dw.toml),v11dw(v11dw.toml) decoder_groups=2"
        );
    }

    /// MAN-645 code review: a member whose own profile sets
    /// `[decode.refine] learned` gets a reader, so its scheduler never
    /// runs the mode with none. A member naming the main config's weights
    /// shares the main reader (one decoder group); members naming another
    /// file share one reader loaded once; a missing file names the member.
    #[test]
    fn members_with_a_learned_mode_get_a_reader() {
        use manta_decode::decoder::LearnedMode;
        let dir = tempfile::tempdir().unwrap();
        let bytes = manta_decode::learned::seeded_weights(
            manta_decode::learned::CwnShape::S,
            0x006d_616e_7461,
        )
        .to_bytes();
        let main_path = dir.path().join("main.mlw");
        let other_path = dir.path().join("other.mlw");
        std::fs::write(&main_path, &bytes).unwrap();
        std::fs::write(&other_path, &bytes).unwrap();
        let (mut cfg, spot) = main_config(false);
        cfg.decode.refine.learned = LearnedMode::Observe;
        cfg.decode.refine.learned_weights = Some(main_path.clone());
        crate::attach_learned_reader(&mut cfg.decode, "test").unwrap();
        let main_reader = cfg.decode.learned_reader.clone().expect("main reader");
        let mut same = cfg.decode.clone();
        same.learned_reader = None;
        let mut other = same.clone();
        other.refine.learned_weights = Some(other_path.clone());
        let mut off = same.clone();
        off.refine.learned = LearnedMode::Off;
        let profiles = vec![
            profile("same", same.clone(), &cfg),
            profile("other", other.clone(), &cfg),
            profile("other2", other, &cfg),
            profile("off", off, &cfg),
        ];
        let mut attached = cfg.clone();
        attach(
            &mut attached,
            &file(&["same", "other", "other2", "off"]),
            profiles,
            &spot,
            None,
        )
        .unwrap();
        let members = &attached.ensemble.as_ref().unwrap().members;
        assert!(std::sync::Arc::ptr_eq(
            members[0].decode.learned_reader.as_ref().unwrap(),
            &main_reader
        ));
        let other_reader = members[1].decode.learned_reader.as_ref().unwrap();
        assert!(!std::sync::Arc::ptr_eq(other_reader, &main_reader));
        assert!(std::sync::Arc::ptr_eq(
            members[2].decode.learned_reader.as_ref().unwrap(),
            other_reader
        ));
        assert!(members[3].decode.learned_reader.is_none());
        assert_eq!(
            manta_engine::ensemble::decoder_groups(&attached),
            vec![0, 0, 1, 1, 2]
        );

        // A member naming a missing file fails, with the member named.
        let mut missing = same;
        missing.refine.learned_weights = Some(dir.path().join("missing.mlw"));
        let gone = vec![profile("gone", missing, &cfg)];
        let err = attach(&mut cfg, &file(&["gone"]), gone, &spot, None).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("[[ensemble.member]] \"gone\""), "{text}");
        assert!(text.contains("missing.mlw"), "{text}");
    }
}
