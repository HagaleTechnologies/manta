//! MAN-674: a recording's clock. Maps UTC instants to stored samples
//! across the recording's gaps, on the same clock the weak-signal report's
//! pass keeps: `listen_with_observers` advances its sample counter by every
//! gap's missing samples, a break's and a splice's alike, so recording time
//! is a stored sample's index plus every gap's missing samples before it.
//! Times are integer nanoseconds, so a header start with a non-zero
//! nanosecond part is kept exactly.

use anyhow::{Context, Result};
use manta_input::recording_format::MetadataRecord;
use std::io::BufRead;
use std::path::Path;

const NS_PER_S: i128 = 1_000_000_000;

/// One gap-free stretch of a recording: stored samples
/// `[stored_start, stored_end)`, the first at recording-time sample index
/// `time_start` (its stored index plus every gap's missing samples before
/// it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stretch {
    pub stored_start: u64,
    /// Exclusive.
    pub stored_end: u64,
    pub time_start: u64,
}

impl Stretch {
    /// Stored samples in the stretch.
    pub fn len(&self) -> u64 {
        self.stored_end - self.stored_start
    }

    /// Whether the stretch holds no sample.
    pub fn is_empty(&self) -> bool {
        self.stored_end == self.stored_start
    }
}

/// A recording's clock: its rate, its first sample's UTC time and its
/// gap-free stretches in stored order.
#[derive(Debug, Clone, PartialEq)]
pub struct Timeline {
    pub fs: f64,
    /// The header's `start_unix_seconds * 1e9 + start_nanoseconds`.
    pub start_unix_ns: i128,
    pub stored_samples: u64,
    /// Every gap's missing samples, breaks and splices.
    pub missing_samples: u64,
    pub stretches: Vec<Stretch>,
}

impl Timeline {
    /// A timeline from a header's rate and start, its stored sample count
    /// and its gap records `(before_sample, missing_samples, spliced)`, in
    /// any order.
    pub fn new(
        fs: f64,
        start_unix_seconds: i64,
        start_nanoseconds: u32,
        sample_count: u64,
        gaps: &[(u64, u64, bool)],
    ) -> Self {
        let mut gaps = gaps.to_vec();
        gaps.sort_unstable();
        let mut stretches = Vec::new();
        let mut stored_start = 0u64;
        let mut missing = 0u64;
        for &(before, lost, _) in &gaps {
            let before = before.min(sample_count);
            if before > stored_start {
                stretches.push(Stretch {
                    stored_start,
                    stored_end: before,
                    time_start: stored_start + missing,
                });
            }
            stored_start = stored_start.max(before);
            missing += lost;
        }
        if sample_count > stored_start {
            stretches.push(Stretch {
                stored_start,
                stored_end: sample_count,
                time_start: stored_start + missing,
            });
        }
        Timeline {
            fs,
            start_unix_ns: i128::from(start_unix_seconds) * NS_PER_S
                + i128::from(start_nanoseconds),
            stored_samples: sample_count,
            missing_samples: missing,
            stretches,
        }
    }

    /// The timeline of the native recording at `path`: its header and
    /// stored sample count from `read_recording_summary` (which validates
    /// the metadata and refuses a `.partial` recording), and its gap
    /// records re-read from the `.meta.jsonl`.
    pub fn read(path: &Path) -> Result<Self> {
        let summary = manta_input::read_recording_summary(path)?;
        let meta = manta_input::metadata_path(path);
        let file =
            std::fs::File::open(&meta).with_context(|| format!("opening {}", meta.display()))?;
        let mut gaps = Vec::new();
        for line in std::io::BufReader::new(file).lines() {
            let line = line.with_context(|| format!("reading {}", meta.display()))?;
            if line.trim().is_empty() {
                continue;
            }
            let record: MetadataRecord = serde_json::from_str(&line)
                .with_context(|| format!("parsing {}", meta.display()))?;
            if let MetadataRecord::Gap {
                before_sample,
                missing_samples,
                spliced,
            } = record
            {
                gaps.push((before_sample, missing_samples, spliced));
            }
        }
        Ok(Timeline::new(
            summary.header.sample_rate_hz,
            summary.header.start_unix_seconds,
            summary.header.start_nanoseconds,
            summary.sample_count,
            &gaps,
        ))
    }

