//! MAN-683: steady CW below 0 dB SNR in 500 Hz. A frozen weak-signal
//! comparison for the ordinary legacy pipeline (plan Phase 1,
//! docs/DECISIONS/2026-12-22-man683-weak-cw-sensitivity.md).
//!
//! Scene: 30 s of the trial's noise, then the ten sensitivity-suite
//! stations (`series_signals`, AWGN, the suite's offsets, so station 0
//! sits on a channel centre and station 8 within 0.04 of mid-channel) each
//! keying one `CQ CQ DE <call> <call> K`, staggered by 0.5 s, then
//! silence. Seeds 1 and 2 are development scenes, seed 3 the holdback;
//! a seed also picks its own ten calls (`series_calls(seed)`).
//!
//! Score: one copy per station when its exact call appears as a whole
//! token in one track's decoded text, inside the station's keying window
//! (plus decoder latency) and within 150 Hz of its carrier. Spots are
//! scored separately: a spot whose call, frequency and time fail the
//! truth match is false; a wrong call at a transmitting station's
//! frequency is a bust.
//!
//! The fast tests pin the scorer and the scene. The decoding tests run in
//! release:
//! `cargo test --release --locked -p manta-engine --test man683_weak_cw`
//! and the full grid, which prints one `COPY` row per scene:
//! `cargo test --release --locked -p manta-engine --test man683_weak_cw -- --ignored --nocapture weak_grid`
use manta_decode::events::DecoderEvent;
use manta_decode::tree::Glyph;
use manta_engine::{decode_samples, PipelineConfig};
use manta_testkit::scene::SignalSpec;
use manta_testkit::sensitivity::{self, Condition};
use num_complex::Complex32;
use std::collections::{BTreeMap, BTreeSet};

/// Noise before the first key-down.
const LEAD_S: f64 = 30.0;
/// Onset step between consecutive stations.
const STAGGER_S: f64 = 0.5;
/// Silence after the last station unkeys.
const TAIL_S: f64 = 4.0;
/// Decoder latency allowed after a station unkeys.
const LATENCY_S: f64 = 4.0;
/// A copy or spot must sit this close to the station's carrier.
const FREQ_TOL_HZ: f64 = 150.0;
/// 500 Hz to 2500 Hz reference bandwidth: `10 log10(5)`.
const REF_BW_DB: f64 = 6.9897;
/// Development seeds and the holdback.
const DEV_SEEDS: [u64; 2] = [1, 2];
const HOLDBACK_SEED: u64 = 3;
/// The frozen grid, SNR in 500 Hz.
const WPMS: [u32; 3] = [20, 25, 30];
const GRID_SNRS_500: [f64; 6] = [-3.0, -2.0, -1.0, -0.25, 0.0, 3.0];
/// The compact negative-SNR subset the regression decodes.
const NEGATIVE_SNRS_500: [f64; 4] = [-3.0, -2.0, -1.0, -0.25];
/// The strong control.
const STRONG_SNR_500: f64 = 3.0;

/// One station's truth.
#[derive(Debug, Clone)]
struct Truth {
    call: String,
    freq_hz: f64,
    /// First and one-past-last keyed input sample.
    start: u64,
    end: u64,
}

impl Truth {
    fn in_window(&self, sample_ts: u64) -> bool {
        let late = (LATENCY_S * sensitivity::SAMPLE_RATE_HZ) as u64;
        sample_ts >= self.start && sample_ts <= self.end + late
    }
    fn near(&self, freq_hz: f64) -> bool {
        (freq_hz - self.freq_hz).abs() <= FREQ_TOL_HZ
    }
}

/// One rendered scene: clean stations (reference level) and noise.
struct Scene {
    clean: Vec<Complex32>,
    noise: Vec<Complex32>,
    truth: Vec<Truth>,
}

impl Scene {
    fn at(&self, snr_500_db: f64) -> Vec<Complex32> {
        let gain = sensitivity::gain_for_snr_2500(snr_500_db - REF_BW_DB);
        sensitivity::compose(&self.clean, &self.noise, gain)
    }
}

