//! MAN-734: narrowband tone meter. Reads one steady carrier in a chosen
//! window against the noise beside it, for `manta beacons`' power dashes.
//!
//! Two parts:
//! - [`Downconverter`] mixes a chosen offset to DC with an f64 NCO and
//!   decimates with the `decimate` module's halfband stages while the
//!   search window plus its noise bins still fits, the same stage rule as
//!   [`crate::carrier::CarrierEstimator`].
//! - [`ToneMeter`] Hann-windows one window of any length, zero-pads it to
//!   at least 4x, and reports the strongest bin inside a search window over
//!   the mean noise bin power 150 to 600 Hz either side of that peak.
//!
//! It is separate from `carrier` on purpose: the carrier estimator cuts
//! fixed back-to-back 1 s segments and floors each one on its search
//! window's median, which is right for calibrating a frequency but not for
//! measuring the level of a 1 s dash at a time the caller chooses. This
//! meter takes any window, and its noise floor sits beside the peak, so a
//! wide search window holding the carrier does not raise its own floor.
//! `CarrierEstimator` is unchanged, so `manta calibrate`'s output cannot
//! move.
//!
//! Calibration: for a steady complex tone of power `A²` in complex white
//! noise of power `σ²` spread over `fs`, the Hann window's peak bin holds
//! `A²(Σw)² = A²N²/4` and a noise bin `σ²Σw² = 3Nσ²/8`, so the reading is
//! `(A²/σ²)·2N/3`. With `N = T·fs` and the SNR in 2500 Hz
//! `A²/(σ²·2500/fs)`, the reading in dB is the SNR plus
//! [`snr_2500_offset_db`]`(T) = 10·log10(2500·T·2/3)`. Decimation keeps the
//! noise density, so this holds at any output rate.
//!
//! Fully deterministic: sequential f64 sums, ascending scans with strict
//! `>` (ties keep the lowest frequency), no hashing, no parallelism.

use crate::channelizer::interpolate_offset;
use crate::decimate::{design_halfband, HalfbandStage, HALFBAND_TAPS};
use coppa_dsp::fft::FftProcessor;
use num_complex::Complex32;
use std::collections::BTreeMap;
use std::f64::consts::{LN_2, PI};

/// Noise bins start this far from the peak, Hz: outside the main lobe of
/// any window this meter is used with, and outside a keyed carrier's
/// sidebands.
pub const NOISE_INNER_HZ: f64 = 150.0;
/// Noise bins end this far from the peak, Hz.
pub const NOISE_OUTER_HZ: f64 = 600.0;

/// Fewest noise bins a reading needs.
const MIN_NOISE_BINS: usize = 64;

/// A halfband stage is inserted only while the whole window sits inside
/// this fraction of that stage's input rate (as in `carrier`).
const STAGE_PASSBAND_FRACTION: f64 = 0.2;

/// What a [`ToneMeter::reading`] of a steady tone at SNR `s` dB in 2500 Hz
/// reads, minus `s`, for a `window_s`-second Hann window:
/// `10·log10(2500·window_s·2/3)`. 31.25 dB for 0.8 s.
pub fn snr_2500_offset_db(window_s: f64) -> f64 {
    10.0 * (2500.0 * window_s * 2.0 / 3.0).log10()
}

/// Mixes `offset_hz` to DC and decimates; see the module docs.
pub struct Downconverter {
    fs: f64,
    /// NCO cycles per input sample (`offset_hz / fs`).
    cycles_per_sample: f64,
    /// Absolute index of the next input sample, for the NCO phase.
    index: u64,
    stages: Vec<HalfbandStage>,
    fs_out: f64,
}

