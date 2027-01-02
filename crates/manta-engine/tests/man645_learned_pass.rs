//! MAN-645 Phase 4 engine tests: the learned second reader's scheduler
//! pass, end to end through `decode_samples` (AC1, AC2, AC11) and at the
//! pass level through `manta_engine::learned::pass::LearnedPass` (AC10,
//! and the D10 rule behind AC13's `live_paths_collect_no_attempts`).
//!
//! Scenes: testkit vector `vw3` (fading hand-key) and a 30 s two-station
//! fixture (W1AW at +20 dB, AB2KLK at +6 dB, 500 Hz SNR, seed 7), the same
//! one `manta-cli/tests/man645_learned_cli.rs` decodes. No trained weights
//! exist yet, so the readers here are the seeded S-shape model (AC2's C0
//! control) and a scripted `FakeReader` whose reading is fixed.

use manta_decode::decoder::LearnedMode;
use manta_decode::learned::{
    seeded_weights, token_index, CwnShape, Hop, Model, ReadChar, Reader, Reading,
};
use manta_engine::learned::pass::{
    LearnedPass, BUDGET_WINDOW_SECS, GLOBAL_WINDOW_CAP_SECS, LOOKAHEAD_SECS, TRACK_WINDOW_CAP_SECS,
    WINDOW_MAX_SECS,
};
use manta_engine::refine::RefineBuffers;
use manta_engine::{decode_samples, DecodeReport, PipelineConfig};
use manta_testkit::scene::{render_signal, SignalSpec, MASTER_SCALE};
use manta_testkit::sensitivity::{payload, CHAR_GAP_UNITS, RISE_MS, WEIGHT, WORD_GAP_UNITS};
use num_complex::Complex32;
use std::sync::Arc;

const FS: f64 = 96_000.0;
const CENTER_HZ: f64 = 14_000_000.0;
const DURATION_S: f64 = 30.0;
const SEED: u64 = 7;

/// One keyed station at standard 1:3:7 timing, looped.
fn station(call: &str, freq_hz: f64, snr_500_db: f32) -> SignalSpec {
    SignalSpec {
        text: payload(call),
        loop_text: true,
        wpm: 20.0,
        offset_hz: freq_hz - CENTER_HZ,
        snr_2500_db: snr_500_db - 6.9897,
        jitter: None,
        qsb: None,
        watterson: None,
        char_wpm: None,
        weight: WEIGHT,
        char_gap_units: CHAR_GAP_UNITS,
        word_gap_units: WORD_GAP_UNITS,
        rise_ms: RISE_MS,
        dit_units: 1.0,
        element_gap_units: 1.0,
    }
}

/// `stations` (call, frequency, 500 Hz SNR), each looping its payload
/// for `duration_s`, over unit AWGN: `(iq, fs, center)`.
fn scene(stations: &[(&str, f64, f32)], duration_s: f64) -> (Vec<Complex32>, f64, f64) {
    let mut acc = vec![Complex32::new(0.0, 0.0); (duration_s * FS) as usize];
    for &(call, freq, snr) in stations {
        let (part, _) = render_signal(&station(call, freq, snr), FS, duration_s).unwrap();
        for (a, p) in acc.iter_mut().zip(part) {
            *a += p;
        }
    }
    manta_testkit::noise::add_unit_awgn(&mut acc, SEED);
    for s in acc.iter_mut() {
        *s *= MASTER_SCALE;
    }
    (acc, FS, CENTER_HZ)
}

/// The two-station fixture's samples: `(iq, fs, center)`.
fn two_stations() -> (Vec<Complex32>, f64, f64) {
    scene(
        &[("W1AW", 14_012_340.0, 20.0), ("AB2KLK", 13_964_000.0, 6.0)],
        DURATION_S,
    )
}

/// Testkit vector `vw3`'s samples: `(iq, fs, center)`.
fn vw3() -> (Vec<Complex32>, f64, f64) {
    let spec = manta_testkit::vectors::vw3();
    let samples = manta_testkit::vectors::render(&spec).unwrap().samples;
    (samples, spec.fs, spec.center_freq_hz)
}

