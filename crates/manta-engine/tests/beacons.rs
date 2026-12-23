//! MAN-734: `manta_engine::beacons::analyze` on synthetic beacon recordings.
//!
//! Each fixture is 24 s at 24 kS/s, centred 2 kHz below 14.100 MHz with a
//! 14.090 to 14.110 MHz passband, and starts 2 s before a 3-minute mark,
//! so it holds 20 m slots 0 (4U1UN) and 1 (VE8AT).

use manta_dsp::tone::{snr_2500_offset_db, Downconverter, ToneMeter};
use manta_engine::beacons::{
    analyze, BeaconOptions, BeaconReport, Cell, CellState, ClockState, Evidence, Steps,
};
use manta_testkit::beacon::{self, RecordingSpec, Transmission, NOMINAL_DASH_DB};
use num_complex::Complex32;
use std::path::PathBuf;

const FS: f64 = 24_000.0;
const DURATION_S: f64 = 24.0;
const CENTER_HZ: f64 = 14_098_000.0;
const OFFSET_HZ: f64 = 2_000.0;
/// A 3-minute mark: 1_797_400_080 = 180 x 9_985_556.
const MARK: i64 = 1_797_400_080;
const SEED: u64 = 0x4E43_4458;

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn spec(start_shift_s: i64) -> RecordingSpec {
    RecordingSpec {
        sample_rate_hz: FS,
        center_freq_hz: CENTER_HZ,
        start_unix_seconds: MARK - 2 + start_shift_s,
        start_nanoseconds: 0,
        rf_passband_hz: [-8_000.0, 12_000.0],
        trusted_band_hz: None,
    }
}

fn write(samples: &[Complex32], spec: &RecordingSpec, gaps: &[(u64, u64)]) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("beacons.cf32");
    beacon::write_recording(&path, samples, spec, gaps).expect("write recording");
    Fixture { _dir: dir, path }
}

fn transmission(call: &str, start_s: f64, snr: f32) -> Transmission {
    Transmission {
        call: call.to_string(),
        start_s,
        offset_hz: OFFSET_HZ,
        snr_2500_db: snr,
        dash_db: NOMINAL_DASH_DB,
    }
}

fn render(tx: &[Transmission]) -> Vec<Complex32> {
    beacon::render(tx, FS, DURATION_S, SEED)
}

fn run(f: &Fixture) -> BeaconReport {
    analyze(&f.path, &BeaconOptions::default()).expect("analyze")
}

fn cell<'a>(r: &'a BeaconReport, call: &str, band: &str) -> &'a Cell {
    r.cells
        .iter()
        .find(|c| c.call == call && c.band == band)
        .unwrap_or_else(|| panic!("no cell {call} {band}"))
}

fn both_slots(snr: f32) -> Vec<Transmission> {
    vec![
        transmission("4U1UN", 2.0, snr),
        transmission("VE8AT", 12.0, snr),
    ]
}

#[test]
fn a_beacon_with_three_dashes_above_the_noise_reports_1_w() {
    let f = write(&render(&both_slots(8.0)), &spec(0), &[]);
    let r = run(&f);
    assert_eq!(r.cells.len(), 90);
    let c = cell(&r, "4U1UN", "20m");
    assert_eq!(c.state, CellState::Heard, "{c:?}");
    assert!(c.evidence.is_some(), "{c:?}");
    assert_eq!(c.steps, Some(Steps::Clear), "{c:?}");
    assert_eq!(c.lowest_step_watts, Some(1.0), "{c:?}");
    let snr = c.snr_db.expect("snr");
    assert!((snr - 8.0).abs() <= 1.0, "{snr}");
    assert_eq!(c.snr_ref_hz, 2500);
    assert_eq!((c.slots_covered, c.slots_heard), (1, 1));
    let slot = &c.slots[0];
    assert_eq!(slot.start_unix_seconds, MARK);
    assert_eq!(slot.dash_heard, [true, true, true, false]);
    let f_hz = slot.freq_hz.expect("freq");
    assert!((f_hz - 14_100_000.0).abs() < 2.0, "{f_hz}");
    assert_ne!(r.clock.state, ClockState::Mismatch);
}

