//! MAN-754: every track's decoder runs on the thread that decodes its
//! input, so decoding starts no worker threads. Before MAN-754 the first
//! batch with queued input started rayon's global pool (one thread per CPU,
//! kept for the life of the process), and every later batch woke it and
//! waited for it. Linux only: it counts `/proc/self/task`. This binary
//! holds exactly one `#[test]`, so no other test's threads move the count.
#![cfg(target_os = "linux")]

#[path = "support/man202.rs"]
mod support;

use manta_decode::events::DecoderEvent;
use manta_engine::{
    decode_samples, listen_inputs, open_inputs, InputSpec, PipelineConfig, SessionClock,
    SharedObservers,
};
use manta_input::IqSource;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use support::{two_signal_30s, Chunked};

fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").unwrap().count()
}

#[test]
fn decoding_leaves_no_worker_threads_behind() {
    let scene = two_signal_30s();
    let before = threads();

    let mut chars = 0usize;
    let specs: Vec<InputSpec> = ["a", "b"]
        .into_iter()
        .map(|name| {
            let src = Chunked::new(&scene, &[2048], None);
            InputSpec {
                cw_policy: Default::default(),
                conditioning: Default::default(),
                name: name.into(),
                open: Box::new(move || Ok(Box::new(src) as Box<dyn IqSource>)),
                freq_correction_ppm: 0.0,
                observers: Default::default(),
                spawn_band_hz: None,
            }
        })
        .collect();
    let opened = open_inputs(specs, Arc::new(AtomicBool::new(false))).unwrap();
    listen_inputs(
        opened,
        &PipelineConfig::default(),
        SessionClock::Replay,
        SharedObservers::default(),
        |e| chars += usize::from(matches!(e, DecoderEvent::CharDecoded { .. })),
        |_| {},
        |_, _| {},
        |_| {},
    )
    .unwrap();
    assert!(chars > 0, "the two-input run decoded nothing");
    assert_eq!(threads(), before, "listen_inputs left threads running");

    let report = decode_samples(
        &scene.samples,
        scene.fs,
        scene.center_freq_hz,
        &PipelineConfig::default(),
    )
    .unwrap();
    assert!(report
        .events
        .iter()
        .any(|e| matches!(e, DecoderEvent::CharDecoded { .. })));
    assert_eq!(threads(), before, "decode_samples left threads running");
}