/// The seeded S-shape model the CLI test writes to disk, loaded.
fn seeded_reader() -> Arc<dyn Reader> {
    let weights = seeded_weights(CwnShape::S, 0x006d_616e_7461);
    Arc::new(Model::from_weights(&weights).unwrap())
}

/// A scripted reader: every window reads as `word`, its characters
/// spread evenly over the window's hops at confidence 0.99, so the
/// selection always lands on it.
#[derive(Debug)]
struct FakeReader {
    word: &'static str,
}

impl Reader for FakeReader {
    fn read(&self, hops: &[Hop]) -> Reading {
        let (Some(first), Some(last)) = (hops.first(), hops.last()) else {
            return Reading::default();
        };
        let (a, b) = (first.sample_ts, last.sample_ts);
        let n = self.word.len() as u64;
        Reading {
            chars: self
                .word
                .chars()
                .enumerate()
                .map(|(i, c)| ReadChar {
                    token: token_index(c).unwrap(),
                    confidence: 0.99,
                    sample_ts: a + (b - a) * (i as u64 + 1) / (n + 1),
                })
                .collect(),
        }
    }
}

/// The default pipeline with the learned keys set: `mode`, a weights
/// path (never read by the engine; the CLI loads it), `admit_below`, and
/// `reader` attached.
fn learned_cfg(
    mode: LearnedMode,
    admit_below: f32,
    reader: Option<Arc<dyn Reader>>,
) -> PipelineConfig {
    let mut cfg = PipelineConfig::default();
    cfg.decode.refine.learned = mode;
    cfg.decode.refine.learned_weights = Some("cwn-s.mlw".into());
    cfg.decode.refine.learned_admit_below = admit_below;
    cfg.decode.learned_reader = reader;
    cfg
}

fn decode(scene: &(Vec<Complex32>, f64, f64), cfg: &PipelineConfig) -> DecodeReport {
    decode_samples(&scene.0, scene.1, scene.2, cfg).unwrap()
}

fn json<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap()
}

/// AC1: `learned = "off"` with a weights path, `learned_admit_below =
/// 1.0` and a reader attached gives the same report, byte for byte, as a
/// default decode, and carries no `learned` object.
#[test]
fn learned_off_output_is_byte_identical_to_default() {
    let scene = two_stations();
    let plain = decode(&scene, &PipelineConfig::default());
    let off = decode(
        &scene,
        &learned_cfg(LearnedMode::Off, 1.0, Some(seeded_reader())),
    );
    assert!(off.learned.is_none());
    assert_eq!(json(&plain), json(&off));
}

/// AC2 (MAN-620's C0 control): `learned = "observe"` with the seeded
/// model and `learned_admit_below = 1.0` leaves spots and events
/// identical to `off`, on `vw3` and on the two-station fixture (the plan
/// also names two `bench sensitivity` poor-fading series; they are not
/// run here). Across the two scenes the attempts are non-empty, every
/// read attempt carries a guard outcome, and none is applied.
#[test]
fn observe_mode_leaves_spots_and_events_identical() {
    let mut attempts = 0usize;
    for scene in [vw3(), two_stations()] {
        let off = decode(&scene, &PipelineConfig::default());
        let observe = decode(
            &scene,
            &learned_cfg(LearnedMode::Observe, 1.0, Some(seeded_reader())),
        );
        assert_eq!(json(&off.spots), json(&observe.spots));
        assert_eq!(json(&off.events), json(&observe.events));
        let learned = observe.learned.expect("observe reports a learned object");
        for a in &learned.attempts {
            assert!(!a.applied, "observe applied {a:?}");
            match a.outcome {
                "budget" | "bufferMiss" => assert_eq!(a.hops, 0),
                other => assert!(
                    [
                        "changed",
                        "unchanged",
                        "uncorroborated",
                        "rejected",
                        "orphaned",
                        "noReading",
                    ]
                    .contains(&other),
                    "{a:?}"
                ),
            }
        }
        assert_eq!(learned.totals.attempts, learned.attempts.len() as u64);
        attempts += learned.attempts.len();
    }
    assert!(attempts > 0, "the scenes admit at least one word");
}