#[test]
fn a_silent_slot_is_not_heard() {
    let f = write(&render(&[transmission("4U1UN", 2.0, 8.0)]), &spec(0), &[]);
    let r = run(&f);
    let c = cell(&r, "VE8AT", "20m");
    assert_eq!(c.state, CellState::NotHeard, "{c:?}");
    assert_eq!(c.evidence, None);
    assert_eq!(c.snr_db, None);
    assert_eq!(c.lowest_step_watts, None);
    assert_eq!((c.slots_covered, c.slots_heard), (1, 0));
    assert_eq!(cell(&r, "4U1UN", "20m").state, CellState::Heard);
}

#[test]
fn bands_outside_the_recording_are_not_covered() {
    let f = write(&render(&both_slots(8.0)), &spec(0), &[]);
    let r = run(&f);
    assert_eq!(r.bands.len(), 5);
    assert!(r.bands[0].covered);
    assert!(r.bands[1..].iter().all(|b| !b.covered), "{:?}", r.bands);
    for c in r.cells.iter().filter(|c| c.band != "20m") {
        assert_eq!(c.state, CellState::NotCovered, "{c:?}");
        assert!(c.slots.is_empty());
    }
    assert_eq!(r.covered_hz, [14_090_000.0, 14_110_000.0]);
}

#[test]
fn a_slot_cut_by_the_recording_end_or_a_gap_is_not_covered() {
    let full = render(&both_slots(8.0));
    // Half a second of VE8AT's slot (file time 15.0 to 15.5 s) is lost.
    let at = (15.0 * FS) as usize;
    let lost = (0.5 * FS) as usize;
    let mut stored = full[..at].to_vec();
    stored.extend_from_slice(&full[at + lost..]);
    let f = write(&stored, &spec(0), &[(at as u64, lost as u64)]);
    let r = run(&f);
    assert_eq!(r.duration_seconds, DURATION_S);
    assert_eq!(cell(&r, "4U1UN", "20m").state, CellState::Heard);
    let ve8at = cell(&r, "VE8AT", "20m");
    assert_eq!(ve8at.state, CellState::NotCovered, "{ve8at:?}");
    // W6WX's slot starts at 22 s and would end after the recording.
    assert_eq!(cell(&r, "W6WX", "20m").state, CellState::NotCovered);
    // YV5B's slot ended 2 s before the recording started... and began
    // before it: not covered either.
    assert_eq!(cell(&r, "YV5B", "20m").state, CellState::NotCovered);
}

#[test]
fn a_clock_5_s_off_withholds_power_steps() {
    let samples = render(&both_slots(8.0));
    for (shift, late) in [(5, true), (-5, false)] {
        let f = write(&samples, &spec(shift), &[]);
        let r = run(&f);
        assert_eq!(
            r.clock.state,
            ClockState::Mismatch,
            "shift {shift}: {:?}",
            r.clock
        );
        let expected = shift as f64;
        assert!(
            (r.clock.offset_seconds - expected).abs() <= 0.3,
            "shift {shift}: {:?}",
            r.clock
        );
        assert_eq!(r.warnings.len(), 1);
        assert!(r.warnings[0]
            .starts_with("the recording's clock does not match the NCDXF beacon schedule"));
        assert!(r.warnings[0].contains(if late { " late" } else { " early" }));
        for c in &r.cells {
            assert_eq!(c.lowest_step_watts, None, "{c:?}");
            assert_eq!(c.snr_db, None, "{c:?}");
            if c.state == CellState::Heard {
                assert_eq!(c.steps, Some(Steps::Withheld));
                assert_eq!(c.evidence, Some(Evidence::Call));
            }
            for s in &c.slots {
                assert_eq!(s.dash_over_noise_db, [None; 4]);
            }
        }
        // Only one slot is whole inside the shifted recording, and its
        // call decoded; a covered cell without one would read notChecked.
        for c in r.cells.iter().filter(|c| c.band == "20m") {
            assert!(
                matches!(
                    c.state,
                    CellState::Heard | CellState::NotChecked | CellState::NotCovered
                ),
                "{c:?}"
            );
        }
    }
}

