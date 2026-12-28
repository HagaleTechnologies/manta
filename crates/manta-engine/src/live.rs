//! MAN-324: the live-state tap. `listen_with_observers` drives a `LiveTap`
//! when `ListenObservers::live_state` is set; it keeps each track's running
//! copy, speed, SNR and frequency, and hands band samples, track snapshots,
//! validation decisions and track closures to a `LiveStateSink` (the
//! daemon's live-state stream). Write-only from the decode path: spots are
//! unchanged. See docs/DECISIONS/2026-10-12-man324-live-state-stream.md.

use crate::track::{ChannelLevel, TrackManager};
use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_decode::tree::Glyph;
use manta_spot::{CandidateSupport, Decision, Validator};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

/// The newest decoded characters a `TrackSnapshot::text` carries.
pub const LIVE_TEXT_CHARS: usize = 128;
/// The most candidates a `TrackSnapshot` carries, strongest first.
pub const LIVE_MAX_CANDIDATES: usize = 8;

/// Where the decode loop hands live-state records. Implementations must
/// never block: `publish` runs on the decode thread.
pub trait LiveStateSink: Send + Sync {
    /// Cheap; false skips building and publishing records for this batch
    /// (state is still kept, so the next record is complete).
    fn wants_records(&self) -> bool;
    /// Must never block the decode loop.
    fn publish(&self, record: LiveRecord);
}

/// One live-state record, engine side. Every frequency is calibrated.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveRecord {
    /// Once per second of stream time.
    Bands(BandSample),
    /// Once per batch in which a track's decoded text changed.
    Track(TrackSnapshot),
    /// Every validation decision.
    Decision(Decision),
    /// A track closed.
    TrackClosed {
        track_id: u32,
        sample_ts: u64,
        closure: ClosureKind,
    },
}

/// Every channel's level plus the frequency of every track holding a
/// decoder, at one stream instant. Calibrated Hz.
#[derive(Debug, Clone, PartialEq)]
pub struct BandSample {
    /// MAN-13: the input this sample describes, in config order; 0 with
    /// one input.
    pub input: usize,
    pub sample_ts: u64,
    pub channels: Vec<ChannelLevel>,
    pub decoding_track_freqs_hz: Vec<f64>,
}

/// One track's running state.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackSnapshot {
    pub track_id: u32,
    /// Of the track's latest text event.
    pub sample_ts: u64,
    /// Calibrated; from `TrackPromoted`, then every `TrackMeta`.
    pub freq_hz: Option<f64>,
    /// The last `SpeedUpdate`.
    pub wpm: Option<f32>,
    /// The last `TrackMeta`'s 2500 Hz-reference SNR.
    pub snr_2500_db: Option<f32>,
    /// The newest `LIVE_TEXT_CHARS` characters, one space per word
    /// boundary, prosigns dropped.
    pub text: String,
    /// At most `LIVE_MAX_CANDIDATES`, strongest first.
    pub candidates: Vec<CandidateSupport>,
}

#[derive(Default)]
struct LiveTrack {
    freq_hz: Option<f64>,
    wpm: Option<f32>,
    snr_2500_db: Option<f32>,
    text: VecDeque<char>,
    /// A word boundary seen since the last character: the next character
    /// is preceded by one space.
    pending_space: bool,
    last_text_ts: u64,
}

impl LiveTrack {
    fn push_char(&mut self, c: char) {
        if self.pending_space && !self.text.is_empty() {
            self.text.push_back(' ');
        }
        self.pending_space = false;
        self.text.push_back(c.to_ascii_uppercase());
        while self.text.len() > LIVE_TEXT_CHARS {
            self.text.pop_front();
        }
        // Never start the window on a space.
        while self.text.front() == Some(&' ') {
            self.text.pop_front();
        }
    }
}

