//! MAN-638: a `K` or `E` the decoder fused onto a US 1x1 special-event call
//! (`W2TK`) is split off before the ledger or a role sees it, whatever the
//! `[spot] resegment` profile, while a listed `<1x1>K` call stays whole.

use std::sync::Arc;

use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_decode::tree::Glyph;
use manta_spot::{cty, scp, EmissionState, Spot, SpotPolicy, SpotType, Validator};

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

fn run(events: &[DecoderEvent], v: &mut Validator) -> Vec<Spot> {
    events.iter().flat_map(|e| v.ingest(e)).collect()
}

/// Real telemetry, so `try_spot`'s `has_meta` gate does not hold back
/// every spot.
fn seed_meta(v: &mut Validator, track_id: u32) {
    v.ingest(&DecoderEvent::TrackMeta {
        track_id,
        sample_ts: 0,
        snr_2500_db: 20.0,
        freq_hz: 14_052_000.0,
        last_char_ts: 0,
    });
}

/// Eight repeats of `words` on track 1, then the track closes. Eight
/// covers the three repetitions an unlisted US 1x1 call needs.
fn spots_for(mut v: Validator, words: &[&str]) -> Vec<Spot> {
    seed_meta(&mut v, 1);
    let mut spots = Vec::new();
    for rep in 0..8u64 {
        spots.extend(run(&transmission_events(1, words, rep * 100_000), &mut v));
    }
    spots.extend(v.ingest(&DecoderEvent::SpeedUpdate {
        track_id: 1,
        wpm: 20.0,
    }));
    spots.extend(v.ingest(&DecoderEvent::TrackClosed {
        track_id: 1,
        closure: ClosureKind::SignalEnded,
    }));
    spots
}

fn calls(spots: &[Spot]) -> Vec<&str> {
    spots.iter().map(|s| s.callsign.as_str()).collect()
}

#[test]
fn a_k_fused_onto_a_one_by_one_call_spots_the_call_in_both_profiles() {
    for resegment in [false, true] {
        let v = Validator::new(FS, CTY_FIXTURE, None).with_resegment(resegment);
        let spots = spots_for(v, &["CQ", "POTA", "CQ", "DE", "W2TK"]);
        let hit = spots
            .iter()
            .find(|s| s.callsign == "W2T")
            .unwrap_or_else(|| {
                panic!(
                    "resegment={resegment}: no W2T spot, got {:?}",
                    calls(&spots)
                )
            });
        assert_eq!(hit.spot_type, SpotType::Cq, "resegment={resegment}");
        assert_eq!(hit.policy_level, SpotPolicy::Canonical);
        assert!(
            spots
                .iter()
                .all(|s| s.callsign != "W2TK" && s.callsign != "W2TEE"),
            "resegment={resegment}: a fused trailer was spotted: {:?}",
            calls(&spots)
        );
    }
}

#[test]
fn an_e_fused_onto_a_one_by_one_call_spots_the_call_in_both_profiles() {
    for resegment in [false, true] {
        let v = Validator::new(FS, CTY_FIXTURE, None).with_resegment(resegment);
        let spots = spots_for(v, &["CQ", "POTA", "CQ", "DE", "W2TE"]);
        assert!(
            spots.iter().any(|s| s.callsign == "W2T"),
            "resegment={resegment}: no W2T spot, got {:?}",
            calls(&spots)
        );
        assert!(
            spots.iter().all(|s| s.callsign != "W2TE"),
            "resegment={resegment}: W2TE was spotted: {:?}",
            calls(&spots)
        );
    }
}

#[test]
fn a_listed_one_by_one_plus_k_call_stays_whole() {
    for resegment in [false, true] {
        let v = Validator::from_tables(
            FS,
            Arc::new(cty::Table::bundled()),
            Some(Arc::new(scp::Set::bundled())),
        )
        .with_resegment(resegment);
        let spots = spots_for(v, &["CQ", "POTA", "CQ", "DE", "K0IK"]);
        assert!(
            spots.iter().any(|s| s.callsign == "K0IK"),
            "resegment={resegment}: no K0IK spot, got {:?}",
            calls(&spots)
        );
        assert!(
            spots.iter().all(|s| s.callsign != "K0I"),
            "resegment={resegment}: K0IK was split: {:?}",
            calls(&spots)
        );
    }
}

#[test]
fn an_allowlisted_one_by_one_plus_trailer_call_stays_whole() {
    let scp = Arc::new(scp::Set::bundled());
    let cty = Arc::new(cty::Table::bundled());
    for (call, head) in [("N1AE", "N1A"), ("K7EK", "K7E")] {
        assert!(!scp.contains(call), "{call} must be absent from MASTER.SCP");
        for resegment in [false, true] {
            let mut v = Validator::from_tables(FS, cty.clone(), Some(scp.clone()))
                .with_resegment(resegment);
            v.allowlist(call);
            let spots = spots_for(v, &["CQ", "POTA", "CQ", "DE", call]);
            assert!(
                spots.iter().any(|s| s.callsign == call),
                "resegment={resegment}: no {call} spot, got {:?}",
                calls(&spots)
            );
            assert!(
                spots.iter().all(|s| s.callsign != head),
                "resegment={resegment}: {call} was split, got {:?}",
                calls(&spots)
            );
        }
    }
}