/// The ten stations of a seed, one CQ each, at the reference SNR.
fn signals(wpm: u32, seed: u64) -> Vec<SignalSpec> {
    sensitivity::series_signals(Condition::Awgn, wpm as f32, seed as u32, seed)
        .into_iter()
        .map(|mut s| {
            s.loop_text = false;
            s
        })
        .collect()
}

fn onset_s(j: usize) -> f64 {
    LEAD_S + STAGGER_S * j as f64
}

/// Renders the scene for one seed and speed. Each station is rendered
/// alone, shifted to its onset and summed in station order, so the
/// samples are the same in every arm.
fn scene(wpm: u32, seed: u64) -> Scene {
    let fs = sensitivity::SAMPLE_RATE_HZ;
    let sigs = signals(wpm, seed);
    // One CQ is under 260 dit units; leave room for it at any speed.
    let key_s = 260.0 * 1.2 / wpm as f64 + 1.0;
    let mut parts = Vec::with_capacity(sigs.len());
    for sig in &sigs {
        let (iq, _) = sensitivity::render_station(sig, key_s).expect("render a station");
        let first = iq.iter().position(|c| c.norm_sqr() > 0.0).unwrap_or(0);
        let last = iq.iter().rposition(|c| c.norm_sqr() > 0.0).unwrap_or(0) + 1;
        assert!(last < iq.len(), "one CQ must end inside its render");
        parts.push((iq, first, last));
    }
    let last_end = parts
        .iter()
        .enumerate()
        .map(|(j, (_, _, last))| (onset_s(j) * fs) as usize + last)
        .max()
        .unwrap_or(0);
    let n = last_end + (TAIL_S * fs) as usize;
    let mut clean = vec![Complex32::new(0.0, 0.0); n];
    let mut truth = Vec::with_capacity(sigs.len());
    for (j, ((iq, first, last), sig)) in parts.iter().zip(&sigs).enumerate() {
        let at = (onset_s(j) * fs) as usize;
        sensitivity::accumulate(&mut clean[at..], iq);
        let call = sensitivity::series_calls(seed as u32)[j].clone();
        truth.push(Truth {
            call,
            freq_hz: sensitivity::CENTER_FREQ_HZ + sig.offset_hz,
            start: (at + first) as u64,
            end: (at + last) as u64,
        });
    }
    let noise = sensitivity::render_noise(n as f64 / fs, seed, seed as u32).expect("render noise");
    assert_eq!(noise.len(), n);
    Scene {
        clean,
        noise,
        truth,
    }
}

/// One decoded word in one track.
#[derive(Debug, Clone, PartialEq)]
struct Token {
    track_id: u32,
    freq_hz: f64,
    sample_ts: u64,
    text: String,
}

/// Splits every track's characters into whole tokens at word boundaries
/// and prosigns. Words are stitched within one track only.
fn tokens(events: &[DecoderEvent]) -> Vec<Token> {
    let mut freq: BTreeMap<u32, f64> = BTreeMap::new();
    let mut open: BTreeMap<u32, (u64, String)> = BTreeMap::new();
    let mut out = Vec::new();
    let flush = |id: u32, open: &mut BTreeMap<u32, (u64, String)>, out: &mut Vec<Token>, f: f64| {
        if let Some((ts, text)) = open.remove(&id) {
            if !text.is_empty() {
                out.push(Token {
                    track_id: id,
                    freq_hz: f,
                    sample_ts: ts,
                    text,
                });
            }
        }
    };
    for ev in events {
        match ev {
            DecoderEvent::TrackPromoted {
                track_id, freq_hz, ..
            } => {
                freq.insert(*track_id, *freq_hz);
            }
            DecoderEvent::TrackMeta {
                track_id, freq_hz, ..
            } => {
                freq.entry(*track_id).or_insert(*freq_hz);
            }
            DecoderEvent::CharDecoded {
                track_id,
                sample_ts,
                glyph,
                ..
            } => match glyph {
                Glyph::Char(c) => {
                    let w = open.entry(*track_id).or_insert((*sample_ts, String::new()));
                    w.1.push(c.to_ascii_uppercase());
                }
                Glyph::Prosign(_) => {
                    let f = freq.get(track_id).copied().unwrap_or(f64::NAN);
                    flush(*track_id, &mut open, &mut out, f);
                }
            },
            DecoderEvent::WordBoundary { track_id, .. }
            | DecoderEvent::TrackClosed { track_id, .. } => {
                let f = freq.get(track_id).copied().unwrap_or(f64::NAN);
                flush(*track_id, &mut open, &mut out, f);
            }
            _ => {}
        }
    }
    let ids: Vec<u32> = open.keys().copied().collect();
    for id in ids {
        let f = freq.get(&id).copied().unwrap_or(f64::NAN);
        flush(id, &mut open, &mut out, f);
    }
    out
}

