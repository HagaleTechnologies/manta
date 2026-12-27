//! MAN-824: special-event calls that sign a call area plus a state, such as
//! `W1AW/4FL`, are spotted as the call actually sent, replayed as validator
//! events.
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
use manta_spot::decision::{Reason, Verdict};
use manta_spot::{cty, scp, EmissionState, Spot, SpotPolicy, SpotType, Validator};
use std::sync::Arc;

const FS: f64 = 96_000.0;
const FREQ_HZ: f64 = 14_052_000.0;
const WPM: f64 = 25.0;
const COPIES: usize = 3;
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

/// AC3 (ticket Scenario 1): `CQ CQ DE W1AW/4FL W1AW/4FL K` three times at
/// 25 WPM, clean copy, yields a `W1AW/4FL` CQ spot at canonical policy,
/// confirmed, within 100 Hz of the track -- under canonical with sign-off
/// copies 0 and 3 and under default, also for `W1AW/4TN` and for the split
/// forms `W1AW/ 4FL` and `W1AW /4FL`. Bare `W1AW` is never spotted.
#[test]
fn scenario1_area_region_call_spots() {
    for (text, call) in [
        ("CQ CQ DE W1AW/4FL W1AW/4FL K", "W1AW/4FL"),
        ("CQ CQ DE W1AW/4TN W1AW/4TN K", "W1AW/4TN"),
        ("CQ CQ DE W1AW/ 4FL W1AW/ 4FL K", "W1AW/4FL"),
        ("CQ CQ DE W1AW /4FL W1AW /4FL K", "W1AW/4FL"),
    ] {
        for (profile, validator) in [
            ("canonical", canonical(0)),
            ("canonical + sign-off", canonical(3)),
            ("default", default_profile()),
        ] {
            let scene = format!("{text} / {profile}");
            let spots = replay(validator, text, 6.0);
            assert_spots(&spots, &scene, call, SpotType::Cq);
            assert_absent(&spots, &scene, &["W1AW"]);
        }
    }
}

/// AC4 (ticket Scenario 2): `CQ DE W1AW/45` replayed once and three times
/// publishes no `W1AW/45` spot; every recorded decision for the busted call
/// is `Withheld` with `Reason::Grammar`.
#[test]
fn scenario2_busted_suffix_does_not_spot() {
    for copies in [1, COPIES] {
        let text = "CQ DE W1AW/45";
        let scene = format!("{text} / {copies} copies");
        let mut validator = canonical(0);
        validator.record_decisions(true);
        let spots = replay_into(&mut validator, text, copies, 6.0);
        assert_absent(&spots, &scene, &["W1AW/45"]);
        let decisions: Vec<_> = validator
            .take_decisions()
            .into_iter()
            .filter(|d| d.call == "W1AW/45")
            .collect();
        assert!(
            !decisions.is_empty(),
            "{scene}: no decision for W1AW/45 was recorded"
        );
        for d in &decisions {
            assert_eq!(d.verdict, Verdict::Withheld, "{scene}: {d:?}");
            assert_eq!(d.reason, Some(Reason::Grammar), "{scene}: {d:?}");
        }
    }
}

/// AC5: on a track that read the full suffix, the call-area-only truncated
/// form loses the variant arbitration; on a track that read `W1AW/4 FL` in
/// every copy, `W1AW/4` still spots as before (a split inside the suffix is
/// not joined; MAN-824 Decision 8).
#[test]
fn mixed_track_prefers_the_full_suffix() {
    let text = "CQ CQ DE W1AW/4FL W1AW/4 K";
    for (profile, validator) in [("canonical", canonical(0)), ("default", default_profile())] {
        let scene = format!("{text} / {profile}");
        let spots = replay(validator, text, 6.0);
        assert_spots(&spots, &scene, "W1AW/4FL", SpotType::Cq);
        assert_absent(&spots, &scene, &["W1AW/4"]);
    }

    let text = "CQ CQ DE W1AW/4 FL W1AW/4 FL K";
    for (profile, validator) in [("canonical", canonical(0)), ("default", default_profile())] {
        let scene = format!("{text} / {profile}");
        let spots = replay(validator, text, 6.0);
        assert_spots(&spots, &scene, "W1AW/4", SpotType::Cq);
        assert_absent(&spots, &scene, &["W1AW/4FL"]);
    }
}

/// AC6: each AC3/AC4 scene replayed twice on fresh validators serializes to
/// identical bytes.
#[test]
fn replays_are_deterministic() {
    for (text, copies) in [
        ("CQ CQ DE W1AW/4FL W1AW/4FL K", COPIES),
        ("CQ CQ DE W1AW/4TN W1AW/4TN K", COPIES),
        ("CQ CQ DE W1AW/ 4FL W1AW/ 4FL K", COPIES),
        ("CQ CQ DE W1AW /4FL W1AW /4FL K", COPIES),
        ("CQ DE W1AW/45", 1),
    ] {
        for signoff in SIGNOFF_COPIES {
            let first = replay_with(canonical(signoff), text, copies, 6.0);
            let second = replay_with(canonical(signoff), text, copies, 6.0);
            assert_eq!(
                serde_json::to_vec(&first).unwrap(),
                serde_json::to_vec(&second).unwrap(),
                "{text} / {copies} copies / sign-off {signoff}"
            );
        }
    }
}