/// AC11: in `apply` mode, a reader whose reading is a call no other copy
/// supports changes no word, so the spot list stays identical to `off`.
#[test]
fn uncorroborated_readings_leave_spots_unchanged() {
    let scene = two_stations();
    let off = decode(&scene, &PipelineConfig::default());
    let reader: Arc<dyn Reader> = Arc::new(FakeReader { word: "K7QXZ" });
    let apply = decode(&scene, &learned_cfg(LearnedMode::Apply, 1.0, Some(reader)));
    assert_eq!(json(&off.spots), json(&apply.spots));
    let learned = apply.learned.expect("apply reports a learned object");
    assert!(learned.totals.read > 0, "{:?}", learned.totals);
    assert_eq!(learned.totals.changed, 0, "{:?}", learned.totals);
    assert!(learned.attempts.iter().all(|a| !a.applied));
}

/// The events a default decode of the two-station fixture emits.
fn fixture_events() -> Vec<manta_decode::events::DecoderEvent> {
    decode(&two_stations(), &PipelineConfig::default()).events
}

/// Replays `events` into a fresh validator, running `pass` after every
/// word boundary at the stream's latest timestamp, as the engine runs it
/// after every batch. Returns each run's instant and what it drained.
fn replay(
    events: &[manta_decode::events::DecoderEvent],
    pass: &mut LearnedPass,
) -> Vec<(u64, manta_engine::learned::LearnedRun)> {
    let cfg = PipelineConfig::default();
    let refine = cfg.decode.refine.clone();
    let buffers = RefineBuffers::new(&refine);
    let mut validator = cfg.validator(FS).unwrap();
    replay_into(events, pass, &buffers, &mut validator, &refine)
}

/// [`replay`] over a caller's buffers and validator, so a test can run
/// the pass again afterwards.
fn replay_into(
    events: &[manta_decode::events::DecoderEvent],
    pass: &mut LearnedPass,
    buffers: &RefineBuffers,
    validator: &mut manta_spot::Validator,
    refine: &manta_decode::decoder::RefineConfig,
) -> Vec<(u64, manta_engine::learned::LearnedRun)> {
    use manta_decode::events::DecoderEvent as E;
    let mut now = 0u64;
    let mut runs = Vec::new();
    for ev in events {
        let ts = match ev {
            E::ReadingsHeld { sample_ts, .. }
            | E::CharDecoded { sample_ts, .. }
            | E::WordBoundary { sample_ts, .. }
            | E::TrackMeta { sample_ts, .. }
            | E::TimingUpdate { sample_ts, .. }
            | E::KeyTransition { sample_ts, .. } => *sample_ts,
            _ => now,
        };
        now = now.max(ts);
        let _ = validator.ingest(ev);
        if matches!(ev, E::WordBoundary { .. }) {
            let _ = pass.run(buffers, validator, refine, now);
            runs.push((now, pass.take_run()));
        }
    }
    runs
}

/// Every run's totals folded into one.
fn total_attempts(runs: &[(u64, manta_engine::learned::LearnedRun)]) -> u64 {
    runs.iter().map(|(_, r)| r.totals.attempts).sum()
}

/// A pass over `FakeReader` in `observe` mode, admitting every
/// call-shaped word.
fn fake_pass() -> LearnedPass {
    LearnedPass::new(
        Arc::new(FakeReader { word: "K7QXZ" }),
        LearnedMode::Observe,
        1.0,
        FS,
    )
}

