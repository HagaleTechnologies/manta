//! MAN-674: the rules behind `manta dataset export`, which turns one station
//! recording and the RBN reports for its time into labelled clips for a
//! learned reader, and assigns whole UTC days to train or test.
//!
//! - [`timeline`]: maps UTC instants to stored samples across the
//!   recording's gaps.
//! - [`transmissions`]: groups one call's RBN reports into transmissions
//!   that agree within 50 Hz, and places each one's clip window.
//! - [`label`]: labels a clip `decoded`, `misread` or `missed` from the
//!   weak-signal report's evidence.
//! - [`negatives`]: picks quiet passband cells for negative clips.
//! - [`split`]: the day-based train/test split.
//! - [`clip`]: cuts the clips as 1500 Hz IQ and 3000 Hz audio.
//! - [`schema`]: the manifest lines' JSON shapes.
//!
//! Every function here is deterministic: no wall clock, no random number
//! generator, sorted iteration. See
//! docs/DECISIONS/2026-12-29-man674-learned-reader-clip-set.md.

pub mod clip;
pub mod label;
pub mod negatives;
pub mod schema;
pub mod split;
pub mod timeline;
pub mod transmissions;

pub use clip::{cut_clips, ClipCut, ClipOut};
pub use label::{label_clip, ClipLabel, LabelClass};
pub use negatives::{quiet_cells, QuietCell};
pub use split::{
    assign_split, assign_split_with, check_test_days, split_hash, DayEntry, Side, SplitState,
    SplitStatus, Why, SPLIT_RULE, SPLIT_SCHEMA,
};
pub use timeline::{Stretch, Timeline};
pub use transmissions::{build_transmissions, place_window, RbnReport, Skip, Transmission, Window};

/// Every constant the export's rules use, recorded in the manifest
/// header's `rules` object so a dataset states the rules it was cut under.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Rules {
    /// A manta track matches a clip within this distance of its frequency.
    pub track_tol_hz: f64,
    /// A report is kept within this distance of its transmission's median.
    pub agree_hz: f64,
    /// One call's reports join a transmission within this distance of its
    /// running median frequency.
    pub cluster_hz: f64,
    /// ... and within this many seconds of its previous report.
    pub transmission_gap_s: i64,
    /// A window opens this long before the first report.
    pub lead_s: i64,
    /// A window closes this long after the last report ...
    pub tail_s: i64,
    /// ... but at most this long after it opens.
    pub max_s: i64,
    /// The first report ± this much (plus `margin_s`) must lie inside one
    /// gap-free stretch.
    pub core_s: i64,
    /// Windows stay this far inside their stretch.
    pub margin_s: i64,
    /// The usable band is the trusted (or RF) band less this fraction of
    /// its width at each end.
    pub edge_fraction: f64,
    /// Minimum half-width for decimation, and passband of a quiet clip.
    pub clip_half_width_hz: f64,
    /// The IQ clip's sample rate.
    pub clip_rate_hz: f64,
    /// The audio clip's sample rate.
    pub wav_rate_hz: f64,
    /// The clip frequency's tone in the audio clip.
    pub wav_tone_hz: f64,
    /// A clip is `misread` with at most this many edits.
    pub misread_edits: usize,
    /// A negative clip's length.
    pub negative_s: i64,
    /// Negative cells sit on this grid of offsets from the centre.
    pub negative_grid_hz: f64,
    /// ... at least this far from the centre.
    pub negative_min_offset_hz: f64,
    /// No track or rise within this distance of a negative cell ...
    pub negative_guard_hz: f64,
    /// ... during its window widened by this much either side.
    pub negative_guard_s: i64,
    /// No RBN row within this distance of a negative cell ...
    pub negative_report_hz: f64,
    /// ... and this many seconds of its window.
    pub negative_report_s: i64,
    /// Negative clips per positive clip.
    pub negatives_per_positive: usize,
    /// RBN rows count as inside the recording within this many seconds of
    /// its span ...
    pub range_pad_s: i64,
    /// ... and this distance of its RF passband.
    pub range_pad_hz: f64,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            track_tol_hz: 50.0,
            agree_hz: 50.0,
            cluster_hz: 500.0,
            transmission_gap_s: 900,
            lead_s: 20,
            tail_s: 20,
            max_s: 60,
            core_s: 20,
            margin_s: 1,
            edge_fraction: 0.05,
            clip_half_width_hz: 400.0,
            clip_rate_hz: 1500.0,
            wav_rate_hz: 3000.0,
            wav_tone_hz: 750.0,
            misread_edits: 2,
            negative_s: 30,
            negative_grid_hz: 1000.0,
            negative_min_offset_hz: 1000.0,
            negative_guard_hz: clip::QUIET_STOP_HZ,
            negative_guard_s: 10,
            negative_report_hz: 1000.0,
            negative_report_s: 300,
            negatives_per_positive: 1,
            range_pad_s: 900,
            range_pad_hz: 1000.0,
        }
    }
}

/// A stable 64-bit hash of `key`: FNV-1a 64 over its UTF-8 bytes, then the
/// splitmix64 finalizer, all wrapping. Plain FNV-1a gives consecutive dates
/// consecutive residues, so a modulus would pick every fifth day; the
/// finalizer mixes them. Fixed forever: the split and the negative
/// selection depend on its values.
pub fn stable_hash(key: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let mut z = h;
    z ^= z >> 30;
    z = z.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z ^= z >> 27;
    z = z.wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    z
}

/// Unix seconds of 00:00 UTC on the day holding `unix_s`.
pub fn day_start(unix_s: i64) -> i64 {
    unix_s.div_euclid(86_400) * 86_400
}

/// The UTC day holding `unix_s`, as `YYYY-MM-DD`.
pub fn utc_day(unix_s: i64) -> String {
    let (y, m, d) = civil_from_days(unix_s.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to
/// `(year, month, day)` in the proleptic Gregorian calendar.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_days_follow_the_calendar() {
        assert_eq!(utc_day(1_797_512_400), "2026-12-17");
        assert_eq!(utc_day(1_797_465_599), "2026-12-16");
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(951_782_400), "2000-02-29");
        assert_eq!(day_start(1_797_512_400), 1_797_465_600);
    }
}
