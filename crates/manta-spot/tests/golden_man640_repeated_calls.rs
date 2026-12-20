use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_decode::tree::Glyph;
use manta_spot::{
    cty, scp, Blocklist, EmissionState, NotchList, Spot, SpotPolicy, SpotType, Validator,
};
use std::sync::Arc;

const FS: f64 = 96_000.0;

fn replay(text: &str, freq_hz: f64, resegment: bool) -> Vec<Spot> {
    let validator = Validator::from_tables(
        FS,
        Arc::new(cty::Table::bundled()),
        Some(Arc::new(scp::Set::bundled())),
    )
    .with_resegment(resegment)
    .with_repetition_fusion(true);
    replay_with(text, freq_hz, validator, 0.95)
}

fn replay_with(text: &str, freq_hz: f64, mut validator: Validator, confidence: f32) -> Vec<Spot> {
    let mut spots = validator.ingest(&DecoderEvent::TrackMeta {
        track_id: 1,
        sample_ts: 0,
        snr_2500_db: 19.0,
        freq_hz,
        last_char_ts: 0,
    });
    spots.extend(validator.ingest(&DecoderEvent::SpeedUpdate {
        track_id: 1,
        wpm: 19.0,
    }));
    let mut ts = 1_000;
    for word in text.split_ascii_whitespace() {
        for c in word.chars() {
            spots.extend(validator.ingest(&DecoderEvent::char_decoded(
                1,
                ts,
                Glyph::Char(c),
                confidence,
            )));
            ts += 100;
        }
        spots.extend(validator.ingest(&DecoderEvent::word_boundary(1, ts)));
        ts += 100;
    }
    spots.extend(validator.ingest(&DecoderEvent::TrackClosed {
        track_id: 1,
        closure: ClosureKind::SignalEnded,
    }));
    spots
}

fn assert_confirmed(spots: &[Spot], call: &str, freq: f64) {
    let spot = spots
        .iter()
        .find(|s| s.callsign == call)
        .expect("recovered call");
    assert_eq!(spot.freq_hz, freq);
    assert_eq!(spot.track_id, 1);
    assert_eq!(spot.emission_state, EmissionState::Confirmed);
    assert_eq!(spot.policy_level, SpotPolicy::Canonical);
}

#[test]
fn fragmented_wa0gtr_spots_as_canonical_cq() {
    let text = "CQ CQ DE W A 0 G T R W A 0 GT R K";
    let spots = replay(text, 10_120_000.0, true);
    assert_confirmed(&spots, "WA0GTR", 10_120_000.0);
    assert_eq!(
        spots
            .iter()
            .find(|s| s.callsign == "WA0GTR")
            .unwrap()
            .spot_type,
        SpotType::Cq
    );
    assert_eq!(
        serde_json::to_vec(&spots).unwrap(),
        serde_json::to_vec(&replay(text, 10_120_000.0, true)).unwrap()
    );
}

#[test]
fn fused_boundary_spots_n1bbr_without_spotting_n1bb() {
    for text in ["DE N1BB RN1BB R", "DE N1BB RN1BB R CQ DE N1BB RN1BB R"] {
        let spots = replay(text, 14_012_000.0, true);
        assert_confirmed(&spots, "N1BBR", 14_012_000.0);
        assert!(spots.iter().all(|s| s.callsign != "N1BB"));
        assert_eq!(
            serde_json::to_vec(&spots).unwrap(),
            serde_json::to_vec(&replay(text, 14_012_000.0, true)).unwrap()
        );
    }
}

#[test]
fn unproven_pairs_do_not_create_spots() {
    for text in [
        "DE KX2 P",
        "DE W A 0 G T R W A 0 GT S",
        "W A 0 G T R W A 0 GT R",
    ] {
        let spots = replay(text, 10_120_000.0, true);
        assert!(
            spots
                .iter()
                .all(|s| s.callsign != "WA0GTR" && s.callsign != "KX2P"),
            "{text}: {spots:?}"
        );
    }
    assert!(replay("DE N1BBR N1BBR", 14_012_000.0, true)
        .iter()
        .all(|s| s.callsign != "N1BBR"));
    let ordinary = replay(
        "CQ CQ DE K5ARH K CQ CQ DE K5ARH K CQ CQ DE K5ARH K",
        14_012_000.0,
        true,
    );
    assert!(
        ordinary.iter().any(|s| s.callsign == "K5ARH"),
        "ordinary calls were lost: {ordinary:?}"
    );
    assert!(ordinary
        .iter()
        .all(|s| s.callsign != "WA0GTR" && s.callsign != "N1BBR"));
}

#[test]
fn recovered_pair_respects_spot_controls() {
    let text = "CQ CQ DE W A 0 G T R W A 0 GT R K";
    assert!(replay(text, 10_120_000.0, false)
        .iter()
        .all(|s| s.callsign != "WA0GTR"));
    let base = || {
        Validator::from_tables(
            FS,
            Arc::new(cty::Table::bundled()),
            Some(Arc::new(scp::Set::bundled())),
        )
        .with_resegment(true)
        .with_repetition_fusion(true)
    };
    let blocked = replay_with(
        text,
        10_120_000.0,
        base().with_blocklist(Blocklist::parse("WA0GTR")),
        0.95,
    );
    assert!(blocked.iter().all(|s| s.callsign != "WA0GTR"));
    let notched = replay_with(
        text,
        10_120_000.0,
        base().with_notch(NotchList::parse("10120000-10120000")),
        0.95,
    );
    assert!(notched.iter().all(|s| s.callsign != "WA0GTR"));
    let weak = replay_with(text, 10_120_000.0, base(), 0.1);
    assert!(weak.iter().all(|s| s.callsign != "WA0GTR"));
}
