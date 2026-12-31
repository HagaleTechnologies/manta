//! Resampling a network source's IQ to a rate the channelizer takes.
//!
//! The channelizer accepts only `93.75 × 2^k` S/s rates of at least 375 S/s
//! (`manta_dsp::channelizer`). A server that streams at another rate (an
//! SDRconnect radio at 2 MS/s, an RTL-SDR dongle at 240 kS/s) is resampled
//! inside its source to the largest `375 × 2^k` rate not above its own, with
//! one FFT resampler whose output delay is trimmed, so output sample 0 is
//! input sample 0 (MAN-686 D3, MAN-732 D2).

use num_complex::Complex32;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use std::collections::VecDeque;

/// The fraction of the output rate on each side of the centre that the
/// resampler's anti-alias filter passes flat: a resampling source reports
/// `±TRUSTED_FRACTION × output rate` as its trusted band.
pub const TRUSTED_FRACTION: f64 = 0.4526;

/// The largest ratio denominator the resampler is built for.
const MAX_DENOMINATOR: usize = 16_384;

/// A rate whose ratio to its channelizer rate is too fine for the
/// resampler to take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoSmallRatio {
    /// The rate that was asked for.
    pub rate: usize,
    /// The channelizer rate it would resample to.
    pub out: usize,
}

impl std::fmt::Display for NoSmallRatio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a sample rate of {} Hz has no small ratio to {} Hz",
            self.rate, self.out
        )
    }
}

impl std::error::Error for NoSmallRatio {}

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        (a, b) = (b, a % b)
    }
    a
}

/// The largest `375 × 2^k` rate not above `rate`, the rate a source that
/// streams at `rate` is resampled to. Refused when `rate` over the greatest
/// common divisor of the two exceeds 16,384. A `rate` below 375 returns 375,
/// which the ratio check then judges; callers bound the rate first.
pub fn channelizer_rate(rate: usize) -> Result<usize, NoSmallRatio> {
    let mut out = 375usize;
    while out.saturating_mul(2) <= rate {
        out *= 2;
    }
    if rate == 0 || rate / gcd(rate, out) > MAX_DENOMINATOR {
        return Err(NoSmallRatio { rate, out });
    }
    Ok(out)
}

/// An FFT resampler from a source's rate to its channelizer rate, with the
/// filter's output delay trimmed from the start of the stream.
pub(crate) struct ToChannelizerRate {
    resampler: Fft<f32>,
    raw: Vec<f32>,
    trim: usize,
    output: Vec<f32>,
}

impl ToChannelizerRate {
    /// `None` when the two rates are equal: no resampler is needed.
    pub(crate) fn new(rate_in: usize, rate_out: usize) -> anyhow::Result<Option<Self>> {
        if rate_in == rate_out {
            return Ok(None);
        }
        let resampler = Fft::<f32>::new(rate_in, rate_out, 16_384, 2, FixedSync::Input)
            .map_err(|e| anyhow::anyhow!("resampler from {rate_in} to {rate_out} Hz: {e}"))?;
        let trim = resampler.output_delay();
        Ok(Some(Self {
            resampler,
            raw: Vec::new(),
            trim,
            output: Vec::new(),
        }))
    }

