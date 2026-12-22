//! Calls heard active in the hour before a run (`[spot] active_calls_path`,
//! MAN-673, decision record
//! `docs/DECISIONS/2026-12-22-man673-probable-misreads.md`).
//!
//! One `CALL FREQ_KHZ` pair per line, as an operator extracts it from a
//! public RBN daily archive. `#` lines and blank lines are skipped; a line
//! of any other shape is skipped and counted. Each entry makes its call
//! active within [`MISREAD_MAX_HZ`] of its frequency for the first
//! [`MISREAD_WINDOW_SECONDS`] of the run's sample time (the validator holds
//! no wall clock, SPEC-decode-core.md §6 rule 2), then it expires.

use std::io;
use std::path::Path;

use crate::memory::{MISREAD_MAX_HZ, MISREAD_WINDOW_SECONDS};
use crate::variant::levenshtein;

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    call: String,
    freq_hz: f64,
}

/// The active-calls snapshot: entries sorted by frequency, ties in file
/// order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActiveCalls {
    entries: Vec<Entry>,
    skipped_lines: usize,
}

fn valid_call(call: &str) -> bool {
    !call.is_empty()
        && call.chars().any(|c| c.is_ascii_alphabetic())
        && call.chars().any(|c| c.is_ascii_digit())
        && call.chars().all(|c| c.is_ascii_alphanumeric() || c == '/')
}

impl ActiveCalls {
    /// Parse the file's text. A leading BOM is ignored; calls are
    /// uppercased and kHz becomes Hz.
    pub fn parse(text: &str) -> Self {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut entries = Vec::new();
        let mut skipped_lines = 0;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split_whitespace();
            let parsed = match (fields.next(), fields.next(), fields.next()) {
                (Some(call), Some(khz), None) => {
                    let call = call.to_ascii_uppercase();
                    match khz.parse::<f64>() {
                        Ok(khz) if khz.is_finite() && khz > 0.0 && valid_call(&call) => {
                            Some(Entry {
                                call,
                                freq_hz: khz * 1000.0,
                            })
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            match parsed {
                Some(e) => entries.push(e),
                None => skipped_lines += 1,
            }
        }
        // Stable: equal frequencies keep file order.
        entries.sort_by(|a, b| a.freq_hz.total_cmp(&b.freq_hz));
        Self {
            entries,
            skipped_lines,
        }
    }

    /// Read and parse `path`. `Ok(None)` when the file does not exist (no
    /// activity, like a missing `calls_heard_path`); any other read error
    /// is returned.
    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(Self::parse(&String::from_utf8_lossy(&bytes)))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether entries are still in effect at `sample_ts` (sample rate
    /// `fs`): the first [`MISREAD_WINDOW_SECONDS`] of the run, inclusive.
    pub fn in_effect(sample_ts: u64, fs: f64) -> bool {
        sample_ts <= (MISREAD_WINDOW_SECONDS * fs) as u64
    }

    /// Whether `call` is listed at any frequency.
    pub fn contains(&self, call: &str) -> bool {
        self.entries.iter().any(|e| e.call == call)
    }

    /// The listed call `call` may misread: a different call one edit away
    /// within [`MISREAD_MAX_HZ`] (inclusive) of `freq_hz`, nearest frequency
    /// first, then file order.
    pub fn rival(&self, call: &str, freq_hz: f64) -> Option<&str> {
        let lo = self
            .entries
            .partition_point(|e| e.freq_hz < freq_hz - MISREAD_MAX_HZ);
        let hi = self
            .entries
            .partition_point(|e| e.freq_hz <= freq_hz + MISREAD_MAX_HZ);
        let mut best: Option<&Entry> = None;
        for e in &self.entries[lo..hi] {
            if e.call == call || levenshtein(&e.call, call) != 1 {
                continue;
            }
            let d = (e.freq_hz - freq_hz).abs();
            if best.is_none_or(|b| d < (b.freq_hz - freq_hz).abs()) {
                best = Some(e);
            }
        }
        best.map(|e| e.call.as_str())
    }

    /// Entries loaded.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No entries loaded.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Non-comment, non-blank lines that were not `CALL FREQ_KHZ`.
    pub fn skipped_lines(&self) -> usize {
        self.skipped_lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reads_calls_and_khz() {
        let a = ActiveCalls::parse("\u{feff}k9jb 14025.0\nW5ZZ 7026.4\n");
        assert_eq!(a.len(), 2);
        assert_eq!(a.skipped_lines(), 0);
        assert!(a.contains("K9JB"));
        assert!(a.contains("W5ZZ"));
        // Sorted by frequency: W5ZZ (7 026 400 Hz) first.
        assert_eq!(a.entries[0].call, "W5ZZ");
        assert!((a.entries[0].freq_hz - 7_026_400.0).abs() < 1e-6);
        assert!((a.entries[1].freq_hz - 14_025_000.0).abs() < 1e-6);
    }

    #[test]
    fn parse_skips_comments_blanks_and_counts_malformed() {
        let a = ActiveCalls::parse(
            "# calls RBN reported\n\n  \nK9JB 14025.0\nK9JB\nW5ZZ abc\nW5ZZ 7026 extra\n--- 7026\nW5ZZ -1\n",
        );
        assert_eq!(a.len(), 1);
        assert_eq!(a.skipped_lines(), 5);
        assert!(!a.is_empty());
    }

    #[test]
    fn rival_needs_one_edit_within_100_hz() {
        let a = ActiveCalls::parse("K9JB 14025.0\nK9JC 14025.09\nW5ZZ 7026.4\n");
        assert_eq!(a.rival("K9JBX", 14_025_012.0), Some("K9JB"));
        // Nearest frequency first: K9JD is one edit from both K9JB and K9JC.
        assert_eq!(a.rival("K9JD", 14_025_080.0), Some("K9JC"));
        // Inclusive 100 Hz boundary.
        assert_eq!(a.rival("K9JBX", 14_024_900.0), Some("K9JB"));
        assert_eq!(a.rival("K9JBX", 14_024_899.0), None);
        // Two edits away; a listed call is never its own rival.
        assert_eq!(a.rival("K9JBXY", 14_025_000.0), None);
        let solo = ActiveCalls::parse("K9JB 14025.0\n");
        assert_eq!(solo.rival("K9JB", 14_025_000.0), None);
        assert_eq!(a.rival("W5ZZZ", 7_026_400.0), Some("W5ZZ"));
    }

    #[test]
    fn entries_expire_after_the_first_hour() {
        let fs = 1000.0;
        assert!(ActiveCalls::in_effect(0, fs));
        assert!(ActiveCalls::in_effect(3_600_000, fs));
        assert!(!ActiveCalls::in_effect(3_600_001, fs));
    }

    #[test]
    fn load_returns_none_for_a_missing_file() {
        let dir = std::env::temp_dir().join(format!("manta-active-{}", std::process::id()));
        let missing = dir.join("no-such-active-calls.txt");
        assert_eq!(ActiveCalls::load(&missing).unwrap(), None);
    }
}
