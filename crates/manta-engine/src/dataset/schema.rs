//! MAN-674: the serde shapes `manta dataset export` writes: the manifest's
//! header, clip and summary lines (JSON Lines, `manta-dataset.v1`). Every
//! key is always written, `null` where it does not apply: no
//! `skip_serializing_if`. `split.json` is [`super::split::SplitState`].
//! docs/CLI-JSON.md documents each key.

use super::split::{Side, SplitStatus};
use super::Rules;
use serde::{Deserialize, Serialize};

/// The manifest schema name, in its header line.
pub const MANIFEST_SCHEMA: &str = "manta-dataset.v1";

/// The manifest's first line: the recording, its inputs and the rules.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestHeader {
    /// Always `header`.
    #[serde(rename = "type")]
    pub kind: String,
    pub schema: String,
    pub recording_id: String,
    pub recording: String,
    pub recording_meta_sha256: String,
    pub payload_bytes: u64,
    pub start_utc: String,
    pub duration_s: f64,
    pub gaps: u64,
    pub missing_s: f64,
    pub sample_rate_hz: f64,
    pub center_freq_hz: f64,
    pub passband_hz: [f64; 2],
    pub usable_hz: [f64; 2],
    pub rbn_file: String,
    pub rbn_sha256: String,
    pub excluded_spotters: Vec<String>,
    pub test_days: Vec<String>,
    pub config_sha256: Option<String>,
    pub build: String,
    pub engine: String,
    pub freq_correction_ppm: f64,
    pub rules: Rules,
}

/// One clip line, positive or negative. The fields a negative clip has no
/// value for are `null`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipLine {
    /// Always `clip`.
    #[serde(rename = "type")]
    pub kind_tag: String,
    pub clip_id: String,
    /// `positive` or `negative`.
    pub kind: String,
    pub day: String,
    pub start_utc: String,
    pub end_utc: String,
    pub freq_hz: f64,
    /// `decoded`, `misread`, `missed` or `quiet`.
    pub label: String,
    pub call: Option<String>,
    pub rbn_wpm: Option<f64>,
    pub rbn_snr_db: Option<f64>,
    pub spotters: Option<usize>,
    pub reports: Option<usize>,
    pub first_report_utc: Option<String>,
    pub last_report_utc: Option<String>,
    pub edits: Option<usize>,
    pub call_len: Option<usize>,
    pub track_found: String,
    pub decoder: bool,
    pub lost_at: Option<String>,
    pub manta_text: Option<String>,
    pub track_freq_hz: Option<f64>,
    pub track_snr_db: Option<f64>,
    pub nearest_activity_hz: Option<f64>,
    pub source_start_sample: u64,
    pub source_end_sample: u64,
    pub iq: String,
    pub wav: String,
    pub clip_samples: usize,
    pub wav_gain: f64,
}

/// How each RBN row was counted, in the order the rows are classified.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportCounts {
    pub used: usize,
    pub not_cw: usize,
    pub excluded: usize,
    pub outside_recording: usize,
    pub bad_call: usize,
    pub off_frequency: usize,
    pub spotters: usize,
}

/// How each transmission was used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransmissionCounts {
    pub total: usize,
    pub clipped: usize,
    pub outside_passband: usize,
    pub not_in_recording: usize,
    pub cut_short: usize,
    pub across_midnight: usize,
}

/// Positive clips per label.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelCounts {
    pub decoded: usize,
    pub misread: usize,
    pub missed: usize,
}

/// One day of this recording and its side after the export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DaySide {
    pub day: String,
    pub side: Option<Side>,
}

/// The split after the export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitSummary {
    pub status: SplitStatus,
    pub days: usize,
    pub train: usize,
    pub test: usize,
    pub this_recording: Vec<DaySide>,
}

/// The manifest's last line, and `--json`'s stdout.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    /// Always `summary`.
    #[serde(rename = "type")]
    pub kind: String,
    pub recording_id: String,
    pub reports: ReportCounts,
    pub transmissions: TransmissionCounts,
    pub labels: LabelCounts,
    pub negatives: usize,
    pub clips: usize,
    pub days: Vec<String>,
    pub manifest: String,
    pub split: SplitSummary,
}