impl Downconverter {
    /// `fs`: input rate, Hz; `offset_hz`: the frequency (from the input's
    /// centre) moved to DC; `half_width_hz`: how far either side of it the
    /// output must stay in the decimators' flat passband.
    ///
    /// Errors when `fs` is not finite and positive, `offset_hz` is not
    /// finite, `half_width_hz` is not finite and positive, or
    /// `offset_hz ± half_width_hz` reaches past `±fs/2`.
    pub fn new(fs: f64, offset_hz: f64, half_width_hz: f64) -> Result<Self, String> {
        if !fs.is_finite() || fs <= 0.0 {
            return Err(format!("sample rate {fs} must be finite and positive"));
        }
        if !offset_hz.is_finite() {
            return Err(format!("offset {offset_hz} must be finite"));
        }
        if !half_width_hz.is_finite() || half_width_hz <= 0.0 {
            return Err(format!(
                "half-width {half_width_hz} Hz must be finite and positive"
            ));
        }
        if offset_hz.abs() + half_width_hz > fs / 2.0 {
            return Err(format!(
                "window {offset_hz} ± {half_width_hz} Hz exceeds the ±{} Hz passband",
                fs / 2.0
            ));
        }
        let taps = design_halfband(HALFBAND_TAPS);
        let mut stages = Vec::new();
        let mut fs_out = fs;
        while STAGE_PASSBAND_FRACTION * fs_out >= half_width_hz {
            stages.push(HalfbandStage::new(taps.clone()));
            fs_out /= 2.0;
        }
        Ok(Downconverter {
            fs,
            cycles_per_sample: offset_hz / fs,
            index: 0,
            stages,
            fs_out,
        })
    }

    /// Feed input at the construction rate; append the decimated output.
    pub fn push(&mut self, iq: &[Complex32], out: &mut Vec<Complex32>) {
        let mut cur: Vec<Complex32> = Vec::with_capacity(iq.len());
        for &x in iq {
            let cycles = (self.cycles_per_sample * self.index as f64).fract();
            let (s, c) = (-2.0 * PI * cycles).sin_cos();
            let (re, im) = (x.re as f64, x.im as f64);
            cur.push(Complex32::new(
                (re * c - im * s) as f32,
                (re * s + im * c) as f32,
            ));
            self.index += 1;
        }
        for stage in &mut self.stages {
            cur = stage.process(&cur);
        }
        out.extend_from_slice(&cur);
    }

    /// The output rate, Hz.
    pub fn fs_out(&self) -> f64 {
        self.fs_out
    }

    /// Input samples per output sample.
    pub fn decimation(&self) -> usize {
        1usize << self.stages.len()
    }

    /// The halfband chain's delay, seconds. Output sample `k` (counted from
    /// construction or the last reset) is the filtered input centred at
    /// `k·decimation()/fs - group_delay_s()` seconds after the first input
    /// sample pushed since then.
    pub fn group_delay_s(&self) -> f64 {
        let half = (HALFBAND_TAPS - 1) as f64 / 2.0;
        let mut rate = self.fs;
        let mut delay = 0.0;
        for _ in &self.stages {
            delay += half / rate;
            rate /= 2.0;
        }
        delay
    }

    /// Clear every stage's history and decimation phase, and set the NCO
    /// to absolute input sample `input_index` (phase `-2π·offset·index/fs`),
    /// so output after an input gap never mixes pre-gap samples and the
    /// carrier's phase stays tied to the recording's clock.
    pub fn reset_at(&mut self, input_index: u64) {
        for stage in &mut self.stages {
            stage.reset();
        }
        self.index = input_index;
    }

    /// [`Self::reset_at`] input sample 0.
    pub fn reset(&mut self) {
        self.reset_at(0);
    }
}

/// MAN-674: renders complex baseband `z` as real audio at twice its rate:
/// interpolate by 2 with the halfband taps, shift up by a quarter of the new
/// rate, keep the real part. A tone at `f` Hz in `z` (sampled at `fs`)
/// reads at `fs/2 + f` Hz in the `2·z.len()` samples returned (sampled at
/// `2·fs`), so a 1500 Hz clip becomes 3000 Hz audio with its centre at
/// 750 Hz. Content within the halfband's passband (about `±0.45·fs/2`) stays
/// on its own side of the audio's centre; the zero-stuffing image is
/// filtered out. Output sample `m` is aligned with input sample `m/2` (the
/// filter is applied centred, with zeros past either end). Unscaled: the
/// caller chooses the audio's gain. Sequential f64 sums, so two calls give
/// identical output.
pub fn to_real_audio(z: &[Complex32]) -> Vec<f32> {
    let taps = design_halfband(HALFBAND_TAPS);
    let centre = (taps.len() - 1) / 2;
    let n_out = 2 * z.len();
    let mut out = Vec::with_capacity(n_out);
    for m in 0..n_out {
        // Interpolated sample m: 2·Σ_j h[j]·u[m + centre - j], where the
        // zero-stuffed u holds z[k] at 2k and zero at odd indices.
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (j, &h) in taps.iter().enumerate() {
            let Some(idx) = (m + centre).checked_sub(j) else {
                break;
            };
            if idx % 2 != 0 {
                continue;
            }
            if let Some(x) = z.get(idx / 2) {
                re += f64::from(h) * f64::from(x.re);
                im += f64::from(h) * f64::from(x.im);
            }
        }
        let (re, im) = (2.0 * re, 2.0 * im);
        // Multiply by e^{jπm/2} (= j^m) and keep the real part.
        let v = match m % 4 {
            0 => re,
            1 => -im,
            2 => -re,
            _ => im,
        };
        out.push(v as f32);
    }
    out
}