/// The once-per-stream-second band tick, advanced by division.
#[derive(Debug, Clone, Copy)]
struct TickClock {
    next: Option<u64>,
    period: u64,
}
impl TickClock {
    fn new(fs: f64) -> Self {
        let period = (fs.round() as u64).max(1);
        Self {
            next: Some(period),
            period,
        }
    }
    fn cross(&mut self, ts: u64) -> bool {
        let Some(next) = self.next else {
            return false;
        };
        if ts < next {
            return false;
        }
        let k = (ts - next) / self.period + 1;
        self.next = k.checked_mul(self.period).and_then(|d| next.checked_add(d));
        true
    }
}

/// The decode loop's side of the live-state stream.
pub(crate) struct LiveTap {
    sink: Arc<dyn LiveStateSink>,
    tracks: BTreeMap<u32, LiveTrack>,
    dirty: BTreeSet<u32>,
    /// Decisions held until the batch's `trackState` records are out, so
    /// a client never sees a decision before the state naming its
    /// candidate.
    pending_decisions: Vec<Decision>,
    /// Stream sample timestamp of the next band sample.
    clock: TickClock,
    factor: f64,
    /// The newest event sample timestamp seen.
    now_ts: u64,
    /// Multi-input closures use the closing input's batch end, rather
    /// than the newest event across all inputs. The standalone listen
    /// path keeps its event-clock behaviour.
    closure_ts: Option<u64>,
}

impl LiveTap {
    /// `fs` sets the band tick (one per `fs` samples of stream time);
    /// `factor` is the frequency calibration applied to band and track
    /// frequencies from the track manager.
    pub(crate) fn new(sink: Arc<dyn LiveStateSink>, fs: f64, factor: f64) -> Self {
        Self {
            sink,
            tracks: BTreeMap::new(),
            dirty: BTreeSet::new(),
            pending_decisions: Vec::new(),
            clock: TickClock::new(fs),
            factor,
            now_ts: 0,
            closure_ts: None,
        }
    }

    /// Sets the common-clock batch time for closures from one input.
    pub(crate) fn set_closure_time(&mut self, sample_ts: u64) {
        self.closure_ts = Some(sample_ts);
    }

    /// Whether anyone is subscribed: the decode loop records validation
    /// decisions only while this is true, so an idle listener stays cheap.
    pub(crate) fn wants_records(&self) -> bool {
        self.sink.wants_records()
    }

    /// Updates per-track state from one calibrated event. On `TrackClosed`
    /// it flushes that track's pending snapshot while `validator` still
    /// holds its candidates; call it before `validator.ingest`.
    pub(crate) fn observe(&mut self, ev: &DecoderEvent, validator: &Validator) {
        match ev {
            DecoderEvent::TrackPromoted {
                track_id,
                sample_ts,
                freq_hz,
            } => {
                self.now_ts = self.now_ts.max(*sample_ts);
                self.tracks.entry(*track_id).or_default().freq_hz = Some(*freq_hz);
            }
            DecoderEvent::TrackMeta {
                track_id,
                sample_ts,
                snr_2500_db,
                freq_hz,
                ..
            } => {
                self.now_ts = self.now_ts.max(*sample_ts);
                let t = self.tracks.entry(*track_id).or_default();
                t.freq_hz = Some(*freq_hz);
                t.snr_2500_db = Some(*snr_2500_db);
            }
            DecoderEvent::SpeedUpdate { track_id, wpm } => {
                self.tracks.entry(*track_id).or_default().wpm = Some(*wpm);
            }
            DecoderEvent::CharDecoded {
                track_id,
                sample_ts,
                glyph,
                ..
            } => {
                self.now_ts = self.now_ts.max(*sample_ts);
                if let Glyph::Char(c) = glyph {
                    let t = self.tracks.entry(*track_id).or_default();
                    t.push_char(*c);
                    t.last_text_ts = *sample_ts;
                    self.dirty.insert(*track_id);
                }
            }
            DecoderEvent::WordBoundary {
                track_id,
                sample_ts,
                ..
            } => {
                self.now_ts = self.now_ts.max(*sample_ts);
                let t = self.tracks.entry(*track_id).or_default();
                t.pending_space = true;
                t.last_text_ts = *sample_ts;
                // The validator's candidate support changes at a word
                // boundary even though the visible text does not yet.
                self.dirty.insert(*track_id);
            }
            // MAN-315: the live-state stream carries no sender timing; it
            // stays on the event stream and `decode --json`.
            DecoderEvent::ReadingsHeld { .. }
            | DecoderEvent::TimingUpdate { .. }
            | DecoderEvent::KeyTransition { .. } => {}
            DecoderEvent::TrackClosed { track_id, .. } => {
                if self.dirty.remove(track_id) {
                    self.publish_track(*track_id, validator);
                }
            }
        }
    }

