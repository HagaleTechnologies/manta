//! MAN-638: a `K` or `E` the decoder fused onto a US 1x1 special-event call
//! (`W2TK`) is split off before the ledger or a role sees it, whatever the
//! `[spot] resegment` profile, while a listed `<1x1>K` call stays whole.

use std::sync::Arc;

use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_decode::tree::Glyph;
use manta_spot::{cty, scp, Spot, SpotPolicy, SpotType, Validator};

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

/// Eight repeats of `words` on track 1, then the track closes. An
/// unlisted 1x1 call needs five repetitions before it spots.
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