/// A header clock a minute off places the slots a minute away from the
/// nominal schedule. With the clock 60 s early the 4U1UN and VE8AT slots
/// belong to the 3-minute mark that falls after the header's end, and they
/// must still be enumerated, covered and credited with their decoded calls.
#[test]
fn a_clock_a_minute_off_still_places_its_slots() {
    let samples = render(&both_slots(8.0));
    for shift in [-60, 60] {
        let f = write(&samples, &spec(shift), &[]);
        let r = run(&f);
        assert_eq!(
            r.clock.state,
            ClockState::Mismatch,
            "shift {shift}: {:?}",
            r.clock
        );
        assert!(
            (r.clock.offset_seconds - shift as f64).abs() <= 0.3,
            "shift {shift}: {:?}",
            r.clock
        );
        for call in ["4U1UN", "VE8AT"] {
            let c = cell(&r, call, "20m");
            assert_eq!(c.state, CellState::Heard, "shift {shift}: {c:?}");
            assert_eq!(c.evidence, Some(Evidence::Call), "shift {shift}: {c:?}");
            assert_eq!(c.steps, Some(Steps::Withheld), "shift {shift}: {c:?}");
            assert_eq!(c.lowest_step_watts, None, "shift {shift}: {c:?}");
        }
    }
}

#[test]
fn a_missing_10_w_dash_makes_the_power_unclear() {
    let mut tx = both_slots(8.0);
    tx[0].dash_db = [Some(0.0), None, Some(-20.0), Some(-30.0)];
    let f = write(&render(&tx), &spec(0), &[]);
    let r = run(&f);
    let c = cell(&r, "4U1UN", "20m");
    assert_eq!(c.state, CellState::Heard, "{c:?}");
    assert_eq!(c.steps, Some(Steps::Unclear), "{c:?}");
    assert_eq!(c.lowest_step_watts, None);
    assert!(!c.slots[0].dash_heard[1], "{c:?}");
    assert!(c.slots[0].dash_heard[2], "{c:?}");
}

#[test]
fn a_missing_100_w_dash_is_not_read_off_the_10_w_dash() {
    // Codex on PR #760: the 100 W dash is lost and the call has faded
    // 20 dB, while the 10, 1 and 0.1 W dashes arrive at their nominal
    // levels for an 8 dB beacon. The 10 W dash is then the loudest window
    // in the locate search, one dash pitch after the 100 W dash's place.
    // Read from there, the dashes would show a clear 10 W; with silence one
    // dash pitch before the located dash, none is read.
    let mut tx = both_slots(8.0);
    tx[0].snr_2500_db = -12.0;
    tx[0].dash_db = [None, Some(10.0), Some(0.0), Some(-10.0)];
    let f = write(&render(&tx), &spec(0), &[]);
    let r = run(&f);
    let c = cell(&r, "4U1UN", "20m");
    assert_ne!(c.steps, Some(Steps::Clear), "{c:?}");
    assert_eq!(c.lowest_step_watts, None, "{c:?}");
    assert_eq!(cell(&r, "VE8AT", "20m").lowest_step_watts, Some(1.0));
}

#[test]
fn a_beacon_near_the_schedule_threshold_still_reads_its_dashes() {
    // At -14 dB the call's end reads about 11 dB one dash pitch before the
    // 100 W dash: under 12 dB, but within 15 dB of the dash, so the dashes
    // are still read and the schedule match stands.
    let f = write(&render(&both_slots(-14.0)), &spec(0), &[]);
    let r = run(&f);
    let c = cell(&r, "4U1UN", "20m");
    assert_eq!(c.state, CellState::Heard, "{c:?}");
    assert_eq!(c.evidence, Some(Evidence::Schedule), "{c:?}");
    assert_eq!(c.lowest_step_watts, Some(100.0), "{c:?}");
}

#[test]
fn a_weak_beacon_is_heard_by_schedule_match() {
    let f = write(&render(&both_slots(-10.0)), &spec(0), &[]);
    let r = run(&f);
    assert_eq!(r.clock.state, ClockState::Unverified, "{:?}", r.clock);
    assert_eq!(r.clock.decoded_calls, 0);
    let c = cell(&r, "4U1UN", "20m");
    assert_eq!(c.state, CellState::Heard, "{c:?}");
    assert_eq!(c.evidence, Some(Evidence::Schedule), "{c:?}");
    assert_eq!(c.lowest_step_watts, Some(100.0), "{c:?}");
    let snr = c.snr_db.expect("snr");
    assert!((snr + 10.0).abs() <= 1.5, "{snr}");
}

