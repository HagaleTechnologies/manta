//! Receiver gain observations and a conservative, deterministic LNA selector.
//!
//! A row is an independent, settled capture. Callers must count rails on wire
//! samples and latch overload notifications throughout the capture interval.
use crate::check::summarize_floor;
use manta_dsp::channelizer::{power_db, Channelizer};
use manta_dsp::decimate::Decimator;
use manta_dsp::floor::FloorBank;
use num_complex::Complex32;

/// Delivered seconds discarded after a gain change before measuring.
pub const SETTLE_SECONDS: u64 = 1;
/// Independent one-second floor estimates measured per gain state.
pub const FLOOR_WINDOWS: usize = 3;
/// Highest rate channelized directly; faster streams are decimated first.
const MAX_CHANNELIZED_RATE_HZ: f64 = 192_000.0;
/// Half-width of the measured slice around the tune.
const SLICE_HALF_WIDTH_HZ: f64 = 48_000.0;
/// Channels dropped on each side of DC and at each edge of the slice.
const GUARD_CHANNELS: usize = 2;

/// Channel-floor capture for one gain state on delivered IQ.
///
/// The first [`SETTLE_SECONDS`] of samples are discarded. The next
/// [`FLOOR_WINDOWS`] one-second windows each feed an independent floor bank
/// through one continuous channelizer. Every state measured at one centre
/// uses the same eligible channels: the source passband, the band
/// allocation and ±48 kHz around the tune, less the two channels nearest
/// each side of DC and two at each edge. Digital peak and rails are not
/// measured here; count them on wire IQ with [`DigitalLevel`].
pub struct FloorCapture {
    decimator: Option<Decimator>,
    channelizer: Channelizer,
    eligible: Vec<usize>,
    settle_samples: u64,
    window_samples: u64,
    consumed: u64,
    bank: FloorBank,
    db: Vec<f64>,
    window_power: f64,
    window_hops: usize,
    floors: Vec<f64>,
    failed: Option<&'static str>,
}

impl FloorCapture {
    /// `passband_hz` is the source's trusted RF passband as offsets from
    /// `center_hz`; `allocation_hz` is the target band's absolute bounds.
    pub fn new(
        fs: f64,
        center_hz: f64,
        passband_hz: (f64, f64),
        allocation_hz: (f64, f64),
    ) -> Result<Self, String> {
        if !(fs.is_finite() && fs > 0.0 && center_hz.is_finite()) {
            return Err(format!("invalid stream rate {fs} or centre {center_hz}"));
        }
        // f64::max/min skip a NaN operand, which would silently widen the slice.
        let ordered = |(lo, hi): (f64, f64)| lo.is_finite() && hi.is_finite() && lo < hi;
        if !ordered(passband_hz) || !ordered(allocation_hz) {
            return Err(format!(
                "invalid passband {} to {} Hz or band allocation {} to {} Hz",
                passband_hz.0, passband_hz.1, allocation_hz.0, allocation_hz.1
            ));
        }
        let mut factor = 1usize;
        while fs / factor as f64 > MAX_CHANNELIZED_RATE_HZ {
            factor *= 2;
        }
        let (decimator, fs_out, trusted) = if factor > 1 {
            let d = Decimator::new(fs, factor)?;
            let (fs_out, half) = (d.fs_out(), d.trusted_half_bandwidth_hz());
            (Some(d), fs_out, half)
        } else {
            (None, fs, fs / 2.0)
        };
        let channelizer = Channelizer::new(fs_out, center_hz)?;
        let spacing = fs_out / channelizer.n_channels() as f64;
        let lo = passband_hz
            .0
            .max(-trusted)
            .max(-SLICE_HALF_WIDTH_HZ)
            .max(allocation_hz.0 - center_hz);
        let hi = passband_hz
            .1
            .min(trusted)
            .min(SLICE_HALF_WIDTH_HZ)
            .min(allocation_hz.1 - center_hz);
        let mut offsets: Vec<(f64, usize)> = (0..channelizer.n_channels())
            .map(|k| (channelizer.channel_freq_hz(k) - center_hz, k))
            .filter(|&(offset, _)| offset >= lo && offset < hi)
            .filter(|&(offset, _)| offset.abs() > (GUARD_CHANNELS as f64 + 0.5) * spacing)
            .collect();
        offsets.sort_by(|a, b| a.0.total_cmp(&b.0));
        if offsets.len() <= 2 * GUARD_CHANNELS {
            return Err("the measured slice contains no channels".to_owned());
        }
        let eligible = offsets[GUARD_CHANNELS..offsets.len() - GUARD_CHANNELS]
            .iter()
            .map(|&(_, k)| k)
            .collect();
        let n = channelizer.n_channels();
        Ok(Self {
            decimator,
            channelizer,
            eligible,
            settle_samples: (SETTLE_SECONDS as f64 * fs_out).ceil() as u64,
            window_samples: fs_out.ceil() as u64,
            consumed: 0,
            bank: FloorBank::new(n),
            db: vec![0.0; n],
            window_power: 0.0,
            window_hops: 0,
            floors: Vec::with_capacity(FLOOR_WINDOWS),
            failed: None,
        })
    }

