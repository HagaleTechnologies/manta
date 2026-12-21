//! MAN-648: swap I and Q of a receiver that delivers its spectrum
//! mirror-image.
//!
//! A Red Pitaya SDRlab 122-16 running the HPSDR protocol-1 server reports
//! board 1 like a real Hermes, yet its I and Q arrive exchanged, so every
//! signal appears reflected about the tuned centre
//! (docs/DECISIONS/2026-12-15-man606-red-pitaya-iq-mirrored.md). Swapping I
//! and Q of each sample (`a + jb` becomes `b + ja`) reflects the spectrum
//! back: a tone delivered at `-f` comes out at `+f`.
//!
//! The swap happens at the source, before recording and before any DSP, so
//! `record_iq` stores corrected samples and marks them with `iq_swapped`;
//! a replay decodes at true frequency with no setting.

use crate::{InputHealthCounters, IqSource};
use anyhow::Result;
use num_complex::Complex32;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// An [`IqSource`] whose samples have I and Q exchanged.
pub struct IqSwapSource<S: ?Sized> {
    inner: Box<S>,
}

impl<S: ?Sized> IqSwapSource<S> {
    /// Wraps `inner`, swapping I and Q of every sample it delivers.
    pub fn new(inner: Box<S>) -> Self {
        IqSwapSource { inner }
    }
}

/// `(lo, hi)` reflected about the centre.
fn mirrored((lo, hi): (f64, f64)) -> (f64, f64) {
    (-hi, -lo)
}

impl<S: IqSource + ?Sized> IqSource for IqSwapSource<S> {
    fn sample_rate(&self) -> f64 {
        self.inner.sample_rate()
    }

    fn center_freq_hz(&self) -> f64 {
        self.inner.center_freq_hz()
    }

    // The inner source describes its band in its own (mirrored)
    // orientation; after the swap the band lies on the other side.
    fn rf_passband_hz(&self) -> (f64, f64) {
        mirrored(self.inner.rf_passband_hz())
    }

    fn trusted_band_hz(&self) -> Option<(f64, f64)> {
        self.inner.trusted_band_hz().map(mirrored)
    }

    fn device_sample_rate_hz(&self) -> Option<f64> {
        self.inner.device_sample_rate_hz()
    }

