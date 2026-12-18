//! File-replay decorators (MAN-269): `PacedSource` plays a recording at its
//! own pace (`run --realtime`) and `LoopingSource` starts it again at each
//! end (`run --loop`). Both decide only *when* samples arrive, never *which*:
//! they hand back exactly what the inner source returned, in the same order,
//! so a paced replay's decoded output is byte-identical to an unpaced one.
//! Neither touches `manta_engine::listen`; they compose outside it through
//! `IqSource::read`. Rationale and measurements:
//! docs/DECISIONS/2026-10-10-man269-paced-looping-replay.md.

use crate::{InputHealthCounters, IqSource};
use anyhow::{bail, Result};
use num_complex::Complex32;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The longest a paced wait sleeps before it checks the stop flag again
/// (MAN-453), as `manta-cli`'s reconnect backoff does.
const PACED_WAIT_SLICE: Duration = Duration::from_millis(100);

/// Opens the next pass of a looped recording. The same shape as
/// `manta-cli`'s `reconnect::Opener`.
pub type Reopen = Box<dyn FnMut() -> Result<Box<dyn IqSource>>>;

/// Paces `inner` to wall-clock time at its own sample rate.
///
/// Sleeps are computed from the cumulative delivered count, including the
/// buffer about to be returned, against one start instant, so a late chunk
/// is absorbed rather than compounded. Once the consumer is behind the
/// recording it never sleeps: pacing degrades to unpaced, never stalls.
/// With a stop flag (`with_stop_flag`), a set flag ends a wait early.
pub struct PacedSource {
    inner: Box<dyn IqSource>,
    fs: f64,
    /// Samples delivered plus samples a recorded gap or splice skipped
    /// (MAN-309, PR #700 review): an outage takes its own time in a paced
    /// replay, as it did live.
    delivered: u64,
    /// A gap taken from `inner` after a read, for the caller to take.
    pending_gap: Option<u64>,
    /// MAN-634 (PR #700 review): a spliced loss taken from `inner` after a
    /// read, for the caller to take; counted into `delivered` like a gap,
    /// so its interval also takes its own time in a paced replay.
    pending_missing: Option<u64>,
    /// Started on the first `read`, not at construction: the CLI binds its
    /// listeners and hashes the file for the session nonce in between, and
    /// charging that to the recording would shorten the window a client has
    /// to connect in (MAN-121 round 2).
    start: Option<Instant>,
    /// Ends a wait early once set (MAN-453).
    stop: Option<Arc<AtomicBool>>,
}

impl PacedSource {
    /// Fails on a non-finite or non-positive `inner.sample_rate()`, which
    /// would make `Duration::from_secs_f64` panic.
    pub fn new(inner: Box<dyn IqSource>) -> Result<Self> {
        let fs = inner.sample_rate();
        if !fs.is_finite() || fs <= 0.0 {
            bail!("cannot pace a replay whose sample rate is {fs} Hz");
        }
        Ok(PacedSource {
            inner,
            fs,
            delivered: 0,
            pending_gap: None,
            pending_missing: None,
            start: None,
            stop: None,
        })
    }

    /// Ends a pacing wait within `PACED_WAIT_SLICE` once `stop` is set
    /// (MAN-453). The read still returns what it read, so only the wait is
    /// cut short: one recorded outage is one wait as long as the outage.
    pub fn with_stop_flag(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop = Some(stop);
        self
    }

    /// Sleeps `delay`, in slices when there is a stop flag, and returns early
    /// once it is set.
    fn wait(&self, delay: Duration) {
        let Some(stop) = &self.stop else {
            std::thread::sleep(delay);
            return;
        };
        let deadline = Instant::now() + delay;
        loop {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            std::thread::sleep(PACED_WAIT_SLICE.min(deadline - now));
        }
    }

    /// Wall-clock since the first `read`, or zero before it.
    fn elapsed(&self) -> Duration {
        self.start.map_or(Duration::ZERO, |start| start.elapsed())
    }
}

/// Two gaps at one stream position, as one (MAN-309).
fn add_gap(pending: Option<u64>, gap: u64) -> Result<u64> {
    match pending.unwrap_or(0).checked_add(gap) {
        Some(total) => Ok(total),
        None => bail!("recorded input gaps overflow the sample clock"),
    }
}

/// How much longer `read` must wait before returning a buffer that brings
/// the cumulative count to `delivered`, given `elapsed` since the first read.
/// `None` means return now. A pure function so the pacing decision can be
/// asserted exactly instead of through a wall-clock upper bound.
fn pacing_delay(delivered: u64, fs: f64, elapsed: Duration) -> Option<Duration> {
    Duration::from_secs_f64(delivered as f64 / fs)
        .checked_sub(elapsed)
        .filter(|d| !d.is_zero())
}

