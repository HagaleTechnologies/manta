//! MAN-734: `manta beacons`, the NCDXF/IARU beacons a recording heard and
//! at what power. The analysis is `manta_engine::beacons`; this module is
//! its flags and its table.

use crate::stdio::{errln, outln};
use anyhow::Result;
use manta_engine::beacons::{
    analyze, BeaconOptions, BeaconReport, Cell, CellState, ClockState, Evidence, Steps,
};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// A manta IQ recording, with its PATH.meta.jsonl next to it.
    path: PathBuf,
    /// Print one JSON report instead of the table.
    #[arg(long)]
    json: bool,
    /// How far from each beacon frequency to look, in parts per million (1
    /// to 1000). Widen it for a receiver without a temperature-compensated
    /// oscillator.
    #[arg(long, default_value_t = manta_engine::calibrate::DEFAULT_SEARCH_PPM, value_parser = crate::cli_parse::parse_search_ppm)]
    search_ppm: f64,
}

/// The beacon frequencies, kHz, for the no-band note.
fn beacon_khz_list() -> String {
    let khz: Vec<String> = manta_spot::ncdxf::BANDS
        .iter()
        .map(|b| format!("{:.0}", b.freq_hz / 1000.0))
        .collect();
    match khz.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => khz.join(""),
    }
}