/// One window's strongest tone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToneReading {
    /// The peak's frequency, Hz, in the frame of the samples read
    /// (interpolated between bins).
    pub offset_hz: f64,
    /// The peak bin's power over the mean noise bin power, dB.
    pub peak_over_noise_db: f64,
}

/// Reads windows of any length; caches one FFT plan per size.
#[derive(Default)]
pub struct ToneMeter {
    ffts: BTreeMap<usize, FftProcessor>,
}

impl ToneMeter {
    pub fn new() -> Self {
        Self::default()
    }

    /// The strongest bin within `centre_hz ± search_half_width_hz` of `x`
    /// (sampled at `fs`), over the mean power of the bins
    /// [`NOISE_INNER_HZ`] to [`NOISE_OUTER_HZ`] either side of it. The
    /// noise is the median bin power divided by ln 2, the mean of an
    /// exponential distribution, so the peak's own sidebands and a stray
    /// carrier among the noise bins barely move it.
    ///
    /// `None` when `x` is empty, `fs` is not finite and positive, the
    /// search window holds no bin, or fewer than 64 noise bins lie inside
    /// `±fs/2`.
    pub fn reading(
        &mut self,
        x: &[Complex32],
        fs: f64,
        centre_hz: f64,
        search_half_width_hz: f64,
    ) -> Option<ToneReading> {
        let n = x.len();
        if n == 0 || !fs.is_finite() || fs <= 0.0 || !search_half_width_hz.is_finite() {
            return None;
        }
        let m = (4 * n).next_power_of_two();
        let fft = self.ffts.entry(m).or_insert_with(|| FftProcessor::new(m));
        let mut buf = vec![Complex32::new(0.0, 0.0); m];
        for (i, (b, &s)) in buf.iter_mut().zip(x).enumerate() {
            let w = 0.5 - 0.5 * (2.0 * PI * (i as f64 + 0.5) / n as f64).cos();
            *b = s * w as f32;
        }
        let spec = fft.forward(&buf);
        let mi = m as i64;
        let bin_hz = fs / m as f64;
        let power = |k: i64| spec[k.rem_euclid(mi) as usize].norm_sqr();
        let freq = |k: i64| k as f64 * bin_hz;

        // Signed bins from -m/2 (at -fs/2) up to m/2 - 1, ascending.
        let lo = ((centre_hz - search_half_width_hz) / bin_hz).ceil() as i64;
        let hi = ((centre_hz + search_half_width_hz) / bin_hz).floor() as i64;
        let lo = lo.max(-mi / 2);
        let hi = hi.min(mi / 2 - 1);
        let mut best: Option<(i64, f64)> = None;
        for k in lo..=hi {
            let p = power(k) as f64;
            match best {
                Some((_, b)) if p <= b => {}
                _ => best = Some((k, p)),
            }
        }
        let (k_peak, peak) = best?;
        let f_peak = freq(k_peak);

        // Noise bins strictly inside the Nyquist range.
        let mut noise: Vec<f64> = Vec::new();
        for k in (-mi / 2 + 1)..(mi / 2) {
            let d = (freq(k) - f_peak).abs();
            if (NOISE_INNER_HZ..=NOISE_OUTER_HZ).contains(&d) {
                noise.push(power(k) as f64);
            }
        }
        if noise.len() < MIN_NOISE_BINS {
            return None;
        }
        let mid = noise.len() / 2;
        let (_, median, _) = noise.select_nth_unstable_by(mid, f64::total_cmp);
        let mean_noise = *median / LN_2;

        let delta =
            interpolate_offset(power(k_peak - 1), power(k_peak), power(k_peak + 1)).unwrap_or(0.0);
        Some(ToneReading {
            offset_hz: (k_peak as f64 + delta) * bin_hz,
            peak_over_noise_db: ratio_db(peak, mean_noise),
        })
    }
}

