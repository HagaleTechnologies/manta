//! MAN-644: common contest and portable sending patterns are spotted as the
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
use manta_spot::{cty, scp, Blocklist, EmissionState, Spot, SpotPolicy, SpotType, Validator};
use std::sync::Arc;

const FS: f64 = 96_000.0;
const FREQ_HZ: f64 = 14_052_000.0;
const WPM: f64 = 25.0;
const COPIES: usize = 8;
/// Sign-off self-ID copies: off, and the measured profile value from
/// docs/DECISIONS/2026-12-16-signoff-self-id-spots.md.
const SIGNOFF_COPIES: [u32; 2] = [0, 3];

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
    replay_into(&mut validator, text, copies, gap_s)
}

/// `replay_with` on a borrowed validator, so a test can read its decision
/// record afterwards (MAN-825).
fn replay_into(validator: &mut Validator, text: &str, copies: usize, gap_s: f64) -> Vec<Spot> {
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

/// `call` is never spotted as a CQ.
fn assert_never_cq(spots: &[Spot], scene: &str, call: &str) {
    assert!(
        spots
            .iter()
            .all(|s| !(s.callsign == call && s.spot_type == SpotType::Cq)),
        "{scene}: {call} was spotted as CQ: {:?}",
        calls(spots)
    );
}

/// AC1: a sign-off, spaced or run together, never becomes a call, and the
/// call after its `DE` spots as a DE (RBN's `DX`) spot.
#[test]
fn row1_signoff_spots_k5xx_as_de() {
    for text in [
        "TU ES 73 DE K5XX",
        "TU ES73DE K5XX",
        "TU ES 73DE K5XX",
        "TUES73DE K5XX",
    ] {
        for gap in [2.0, 6.0] {
            for signoff in SIGNOFF_COPIES {
                let scene = format!("{text} / {gap} s / sign-off {signoff}");
                let spots = replay(canonical(signoff), text, gap);
                assert_spots(&spots, &scene, "K5XX", SpotType::De);
                assert_absent(&spots, &scene, &["ES73DE", "73DE"]);
            }
        }
    }
}

/// AC2: `TU <call> CQ` is that call's CQ, and a `CQ` keyed onto the call
/// never spots as part of it.
#[test]
fn row2_tu_call_cq_spots_k5xx_as_cq() {
    for text in ["TU K5XX CQ", "TU K5XXCQ", "TU K5XX K5XX CQ"] {
        for gap in [2.0, 6.0] {
            for signoff in SIGNOFF_COPIES {
                let scene = format!("{text} / {gap} s / sign-off {signoff}");
                let spots = replay(canonical(signoff), text, gap);
                assert_spots(&spots, &scene, "K5XX", SpotType::Cq);
                assert_absent(&spots, &scene, &["K5XXCQ"]);
            }
        }
    }
}

/// AC3: a pile-up caller answering the runner spots as a DE spot, never as
/// a CQ, and the runner it names is not spotted from the caller's turn; a
/// caller after the runner's `TU <call> CQ` never takes that CQ.
#[test]
fn row3_pile_up_caller_spots_w1abc_as_de() {
    for text in ["K5XX W1ABC", "K5XX W1ABC W1ABC"] {
        for signoff in SIGNOFF_COPIES {
            let scene = format!("{text} / 6 s / sign-off {signoff}");
            let spots = replay(canonical(signoff), text, 6.0);
            assert_spots(&spots, &scene, "W1ABC", SpotType::De);
            assert_never_cq(&spots, &scene, "W1ABC");
            assert_absent(&spots, &scene, &["K5XX"]);
        }
    }
    let text = "TU K5XX CQ W1ABC";
    for gap in [2.0, 6.0] {
        for signoff in SIGNOFF_COPIES {
            let scene = format!("{text} / {gap} s / sign-off {signoff}");
            let spots = replay(canonical(signoff), text, gap);
            assert_spots(&spots, &scene, "K5XX", SpotType::Cq);
            assert_never_cq(&spots, &scene, "W1ABC");
        }
    }
}

/// AC4: a portable suffix stays on the call, sent whole or split at the
/// stroke, under canonical and default.
#[test]
fn row4_portable_suffix_spots_w5au_p() {
    for text in [
        "CQ DE W5AU/P W5AU/P K",
        "CQ DE W5AU /P W5AU /P K",
        "CQ DE W5AU/ P W5AU/ P K",
    ] {
        for (profile, validator) in [("canonical", canonical(0)), ("default", default_profile())] {
            let scene = format!("{text} / {profile}");
            let spots = replay(validator, text, 2.0);
            assert_spots(&spots, &scene, "W5AU/P", SpotType::Cq);
            assert_absent(&spots, &scene, &["W5AU"]);
        }
    }
}

/// AC5: a DXCC-prefixed call stays whole, sent whole or split at the
/// stroke, under canonical and default, and resolves to the prefix's
/// entity in the bundled `cty.dat`.
#[test]
fn row5_prefixed_call_spots_9h_w5au() {
    for text in [
        "CQ DE 9H/W5AU 9H/W5AU K",
        "CQ DE 9H/ W5AU 9H/ W5AU K",
        "CQ DE 9H /W5AU 9H /W5AU K",
    ] {
        for (profile, validator) in [("canonical", canonical(0)), ("default", default_profile())] {
            let scene = format!("{text} / {profile}");
            let spots = replay(validator, text, 2.0);
            assert_spots(&spots, &scene, "9H/W5AU", SpotType::Cq);
            assert_absent(&spots, &scene, &["W5AU"]);
        }
    }
    let malta = cty::Table::bundled().lookup("9H/W5AU").and_then(|e| e.dxcc);
    assert_eq!(malta, Some(257), "9H/W5AU should resolve to Malta");
}

/// AC6: control scenes keep their pre-MAN-644 spots.
#[test]
fn controls_keep_their_spots() {
    for text in ["CQ TEST K5XX K5XX W1ABC", "CQ K5XX W1ABC"] {
        for gap in [2.0, 6.0] {
            let scene = format!("{text} / {gap} s");
            let spots = replay(canonical(0), text, gap);
            assert_spots(&spots, &scene, "K5XX", SpotType::Cq);
            assert!(
                spots
                    .iter()
                    .all(|s| s.callsign == "K5XX" && s.spot_type == SpotType::Cq),
                "{scene}: only K5XX should spot, as CQ: {:?}",
                calls(&spots)
            );
        }
    }

    let spots = replay(canonical(0), "K5XX CQ", 2.0);
    assert_spots(&spots, "K5XX CQ / 2 s", "K5XX", SpotType::Cq);
    let spots = replay(canonical(0), "K5XX CQ", 6.0);
    assert!(
        spots.is_empty(),
        "K5XX CQ / 6 s should spot nothing: {:?}",
        calls(&spots)
    );

    let spots = replay(canonical(0), "CQ TEST W1ABC", 2.0);
    assert_spots(&spots, "CQ TEST W1ABC", "W1ABC", SpotType::Cq);

    let spots = replay(canonical(0), "K5XX DE W1ABC", 2.0);
    assert_spots(&spots, "K5XX DE W1ABC", "W1ABC", SpotType::De);

    for text in ["W1ABC", "W1ABC W1ABC", "K5XX W1ABC 5NN TX", "TU K5XX W1ABC"] {
        let spots = replay(canonical(0), text, 2.0);
        assert!(
            spots.is_empty(),
            "{text} should spot nothing: {:?}",
            calls(&spots)
        );
    }

    let spots = replay(canonical(0), "CQ DE W5AU W5AU K", 2.0);
    assert_spots(&spots, "CQ DE W5AU W5AU K", "W5AU", SpotType::Cq);

    // A garbled word before a `CQ` is no station closing its turn, so the
    // call after that `CQ` keeps its CQ spot.
    let spots = replay(canonical(0), "CQ NOISE CQ W1ABC K", 6.0);
    assert_spots(&spots, "CQ NOISE CQ W1ABC K", "W1ABC", SpotType::Cq);
}

/// AC6: the operator blocklist still blocks a portable or prefixed call,
/// sent whole or split at the stroke, and blocking it never lets its home
/// call spot instead.
#[test]
fn operator_blocklist_blocks_the_joined_call_and_its_home_call() {
    for (blocked, text) in [
        ("W5AU/P", "CQ DE W5AU/P W5AU/P K"),
        ("W5AU/P", "CQ DE W5AU /P W5AU /P K"),
        ("W5AU/P", "CQ DE W5AU/ P W5AU/ P K"),
        ("9H/W5AU", "CQ DE 9H/W5AU 9H/W5AU K"),
        ("9H/W5AU", "CQ DE 9H/ W5AU 9H/ W5AU K"),
        ("9H/W5AU", "CQ DE 9H /W5AU 9H /W5AU K"),
    ] {
        for (profile, validator) in [("canonical", canonical(0)), ("default", default_profile())] {
            let scene = format!("{text} / {profile} / blocklist {blocked}");
            let spots = replay(
                validator.with_blocklist(Blocklist::parse(blocked)),
                text,
                2.0,
            );
            assert_absent(&spots, &scene, &[blocked, "W5AU"]);
        }
    }
}

/// AC6: each scene replayed twice on fresh validators serializes to
/// identical bytes.
#[test]
fn replays_are_deterministic() {
    for (text, gap) in [
        ("TU ES73DE K5XX", 2.0),
        ("TUES73DE K5XX", 6.0),
        ("TU K5XX CQ", 2.0),
        ("TU K5XXCQ", 6.0),
        ("K5XX W1ABC", 6.0),
        ("TU K5XX CQ W1ABC", 2.0),
        ("CQ DE W5AU /P W5AU /P K", 2.0),
        ("CQ DE 9H/ W5AU 9H/ W5AU K", 2.0),
        ("CQ TEST K5XX K5XX W1ABC", 2.0),
    ] {
        for signoff in SIGNOFF_COPIES {
            let first = replay(canonical(signoff), text, gap);
            let second = replay(canonical(signoff), text, gap);
            assert_eq!(
                serde_json::to_vec(&first).unwrap(),
                serde_json::to_vec(&second).unwrap(),
                "{text} / {gap} s / sign-off {signoff}"
            );
        }
    }
}

/// MAN-825 AC8: `with_contest_splits(false)` (`manta decode --without
/// contest-splits`) keeps MAN-644's fused sign-off run and fused CQ whole.
/// With the measured sign-off self-ID setting (3 copies) each fused word
/// reaches the decision record as one word; without sign-off copies the
/// fused word is no call candidate at all, so the record is empty. Either
/// way `K5XX` is no longer spotted. With the default neither fused word is
/// ever a decision and `K5XX` spots.
#[test]
fn contest_splits_off_keeps_fused_signoffs_and_cq_whole() {
    for (text, fused) in [("TU ES73DE K5XX", "ES73DE"), ("TU K5XXCQ", "K5XXCQ")] {
        for signoff in SIGNOFF_COPIES {
            for contest_splits in [true, false] {
                let scene =
                    format!("{text} / sign-off {signoff} / contest_splits {contest_splits}");
                let mut v = canonical(signoff).with_contest_splits(contest_splits);
                v.record_decisions(true);
                let spots = replay_into(&mut v, text, COPIES, 6.0);
                let decisions = v.take_decisions();
                let hits = decisions.iter().filter(|d| d.call == fused).count();
                if contest_splits {
                    assert_eq!(hits, 0, "{scene}: {decisions:?}");
                    assert!(
                        spots.iter().any(|s| s.callsign == "K5XX"),
                        "{scene}: {:?}",
                        calls(&spots)
                    );
                } else {
                    if signoff > 0 {
                        assert!(hits > 0, "{scene}: {decisions:?}");
                    }
                    assert_absent(&spots, &scene, &["K5XX"]);
                }
            }
        }
    }
}