pub(crate) fn run(args: Args) -> Result<ExitCode> {
    let report = analyze(
        &args.path,
        &BeaconOptions {
            search_ppm: args.search_ppm,
        },
    )?;
    for warning in &report.warnings {
        errln!("warning: {warning}");
    }
    if !report.any_band_covered() {
        errln!(
            "note: the recording covers no NCDXF beacon frequency ({} kHz)",
            beacon_khz_list()
        );
    }
    if args.json {
        outln!("{}", serde_json::to_string(&report)?)?;
    } else {
        for line in format_report(&report) {
            outln!("{line}")?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn power_label(watts: f64) -> &'static str {
    if watts >= 50.0 {
        "100 W"
    } else if watts >= 5.0 {
        "10 W"
    } else if watts >= 0.5 {
        "1 W"
    } else {
        "0.1 W"
    }
}

/// One table cell's text.
pub(crate) fn cell_text(cell: &Cell) -> String {
    match cell.state {
        CellState::NotCovered => "not covered".to_string(),
        CellState::NotChecked => "not checked".to_string(),
        CellState::NotHeard => "not heard".to_string(),
        CellState::Heard => {
            let evidence = match cell.evidence {
                Some(Evidence::Call) | None => "call",
                Some(Evidence::Schedule) => "schedule",
            };
            let mut text = format!("heard ({evidence})");
            if cell.steps != Some(Steps::Withheld) {
                if let Some(snr) = cell.snr_db {
                    text.push_str(&format!(", {} dB", snr.round() as i64));
                }
                match (cell.steps, cell.lowest_step_watts) {
                    (Some(Steps::Clear), Some(w)) => {
                        text.push_str(", ");
                        text.push_str(power_label(w));
                    }
                    _ => text.push_str(", power unclear"),
                }
            }
            if cell.slots_covered > 1 {
                text.push_str(&format!(
                    ", {} of {} slots",
                    cell.slots_heard, cell.slots_covered
                ));
            }
            text
        }
    }
}

fn clock_line(report: &BeaconReport) -> String {
    let c = &report.clock;
    let calls = if c.decoded_calls == 1 {
        "1 decoded beacon call".to_string()
    } else {
        format!("{} decoded beacon calls", c.decoded_calls)
    };
    match c.state {
        ClockState::Matches => format!(
            "Clock: matches the beacon schedule ({calls}, offset {:+.2} s)",
            c.offset_seconds
        ),
        ClockState::Mismatch => format!(
            "Clock: does not match the beacon schedule ({calls}, offset {:+.2} s), so no power steps are reported",
            c.offset_seconds
        ),
        ClockState::Unverified => "Clock: not verified, because no beacon call was decoded; slots are placed by the recording's start time".to_string(),
    }
}

/// The human report: header, table and footer, one entry per line.
pub(crate) fn format_report(report: &BeaconReport) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!("NCDXF beacons in {}", report.path));
    let (date, time) = crate::grade_cmd::utc_date_time(report.start_unix_seconds);
    lines.push(format!(
        "Recording: {date} {time} UTC, {:.1} s, {:.1} to {:.1} kHz",
        report.duration_seconds,
        report.covered_hz[0] / 1000.0,
        report.covered_hz[1] / 1000.0
    ));
    lines.push(clock_line(report));
    lines.push(String::new());

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut header = vec!["Beacon".to_string()];
    header.extend(report.bands.iter().map(|b| b.band.clone()));
    rows.push(header);
    let mut i = 0;
    while i < report.cells.len() {
        let call = &report.cells[i].call;
        let mut row = vec![call.clone()];
        while i < report.cells.len() && &report.cells[i].call == call {
            row.push(cell_text(&report.cells[i]));
            i += 1;
        }
        rows.push(row);
    }
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|c| {
            rows.iter()
                .filter_map(|r| r.get(c))
                .map(|s| s.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    for row in &rows {
        let mut line = String::new();
        for (c, text) in row.iter().enumerate() {
            if c > 0 {
                line.push_str("  ");
            }
            line.push_str(text);
            let pad = widths[c].saturating_sub(text.chars().count());
            line.extend(std::iter::repeat_n(' ', pad));
        }
        lines.push(line.trim_end().to_string());
    }

    lines.push(String::new());
    if report.clock.state == ClockState::Mismatch {
        lines.push("\"call\": the beacon's call was decoded. \"not checked\": the clock does not match the schedule, so the slot was not measured.".to_string());
    } else {
        lines.push(format!(
            "SNR is the 100 W dash, in dB in {} Hz. Power is the lowest dash heard with every higher dash heard.",
            manta_engine::beacons::SNR_REF_HZ
        ));
        lines.push("\"call\": the beacon's call was decoded in its slot. \"schedule\": its call and dashes were measured in its slot, but the call was not decoded.".to_string());
    }
    lines.push("\"not heard\" means not heard in this recording. A beacon can be off the air, so it does not prove the band was closed.".to_string());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use manta_engine::beacons::{BandCoverage, Clock, Slot};

    fn cell(call: &str, band: &str, state: CellState) -> Cell {
        Cell {
            call: call.to_string(),
            band: band.to_string(),
            freq_hz: 0.0,
            state,
            evidence: None,
            snr_db: None,
            snr_ref_hz: 2500,
            lowest_step_watts: None,
            steps: None,
            slots_covered: u32::from(state != CellState::NotCovered),
            slots_heard: 0,
            slots: Vec::<Slot>::new(),
        }
    }

    fn heard(call: &str, evidence: Evidence, snr: f64, watts: Option<f64>) -> Cell {
        Cell {
            evidence: Some(evidence),
            snr_db: Some(snr),
            lowest_step_watts: watts,
            steps: Some(if watts.is_some() {
                Steps::Clear
            } else {
                Steps::Unclear
            }),
            slots_heard: 1,
            ..cell(call, "20m", CellState::Heard)
        }
    }

    fn report(clock: Clock, rows: Vec<Cell>) -> BeaconReport {
        let bands = ["20m", "17m", "15m", "12m", "10m"];
        let mut cells = Vec::new();
        for first in rows {
            let call = first.call.clone();
            cells.push(first);
            for band in &bands[1..] {
                cells.push(cell(&call, band, CellState::NotCovered));
            }
        }
        BeaconReport {
            schema: manta_engine::beacons::SCHEMA.to_string(),
            path: "beacons-20m.cf32".to_string(),
            start_unix_seconds: 1_797_399_898,
            start_nanoseconds: 0,
            duration_seconds: 184.0,
            sample_rate_hz: 24_000.0,
            center_freq_hz: 14_098_000.0,
            covered_hz: [14_090_000.0, 14_110_000.0],
            search_ppm: 50.0,
            clock,
            warnings: Vec::new(),
            bands: manta_spot::ncdxf::BANDS
                .iter()
                .map(|b| BandCoverage {
                    band: b.band.to_string(),
                    freq_hz: b.freq_hz,
                    covered: b.band == "20m",
                })
                .collect(),
            cells,
        }
    }

    #[test]
    fn the_table_matches_the_design() {
        let r = report(
            Clock {
                state: ClockState::Matches,
                offset_seconds: -0.04,
                decoded_calls: 15,
            },
            vec![
                heard("4U1UN", Evidence::Call, 7.8, Some(1.0)),
                cell("W6WX", "20m", CellState::NotHeard),
                heard("RR9O", Evidence::Schedule, 8.4, Some(1.0)),
            ],
        );
        let want = [
            "NCDXF beacons in beacons-20m.cf32",
            "Recording: 2026-12-16 05:44:58 UTC, 184.0 s, 14090.0 to 14110.0 kHz",
            "Clock: matches the beacon schedule (15 decoded beacon calls, offset -0.04 s)",
            "",
            "Beacon  20m                          17m          15m          12m          10m",
            "4U1UN   heard (call), 8 dB, 1 W      not covered  not covered  not covered  not covered",
            "W6WX    not heard                    not covered  not covered  not covered  not covered",
            "RR9O    heard (schedule), 8 dB, 1 W  not covered  not covered  not covered  not covered",
            "",
            "SNR is the 100 W dash, in dB in 2500 Hz. Power is the lowest dash heard with every higher dash heard.",
            "\"call\": the beacon's call was decoded in its slot. \"schedule\": its call and dashes were measured in its slot, but the call was not decoded.",
            "\"not heard\" means not heard in this recording. A beacon can be off the air, so it does not prove the band was closed.",
        ];
        assert_eq!(format_report(&r), want);

        let late = report(
            Clock {
                state: ClockState::Mismatch,
                offset_seconds: 4.96,
                decoded_calls: 15,
            },
            vec![
                Cell {
                    evidence: Some(Evidence::Call),
                    steps: Some(Steps::Withheld),
                    slots_heard: 1,
                    ..cell("4U1UN", "20m", CellState::Heard)
                },
                cell("W6WX", "20m", CellState::NotChecked),
            ],
        );
        let lines = format_report(&late);
        assert_eq!(
            lines[2],
            "Clock: does not match the beacon schedule (15 decoded beacon calls, offset +4.96 s), so no power steps are reported"
        );
        assert_eq!(
            lines[4],
            "Beacon  20m           17m          15m          12m          10m"
        );
        assert_eq!(
            lines[5],
            "4U1UN   heard (call)  not covered  not covered  not covered  not covered"
        );
        assert_eq!(
            lines[6],
            "W6WX    not checked   not covered  not covered  not covered  not covered"
        );
        assert_eq!(
            lines[8],
            "\"call\": the beacon's call was decoded. \"not checked\": the clock does not match the schedule, so the slot was not measured."
        );
    }

    #[test]
    fn cell_text_names_unclear_power_and_repeated_slots() {
        let mut c = heard("4U1UN", Evidence::Call, 7.6, None);
        assert_eq!(cell_text(&c), "heard (call), 8 dB, power unclear");
        c.snr_db = None;
        assert_eq!(cell_text(&c), "heard (call), power unclear");
        let mut c = heard("4U1UN", Evidence::Schedule, -10.4, Some(100.0));
        c.slots_covered = 3;
        c.slots_heard = 2;
        assert_eq!(
            cell_text(&c),
            "heard (schedule), -10 dB, 100 W, 2 of 3 slots"
        );
        for (w, label) in [
            (100.0, "100 W"),
            (10.0, "10 W"),
            (1.0, "1 W"),
            (0.1, "0.1 W"),
        ] {
            assert_eq!(power_label(w), label);
        }
        assert_eq!(beacon_khz_list(), "14100, 18110, 21150, 24930 or 28200");
    }
}
