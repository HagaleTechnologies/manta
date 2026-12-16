//! SPEC-decode-core.md §7.1 V66 (MAN-610): permissive publication and the
//! promotion to canonical. With `Validator::with_permissive(true)`, a
//! plausible call's first clean copy below its pattern tier's repetition
//! requirement publishes at `SpotPolicy::Permissive` (tentative, carrying
//! its decode confidence); the copy that meets the requirement publishes the
//! call once more at `SpotPolicy::Canonical`, inside the 600 s dedupe
//! window; later copies publish nothing. The no-evidence, rival and dedupe
//! checks still withhold. Off (the default), the canonical set is unchanged.

use manta_decode::events::DecoderEvent;
use manta_decode::tree::Glyph;
use manta_spot::{EmissionState, Reason, Spot, SpotPolicy, Validator, Verdict};

const FS: f64 = 96_000.0;
const CTY_FIXTURE: &str = "\
United States:    5:  8: NA:  40.0:  75.0:  5.0:  K:
    K,W,N,AA,AB,AC;
";

fn transmission(
    track_id: u32,
    words: &[&str],
    start_ts: u64,
    confidence: f32,
) -> Vec<DecoderEvent> {
    let mut events = Vec::new();
    let mut ts = start_ts;
    for word in words {
        for c in word.chars() {
            events.push(DecoderEvent::char_decoded(
                track_id,
                ts,
                Glyph::Char(c),
                confidence,
            ));
            ts += 100;
        }
        events.push(DecoderEvent::word_boundary(track_id, ts));
        ts += 100;
    }
    events
}

fn seed_meta(v: &mut Validator, track_id: u32) {
    v.ingest(&DecoderEvent::TrackMeta {
        track_id,
        sample_ts: 0,
        snr_2500_db: 20.0,
        freq_hz: 14_000_000.0,
        last_char_ts: 0,
    });
}

fn permissive_validator() -> Validator {
    let mut v = Validator::new(FS, CTY_FIXTURE, None).with_permissive(true);
    v.record_decisions(true);
    seed_meta(&mut v, 1);
    v
}

fn cq(call: &'static str) -> [&'static str; 6] {
    ["CQ", "CQ", "DE", call, call, "K"]
}

fn ingest(v: &mut Validator, events: &[DecoderEvent]) -> Vec<Spot> {
    events.iter().flat_map(|e| v.ingest(e)).collect()
}

#[test]
fn first_clean_copy_publishes_permissive() {
    let mut v = permissive_validator();
    let spots = ingest(&mut v, &transmission(1, &cq("W1AW"), 0, 0.9));
    assert_eq!(spots.len(), 1, "one clean copy publishes: {spots:?}");
    let spot = &spots[0];
    assert_eq!(spot.callsign, "W1AW");
    assert_eq!(spot.policy_level, SpotPolicy::Permissive);
    assert_eq!(spot.emission_state, EmissionState::Tentative);
    assert!(spot.confidence > 0.0, "carries its decode confidence");
    let decisions = v.take_decisions();
    let spotted = decisions
        .iter()
        .find(|d| d.verdict == Verdict::Spotted && d.call == "W1AW")
        .unwrap_or_else(|| panic!("a Spotted decision for W1AW: {decisions:?}"));
    assert_eq!(spotted.reps, Some(1));
    assert!(
        spotted.required_reps > 1,
        "below its repetition requirement"
    );
    // Serialized for the CLI with its level.
    let json = serde_json::to_string(spot).unwrap();
    assert!(json.contains(r#""policyLevel":"permissive""#), "{json}");
}

#[test]
fn promotion_publishes_canonical_once() {
    let mut v = permissive_validator();
    let first = ingest(&mut v, &transmission(1, &cq("W1AW"), 0, 0.9));
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].policy_level, SpotPolicy::Permissive);
    // The second copy meets the requirement: published again, canonical,
    // although the permissive spot sits inside the dedupe window.
    let second = ingest(&mut v, &transmission(1, &cq("W1AW"), 100_000, 0.9));
    assert_eq!(second.len(), 1, "the promotion publishes: {second:?}");
    assert_eq!(second[0].callsign, "W1AW");
    assert_eq!(second[0].policy_level, SpotPolicy::Canonical);
    assert_eq!(second[0].emission_state, EmissionState::Confirmed);
    // Once per level: a third copy is a dedupe repeat.
    let third = ingest(&mut v, &transmission(1, &cq("W1AW"), 200_000, 0.9));
    assert!(
        third.is_empty(),
        "a third copy publishes nothing: {third:?}"
    );
}

#[test]
fn rival_and_no_evidence_still_withhold_permissive() {
    // No acoustic evidence: nothing publishes, permissive or not.
    let mut v = permissive_validator();
    let spots = ingest(&mut v, &transmission(1, &cq("W1AW"), 0, 0.0));
    assert!(spots.is_empty(), "zero evidence abstains: {spots:?}");
    assert!(v
        .take_decisions()
        .iter()
        .any(|d| d.reason == Some(Reason::NoEvidence)));

    // A better-supported rival on the same track still withholds a
    // single confusable copy.
    let mut v = permissive_validator();
    let mut spots = ingest(&mut v, &transmission(1, &cq("W1AW"), 0, 0.9));
    spots.extend(ingest(&mut v, &transmission(1, &cq("W1AW"), 100_000, 0.9)));
    let decisions_before = v.take_decisions().len();
    assert!(decisions_before > 0);
    let rival = ingest(&mut v, &transmission(1, &cq("W1AX"), 200_000, 0.9));
    assert!(
        rival.iter().all(|s| s.callsign != "W1AX"),
        "a confusable single copy of a better-supported call stays withheld: {rival:?}"
    );
    assert!(v
        .take_decisions()
        .iter()
        .any(|d| d.call == "W1AX" && d.reason == Some(Reason::Variant)));
}

#[test]
fn permissive_off_keeps_the_canonical_set() {
    // The default validator publishes nothing for one non-exempt copy, as
    // before MAN-610, and stamps what it does publish canonical.
    let mut v = Validator::new(FS, CTY_FIXTURE, None);
    seed_meta(&mut v, 1);
    let first = ingest(&mut v, &transmission(1, &cq("W1AW"), 0, 0.9));
    assert!(first.is_empty(), "{first:?}");
    let second = ingest(&mut v, &transmission(1, &cq("W1AW"), 100_000, 0.9));
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].policy_level, SpotPolicy::Canonical);
}