    /// Queues the validator's decisions for the event just ingested; they
    /// go out after the batch's snapshots (`end_batch`), or at the next
    /// closure. Dropped while no one is subscribed.
    pub(crate) fn decisions(&mut self, decisions: Vec<Decision>) {
        if decisions.is_empty() || !self.sink.wants_records() {
            return;
        }
        self.pending_decisions.extend(decisions);
    }

    /// A track closed: publish every pending snapshot, then the queued
    /// decisions (its closure's among them), then the closure, and forget
    /// the track.
    pub(crate) fn closed(&mut self, track_id: u32, closure: ClosureKind, validator: &Validator) {
        self.tracks.remove(&track_id);
        self.dirty.remove(&track_id);
        self.flush(validator);
        if self.sink.wants_records() {
            self.sink.publish(LiveRecord::TrackClosed {
                track_id,
                sample_ts: self.closure_ts.unwrap_or(self.now_ts),
                closure,
            });
        }
    }

    /// End of a decode batch: one snapshot per track whose text changed,
    /// in track-id order, then the batch's decisions.
    pub(crate) fn end_batch(&mut self, validator: &Validator) {
        self.flush(validator);
    }

    fn flush(&mut self, validator: &Validator) {
        let dirty = std::mem::take(&mut self.dirty);
        for track_id in dirty {
            self.publish_track(track_id, validator);
        }
        let decisions = std::mem::take(&mut self.pending_decisions);
        if !self.sink.wants_records() {
            return;
        }
        for d in decisions {
            self.sink.publish(LiveRecord::Decision(d));
        }
    }

    fn publish_track(&self, track_id: u32, validator: &Validator) {
        if !self.sink.wants_records() {
            return;
        }
        let Some(t) = self.tracks.get(&track_id) else {
            return;
        };
        let mut candidates = validator.candidates_for(track_id, self.now_ts);
        candidates.truncate(LIVE_MAX_CANDIDATES);
        self.sink.publish(LiveRecord::Track(TrackSnapshot {
            track_id,
            sample_ts: t.last_text_ts,
            freq_hz: t.freq_hz,
            wpm: t.wpm,
            snr_2500_db: t.snr_2500_db,
            text: t.text.iter().collect(),
            candidates,
        }));
    }

    /// MAN-13: publishes one input's band sample, taken on that input's
    /// front end by its [`BandTicker`].
    pub(crate) fn publish_band(&self, sample: BandSample) {
        if self.sink.wants_records() {
            self.sink.publish(LiveRecord::Bands(sample));
        }
    }

    /// MAN-13: after one input's batch in a multi-input session, forgets
    /// that input's tracks its manager no longer holds (`live` is sorted).
    /// Input `input` of `n_inputs` owns ids `≡ input + 1 (mod n_inputs)`.
    pub(crate) fn retain_input_tracks(&mut self, input: usize, n_inputs: usize, live: &[u32]) {
        let n = n_inputs.max(1);
        self.tracks.retain(|id, _| {
            (*id as usize).saturating_sub(1) % n != input || live.binary_search(id).is_ok()
        });
    }

