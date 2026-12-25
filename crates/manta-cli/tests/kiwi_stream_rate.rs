//! MAN-758: a KiwiSDR input streams at 12000 S/s by default instead of 96000,
//! so its detector runs 128 channels for the receiver's 10 kHz passband
//! instead of 1,024 (docs/DECISIONS/2026-12-24-man758-kiwi-stream-rate.md).
//!
//! Three groups of tests:
//!
//! - **The CLI reports the chosen rate.** `manta check` against a fake
//!   receiver prints a 12000 Hz stream by default, the rate a
//!   `--capture-rate-hz` of 24000 or 96000 picks, the decimated 6000 Hz
//!   stream, and the existing startup error for a rate no power of two
//!   reaches from 12000. A no-socket check pins the 128 channels and 105
//!   crash-filter live channels the default stream builds.
//! - **Callsign parity (ticket scenario 2).** One synthetic SND stream is
//!   read through the real `KiwiIqSource` at 96000, 24000 and 12000 S/s and
//!   decoded offline with `decode_samples`, which does not depend on read
//!   sizes, so the comparison is deterministic. Every rate must spot exactly
//!   the same callsigns, and none outside the injected set.
//! - **A 96 kS/s capture replays to the same calls at 12000.** A KiwiSDR
//!   input's `--record-iq` file held a 96 kS/s stream before MAN-758; the
//!   test decimates such a stream by 8, serves it through the fake receiver
//!   at 12 kS/s, and requires the same calls from both paths. The `#[ignore]`
//!   twin runs the comparison on a real recording named by
//!   `MANTA_KIWI_RECORDING` (the owner's gate), at 96000, 24000 and 12000,
//!   each over four hop phases (MAN-818).
//!
//! The parity fake receiver lives here rather than in `common/mod.rs`:
//! common's receiver paces real time and reports exactly 12000 Hz, while
//! these tests send unpaced frames at a real receiver's ~11,998.94 Hz.

mod common;

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use manta_input::kiwi::{KiwiIqSource, DEFAULT_STREAM_RATE_HZ};
use manta_input::IqSource;
use manta_testkit::scene::{render_scene, QsbSine, SignalSpec};
use num_complex::Complex32;
use tungstenite::Message;

const CENTER_HZ: f64 = 7_030_000.0;
/// The KiwiSDR's ±5 kHz IQ passband (`manta_input::kiwi::IQ_PASSBAND_HZ`).
const KIWI_PASSBAND_HZ: (f64, f64) = (-5_000.0, 5_000.0);
/// What a real receiver reports: its own clock, a little under 12 kHz.
const REAL_RECEIVER_RATE: &str = "11998.937786";
/// What a receiver serving a decimated 12 kS/s replay reports.
const EXACT_12K_RATE: &str = "12000.000";
const SCENE_RATE_HZ: f64 = 12_000.0;

// ---------------------------------------------------------------------
// CLI: `manta check` reports the stream rate
// ---------------------------------------------------------------------

/// Runs `manta check` against a fresh real-time fake receiver
/// (`common::fake_kiwi_streaming`), with `extra` after the source flags.
fn kiwi_check(extra: &[&str]) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let done = Arc::new(AtomicBool::new(false));
    let server = {
        let done = Arc::clone(&done);
        std::thread::spawn(move || common::fake_kiwi_streaming(listener, done))
    };
    let port = port.to_string();
    let mut args = vec![
        "check",
        "--kiwi-host",
        "127.0.0.1",
        "--kiwi-port",
        port.as_str(),
        "--kiwi-freq-hz",
        "7030000",
    ];
    args.extend_from_slice(extra);
    let output = common::manta().args(&args).output().unwrap();
    done.store(true, Ordering::Relaxed);
    // The server's own result does not matter: a refused startup never
    // connects, and the accept loop then gives up at its own deadline.
    let _ = server.join();
    output
}

