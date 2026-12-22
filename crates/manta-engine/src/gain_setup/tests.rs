use super::*;

fn row(state: u32, floor: f64) -> GainRow {
    GainRow {
        state,
        floor_dbfs: floor,
        floor_spread_db: 0.2,
        level: DigitalLevel {
            peak_component: 0.25,
            full_scale_pairs: 0,
            samples: 96_000,
        },
        overloaded: Some(false),
    }
}

#[test]
fn selects_lowest_gain_near_clean_reference() {
    let mut rows = vec![
        row(6, -112.0),
        row(5, -112.0),
        row(4, -110.0),
        row(3, -107.0),
        row(2, -104.0),
        row(1, -103.0),
        row(0, -103.0),
    ];
    let expected = GainOutcome::Choice(GainChoice {
        state: 2,
        floor_dbfs: -104.0,
        band_above_receiver_db: 10.0 * (10f64.powf(0.8) - 1.0).log10(),
        headroom_db: -20.0 * 0.25f64.log10(),
    });
    assert_eq!(select_gain(&rows, -112.0), expected);
    rows[6].overloaded = Some(true);
    rows[5].level.full_scale_pairs = 1;
    assert_eq!(select_gain(&rows, -112.0), expected);
}

#[test]
fn flat_or_missing_plateau_yields_no_pick() {
    let rows = [
        row(3, -112.0),
        row(2, -112.0),
        row(1, -111.7),
        row(0, -111.5),
    ];
    assert_eq!(select_gain(&rows, -112.0), GainOutcome::Flat);
    let mut missing = rows;
    missing[0].overloaded = None;
    assert_eq!(select_gain(&missing, -112.0), GainOutcome::Unreliable);
    assert_eq!(select_gain(&rows, -110.0), GainOutcome::Unreliable);
}

#[test]
fn measures_floor_and_digital_headroom_separately() {
    let mut level = DigitalLevel::default();
    level
        .observe(&[Complex32::new(0.25, 0.0), Complex32::new(0.0, -1.0)])
        .unwrap();
    assert_eq!(level.full_scale_pairs, 1);
    assert_eq!(level.headroom_db(), Some(0.0));
    assert!(level.observe(&[Complex32::new(f32::NAN, 0.0)]).is_err());
}

#[test]
fn uncertain_and_unsafe_rows_cannot_be_recommended() {
    assert_eq!(
        select_gain(&[row(0, -103.0)], -103.0),
        GainOutcome::Unreliable
    );
    let mut rows = [
        row(3, -112.0),
        row(2, -112.0),
        row(1, -105.0),
        row(0, -103.0),
    ];
    rows[2].overloaded = Some(true);
    rows[3].level.full_scale_pairs = 1;
    assert_eq!(select_gain(&rows, -112.0), GainOutcome::NoSafeState);
    rows[2].overloaded = None;
    assert_eq!(select_gain(&rows, -112.0), GainOutcome::NoSafeState);
    rows[1].floor_spread_db = 1.01;
    assert_eq!(select_gain(&rows, -112.0), GainOutcome::Unreliable);
    rows[1].floor_spread_db = 0.0;
    rows[1].floor_dbfs = f64::NAN;
    assert_eq!(select_gain(&rows, -112.0), GainOutcome::Unreliable);
}

#[test]
fn digital_level_rejects_silence_and_counts_component_threshold() {
    let mut level = DigitalLevel::default();
    assert_eq!(level.headroom_db(), None);
    level.observe(&[Complex32::new(0.0, 0.0)]).unwrap();
    assert_eq!(level.headroom_db(), None);
    level.observe(&[Complex32::new(0.9998, 0.0)]).unwrap();
    assert_eq!(level.full_scale_pairs, 0);
    level.observe(&[Complex32::new(0.0, -0.9999)]).unwrap();
    assert_eq!(level.full_scale_pairs, 1);
}

#[test]
fn a_floor_spread_over_one_db_is_not_flat() {
    // Each floor is within 1 dB of the -112 dBFS plateau, but the floors
    // span 1.8 dB, so the sweep is not flat and earns no antenna advice.
    let rows = [
        row(3, -112.0),
        row(2, -112.0),
        row(1, -112.9),
        row(0, -111.1),
    ];
    assert_eq!(select_gain(&rows, -112.0), GainOutcome::Unreliable);
}

