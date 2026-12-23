//! MAN-742: `manta decode --weak-report KEY`. Reads a JSON Lines answer key
//! of injected stations and prints the engine's per-station weak-signal
//! report (`manta_engine::funnel::run_weak_report`) to stderr: one row per
//! station naming the step that lost it, then step totals per 3 dB SNR
//! band. Stdout and the decode's spots are untouched. See
//! docs/DECISIONS/2026-12-23-man742-weak-signal-report.md.

use crate::stdio::errln;
use anyhow::{bail, Context, Result};
use manta_engine::funnel::{WeakBand, WeakReport, WeakRow, WeakStation, WeakStep, WeakTolerances};
use manta_engine::Spot;
use manta_server::status_doc::escape_for_terminal;
use sha2::{Digest, Sha256};
use std::path::Path;

/// The longest call a key may name.
const MAX_CALL_CHARS: usize = 12;

/// The decoded text a `copy` note quotes, in characters.
const NOTE_TEXT_CHARS: usize = 32;

/// Reads and validates the key at `path`, returning its stations and the
/// SHA-256 of its bytes; errors name `path`, the line and the field.
pub(crate) fn read_key(path: &Path) -> Result<(Vec<WeakStation>, String)> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let sha256 = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let origin = path.display().to_string();
    let text = std::str::from_utf8(&bytes).with_context(|| format!("{origin}: not UTF-8 text"))?;
    Ok((parse_key(text, &origin)?, sha256))
}

/// The key's file name, never its directory: the report's header names
/// the key by name and hash only.
pub(crate) fn key_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Parses a JSON Lines key: one station per line, blank lines skipped,
/// unknown fields ignored.
pub(crate) fn parse_key(text: &str, origin: &str) -> Result<Vec<WeakStation>> {
    let mut stations = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let n = i + 1;
        let station = parse_station(line).map_err(|e| anyhow::anyhow!("{origin}:{n}: {e}"))?;
        stations.push(station);
    }
    if stations.is_empty() {
        bail!("{origin}: no stations (one JSON object per line)");
    }
    Ok(stations)
}

fn number(obj: &serde_json::Map<String, serde_json::Value>, field: &str) -> Result<Option<f64>> {
    match obj.get(field) {
        None => Ok(None),
        Some(v) => match v.as_f64() {
            Some(x) if x.is_finite() => Ok(Some(x)),
            _ => bail!("field `{field}` is not a finite number"),
        },
    }
}

fn required(obj: &serde_json::Map<String, serde_json::Value>, field: &str) -> Result<f64> {
    number(obj, field)?.ok_or_else(|| anyhow::anyhow!("missing field `{field}`"))
}

fn parse_station(line: &str) -> Result<WeakStation> {
    let value: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => bail!("not valid JSON ({e})"),
    };
    let Some(obj) = value.as_object() else {
        bail!("not a JSON object");
    };
    let call = match obj.get("call") {
        None => bail!("missing field `call`"),
        Some(serde_json::Value::String(s)) => s,
        Some(_) => bail!("field `call` is not a string"),
    };
    let valid_call = (1..=MAX_CALL_CHARS).contains(&call.chars().count())
        && call.chars().all(|c| c.is_ascii_alphanumeric() || c == '/');
    if !valid_call {
        bail!("field `call` must be 1 to {MAX_CALL_CHARS} characters from A-Z, 0-9 and /");
    }
    let call = call.to_ascii_uppercase();
    let freq_hz = required(obj, "freq_hz")?;
    if freq_hz <= 0.0 {
        bail!("field `freq_hz` must be above 0");
    }
    let start_s = required(obj, "start_s")?;
    if start_s < 0.0 {
        bail!("field `start_s` must be at or above 0");
    }
    let wpm = required(obj, "wpm")?;
    if wpm <= 0.0 {
        bail!("field `wpm` must be above 0");
    }
    let snr_db = required(obj, "snr_db")?;
    let end_s = number(obj, "end_s")?;
    let duration_s = number(obj, "duration_s")?;
    let (end_s, end_estimated) = match (end_s, duration_s) {
        (Some(_), Some(_)) => bail!("fields `end_s` and `duration_s` are both given; give one"),
        (Some(end), None) => {
            if end <= start_s {
                bail!("field `end_s` must be above `start_s`");
            }
            (end, false)
        }
        (None, Some(d)) => {
            if d <= 0.0 {
                bail!("field `duration_s` must be above 0");
            }
            (start_s + d, false)
        }
        (None, None) => {
            let end = start_s + keyed_length_s(&call, wpm)?;
            if !end.is_finite() || end <= start_s {
                bail!("field `wpm` gives no keyed length; give `end_s` or `duration_s`");
            }
            (end, true)
        }
    };
    if !end_s.is_finite() {
        bail!("field `duration_s` must be a finite number above 0");
    }
    Ok(WeakStation {
        call,
        freq_hz,
        start_s,
        end_s,
        end_estimated,
        wpm,
        snr_db,
    })
}

