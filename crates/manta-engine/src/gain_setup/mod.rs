//! Receiver gain observations and a conservative, deterministic LNA selector.
//!
//! A row is an independent, settled capture. Callers must count rails on wire
//! samples and latch overload notifications throughout the capture interval.
use num_complex::Complex32;

/// Raw digital level over a capture window, before resampling or conditioning.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DigitalLevel {
    pub peak_component: f32,
    pub full_scale_pairs: u64,
    pub samples: u64,
}

impl DigitalLevel {
    /// Component-wise wire-format full scale, shared with daemon diagnostics.
    pub fn is_full_scale(sample: Complex32) -> bool {
        sample.re.abs() >= 0.9999 || sample.im.abs() >= 0.9999
    }

    pub fn observe(&mut self, samples: &[Complex32]) -> Result<(), &'static str> {
        for sample in samples {
            if !sample.re.is_finite() || !sample.im.is_finite() {
                return Err("nonfinite IQ sample");
            }
            let peak = sample.re.abs().max(sample.im.abs());
            self.peak_component = self.peak_component.max(peak);
            self.full_scale_pairs += u64::from(Self::is_full_scale(*sample));
            self.samples += 1;
        }
        Ok(())
    }

    pub fn headroom_db(self) -> Option<f64> {
        (self.samples > 0 && self.peak_component > 0.0)
            .then(|| (-20.0 * f64::from(self.peak_component).log10()).max(0.0))
    }
}

/// The median of three independent one-second floor estimates is recorded in
/// `floor_dbfs`; spread and repeat checks are performed by the capture path.
#[derive(Debug, Clone, Copy)]
pub struct GainRow {
    pub state: u32,
    pub floor_dbfs: f64,
    pub floor_spread_db: f64,
    pub level: DigitalLevel,
    /// `None` means the receiver did not establish telemetry after this state
    /// was applied. `true` latches any overload during the capture interval.
    pub overloaded: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GainChoice {
    pub state: u32,
    pub floor_dbfs: f64,
    pub band_above_receiver_db: f64,
    pub headroom_db: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GainOutcome {
    Choice(GainChoice),
    Flat,
    NoSafeState,
    Unreliable,
}

fn trustworthy(row: &GainRow) -> bool {
    row.floor_dbfs.is_finite()
        && row.floor_dbfs > -139.5
        && row.floor_spread_db.is_finite()
        && (0.0..=1.0).contains(&row.floor_spread_db)
        && row.level.samples > 0
        && row.level.peak_component.is_finite()
        && row.level.peak_component > 0.0
}

fn safe(row: &GainRow) -> bool {
    trustworthy(row) && row.level.full_scale_pairs == 0 && row.overloaded == Some(false)
}

/// Pick the least gain (largest state) no more than 2 dB below the clean
/// high-gain floor, provided band power is at least receiver power.
/// Rows may arrive in any order; state numbers are ordered explicitly.
pub fn select_gain(rows: &[GainRow], baseline_repeat_dbfs: f64) -> GainOutcome {
    if rows.len() < 2 || rows.len() > 32 || rows.iter().any(|r| !trustworthy(r)) {
        return GainOutcome::Unreliable;
    }
    let mut rows = rows.to_vec();
    rows.sort_by_key(|r| std::cmp::Reverse(r.state));
    if rows.windows(2).any(|w| w[0].state == w[1].state) {
        return GainOutcome::Unreliable;
    }
    let baseline = &rows[0..2];
    if !baseline_repeat_dbfs.is_finite()
        || (baseline_repeat_dbfs - baseline[0].floor_dbfs).abs() > 1.0
        || baseline.iter().any(|r| !safe(r))
        || (baseline[0].floor_dbfs - baseline[1].floor_dbfs).abs() > 1.0
    {
        return GainOutcome::Unreliable;
    }
    let plateau = 10.0
        * ((10f64.powf(baseline[0].floor_dbfs / 10.0) + 10f64.powf(baseline[1].floor_dbfs / 10.0))
            / 2.0)
            .log10();
    if rows.iter().all(|r| (r.floor_dbfs - plateau).abs() <= 1.0) {
        return GainOutcome::Flat;
    }
    let Some(reference) = rows.iter().rev().find(|r| safe(r)) else {
        return GainOutcome::NoSafeState;
    };
    let reference_floor = reference.floor_dbfs;
    let eligible = rows.iter().find(|r| {
        safe(r)
            && r.floor_dbfs >= reference_floor - 2.0
            && r.floor_dbfs - plateau >= 10.0 * 2f64.log10()
    });
    match eligible {
        Some(row) => {
            let delta = row.floor_dbfs - plateau;
            let band_db = 10.0 * (10f64.powf(delta / 10.0) - 1.0).log10();
            GainOutcome::Choice(GainChoice {
                state: row.state,
                floor_dbfs: row.floor_dbfs,
                band_above_receiver_db: band_db,
                headroom_db: row.level.headroom_db().unwrap_or(0.0),
            })
        }
        None if rows.iter().any(|r| {
            r.floor_dbfs >= reference_floor - 2.0
                && r.floor_dbfs - plateau >= 10.0 * 2f64.log10()
                && !safe(r)
        }) =>
        {
            GainOutcome::NoSafeState
        }
        None => GainOutcome::Unreliable,
    }
}

#[cfg(test)]
mod tests;