/// Seeded complex Gaussian noise at `rms` per component plus an optional
/// carrier at `tone_hz`, deterministic across runs.
fn noise(fs: f64, seconds: f64, rms: f32, tone_hz: f64, seed: u64) -> Vec<Complex32> {
    let mut state = seed | 1;
    let mut uniform = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    };
    (0..(fs * seconds) as usize)
        .map(|n| {
            let r = (-2.0 * uniform().ln()).sqrt();
            let theta = std::f64::consts::TAU * uniform();
            let phase = std::f64::consts::TAU * tone_hz * n as f64 / fs;
            let tone = if tone_hz == 0.0 { 0.0 } else { 0.1 };
            Complex32::new(
                (rms as f64 * r * theta.cos() + tone * phase.cos()) as f32,
                (rms as f64 * r * theta.sin() + tone * phase.sin()) as f32,
            )
        })
        .collect()
}

fn capture(fs: f64, samples: &[Complex32]) -> FloorCapture {
    let mut capture = FloorCapture::new(
        fs,
        1_825_000.0,
        (-fs / 2.0, fs / 2.0),
        (1_800_000.0, 2_000_000.0),
    )
    .unwrap();
    for chunk in samples.chunks(4096) {
        capture.push(chunk);
    }
    capture
}

#[test]
fn floor_capture_settles_then_measures_three_windows() {
    let fs = 96_000.0;
    let quiet = capture(fs, &noise(fs, 4.2, 0.001, 0.0, 7));
    assert!(quiet.is_complete());
    let (quiet_floor, spread) = quiet.floor().unwrap();
    assert!(spread < 0.5, "spread {spread}");
    // 9 dB more noise power raises the channel floor by about 9 dB, and a
    // strong carrier in the slice leaves the median floor alone.
    let louder = capture(fs, &noise(fs, 4.2, 0.001 * 10f32.powf(0.45), 3_000.0, 11));
    let (loud_floor, _) = louder.floor().unwrap();
    assert!(
        ((loud_floor - quiet_floor) - 9.0).abs() < 0.5,
        "{quiet_floor} {loud_floor}"
    );
    // Under 1 s settle plus 3 s measurement is incomplete.
    let short = capture(fs, &noise(fs, 3.5, 0.001, 0.0, 7));
    assert!(!short.is_complete());
    assert!(short.floor().is_err());
    let row = short.into_row(3, DigitalLevel::default(), Some(false));
    assert!(row.floor_dbfs.is_nan());
}

#[test]
fn floor_capture_rejects_silence_and_nonfinite_samples() {
    let fs = 96_000.0;
    let silent = capture(fs, &vec![Complex32::new(0.0, 0.0); 96_000 * 5]);
    assert!(silent.floor().is_err());
    let mut bad = noise(fs, 4.2, 0.001, 0.0, 3);
    bad[200_000].re = f32::NAN;
    assert!(capture(fs, &bad).floor().is_err());
}

#[test]
fn floor_capture_decimates_fast_streams_to_the_same_floor() {
    let slow = capture(96_000.0, &noise(96_000.0, 4.2, 0.001, 0.0, 5));
    // Four times the rate and the same density: same per-channel floor
    // after the power-of-two decimator, within the estimator's spread.
    let fast = capture(384_000.0, &noise(384_000.0, 4.2, 0.002, 0.0, 9));
    let (slow_floor, _) = slow.floor().unwrap();
    let (fast_floor, _) = fast.floor().unwrap();
    assert!(
        (slow_floor - fast_floor).abs() < 1.0,
        "{slow_floor} {fast_floor}"
    );
}

#[test]
fn floor_capture_rejects_nonfinite_or_reversed_bounds() {
    let new = |passband, allocation| FloorCapture::new(96_000.0, 1_825_000.0, passband, allocation);
    assert!(new((-48_000.0, 48_000.0), (1_800_000.0, 2_000_000.0)).is_ok());
    assert!(new((-48_000.0, 48_000.0), (f64::NAN, 2_000_000.0)).is_err());
    assert!(new((f64::NAN, 48_000.0), (1_800_000.0, 2_000_000.0)).is_err());
    assert!(new((48_000.0, -48_000.0), (1_800_000.0, 2_000_000.0)).is_err());
    assert!(new((-48_000.0, 48_000.0), (2_000_000.0, 1_800_000.0)).is_err());
}