    /// After each batch, forgets tracks the manager has removed. Once per
    /// second of stream time, publishes a band sample. Reads and resets
    /// the occupancy window either way, so each sample covers about one
    /// second.
    pub(crate) fn maybe_tick(&mut self, tm: &mut TrackManager, stream_ts: u64) {
        // Bare promotions never earn TrackClosed (MAN-19). Keep their
        // frequencies while open, but use the manager's lifecycle to
        // retire them, including after an input discontinuity. Run even
        // before a band tick and without subscribers.
        self.tracks.retain(|id, _| tm.contains_track(*id));
        if !self.clock.cross(stream_ts) {
            return;
        }
        let mut channels = tm.take_channel_levels();
        if !self.sink.wants_records() {
            return;
        }
        for c in &mut channels {
            c.freq_hz *= self.factor;
        }
        let decoding_track_freqs_hz = tm
            .decoding_track_freqs_hz()
            .into_iter()
            .map(|f| f * self.factor)
            .collect();
        self.sink.publish(LiveRecord::Bands(BandSample {
            input: 0,
            sample_ts: stream_ts,
            channels,
            decoding_track_freqs_hz,
        }));
    }
}

/// MAN-13: one input's band tick in a multi-input session, on the input's
/// own thread (its `TrackManager` lives there): once per second of the
/// input's stream time, as [`LiveTap::maybe_tick`] ticks with one input.
pub(crate) struct BandTicker {
    input: usize,
    clock: TickClock,
    factor: f64,
}

impl BandTicker {
    /// `fs` is the input's own rate; `factor` its calibration.
    pub(crate) fn new(input: usize, fs: f64, factor: f64) -> Self {
        Self {
            input,
            clock: TickClock::new(fs),
            factor,
        }
    }

    /// The input's band sample when `local_ts` crosses a stream second,
    /// stamped with `local_ts` (the caller maps it to the common clock).
    pub(crate) fn tick(&mut self, tm: &mut TrackManager, local_ts: u64) -> Option<BandSample> {
        if !self.clock.cross(local_ts) {
            return None;
        }
        let mut channels = tm.take_channel_levels();
        for c in &mut channels {
            c.freq_hz *= self.factor;
        }
        let decoding_track_freqs_hz = tm
            .decoding_track_freqs_hz()
            .into_iter()
            .map(|f| f * self.factor)
            .collect();
        Some(BandSample {
            input: self.input,
            sample_ts: local_ts,
            channels,
            decoding_track_freqs_hz,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    /// MAN-794: live heap bytes on the calling thread, for the band-tick
    /// bounds below. This is the crate's test binary's allocator (as in
    /// manta-testkit's `minimize` tests): it forwards to `System` and counts
    /// only while `peak_during` runs, on its own thread, so other tests
    /// are not disturbed.
    mod heap {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;

        thread_local! {
            static ON: Cell<bool> = const { Cell::new(false) };
            static LIVE: Cell<isize> = const { Cell::new(0) };
            static PEAK: Cell<isize> = const { Cell::new(0) };
        }

        pub struct Tracking;

        fn note(delta: isize) {
            if ON.with(Cell::get) {
                let live = LIVE.with(|l| {
                    l.set(l.get() + delta);
                    l.get()
                });
                PEAK.with(|p| p.set(p.get().max(live)));
            }
        }

        // SAFETY: every call forwards to `System` unchanged; `note` only
        // updates const-initialized thread-locals, which do not allocate.
        unsafe impl GlobalAlloc for Tracking {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                let p = unsafe { System.alloc(layout) };
                if !p.is_null() {
                    note(layout.size() as isize);
                }
                p
            }
            unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
                let p = unsafe { System.alloc_zeroed(layout) };
                if !p.is_null() {
                    note(layout.size() as isize);
                }
                p
            }
            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                unsafe { System.dealloc(ptr, layout) };
                note(-(layout.size() as isize));
            }
            unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
                let p = unsafe { System.realloc(ptr, layout, new_size) };
                if !p.is_null() {
                    note(new_size as isize - layout.size() as isize);
                }
                p
            }
        }