    /// Feeds `samples` and appends every complete output sample to `out`.
    /// Input that does not fill a resampler block waits for the next push.
    pub(crate) fn push(
        &mut self,
        samples: &[Complex32],
        out: &mut VecDeque<Complex32>,
    ) -> anyhow::Result<()> {
        self.raw.reserve(samples.len() * 2);
        for s in samples {
            self.raw.extend([s.re, s.im]);
        }
        loop {
            let need = self.resampler.input_frames_next();
            if self.raw.len() < need * 2 {
                break;
            }
            let frames = self.resampler.output_frames_next();
            self.output.clear();
            self.output.resize(frames * 2, 0.0);
            let input = InterleavedSlice::new(&self.raw[..need * 2], 2, need)
                .map_err(|e| anyhow::anyhow!("resampler input: {e}"))?;
            let mut target = InterleavedSlice::new_mut(&mut self.output, 2, frames)
                .map_err(|e| anyhow::anyhow!("resampler output: {e}"))?;
            let (used, produced) = self
                .resampler
                .process_into_buffer(&input, &mut target, None)
                .map_err(|e| anyhow::anyhow!("resampler: {e}"))?;
            self.raw.drain(..used * 2);
            let skip = self.trim.min(produced);
            self.trim -= skip;
            out.extend(
                (skip..produced)
                    .map(|i| Complex32::new(self.output[2 * i], self.output[2 * i + 1])),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn tone(rate: f64, freq: f64, n: usize, amp: f32) -> Vec<Complex32> {
        (0..n)
            .map(|i| {
                let ph = TAU * freq * i as f64 / rate;
                Complex32::new(amp * ph.cos() as f32, amp * ph.sin() as f32)
            })
            .collect()
    }

    fn run(r: &mut ToChannelizerRate, input: &[Complex32]) -> Vec<Complex32> {
        let mut out = VecDeque::new();
        r.push(input, &mut out).unwrap();
        out.into_iter().collect()
    }

    #[test]
    fn channelizer_rate_picks_the_largest_375_times_a_power_of_two() {
        assert_eq!(channelizer_rate(240_000), Ok(192_000));
        assert_eq!(channelizer_rate(1_024_000), Ok(768_000));
        assert_eq!(channelizer_rate(1_536_000), Ok(1_536_000));
        assert_eq!(channelizer_rate(2_048_000), Ok(1_536_000));
        assert_eq!(channelizer_rate(2_400_000), Ok(1_536_000));
        assert_eq!(channelizer_rate(3_200_000), Ok(3_072_000));
        assert_eq!(channelizer_rate(3_072_000), Ok(3_072_000));
    }

    #[test]
    fn a_rate_with_no_small_ratio_is_refused() {
        assert_eq!(
            channelizer_rate(225_001),
            Err(NoSmallRatio {
                rate: 225_001,
                out: 192_000
            })
        );
        assert_eq!(
            channelizer_rate(900_001),
            Err(NoSmallRatio {
                rate: 900_001,
                out: 768_000
            })
        );
    }

    #[test]
    fn resampled_tone_keeps_its_frequency_and_level() {
        let (fin, fout, f0) = (240_000.0, 192_000.0, 10_000.0);
        let mut r = ToChannelizerRate::new(240_000, 192_000).unwrap().unwrap();
        let out = run(&mut r, &tone(fin, f0, 240_000, 0.5));
        assert!(out.len() > 150_000, "{} output samples", out.len());
        // Skip the filter's start-up, then compare with the ideal tone.
        let start = 20_000;
        let window = &out[start..start + 50_000];
        let rms = (window.iter().map(|c| c.norm_sqr()).sum::<f32>() / window.len() as f32).sqrt();
        assert!((rms - 0.5).abs() < 0.01, "level {rms}");
        // Mean phase step gives the frequency.
        let mut acc = num_complex::Complex64::new(0.0, 0.0);
        for w in window.windows(2) {
            let p = w[1] * w[0].conj();
            acc += num_complex::Complex64::new(p.re as f64, p.im as f64);
        }
        let measured = acc.arg() * fout / TAU;
        assert!((measured - f0).abs() < 1.0, "frequency {measured}");
    }

    #[test]
    fn resampler_delay_is_trimmed_so_sample_zero_is_input_sample_zero() {
        // A slow tone starting at phase 0: output sample 0 must sit at
        // phase 0 too, not at the filter delay's phase.
        let (fin, f0) = (240_000.0, 1_000.0);
        let mut r = ToChannelizerRate::new(240_000, 192_000).unwrap().unwrap();
        let out = run(&mut r, &tone(fin, f0, 120_000, 0.5));
        // Compare a stretch well past the filter start-up with the ideal
        // output-rate tone that starts at the same instant as the input.
        for i in [5_000usize, 20_000, 40_000] {
            let ph = TAU * f0 * i as f64 / 192_000.0;
            let ideal = Complex32::new(0.5 * ph.cos() as f32, 0.5 * ph.sin() as f32);
            assert!(
                (out[i] - ideal).norm() < 0.01,
                "sample {i}: {:?} vs {:?}",
                out[i],
                ideal
            );
        }
    }

    #[test]
    fn pushing_in_odd_chunks_matches_one_push() {
        let input = tone(240_000.0, 7_000.0, 100_000, 0.3);
        let mut whole = ToChannelizerRate::new(240_000, 192_000).unwrap().unwrap();
        let expected = run(&mut whole, &input);
        let mut chunked = ToChannelizerRate::new(240_000, 192_000).unwrap().unwrap();
        let mut got = VecDeque::new();
        let mut at = 0;
        for (k, size) in [1usize, 7, 333, 4_097, 12_345].iter().cycle().enumerate() {
            if at >= input.len() {
                break;
            }
            let end = (at + size + k % 3).min(input.len());
            chunked.push(&input[at..end], &mut got).unwrap();
            at = end;
        }
        let got: Vec<_> = got.into_iter().collect();
        assert_eq!(got.len(), expected.len());
        assert!(got.iter().zip(&expected).all(|(a, b)| a == b));
    }

    #[test]
    fn equal_rates_build_no_resampler() {
        assert!(ToChannelizerRate::new(1_536_000, 1_536_000)
            .unwrap()
            .is_none());
    }
}