/// AC13 / D10: a pass that was never asked to collect -- what every live
/// path (`run`, `listen`, multi-input) builds, since only the offline
/// `decode_source_observed` calls `set_learned_collect(true)` -- keeps
/// the totals and no attempt records.
#[test]
fn live_paths_collect_no_attempts() {
    let events = fixture_events();
    let mut live = fake_pass();
    let runs = replay(&events, &mut live);
    assert!(total_attempts(&runs) > 0);
    assert!(runs.iter().all(|(_, r)| r.attempts.is_empty()));

    let mut offline = fake_pass();
    offline.collect_attempts(true);
    let runs = replay(&events, &mut offline);
    let kept: usize = runs.iter().map(|(_, r)| r.attempts.len()).sum();
    assert_eq!(kept as u64, total_attempts(&runs));
}

/// AC10: a candidate whose span is not retained (here, an empty buffer)
/// is a `bufferMiss`, charged and never read.
#[test]
fn span_not_retained_is_a_buffer_miss() {
    let events = fixture_events();
    let mut pass = fake_pass();
    pass.collect_attempts(true);
    let runs = replay(&events, &mut pass);
    let misses: u64 = runs.iter().map(|(_, r)| r.totals.buffer_miss).sum();
    let reads: u64 = runs.iter().map(|(_, r)| r.totals.read).sum();
    assert!(misses > 0);
    assert_eq!(reads, 0);
    for (_, r) in &runs {
        assert!(r
            .attempts
            .iter()
            .all(|a| matches!(a.outcome, "bufferMiss" | "budget") && a.hops == 0));
    }
}

/// AC10: each word is taken on at most once, however many runs see it
/// as a candidate.
#[test]
fn a_word_is_read_at_most_once() {
    let events = fixture_events();
    let mut pass = fake_pass();
    pass.collect_attempts(true);
    let runs = replay(&events, &mut pass);
    let mut seen = std::collections::BTreeSet::new();
    for (_, r) in &runs {
        for a in &r.attempts {
            assert!(seen.insert((a.track_id, a.span)), "taken twice: {a:?}");
        }
    }
    assert!(!seen.is_empty());
}

/// A long-running decode keeps the read-once keys and per-track budget
/// state only while they can matter: once the stream is past the
/// lookback window and the budget window, a run drops both.
#[test]
fn bookkeeping_expires_behind_the_lookback_and_budget_windows() {
    let events = fixture_events();
    let mut pass = fake_pass();
    let cfg = PipelineConfig::default();
    let refine = cfg.decode.refine.clone();
    let buffers = RefineBuffers::new(&refine);
    let mut validator = cfg.validator(FS).unwrap();
    let runs = replay_into(&events, &mut pass, &buffers, &mut validator, &refine);
    assert!(total_attempts(&runs) > 0);
    let (keys, tracks) = pass.retained();
    assert!(
        keys > 0 && tracks > 0,
        "nothing held: {keys} keys, {tracks} tracks"
    );
    let last = runs.last().map(|(t, _)| *t).unwrap();
    let later = last + ((refine.lookback_secs + BUDGET_WINDOW_SECS + 1.0) * FS) as u64;
    let _ = pass.run(&buffers, &mut validator, &refine, later);
    let after = pass.take_run();
    assert_eq!(after.totals.attempts, 0);
    assert_eq!(pass.retained(), (0, 0));
}

/// AC10: a candidate is taken on only once the stream is 1 s past its
/// span end.
#[test]
fn reading_waits_for_one_second_of_lookahead() {
    let events = fixture_events();
    let mut pass = fake_pass();
    pass.collect_attempts(true);
    let runs = replay(&events, &mut pass);
    let mut n = 0;
    for (now, r) in &runs {
        for a in &r.attempts {
            assert!(*now >= a.span.1 + FS as u64, "at {now}: {a:?}");
            n += 1;
        }
    }
    assert!(n > 0);
}