/// Indices of the stations copied: an exact token equal to the call, in
/// the station's window and within `FREQ_TOL_HZ`. A station counts once.
fn copied(tokens: &[Token], truth: &[Truth]) -> BTreeSet<usize> {
    truth
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            tokens
                .iter()
                .any(|k| k.text == t.call && t.near(k.freq_hz) && t.in_window(k.sample_ts))
        })
        .map(|(j, _)| j)
        .collect()
}

/// A spot's verdict against the truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpotVerdict {
    Correct,
    /// A wrong call at a transmitting station.
    Bust,
    /// No station there.
    False,
}

fn judge(call: &str, freq_hz: f64, sample_ts: u64, truth: &[Truth]) -> SpotVerdict {
    match truth
        .iter()
        .find(|t| t.near(freq_hz) && t.in_window(sample_ts))
    {
        Some(t) if t.call == call => SpotVerdict::Correct,
        Some(_) => SpotVerdict::Bust,
        None => SpotVerdict::False,
    }
}

/// One decoded scene's counts.
#[derive(Debug, Clone, Default)]
struct Outcome {
    /// Tracks that leased a decoder (`TrackPromoted`), and those within
    /// `FREQ_TOL_HZ` of a station.
    leases: usize,
    leases_on_station: usize,
    copies: BTreeSet<usize>,
    spots_correct: usize,
    busts: usize,
    false_spots: usize,
}

/// A decode arm: the shipped pipeline, or a research frontend on top of
/// it. `MAN683_ARM` picks one for the grid: `baseline` (the default),
/// `steered` (MAN-112's 31-tap FIR) or `pulse<N>` (the steered frontend
/// with an `N`-hop coherent boxcar, `SteeredFrontend::pulse_matched`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arm {
    Baseline,
    Steered,
    Pulse(u32),
}

impl Arm {
    fn parse(s: &str) -> Result<Arm, String> {
        match s {
            "baseline" => Ok(Arm::Baseline),
            "steered" => Ok(Arm::Steered),
            _ => s
                .strip_prefix("pulse")
                .and_then(|n| n.parse().ok())
                .filter(|&n: &u32| n > 0)
                .map(Arm::Pulse)
                .ok_or_else(|| format!("unknown arm `{s}` (baseline, steered or pulse<N>)")),
        }
    }
    fn from_env() -> Arm {
        std::env::var("MAN683_ARM")
            .map(|v| Arm::parse(&v).unwrap_or_else(|e| panic!("MAN683_ARM: {e}")))
            .unwrap_or(Arm::Baseline)
    }
    fn config(self) -> PipelineConfig {
        let mut cfg = PipelineConfig::default();
        match self {
            Arm::Baseline => {}
            Arm::Steered => cfg.decode.steered_frontend = true,
            Arm::Pulse(n) => {
                cfg.decode.steered_frontend = true;
                cfg.decode.steered_pulse_hops = n;
            }
        }
        cfg
    }
}