/// The keyed length of `CQ CQ DE <call> <call> K` at `wpm`, standard 1:3:7
/// timing: the end a key line without `end_s` or `duration_s` gets.
fn keyed_length_s(call: &str, wpm: f64) -> Result<f64> {
    let spec = manta_testkit::keyer::KeyerSpec::new(wpm as f32);
    let segments = manta_testkit::funnel_truth::keying_segments(
        &manta_testkit::sensitivity::payload(call),
        &spec,
    )
    .context("field `call` cannot be keyed")?;
    Ok(segments.iter().map(|&(_, ms)| ms).sum::<f64>() / 1000.0)
}

/// `yes`, `no` or `-`.
fn yes_no(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "yes",
        Some(false) => "no",
        None => "-",
    }
}

/// The row's note: facts for the failed step, then facts for any row,
/// joined by `; `.
pub(crate) fn note(row: &WeakRow, tol: &WeakTolerances) -> String {
    let mut parts: Vec<String> = Vec::new();
    match row.lost_at {
        Some(WeakStep::TrackStart) => {
            if row.outside_passband {
                parts.push("outside passband".to_string());
            } else {
                match row.nearest_birth_hz {
                    Some(d) => parts.push(format!("nearest birth {d:+.0} Hz")),
                    None => parts.push(format!("no birth within {} Hz", tol.nearest_birth_hz)),
                }
            }
            if !row.refused.is_empty() {
                let refused: Vec<String> = row
                    .refused
                    .iter()
                    .map(|(veto, count)| format!("{}:{count}", veto.label()))
                    .collect();
                parts.push(format!("refused {}", refused.join(" ")));
            }
        }
        Some(WeakStep::Decoder) => {
            let mut closes: Vec<String> = row
                .closes
                .iter()
                .map(|(reason, count)| format!("{}:{count}", reason.label()))
                .collect();
            if row.open_at_end > 0 {
                closes.push(format!("open:{}", row.open_at_end));
            }
            parts.push(format!("closes {}", closes.join(" ")));
        }
        Some(WeakStep::Copy) => {
            let text: String = row
                .best_text
                .as_deref()
                .unwrap_or_default()
                .chars()
                .take(NOTE_TEXT_CHARS)
                .collect();
            parts.push(format!("text \"{}\"", escape_for_terminal(&text)));
        }
        None => {}
    }
    if let Some(born_s) = row.pre_existing_born_s {
        parts.push(format!("pre-existing track born at {born_s:.1} s"));
    }
    if row.matched_on_decoder_freq {
        parts.push("matched on decoder frequency".to_string());
    }
    if row.station.end_estimated {
        parts.push("end estimated".to_string());
    }
    parts.join("; ")
}

fn row_cells(row: &WeakRow, tol: &WeakTolerances) -> Vec<String> {
    let st = &row.station;
    vec![
        escape_for_terminal(&st.call),
        format!("{:.3}", st.freq_hz / 1000.0),
        format!("{:.1}", st.start_s),
        format!("{:.1}", st.end_s),
        format!("{}", st.wpm),
        format!("{:+.1}", st.snr_db),
        row.births.to_string(),
        row.track.label().to_string(),
        yes_no(row.confirmed).to_string(),
        yes_no(row.decoder).to_string(),
        match row.chars_copied {
            Some(n) => format!("{n}/{}", row.call_len),
            None => "-".to_string(),
        },
        row.lost_at.map_or("-", WeakStep::label).to_string(),
        note(row, tol),
    ]
}

/// `[-3,0)` for a band, `all` for the total.
pub(crate) fn band_label(band: &WeakBand) -> String {
    match band.lower_db {
        Some(lo) => format!("[{lo},{})", lo + 3),
        None => "all".to_string(),
    }
}

