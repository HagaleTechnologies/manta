//! MAN-794: peak heap, time and record count while the FT8/FT4 slicer and tap cross long gaps.
use anyhow::Result;
use manta_engine::ftx::slicer::{CycleSlicer, SlotOutcome};
use manta_engine::ftx::tap::{attach, CycleOutcome, FtxSink, Placement, SlotResult, TapSpec};
use manta_engine::ftx::{CycleDecode, FtxMessage, FtxMode, FtxWindow};
use manta_input::IqSource;
use num_complex::Complex32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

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

const B: u64 = 1_730_462_400_000;
const WINDOW: FtxWindow = FtxWindow {
    mode: FtxMode::Ft8,
    dial_hz: 14_074_000,
};

#[test]
fn a_ten_million_slot_gap_is_one_record_without_per_slot_allocation() {
    for mode in FtxMode::ALL {
        let mut s = CycleSlicer::new(mode, UNIX_EPOCH + Duration::from_millis(B), 0.0);
        s.push(&vec![0.0; 12_000], |_| {});
        let mut slots = Vec::new();
        let (_, peak) = heap::peak_during(|| {
            s.gap(10_000_000 * mode.slot_ms() as u64 * 24, 24_000.0, |slot| {
                slots.push(slot)
            })
        });
        assert!(peak <= 4096, "{peak}");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].outcome, SlotOutcome::Incomplete);
        assert_eq!(slots[0].start_ms, B as i64);
        assert_eq!(slots[0].count, 10_000_000);
        assert_eq!(slots[0].audio.capacity(), 0);
    }
}

#[test]
fn a_gap_near_u64_max_is_bounded_in_time_and_allocation() {
    let mut s = CycleSlicer::new(FtxMode::Ft8, UNIX_EPOCH + Duration::from_millis(B), 0.0);
    s.push(&vec![0.0; 12_000], |_| {});
    let mut slots = Vec::new();
    let now = std::time::Instant::now();
    let (_, peak) = heap::peak_during(|| s.gap(u64::MAX, 24_000.0, |slot| slots.push(slot)));
    assert!(now.elapsed() < Duration::from_secs(1));
    assert!(peak <= 4096, "{peak}");
    assert_eq!(slots.len(), 1);
    assert!(s.exhausted());
}