fn decode(iq: &[Complex32], truth: &[Truth]) -> Outcome {
    decode_with(iq, truth, Arm::Baseline)
}

fn decode_with(iq: &[Complex32], truth: &[Truth], arm: Arm) -> Outcome {
    let cfg = arm.config();
    let report = match decode_samples(
        iq,
        sensitivity::SAMPLE_RATE_HZ,
        sensitivity::CENTER_FREQ_HZ,
        &cfg,
    ) {
        Ok(r) => r,
        Err(e) if e.to_string().starts_with("no signal found") => return Outcome::default(),
        Err(e) => panic!("decode failed: {e}"),
    };
    let mut out = Outcome::default();
    for ev in &report.events {
        if let DecoderEvent::TrackPromoted { freq_hz, .. } = ev {
            out.leases += 1;
            if truth.iter().any(|t| t.near(*freq_hz)) {
                out.leases_on_station += 1;
            }
        }
    }
    out.copies = copied(&tokens(&report.events), truth);
    for s in &report.spots {
        match judge(&s.callsign, s.freq_hz, s.sample_ts, truth) {
            SpotVerdict::Correct => out.spots_correct += 1,
            SpotVerdict::Bust => out.busts += 1,
            SpotVerdict::False => out.false_spots += 1,
        }
    }
    out
}

fn row(seed: u64, wpm: u32, snr: f64, o: &Outcome) -> String {
    format!(
        "COPY seed {seed} wpm {wpm} snr500 {snr:+.2} leases {} on-station {} copies {} {:?} spots {} busts {} false {}",
        o.leases,
        o.leases_on_station,
        o.copies.len(),
        o.copies,
        o.spots_correct,
        o.busts,
        o.false_spots
    )
}

// ---------------------------------------------------------------- scorer

fn truth_w1aw() -> Vec<Truth> {
    vec![Truth {
        call: "W1AW".into(),
        freq_hz: 14_010_000.0,
        start: 96_000,
        end: 192_000,
    }]
}

fn ev_track(id: u32, freq_hz: f64, ts: u64, text: &str) -> Vec<DecoderEvent> {
    let mut out = vec![DecoderEvent::TrackPromoted {
        track_id: id,
        sample_ts: ts,
        freq_hz,
    }];
    for (i, c) in text.chars().enumerate() {
        let sample_ts = ts + 1_000 * i as u64;
        if c == ' ' {
            out.push(DecoderEvent::word_boundary(id, sample_ts));
        } else {
            out.push(DecoderEvent::CharDecoded {
                track_id: id,
                sample_ts,
                glyph: Glyph::Char(c),
                confidence: 1.0,
                alternatives: Vec::new(),
            });
        }
    }
    out
}

#[test]
fn scorer_counts_whole_calls_once_per_station() {
    let t = truth_w1aw();
    let score = |events: Vec<DecoderEvent>| copied(&tokens(&events), &t).len();
    // An exact token in window and on frequency is a copy.
    assert_eq!(score(ev_track(1, 14_010_040.0, 100_000, "CQ DE W1AW K")), 1);
    // A substring is not.
    assert_eq!(
        score(ev_track(1, 14_010_000.0, 100_000, "CQ DE XW1AW K")),
        0
    );
    assert_eq!(score(ev_track(1, 14_010_000.0, 100_000, "CQ DE W1A K")), 0);
    // The right call 151 Hz off is not.
    assert_eq!(score(ev_track(1, 14_010_151.0, 100_000, "W1AW")), 0);
    // The right call outside the window (before keying, or after the
    // latency allowance) is not.
    assert_eq!(score(ev_track(1, 14_010_000.0, 1_000, "W1AW")), 0);
    let late = 192_000 + (LATENCY_S * 96_000.0) as u64 + 1;
    assert_eq!(score(ev_track(1, 14_010_000.0, late, "W1AW")), 0);
    // A duplicate, in one track or two, still counts once.
    let mut dup = ev_track(1, 14_010_000.0, 100_000, "W1AW W1AW");
    dup.extend(ev_track(2, 14_010_020.0, 110_000, "W1AW"));
    assert_eq!(score(dup), 1);
    // A missed call scores nothing.
    assert_eq!(score(ev_track(1, 14_010_000.0, 100_000, "CQ CQ DE")), 0);
    assert_eq!(score(Vec::new()), 0);
}

