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

/// The production default and its ablations, plus the earlier steered
/// FIR and fixed pulse-width comparisons. `MAN683_ARM` selects the grid arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arm {
    Baseline,
    Steered,
    Pulse(u32),
    Combined(Option<u32>),
    WeakFrontend,
    WeakAdmission,
}

impl Arm {
    fn parse(s: &str) -> Result<Arm, String> {
        match s {
            "baseline" => Ok(Arm::Baseline),
            "steered" => Ok(Arm::Steered),
            "weak-frontend" => Ok(Arm::WeakFrontend),
            "weak-admission" => Ok(Arm::WeakAdmission),
            "combined" => Ok(Arm::Combined(None)),
            "combined105" => Ok(Arm::Combined(Some(105))),
            "combined85" => Ok(Arm::Combined(Some(85))),
            _ => s
                .strip_prefix("pulse")
                .and_then(|n| n.parse().ok())
                .filter(|&n: &u32| n > 0)
                .map(Arm::Pulse)
                .ok_or_else(|| format!("unknown arm `{s}` (baseline, steered, pulse<N>, weak-frontend, weak-admission, combined, combined105 or combined85)")),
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
            Arm::Baseline => {
                cfg.detector.weak_cw_on_db = None;
                cfg.detector.weak_cw_frontend = false;
            }
            Arm::WeakFrontend => cfg.detector.weak_cw_on_db = None,
            Arm::WeakAdmission => cfg.detector.weak_cw_frontend = false,
            Arm::Steered => cfg.decode.steered_frontend = true,
            Arm::Pulse(n) => {
                cfg.decode.steered_frontend = true;
                cfg.decode.steered_pulse_hops = n;
            }
            Arm::Combined(threshold) => {
                if let Some(on_db) = threshold {
                    cfg.detector.weak_cw_on_db = Some(on_db as f32 / 10.0);
                }
            }
        }
        cfg
    }
}

