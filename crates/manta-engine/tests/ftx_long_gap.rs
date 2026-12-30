//! MAN-794: allocated bytes, time and record count while the FT8/FT4 slicer and tap cross long gaps.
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
        static BYTES: Cell<Option<usize>> = const { Cell::new(None) };
    }

    pub struct Tracking;

    fn note(size: usize) {
        let _ = BYTES.try_with(|bytes| {
            if let Some(total) = bytes.get() {
                bytes.set(Some(total.saturating_add(size)));
            }
        });
    }

    // SAFETY: allocation calls keep System's arguments and contract.
    // The counter touches only a const-initialized thread-local cell.
    unsafe impl GlobalAlloc for Tracking {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            note(layout.size());
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            note(layout.size());
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            note(new_size);
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    /// Count bytes requested on this thread, including reallocations.
    /// Frees cannot hide allocations made during the measured call.
    pub fn allocated_during<R>(f: impl FnOnce() -> R) -> (R, usize) {
        BYTES.set(Some(0));
        let result = f();
        (result, BYTES.replace(None).unwrap_or(0))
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
        let (_, bytes) = heap::allocated_during(|| {
            s.gap(10_000_000 * mode.slot_ms() as u64 * 24, 24_000.0, |slot| {
                slots.push(slot)
            })
        });
        assert!(bytes <= 4096, "{bytes}");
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
    let (_, bytes) = heap::allocated_during(|| s.gap(u64::MAX, 24_000.0, |slot| slots.push(slot)));
    assert!(now.elapsed() < Duration::from_secs(1));
    assert!(bytes <= 4096, "{bytes}");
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
struct Recorder(Mutex<Vec<SlotResult>>);
impl Recorder {
    /// The results since the last call, as `(start, outcome, count)`.
    fn take(&self) -> Vec<(i64, CycleOutcome, u64)> {
        std::mem::take(&mut *self.0.lock().unwrap())
            .into_iter()
            .map(|r| (r.slot_start_ms, r.outcome, r.count))
            .collect()
    }
}
impl FtxSink for Recorder {
    fn slot(&self, result: SlotResult) {
        self.0.lock().unwrap().push(result);
    }
    fn input_ended(&self, _: usize) {}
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
    let (_, bytes) = heap::allocated_during(|| tap.read(&mut buf).unwrap());
    assert!(bytes <= 65_536, "{bytes}");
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
    // The first gap: one counted run from the slot it broke. The second of
    // audio already in that slot does not reach a further slot boundary.
    let run = (u64::MAX / 4) / 180_000;
    let resumed = b + (run as i64) * 15_000;
    for (expected_n, expected_slots) in [
        (48_000, &[(b, Incomplete, run)][..]),
        (48_000, &[]),
        // The second gap reports the slot in progress and ends the window.
        (48_000, &[(resumed, Incomplete, 1)]),
        (48_000, &[]),
        (48_000, &[]),
        (0, &[]),
    ] {
        let now = std::time::Instant::now();
        let (n, bytes) = heap::allocated_during(|| tap.read(&mut buf).unwrap());
        assert!(now.elapsed() < Duration::from_secs(1));
        assert!(bytes <= 65_536, "{bytes}");
        assert_eq!(n, expected_n);
        assert_eq!(sink.take(), expected_slots);
    }
}
