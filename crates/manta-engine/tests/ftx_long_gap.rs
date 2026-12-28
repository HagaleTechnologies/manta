//! MAN-794: peak heap and record count while the FT8/FT4 slicer and tap cross long gaps.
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

struct GapSource {
    blocks: usize,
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
        if self.blocks == 34 {
            self.gap = Some(10_000_000 * 15 * 48_000);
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
#[test]
fn the_tap_reports_a_ten_million_slot_gap_as_one_result() {
    let sink = Arc::new(Recorder::default());
    let mut tap = attach(
        Box::new(GapSource {
            blocks: 36,
            gap: None,
        }),
        TapSpec {
            input: 0,
            epoch: UNIX_EPOCH + Duration::from_millis(B),
            windows: vec![WINDOW],
            placement: Placement::Replay,
            sink: sink.clone(),
            decoders: Arc::new(|_| Some(Box::new(Fake))),
        },
    );
    let mut buf = vec![Complex32::new(0.0, 0.0); 48_000];
    tap.read(&mut buf).unwrap();
    let (_, peak) = heap::peak_during(|| tap.read(&mut buf).unwrap());
    assert!(peak <= 65_536, "{peak}");
    while tap.read(&mut buf).unwrap() > 0 {}
    let rows = sink.0.lock().unwrap();
    assert_eq!(rows[0].slot_start_ms, B as i64 - 15_000);
    assert_eq!(rows[0].count, 1);
    let gap = rows.iter().find(|r| r.count == 10_000_000).unwrap();
    assert_eq!(gap.outcome, CycleOutcome::Incomplete);
    assert_eq!(gap.slot_start_ms, B as i64);
    assert!(rows
        .iter()
        .any(|r| r.slot_start_ms == B as i64 + 150_000_000_000
            && r.outcome == CycleOutcome::Incomplete
            && r.count == 1));
    assert!(rows
        .iter()
        .any(|r| r.slot_start_ms == B as i64 + 150_000_015_000
            && r.outcome == CycleOutcome::Decoded
            && r.count == 1));
}
