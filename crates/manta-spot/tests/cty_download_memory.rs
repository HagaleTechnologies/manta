//! MAN-797: measure the peak heap while parsing hostile country files.
use manta_spot::{cty::Table, reference::accept_cty, CTY_DAT};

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

fn ticket_body() -> String {
    let body = format!(
        "Hostile: 5: 8: {}: 40.0: 75.0: 5.0: QQ9:\n{}QQ9;\n",
        "N".repeat(1 << 20),
        "AA,".repeat(2_440_000)
    );
    assert_eq!(body.len(), 8_368_620);
    assert!(body.len() <= 8 * 1024 * 1024);
    body
}

fn bundled_plus(entity: &str) -> String {
    format!("{CTY_DAT}{entity}")
}

#[test]
fn a_body_of_colons_allocates_no_field_list() {
    let body = format!("{};", ":".repeat(7 << 20));
    let (table, peak) = heap::peak_during(|| Table::parse(&body));
    assert!(table.is_empty());
    assert!(peak <= 1 << 20, "peak={peak}");
}

#[test]
fn the_unchecked_parser_does_not_copy_an_entity_per_alias() {
    let aliases = (0..300).map(|i| format!("QQ9{i},")).collect::<String>();
    let body = bundled_plus(&format!(
        "Evil: 5: 8: {}: 40.0: 75.0: 5.0: QQ9:\n{aliases}QQ9;\n",
        "N".repeat(1 << 20)
    ));
    let (table, peak) = heap::peak_during(|| Table::parse(&body));
    assert!(peak <= 4 * body.len(), "peak={peak}");
    assert_eq!(table.lookup("QQ9AB").unwrap().continent.len(), 1 << 20);
}

#[test]
fn the_unchecked_parser_keeps_one_copy_of_an_entity_whatever_its_alias_count() {
    let body = ticket_body();
    let (table, peak) = heap::peak_during(|| Table::parse(&body));
    assert!(peak <= 2 * body.len(), "peak={peak}");
    assert_eq!(table.len(), 2);
    assert_eq!(table.lookup("QQ9AB").unwrap().continent.len(), 1 << 20);
}

#[test]
fn an_oversized_field_under_the_size_cap_is_rejected_before_any_copy() {
    let body = bundled_plus(&format!(
        "Evil: 5: 8: {}: 40.0: 75.0: 5.0: QQ9:\n{}QQ9;\n",
        "N".repeat(512 << 10),
        "AA,".repeat(100)
    ));
    assert!(body.len() <= 8 * CTY_DAT.len());
    let (result, peak) = heap::peak_during(|| accept_cty(&body, &Table::bundled()));
    assert_eq!(
        result.unwrap_err(),
        "entity \"Evil\" has a 524288-byte continent, over 16"
    );
    assert!(peak <= 2 * body.len(), "peak={peak}");
}

#[test]
fn an_alias_flood_under_the_size_cap_is_rejected_before_any_copy() {
    let body = bundled_plus(&format!(
        "Flood: 5: 8: NA: 40.0: 75.0: 5.0: QQ9:\n{}QQ9;\n",
        "AA,".repeat(200_000)
    ));
    assert!(body.len() <= 8 * CTY_DAT.len());
    let bundled = Table::bundled();
    let (result, peak) = heap::peak_during(|| accept_cty(&body, &bundled));
    assert_eq!(
        result.unwrap_err(),
        format!(
            "it lists over {} aliases, 8 times the built-in copy's {} prefixes",
            8 * bundled.len(),
            bundled.len()
        )
    );
    assert!(peak <= 2 * body.len(), "peak={peak}");
}

#[test]
fn the_tickets_8_mib_body_is_rejected_within_twice_its_size() {
    let body = ticket_body();
    let bundled = Table::bundled();
    let (result, peak) = heap::peak_during(|| accept_cty(&body, &bundled));
    assert_eq!(
        result.unwrap_err(),
        format!(
            "it is {} bytes, over 8 times the built-in copy's {}",
            body.len(),
            CTY_DAT.len()
        )
    );
    assert!(peak <= 2 * body.len(), "peak={peak}");
}