fn band_cells(band: &WeakBand) -> Vec<String> {
    let mut cells = vec![band_label(band)];
    cells.extend(
        [
            band.stations,
            band.track,
            band.decoder,
            band.copied,
            band.lost_track_start,
            band.lost_decoder,
            band.lost_copy,
            band.pre_existing,
        ]
        .iter()
        .map(usize::to_string),
    );
    cells
}

/// Lays a table out left-aligned, each column padded to its widest cell and
/// separated by two spaces, trailing spaces trimmed.
fn table(header: &[&str], rows: Vec<Vec<String>>) -> Vec<String> {
    let mut all: Vec<Vec<String>> = vec![header.iter().map(|h| h.to_string()).collect()];
    all.extend(rows);
    let columns = header.len();
    let widths: Vec<usize> = (0..columns)
        .map(|c| {
            all.iter()
                .map(|r| r.get(c).map_or(0, |cell| cell.chars().count()))
                .max()
                .unwrap_or(0)
        })
        .collect();
    all.iter()
        .map(|r| {
            let mut line = String::new();
            for (c, cell) in r.iter().enumerate() {
                if c > 0 {
                    line.push_str("  ");
                }
                line.push_str(cell);
                let pad = widths[c].saturating_sub(cell.chars().count());
                line.extend(std::iter::repeat_n(' ', pad));
            }
            line.trim_end().to_string()
        })
        .collect()
}

const ROW_HEADER: [&str; 13] = [
    "call",
    "freq_khz",
    "start_s",
    "end_s",
    "wpm",
    "snr_db",
    "births",
    "track",
    "confirmed",
    "decoder",
    "copied",
    "lost_at",
    "note",
];

const BAND_HEADER: [&str; 9] = [
    "snr_band",
    "stations",
    "track",
    "decoder",
    "copied",
    "lost_track_start",
    "lost_decoder",
    "lost_copy",
    "pre_existing",
];

/// The third header line: whether the report's own pass emitted the
/// decode's spots.
pub(crate) fn spot_line(report_spots: &[Spot], decode_spots: &[Spot]) -> String {
    let n = report_spots.len();
    let plural = if n == 1 { "" } else { "s" };
    if report_spots == decode_spots {
        format!("weak-signal report: the report's pass emitted {n} spot{plural}, identical to the decode's")
    } else {
        format!(
            "weak-signal report: the report's pass emitted {n} spot{plural} and the decode {}; \
             they differ, and the rows describe the report's pass",
            decode_spots.len()
        )
    }
}

/// The report's lines: three header lines, a blank line, the station rows,
/// a blank line and the band totals.
pub(crate) fn render(
    report: &WeakReport,
    key_name: &str,
    key_sha256: &str,
    decode_spots: &[Spot],
    ppm: f64,
    tol: &WeakTolerances,
) -> Vec<String> {
    let n = report.rows.len();
    let mut lines = vec![
        format!(
            "weak-signal report: {n} station{} from {} (sha256 {})",
            if n == 1 { "" } else { "s" },
            escape_for_terminal(key_name),
            key_sha256
        ),
        format!(
            "weak-signal report: track within {} Hz, born from {} s before start to end or alive \
             then (pre-existing); characters to {:.1} s after end; frequency correction {ppm} ppm; \
             SNR bands of 3 dB on the key's snr_db",
            tol.track_tol_hz, tol.start_slack_s, tol.copy_tail_s
        ),
        spot_line(&report.spots, decode_spots),
        String::new(),
    ];
    lines.extend(table(
        &ROW_HEADER,
        report.rows.iter().map(|r| row_cells(r, tol)).collect(),
    ));
    lines.push(String::new());
    lines.extend(table(
        &BAND_HEADER,
        report
            .bands
            .iter()
            .chain([&report.all])
            .map(band_cells)
            .collect(),
    ));
    lines
}

/// Prints the report to stderr.
pub(crate) fn run(
    report: &WeakReport,
    key_name: &str,
    key_sha256: &str,
    decode_spots: &[Spot],
    ppm: f64,
    tol: &WeakTolerances,
) {
    for line in render(report, key_name, key_sha256, decode_spots, ppm, tol) {
        errln!("{line}");
    }
}

#[cfg(test)]
mod tests;