    /// The integral sample rate, when the rate is a whole number of hertz:
    /// the exact integer path for every clock conversion.
    fn fs_int(&self) -> Option<i128> {
        (self.fs.fract() == 0.0 && self.fs >= 1.0 && self.fs < 1.0e15).then_some(self.fs as i128)
    }

    /// UTC nanoseconds of recording-time sample index `time_index`, rounded
    /// to the nearest nanosecond.
    pub fn time_index_ns(&self, time_index: u64) -> i128 {
        let offset = match self.fs_int() {
            Some(fs) => {
                let num = i128::from(time_index) * NS_PER_S;
                (2 * num + fs).div_euclid(2 * fs)
            }
            None => (time_index as f64 * 1.0e9 / self.fs).round() as i128,
        };
        self.start_unix_ns + offset
    }

    /// UTC nanoseconds just past the last sample, gaps included.
    pub fn end_unix_ns(&self) -> i128 {
        self.time_index_ns(self.stored_samples + self.missing_samples)
    }

    /// Seconds from the first sample on the recording clock, the clock the
    /// weak-signal report's evidence is stamped on.
    pub fn seconds_at(&self, unix_ns: i128) -> f64 {
        (unix_ns - self.start_unix_ns) as f64 / 1.0e9
    }

    /// The first recording-time sample index at or after `unix_ns`, which
    /// must not precede the start.
    fn time_index_at_or_after(&self, unix_ns: i128) -> u64 {
        let d = (unix_ns - self.start_unix_ns).max(0);
        let k = match self.fs_int() {
            Some(fs) => {
                let num = d * fs;
                (num + NS_PER_S - 1).div_euclid(NS_PER_S)
            }
            None => (d as f64 * self.fs / 1.0e9).ceil() as i128,
        };
        u64::try_from(k).unwrap_or(u64::MAX)
    }

    /// The span `[first sample, just past the last)` of a stretch, in UTC
    /// nanoseconds.
    pub fn stretch_span_ns(&self, s: &Stretch) -> (i128, i128) {
        (
            self.time_index_ns(s.time_start),
            self.time_index_ns(s.time_start + s.len()),
        )
    }

    /// The stored sample holding `unix_ns`: the first sample at or after
    /// it. `None` inside a gap and outside `[start, end)`.
    pub fn stored_at(&self, unix_ns: i128) -> Option<u64> {
        for s in &self.stretches {
            let (from, to) = self.stretch_span_ns(s);
            if unix_ns < from || unix_ns >= to {
                continue;
            }
            let k = self.time_index_at_or_after(unix_ns).max(s.time_start);
            if k >= s.time_start + s.len() {
                return None;
            }
            return Some(s.stored_start + (k - s.time_start));
        }
        None
    }

