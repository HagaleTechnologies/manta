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

/// International Morse elements for the characters these transcripts use.
fn morse(c: char) -> &'static str {
    match c {
        'A' => ".-",
        'B' => "-...",
        'C' => "-.-.",
        'D' => "-..",
        'E' => ".",
        'G' => "--.",
        'H' => "....",
        'K' => "-.-",
        'N' => "-.",
        'Q' => "--.-",
        'R' => ".-.",
        'T' => "-",
        'W' => ".--",
        '0' => "-----",
        '1' => ".----",
        '5' => ".....",
        _ => panic!("no Morse element table entry for {c}"),
    }
}

/// Replays `text` at a real keying speed instead of `replay`'s compressed
/// clock. Each character event lands at the end of its last element, the
/// next character starts 3 units later, a word boundary is reported 5 units
/// after a word's last character and the next word starts 7 units after it.
/// `TrackMeta` arrives every half second carrying the newest character time.
fn replay_at_wpm(text: &str, freq_hz: f64, wpm: f64) -> Vec<Spot> {
    let mut validator = Validator::from_tables(
        FS,
        Arc::new(cty::Table::bundled()),
        Some(Arc::new(scp::Set::bundled())),
    )
    .with_resegment(true)
    .with_repetition_fusion(true);
    let unit = FS * 1.2 / wpm;
    let mut timeline: Vec<(u64, Option<char>)> = Vec::new();
    let mut start = 1_000.0;
    for word in text.split_ascii_whitespace() {
        let mut end = start;
        for c in word.chars() {
            let elements = morse(c);
            let units: f64 = elements
                .chars()
                .map(|e| if e == '-' { 3.0 } else { 1.0 })
                .sum::<f64>()
                + (elements.len() - 1) as f64;
            end = start + units * unit;
            timeline.push((end as u64, Some(c)));
            start = end + 3.0 * unit;
        }
        timeline.push(((end + 5.0 * unit) as u64, None));
        start = end + 7.0 * unit;
    }

    let meta = |sample_ts: u64, last_char_ts: u64| DecoderEvent::TrackMeta {
        track_id: 1,
        sample_ts,
        snr_2500_db: 19.0,
        freq_hz,
        last_char_ts,
    };
    let mut spots = validator.ingest(&meta(0, 0));
    spots.extend(validator.ingest(&DecoderEvent::SpeedUpdate {
        track_id: 1,
        wpm: wpm as f32,
    }));
    let meta_every = (FS / 2.0) as u64;
    let mut next_meta = meta_every;
    let mut last_char_ts = 0;
    for (ts, glyph) in timeline {
        while next_meta < ts {
            spots.extend(validator.ingest(&meta(next_meta, last_char_ts)));
            next_meta += meta_every;
        }
        spots.extend(validator.ingest(&match glyph {
            Some(c) => {
                last_char_ts = ts;
                DecoderEvent::char_decoded(1, ts, Glyph::Char(c), 0.95)
            }
            None => DecoderEvent::word_boundary(1, ts),
        }));
    }
    spots.extend(validator.ingest(&DecoderEvent::TrackClosed {
        track_id: 1,
        closure: ClosureKind::SignalEnded,
    }));
    spots
}

/// MAN-640 validate finding: a post-`DE` payload held longer than the 5 s
/// MAN-201 D3 turn silence must not end the `DE` word's turn, or the call
/// loses its self-ID frame. The compressed `replay` clock never reaches 5 s.
#[test]
fn repeated_calls_spot_at_real_keying_speed() {
    let wa0gtr = "CQ CQ DE W A 0 G T R W A 0 GT R K";
    for wpm in [19.0, 25.0, 30.0, 40.0] {
        let spots = replay_at_wpm(wa0gtr, 10_120_000.0, wpm);
        assert!(
            spots.iter().any(|s| s.callsign == "WA0GTR"),
            "{wpm} WPM: {spots:?}"
        );
        assert_confirmed(&spots, "WA0GTR", 10_120_000.0);
        assert_eq!(
            spots
                .iter()
                .find(|s| s.callsign == "WA0GTR")
                .unwrap()
                .spot_type,
            SpotType::Cq
        );
    }

    for text in ["DE N1BB RN1BB R", "DE N1BB RN1BB R CQ DE N1BB RN1BB R"] {
        let spots = replay_at_wpm(text, 14_012_000.0, 19.0);
        assert!(
            spots.iter().any(|s| s.callsign == "N1BBR"),
            "{text}: {spots:?}"
        );
        assert_confirmed(&spots, "N1BBR", 14_012_000.0);
        assert!(spots.iter().all(|s| s.callsign != "N1BB"), "{spots:?}");
    }

    // Ordinary repeated self-IDs the base already spots must survive the
    // staging delay.
    for (call_copies, wpm) in [(2, 19.0), (2, 25.0), (3, 19.0)] {
        let message = format!("CQ CQ DE{} K", " K5ARH".repeat(call_copies));
        let text = [message.as_str(); 3].join(" ");
        let spots = replay_at_wpm(&text, 14_012_000.0, wpm);
        assert!(
            spots.iter().any(|s| s.callsign == "K5ARH"),
            "{text} at {wpm} WPM: {spots:?}"
        );
        assert_confirmed(&spots, "K5ARH", 14_012_000.0);
    }
}

/// MAN-825 AC7: `with_exact_pairs(false)` (`manta decode --without
/// exact-pairs`) drops MAN-640's recovery: neither split pair confirms,
/// while both still confirm with the default.
#[test]
fn exact_pairs_off_does_not_recover_split_pairs() {
    let validator = |exact_pairs: bool| {
        Validator::from_tables(
            FS,
            Arc::new(cty::Table::bundled()),
            Some(Arc::new(scp::Set::bundled())),
        )
        .with_resegment(true)
        .with_repetition_fusion(true)
        .with_exact_pairs(exact_pairs)
    };
    for (text, call, freq) in [
        ("DE N1BB RN1BB R", "N1BBR", 14_012_000.0),
        ("CQ CQ DE W A 0 G T R W A 0 GT R K", "WA0GTR", 10_120_000.0),
    ] {
        let on = replay_with(text, freq, validator(true), 0.95);
        assert_confirmed(&on, call, freq);
        let off = replay_with(text, freq, validator(false), 0.95);
        assert!(off.iter().all(|s| s.callsign != call), "{text}: {off:?}");
    }
}