#[test]
fn tokens_are_stitched_within_one_track_only() {
    // "W1" on track 1 and "AW" on track 2, interleaved, never join.
    let mut events = ev_track(1, 14_010_000.0, 100_000, "W1");
    events.extend(ev_track(2, 14_010_010.0, 100_500, "AW"));
    events.sort_by_key(|e| match e {
        DecoderEvent::CharDecoded { sample_ts, .. } => *sample_ts,
        _ => 0,
    });
    let toks = tokens(&events);
    assert!(toks.iter().all(|k| k.text != "W1AW"), "{toks:?}");
    assert!(toks.iter().any(|k| k.track_id == 1 && k.text == "W1"));
    assert!(toks.iter().any(|k| k.track_id == 2 && k.text == "AW"));
    assert_eq!(copied(&toks, &truth_w1aw()).len(), 0);
}

#[test]
fn arms_parse_and_configure_the_frontend() {
    assert_eq!(Arm::parse("baseline"), Ok(Arm::Baseline));
    assert_eq!(Arm::parse("steered"), Ok(Arm::Steered));
    assert_eq!(Arm::parse("pulse18"), Ok(Arm::Pulse(18)));
    assert!(Arm::parse("pulse0").is_err() && Arm::parse("pulse").is_err());
    assert!(Arm::parse("hsmm").is_err());
    let d = Arm::Baseline.config().decode;
    assert!(!d.steered_frontend && d.steered_pulse_hops == 0);
    let d = Arm::Pulse(15).config().decode;
    assert!(d.steered_frontend && d.steered_pulse_hops == 15);
}

#[test]
fn spot_verdicts_split_false_from_bust() {
    let t = truth_w1aw();
    assert_eq!(
        judge("W1AW", 14_010_000.0, 150_000, &t),
        SpotVerdict::Correct
    );
    assert_eq!(judge("W1AX", 14_010_000.0, 150_000, &t), SpotVerdict::Bust);
    assert_eq!(judge("W1AW", 14_020_000.0, 150_000, &t), SpotVerdict::False);
    assert_eq!(judge("W1AW", 14_010_000.0, 10, &t), SpotVerdict::False);
}

#[test]
fn scene_is_ten_late_single_cqs_with_on_and_mid_bin_stations() {
    for wpm in [20, 30] {
        let sigs = signals(wpm, HOLDBACK_SEED);
        assert_eq!(sigs.len(), 10);
        assert!(sigs.iter().all(|s| !s.loop_text && s.watterson.is_none()));
        // 93.75 Hz channels: station 0 on a channel centre, station 8
        // near mid-channel (0.467 of a channel off a centre).
        let frac = |hz: f64| (hz / 93.75).rem_euclid(1.0);
        assert!(frac(sigs[0].offset_hz).abs() < 1e-9);
        assert!((frac(sigs[8].offset_hz) - 0.5).abs() < 0.04);
    }
    // The holdback's calls are not the development scenes' calls.
    let dev: BTreeSet<String> = DEV_SEEDS
        .iter()
        .flat_map(|&s| sensitivity::series_calls(s as u32))
        .collect();
    assert!(sensitivity::series_calls(HOLDBACK_SEED as u32)
        .iter()
        .all(|c| !dev.contains(c)));
}

// --------------------------------------------------------------- decoding

