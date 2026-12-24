//! MAN-760 ticket scenario 3: reading a recording in packet-sized pieces gives
//! the same decode as reading it in full blocks. Both live loops gather a
//! source's reads into 2048-sample blocks before any per-batch work, so the
//! full event stream (not only its skeleton, as `replay_live_parity.rs`
//! compares) and the number of batches are the same at 20, 38 or 72 samples
//! per read, or an irregular schedule, as at 2048: across a reported gap
//! too. `decode_source` (the path `manta decode --json` writes from) already
//! repacks every read and is pinned here as well.

#[path = "support/man202.rs"]
mod support;

use manta_decode::events::DecoderEvent;
use manta_engine::latency::DecodeLatencyObserver;
use manta_engine::{
    decode_source, listen_inputs, listen_with_observers, open_inputs, InputSpec, ListenObservers,
    PipelineConfig, SessionClock, SharedObservers, TrackLifecycleObserver,
};
use manta_input::IqSource;
use num_complex::Complex32;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use support::{two_signal_30s, v1_30s, Chunked, Cut, Report, Scene};

const IRREGULAR: &[usize] = &[97, 1500, 4000, 333, 2048, 1, 1999, 777];

/// What one live run produced: every event, and how often the per-batch work
/// ran (the batch count and the decode-latency observation count).
#[derive(Debug, PartialEq)]
struct Run {
    events: Vec<DecoderEvent>,
    batches: u64,
    latency_observations: u64,
}

/// `listen_with_observers`, the single-input loop. Its batch count is the
/// lifecycle observer's `chunks`.
fn single(src: impl IqSource + 'static) -> Run {
    let lifecycle = Arc::new(TrackLifecycleObserver::default());
    let latency = Arc::new(DecodeLatencyObserver::default());
    let mut events = Vec::new();
    listen_with_observers(
        Box::new(src),
        &PipelineConfig::default(),
        Arc::new(AtomicBool::new(false)),
        ListenObservers {
            track_lifecycle: Some(lifecycle.clone()),
            decode_latency: Some(latency.clone()),
            ..Default::default()
        },
        |e| events.push(e.clone()),
        |_| {},
        |_| {},
    )
    .unwrap();
    Run {
        events,
        batches: lifecycle.snapshot().chunks,
        latency_observations: latency.snapshot().count,
    }
}

/// `listen_inputs` with `src` as its one input, under the replay clock. Its
/// batch count is how often `on_batch` ran.
fn multi(src: impl IqSource + Send + 'static) -> Run {
    let stop = Arc::new(AtomicBool::new(false));
    let spec = InputSpec {
        cw_policy: Default::default(),
        conditioning: Default::default(),
        name: "a".into(),
        open: Box::new(move || Ok(Box::new(src) as Box<dyn IqSource>)),
        freq_correction_ppm: 0.0,
        observers: Default::default(),
        spawn_band_hz: None,
    };
    let opened = open_inputs(vec![spec], stop).unwrap();
    let latency = Arc::new(DecodeLatencyObserver::default());
    let mut events = Vec::new();
    let mut batches = 0u64;
    listen_inputs(
        opened,
        &PipelineConfig::default(),
        SessionClock::Replay,
        SharedObservers {
            decode_latency: Some(latency.clone()),
            ..Default::default()
        },
        |e| events.push(e.clone()),
        |_| {},
        |_input, _n| batches += 1,
        |_end| {},
    )
    .unwrap();
    Run {
        events,
        batches,
        latency_observations: latency.snapshot().count,
    }
}

/// How many events of `got` differ from `want` (by position), and the first
/// index that does, for a readable failure.
fn difference(want: &[DecoderEvent], got: &[DecoderEvent]) -> String {
    let differ = want.iter().zip(got).filter(|(a, b)| a != b).count();
    let first = want.iter().zip(got).position(|(a, b)| a != b);
    format!(
        "{} vs {} events, {differ} differ by position, first at {first:?}",
        want.len(),
        got.len()
    )
}

fn assert_same(want: &Run, got: &Run, what: &str) {
    assert_eq!(
        want.events,
        got.events,
        "{what}: {}",
        difference(&want.events, &got.events)
    );
    assert_eq!(want.batches, got.batches, "{what}: batches");
    assert_eq!(
        want.latency_observations, got.latency_observations,
        "{what}: decode-latency observations"
    );
}

/// Both live loops, every schedule against 2048 samples per read.
fn check_live_loops(scene: &Scene, schedules: &[&[usize]], cut: Option<Cut>) {
    std::thread::scope(|s| {
        for loop_name in ["listen", "listen_inputs"] {
            s.spawn(move || {
                let run = |schedule: &[usize]| {
                    let src = Chunked::new(scene, schedule, cut);
                    match loop_name {
                        "listen" => single(src),
                        _ => multi(src),
                    }
                };
                let want = run(&[2048]);
                assert!(
                    want.events
                        .iter()
                        .any(|e| matches!(e, DecoderEvent::CharDecoded { .. })),
                    "{loop_name}: the scene must decode"
                );
                for schedule in schedules {
                    let got = run(schedule);
                    assert_same(
                        &want,
                        &got,
                        &format!("{loop_name}, cut {cut:?}, schedule {schedule:?}"),
                    );
                }
            });
        }
    });
}

