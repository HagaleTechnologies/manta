//! Passive, stream-time input clipping measurement.
use num_complex::Complex32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Latest complete minute, shared with a daemon poller without locking the decode loop.
#[derive(Default)]
pub struct InputLevelObserver {
    fraction_bits: AtomicU64,
    complete: AtomicBool,
    warning: AtomicBool,
    seen: AtomicBool,
    generation: AtomicU64,
}

impl InputLevelObserver {
    pub fn fraction(&self) -> Option<f64> {
        self.complete
            .load(Ordering::Acquire)
            .then(|| f64::from_bits(self.fraction_bits.load(Ordering::Relaxed)))
    }

    pub fn warning(&self) -> Option<bool> {
        self.complete
            .load(Ordering::Acquire)
            .then(|| self.warning.load(Ordering::Relaxed))
    }

    pub fn reset(&self) {
        self.complete.store(false, Ordering::Release);
        self.warning.store(false, Ordering::Relaxed);
        self.seen.store(false, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn has_samples(&self) -> bool {
        self.seen.load(Ordering::Acquire)
    }

    fn publish(&self, clipped: u64, received: u64) {
        self.warning.store(
            u128::from(clipped) * 1000 > u128::from(received),
            Ordering::Relaxed,
        );
        self.fraction_bits.store(
            (clipped as f64 / received as f64).to_bits(),
            Ordering::Relaxed,
        );
        self.complete.store(true, Ordering::Release);
    }
}

/// Owned by one input's decode thread; neither sample accounting nor publication blocks.
pub struct ClippingAccumulator {
    window_samples: u64,
    received: u64,
    clipped: u64,
}

impl ClippingAccumulator {
    pub fn new(sample_rate_hz: f64) -> Self {
        Self {
            window_samples: (sample_rate_hz * 60.0).round().max(1.0) as u64,
            received: 0,
            clipped: 0,
        }
    }

    pub fn reset(&mut self, observer: &InputLevelObserver) {
        self.received = 0;
        self.clipped = 0;
        observer.reset();
    }

    pub fn observe(&mut self, samples: &[Complex32], observer: &InputLevelObserver) {
        if !samples.is_empty() {
            observer.seen.store(true, Ordering::Release);
        }
        for sample in samples {
            self.received += 1;
            // Bad samples stay in the denominator but cannot be clipping evidence.
            if manta_dsp::sample_guard::is_usable(*sample)
                && (sample.re.abs() >= 0.9999 || sample.im.abs() >= 0.9999)
            {
                self.clipped += 1;
            }
            if self.received == self.window_samples {
                observer.publish(self.clipped, self.received);
                self.received = 0;
                self.clipped = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipping_uses_complete_stream_minutes_and_a_strict_threshold() {
        let observer = InputLevelObserver::default();
        let mut accumulator = ClippingAccumulator::new(1000.0 / 60.0);
        let clean = Complex32::new(0.0, 0.0);
        let clipped = Complex32::new(-1.0, 0.0);
        let mut samples = vec![clean; 1000];
        samples[0] = clipped;
        accumulator.observe(&samples[..39], &observer);
        assert_eq!(observer.fraction(), None);
        accumulator.observe(&samples[39..], &observer);
        assert_eq!(observer.fraction(), Some(0.001));
        assert_eq!(observer.warning(), Some(false));
        samples[1] = Complex32::new(0.0, 0.9999);
        accumulator.observe(&samples, &observer);
        assert_eq!(observer.fraction(), Some(0.002));
        assert_eq!(observer.warning(), Some(true));
        let mut invalid = vec![clean; 1000];
        invalid[0] = Complex32::new(f32::NAN, 1.0);
        invalid[1] = Complex32::new(0.8, 0.8);
        invalid[2] = Complex32::new(f32::MAX, 1.0);
        accumulator.observe(&invalid, &observer);
        assert_eq!(observer.fraction(), Some(0.0));
        accumulator.reset(&observer);
        assert_eq!(observer.fraction(), None);
        assert_eq!(observer.warning(), None);
    }
}