impl IqSource for PacedSource {
    fn sample_rate(&self) -> f64 {
        self.inner.sample_rate()
    }

    fn center_freq_hz(&self) -> f64 {
        self.inner.center_freq_hz()
    }

    fn rf_passband_hz(&self) -> (f64, f64) {
        self.inner.rf_passband_hz()
    }

    /// MAN-196: forwarded with `rf_passband_hz` -- pacing changes when
    /// samples arrive, not which band the wrapped source delivers.
    fn trusted_band_hz(&self) -> Option<(f64, f64)> {
        self.inner.trusted_band_hz()
    }

    /// MAN-273: forwarded with `trusted_band_hz`.
    fn analytic_guard_hz(&self) -> f64 {
        self.inner.analytic_guard_hz()
    }

    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        // The clock starts before the inner read: the time the inner source
        // spends producing this buffer is part of the recording's interval.
        self.start.get_or_insert_with(Instant::now);
        let n = self.inner.read(buf)?;
        // MAN-309: a gap before these samples is paced once, then handed on.
        if let Some(gap) = self.inner.take_discontinuity() {
            self.pending_gap = Some(add_gap(self.pending_gap, gap)?);
            self.delivered = add_gap(Some(self.delivered), gap)?;
        }
        // MAN-634 (PR #700 review): a recorded splice is paced the same
        // way -- the lost interval is part of the recording's own
        // duration -- then handed on for the decoder to advance its own
        // clock, so replay stays on the recording's wall clock.
        if let Some(missing) = self.inner.take_missing_samples() {
            self.pending_missing = Some(add_gap(self.pending_missing, missing)?);
            self.delivered = add_gap(Some(self.delivered), missing)?;
        }
        self.delivered += n as u64;
        // Sleep after the read, against the count that includes this buffer,
        // so even `listen`'s first read (the whole 2 s calibration buffer)
        // waits for its own recording interval.
        if let Some(delay) = pacing_delay(self.delivered, self.fs, self.elapsed()) {
            self.wait(delay);
        }
        Ok(n)
    }

    fn confirmed_live_handle(&self) -> Option<Arc<AtomicBool>> {
        self.inner.confirmed_live_handle()
    }

    fn take_discontinuity(&mut self) -> Option<u64> {
        self.pending_gap
            .take()
            .or_else(|| self.inner.take_discontinuity())
    }

    /// MAN-305: forwarded as `take_discontinuity` is; a splice `read`
    /// already took for pacing is handed back from here, once.
    fn take_missing_samples(&mut self) -> Option<u64> {
        self.pending_missing
            .take()
            .or_else(|| self.inner.take_missing_samples())
    }

    /// MAN-202: forwarded; an unknown-length loss has no count to pace.
    fn take_unknown_gap(&mut self) -> bool {
        self.inner.take_unknown_gap()
    }

    fn health_counters(&self) -> Option<Arc<InputHealthCounters>> {
        self.inner.health_counters()
    }

    fn iq_swapped(&self) -> bool {
        self.inner.iq_swapped()
    }
}

/// Reopens the recording each time it ends, so replay continues until the
/// consumer stops reading.
///
/// Reopening rather than rewinding works for both replay kinds: neither
/// `WavIqSource` nor `AudioIqSource` can rewind. The wrap is a hard splice
/// (last sample straight to first) that the channelizer hears as a click.
/// It deliberately does NOT report a discontinuity: `listen` discards a
/// partial calibration fill on one, so a recording shorter than the 2 s
/// calibration window would never finish calibrating. A recording that
/// itself ends in a gap (MAN-309) keeps it: the gap is reported at the
/// start of the next pass, added to any gap that pass opens with.
pub struct LoopingSource {
    label: String,
    inner: Box<dyn IqSource>,
    reopen: Reopen,
    fs: f64,
    center_freq_hz: f64,
    pending_gap: Option<u64>,
    /// MAN-202: an unknown-length loss the ended pass left pending, carried
    /// across the reopen like `pending_gap`.
    pending_unknown_gap: bool,
}

impl LoopingSource {
    /// `label` names the recording in errors; `first` is the already-open
    /// first pass and `reopen` opens every later one.
    pub fn new(label: impl Into<String>, first: Box<dyn IqSource>, reopen: Reopen) -> Self {
        let fs = first.sample_rate();
        let center_freq_hz = first.center_freq_hz();
        LoopingSource {
            label: label.into(),
            inner: first,
            reopen,
            fs,
            center_freq_hz,
            pending_gap: None,
            pending_unknown_gap: false,
        }
    }
}

