//! MAN-261: the daemon's single config file. One TOML parse, a strict
//! top-level check, the `MANTA_*` environment overlay, then one typed parse
//! per table. CLI flags are merged on top in resolve.rs (`resolve`), giving the
//! precedence CLI flag > `MANTA_<TABLE>_<KEY>` > file > built-in default.
//! See docs/SPEC-decode-core.md §9 and
//! docs/DECISIONS/2026-10-06-man261-config-surface.md.
//!
//! `manta_server::config::DaemonConfigFile` and
//! `manta_decode::config_file::DecodeConfigFile` stay deliberately permissive
//! at the top level: this module is the only place that knows the full table
//! set, so strictness about unknown tables lives here, once.

use anyhow::{anyhow, bail, Context, Result};
use manta_decode::config_file::DecodeConfigToml;
use manta_decode::decoder::DecodeConfig;
use manta_engine::config_file::DetectorConfigToml;
use manta_engine::DetectorConfig;
use manta_server::config::{
    PskReporterConfig, RbnCompareConfig, RbnUplinkConfig, ServerConfig, SkimmerRelayConfig,
    WsjtxOutputConfig, WsjtxRelayConfig,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// Every top-level table manta reads. Adding a table means adding it here.
pub(crate) const KNOWN_TABLES: &[&str] = &[
    "server",
    "rbn_uplink",
    "rbn_compare",
    "skimmer_relay",
    "wsjtx_relay",
    "pskreporter",
    "wsjtx_output",
    "callsign_lookup",
    "input",
    "band_set",
    "recording",
    "spot",
    "detector",
    "decode",
    "ensemble",
];

/// SPEC §9 keys that are still compile-time constants (D3): rejected with a
/// specific message rather than serde's generic `unknown field`.
const CONSTANT_ONLY_KEYS: &[(&str, &str, &str)] = &[
    ("detector", "floor_quantile", "manta-dsp::floor"),
    ("detector", "floor_window_ms", "manta-dsp::floor"),
    ("detector", "block_channels", "manta-dsp::floor"),
    ("detector", "block_allowance_db", "manta-dsp::floor"),
    ("decode", "mu_ratio_bounds", "manta-decode::timing"),
    ("decode", "char_gap_dits", "manta-decode::timing"),
    ("decode", "word_gap_dits", "manta-decode::timing"),
    ("decode", "cluster_alpha", "manta-decode::timing"),
];

/// MAN-273: `DetectorConfig` fields the source supplies, never the operator
/// (not in SPEC §9): rejected with their own message.
const SOURCE_DERIVED_KEYS: &[(&str, &str, &str)] = &[(
    "detector",
    "guard_hz",
    "derived from the source's audio front end (manta-dsp::hilbert, MAN-273)",
)];

const ENV_PREFIX: &str = "MANTA_";
/// The `--config` fallback (run/soak/doctor only).
pub(crate) const ENV_CONFIG: &str = "MANTA_CONFIG";
const ENV_TABLES: &[(&str, &str)] = &[
    ("SERVER_", "server"),
    ("RBN_COMPARE_", "rbn_compare"),
    ("CALLSIGN_LOOKUP_", "callsign_lookup"),
    ("INPUT_", "input"),
    ("SPOT_", "spot"),
    ("DETECTOR_", "detector"),
    ("DECODE_", "decode"),
];
/// Not config keys, so they must not trip the unknown-name check:
/// - build-time only (crates/manta-cli/build.rs): `cargo run`/`cargo test`
///   export build.rs's `rustc-env` values into the processes they start;
/// - `MANTA_INPUT_PRIORITY`, read by `manta_engine::thread_priority` (MAN-736).
const ENV_IGNORED: &[&str] = &["MANTA_GIT_SHA", "MANTA_FEATURES", "MANTA_INPUT_PRIORITY"];
/// String-typed keys: an env value is taken verbatim, never TOML-probed, so
/// `MANTA_INPUT_PASSWORD=12345678` stays a string.
const STRING_TYPED_ENV_KEYS: &[(&str, &str)] = &[
    ("server", "station_callsign"),
    ("server", "bind_addr"),
    ("server", "metrics_bind_addr"),
    ("server", "live_bind_addr"),
    ("server", "operator_name"),
    ("server", "operator_qth"),
    ("server", "operator_grid"),
    ("rbn_compare", "feed_host"),
    ("rbn_compare", "login_callsign"),
    // MAN-318: a numeric user name or password stays a string.
    ("callsign_lookup", "qrz_username"),
    ("callsign_lookup", "qrz_password"),
    ("callsign_lookup", "qrz_url"),
    ("input", "type"),
    ("input", "iq_correction"),
    ("input", "device"),
    ("input", "path"),
    ("input", "record_iq"),
    // MAN-141: `MANTA_INPUT_SPECTRUM_NAME=20` is the string "20".
    ("input", "spectrum_udp"),
    ("input", "spectrum_name"),
    // MAN-496: `MANTA_INPUT_DC_BLOCK=apply` is the string mode "apply".
    ("input", "dc_block"),
    ("input", "impulse_suppress"),
    ("input", "iq_format"),
    ("input", "host"),
    ("input", "mac"),
    ("input", "password"),
    // MAN-305: `MANTA_INPUT_PROTOCOL=2` is the string "2", like the file key.
    ("input", "protocol"),
    ("input", "driver"),
    ("input", "group"),
    ("input", "interface"),
    // MAN-732: `MANTA_INPUT_DIRECT_SAMPLING=q` is the string "q".
    ("input", "direct_sampling"),
    ("spot", "blocklist_path"),
    ("spot", "notch_path"),
    ("spot", "cty_path"),
    ("spot", "scp_path"),
    ("spot", "calls_heard_path"),
    // MAN-673.
    ("spot", "active_calls_path"),
    // MAN-316: paths and URLs verbatim, and an all-digit SHA-256 must stay
    // a string rather than TOML-probe as a number.
    ("spot", "list_cache_dir"),
    ("spot", "cty_url"),
    ("spot", "scp_url"),
    // MAN-542.
    ("spot", "pattern_url"),
    ("spot", "cty_sha256"),
    ("spot", "scp_sha256"),
    ("spot", "pattern_path"),
    ("spot", "validation_level"),
    ("decode", "engine"),
    ("decode", "prior"),
    ("detector", "crash_filter"),
];

/// MAN-316, MAN-536: where `refresh_lists` downloads each list when
/// `cty_url`/`scp_url` is unset, over HTTPS.
pub(crate) const DEFAULT_CTY_URL: &str = "https://www.country-files.com/cty/cty.dat";
pub(crate) const DEFAULT_SCP_URL: &str = "https://www.supercheckpartial.com/MASTER.SCP";

/// MAN-316: a list pin (`--cty-sha256`/`--scp-sha256`, `[spot].cty_sha256`/
/// `scp_sha256`): exactly 64 hexadecimal digits, returned lowercased so it
/// compares equal to `list_cache::sha256_hex`. Also the flags' clap
/// `value_parser`.
pub(crate) fn parse_sha256(s: &str) -> std::result::Result<String, String> {
    if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(s.to_ascii_lowercase())
    } else {
        Err("expected 64 hexadecimal digits (a SHA-256)".to_string())
    }
}

/// Whether `load` applies the `MANTA_*` overlay. `decode`/`oracle` pass
/// `Ignore`: they are the deterministic golden-vector and measurement tools,
/// and their output must not depend on the ambient environment (D8).
pub(crate) enum Env<'a> {
    Ignore,
    Read(&'a [(OsString, OsString)]),
}

/// Every table of the resolved file + environment, typed and validated.
/// `Debug` is by hand (MAN-538): `raw` holds every secret in the file.
pub(crate) struct Loaded {
    /// `path.display()` for messages, or "environment" when no file was given.
    pub origin: String,
    pub server: Option<ServerConfig>,
    pub rbn_uplink: Vec<RbnUplinkConfig>,
    /// MAN-301: `[rbn_compare]` as written, validated (`None` when the
    /// table is absent). Present even when `enabled = false`: `manta grade
    /// --config` reads its tolerances. `run` merges `--rbn-compare`/
    /// `--rbn-spotter` over it in `resolve`.
    pub rbn_compare: Option<RbnCompareConfig>,
    /// MAN-320: `[[skimmer_relay]]` blocks as written, validated
    /// (disabled ones included). Restart-only.
    pub skimmer_relay: Vec<SkimmerRelayConfig>,
    /// MAN-320: `[[wsjtx_relay]]` blocks as written, validated (disabled
    /// ones included). Restart-only.
    pub wsjtx_relay: Vec<WsjtxRelayConfig>,
    /// MAN-142: `[pskreporter]` as written, validated (`None` when the
    /// table is absent; present even when `enabled = false`). Restart-only.
    pub pskreporter: Option<PskReporterConfig>,
    /// MAN-142: `[[wsjtx_output]]` blocks as written, validated (disabled
    /// ones included). Restart-only.
    pub wsjtx_output: Vec<WsjtxOutputConfig>,
    /// MAN-318: `[callsign_lookup]` as written, validated (`None` when the
    /// table is absent; present even when `enabled = false`).
    pub callsign_lookup: Option<CallsignLookupConfig>,
    pub decode: DecodeConfig,
    pub detector: DetectorConfig,
    pub spot: SpotFile,
    /// The first (or only) input: what every one-receiver command opens.
    pub input: InputFile,
    /// MAN-13: every input, named, in config order; `inputs[0].input ==
    /// input`. One entry for a single `[input]` table (or none at all).
    pub inputs: Vec<NamedInput>,
    pub band_sets: Option<Vec<BandSet>>,
    pub recording: Option<RecordingConfig>,
    /// MAN-729: `[ensemble]` as written, validated, with relative profile
    /// paths resolved against the config file's directory (`None` when the
    /// table is absent). The profiles themselves load in `crate::ensemble`.
    /// Restart-only; file-only.
    pub ensemble: Option<EnsembleFile>,
    /// Top-level tables present after the overlay (for "ignored" notes).
    pub present: BTreeSet<String>,
    /// The whole document after the `MANTA_*` overlay, untyped: which keys
    /// were actually set, as written (`manta config check`'s summary and
    /// placeholder scan, MAN-76).
    pub raw: toml::Table,
    /// The `MANTA_<TABLE>_<KEY>` variables the overlay applied, sorted.
    pub env_vars: Vec<String>,
    /// Stderr notes about the file itself (an inert table), printed by the
    /// caller with `resolve`'s merge notes.
    pub notes: Vec<String>,
    /// MAN-774: which secret keys the file itself sets to a non-empty value
    /// (`"[input] password"`, `"[[input]] password"`,
    /// `"[callsign_lookup] qrz_password"`), read before the `MANTA_*`
    /// overlay. Labels only, never a value: `readable_secrets` names them
    /// when every local user can read the file.
    pub file_secrets: Vec<&'static str>,
}

/// MAN-538: every field except `raw`, which would print `input.password`
/// and `qrz_password` past their own redaction. Destructured without `..`,
/// so a new field fails to compile until it is listed here.
impl std::fmt::Debug for Loaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Loaded {
            origin,
            server,
            rbn_uplink,
            rbn_compare,
            skimmer_relay,
            wsjtx_relay,
            pskreporter,
            wsjtx_output,
            callsign_lookup,
            decode,
            detector,
            spot,
            input,
            inputs,
            band_sets,
            recording,
            ensemble,
            present,
            raw: _,
            env_vars,
            notes,
            file_secrets,
        } = self;
        f.debug_struct("Loaded")
            .field("origin", origin)
            .field("server", server)
            .field("rbn_uplink", rbn_uplink)
            .field("rbn_compare", rbn_compare)
            .field("skimmer_relay", skimmer_relay)
            .field("wsjtx_relay", wsjtx_relay)
            .field("pskreporter", pskreporter)
            .field("wsjtx_output", wsjtx_output)
            .field("callsign_lookup", callsign_lookup)
            .field("decode", decode)
            .field("detector", detector)
            .field("spot", spot)
            .field("input", input)
            .field("inputs", inputs)
            .field("band_sets", band_sets)
            .field("recording", recording)
            .field("ensemble", ensemble)
            .field("present", present)
            .field("raw", &format_args!("<redacted>"))
            .field("env_vars", env_vars)
            .field("notes", notes)
            .field("file_secrets", file_secrets)
            .finish()
    }
}

/// MAN-318: `[callsign_lookup]`: withhold a spot whose callsign QRZ.com does
/// not list. Restart-only; live sources only. See
/// docs/DECISIONS/2026-10-27-man318-callsign-lookup.md.
#[derive(Clone, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct CallsignLookupConfig {
    pub enabled: bool,
    pub qrz_username: String,
    pub qrz_password: String,
    pub qrz_url: String,
}

impl Default for CallsignLookupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            qrz_username: String::new(),
            qrz_password: String::new(),
            qrz_url: crate::qrz::DEFAULT_URL.to_string(),
        }
    }
}

/// Never prints the password.
impl std::fmt::Debug for CallsignLookupConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallsignLookupConfig")
            .field("enabled", &self.enabled)
            .field("qrz_username", &self.qrz_username)
            .field(
                "qrz_password",
                &if self.qrz_password.is_empty() {
                    "none"
                } else {
                    "set"
                },
            )
            .field("qrz_url", &self.qrz_url)
            .finish()
    }
}

impl CallsignLookupConfig {
    /// D11: enabled needs both credentials; `qrz_url` is `https://`, or
    /// `http://` to a loopback host only (the password must not cross a
    /// network in cleartext).
    pub(crate) fn validate(&self) -> std::result::Result<(), String> {
        if self.enabled {
            for (key, value) in [
                ("qrz_username", &self.qrz_username),
                ("qrz_password", &self.qrz_password),
            ] {
                if value.trim().is_empty() {
                    return Err(format!(
                        "[callsign_lookup] is enabled but {key} is empty -- set your QRZ.com \
                         user name and password (or MANTA_CALLSIGN_LOOKUP_QRZ_USERNAME / \
                         MANTA_CALLSIGN_LOOKUP_QRZ_PASSWORD)"
                    ));
                }
            }
        }
        if !qrz_url_allowed(&self.qrz_url) {
            return Err(format!(
                "[callsign_lookup].qrz_url must be an https:// URL (http:// only to a loopback \
                 address such as 127.0.0.1), got \"{}\"",
                self.qrz_url
            ));
        }
        Ok(())
    }
}

/// `https://<host>...`, or `http://` to `localhost`, `127.0.0.0/8` or `::1`.
fn qrz_url_allowed(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("https://") {
        return !rest.is_empty() && !rest.starts_with('/');
    }
    let Some(rest) = lower.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return false;
    }
    let host = if let Some(v6) = authority.strip_prefix('[') {
        match v6.split_once(']') {
            Some((h, _)) => h,
            None => return false,
        }
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    if host == "localhost" {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// `[spot]`, with relative file paths already resolved (file values against
/// the config file's directory, env values against the CWD).
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct SpotFile {
    pub allowlist: Vec<String>,
    pub blocklist_path: Option<PathBuf>,
    pub notch_path: Option<PathBuf>,
    pub cty_path: Option<PathBuf>,
    pub scp_path: Option<PathBuf>,
    pub calls_heard_path: Option<PathBuf>,
    /// MAN-316: download current lists while `run` reads a live receiver.
    pub refresh_lists: bool,
    /// MAN-316: where downloaded lists persist; resolved like `cty_path`.
    pub list_cache_dir: Option<PathBuf>,
    /// MAN-316: `None` is [`DEFAULT_CTY_URL`]; a value parsed as an
    /// `https://` or `http://` URL at load. See [`SpotFile::cty_url`].
    pub cty_url: Option<String>,
    pub scp_url: Option<String>,
    /// MAN-542: where `refresh_lists` downloads the callsign-pattern list.
    /// No default: unset, the pattern list is never downloaded. An
    /// `http://` URL, checked at load like `cty_url`.
    pub pattern_url: Option<String>,
    /// MAN-316: a pinned list version, validated and lowercased by
    /// [`parse_sha256`] at load.
    pub cty_sha256: Option<String>,
    pub scp_sha256: Option<String>,
    pub pattern_path: Option<PathBuf>,
    pub validation_level: manta_spot::ValidationLevel,
    /// MAN-200: let damaged copies of one station's self-ID count toward
    /// its repetition requirement. Restart-only, default off.
    pub repetition_fusion: bool,
    /// MAN-607: re-segment words that split or fuse a callsign.
    /// Restart-only, default off.
    pub resegment: bool,
    /// MAN-609: how separate copies are counted. Restart-only, default
    /// `strict`.
    pub repetition_count: manta_spot::RepetitionCount,
    /// Station memory window in seconds; 0 (default) is off. Restart-only.
    pub station_memory_s: u32,
    /// Distinct tracks an unlisted call needs for station memory; 0
    /// (default) keeps station memory to MASTER.SCP calls. Restart-only.
    pub station_memory_unlisted_copies: u32,
    /// Withhold one-edit busts of a call spotted nearby. Restart-only,
    /// default off.
    pub bust_suppression: bool,
    /// Distinct `TU <call>` sign-off transmissions before a call spots as
    /// a CQ; 0 (default) is off. Restart-only.
    pub signoff_self_id_copies: u32,
    /// MAN-684: separate strong transmissions of a MASTER.SCP call's CQ/DE
    /// self-ID within the hour that confirm it; 0 (default) is off,
    /// otherwise 2 to 5. Restart-only.
    pub known_call_copies: u32,
    /// MAN-618: separate bare copies of a MASTER.SCP call on one track
    /// within 600 s that publish a permissive `heard` spot; 0 (default) is
    /// off, otherwise 3 to 10. Restart-only.
    pub heard_call_copies: u32,
    /// MAN-673: cap a probable misread of a known active call at
    /// permissive. Restart-only, default off.
    pub misread_hold: bool,
    /// MAN-673: calls heard active in the hour before the run, one
    /// `CALL FREQ_KHZ` per line; resolved like `calls_heard_path`. Read
    /// only with `misread_hold` on. Restart-only.
    pub active_calls_path: Option<PathBuf>,
    /// MAN-712: prefix-shaped contest names after CQ; restart-only, default off.
    pub contest_names: bool,
}

impl SpotFile {
    /// MAN-316: the URL `refresh_lists` downloads cty.dat from.
    pub(crate) fn cty_url(&self) -> &str {
        self.cty_url.as_deref().unwrap_or(DEFAULT_CTY_URL)
    }

    /// MAN-316: the URL `refresh_lists` downloads MASTER.SCP from.
    pub(crate) fn scp_url(&self) -> &str {
        self.scp_url.as_deref().unwrap_or(DEFAULT_SCP_URL)
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SpotToml {
    allowlist: Option<Vec<String>>,
    blocklist_path: Option<PathBuf>,
    notch_path: Option<PathBuf>,
    cty_path: Option<PathBuf>,
    scp_path: Option<PathBuf>,
    calls_heard_path: Option<PathBuf>,
    refresh_lists: Option<bool>,
    list_cache_dir: Option<PathBuf>,
    cty_url: Option<String>,
    scp_url: Option<String>,
    pattern_url: Option<String>,
    cty_sha256: Option<String>,
    scp_sha256: Option<String>,
    pattern_path: Option<PathBuf>,
    #[serde(default, deserialize_with = "deserialize_validation_level")]
    validation_level: manta_spot::ValidationLevel,
    repetition_fusion: Option<bool>,
    resegment: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_repetition_count")]
    repetition_count: manta_spot::RepetitionCount,
    station_memory_s: Option<u32>,
    station_memory_unlisted_copies: Option<u32>,
    bust_suppression: Option<bool>,
    signoff_self_id_copies: Option<u32>,
    known_call_copies: Option<u32>,
    heard_call_copies: Option<u32>,
    misread_hold: Option<bool>,
    active_calls_path: Option<PathBuf>,
    contest_names: Option<bool>,
}

fn deserialize_repetition_count<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<manta_spot::RepetitionCount, D::Error> {
    let value = <String as serde::Deserialize>::deserialize(deserializer)?;
    match value.as_str() {
        "strict" => Ok(manta_spot::RepetitionCount::Strict),
        "every_copy" => Ok(manta_spot::RepetitionCount::EveryCopy),
        _ => Err(serde::de::Error::unknown_variant(
            &value,
            &["strict", "every_copy"],
        )),
    }
}

fn deserialize_validation_level<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<manta_spot::ValidationLevel, D::Error> {
    let value = <String as serde::Deserialize>::deserialize(deserializer)?;
    match value.as_str() {
        "minimal" => Ok(manta_spot::ValidationLevel::Minimal),
        "normal" => Ok(manta_spot::ValidationLevel::Normal),
        _ => Err(serde::de::Error::unknown_variant(
            &value,
            &["minimal", "normal"],
        )),
    }
}

/// MAN-316, MAN-536: a `[spot]` list URL must be an `https://` or `http://`
/// URL `list_http` can fetch. Checked at load, so a bad URL fails `config
/// check`/`run` before any source opens rather than at the first refresh
/// days later.
fn check_list_url(key: &str, url: Option<String>) -> std::result::Result<Option<String>, String> {
    let Some(url) = url else {
        return Ok(None);
    };
    match crate::list_http::HttpUrl::parse(&url) {
        Ok(_) => Ok(Some(url)),
        Err(reason) => {
            let mut e = format!("{key} must be an https:// or http:// URL, got \"{url}\"");
            // An `https://` or `http://` value that still fails says why.
            let has_prefix = |prefix: &str| {
                url.get(..prefix.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
            };
            if has_prefix("https://") || has_prefix("http://") {
                e.push_str(&format!(": {reason}"));
            }
            Err(e)
        }
    }
}

/// MAN-684: `[spot] known_call_copies` is 0 (off) or 2 to 5. One
/// transmission is the single decode ARCHITECTURE §6 step 4 calls mostly
/// garble, and 5 is the highest pattern-tier bar.
fn check_known_call_copies(copies: u32) -> std::result::Result<u32, String> {
    match copies {
        0 | 2..=5 => Ok(copies),
        n => Err(format!(
            "known_call_copies must be 0 (off) or 2 to 5, got {n}"
        )),
    }
}

/// MAN-618: `[spot] heard_call_copies` is 0 (off) or 3 to 10. Two copies
/// would admit every doubled call (`W3VD W3VD`) from a single
/// transmission under `repetition_count = "every_copy"`; 3 is the lowest
/// rule the ticket measured (79% precision on B2), 4 the recommended one.
fn check_heard_call_copies(copies: u32) -> std::result::Result<u32, String> {
    match copies {
        0 | 3..=10 => Ok(copies),
        n => Err(format!(
            "heard_call_copies must be 0 (off) or 3 to 10, got {n}"
        )),
    }
}

/// MAN-316: a `[spot]` pin key, through the flags' parser.
fn check_pin(key: &str, pin: Option<String>) -> std::result::Result<Option<String>, String> {
    pin.map(|p| {
        parse_sha256(&p)
            .map_err(|_| format!("{key} must be 64 hexadecimal digits (a SHA-256), got \"{p}\""))
    })
    .transpose()
}

/// `input.type` (D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum InputKind {
    Audio,
    File,
    Kiwi,
    Soapy,
    Hpsdr,
    Ka9q,
    Sdrconnect,
    Tci,
    /// MAN-732: an RTL-SDR dongle behind an rtl_tcp server.
    #[serde(rename = "rtl_tcp")]
    RtlTcp,
}

impl InputKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            InputKind::Audio => "audio",
            InputKind::File => "file",
            InputKind::Kiwi => "kiwi",
            InputKind::Soapy => "soapy",
            InputKind::Hpsdr => "hpsdr",
            InputKind::Ka9q => "ka9q",
            InputKind::Sdrconnect => "sdrconnect",
            InputKind::Tci => "tci",
            InputKind::RtlTcp => "rtl_tcp",
        }
    }

    /// Source keys this type accepts; the shared keys are valid with any type.
    pub(crate) fn keys(self) -> &'static [&'static str] {
        match self {
            InputKind::Audio => &["device"],
            InputKind::File => &[
                "path",
                "iq",
                "realtime",
                "loop",
                "iq_format",
                "sample_rate_hz",
            ],
            InputKind::Kiwi => &[
                "host",
                "port",
                "freq_hz",
                "password",
                "bands",
                "tuning_range_hz",
            ],
            InputKind::Soapy => &[
                "driver",
                "freq_hz",
                "rate_hz",
                "gain_db",
                "bands",
                "tuning_range_hz",
            ],
            InputKind::Hpsdr => &[
                "host",
                "mac",
                "port",
                "protocol",
                "freq_hz",
                "rate_hz",
                "receivers",
                "bands",
                "tuning_range_hz",
                "auto_attenuation",
            ],
            InputKind::Ka9q => &["group", "port", "ssrc", "interface"],
            InputKind::Sdrconnect => &["host", "port", "freq_hz", "lna_state"],
            InputKind::Tci => &["host", "port", "rate_hz"],
            InputKind::RtlTcp => &[
                "host",
                "port",
                "freq_hz",
                "rate_hz",
                "gain_db",
                "direct_sampling",
                "freq_offset_hz",
            ],
        }
    }
}

// No `Debug` (MAN-538): it holds the Kiwi `password`.
#[derive(Default, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct InputToml {
    cw_segments_hz: Option<Vec<Vec<f64>>>,
    #[serde(default)]
    cw_schedule: Vec<CwDaily>,
    #[serde(default)]
    cw_overrides: Vec<CwOverride>,
    /// MAN-13: the input's name (required with two or more `[[input]]`).
    name: Option<String>,
    #[serde(rename = "type")]
    kind: Option<InputKind>,
    device: Option<String>,
    path: Option<PathBuf>,
    iq: Option<bool>,
    realtime: Option<bool>,
    #[serde(rename = "loop")]
    looped: Option<bool>,
    /// MAN-309: headerless IQ (`cf32`/`ci16`) and its stored sample rate.
    iq_format: Option<String>,
    sample_rate_hz: Option<f64>,
    host: Option<String>,
    mac: Option<String>,
    port: Option<u16>,
    protocol: Option<ProtocolValue>,
    freq_hz: Option<f64>,
    /// MAN-310: `"all"`, band names or centres in kHz, instead of
    /// `freq_hz`. Typed by hand, so a wrong type gets manta's message.
    bands: Option<toml::Value>,
    /// MAN-310: with `bands`, the receiver's tuning range, Hz.
    tuning_range_hz: Option<Vec<f64>>,
    password: Option<String>,
    driver: Option<String>,
    rate_hz: Option<f64>,
    gain_db: Option<f64>,
    lna_state: Option<u32>,
    /// MAN-732: rtl_tcp direct sampling, `"off"`, `"i"` or `"q"`.
    direct_sampling: Option<String>,
    /// MAN-732: an upconverter's shift, Hz (rtl_tcp).
    freq_offset_hz: Option<f64>,
    group: Option<String>,
    // i64, not u32, so a negative or too-large value gets the range message
    // rather than serde's.
    ssrc: Option<i64>,
    receivers: Option<toml::Value>,
    interface: Option<String>,
    /// MAN-308: hpsdr protocol 2's automatic step attenuation.
    auto_attenuation: Option<bool>,
    // Shared keys, valid with any (or no) type.
    digital_modes: Option<Vec<String>>,
    iq_correction: Option<String>,
    /// MAN-648: swap I and Q for a receiver that delivers its spectrum
    /// mirror-image (a Red Pitaya on HPSDR protocol 1).
    iq_swap: Option<bool>,
    iq_gain_ratio: Option<f64>,
    iq_phase_deg: Option<f64>,
    iq_calibrated_center_hz: Option<f64>,
    freq_correction_ppm: Option<f64>,
    /// MAN-496: the DC-removal conditioning stage's mode, written `off`,
    /// `observe` or `apply` (default `off`, restart-only).
    dc_block: Option<String>,
    /// MAN-496: the impulse-suppression conditioning stage's mode, written
    /// `off`, `observe` or `apply` (default `off`, restart-only).
    impulse_suppress: Option<String>,
    center_freq_hz: Option<f64>,
    capture_rate_hz: Option<f64>,
    replay_epoch: Option<i64>,
    /// MAN-309: `run` records this input's IQ here.
    record_iq: Option<PathBuf>,
    /// MAN-617: `run` stops when that recording cannot continue.
    record_required: Option<bool>,
    /// MAN-141: `run` sends this input's spectrum to N1MM+ at this
    /// `IP:port`, under `spectrum_name` (default `manta <name>`).
    spectrum_udp: Option<String>,
    spectrum_name: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CwDaily {
    at_utc: String,
    segments_hz: Vec<Vec<f64>>,
}
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CwOverride {
    start_utc: toml::value::Datetime,
    end_utc: toml::value::Datetime,
    segments_hz: Vec<Vec<f64>>,
}

fn cw_policy(t: &InputToml) -> std::result::Result<manta_engine::cw_segments::Policy, String> {
    use manta_engine::cw_segments::{Policy, Ranges};
    let name = t
        .name
        .as_deref()
        .unwrap_or_else(|| t.kind.as_ref().map_or("audio", |k| k.name()));
    let prefix = |e: String| format!("input \"{name}\": {e}");
    let ranges = |v: &[Vec<f64>], field: &str| -> std::result::Result<Ranges, String> {
        let mut out = Vec::new();
        for (i, r) in v.iter().enumerate() {
            if r.len() != 2 || Ranges::new(vec![(r[0], r[1])]).is_err() {
                return Err(prefix(format!(
                    "{field}[{i}] must contain two finite positive Hz values with lo < hi"
                )));
            }
            out.push((r[0], r[1]));
        }
        Ranges::new(out).map_err(|e| prefix(e.into()))
    };
    let base = t
        .cw_segments_hz
        .as_ref()
        .map(|v| ranges(v, "cw_segments_hz"))
        .transpose()?;
    let mut daily = Vec::new();
    for (i, e) in t.cw_schedule.iter().enumerate() {
        let minute = parse_utc_minute(&e.at_utc)
            .ok_or_else(|| prefix(format!("cw_schedule[{i}].at_utc must be HH:MM UTC")))?;
        daily.push((
            minute,
            ranges(&e.segments_hz, &format!("cw_schedule[{i}].segments_hz"))?,
        ));
    }
    let mut overrides = Vec::new();
    for (i, e) in t.cw_overrides.iter().enumerate() {
        let err = || {
            prefix(format!(
                "cw_overrides[{i}] requires UTC start_utc < end_utc"
            ))
        };
        let a = cw_utc(&e.start_utc).ok_or_else(err)?;
        let b = cw_utc(&e.end_utc).ok_or_else(err)?;
        if a >= b {
            return Err(err());
        }
        overrides.push((
            a,
            b,
            ranges(&e.segments_hz, &format!("cw_overrides[{i}].segments_hz"))?,
        ));
    }
    Policy::new(base, daily, overrides).map_err(prefix)
}

fn parse_utc_minute(value: &str) -> Option<u16> {
    let b = value.as_bytes();
    if b.len() != 5 || b[2] != b':' || ![b[0], b[1], b[3], b[4]].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let h = (b[0] - b'0') as u16 * 10 + (b[1] - b'0') as u16;
    let m = (b[3] - b'0') as u16 * 10 + (b[4] - b'0') as u16;
    (h < 24 && m < 60).then_some(h * 60 + m)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BandSet {
    pub name: String,
    pub at_minute: u16,
    pub receivers: BTreeMap<String, f64>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BandSetToml {
    name: String,
    at_utc: String,
    receivers: BTreeMap<String, f64>,
}

pub(crate) const DEFAULT_MIN_FREE_GB: u64 = 25;
pub(crate) const MAX_MIN_FREE_GB: u64 = 1_000_000;
fn default_min_free_gb() -> u64 {
    DEFAULT_MIN_FREE_GB
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RecordingConfig {
    pub dir: PathBuf,
    pub max_bands: usize,
    pub chunk_minutes: u32,
    pub history_days: u32,
    pub contest_bands: Vec<String>,
    pub min_free_gb: u64,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordingToml {
    dir: PathBuf,
    max_bands: usize,
    #[serde(default = "default_chunk_minutes")]
    chunk_minutes: u32,
    #[serde(default = "default_history_days")]
    history_days: u32,
    #[serde(default)]
    contest_bands: Vec<String>,
    #[serde(default = "default_min_free_gb")]
    min_free_gb: u64,
}

fn default_chunk_minutes() -> u32 {
    60
}
fn default_history_days() -> u32 {
    7
}

pub(crate) fn live_retunable(inputs: &[NamedInput]) -> Vec<bool> {
    let mut eligible = vec![false; inputs.len()];
    for allocation in hpsdr_allocations(inputs) {
        if allocation.members.len() == 1
            && allocation.protocol != manta_input::hpsdr::HpsdrProtocol::One
        {
            continue;
        }
        for index in allocation.members {
            let shared = &inputs[index].input.shared;
            eligible[index] = shared.record_iq.is_none()
                && !shared.record_required
                && shared.center_freq_hz.is_none()
                && shared.conditioning.iq_calibration.is_none()
                && shared.digital_modes.is_empty()
                && shared.spectrum.is_none()
                && inputs[index].spawn_band_hz.is_none();
        }
    }
    eligible
}

pub(crate) fn fixed_center_key_present(
    doc: &toml::Table,
    input: &NamedInput,
) -> Option<&'static str> {
    const FIXED: [&str; 7] = [
        "record_iq",
        "record_required",
        "center_freq_hz",
        "iq_calibrated_center_hz",
        "bands",
        "digital_modes",
        "spectrum_udp",
    ];
    let entry_name = input.entry.as_deref().unwrap_or(&input.name);
    let raw = doc.get("input").and_then(|v| match v {
        toml::Value::Table(_) => Some(v),
        toml::Value::Array(a) => a
            .iter()
            .find(|v| v.get("name").and_then(toml::Value::as_str) == Some(entry_name)),
        _ => None,
    });
    FIXED
        .into_iter()
        .find(|key| raw.and_then(|v| v.get(*key)).is_some())
}

fn take_band_sets(
    doc: &toml::Table,
    inputs: &[NamedInput],
    origin: &str,
) -> Result<Option<Vec<BandSet>>> {
    let Some(value) = doc.get("band_set") else {
        return Ok(None);
    };
    let entries = value
        .as_array()
        .ok_or_else(|| anyhow!("{origin}: [[band_set]] must be an array of tables"))?;
    let live = live_retunable(inputs);
    let mut sets: Vec<BandSet> = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let raw: BandSetToml = entry
            .clone()
            .try_into()
            .map_err(|e| anyhow!("{origin}: [[band_set]] entry {}: {e}", i + 1))?;
        if let Some(first) = sets.iter().position(|s| s.name == raw.name) {
            bail!(
                "{origin}: [[band_set]] entry {}: name {} is already used by entry {}",
                i + 1,
                crate::fmt::quoted(&raw.name),
                first + 1
            );
        }
        let minute = parse_utc_minute(&raw.at_utc).ok_or_else(|| {
            anyhow!(
                "{origin}: [[band_set]] {}: at_utc must be HH:MM UTC",
                crate::fmt::quoted(&raw.name)
            )
        })?;
        if let Some(previous) = sets.iter().find(|s| s.at_minute == minute) {
            bail!(
                "{origin}: [[band_set]] {}: at_utc {} is also the at_utc of {}",
                crate::fmt::quoted(&raw.name),
                raw.at_utc,
                crate::fmt::quoted(&previous.name)
            );
        }
        if raw.receivers.is_empty() {
            bail!(
                "{origin}: [[band_set]] {}: receivers is empty",
                crate::fmt::quoted(&raw.name)
            );
        }
        for (name, hz) in &raw.receivers {
            let prefix = format!("{origin}: [[band_set]] {}", crate::fmt::quoted(&raw.name));
            let Some(index) = inputs.iter().position(|n| n.name == *name) else {
                bail!("{prefix}: receivers.{name} does not match a configured input name");
            };
            if !hz.is_finite() || *hz < 1.0 || *hz > u32::MAX as f64 || hz.fract() != 0.0 {
                bail!("{prefix}: receivers.{name} = {hz} must be a whole number of Hz from 1 to 4294967295");
            }
            if let Some(key) = fixed_center_key_present(doc, &inputs[index]) {
                bail!("{prefix}: input {} sets {key}, which keeps one centre frequency for the whole run; use [recording] to record inputs that retune", crate::fmt::quoted(name));
            }
            if !live[index] {
                bail!("{prefix}: input {} cannot be retuned while running; only hpsdr inputs that open as protocol 1 can (several inputs on one radio, or protocol = \"1\")", crate::fmt::quoted(name));
            }
        }
        sets.push(BandSet {
            name: raw.name,
            at_minute: minute,
            receivers: raw.receivers,
        });
    }
    Ok(Some(sets))
}

fn take_recording(
    doc: &toml::Table,
    inputs: &[NamedInput],
    origin: &str,
    base_dir: Option<&Path>,
) -> Result<Option<RecordingConfig>> {
    let Some(value) = doc.get("recording") else {
        return Ok(None);
    };
    let raw: RecordingToml = value
        .clone()
        .try_into()
        .map_err(|e| anyhow!("{origin}: [recording]: {e}"))?;
    let dir = if raw.dir.is_relative() {
        base_dir.unwrap_or(Path::new(".")).join(raw.dir)
    } else {
        raw.dir
    };
    if !dir.is_dir() {
        bail!(
            "{origin}: [recording] dir {} is not an existing directory",
            crate::fmt::quoted(&dir.display().to_string())
        );
    }
    if !(1..=16).contains(&raw.max_bands) {
        bail!("{origin}: [recording] max_bands must be 1 to 16");
    }
    if raw.chunk_minutes == 0 || 60 % raw.chunk_minutes != 0 {
        bail!("{origin}: [recording] chunk_minutes must divide 60 (1, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30 or 60)");
    }
    if !(1..=31).contains(&raw.history_days) {
        bail!("{origin}: [recording] history_days must be 1 to 31");
    }
    if raw.min_free_gb > MAX_MIN_FREE_GB {
        bail!("{origin}: [recording] min_free_gb must be 0 to 1000000");
    }
    let valid = manta_server::band::allocations()
        .iter()
        .map(|b| b.0)
        .collect::<Vec<_>>();
    for band in &raw.contest_bands {
        if !valid.contains(&band.as_str()) {
            bail!(
                "{origin}: [recording] contest_bands names {}, which is not a band ({})",
                crate::fmt::quoted(band),
                valid.join(" ")
            );
        }
    }
    for input in inputs {
        if input.input.shared.record_iq.is_some() {
            bail!("{origin}: [recording] cannot be combined with record_iq on input {}; [recording] chooses which inputs to record", crate::fmt::quoted(&input.name));
        }
        if input.input.shared.record_required {
            bail!("{origin}: [recording] cannot be combined with record_required on input {}; [recording] chooses which inputs to record", crate::fmt::quoted(&input.name));
        }
        if matches!(input.input.source, Some(SourceFromFile::File { .. })) {
            bail!(
                "{origin}: [recording] records live inputs; input {} is a file",
                crate::fmt::quoted(&input.name)
            );
        }
    }
    Ok(Some(RecordingConfig {
        dir,
        max_bands: raw.max_bands,
        chunk_minutes: raw.chunk_minutes,
        history_days: raw.history_days,
        contest_bands: raw.contest_bands,
        min_free_gb: raw.min_free_gb,
    }))
}

/// MAN-729: the most members an ensemble holds besides `primary`
/// (`manta_spot::ensemble::MAX_MEMBERS` counts `primary` too).
pub(crate) const MAX_ENSEMBLE_MEMBERS: usize = manta_spot::ensemble::MAX_MEMBERS - 1;

/// MAN-729: `[ensemble]` as written. Unknown keys are refused by name.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsembleToml {
    #[serde(default = "default_ensemble_agree")]
    agree: usize,
    #[serde(default = "default_ensemble_freq_hz")]
    freq_hz: f64,
    #[serde(default = "default_ensemble_window_s")]
    window_s: u32,
    #[serde(default)]
    member: Vec<EnsembleMemberToml>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsembleMemberToml {
    name: String,
    profile: PathBuf,
}

fn default_ensemble_agree() -> usize {
    2
}

fn default_ensemble_freq_hz() -> f64 {
    150.0
}

fn default_ensemble_window_s() -> u32 {
    120
}

/// MAN-729: a validated `[ensemble]` table. `members` excludes `primary`
/// (the main config's own settings), in config order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EnsembleFile {
    pub agree: usize,
    pub freq_hz: f64,
    pub window_s: u32,
    pub members: Vec<EnsembleMemberFile>,
}

/// MAN-729: one `[[ensemble.member]]`: its label and its profile file,
/// resolved against the config file's directory when relative.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EnsembleMemberFile {
    pub name: String,
    pub profile: PathBuf,
}