/// `blocks` one-second blocks of zeros at 48 kS/s; `gaps` maps the number
/// of blocks left after a read to the gap reported before that block.
struct GapSource {
    blocks: usize,
    gaps: Vec<(usize, u64)>,
    gap: Option<u64>,
}
impl IqSource for GapSource {
    fn sample_rate(&self) -> f64 {
        48_000.0
    }
    fn center_freq_hz(&self) -> f64 {
        14_050_000.0
    }
    fn rf_passband_hz(&self) -> (f64, f64) {
        (-24_000.0, 24_000.0)
    }
    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        if self.blocks == 0 {
            return Ok(0);
        }
        self.blocks -= 1;
        if let Some(&(_, g)) = self.gaps.iter().find(|(left, _)| *left == self.blocks) {
            self.gap = Some(g);
        }
        buf[..48_000].fill(Complex32::new(0.0, 0.0));
        Ok(48_000)
    }
    fn take_discontinuity(&mut self) -> Option<u64> {
        self.gap.take()
    }
}
#[derive(Default)]
struct Recorder {
    slots: Mutex<Vec<SlotResult>>,
    inputs_ended: Mutex<usize>,
    windows_ended: Mutex<Vec<FtxWindow>>,
}
impl Recorder {
    /// The results since the last call, as `(start, outcome, count)`.
    fn take(&self) -> Vec<(i64, CycleOutcome, u64)> {
        std::mem::take(&mut *self.slots.lock().unwrap())
            .into_iter()
            .map(|r| (r.slot_start_ms, r.outcome, r.count))
            .collect()
    }
}
impl FtxSink for Recorder {
    fn slot(&self, result: SlotResult) {
        self.slots.lock().unwrap().push(result);
    }
    fn input_ended(&self, _: usize) {
        *self.inputs_ended.lock().unwrap() += 1;
    }
    fn window_ended(&self, _: usize, window: FtxWindow) {
        self.windows_ended.lock().unwrap().push(window);
    }
}
struct Fake;
impl CycleDecode for Fake {
    fn decode(&mut self, _: &[f32]) -> Result<Vec<FtxMessage>> {
        Ok(Vec::new())
    }
}
fn gap_tap(sink: Arc<Recorder>, blocks: usize, gaps: Vec<(usize, u64)>) -> Box<dyn IqSource> {
    attach(
        Box::new(GapSource {
            blocks,
            gaps,
            gap: None,
        }),
        TapSpec {
            input: 0,
            epoch: UNIX_EPOCH + Duration::from_millis(B),
            windows: vec![WINDOW],
            placement: Placement::Replay,
            sink,
            decoders: Arc::new(|_| Some(Box::new(Fake))),
        },
    )
}
/// One `read`, with its wall time and peak heap.
fn timed_read(tap: &mut Box<dyn IqSource>, buf: &mut [Complex32]) -> (usize, Duration, usize) {
    let now = std::time::Instant::now();
    let (n, peak) = heap::peak_during(|| tap.read(buf).unwrap());
    (n, now.elapsed(), peak)
}
#[test]
fn the_tap_reports_a_ten_million_slot_gap_as_one_result() {
    use CycleOutcome::{Decoded, Incomplete};
    let b = B as i64;
    let sink = Arc::new(Recorder::default());
    let mut tap = gap_tap(sink.clone(), 36, vec![(34, 10_000_000 * 15 * 48_000)]);
    let mut buf = vec![Complex32::new(0.0, 0.0); 48_000];
    tap.read(&mut buf).unwrap();
    // The startup slot the filter delay opens, and nothing else.
    assert_eq!(sink.take(), vec![(b - 15_000, Incomplete, 1)]);
    let (_, peak) = heap::peak_during(|| tap.read(&mut buf).unwrap());
    assert!(peak <= 65_536, "{peak}");
    // Exactly one result for the whole gap, handed over on the gap's read.
    assert_eq!(sink.take(), vec![(b, Incomplete, 10_000_000)]);
    while tap.read(&mut buf).unwrap() > 0 {}
    assert_eq!(
        sink.take(),
        vec![
            (b + 150_000_000_000, Incomplete, 1),
            (b + 150_000_015_000, Decoded, 1),
            (b + 150_000_030_000, Incomplete, 1),
        ]
    );
    assert_eq!(*sink.inputs_ended.lock().unwrap(), 1);
    assert!(sink.windows_ended.lock().unwrap().is_empty());
}
#[test]
fn the_tap_crosses_gaps_near_u64_max_in_bounded_time_and_allocation() {
    use CycleOutcome::Incomplete;
    let b = B as i64;
    let sink = Arc::new(Recorder::default());
    // At 48 kS/s one `u64::MAX` gap is about 2^62 audio samples, which the
    // window's clock can hold; a second one is not.
    let mut tap = gap_tap(sink.clone(), 6, vec![(4, u64::MAX), (2, u64::MAX)]);
    let mut buf = vec![Complex32::new(0.0, 0.0); 48_000];
    tap.read(&mut buf).unwrap();
    assert_eq!(sink.take(), vec![(b - 15_000, Incomplete, 1)]);
    let mut per_read = Vec::new();
    loop {
        let (n, elapsed, peak) = timed_read(&mut tap, &mut buf);
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
        assert!(peak <= 65_536, "{peak}");
        per_read.push((n, sink.take(), sink.windows_ended.lock().unwrap().len()));
        if n == 0 {
            break;
        }
    }
    // The first gap: one counted run from the slot it broke. The second of
    // audio already in that slot does not reach a further slot boundary.
    let run = (u64::MAX / 4) / 180_000;
    let resumed = b + (run as i64) * 15_000;
    assert_eq!(
        per_read,
        vec![
            (48_000, vec![(b, Incomplete, run)], 0),
            (48_000, vec![], 0),
            // The second gap passes the clock's range: the slot in
            // progress is reported once and the window retires.
            (48_000, vec![(resumed, Incomplete, 1)], 1),
            // The input goes on without the window.
            (48_000, vec![], 1),
            (48_000, vec![], 1),
            (0, vec![], 1),
        ]
    );
    assert_eq!(*sink.windows_ended.lock().unwrap(), vec![WINDOW]);
    assert_eq!(*sink.inputs_ended.lock().unwrap(), 1);
}
