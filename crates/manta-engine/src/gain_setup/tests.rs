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