/// AC10 / D7: the window is 2 s of run-up before the span and 1 s of
/// look-ahead after it, shrinking so the whole stays within 10 s.
#[test]
fn window_is_two_seconds_before_and_one_after_capped_at_ten() {
    let events = fixture_events();
    let mut pass = fake_pass();
    pass.collect_attempts(true);
    let runs = replay(&events, &mut pass);
    let attempts: Vec<_> = runs.iter().flat_map(|(_, r)| r.attempts.iter()).collect();
    assert!(!attempts.is_empty());
    for a in attempts {
        let span_s = (a.span.1 - a.span.0) as f64 / FS;
        let runup = ((WINDOW_MAX_SECS - span_s) * 2.0 / 3.0).min(2.0);
        let lookahead = (WINDOW_MAX_SECS - span_s - runup).min(LOOKAHEAD_SECS);
        assert_eq!(
            a.window,
            (
                a.span.0.saturating_sub((runup * FS) as u64),
                a.span.1 + (lookahead * FS) as u64
            ),
            "{a:?}"
        );
        assert!((a.window.1 - a.window.0) as f64 / FS <= WINDOW_MAX_SECS + 1e-9);
        if span_s <= 7.0 && a.span.0 >= (2.0 * FS) as u64 {
            assert_eq!(a.span.0 - a.window.0, (2.0 * FS) as u64, "{a:?}");
            assert_eq!(a.window.1 - a.span.1, FS as u64, "{a:?}");
        }
    }
}

/// Replays a 60 s scene of `stations` (all at +20 dB) through a
/// collecting pass; returns every attempt with the instant it was taken.
fn replay_scene(stations: &[(&str, f64)]) -> Vec<(u64, manta_engine::learned::LearnedAttempt)> {
    let stations: Vec<(&str, f64, f32)> = stations.iter().map(|&(c, f)| (c, f, 20.0)).collect();
    let events = decode(&scene(&stations, 60.0), &PipelineConfig::default()).events;
    let mut pass = fake_pass();
    pass.collect_attempts(true);
    replay(&events, &mut pass)
        .into_iter()
        .flat_map(|(now, r)| r.attempts.into_iter().map(move |a| (now, a)))
        .collect()
}

/// A charged attempt's window seconds (D7: every attempt the budget let
/// through is charged its planned window, read or not).
fn window_secs(a: &manta_engine::learned::LearnedAttempt) -> f64 {
    (a.window.1 - a.window.0) as f64 / FS
}

/// Window seconds charged in the 60 s of stream time up to and
/// including `now`, over the attempts `keep` selects.
fn spent(
    attempts: &[(u64, manta_engine::learned::LearnedAttempt)],
    now: u64,
    keep: impl Fn(&manta_engine::learned::LearnedAttempt) -> bool,
) -> f64 {
    let cutoff = now.saturating_sub((BUDGET_WINDOW_SECS * FS) as u64);
    attempts
        .iter()
        .filter(|(t, a)| *t > cutoff && *t <= now && a.outcome != "budget" && keep(a))
        .map(|(_, a)| window_secs(a))
        .sum()
}

/// AC10: one track is charged at most 30 s of reader window per 60 s of
/// stream time; a candidate that would go over gives `budget` and is
/// never retried.
#[test]
fn per_track_budget_caps_window_time() {
    let attempts = replay_scene(&[("W1AW", 14_012_340.0)]);
    let over: Vec<_> = attempts
        .iter()
        .filter(|(_, a)| a.outcome == "budget")
        .collect();
    assert!(!over.is_empty(), "a lone 60 s station reaches the cap");
    for (now, a) in &attempts {
        let track = spent(&attempts, *now, |b| b.track_id == a.track_id);
        assert!(track <= TRACK_WINDOW_CAP_SECS + 1e-9, "{track} s at {now}");
    }
    for (now, a) in over {
        let track = spent(&attempts, *now, |b| b.track_id == a.track_id);
        assert!(track + window_secs(a) > TRACK_WINDOW_CAP_SECS, "{a:?}");
        let again = attempts
            .iter()
            .filter(|(_, b)| b.track_id == a.track_id && b.span == a.span)
            .count();
        assert_eq!(again, 1, "an over-budget word is not retried: {a:?}");
    }
}