/// `10·log10(num/den)`, with a zero denominator giving `+inf` (or 0 dB when
/// both are zero) instead of NaN.
fn ratio_db(num: f64, den: f64) -> f64 {
    if den > 0.0 {
        10.0 * (num / den).log10()
    } else if num > 0.0 {
        f64::INFINITY
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(fs: f64, hz: f64, n: usize, amp: f32) -> Vec<Complex32> {
        (0..n)
            .map(|i| {
                let phi = 2.0 * PI * (hz * i as f64 / fs).fract();
                Complex32::new(phi.cos() as f32, phi.sin() as f32) * amp
            })
            .collect()
    }

    fn add(a: &mut [Complex32], b: &[Complex32]) {
        for (x, y) in a.iter_mut().zip(b) {
            *x += y;
        }
    }

    #[test]
    fn a_clean_tone_is_found_to_a_fifth_of_a_hertz() {
        let fs = 6000.0;
        let x = tone(fs, 123.4, 4800, 1.0);
        let r = ToneMeter::new().reading(&x, fs, 0.0, 705.0).unwrap();
        assert!((r.offset_hz - 123.4).abs() < 0.2, "{r:?}");
        assert!(r.peak_over_noise_db > 40.0, "{r:?}");
    }

    #[test]
    fn the_search_window_bounds_the_peak() {
        let fs = 6000.0;
        let mut x = tone(fs, 900.0, 4800, 1.0);
        add(&mut x, &tone(fs, 50.0, 4800, 0.05));
        let r = ToneMeter::new().reading(&x, fs, 0.0, 705.0).unwrap();
        assert!((r.offset_hz - 50.0).abs() < 0.2, "{r:?}");
        let wide = ToneMeter::new().reading(&x, fs, 0.0, 1000.0).unwrap();
        assert!((wide.offset_hz - 900.0).abs() < 0.2, "{wide:?}");
    }

    #[test]
    fn downconverter_moves_the_offset_to_dc_and_decimates() {
        let fs = 24_000.0;
        let mut dc = Downconverter::new(fs, 2000.0, 1305.0).unwrap();
        assert_eq!(dc.fs_out(), 6000.0);
        assert_eq!(dc.decimation(), 4);
        let x = tone(fs, 2050.0, 24_000 * 2, 1.0);
        let mut out = Vec::new();
        for chunk in x.chunks(1000) {
            dc.push(chunk, &mut out);
        }
        assert_eq!(out.len(), 12_000);
        let window = &out[2000..2000 + 4800];
        let r = ToneMeter::new()
            .reading(window, dc.fs_out(), 0.0, 705.0)
            .unwrap();
        assert!((r.offset_hz - 50.0).abs() < 0.1, "{r:?}");
        // Passband gain is unity: the window's mean power is the tone's.
        let p: f64 = window.iter().map(|s| s.norm_sqr() as f64).sum::<f64>() / 4800.0;
        assert!((p - 1.0).abs() < 0.01, "{p}");

        // A reset keeps the NCO tied to the absolute sample index.
        let mut a = Downconverter::new(fs, 2000.0, 1305.0).unwrap();
        let mut b = Downconverter::new(fs, 2000.0, 1305.0).unwrap();
        let (mut oa, mut ob) = (Vec::new(), Vec::new());
        a.push(&x[..4000], &mut Vec::new());
        a.reset_at(4000);
        a.push(&x[4000..8000], &mut oa);
        b.reset_at(4000);
        b.push(&x[4000..8000], &mut ob);
        assert_eq!(oa, ob);
        assert!(dc.group_delay_s() > 0.0);
    }

    /// Seeded unit-power complex Gaussian noise (xorshift64 + Box-Muller;
    /// the crate has no rand dependency).
    fn unit_noise(n: usize, seed: u64) -> Vec<Complex32> {
        let mut state = seed.max(1);
        let mut uniform = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 11) as f64 + 1.0) / (1u64 << 53) as f64
        };
        let sigma = std::f64::consts::FRAC_1_SQRT_2;
        (0..n)
            .map(|_| {
                let r = (-2.0 * uniform().ln()).sqrt() * sigma;
                let theta = 2.0 * PI * uniform();
                Complex32::new((r * theta.cos()) as f32, (r * theta.sin()) as f32)
            })
            .collect()
    }

    #[test]
    fn reading_minus_the_offset_is_the_snr_in_2500_hz() {
        let fs = 6000.0;
        let n = 4800;
        for (snr_db, seed) in [(8.0f64, 3u64), (0.0, 5), (-10.0, 7)] {
            let amp = (10f64.powf(snr_db / 10.0) * 2500.0 / fs).sqrt() as f32;
            let mut x = unit_noise(n, seed);
            add(&mut x, &tone(fs, 40.0, n, amp));
            let r = ToneMeter::new().reading(&x, fs, 0.0, 705.0).unwrap();
            let snr = r.peak_over_noise_db - snr_2500_offset_db(0.8);
            assert!((snr - snr_db).abs() < 1.5, "{snr_db}: {r:?} -> {snr}");
        }
    }

    #[test]
    fn snr_offset_matches_the_hann_window_gain() {
        assert!((snr_2500_offset_db(0.8) - 31.249).abs() < 0.001);
        assert!((snr_2500_offset_db(1.0) - 32.218).abs() < 0.001);
    }

    #[test]
    fn short_or_empty_windows_read_none() {
        let mut m = ToneMeter::new();
        assert!(m.reading(&[], 6000.0, 0.0, 705.0).is_none());
        // At 300 S/s only a few bins lie 150 Hz or more from a 10 Hz peak
        // inside ±150 Hz.
        let x = tone(300.0, 10.0, 30, 1.0);
        assert!(m.reading(&x, 300.0, 0.0, 100.0).is_none());
    }

    /// A fixed linear congruential noise sequence, uniform in ±`amp`, so
    /// the tests need no random number generator.
    fn lcg_noise(n: usize, amp: f32, seed: u64) -> Vec<Complex32> {
        let mut state = seed;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as f64 / (1u64 << 31) as f64 * 2.0 - 1.0) as f32 * amp
        };
        (0..n).map(|_| Complex32::new(next(), next())).collect()
    }

    fn clip_with_tone(hz: f64) -> Vec<Complex32> {
        let fs = 1500.0;
        let n = 60 * 1500;
        tone(fs, hz, n, 1.0)
            .into_iter()
            .zip(lcg_noise(n, 0.01, 7))
            .map(|(a, b)| a + b)
            .collect()
    }

    fn as_complex(x: &[f32]) -> Vec<Complex32> {
        x.iter().map(|&v| Complex32::new(v, 0.0)).collect()
    }

    #[test]
    fn real_audio_puts_dc_at_a_quarter_of_the_doubled_rate() {
        let z = clip_with_tone(0.0);
        let audio = to_real_audio(&z);
        assert_eq!(audio.len(), 2 * z.len());
        assert_eq!(audio, to_real_audio(&z), "two calls differ");
        let r = ToneMeter::new()
            .reading(&as_complex(&audio), 3000.0, 750.0, 300.0)
            .expect("a reading");
        assert!(
            (r.offset_hz - 750.0).abs() < 1.0,
            "peak at {} Hz",
            r.offset_hz
        );
        assert!(r.peak_over_noise_db > 40.0, "{} dB", r.peak_over_noise_db);
    }

    #[test]
    fn real_audio_keeps_the_other_side_out_of_the_tone() {
        let audio = as_complex(&to_real_audio(&clip_with_tone(200.0)));
        let mut meter = ToneMeter::new();
        let on = meter.reading(&audio, 3000.0, 950.0, 20.0).expect("tone");
        assert!(
            (on.offset_hz - 950.0).abs() < 1.0,
            "peak at {} Hz",
            on.offset_hz
        );
        let image = meter.reading(&audio, 3000.0, 550.0, 20.0).expect("image");
        assert!(
            on.peak_over_noise_db - image.peak_over_noise_db >= 40.0,
            "tone {} dB, image {} dB",
            on.peak_over_noise_db,
            image.peak_over_noise_db
        );
    }
}