    /// Whether all windows were measured or the capture failed.
    pub fn is_complete(&self) -> bool {
        self.failed.is_some() || self.floors.len() == FLOOR_WINDOWS
    }

    /// Feed delivered IQ. Nonfinite samples fail the capture.
    pub fn push(&mut self, samples: &[Complex32]) {
        if self.is_complete() {
            return;
        }
        if samples
            .iter()
            .any(|s| !s.re.is_finite() || !s.im.is_finite())
        {
            self.failed = Some("nonfinite IQ sample");
            return;
        }
        let decimated;
        let mut rest = match self.decimator.as_mut() {
            Some(d) => {
                decimated = d.process(samples);
                &decimated[..]
            }
            None => samples,
        };
        while !rest.is_empty() && !self.is_complete() {
            let measuring = self.consumed >= self.settle_samples;
            let boundary = if measuring {
                let into = (self.consumed - self.settle_samples) % self.window_samples;
                self.window_samples - into
            } else {
                self.settle_samples - self.consumed
            };
            let take = rest.len().min(boundary as usize);
            let (chunk, tail) = rest.split_at(take);
            rest = tail;
            for hop in self.channelizer.process(chunk) {
                if !measuring {
                    continue;
                }
                if hop.power.iter().any(|p| !p.is_finite()) {
                    self.failed = Some("nonfinite channel power");
                    return;
                }
                for (value, &power) in self.db.iter_mut().zip(&hop.power) {
                    *value = power_db(power);
                }
                self.window_power += self
                    .eligible
                    .iter()
                    .map(|&k| f64::from(hop.power[k]))
                    .sum::<f64>();
                self.window_hops += 1;
                self.bank.update(&self.db, &hop.power);
            }
            self.consumed += take as u64;
            if measuring && take as u64 == boundary {
                self.close_window();
            }
        }
    }

    fn close_window(&mut self) {
        if self.window_hops == 0 || self.window_power <= 0.0 {
            self.failed = Some("no signal power in a measurement window");
            return;
        }
        self.floors
            .push(summarize_floor(&self.bank, &self.eligible).median);
        self.bank = FloorBank::new(self.channelizer.n_channels());
        self.window_power = 0.0;
        self.window_hops = 0;
    }

    /// The window floors' median and spread (max minus min), once complete.
    pub fn floor(&self) -> Result<(f64, f64), &'static str> {
        if let Some(reason) = self.failed {
            return Err(reason);
        }
        if self.floors.len() < FLOOR_WINDOWS {
            return Err("too few samples for a floor measurement");
        }
        let mut floors = self.floors.clone();
        floors.sort_by(f64::total_cmp);
        Ok((
            floors[FLOOR_WINDOWS / 2],
            floors[FLOOR_WINDOWS - 1] - floors[0],
        ))
    }

    /// Build the selector's row. An incomplete or failed capture yields a
    /// nonfinite floor, which the selector treats as untrustworthy.
    pub fn into_row(self, state: u32, level: DigitalLevel, overloaded: Option<bool>) -> GainRow {
        let (floor_dbfs, floor_spread_db) = self.floor().unwrap_or((f64::NAN, f64::NAN));
        GainRow {
            state,
            floor_dbfs,
            floor_spread_db,
            level,
            overloaded,
        }
    }
}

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
    // Flat means every measured floor lies within 1 dB of every other one,
    // not merely within 1 dB of the plateau (which admits a 2 dB spread).
    let lowest = rows
        .iter()
        .map(|r| r.floor_dbfs)
        .fold(f64::INFINITY, f64::min);
    let highest = rows
        .iter()
        .map(|r| r.floor_dbfs)
        .fold(f64::NEG_INFINITY, f64::max);
    if highest - lowest <= 1.0 {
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
