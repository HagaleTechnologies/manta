//! MAN-760 AC8: what packet-sized reads cost against full-block reads, in
//! CPU-seconds, through `listen_inputs` with one input. A profiling harness,
//! not a CI gate (AGENTS.md, "CPU budget"): `#[ignore]`, Unix only. Run it
//! in a release build, and compare builds back to back:
//!
//! ```sh
//! cargo test --release -p manta-engine --locked --test read_size_cost -- --ignored --nocapture
//! ```
//!
//! Since MAN-754 decoding starts no pool, so `RAYON_NUM_THREADS` changes
//! nothing; the printed `pool` label stays so output from older builds
//! still compares.
//!
//! It prints the median of three runs per scene and read size, and each
//! cell's ratio to the 2048-sample cell (the shape a file gives). Results:
//! docs/DECISIONS/2026-12-24-man760-live-reads-fill-full-blocks.md, "Cost by
//! read size".
#![cfg(unix)]

#[path = "support/man202.rs"]
mod support;

use manta_engine::{
    listen_inputs, open_inputs, InputSpec, PipelineConfig, SessionClock, SharedObservers,
};
use manta_input::IqSource;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use support::{two_signal_30s, Chunked, Scene};

/// `(user + sys)` CPU seconds this process has used so far
/// (`getrusage(RUSAGE_SELF)`, as `tests/cpu_budget.rs` measures it).
fn cpu_seconds() -> f64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    assert_eq!(rc, 0, "getrusage failed");
    let to_secs = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1_000_000.0;
    to_secs(usage.ru_utime) + to_secs(usage.ru_stime)
}

/// CPU-seconds `listen_inputs` spends on `scene` read `read` samples at a
/// time, unpaced (replay clock).
fn cost(scene: &Scene, read: usize) -> f64 {
    let src = Chunked::new(scene, &[read], None);
    let spec = InputSpec {
        cw_policy: Default::default(),
        conditioning: Default::default(),
        name: "a".into(),
        open: Box::new(move || Ok(Box::new(src) as Box<dyn IqSource>)),
        freq_correction_ppm: 0.0,
        observers: Default::default(),
        spawn_band_hz: None,
    };
    let opened = open_inputs(vec![spec], Arc::new(AtomicBool::new(false))).unwrap();
    let before = cpu_seconds();
    listen_inputs(
        opened,
        &PipelineConfig::default(),
        SessionClock::Replay,
        SharedObservers::default(),
        |_| {},
        |_| {},
        |_, _| {},
        |_| {},
    )
    .unwrap();
    cpu_seconds() - before
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

#[test]
#[ignore = "profiling harness (MAN-760 AC8), not a CI gate"]
fn read_size_cpu_cost() {
    let two_signal = two_signal_30s();
    let (noise, _) = manta_testkit::scene::render_scene(&[], two_signal.fs, 30.0, Some(1)).unwrap();
    let noise = Scene {
        samples: Arc::new(noise),
        fs: two_signal.fs,
        center_freq_hz: two_signal.center_freq_hz,
    };
    let pool = std::env::var("RAYON_NUM_THREADS").unwrap_or_else(|_| "default".into());
    for (name, scene) in [("two_signal_30s", &two_signal), ("noise_30s", &noise)] {
        let mut full = f64::NAN;
        for read in [2048, 72, 20] {
            let cpu = median((0..3).map(|_| cost(scene, read)).collect());
            if read == 2048 {
                full = cpu;
            }
            println!(
                "pool {pool}, {name}, {read} samples per read: {cpu:.2} CPU-s, {:.2}x the 2048 cell",
                cpu / full
            );
        }
    }
}