    /// The gap-free stretch whose span holds the whole of
    /// `[from_ns, to_ns]`, ends included.
    pub fn stretch_holding(&self, from_ns: i128, to_ns: i128) -> Option<Stretch> {
        self.stretches.iter().copied().find(|s| {
            let (a, b) = self.stretch_span_ns(s);
            a <= from_ns && to_ns <= b
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i128 = NS_PER_S;

    /// 1000 Hz from t = 1000 s: stored [0, 3000) at 1000 s, a 2000-sample
    /// break, stored [3000, 6000) at 1005 s, a 500-sample splice, stored
    /// [6000, 10000) at 1008.5 s, ending at 1012.5 s.
    fn broken() -> Timeline {
        Timeline::new(
            1000.0,
            1000,
            0,
            10_000,
            &[(6000, 500, true), (3000, 2000, false)],
        )
    }

    #[test]
    fn utc_maps_to_stored_samples_across_a_break_and_a_splice() {
        let t = broken();
        assert_eq!(
            t.stretches,
            vec![
                Stretch {
                    stored_start: 0,
                    stored_end: 3000,
                    time_start: 0
                },
                Stretch {
                    stored_start: 3000,
                    stored_end: 6000,
                    time_start: 5000
                },
                Stretch {
                    stored_start: 6000,
                    stored_end: 10_000,
                    time_start: 8500
                },
            ]
        );
        assert_eq!(t.missing_samples, 2500);
        assert_eq!(t.end_unix_ns(), 1012 * S + S / 2);
        assert_eq!(t.stored_at(1000 * S), Some(0));
        assert_eq!(t.stored_at(1002 * S + 999_000_000), Some(2999));
        // After the break: stored time plus the 2 s lost.
        assert_eq!(t.stored_at(1005 * S), Some(3000));
        assert_eq!(t.stored_at(1007 * S), Some(5000));
        // After the splice: its 0.5 s counts too.
        assert_eq!(t.stored_at(1008 * S + S / 2), Some(6000));
        assert_eq!(t.stored_at(1010 * S), Some(7500));
        assert_eq!(t.stored_at(1012 * S + 499_000_000), Some(9999));
        // Between samples, the next one.
        assert_eq!(t.stored_at(1000 * S + 1), Some(1));
        assert_eq!(t.seconds_at(1010 * S), 10.0);
        assert_eq!(t.stretch_holding(1005 * S, 1008 * S), Some(t.stretches[1]));
        assert_eq!(t.stretch_holding(1002 * S, 1006 * S), None);
    }

    #[test]
    fn an_instant_inside_a_gap_has_no_stored_sample() {
        let t = broken();
        assert_eq!(t.stored_at(1003 * S + S / 2), None);
        assert_eq!(t.stored_at(1008 * S + S / 5), None);
        assert_eq!(t.stored_at(999 * S), None);
        assert_eq!(t.stored_at(t.end_unix_ns()), None);
        // Just inside a stretch's last sample period: the next sample is
        // in the gap.
        assert_eq!(t.stored_at(1002 * S + 999_500_000), None);
    }

    #[test]
    fn a_nanosecond_start_offset_is_kept() {
        let t = Timeline::new(48_000.0, 1000, 250_000_000, 480_000, &[]);
        assert_eq!(t.start_unix_ns, 1000 * S + 250_000_000);
        assert_eq!(t.time_index_ns(48_000), 1001 * S + 250_000_000);
        assert_eq!(t.stored_at(1001 * S + 250_000_000), Some(48_000));
        assert_eq!(t.stored_at(1001 * S + 250_000_001), Some(48_001));
        assert_eq!(t.stored_at(1000 * S + 249_999_999), None);
        assert_eq!(t.seconds_at(1001 * S + 750_000_000), 1.5);
        assert_eq!(t.end_unix_ns(), 1010 * S + 250_000_000);
    }

    #[test]
    fn a_recording_on_disk_reads_its_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rec.cf32");
        let samples = vec![num_complex::Complex32::new(0.0, 0.0); 192_000];
        let spec = manta_testkit::beacon::RecordingSpec {
            sample_rate_hz: 48_000.0,
            center_freq_hz: 14_000_000.0,
            start_unix_seconds: 1_797_512_400,
            start_nanoseconds: 7,
            rf_passband_hz: [-24_000.0, 24_000.0],
            trusted_band_hz: None,
        };
        manta_testkit::beacon::write_recording(&path, &samples, &spec, &[(96_000, 48_000)])
            .unwrap();
        let t = Timeline::read(&path).unwrap();
        assert_eq!(
            t,
            Timeline::new(
                48_000.0,
                1_797_512_400,
                7,
                192_000,
                &[(96_000, 48_000, false)]
            )
        );
        assert_eq!(t.stretches.len(), 2);
        assert_eq!(t.end_unix_ns(), 1_797_512_405 * S + 7);
    }
}