/// AC10: across every track, at most 120 s of reader window is charged
/// per 60 s of stream time, and the global cap turns candidates away
/// that their own track's cap would have let through.
#[test]
fn global_budget_caps_window_time() {
    let attempts = replay_scene(&[
        ("W1AW", 14_002_000.0),
        ("K2ABC", 14_006_000.0),
        ("N3XYZ", 14_010_000.0),
        ("W4QRP", 14_014_000.0),
        ("K5DEF", 14_018_000.0),
        ("N6GHI", 14_022_000.0),
    ]);
    for (now, _) in &attempts {
        let global = spent(&attempts, *now, |_| true);
        assert!(
            global <= GLOBAL_WINDOW_CAP_SECS + 1e-9,
            "{global} s at {now}"
        );
    }
    let by_global = attempts
        .iter()
        .filter(|(now, a)| {
            a.outcome == "budget"
                && spent(&attempts, *now, |b| b.track_id == a.track_id) + window_secs(a)
                    <= TRACK_WINDOW_CAP_SECS
        })
        .inspect(|(now, a)| {
            assert!(spent(&attempts, *now, |_| true) + window_secs(a) > GLOBAL_WINDOW_CAP_SECS);
        })
        .count();
    assert!(by_global > 0, "six 60 s stations reach the global cap");
}

/// A whole in-memory scene as a live source, read 65 536 samples at a
/// time.
struct SceneSource {
    iq: Vec<Complex32>,
    fs: f64,
    center: f64,
    at: usize,
}

impl manta_input::IqSource for SceneSource {
    fn sample_rate(&self) -> f64 {
        self.fs
    }

    fn center_freq_hz(&self) -> f64 {
        self.center
    }

    fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
        let n = 65_536.min(buf.len()).min(self.iq.len() - self.at);
        buf[..n].copy_from_slice(&self.iq[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// `listen` over `scene` with `cfg`: the spots it emitted (as JSON) and
/// the classical scheduler's eight counters, read back through the
/// decode-quality observer.
fn listen_counters(scene: &(Vec<Complex32>, f64, f64), cfg: &PipelineConfig) -> (String, [u64; 8]) {
    let quality = Arc::new(manta_engine::DecodeQualityObserver::new());
    let observers = manta_engine::listen::ListenObservers {
        decode_quality: Some(quality.clone()),
        ..Default::default()
    };
    let mut spots = Vec::new();
    manta_engine::listen::listen_with_observers(
        Box::new(SceneSource {
            iq: scene.0.clone(),
            fs: scene.1,
            center: scene.2,
            at: 0,
        }),
        cfg,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        observers,
        |_| {},
        |s| spots.push(json(s)),
        |_| {},
    )
    .unwrap();
    (spots.join("\n"), quality.snapshot().refine)
}

/// AC10: the learned pass adds nothing to the classical scheduler's
/// eight counters. A live `listen` of the two-station fixture reports the
/// same counters and the same spots with `learned` off, in `observe` with
/// the seeded model, and in `apply` with a reader whose readings nothing
/// corroborates. Bound: the classical scheduler admits no word on this
/// scene (its counters are all zero in every mode), so this shows the
/// learned pass's work is not counted there; it does not exercise a
/// classical admission running beside a learned one.
#[test]
fn classical_scheduler_counters_are_unchanged_by_the_learned_pass() {
    let scene = two_stations();
    let (off_spots, off) = listen_counters(&scene, &PipelineConfig::default());
    let observe_cfg = learned_cfg(LearnedMode::Observe, 1.0, Some(seeded_reader()));
    let apply_cfg = learned_cfg(
        LearnedMode::Apply,
        1.0,
        Some(Arc::new(FakeReader { word: "K7QXZ" })),
    );
    for cfg in [observe_cfg, apply_cfg] {
        let (spots, counters) = listen_counters(&scene, &cfg);
        assert_eq!(counters, off);
        assert_eq!(spots, off_spots);
    }
}
