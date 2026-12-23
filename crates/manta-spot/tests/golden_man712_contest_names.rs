//! MAN-712: prefix contest names are read as CQ fillers; replaying the
//! call actually sent, replayed as validator events.
//!
//! Each scene sends its text `COPIES` times on one track at 14 052 000 Hz,
//! 25 WPM-like timing: a character every four dit-lengths, a word boundary
//! five dits after a word's last character and the next word two dits after
//! that, then the stated gap of silence after each copy, announced by a
//! `TrackMeta` carrying the newest character time. Validators use the
//! bundled CTY and SCP. "Canonical" is `with_resegment(true)` and
//! `with_repetition_fusion(true)`, optionally with
//! `with_signoff_self_id_copies(3)`; "default" is neither.
use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_decode::tree::Glyph;
use manta_spot::{cty, scp, EmissionState, Spot, SpotPolicy, SpotType, Validator};
use std::sync::Arc;

const FS: f64 = 96_000.0;
const FREQ_HZ: f64 = 14_052_000.0;
const WPM: f64 = 25.0;
const COPIES: usize = 8;
/// One dit at `WPM`, in samples (PARIS timing: 1200 ms / WPM).
fn dit() -> u64 {
    (FS * 1.2 / WPM) as u64
}

fn base_validator() -> Validator {
    Validator::from_tables(
        FS,
        Arc::new(cty::Table::bundled()),
        Some(Arc::new(scp::Set::bundled())),
    )
}

/// The canonical profile, with `signoff` sign-off self-ID copies.
fn canonical(signoff: u32) -> Validator {
    base_validator()
        .with_resegment(true)
        .with_repetition_fusion(true)
        .with_signoff_self_id_copies(signoff)
}

/// The default profile: no re-segmentation, no repetition fusion.
fn default_profile() -> Validator {
    base_validator()
}

/// Replays `text` `copies` times with `gap_s` seconds of silence after each
/// copy, collecting the spots every `ingest` returns.
fn replay_with(mut validator: Validator, text: &str, copies: usize, gap_s: f64) -> Vec<Spot> {
    let dit = dit();
    let mut spots = validator.ingest(&DecoderEvent::TrackMeta {
        track_id: 1,
        sample_ts: 0,
        snr_2500_db: 19.0,
        freq_hz: FREQ_HZ,
        last_char_ts: 0,
    });
    spots.extend(validator.ingest(&DecoderEvent::SpeedUpdate {
        track_id: 1,
        wpm: WPM as f32,
    }));
    // `next` is when the next character is decoded.
    let mut next = 1_000 + 4 * dit;
    let mut last_char_ts = 0;
    for _ in 0..copies {
        let mut boundary = next;
        for word in text.split_ascii_whitespace() {
            for c in word.chars() {
                last_char_ts = next;
                spots.extend(validator.ingest(&DecoderEvent::char_decoded(
                    1,
                    next,
                    Glyph::Char(c),
                    0.95,
                )));
                next += 4 * dit;
            }
            boundary = last_char_ts + 5 * dit;
            spots.extend(validator.ingest(&DecoderEvent::word_boundary(1, boundary)));
            next = boundary + 2 * dit;
        }
        let after_gap = boundary + (gap_s * FS) as u64;
        spots.extend(validator.ingest(&DecoderEvent::TrackMeta {
            track_id: 1,
            sample_ts: after_gap,
            snr_2500_db: 19.0,
            freq_hz: FREQ_HZ,
            last_char_ts,
        }));
        next = after_gap + 2 * dit;
    }
    spots.extend(validator.ingest(&DecoderEvent::TrackClosed {
        track_id: 1,
        closure: ClosureKind::SignalEnded,
    }));
    spots
}

fn replay(validator: Validator, text: &str, gap_s: f64) -> Vec<Spot> {
    replay_with(validator, text, COPIES, gap_s)
}

fn calls(spots: &[Spot]) -> Vec<(&str, SpotType)> {
    spots
        .iter()
        .map(|s| (s.callsign.as_str(), s.spot_type))
        .collect()
}

/// `call` is spotted as `kind`, confirmed at canonical policy, at the
/// scene's frequency.
fn assert_spots(spots: &[Spot], scene: &str, call: &str, kind: SpotType) {
    let hit = spots
        .iter()
        .find(|s| s.callsign == call && s.spot_type == kind)
        .unwrap_or_else(|| panic!("{scene}: no {call} {kind:?} spot, got {:?}", calls(spots)));
    assert_eq!(hit.policy_level, SpotPolicy::Canonical, "{scene}");
    assert_eq!(hit.emission_state, EmissionState::Confirmed, "{scene}");
    assert!(
        (hit.freq_hz - FREQ_HZ).abs() < 100.0,
        "{scene}: {call} at {} Hz",
        hit.freq_hz
    );
}

/// None of `forbidden` is spotted, as any type.
fn assert_absent(spots: &[Spot], scene: &str, forbidden: &[&str]) {
    for call in forbidden {
        assert!(
            spots.iter().all(|s| s.callsign != *call),
            "{scene}: {call} was spotted: {:?}",
            calls(spots)
        );
    }
}