fn decode(iq: &[Complex32], truth: &[Truth]) -> Outcome {
    decode_with(iq, truth, Arm::Combined(None))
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
/// baseline, research arm and combined candidate.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "MAN-683: decodes ~50 s scenes; run with --release"
)]
fn preserves_spot_precision() {
    let seed = DEV_SEEDS[0];
    for arm in [Arm::Baseline, Arm::Pulse(15), Arm::Combined(None)] {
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
/// control copy kept and no false or busted spot.
#[test]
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

#[test]
fn weak_admission_preserves_a_stronger_neighbour() {
    let fs = sensitivity::SAMPLE_RATE_HZ;
    let mut s = scene(30, DEV_SEEDS[1]);
    let mut iq = s.at(-3.0);
    let mut strong = signals(30, DEV_SEEDS[1]).remove(0);
    strong.offset_hz += 3.0 * manta_dsp::channelizer::CHANNEL_SPACING_HZ;
    strong.text = sensitivity::payload("W1AW");
    let (signal, _) = sensitivity::render_station(&strong, 10.0).expect("strong neighbour");
    let gain = sensitivity::gain_for_snr_2500(9.0 - REF_BW_DB);
    let start = (LEAD_S * fs) as usize;
    for (dst, sample) in iq[start..].iter_mut().zip(&signal) {
        *dst += sample * gain;
    }
    let j = s.truth.len();
    s.truth.push(Truth {
        call: "W1AW".to_string(),
        freq_hz: sensitivity::CENTER_FREQ_HZ + strong.offset_hz,
        start: start as u64,
        end: (start + signal.len()) as u64,
    });
    let outcome = decode(&iq, &s.truth);
    assert!(outcome.copies.contains(&j), "{outcome:?}");
    assert!(outcome.copies.iter().any(|&i| i < j), "{outcome:?}");
    assert_eq!((outcome.busts, outcome.false_spots), (0, 0));
    assert_eq!(outcome.leases, outcome.leases_on_station);
}

/// AC4: weak replay and decoder drains agree on the same gap-aware IQ.
#[test]
fn weak_copy_is_read_schedule_invariant() {
    const FS: f64 = sensitivity::SAMPLE_RATE_HZ;
    struct GapSource<'a> {
        iq: &'a [Complex32],
        schedule: &'a [usize],
        read_idx: usize,
        cursor: usize,
        cut: usize,
        known: Option<u64>,
        unknown: bool,
    }

    impl manta_input::IqSource for GapSource<'_> {
        fn sample_rate(&self) -> f64 {
            FS
        }

        fn center_freq_hz(&self) -> f64 {
            sensitivity::CENTER_FREQ_HZ
        }

        fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
            // Advance over the same two stretches of missing IQ regardless
            // of where each read cuts the preceding block.
            let cuts = [(38 * FS as usize, 2333), (39 * FS as usize, 1617)];
            if let Some(&(at, len)) = cuts.get(self.cut) {
                if self.cursor == at {
                    self.cursor += len;
                    if self.cut == 0 {
                        self.known = Some(len as u64);
                    } else {
                        self.unknown = true;
                    }
                    self.cut += 1;
                }
            }
            let end = cuts.get(self.cut).map_or(self.iq.len(), |&(at, _)| at);
            let n = (end - self.cursor)
                .min(buf.len())
                .min(self.schedule[self.read_idx]);
            self.read_idx = (self.read_idx + 1) % self.schedule.len();
            buf[..n].copy_from_slice(&self.iq[self.cursor..self.cursor + n]);
            self.cursor += n;
            Ok(n)
        }

        fn take_missing_samples(&mut self) -> Option<u64> {
            self.known.take()
        }

        fn take_unknown_gap(&mut self) -> bool {
            std::mem::take(&mut self.unknown)
        }
    }

    let s = scene(30, DEV_SEEDS[1]);
    let iq = s.at(-3.0);
    let run = |schedule| {
        let mut source = GapSource {
            iq: &iq[..(41.5 * FS) as usize],
            schedule,
            read_idx: 0,
            cursor: 0,
            cut: 0,
            known: None,
            unknown: false,
        };
        manta_engine::decode_source(&mut source, &PipelineConfig::default())
            .expect("weak copy across gaps")
    };
    let fixed = run(&[4096]);
    let irregular = run(&[97, 1500, 4000, 333, 1, 2048]);
    assert!(!copied(&tokens(&fixed.events), &s.truth).is_empty());
    assert_eq!(fixed.events, irregular.events);
    assert_eq!(
        serde_json::to_vec(&fixed.spots).unwrap(),
        serde_json::to_vec(&irregular.spots).unwrap()
    );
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

/// Phase 2's oracle screen. Truth supplies carrier, WPM and the scoring
/// window. The coherent arms see the same IQ, never the transmitted text.
mod oracle {
    use super::*;
    use manta_decode::decoder::TrackDecoder;
    use manta_dsp::channelizer::{Channelizer, CHANNEL_SPACING_HZ};
    use manta_dsp::frontend::{SteeredFrontend, GROUP_DELAY_HOPS};
    use manta_engine::funnel::{
        run_bypass, run_funnel, run_synthetic_bypass, Bypass, Opportunity, SyntheticTruth,
        Tolerances,
    };
    use manta_testkit::funnel_truth::{envelope_at_hops, keying_segments};
    use manta_testkit::keyer::KeyerSpec;

    const FS: f64 = sensitivity::SAMPLE_RATE_HZ;
    const CENTER: f64 = sensitivity::CENTER_FREQ_HZ;
    const HOP_HZ: f64 = 375.0;

    struct SliceSource {
        iq: Vec<Complex32>,
        cursor: usize,
    }

    impl manta_input::IqSource for SliceSource {
        fn sample_rate(&self) -> f64 {
            FS
        }

        fn center_freq_hz(&self) -> f64 {
            CENTER
        }

        fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
            let n = buf.len().min(self.iq.len() - self.cursor);
            buf[..n].copy_from_slice(&self.iq[self.cursor..self.cursor + n]);
            self.cursor += n;
            Ok(n)
        }
    }

    #[derive(Clone, Copy)]
    struct Survivor {
        score: f32,
        marks: u32,
    }

    impl Survivor {
        const UNREACHABLE: Self = Self {
            score: f32::NEG_INFINITY,
            marks: 0,
        };

        fn advance(self, mark: bool, evidence: f32) -> Self {
            Self {
                score: self.score + if mark { evidence } else { 0.0 },
                marks: (self.marks << 1) | u32::from(mark),
            }
        }
    }

    fn prefer(a: Survivor, b: Survivor) -> Survivor {
        if b.score > a.score {
            b
        } else {
            a
        }
    }

    /// Compare alternate runs by accumulating signed power evidence.
    /// A survivor is indexed by its current mark/space age. Silence can
    /// extend past seven dits. Paths retain only the recent keying mask.
    fn keying(power: &[f32], noise_power: f32, dit_hops: f64, threshold: f32) -> Vec<f32> {
        let lag = dit_hops.round() as usize - GROUP_DELAY_HOPS;
        let slack = (dit_hops * 0.2).round() as usize;
        let one = dit_hops.round() as usize;
        let three = (3.0 * dit_hops).round() as usize;
        let seven = (7.0 * dit_hops).round() as usize;
        let mut marks = vec![Survivor::UNREACHABLE; three + slack];
        let mut spaces = vec![Survivor::UNREACHABLE; seven + slack];
        *spaces.last_mut().unwrap() = Survivor {
            score: 0.0,
            marks: 0,
        };
        let end = |runs: &[Survivor], lengths: &[usize]| {
            lengths.iter().fold(Survivor::UNREACHABLE, |best, &len| {
                runs[len - slack - 1..len + slack]
                    .iter()
                    .copied()
                    .fold(best, prefer)
            })
        };
        let mut envelope = Vec::with_capacity(power.len());
        let mut best = *spaces.last().unwrap();
        for (i, &p) in power.iter().enumerate() {
            let evidence = (p / noise_power.max(1e-18) - threshold).clamp(-4.0, 4.0);
            let start_space = end(&marks, &[one, three]);
            let long_space = *spaces.last().unwrap();
            let start_mark = end(&spaces, &[one, three, seven]);
            marks.rotate_right(1);
            spaces.rotate_right(1);
            marks[0] = start_mark;
            spaces[0] = start_space;
            let last_space = spaces.last_mut().unwrap();
            *last_space = prefer(*last_space, long_space);
            best = Survivor::UNREACHABLE;
            for (runs, mark) in [(&mut marks, true), (&mut spaces, false)] {
                for path in runs {
                    *path = path.advance(mark, evidence);
                    best = prefer(best, *path);
                }
            }
            if i >= lag {
                envelope.push(((best.marks >> lag) & 1) as f32);
            }
        }
        // Drain pending observations using the best path at EOF.
        for bit in (0..lag.min(power.len())).rev() {
            envelope.push(((best.marks >> bit) & 1) as f32);
        }
        envelope
    }

    struct Carrier {
        pos: f64,
        home: usize,
        partner: usize,
        fir: SteeredFrontend,
        pulse: SteeredFrontend,
        raw_amp: Vec<f32>,
        fir_amp: Vec<f32>,
        pulse_amp: Vec<f32>,
    }

    impl Carrier {
        fn new(freq_hz: f64, channels: usize, pulse_hops: usize) -> Self {
            let signed_pos = (freq_hz - CENTER) / CHANNEL_SPACING_HZ;
            let signed_home = signed_pos.round();
            let signed_partner = if signed_pos >= signed_home {
                signed_home + 1.0
            } else {
                signed_home - 1.0
            };
            let bin = |value: f64| (value as i64).rem_euclid(channels as i64) as usize;
            Self {
                pos: signed_pos,
                home: bin(signed_home),
                partner: bin(signed_partner),
                fir: SteeredFrontend::default(),
                pulse: SteeredFrontend::pulse_matched(pulse_hops),
                raw_amp: Vec::new(),
                fir_amp: Vec::new(),
                pulse_amp: Vec::new(),
            }
        }

        fn push(&mut self, hop: &manta_dsp::channelizer::HopOutput) {
            let x = hop.x[self.home];
            let y = hop.x[self.partner];
            self.raw_amp.push(hop.power[self.home].sqrt());
            self.fir_amp.push(
                self.fir
                    .push(x, y, self.home, self.partner, self.pos, hop.m),
            );
            self.pulse_amp.push(
                self.pulse
                    .push(x, y, self.home, self.partner, self.pos, hop.m),
            );
        }
    }

    fn copy(amp: &[f32], truth: &Truth, wpm: u32, hop_samples: u64) -> bool {
        let first = truth.start.saturating_sub(2 * FS as u64) / hop_samples;
        let last = ((truth.end + (LATENCY_S * FS) as u64) / hop_samples).min(amp.len() as u64);
        let mut decoder = TrackDecoder::new(1, PipelineConfig::default().decode);
        decoder.set_freq_hz(truth.freq_hz);
        assert!(decoder.seed_speed_wpm(wpm as f32));
        let mut events = vec![DecoderEvent::TrackPromoted {
            track_id: 1,
            sample_ts: first * hop_samples,
            freq_hz: truth.freq_hz,
        }];
        for i in first..last {
            let value = amp[i as usize];
            decoder.push_hop_into(value, value * value, None, i * hop_samples, &mut events);
        }
        events.extend(decoder.finish());
        !copied(&tokens(&events), std::slice::from_ref(truth)).is_empty()
    }

    #[test]
    fn pulse_evidence_keeps_dit_and_gap_indices() {
        for dit in [15, 23] {
            // One dit, one intra-character space, one dah, then silence.
            let expected: Vec<_> = (0..16 * dit)
                .map(|i| {
                    u32::from((8 * dit..9 * dit).contains(&i) || (10 * dit..13 * dit).contains(&i))
                        as f32
                })
                .collect();
            let power: Vec<_> = expected.iter().map(|a| 1.0 + a * 7.0).collect();
            assert_eq!(keying(&power, 1.0, dit as f64, 3.0), expected);
        }
    }

    #[test]
    #[ignore = "MAN-683 Phase 2 oracle screen on the frozen development grid, run in release"]
    fn weak_oracle_screen() {
        let cfg = Arm::Baseline.config();
        // The acoustic window includes two seconds before and after the
        // known transmission. Copy scoring still uses the frozen fixture.
        let tol = Tolerances {
            window_s: 2.0,
            ..Tolerances::default()
        };
        let mut totals = [[0; 6]; 3];
        for seed in DEV_SEEDS {
            for (speed_idx, wpm) in WPMS.into_iter().enumerate() {
                let s = scene(wpm, seed);
                let dit_hops = HOP_HZ * 1.2 / f64::from(wpm);
                let sigs = signals(wpm, seed);
                let ops: Vec<_> = s
                    .truth
                    .iter()
                    .map(|t| Opportunity {
                        call: t.call.clone(),
                        freq_hz: t.freq_hz,
                        first_s: t.start as f64 / FS,
                        last_s: t.end as f64 / FS,
                        rows: 1,
                        snr_db: 0, // The input grid supplies SNR. Bypasses use neither this field nor a measured SNR.
                        wpm: Some(wpm as f32),
                    })
                    .collect();
                for snr in NEGATIVE_SNRS_500 {
                    let iq = s.at(snr);
                    let prod = run_funnel(
                        Box::new(SliceSource {
                            iq: iq.clone(),
                            cursor: 0,
                        }),
                        &cfg,
                        &ops,
                        &tol,
                        iq.len() as f64 / FS,
                    )
                    .expect("production funnel");
                    let mut losses = BTreeMap::new();
                    for line in &prod.records {
                        if let Some(stage) = line.lost_at {
                            *losses.entry(stage.as_str()).or_insert(0) += 1;
                        }
                    }
                    let mut bypass_copies = [0; 3];
                    for (i, bypass) in [Bypass::KnownFrequency, Bypass::KnownTiming]
                        .into_iter()
                        .enumerate()
                    {
                        let (lines, _) = run_bypass(
                            bypass,
                            &iq,
                            CENTER,
                            &cfg,
                            &prod.records,
                            &prod.geometry,
                            &tol,
                        )
                        .expect("frequency/timing bypass");
                        assert_eq!(lines.len(), ops.len());
                        assert!(lines.iter().all(|line| line.available));
                        bypass_copies[i] = lines
                            .iter()
                            .filter(|line| {
                                line.track_text.as_deref().is_some_and(|text| {
                                    text.split_whitespace().any(|word| word == line.call)
                                })
                            })
                            .count();
                    }
                    for (j, (op, sig)) in ops.iter().zip(&sigs).enumerate() {
                        let spec = KeyerSpec::new(wpm as f32);
                        let segs = keying_segments(&sig.text, &spec).expect("keying truth");
                        let duration_s =
                            segs.iter().map(|seg| seg.1).sum::<f64>() / 1000.0 + TAIL_S;
                        let truth = SyntheticTruth {
                            wpm: wpm as f32,
                            envelope: envelope_at_hops(&segs, HOP_HZ, FS, onset_s(j), duration_s),
                            words: Vec::new(),
                        };
                        let (line, _) = run_synthetic_bypass(
                            Bypass::KnownTransitions,
                            op,
                            &truth,
                            &cfg,
                            &prod.records,
                            &prod.geometry,
                            &tol,
                        )
                        .expect("transition bypass");
                        assert!(line.available);
                        if line
                            .track_text
                            .as_deref()
                            .is_some_and(|text| text.split_whitespace().any(|word| word == op.call))
                        {
                            bypass_copies[2] += 1;
                        }
                    }
                    assert_eq!(
                        bypass_copies[2],
                        ops.len(),
                        "truth transitions must copy every call"
                    );

                    let mut channelizer = Channelizer::new(FS, CENTER).unwrap();
                    let mut carriers: Vec<_> = s
                        .truth
                        .iter()
                        .map(|t| {
                            Carrier::new(
                                t.freq_hz,
                                channelizer.n_channels(),
                                dit_hops.round() as usize,
                            )
                        })
                        .collect();
                    for chunk in iq.chunks(FS as usize) {
                        for hop in channelizer.process(chunk) {
                            for carrier in &mut carriers {
                                carrier.push(&hop);
                            }
                        }
                    }
                    let hop_samples = channelizer.hop() as u64;
                    let mut counts = [0; 6];
                    for (carrier, truth) in carriers.iter().zip(&s.truth) {
                        let pulse = &carrier.pulse_amp[GROUP_DELAY_HOPS..];
                        // Actual PFB noise over a fixed prelude, including
                        // adjacent-hop correlation and both steered bins.
                        let power: Vec<_> = pulse.iter().map(|a| a * a).collect();
                        let calibration = &power[188..563];
                        let noise_power =
                            calibration.iter().sum::<f32>() / calibration.len() as f32;
                        counts[0] += usize::from(copy(&carrier.raw_amp, truth, wpm, hop_samples));
                        counts[1] += usize::from(copy(
                            &carrier.fir_amp[GROUP_DELAY_HOPS..],
                            truth,
                            wpm,
                            hop_samples,
                        ));
                        counts[2] += usize::from(copy(pulse, truth, wpm, hop_samples));
                        for (i, threshold) in [2.0, 3.0, 4.0].into_iter().enumerate() {
                            let evidence = keying(&power, noise_power, dit_hops, threshold);
                            counts[i + 3] += usize::from(copy(&evidence, truth, wpm, hop_samples));
                        }
                    }
                    for (total, count) in totals[speed_idx].iter_mut().zip(counts) {
                        *total += count;
                    }
                    println!("ORACLE seed {seed} wpm {wpm} snr500 {snr:+.2} copies {counts:?} bypass {bypass_copies:?} production losses {losses:?}");
                }
            }
        }
        println!("ORACLE-TOTAL (raw, FIR, pulse, evidence thresholds 2/3/4): {totals:?}");
    }
}