impl IqSource for LoopingSource {
    /// The first pass's rate, which every later pass must match.
    fn sample_rate(&self) -> f64 {
        self.fs
    }

    fn center_freq_hz(&self) -> f64 {
        self.inner.center_freq_hz()
    }

    fn rf_passband_hz(&self) -> (f64, f64) {
        self.inner.rf_passband_hz()
    }

    /// MAN-196: forwarded with `rf_passband_hz` -- every loop pass
    /// reopens through the same spec, so the decimator (and its trusted
    /// band) is the same on every pass.
    fn trusted_band_hz(&self) -> Option<(f64, f64)> {
        self.inner.trusted_band_hz()
    }

    /// MAN-273: forwarded with `trusted_band_hz`.
    fn analytic_guard_hz(&self) -> f64 {
        self.inner.analytic_guard_hz()
    }

    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            return Ok(n);
        }
        // MAN-309: a gap at the end of this pass survives the reopen.
        let terminal = self.inner.take_discontinuity();
        // MAN-202: so does an unknown-length loss.
        self.pending_unknown_gap |= self.inner.take_unknown_gap();
        // One reopen per call, so an empty recording ends (returns 0)
        // instead of spinning.
        let next = (self.reopen)()?;
        if next.sample_rate() != self.fs {
            bail!(
                "replay {} changed between loop passes: sample rate {} Hz, expected {} Hz",
                self.label,
                next.sample_rate(),
                self.fs
            );
        }
        if next.center_freq_hz() != self.center_freq_hz {
            bail!(
                "replay {} changed between loop passes: center frequency {} Hz, expected {} Hz",
                self.label,
                next.center_freq_hz(),
                self.center_freq_hz
            );
        }
        if next.analytic_guard_hz() != self.inner.analytic_guard_hz()
            || next.rf_passband_hz() != self.inner.rf_passband_hz()
            || next.trusted_band_hz() != self.inner.trusted_band_hz()
        {
            bail!(
                "replay {} changed between loop passes: its passband or guards differ",
                self.label
            );
        }
        self.inner = next;
        let n = self.inner.read(buf)?;
        let first = self.inner.take_discontinuity();
        let gap = match (terminal, first) {
            (None, None) => None,
            (a, b) => Some(add_gap(a, b.unwrap_or(0))?),
        };
        if let Some(gap) = gap {
            self.pending_gap = Some(add_gap(self.pending_gap, gap)?);
        }
        Ok(n)
    }

    fn confirmed_live_handle(&self) -> Option<Arc<AtomicBool>> {
        self.inner.confirmed_live_handle()
    }

    fn take_discontinuity(&mut self) -> Option<u64> {
        self.pending_gap
            .take()
            .or_else(|| self.inner.take_discontinuity())
    }

    /// MAN-305: forwarded as `take_discontinuity` is.
    fn take_missing_samples(&mut self) -> Option<u64> {
        self.inner.take_missing_samples()
    }

    /// MAN-202: forwarded, including a loss the previous pass ended in.
    fn take_unknown_gap(&mut self) -> bool {
        std::mem::take(&mut self.pending_unknown_gap) | self.inner.take_unknown_gap()
    }

    fn health_counters(&self) -> Option<Arc<InputHealthCounters>> {
        self.inner.health_counters()
    }

    fn iq_swapped(&self) -> bool {
        self.inner.iq_swapped()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    struct VecSource {
        samples: Vec<Complex32>,
        cursor: usize,
        fs: f64,
        center_freq_hz: f64,
    }

    fn vec_source(samples: Vec<Complex32>, fs: f64) -> VecSource {
        VecSource {
            samples,
            cursor: 0,
            fs,
            center_freq_hz: 0.0,
        }
    }

    impl IqSource for VecSource {
        fn sample_rate(&self) -> f64 {
            self.fs
        }
        fn center_freq_hz(&self) -> f64 {
            self.center_freq_hz
        }
        fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
            let n = buf.len().min(self.samples.len() - self.cursor);
            buf[..n].copy_from_slice(&self.samples[self.cursor..self.cursor + n]);
            self.cursor += n;
            Ok(n)
        }
    }

    /// Every optional `IqSource` method returns something distinctive.
    struct Distinctive {
        live: Arc<AtomicBool>,
        counters: Arc<InputHealthCounters>,
        gap: Option<u64>,
        missing: Option<u64>,
    }

    impl Distinctive {
        fn new() -> Self {
            Distinctive {
                live: Arc::new(AtomicBool::new(true)),
                counters: Arc::new(InputHealthCounters::new()),
                gap: Some(7),
                missing: Some(11),
            }
        }
    }

    impl IqSource for Distinctive {
        fn sample_rate(&self) -> f64 {
            1_000_000.0
        }
        fn center_freq_hz(&self) -> f64 {
            14_000_000.0
        }
        fn rf_passband_hz(&self) -> (f64, f64) {
            (-1234.0, 5678.0)
        }
        fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
            Ok(buf.len())
        }
        fn confirmed_live_handle(&self) -> Option<Arc<AtomicBool>> {
            Some(self.live.clone())
        }
        fn take_discontinuity(&mut self) -> Option<u64> {
            self.gap.take()
        }
        fn take_missing_samples(&mut self) -> Option<u64> {
            self.missing.take()
        }
        fn health_counters(&self) -> Option<Arc<InputHealthCounters>> {
            Some(self.counters.clone())
        }
    }

    fn assert_forwards(
        src: &mut dyn IqSource,
        inner: (&Arc<AtomicBool>, &Arc<InputHealthCounters>),
    ) {
        assert_eq!(src.sample_rate(), 1_000_000.0);
        assert_eq!(src.center_freq_hz(), 14_000_000.0);
        assert_eq!(src.rf_passband_hz(), (-1234.0, 5678.0));
        assert!(Arc::ptr_eq(&src.confirmed_live_handle().unwrap(), inner.0));
        assert!(Arc::ptr_eq(&src.health_counters().unwrap(), inner.1));
        assert_eq!(src.take_discontinuity(), Some(7));
        assert_eq!(src.take_discontinuity(), None);
    }

    fn pattern(n: usize) -> Vec<Complex32> {
        (0..n)
            .map(|i| Complex32::new(i as f32, -(i as f32)))
            .collect()
    }

    fn drain(src: &mut dyn IqSource, chunk: usize) -> Vec<Complex32> {
        let mut all = Vec::new();
        let mut buf = vec![Complex32::new(0.0, 0.0); chunk];
        loop {
            let n = src.read(&mut buf).unwrap();
            if n == 0 {
                return all;
            }
            all.extend_from_slice(&buf[..n]);
        }
    }

    /// Fill `want` samples the way `listen`'s calibration read does:
    /// `read(&mut buf[filled..])` until full.
    fn fill(src: &mut dyn IqSource, want: usize) -> Vec<Complex32> {
        let mut buf = vec![Complex32::new(0.0, 0.0); want];
        let mut filled = 0;
        while filled < want {
            let n = src.read(&mut buf[filled..]).unwrap();
            assert!(n > 0, "source ended after {filled} of {want} samples");
            assert_eq!(
                src.take_discontinuity(),
                None,
                "the loop wrap must not signal a gap"
            );
            filled += n;
        }
        buf
    }

    /// A reopen that hands out fresh copies of `samples` and counts calls.
    fn reopen_of(samples: Vec<Complex32>, fs: f64, calls: Rc<Cell<usize>>) -> Reopen {
        Box::new(move || {
            calls.set(calls.get() + 1);
            Ok(Box::new(vec_source(samples.clone(), fs)) as Box<dyn IqSource>)
        })
    }

    // ---- PacedSource

    #[test]
    fn paced_source_delivers_the_same_samples_in_the_same_order() {
        // A high fake rate keeps this fast; the pacing math is rate-agnostic.
        let samples = pattern(500);
        let mut paced =
            PacedSource::new(Box::new(vec_source(samples.clone(), 1_000_000.0))).unwrap();
        assert_eq!(drain(&mut paced, 64), samples);
    }

    #[test]
    fn paced_source_paces_the_very_first_read() {
        // `listen`'s first read is the whole calibration buffer; it must wait
        // for its own 800 / 8000 = 100 ms. Lower bound only.
        let mut paced = PacedSource::new(Box::new(vec_source(pattern(800), 8000.0))).unwrap();
        let mut buf = vec![Complex32::new(0.0, 0.0); 800];
        let start = Instant::now();
        assert_eq!(paced.read(&mut buf).unwrap(), 800);
        assert!(
            start.elapsed() >= Duration::from_millis(90),
            "the first read returned after {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn paced_source_clock_starts_at_the_first_read_not_at_construction() {
        let mut paced = PacedSource::new(Box::new(vec_source(pattern(800), 8000.0))).unwrap();
        // Stands in for the CLI's setup between construction and first read.
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(paced.elapsed(), Duration::ZERO);
        let mut buf = vec![Complex32::new(0.0, 0.0); 800];
        let start = Instant::now();
        assert_eq!(paced.read(&mut buf).unwrap(), 800);
        assert!(
            start.elapsed() >= Duration::from_millis(90),
            "the first read returned after {:?}, so setup time was charged to the recording",
            start.elapsed()
        );
    }

    #[test]
    fn paced_source_takes_at_least_the_recording_duration() {
        // 2400 / 8000 = 300 ms. Lower bound only: an upper bound measures the
        // machine as much as the code.
        let mut paced = PacedSource::new(Box::new(vec_source(pattern(2400), 8000.0))).unwrap();
        let start = Instant::now();
        drain(&mut paced, 256);
        assert!(
            start.elapsed() >= Duration::from_millis(250),
            "a 300 ms recording took only {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn pacing_delay_is_the_remaining_debt_and_none_once_behind() {
        assert_eq!(pacing_delay(800, 8000.0, Duration::from_millis(200)), None);
        assert_eq!(
            pacing_delay(800, 8000.0, Duration::from_millis(40)),
            Some(Duration::from_millis(60))
        );
        assert_eq!(pacing_delay(0, 8000.0, Duration::ZERO), None);
    }

    #[test]
    fn paced_source_passes_eof_through_without_accruing_debt() {
        let mut paced = PacedSource::new(Box::new(vec_source(pattern(5), 8000.0))).unwrap();
        let mut buf = vec![Complex32::new(0.0, 0.0); 5];
        assert_eq!(paced.read(&mut buf).unwrap(), 5);
        assert_eq!(paced.read(&mut buf).unwrap(), 0);
        assert_eq!(paced.read(&mut buf).unwrap(), 0);
        assert_eq!(paced.delivered, 5, "EOF must not advance `delivered`");
        assert_eq!(
            pacing_delay(paced.delivered, paced.fs, paced.elapsed()),
            None
        );
    }

    #[test]
    fn paced_source_rejects_a_non_positive_or_non_finite_rate() {
        for fs in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let src = Box::new(vec_source(pattern(1), fs));
            assert!(PacedSource::new(src).is_err(), "fs = {fs} was accepted");
        }
    }

    #[test]
    fn paced_source_forwards_every_iq_source_method() {
        let inner = Distinctive::new();
        let (live, counters) = (inner.live.clone(), inner.counters.clone());
        let mut paced = PacedSource::new(Box::new(inner)).unwrap();
        assert_forwards(&mut paced, (&live, &counters));
    }

    // ---- LoopingSource

    #[test]
    fn looping_source_replays_the_same_samples_after_eof() {
        let samples = pattern(100);
        let calls = Rc::new(Cell::new(0));
        let mut looped = LoopingSource::new(
            "rec.wav",
            Box::new(vec_source(samples.clone(), 8000.0)),
            reopen_of(samples.clone(), 8000.0, calls.clone()),
        );
        let mut buf = vec![Complex32::new(0.0, 0.0); 100];
        for _ in 0..3 {
            assert_eq!(looped.read(&mut buf).unwrap(), 100);
            assert_eq!(buf, samples);
        }
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn looping_source_fills_a_read_longer_than_the_recording_across_the_wrap() {
        let samples = pattern(100);
        let mut looped = LoopingSource::new(
            "rec.wav",
            Box::new(vec_source(samples.clone(), 8000.0)),
            reopen_of(samples.clone(), 8000.0, Rc::new(Cell::new(0))),
        );
        let got = fill(&mut looped, 250);
        let want: Vec<Complex32> = samples.iter().cycle().take(250).copied().collect();
        assert_eq!(got, want);
    }

    #[test]
    fn looping_source_stops_at_an_empty_recording_instead_of_spinning() {
        let calls = Rc::new(Cell::new(0));
        let mut looped = LoopingSource::new(
            "empty.wav",
            Box::new(vec_source(Vec::new(), 8000.0)),
            reopen_of(Vec::new(), 8000.0, calls.clone()),
        );
        let mut buf = vec![Complex32::new(0.0, 0.0); 16];
        assert_eq!(looped.read(&mut buf).unwrap(), 0);
        assert_eq!(calls.get(), 1, "one reopen per read call");
    }

    #[test]
    fn looping_source_rejects_a_reopen_with_a_different_sample_rate() {
        let mut looped = LoopingSource::new(
            "rec.wav",
            Box::new(vec_source(Vec::new(), 96_000.0)),
            reopen_of(pattern(10), 48_000.0, Rc::new(Cell::new(0))),
        );
        let mut buf = vec![Complex32::new(0.0, 0.0); 16];
        let err = looped.read(&mut buf).unwrap_err().to_string();
        assert_eq!(
            err,
            "replay rec.wav changed between loop passes: sample rate 48000 Hz, expected 96000 Hz"
        );
    }

    #[test]
    fn looping_source_rejects_a_reopen_with_a_different_center_frequency() {
        let first = VecSource {
            center_freq_hz: 14_000_000.0,
            ..vec_source(Vec::new(), 8000.0)
        };
        let mut looped = LoopingSource::new(
            "rec.wav",
            Box::new(first),
            reopen_of(pattern(10), 8000.0, Rc::new(Cell::new(0))),
        );
        let mut buf = vec![Complex32::new(0.0, 0.0); 16];
        let err = looped.read(&mut buf).unwrap_err().to_string();
        assert_eq!(
            err,
            "replay rec.wav changed between loop passes: center frequency 0 Hz, expected 14000000 Hz"
        );
    }

    #[test]
    fn looping_source_propagates_a_reopen_error() {
        let mut looped = LoopingSource::new(
            "rec.wav",
            Box::new(vec_source(Vec::new(), 8000.0)),
            Box::new(|| bail!("open WAV rec.wav: gone")),
        );
        let mut buf = vec![Complex32::new(0.0, 0.0); 16];
        let err = looped.read(&mut buf).unwrap_err().to_string();
        assert_eq!(err, "open WAV rec.wav: gone");
    }

    #[test]
    fn looping_source_forwards_every_iq_source_method() {
        let inner = Distinctive::new();
        let (live, counters) = (inner.live.clone(), inner.counters.clone());
        let mut looped = LoopingSource::new(
            "rec.wav",
            Box::new(inner),
            Box::new(|| bail!("not reached")),
        );
        assert_forwards(&mut looped, (&live, &counters));
    }

    /// MAN-305: both wrappers hand the inner source's spliced loss to the
    /// caller, once.
    #[test]
    fn paced_and_looping_sources_forward_take_missing_samples() {
        let mut paced = PacedSource::new(Box::new(Distinctive::new())).unwrap();
        let mut looped = LoopingSource::new(
            "rec.wav",
            Box::new(Distinctive::new()),
            Box::new(|| bail!("not reached")),
        );
        for src in [&mut paced as &mut dyn IqSource, &mut looped] {
            assert_eq!(src.take_missing_samples(), Some(11));
            assert_eq!(src.take_missing_samples(), None);
        }
    }

    // ---- composition

    #[test]
    fn paced_looping_source_keeps_one_clock_across_passes() {
        // Three passes of a 400-sample, 8 kS/s (50 ms) recording: one clock
        // spans all of them, so 1200 samples take >= 150 ms. Lower bound only.
        let samples = pattern(400);
        let looped = LoopingSource::new(
            "rec.wav",
            Box::new(vec_source(samples.clone(), 8000.0)),
            reopen_of(samples, 8000.0, Rc::new(Cell::new(0))),
        );
        let mut paced = PacedSource::new(Box::new(looped)).unwrap();
        let start = Instant::now();
        let got = fill(&mut paced, 1200);
        assert_eq!(got.len(), 1200);
        assert!(
            start.elapsed() >= Duration::from_millis(140),
            "three 50 ms passes took only {:?}",
            start.elapsed()
        );
    }

    /// MAN-309: scripted reads, each `(gap before it, sample count)`;
    /// MAN-202: `unknown_at` names the reads (0-based) with an unknown gap;
    /// MAN-634 review: `missing_at` names them as `(read, spliced loss)`.
    struct GapSource {
        reads: std::collections::VecDeque<(Option<u64>, usize)>,
        pending: Option<u64>,
        pending_missing: Option<u64>,
        fs: f64,
        served: usize,
        unknown_at: Vec<usize>,
        missing_at: Vec<(usize, u64)>,
        pending_unknown: bool,
    }

    fn gap_source(reads: &[(Option<u64>, usize)], fs: f64) -> GapSource {
        GapSource {
            reads: reads.iter().copied().collect(),
            pending: None,
            pending_missing: None,
            fs,
            served: 0,
            unknown_at: Vec::new(),
            missing_at: Vec::new(),
            pending_unknown: false,
        }
    }

    impl IqSource for GapSource {
        fn sample_rate(&self) -> f64 {
            self.fs
        }
        fn center_freq_hz(&self) -> f64 {
            0.0
        }
        fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
            let i = self.served;
            self.served += 1;
            self.pending_unknown |= self.unknown_at.contains(&i);
            if let Some(&(_, missing)) = self.missing_at.iter().find(|(at, _)| *at == i) {
                self.pending_missing = Some(self.pending_missing.unwrap_or(0) + missing);
            }
            let Some((gap, n)) = self.reads.pop_front() else {
                return Ok(0);
            };
            self.pending = gap;
            buf[..n].fill(Complex32::new(1.0, 0.0));
            Ok(n)
        }
        fn take_discontinuity(&mut self) -> Option<u64> {
            self.pending.take()
        }
        fn take_missing_samples(&mut self) -> Option<u64> {
            self.pending_missing.take()
        }
        fn take_unknown_gap(&mut self) -> bool {
            std::mem::take(&mut self.pending_unknown)
        }
    }

    /// MAN-202: both wrappers hand an unknown gap to the caller on the same
    /// outer read, once, beside the counted discontinuity; a loop pass that
    /// ends in one carries it across the reopen.
    #[test]
    fn paced_and_looping_sources_forward_take_unknown_gap() {
        let mut inner = gap_source(&[(None, 4), (Some(9), 8), (None, 2)], 1e12);
        inner.unknown_at.push(1);
        let mut paced = PacedSource::new(Box::new(inner)).unwrap();
        let mut buf = vec![Complex32::new(0.0, 0.0); 64];
        let mut seen = Vec::new();
        for _ in 0..3 {
            let n = paced.read(&mut buf).unwrap();
            seen.push((n, paced.take_discontinuity(), paced.take_unknown_gap()));
        }
        assert_eq!(
            seen,
            vec![(4, None, false), (8, Some(9), true), (2, None, false)]
        );

        let reopen: Reopen =
            Box::new(|| Ok(Box::new(gap_source(&[(None, 2)], 1000.0)) as Box<dyn IqSource>));
        let mut first = gap_source(&[(None, 2)], 1000.0);
        first.unknown_at.push(1); // the EOF read
        let mut looped = LoopingSource::new("rec", Box::new(first), reopen);
        let mut seen = Vec::new();
        for _ in 0..3 {
            let n = looped.read(&mut buf).unwrap();
            seen.push((n, looped.take_unknown_gap()));
        }
        assert_eq!(seen, vec![(2, false), (2, true), (2, false)]);
    }

    /// Every read as `(n, gap taken after it)`, through EOF.
    fn read_gaps(src: &mut dyn IqSource, reads: usize) -> Vec<(usize, Option<u64>)> {
        let mut buf = vec![Complex32::new(0.0, 0.0); 64];
        (0..reads)
            .map(|_| {
                let n = src.read(&mut buf).unwrap();
                (n, src.take_discontinuity())
            })
            .collect()
    }

    #[test]
    fn pacing_counts_a_recorded_gap_once_and_still_forwards_it() {
        // A huge rate keeps the sleeps at nanoseconds.
        let inner = gap_source(&[(Some(0), 4), (Some(1_000), 8), (Some(5), 0)], 1e12);
        let mut paced = PacedSource::new(Box::new(inner)).unwrap();
        assert_eq!(
            read_gaps(&mut paced, 3),
            vec![(4, Some(0)), (8, Some(1_000)), (0, Some(5))]
        );
        assert_eq!(paced.delivered, 4 + 1_000 + 8 + 5);
        assert_eq!(paced.take_discontinuity(), None);
    }

    /// MAN-634 review (PR #700): a recorded splice is paced like a
    /// recorded gap -- its lost samples join `delivered`, so the replay
    /// waits out the interval -- and the report still reaches the caller
    /// once, for the decoder to advance its own clock.
    #[test]
    fn pacing_counts_a_recorded_splice_once_and_still_forwards_it() {
        // A huge rate keeps the sleeps at nanoseconds.
        let mut inner = gap_source(&[(None, 4), (None, 8), (None, 0)], 1e12);
        inner.missing_at.push((1, 1_000));
        let mut paced = PacedSource::new(Box::new(inner)).unwrap();
        let mut buf = vec![Complex32::new(0.0, 0.0); 64];
        let mut seen = Vec::new();
        for _ in 0..3 {
            let n = paced.read(&mut buf).unwrap();
            seen.push((n, paced.take_missing_samples()));
        }
        assert_eq!(seen, vec![(4, None), (8, Some(1_000)), (0, None)]);
        assert_eq!(
            paced.delivered,
            4 + 1_000 + 8,
            "the splice's samples must advance the pacing clock"
        );
    }

    /// MAN-634 review (PR #700): a recorded splice takes its own
    /// wall-clock time in a paced replay, as a break does; without it the
    /// replay runs ahead of its recorded clock by the lost duration.
    #[test]
    fn a_recorded_splice_takes_its_own_time_in_a_paced_replay() {
        // 8 kS/s: each read is 800 samples = 100 ms, the splice 1,600
        // samples = 200 ms, so two reads plus the splice take >= 400 ms.
        let mut inner = gap_source(&[(None, 800), (None, 800)], 8000.0);
        inner.missing_at.push((1, 1_600));
        let mut paced = PacedSource::new(Box::new(inner)).unwrap();
        let mut buf = vec![Complex32::new(0.0, 0.0); 800];
        let start = Instant::now();
        assert_eq!(paced.read(&mut buf).unwrap(), 800);
        assert_eq!(paced.read(&mut buf).unwrap(), 800);
        assert!(
            start.elapsed() >= Duration::from_millis(380),
            "a 400 ms replay-with-splice took only {:?}",
            start.elapsed()
        );
    }

    /// MAN-453: a stop during a recorded outage's wait ends it within a
    /// slice; the read keeps its samples and the gap, and the count is
    /// unchanged.
    #[test]
    fn a_stop_ends_a_paced_gap_wait_and_keeps_the_read() {
        // 1 kS/s, a 600 s gap before the second read.
        let inner = gap_source(&[(None, 4), (Some(600_000), 8)], 1000.0);
        let stop = Arc::new(AtomicBool::new(false));
        let mut paced = PacedSource::new(Box::new(inner))
            .unwrap()
            .with_stop_flag(stop.clone());
        let setter = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            })
        };
        let start = Instant::now();
        assert_eq!(
            read_gaps(&mut paced, 2),
            vec![(4, None), (8, Some(600_000))]
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "the stop took {:?}",
            start.elapsed()
        );
        assert_eq!(paced.delivered, 4 + 600_000 + 8);
        setter.join().unwrap();
    }

    /// MAN-453: with the stop already set, a read does not wait at all.
    #[test]
    fn a_set_stop_flag_skips_the_pacing_wait() {
        // 16000 samples at 8 kS/s would wait 2 s.
        let samples = pattern(16_000);
        let stop = Arc::new(AtomicBool::new(true));
        let mut paced = PacedSource::new(Box::new(vec_source(samples.clone(), 8000.0)))
            .unwrap()
            .with_stop_flag(stop);
        let mut buf = vec![Complex32::new(0.0, 0.0); 16_000];
        let start = Instant::now();
        assert_eq!(paced.read(&mut buf).unwrap(), 16_000);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(buf, samples);
    }

    #[test]
    fn looping_keeps_a_terminal_gap_and_adds_the_next_passes_first_gap() {
        let passes = Rc::new(Cell::new(0));
        let counter = passes.clone();
        let reopen: Reopen = Box::new(move || {
            counter.set(counter.get() + 1);
            Ok(Box::new(gap_source(&[(Some(3), 2), (None, 0)], 1000.0)) as Box<dyn IqSource>)
        });
        let first = gap_source(&[(None, 2), (Some(40), 0)], 1000.0);
        let mut looped = LoopingSource::new("rec", Box::new(first), reopen);
        assert_eq!(
            read_gaps(&mut looped, 4),
            // 40 at the end of pass 1 plus 3 at the start of pass 2; pass 2
            // ends without a gap, so pass 3 starts with only its own 3.
            vec![(2, None), (2, Some(43)), (2, Some(3)), (2, Some(3))]
        );
        assert_eq!(passes.get(), 3);
    }

    #[test]
    fn looping_a_gap_free_recording_still_reports_no_discontinuity() {
        let reopen: Reopen =
            Box::new(|| Ok(Box::new(gap_source(&[(None, 2)], 1000.0)) as Box<dyn IqSource>));
        let mut looped =
            LoopingSource::new("rec", Box::new(gap_source(&[(None, 2)], 1000.0)), reopen);
        assert_eq!(
            read_gaps(&mut looped, 3),
            vec![(2, None), (2, None), (2, None)]
        );
    }

    #[test]
    fn looping_refuses_a_pass_with_different_guards() {
        struct Guarded(f64);
        impl IqSource for Guarded {
            fn sample_rate(&self) -> f64 {
                1000.0
            }
            fn center_freq_hz(&self) -> f64 {
                0.0
            }
            fn analytic_guard_hz(&self) -> f64 {
                self.0
            }
            fn read(&mut self, _buf: &mut [Complex32]) -> Result<usize> {
                Ok(0)
            }
        }
        let reopen: Reopen = Box::new(|| Ok(Box::new(Guarded(600.0)) as Box<dyn IqSource>));
        let mut looped = LoopingSource::new("rec", Box::new(Guarded(0.0)), reopen);
        let mut buf = [Complex32::new(0.0, 0.0); 4];
        let err = looped.read(&mut buf).unwrap_err().to_string();
        assert!(err.contains("passband or guards differ"), "{err}");
    }
}
