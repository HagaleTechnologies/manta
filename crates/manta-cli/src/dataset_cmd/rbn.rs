//! MAN-674: reads the RBN reports `manta dataset export` labels from: RBN's
//! daily CSV, or any CSV with its columns, read by header name. Each row is
//! counted once, in a fixed order: not CW CQ/DX, excluded spotter, bad
//! call, outside the recording, else used.

use anyhow::{bail, Context, Result};
use manta_engine::dataset::schema::ReportCounts;
use manta_engine::dataset::{RbnReport, Rules};
use manta_server::rbn_compare::grade::normalize_spotter;
use std::collections::BTreeSet;
use std::path::Path;

/// What the CSV held, for the export.
pub(super) struct RbnRead {
    /// The rows counted `used`, the transmissions' input.
    pub used: Vec<RbnReport>,
    /// Every row with a time and frequency, beacons and other modes too:
    /// no negative clip sits near any of them.
    pub all: Vec<RbnReport>,
    pub counts: ReportCounts,
}

/// The recording's reach, for the `outsideRecording` count: its span in
/// Unix seconds and its calibrated RF passband in Hz.
pub(super) struct Reach {
    pub span_s: (i64, i64),
    pub passband_hz: (f64, f64),
}

/// A call RBN could report: 1 to 12 characters from `A-Z`, `0-9` and `/`.
pub(super) fn is_good_call(call: &str) -> bool {
    (1..=12).contains(&call.len())
        && call
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'/')
}

/// Unix seconds of `YYYY-MM-DD HH:MM:SS` (or with a `T`), UTC.
pub(super) fn parse_rbn_time(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time) = s.split_once([' ', 'T'])?;
    let mut d = date.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    if d.next().is_some() {
        return None;
    }
    let mut t = time
        .trim_end_matches('Z')
        .split(':')
        .map(|x| x.parse::<i64>().ok());
    let (hh, mm) = (t.next()??, t.next()??);
    let ss = t.next().unwrap_or(Some(0))?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let days = super::days_from_civil(y, m, day)?;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

/// Reads and classifies the CSV at `path`.
pub(super) fn read_rbn(
    path: &Path,
    excluded: &[String],
    reach: &Reach,
    rules: &Rules,
) -> Result<RbnRead> {
    let body =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let excluded: BTreeSet<String> = excluded.iter().map(|s| normalize_spotter(s)).collect();
    let mut lines = body.lines().enumerate();
    let header = loop {
        match lines.next() {
            Some((_, s)) if s.trim().is_empty() => continue,
            Some((_, s)) => break crate::grade_cmd::split_csv(s),
            None => bail!(
                "{} is empty; it needs RBN's CSV header line",
                path.display()
            ),
        }
    };
    let col = |name: &str| {
        header
            .iter()
            .position(|h| h.trim().eq_ignore_ascii_case(name))
    };
    let need =
        |name: &str| col(name).with_context(|| format!("{} has no {name} column", path.display()));
    let (c_spotter, c_freq, c_dx, c_date, c_mode, c_tx) = (
        need("callsign")?,
        need("freq")?,
        need("dx")?,
        need("date")?,
        need("mode")?,
        need("tx_mode")?,
    );
    let (c_db, c_speed) = (col("db"), col("speed"));
    let mut out = RbnRead {
        used: Vec::new(),
        all: Vec::new(),
        counts: ReportCounts::default(),
    };
    let mut spotters: BTreeSet<String> = BTreeSet::new();
    for (i, line) in lines {
        if line.trim().is_empty() || crate::bench_rbn::is_trailer(line) {
            continue;
        }
        let f = crate::grade_cmd::split_csv(line);
        let get = |c: usize| f.get(c).map(|s| s.trim()).unwrap_or("");
        let opt = |c: Option<usize>| c.and_then(|c| get(c).parse::<f64>().ok());
        let freq_khz: f64 = get(c_freq)
            .parse()
            .ok()
            .filter(|f: &f64| f.is_finite())
            .with_context(|| format!("{} line {}: bad freq", path.display(), i + 1))?;
        let unix_s = parse_rbn_time(get(c_date))
            .with_context(|| format!("{} line {}: bad date", path.display(), i + 1))?;
        let report = RbnReport {
            spotter: normalize_spotter(get(c_spotter)),
            call: get(c_dx).to_ascii_uppercase(),
            freq_hz: (freq_khz * 1000.0 * 10.0).round() / 10.0,
            unix_s,
            snr_db: opt(c_db),
            wpm: opt(c_speed),
        };
        out.all.push(report.clone());
        let mode = get(c_mode).to_ascii_uppercase();
        if !get(c_tx).eq_ignore_ascii_case("CW") || !(mode == "CQ" || mode == "DX") {
            out.counts.not_cw += 1;
        } else if excluded.contains(&report.spotter) {
            out.counts.excluded += 1;
        } else if !is_good_call(&report.call) {
            out.counts.bad_call += 1;
        } else if report.unix_s < reach.span_s.0 - rules.range_pad_s
            || report.unix_s > reach.span_s.1 + rules.range_pad_s
            || report.freq_hz < reach.passband_hz.0 - rules.range_pad_hz
            || report.freq_hz > reach.passband_hz.1 + rules.range_pad_hz
        {
            out.counts.outside_recording += 1;
        } else {
            out.counts.used += 1;
            spotters.insert(report.spotter.clone());
            out.used.push(report);
        }
    }
    out.counts.spotters = spotters.len();
    Ok(out)
}