#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "MAN-683: decodes ~50 s scenes; run with --release"
)]
fn scene_keeps_thirty_seconds_of_noise_before_the_first_key_down() {
    let s = scene(30, HOLDBACK_SEED);
    let fs = sensitivity::SAMPLE_RATE_HZ;
    let first = s.truth.iter().map(|t| t.start).min().unwrap();
    assert!(first as f64 >= LEAD_S * fs, "first key-down at {first}");
    assert!(s.clean[..(LEAD_S * fs) as usize]
        .iter()
        .all(|c| c.norm_sqr() == 0.0));
    // Same samples in every arm.
    let again = scene(30, HOLDBACK_SEED);
    assert_eq!(s.at(-1.0), again.at(-1.0));
}

/// The sensitivity suite's looped scene (every station keys its CQ for
/// the whole minute, so repeated copies reach the spot validator), for the
/// precision controls.
fn looped_scene(wpm: u32, seed: u64) -> Scene {
    const DURATION_S: f64 = 60.0;
    let sigs = sensitivity::series_signals(Condition::Awgn, wpm as f32, seed as u32, seed);
    let (clean, _) = sensitivity::render_series_chunked(&sigs, DURATION_S, 10).expect("render");
    let noise = sensitivity::render_noise(DURATION_S, seed, seed as u32).expect("render noise");
    let truth = sigs
        .iter()
        .zip(sensitivity::series_calls(seed as u32))
        .map(|(sig, call)| Truth {
            call,
            freq_hz: sensitivity::CENTER_FREQ_HZ + sig.offset_hz,
            start: 0,
            end: clean.len() as u64,
        })
        .collect();
    Scene {
        clean,
        noise,
        truth,
    }
}

/// AC2: no false or busted spot in the mixed scenes (the late single-CQ
/// scene and the looped one, weak to strong) or in noise alone, on the
/// shipped pipeline and on the measured research arm.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "MAN-683: decodes ~50 s scenes; run with --release"
)]
fn preserves_spot_precision() {
    let seed = DEV_SEEDS[0];
    for arm in [Arm::Baseline, Arm::Pulse(15)] {
        for wpm in [20, 30] {
            for s in [scene(wpm, seed), looped_scene(wpm, seed)] {
                for snr in [-3.0, 0.0, STRONG_SNR_500] {
                    let o = decode_with(&s.at(snr), &s.truth, arm);
                    let r = format!("{arm:?} {}", row(seed, wpm, snr, &o));
                    println!("{r}");
                    assert_eq!((o.busts, o.false_spots), (0, 0), "{r}");
                }
            }
            // Noise alone: no spot at all.
            let s = scene(wpm, seed);
            let o = decode_with(&s.noise, &s.truth, arm);
            assert_eq!(
                (o.spots_correct, o.busts, o.false_spots),
                (0, 0, 0),
                "{arm:?} noise only: {}",
                row(seed, wpm, f64::NEG_INFINITY, &o)
            );
        }
    }
}

/// The measured pre-change copies on the holdback (seed 3), frozen
/// before any candidate ran: (speed, 500 Hz SNR, stations copied) for
/// every negative-SNR point with a copy, and the stations the +3 dB strong
/// control copies. Recorded in
/// docs/DECISIONS/2026-12-22-man683-weak-cw-sensitivity.md.
const BASELINE_NEGATIVE: [(u32, f64, &[usize]); 2] = [(30, -0.25, &[2]), (30, -1.0, &[2])];
const BASELINE_STRONG: [(u32, &[usize]); 3] = [
    (20, &[2, 3, 4, 5, 6, 7, 9]),
    (25, &[2, 3, 5, 6, 7, 9]),
    (30, &[0, 2, 3, 4, 5, 6, 7, 9]),
];