fn ensemble_name_ok(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// MAN-729 (plan P6): read and check `[ensemble]`. Profile files are not
/// opened here; `crate::ensemble::load_profiles` reads them.
fn take_ensemble(
    doc: &toml::Table,
    origin: &str,
    base_dir: Option<&Path>,
) -> Result<Option<EnsembleFile>> {
    let Some(value) = doc.get("ensemble") else {
        return Ok(None);
    };
    let raw: EnsembleToml = value
        .clone()
        .try_into()
        .map_err(|e| anyhow!("{origin}: [ensemble]: {e}"))?;
    if raw.member.is_empty() {
        bail!("{origin}: [ensemble] needs at least one [[ensemble.member]]");
    }
    if raw.member.len() > MAX_ENSEMBLE_MEMBERS {
        bail!(
            "{origin}: [ensemble] allows at most {MAX_ENSEMBLE_MEMBERS} members besides the main config (found {})",
            raw.member.len()
        );
    }
    let mut seen = BTreeSet::new();
    let mut members = Vec::with_capacity(raw.member.len());
    for m in raw.member {
        let quoted = crate::fmt::quoted(&m.name);
        if !ensemble_name_ok(&m.name) {
            bail!("{origin}: [[ensemble.member]] name {quoted} must be 1 to 32 letters, digits, '-' or '_'");
        }
        if m.name == manta_engine::ensemble::PRIMARY {
            bail!("{origin}: [[ensemble.member]] name {quoted} is reserved for the main config's own settings");
        }
        // scripts/ensemble.py `score_hour` keys the agreed output "ensemble"
        // and refuses a report with a member of that name.
        if m.name == "ensemble" {
            bail!("{origin}: [[ensemble.member]] name {quoted} is reserved for the agreed output that scripts/ensemble.py gate scores");
        }
        if !seen.insert(m.name.clone()) {
            bail!("{origin}: [[ensemble.member]] name {quoted} is used twice");
        }
        let profile = if m.profile.is_relative() {
            base_dir.unwrap_or(Path::new(".")).join(m.profile)
        } else {
            m.profile
        };
        members.push(EnsembleMemberFile {
            name: m.name,
            profile,
        });
    }
    let total = members.len() + 1;
    if !(1..=total).contains(&raw.agree) {
        bail!(
            "{origin}: [ensemble] agree = {} must be between 1 and {total} (the main config plus {} member{})",
            raw.agree,
            members.len(),
            if members.len() == 1 { "" } else { "s" }
        );
    }
    if !(raw.freq_hz.is_finite() && raw.freq_hz > 0.0) {
        bail!("{origin}: [ensemble] freq_hz must be a finite number above 0");
    }
    if raw.window_s == 0 {
        bail!("{origin}: [ensemble] window_s must be at least 1");
    }
    Ok(Some(EnsembleFile {
        agree: raw.agree,
        freq_hz: raw.freq_hz,
        window_s: raw.window_s,
        members,
    }))
}

// Validate the Gregorian calendar and count days without a timezone dependency.
fn cw_utc(v: &toml::value::Datetime) -> Option<i64> {
    if v.offset != Some(toml::value::Offset::Z) {
        return None;
    }
    let d = v.date?;
    let t = v.time?;
    if t.nanosecond.unwrap_or(0) != 0
        || t.hour > 23
        || t.minute > 59
        || t.second.unwrap_or(0) > 59
        || d.year < 1970
        || d.year > 2100
    {
        return None;
    }
    let leap = |y: u16| y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    let months = [
        31,
        if leap(d.year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if d.month == 0 || d.month > 12 || d.day == 0 || d.day > months[d.month as usize - 1] {
        return None;
    }
    let mut days = 0i64;
    for y in 1970..d.year {
        days += if leap(y) { 366 } else { 365 };
    }
    days += months[..d.month as usize - 1]
        .iter()
        .map(|&n| i64::from(n))
        .sum::<i64>()
        + i64::from(d.day)
        - 1;
    let seconds = days * 86400
        + i64::from(t.hour) * 3600
        + i64::from(t.minute) * 60
        + i64::from(t.second.unwrap_or(0));
    crate::cli_parse::check_replay_epoch("UTC", seconds).ok()
}

/// MAN-305: `input.protocol`, written `"auto"`, `"1"`, `"2"` or the
/// integers 1 and 2; anything else is refused when the input is built.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(untagged)]
enum ProtocolValue {
    Text(String),
    Number(i64),
}

impl ProtocolValue {
    fn protocol(&self) -> std::result::Result<manta_input::hpsdr::HpsdrProtocol, String> {
        use manta_input::hpsdr::HpsdrProtocol;
        match self {
            ProtocolValue::Text(t) if t == "auto" => Ok(HpsdrProtocol::Auto),
            ProtocolValue::Text(t) if t == "1" => Ok(HpsdrProtocol::One),
            ProtocolValue::Text(t) if t == "2" => Ok(HpsdrProtocol::Two),
            ProtocolValue::Number(1) => Ok(HpsdrProtocol::One),
            ProtocolValue::Number(2) => Ok(HpsdrProtocol::Two),
            ProtocolValue::Text(t) => Err(format!(
                "input.protocol must be \"auto\", \"1\" or \"2\", got {}",
                crate::fmt::quoted(t)
            )),
            ProtocolValue::Number(n) => Err(format!(
                "input.protocol must be \"auto\", \"1\" or \"2\", got {n}"
            )),
        }
    }
}

/// MAN-13: one `[[input]]` entry (or the single `[input]` table) and its
/// name. The single form's name defaults to its type (`audio` untyped).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NamedInput {
    pub name: String,
    pub input: InputFile,
    /// MAN-310: the config entry this input came from: `None` for the
    /// single `[input]` table, else the `[[input]]` entry's name. Several
    /// inputs share it when the entry's `bands` plans several streams.
    pub entry: Option<String>,
    /// MAN-310: this stream's share of a split band plan, Hz from its
    /// centre (`band_plan::PlannedStream::spawn_band_hz`).
    pub spawn_band_hz: Option<(f64, f64)>,
}

/// MAN-13: the longest input name.
const MAX_INPUT_NAME_CHARS: usize = 32;

/// `[input]`: the source it describes (`None` when untyped) plus the shared
/// keys.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct InputFile {
    pub source: Option<SourceFromFile>,
    pub shared: SharedInput,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct SharedInput {
    /// MAN-485: enabled FT8/FT4 modes, in startup-summary order.
    pub digital_modes: Vec<manta_engine::ftx::FtxMode>,
    pub cw_policy: manta_engine::cw_segments::Policy,
    pub conditioning: manta_dsp::condition::ConditioningConfig,
    pub freq_correction_ppm: Option<f64>,
    /// MAN-496: `input.dc_block`, parsed (default `off` when unset).
    pub dc_block: Option<manta_dsp::condition::StageMode>,
    /// MAN-496: `input.impulse_suppress`, parsed (default `off`).
    pub impulse_suppress: Option<manta_dsp::condition::StageMode>,
    pub center_freq_hz: Option<f64>,
    pub capture_rate_hz: Option<f64>,
    pub replay_epoch: Option<i64>,
    /// MAN-309: `run` records this input's IQ to this path.
    pub record_iq: Option<PathBuf>,
    /// MAN-617: `run` stops when that recording cannot continue (default
    /// false); it needs a destination.
    pub record_required: bool,
    /// MAN-141: `run` sends this input's spectrum to N1MM+'s Spectrum
    /// Display.
    pub spectrum: Option<SpectrumOut>,
}

impl SharedInput {
    /// MAN-496: this entry's `[input]` conditioning keys as the engine's
    /// config (every unset stage off).
    pub fn conditioning(&self) -> manta_dsp::condition::ConditioningConfig {
        manta_dsp::condition::ConditioningConfig {
            impulse: self.impulse_suppress.unwrap_or_default(),
            dc: self.dc_block.unwrap_or_default(),
            ..self.conditioning.clone()
        }
    }
}

/// MAN-496: one `[input]` conditioning key (`dc_block`, `impulse_suppress`)
/// as the operator writes it: `off`, `observe` or `apply`.
fn stage_mode(
    key: &str,
    text: &str,
) -> std::result::Result<manta_dsp::condition::StageMode, String> {
    match text {
        "off" => Ok(manta_dsp::condition::StageMode::Off),
        "observe" => Ok(manta_dsp::condition::StageMode::Observe),
        "apply" => Ok(manta_dsp::condition::StageMode::Apply),
        other => Err(format!(
            "[input] {key} must be \"off\", \"observe\" or \"apply\", not {}",
            crate::fmt::quoted(other)
        )),
    }
}

/// MAN-496: a conditioning stage mode as it is written and printed.
pub(crate) fn stage_mode_str(mode: manta_dsp::condition::StageMode) -> &'static str {
    match mode {
        manta_dsp::condition::StageMode::Off => "off",
        manta_dsp::condition::StageMode::Observe => "observe",
        manta_dsp::condition::StageMode::Apply => "apply",
    }
}

/// MAN-141: `input.spectrum_udp` and `input.spectrum_name`, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpectrumOut {
    /// The N1MM+ computer's unicast address and port.
    pub dest: std::net::SocketAddr,
    /// `input.spectrum_name`; `None` sends as `manta <input name>`.
    pub name: Option<String>,
}

impl SpectrumOut {
    /// The source name N1MM+ lists for the input named `input`.
    pub fn source_name(&self, input: &str) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| format!("manta {input}"))
    }
}

/// MAN-141: the longest `input.spectrum_name`.
const MAX_SPECTRUM_NAME_CHARS: usize = 64;

/// MAN-141: `input.spectrum_udp`/`input.spectrum_name` as a feed, or `None`
/// when neither is set.
fn spectrum_out(t: &InputToml) -> std::result::Result<Option<SpectrumOut>, String> {
    let Some(text) = t.spectrum_udp.as_deref() else {
        return match t.spectrum_name {
            Some(_) => Err("input.spectrum_name needs input.spectrum_udp".to_string()),
            None => Ok(None),
        };
    };
    let dest: std::net::SocketAddr = text.parse().map_err(|_| {
        format!(
            "input.spectrum_udp must be an IP address and port such as \"127.0.0.1:{}\", \
             got {}",
            manta_server::spectrum::N1MM_SPECTRUM_PORT,
            crate::fmt::quoted(text)
        )
    })?;
    // An IPv4-mapped IPv6 address is checked as the IPv4 address it is.
    let ip = dest.ip().to_canonical();
    let broadcast = matches!(ip, std::net::IpAddr::V4(v4) if v4.is_broadcast());
    if dest.port() == 0 || ip.is_unspecified() || ip.is_multicast() || broadcast {
        return Err(format!(
            "input.spectrum_udp must be the unicast address and port of the computer running \
             N1MM+, such as \"127.0.0.1:{}\"; got {}",
            manta_server::spectrum::N1MM_SPECTRUM_PORT,
            crate::fmt::quoted(text)
        ));
    }
    if let Some(name) = &t.spectrum_name {
        let chars = name.chars().count();
        if chars == 0 || chars > MAX_SPECTRUM_NAME_CHARS || name.chars().any(char::is_control) {
            return Err(format!(
                "input.spectrum_name must be 1 to {MAX_SPECTRUM_NAME_CHARS} characters with no \
                 control characters"
            ));
        }
    }
    Ok(Some(SpectrumOut {
        dest,
        name: t.spectrum_name.clone(),
    }))
}

/// `Debug` is by hand (MAN-538): it never prints the Kiwi password.
#[derive(Clone, PartialEq)]
pub(crate) enum SourceFromFile {
    Audio {
        device: Option<String>,
    },
    /// `realtime`/`looped` are MAN-269's paced and looping replay; `run`
    /// applies them, `soak`/`doctor` ignore them with a note.
    File {
        path: PathBuf,
        iq: bool,
        realtime: bool,
        looped: bool,
        /// MAN-309: `iq_format`/`sample_rate_hz` -- a headerless IQ file
        /// in this layout at this stored rate, centred on
        /// `input.center_freq_hz`. `None`: a WAV or a manta recording.
        raw: Option<(manta_input::RawIqFormat, f64)>,
    },
    Kiwi {
        host: String,
        port: u16,
        freq_hz: f64,
        password: String,
    },
    Sdrconnect {
        host: String,
        port: u16,
        freq_hz: f64,
        lna_state: Option<u32>,
    },
    /// MAN-733: a radio program's TCI server; the program owns the centre.
    Tci {
        host: String,
        port: u16,
        rate_hz: Option<u32>,
    },
    /// MAN-732: an RTL-SDR dongle behind an rtl_tcp server. `freq_hz` is
    /// the true RF centre; the tuner is set to `freq_hz + freq_offset_hz`.
    RtlTcp {
        host: String,
        port: u16,
        freq_hz: f64,
        rate_hz: u32,
        gain_db: Option<f64>,
        direct_sampling: manta_input::rtl_tcp::DirectSampling,
        freq_offset_hz: i64,
    },
    Soapy {
        driver: String,
        freq_hz: f64,
        rate_hz: f64,
        gain_db: Option<f64>,
    },
    Hpsdr {
        receivers: Option<usize>,
        host: Option<String>,
        mac: Option<String>,
        port: u16,
        /// MAN-305 D2: `input.protocol`, `Auto` when absent.
        protocol: manta_input::hpsdr::HpsdrProtocol,
        freq_hz: f64,
        rate_hz: f64,
        /// MAN-308: `input.auto_attenuation`, `false` when absent; never
        /// `true` with `protocol = "1"`.
        auto_attenuation: bool,
    },
    /// MAN-140: one ka9q-radio (radiod) IQ channel. `group` passed
    /// `check_group` at load; a host name is resolved at open.
    Ka9q {
        group: String,
        port: u16,
        ssrc: Option<u32>,
        interface: Option<Ipv4Addr>,
    },
}

/// MAN-538: the derived output, except the Kiwi `password` reads
/// `<redacted>`. Destructured without `..`, so a new field fails to compile
/// until it is listed here.
impl std::fmt::Debug for SourceFromFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceFromFile::Audio { device } => {
                f.debug_struct("Audio").field("device", device).finish()
            }
            SourceFromFile::File {
                path,
                iq,
                realtime,
                looped,
                raw,
            } => f
                .debug_struct("File")
                .field("path", path)
                .field("iq", iq)
                .field("realtime", realtime)
                .field("looped", looped)
                .field("raw", raw)
                .finish(),
            SourceFromFile::Kiwi {
                host,
                port,
                freq_hz,
                password: _,
            } => f
                .debug_struct("Kiwi")
                .field("host", host)
                .field("port", port)
                .field("freq_hz", freq_hz)
                .field("password", &format_args!("<redacted>"))
                .finish(),
            SourceFromFile::Sdrconnect {
                host,
                port,
                freq_hz,
                lna_state,
            } => f
                .debug_struct("Sdrconnect")
                .field("host", host)
                .field("port", port)
                .field("freq_hz", freq_hz)
                .field("lna_state", lna_state)
                .finish(),
            SourceFromFile::Tci {
                host,
                port,
                rate_hz,
            } => f
                .debug_struct("Tci")
                .field("host", host)
                .field("port", port)
                .field("rate_hz", rate_hz)
                .finish(),
            SourceFromFile::RtlTcp {
                host,
                port,
                freq_hz,
                rate_hz,
                gain_db,
                direct_sampling,
                freq_offset_hz,
            } => f
                .debug_struct("RtlTcp")
                .field("host", host)
                .field("port", port)
                .field("freq_hz", freq_hz)
                .field("rate_hz", rate_hz)
                .field("gain_db", gain_db)
                .field("direct_sampling", direct_sampling)
                .field("freq_offset_hz", freq_offset_hz)
                .finish(),
            SourceFromFile::Soapy {
                driver,
                freq_hz,
                rate_hz,
                gain_db,
            } => f
                .debug_struct("Soapy")
                .field("driver", driver)
                .field("freq_hz", freq_hz)
                .field("rate_hz", rate_hz)
                .field("gain_db", gain_db)
                .finish(),
            SourceFromFile::Hpsdr {
                receivers,
                host,
                mac,
                port,
                protocol,
                freq_hz,
                rate_hz,
                auto_attenuation,
            } => f
                .debug_struct("Hpsdr")
                .field("receivers", receivers)
                .field("host", host)
                .field("mac", mac)
                .field("port", port)
                .field("protocol", protocol)
                .field("freq_hz", freq_hz)
                .field("rate_hz", rate_hz)
                .field("auto_attenuation", auto_attenuation)
                .finish(),
            SourceFromFile::Ka9q {
                group,
                port,
                ssrc,
                interface,
            } => f
                .debug_struct("Ka9q")
                .field("group", group)
                .field("port", port)
                .field("ssrc", ssrc)
                .field("interface", interface)
                .finish(),
        }
    }
}

impl SourceFromFile {
    pub(crate) fn kind(&self) -> InputKind {
        match self {
            SourceFromFile::Audio { .. } => InputKind::Audio,
            SourceFromFile::File { .. } => InputKind::File,
            SourceFromFile::Kiwi { .. } => InputKind::Kiwi,
            SourceFromFile::Soapy { .. } => InputKind::Soapy,
            SourceFromFile::Hpsdr { .. } => InputKind::Hpsdr,
            SourceFromFile::Ka9q { .. } => InputKind::Ka9q,
            SourceFromFile::Sdrconnect { .. } => InputKind::Sdrconnect,
            SourceFromFile::Tci { .. } => InputKind::Tci,
            SourceFromFile::RtlTcp { .. } => InputKind::RtlTcp,
        }
    }

    /// The tuned centre, for the types that take `freq_hz`.
    pub(crate) fn freq_hz(&self) -> Option<f64> {
        match self {
            SourceFromFile::Kiwi { freq_hz, .. }
            | SourceFromFile::Sdrconnect { freq_hz, .. }
            | SourceFromFile::RtlTcp { freq_hz, .. }
            | SourceFromFile::Soapy { freq_hz, .. }
            | SourceFromFile::Hpsdr { freq_hz, .. } => Some(*freq_hz),
            _ => None,
        }
    }
}

/// `--config`'s fallback: a non-empty `MANTA_CONFIG`, read as an `OsString`
/// so a non-UTF-8 path works.
pub(crate) fn config_path_from_env(vars: &[(OsString, OsString)]) -> Option<PathBuf> {
    vars.iter()
        .find(|(k, v)| k == ENV_CONFIG && !v.is_empty())
        .map(|(_, v)| PathBuf::from(v))
}

/// Reads, checks and types the config file (if any) plus, with `Env::Read`,
/// the `MANTA_*` overlay. Every error names the file, table and key.
pub(crate) fn load(path: Option<&Path>, env: Env<'_>) -> Result<Loaded> {
    let (origin, mut doc) = match path {
        Some(p) => (p.display().to_string(), read_doc(p)?),
        None => ("environment".to_string(), toml::Table::new()),
    };
    let base_dir = path.map(|p| match p.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    });
    check_top_level(&doc, &origin)?;
    // MAN-774: before the collapse and the overlay, which make a file value
    // indistinguishable from an environment one.
    let file_secrets = file_secret_keys(&doc);
    // MAN-13: a one-entry `[[input]]` is the single form.
    if let Some(toml::Value::Array(entries)) = doc.get("input") {
        if entries.len() == 1 && entries[0].is_table() {
            let only = entries[0].clone();
            doc.insert("input".into(), only);
        }
    }
    let overlay = match env {
        Env::Ignore => EnvOverlay::default(),
        Env::Read(vars) => apply_env_overlay(&mut doc, vars)?,
    };
    reject_constant_only_keys(&doc, &origin)?;

    let server = take_typed::<ServerConfig>(&doc, "server", &origin, &overlay)?;
    // MAN-138: the location keys' cross-key rules, before any source or
    // listener opens (the same point `[input]`'s `validate_input` runs).
    if let Some(s) = &server {
        s.station_location()
            .map_err(|e| anyhow!("{origin}: [server]: {e}{}", overlay.suffix("server")))?;
    }
    let rbn_uplink = take_uplinks(&doc, &origin)?;
    if !rbn_uplink.is_empty() && server.is_none() {
        bail!(
            "{origin}: [[rbn_uplink]] needs a [server] table (the uplink forwards the spots \
             the servers publish)"
        );
    }
    // MAN-319: a live uplink (`dry_run = false`) will one day register with
    // the collector, and registration carries the station's 6-character
    // locator. Refuse at config load -- every entry point (check, run,
    // doctor, SIGHUP reload) shares this -- rather than letting a live
    // uplink start without it. Dry-run blocks are exempt: rehearsal must
    // not need what only the live path transmits. `station_location` above
    // has already rejected any malformed grid, so only absent / 4 / 6
    // remain to tell apart.
    for uplink in &rbn_uplink {
        if uplink.enabled && !uplink.dry_run {
            let grid = server.as_ref().and_then(|s| s.operator_grid.as_deref());
            if !grid.is_some_and(|g| g.chars().count() == 6) {
                let short = short_grid_suffix(grid);
                bail!(
                    "{origin}: [[rbn_uplink]] target {}:{} has dry_run = false -- sending \
                     spots needs [server].operator_grid set to a 6-character Maidenhead \
                     locator (e.g. \"FN03ab\"){short}",
                    uplink.target_host,
                    uplink.target_port,
                );
            }
        }
    }
    let skimmer_relay = take_relays::<SkimmerRelayConfig>(&doc, "skimmer_relay", &origin)?;
    let wsjtx_relay = take_relays::<WsjtxRelayConfig>(&doc, "wsjtx_relay", &origin)?;
    check_relays(
        &origin,
        server.as_ref(),
        &rbn_uplink,
        &skimmer_relay,
        &wsjtx_relay,
    )?;
    let pskreporter = take_typed::<PskReporterConfig>(&doc, "pskreporter", &origin, &overlay)?;
    let wsjtx_output = take_relays::<WsjtxOutputConfig>(&doc, "wsjtx_output", &origin)?;
    check_spot_outputs(
        &origin,
        server.as_ref(),
        pskreporter.as_ref(),
        &wsjtx_output,
    )?;
    let mut notes = Vec::new();
    let rbn_compare = take_typed::<RbnCompareConfig>(&doc, "rbn_compare", &origin, &overlay)?;
    if let Some(rc) = &rbn_compare {
        rc.validate()
            .map_err(|e| anyhow!("{origin}: {e}{}", overlay.suffix("rbn_compare")))?;
        match &server {
            None if rc.enabled => bail!("{}", rbn_compare_needs_server(&origin)),
            None => notes.push(RBN_COMPARE_INERT_NOTE.to_string()),
            Some(s) => rc
                .check_spotters_against_station(&s.station_callsign)
                .map_err(|e| anyhow!("{origin}: {e}{}", overlay.suffix("rbn_compare")))?,
        }
    }
    let callsign_lookup =
        take_typed::<CallsignLookupConfig>(&doc, "callsign_lookup", &origin, &overlay)?;
    if let Some(cl) = &callsign_lookup {
        cl.validate()
            .map_err(|e| anyhow!("{origin}: {e}{}", overlay.suffix("callsign_lookup")))?;
    }
    let decode_toml =
        take_typed::<DecodeConfigToml>(&doc, "decode", &origin, &overlay)?.unwrap_or_default();
    let mut decode = crate::validate_decode_config(decode_toml.into_decode_config(), &origin)?;
    let detector = take_typed::<DetectorConfigToml>(&doc, "detector", &origin, &overlay)?
        .unwrap_or_default()
        .into_detector_config()
        .map_err(|e| anyhow!("{origin}: [detector]: {e}"))?;
    let resolve_path = |table: &str, key: &str, p: PathBuf| -> PathBuf {
        match &base_dir {
            Some(dir) if p.is_relative() && !overlay.keys.contains(&(table.into(), key.into())) => {
                dir.join(p)
            }
            _ => p,
        }
    };
    // MAN-645: a relative `learned_weights` sits beside the config file,
    // as every other path key does, so a daemon started from `/` reads
    // the file `config check` read.
    decode.refine.learned_weights = decode
        .refine
        .learned_weights
        .take()
        .map(|p| resolve_path("decode.refine", "learned_weights", p));
    let spot_toml = take_typed::<SpotToml>(&doc, "spot", &origin, &overlay)?.unwrap_or_default();
    let spot_err = |e: String| anyhow!("{origin}: [spot]: {e}{}", overlay.suffix("spot"));
    let spot = SpotFile {
        allowlist: spot_toml.allowlist.unwrap_or_default(),
        blocklist_path: spot_toml
            .blocklist_path
            .map(|p| resolve_path("spot", "blocklist_path", p)),
        notch_path: spot_toml
            .notch_path
            .map(|p| resolve_path("spot", "notch_path", p)),
        cty_path: spot_toml
            .cty_path
            .map(|p| resolve_path("spot", "cty_path", p)),
        scp_path: spot_toml
            .scp_path
            .map(|p| resolve_path("spot", "scp_path", p)),
        calls_heard_path: spot_toml
            .calls_heard_path
            .map(|p| resolve_path("spot", "calls_heard_path", p)),
        refresh_lists: spot_toml.refresh_lists.unwrap_or(false),
        list_cache_dir: spot_toml
            .list_cache_dir
            .map(|p| resolve_path("spot", "list_cache_dir", p)),
        cty_url: check_list_url("cty_url", spot_toml.cty_url).map_err(&spot_err)?,
        scp_url: check_list_url("scp_url", spot_toml.scp_url).map_err(&spot_err)?,
        pattern_url: check_list_url("pattern_url", spot_toml.pattern_url).map_err(&spot_err)?,
        cty_sha256: check_pin("cty_sha256", spot_toml.cty_sha256).map_err(&spot_err)?,
        scp_sha256: check_pin("scp_sha256", spot_toml.scp_sha256).map_err(&spot_err)?,
        pattern_path: spot_toml
            .pattern_path
            .map(|p| resolve_path("spot", "pattern_path", p)),
        validation_level: spot_toml.validation_level,
        repetition_fusion: spot_toml.repetition_fusion.unwrap_or(false),
        resegment: spot_toml.resegment.unwrap_or(false),
        repetition_count: spot_toml.repetition_count,
        station_memory_s: spot_toml.station_memory_s.unwrap_or(0),
        station_memory_unlisted_copies: spot_toml.station_memory_unlisted_copies.unwrap_or(0),
        bust_suppression: spot_toml.bust_suppression.unwrap_or(false),
        signoff_self_id_copies: spot_toml.signoff_self_id_copies.unwrap_or(0),
        contest_names: spot_toml.contest_names.unwrap_or(false),
        known_call_copies: check_known_call_copies(spot_toml.known_call_copies.unwrap_or(0))
            .map_err(&spot_err)?,
        heard_call_copies: check_heard_call_copies(spot_toml.heard_call_copies.unwrap_or(0))
            .map_err(&spot_err)?,
        misread_hold: spot_toml.misread_hold.unwrap_or(false),
        active_calls_path: spot_toml
            .active_calls_path
            .map(|p| resolve_path("spot", "active_calls_path", p)),
    };
    let inputs = match doc.get("input") {
        Some(toml::Value::Array(entries)) if !entries.is_empty() => take_input_array(
            entries,
            &origin,
            &|key, p| resolve_path("input", key, p),
            &mut notes,
        )?,
        _ => {
            let input_toml =
                take_typed::<InputToml>(&doc, "input", &origin, &overlay)?.unwrap_or_default();
            let name = match input_toml.name.clone() {
                Some(name) => {
                    check_input_name(&name).map_err(|e| anyhow!("{origin}: {e}"))?;
                    name
                }
                None => input_toml.kind.map_or("audio", InputKind::name).to_string(),
            };
            let (inputs, entry_notes) = take_entry(input_toml, name, None, "[input]", &|key, p| {
                resolve_path("input", key, p)
            })
            .map_err(|e| anyhow!("{origin}: [input]: {e}{}", overlay.suffix("input")))?;
            notes.extend(entry_notes);
            if inputs.len() > manta_engine::MAX_INPUTS {
                bail!(
                    "{origin}: input.bands plans {} for [input] ({}), and manta runs at most {} \
                     inputs; list fewer bands",
                    manta_server::band_plan::count_streams(inputs.len()),
                    plan_list(&inputs),
                    manta_engine::MAX_INPUTS
                );
            }
            check_stream_names(&inputs, &origin)?;
            check_spectrum_feeds(&inputs, &origin)?;
            if inputs.len() > 1 {
                check_input_entries(&inputs, &origin)?;
            }
            inputs
        }
    };
    // MAN-485 D4: every config entry point shares these publication and
    // build-feature rules, including SIGHUP's restart-only validation.
    if inputs
        .iter()
        .any(|input| !input.input.shared.digital_modes.is_empty())
    {
        if server.is_none() {
            bail!(
                "{origin}: [input]: digital_modes publishes FT8/FT4 spots on the JSON stream, which needs a [server] table{}",
                overlay.suffix("input")
            );
        }
        if !manta_engine::ftx::decoder_compiled() {
            bail!(
                "{origin}: [input]: digital_modes needs a manta built with the ftx feature (cargo build --release -p manta-cli --features ftx, Linux or macOS); this build has features: {}{}",
                crate::build_info::FEATURES,
                overlay.suffix("input")
            );
        }
    }
    let input = inputs[0].input.clone();
    let band_sets = take_band_sets(&doc, &inputs, &origin)?;
    let recording = take_recording(&doc, &inputs, &origin, base_dir.as_deref())?;
    let ensemble = take_ensemble(&doc, &origin, base_dir.as_deref())?;

    let mut env_vars: Vec<String> = overlay.vars_by_table.into_values().flatten().collect();
    env_vars.sort();
    Ok(Loaded {
        origin,
        server,
        rbn_uplink,
        rbn_compare,
        skimmer_relay,
        wsjtx_relay,
        pskreporter,
        wsjtx_output,
        callsign_lookup,
        decode,
        detector,
        spot,
        input,
        inputs,
        band_sets,
        recording,
        ensemble,
        present: doc.keys().cloned().collect(),
        raw: doc,
        env_vars,
        notes,
        file_secrets,
    })
}

/// MAN-774: the secret keys the file sets to a non-empty string, as labels.
/// `doc` is the file as written: before the one-entry `[[input]]` collapse
/// and the `MANTA_*` overlay. A disabled `[callsign_lookup]` still counts:
/// its password is in the file all the same.
fn file_secret_keys(doc: &toml::Table) -> Vec<&'static str> {
    fn set(table: &toml::Table, key: &str) -> bool {
        matches!(table.get(key), Some(toml::Value::String(s)) if !s.is_empty())
    }
    let mut keys = Vec::new();
    match doc.get("input") {
        Some(toml::Value::Table(t)) if set(t, "password") => keys.push("[input] password"),
        Some(toml::Value::Array(entries))
            if entries
                .iter()
                .any(|e| e.as_table().is_some_and(|t| set(t, "password"))) =>
        {
            keys.push("[[input]] password");
        }
        _ => {}
    }
    if let Some(toml::Value::Table(t)) = doc.get("callsign_lookup") {
        if set(t, "qrz_password") {
            keys.push("[callsign_lookup] qrz_password");
        }
    }
    keys
}

/// MAN-774: one line saying that `path` holds `secrets` and that every
/// local user can read it, or `None` when there is no secret or the
/// other-read bit (`mode & 0o004`) is clear. Group bits are not examined:
/// a 0640 file is the documented Docker and macOS setup. Never a value or
/// a length. The caller prefixes `note: ` or `warning: `.
pub(crate) fn readable_secrets_text(secrets: &[&str], path: &Path, mode: u32) -> Option<String> {
    if secrets.is_empty() || mode & 0o004 == 0 {
        return None;
    }
    let what = if secrets.len() == 1 {
        "a password"
    } else {
        "passwords"
    };
    Some(format!(
        "{} holds {what} ({}) that other users on this machine can read -- run chmod 600 {}",
        path.display(),
        secrets.join(", "),
        shell_word(&path.display().to_string()),
    ))
}

/// `word` as one POSIX shell word: bare when every character is safe,
/// otherwise single-quoted with `'` written as `'\''`.
fn shell_word(word: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-+,:@%=".contains(c);
    if !word.is_empty() && word.chars().all(safe) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// MAN-774: the file's permission bits, following a symlink (a link's own
/// mode is always 0777 and says nothing). `None` when it cannot be read.
#[cfg(unix)]
fn file_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).ok().map(|m| m.permissions().mode())
}

/// MAN-774: no Unix mode bits to read; Windows stays silent.
#[cfg(not(unix))]
fn file_mode(_path: &Path) -> Option<u32> {
    None
}

/// MAN-774: `readable_secrets_text` for the file `loaded` came from, with
/// its mode read from disk. `config check` prints it as a note; `run` logs
/// it once as a warning at startup.
pub(crate) fn readable_secrets(loaded: &Loaded, path: &Path) -> Option<String> {
    readable_secrets_text(&loaded.file_secrets, path, file_mode(path)?)
}

/// MAN-301: an enabled `[rbn_compare]` (from the file, the environment or
/// `--rbn-compare`) without `[server]`.
pub(crate) fn rbn_compare_needs_server(origin: &str) -> String {
    format!(
        "{origin}: [rbn_compare] needs a [server] table (grades are published on the JSON \
         stream and /metrics, which only the daemon runs)"
    )
}

/// MAN-301: a disabled `[rbn_compare]` without `[server]` is inert.
pub(crate) const RBN_COMPARE_INERT_NOTE: &str = "note: [rbn_compare] is off and ignored";