/// AC1, AC4: packet-sized and irregular reads give the 2048-read events
/// and batch counts, through both live loops.
#[test]
fn live_loops_give_the_same_events_and_batches_at_any_read_size() {
    let scene = two_signal_30s();
    check_live_loops(&scene, &[&[20], &[38], &[72], IRREGULAR], None);
}

/// AC2: the same across a 150 ms loss at 12 s, reported as an unknown gap,
/// a discontinuity or a spliced loss.
#[test]
fn live_loops_give_the_same_events_at_any_read_size_across_a_gap() {
    let scene = two_signal_30s();
    std::thread::scope(|s| {
        for report in [Report::Unknown, Report::Disc(1200), Report::Missing] {
            let scene = &scene;
            s.spawn(move || {
                let cut = Cut::ms(12.0, 150.0, scene.fs, report);
                check_live_loops(scene, &[&[20], &[72]], Some(cut));
            });
        }
    });
}

/// AC3: `decode_source` (what `manta decode --json` writes from) gives the
/// same events and spots at 20 and 2048 samples per read.
#[test]
fn decode_gives_the_same_events_and_spots_at_packet_and_block_read_sizes() {
    let scenes = [("v1_30s", v1_30s()), ("two_signal_30s", two_signal_30s())];
    std::thread::scope(|s| {
        for (name, scene) in &scenes {
            s.spawn(move || {
                let decode = |schedule: &[usize]| {
                    let mut src = Chunked::new(scene, schedule, None);
                    decode_source(&mut src, &PipelineConfig::default()).unwrap()
                };
                let want = decode(&[2048]);
                let got = decode(&[20]);
                assert!(!want.spots.is_empty(), "{name} must spot");
                assert_eq!(
                    want.events,
                    got.events,
                    "{name}: {}",
                    difference(&want.events, &got.events)
                );
                assert_eq!(want.spots, got.spots, "{name}: spots");
            });
        }
    });
}

/// Forwards every `IqSource` method of `inner`, the continuity hooks
/// included, but returns at most `cap` samples per read.
struct ReadCap {
    inner: Box<dyn IqSource + Send>,
    cap: usize,
}

impl IqSource for ReadCap {
    fn sample_rate(&self) -> f64 {
        self.inner.sample_rate()
    }
    fn center_freq_hz(&self) -> f64 {
        self.inner.center_freq_hz()
    }
    fn rf_passband_hz(&self) -> (f64, f64) {
        self.inner.rf_passband_hz()
    }
    fn trusted_band_hz(&self) -> Option<(f64, f64)> {
        self.inner.trusted_band_hz()
    }
    fn device_sample_rate_hz(&self) -> Option<f64> {
        self.inner.device_sample_rate_hz()
    }
    fn analytic_guard_hz(&self) -> f64 {
        self.inner.analytic_guard_hz()
    }
    fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
        let n = buf.len().min(self.cap);
        self.inner.read(&mut buf[..n])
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
    fn health_counters(&self) -> Option<Arc<manta_input::InputHealthCounters>> {
        self.inner.health_counters()
    }
    fn iq_swapped(&self) -> bool {
        self.inner.iq_swapped()
    }
}

/// B3 (owner gate, bench host): scenario 3 on every recording of the frozen
/// corpus. `MANTA_READ_SIZE_CORPUS=<dir>` names the directory; each `*.wav`
/// and each manta recording in it is decoded at 20 and at 2048 samples per
/// read, through `decode_source` (events and spots) and `listen_inputs`
/// (events).
#[test]
#[ignore = "owner gate: needs the frozen bench corpus (MANTA_READ_SIZE_CORPUS)"]
fn corpus_recordings_decode_the_same_at_20_and_2048_samples_per_read() {
    let Some(dir) = std::env::var_os("MANTA_READ_SIZE_CORPUS") else {
        eprintln!("MANTA_READ_SIZE_CORPUS is not set: nothing to check");
        return;
    };
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    let mut checked = 0;
    let mut failures = Vec::new();
    for path in paths {
        let is_wav = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("wav"));
        let open: Box<dyn Fn() -> Box<dyn IqSource + Send>> = if is_wav {
            let p = path.clone();
            Box::new(move || Box::new(manta_input::WavIqSource::open(&p).unwrap()))
        } else if manta_input::is_native_recording(&path) {
            let p = path.clone();
            Box::new(move || {
                manta_input::open_iq_file(&p, manta_input::IqFileOptions::default()).unwrap()
            })
        } else {
            continue;
        };
        let capped = |cap: usize| ReadCap { inner: open(), cap };
        let decode =
            |cap: usize| decode_source(&mut capped(cap), &PipelineConfig::default()).unwrap();
        let (d20, d2048) = (decode(20), decode(2048));
        let (l20, l2048) = (multi(capped(20)), multi(capped(2048)));
        let same =
            d20.events == d2048.events && d20.spots == d2048.spots && l20.events == l2048.events;
        println!(
            "{}: {} (decode {} events, {} spots; listen_inputs {} events)",
            path.display(),
            if same { "same" } else { "DIFFERENT" },
            d2048.events.len(),
            d2048.spots.len(),
            l2048.events.len()
        );
        if !same {
            failures.push(path.display().to_string());
        }
        checked += 1;
    }
    assert!(checked > 0, "no recording found in {dir:?}");
    assert!(
        failures.is_empty(),
        "read size changed the decode: {failures:?}"
    );
}