/// Seconds since midnight for an `HH:MM:SS` clock time.
fn clock(hms: &str) -> f64 {
    hms.split(':')
        .map(|part| part.parse::<f64>().unwrap())
        .fold(0.0, |acc, part| acc * 60.0 + part)
}

/// Replays one track's raw decoder words at their clock times, about 0.25 s
/// per character, through the canonical profile with the bundled tables.
fn replay_words(words: &[(&str, &str)], freq_hz: f64) -> Vec<Spot> {
    let mut v = Validator::from_tables(
        FS,
        Arc::new(cty::Table::bundled()),
        Some(Arc::new(scp::Set::bundled())),
    )
    .with_resegment(true)
    .with_repetition_fusion(true);
    let start = clock(words[0].0) - 5.0;
    let meta = |sample_ts: u64| DecoderEvent::TrackMeta {
        track_id: 1,
        sample_ts,
        snr_2500_db: 19.0,
        freq_hz,
        last_char_ts: sample_ts,
    };
    let mut spots = v.ingest(&meta(0));
    spots.extend(v.ingest(&DecoderEvent::SpeedUpdate {
        track_id: 1,
        wpm: 19.4,
    }));
    for (at, word) in words {
        let mut ts = ((clock(at) - start) * FS) as u64;
        for c in word.chars() {
            spots.extend(v.ingest(&DecoderEvent::char_decoded(1, ts, Glyph::Char(c), 0.8)));
            spots.extend(v.ingest(&meta(ts)));
            ts += 24_000;
        }
        spots.extend(v.ingest(&DecoderEvent::word_boundary(1, ts)));
    }
    spots.extend(v.ingest(&DecoderEvent::TrackClosed {
        track_id: 1,
        closure: ClosureKind::SignalEnded,
    }));
    spots
}

/// The owner's MAN-668 replay of PR #708 on the 2026-12-17 audit clip
/// rp20m_22 (track 497, 14052.0 kHz): raw decoder words with their times.
/// `W2T` is copied three times within 90 s (the third from `CQDEW2TK`
/// after the trailer split). Before MAN-638's admission tier it needed five
/// and never spotted.
#[test]
fn rp20m_22_word_stream_spots_w2t_as_a_canonical_cq() {
    let words = [
        ("21:12:13", "CQPOTA"),
        ("21:12:18", "CQ"),
        ("21:12:20", "12D"),
        ("21:12:23", "DE"),
        ("21:12:24", "W2T"),
        ("21:12:27", "K"),
        ("21:13:42", "CQ"),
        ("21:13:44", "DE"),
        ("21:13:45", "W2T"),
        ("21:13:48", "K"),
        ("21:13:50", "W1GRL"),
        ("21:14:27", "DE"),
        ("21:14:29", "W2T"),
        ("21:14:31", "MC"),
        ("21:14:32", "EE"),
        ("21:14:34", "EE"),
        ("21:14:38", "CQDEW2TK"),
        ("21:14:46", "N0LUF"),
    ];
    let spots = replay_words(&words, 14_052_000.0);
    let hit = spots
        .iter()
        .find(|s| s.callsign == "W2T" && s.spot_type == SpotType::Cq)
        .unwrap_or_else(|| panic!("no W2T CQ spot, got {:?}", calls(&spots)));
    assert_eq!(hit.policy_level, SpotPolicy::Canonical);
    assert_eq!(hit.emission_state, EmissionState::Confirmed);
    assert!(
        (hit.freq_hz - 14_052_000.0).abs() <= 100.0,
        "{}",
        hit.freq_hz
    );
    assert!(
        spots
            .iter()
            .all(|s| s.callsign != "W2TK" && s.callsign != "W2TEE"),
        "a fused trailer was spotted: {:?}",
        calls(&spots)
    );
}

/// The owner's MAN-668 replay clip rp20m_23 (track 1, 14051.0 kHz), where
/// main spotted `W2TK`. The trailer split removes it. `CQCQSEW2TK` stays
/// whole (`SE` is not a frame), so the split gives `W2T` two exact copies.
/// Repetition fusion, which `replay_words` turns on, still confirms `W2T`
/// as a canonical CQ. The unsplit `W2TEE` words are not spotted.
#[test]
fn rp20m_23_word_stream_spots_w2t_not_the_fused_call() {
    let words = [
        ("22:49:57", "73ESMCDEW2TEE"),
        ("22:50:33", "TU73MCDEW2TEE"),
        ("22:50:47", "CQCQSEW2TK"),
        ("22:50:58", "CQCQDEW2TK"),
        ("22:51:09", "CQCQDEW2TK"),
        ("22:51:23", "WA6C"),
    ];
    let spots = replay_words(&words, 14_051_000.0);
    let hit = spots
        .iter()
        .find(|s| s.callsign == "W2T" && s.spot_type == SpotType::Cq)
        .unwrap_or_else(|| panic!("no W2T CQ spot, got {:?}", calls(&spots)));
    assert_eq!(hit.policy_level, SpotPolicy::Canonical);
    assert_eq!(hit.emission_state, EmissionState::Confirmed);
    assert!(
        (hit.freq_hz - 14_051_000.0).abs() <= 100.0,
        "{}",
        hit.freq_hz
    );
    assert!(
        spots
            .iter()
            .all(|s| s.callsign != "W2TK" && s.callsign != "W2TEE"),
        "a fused trailer was spotted: {:?}",
        calls(&spots)
    );
}