/// AC1: the ordinary legacy pipeline copies previously missed calls below
/// 0 dB on the holdback: at least one (station, SNR) copy the baseline
/// lacked at each of 20 and 30 WPM, no net loss at 25 WPM, every strong
/// control copy kept and no false or busted spot. Red on the shipped
/// decoder: the target a weak-CW candidate has to turn green.
#[test]
#[ignore = "MAN-683 target: red until a weak-CW candidate lands (see the decision record)"]
fn copies_late_weak_calls() {
    let mut failures = Vec::new();
    for wpm in WPMS {
        let s = scene(wpm, HOLDBACK_SEED);
        let strong = decode(&s.at(STRONG_SNR_500), &s.truth);
        println!("{}", row(HOLDBACK_SEED, wpm, STRONG_SNR_500, &strong));
        let kept: BTreeSet<usize> = BASELINE_STRONG
            .iter()
            .find(|(w, _)| *w == wpm)
            .map(|(_, st)| st.iter().copied().collect())
            .expect("a strong control for every speed");
        let lost: Vec<_> = kept.difference(&strong.copies).collect();
        if !lost.is_empty() {
            failures.push(format!("{wpm} WPM: strong control lost stations {lost:?}"));
        }
        let base: BTreeSet<(usize, i64)> = BASELINE_NEGATIVE
            .iter()
            .filter(|(w, _, _)| *w == wpm)
            .flat_map(|(_, snr, st)| st.iter().map(move |&j| (j, (snr * 100.0) as i64)))
            .collect();
        let mut now = BTreeSet::new();
        for snr in NEGATIVE_SNRS_500 {
            let o = decode(&s.at(snr), &s.truth);
            println!("{}", row(HOLDBACK_SEED, wpm, snr, &o));
            now.extend(o.copies.iter().map(|&j| (j, (snr * 100.0) as i64)));
            if o.busts + o.false_spots > 0 {
                failures.push(format!("imprecise: {}", row(HOLDBACK_SEED, wpm, snr, &o)));
            }
        }
        let gained = now.difference(&base).count();
        let ok = if wpm == 25 {
            now.len() >= base.len()
        } else {
            gained >= 1
        };
        if !ok {
            failures.push(format!(
                "{wpm} WPM: {} negative-SNR copies ({gained} new), baseline {}",
                now.len(),
                base.len()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The full frozen grid on the development seeds and the holdback, one
/// `COPY` row per scene. An experiment, not a gate.
#[test]
#[ignore = "MAN-683 measurement: 54 one-minute decodes, run in release"]
fn weak_grid() {
    let only: Option<BTreeSet<u64>> = std::env::var("MAN683_SEEDS").ok().map(|v| {
        v.split(',')
            .map(|s| s.trim().parse().expect("MAN683_SEEDS is a list of seeds"))
            .collect()
    });
    let seeds: Vec<u64> = DEV_SEEDS
        .into_iter()
        .chain([HOLDBACK_SEED])
        .filter(|s| only.as_ref().is_none_or(|o| o.contains(s)))
        .collect();
    let arm = Arm::from_env();
    println!("COPY-ARM {arm:?}");
    let mut totals: BTreeMap<(u32, i64), (usize, usize)> = BTreeMap::new();
    for &seed in &seeds {
        for wpm in WPMS {
            let s = scene(wpm, seed);
            let rows: Vec<(f64, Outcome)> = std::thread::scope(|sc| {
                let hs: Vec<_> = GRID_SNRS_500
                    .iter()
                    .map(|&snr| {
                        let s = &s;
                        sc.spawn(move || (snr, decode_with(&s.at(snr), &s.truth, arm)))
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().expect("decode")).collect()
            });
            for (snr, o) in rows {
                println!("{}", row(seed, wpm, snr, &o));
                let t = totals.entry((wpm, (snr * 100.0) as i64)).or_default();
                t.0 += o.copies.len();
                t.1 += o.busts + o.false_spots;
            }
        }
    }
    for ((wpm, snr), (copies, bad)) in totals {
        println!(
            "COPY-TOTAL wpm {wpm} snr500 {:+.2} seeds {} copies {copies}/{} imprecise {bad}",
            snr as f64 / 100.0,
            seeds.len(),
            seeds.len() * sensitivity::STATIONS_PER_RECORDING
        );
    }
}
