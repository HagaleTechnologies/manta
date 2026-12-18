//! MAN-639: a single-copy, tentative admission (the allowlist exemption)
//! inside a noise-dominated track does not spot. The 2026-12-17 audit's
//! shape: `UTTTT TTT TTTT TTT TET DE K8UDH` at 14037.88 kHz produced a
//! canonical `K8UDH` spot from the one `DE <call>` copy, whose confidence
//! (0.20-0.72 across the audit) does not separate it from good spots. The
//! track's E/T noise ratio around the copy is the discriminator.

use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_decode::tree::Glyph;
use manta_spot::{EmissionState, Reason, Spot, SpotPolicy, SpotType, Validator, Verdict};

const FS: f64 = 96_000.0;
const CTY_FIXTURE: &str = "\
United States:    5:  8: NA:  40.0:  75.0:  5.0:  K:
    K,W,N,AA,AB,AC;
";

fn word_events(track_id: u32, text: &str, start_ts: u64) -> (Vec<DecoderEvent>, u64) {
    let mut events = Vec::new();
    let mut ts = start_ts;
    for c in text.chars() {
        events.push(DecoderEvent::char_decoded(
            track_id,
            ts,
            Glyph::Char(c),
            0.95,
        ));
        ts += 100;
    }
    events.push(DecoderEvent::word_boundary(track_id, ts));
    ts += 100;
    (events, ts)
}

fn transmission_events(track_id: u32, words: &[&str], start_ts: u64) -> Vec<DecoderEvent> {
    let mut events = Vec::new();
    let mut ts = start_ts;
    for word in words {
        let (mut w_events, next_ts) = word_events(track_id, word, ts);
        events.append(&mut w_events);
        ts = next_ts;
    }
    events
}

fn seed_meta(v: &mut Validator, track_id: u32, freq_hz: f64) {
    v.ingest(&DecoderEvent::TrackMeta {
        track_id,
        sample_ts: 0,
        snr_2500_db: 20.0,
        freq_hz,
        last_char_ts: 0,
    });
}

fn spots_from(v: &mut Validator, events: &[DecoderEvent]) -> Vec<Spot> {
    events.iter().flat_map(|e| v.ingest(e)).collect()
}

/// Scenario: one `DE K8UDH` copy inside a track whose decoded text is
/// mostly T/E noise is not spotted in canonical mode.
#[test]
fn man639_single_copy_in_noise_track_is_not_spotted() {
    let mut v = Validator::new(FS, CTY_FIXTURE, None);
    v.record_decisions(true);
    v.allowlist("K8UDH");
    seed_meta(&mut v, 1, 14_037_880.0);
    let words = ["UTTTT", "TTT", "TTTT", "TTT", "TET", "DE", "K8UDH"];
    let mut spots = spots_from(&mut v, &transmission_events(1, &words, 0));
    // A later close must not resurrect it.
    spots.extend(v.ingest(&DecoderEvent::SpeedUpdate {
        track_id: 1,
        wpm: 22.0,
    }));
    spots.extend(v.ingest(&DecoderEvent::TrackClosed {
        track_id: 1,
        closure: ClosureKind::SignalEnded,
    }));
    assert!(
        spots.iter().all(|s| s.callsign != "K8UDH"),
        "a single DE K8UDH copy in a T/E-noise track must not spot, got {spots:?}"
    );
    let d = v
        .take_decisions()
        .into_iter()
        .find(|d| d.call == "K8UDH")
        .expect("a decision for K8UDH");
    assert_eq!(d.verdict, Verdict::Withheld);
    assert_eq!(d.reason, Some(Reason::NoiseTrack));
    assert_eq!(v.suppression_counts().noise_track, 1);
}

/// The N6NT audit shape: a different noise-dominated track, same outcome.
/// A De-frame candidate's role settles at the turn's end, so the decision
/// (and the withhold) lands at the track's close here.
#[test]
fn man639_n6nt_shape_is_not_spotted() {
    let mut v = Validator::new(FS, CTY_FIXTURE, None);
    v.allowlist("N6NT");
    seed_meta(&mut v, 1, 14_037_880.0);
    let words = ["TTTTTTTT", "TT", "T", "TTT", "DE", "N6NT"];
    let mut spots = spots_from(&mut v, &transmission_events(1, &words, 0));
    spots.extend(v.ingest(&DecoderEvent::SpeedUpdate {
        track_id: 1,
        wpm: 22.0,
    }));
    spots.extend(v.ingest(&DecoderEvent::TrackClosed {
        track_id: 1,
        closure: ClosureKind::SignalEnded,
    }));
    assert!(spots.iter().all(|s| s.callsign != "N6NT"), "got {spots:?}");
    assert_eq!(v.suppression_counts().noise_track, 1);
}

/// Control: the same allowlisted single copy in a CLEAN track still spots
/// as a tentative canonical spot (V19/V52 behaviour unchanged).
#[test]
fn man639_single_copy_in_clean_track_still_spots() {
    let mut v = Validator::new(FS, CTY_FIXTURE, None);
    v.allowlist("K8UDH");
    seed_meta(&mut v, 1, 14_037_880.0);
    let words = ["CQ", "CQ", "DE", "K8UDH", "K"];
    let spots = spots_from(&mut v, &transmission_events(1, &words, 0));
    assert_eq!(spots.len(), 1, "got {spots:?}");
    assert_eq!(spots[0].callsign, "K8UDH");
    assert_eq!(spots[0].emission_state, EmissionState::Tentative);
    assert_eq!(spots[0].policy_level, SpotPolicy::Canonical);
    assert_eq!(v.suppression_counts().noise_track, 0);
}