        /// Run `f`; return its result and the most bytes this thread held
        /// live at once above where it started.
        pub fn peak_during<R>(f: impl FnOnce() -> R) -> (R, usize) {
            LIVE.with(|l| l.set(0));
            PEAK.with(|p| p.set(0));
            ON.with(|o| o.set(true));
            let r = f();
            ON.with(|o| o.set(false));
            (r, PEAK.with(Cell::get).max(0) as usize)
        }
    }

    #[global_allocator]
    static HEAP: heap::Tracking = heap::Tracking;

    /// Run one tick call; assert it took under 1 s and at most 64 KiB of
    /// peak heap, whatever the jump.
    fn bounded<R>(f: impl FnOnce() -> R) -> R {
        let now = std::time::Instant::now();
        let (r, peak) = heap::peak_during(f);
        assert!(now.elapsed() < std::time::Duration::from_secs(1));
        assert!(peak <= 65_536, "{peak}");
        r
    }

    /// Records every published record; `wants` toggles subscription.
    #[derive(Default)]
    pub(crate) struct RecordingSink {
        pub(crate) records: Mutex<Vec<LiveRecord>>,
        pub(crate) wants: AtomicBool,
    }

    impl RecordingSink {
        pub(crate) fn wanting() -> Arc<Self> {
            let s = Arc::new(Self::default());
            s.wants.store(true, Ordering::Relaxed);
            s
        }
        pub(crate) fn take(&self) -> Vec<LiveRecord> {
            std::mem::take(&mut *self.records.lock().unwrap())
        }
    }

    impl LiveStateSink for RecordingSink {
        fn wants_records(&self) -> bool {
            self.wants.load(Ordering::Relaxed)
        }
        fn publish(&self, record: LiveRecord) {
            self.records.lock().unwrap().push(record);
        }
    }

    const FS: f64 = 96_000.0;

    #[test]
    fn tick_clock_finds_the_next_tick_by_division() {
        let mut c = TickClock::new(FS);
        assert!(!c.cross(95_999));
        assert!(c.cross(96_000));
        assert_eq!(c.next, Some(192_000));
        assert!(c.cross(288_000));
        let mut c = TickClock::new(FS);
        assert!(c.cross(1 << 53));
        assert_eq!(c.next, Some(9_007_199_254_752_000));
    }

    #[test]
    fn tick_clock_stops_when_no_later_tick_fits() {
        let mut c = TickClock {
            next: Some(u64::MAX - 10),
            period: 96_000,
        };
        assert!(c.cross(u64::MAX));
        assert_eq!(c.next, None);
        assert!(!c.cross(u64::MAX));
        let mut c = TickClock::new(FS);
        assert!(c.cross(u64::MAX - 5));
        assert_eq!(c.next, None);
    }

    #[test]
    fn band_tick_crosses_a_2_pow_53_jump_in_one_step() {
        let sink = RecordingSink::wanting();
        let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
        let mut tm = TrackManager::new(
            64,
            FS,
            14_000_000.0,
            crate::DetectorConfig::default(),
            manta_decode::decoder::DecodeConfig::default(),
        );
        bounded(|| tap.maybe_tick(&mut tm, 1 << 53));
        assert!(matches!(&sink.take()[..], [LiveRecord::Bands(b)] if b.sample_ts == 1 << 53));
        let mut ticker = BandTicker::new(0, FS, 1.0);
        let sample = bounded(|| ticker.tick(&mut tm, 1 << 53));
        assert_eq!(sample.unwrap().sample_ts, 1 << 53);
        assert!(ticker.tick(&mut tm, 9_007_199_254_751_999).is_none());
        assert!(ticker.tick(&mut tm, 9_007_199_254_752_000).is_some());
        let v = validator();
        let mut ts = (1 << 53) + 1;
        chars(&mut tap, &v, 1, "W1AW", &mut ts);
        tap.end_batch(&v);
        assert_eq!(tracks(&sink.take()).len(), 1);
    }

    #[test]
    fn band_tick_at_the_top_of_the_clock_stops_without_overflow() {
        let sink = RecordingSink::wanting();
        let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
        let mut tm = TrackManager::new(
            64,
            FS,
            14_000_000.0,
            crate::DetectorConfig::default(),
            manta_decode::decoder::DecodeConfig::default(),
        );
        bounded(|| tap.maybe_tick(&mut tm, u64::MAX - 5));
        assert_eq!(sink.take().len(), 1);
        bounded(|| tap.maybe_tick(&mut tm, u64::MAX));
        assert!(sink.take().is_empty());
        let mut ticker = BandTicker::new(0, FS, 1.0);
        assert!(bounded(|| ticker.tick(&mut tm, u64::MAX - 5)).is_some());
        assert!(bounded(|| ticker.tick(&mut tm, u64::MAX)).is_none());
    }

    fn validator() -> Validator {
        Validator::bundled(FS)
    }

    fn chars(tap: &mut LiveTap, v: &Validator, track_id: u32, text: &str, ts: &mut u64) {
        for c in text.chars() {
            if c == ' ' {
                tap.observe(&DecoderEvent::word_boundary(track_id, *ts), v);
            } else {
                tap.observe(
                    &DecoderEvent::char_decoded(track_id, *ts, Glyph::Char(c), 0.9),
                    v,
                );
            }
            *ts += 100;
        }
    }

    fn tracks(records: &[LiveRecord]) -> Vec<&TrackSnapshot> {
        records
            .iter()
            .filter_map(|r| match r {
                LiveRecord::Track(t) => Some(t),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn bare_promotions_are_forgotten_when_no_longer_in_the_track_manager() {
        // Silent promotions receive no TrackClosed, including across an
        // input discontinuity. Cleanup must also work without subscribers
        // and before the next band tick.
        for wants in [false, true] {
            let sink = Arc::new(RecordingSink::default());
            sink.wants.store(wants, Ordering::Relaxed);
            let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
            let v = validator();
            let mut tm = TrackManager::new(
                64,
                FS,
                14_000_000.0,
                // MAN-313: a steady carrier never qualifies as keyed CW, so
                // promoting one needs the non-CW filter off.
                crate::DetectorConfig {
                    non_cw_filter: false,
                    ..crate::DetectorConfig::default()
                },
                manta_decode::decoder::DecodeConfig::default(),
            );
            // A real unmodulated carrier promotes but decodes nothing.
            let hops: Vec<_> = (0..3_870)
                .map(|m| {
                    let mut power = vec![1e-9; 64];
                    if m >= 3_750 {
                        power[10] = 1e-7;
                    }
                    manta_dsp::channelizer::HopOutput {
                        m,
                        x: vec![],
                        power,
                    }
                })
                .collect();
            let events = tm.process_hops(&hops, |m| m);
            assert!(matches!(
                events.as_slice(),
                [DecoderEvent::TrackPromoted { .. }]
            ));
            for event in &events {
                tap.observe(event, &v);
            }
            tap.end_batch(&v);
            tap.maybe_tick(&mut tm, 3_870);
            assert_eq!(tap.tracks.len(), 1, "keep the open carrier's frequency");
            assert!(tm.finish_for_discontinuity().is_empty());
            tap.maybe_tick(&mut tm, 3_871);
            assert!(tap.tracks.is_empty(), "retained a closed carrier");

            for track_id in 2..=100 {
                tap.observe(
                    &DecoderEvent::TrackPromoted {
                        track_id,
                        sample_ts: 4_000 + u64::from(track_id),
                        freq_hz: 14_010_000.0,
                    },
                    &v,
                );
                tap.end_batch(&v);
                // The manager has already removed the silent track.
                tap.maybe_tick(&mut tm, 4_000 + u64::from(track_id));
                assert!(tap.tracks.is_empty(), "retained silent track {track_id}");
            }
            assert!(sink.take().is_empty());
        }
    }

    #[test]
    fn text_keeps_the_newest_128_characters_with_one_space_per_word_boundary() {
        let sink = RecordingSink::wanting();
        let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
        let v = validator();
        let mut ts = 0;
        chars(&mut tap, &v, 1, "CQ  DE W1AW ", &mut ts);
        tap.end_batch(&v);
        let recs = sink.take();
        assert_eq!(tracks(&recs)[0].text, "CQ DE W1AW");
        let long: String = (0..60).map(|_| "AB ").collect();
        chars(&mut tap, &v, 1, &long, &mut ts);
        chars(&mut tap, &v, 1, "XY", &mut ts);
        tap.end_batch(&v);
        let recs = sink.take();
        let text = &tracks(&recs)[0].text;
        assert_eq!(text.chars().count(), LIVE_TEXT_CHARS);
        assert!(text.ends_with("AB AB XY"), "{text}");
        assert!(!text.starts_with(' '));
    }

    #[test]
    fn prosigns_are_dropped_from_text() {
        let sink = RecordingSink::wanting();
        let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
        let v = validator();
        let mut ts = 0;
        chars(&mut tap, &v, 1, "TEST", &mut ts);
        tap.observe(
            &DecoderEvent::char_decoded(
                1,
                ts,
                Glyph::Prosign(manta_decode::tree::Prosign::Ar),
                0.9,
            ),
            &v,
        );
        tap.end_batch(&v);
        assert_eq!(tracks(&sink.take())[0].text, "TEST");
    }

    #[test]
    fn frequency_comes_from_promotion_then_track_meta() {
        let sink = RecordingSink::wanting();
        let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
        let v = validator();
        tap.observe(
            &DecoderEvent::TrackPromoted {
                track_id: 1,
                sample_ts: 0,
                freq_hz: 14_010_000.0,
            },
            &v,
        );
        let mut ts = 10;
        chars(&mut tap, &v, 1, "A", &mut ts);
        tap.end_batch(&v);
        assert_eq!(tracks(&sink.take())[0].freq_hz, Some(14_010_000.0));
        tap.observe(
            &DecoderEvent::TrackMeta {
                track_id: 1,
                sample_ts: 20,
                snr_2500_db: 12.0,
                freq_hz: 14_010_050.0,
                last_char_ts: 0,
            },
            &v,
        );
        chars(&mut tap, &v, 1, "B", &mut ts);
        tap.end_batch(&v);
        let recs = sink.take();
        assert_eq!(tracks(&recs)[0].freq_hz, Some(14_010_050.0));
        assert_eq!(tracks(&recs)[0].snr_2500_db, Some(12.0));
    }

    #[test]
    fn wpm_and_snr_are_null_until_their_first_event() {
        let sink = RecordingSink::wanting();
        let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
        let v = validator();
        let mut ts = 0;
        chars(&mut tap, &v, 1, "A", &mut ts);
        tap.end_batch(&v);
        let recs = sink.take();
        let t = tracks(&recs)[0];
        assert_eq!((t.freq_hz, t.wpm, t.snr_2500_db), (None, None, None));
        tap.observe(
            &DecoderEvent::SpeedUpdate {
                track_id: 1,
                wpm: 21.4,
            },
            &v,
        );
        chars(&mut tap, &v, 1, "B", &mut ts);
        tap.end_batch(&v);
        assert_eq!(tracks(&sink.take())[0].wpm, Some(21.4));
    }

    #[test]
    fn one_track_state_per_dirty_track_per_batch_in_track_id_order() {
        let sink = RecordingSink::wanting();
        let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
        let v = validator();
        let mut ts = 0;
        chars(&mut tap, &v, 3, "ABC", &mut ts);
        chars(&mut tap, &v, 1, "XYZ", &mut ts);
        tap.observe(
            &DecoderEvent::SpeedUpdate {
                track_id: 2,
                wpm: 20.0,
            },
            &v,
        );
        tap.end_batch(&v);
        let recs = sink.take();
        let ids: Vec<u32> = tracks(&recs).iter().map(|t| t.track_id).collect();
        assert_eq!(
            ids,
            [1, 3],
            "one record per dirty track, none for a speed-only track"
        );
        tap.end_batch(&v);
        assert!(
            sink.take().is_empty(),
            "nothing changed in the second batch"
        );
    }

    #[test]
    fn track_closed_flushes_pending_text_before_the_closed_record() {
        let sink = RecordingSink::wanting();
        let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
        let v = validator();
        let mut ts = 0;
        chars(&mut tap, &v, 1, "W1AW", &mut ts);
        let closed = DecoderEvent::TrackClosed {
            track_id: 1,
            closure: ClosureKind::SignalEnded,
        };
        tap.observe(&closed, &v);
        tap.decisions(vec![withheld(1, "W1AW")]);
        tap.closed(1, ClosureKind::SignalEnded, &v);
        tap.end_batch(&v);
        let recs = sink.take();
        assert_eq!(recs.len(), 3, "{recs:?}");
        assert!(matches!(&recs[0], LiveRecord::Track(t) if t.text == "W1AW"));
        assert!(matches!(&recs[1], LiveRecord::Decision(d) if d.call == "W1AW"));
        assert!(matches!(
            recs[2],
            LiveRecord::TrackClosed {
                track_id: 1,
                closure: ClosureKind::SignalEnded,
                ..
            }
        ));
    }

    fn withheld(track_id: u32, call: &str) -> Decision {
        Decision {
            track_id,
            sample_ts: 0,
            call: call.to_owned(),
            freq_hz: 14_025_000.0,
            spot_type: manta_spot::SpotType::Cq,
            verdict: manta_spot::Verdict::Withheld,
            reason: Some(manta_spot::Reason::Repetition),
            reps: Some(1),
            required_reps: 2,
            pattern_tier: Some(manta_spot::PatternTier::Common),
            rival: None,
            spot: None,
            confirmation: None,
        }
    }

    /// Codex P1 on #281: a decision made at a word boundary mid-batch must
    /// not reach a client before the `trackState` carrying its candidate.
    #[test]
    fn decisions_follow_the_batch_track_states() {
        let sink = RecordingSink::wanting();
        let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
        let v = validator();
        let mut ts = 0;
        chars(&mut tap, &v, 1, "W1AW ", &mut ts);
        tap.decisions(vec![withheld(1, "W1AW")]);
        assert!(sink.take().is_empty(), "nothing before the batch ends");
        tap.end_batch(&v);
        let recs = sink.take();
        assert_eq!(recs.len(), 2, "{recs:?}");
        assert!(matches!(&recs[0], LiveRecord::Track(t) if t.track_id == 1));
        assert!(matches!(&recs[1], LiveRecord::Decision(d) if d.call == "W1AW"));
    }

    #[test]
    fn nothing_is_published_without_a_subscriber_but_state_is_kept() {
        let sink = Arc::new(RecordingSink::default());
        let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
        let v = validator();
        let mut ts = 0;
        chars(&mut tap, &v, 1, "CQ DE", &mut ts);
        tap.end_batch(&v);
        tap.decisions(vec![]);
        assert!(sink.take().is_empty());
        sink.wants.store(true, Ordering::Relaxed);
        chars(&mut tap, &v, 1, " W1AW", &mut ts);
        tap.end_batch(&v);
        assert_eq!(tracks(&sink.take())[0].text, "CQ DE W1AW");
    }

    #[test]
    fn band_ticks_once_per_stream_second_across_batches() {
        let sink = RecordingSink::wanting();
        let mut tap = LiveTap::new(sink.clone(), FS, 1.0);
        let mut tm = TrackManager::new(
            64,
            FS,
            14_000_000.0,
            crate::DetectorConfig::default(),
            manta_decode::decoder::DecodeConfig::default(),
        );
        let fs = FS as u64;
        // Batches of ~43 ms over 3.5 s, plus one 2 s batch: one sample per
        // crossed second.
        let mut ts = 0;
        while ts < fs * 7 / 2 {
            ts += 4096;
            tap.maybe_tick(&mut tm, ts);
        }
        assert_eq!(sink.take().len(), 3);
        ts += 2 * fs;
        tap.maybe_tick(&mut tm, ts);
        let recs = sink.take();
        assert_eq!(
            recs.len(),
            1,
            "a long batch gives one sample, not one per second"
        );
        let LiveRecord::Bands(b) = &recs[0] else {
            panic!("{recs:?}")
        };
        assert_eq!(b.channels.len(), 64);
        assert_eq!(b.sample_ts, ts);
    }
}