fn stdout_of(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

/// AC1: with no `--capture-rate-hz`, a KiwiSDR input streams at 12000 S/s
/// and keeps its ±5 kHz passband.
#[test]
fn a_default_kiwi_check_reports_a_12000_hz_stream() {
    let stdout = stdout_of(&kiwi_check(&["--duration", "2"]));
    for want in [
        "Stream sample rate: 12000 Hz",
        "Passband offsets: -5000 to 5000 Hz",
        "Samples received: 24000 (2.000 s)",
    ] {
        assert!(stdout.contains(want), "missing {want:?}:\n{stdout}");
    }
}

/// AC5, AC6: 24000 and 96000 pick the stream rate directly (96000 is the
/// pre-MAN-758 path); 6000 decimates from the 12000 default.
#[test]
fn a_capture_rate_picks_the_kiwi_stream_rate() {
    for (rate, wants) in [
        (
            "24000",
            &[
                "Stream sample rate: 24000 Hz",
                "Passband offsets: -5000 to 5000 Hz",
                "Samples received: 48000 (2.000 s)",
            ][..],
        ),
        (
            "96000",
            &[
                "Stream sample rate: 96000 Hz",
                "Passband offsets: -5000 to 5000 Hz",
                "Samples received: 192000 (2.000 s)",
            ][..],
        ),
        (
            "6000",
            &[
                "Stream sample rate: 6000 Hz",
                "Passband offsets: -2715.6 to 2715.6 Hz",
                "Samples received: 12000 (2.000 s)",
            ][..],
        ),
    ] {
        let stdout = stdout_of(&kiwi_check(&["--capture-rate-hz", rate, "--duration", "2"]));
        for want in wants {
            assert!(
                stdout.contains(want),
                "--capture-rate-hz {rate}: missing {want:?}:\n{stdout}"
            );
        }
    }
}

/// AC6: a capture rate no power of two reaches from the 12000 default still
/// fails at startup, with the existing message naming the new native rate.
#[test]
fn an_unreachable_capture_rate_still_fails_at_startup() {
    let output = kiwi_check(&["--capture-rate-hz", "192000", "--duration", "2"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.contains("does not evenly divide the source's native rate 12000 by a power of two"),
        "{stderr}"
    );
}

/// AC1: the default stream builds a 128-channel channelizer (93.75 Hz
/// spacing, as at every table rate) and the same 105 crash-filter live
/// channels MAN-312 pins at 96 kS/s.
#[test]
fn the_default_kiwi_stream_builds_128_channels_and_105_live_ones() {
    let fs = f64::from(DEFAULT_STREAM_RATE_HZ);
    let channelizer = manta_dsp::channelizer::Channelizer::new(fs, 0.0).unwrap();
    assert_eq!(channelizer.n_channels(), 128);
    assert_eq!(manta_engine::crash_live_channels(fs, KIWI_PASSBAND_HZ), 105);
    assert_eq!(
        manta_engine::crash_live_channels(96_000.0, KIWI_PASSBAND_HZ),
        105
    );
}

// ---------------------------------------------------------------------
// Scenes
// ---------------------------------------------------------------------

/// call, offset Hz, SNR dB (2500 Hz), WPM, QSB
const STATIONS: [(&str, f64, f32, f32, bool); 13] = [
    ("OH2BH", -4_400.0, 14.0, 22.0, false),
    ("DL1ABC", -3_700.0, 8.0, 26.0, true),
    ("K1TTT", -3_000.0, 18.0, 18.0, false),
    ("JA1XYZ", -2_350.0, 6.0, 24.0, false),
    ("VK2GR", -1_700.0, 12.0, 28.0, true),
    ("G4ABC", -1_050.0, 20.0, 20.0, false),
    ("F5XYZ", -420.0, 9.0, 16.0, false),
    ("W1AW", 380.0, 16.0, 25.0, true),
    ("PY2AA", 1_020.0, 7.0, 22.0, false),
    ("ZS6XYZ", 1_690.0, 22.0, 30.0, false),
    ("EA3ABC", 2_400.0, 10.0, 19.0, true),
    ("LZ1ABC", 3_150.0, 5.0, 23.0, false),
    ("UA3XYZ", 4_350.0, 15.0, 27.0, false),
];

const DENSE: [&str; 24] = [
    "OH2BH", "DL1ABC", "K1TTT", "JA1XYZ", "VK2GR", "G4ABC", "F5XYZ", "W1AW", "PY2AA", "ZS6XYZ",
    "EA3ABC", "LZ1ABC", "UA3XYZ", "SM5ABC", "OK1XYZ", "HA5ABC", "YO3XYZ", "I2ABC", "ON4XYZ",
    "PA3ABC", "SP9XYZ", "LY2ABC", "ES5XYZ", "N2ABC",
];

type Station = (String, f64, f32, f32, bool);

fn thirteen_stations() -> Vec<Station> {
    STATIONS
        .iter()
        .map(|&(call, offset, snr, wpm, qsb)| (call.to_string(), offset, snr, wpm, qsb))
        .collect()
}

/// 24 stations about 400 Hz apart across the ±5 kHz passband, 4 to 22 dB,
/// 16 to 28 WPM, 10 dB QSB at 0.2 Hz on every third.
fn dense_stations(seed: u64) -> Vec<Station> {
    let mut rng = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let mut next = || {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((rng >> 33) as f64) / ((1u64 << 31) as f64)
    };
    (0..24)
        .map(|i| {
            let offset = -4_600.0 + i as f64 * 400.0 + next() * 100.0;
            let snr = 4.0 + (next() * 18.0) as f32;
            let wpm = 16.0 + (next() * 12.0) as f32;
            (DENSE[i].to_string(), offset, snr, wpm, i % 3 == 0)
        })
        .collect()
}

fn signal(call: &str, offset_hz: f64, snr_2500_db: f32, wpm: f32, qsb: bool) -> SignalSpec {
    SignalSpec {
        text: format!("CQ CQ DE {call} {call} {call} K "),
        loop_text: true,
        wpm,
        offset_hz,
        snr_2500_db,
        qsb: qsb.then_some(QsbSine {
            rate_hz: 0.2,
            depth_db: 10.0,
        }),
        jitter: None,
        watterson: None,
        char_wpm: None,
        weight: 3.0,
        char_gap_units: 3.0,
        word_gap_units: 7.0,
        rise_ms: 5.0,
        dit_units: 1.0,
        element_gap_units: 1.0,
    }
}

/// The scene at the receiver's 12 kS/s: `secs` of the stations, then 3 s
/// of noise only, so every call's last repeat ends before the stream does.
fn render(stations: &[Station], secs: f64) -> Vec<Complex32> {
    let signals: Vec<SignalSpec> = stations
        .iter()
        .map(|(call, offset, snr, wpm, qsb)| signal(call, *offset, *snr, *wpm, *qsb))
        .collect();
    let (mut iq, _) = render_scene(&signals, SCENE_RATE_HZ, secs, Some(0x758)).unwrap();
    let silent: Vec<SignalSpec> = stations
        .iter()
        .map(|(call, offset, _, wpm, qsb)| signal(call, *offset, -100.0, *wpm, *qsb))
        .collect();
    let (tail, _) = render_scene(&silent, SCENE_RATE_HZ, 3.0, Some(0x759)).unwrap();
    iq.extend_from_slice(&tail);
    iq
}

fn injected(stations: &[Station]) -> BTreeSet<String> {
    stations.iter().map(|s| s.0.clone()).collect()
}

// ---------------------------------------------------------------------
// The parity fake receiver and the real `KiwiIqSource` client
// ---------------------------------------------------------------------

/// Plays one KiwiSDR session: the handshake, `sample_rate=<rate_msg>` and
/// `audio_rate=12000`, then every 512-pair SND frame of `samples` unpaced,
/// then a Close. Drains the client's SET frames on a second thread so its
/// writes never block, and keeps the socket open until `done`.
fn serve(
    listener: TcpListener,
    samples: Arc<Vec<Complex32>>,
    rate_msg: &'static str,
    done: Arc<AtomicBool>,
) {
    let (stream, _) = listener.accept().unwrap();
    let mut ws = tungstenite::accept(stream).unwrap();
    ws.read().unwrap(); // SET auth
    let mut drain = ws.get_ref().try_clone().unwrap();
    std::thread::spawn(move || {
        let mut b = [0u8; 4096];
        while matches!(drain.read(&mut b), Ok(n) if n > 0) {}
    });
    ws.send(Message::binary(
        format!("MSG sample_rate={rate_msg}").into_bytes(),
    ))
    .unwrap();
    ws.send(Message::binary(b"MSG audio_rate=12000".to_vec()))
        .unwrap();
    for (seq, block) in samples.chunks(512).enumerate() {
        let mut f = Vec::with_capacity(20 + 512 * 4);
        f.extend_from_slice(b"SND");
        f.push(0x08);
        f.extend_from_slice(&(seq as u32).to_le_bytes());
        f.extend_from_slice(&[0u8; 12]);
        for s in block {
            for v in [s.re, s.im] {
                f.extend_from_slice(&((v * 32767.0).clamp(-32768.0, 32767.0) as i16).to_be_bytes());
            }
        }
        if ws.send(Message::binary(f)).is_err() {
            break;
        }
    }
    let _ = ws.close(None);
    let _ = ws.flush();
    while !done.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `samples` (12 kS/s) served by a fresh fake receiver reporting
/// `rate_msg`, read through `KiwiIqSource` at stream rate `rate` until the
/// receiver's Close ends the stream.
fn kiwi_stream(samples: Arc<Vec<Complex32>>, rate_msg: &'static str, rate: u32) -> Vec<Complex32> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let done = Arc::new(AtomicBool::new(false));
    let server = {
        let done = Arc::clone(&done);
        std::thread::spawn(move || serve(listener, samples, rate_msg, done))
    };
    let mut src = KiwiIqSource::connect("127.0.0.1", port, CENTER_HZ, "", rate).unwrap();
    assert_eq!(src.sample_rate(), f64::from(rate));
    assert_eq!(src.rf_passband_hz(), KIWI_PASSBAND_HZ);
    let mut out = Vec::new();
    let mut buf = vec![Complex32::new(0.0, 0.0); 8192];
    // The receiver's Close arrives as an error; the samples before it are
    // the whole stream (the resampler keeps its last partial chunk).
    while let Ok(n) = src.read(&mut buf) {
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    drop(src);
    done.store(true, Ordering::Relaxed);
    server.join().unwrap();
    out
}

/// Each spot's callsign and SNR.
type SpotList = Vec<(String, f32)>;

/// The callsigns `decode_samples` spots in `iq` at `fs`, centred on `center_hz`.
fn spots(iq: &[Complex32], fs: f64, center_hz: f64) -> SpotList {
    let report =
        manta_engine::decode_samples(iq, fs, center_hz, &manta_engine::PipelineConfig::default())
            .unwrap();
    report
        .spots
        .iter()
        .map(|s| (s.callsign.clone(), s.snr_db))
        .collect()
}

fn calls(iq: &[Complex32], fs: f64) -> BTreeSet<String> {
    spots(iq, fs, CENTER_HZ).into_iter().map(|s| s.0).collect()
}

/// Ticket scenario 2 on a synthetic stream: the same stream through
/// `KiwiIqSource` at 96000, 24000 and 12000 spots the same calls.
fn assert_same_calls_at_every_rate(stations: &[Station], secs: f64, min_baseline: usize) {
    let samples = Arc::new(render(stations, secs));
    let want = injected(stations);
    let mut sets = Vec::new();
    for rate in [96_000u32, 24_000, 12_000] {
        let iq = kiwi_stream(Arc::clone(&samples), REAL_RECEIVER_RATE, rate);
        let got = calls(&iq, f64::from(rate));
        eprintln!(
            "{rate} S/s: {:.2} s, {} calls: {got:?}",
            iq.len() as f64 / f64::from(rate),
            got.len()
        );
        let stray: Vec<_> = got.difference(&want).collect();
        assert!(
            stray.is_empty(),
            "{rate} S/s spotted calls not injected: {stray:?}"
        );
        sets.push((rate, got));
    }
    let (_, baseline) = &sets[0];
    assert!(
        baseline.len() >= min_baseline,
        "the 96000 baseline spotted {} calls, want at least {min_baseline}: {baseline:?}",
        baseline.len()
    );
    for (rate, got) in &sets[1..] {
        assert_eq!(
            got,
            baseline,
            "{rate} S/s differs from 96000: missing {:?}, extra {:?}",
            baseline.difference(got).collect::<Vec<_>>(),
            got.difference(baseline).collect::<Vec<_>>()
        );
    }
}

/// AC3: 13 stations over 60 s, four of them fading.
#[test]
fn thirteen_stations_spot_the_same_calls_at_every_kiwi_rate() {
    assert_same_calls_at_every_rate(&thirteen_stations(), 60.0, 10);
}

/// AC3: a dense band, 24 stations over 90 s.
#[test]
fn a_dense_band_spots_the_same_calls_at_every_kiwi_rate() {
    assert_same_calls_at_every_rate(&dense_stations(1), 90.0, 20);
}

#[test]
#[ignore = "MAN-758: extra dense seed, about 15 s; run with --ignored"]
fn a_dense_band_spots_the_same_calls_at_every_kiwi_rate_seed_2() {
    assert_same_calls_at_every_rate(&dense_stations(2), 90.0, 20);
}

#[test]
#[ignore = "MAN-758: extra dense seed, about 15 s; run with --ignored"]
fn a_dense_band_spots_the_same_calls_at_every_kiwi_rate_seed_3() {
    assert_same_calls_at_every_rate(&dense_stations(3), 90.0, 20);
}

// ---------------------------------------------------------------------
// A 96 kS/s KiwiSDR capture replayed at 12 kS/s
// ---------------------------------------------------------------------

/// Decimates a 96 kS/s KiwiSDR capture by 8, serves the 12 kS/s result
/// through the fake receiver at exactly 12000 Hz, and returns the calls of
/// the capture itself (decoded at 96000) and of the 12 kS/s replay, with
/// each spot's best SNR for the report.
fn replay_at_12000(capture: &[Complex32], center_hz: f64) -> (SpotList, SpotList) {
    let mut decimator = manta_dsp::decimate::Decimator::new(96_000.0, 8).unwrap();
    let decimated = Arc::new(decimator.process(capture));
    let replay = kiwi_stream(decimated, EXACT_12K_RATE, 12_000);
    (
        spots(capture, 96_000.0, center_hz),
        spots(&replay, 12_000.0, center_hz),
    )
}

fn call_set(spots: &[(String, f32)]) -> BTreeSet<String> {
    spots.iter().map(|s| s.0.clone()).collect()
}

fn best_snr(spots: &[(String, f32)], call: &str) -> Option<f32> {
    spots
        .iter()
        .filter(|s| s.0 == call)
        .map(|s| s.1)
        .reduce(f32::max)
}

/// Prints both sets and each differing call's best SNR, then requires the
/// sets to be equal.
fn assert_replay_matches(at_96k: &[(String, f32)], at_12k: &[(String, f32)], min_baseline: usize) {
    let (a, b) = (call_set(at_96k), call_set(at_12k));
    eprintln!("96000 S/s: {} calls: {a:?}", a.len());
    eprintln!("12000 S/s: {} calls: {b:?}", b.len());
    for call in a.symmetric_difference(&b) {
        eprintln!(
            "differs: {call}: best SNR {:?} dB at 96000, {:?} dB at 12000",
            best_snr(at_96k, call),
            best_snr(at_12k, call)
        );
    }
    assert!(
        a.len() >= min_baseline,
        "the 96000 baseline spotted {} calls, want at least {min_baseline}: {a:?}",
        a.len()
    );
    assert_eq!(a, b, "the 12000 replay differs from the 96000 capture");
}

/// AC4 (runs in CI): what a KiwiSDR input's `--record-iq` file held before
/// MAN-758 (the 13-station stream through `KiwiIqSource` at 96000) spots
/// the same calls when decimated to 12 kS/s and replayed through the 12000
/// path.
#[test]
fn a_96k_kiwi_capture_replays_to_the_same_calls_at_12000() {
    let stations = thirteen_stations();
    let samples = Arc::new(render(&stations, 60.0));
    let capture = kiwi_stream(samples, REAL_RECEIVER_RATE, 96_000);
    let (at_96k, at_12k) = replay_at_12000(&capture, CENTER_HZ);
    let want = injected(&stations);
    let stray: Vec<_> = call_set(&at_12k).difference(&want).cloned().collect();
    assert!(
        stray.is_empty(),
        "the replay spotted calls not injected: {stray:?}"
    );
    assert_replay_matches(&at_96k, &at_12k, 10);
}

/// AC4 (owner gate): the same comparison on a real 96 kS/s recording made
/// through the KiwiSDR input (`capture_rate_hz = 96000`, `record_iq`),
/// named by `MANTA_KIWI_RECORDING`. Reads until EOF or the first gap.
/// MAN-818: each rate (the capture at 96000, its replay at 24000 and
/// 12000) is decoded at four hop phases, and the calls any phase spotted
/// must be the same at every rate; the report prints how many phases
/// spotted each call (docs/DECISIONS/2026-12-25-man818-kiwi-hop-phase-parity.md).
#[test]
#[ignore = "MAN-758 owner gate: set MANTA_KIWI_RECORDING to a 96 kS/s KiwiSDR recording"]
fn a_recorded_kiwi_band_spots_the_same_calls_at_every_kiwi_rate() {
    let Some(path) = std::env::var_os("MANTA_KIWI_RECORDING") else {
        eprintln!("MANTA_KIWI_RECORDING is not set; skipping the recorded-band gate");
        return;
    };
    let path = std::path::PathBuf::from(path);
    let mut src = manta_input::RecordedIqSource::open(&path)
        .unwrap_or_else(|e| panic!("open {}: {e:#}", path.display()));
    assert_eq!(
        src.sample_rate(),
        96_000.0,
        "record the KiwiSDR band with capture_rate_hz = 96000"
    );
    let center_hz = src.center_freq_hz();
    assert!(center_hz > 0.0, "the recording names no centre frequency");
    let mut capture = Vec::new();
    let mut buf = vec![Complex32::new(0.0, 0.0); 65_536];
    loop {
        let n = src.read(&mut buf).unwrap();
        if let Some(gap) = src.take_discontinuity() {
            eprintln!(
                "stopped at sample {}: a discontinuity of {gap} samples",
                capture.len()
            );
            break;
        }
        if let Some(missing) = src.take_missing_samples() {
            eprintln!(
                "stopped at sample {}: {missing} missing samples",
                capture.len()
            );
            break;
        }
        if n == 0 {
            eprintln!("read to EOF: {} samples", capture.len());
            break;
        }
        capture.extend_from_slice(&buf[..n]);
    }
    eprintln!(
        "{}: {:.1} s at {center_hz} Hz",
        path.display(),
        capture.len() as f64 / 96_000.0
    );
    let phases = recorded_band_across_hop_phases(&capture, center_hz);
    let (sets, report) = hop_phase_parity(&phases);
    eprint!("{report}");
    let (_, baseline) = &sets[0];
    assert!(
        !baseline.is_empty(),
        "the 96000 baseline spotted no call in any hop phase"
    );
    for (rate, got) in &sets[1..] {
        assert_eq!(
            got,
            baseline,
            "{rate} S/s differs from 96000 over every hop phase: missing {:?}, extra {:?}",
            baseline.difference(got).collect::<Vec<_>>(),
            got.difference(baseline).collect::<Vec<_>>()
        );
    }
}

// ---------------------------------------------------------------------
// MAN-818: the recorded-band gate compares rates over every hop phase
// ---------------------------------------------------------------------

/// Hop phases per rate: the stream's start moved by 0, 1/4, 2/4 and 3/4 of
/// the channelizer's 2.67 ms hop (`N / 4` samples at every table rate, 375
/// hops a second). MAN-818: a call copied in full once, at the repetition
/// gate's threshold, is spotted or not depending on where the hop grid
/// falls on its keying, at every rate alike, so one decode per rate
/// cannot tell a rate's sensitivity from that coin flip.
const HOP_PHASES: usize = 4;

/// Samples in a quarter of a hop at `rate` S/s: 64 at 96000, 8 at 12000.
fn quarter_hop_samples(rate: u32) -> usize {
    rate as usize / 375 / HOP_PHASES
}

/// Each rate's spots in each hop phase: the 96 kS/s capture itself at
/// 96000 (the baseline), and its decimate-by-8 replay through the fake
/// receiver read at 24000 and at 12000, each started a quarter hop later
/// per phase.
fn recorded_band_across_hop_phases(
    capture: &[Complex32],
    center_hz: f64,
) -> Vec<(u32, Vec<SpotList>)> {
    let mut decimator = manta_dsp::decimate::Decimator::new(96_000.0, 8).unwrap();
    let decimated = decimator.process(capture);
    let mut out = vec![(
        96_000,
        (0..HOP_PHASES)
            .map(|q| {
                spots(
                    &capture[q * quarter_hop_samples(96_000)..],
                    96_000.0,
                    center_hz,
                )
            })
            .collect(),
    )];
    for rate in [24_000u32, 12_000] {
        let per_phase = (0..HOP_PHASES)
            .map(|q| {
                let start = q * quarter_hop_samples(12_000);
                let replay =
                    kiwi_stream(Arc::new(decimated[start..].to_vec()), EXACT_12K_RATE, rate);
                spots(&replay, f64::from(rate), center_hz)
            })
            .collect();
        out.push((rate, per_phase));
    }
    out
}

/// Each rate's calls spotted in any hop phase, and a report of how many
/// phases spotted each call and its best SNR, per rate.
fn hop_phase_parity(phases: &[(u32, Vec<SpotList>)]) -> (Vec<(u32, BTreeSet<String>)>, String) {
    let sets: Vec<(u32, BTreeSet<String>)> = phases
        .iter()
        .map(|(rate, per_phase)| (*rate, per_phase.iter().flat_map(|s| call_set(s)).collect()))
        .collect();
    let all: BTreeSet<&String> = sets.iter().flat_map(|(_, s)| s).collect();
    let mut report = String::new();
    for (rate, per_phase) in phases {
        let union: BTreeSet<String> = per_phase.iter().flat_map(|s| call_set(s)).collect();
        report.push_str(&format!(
            "{rate} S/s: {} calls over {HOP_PHASES} hop phases: {union:?}\n",
            union.len()
        ));
        for call in &all {
            let hits = per_phase
                .iter()
                .filter(|s| best_snr(s, call).is_some())
                .count();
            let best = per_phase
                .iter()
                .filter_map(|s| best_snr(s, call))
                .reduce(f32::max);
            report.push_str(&format!(
                "  {call}: {hits}/{HOP_PHASES} phases, best SNR {best:?} dB\n"
            ));
        }
    }
    (sets, report)
}

fn spot_list(calls: &[(&str, f32)]) -> SpotList {
    calls.iter().map(|&(c, snr)| (c.to_string(), snr)).collect()
}

/// MAN-818 (CI): the gate's arithmetic. A quarter hop is 64 samples at
/// 96000, 16 at 24000 and 8 at 12000, the same 0.67 ms at every rate; a
/// call spotted in one phase at each rate, in different phases, counts at
/// every rate; a call no phase of a rate spotted is missing there.
#[test]
fn the_recorded_band_gate_compares_calls_over_every_hop_phase() {
    assert_eq!(quarter_hop_samples(96_000), 64);
    assert_eq!(quarter_hop_samples(24_000), 16);
    assert_eq!(quarter_hop_samples(12_000), 8);
    let a = ("A", 16.0);
    let b = ("B", -2.0);
    let c = ("C", -7.5);
    // The MAN-818 recording's shape: C in one phase of four at each rate.
    let phases = vec![
        (
            96_000,
            vec![
                spot_list(&[a, b, c]),
                spot_list(&[a, b]),
                spot_list(&[a, b]),
                spot_list(&[a, b]),
            ],
        ),
        (
            12_000,
            vec![
                spot_list(&[a, b]),
                spot_list(&[a, b]),
                spot_list(&[a, b, c]),
                spot_list(&[a, b]),
            ],
        ),
    ];
    let (sets, report) = hop_phase_parity(&phases);
    assert_eq!(sets[0].1, sets[1].1, "{report}");
    assert!(
        report.contains("  C: 1/4 phases, best SNR Some(-7.5) dB"),
        "{report}"
    );
    // A call every phase of 12000 misses is a real difference.
    let phases = vec![
        (
            96_000,
            vec![
                spot_list(&[a, c]),
                spot_list(&[a]),
                spot_list(&[a]),
                spot_list(&[a]),
            ],
        ),
        (12_000, vec![spot_list(&[a]); HOP_PHASES]),
    ];
    let (sets, report) = hop_phase_parity(&phases);
    assert_ne!(sets[0].1, sets[1].1, "{report}");
    assert!(
        report.contains("  C: 0/4 phases, best SNR None dB"),
        "{report}"
    );
}

/// Phase 5 helper: writes the 13-station stream as big-endian i16 I,Q pairs
/// (the SND payload format) to `MANTA_KIWI_SCENE_OUT`, for a scratch fake
/// receiver feeding `manta run` in a CPU measurement.
#[test]
#[ignore = "MAN-758 measurement helper: set MANTA_KIWI_SCENE_OUT"]
fn write_the_thirteen_station_scene() {
    let Some(path) = std::env::var_os("MANTA_KIWI_SCENE_OUT") else {
        eprintln!("MANTA_KIWI_SCENE_OUT is not set; nothing written");
        return;
    };
    let samples = render(&thirteen_stations(), 60.0);
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for s in &samples {
        for v in [s.re, s.im] {
            bytes.extend_from_slice(&((v * 32767.0).clamp(-32768.0, 32767.0) as i16).to_be_bytes());
        }
    }
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(&bytes).unwrap();
    eprintln!(
        "wrote {} pairs ({:.1} s at 12 kS/s) to {}",
        samples.len(),
        samples.len() as f64 / SCENE_RATE_HZ,
        std::path::Path::new(&path).display()
    );
}