/// `check_top_level`'s list of the tables manta reads, built from
/// `KNOWN_TABLES` so a new table cannot drift it. `rbn_uplink` is an array
/// of tables, so it keeps its double brackets.
fn known_tables_list() -> String {
    KNOWN_TABLES
        .iter()
        .map(|t| match *t {
            "rbn_uplink" | "skimmer_relay" | "wsjtx_relay" | "wsjtx_output" | "band_set" => {
                format!("[[{t}]]")
            }
            _ => format!("[{t}]"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn read_doc(p: &Path) -> Result<toml::Table> {
    let bytes = std::fs::read(p).with_context(|| format!("reading config file {}", p.display()))?;
    let text = String::from_utf8(bytes)
        .map_err(|e| anyhow!("config file {} is not valid UTF-8: {e}", p.display()))?;
    toml::from_str::<toml::Table>(crate::strip_bom(&text))
        .map_err(|e| anyhow!("parsing config file {}: {e}", p.display()))
}

/// D2: unknown tables, top-level scalars and wrongly shaped known tables are
/// hard errors that name the offender.
fn check_top_level(doc: &toml::Table, origin: &str) -> Result<()> {
    for (key, value) in doc {
        let is_table = value.is_table()
            || value
                .as_array()
                .is_some_and(|a| !a.is_empty() && a.iter().all(toml::Value::is_table));
        if !KNOWN_TABLES.contains(&key.as_str()) {
            if !is_table {
                bail!(
                    "unrecognized top-level key `{key}` in {origin} -- keys belong inside a \
                     table such as [server]"
                );
            }
            let suggestion = KNOWN_TABLES
                .iter()
                .filter(|known| levenshtein(key, known) <= 2)
                .min_by_key(|known| levenshtein(key, known))
                .map(|known| format!(" (did you mean [{known}]?)"))
                .unwrap_or_default();
            bail!(
                "unrecognized table [{key}] in {origin}{suggestion} -- manta reads {}",
                known_tables_list()
            );
        }
        match (key.as_str(), value) {
            (
                "rbn_uplink" | "skimmer_relay" | "wsjtx_relay" | "wsjtx_output" | "band_set",
                toml::Value::Array(_),
            ) => {}
            (
                name @ ("rbn_uplink" | "skimmer_relay" | "wsjtx_relay" | "wsjtx_output"
                | "band_set"),
                _,
            ) => {
                bail!("{origin}: {name} must be written [[{name}]] (an array of tables)")
            }
            // MAN-13: several receivers, one entry each.
            ("input", toml::Value::Array(_)) => {}
            (_, toml::Value::Table(_)) => {}
            (_, toml::Value::Array(_)) => {
                bail!("{origin}: [[{key}]] is not supported -- use a single [{key}] table")
            }
            _ => bail!("{origin}: `{key}` must be a table ([{key}]), not a value"),
        }
    }
    Ok(())
}

/// D3: SPEC §9 lists these keys for reference, but they are still constants.
fn reject_constant_only_keys(doc: &toml::Table, origin: &str) -> Result<()> {
    for (table, key, home) in CONSTANT_ONLY_KEYS {
        if doc
            .get(*table)
            .and_then(toml::Value::as_table)
            .is_some_and(|t| t.contains_key(*key))
        {
            bail!(
                "{origin}: {table}.{key} is not configurable yet: it is a compile-time constant \
                 in {home} (SPEC §9 lists it for reference)"
            );
        }
    }
    for (table, key, why) in SOURCE_DERIVED_KEYS {
        if doc
            .get(*table)
            .and_then(toml::Value::as_table)
            .is_some_and(|t| t.contains_key(*key))
        {
            bail!("{origin}: {table}.{key} is not configurable: it is {why}");
        }
    }
    Ok(())
}

fn take_typed<T: serde::de::DeserializeOwned>(
    doc: &toml::Table,
    table: &str,
    origin: &str,
    overlay: &EnvOverlay,
) -> Result<Option<T>> {
    let Some(value) = doc.get(table) else {
        return Ok(None);
    };
    value
        .clone()
        .try_into::<T>()
        .map(Some)
        .map_err(|e| anyhow!("{origin}: [{table}]: {e}{}", overlay.suffix(table)))
}

/// MAN-320: a `[[skimmer_relay]]`/`[[wsjtx_relay]]` array, typed, as
/// `take_uplinks` reads `[[rbn_uplink]]`.
fn take_relays<T: serde::de::DeserializeOwned>(
    doc: &toml::Table,
    table: &str,
    origin: &str,
) -> Result<Vec<T>> {
    let Some(value) = doc.get(table) else {
        return Ok(Vec::new());
    };
    value
        .clone()
        .try_into::<Vec<T>>()
        .map_err(|e| anyhow!("{origin}: [[{table}]]: {e}"))
}

/// MAN-320 (D3/D12): the cross-table rules for both relay tables.
fn check_relays(
    origin: &str,
    server: Option<&ServerConfig>,
    rbn_uplink: &[RbnUplinkConfig],
    skimmer_relay: &[SkimmerRelayConfig],
    wsjtx_relay: &[WsjtxRelayConfig],
) -> Result<()> {
    for r in skimmer_relay {
        r.validate().map_err(|e| anyhow!("{origin}: {e}"))?;
    }
    for r in wsjtx_relay {
        r.validate().map_err(|e| anyhow!("{origin}: {e}"))?;
    }
    let uplink_on = server.is_some() && rbn_uplink.iter().any(|u| u.enabled);
    let needs_uplink = |table: &str, label: &str| {
        anyhow!(
            "{origin}: [[{table}]] {label} forwards spots only through [[rbn_uplink]] -- add an \
             enabled [[rbn_uplink]] block, or set enabled = false on this relay"
        )
    };
    let mut seen = std::collections::BTreeSet::new();
    for r in skimmer_relay {
        let label = r.label();
        if !seen.insert(label.clone()) {
            bail!("{origin}: [[skimmer_relay]] {label} is listed twice");
        }
        if r.enabled && !uplink_on {
            return Err(needs_uplink("skimmer_relay", &label));
        }
        if let Some(server) = server {
            let own = std::iter::once(server.station_callsign.as_str()).chain(
                rbn_uplink
                    .iter()
                    .filter_map(|u| u.login_callsign.as_deref()),
            );
            for call in own {
                if call.eq_ignore_ascii_case(&r.callsign) {
                    bail!(
                        "{origin}: [[skimmer_relay]] {label} has callsign = \"{}\", this \
                         station's own call -- a skimmer relay forwards another skimmer's spots \
                         under that skimmer's own call (e.g. \"{}-2\"); manta already forwards \
                         its own",
                        r.callsign,
                        manta_server::config::strip_ssid(&r.callsign),
                    );
                }
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for r in wsjtx_relay {
        let label = r.label();
        if !seen.insert(label.clone()) {
            bail!("{origin}: [[wsjtx_relay]] {label} is listed twice");
        }
        if r.enabled && !uplink_on {
            return Err(needs_uplink("wsjtx_relay", &label));
        }
    }
    Ok(())
}

/// MAN-142 (D3, D8, D13): the cross-table rules for `[pskreporter]` and
/// `[[wsjtx_output]]`. Both read the spots the servers publish, so an
/// enabled one needs `[server]`; PSKReporter also needs the station's
/// locator, because every report is placed at it.
fn check_spot_outputs(
    origin: &str,
    server: Option<&ServerConfig>,
    pskreporter: Option<&PskReporterConfig>,
    wsjtx_output: &[WsjtxOutputConfig],
) -> Result<()> {
    if let Some(p) = pskreporter {
        p.validate().map_err(|e| anyhow!("{origin}: {e}"))?;
        if p.enabled {
            let Some(server) = server else {
                bail!(
                    "{origin}: [pskreporter] needs a [server] table (it reports the spots the \
                     servers publish)"
                );
            };
            // `station_location` already ran in `load` for `[server]`, so
            // only "absent" is left to refuse here.
            if !matches!(server.station_location(), Ok(Some(_))) {
                bail!(
                    "{origin}: [pskreporter] is enabled but [server] has no location -- set \
                     [server].operator_grid (e.g. \"EM10dh\") or operator_lat and operator_lon; \
                     PSKReporter places every report at the receiver's locator"
                );
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for w in wsjtx_output {
        w.validate().map_err(|e| anyhow!("{origin}: {e}"))?;
        let label = w.label();
        if !seen.insert(label.clone()) {
            bail!("{origin}: [[wsjtx_output]] {label} is listed twice");
        }
        if w.enabled && server.is_none() {
            bail!(
                "{origin}: [[wsjtx_output]] needs a [server] table (it sends the spots the \
                 servers publish)"
            );
        }
    }
    Ok(())
}

fn take_uplinks(doc: &toml::Table, origin: &str) -> Result<Vec<RbnUplinkConfig>> {
    let Some(value) = doc.get("rbn_uplink") else {
        return Ok(Vec::new());
    };
    value
        .clone()
        .try_into::<Vec<RbnUplinkConfig>>()
        .map_err(|e| anyhow!("{origin}: [[rbn_uplink]]: {e}"))
}

/// MAN-319's locator gate names a set-but-too-short grid so the operator
/// sees which value to fix; empty when no grid is configured at all.
fn short_grid_suffix(grid: Option<&str>) -> String {
    match grid {
        Some(g) => format!(" -- \"{g}\" is only {} characters", g.chars().count()),
        None => String::new(),
    }
}

fn finite_positive(key: &str, v: f64) -> std::result::Result<f64, String> {
    if !v.is_finite() || v <= 0.0 {
        return Err(format!(
            "input.{key} must be a finite, positive number, got {v}"
        ));
    }
    Ok(v)
}

/// A float as an operator writes it in Hz: integral values keep one
/// decimal (`30000000.0`, never the bare `30000000`).
fn float_hz(v: f64) -> String {
    if v.is_finite() && v == v.trunc() {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

/// MAN-140 D16: `input.group` is an IPv4 multicast literal or a host name,
/// checked without resolving it. `check_group`'s IPv6 message is a full
/// clause of its own, so it follows a colon; the other reads on from the key.
fn check_ka9q_group(group: String) -> std::result::Result<String, String> {
    match manta_input::ka9q::check_group(&group) {
        Ok(()) => Ok(group),
        Err(msg) if msg.starts_with("IPv6") => Err(format!("input.group: {msg}")),
        Err(msg) => Err(format!("input.group {msg}")),
    }
}

/// `input.ssrc`: an RTP SSRC, 32 bits unsigned.
fn check_ka9q_ssrc(ssrc: i64) -> std::result::Result<u32, String> {
    u32::try_from(ssrc)
        .map_err(|_| format!("input.ssrc must be between 0 and {}, got {ssrc}", u32::MAX))
}

/// `input.interface`: the local IPv4 address to join the group on; an
/// interface name is not accepted.
fn check_ka9q_interface(interface: &str) -> std::result::Result<Ipv4Addr, String> {
    interface
        .parse()
        .map_err(|_| format!("input.interface must be an IPv4 address, got {interface}"))
}

/// D5: type/key consistency, required keys, and the same value checks the
/// equivalent CLI flags apply.
/// MAN-13: an input name is a metric label and a log word: letters,
/// digits, '.', '_' and '-', starting with a letter or digit, at most 32
/// characters.
fn check_input_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.chars().count() <= MAX_INPUT_NAME_CHARS
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !ok {
        let name = crate::fmt::quoted(name);
        bail!(
            "[[input]] name {name} may use only letters, digits, '.', '_' and '-', start with \
             a letter or digit, and be at most {MAX_INPUT_NAME_CHARS} characters"
        );
    }
    Ok(())
}

/// MAN-13: `[[input]]` with two or more entries: each typed, named and
/// validated like `[input]`, then the cross-entry rules. `load()` has
/// already turned a one-entry array into `[input]` (MAN-393).
fn take_input_array(
    entries: &[toml::Value],
    origin: &str,
    resolve_path: &dyn Fn(&str, PathBuf) -> PathBuf,
    notes: &mut Vec<String>,
) -> Result<Vec<NamedInput>> {
    if entries.len() > manta_engine::MAX_INPUTS {
        bail!(
            "{origin}: at most {} [[input]] entries are supported, found {}",
            manta_engine::MAX_INPUTS,
            entries.len()
        );
    }
    let mut inputs: Vec<NamedInput> = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let t = entry
            .clone()
            .try_into::<InputToml>()
            .map_err(|e| anyhow!("{origin}: [[input]] entry {}: {e}", i + 1))?;
        let Some(name) = t.name.clone() else {
            bail!(
                "{origin}: [[input]] entry {} has no name -- with more than one [[input]], give \
                 each one a name, for example name = \"20m\"",
                i + 1
            );
        };
        check_input_name(&name).map_err(|e| anyhow!("{origin}: {e}"))?;
        let quoted = crate::fmt::quoted(&name);
        if inputs
            .iter()
            .any(|n| n.name == name || n.entry.as_deref() == Some(name.as_str()))
        {
            bail!("{origin}: [[input]] name {quoted} is used twice");
        }
        if t.kind.is_none() {
            bail!(
                "{origin}: [[input]] {quoted} has no type -- with more than one [[input]], each \
                 one names its receiver type"
            );
        }
        let section = format!("[[input]] {quoted}");
        let (streams, entry_notes) =
            take_entry(t, name.clone(), Some(name), &section, resolve_path)
                .map_err(|e| anyhow!("{origin}: {section}: {e}"))?;
        notes.extend(entry_notes);
        inputs.extend(streams);
    }
    if inputs.len() > manta_engine::MAX_INPUTS {
        let mut per_entry: Vec<(String, usize)> = Vec::new();
        for n in &inputs {
            let entry = n.entry.clone().unwrap_or_default();
            match per_entry.last_mut() {
                Some((e, count)) if *e == entry => *count += 1,
                _ => per_entry.push((entry, 1)),
            }
        }
        bail!(
            "{origin}: the [[input]] entries plan {} ({}), and manta runs at most {} inputs; \
             list fewer bands",
            manta_server::band_plan::count_streams(inputs.len()),
            per_entry
                .iter()
                .map(|(e, n)| format!("{} {n}", crate::fmt::quoted(e)))
                .collect::<Vec<_>>()
                .join(", "),
            manta_engine::MAX_INPUTS
        );
    }
    check_stream_names(&inputs, origin)?;
    check_spectrum_feeds(&inputs, origin)?;
    check_input_entries(&inputs, origin)?;
    validate_hpsdr_allocations(&inputs, origin)?;
    Ok(inputs)
}

/// Ordered, offline allocation shared by config validation and the daemon.
#[derive(Debug, Clone)]
pub(crate) struct HpsdrAllocation {
    /// MAN-306: `None` discovers the radio at open, selected by `mac`
    /// when set (normalized `AA:BB:CC:DD:EE:FF`).
    pub host: Option<String>,
    pub mac: Option<String>,
    pub port: u16,
    pub rate: f64,
    pub receivers: Option<usize>,
    /// MAN-305: the radio's protocol, taken from the first member. A
    /// lone input may resolve `auto` by discovery at open; several
    /// receivers on one radio speak protocol 1 in manta.
    pub protocol: manta_input::hpsdr::HpsdrProtocol,
    pub members: Vec<usize>,
    pub frequencies: Vec<f64>,
}

impl HpsdrAllocation {
    /// The radio as the operator configured it, for messages: `host:port`,
    /// or how discovery selects it (MAN-306).
    pub fn endpoint(&self) -> String {
        match (&self.host, &self.mac) {
            (Some(host), _) => format!("{host}:{}", self.port),
            (None, Some(mac)) => format!("MAC {mac} (discovery, port {})", self.port),
            (None, None) => format!("discovery (port {})", self.port),
        }
    }
}

pub(crate) fn hpsdr_allocations(inputs: &[NamedInput]) -> Vec<HpsdrAllocation> {
    let mut groups: Vec<HpsdrAllocation> = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        if let Some(SourceFromFile::Hpsdr {
            host,
            mac,
            port,
            protocol,
            rate_hz,
            freq_hz,
            receivers,
            ..
        }) = &input.input.source
        {
            // MAN-306 x MAN-307: entries naming one radio the same way share
            // it -- one host (case-insensitive), or hostless entries with
            // the same MAC selector (or none). Different spellings of one
            // radio are caught when the run resolves them to one address.
            let same_radio = |g: &HpsdrAllocation| {
                g.port == *port
                    && match (&g.host, host) {
                        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                        (None, None) => g.mac == *mac,
                        _ => false,
                    }
            };
            if let Some(group) = groups.iter_mut().find(|g| same_radio(g)) {
                group.members.push(index);
                group.frequencies.push(*freq_hz);
            } else {
                groups.push(HpsdrAllocation {
                    host: host.clone(),
                    mac: mac.clone(),
                    port: *port,
                    rate: *rate_hz,
                    receivers: *receivers,
                    protocol: *protocol,
                    members: vec![index],
                    frequencies: vec![*freq_hz],
                });
            }
        }
    }
    groups
}

fn validate_hpsdr_allocations(inputs: &[NamedInput], origin: &str) -> Result<()> {
    for group in hpsdr_allocations(inputs) {
        let first = &inputs[group.members[0]].name;
        if group.members.len() > 1
            && matches!(group.protocol, manta_input::hpsdr::HpsdrProtocol::Two)
        {
            bail!(
                "{origin}: [[input]] \"{first}\": HPSDR protocol 2 opens one receiver per radio in manta; give each band its own receiver with protocol \"1\""
            );
        }
        // MAN-308 D1: several receivers on one radio run protocol 1, which
        // has no attenuator manta drives.
        if group.members.len() > 1 {
            if let Some(&index) = group.members.iter().find(|&&i| {
                matches!(
                    inputs[i].input.source,
                    Some(SourceFromFile::Hpsdr {
                        auto_attenuation: true,
                        ..
                    })
                )
            }) {
                let name = &inputs[index].name;
                bail!(
                    "{origin}: [[input]] \"{name}\": auto_attenuation needs a radio with one receiver; several receivers on one radio speak protocol 1 in manta"
                );
            }
        }
        for &index in group.members.iter().skip(1) {
            let name = &inputs[index].name;
            if let Some(SourceFromFile::Hpsdr {
                rate_hz,
                receivers,
                protocol,
                ..
            }) = &inputs[index].input.source
            {
                if receivers.is_some() {
                    bail!(
                        "{origin}: [[input]] \"{name}\": receivers belongs on the first input for this HPSDR radio (\"{first}\")"
                    );
                }
                if *protocol != group.protocol {
                    bail!(
                        "{origin}: [[input]] \"{name}\": protocol must match the HPSDR radio's other receivers (set by input \"{first}\")"
                    );
                }
                if *rate_hz != group.rate {
                    bail!(
                        "{origin}: [[input]] \"{name}\": rate_hz must match the HPSDR radio's other receivers ({} Hz, set by input \"{first}\")",
                        group.rate
                    );
                }
            }
        }
        if let Some(capacity) = group.receivers {
            if group.members.len() > capacity {
                bail!(
                    "{origin}: [[input]] \"{first}\": HPSDR radio at {} declares {capacity} receivers; {} bands are configured",
                    group.endpoint(),
                    group.members.len()
                );
            }
        }
        manta_input::HpsdrConfig {
            // Offline: validation never reads the host.
            host: group.host.clone().unwrap_or_default(),
            port: group.port,
            ddc_count: group.members.len(),
            sample_rate_hz: group.rate,
            center_freq_hz: group.frequencies.clone(),
            auto_attenuation: None,
        }
        .validate()
        .map_err(|e| anyhow!("{origin}: [[input]] \"{first}\": {e}"))?;
    }
    Ok(())
}

/// MAN-310: one config entry's inputs: the entry itself, or with `bands`
/// one copy per planned stream (`freq_hz` = the stream's centre), each
/// checked by `validate_input` like a hand-written entry. Returns the
/// inputs and the plan's notes, prefixed with `section`.
fn take_entry(
    t: InputToml,
    name: String,
    entry: Option<String>,
    section: &str,
    resolve_path: &dyn Fn(&str, PathBuf) -> PathBuf,
) -> std::result::Result<(Vec<NamedInput>, Vec<String>), String> {
    use manta_server::band_plan;
    check_input_keys(&t)?;
    let Some(bands) = t.bands.clone() else {
        if t.tuning_range_hz.is_some() {
            return Err("input.tuning_range_hz applies only with input.bands".to_string());
        }
        let input = validate_input(t, resolve_path)?;
        let one = NamedInput {
            name,
            input,
            entry,
            spawn_band_hz: None,
        };
        return Ok((vec![one], Vec::new()));
    };
    iq_conditioning(&t)?;
    if t.freq_hz.is_some() {
        return Err(
            "input.bands and input.freq_hz both set the receiver's centre; keep one".to_string(),
        );
    }
    let range = match t.tuning_range_hz.as_deref() {
        None => band_plan::DEFAULT_TUNING_RANGE_HZ,
        Some(&[lo, hi]) if lo.is_finite() && hi.is_finite() && 0.0 <= lo && lo < hi => (lo, hi),
        Some(v) => {
            return Err(format!(
                "input.tuning_range_hz must be [low, high] in Hz with 0 <= low < high, got [{}]",
                v.iter()
                    .map(|x| float_hz(*x))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    };
    let texts = band_item_texts(&bands)?;
    let items = texts
        .iter()
        .map(|t| band_plan::parse_item(t))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let kind = t
        .kind
        .ok_or_else(|| "input.bands needs input.type (one of kiwi, soapy, hpsdr)".to_string())?;
    let rate_hz = match kind {
        InputKind::Kiwi => None,
        InputKind::Hpsdr => Some(crate::cli_parse::check_hpsdr_rate_hz(
            "input.rate_hz",
            t.rate_hz
                .ok_or("input.rate_hz is required when input.type = \"hpsdr\"")?,
        )?),
        _ => Some(finite_positive(
            "rate_hz",
            t.rate_hz
                .ok_or("input.rate_hz is required when input.type = \"soapy\"")?,
        )?),
    };
    let capture_rate_hz = t
        .capture_rate_hz
        .map(|v| crate::cli_parse::check_capture_rate_hz("input.capture_rate_hz", v))
        .transpose()?;
    let width_hz = crate::band_streams::stream_width_hz(kind, rate_hz, capture_rate_hz);
    let usable_hz = crate::band_streams::usable_width_hz(width_hz);
    let plan = band_plan::plan(&items, range, usable_hz)?;
    let n = plan.streams.len();
    if n > 1 && matches!(kind, InputKind::Hpsdr | InputKind::Soapy) {
        let (why, own) = match kind {
            InputKind::Hpsdr => (
                "bands opens one stream on an HPSDR radio",
                "[[input]] on that radio (several receivers on one radio are one \
                 entry each)",
            ),
            _ => ("manta opens one stream from a SoapySDR device", "device"),
        };
        return Err(format!(
            "input.bands plans {} ({}), but {why}; list bands that fit one stream (a {width_hz} \
             Hz stream skims {} kHz), or give each its own {own}",
            band_plan::count_streams(n),
            plan.band_list(),
            band_plan::exact_khz(usable_hz)
        ));
    }
    // MAN-310 (Codex review, PR #345): one absolute centre override cannot
    // describe several differently tuned streams.
    if n > 1 && t.center_freq_hz.is_some() {
        return Err(format!(
            "input.bands plans {} ({}), but input.center_freq_hz fixes one centre for all of \
             them; drop center_freq_hz, or list bands that fit one stream",
            band_plan::count_streams(n),
            plan.band_list()
        ));
    }
    // MAN-309: one recording file holds one stream's IQ.
    if n > 1 && t.record_iq.is_some() {
        return Err(format!(
            "input.bands plans {} ({}), but input.record_iq names one file for all of them; \
             drop record_iq, or list bands that fit one stream",
            band_plan::count_streams(n),
            plan.band_list()
        ));
    }
    // MAN-141: N1MM+ tells sources apart by name only.
    if n > 1 && t.spectrum_name.is_some() {
        return Err(format!(
            "input.bands plans {} ({}), but input.spectrum_name names one N1MM+ source for all \
             of them; drop spectrum_name (each stream sends as \"manta <stream name>\"), or \
             list bands that fit one stream",
            band_plan::count_streams(n),
            plan.band_list()
        ));
    }
    let shown = texts
        .iter()
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut notes = vec![format!(
        "note: {section}: bands = [{shown}] plans {}",
        plan.summary()
    )];
    notes.extend(
        plan.notes()
            .into_iter()
            .map(|note| format!("note: {section}: {note}")),
    );
    let mut inputs = Vec::with_capacity(n);
    for (i, stream) in plan.streams.iter().enumerate() {
        let mut copy = t.clone();
        copy.bands = None;
        copy.tuning_range_hz = None;
        copy.freq_hz = Some(stream.centre_hz);
        // One instant starts every replayed input (MAN-13): the first
        // stream keeps the entry's replay_epoch.
        if i > 0 {
            copy.replay_epoch = None;
        }
        let input = validate_input(copy, resolve_path)?;
        inputs.push(NamedInput {
            name: match n {
                1 => name.clone(),
                _ => format!("{name}-{}", stream.label),
            },
            input,
            entry: entry.clone(),
            spawn_band_hz: stream.spawn_band_hz,
        });
    }
    Ok((inputs, notes))
}

/// MAN-310: `input.bands` as item texts: a string, a number (its TOML
/// text) or a list of them.
fn band_item_texts(v: &toml::Value) -> std::result::Result<Vec<String>, String> {
    fn one(v: &toml::Value) -> Option<String> {
        match v {
            toml::Value::String(s) => Some(s.clone()),
            toml::Value::Integer(i) => Some(i.to_string()),
            toml::Value::Float(f) => Some(f.to_string()),
            _ => None,
        }
    }
    let wrong = || {
        format!(
            "input.bands must be \"all\", a band such as \"40m\", a centre frequency in kHz \
             such as \"7030\", or a list of them; got {v}"
        )
    };
    match v {
        toml::Value::Array(items) => items.iter().map(|i| one(i).ok_or_else(wrong)).collect(),
        v => one(v).map(|t| vec![t]).ok_or_else(wrong),
    }
}

/// MAN-310: a split plan's streams, per band, for the input-cap message.
fn plan_list(inputs: &[NamedInput]) -> String {
    let mut parts: Vec<(String, usize)> = Vec::new();
    for n in inputs {
        let band = n
            .input
            .source
            .as_ref()
            .and_then(SourceFromFile::freq_hz)
            .map(manta_server::band::band_for_freq_hz)
            .unwrap_or("unknown")
            .to_string();
        match parts.last_mut() {
            Some((b, count)) if *b == band => *count += 1,
            _ => parts.push((band, 1)),
        }
    }
    parts
        .iter()
        .map(|(b, n)| match n {
            1 => b.clone(),
            n => format!("{b} ({n})"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// MAN-310: a generated stream name must fit the name rules and not repeat
/// another input's name.
fn check_stream_names(inputs: &[NamedInput], origin: &str) -> Result<()> {
    for (i, n) in inputs.iter().enumerate() {
        let quoted = crate::fmt::quoted(&n.name);
        if n.name.chars().count() > MAX_INPUT_NAME_CHARS {
            bail!(
                "{origin}: the stream name {quoted} is longer than {MAX_INPUT_NAME_CHARS} \
                 characters; shorten the entry's name"
            );
        }
        if let Some(earlier) = inputs[..i].iter().find(|o| o.name == n.name) {
            bail!(
                "{origin}: the stream name {quoted} is already input {}",
                crate::fmt::quoted(&earlier.name)
            );
        }
    }
    Ok(())
}

/// MAN-141: two feeds to one N1MM+ under one source name would draw as one.
fn check_spectrum_feeds(inputs: &[NamedInput], origin: &str) -> Result<()> {
    let feeds: Vec<_> = inputs
        .iter()
        .filter_map(|n| {
            let out = n.input.shared.spectrum.as_ref()?;
            Some((out.dest, out.source_name(&n.name)))
        })
        .collect();
    for (i, (dest, name)) in feeds.iter().enumerate() {
        if feeds[..i].iter().any(|(d, n)| d == dest && n == name) {
            bail!(
                "{origin}: two inputs send spectrum to {dest} as {}; give each its own \
                 spectrum_name",
                crate::fmt::quoted(name)
            );
        }
    }
    Ok(())
}

/// MAN-13: the rules that relate several `[[input]]` entries.
fn check_input_entries(inputs: &[NamedInput], origin: &str) -> Result<()> {
    let is_file = |n: &NamedInput| matches!(n.input.source, Some(SourceFromFile::File { .. }));
    if let (Some(file), Some(live)) = (
        inputs.iter().find(|n| is_file(n)),
        inputs.iter().find(|n| !is_file(n)),
    ) {
        bail!(
            "{origin}: [[input]] mixes file replay ({}) with a live receiver ({}); one \
             daemon runs either recordings or receivers",
            crate::fmt::quoted(&file.name),
            crate::fmt::quoted(&live.name)
        );
    }
    let mut first_file: Option<(bool, bool)> = None;
    for (i, n) in inputs.iter().enumerate() {
        let name = crate::fmt::quoted(&n.name);
        if i > 0 && n.input.shared.replay_epoch.is_some() {
            bail!(
                "{origin}: [[input]] {name}: replay_epoch belongs on the first [[input]] \
                 entry; every replayed input starts at that instant"
            );
        }
        match &n.input.source {
            Some(SourceFromFile::File {
                realtime, looped, ..
            }) => match first_file {
                None => first_file = Some((*realtime, *looped)),
                Some(first) if first != (*realtime, *looped) => bail!(
                    "{origin}: [[input]] {name}: realtime and loop must match the first file \
                     input's"
                ),
                Some(_) => {}
            },
            Some(SourceFromFile::Audio { .. }) if n.input.shared.center_freq_hz.is_none() => {
                bail!(
                    "{origin}: [[input]] {name}: type = \"audio\" needs center_freq_hz when \
                     there is more than one input, so its frequencies can be compared with the \
                     other inputs'"
                );
            }
            _ => {}
        }
    }
    Ok(())
}

/// MAN-309: `input.iq_format` and `input.sample_rate_hz` describe a
/// headerless IQ file together, and only an IQ one (`iq = true`). Its centre
/// is `input.center_freq_hz` or `--dial-freq-hz`, checked once merged.
fn raw_iq(t: &InputToml) -> std::result::Result<Option<(manta_input::RawIqFormat, f64)>, String> {
    let (format, rate) = match (&t.iq_format, t.sample_rate_hz) {
        (None, None) => return Ok(None),
        (Some(format), Some(rate)) => (format, rate),
        (Some(_), None) => return Err("input.iq_format needs input.sample_rate_hz".to_string()),
        (None, Some(_)) => return Err("input.sample_rate_hz needs input.iq_format".to_string()),
    };
    if t.iq != Some(true) {
        return Err("input.iq_format needs input.iq = true".to_string());
    }
    let format = format
        .parse::<manta_input::RawIqFormat>()
        .map_err(|e| format!("input.iq_format: {e}"))?;
    if !rate.is_finite() || rate <= 0.0 || rate > manta_input::MAX_IQ_WAV_RATE_HZ {
        return Err(format!(
            "input.sample_rate_hz must be above 0 and at most {} Hz, got {rate}",
            manta_input::MAX_IQ_WAV_RATE_HZ as u64
        ));
    }
    Ok(Some((format, rate)))
}

fn check_hpsdr_mac(text: &str) -> std::result::Result<String, String> {
    let mac = crate::cli_parse::parse_hpsdr_mac(text).map_err(|_| {
        "input.mac must contain twelve hexadecimal digits, for example AA:BB:CC:DD:EE:FF"
            .to_string()
    })?;
    Ok(manta_input::hpsdr::discovery::format_mac(&mac))
}

/// MAN-485 D4: accept exact wire spellings and normalize to the mode order.
fn digital_modes(
    texts: Option<&[String]>,
) -> std::result::Result<Vec<manta_engine::ftx::FtxMode>, String> {
    use manta_engine::ftx::FtxMode;
    let mut modes = BTreeSet::new();
    for text in texts.unwrap_or_default() {
        let mode = FtxMode::parse(text).ok_or_else(|| {
            format!(
                "digital_modes: {} is not a mode manta decodes; use \"FT8\", \"FT4\" or both",
                crate::fmt::quoted(text),
            )
        })?;
        if !modes.insert(mode) {
            return Err(format!(
                "digital_modes: {} is repeated; list each mode once",
                crate::fmt::quoted(text)
            ));
        }
    }
    Ok(FtxMode::ALL
        .into_iter()
        .filter(|mode| modes.contains(mode))
        .collect())
}

/// IQ correction is always a fixed, receiver-specific calibration.
fn iq_conditioning(
    t: &InputToml,
) -> std::result::Result<manta_dsp::condition::ConditioningConfig, String> {
    use manta_dsp::condition::{iq::IqCalibration, ConditioningConfig, StageMode};
    let mode = match t.iq_correction.as_deref().unwrap_or("off") {
        "off" => StageMode::Off,
        "observe" => StageMode::Observe,
        "apply" => StageMode::Apply,
        value => {
            return Err(format!(
                "iq_correction must be \"off\", \"observe\" or \"apply\", not {}",
                crate::fmt::quoted(value)
            ));
        }
    };
    let calibration = match (t.iq_gain_ratio, t.iq_phase_deg, t.iq_calibrated_center_hz) {
        (None, None, None) if mode == StageMode::Apply => return Err("iq_correction = \"apply\" needs iq_gain_ratio, iq_phase_deg and iq_calibrated_center_hz".to_string()),
        (None, None, None) => None,
        (Some(gain_ratio), Some(phase_deg), Some(center_freq_hz)) => {
            for (key, value, valid, range) in [
                ("iq_gain_ratio", gain_ratio, (0.5..=2.0).contains(&gain_ratio), "0.5 through 2.0"),
                ("iq_phase_deg", phase_deg, (-45.0..=45.0).contains(&phase_deg), "-45 through 45 degrees"),
                ("iq_calibrated_center_hz", center_freq_hz, center_freq_hz > 0.0, "positive Hz"),
            ] {
                if !value.is_finite() || !valid { return Err(format!("{key} must be finite and {range}")); }
            }
            if t.bands.is_some() { return Err("IQ calibration cannot be used with bands; each stream needs its own calibration".to_string()); }
            let calibration = IqCalibration { gain_ratio, phase_deg, center_freq_hz };
            calibration.validate()?;
            Some(calibration)
        }
        _ => return Err("iq_gain_ratio, iq_phase_deg and iq_calibrated_center_hz must be supplied together".to_string()),
    };
    Ok(ConditioningConfig {
        iq: mode,
        iq_calibration: calibration,
        iq_swap: t.iq_swap.unwrap_or(false),
        ..Default::default()
    })
}

fn validate_input(
    t: InputToml,
    resolve_path: &dyn Fn(&str, PathBuf) -> PathBuf,
) -> std::result::Result<InputFile, String> {
    // Before the shared keys are parsed, so each refused key names TCI.
    if t.kind == Some(InputKind::Tci) {
        check_tci_shared_keys(&t)?;
    }
    let shared = SharedInput {
        digital_modes: digital_modes(t.digital_modes.as_deref())?,
        cw_policy: cw_policy(&t)?,
        conditioning: iq_conditioning(&t)?,
        freq_correction_ppm: t
            .freq_correction_ppm
            .map(crate::cli_parse::check_freq_correction_ppm)
            .transpose()?,
        dc_block: t
            .dc_block
            .as_deref()
            .map(|v| stage_mode("dc_block", v))
            .transpose()?,
        impulse_suppress: t
            .impulse_suppress
            .as_deref()
            .map(|v| stage_mode("impulse_suppress", v))
            .transpose()?,
        center_freq_hz: t
            .center_freq_hz
            .map(|v| crate::cli_parse::check_dial_freq_hz("input.center_freq_hz", v))
            .transpose()?,
        capture_rate_hz: t
            .capture_rate_hz
            .map(|v| crate::cli_parse::check_capture_rate_hz("input.capture_rate_hz", v))
            .transpose()?,
        replay_epoch: t
            .replay_epoch
            .map(|v| crate::cli_parse::check_replay_epoch("input.replay_epoch", v))
            .transpose()?,
        record_iq: t.record_iq.clone().map(|p| resolve_path("record_iq", p)),
        record_required: t.record_required.unwrap_or(false),
        spectrum: spectrum_out(&t)?,
    };
    check_input_keys(&t)?;
    let Some(kind) = t.kind else {
        return Ok(InputFile {
            source: None,
            shared,
        });
    };
    let name = kind.name();
    fn req<T>(v: Option<T>, key: &str, name: &str) -> std::result::Result<T, String> {
        v.ok_or_else(|| format!("input.{key} is required when input.type = \"{name}\""))
    }
    // MAN-310: kiwi, soapy and hpsdr take a centre or a band plan.
    let req_freq = |v: Option<f64>| -> std::result::Result<f64, String> {
        v.ok_or_else(|| {
            format!("input.freq_hz or input.bands is required when input.type = \"{name}\"")
        })
    };
    let port = |default: u16| -> std::result::Result<u16, String> {
        match t.port {
            Some(0) => Err("input.port must be between 1 and 65535, got 0".to_string()),
            Some(p) => Ok(p),
            None => Ok(default),
        }
    };
    let source = match kind {
        InputKind::Audio => SourceFromFile::Audio {
            device: t.device.clone(),
        },
        InputKind::File => SourceFromFile::File {
            path: resolve_path("path", req(t.path.clone(), "path", name)?),
            iq: t.iq.unwrap_or(false),
            realtime: t.realtime.unwrap_or(false),
            looped: t.looped.unwrap_or(false),
            raw: raw_iq(&t)?,
        },
        InputKind::Sdrconnect => SourceFromFile::Sdrconnect {
            port: port(5454)?,
            host: req(t.host.clone(), "host", name)?,
            freq_hz: finite_positive("freq_hz", req(t.freq_hz, "freq_hz", name)?)?,
            lna_state: t.lna_state,
        },
        InputKind::Tci => SourceFromFile::Tci {
            port: port(manta_input::tci::DEFAULT_PORT)?,
            host: req(t.host.clone(), "host", name)?,
            rate_hz: t.rate_hz.map(tci_rate_hz).transpose()?,
        },
        InputKind::RtlTcp => rtl_tcp_source(
            &t,
            port(manta_input::rtl_tcp::DEFAULT_PORT)?,
            shared.capture_rate_hz,
        )?,
        InputKind::Kiwi => SourceFromFile::Kiwi {
            port: port(8073)?,
            host: req(t.host.clone(), "host", name)?,
            freq_hz: finite_positive("freq_hz", req_freq(t.freq_hz)?)?,
            password: t.password.clone().unwrap_or_default(),
        },
        InputKind::Soapy => SourceFromFile::Soapy {
            driver: req(t.driver.clone(), "driver", name)?,
            freq_hz: finite_positive("freq_hz", req_freq(t.freq_hz)?)?,
            rate_hz: crate::cli_parse::check_soapy_rate_hz(
                "input.rate_hz",
                req(t.rate_hz, "rate_hz", name)?,
                "input.capture_rate_hz",
                shared.capture_rate_hz,
            )?,
            gain_db: match t.gain_db {
                Some(g) if !g.is_finite() => {
                    return Err(format!("input.gain_db must be finite, got {g}"));
                }
                g => g,
            },
        },
        InputKind::Hpsdr => SourceFromFile::Hpsdr {
            receivers: t
                .receivers
                .as_ref()
                .map(|v| {
                    v.as_integer()
                        .filter(|n| (1..=255).contains(n))
                        .map(|n| n as usize)
                        .ok_or_else(|| "receivers must be an integer from 1 to 255".to_string())
                })
                .transpose()?,
            port: port(crate::cli_parse::HPSDR_CONTROL_PORT)?,
            host: {
                if t.host.is_some() && t.mac.is_some() {
                    return Err("input.host and input.mac cannot both be set".into());
                }
                t.host.clone()
            },
            mac: t.mac.as_deref().map(check_hpsdr_mac).transpose()?,
            protocol: t
                .protocol
                .as_ref()
                .map(ProtocolValue::protocol)
                .transpose()?
                .unwrap_or_default(),
            freq_hz: crate::cli_parse::check_hpsdr_freq_hz("input.freq_hz", req_freq(t.freq_hz)?)?,
            rate_hz: crate::cli_parse::check_hpsdr_rate_hz(
                "input.rate_hz",
                req(t.rate_hz, "rate_hz", name)?,
            )?,
            // MAN-308 D1: `protocol` parsed above, so this re-read cannot fail.
            auto_attenuation: match t.auto_attenuation {
                Some(true)
                    if matches!(
                        t.protocol
                            .as_ref()
                            .map(ProtocolValue::protocol)
                            .transpose()?,
                        Some(manta_input::hpsdr::HpsdrProtocol::One)
                    ) =>
                {
                    return Err("input.auto_attenuation needs openHPSDR protocol 2 (protocol = \"2\" or \"auto\"); manta drives no attenuator over protocol 1".into());
                }
                on => on.unwrap_or(false),
            },
        },
        InputKind::Ka9q => SourceFromFile::Ka9q {
            port: port(manta_input::ka9q::wire::DATA_PORT)?,
            group: check_ka9q_group(req(t.group.clone(), "group", name)?)?,
            ssrc: t.ssrc.map(check_ka9q_ssrc).transpose()?,
            interface: t
                .interface
                .as_deref()
                .map(check_ka9q_interface)
                .transpose()?,
        },
    };
    Ok(InputFile {
        source: Some(source),
        shared,
    })
}

/// MAN-732 D3, D4: an rtl_tcp input's keys, checked here because the
/// server confirms nothing, so manta is the only place a wrong setting is
/// caught.
fn rtl_tcp_source(
    t: &InputToml,
    port: u16,
    capture_rate_hz: Option<f64>,
) -> std::result::Result<SourceFromFile, String> {
    use manta_input::rtl_tcp::{check_rate, DirectSampling, MAX_GAIN_DB};
    let req = |v: Option<f64>, key: &str| {
        v.ok_or_else(|| format!("input.{key} is required when input.type = \"rtl_tcp\""))
    };
    let host = t
        .host
        .clone()
        .ok_or_else(|| "input.host is required when input.type = \"rtl_tcp\"".to_string())?;
    let freq_hz = finite_positive("freq_hz", req(t.freq_hz, "freq_hz")?)?.round();
    let rate = req(t.rate_hz, "rate_hz")?;
    let decoded = check_rate(rate)?;
    let rate_hz = rate as u32;
    let gain_db = match t.gain_db {
        Some(g) if !g.is_finite() || !(0.0..=MAX_GAIN_DB).contains(&g) => {
            return Err(format!(
                "input.gain_db must be from 0 to 50 dB when input.type = \"rtl_tcp\", got {g}"
            ));
        }
        g => g,
    };
    let direct_sampling = match t.direct_sampling.as_deref() {
        None => DirectSampling::Off,
        Some(v) => DirectSampling::parse(v).ok_or_else(|| {
            format!("input.direct_sampling must be \"off\", \"i\" or \"q\", got \"{v}\"")
        })?,
    };
    let freq_offset_hz = match t.freq_offset_hz {
        Some(o) if !o.is_finite() => {
            return Err(format!("input.freq_offset_hz must be finite, got {o}"));
        }
        o => o.unwrap_or(0.0).round(),
    };
    if direct_sampling != DirectSampling::Off {
        let mode = direct_sampling.as_str();
        if freq_offset_hz != 0.0 {
            return Err(format!("input.freq_offset_hz does not apply with direct_sampling = \"{mode}\": direct sampling bypasses the tuner, so freq_hz is the frequency sampled"));
        }
        if gain_db.is_some() {
            return Err(format!("input.gain_db does not apply with direct_sampling = \"{mode}\": direct sampling bypasses the tuner whose gain it sets"));
        }
    }
    let tuner = freq_hz + freq_offset_hz;
    if !(1.0..=f64::from(u32::MAX)).contains(&tuner) {
        return Err(format!("input.freq_hz + input.freq_offset_hz must be from 1 to 4294967295 Hz, the tuner frequency rtl_tcp takes, got {tuner}"));
    }
    if let Some(capture) = capture_rate_hz {
        check_rtl_tcp_capture_rate_hz("input.capture_rate_hz", capture, rate_hz, decoded)?;
    }
    Ok(SourceFromFile::RtlTcp {
        host,
        port,
        freq_hz,
        rate_hz,
        gain_db,
        direct_sampling,
        freq_offset_hz: freq_offset_hz as i64,
    })
}

/// MAN-732 D3: an rtl_tcp `capture_rate_hz` (`name` is the file key or the
/// flag) must be the decoded rate divided by a power of two, so the
/// decimator can take it.
pub(crate) fn check_rtl_tcp_capture_rate_hz(
    name: &str,
    capture: f64,
    rate_hz: u32,
    decoded: u32,
) -> std::result::Result<(), String> {
    let decoded_f = f64::from(decoded);
    let ratio = decoded_f / capture;
    let ok = capture.is_finite()
        && capture > 0.0
        && ratio >= 1.0
        && ratio == ratio.trunc()
        && (ratio as u64).is_power_of_two()
        && crate::cli_parse::check_capture_rate_hz(name, capture).is_ok();
    if ok {
        Ok(())
    } else {
        Err(format!("{name} {capture} is not {decoded} S/s divided by a power of two (rtl_tcp rate_hz {rate_hz} is decoded at {decoded} S/s)"))
    }
}

/// D5: every source key set belongs to `input.type`, and a source key
/// needs a type.
/// MAN-733: a TCI `rate_hz` is a whole number in the TCI IQ rate list.
fn tci_rate_hz(rate: f64) -> std::result::Result<u32, String> {
    manta_input::tci::TCI_IQ_RATES
        .into_iter()
        .find(|&r| f64::from(r) == rate)
        .ok_or_else(|| {
            format!(
                "input.rate_hz must be 24000, 48000, 96000, 192000 or 384000 when input.type = \"tci\", got {rate}"
            )
        })
}

/// MAN-733 D7, D10: the radio program owns a TCI input's centre and can move
/// it while manta runs, so the shared keys that hold one centre for the
/// whole run are refused.
fn check_tci_shared_keys(t: &InputToml) -> std::result::Result<(), String> {
    for (key, is_set) in [
        ("center_freq_hz", t.center_freq_hz.is_some()),
        (
            "iq_calibrated_center_hz",
            t.iq_calibrated_center_hz.is_some(),
        ),
        ("digital_modes", t.digital_modes.is_some()),
        ("spectrum_udp", t.spectrum_udp.is_some()),
        ("record_iq", t.record_iq.is_some()),
        ("record_required", t.record_required.is_some()),
    ] {
        if is_set {
            return Err(format!(
                "input.{key} does not apply to input.type = \"tci\": the radio program owns the centre frequency and can move it while manta runs, and {key} holds one centre for the whole run"
            ));
        }
    }
    Ok(())
}

fn check_input_keys(t: &InputToml) -> std::result::Result<(), String> {
    let set: [(&str, bool); 26] = [
        ("receivers", t.receivers.is_some()),
        ("device", t.device.is_some()),
        ("path", t.path.is_some()),
        ("iq", t.iq.is_some()),
        ("realtime", t.realtime.is_some()),
        ("loop", t.looped.is_some()),
        ("iq_format", t.iq_format.is_some()),
        ("sample_rate_hz", t.sample_rate_hz.is_some()),
        ("host", t.host.is_some()),
        ("mac", t.mac.is_some()),
        ("port", t.port.is_some()),
        ("protocol", t.protocol.is_some()),
        ("freq_hz", t.freq_hz.is_some()),
        ("password", t.password.is_some()),
        ("driver", t.driver.is_some()),
        ("rate_hz", t.rate_hz.is_some()),
        ("gain_db", t.gain_db.is_some()),
        ("lna_state", t.lna_state.is_some()),
        ("group", t.group.is_some()),
        ("ssrc", t.ssrc.is_some()),
        ("interface", t.interface.is_some()),
        ("bands", t.bands.is_some()),
        ("tuning_range_hz", t.tuning_range_hz.is_some()),
        ("auto_attenuation", t.auto_attenuation.is_some()),
        ("direct_sampling", t.direct_sampling.is_some()),
        ("freq_offset_hz", t.freq_offset_hz.is_some()),
    ];
    let Some(kind) = t.kind else {
        if let Some((key, _)) = set.iter().find(|(_, is_set)| *is_set) {
            return Err(format!(
                "input.{key} needs input.type (one of audio, file, kiwi, soapy, hpsdr, ka9q, sdrconnect, tci, rtl_tcp)"
            ));
        }
        return Ok(());
    };
    let name = kind.name();
    for (key, is_set) in set {
        if is_set && !kind.keys().contains(&key) {
            return Err(format!(
                "input.{key} does not apply to input.type = \"{name}\" ({name} takes {})",
                kind.keys().join(", ")
            ));
        }
    }
    Ok(())
}

/// What the environment contributed: per table, the variable names (for
/// error attribution), and every `(table, key)` it set (so env-sourced
/// relative paths resolve against the CWD, not the config file's directory).
#[derive(Default)]
struct EnvOverlay {
    vars_by_table: BTreeMap<String, Vec<String>>,
    keys: BTreeSet<(String, String)>,
}

impl EnvOverlay {
    fn suffix(&self, table: &str) -> String {
        match self.vars_by_table.get(table) {
            Some(vars) if !vars.is_empty() => format!(" (environment: {})", vars.join(", ")),
            _ => String::new(),
        }
    }
}

/// D8: `MANTA_<TABLE>_<KEY>` overlays the parsed document before typed
/// parsing. Read from `vars` (collected with `std::env::vars_os`), never
/// from the process environment directly, so tests pass data in.
fn apply_env_overlay(doc: &mut toml::Table, vars: &[(OsString, OsString)]) -> Result<EnvOverlay> {
    let mut entries: Vec<(String, &'static str, String, String)> = Vec::new();
    for (name, value) in vars {
        let Some(name) = name.to_str() else {
            if name.to_string_lossy().starts_with(ENV_PREFIX) {
                bail!(
                    "environment variable name {} is not valid UTF-8",
                    name.to_string_lossy()
                );
            }
            continue;
        };
        if !name.starts_with(ENV_PREFIX) || name == ENV_CONFIG || ENV_IGNORED.contains(&name) {
            continue;
        }
        let rest = &name[ENV_PREFIX.len()..];
        if rest.starts_with("RBN_UPLINK_") {
            bail!("{name}: [[rbn_uplink]] cannot be set from the environment; use the config file");
        }
        for (prefix, table) in [
            ("SKIMMER_RELAY_", "[[skimmer_relay]]"),
            ("WSJTX_RELAY_", "[[wsjtx_relay]]"),
            // MAN-142 (D1): a switch that publishes the station's spots
            // belongs in the reviewed file, like `[[rbn_uplink]]`.
            ("PSKREPORTER_", "[pskreporter]"),
            ("WSJTX_OUTPUT_", "[[wsjtx_output]]"),
            // MAN-729 (P4): the ensemble names profile files beside the
            // config file; it is file-only.
            ("ENSEMBLE_", "[ensemble]"),
        ] {
            if rest.starts_with(prefix) {
                bail!("{name}: {table} cannot be set from the environment; use the config file");
            }
        }
        let Some((table, key)) = ENV_TABLES.iter().find_map(|(prefix, table)| {
            rest.strip_prefix(prefix)
                .filter(|k| !k.is_empty())
                .map(|k| (*table, k.to_ascii_lowercase()))
        }) else {
            bail!(
                "unrecognized environment variable {name} (manta reads {ENV_CONFIG} and \
                 MANTA_<SERVER|RBN_COMPARE|CALLSIGN_LOOKUP|INPUT|SPOT|DETECTOR|DECODE>_<KEY>)"
            );
        };
        let Some(value) = value.to_str() else {
            bail!("{name} is not valid UTF-8");
        };
        if value.is_empty() {
            continue;
        }
        entries.push((name.to_string(), table, key, value.to_string()));
    }
    entries.sort();

    // A file [input] of a different type than MANTA_INPUT_TYPE is dropped
    // as a unit, so the overlay never builds a mixed-type table.
    if let Some((_, _, _, env_type)) = entries
        .iter()
        .find(|(_, table, key, _)| *table == "input" && key == "type")
    {
        let file_type = doc
            .get("input")
            .and_then(|t| t.get("type"))
            .and_then(toml::Value::as_str);
        if file_type.is_some_and(|f| f != env_type) {
            doc.remove("input");
        }
    }

    // MAN-13: one variable cannot say which of several receivers it sets.
    // `load()` turned a one-entry `[[input]]` into the table before this
    // point, so an array of tables here has two or more entries (MAN-393).
    if let Some(toml::Value::Array(inputs)) = doc.get("input") {
        if let Some((name, _, key, _)) = entries.iter().find(|(_, table, _, _)| *table == "input") {
            bail!(
                "{name} cannot say which of the {} [[input]] entries it sets; set {key} in \
                 that entry instead",
                inputs.len()
            );
        }
    }
    // Remove inherited tuning selectors before inserting any environment values,
    // so two explicit environment selectors still reach the conflict check.
    if let Some(toml::Value::Table(input)) = doc.get_mut("input") {
        if entries
            .iter()
            .any(|(_, table, key, _)| *table == "input" && key == "bands")
        {
            input.remove("freq_hz");
        }
        if entries
            .iter()
            .any(|(_, table, key, _)| *table == "input" && key == "freq_hz")
            && input.remove("bands").is_some()
        {
            input.remove("tuning_range_hz");
        }
    }
    let mut overlay = EnvOverlay::default();
    for (name, table, key, raw) in entries {
        let string_typed = STRING_TYPED_ENV_KEYS.contains(&(table, key.as_str()));
        let value = env_value_to_toml(&raw, string_typed);
        let entry = doc
            .entry(table.to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let toml::Value::Table(t) = entry else {
            bail!("{name}: [{table}] in the config file is not a table");
        };
        t.insert(key.clone(), value);
        overlay
            .vars_by_table
            .entry(table.to_string())
            .or_default()
            .push(name);
        overlay.keys.insert((table.to_string(), key));
    }
    Ok(overlay)
}

/// Types an env value by parsing it as the TOML `x = <value>` (so `9300`,
/// `true`, `1.5` and `["W1AW"]` work), falling back to a bare string.
fn env_value_to_toml(raw: &str, string_typed: bool) -> toml::Value {
    if !string_typed {
        if let Ok(mut t) = toml::from_str::<toml::Table>(&format!("x = {raw}")) {
            if t.len() == 1 {
                if let Some(v) = t.remove("x") {
                    return v;
                }
            }
        }
    }
    toml::Value::String(raw.to_string())
}

/// Plain Levenshtein distance, for the `did you mean` suggestion.
fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digital_modes_parses_and_bands_streams_inherit_it() {
        use manta_engine::ftx::FtxMode;
        // The parser and expansion are feature-independent; load below owns
        // the build-feature refusal.
        let t: InputToml = toml::from_str(
            "type = 'kiwi'\nhost = 'h'\nbands = ['20m']\ndigital_modes = ['FT4', 'FT8']\n",
        )
        .unwrap();
        let (inputs, _) = take_entry(t, "kiwi".into(), None, "[input]", &|_, p| p).unwrap();
        assert_eq!(inputs.len(), 12);
        for input in inputs {
            assert_eq!(input.input.shared.digital_modes, FtxMode::ALL);
        }
    }

    #[test]
    fn an_unknown_or_repeated_digital_mode_is_refused() {
        let err = err_of("[input]\ndigital_modes = ['JT65']\n");
        assert!(err.ends_with("[input]: digital_modes: \"JT65\" is not a mode manta decodes; use \"FT8\", \"FT4\" or both"), "{err}");
        let err = err_of("[input]\ndigital_modes = ['FT8', 'FT8']\n");
        assert!(
            err.ends_with("[input]: digital_modes: \"FT8\" is repeated; list each mode once"),
            "{err}"
        );
    }

    #[test]
    fn digital_modes_needs_a_server_table() {
        let err = err_of("[input]\ndigital_modes = ['FT8']\n");
        assert!(err.ends_with("[input]: digital_modes publishes FT8/FT4 spots on the JSON stream, which needs a [server] table"), "{err}");
        assert!(load_file("[input]\ndigital_modes = []\n")
            .unwrap()
            .input
            .shared
            .digital_modes
            .is_empty());
    }

    #[cfg(not(feature = "ftx"))]
    #[test]
    fn digital_modes_needs_the_ftx_feature() {
        let err =
            err_of("[server]\nstation_callsign = 'W3XYZ'\n[input]\ndigital_modes = ['FT8']\n");
        assert!(err.ends_with(&format!("[input]: digital_modes needs a manta built with the ftx feature (cargo build --release -p manta-cli --features ftx, Linux or macOS); this build has features: {}", crate::build_info::FEATURES)), "{err}");
    }

    #[cfg(feature = "ftx")]
    #[test]
    fn digital_modes_loads_with_the_ftx_feature() {
        let loaded = load_file(
            "[server]\nstation_callsign = 'W3XYZ'\n[input]\ndigital_modes = ['FT4', 'FT8']\n",
        )
        .unwrap();
        assert_eq!(
            loaded.input.shared.digital_modes,
            manta_engine::ftx::FtxMode::ALL
        );
    }

    #[test]
    fn the_environment_overrides_digital_modes() {
        let result = load_env(
            Some("[server]\nstation_callsign = 'W3XYZ'\n[input]\ndigital_modes = ['FT4']\n"),
            &[("MANTA_INPUT_DIGITAL_MODES", "[\"FT8\"]")],
        );
        #[cfg(feature = "ftx")]
        assert_eq!(
            result.unwrap().input.shared.digital_modes,
            [manta_engine::ftx::FtxMode::Ft8]
        );
        #[cfg(not(feature = "ftx"))]
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("digital_modes needs a manta built with the ftx feature"));
        // Empty arrays work in every build and override an enabled file key.
        let disabled = load_env(
            Some("[input]\ndigital_modes = ['FT4']\n"),
            &[("MANTA_INPUT_DIGITAL_MODES", "[]")],
        )
        .unwrap();
        assert!(disabled.input.shared.digital_modes.is_empty());
    }

    #[test]
    fn pattern_validation_level_accepts_minimal_and_rejects_unknown() {
        let loaded = load_file("[spot]\nvalidation_level = 'minimal'\n").unwrap();
        assert_eq!(
            loaded.spot.validation_level,
            manta_spot::ValidationLevel::Minimal
        );
        let err = err_of("[spot]\nvalidation_level = 'strict'\n");
        assert!(err.contains("minimal") && err.contains("normal"), "{err}");
    }

    #[test]
    fn repetition_fusion_defaults_off_and_reads_true() {
        assert!(!load_file("[spot]\n").unwrap().spot.repetition_fusion);
        assert!(
            load_file("[spot]\nrepetition_fusion = true\n")
                .unwrap()
                .spot
                .repetition_fusion
        );
        assert!(
            !load_file("[spot]\nrepetition_fusion = false\n")
                .unwrap()
                .spot
                .repetition_fusion
        );
    }

    /// Station memory and bust suppression default off and read their values.
    #[test]
    fn station_memory_and_bust_suppression_load() {
        let d = load_file("[spot]\n").unwrap().spot;
        assert_eq!(d.station_memory_s, 0);
        assert_eq!(d.station_memory_unlisted_copies, 0);
        assert!(!d.bust_suppression);
        let s = load_file(
            "[spot]\nstation_memory_s = 600\nstation_memory_unlisted_copies = 3\nbust_suppression = true\n",
        )
        .unwrap()
        .spot;
        assert_eq!(s.station_memory_s, 600);
        assert_eq!(s.station_memory_unlisted_copies, 3);
        assert!(s.bust_suppression);
    }

    /// `signoff_self_id_copies` defaults off and reads its value.
    #[test]
    fn signoff_self_id_copies_loads() {
        assert_eq!(
            load_file("[spot]\n").unwrap().spot.signoff_self_id_copies,
            0
        );
        let s = load_file("[spot]\nsignoff_self_id_copies = 3\n")
            .unwrap()
            .spot;
        assert_eq!(s.signoff_self_id_copies, 3);
    }

    /// MAN-684: `known_call_copies` defaults off, reads 0 and 2 to 5, and
    /// refuses 1 and anything above 5.
    #[test]
    fn known_call_copies_loads_and_checks_its_range() {
        assert_eq!(load_file("[spot]\n").unwrap().spot.known_call_copies, 0);
        for n in [0, 2, 5] {
            let s = load_file(&format!("[spot]\nknown_call_copies = {n}\n"))
                .unwrap()
                .spot;
            assert_eq!(s.known_call_copies, n);
        }
        for n in [1, 6] {
            let err = err_of(&format!("[spot]\nknown_call_copies = {n}\n"));
            assert!(
                err.contains(&format!(
                    "[spot]: known_call_copies must be 0 (off) or 2 to 5, got {n}"
                )),
                "{err}"
            );
        }
    }

    /// MAN-618: `heard_call_copies` defaults off, reads 0 and 3 to 10, and
    /// refuses 1, 2 and anything above 10.
    #[test]
    fn heard_call_copies_loads_and_checks_its_range() {
        assert_eq!(load_file("[spot]\n").unwrap().spot.heard_call_copies, 0);
        for n in [0, 3, 4, 10] {
            let s = load_file(&format!("[spot]\nheard_call_copies = {n}\n"))
                .unwrap()
                .spot;
            assert_eq!(s.heard_call_copies, n);
        }
        for n in [1, 2, 11] {
            let err = err_of(&format!("[spot]\nheard_call_copies = {n}\n"));
            assert!(
                err.contains(&format!(
                    "[spot]: heard_call_copies must be 0 (off) or 3 to 10, got {n}"
                )),
                "{err}"
            );
        }
    }

    #[test]
    fn contest_names_loads() {
        assert!(!load_file("[spot]\n").unwrap().spot.contest_names);
        assert!(
            load_file("[spot]\ncontest_names = true\n")
                .unwrap()
                .spot
                .contest_names
        );
        assert!(
            !load_file("[spot]\ncontest_names = false\n")
                .unwrap()
                .spot
                .contest_names
        );
    }

    #[test]
    fn env_contest_names_overrides_the_file() {
        let loaded = load_env(
            Some("[spot]\ncontest_names = false\n"),
            &[("MANTA_SPOT_CONTEST_NAMES", "true")],
        )
        .unwrap();
        assert!(loaded.spot.contest_names);
    }

    #[test]
    fn env_known_call_copies_overrides_the_file() {
        let loaded = load_env(
            Some("[spot]\nknown_call_copies = 0\n"),
            &[("MANTA_SPOT_KNOWN_CALL_COPIES", "2")],
        )
        .unwrap();
        assert_eq!(loaded.spot.known_call_copies, 2);
        let err = load_env(None, &[("MANTA_SPOT_KNOWN_CALL_COPIES", "1")])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("known_call_copies must be 0 (off) or 2 to 5"),
            "{err}"
        );
    }

    /// MAN-618: `MANTA_SPOT_HEARD_CALL_COPIES` overrides the file and is
    /// range-checked like the file key.
    #[test]
    fn env_heard_call_copies_overrides_the_file() {
        let loaded = load_env(
            Some("[spot]\nheard_call_copies = 0\n"),
            &[("MANTA_SPOT_HEARD_CALL_COPIES", "4")],
        )
        .unwrap();
        assert_eq!(loaded.spot.heard_call_copies, 4);
        let err = load_env(None, &[("MANTA_SPOT_HEARD_CALL_COPIES", "2")])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("heard_call_copies must be 0 (off) or 3 to 10"),
            "{err}"
        );
    }

    /// MAN-607, MAN-609: both keys default off/strict and read their values.
    #[test]
    fn resegment_and_repetition_count_load() {
        let d = load_file("[spot]\n").unwrap().spot;
        assert!(!d.resegment);
        assert_eq!(d.repetition_count, manta_spot::RepetitionCount::Strict);
        let s = load_file("[spot]\nresegment = true\nrepetition_count = \"every_copy\"\n")
            .unwrap()
            .spot;
        assert!(s.resegment);
        assert_eq!(s.repetition_count, manta_spot::RepetitionCount::EveryCopy);
        let err = err_of("[spot]\nrepetition_count = \"skimmer\"\n");
        assert!(err.contains("every_copy"), "{err}");
    }

    #[test]
    fn repetition_fusion_rejects_a_non_boolean() {
        let err = err_of("[spot]\nrepetition_fusion = \"on\"\n");
        assert!(err.contains("[spot]") && err.contains("bool"), "{err}");
    }

    #[test]
    fn env_repetition_fusion_overrides_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manta.toml");
        std::fs::write(&path, "[spot]\nrepetition_fusion = false\n").unwrap();
        let v = vars(&[("MANTA_SPOT_REPETITION_FUSION", "true")]);
        let loaded = load(Some(&path), Env::Read(&v)).unwrap();
        assert!(loaded.spot.repetition_fusion, "TOML-probed to a bool");
        assert!(
            !load(Some(&path), Env::Ignore)
                .unwrap()
                .spot
                .repetition_fusion
        );
    }

    #[test]
    fn pattern_settings_env_override_file_and_file_paths_are_relative() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manta.toml");
        std::fs::write(
            &path,
            "[spot]\nvalidation_level = 'normal'\npattern_path = 'patterns.lst'\n",
        )
        .unwrap();
        let env = vars(&[
            ("MANTA_SPOT_VALIDATION_LEVEL", "minimal"),
            ("MANTA_SPOT_PATTERN_PATH", "2026"),
        ]);
        let loaded = load(Some(&path), Env::Read(&env)).unwrap();
        assert_eq!(
            loaded.spot.validation_level,
            manta_spot::ValidationLevel::Minimal
        );
        assert_eq!(loaded.spot.pattern_path, Some(PathBuf::from("2026")));
        let loaded = load(Some(&path), Env::Ignore).unwrap();
        assert_eq!(
            loaded.spot.pattern_path,
            Some(dir.path().join("patterns.lst"))
        );
    }

    #[test]
    fn calls_heard_path_resolves_against_config_directory() {
        let file = write_cfg("[spot]\ncalls_heard_path = 'heard.txt'\n[decode]\nprior = 'on'\n");
        let loaded = load(Some(file.path()), Env::Ignore).unwrap();
        assert_eq!(
            loaded.spot.calls_heard_path,
            Some(file.path().parent().unwrap().join("heard.txt"))
        );
        assert!(loaded.decode.prior_enabled);
    }

    /// MAN-673: `misread_hold` defaults off, reads a bool, and the
    /// environment overrides the file.
    #[test]
    fn misread_hold_defaults_off_and_loads() {
        let d = load_file("[spot]\n").unwrap().spot;
        assert!(!d.misread_hold);
        assert_eq!(d.active_calls_path, None);
        assert!(
            load_file("[spot]\nmisread_hold = true\n")
                .unwrap()
                .spot
                .misread_hold
        );
        let loaded = load_env(
            Some("[spot]\nmisread_hold = false\n"),
            &[("MANTA_SPOT_MISREAD_HOLD", "true")],
        )
        .unwrap();
        assert!(loaded.spot.misread_hold);
        let err = err_of("[spot]\nmisread_hold = 'yes'\n");
        assert!(err.contains("misread_hold"), "{err}");
    }

    /// MAN-673: `active_calls_path` resolves against the config file's
    /// directory, and the environment's value is string-typed and
    /// relative to the working directory.
    #[test]
    fn active_calls_path_resolves_against_config_directory() {
        let file = write_cfg("[spot]\nmisread_hold = true\nactive_calls_path = 'active.txt'\n");
        let loaded = load(Some(file.path()), Env::Ignore).unwrap();
        assert_eq!(
            loaded.spot.active_calls_path,
            Some(file.path().parent().unwrap().join("active.txt"))
        );
        let loaded = load_env(None, &[("MANTA_SPOT_ACTIVE_CALLS_PATH", "2026")]).unwrap();
        assert_eq!(loaded.spot.active_calls_path, Some(PathBuf::from("2026")));
    }

    #[test]
    fn env_cty_and_scp_paths_are_string_typed_and_cwd_relative() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manta.toml");
        std::fs::write(
            &path,
            "[spot]\ncty_path = 'file.dat'\nscp_path = 'file.scp'\n",
        )
        .unwrap();
        let v = vars(&[
            ("MANTA_SPOT_CTY_PATH", "2026"),
            ("MANTA_SPOT_SCP_PATH", "2027"),
        ]);
        let loaded = load(Some(&path), Env::Read(&v)).unwrap();
        assert_eq!(loaded.spot.cty_path, Some(PathBuf::from("2026")));
        assert_eq!(loaded.spot.scp_path, Some(PathBuf::from("2027")));
    }

    use std::io::Write;

    fn write_cfg(body: &str) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(body.as_bytes()).unwrap();
        f
    }

    fn load_file(body: &str) -> Result<Loaded> {
        let f = write_cfg(body);
        load(Some(f.path()), Env::Ignore)
    }

    fn err_of(body: &str) -> String {
        match load_file(body) {
            Ok(_) => panic!("expected an error for {body:?}"),
            Err(e) => format!("{e:#}"),
        }
    }

    #[test]
    fn soapy_rate_is_checked_for_each_config_entry() {
        let base = "[[input]]\nname='first'\ntype='soapy'\ndriver='driver=rtlsdr'\nfreq_hz=7030000\nrate_hz=1536000\n[[input]]\nname='second'\ntype='soapy'\ndriver='driver=rtlsdr'\nfreq_hz=14030000\nrate_hz=1024000\n";
        let err = err_of(base);
        assert!(err.contains("second"), "{err}");
        assert!(err.contains("input.rate_hz 1024000"), "{err}");
        let env = load_env(
            Some(
                "[input]\ntype='soapy'\ndriver='driver=rtlsdr'\nfreq_hz=7030000\nrate_hz=1536000\n",
            ),
            &[("MANTA_INPUT_RATE_HZ", "1024000")],
        )
        .unwrap_err()
        .to_string();
        assert!(env.contains("input.rate_hz 1024000"), "{env}");
    }

    #[test]
    fn soapy_capture_pair_loads() {
        let body = "[input]\ntype='soapy'\ndriver='driver=rtlsdr'\nfreq_hz=7030000\nrate_hz=1536000\ncapture_rate_hz=192000\n";
        assert!(load_file(body).is_ok());
        let planned =
            "[input]\ntype='soapy'\ndriver='driver=rtlsdr'\nrate_hz=1536000\nbands=['40m']\n";
        assert!(load_file(planned).is_ok());
    }

    const TWO_HPSDR: &str = "[[input]]\nname = 'rx1'\ntype = 'hpsdr'\nhost = '127.0.0.1'\nfreq_hz = 14025000.0\nrate_hz = 96000.0\n[[input]]\nname = 'rx2'\ntype = 'hpsdr'\nhost = '127.0.0.1'\nfreq_hz = 7025000.0\nrate_hz = 96000.0\n";

    #[test]
    fn single_input_schedules_preserve_validation() {
        let input = "[input]\nname='rx1'\ntype='hpsdr'\nhost='127.0.0.1'\nprotocol='1'\nfreq_hz=14050000.0\nrate_hz=48000.0\n";
        let set = "[[band_set]]\nname='night'\nat_utc='23:00'\nreceivers={rx1=7050000}\n";
        assert!(load_file(&format!("{input}{set}")).is_ok());
        for (key, value) in [
            ("record_iq", "'capture.cf32'"),
            ("record_required", "false"),
            ("center_freq_hz", "14050000.0"),
            ("iq_calibrated_center_hz", "14050000.0"),
            ("digital_modes", "[]"),
            ("spectrum_udp", "'127.0.0.1:13064'"),
        ] {
            let body = input.replace(
                "rate_hz=48000.0",
                &format!("rate_hz=48000.0\n{key}={value}"),
            );
            let err = err_of(&format!("{body}{set}"));
            assert!(err.contains(key), "{err}");
        }
        let planned = input.replace("freq_hz=14050000.0\n", "bands=['14030']\n");
        assert!(err_of(&format!("{planned}{set}")).contains("bands"));
        let err = err_of(&format!(
            "{input}[[band_set]]\nname='night'\nat_utc='23:00'\nreceivers={{rx9=7050000}}\n"
        ));
        assert!(
            err.contains("receivers.rx9 does not match a configured input name"),
            "{err}"
        );
        for altered in [
            input.replace("protocol='1'", "protocol='2'"),
            input.replace("protocol='1'\n", ""),
        ] {
            assert!(err_of(&format!("{altered}{set}")).contains("cannot be retuned while running"));
        }
        let kiwi = "[input]\nname='rx1'\ntype='kiwi'\nhost='127.0.0.1'\nfreq_hz=14050000.0\n";
        assert!(err_of(&format!("{kiwi}{set}")).contains("cannot be retuned while running"));
        assert!(err_of(&format!(
            "{input}[recording]\ndir='missing-directory'\nmax_bands=1\n"
        ))
        .contains("not an existing directory"));
        assert!(
            err_of(&format!("{input}[recording]\ndir='.'\nmax_bands=0\n"))
                .contains("max_bands must be 1 to 16")
        );
        let with_record = input.replace(
            "rate_hz=48000.0",
            "rate_hz=48000.0\nrecord_iq='session.cf32'",
        );
        assert!(
            err_of(&format!("{with_record}[recording]\ndir='.'\nmax_bands=1\n"))
                .contains("cannot be combined with record_iq")
        );
        let file = "[input]\nname='rx1'\ntype='file'\npath='capture.wav'\n";
        assert!(
            err_of(&format!("{file}[recording]\ndir='.'\nmax_bands=1\n"))
                .contains("records live inputs")
        );
    }

    #[test]
    fn band_set_accepts_a_day_and_night_set() {
        let cfg = format!("{TWO_HPSDR}[[band_set]]\nname = 'day'\nat_utc = '07:00'\nreceivers = {{rx1 = 14025000}}\n[[band_set]]\nname = 'night'\nat_utc = '21:00'\nreceivers = {{rx1 = 3525000, rx2 = 1825000}}\n");
        let loaded = load_file(&cfg).unwrap();
        let sets = loaded.band_sets.unwrap();
        assert_eq!(sets[0].at_minute, 420);
        assert_eq!(sets[1].at_minute, 1260);
        assert_eq!(sets[1].receivers["rx2"], 1_825_000.0);
    }

    #[test]
    fn band_set_rejects_each_invalid_case() {
        for (extra, expected) in [
            ("[[band_set]]\nname='a'\nat_utc='21:00'\nreceivers={}\n", "receivers is empty"),
            ("[[band_set]]\nname='a'\nat_utc='25:00'\nreceivers={rx1=1}\n", "at_utc must be HH:MM UTC"),
            ("[[band_set]]\nname='a'\nat_utc='21:00'\nreceivers={rx9=1}\n", "does not match a configured input name"),
            ("[[band_set]]\nname='a'\nat_utc='21:00'\nreceivers={rx1=1.5}\n", "whole number of Hz"),
            ("[[band_set]]\nname='a'\nat_utc='21:00'\nreceivers={rx1=1}\n[[band_set]]\nname='a'\nat_utc='22:00'\nreceivers={rx1=1}\n", "already used"),
            ("[[band_set]]\nname='a'\nat_utc='21:00'\nreceivers={rx1=1}\n[[band_set]]\nname='b'\nat_utc='21:00'\nreceivers={rx1=1}\n", "also the at_utc"),
        ] { assert!(err_of(&format!("{TWO_HPSDR}{extra}")).contains(expected), "{expected}"); }
    }

    #[test]
    fn band_set_refuses_inputs_that_cannot_retune() {
        let set = "[[band_set]]\nname='night'\nat_utc='21:00'\nreceivers={rx1=3525000}\n";
        let kiwi = "[[input]]\nname='rx1'\ntype='kiwi'\nhost='h'\nfreq_hz=14025000.0\n[[input]]\nname='rx2'\ntype='kiwi'\nhost='h2'\nfreq_hz=7025000.0\n";
        assert!(err_of(&format!("{kiwi}{set}")).contains("cannot be retuned while running"));
        let lone = "[[input]]\nname='rx1'\ntype='hpsdr'\nhost='127.0.0.1'\nprotocol='2'\nfreq_hz=14025000.0\nrate_hz=192000.0\n[[input]]\nname='rx2'\ntype='audio'\ncenter_freq_hz=7025000.0\n";
        let err = err_of(&format!("{lone}{set}"));
        assert!(err.contains("cannot be retuned while running"), "{err}");
        for (key, value) in [
            ("record_iq", "'capture.cf32'"),
            ("record_required", "true"),
            ("center_freq_hz", "14025000.0"),
            ("iq_calibrated_center_hz", "14025000.0"),
            ("bands", "['20m']"),
            ("digital_modes", "[]"),
            ("spectrum_udp", "'127.0.0.1:13064'"),
        ] {
            let cfg = TWO_HPSDR.replacen(
                "rate_hz = 96000.0\n",
                &format!("rate_hz = 96000.0\n{key} = {value}\n"),
                1,
            );
            let err = err_of(&format!("{cfg}{set}"));
            assert!(err.contains(key), "{key}: {err}");
        }
    }

    #[test]
    fn recording_accepts_the_example_and_applies_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = format!(
            "{TWO_HPSDR}[recording]\ndir = '{}'\nmax_bands = 1\ncontest_bands = ['40m']\n",
            dir.path().display()
        );
        let rec = load_file(&cfg).unwrap().recording.unwrap();
        assert_eq!(rec.max_bands, 1);
        assert_eq!(rec.chunk_minutes, 60);
        assert_eq!(rec.history_days, 7);
        assert_eq!(rec.contest_bands, ["40m"]);
    }

    #[test]
    fn recording_min_free_gb_defaults_to_25_and_is_range_checked() {
        let dir = tempfile::tempdir().unwrap();
        let base = format!(
            "{TWO_HPSDR}[recording]\ndir='{}'\nmax_bands=1\n",
            dir.path().display()
        );
        assert_eq!(load_file(&base).unwrap().recording.unwrap().min_free_gb, 25);
        for value in [0, 20] {
            assert_eq!(
                load_file(&format!("{base}min_free_gb={value}\n"))
                    .unwrap()
                    .recording
                    .unwrap()
                    .min_free_gb,
                value
            );
        }
        assert!(err_of(&format!("{base}min_free_gb=1000001\n"))
            .contains("[recording] min_free_gb must be 0 to 1000000"));
    }

    #[test]
    fn recording_rejects_each_invalid_case() {
        let dir = tempfile::tempdir().unwrap();
        let base = format!(
            "{TWO_HPSDR}[recording]\ndir = '{}'\nmax_bands = 1\n",
            dir.path().display()
        );
        for (key, expected) in [
            ("max_bands = 0", "max_bands must be 1 to 16"),
            ("chunk_minutes = 7", "chunk_minutes must divide 60"),
            ("history_days = 32", "history_days must be 1 to 31"),
            ("contest_bands = ['41m']", "is not a band"),
        ] {
            let cfg = if key.starts_with("max_bands") {
                base.replace("max_bands = 1", key)
            } else {
                format!("{base}{key}\n")
            };
            assert!(err_of(&cfg).contains(expected), "{expected}");
        }
        assert!(err_of(&base.replace(
            &dir.path().display().to_string(),
            "/definitely/missing/man687"
        ))
        .contains("is not an existing directory"));
        let with_record_iq = TWO_HPSDR.replacen(
            "rate_hz = 96000.0\n",
            "rate_hz = 96000.0\nrecord_iq = 'capture.cf32'\n",
            1,
        );
        let cfg = base.replacen(TWO_HPSDR, &with_record_iq, 1);
        assert!(err_of(&cfg).contains("cannot be combined with record_iq"));
        let file = "[[input]]\nname='f1'\ntype='file'\npath='x.wav'\ncenter_freq_hz=14025000.0\n[[input]]\nname='f2'\ntype='file'\npath='y.wav'\ncenter_freq_hz=7025000.0\n";
        let err = err_of(&format!(
            "{file}[recording]\ndir='{}'\nmax_bands=1\n",
            dir.path().display()
        ));
        assert!(err.contains("records live inputs"), "{err}");
    }

    #[test]
    fn a_multi_stream_plan_refuses_a_fixed_center() {
        // MAN-310 (Codex review, PR #345): every generated stream would
        // otherwise report the same overridden centre.
        let err = err_of(
            "[input]\ntype = \"kiwi\"\nhost = \"h\"\nbands = [\"60m\"]\n\
             center_freq_hz = 5357000.0\n",
        );
        assert!(
            err.contains("input.center_freq_hz fixes one centre for all of them"),
            "{err}"
        );
        // One stream keeps the override.
        let l = load_file(
            "[input]\ntype = \"kiwi\"\nhost = \"h\"\nbands = [\"7030\"]\n\
             center_freq_hz = 7030000.0\n",
        )
        .unwrap();
        assert_eq!(l.inputs.len(), 1);
    }

    #[test]
    fn a_multi_stream_plan_refuses_one_recording_file() {
        // MAN-309: every generated stream would otherwise record to the
        // same destination.
        let err = err_of(
            "[input]\ntype = \"kiwi\"\nhost = \"h\"\nbands = [\"60m\"]\n\
             record_iq = \"s.cf32\"\n",
        );
        assert!(
            err.contains("input.record_iq names one file for all of them"),
            "{err}"
        );
        // One stream keeps its recording.
        let l = load_file(
            "[input]\ntype = \"kiwi\"\nhost = \"h\"\nbands = [\"7030\"]\n\
             record_iq = \"s.cf32\"\n",
        )
        .unwrap();
        assert_eq!(l.inputs.len(), 1);
        assert!(l.inputs[0].input.shared.record_iq.is_some());
    }

    const SPECTRUM_HPSDR: &str = "[input]\ntype = \"hpsdr\"\nhost = \"192.168.1.20\"\n\
                                  freq_hz = 14050000.0\nrate_hz = 192000.0\n";

    #[test]
    fn spectrum_udp_loads_as_a_socket_address() {
        // MAN-141: an IPv4 or IPv6 address and port; no name by default.
        for text in ["127.0.0.1:13064", "[::1]:13064"] {
            let l = load_file(&format!("{SPECTRUM_HPSDR}spectrum_udp = \"{text}\"\n")).unwrap();
            let out = l.input.shared.spectrum.clone().unwrap();
            assert_eq!(out.dest, text.parse::<std::net::SocketAddr>().unwrap());
            assert_eq!(out.name, None);
            assert_eq!(out.source_name(&l.inputs[0].name), "manta hpsdr");
        }
        let l = load_file(&format!(
            "{SPECTRUM_HPSDR}spectrum_udp = \"127.0.0.1:13064\"\nspectrum_name = \"Rig 2\"\n"
        ))
        .unwrap();
        let out = l.input.shared.spectrum.unwrap();
        assert_eq!(out.name.as_deref(), Some("Rig 2"));
        assert_eq!(out.source_name("hpsdr"), "Rig 2");
        // Neither key: no feed.
        assert_eq!(
            load_file(SPECTRUM_HPSDR).unwrap().input.shared.spectrum,
            None
        );
    }

    #[test]
    fn spectrum_udp_refuses_a_host_name() {
        let err = err_of(&format!(
            "{SPECTRUM_HPSDR}spectrum_udp = \"localhost:13064\"\n"
        ));
        assert!(
            err.contains(
                "input.spectrum_udp must be an IP address and port such as \
                 \"127.0.0.1:13064\", got \"localhost:13064\""
            ),
            "{err}"
        );
    }

    #[test]
    fn spectrum_udp_refuses_port_zero_unspecified_multicast_and_broadcast() {
        for text in [
            "127.0.0.1:0",
            "0.0.0.0:13064",
            "[::]:13064",
            "239.1.2.3:13064",
            "[ff02::1]:13064",
            "[::ffff:255.255.255.255]:13064",
            "[::ffff:224.0.0.1]:13064",
            "255.255.255.255:13064",
        ] {
            let err = err_of(&format!("{SPECTRUM_HPSDR}spectrum_udp = \"{text}\"\n"));
            assert!(
                err.contains(&format!(
                    "input.spectrum_udp must be the unicast address and port of the computer \
                     running N1MM+, such as \"127.0.0.1:13064\"; got \"{text}\""
                )),
                "{text}: {err}"
            );
        }
    }

    #[test]
    fn spectrum_name_needs_spectrum_udp() {
        let err = err_of(&format!("{SPECTRUM_HPSDR}spectrum_name = \"Rig 2\"\n"));
        assert!(
            err.contains("input.spectrum_name needs input.spectrum_udp"),
            "{err}"
        );
    }

    #[test]
    fn spectrum_name_refuses_empty_too_long_and_control_characters() {
        let long = "x".repeat(65);
        for name in ["", long.as_str(), "Rig\\t2"] {
            let err = err_of(&format!(
                "{SPECTRUM_HPSDR}spectrum_udp = \"127.0.0.1:13064\"\nspectrum_name = \"{name}\"\n"
            ));
            assert!(
                err.contains(
                    "input.spectrum_name must be 1 to 64 characters with no control characters"
                ),
                "{name:?}: {err}"
            );
        }
        // 64 characters, spaces and non-ASCII letters are fine.
        let ok = "é".repeat(64);
        let l = load_file(&format!(
            "{SPECTRUM_HPSDR}spectrum_udp = \"127.0.0.1:13064\"\nspectrum_name = \"{ok}\"\n"
        ))
        .unwrap();
        assert_eq!(l.input.shared.spectrum.unwrap().name, Some(ok));
    }

    #[test]
    fn bands_with_several_streams_refuse_spectrum_name() {
        let err = err_of(
            "[[input]]\nname = \"hf\"\ntype = \"kiwi\"\nhost = \"h\"\n\
             bands = [\"7030\", \"14030\"]\nspectrum_udp = \"127.0.0.1:13064\"\n\
             spectrum_name = \"Rig 2\"\n",
        );
        assert!(
            err.contains(
                "input.bands plans 2 streams (7030 kHz, 14030 kHz), but input.spectrum_name \
                 names one N1MM+ source for all of them; drop spectrum_name (each stream sends \
                 as \"manta <stream name>\"), or list bands that fit one stream"
            ),
            "{err}"
        );
        // One stream keeps its name.
        let l = load_file(
            "[input]\ntype = \"kiwi\"\nhost = \"h\"\nbands = [\"7030\"]\n\
             spectrum_udp = \"127.0.0.1:13064\"\nspectrum_name = \"Rig 2\"\n",
        )
        .unwrap();
        assert_eq!(l.inputs.len(), 1);
        assert_eq!(
            l.inputs[0]
                .input
                .shared
                .spectrum
                .as_ref()
                .unwrap()
                .source_name("kiwi"),
            "Rig 2"
        );
    }

    #[test]
    fn bands_with_several_streams_send_each_as_its_own_source() {
        let l = load_file(
            "[[input]]\nname = \"hf\"\ntype = \"kiwi\"\nhost = \"h\"\n\
             bands = [\"7030\", \"14030\"]\nspectrum_udp = \"127.0.0.1:13064\"\n",
        )
        .unwrap();
        let names: Vec<String> = l
            .inputs
            .iter()
            .map(|n| {
                n.input
                    .shared
                    .spectrum
                    .as_ref()
                    .unwrap()
                    .source_name(&n.name)
            })
            .collect();
        assert_eq!(names, ["manta hf-7030", "manta hf-14030"]);
    }

    #[test]
    fn two_inputs_with_one_destination_and_name_are_refused() {
        let entry = |name: &str, extra: &str| {
            format!(
                "[[input]]\nname = \"{name}\"\ntype = \"kiwi\"\nhost = \"h\"\n\
                 freq_hz = 14030000.0\nspectrum_udp = \"127.0.0.1:13064\"\n{extra}"
            )
        };
        let body = format!(
            "{}{}",
            entry("a", "spectrum_name = \"manta 20m\"\n"),
            entry("b", "spectrum_name = \"manta 20m\"\n")
        );
        let err = err_of(&body);
        assert!(
            err.contains(
                "two inputs send spectrum to 127.0.0.1:13064 as \"manta 20m\"; give each its \
                 own spectrum_name"
            ),
            "{err}"
        );
        // A name that equals another input's default collides too.
        let err = err_of(&format!(
            "{}{}",
            entry("a", ""),
            entry("b", "spectrum_name = \"manta a\"\n")
        ));
        assert!(err.contains("as \"manta a\""), "{err}");
        // Default names differ per input, and another port is another N1MM+.
        load_file(&format!("{}{}", entry("a", ""), entry("b", ""))).unwrap();
        let other_port = entry("b", "spectrum_name = \"manta 20m\"\n")
            .replace("127.0.0.1:13064", "127.0.0.1:13065");
        load_file(&format!(
            "{}{other_port}",
            entry("a", "spectrum_name = \"manta 20m\"\n")
        ))
        .unwrap();
    }

    #[test]
    fn spectrum_keys_from_the_environment_stay_strings() {
        let l = load_env(
            Some(SPECTRUM_HPSDR),
            &[
                ("MANTA_INPUT_SPECTRUM_UDP", "127.0.0.1:13064"),
                ("MANTA_INPUT_SPECTRUM_NAME", "20"),
            ],
        )
        .unwrap();
        let out = l.input.shared.spectrum.unwrap();
        assert_eq!(out.dest, "127.0.0.1:13064".parse().unwrap());
        assert_eq!(out.name.as_deref(), Some("20"));
        assert!(STRING_TYPED_ENV_KEYS.contains(&("input", "spectrum_udp")));
        assert!(STRING_TYPED_ENV_KEYS.contains(&("input", "spectrum_name")));
    }

    #[test]
    fn a_tiny_soapy_rate_is_refused_without_materializing_the_plan() {
        let err = err_of("[input]\ntype = \"soapy\"\nrate_hz = 0.001\nbands = \"all\"\n");
        assert!(err.contains("more than 256 streams"), "{err}");
    }

    #[test]
    fn an_expanded_entry_carries_its_entry_and_spawn_band() {
        let l = load_file("[input]\ntype = \"kiwi\"\nhost = \"h\"\nbands = [\"60m\"]\n").unwrap();
        let names: Vec<&str> = l.inputs.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["kiwi-60m-1", "kiwi-60m-2"]);
        assert!(l.inputs.iter().all(|n| n.entry.is_none()));
        assert_eq!(
            l.inputs[0].spawn_band_hz,
            Some((f64::NEG_INFINITY, 3_843.75))
        );
        assert_eq!(l.inputs[1].spawn_band_hz, Some((-3_843.75, f64::INFINITY)));
        assert_eq!(l.input, l.inputs[0].input);
        assert!(l.notes[0].starts_with("note: [input]: bands = [\"60m\"] plans 2 streams"));

        let l = load_file(
            "[[input]]\nname = \"hl2\"\ntype = \"hpsdr\"\nhost = \"h\"\nrate_hz = 96000.0\n\
             bands = \"40m\"\n\n[[input]]\nname = \"k\"\ntype = \"kiwi\"\nhost = \"h\"\n\
             freq_hz = 7030000.0\n",
        )
        .unwrap();
        assert_eq!(l.inputs[0].name, "hl2");
        assert_eq!(l.inputs[0].entry.as_deref(), Some("hl2"));
        assert_eq!(l.inputs[0].spawn_band_hz, None);
        assert_eq!(
            l.inputs[0]
                .input
                .source
                .as_ref()
                .and_then(SourceFromFile::freq_hz),
            Some(7_020_000.0)
        );
        assert_eq!(l.inputs[1].entry.as_deref(), Some("k"));
    }

    #[test]
    fn each_stream_passes_validate_input() {
        let with_freq = err_of("[input]\ntype = \"kiwi\"\nhost = \"h\"\nport = 0\nfreq_hz = 7e6\n");
        let with_bands =
            err_of("[input]\ntype = \"kiwi\"\nhost = \"h\"\nport = 0\nbands = \"60m\"\n");
        assert!(
            with_freq.ends_with("input.port must be between 1 and 65535, got 0"),
            "{with_freq}"
        );
        assert!(
            with_bands.ends_with("input.port must be between 1 and 65535, got 0"),
            "{with_bands}"
        );
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    fn load_env(body: Option<&str>, pairs: &[(&str, &str)]) -> Result<Loaded> {
        let v = vars(pairs);
        match body {
            Some(body) => {
                let f = write_cfg(body);
                load(Some(f.path()), Env::Read(&v))
            }
            None => load(None, Env::Read(&v)),
        }
    }

    const HPSDR_DISCOVERY: &str =
        "[input]\ntype = \"hpsdr\"\nfreq_hz = 7030000.0\nrate_hz = 192000.0\n";

    #[test]
    fn hpsdr_discovery_accepts_neither_address_or_one_selector() {
        for selector in [
            "",
            "host = \"radio.local\"\n",
            "mac = \"aa-bbcc-ddee-ff\"\n",
            "mac = \"aabbccddeeff\"\n",
        ] {
            assert!(
                load_file(&format!("{HPSDR_DISCOVERY}{selector}")).is_ok(),
                "{selector}"
            );
        }
        let err = err_of(&format!(
            "{HPSDR_DISCOVERY}host = \"h\"\nmac = \"aabbccddeeff\"\n"
        ));
        assert!(
            err.contains("input.host and input.mac cannot both be set"),
            "{err}"
        );
    }

    #[test]
    fn hpsdr_discovery_mac_env_is_string_typed_and_normalized() {
        let loaded = load_env(
            Some(HPSDR_DISCOVERY),
            &[("MANTA_INPUT_MAC", "001122334455")],
        )
        .unwrap();
        let debug = format!("{:?}", loaded.input.source);
        assert!(debug.contains("00:11:22:33:44:55"), "{debug}");
        assert!(err_of(&format!("{HPSDR_DISCOVERY}mac = \"AA\"\n")).contains("input.mac"));
        assert!(
            err_of("[input]\ntype = \"audio\"\nmac = \"001122334455\"\n")
                .contains("input.mac does not apply")
        );
        assert!(err_of(&format!("{HPSDR_DISCOVERY}device = \"wrong\"\n"))
            .contains("hpsdr takes host, mac, port"));
    }

    #[test]
    fn hpsdr_hostless_inputs_with_one_selector_share_one_radio() {
        // MAN-306 x MAN-307: hostless entries with the same MAC selector (or
        // none) name one discovered radio, so they share its receivers.
        for selector in ["", "mac = \"aabbccddeeff\"\n"] {
            let body = ["a", "b"].map(|name| format!("[[input]]\nname = \"{name}\"\ntype = \"hpsdr\"\nfreq_hz = 7030000.0\nrate_hz = 192000.0\n{selector}")).join("\n");
            let loaded = load_file(&body).unwrap_or_else(|e| panic!("{body} -> {e:#}"));
            let groups = hpsdr_allocations(&loaded.inputs);
            assert_eq!(groups.len(), 1, "{body}");
            assert_eq!(groups[0].members, vec![0, 1]);
            assert_eq!(groups[0].host, None);
        }
    }

    #[test]
    fn hpsdr_hostless_inputs_with_different_selectors_are_separate_radios() {
        let entry = |name: &str, selector: &str| {
            format!(
                "[[input]]\nname = \"{name}\"\ntype = \"hpsdr\"\nfreq_hz = 7030000.0\nrate_hz = 192000.0\n{selector}"
            )
        };
        // Distinct MACs, or a pinned entry beside an unqualified one: two
        // radios offline. The run refuses the pair if both resolve to one
        // address.
        for (first, second) in [
            ("mac = \"aabbccddeeff\"\n", "mac = \"001122334455\"\n"),
            ("mac = \"aabbccddeeff\"\n", ""),
            ("", "mac = \"aabbccddeeff\"\n"),
            ("host = \"192.0.2.10\"\n", ""),
        ] {
            let body = format!("{}\n{}", entry("a", first), entry("b", second));
            let loaded = load_file(&body).unwrap_or_else(|e| panic!("{body} -> {e:#}"));
            let groups = hpsdr_allocations(&loaded.inputs);
            assert_eq!(groups.len(), 2, "{body}");
        }
    }

    const SERVER: &str = "[server]\nstation_callsign = \"W1AW\"\nbind_addr = \"127.0.0.1\"\n\
                          telnet_port = 0\njson_port = 0\nmetrics_port = 0\n";

    // ---- Phase 1: strict top level, [server]/[[rbn_uplink]]/[decode]

    #[test]
    fn unknown_table_is_rejected_with_its_name_and_a_suggestion() {
        let err = err_of("[detectr]\non_snr_db = 99.0\n");
        assert!(err.contains("unrecognized table [detectr]"), "{err}");
        assert!(err.contains("did you mean [detector]?"), "{err}");
    }

    #[test]
    fn unknown_table_far_from_every_known_name_has_no_suggestion() {
        let err = err_of("[telemetry]\nx = 1\n");
        assert!(err.contains("unrecognized table [telemetry]"), "{err}");
        assert!(!err.contains("did you mean"), "{err}");
    }

    #[test]
    fn top_level_scalar_is_rejected() {
        let err = err_of("station_callsign = \"W1AW\"\n");
        assert!(
            err.contains("unrecognized top-level key `station_callsign`"),
            "{err}"
        );
    }

    // ---- MAN-13: [[input]] ----

    const KA9Q_40: &str =
        "[[input]]\nname = \"40m\"\ntype = \"ka9q\"\ngroup = \"239.1.2.3\"\nssrc = 7030000\n";
    const KA9Q_20: &str = "[[input]]\nname = \"20m\"\ntype = \"ka9q\"\ngroup = \"239.1.2.3\"\nssrc = 14030000\nfreq_correction_ppm = 0.8\n";

    fn file_entry(name: &str, extra: &str) -> String {
        format!("[[input]]\nname = \"{name}\"\ntype = \"file\"\npath = \"/x/{name}.wav\"\n{extra}")
    }

    #[test]
    fn array_of_input_tables_loads_each_entry_in_order() {
        let l = load_file(&format!("{KA9Q_40}{KA9Q_20}")).unwrap();
        let names: Vec<&str> = l.inputs.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["40m", "20m"]);
        assert_eq!(l.input, l.inputs[0].input);
        let Some(SourceFromFile::Ka9q { ssrc, .. }) = &l.inputs[1].input.source else {
            panic!("{:?}", l.inputs[1]);
        };
        assert_eq!(*ssrc, Some(14_030_000));
        assert_eq!(l.inputs[1].input.shared.freq_correction_ppm, Some(0.8));
        assert_eq!(l.inputs[0].input.shared.freq_correction_ppm, None);
    }

    #[test]
    fn one_entry_input_array_is_the_single_form() {
        let array = load_file("[[input]]\ntype = \"audio\"\n").unwrap();
        let table = load_file("[input]\ntype = \"audio\"\n").unwrap();
        assert_eq!(array.input, table.input);
        assert_eq!(array.inputs, table.inputs);
        assert_eq!(array.inputs[0].name, "audio");
    }

    #[test]
    fn a_named_one_entry_audio_input_array_needs_no_center_freq_hz() {
        let array = load_file("[[input]]\nname = \"rig\"\ntype = \"audio\"\n").unwrap();
        let table = load_file("[input]\nname = \"rig\"\ntype = \"audio\"\n").unwrap();
        assert_eq!(array.inputs, table.inputs);
        assert_eq!(array.inputs[0].name, "rig");
        assert_eq!(array.inputs[0].input.shared.center_freq_hz, None);
    }

    #[test]
    fn manta_input_env_applies_to_a_one_entry_input_array() {
        let v = vars(&[("MANTA_INPUT_FREQ_CORRECTION_PPM", "1.25")]);
        let f = write_cfg("[[input]]\ntype = \"audio\"\nfreq_correction_ppm = 0.5\n");
        let l = load(Some(f.path()), Env::Read(&v)).unwrap();
        assert_eq!(l.inputs.len(), 1);
        assert_eq!(l.inputs[0].input.shared.freq_correction_ppm, Some(1.25));
        assert_eq!(
            l.env_vars,
            vec!["MANTA_INPUT_FREQ_CORRECTION_PPM".to_string()]
        );
    }

    // MAN-496: the `[input]` conditioning keys, shared like
    // freq_correction_ppm (valid with any or no type, restart-only).
    #[test]
    fn conditioning_keys_parse_off_observe_apply() {
        use manta_dsp::condition::StageMode;
        let l = load_file(
            "[[input]]\ntype = \"audio\"\ndc_block = \"observe\"\nimpulse_suppress = \"apply\"\n",
        )
        .unwrap();
        assert_eq!(l.inputs[0].input.shared.dc_block, Some(StageMode::Observe));
        assert_eq!(
            l.inputs[0].input.shared.impulse_suppress,
            Some(StageMode::Apply)
        );
        let off = load_file("[[input]]\ntype = \"audio\"\ndc_block = \"off\"\n").unwrap();
        assert_eq!(off.inputs[0].input.shared.dc_block, Some(StageMode::Off));
        assert_eq!(
            off.inputs[0].input.shared.impulse_suppress, None,
            "an unset key defaults to off, not to a written off"
        );
        assert_eq!(
            l.inputs[0].input.shared.conditioning(),
            manta_dsp::condition::ConditioningConfig {
                impulse: StageMode::Apply,
                dc: StageMode::Observe,
                ..Default::default()
            }
        );
    }

    #[test]
    fn bad_conditioning_mode_value_is_refused() {
        let f = write_cfg("[input]\ntype = \"audio\"\ndc_block = \"on\"\n");
        let err = match load(Some(f.path()), Env::Ignore) {
            Ok(_) => panic!("dc_block = \"on\" loaded"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            err.contains("[input] dc_block must be \"off\", \"observe\" or \"apply\", not \"on\""),
            "{err}"
        );
        let f = write_cfg(&format!(
            "{}\n[[input]]\nname = \"rig\"\ntype = \"file\"\npath = \"/x.wav\"\nimpulse_suppress = \"AGGRESSIVE\"\n",
            file_entry("one", "")
        ));
        let err = match load(Some(f.path()), Env::Ignore) {
            Ok(_) => panic!("impulse_suppress = \"AGGRESSIVE\" loaded"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            err.contains("[[input]]"),
            "a second entry's error carries the entry prefix: {err}"
        );
        assert!(
            err.contains(
                "[input] impulse_suppress must be \"off\", \"observe\" or \"apply\", \
                 not \"AGGRESSIVE\""
            ),
            "{err}"
        );
    }

    #[test]
    fn conditioning_env_overlay_reads_string_modes() {
        use manta_dsp::condition::StageMode;
        let v = vars(&[
            ("MANTA_INPUT_DC_BLOCK", "apply"),
            ("MANTA_INPUT_IMPULSE_SUPPRESS", "observe"),
        ]);
        let f = write_cfg("[[input]]\ntype = \"audio\"\n");
        let l = load(Some(f.path()), Env::Read(&v)).unwrap();
        assert_eq!(l.inputs[0].input.shared.dc_block, Some(StageMode::Apply));
        assert_eq!(
            l.inputs[0].input.shared.impulse_suppress,
            Some(StageMode::Observe)
        );
    }

    #[test]
    fn input_names_are_required_with_two_or_more_entries() {
        let err = err_of(&format!(
            "{KA9Q_40}[[input]]\ntype = \"kiwi\"\nhost = \"k\"\nfreq_hz = 14030000.0\n"
        ));
        assert!(
            err.ends_with(
                ": [[input]] entry 2 has no name -- with more than one [[input]], give each one a \
                 name, for example name = \"20m\""
            ),
            "{err}"
        );
    }

    #[test]
    fn input_names_must_be_unique() {
        let err = err_of(&format!("{KA9Q_20}{KA9Q_20}"));
        assert!(
            err.ends_with(": [[input]] name \"20m\" is used twice"),
            "{err}"
        );
    }

    #[test]
    fn band_expansion_does_not_hide_a_duplicate_entry_name() {
        // MAN-413 (Codex review, PR #345): the first entry expands to
        // labelled streams, so comparing stream names alone used to
        // let a second entry named "x" through.
        let err = err_of(
            "[[input]]\nname = \"x\"\ntype = \"kiwi\"\nhost = \"a\"\nbands = \"60m\"\n\n\
             [[input]]\nname = \"x\"\ntype = \"kiwi\"\nhost = \"b\"\nfreq_hz = 7030000.0\n",
        );
        assert!(
            err.ends_with(": [[input]] name \"x\" is used twice"),
            "{err}"
        );
    }

    #[test]
    fn input_name_charset_and_length() {
        let want = "may use only letters, digits, '.', '_' and '-', start with a letter or digit, \
                    and be at most 32 characters";
        for bad in ["a b", "-x", "", &"x".repeat(33)] {
            let err = err_of(&format!("{KA9Q_40}{}", file_entry(bad, "")));
            assert!(
                err.contains(&format!("[[input]] name {bad:?} {want}")),
                "{err}"
            );
        }
        let err = err_of("[input]\nname = \"a b\"\ntype = \"audio\"\n");
        assert!(err.contains(want), "{err}");
        for good in ["20m", "rsp.1", "kiwi_a-2", &"x".repeat(32)] {
            assert!(load_file(&format!("{}{}", file_entry("a", ""), file_entry(good, ""))).is_ok());
        }
    }

    #[test]
    fn more_than_sixteen_inputs_are_refused() {
        let body: String = (0..17).map(|i| file_entry(&format!("in{i}"), "")).collect();
        let err = err_of(&body);
        assert!(
            err.ends_with(": at most 16 [[input]] entries are supported, found 17"),
            "{err}"
        );
    }

    #[test]
    fn every_entry_needs_a_type_with_two_or_more() {
        let err = err_of(&format!("{KA9Q_40}[[input]]\nname = \"20m\"\n"));
        assert!(
            err.ends_with(
                ": [[input]] \"20m\" has no type -- with more than one [[input]], each one names \
                 its receiver type"
            ),
            "{err}"
        );
    }

    #[test]
    fn file_and_live_inputs_cannot_mix() {
        let err = err_of(&format!("{}{KA9Q_20}", file_entry("a", "")));
        assert!(
            err.ends_with(
                ": [[input]] mixes file replay (\"a\") with a live receiver (\"20m\"); one daemon \
                 runs either recordings or receivers"
            ),
            "{err}"
        );
    }

    #[test]
    fn cw_segments_policy_parses_for_each_input_kind_and_expanded_streams() {
        for (kind, keys) in [
            ("audio", ""),
            ("file", "path = 'x.wav'"),
            ("kiwi", "host = 'kiwi.example.org'\nfreq_hz = 14050000"),
            (
                "soapy",
                "driver = 'test'\nfreq_hz = 14050000\nrate_hz = 48000",
            ),
            (
                "hpsdr",
                "host = '127.0.0.1'\nfreq_hz = 14050000\nrate_hz = 192000",
            ),
            ("ka9q", "group = '239.1.2.3'"),
        ] {
            let body = format!(
                "[input]\ntype = '{kind}'\n{keys}\ncw_segments_hz = [[14000000,14060000]]\n"
            );
            let loaded = load_file(&body).unwrap();
            assert!(
                loaded
                    .input
                    .shared
                    .cw_policy
                    .active_at(0)
                    .unwrap()
                    .contains(14030000.),
                "{kind}"
            );
        }
        let loaded=load_file("[input]\ntype = 'kiwi'\nhost = 'kiwi.example.org'\nbands = ['20m']\ncw_segments_hz = [[7000000,14060000]]\n").unwrap();
        assert!(loaded.inputs.len() > 1);
        assert!(loaded
            .inputs
            .iter()
            .all(|i| i.input.shared.cw_policy == loaded.input.shared.cw_policy));
        for text in [
            "2026-02-30T00:00:00Z",
            "2026-11-28T00:00:00+00:00",
            "1969-01-01T00:00:00Z",
            "2101-01-01T00:00:00Z",
        ] {
            let parsed = toml::from_str::<CwOverride>(&format!(
                "start_utc = {text}\nend_utc = 2026-11-30T00:00:00Z\nsegments_hz = []"
            ));
            if let Ok(parsed) = parsed {
                assert!(cw_utc(&parsed.start_utc).is_none(), "{text}");
            }
        }
    }

    #[test]
    fn replay_epoch_belongs_on_the_first_entry() {
        let first = file_entry("a", "replay_epoch = 1700000000\n");
        assert!(load_file(&format!("{first}{}", file_entry("b", ""))).is_ok());
        let err = err_of(&format!(
            "{}{}",
            file_entry("a", ""),
            file_entry("b", "replay_epoch = 1700000000\n")
        ));
        assert!(
            err.ends_with(
                ": [[input]] \"b\": replay_epoch belongs on the first [[input]] entry; every \
                 replayed input starts at that instant"
            ),
            "{err}"
        );
    }

    #[test]
    fn file_inputs_must_agree_on_realtime_and_loop() {
        let err = err_of(&format!(
            "{}{}",
            file_entry("a", "realtime = true\n"),
            file_entry("b", "")
        ));
        assert!(
            err.ends_with(": [[input]] \"b\": realtime and loop must match the first file input's"),
            "{err}"
        );
        assert!(load_file(&format!(
            "{}{}",
            file_entry("a", "loop = true\n"),
            file_entry("b", "loop = true\n")
        ))
        .is_ok());
    }

    fn hpsdr_entry(name: &str, host: &str, extra: &str) -> String {
        format!(
            "[[input]]\nname = \"{name}\"\ntype = \"hpsdr\"\nhost = \"{host}\"\nrate_hz = 192000.0\nfreq_hz = 14030000.0\n{extra}"
        )
    }

    #[test]
    fn hpsdr_allocation_is_ordered_and_offline() {
        let text = format!(
            "{}{}{}{}{}",
            hpsdr_entry("a", "RADIO.invalid", "receivers = 10\n"),
            hpsdr_entry("other", "another.invalid", ""),
            hpsdr_entry("b", "radio.invalid", "port = 1024\n"),
            hpsdr_entry("c", "radio.invalid", ""),
            hpsdr_entry("d", "radio.invalid", "")
        );
        let loaded = load_file(&text).unwrap();
        let groups = hpsdr_allocations(&loaded.inputs);
        assert_eq!(groups[0].members, vec![0, 2, 3, 4]);
        assert_eq!(groups[0].receivers, Some(10));
        assert_eq!(groups[1].members, vec![1]);
        assert!(load_file(&format!(
            "{}{}",
            hpsdr_entry("a", "radio", ""),
            hpsdr_entry("b", "radio", "port = 1025\n")
        ))
        .is_ok());
    }

    #[test]
    fn hpsdr_groups_share_one_protocol_and_refuse_protocol_2() {
        // A protocol-2 radio opens one receiver per radio in manta, so a
        // shared radio must speak protocol 1.
        let err = err_of(
            &(hpsdr_entry("a", "radio", "protocol = \"2\"\n") + &hpsdr_entry("b", "radio", "")),
        );
        assert!(
            err.contains(
                "HPSDR protocol 2 opens one receiver per radio in manta; give each band its own \
                 receiver with protocol \"1\""
            ),
            "{err}"
        );
        // Members of one radio must agree on the protocol.
        let err = err_of(
            &(hpsdr_entry("a", "radio", "") + &hpsdr_entry("b", "radio", "protocol = \"2\"\n")),
        );
        assert!(
            err.contains(
                "protocol must match the HPSDR radio's other receivers (set by input \"a\")"
            ),
            "{err}"
        );
        // A lone input keeps the protocol it configured, including 2.
        assert!(load_file(&hpsdr_entry("a", "radio", "protocol = \"2\"\n")).is_ok());
        // Protocol 1 on every member of a shared radio is accepted.
        assert!(load_file(
            &(hpsdr_entry("a", "radio", "protocol = \"1\"\n")
                + &hpsdr_entry("b", "radio", "protocol = \"1\"\n"))
        )
        .is_ok());
    }

    #[test]
    fn hpsdr_declarations_and_active_limits_are_checked() {
        for value in ["0", "-1", "1.5", "256", "\"four\""] {
            let err = err_of(&hpsdr_entry(
                "a",
                "radio",
                &format!("receivers = {value}\n"),
            ));
            assert!(
                err.contains("receivers must be an integer from 1 to 255"),
                "{err}"
            );
        }
        let first = hpsdr_entry("a", "radio", "receivers = 4\n");
        let rest: String = (1..6)
            .map(|i| hpsdr_entry(&format!("b{i}"), "radio", ""))
            .collect();
        assert!(err_of(&(first + &rest)).contains("declares 4 receivers; 6 bands are configured"));
        let err = err_of(
            &(hpsdr_entry("a", "radio", "") + &hpsdr_entry("b", "radio", "receivers = 4\n")),
        );
        assert!(
            err.contains("receivers belongs on the first input for this HPSDR radio (\"a\")"),
            "{err}"
        );
        let err = err_of(
            &(hpsdr_entry("a", "radio", "")
                + &hpsdr_entry("b", "radio", "").replace("192000.0", "96000.0")),
        );
        assert!(err.contains("rate_hz must match the HPSDR radio's other receivers (192000 Hz, set by input \"a\")"), "{err}");
        let nine: String = (0..9)
            .map(|i| hpsdr_entry(&format!("b{i}"), "radio", ""))
            .collect();
        assert!(load_file(&nine).is_err());
        for header in ["[input]", "[[input]]"] {
            let text = hpsdr_entry("a", "radio", "receivers = 4\n").replace("[[input]]", header);
            assert!(load_file(&text).is_ok());
        }
        let err = err_of(
            "[input]\ntype = \"kiwi\"\nhost = \"kiwi\"\nfreq_hz = 7030000.0\nreceivers = 4\n",
        );
        assert!(
            err.contains("input.receivers does not apply to input.type = \"kiwi\""),
            "{err}"
        );
    }

    #[test]
    fn audio_input_needs_center_freq_hz_with_two_or_more() {
        let err = err_of(&format!(
            "{KA9Q_40}[[input]]\nname = \"b\"\ntype = \"audio\"\n"
        ));
        assert!(
            err.ends_with(
                ": [[input]] \"b\": type = \"audio\" needs center_freq_hz when there is more than \
                 one input, so its frequencies can be compared with the other inputs'"
            ),
            "{err}"
        );
        assert!(load_file(&format!(
            "{KA9Q_40}[[input]]\nname = \"b\"\ntype = \"audio\"\ncenter_freq_hz = 7030000.0\n"
        ))
        .is_ok());
    }

    #[test]
    fn manta_input_env_is_refused_with_two_or_more_inputs() {
        let f = write_cfg(&format!(
            "{KA9Q_40}{KA9Q_20}{}",
            KA9Q_20.replace("20m", "15m")
        ));
        let v = vars(&[("MANTA_INPUT_FREQ_CORRECTION_PPM", "1.5")]);
        let err = format!("{:#}", load(Some(f.path()), Env::Read(&v)).unwrap_err());
        assert_eq!(
            err,
            "MANTA_INPUT_FREQ_CORRECTION_PPM cannot say which of the 3 [[input]] entries it \
             sets; set freq_correction_ppm in that entry instead"
        );
        let two = write_cfg(&format!("{KA9Q_40}{KA9Q_20}"));
        let err = format!("{:#}", load(Some(two.path()), Env::Read(&v)).unwrap_err());
        assert_eq!(
            err,
            "MANTA_INPUT_FREQ_CORRECTION_PPM cannot say which of the 2 [[input]] entries it \
             sets; set freq_correction_ppm in that entry instead"
        );
    }

    #[test]
    fn name_is_accepted_on_a_single_input_table() {
        let l = load_file("[input]\nname = \"rsp\"\ntype = \"audio\"\n").unwrap();
        assert_eq!(l.inputs.len(), 1);
        assert_eq!(l.inputs[0].name, "rsp");
        let untyped = load_file("[input]\nfreq_correction_ppm = 1.0\n").unwrap();
        assert_eq!(untyped.inputs[0].name, "audio");
        let typed =
            load_file(&file_entry("x", "").replace("[[input]]\nname = \"x\"\n", "[input]\n"))
                .unwrap();
        assert_eq!(typed.inputs[0].name, "file");
    }

    #[test]
    fn per_entry_keys_are_validated_with_the_entrys_name_in_the_error() {
        let err = err_of(&format!(
            "{KA9Q_40}[[input]]\nname = \"b\"\ntype = \"kiwi\"\nhost = \"k\"\nfreq_hz = \
             14030000.0\nssrc = 5\n"
        ));
        assert!(err.contains(": [[input]] \"b\": input.ssrc"), "{err}");
    }

    // ---- MAN-320: [[skimmer_relay]] / [[wsjtx_relay]]

    const UPLINK_ON: &str =
        "[[rbn_uplink]]\nenabled = true\ntarget_host = \"127.0.0.1\"\ntarget_port = 7550\n";
    const SKIMMER: &str =
        "[[skimmer_relay]]\nhost = \"192.168.1.20\"\nport = 7300\ncallsign = \"W1AW-2\"\n";
    const WSJTX: &str = "[[wsjtx_relay]]\ncallsign = \"W1AW\"\n";

    #[test]
    fn load_accepts_both_relay_tables() {
        let loaded = load_file(&format!("{SERVER}{UPLINK_ON}{SKIMMER}{WSJTX}")).unwrap();
        assert_eq!(loaded.skimmer_relay.len(), 1);
        assert_eq!(loaded.wsjtx_relay.len(), 1);
        assert_eq!(loaded.skimmer_relay[0].callsign, "W1AW-2");
        assert_eq!(loaded.wsjtx_relay[0].label(), "127.0.0.1:2237");
    }

    #[test]
    fn an_enabled_relay_without_an_enabled_uplink_is_rejected() {
        let uplink_off = UPLINK_ON.replace("enabled = true", "enabled = false");
        for uplink in ["", uplink_off.as_str()] {
            let err = err_of(&format!("{SERVER}{uplink}{SKIMMER}"));
            assert!(
                err.ends_with(
                    ": [[skimmer_relay]] 192.168.1.20:7300 forwards spots only through \
                     [[rbn_uplink]] -- add an enabled [[rbn_uplink]] block, or set enabled = \
                     false on this relay"
                ),
                "{err}"
            );
            let err = err_of(&format!("{SERVER}{uplink}{WSJTX}"));
            assert!(
                err.ends_with(
                    ": [[wsjtx_relay]] 127.0.0.1:2237 forwards spots only through \
                     [[rbn_uplink]] -- add an enabled [[rbn_uplink]] block, or set enabled = \
                     false on this relay"
                ),
                "{err}"
            );
        }
        // Without [server] either.
        let err = err_of(WSJTX);
        assert!(
            err.contains("forwards spots only through [[rbn_uplink]]"),
            "{err}"
        );
    }

    #[test]
    fn a_disabled_relay_without_an_uplink_loads() {
        let loaded = load_file(&format!(
            "{}{}",
            SKIMMER.replace("callsign", "enabled = false\ncallsign"),
            WSJTX.replace("callsign", "enabled = false\ncallsign"),
        ))
        .unwrap();
        assert!(!loaded.skimmer_relay[0].enabled);
        assert!(!loaded.wsjtx_relay[0].enabled);
    }

    #[test]
    fn a_skimmer_relay_may_not_use_the_station_call_or_an_uplink_login_call() {
        let err = err_of(&format!(
            "{SERVER}{UPLINK_ON}{}",
            SKIMMER.replace("W1AW-2", "w1aw")
        ));
        assert!(
            err.ends_with(
                ": [[skimmer_relay]] 192.168.1.20:7300 has callsign = \"W1AW\", this station's \
                 own call -- a skimmer relay forwards another skimmer's spots under that \
                 skimmer's own call (e.g. \"W1AW-2\"); manta already forwards its own"
            ),
            "{err}"
        );
        let err = err_of(&format!(
            "{SERVER}{UPLINK_ON}login_callsign = \"W1AW-5\"\n{}",
            SKIMMER.replace("W1AW-2", "W1AW-5")
        ));
        assert!(
            err.contains("has callsign = \"W1AW-5\", this station's own call"),
            "{err}"
        );
    }

    #[test]
    fn a_wsjtx_relay_may_use_the_station_call() {
        let loaded = load_file(&format!("{SERVER}{UPLINK_ON}{WSJTX}")).unwrap();
        assert_eq!(loaded.wsjtx_relay[0].callsign, "W1AW");
    }

    #[test]
    fn duplicate_relays_are_rejected() {
        let err = err_of(&format!("{SERVER}{UPLINK_ON}{SKIMMER}{SKIMMER}"));
        assert!(
            err.ends_with(": [[skimmer_relay]] 192.168.1.20:7300 is listed twice"),
            "{err}"
        );
        let err = err_of(&format!("{SERVER}{UPLINK_ON}{WSJTX}{WSJTX}"));
        assert!(
            err.ends_with(": [[wsjtx_relay]] 127.0.0.1:2237 is listed twice"),
            "{err}"
        );
    }

    #[test]
    fn relay_tables_must_be_arrays() {
        let err = err_of(&format!(
            "{SERVER}[skimmer_relay]\nhost = \"h\"\nport = 1\ncallsign = \"W1AW-2\"\n"
        ));
        assert!(
            err.ends_with(": skimmer_relay must be written [[skimmer_relay]] (an array of tables)"),
            "{err}"
        );
        let err = err_of(&format!("{SERVER}[wsjtx_relay]\ncallsign = \"W1AW\"\n"));
        assert!(
            err.ends_with(": wsjtx_relay must be written [[wsjtx_relay]] (an array of tables)"),
            "{err}"
        );
    }

    #[test]
    fn unrecognized_table_message_lists_the_relay_tables() {
        let err = err_of("[relay_source]\nx = 1\n");
        assert!(
            err.contains(
                "[rbn_compare], [[skimmer_relay]], [[wsjtx_relay]], [pskreporter], [[wsjtx_output]], \
                 [callsign_lookup], [input], "
            ),
            "{err}"
        );
    }

    #[test]
    fn relay_field_errors_name_the_table() {
        let err = err_of(&format!(
            "{SERVER}{UPLINK_ON}{}",
            SKIMMER.replace("W1AW-2", "W1AW-100")
        ));
        assert!(
            err.contains(
                ": [[skimmer_relay]]: callsign \"W1AW-100\" is not a plausible callsign (an \
                 SSID must be -1 through -99)"
            ),
            "{err}"
        );
        let err = err_of(&format!(
            "{SERVER}{UPLINK_ON}{}",
            SKIMMER.replace("192.168.1.20", "<skimmer-host>")
        ));
        assert!(
            err.ends_with(
                ": [[skimmer_relay]]: host \"<skimmer-host>\" is the scaffold placeholder -- set \
                 the skimmer's host name or address"
            ),
            "{err}"
        );
        let err = err_of(&format!(
            "{SERVER}{UPLINK_ON}[[wsjtx_relay]]\ncallsign = \"W1AW\"\nlisten = \"[ff02::1]:2237\"\n"
        ));
        assert!(
            err.ends_with(
                ": [[wsjtx_relay]]: listen \"[ff02::1]:2237\" is an IPv6 multicast group -- use \
                 an IPv4 group such as \"224.0.0.1:2237\", or a unicast address"
            ),
            "{err}"
        );
    }

    #[test]
    fn relay_tables_cannot_be_set_from_env() {
        for var in ["MANTA_SKIMMER_RELAY_HOST", "MANTA_WSJTX_RELAY_LISTEN"] {
            let err = format!("{:#}", load_env(None, &[(var, "x")]).unwrap_err());
            assert!(
                err.contains("cannot be set from the environment; use the config file"),
                "{err}"
            );
        }
    }

    // ---- MAN-142: [pskreporter] / [[wsjtx_output]]

    const GRID: &str = "operator_grid = \"EM10dh\"\n";
    const PSK_ON: &str = "[pskreporter]\nenabled = true\n";

    #[test]
    fn pskreporter_defaults_load_off() {
        let loaded = load_file("[pskreporter]\n").unwrap();
        let p = loaded.pskreporter.expect("the table is present");
        assert!(!p.enabled);
        assert_eq!(p.host, "report.pskreporter.info");
        assert_eq!(p.port, 4739);
        assert_eq!(p.antenna, "");
        assert_eq!(
            p.spot_types,
            manta_server::config::UplinkSpotTypes::CqBeacon
        );
        assert!(load_file(SERVER).unwrap().pskreporter.is_none());
    }

    #[test]
    fn an_enabled_pskreporter_needs_a_server() {
        let err = err_of(PSK_ON);
        assert!(
            err.ends_with(
                ": [pskreporter] needs a [server] table (it reports the spots the servers \
                 publish)"
            ),
            "{err}"
        );
    }

    #[test]
    fn an_enabled_pskreporter_needs_a_station_location() {
        let err = err_of(&format!("{SERVER}{PSK_ON}"));
        assert!(
            err.ends_with(
                ": [pskreporter] is enabled but [server] has no location -- set \
                 [server].operator_grid (e.g. \"EM10dh\") or operator_lat and operator_lon; \
                 PSKReporter places every report at the receiver's locator"
            ),
            "{err}"
        );
        for location in [
            "operator_grid = \"EM10\"\n",
            GRID,
            "operator_lat = 30.3\noperator_lon = -97.7\n",
        ] {
            let loaded = load_file(&format!("{SERVER}{location}{PSK_ON}"))
                .unwrap_or_else(|e| panic!("{location:?}: {e:#}"));
            assert!(loaded.pskreporter.unwrap().enabled, "{location:?}");
        }
    }

    #[test]
    fn a_disabled_pskreporter_needs_neither() {
        let loaded = load_file("[pskreporter]\nenabled = false\n").unwrap();
        assert!(!loaded.pskreporter.unwrap().enabled);
        let loaded = load_file(&format!("{SERVER}[pskreporter]\n")).unwrap();
        assert!(!loaded.pskreporter.unwrap().enabled);
    }

    #[test]
    fn pskreporter_rejects_an_empty_host_an_ipv6_host_port_0_and_a_long_antenna() {
        let long = "a".repeat(300);
        for (key, msg) in [
            (
                "host = \"\"".to_string(),
                ": [pskreporter]: host is empty -- set PSKReporter's host name \
                 (\"report.pskreporter.info\") or a test listener's IPv4 address"
                    .to_string(),
            ),
            (
                "host = \"::1\"".to_string(),
                ": [pskreporter]: host \"::1\" is an IPv6 address -- PSKReporter has no IPv6 \
                 address; use a host name or an IPv4 address"
                    .to_string(),
            ),
            (
                "port = 0".to_string(),
                ": [pskreporter]: port 0 is not a port -- PSKReporter listens on 4739 (14739 \
                 for its test listener)"
                    .to_string(),
            ),
            (
                format!("antenna = \"{long}\""),
                ": [pskreporter]: antenna is 300 bytes; PSKReporter keeps at most 254".to_string(),
            ),
        ] {
            // Checked whether or not the table is enabled.
            for enabled in ["true", "false"] {
                let err = err_of(&format!(
                    "{SERVER}{GRID}[pskreporter]\nenabled = {enabled}\n{key}\n"
                ));
                assert!(err.ends_with(&msg), "{key}: {err}");
            }
        }
    }

    #[test]
    fn pskreporter_must_be_a_single_table() {
        let err = err_of(&format!("{SERVER}{GRID}[[pskreporter]]\nenabled = true\n"));
        assert!(
            err.ends_with(": [[pskreporter]] is not supported -- use a single [pskreporter] table"),
            "{err}"
        );
    }

    const OUTPUT: &str = "[[wsjtx_output]]\ndestination = \"192.168.1.255:2237\"\n";

    #[test]
    fn wsjtx_output_loads_enabled_with_its_destination() {
        let loaded = load_file(&format!("{SERVER}{OUTPUT}")).unwrap();
        assert_eq!(loaded.wsjtx_output.len(), 1);
        assert!(loaded.wsjtx_output[0].enabled);
        assert_eq!(loaded.wsjtx_output[0].label(), "192.168.1.255:2237");
        let loaded = load_file(&format!("{SERVER}{OUTPUT}enabled = false\n")).unwrap();
        assert!(!loaded.wsjtx_output[0].enabled);
        let err = err_of(&format!("{SERVER}[[wsjtx_output]]\nenabled = true\n"));
        assert!(err.contains("missing field `destination`"), "{err}");
    }

    #[test]
    fn wsjtx_output_needs_a_server() {
        let err = err_of(OUTPUT);
        assert!(
            err.ends_with(
                ": [[wsjtx_output]] needs a [server] table (it sends the spots the servers \
                 publish)"
            ),
            "{err}"
        );
        // A disabled block sends nothing, so it needs none.
        let loaded = load_file(&format!("{OUTPUT}enabled = false\n")).unwrap();
        assert_eq!(loaded.wsjtx_output.len(), 1);
    }

    #[test]
    fn wsjtx_output_rejects_unspecified_port_0_and_ipv6_multicast() {
        for dest in ["0.0.0.0:2237", "[::]:2237", "192.168.1.255:0"] {
            let err = err_of(&format!(
                "{SERVER}[[wsjtx_output]]\ndestination = \"{dest}\"\n"
            ));
            assert!(
                err.ends_with(&format!(
                    ": [[wsjtx_output]]: destination \"{}\" is not an address manta can send \
                     to -- use a logger's address, a broadcast address such as \
                     \"192.168.1.255:2237\", or a multicast group such as \"224.0.0.1:2237\"",
                    dest.parse::<std::net::SocketAddr>().unwrap()
                )),
                "{dest}: {err}"
            );
        }
        let err = err_of(&format!(
            "{SERVER}[[wsjtx_output]]\ndestination = \"[ff02::1]:2237\"\n"
        ));
        assert!(
            err.ends_with(
                ": [[wsjtx_output]]: destination \"[ff02::1]:2237\" is an IPv6 multicast group \
                 -- use an IPv4 group such as \"224.0.0.1:2237\", or a unicast address"
            ),
            "{err}"
        );
    }

    #[test]
    fn wsjtx_output_is_listed_twice() {
        let err = err_of(&format!("{SERVER}{OUTPUT}{OUTPUT}"));
        assert!(
            err.ends_with(": [[wsjtx_output]] 192.168.1.255:2237 is listed twice"),
            "{err}"
        );
    }

    #[test]
    fn wsjtx_output_must_be_an_array() {
        let err = err_of(&format!(
            "{SERVER}[wsjtx_output]\ndestination = \"127.0.0.1:2237\"\n"
        ));
        assert!(
            err.ends_with(": wsjtx_output must be written [[wsjtx_output]] (an array of tables)"),
            "{err}"
        );
    }

    #[test]
    fn wsjtx_output_accepts_unicast_broadcast_and_multicast() {
        for dest in [
            "127.0.0.1:2237",
            "192.168.1.255:2237",
            "255.255.255.255:2237",
            "224.0.0.1:2237",
            "[::1]:2237",
        ] {
            let loaded = load_file(&format!(
                "{SERVER}[[wsjtx_output]]\ndestination = \"{dest}\"\n"
            ))
            .unwrap_or_else(|e| panic!("{dest}: {e:#}"));
            assert_eq!(
                loaded.wsjtx_output[0].destination,
                dest.parse::<std::net::SocketAddr>().unwrap()
            );
        }
    }

    #[test]
    fn the_environment_cannot_set_the_new_tables() {
        for (var, msg) in [
            (
                "MANTA_PSKREPORTER_ENABLED",
                "MANTA_PSKREPORTER_ENABLED: [pskreporter] cannot be set from the environment; \
                 use the config file",
            ),
            (
                "MANTA_WSJTX_OUTPUT_DESTINATION",
                "MANTA_WSJTX_OUTPUT_DESTINATION: [[wsjtx_output]] cannot be set from the \
                 environment; use the config file",
            ),
            (
                "MANTA_ENSEMBLE_AGREE",
                "MANTA_ENSEMBLE_AGREE: [ensemble] cannot be set from the environment; use \
                 the config file",
            ),
        ] {
            let err = format!("{:#}", load_env(None, &[(var, "x")]).unwrap_err());
            assert!(err.contains(msg), "{err}");
        }
    }

    #[test]
    fn rbn_uplink_as_a_plain_table_is_rejected() {
        let err = err_of(&format!("{SERVER}[rbn_uplink]\nenabled = false\n"));
        assert!(
            err.contains("rbn_uplink must be written [[rbn_uplink]]"),
            "{err}"
        );
    }

    #[test]
    fn rbn_uplink_without_server_is_rejected() {
        let err = err_of("[[rbn_uplink]]\nenabled = false\ntarget_host = \"x\"\ntarget_port = 1\n");
        assert!(
            err.contains("[[rbn_uplink]] needs a [server] table"),
            "{err}"
        );
    }

    /// MAN-319: the live-uplink locator gate's message, pinned once here so
    /// the implementation below cannot drift from the docs' phrasing.
    const MAN319_LOCATOR_MSG: &str =
        "dry_run = false -- sending spots needs [server].operator_grid \
                                     set to a 6-character Maidenhead locator";

    fn live_uplink(host: &str) -> String {
        format!(
            "[[rbn_uplink]]\nenabled = true\ntarget_host = \"{host}\"\ntarget_port = 7300\ndry_run \
             = false\n"
        )
    }

    #[test]
    fn live_uplink_without_operator_grid_fails_load() {
        let err = err_of(&format!("{SERVER}{}", live_uplink("127.0.0.1")));
        assert!(err.contains(MAN319_LOCATOR_MSG), "{err}");
        assert!(err.contains("target 127.0.0.1:7300"), "{err}");
    }

    #[test]
    fn live_uplink_with_a_four_character_grid_fails_load() {
        let err = err_of(&format!(
            "{SERVER}operator_grid = \"FN03\"\n{}",
            live_uplink("127.0.0.1")
        ));
        assert!(err.contains(MAN319_LOCATOR_MSG), "{err}");
        assert!(err.contains("\"FN03\" is only 4 characters"), "{err}");
    }

    #[test]
    fn live_uplink_with_a_six_character_grid_loads() {
        let loaded = load_file(&format!(
            "{SERVER}operator_grid = \"FN03ab\"\n{}",
            live_uplink("127.0.0.1")
        ))
        .unwrap();
        assert_eq!(loaded.rbn_uplink.len(), 1);
    }

    #[test]
    fn dry_run_uplink_without_a_grid_still_loads() {
        // `dry_run` omitted: the default (true, MAN-159) needs no locator.
        load_file(&format!(
            "{SERVER}[[rbn_uplink]]\nenabled = true\ntarget_host = \"x\"\ntarget_port = 7300\n"
        ))
        .unwrap();
    }

    #[test]
    fn explicitly_dry_run_uplink_without_a_grid_still_loads() {
        load_file(&format!(
            "{SERVER}[[rbn_uplink]]\nenabled = true\ntarget_host = \"x\"\ntarget_port = \
             7300\ndry_run = true\n"
        ))
        .unwrap();
    }

    #[test]
    fn disabled_uplink_with_dry_run_false_and_no_grid_still_loads() {
        load_file(&format!(
            "{SERVER}[[rbn_uplink]]\nenabled = false\ntarget_host = \"x\"\ntarget_port = \
             7300\ndry_run = false\n"
        ))
        .unwrap();
    }

    #[test]
    fn second_live_uplink_without_a_grid_is_named() {
        // A dry-run entry first, then the live one: the error names the
        // live target, not the first entry.
        let err = err_of(&format!(
            "{SERVER}[[rbn_uplink]]\nenabled = true\ntarget_host = \"dry.example\"\
             \ntarget_port = 7000\ndry_run = true\n{}",
            live_uplink("live.example")
        ));
        assert!(err.contains(MAN319_LOCATOR_MSG), "{err}");
        assert!(err.contains("target live.example:7300"), "{err}");
        assert!(!err.contains("dry.example"), "{err}");
    }

    #[test]
    fn server_table_is_optional() {
        let loaded = load_file("[decode]\nengine = \"legacy\"\n").unwrap();
        assert!(loaded.server.is_none());
        assert!(loaded.rbn_uplink.is_empty());
    }

    #[test]
    fn server_errors_name_the_key_and_file() {
        let f = write_cfg("[server]\nstation_callsign = \"W1AW\"\ntelnet_port = \"x\"\n");
        let err = format!("{:#}", load(Some(f.path()), Env::Ignore).unwrap_err());
        assert!(err.contains("telnet_port"), "{err}");
        assert!(err.contains(&f.path().display().to_string()), "{err}");
    }

    /// MAN-324: the live-state keys get `MANTA_SERVER_*` variables from
    /// the generic overlay, and the environment beats the file.
    #[test]
    fn manta_server_live_port_overrides_the_file() {
        let body = format!("{SERVER}live_port = 7303\nlive_bind_addr = \"127.0.0.1\"\n");
        for raw in ["0.0.0.0", "0", "true"] {
            let loaded = load_env(
                Some(&body),
                &[
                    ("MANTA_SERVER_LIVE_PORT", "17303"),
                    ("MANTA_SERVER_LIVE_BIND_ADDR", raw),
                ],
            )
            .unwrap_or_else(|err| panic!("live_bind_addr={raw}: {err:#}"));
            let server = loaded.server.unwrap();
            assert_eq!(server.live_port, Some(17303));
            assert_eq!(server.live_bind_addr, raw);
        }
    }

    /// MAN-138: the numeric location keys load from the file and from
    /// `MANTA_SERVER_*`, TOML-probed like every other number.
    #[test]
    fn server_location_keys_load_from_the_file_and_the_environment() {
        let body = format!("{SERVER}operator_lat = 41.714775\n");
        let loaded = load_env(Some(&body), &[("MANTA_SERVER_OPERATOR_LON", "-72.72726")]).unwrap();
        let server = loaded.server.unwrap();
        assert_eq!(server.operator_lat, Some(41.714775));
        assert_eq!(server.operator_lon, Some(-72.72726));

        let loaded = load_env(
            Some(SERVER),
            &[
                ("MANTA_SERVER_OPERATOR_LAT", "41"),
                ("MANTA_SERVER_OPERATOR_LON", "-72.72726"),
            ],
        )
        .unwrap();
        assert_eq!(loaded.server.unwrap().operator_lat, Some(41.0));
    }

    #[test]
    fn an_inconsistent_station_location_is_rejected_before_io() {
        for (keys, message) in [
            (
                "operator_lat = 41.7\n",
                "operator_lat is set but operator_lon is not",
            ),
            (
                "operator_lon = -72.7\n",
                "operator_lon is set but operator_lat is not",
            ),
            (
                "operator_grid = \"FN31pr\"\noperator_lat = 40.0\noperator_lon = -74.0\n",
                "is outside operator_grid \"FN31pr\"",
            ),
        ] {
            let f = write_cfg(&format!("{SERVER}{keys}"));
            let err = format!("{:#}", load(Some(f.path()), Env::Ignore).unwrap_err());
            assert!(
                err.starts_with(&format!("{}: [server]: ", f.path().display())),
                "{err}"
            );
            assert!(err.contains(message), "{err}");
        }
        // A variable that supplied the value is named, as for typed errors.
        let err = format!(
            "{:#}",
            load_env(Some(SERVER), &[("MANTA_SERVER_OPERATOR_LAT", "41.7")]).unwrap_err()
        );
        assert!(
            err.contains("(environment: MANTA_SERVER_OPERATOR_LAT)"),
            "{err}"
        );
    }

    #[test]
    fn decode_validation_messages_are_unchanged() {
        let f = write_cfg("[decode]\nbeam_width = 0\n");
        let err = load(Some(f.path()), Env::Ignore).unwrap_err().to_string();
        assert_eq!(
            err,
            format!(
                "[decode] beam_width must be nonzero in {} (0 disables the beam decoder \
                 entirely)",
                f.path().display()
            )
        );
    }

    #[test]
    fn detector_guard_hz_is_rejected_as_source_derived() {
        let err = err_of("[detector]\nguard_hz = 900.0\n");
        assert!(
            err.contains(
                "detector.guard_hz is not configurable: it is derived from the source's audio \
                 front end (manta-dsp::hilbert, MAN-273)"
            ),
            "{err}"
        );
    }

    #[test]
    fn constant_only_spec_keys_say_not_configurable_yet() {
        for (table, key, home) in CONSTANT_ONLY_KEYS {
            let err = err_of(&format!("[{table}]\n{key} = 1\n"));
            assert!(
                err.contains(&format!("{table}.{key} is not configurable yet")),
                "{err}"
            );
            assert!(err.contains(home), "{err}");
        }
    }

    #[test]
    fn bom_is_stripped() {
        let loaded = load_file("\u{feff}[decode]\nengine = \"legacy\"\n").unwrap();
        assert!(loaded.present.contains("decode"));
    }

    #[test]
    fn non_utf8_file_is_an_error_naming_the_file() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(b"[decode]\nengine = \"\xff\"\n").unwrap();
        let err = load(Some(f.path()), Env::Ignore).unwrap_err().to_string();
        assert!(err.contains("not valid UTF-8"), "{err}");
        assert!(err.contains(&f.path().display().to_string()), "{err}");
    }

    #[test]
    fn missing_file_error_names_the_path_without_server_config_wording() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent.toml");
        let err = format!("{:#}", load(Some(&path), Env::Ignore).unwrap_err());
        assert!(
            err.contains(&format!("reading config file {}", path.display())),
            "{err}"
        );
        assert!(!err.contains("--server-config"), "{err}");
    }

    // ---- Phase 2: [detector] and [spot]

    #[test]
    fn detector_table_reaches_loaded() {
        let loaded = load_file("[detector]\non_snr_db = 20.0\n").unwrap();
        assert_eq!(loaded.detector.on_snr_db, 20.0);
    }

    /// MAN-312: `crash_filter` is string-typed, so `MANTA_DETECTOR_CRASH_FILTER=off`
    /// reaches the loader as the string `"off"` and beats the file.
    #[test]
    fn env_crash_filter_overrides_the_file() {
        let loaded = load_file("[detector]\ncrash_filter = \"starts-only\"\n").unwrap();
        assert_eq!(
            loaded.detector.crash_filter,
            manta_engine::CrashFilter::StartsOnly
        );
        let loaded = load_env(
            Some("[detector]\ncrash_filter = \"starts-only\"\n"),
            &[("MANTA_DETECTOR_CRASH_FILTER", "off")],
        )
        .unwrap();
        assert_eq!(loaded.detector.crash_filter, manta_engine::CrashFilter::Off);
    }

    #[test]
    fn detector_constant_only_keys_say_not_configurable_yet() {
        let err = err_of("[detector]\nfloor_quantile = 0.25\n");
        assert!(
            err.contains("detector.floor_quantile is not configurable yet"),
            "{err}"
        );
    }

    #[test]
    fn detector_errors_name_the_table() {
        let err = err_of("[detector]\ntrack_cap = 0\n");
        assert!(err.contains("[detector]: detector.track_cap"), "{err}");
    }

    #[test]
    fn spot_table_parses_allowlist_and_resolves_paths_against_the_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manta.toml");
        std::fs::write(
            &path,
            "[spot]\nallowlist = [\"W1AW\"]\nblocklist_path = \"bad.txt\"\ncty_path = \"cty.dat\"\nscp_path = \"sub/MASTER.SCP\"\n",
        )
        .unwrap();
        let loaded = load(Some(&path), Env::Ignore).unwrap();
        assert_eq!(loaded.spot.allowlist, vec!["W1AW".to_string()]);
        assert_eq!(loaded.spot.blocklist_path, Some(dir.path().join("bad.txt")));
        assert_eq!(loaded.spot.notch_path, None);
        assert_eq!(loaded.spot.cty_path, Some(dir.path().join("cty.dat")));
        assert_eq!(
            loaded.spot.scp_path,
            Some(dir.path().join("sub/MASTER.SCP"))
        );
    }

    #[test]
    fn spot_unknown_key_is_rejected() {
        let err = err_of("[spot]\nblocklist = \"x\"\n");
        assert!(err.contains("unknown field"), "{err}");
        assert!(err.contains("blocklist_path"), "{err}");
        assert!(
            err.contains("cty_path") && err.contains("scp_path"),
            "{err}"
        );
    }

    // ---- MAN-316: list refresh and pins

    const PIN: &str = "e9ff91a3c3ab28c5f7dbcffb4280944a84645ed53d41cb4c68a41f132ee13fd1";

    #[test]
    fn spot_refresh_keys_parse_with_defaults() {
        let spot = load_file("[spot]\n").unwrap().spot;
        assert!(!spot.refresh_lists);
        assert_eq!(spot.list_cache_dir, None);
        assert_eq!(
            (spot.cty_url.as_deref(), spot.scp_url.as_deref()),
            (None, None)
        );
        assert_eq!(spot.cty_url(), DEFAULT_CTY_URL);
        assert_eq!(spot.scp_url(), DEFAULT_SCP_URL);
        assert_eq!(DEFAULT_CTY_URL, "https://www.country-files.com/cty/cty.dat");
        assert_eq!(
            DEFAULT_SCP_URL,
            "https://www.supercheckpartial.com/MASTER.SCP"
        );
        assert_eq!((spot.cty_sha256, spot.scp_sha256), (None, None));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manta.toml");
        std::fs::write(
            &path,
            "[spot]\nrefresh_lists = true\nlist_cache_dir = \"cache\"\n\
             cty_url = \"http://mirror.lan:8080/cty.dat\"\n\
             scp_url = \"http://mirror.lan/MASTER.SCP\"\n",
        )
        .unwrap();
        let spot = load(Some(&path), Env::Ignore).unwrap().spot;
        assert!(spot.refresh_lists);
        assert_eq!(spot.list_cache_dir, Some(dir.path().join("cache")));
        assert_eq!(spot.cty_url(), "http://mirror.lan:8080/cty.dat");
        assert_eq!(spot.scp_url(), "http://mirror.lan/MASTER.SCP");
    }

    /// Mirrors `env_cty_and_scp_paths_are_string_typed_and_cwd_relative`.
    #[test]
    fn env_refresh_keys_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manta.toml");
        std::fs::write(&path, "[spot]\nlist_cache_dir = 'from-file'\n").unwrap();
        let loaded = load(Some(&path), Env::Ignore).unwrap();
        assert_eq!(
            loaded.spot.list_cache_dir,
            Some(dir.path().join("from-file"))
        );

        let v = vars(&[
            ("MANTA_SPOT_REFRESH_LISTS", "true"),
            ("MANTA_SPOT_LIST_CACHE_DIR", "2026"),
            ("MANTA_SPOT_CTY_URL", "http://10.0.0.1/cty.dat"),
            ("MANTA_SPOT_SCP_URL", "http://10.0.0.1:8080/MASTER.SCP"),
        ]);
        let loaded = load(Some(&path), Env::Read(&v)).unwrap();
        assert!(loaded.spot.refresh_lists, "TOML-probed to a bool");
        // Verbatim and CWD-relative, not joined onto the config's directory.
        assert_eq!(loaded.spot.list_cache_dir, Some(PathBuf::from("2026")));
        assert_eq!(loaded.spot.cty_url(), "http://10.0.0.1/cty.dat");
        assert_eq!(loaded.spot.scp_url(), "http://10.0.0.1:8080/MASTER.SCP");
        assert_eq!(
            loaded.raw["spot"]["list_cache_dir"],
            toml::Value::String("2026".into())
        );
    }

    #[test]
    fn pattern_url_has_no_default_and_parses_from_file_and_environment() {
        assert_eq!(load_file("[spot]\n").unwrap().spot.pattern_url, None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manta.toml");
        std::fs::write(
            &path,
            "[spot]\npattern_url = \"http://mirror.lan/Patt3Ch.lst\"\n",
        )
        .unwrap();
        let spot = load(Some(&path), Env::Ignore).unwrap().spot;
        assert_eq!(
            spot.pattern_url.as_deref(),
            Some("http://mirror.lan/Patt3Ch.lst")
        );
        let v = vars(&[("MANTA_SPOT_PATTERN_URL", "http://10.0.0.1:8080/patt3ch.lst")]);
        let loaded = load(Some(&path), Env::Read(&v)).unwrap();
        assert_eq!(
            loaded.spot.pattern_url.as_deref(),
            Some("http://10.0.0.1:8080/patt3ch.lst"),
            "the environment wins over the file"
        );
    }

    #[test]
    fn pattern_url_must_be_http_or_https() {
        let url = "ftp://data.reversebeacon.net/downloads/patt3ch/patt3ch.lst";
        let f = write_cfg(&format!("[spot]\npattern_url = \"{url}\"\n"));
        let err = format!("{:#}", load(Some(f.path()), Env::Ignore).unwrap_err());
        assert_eq!(
            err,
            format!(
                "{}: [spot]: pattern_url must be an https:// or http:// URL, got \
                 \"{url}\"",
                f.path().display()
            )
        );
        let err = format!(
            "{:#}",
            load_env(None, &[("MANTA_SPOT_PATTERN_URL", url)]).unwrap_err()
        );
        assert!(
            err.starts_with("environment: [spot]: pattern_url must be"),
            "{err}"
        );
        assert!(
            err.ends_with("(environment: MANTA_SPOT_PATTERN_URL)"),
            "{err}"
        );
    }

    #[test]
    fn the_default_list_urls_parse_as_https_on_port_443() {
        for url in [DEFAULT_CTY_URL, DEFAULT_SCP_URL] {
            let u = crate::list_http::HttpUrl::parse(url).unwrap();
            assert_eq!(
                (u.scheme, u.port),
                (crate::list_http::Scheme::Https, 443),
                "{url}"
            );
        }
    }

    #[test]
    fn https_list_urls_load_from_the_file_and_the_environment() {
        let f = write_cfg("[spot]\ncty_url = \"https://www.country-files.com/cty/cty.dat\"\n");
        let v = vars(&[
            ("MANTA_SPOT_SCP_URL", "https://10.0.0.1:8443/MASTER.SCP"),
            ("MANTA_SPOT_PATTERN_URL", "https://mirror.lan/patterns.lst"),
        ]);
        let spot = load(Some(f.path()), Env::Read(&v)).unwrap().spot;
        assert_eq!(spot.cty_url(), "https://www.country-files.com/cty/cty.dat");
        assert_eq!(spot.scp_url(), "https://10.0.0.1:8443/MASTER.SCP");
        assert_eq!(
            spot.pattern_url.as_deref(),
            Some("https://mirror.lan/patterns.lst")
        );
    }

    #[test]
    fn a_malformed_or_non_http_list_url_is_refused_before_io() {
        let f = write_cfg("[spot]\ncty_url = \"ftp://mirror.lan/cty.dat\"\n");
        let err = format!("{:#}", load(Some(f.path()), Env::Ignore).unwrap_err());
        assert_eq!(
            err,
            format!(
                "{}: [spot]: cty_url must be an https:// or http:// URL, got \
                 \"ftp://mirror.lan/cty.dat\"",
                f.path().display()
            )
        );
        for bad in ["www.supercheckpartial.com/MASTER.SCP", ""] {
            let err = err_of(&format!("[spot]\nscp_url = \"{bad}\"\n"));
            assert!(
                err.contains(&format!(
                    "[spot]: scp_url must be an https:// or http:// URL, got \"{bad}\""
                )),
                "{err}"
            );
        }
        // An https:// or http:// URL with no host still fails, with the
        // parser's reason.
        for bad in ["http://", "https://"] {
            let err = err_of(&format!("[spot]\ncty_url = \"{bad}\"\n"));
            assert!(
                err.contains(&format!(
                    "[spot]: cty_url must be an https:// or http:// URL, got \"{bad}\": it has \
                     no host"
                )),
                "{err}"
            );
        }
        // From the environment, the variable is named.
        let err = format!(
            "{:#}",
            load_env(None, &[("MANTA_SPOT_SCP_URL", "ftp://x/MASTER.SCP")]).unwrap_err()
        );
        assert!(
            err.starts_with("environment: [spot]: scp_url must be"),
            "{err}"
        );
        assert!(err.ends_with("(environment: MANTA_SPOT_SCP_URL)"), "{err}");
    }

    #[test]
    fn spot_pins_are_validated_lowercased_and_string_typed_from_env() {
        let upper = PIN.to_ascii_uppercase();
        let spot = load_file(&format!("[spot]\ncty_sha256 = \"{upper}\"\n"))
            .unwrap()
            .spot;
        assert_eq!(spot.cty_sha256.as_deref(), Some(PIN));
        assert_eq!(spot.scp_sha256, None);

        // An all-digit hash stays a string (it would TOML-probe as a number).
        let digits = "1".repeat(64);
        let loaded = load_env(
            None,
            &[
                ("MANTA_SPOT_CTY_SHA256", digits.as_str()),
                ("MANTA_SPOT_SCP_SHA256", PIN),
            ],
        )
        .unwrap();
        assert_eq!(loaded.spot.cty_sha256, Some(digits));
        assert_eq!(loaded.spot.scp_sha256.as_deref(), Some(PIN));

        let bad_pins = [
            "0069220".to_string(),
            format!("{PIN}0"),
            format!("{}g", &PIN[..63]),
        ];
        for bad in &bad_pins {
            let err = err_of(&format!("[spot]\nscp_sha256 = \"{bad}\"\n"));
            assert!(
                err.contains(&format!(
                    "[spot]: scp_sha256 must be 64 hexadecimal digits (a SHA-256), got \"{bad}\""
                )),
                "{err}"
            );
        }
        assert_eq!(parse_sha256(&upper), Ok(PIN.to_string()));
        assert_eq!(
            parse_sha256("abc"),
            Err("expected 64 hexadecimal digits (a SHA-256)".to_string())
        );
    }

    /// MAN-648: `iq_swap` reaches the input's IQ settings; unset is off.
    #[test]
    fn iq_swap_is_read_per_input_and_defaults_off() {
        let on = load_file("[input]\niq_swap = true\n").unwrap();
        assert!(on.input.shared.conditioning().iq_swap);
        let off = load_file("[input]\niq_correction = \"off\"\n").unwrap();
        assert!(!off.input.shared.conditioning().iq_swap);
        let multi = load_file(
            "[[input]]\nname = \"rp\"\ntype = \"audio\"\ncenter_freq_hz = 7030000.0\niq_swap = true\n\
             [[input]]\nname = \"rsp\"\ntype = \"audio\"\ncenter_freq_hz = 7030000.0\n",
        )
        .unwrap();
        assert!(multi.inputs[0].input.shared.conditioning().iq_swap);
        assert!(!multi.inputs[1].input.shared.conditioning().iq_swap);
        assert!(load_file("[input]\niq_swap = \"yes\"\n").is_err());
    }

    #[test]
    fn iq_keys_validate_modes_and_complete_calibrations() {
        load_file("[input]\niq_correction = \"observe\"\n").unwrap();
        for mode in ["off", "observe", "apply"] {
            load_file(&format!("[input]\niq_correction = \"{mode}\"\niq_gain_ratio = 1.05\niq_phase_deg = 2.0\niq_calibrated_center_hz = 14000000.0\n")).unwrap();
        }
        for (body, message) in [
            ("iq_correction = \"on\"", "iq_correction must be"),
            ("iq_correction = \"apply\"", "needs iq_gain_ratio"),
            ("iq_gain_ratio = 1.05", "must be supplied together"),
        ] {
            let err = err_of(&format!("[input]\n{body}\n"));
            assert!(err.contains(message), "{err}");
        }
    }

    #[test]
    fn iq_calibration_ranges_environment_and_bands() {
        let triple =
            "iq_gain_ratio = 1.05\niq_phase_deg = 2.0\niq_calibrated_center_hz = 14000000.0\n";
        for (key, value) in [
            ("iq_gain_ratio", "0.49"),
            ("iq_gain_ratio", "2.01"),
            ("iq_gain_ratio", "nan"),
            ("iq_phase_deg", "45.1"),
            ("iq_phase_deg", "inf"),
            ("iq_calibrated_center_hz", "0.0"),
            ("iq_calibrated_center_hz", "nan"),
        ] {
            let mut doc: toml::Table = toml::from_str(triple).unwrap();
            doc.insert(
                key.into(),
                toml::from_str::<toml::Table>(&format!("v = {value}"))
                    .unwrap()
                    .remove("v")
                    .unwrap(),
            );
            let err = err_of(&format!("[input]\n{}", toml::to_string(&doc).unwrap()));
            assert!(err.contains(key), "{err}");
        }
        let err = err_of(&format!(
            "[input]\ntype = \"kiwi\"\nhost = \"h\"\nbands = \"20m\"\n{triple}"
        ));
        assert!(
            err.contains("IQ calibration cannot be used with bands"),
            "{err}"
        );
        let loaded = load_env(
            None,
            &[
                ("MANTA_INPUT_IQ_CORRECTION", "observe"),
                ("MANTA_INPUT_IQ_GAIN_RATIO", "1.05"),
                ("MANTA_INPUT_IQ_PHASE_DEG", "2.0"),
                ("MANTA_INPUT_IQ_CALIBRATED_CENTER_HZ", "14000000.0"),
            ],
        )
        .unwrap();
        assert_eq!(
            loaded.input.shared.conditioning.iq,
            manta_dsp::condition::StageMode::Observe
        );
        assert_eq!(
            loaded
                .input
                .shared
                .conditioning
                .iq_calibration
                .unwrap()
                .gain_ratio,
            1.05
        );
        let loaded = load_file(&format!("[[input]]\nname = \"a\"\ntype = \"audio\"\ncenter_freq_hz = 14000000.0\niq_correction = \"apply\"\n{triple}[[input]]\nname = \"b\"\ntype = \"audio\"\ncenter_freq_hz = 14000000.0\niq_correction = \"observe\"\n")).unwrap();
        assert_eq!(
            loaded.inputs[0].input.shared.conditioning.iq,
            manta_dsp::condition::StageMode::Apply
        );
        assert_eq!(
            loaded.inputs[1].input.shared.conditioning.iq,
            manta_dsp::condition::StageMode::Observe
        );
        let invalid = "[[input]]\nname = \"ok\"\ntype = \"audio\"\ncenter_freq_hz = 14000000.0\n[[input]]\nname = \"rx1\"\ntype = \"audio\"\ncenter_freq_hz = 14000000.0\niq_correction = \"on\"\n";
        let err = err_of(invalid);
        assert!(
            err.contains("rx1") && err.contains("iq_correction"),
            "{err}"
        );
    }

    // ---- Phase 3: [input]

    #[test]
    fn untyped_input_with_shared_keys_is_valid() {
        let loaded =
            load_file("[input]\nfreq_correction_ppm = 2.5\ncenter_freq_hz = 7030000.0\n").unwrap();
        assert_eq!(loaded.input.source, None);
        assert_eq!(loaded.input.shared.freq_correction_ppm, Some(2.5));
        assert_eq!(loaded.input.shared.center_freq_hz, Some(7_030_000.0));
    }

    #[test]
    fn out_of_range_freq_correction_ppm_is_rejected_with_the_flag_message() {
        let err = err_of("[input]\nfreq_correction_ppm = 999999\n");
        assert!(
            err.contains("freq_correction_ppm 999999 is outside the supported range [-1000, 1000]"),
            "{err}"
        );
    }

    #[test]
    fn center_freq_hz_capture_rate_and_replay_epoch_use_the_flag_validators() {
        let err = err_of("[input]\ncenter_freq_hz = 0.0\n");
        assert!(
            err.contains("input.center_freq_hz must be a finite, positive number of Hz, got 0"),
            "{err}"
        );
        let err = err_of("[input]\ncapture_rate_hz = 500.0\n");
        assert!(
            err.contains("input.capture_rate_hz must be a finite number of Hz >= 1000, got 500"),
            "{err}"
        );
        let err = err_of("[input]\nreplay_epoch = -1\n");
        assert!(
            err.contains("input.replay_epoch must be Unix seconds between 0 and"),
            "{err}"
        );
    }

    #[test]
    fn source_key_without_type_is_rejected() {
        let err = err_of("[input]\nhost = \"x\"\n");
        assert!(err.contains("input.host needs input.type"), "{err}");
    }

    #[test]
    fn key_for_another_type_is_rejected() {
        let err =
            err_of("[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7e6\ndriver = \"rtlsdr\"\n");
        assert!(
            err.contains("input.driver does not apply to input.type = \"kiwi\""),
            "{err}"
        );
        assert!(
            err.contains("kiwi takes host, port, freq_hz, password"),
            "{err}"
        );
    }

    #[test]
    fn required_keys_per_type() {
        for (body, key, kind) in [
            ("type = \"kiwi\"\nhost = \"h\"\n", "freq_hz", "kiwi"),
            ("type = \"file\"\niq = true\n", "path", "file"),
            (
                "type = \"soapy\"\ndriver = \"d\"\nfreq_hz = 7e6\n",
                "rate_hz",
                "soapy",
            ),
            ("type = \"hpsdr\"\nfreq_hz = 7e6\n", "rate_hz", "hpsdr"),
            ("type = \"hpsdr\"\nrate_hz = 192000.0\n", "freq_hz", "hpsdr"),
        ] {
            let err = err_of(&format!("[input]\n{body}"));
            // MAN-310: kiwi, soapy and hpsdr take freq_hz or bands.
            let key = match key {
                "freq_hz" => "freq_hz or input.bands",
                k => k,
            };
            assert!(
                err.contains(&format!(
                    "input.{key} is required when input.type = \"{kind}\""
                )),
                "{err}"
            );
        }
    }

    #[test]
    fn hpsdr_rate_bounds_apply_on_every_build() {
        let err =
            err_of("[input]\ntype = \"hpsdr\"\nhost = \"h\"\nfreq_hz = 7e6\nrate_hz = 20e6\n");
        assert!(
            err.contains("input.rate_hz must be a finite number of Hz between"),
            "{err}"
        );
    }

    const HPSDR_BODY: &str = "[input]\ntype = \"hpsdr\"\nhost = \"192.0.2.10\"\nfreq_hz = 7030000.0\nrate_hz = 192000.0\n";

    fn hpsdr_protocol_of(source: &Option<SourceFromFile>) -> manta_input::hpsdr::HpsdrProtocol {
        match source {
            Some(SourceFromFile::Hpsdr { protocol, .. }) => *protocol,
            other => panic!("expected an hpsdr input, got {other:?}"),
        }
    }

    #[test]
    fn hpsdr_protocol_key_accepts_auto_1_2_strings_and_integers() {
        use manta_input::hpsdr::HpsdrProtocol;
        for (value, want) in [
            ("\"auto\"", HpsdrProtocol::Auto),
            ("\"1\"", HpsdrProtocol::One),
            ("\"2\"", HpsdrProtocol::Two),
            ("1", HpsdrProtocol::One),
            ("2", HpsdrProtocol::Two),
        ] {
            let body = format!("{HPSDR_BODY}protocol = {value}\n");
            let loaded = load_file(&body).unwrap_or_else(|e| panic!("{value}: {e:#}"));
            assert_eq!(hpsdr_protocol_of(&loaded.input.source), want, "{value}");
        }
    }

    #[test]
    fn hpsdr_protocol_defaults_to_auto() {
        let loaded = load_file(HPSDR_BODY).unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::Hpsdr {
                host: Some("192.0.2.10".into()),
                mac: None,
                port: 1024,
                protocol: manta_input::hpsdr::HpsdrProtocol::Auto,
                freq_hz: 7_030_000.0,
                rate_hz: 192_000.0,
                receivers: None,
                auto_attenuation: false,
            })
        );
    }

    #[test]
    fn protocol_key_is_refused_for_other_input_types() {
        let err =
            err_of("[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7e6\nprotocol = \"2\"\n");
        assert!(
            err.contains("input.protocol does not apply to input.type = \"kiwi\""),
            "{err}"
        );
        let err = err_of("[input]\nprotocol = \"2\"\n");
        assert!(err.contains("input.protocol needs input.type"), "{err}");
    }

    #[test]
    fn manta_input_protocol_env_is_read_verbatim() {
        assert!(STRING_TYPED_ENV_KEYS.contains(&("input", "protocol")));
        let loaded = load_env(
            None,
            &[
                ("MANTA_INPUT_TYPE", "hpsdr"),
                ("MANTA_INPUT_HOST", "192.0.2.10"),
                ("MANTA_INPUT_FREQ_HZ", "7030000"),
                ("MANTA_INPUT_RATE_HZ", "192000"),
                ("MANTA_INPUT_PROTOCOL", "2"),
            ],
        )
        .unwrap();
        assert_eq!(
            hpsdr_protocol_of(&loaded.input.source),
            manta_input::hpsdr::HpsdrProtocol::Two
        );
    }

    fn hpsdr_auto_attenuation_of(source: &Option<SourceFromFile>) -> bool {
        match source {
            Some(SourceFromFile::Hpsdr {
                auto_attenuation, ..
            }) => *auto_attenuation,
            other => panic!("expected an hpsdr input, got {other:?}"),
        }
    }

    #[test]
    fn hpsdr_auto_attenuation_defaults_off_and_reads_true() {
        let loaded = load_file(HPSDR_BODY).unwrap();
        assert!(!hpsdr_auto_attenuation_of(&loaded.input.source));
        let loaded = load_file(&format!("{HPSDR_BODY}auto_attenuation = true\n")).unwrap();
        assert!(hpsdr_auto_attenuation_of(&loaded.input.source));
    }

    #[test]
    fn auto_attenuation_does_not_apply_to_kiwi() {
        let err = err_of(
            "[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7e6\nauto_attenuation = true\n",
        );
        assert!(
            err.ends_with(
                "input.auto_attenuation does not apply to input.type = \"kiwi\" (kiwi takes \
                 host, port, freq_hz, password, bands, tuning_range_hz)"
            ),
            "{err}"
        );
    }

    #[test]
    fn auto_attenuation_needs_protocol_2() {
        for value in ["\"1\"", "1"] {
            let err = err_of(&format!(
                "{HPSDR_BODY}protocol = {value}\nauto_attenuation = true\n"
            ));
            assert!(
                err.ends_with(
                    "input.auto_attenuation needs openHPSDR protocol 2 (protocol = \"2\" or \
                     \"auto\"); manta drives no attenuator over protocol 1"
                ),
                "{value}: {err}"
            );
        }
        for value in ["\"2\"", "\"auto\""] {
            let loaded = load_file(&format!(
                "{HPSDR_BODY}protocol = {value}\nauto_attenuation = true\n"
            ))
            .unwrap_or_else(|e| panic!("{value}: {e:#}"));
            assert!(hpsdr_auto_attenuation_of(&loaded.input.source), "{value}");
        }
        // Off, protocol 1 still loads.
        assert!(load_file(&format!(
            "{HPSDR_BODY}protocol = \"1\"\nauto_attenuation = false\n"
        ))
        .is_ok());
    }

    #[test]
    fn auto_attenuation_is_refused_on_a_shared_radio() {
        let on = "protocol = \"auto\"\nauto_attenuation = true\n";
        let off = "protocol = \"auto\"\n";
        let err = err_of(&(hpsdr_entry("a", "radio", on) + &hpsdr_entry("b", "radio", off)));
        assert!(
            err.ends_with(
                "[[input]] \"a\": auto_attenuation needs a radio with one receiver; several \
                 receivers on one radio speak protocol 1 in manta"
            ),
            "{err}"
        );
        let err = err_of(&(hpsdr_entry("a", "radio", off) + &hpsdr_entry("b", "radio", on)));
        assert!(
            err.ends_with(
                "[[input]] \"b\": auto_attenuation needs a radio with one receiver; several \
                 receivers on one radio speak protocol 1 in manta"
            ),
            "{err}"
        );
        let loaded =
            load_file(&(hpsdr_entry("a", "radio1", on) + &hpsdr_entry("b", "radio2", on))).unwrap();
        assert!(loaded
            .inputs
            .iter()
            .all(|i| hpsdr_auto_attenuation_of(&i.input.source)));
    }

    #[test]
    fn env_sets_hpsdr_auto_attenuation() {
        let loaded = load_env(
            Some(HPSDR_BODY),
            &[("MANTA_INPUT_AUTO_ATTENUATION", "true")],
        )
        .unwrap();
        assert!(hpsdr_auto_attenuation_of(&loaded.input.source));
        let loaded = load_env(
            None,
            &[
                ("MANTA_INPUT_TYPE", "hpsdr"),
                ("MANTA_INPUT_HOST", "192.0.2.10"),
                ("MANTA_INPUT_FREQ_HZ", "7030000"),
                ("MANTA_INPUT_RATE_HZ", "192000"),
                ("MANTA_INPUT_AUTO_ATTENUATION", "true"),
            ],
        )
        .unwrap();
        assert!(hpsdr_auto_attenuation_of(&loaded.input.source));
    }

    #[test]
    fn invalid_protocol_value_names_the_choices() {
        for (value, got) in [
            ("\"3\"", "got \"3\""),
            ("3", "got 3"),
            ("\"two\"", "got \"two\""),
        ] {
            let err = err_of(&format!("{HPSDR_BODY}protocol = {value}\n"));
            assert!(
                err.contains(&format!(
                    "input.protocol must be \"auto\", \"1\" or \"2\", {got}"
                )),
                "{value}: {err}"
            );
        }
    }

    #[test]
    fn nan_freq_hz_is_rejected() {
        let err = err_of("[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = nan\n");
        assert!(
            err.contains("input.freq_hz must be a finite, positive number"),
            "{err}"
        );
    }

    #[test]
    fn port_zero_is_rejected() {
        let err = err_of("[input]\ntype = \"kiwi\"\nhost = \"h\"\nport = 0\nfreq_hz = 7e6\n");
        assert!(
            err.contains("input.port must be between 1 and 65535"),
            "{err}"
        );
    }

    #[test]
    fn unknown_input_type_is_rejected() {
        let err = err_of("[input]\ntype = \"rtl\"\n");
        assert!(err.contains("unknown variant"), "{err}");
        assert!(err.contains("kiwi"), "{err}");
    }

    #[test]
    fn kiwi_defaults_port_and_password() {
        let loaded =
            load_file("[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7030000.0\n").unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::Kiwi {
                host: "h".into(),
                port: 8073,
                freq_hz: 7_030_000.0,
                password: String::new(),
            })
        );
    }

    // ---- MAN-140: type = "ka9q"

    const KA9Q: &str = "[input]\ntype = \"ka9q\"\ngroup = \"239.101.6.1\"\n";

    #[test]
    fn ka9q_input_defaults_port_5004_and_no_ssrc_or_interface() {
        let loaded = load_file(KA9Q).unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::Ka9q {
                group: "239.101.6.1".into(),
                port: 5004,
                ssrc: None,
                interface: None,
            })
        );
        let loaded = load_file(&format!(
            "{KA9Q}port = 5010\nssrc = 14100000\ninterface = \"192.168.1.20\"\n"
        ))
        .unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::Ka9q {
                group: "239.101.6.1".into(),
                port: 5010,
                ssrc: Some(14_100_000),
                interface: Some(Ipv4Addr::new(192, 168, 1, 20)),
            })
        );
    }

    #[test]
    fn ka9q_requires_group() {
        let err = err_of("[input]\ntype = \"ka9q\"\n");
        assert!(
            err.ends_with("[input]: input.group is required when input.type = \"ka9q\""),
            "{err}"
        );
    }

    #[test]
    fn ka9q_group_is_checked_at_load() {
        let group = |g: &str| format!("[input]\ntype = \"ka9q\"\ngroup = \"{g}\"\n");
        let err = err_of(&group("192.168.1.5"));
        assert!(
            err.ends_with(
                "[input]: input.group must be an IPv4 multicast address (224.0.0.0 to \
                 239.255.255.255) or a host name, got 192.168.1.5"
            ),
            "{err}"
        );
        let err = err_of(&group("ff02::1"));
        assert!(
            err.ends_with(
                "[input]: input.group: IPv6 groups are not supported yet; give radiod's IPv4 \
                 data group, got ff02::1"
            ),
            "{err}"
        );
        // A guide placeholder left in place is refused, not resolved.
        let err = err_of(&group("<your-radiod-data-group>"));
        assert!(
            err.contains("[input]: input.group must be an IPv4 multicast address"),
            "{err}"
        );
        for ok in ["239.101.6.1", "cw-20m.local"] {
            let loaded = load_file(&group(ok)).unwrap();
            let Some(SourceFromFile::Ka9q { group, .. }) = loaded.input.source else {
                panic!("expected a ka9q source for {ok}");
            };
            assert_eq!(group, ok);
        }
    }

    #[test]
    fn ka9q_interface_must_be_an_ipv4_address() {
        let err = err_of(&format!("{KA9Q}interface = \"eth0\"\n"));
        assert!(
            err.ends_with("[input]: input.interface must be an IPv4 address, got eth0"),
            "{err}"
        );
        let err = err_of(&format!("{KA9Q}interface = \"::1\"\n"));
        assert!(
            err.ends_with("[input]: input.interface must be an IPv4 address, got ::1"),
            "{err}"
        );
    }

    #[test]
    fn ka9q_ssrc_range_is_u32() {
        let err = err_of(&format!("{KA9Q}ssrc = -1\n"));
        assert!(
            err.ends_with("[input]: input.ssrc must be between 0 and 4294967295, got -1"),
            "{err}"
        );
        let err = err_of(&format!("{KA9Q}ssrc = 4294967296\n"));
        assert!(
            err.ends_with("[input]: input.ssrc must be between 0 and 4294967295, got 4294967296"),
            "{err}"
        );
        for (ssrc, want) in [("0", 0), ("4294967295", u32::MAX)] {
            let loaded = load_file(&format!("{KA9Q}ssrc = {ssrc}\n")).unwrap();
            let Some(SourceFromFile::Ka9q { ssrc, .. }) = loaded.input.source else {
                panic!("expected a ka9q source");
            };
            assert_eq!(ssrc, Some(want));
        }
    }

    #[test]
    fn ka9q_rejects_keys_of_other_types() {
        let err = err_of(&format!("{KA9Q}freq_hz = 14100000.0\n"));
        assert!(
            err.ends_with(
                "[input]: input.freq_hz does not apply to input.type = \"ka9q\" (ka9q takes \
                 group, port, ssrc, interface)"
            ),
            "{err}"
        );
        // And the ka9q keys belong to ka9q only.
        let err = err_of("[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7e6\nssrc = 1\n");
        assert!(
            err.contains("input.ssrc does not apply to input.type = \"kiwi\""),
            "{err}"
        );
    }

    #[test]
    fn keys_without_a_type_name_ka9q_among_the_types() {
        let err = err_of("[input]\ngroup = \"239.101.6.1\"\n");
        assert!(
            err.ends_with(
                "[input]: input.group needs input.type (one of audio, file, kiwi, soapy, hpsdr, \
                 ka9q, sdrconnect, tci, rtl_tcp)"
            ),
            "{err}"
        );
    }

    #[test]
    fn rtl_tcp_keys_load_from_the_environment() {
        // `q` is not a TOML value and `rtl_tcp` must not be probed either:
        // both are taken verbatim.
        let loaded = load_env(
            None,
            &[
                ("MANTA_INPUT_TYPE", "rtl_tcp"),
                ("MANTA_INPUT_HOST", "127.0.0.1"),
                ("MANTA_INPUT_FREQ_HZ", "7030000"),
                ("MANTA_INPUT_RATE_HZ", "1536000"),
                ("MANTA_INPUT_DIRECT_SAMPLING", "q"),
            ],
        )
        .unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::RtlTcp {
                host: "127.0.0.1".into(),
                port: 1234,
                freq_hz: 7_030_000.0,
                rate_hz: 1_536_000,
                gain_db: None,
                direct_sampling: manta_input::rtl_tcp::DirectSampling::Q,
                freq_offset_hz: 0,
            })
        );
        assert!(STRING_TYPED_ENV_KEYS.contains(&("input", "type")));
        assert!(STRING_TYPED_ENV_KEYS.contains(&("input", "direct_sampling")));
    }

    #[test]
    fn ka9q_group_and_interface_env_values_stay_strings() {
        // `127.0.0.1` and `239.101.6.1` are not TOML values, and a group
        // name could look like one; both keys are taken verbatim.
        let loaded = load_env(
            None,
            &[
                ("MANTA_INPUT_TYPE", "ka9q"),
                ("MANTA_INPUT_GROUP", "239.101.6.1"),
                ("MANTA_INPUT_INTERFACE", "127.0.0.1"),
                ("MANTA_INPUT_SSRC", "14100000"),
            ],
        )
        .unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::Ka9q {
                group: "239.101.6.1".into(),
                port: 5004,
                ssrc: Some(14_100_000),
                interface: Some(Ipv4Addr::LOCALHOST),
            })
        );
        assert!(STRING_TYPED_ENV_KEYS.contains(&("input", "group")));
        assert!(STRING_TYPED_ENV_KEYS.contains(&("input", "interface")));
        // A numeric-looking host name stays a string rather than a TOML
        // integer the loader would reject as the wrong type.
        let err = load_env(
            None,
            &[("MANTA_INPUT_TYPE", "ka9q"), ("MANTA_INPUT_GROUP", "1234")],
        )
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_default();
        assert!(!err.contains("invalid type"), "{err}");
    }

    #[test]
    fn file_path_resolves_against_the_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manta.toml");
        std::fs::write(&path, "[input]\ntype = \"file\"\npath = \"v1.wav\"\n").unwrap();
        let loaded = load(Some(&path), Env::Ignore).unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::File {
                path: dir.path().join("v1.wav"),
                iq: false,
                realtime: false,
                looped: false,
                raw: None,
            })
        );
    }

    // ---- Phase 4: the MANTA_* environment tier

    #[test]
    fn env_overrides_a_file_value() {
        let loaded = load_env(
            Some("[input]\nfreq_correction_ppm = 2.5\n"),
            &[("MANTA_INPUT_FREQ_CORRECTION_PPM", "3.0")],
        )
        .unwrap();
        assert_eq!(loaded.input.shared.freq_correction_ppm, Some(3.0));
    }

    /// MAN-314: `MANTA_DETECTOR_RTTY_FILTER=false` overrides the file.
    #[test]
    fn env_rtty_filter_overrides_the_file() {
        let loaded = load_env(
            Some("[detector]\nrtty_filter = true\nrtty_dwell_ms = 30000\n"),
            &[("MANTA_DETECTOR_RTTY_FILTER", "false")],
        )
        .unwrap();
        assert!(!loaded.detector.rtty_filter);
        assert_eq!(loaded.detector.rtty_dwell_hops, 11250);
    }

    #[test]
    fn digital_window_env_overrides_the_file() {
        for (file, env, expected) in [("true", "false", false), ("false", "true", true)] {
            let loaded = load_env(
                Some(&format!("[detector]\ndigital_window_filter = {file}\n")),
                &[("MANTA_DETECTOR_DIGITAL_WINDOW_FILTER", env)],
            )
            .unwrap();
            assert_eq!(
                loaded.detector,
                DetectorConfig {
                    digital_window_filter: expected,
                    ..DetectorConfig::default()
                }
            );
        }
    }

    #[test]
    fn env_non_cw_filter_overrides_the_file() {
        let loaded = load_env(
            Some("[detector]\nnon_cw_filter = true\nunkeyed_close_ms = 20000\n"),
            &[("MANTA_DETECTOR_NON_CW_FILTER", "false")],
        )
        .unwrap();
        assert!(!loaded.detector.non_cw_filter);
        assert_eq!(loaded.detector.unkeyed_close_hops, 7500);
    }

    #[test]
    fn env_unkeyed_close_ms_overrides_the_file() {
        let loaded = load_env(
            Some("[detector]\nunkeyed_close_ms = 20000\n"),
            &[("MANTA_DETECTOR_UNKEYED_CLOSE_MS", "15000")],
        )
        .unwrap();
        assert!(loaded.detector.non_cw_filter);
        assert_eq!(loaded.detector.unkeyed_close_hops, 5625);
    }

    #[test]
    fn env_values_are_typed_by_toml_probe() {
        let loaded = load_env(
            None,
            &[
                ("MANTA_SERVER_STATION_CALLSIGN", "W1AW"),
                ("MANTA_SERVER_TELNET_PORT", "9300"),
                ("MANTA_DETECTOR_ON_SNR_DB", "15"),
                ("MANTA_SPOT_ALLOWLIST", "[\"W1AW\",\"K1ABC\"]"),
                ("MANTA_DECODE_TAU_HI_BOUNDS_MS", "[100,400]"),
            ],
        )
        .unwrap();
        assert_eq!(loaded.server.unwrap().telnet_port, 9300);
        assert_eq!(loaded.detector.on_snr_db, 15.0);
        assert_eq!(
            loaded.spot.allowlist,
            vec!["W1AW".to_string(), "K1ABC".into()]
        );
        assert_eq!(loaded.decode.demod.tau_hi_bounds_ms, (100.0, 400.0));
        let loaded = load_env(
            None,
            &[
                ("MANTA_INPUT_TYPE", "file"),
                ("MANTA_INPUT_PATH", "x.wav"),
                ("MANTA_INPUT_IQ", "true"),
            ],
        )
        .unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::File {
                path: PathBuf::from("x.wav"),
                iq: true,
                realtime: false,
                looped: false,
                raw: None,
            })
        );
    }

    // ---- MAN-269: paced and looping file replay

    #[test]
    fn input_realtime_and_loop_are_file_keys() {
        // Absolute on every OS (a bare "/x.wav" is relative on Windows).
        let wav = std::env::temp_dir().join("x.wav");
        let loaded = load_file(&format!(
            "[input]\ntype = \"file\"\npath = '{}'\nrealtime = true\nloop = true\n",
            wav.display()
        ))
        .unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::File {
                path: wav,
                iq: false,
                realtime: true,
                looped: true,
                raw: None,
            })
        );
        let err = err_of("[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7e6\nloop = true\n");
        assert!(
            err.contains(
                "input.loop does not apply to input.type = \"kiwi\" (kiwi takes host, port, \
                 freq_hz, password, bands, tuning_range_hz)"
            ),
            "{err}"
        );
    }

    #[test]
    fn manta_input_loop_env_sets_the_loop_key() {
        let loaded = load_env(
            None,
            &[
                ("MANTA_INPUT_TYPE", "file"),
                ("MANTA_INPUT_PATH", "x.wav"),
                ("MANTA_INPUT_LOOP", "true"),
            ],
        )
        .unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::File {
                path: PathBuf::from("x.wav"),
                iq: false,
                realtime: false,
                looped: true,
                raw: None,
            })
        );
    }

    /// MAN-309: `iq_format`/`sample_rate_hz` describe a headerless IQ file
    /// together, on an IQ file input only, and the environment's
    /// `MANTA_INPUT_IQ_FORMAT` is a string.
    #[test]
    fn headerless_iq_keys_are_validated_together() {
        let loaded = load_env(
            None,
            &[
                ("MANTA_INPUT_TYPE", "file"),
                ("MANTA_INPUT_PATH", "x.ci16"),
                ("MANTA_INPUT_IQ", "true"),
                ("MANTA_INPUT_IQ_FORMAT", "ci16"),
                ("MANTA_INPUT_SAMPLE_RATE_HZ", "96000"),
            ],
        )
        .unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::File {
                path: PathBuf::from("x.ci16"),
                iq: true,
                realtime: false,
                looped: false,
                raw: Some((manta_input::RawIqFormat::Ci16, 96_000.0)),
            })
        );
        let file = "[input]\ntype = \"file\"\npath = \"x.cf32\"\n";
        for (extra, want) in [
            (
                "iq = true\niq_format = \"cf32\"\n",
                "input.iq_format needs input.sample_rate_hz",
            ),
            (
                "iq = true\nsample_rate_hz = 96000\n",
                "input.sample_rate_hz needs input.iq_format",
            ),
            (
                "iq_format = \"cf32\"\nsample_rate_hz = 96000\n",
                "input.iq_format needs input.iq = true",
            ),
            (
                "iq = true\niq_format = \"cs8\"\nsample_rate_hz = 96000\n",
                "unknown IQ format `cs8`; expected cf32 or ci16",
            ),
            (
                "iq = true\niq_format = \"cf32\"\nsample_rate_hz = 0\n",
                "input.sample_rate_hz must be above 0 and at most 10000000 Hz",
            ),
            (
                "iq = true\niq_format = \"cf32\"\nsample_rate_hz = 2e7\n",
                "input.sample_rate_hz must be above 0 and at most 10000000 Hz",
            ),
        ] {
            let err = err_of(&format!("{file}{extra}"));
            assert!(err.contains(want), "{extra}: {err}");
        }
        let err =
            err_of("[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7e6\niq_format = \"cf32\"\n");
        assert!(
            err.contains("input.iq_format does not apply to input.type = \"kiwi\""),
            "{err}"
        );
    }

    #[test]
    fn metrics_bind_addr_from_the_environment_is_a_string() {
        // "1234" would TOML-probe to an integer and fail serde if the key
        // were not string-typed.
        let loaded = load_env(
            None,
            &[
                ("MANTA_SERVER_STATION_CALLSIGN", "W1AW"),
                ("MANTA_SERVER_METRICS_BIND_ADDR", "1234"),
            ],
        )
        .unwrap();
        assert_eq!(loaded.server.unwrap().metrics_bind_addr, "1234");
    }

    #[test]
    fn string_typed_keys_keep_numeric_looking_values_as_strings() {
        let loaded = load_env(
            None,
            &[
                ("MANTA_INPUT_TYPE", "kiwi"),
                ("MANTA_INPUT_HOST", "1"),
                ("MANTA_INPUT_FREQ_HZ", "7030000"),
                ("MANTA_INPUT_PASSWORD", "12345678"),
            ],
        )
        .unwrap();
        let Some(SourceFromFile::Kiwi { host, password, .. }) = loaded.input.source else {
            panic!("expected a kiwi source");
        };
        assert_eq!((host.as_str(), password.as_str()), ("1", "12345678"));
        for (k, v) in [
            ("MANTA_INPUT_DEVICE", "1"),
            ("MANTA_INPUT_PATH", "1979-05-27"),
        ] {
            let ty = if k.ends_with("DEVICE") {
                "audio"
            } else {
                "file"
            };
            assert!(
                load_env(None, &[("MANTA_INPUT_TYPE", ty), (k, v)]).is_ok(),
                "{k}"
            );
        }
    }

    #[test]
    fn operator_text_env_values_stay_strings() {
        // MAN-86: free-text banner fields; `12345` and `true` are a legal
        // name or QTH, never a TOML integer or boolean.
        let loaded = load_env(
            None,
            &[
                ("MANTA_SERVER_STATION_CALLSIGN", "W1AW"),
                ("MANTA_SERVER_OPERATOR_NAME", "true"),
                ("MANTA_SERVER_OPERATOR_QTH", "12345"),
            ],
        )
        .unwrap();
        let server = loaded
            .server
            .expect("a [server] table from the environment");
        assert_eq!(server.operator_name.as_deref(), Some("true"));
        assert_eq!(server.operator_qth.as_deref(), Some("12345"));
    }

    #[test]
    fn empty_env_value_is_unset() {
        let loaded = load_env(
            Some("[input]\nfreq_correction_ppm = 2.5\n"),
            &[("MANTA_INPUT_FREQ_CORRECTION_PPM", "")],
        )
        .unwrap();
        assert_eq!(loaded.input.shared.freq_correction_ppm, Some(2.5));
    }

    #[test]
    fn env_bands_replace_file_frequency_for_both_single_input_forms() {
        for section in ["[input]", "[[input]]"] {
            let file = format!(
                "{section}\nname = \"receiver\"\ntype = \"kiwi\"\nhost = \"example\"\n\
                 freq_hz = 7040000\nfreq_correction_ppm = 2.5\n"
            );
            let loaded = load_env(Some(&file), &[("MANTA_INPUT_BANDS", "7030")]).unwrap();
            assert_eq!(
                loaded.input.source.as_ref().unwrap().freq_hz(),
                Some(7030000.0)
            );
            assert_eq!(loaded.inputs.len(), 1);
            assert_eq!(loaded.inputs[0].name, "receiver");
            assert_eq!(loaded.input.shared.freq_correction_ppm, Some(2.5));
            let raw = loaded.raw["input"].as_table().unwrap();
            assert_eq!(raw["host"].as_str(), Some("example"));
            assert_eq!(raw["bands"], toml::Value::Integer(7030));
            assert!(!raw.contains_key("freq_hz"));
            assert_eq!(loaded.env_vars, ["MANTA_INPUT_BANDS"]);
        }
    }

    #[test]
    fn env_frequency_replaces_file_bands_and_their_range_for_both_single_input_forms() {
        for section in ["[input]", "[[input]]"] {
            for range in ["", "tuning_range_hz = [3000000, 30000000]\n"] {
                let file = format!(
                    "{section}\nname = \"receiver\"\ntype = \"kiwi\"\nhost = \"example\"\n\
                     bands = \"7030\"\nfreq_correction_ppm = 2.5\n{range}"
                );
                let loaded = load_env(Some(&file), &[("MANTA_INPUT_FREQ_HZ", "7040000")]).unwrap();
                assert_eq!(
                    loaded.input.source.as_ref().unwrap().freq_hz(),
                    Some(7040000.0)
                );
                assert_eq!(loaded.inputs.len(), 1);
                assert_eq!(loaded.inputs[0].name, "receiver");
                assert_eq!(loaded.input.shared.freq_correction_ppm, Some(2.5));
                let raw = loaded.raw["input"].as_table().unwrap();
                assert_eq!(raw["host"].as_str(), Some("example"));
                assert_eq!(raw["freq_hz"], toml::Value::Integer(7040000));
                assert!(!raw.contains_key("bands"));
                assert!(!raw.contains_key("tuning_range_hz"));
                assert_eq!(loaded.env_vars, ["MANTA_INPUT_FREQ_HZ"]);
            }
        }
    }

    #[test]
    fn env_tuning_selectors_still_conflict_with_each_other() {
        for file_selector in ["freq_hz = 7020000", "bands = \"7020\""] {
            let file = format!("[input]\ntype = \"kiwi\"\nhost = \"example\"\n{file_selector}\n");
            let mut env = [
                ("MANTA_INPUT_BANDS", "7030"),
                ("MANTA_INPUT_FREQ_HZ", "7040000"),
            ];
            for _ in 0..2 {
                let err = load_env(Some(&file), &env).unwrap_err().to_string();
                assert!(
                    err.contains("input.bands and input.freq_hz both set"),
                    "{err}"
                );
                assert!(
                    err.contains("environment: MANTA_INPUT_BANDS, MANTA_INPUT_FREQ_HZ"),
                    "{err}"
                );
                env.reverse();
            }
        }
    }

    #[test]
    fn empty_env_tuning_selectors_leave_file_settings_intact() {
        for file_selector in [
            "freq_hz = 7040000\n",
            "bands = \"7030\"\ntuning_range_hz = [3000000, 30000000]\n",
        ] {
            let file = format!("[input]\ntype = \"kiwi\"\nhost = \"example\"\n{file_selector}");
            let loaded = load_env(
                Some(&file),
                &[("MANTA_INPUT_BANDS", ""), ("MANTA_INPUT_FREQ_HZ", "")],
            )
            .unwrap();
            assert_eq!(loaded.raw, load_file(&file).unwrap().raw);
            assert!(loaded.env_vars.is_empty());
        }
    }

    #[test]
    fn invalid_env_tuning_selectors_are_rejected_with_attribution() {
        for (file_selector, name, value, diagnostic) in [
            (
                "freq_hz = 7040000",
                "MANTA_INPUT_BANDS",
                "not-a-band",
                "input.bands",
            ),
            (
                "bands = \"7030\"",
                "MANTA_INPUT_FREQ_HZ",
                "-1",
                "input.freq_hz",
            ),
        ] {
            let file = format!("[input]\ntype = \"kiwi\"\nhost = \"example\"\n{file_selector}\n");
            let err = load_env(Some(&file), &[(name, value)])
                .unwrap_err()
                .to_string();
            assert!(err.contains(diagnostic), "{err}");
            assert!(err.contains(&format!("environment: {name}")), "{err}");
            assert!(!err.contains("both set"), "{err}");
        }
    }

    #[test]
    fn env_frequency_does_not_hide_an_explicit_or_orphan_tuning_range() {
        let file = "[input]\ntype = \"kiwi\"\nhost = \"example\"\n\
                    bands = \"7030\"\ntuning_range_hz = [3000000, 30000000]\n";
        let err = load_env(
            Some(file),
            &[
                ("MANTA_INPUT_FREQ_HZ", "7040000"),
                ("MANTA_INPUT_TUNING_RANGE_HZ", "[3000000, 30000000]"),
            ],
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("input.tuning_range_hz applies only with input.bands"),
            "{err}"
        );
        assert!(
            err.contains("environment: MANTA_INPUT_FREQ_HZ, MANTA_INPUT_TUNING_RANGE_HZ"),
            "{err}"
        );

        let file = file.replace("bands = \"7030\"", "freq_hz = 7020000");
        let err = load_env(Some(&file), &[("MANTA_INPUT_FREQ_HZ", "7040000")])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("input.tuning_range_hz applies only with input.bands"),
            "{err}"
        );
        assert!(err.contains("environment: MANTA_INPUT_FREQ_HZ"), "{err}");
    }

    #[test]
    fn unknown_manta_variable_is_rejected_naming_it() {
        let err = format!(
            "{:#}",
            load_env(None, &[("MANTA_INPUT_HSOT", "h")]).unwrap_err()
        );
        assert!(err.contains("unknown field `hsot`"), "{err}");
        assert!(err.contains("MANTA_INPUT_HSOT"), "{err}");
        let err = format!("{:#}", load_env(None, &[("MANTA_FOO", "1")]).unwrap_err());
        assert!(
            err.contains("unrecognized environment variable MANTA_FOO"),
            "{err}"
        );
    }

    #[test]
    fn manta_git_sha_is_ignored() {
        assert!(load_env(None, &[("MANTA_GIT_SHA", "abc123")]).is_ok());
    }

    #[test]
    fn rbn_uplink_cannot_be_set_from_env() {
        let err = format!(
            "{:#}",
            load_env(None, &[("MANTA_RBN_UPLINK_ENABLED", "true")]).unwrap_err()
        );
        assert!(
            err.contains("[[rbn_uplink]] cannot be set from the environment"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_manta_value_is_rejected_naming_the_variable() {
        use std::os::unix::ffi::OsStringExt;
        let v = vec![(
            OsString::from("MANTA_INPUT_HOST"),
            OsString::from_vec(b"h\xff".to_vec()),
        )];
        let err = load(None, Env::Read(&v)).unwrap_err().to_string();
        assert!(err.contains("MANTA_INPUT_HOST is not valid UTF-8"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_unrelated_variable_is_skipped() {
        use std::os::unix::ffi::OsStringExt;
        let v = vec![
            (
                OsString::from("ZZ_UNRELATED"),
                OsString::from_vec(b"\xff".to_vec()),
            ),
            (OsString::from_vec(b"ZZ_\xff".to_vec()), OsString::from("x")),
        ];
        assert!(load(None, Env::Read(&v)).is_ok());
    }

    #[test]
    fn env_type_that_differs_from_the_file_drops_the_file_input_table() {
        let loaded = load_env(
            Some("[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7e6\nfreq_correction_ppm = 2.5\n"),
            &[("MANTA_INPUT_TYPE", "file"), ("MANTA_INPUT_PATH", "x.wav")],
        )
        .unwrap();
        assert_eq!(
            loaded.input.source,
            Some(SourceFromFile::File {
                path: PathBuf::from("x.wav"),
                iq: false,
                realtime: false,
                looped: false,
                raw: None,
            })
        );
        assert_eq!(loaded.input.shared.freq_correction_ppm, None);
    }

    #[test]
    fn typed_errors_name_the_contributing_env_vars() {
        let err = format!(
            "{:#}",
            load_env(Some(SERVER), &[("MANTA_SERVER_TELNET_PORT", "abc")]).unwrap_err()
        );
        assert!(err.contains("MANTA_SERVER_TELNET_PORT"), "{err}");
    }

    #[test]
    fn env_server_table_without_a_file_starts_servers() {
        let loaded = load_env(None, &[("MANTA_SERVER_STATION_CALLSIGN", "W1AW")]).unwrap();
        assert!(loaded.server.is_some());
        assert_eq!(loaded.origin, "environment");
    }

    #[test]
    fn env_relative_paths_resolve_against_the_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manta.toml");
        std::fs::write(&path, "[spot]\nnotch_path = \"n.txt\"\n").unwrap();
        let v = vars(&[("MANTA_SPOT_BLOCKLIST_PATH", "bad.txt")]);
        let loaded = load(Some(&path), Env::Read(&v)).unwrap();
        assert_eq!(loaded.spot.blocklist_path, Some(PathBuf::from("bad.txt")));
        assert_eq!(loaded.spot.notch_path, Some(dir.path().join("n.txt")));
    }

    #[test]
    fn manta_config_is_the_config_path_fallback() {
        assert_eq!(config_path_from_env(&vars(&[("MANTA_CONFIG", "")])), None);
        assert_eq!(
            config_path_from_env(&vars(&[("MANTA_CONFIG", "/etc/manta.toml")])),
            Some(PathBuf::from("/etc/manta.toml"))
        );
        // MANTA_CONFIG itself is not an overlay key.
        assert!(load_env(None, &[("MANTA_CONFIG", "/etc/manta.toml")]).is_ok());
    }

    #[test]
    fn loaded_carries_the_overlaid_document_and_env_var_names() {
        let loaded = load_env(
            Some("[detector]\non_snr_db = 20.0\n"),
            &[("MANTA_DETECTOR_ON_SNR_DB", "15")],
        )
        .unwrap();
        assert_eq!(
            loaded.raw["detector"]["on_snr_db"],
            toml::Value::Integer(15)
        );
        assert_eq!(
            loaded.env_vars,
            vec!["MANTA_DETECTOR_ON_SNR_DB".to_string()]
        );
        let loaded = load_env(
            None,
            &[
                ("MANTA_CONFIG", "/etc/manta.toml"),
                ("MANTA_GIT_SHA", "abc123"),
            ],
        )
        .unwrap();
        assert!(loaded.env_vars.is_empty(), "{:?}", loaded.env_vars);
        // MAN-736: the input-thread priority switch is not an `input` key.
        let loaded = load_env(None, &[("MANTA_INPUT_PRIORITY", "normal")]).unwrap();
        assert!(loaded.env_vars.is_empty(), "{:?}", loaded.env_vars);
        assert_eq!(
            manta_engine::thread_priority::PRIORITY_ENV,
            "MANTA_INPUT_PRIORITY"
        );
    }

    /// Both the names build.rs reads (`rerun-if-env-changed=`) and the ones
    /// it exports (`rustc-env=`, MAN-83): Cargo puts the latter into the
    /// environment of `cargo run`/`cargo test` children.
    #[test]
    fn every_build_rs_env_name_is_ignored() {
        let build_rs = include_str!("../build.rs");
        let names: Vec<&str> = ["rerun-if-env-changed=", "rustc-env="]
            .into_iter()
            .flat_map(|directive| build_rs.split(directive).skip(1))
            .filter_map(|rest| {
                rest.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .next()
            })
            .filter(|name| name.starts_with(ENV_PREFIX))
            .collect();
        assert!(names.contains(&"MANTA_FEATURES"), "{names:?}");
        assert!(!names.is_empty());
        for name in names {
            assert!(ENV_IGNORED.contains(&name), "{name} must be in ENV_IGNORED");
        }
    }

    // ---- MAN-301: [rbn_compare]

    #[test]
    fn rbn_compare_is_a_known_table() {
        assert!(KNOWN_TABLES.contains(&"rbn_compare"));
        let loaded = load_file(&format!(
            "{SERVER}[rbn_compare]\nenabled = true\nwindow_secs = 240\nspotters = [\"k5tr\"]\n"
        ))
        .unwrap();
        let rc = loaded.rbn_compare.expect("[rbn_compare] reaches Loaded");
        assert!(rc.enabled);
        assert_eq!(rc.window_secs, 240);
        assert_eq!(rc.spotters, vec!["K5TR".to_string()]);
        assert!(loaded.notes.is_empty(), "{:?}", loaded.notes);
        assert!(load_file(SERVER).unwrap().rbn_compare.is_none());
    }

    #[test]
    fn rbn_compare_enabled_without_server_is_rejected() {
        let f = write_cfg("[rbn_compare]\nenabled = true\n");
        let err = format!("{:#}", load(Some(f.path()), Env::Ignore).unwrap_err());
        assert_eq!(
            err,
            format!(
                "{}: [rbn_compare] needs a [server] table (grades are published on the JSON \
                 stream and /metrics, which only the daemon runs)",
                f.path().display()
            )
        );
        // The rbn_uplink refusal still applies alongside.
        let err = err_of("[[rbn_uplink]]\nenabled = false\ntarget_host = \"x\"\ntarget_port = 1\n");
        assert!(
            err.contains("[[rbn_uplink]] needs a [server] table"),
            "{err}"
        );
    }

    #[test]
    fn rbn_compare_disabled_without_server_is_a_note() {
        let loaded = load_file("[rbn_compare]\nenabled = false\n").unwrap();
        assert_eq!(
            loaded.notes,
            vec!["note: [rbn_compare] is off and ignored".to_string()]
        );
        assert!(loaded.server.is_none());
        assert!(loaded.rbn_compare.is_some_and(|rc| !rc.enabled));
        // A bad value in an inert table is still an error.
        let err = err_of("[rbn_compare]\nwindow_secs = 10\n");
        assert!(
            err.ends_with(": [rbn_compare].window_secs must be 30 to 3600, got 10"),
            "{err}"
        );
    }

    /// MAN-541: the new key reads `MANTA_RBN_COMPARE_SKEW_WARN_PPM` through
    /// the generic `[rbn_compare]` overlay.
    #[test]
    fn rbn_compare_skew_warn_ppm_reads_its_environment_variable() {
        let body = format!("{SERVER}[rbn_compare]\nenabled = true\n");
        let loaded = load_env(Some(&body), &[("MANTA_RBN_COMPARE_SKEW_WARN_PPM", "3.5")]).unwrap();
        assert_eq!(loaded.rbn_compare.unwrap().skew_warn_ppm, 3.5);
        assert_eq!(
            loaded.env_vars,
            vec!["MANTA_RBN_COMPARE_SKEW_WARN_PPM".to_string()]
        );
    }

    #[test]
    fn rbn_compare_env_overlay() {
        let body = format!("{SERVER}[rbn_compare]\nenabled = true\nwindow_secs = 120\n");
        let loaded = load_env(Some(&body), &[("MANTA_RBN_COMPARE_WINDOW_SECS", "240")]).unwrap();
        assert_eq!(loaded.rbn_compare.unwrap().window_secs, 240);
        assert_eq!(
            loaded.env_vars,
            vec!["MANTA_RBN_COMPARE_WINDOW_SECS".to_string()]
        );
        let loaded =
            load_env(Some(&body), &[("MANTA_RBN_COMPARE_FEED_HOST", "127.0.0.1")]).unwrap();
        assert_eq!(loaded.rbn_compare.unwrap().feed_host, "127.0.0.1");
        // String-typed: `12345` reaches the callsign check as a string, not
        // an integer type error, and is then refused as a callsign.
        let err = format!(
            "{:#}",
            load_env(
                Some(&body),
                &[("MANTA_RBN_COMPARE_LOGIN_CALLSIGN", "12345")]
            )
            .unwrap_err()
        );
        assert!(
            err.contains("login_callsign \"12345\" is not a plausible callsign"),
            "{err}"
        );
        assert!(err.contains("MANTA_RBN_COMPARE_LOGIN_CALLSIGN"), "{err}");
        let err = format!(
            "{:#}",
            load_env(Some(&body), &[("MANTA_RBN_COMPARE_FOO", "1")]).unwrap_err()
        );
        assert!(err.contains("unknown field `foo`"), "{err}");
        assert!(err.contains("MANTA_RBN_COMPARE_FOO"), "{err}");
        // The environment alone can turn it on, and then needs [server].
        let err = format!(
            "{:#}",
            load_env(None, &[("MANTA_RBN_COMPARE_ENABLED", "true")]).unwrap_err()
        );
        assert!(
            err.starts_with("environment: [rbn_compare] needs a [server] table"),
            "{err}"
        );
    }

    #[test]
    fn rbn_compare_spotters_must_not_be_own_call() {
        let body = "[server]\nstation_callsign = \"W3XYZ-1\"\n[rbn_compare]\nenabled = true\n";
        let f = write_cfg(&format!("{body}spotters = [\"K5TR\", \"w3xyz\"]\n"));
        let err = format!("{:#}", load(Some(f.path()), Env::Ignore).unwrap_err());
        assert_eq!(
            err,
            format!(
                "{}: [rbn_compare].spotters lists W3XYZ, this station's own callsign: its \
                 reports are always excluded, so every spot would grade none",
                f.path().display()
            )
        );
        let err = err_of(&format!("{body}spotters = [\"W3XYZ-1\"]\n"));
        assert!(err.contains("spotters lists W3XYZ-1"), "{err}");
        assert!(load_file(&format!("{body}spotters = [\"K5TR\"]\n")).is_ok());
    }

    #[test]
    fn unknown_table_message_lists_rbn_compare() {
        let err = err_of("[telemetry]\nx = 1\n");
        assert!(
            err.ends_with(
                "-- manta reads [server], [[rbn_uplink]], [rbn_compare], [[skimmer_relay]], \
                 [[wsjtx_relay]], [pskreporter], [[wsjtx_output]], [callsign_lookup], [input], \
                 [[band_set]], [recording], [spot], [detector], [decode], [ensemble]"
            ),
            "{err}"
        );
        let err = err_of("[rbn_compar]\nenabled = true\n");
        assert!(err.contains("did you mean [rbn_compare]?"), "{err}");
    }

    // ---- MAN-729: [ensemble] ----

    const ENSEMBLE: &str = "[ensemble]\nagree = 2\nfreq_hz = 150.0\nwindow_s = 120\n\
        [[ensemble.member]]\nname = \"v10dw\"\nprofile = \"v10dw.toml\"\n\
        [[ensemble.member]]\nname = \"v11dw\"\nprofile = \"/etc/manta/v11dw.toml\"\n";

    #[test]
    fn ensemble_table_loads_and_resolves_profiles_beside_the_file() {
        // A profile path resolves against the config directory unless it is
        // absolute, and `/etc/...` is not absolute on Windows.
        let absolute = if cfg!(windows) {
            "C:/etc/manta/v11dw.toml"
        } else {
            "/etc/manta/v11dw.toml"
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.toml");
        std::fs::write(&path, ENSEMBLE.replace("/etc/manta/v11dw.toml", absolute)).unwrap();
        let loaded = load(Some(&path), Env::Ignore).unwrap();
        assert_eq!(
            loaded.ensemble,
            Some(EnsembleFile {
                agree: 2,
                freq_hz: 150.0,
                window_s: 120,
                members: vec![
                    EnsembleMemberFile {
                        name: "v10dw".into(),
                        profile: dir.path().join("v10dw.toml"),
                    },
                    EnsembleMemberFile {
                        name: "v11dw".into(),
                        profile: PathBuf::from(absolute),
                    },
                ],
            })
        );
        assert_eq!(load_file("").unwrap().ensemble, None);
    }

    #[test]
    fn ensemble_inline_member_array_loads_like_the_table_form() {
        let inline = "[ensemble]\nmember = [{ name = \"v10dw\", profile = \"v10dw.toml\" }, \
                      { name = \"v11dw\", profile = \"/etc/manta/v11dw.toml\" }]\n";
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.toml"), dir.path().join("b.toml"));
        std::fs::write(&a, ENSEMBLE).unwrap();
        std::fs::write(&b, inline).unwrap();
        let a = load(Some(&a), Env::Ignore).unwrap().ensemble;
        let b = load(Some(&b), Env::Ignore).unwrap().ensemble;
        assert!(a.is_some());
        assert_eq!(a, b, "defaults agree = 2, freq_hz = 150, window_s = 120");
    }

    fn ensemble_err(body: &str) -> String {
        let f = write_cfg(body);
        let err = format!("{:#}", load(Some(f.path()), Env::Ignore).unwrap_err());
        let origin = f.path().display().to_string();
        err.strip_prefix(&format!("{origin}: "))
            .unwrap_or_else(|| panic!("{err} does not start with the file name"))
            .to_string()
    }

    fn members(names: &[&str]) -> String {
        names
            .iter()
            .map(|n| format!("[[ensemble.member]]\nname = \"{n}\"\nprofile = \"p.toml\"\n"))
            .collect()
    }

    #[test]
    fn ensemble_refuses_without_members() {
        assert_eq!(
            ensemble_err("[ensemble]\nagree = 1\n"),
            "[ensemble] needs at least one [[ensemble.member]]"
        );
    }

    #[test]
    fn ensemble_refuses_more_than_seven_members() {
        let names: Vec<String> = (0..9).map(|i| format!("m{i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(
            ensemble_err(&format!("[ensemble]\n{}", members(&names))),
            "[ensemble] allows at most 7 members besides the main config (found 9)"
        );
        let seven: Vec<&str> = names[..7].to_vec();
        assert!(load_file(&format!("[ensemble]\n{}", members(&seven))).is_ok());
    }

    #[test]
    fn ensemble_refuses_a_bad_member_name() {
        assert_eq!(
            ensemble_err(&format!("[ensemble]\n{}", members(&["v10 dw"]))),
            "[[ensemble.member]] name \"v10 dw\" must be 1 to 32 letters, digits, '-' or '_'"
        );
        let long = "a".repeat(33);
        assert!(ensemble_err(&format!("[ensemble]\n{}", members(&[&long])))
            .contains("must be 1 to 32 letters"));
    }

    #[test]
    fn ensemble_refuses_the_reserved_name_primary() {
        assert_eq!(
            ensemble_err(&format!("[ensemble]\n{}", members(&["primary"]))),
            "[[ensemble.member]] name \"primary\" is reserved for the main config's own settings"
        );
    }

    #[test]
    fn ensemble_refuses_the_reserved_name_ensemble() {
        assert_eq!(
            ensemble_err(&format!("[ensemble]\n{}", members(&["ensemble"]))),
            "[[ensemble.member]] name \"ensemble\" is reserved for the agreed output that scripts/ensemble.py gate scores"
        );
    }

    #[test]
    fn ensemble_refuses_a_duplicate_name() {
        assert_eq!(
            ensemble_err(&format!("[ensemble]\n{}", members(&["v10dw", "v10dw"]))),
            "[[ensemble.member]] name \"v10dw\" is used twice"
        );
    }

    #[test]
    fn ensemble_refuses_agree_above_the_member_count() {
        assert_eq!(
            ensemble_err(&format!(
                "[ensemble]\nagree = 4\n{}",
                members(&["v10dw", "v11dw"])
            )),
            "[ensemble] agree = 4 must be between 1 and 3 (the main config plus 2 members)"
        );
        assert_eq!(
            ensemble_err(&format!("[ensemble]\nagree = 0\n{}", members(&["v10dw"]))),
            "[ensemble] agree = 0 must be between 1 and 2 (the main config plus 1 member)"
        );
    }

    #[test]
    fn ensemble_refuses_a_bad_freq_hz() {
        for v in ["0.0", "-1.0", "nan", "inf"] {
            assert_eq!(
                ensemble_err(&format!(
                    "[ensemble]\nfreq_hz = {v}\n{}",
                    members(&["v10dw"])
                )),
                "[ensemble] freq_hz must be a finite number above 0",
                "{v}"
            );
        }
    }

    #[test]
    fn ensemble_refuses_window_s_zero() {
        assert_eq!(
            ensemble_err(&format!(
                "[ensemble]\nwindow_s = 0\n{}",
                members(&["v10dw"])
            )),
            "[ensemble] window_s must be at least 1"
        );
    }

    #[test]
    fn ensemble_refuses_an_unknown_key() {
        assert_eq!(
            ensemble_err(&format!("[ensemble]\nagreee = 2\n{}", members(&["v10dw"]))).trim_end(),
            "[ensemble]: unknown field `agreee`, expected one of `agree`, `freq_hz`, \
             `window_s`, `member`"
        );
    }

    // ---- MAN-318: [callsign_lookup] ----

    const LOOKUP_ON: &str = "[callsign_lookup]\nenabled = true\nqrz_username = \"N1TEST\"\n\
                             qrz_password = \"p&ss;w=rd\"\n";

    #[test]
    fn callsign_lookup_absent_is_none() {
        assert!(load_env(Some(SERVER), &[])
            .unwrap()
            .callsign_lookup
            .is_none());
    }

    #[test]
    fn callsign_lookup_present_but_disabled_is_some() {
        let loaded = load_env(Some("[callsign_lookup]\n"), &[]).unwrap();
        assert_eq!(
            loaded.callsign_lookup,
            Some(CallsignLookupConfig::default())
        );
        assert_eq!(
            loaded.callsign_lookup.unwrap().qrz_url,
            "https://xmldata.qrz.com/xml/current/"
        );
        let on = load_env(Some(LOOKUP_ON), &[])
            .unwrap()
            .callsign_lookup
            .unwrap();
        assert!(on.enabled);
        assert_eq!(on.qrz_username, "N1TEST");
        assert_eq!(on.qrz_password, "p&ss;w=rd");
        assert!(
            !format!("{on:?}").contains("p&ss"),
            "Debug hides the password"
        );
    }

    /// MAN-538: no `{:?}`/`{:#?}` of a parsed Kiwi source, or of anything
    /// that holds one, carries the password.
    #[test]
    fn debug_of_a_kiwi_source_redacts_the_password() {
        const SECRET: &str = "hunter2-secret";
        let single = load_file(
            "[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7030000\n\
             password = \"hunter2-secret\"\n",
        )
        .unwrap();
        let multi = load_file(
            "[[input]]\nname = \"a\"\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7030000\n\
             password = \"hunter2-secret\"\n\n\
             [[input]]\nname = \"b\"\ntype = \"kiwi\"\nhost = \"k\"\nfreq_hz = 14030000\n",
        )
        .unwrap();
        let from_env = load_env(
            Some("[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7030000\n"),
            &[("MANTA_INPUT_PASSWORD", SECRET)],
        )
        .unwrap();
        for (label, loaded) in [("single", &single), ("multi", &multi), ("env", &from_env)] {
            let mut renderings = vec![
                format!("{:?}", loaded.input.source),
                format!("{:#?}", loaded.input.source),
                format!("{:?}", loaded.input),
                format!("{:#?}", loaded.input),
                format!("{loaded:?}"),
                format!("{loaded:#?}"),
            ];
            for named in &loaded.inputs {
                renderings.push(format!("{named:?}"));
                renderings.push(format!("{named:#?}"));
            }
            for r in &renderings {
                assert!(!r.contains(SECRET), "{label}: {r}");
            }
            for r in [
                format!("{:?}", loaded.input.source),
                format!("{:?}", loaded.input),
                format!("{:?}", loaded.inputs[0]),
                format!("{loaded:?}"),
            ] {
                assert!(r.contains("password: <redacted>"), "{label}: {r}");
            }
        }
        // The parsed value itself is untouched.
        let Some(SourceFromFile::Kiwi { password, .. }) = &single.input.source else {
            panic!("expected a kiwi source");
        };
        assert_eq!(password, SECRET);
        assert_eq!(
            format!("{:?}", single.input.source),
            r#"Some(Kiwi { host: "h", port: 8073, freq_hz: 7030000.0, password: <redacted> })"#
        );
    }

    /// MAN-538: `Loaded.raw` would print every secret in the file, the QRZ
    /// password `CallsignLookupConfig` already redacts included.
    #[test]
    fn debug_of_loaded_hides_every_secret_in_raw() {
        let loaded = load_file(&format!(
            "[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7030000\n\
             password = \"hunter2-secret\"\n\n{LOOKUP_ON}"
        ))
        .unwrap();
        assert_eq!(
            loaded.raw["callsign_lookup"]["qrz_password"].as_str(),
            Some("p&ss;w=rd")
        );
        for debug in [format!("{loaded:?}"), format!("{loaded:#?}")] {
            assert!(!debug.contains("hunter2-secret"), "{debug}");
            assert!(!debug.contains("p&ss"), "{debug}");
        }
        assert!(format!("{loaded:?}").contains("raw: <redacted>"));
        // MAN-774: the labels are listed; the values stay out.
        assert!(format!("{loaded:?}")
            .contains(r#"file_secrets: ["[input] password", "[callsign_lookup] qrz_password"]"#));
    }

    const KIWI_PW: &str =
        "[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7030000\npassword = \"s3cret\"\n";
    const KIWI_NO_PW: &str = "[input]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7030000\n";

    /// MAN-774: each secret key the file sets is recorded once, by label.
    #[test]
    fn file_secrets_name_each_password_the_file_sets() {
        let secrets = |body: &str| load_file(body).unwrap().file_secrets;
        assert_eq!(secrets(KIWI_PW), ["[input] password"]);
        assert_eq!(
            secrets("[callsign_lookup]\nqrz_password = \"hunter2\"\n"),
            ["[callsign_lookup] qrz_password"]
        );
        assert_eq!(
            secrets(&format!("{KIWI_PW}{LOOKUP_ON}")),
            ["[input] password", "[callsign_lookup] qrz_password"]
        );
        assert_eq!(
            secrets(
                "[[input]]\ntype = \"kiwi\"\nhost = \"h\"\nfreq_hz = 7030000\n\
                 password = \"s3cret\"\n"
            ),
            ["[[input]] password"]
        );
        let two = "[[input]]\nname='rx1'\ntype='kiwi'\nhost='h'\nfreq_hz=14025000.0\n\
                   [[input]]\nname='rx2'\ntype='kiwi'\nhost='h2'\nfreq_hz=7025000.0\n\
                   password='s3cret'\n";
        assert_eq!(secrets(two), ["[[input]] password"]);
        assert!(secrets(&format!("{KIWI_NO_PW}password = \"\"\n")).is_empty());
        assert!(secrets("[callsign_lookup]\nqrz_password = \"\"\n").is_empty());
        assert!(secrets("[server]\nstation_callsign = \"W3XYZ\"\n").is_empty());
    }

    /// MAN-774: a password only in the environment does not count; a file
    /// password the environment overrides, or drops with `[input]`, does.
    #[test]
    fn file_secrets_ignore_the_environment_overlay() {
        let secrets =
            |body: &str, pairs: &[(&str, &str)]| load_env(Some(body), pairs).unwrap().file_secrets;
        assert!(secrets(KIWI_NO_PW, &[("MANTA_INPUT_PASSWORD", "envpw")]).is_empty());
        assert!(secrets(
            "[callsign_lookup]\nenabled = true\nqrz_username = \"N1TEST\"\n",
            &[("MANTA_CALLSIGN_LOOKUP_QRZ_PASSWORD", "envpw")]
        )
        .is_empty());
        assert_eq!(
            secrets(KIWI_PW, &[("MANTA_INPUT_PASSWORD", "envpw")]),
            ["[input] password"]
        );
        assert_eq!(
            secrets(
                KIWI_PW,
                &[("MANTA_INPUT_TYPE", "file"), ("MANTA_INPUT_PATH", "x.wav")]
            ),
            ["[input] password"]
        );
    }

    /// MAN-774: only the other-read bit matters; group bits never do.
    #[test]
    fn readable_secrets_text_needs_the_other_read_bit() {
        let one = ["[input] password"];
        let path = Path::new("manta.toml");
        for mode in [0o600, 0o640, 0o660, 0o400, 0o100_640] {
            assert_eq!(readable_secrets_text(&one, path, mode), None, "{mode:o}");
        }
        for mode in [0o644, 0o604, 0o664, 0o777, 0o100_644] {
            assert!(
                readable_secrets_text(&one, path, mode).is_some(),
                "{mode:o}"
            );
        }
        assert_eq!(readable_secrets_text(&[], path, 0o644), None);
    }

    /// MAN-774: the exact text: the path, the labels, a quoted `chmod`.
    #[test]
    fn readable_secrets_text_names_the_file_and_keys() {
        assert_eq!(
            readable_secrets_text(
                &["[callsign_lookup] qrz_password"],
                Path::new("manta.toml"),
                0o644
            )
            .unwrap(),
            "manta.toml holds a password ([callsign_lookup] qrz_password) that other users \
             on this machine can read -- run chmod 600 manta.toml"
        );
        let both = readable_secrets_text(
            &["[input] password", "[callsign_lookup] qrz_password"],
            Path::new("manta.toml"),
            0o644,
        )
        .unwrap();
        assert!(
            both.contains("holds passwords ([input] password, [callsign_lookup] qrz_password)"),
            "{both}"
        );
        let spaced =
            readable_secrets_text(&["[input] password"], Path::new("my dir/manta.toml"), 0o644)
                .unwrap();
        assert!(spaced.starts_with("my dir/manta.toml holds"), "{spaced}");
        assert!(
            spaced.ends_with("chmod 600 'my dir/manta.toml'"),
            "{spaced}"
        );
        let quoted =
            readable_secrets_text(&["[input] password"], Path::new("it's.toml"), 0o644).unwrap();
        assert!(quoted.ends_with(r"chmod 600 'it'\''s.toml'"), "{quoted}");
    }

    /// MAN-774: the wrapper reads the real mode and follows a symlink.
    #[cfg(unix)]
    #[test]
    fn readable_secrets_reads_the_mode_and_follows_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("manta.toml");
        std::fs::write(&file, KIWI_PW).unwrap();
        let chmod =
            |mode| std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        chmod(0o644);
        let loaded = load(Some(&file), Env::Ignore).unwrap();
        let text = readable_secrets(&loaded, &file).unwrap();
        assert!(text.contains("([input] password)"), "{text}");
        assert!(!text.contains("s3cret"), "{text}");
        chmod(0o600);
        assert_eq!(readable_secrets(&loaded, &file), None);
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert_eq!(readable_secrets(&loaded, &link), None);
        assert_eq!(
            readable_secrets(&loaded, &dir.path().join("missing.toml")),
            None
        );
    }

    /// MAN-538: the hand-written `Debug` prints every other source exactly
    /// as `#[derive(Debug)]` did (strings recorded from the derive).
    #[test]
    fn debug_of_other_sources_matches_the_derive() {
        let soapy = SourceFromFile::Soapy {
            driver: "rtlsdr".into(),
            freq_hz: 7_030_000.0,
            rate_hz: 192_000.0,
            gain_db: Some(30.5),
        };
        assert_eq!(
            format!("{soapy:?}"),
            r#"Soapy { driver: "rtlsdr", freq_hz: 7030000.0, rate_hz: 192000.0, gain_db: Some(30.5) }"#
        );
        let ka9q = SourceFromFile::Ka9q {
            group: "239.101.6.1".into(),
            port: 5010,
            ssrc: Some(14_100_000),
            interface: Some(Ipv4Addr::new(192, 168, 1, 20)),
        };
        assert_eq!(
            format!("{ka9q:?}"),
            "Ka9q { group: \"239.101.6.1\", port: 5010, ssrc: Some(14100000), \
             interface: Some(192.168.1.20) }"
        );
    }

    #[test]
    fn enabled_lookup_needs_a_username_and_password() {
        let err = err_of("[callsign_lookup]\nenabled = true\nqrz_username = \"N1TEST\"\n");
        assert!(
            err.contains(
                "[callsign_lookup] is enabled but qrz_password is empty -- set your QRZ.com \
                 user name and password (or MANTA_CALLSIGN_LOOKUP_QRZ_USERNAME / \
                 MANTA_CALLSIGN_LOOKUP_QRZ_PASSWORD)"
            ),
            "{err}"
        );
        let err = err_of("[callsign_lookup]\nenabled = true\nqrz_password = \"x\"\n");
        assert!(err.contains("but qrz_username is empty"), "{err}");
        // Disabled, empty credentials are fine.
        assert!(load_env(Some("[callsign_lookup]\nenabled = false\n"), &[]).is_ok());
    }

    #[test]
    fn qrz_url_must_be_https_or_loopback_http() {
        for ok in [
            "https://xmldata.qrz.com/xml/current/",
            "http://127.0.0.1:9/x/",
            "http://[::1]:9/",
            "http://localhost:9/",
        ] {
            let body = format!("{LOOKUP_ON}qrz_url = \"{ok}\"\n");
            assert!(load_env(Some(&body), &[]).is_ok(), "{ok}");
        }
        for bad in [
            "http://xmldata.qrz.com/xml/current/",
            "ftp://xmldata.qrz.com/",
            "http://127.0.0.1@evil.example/",
            "http://localhost.evil.example/",
        ] {
            let body = format!("{LOOKUP_ON}qrz_url = \"{bad}\"\n");
            let err = err_of(&body);
            assert!(
                err.contains(&format!(
                    "[callsign_lookup].qrz_url must be an https:// URL (http:// only to a \
                     loopback address such as 127.0.0.1), got \"{bad}\""
                )),
                "{err}"
            );
        }
    }

    #[test]
    fn the_environment_sets_the_qrz_password_verbatim() {
        let loaded = load_env(
            Some("[callsign_lookup]\nenabled = true\nqrz_username = \"N1TEST\"\n"),
            &[("MANTA_CALLSIGN_LOOKUP_QRZ_PASSWORD", "12345678")],
        )
        .unwrap();
        assert_eq!(loaded.callsign_lookup.unwrap().qrz_password, "12345678");
        assert_eq!(
            loaded.env_vars,
            vec!["MANTA_CALLSIGN_LOOKUP_QRZ_PASSWORD".to_string()]
        );
    }

    #[test]
    fn an_unknown_callsign_lookup_key_is_refused() {
        let err = err_of("[callsign_lookup]\nservice = \"hamqth\"\n");
        assert!(err.contains("[callsign_lookup]"), "{err}");
        assert!(err.contains("unknown field `service`"), "{err}");
    }

    #[test]
    fn unknown_table_message_lists_callsign_lookup() {
        let err = err_of("[callsign_lookups]\nenabled = true\n");
        assert!(err.contains("did you mean [callsign_lookup]?"), "{err}");
    }

    #[test]
    fn env_overrides_server_history_minutes() {
        let loaded = load_env(
            Some("[server]\nstation_callsign = \"W1AW\"\nhistory_minutes = 30\n"),
            &[("MANTA_SERVER_HISTORY_MINUTES", "45")],
        )
        .unwrap();
        assert_eq!(loaded.server.unwrap().history_minutes, Some(45));
    }
}