    fn analytic_guard_hz(&self) -> f64 {
        self.inner.analytic_guard_hz()
    }

    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        let n = self.inner.read(buf)?;
        for s in &mut buf[..n] {
            *s = Complex32::new(s.im, s.re);
        }
        Ok(n)
    }

    fn confirmed_live_handle(&self) -> Option<Arc<AtomicBool>> {
        self.inner.confirmed_live_handle()
    }

    fn take_discontinuity(&mut self) -> Option<u64> {
        self.inner.take_discontinuity()
    }

    fn take_missing_samples(&mut self) -> Option<u64> {
        self.inner.take_missing_samples()
    }

    fn take_unknown_gap(&mut self) -> bool {
        self.inner.take_unknown_gap()
    }

    fn take_stalled(&mut self) -> bool {
        self.inner.take_stalled()
    }

    fn acquisition_start_offset(&self) -> std::time::Duration {
        self.inner.acquisition_start_offset()
    }

    fn health_counters(&self) -> Option<Arc<InputHealthCounters>> {
        self.inner.health_counters()
    }

    fn iq_swapped(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A complex tone at `hz` (negative = below centre), `n` samples.
    struct Tone {
        hz: f64,
        fs: f64,
        i: u64,
        n: u64,
    }

    impl IqSource for Tone {
        fn sample_rate(&self) -> f64 {
            self.fs
        }
        fn center_freq_hz(&self) -> f64 {
            7_030_000.0
        }
        fn rf_passband_hz(&self) -> (f64, f64) {
            (-30_000.0, 40_000.0)
        }
        fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
            let mut k = 0;
            while k < buf.len() && self.i < self.n {
                let ph = 2.0 * std::f64::consts::PI * self.hz * self.i as f64 / self.fs;
                buf[k] = Complex32::new(ph.cos() as f32, ph.sin() as f32);
                k += 1;
                self.i += 1;
            }
            Ok(k)
        }
    }

    /// Frequency of the strongest bin of a naive DFT over `x`, Hz.
    fn peak_hz(x: &[Complex32], fs: f64) -> f64 {
        let n = x.len();
        let mut best = (0.0f64, 0isize);
        for k in -(n as isize) / 2..(n as isize) / 2 {
            let mut acc = num_complex::Complex64::new(0.0, 0.0);
            for (t, s) in x.iter().enumerate() {
                let ph = -2.0 * std::f64::consts::PI * k as f64 * t as f64 / n as f64;
                acc += num_complex::Complex64::new(s.re as f64, s.im as f64)
                    * num_complex::Complex64::new(ph.cos(), ph.sin());
            }
            if acc.norm() > best.0 {
                best = (acc.norm(), k);
            }
        }
        best.1 as f64 * fs / n as f64
    }

    #[test]
    fn a_mirrored_tone_comes_out_at_its_true_offset() {
        // The radio delivers a station 17.5 kHz above centre at -17.5 kHz.
        let fs = 96_000.0;
        let src = Tone {
            hz: -17_500.0,
            fs,
            i: 0,
            n: 960,
        };
        let mut swapped = IqSwapSource::new(Box::new(src));
        let mut buf = vec![Complex32::new(0.0, 0.0); 960];
        assert_eq!(swapped.read(&mut buf).unwrap(), 960);
        assert!((peak_hz(&buf, fs) - 17_500.0).abs() < 1.0);
        assert!(swapped.iq_swapped());
    }

    #[test]
    fn a_recording_made_through_the_swap_stores_corrected_samples_and_says_so() {
        use crate::recording::{start_recording, RecordingOutcome};
        use crate::recording_format::{metadata_path, RecordedIqSource};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rp40m.cf32");
        let fs = 96_000.0;
        let src = Tone {
            hz: -17_500.0,
            fs,
            i: 0,
            n: 960,
        };
        let swapped: Box<dyn IqSource> = Box::new(IqSwapSource::new(Box::new(src)));
        let (mut rec, handle) =
            start_recording(swapped, &path, std::time::UNIX_EPOCH, None).unwrap();
        let mut live = vec![Complex32::new(0.0, 0.0); 960];
        assert_eq!(rec.read(&mut live).unwrap(), 960);
        let mut rest = [Complex32::new(0.0, 0.0); 8];
        assert_eq!(rec.read(&mut rest).unwrap(), 0);
        drop(rec);
        assert!(matches!(
            handle.finish(
                std::time::Duration::from_secs(10),
                std::time::Duration::ZERO
            ),
            RecordingOutcome::Finished { .. }
        ));
        let meta = std::fs::read_to_string(metadata_path(&path)).unwrap();
        assert!(meta.contains("\"iq_swapped\":true"), "{meta}");

        // The replay delivers the corrected samples with no setting, and
        // says they are already swapped.
        let mut replay = RecordedIqSource::open(&path).unwrap();
        assert!(replay.iq_swapped());
        let mut back = vec![Complex32::new(0.0, 0.0); 960];
        assert_eq!(replay.read(&mut back).unwrap(), 960);
        assert_eq!(back, live);
        assert!((peak_hz(&back, fs) - 17_500.0).abs() < 1.0);
        assert_eq!(replay.rf_passband_hz(), (-40_000.0, 30_000.0));
    }

    #[test]
    fn a_recording_without_the_swap_writes_no_flag() {
        use crate::recording_format::RecordingHeader;
        let src = Tone {
            hz: 0.0,
            fs: 96_000.0,
            i: 0,
            n: 0,
        };
        let header = RecordingHeader::for_source(&src, std::time::UNIX_EPOCH);
        assert!(!header.iq_swapped);
        assert!(!serde_json::to_string(&header)
            .unwrap()
            .contains("iq_swapped"));
    }

    #[test]
    fn the_passband_is_reflected_with_the_samples() {
        let src = Tone {
            hz: 0.0,
            fs: 96_000.0,
            i: 0,
            n: 0,
        };
        let swapped = IqSwapSource::new(Box::new(src));
        assert_eq!(swapped.rf_passband_hz(), (-40_000.0, 30_000.0));
        assert_eq!(swapped.center_freq_hz(), 7_030_000.0);
    }
}