#[test]
fn small_clock_and_frequency_errors_are_absorbed() {
    let mut tx = both_slots(8.0);
    for t in &mut tx {
        t.offset_hz = OFFSET_HZ + 300.0;
    }
    // The header says the recording started 1 s later than it did, so the
    // beacons appear 1 s late.
    let f = write(&render(&tx), &spec(1), &[]);
    let r = run(&f);
    assert_eq!(r.clock.state, ClockState::Matches, "{:?}", r.clock);
    assert!((r.clock.offset_seconds - 1.0).abs() <= 0.2, "{:?}", r.clock);
    let c = cell(&r, "4U1UN", "20m");
    assert_eq!(c.state, CellState::Heard, "{c:?}");
    assert_eq!(c.evidence, Some(Evidence::Call), "{c:?}");
    assert_eq!(c.lowest_step_watts, Some(1.0), "{c:?}");
    let f_hz = c.slots[0].freq_hz.expect("freq");
    assert!((f_hz - 14_100_300.0).abs() < 2.0, "{f_hz}");
}

/// Reads `[a, b]` seconds of `x` (at `fs`) through a downconverter to the
/// tone at `offset_hz` and the meter.
fn reading(x: &[Complex32], fs: f64, offset_hz: f64, a: f64, b: f64, search: f64) -> f64 {
    let mut dc = Downconverter::new(fs, offset_hz, 1_305.0).expect("downconverter");
    let mut out = Vec::new();
    dc.push(x, &mut out);
    let fo = dc.fs_out();
    let ia = ((a + dc.group_delay_s()) * fo).round() as usize;
    let ib = ((b + dc.group_delay_s()) * fo).round() as usize;
    ToneMeter::new()
        .reading(&out[ia..ib], fo, 0.0, search)
        .expect("reading")
        .peak_over_noise_db
}

#[test]
fn tone_reading_tracks_the_generator_snr() {
    let offset_db = snr_2500_offset_db(0.8);
    for fs in [24_000.0, 192_000.0] {
        for snr in [-10.0f32, 0.0, 8.0, 25.0] {
            // The 100 W dash is a steady 1 s tone at the call's level.
            let t = Transmission {
                call: "4U1UN".to_string(),
                start_s: 0.5,
                offset_hz: OFFSET_HZ,
                snr_2500_db: snr,
                dash_db: NOMINAL_DASH_DB,
            };
            let x = beacon::render(&[t], fs, 6.0, SEED);
            let dash0 = 0.5 + manta_spot::ncdxf::first_dash_offset_s("4U1UN").unwrap();
            let db = reading(&x, fs, OFFSET_HZ, dash0 + 0.1, dash0 + 0.9, 705.0);
            let got = db - offset_db;
            assert!(
                (got - f64::from(snr)).abs() <= 1.0,
                "fs {fs} snr {snr}: read {got:.2}"
            );
        }
    }
}

#[test]
fn noise_alone_stays_below_the_thresholds() {
    let x = beacon::render(&[], FS, 81.0, SEED);
    let mut dc = Downconverter::new(FS, OFFSET_HZ, 1_305.0).expect("downconverter");
    let mut out = Vec::new();
    dc.push(&x, &mut out);
    let fo = dc.fs_out();
    let n = (0.8 * fo).round() as usize;
    let mut meter = ToneMeter::new();
    let (mut wide_max, mut narrow_max) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for w in 0..100 {
        let start = (fo as usize) / 10 + w * n;
        let win = &out[start..start + n];
        let wide = meter.reading(win, fo, 0.0, 705.0).expect("wide");
        let narrow = meter.reading(win, fo, 0.0, 2.0).expect("narrow");
        wide_max = wide_max.max(wide.peak_over_noise_db);
        narrow_max = narrow_max.max(narrow.peak_over_noise_db);
    }
    assert!(wide_max < 15.0, "{wide_max}");
    assert!(narrow_max < 12.0, "{narrow_max}");
}