type Profile = (&'static str, fn() -> Validator);

fn profiles() -> [Profile; 2] {
    [("default", default_profile), ("canonical", || canonical(0))]
}

fn check(scene: &str, call: &str, forbidden: &[&str]) {
    for (profile, build) in profiles() {
        let spots = replay(build().with_contest_names(true), scene, 2.0);
        assert_spots(&spots, &format!("{profile}: {scene}"), call, SpotType::Cq);
        assert_absent(&spots, scene, forbidden);
    }
}

#[test]
fn man712_prefix_contest_name_is_not_spotted() {
    for scene in [
        "CQ 9A TEST 9A3SMS 9A3SMS",
        "CQ9A TEST 9A3SMS 9A3SMS",
        "CQ 9ATEST 9A3SMS 9A3SMS",
        "CQ9ATEST 9A3SMS 9A3SMS",
    ] {
        check(scene, "9A3SMS", &["9A", "9ATEST", "CQ9A"]);
    }
}
#[test]
fn man712_cq_is_never_merged_into_the_call() {
    for scene in [
        "CQ 9A3J 9A3J TEST",
        "CQ9A3J 9A3J TEST",
        "CQ9A3J CQ9A3J TEST",
        "CQCQ9A3J CQCQ9A3J TEST",
        "CQ9A3J 9A3J",
    ] {
        check(scene, "9A3J", &["CQ9A3J"]);
    }
    for scene in ["CQ 9ACQ 9A", "CQ 9ATEST 9ATEST"] {
        for (_, build) in profiles() {
            assert!(
                replay(build().with_contest_names(true), scene, 2.0).is_empty(),
                "{scene}"
            );
        }
    }
}
#[test]
fn man712_prefix_plus_digits_call_is_still_spotted() {
    for scene in ["CQ TEST 9A1A 9A1A", "CQ 9A 9A1A 9A1A", "CQ9A1A 9A1A"] {
        check(scene, "9A1A", &["CQ9A1A"]);
    }
    for (_, build) in profiles() {
        assert_spots(
            &replay(build(), "CQ TEST 9A1A 9A1A", 2.0),
            "off",
            "9A1A",
            SpotType::Cq,
        );
    }
}
#[test]
fn man712_bare_contest_name_keeps_the_cq_frame() {
    for (name, call) in [
        ("9A", "9A3SMS"),
        ("OK", "OK1ABC"),
        ("OM", "OM3CW"),
        ("SP", "SP9ABC"),
        ("UA", "UA3ABC"),
        ("YO", "YO3ABC"),
        ("HA", "HA8ABC"),
        ("LZ", "LZ1ABC"),
        ("PA", "PA3ABC"),
    ] {
        check(&format!("CQ {name} {call} {call}"), call, &[name]);
    }
    check("CQ 9A CQ 9A 9A3SMS 9A3SMS", "9A3SMS", &["9A"]);
    check("CQ 9A DE 9A3SMS 9A3SMS K", "9A3SMS", &["9A"]);
}
#[test]
fn man712_cq_de_fusion_is_not_read_as_a_call() {
    // `CQDENZ0T` is `CQ DE NZ0T` fused, not `CQ` before a `DENZ0T` call.
    for scene in ["CQDENZ0T NZ0T K", "CQ CQDENZ0T NZ0T K"] {
        for (profile, build) in profiles() {
            let on = replay(build().with_contest_names(true), scene, 2.0);
            assert_absent(&on, &format!("{profile}: {scene}"), &["DENZ0T"]);
            assert_eq!(
                calls(&on),
                calls(&replay(build(), scene, 2.0)),
                "{profile}: {scene}"
            );
        }
    }
}
#[test]
fn man712_real_and_prefixed_calls_still_spot() {
    for (scene, call) in [
        ("CQ TEST CQ9A CQ9A", "CQ9A"),
        ("CQ CQ9A CQ9A", "CQ9A"),
        ("TU CQ9A TEST", "CQ9A"),
        ("CQ TEST CQ7WWA CQ7WWA", "CQ7WWA"),
        ("CQ7WWA TEST", "CQ7WWA"),
        ("TU CQ7A TEST", "CQ7A"),
        ("CQ 9A/DL1ABC 9A/DL1ABC", "9A/DL1ABC"),
        ("CQ OK/DL1ABC OK/DL1ABC", "OK/DL1ABC"),
        ("CQ PA/G3XYZ PA/G3XYZ", "PA/G3XYZ"),
        ("CQ TEST 9A/DL1ABC 9A/DL1ABC", "9A/DL1ABC"),
        ("CQ 9A 9A/DL1ABC 9A/DL1ABC", "9A/DL1ABC"),
        ("F5CQ F5CQ TEST", "F5CQ"),
        ("CQ F5CQ F5CQ", "F5CQ"),
    ] {
        check(scene, call, &[]);
    }
    for (_, build) in profiles() {
        let spots = replay(
            build().with_contest_names(true),
            "TU W5AU TEST K1ABC K1ABC",
            2.0,
        );
        assert_spots(&spots, "TU W5AU TEST K1ABC K1ABC", "W5AU", SpotType::Cq);
        assert_absent(&spots, "TU W5AU TEST K1ABC K1ABC", &["K1ABC"]);
    }
    for (_, build) in profiles() {
        assert_spots(
            &replay(build().with_contest_names(true), "DE CQ9A CQ9A K", 2.0),
            "DE CQ9A",
            "CQ9A",
            SpotType::De,
        );
    }
}
#[test]
fn man712_split_call_after_a_name_is_not_captured() {
    for scene in ["CQ 9A 3SMS 9A 3SMS", "CQ OM 3CW OM 3CW"] {
        for (_, build) in profiles() {
            assert_absent(
                &replay(build().with_contest_names(true), scene, 2.0),
                scene,
                &["3SMS", "3CW"],
            );
        }
    }
}
#[test]
fn man712_without_the_key_nothing_changes() {
    for scene in [
        "CQ 9A TEST 9A3SMS 9A3SMS",
        "CQ9A TEST 9A3SMS 9A3SMS",
        "CQ 9ATEST 9A3SMS 9A3SMS",
        "CQ9ATEST 9A3SMS 9A3SMS",
        "CQ9A3J 9A3J TEST",
        "CQ 9A 9A3SMS 9A3SMS",
        "CQ TEST 9A1A 9A1A",
        "CQ TEST CQ9A CQ9A",
        "CQ 9A/DL1ABC 9A/DL1ABC",
        "CQ9A3J CQ9A3J TEST",
        "CQCQ9A3J CQCQ9A3J TEST",
        "CQ 9ACQ 9A",
        "CQ 9ATEST 9ATEST",
        "CQ OM OM3CW OM3CW",
        "CQ SP SP9ABC SP9ABC",
        "CQ UA UA3ABC UA3ABC",
        "CQ YO YO3ABC YO3ABC",
        "CQ HA HA8ABC HA8ABC",
        "CQ LZ LZ1ABC LZ1ABC",
        "CQ PA PA3ABC PA3ABC",
        "CQ TEST CQ7WWA CQ7WWA",
        "CQ7WWA TEST",
        "TU CQ7A TEST",
        "CQ OK/DL1ABC OK/DL1ABC",
        "CQ PA/G3XYZ PA/G3XYZ",
        "CQ TEST 9A/DL1ABC 9A/DL1ABC",
        "CQ 9A 9A/DL1ABC 9A/DL1ABC",
        "F5CQ F5CQ TEST",
        "CQ F5CQ F5CQ",
        "CQ 9A 3SMS 9A 3SMS",
        "CQ OM 3CW OM 3CW",
        "CQ 9A3J 9A3J TEST",
        "CQ9A3J 9A3J TEST",
        "CQ9A3J 9A3J",
        "CQ TEST 9A1A 9A1A",
        "CQ 9A 9A1A 9A1A",
        "CQ9A1A 9A1A",
        "CQ OK OK1ABC OK1ABC",
        "CQ 9A CQ 9A 9A3SMS 9A3SMS",
        "CQ 9A DE 9A3SMS 9A3SMS K",
        "CQ CQ9A CQ9A",
        "TU CQ9A TEST",
        "DE CQ9A CQ9A K",
        "TU W5AU TEST K1ABC K1ABC",
    ] {
        for (_, build) in profiles() {
            assert_eq!(
                calls(&replay(build(), scene, 2.0)),
                calls(&replay(build().with_contest_names(false), scene, 2.0)),
                "{scene}"
            );
        }
    }
    for (_, build) in profiles() {
        assert_spots(
            &replay(build(), "CQ9A TEST 9A3SMS 9A3SMS", 2.0),
            "off",
            "CQ9A",
            SpotType::Cq,
        );
    }
}
#[test]
fn man712_key_leaves_contest_and_portable_scenes_unchanged() {
    for scene in [
        "TU ES 73 DE K5XX",
        "TU ES73DE K5XX",
        "TU K5XX CQ",
        "TU K5XXCQ",
        "K5XX W1ABC W1ABC",
        "TU K5XX CQ W1ABC",
        "CQ DE W5AU/P W5AU/P K",
        "CQ DE 9H/W5AU 9H/W5AU K",
        "CQ TEST K5XX K5XX W1ABC",
        "CQ TEST W1ABC",
        "K5XX DE W1ABC",
        "CQ DE W5AU W5AU K",
        "CQ NOISE CQ W1ABC K",
        "K5XX CQ",
    ] {
        let gap = if scene == "K5XX CQ" { 6.0 } else { 2.0 };
        assert_eq!(
            calls(&replay(canonical(0), scene, gap)),
            calls(&replay(canonical(0).with_contest_names(true), scene, gap)),
            "{scene}"
        );
    }
}