/// Control: repetition is evidence. A listed call that meets its
/// repetition bar inside the SAME noise track still spots (confirmed).
/// The first copy is withheld (`noiseTrack`), the repeated second copy is
/// confirmed and emitted.
#[test]
fn man639_repeated_copy_in_noise_track_still_spots() {
    let mut v = Validator::new(FS, CTY_FIXTURE, None);
    v.allowlist("K8UDH");
    seed_meta(&mut v, 1, 14_037_880.0);
    // Two turns: the trailing `K` ends each, so the copies are
    // message-distinct (>= MIN_MESSAGE_WORD_GAP apart) and reps reaches
    // the Common-tier bar (2).
    let mut events = transmission_events(
        1,
        &["UTTTT", "TTT", "TTTT", "TTT", "TET", "DE", "K8UDH", "K"],
        0,
    );
    events.extend(transmission_events(
        1,
        &["TTT", "DE", "K8UDH", "K"],
        100_000,
    ));
    let spots = spots_from(&mut v, &events);
    let hits: Vec<&Spot> = spots.iter().filter(|s| s.callsign == "K8UDH").collect();
    assert!(!hits.is_empty(), "a repeated copy must spot, got {spots:?}");
    assert!(hits
        .iter()
        .any(|s| s.emission_state == EmissionState::Confirmed));
    // The first, single copy in the noise window was withheld on the way.
    assert_eq!(v.suppression_counts().noise_track, 1);
}

/// Control: a noise-dominated window needs three noise words AND a strict
/// majority, so one or two stray E/T words (a dit read as `E`, a
/// cut-number `TTT` serial) never suppress a first copy.
#[test]
fn man639_stray_noise_words_do_not_suppress() {
    let mut v = Validator::new(FS, CTY_FIXTURE, None);
    v.allowlist("K8UDH");
    seed_meta(&mut v, 1, 14_037_880.0);
    let words = ["TT", "E", "DE", "K8UDH"];
    let mut spots = spots_from(&mut v, &transmission_events(1, &words, 0));
    // The role settles at the track's close (no trailing word).
    spots.extend(v.ingest(&DecoderEvent::SpeedUpdate {
        track_id: 1,
        wpm: 22.0,
    }));
    spots.extend(v.ingest(&DecoderEvent::TrackClosed {
        track_id: 1,
        closure: ClosureKind::SignalEnded,
    }));
    assert_eq!(
        spots.len(),
        1,
        "two stray noise words must not suppress: {spots:?}"
    );
    assert_eq!(v.suppression_counts().noise_track, 0);
}

/// Control: the beacon exemption is untouched -- `V V V <call>` inside a
/// noise-heavy window still spots as Beacon (NCDXF-style beacons ID once
/// per cycle; MAN-28 round 7's deferred design).
#[test]
fn man639_beacon_exemption_is_untouched() {
    let mut v = Validator::new(FS, CTY_FIXTURE, None);
    v.allowlist("K8UDH");
    seed_meta(&mut v, 1, 14_099_000.0);
    let words = ["TTT", "TTT", "TTT", "V", "V", "V", "K8UDH"];
    let mut spots = spots_from(&mut v, &transmission_events(1, &words, 0));
    spots.extend(v.ingest(&DecoderEvent::SpeedUpdate {
        track_id: 1,
        wpm: 22.0,
    }));
    spots.extend(v.ingest(&DecoderEvent::TrackClosed {
        track_id: 1,
        closure: ClosureKind::SignalEnded,
    }));
    assert_eq!(
        spots.len(),
        1,
        "beacon path must not consult the noise gate: {spots:?}"
    );
    assert_eq!(spots[0].spot_type, SpotType::Beacon);
    assert_eq!(v.suppression_counts().noise_track, 0);
}

/// The refined path re-reads the same occurrence: a refinement that
/// produces the allowlisted call inside the SAME noise window is withheld
/// too, not published as the exemption's tentative spot.
#[test]
fn man639_refined_reading_in_noise_track_is_not_spotted() {
    let mut v = Validator::new(FS, CTY_FIXTURE, None);
    v.record_decisions(true);
    v.allowlist("K8UDH");
    seed_meta(&mut v, 1, 14_037_880.0);
    // The causal decode reads a one-off garble the gate below-bar withholds
    // (K8UDX, unlisted): the refinement then re-reads the word as K8UDH.
    let words = ["UTTTT", "TTT", "TTTT", "TTT", "TET", "DE", "K8UDX"];
    let spots = spots_from(&mut v, &transmission_events(1, &words, 0));
    assert!(
        spots.iter().all(|s| s.callsign != "K8UDX"),
        "the garble itself must not spot: {spots:?}"
    );
    // The K8UDX word is the 7th: seq 6.
    let refined = manta_spot::RefinedWord {
        call: "K8UDH".into(),
        confidences: vec![0.95; 5],
        span: (2_800, 3_100),
        word_confidence: 0.95,
        hypothesis: "test",
    };
    let spots = v.apply_refinement(1, 6, refined, 5_000);
    assert!(
        spots.is_empty(),
        "a refined reading that is still a single copy in noise must not spot: {spots:?}"
    );
    let d = v
        .take_decisions()
        .into_iter()
        .find(|d| d.call == "K8UDH" && d.verdict == Verdict::Withheld)
        .expect("a noiseTrack decision for the refined K8UDH reading");
    assert_eq!(d.reason, Some(Reason::NoiseTrack));
    assert_eq!(v.suppression_counts().noise_track, 1);
}
