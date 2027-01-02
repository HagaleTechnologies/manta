//! MAN-618: `[spot] heard_call_copies`. A MASTER.SCP call copied bare
//! (never framed by CQ or DE, so its latched role is `uncertain`) in that
//! many separate copies on one track within 600 s publishes a `heard` spot
//! capped at permissive: local outputs carry it, canonical outputs (telnet,
//! the RBN uplink, PSKReporter, the default JSON stream) never do. Copies
//! are counted as the repetition gate counts messages, with the configured
//! `repetition_count` word gap. Decision record
//! `docs/DECISIONS/2027-01-02-man618-heard-call-spots.md`.

use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_decode::tree::Glyph;
use manta_spot::{
    Decision, EmissionState, Reason, RepetitionCount, Spot, SpotPolicy, SpotType, Validator,
    Verdict,
};

const FS: f64 = 96_000.0;
const CTY_FIXTURE: &str = "\
United States:    5:  8: NA:  40.0:  75.0:  5.0:  K:
    K,W,N,AA,AB,AC;
";
/// The operator's MASTER.SCP: W3VD (the ticket's caller), K4XYZ (the
/// station it answers) and W3VE (one edit from W3VD). W3VX is not on it.
const SCP: &str = "W3VD\nK4XYZ\nW3VE\n";
/// Where W3VD is heard.
const FREQ: f64 = 14_004_990.0;
/// One second in samples.
const SEC: u64 = 96_000;
/// A word's characters are 100 samples apart, so a copy of `W3VD`
/// started at `t` completes at `t + 400`.
const W3VD_LEN: u64 = 400;

const BARE: &[&str] = &["W3VD"];
const DOUBLED: &[&str] = &["W3VD", "W3VD"];
const DE_W3VD: &[&str] = &["DE", "W3VD", "K"];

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

fn transmission_events(track_id: u32, words: &[&str], start_ts: u64) -> (Vec<DecoderEvent>, u64) {
    let mut events = Vec::new();
    let mut ts = start_ts;
    for word in words {
        let (mut w_events, next_ts) = word_events(track_id, word, ts);
        events.append(&mut w_events);
        ts = next_ts;
    }
    (events, ts)
}

fn meta(v: &mut Validator, track_id: u32, freq_hz: f64, ts: u64, last_char_ts: u64) -> Vec<Spot> {
    v.ingest(&DecoderEvent::TrackMeta {
        track_id,
        sample_ts: ts,
        snr_2500_db: 9.0,
        freq_hz,
        last_char_ts,
    })
}

fn spots_from(v: &mut Validator, events: &[DecoderEvent]) -> Vec<Spot> {
    events.iter().flat_map(|e| v.ingest(e)).collect()
}

fn close(v: &mut Validator, track_id: u32) -> Vec<Spot> {
    let mut spots = v.ingest(&DecoderEvent::SpeedUpdate {
        track_id,
        wpm: 22.0,
    });
    spots.extend(v.ingest(&DecoderEvent::TrackClosed {
        track_id,
        closure: ClosureKind::SignalEnded,
    }));
    spots
}

/// One transmission of `words` starting `start_s` seconds in, then a
/// `TrackMeta` 6 s after its last character: that silence ends the turn,
/// so the transmission's words settle (and are decided) as it completes.
/// The spots published while it does.
fn send(v: &mut Validator, track_id: u32, freq_hz: f64, start_s: u64, words: &[&str]) -> Vec<Spot> {
    let (events, end) = transmission_events(track_id, words, start_s * SEC);
    let mut spots = spots_from(v, &events);
    spots.extend(meta(v, track_id, freq_hz, end + 6 * SEC, end));
    spots
}

/// Each `(start_s, words)` transmission on a new track at `freq_hz`, then
/// the track's close.
fn on_track(v: &mut Validator, track_id: u32, freq_hz: f64, turns: &[(u64, &[&str])]) -> Vec<Spot> {
    meta(v, track_id, freq_hz, turns[0].0 * SEC, turns[0].0 * SEC);
    let mut spots = Vec::new();
    for &(start_s, words) in turns {
        spots.extend(send(v, track_id, freq_hz, start_s, words));
    }
    spots.extend(close(v, track_id));
    spots
}

/// `words` sent `n` times, `spacing_s` seconds apart, from 0.
fn repeated<'a>(n: u64, spacing_s: u64, words: &'a [&'a str]) -> Vec<(u64, &'a [&'a str])> {
    (0..n).map(|i| (i * spacing_s, words)).collect()
}

fn build(heard: u32, count: RepetitionCount) -> Validator {
    let mut v = Validator::new(FS, CTY_FIXTURE, Some(SCP))
        .with_heard_call_copies(heard)
        .with_repetition_count(count);
    v.record_decisions(true);
    v
}

fn heard_spots<'a>(spots: &'a [Spot], call: &str) -> Vec<&'a Spot> {
    spots
        .iter()
        .filter(|s| s.callsign == call && s.spot_type == SpotType::Heard)
        .collect()
}

fn any_heard(spots: &[Spot]) -> Vec<&Spot> {
    spots
        .iter()
        .filter(|s| s.spot_type == SpotType::Heard)
        .collect()
}

fn heard_decisions<'a>(decisions: &'a [Decision], call: &str) -> Vec<&'a Decision> {
    decisions
        .iter()
        .filter(|d| d.call == call && d.reason == Some(Reason::Heard))
        .collect()
}

fn non_heard(spots: &[Spot]) -> Vec<Spot> {
    spots
        .iter()
        .filter(|s| s.spot_type != SpotType::Heard)
        .cloned()
        .collect()
}

/// Exactly one heard W3VD spot, permissive and confirmed, completing at
/// `at_s` seconds; no other W3VD spot.
fn assert_one_heard_at(spots: &[Spot], at_s: u64) {
    let mine: Vec<_> = spots.iter().filter(|s| s.callsign == "W3VD").collect();
    assert_eq!(mine.len(), 1, "one W3VD spot expected, got {spots:?}");
    let spot = mine[0];
    assert_eq!(spot.spot_type, SpotType::Heard, "{spot:?}");
    assert_eq!(spot.policy_level, SpotPolicy::Permissive, "{spot:?}");
    assert_eq!(spot.emission_state, EmissionState::Confirmed, "{spot:?}");
    assert_eq!(spot.sample_ts, at_s * SEC + W3VD_LEN, "{spot:?}");
    assert!((spot.freq_hz - FREQ).abs() < 10.0, "{spot:?}");
}

fn assert_nothing_heard(spots: &[Spot], decisions: &[Decision]) {
    assert!(any_heard(spots).is_empty(), "no heard spot: {spots:?}");
    assert!(
        decisions.iter().all(|d| d.reason != Some(Reason::Heard)),
        "no heard decision: {decisions:?}"
    );
}

// AC1: the ticket's scenario.
#[test]
fn man618_four_bare_copies_spot_heard_at_the_fourth() {
    let mut v = build(4, RepetitionCount::EveryCopy);
    meta(&mut v, 1, FREQ, 0, 0);
    for (i, start_s) in [0, 120, 240].into_iter().enumerate() {
        let spots = send(&mut v, 1, FREQ, start_s, BARE);
        assert!(
            spots.is_empty(),
            "copy {} publishes nothing: {spots:?}",
            i + 1
        );
    }
    let fourth = send(&mut v, 1, FREQ, 360, BARE);
    assert_one_heard_at(&fourth, 360);
    let json = serde_json::to_value(&fourth[0]).unwrap();
    assert_eq!(json["dxCall"], "W3VD");
    assert_eq!(json["spotType"], "heard");
    assert_eq!(json["policyLevel"], "permissive");
    let after = close(&mut v, 1);
    assert!(after.is_empty(), "nothing more at the close: {after:?}");
}

// AC3: boundaries.
#[test]
fn man618_three_copies_do_not_spot() {
    let mut v = build(4, RepetitionCount::EveryCopy);
    let spots = on_track(&mut v, 1, FREQ, &repeated(3, 120, BARE));
    assert!(spots.is_empty(), "got {spots:?}");
    assert_nothing_heard(&spots, &v.take_decisions());
}

#[test]
fn man618_window_is_600_s_inclusive() {
    // The first and fourth copies complete exactly 600 s apart: counted
    // together.
    let mut v = build(4, RepetitionCount::Strict);
    let spots = on_track(&mut v, 1, FREQ, &repeated(4, 200, BARE));
    assert_one_heard_at(&spots, 600);

    // 603 s apart: the first copy has left the window by the fourth, which
    // then has three.
    let mut v = build(4, RepetitionCount::Strict);
    let spots = on_track(&mut v, 1, FREQ, &repeated(4, 201, BARE));
    assert!(spots.is_empty(), "got {spots:?}");
    assert_nothing_heard(&spots, &v.take_decisions());
}

#[test]
fn man618_unlisted_call_does_not_spot() {
    let mut v = build(4, RepetitionCount::EveryCopy);
    let spots = on_track(&mut v, 1, FREQ, &repeated(4, 120, &["W3VX"]));
    assert!(spots.is_empty(), "W3VX is not on MASTER.SCP: {spots:?}");
    assert_nothing_heard(&spots, &v.take_decisions());
}

#[test]
fn man618_copies_on_two_tracks_do_not_combine() {
    let mut v = build(4, RepetitionCount::EveryCopy);
    let mut spots = on_track(&mut v, 1, FREQ, &[(0, BARE), (120, BARE)]);
    spots.extend(on_track(&mut v, 2, FREQ, &[(240, BARE), (360, BARE)]));
    assert!(spots.is_empty(), "got {spots:?}");
    assert_nothing_heard(&spots, &v.take_decisions());
}

#[test]
fn man618_framed_roles_never_count() {
    // Addressee: K4XYZ answers W3VD four times; K4XYZ still spots
    // canonically, W3VD is never heard.
    let mut v = build(3, RepetitionCount::EveryCopy);
    let spots = on_track(
        &mut v,
        1,
        FREQ,
        &repeated(4, 30, &["W3VD", "DE", "K4XYZ", "K"]),
    );
    assert_nothing_heard(&spots, &v.take_decisions());
    assert!(
        spots.iter().all(|s| s.callsign != "W3VD"),
        "addressee W3VD never spots: {spots:?}"
    );
    assert!(
        spots.iter().any(|s| s.callsign == "K4XYZ"
            && s.spot_type == SpotType::De
            && s.policy_level == SpotPolicy::Canonical),
        "K4XYZ still spots canonically: {spots:?}"
    );

    // Relayed mention and the `TU <call>` sign-off self-ID.
    for words in [&["DE", "K4XYZ", "OP", "W3VD", "K"][..], &["TU", "W3VD"][..]] {
        let mut v = build(3, RepetitionCount::EveryCopy);
        let spots = on_track(&mut v, 1, FREQ, &repeated(4, 30, words));
        assert_nothing_heard(&spots, &v.take_decisions());
        assert!(
            spots.iter().all(|s| s.callsign != "W3VD"),
            "{words:?}: W3VD never spots: {spots:?}"
        );
    }
}

#[test]
fn man618_off_by_default() {
    type Scene = fn(&mut Validator) -> Vec<Spot>;
    let scenes: [Scene; 3] = [
        |v| on_track(v, 1, FREQ, &repeated(4, 120, BARE)),
        |v| on_track(v, 1, FREQ, &repeated(3, 60, DOUBLED)),
        |v| {
            let mut turns = repeated(4, 30, BARE);
            turns.extend([(120, DE_W3VD), (150, DE_W3VD)]);
            on_track(v, 1, FREQ, &turns)
        },
    ];
    for (i, scene) in scenes.into_iter().enumerate() {
        let mut default = Validator::new(FS, CTY_FIXTURE, Some(SCP))
            .with_repetition_count(RepetitionCount::EveryCopy);
        default.record_decisions(true);
        let default_spots = scene(&mut default);
        let default_decisions = default.take_decisions();
        assert_nothing_heard(&default_spots, &default_decisions);

        let mut zero = build(0, RepetitionCount::EveryCopy);
        let zero_spots = scene(&mut zero);
        assert_eq!(default_spots, zero_spots, "scene {i}");
        assert_eq!(default_decisions, zero.take_decisions(), "scene {i}");
    }
}

#[test]
fn man618_allowlisted_call_stays_unknown() {
    let mut v = build(4, RepetitionCount::EveryCopy);
    v.allowlist("W3VD");
    let spots = on_track(&mut v, 1, FREQ, &repeated(4, 120, BARE));
    assert_nothing_heard(&spots, &v.take_decisions());
    let mine: Vec<_> = spots.iter().filter(|s| s.callsign == "W3VD").collect();
    assert!(!mine.is_empty(), "the allowlisted call spots: {spots:?}");
    assert!(
        mine.iter().all(|s| s.spot_type == SpotType::Unknown),
        "as unknown, not heard: {spots:?}"
    );
}

// AC4: counting follows `repetition_count`.
#[test]
fn man618_strict_counts_a_doubled_call_once() {
    // `W3VD W3VD`, `W3VD W3VD`, `W3VD` 20 s apart: under `strict` each
    // doubled call is one message and the gaps are under 60 s, so the count
    // is 2, below even the lowest threshold.
    let mut v = build(3, RepetitionCount::Strict);
    let spots = on_track(&mut v, 1, FREQ, &[(0, DOUBLED), (20, DOUBLED), (40, BARE)]);
    assert!(spots.is_empty(), "got {spots:?}");
    assert_nothing_heard(&spots, &v.take_decisions());
}

#[test]
fn man618_every_copy_counts_each_word() {
    // The same words 60 s apart under `every_copy`: each word is a copy,
    // so the fourth word (the second transmission's second) spots; the
    // fifth is a repeat.
    let mut v = build(4, RepetitionCount::EveryCopy);
    let spots = on_track(&mut v, 1, FREQ, &[(0, DOUBLED), (60, DOUBLED), (120, BARE)]);
    let heard = heard_spots(&spots, "W3VD");
    assert_eq!(heard.len(), 1, "got {spots:?}");
    // The second transmission's second word starts 500 samples in.
    assert_eq!(heard[0].sample_ts, 60 * SEC + 500 + W3VD_LEN);
    assert_eq!(heard[0].policy_level, SpotPolicy::Permissive);
    let decisions = v.take_decisions();
    let held = heard_decisions(&decisions, "W3VD");
    assert_eq!(held.len(), 1, "{decisions:?}");
    assert_eq!(held[0].reps, Some(4));
}

// AC5: turning the key on changes no non-heard spot.
#[test]
fn man618_enabling_changes_no_canonical_spot() {
    // Four bare copies 30 s apart, then two `DE W3VD K`.
    let mut turns = repeated(4, 30, BARE);
    turns.extend([(120, DE_W3VD), (150, DE_W3VD)]);

    // `strict`: the bare copies count 2, so nothing is heard; the
    // canonical DE spot is the same with the key on and off.
    let mut off = build(0, RepetitionCount::Strict);
    let off_spots = on_track(&mut off, 1, FREQ, &turns);
    let mut on = build(4, RepetitionCount::Strict);
    let on_spots = on_track(&mut on, 1, FREQ, &turns);
    assert_eq!(on_spots, off_spots);
    assert!(any_heard(&on_spots).is_empty(), "{on_spots:?}");
    let canonical: Vec<_> = off_spots
        .iter()
        .filter(|s| {
            s.callsign == "W3VD"
                && s.spot_type == SpotType::De
                && s.policy_level == SpotPolicy::Canonical
        })
        .collect();
    assert_eq!(canonical.len(), 1, "{off_spots:?}");

    // `every_copy`: the key adds one heard spot at the fourth bare copy,
    // before the canonical DE spot, which publishes exactly as with the key
    // off.
    let mut off = build(0, RepetitionCount::EveryCopy);
    let off_spots = on_track(&mut off, 1, FREQ, &turns);
    let mut on = Validator::new(FS, CTY_FIXTURE, Some(SCP))
        .with_repetition_count(RepetitionCount::EveryCopy)
        .with_heard_call_copies(4);
    on.record_decisions(true);
    let on_spots = on_track(&mut on, 1, FREQ, &turns);
    assert!(any_heard(&off_spots).is_empty(), "{off_spots:?}");
    assert_eq!(non_heard(&on_spots), off_spots);
    let heard = heard_spots(&on_spots, "W3VD");
    assert_eq!(heard.len(), 1, "{on_spots:?}");
    assert_eq!(heard[0].sample_ts, 90 * SEC + W3VD_LEN);
    assert_eq!(heard[0].policy_level, SpotPolicy::Permissive);
    let de: Vec<_> = on_spots
        .iter()
        .filter(|s| s.callsign == "W3VD" && s.spot_type == SpotType::De)
        .collect();
    assert_eq!(de.len(), 1, "{on_spots:?}");
    assert_eq!(de[0].policy_level, SpotPolicy::Canonical);
    assert!(heard[0].sample_ts < de[0].sample_ts);
}

#[test]
fn man618_canonical_spot_in_window_withholds_heard() {
    // Two `DE W3VD K` spot W3VD canonically; four bare copies after it are
    // withheld as `dedupe` at the fourth.
    let mut turns: Vec<(u64, &[&str])> = vec![(0, DE_W3VD), (30, DE_W3VD)];
    turns.extend((0..4).map(|i| (60 + 30 * i, BARE)));
    let mut v = build(4, RepetitionCount::EveryCopy);
    let spots = on_track(&mut v, 1, FREQ, &turns);
    let decisions = v.take_decisions();
    assert!(any_heard(&spots).is_empty(), "{spots:?}");
    let mine: Vec<_> = spots.iter().filter(|s| s.callsign == "W3VD").collect();
    assert_eq!(mine.len(), 1, "{spots:?}");
    assert_eq!(mine[0].spot_type, SpotType::De);
    assert_eq!(mine[0].policy_level, SpotPolicy::Canonical);
    assert!(
        decisions.iter().any(|d| d.call == "W3VD"
            && d.spot_type == SpotType::Heard
            && d.verdict == Verdict::Withheld
            && d.reason == Some(Reason::Dedupe)),
        "the heard copy is withheld as dedupe: {decisions:?}"
    );
    assert!(
        heard_decisions(&decisions, "W3VD").is_empty(),
        "{decisions:?}"
    );
}

#[test]
fn man618_fifth_copy_is_dedupe() {
    let mut v = build(4, RepetitionCount::EveryCopy);
    let spots = on_track(&mut v, 1, FREQ, &repeated(5, 120, BARE));
    assert_one_heard_at(&spots, 360);
    let decisions = v.take_decisions();
    assert_eq!(
        heard_decisions(&decisions, "W3VD").len(),
        1,
        "{decisions:?}"
    );
    let fifth: Vec<_> = decisions
        .iter()
        .filter(|d| d.call == "W3VD" && d.spot_type == SpotType::Heard && d.sample_ts >= 480 * SEC)
        .collect();
    assert_eq!(fifth.len(), 1, "{decisions:?}");
    assert_eq!(fifth[0].verdict, Verdict::Withheld);
    assert_eq!(fifth[0].reason, Some(Reason::Dedupe));
}

// AC6: the decision record, and no bust ledger entry.
#[test]
fn man618_decision_is_withheld_heard_with_reps() {
    for copies in [3u32, 4] {
        let mut v = build(copies, RepetitionCount::EveryCopy);
        let spots = on_track(&mut v, 1, FREQ, &repeated(u64::from(copies), 120, BARE));
        assert_one_heard_at(&spots, 120 * (u64::from(copies) - 1));
        let decisions = v.take_decisions();
        let held = heard_decisions(&decisions, "W3VD");
        assert_eq!(held.len(), 1, "{decisions:?}");
        let d = held[0];
        assert_eq!(d.verdict, Verdict::Withheld);
        assert_eq!(d.spot_type, SpotType::Heard);
        assert_eq!(d.reps, Some(copies));
        assert_eq!(d.required_reps, copies);
        assert_eq!(d.track_id, 1);
        assert_eq!(d.sample_ts, spots[0].sample_ts);
        assert!(
            decisions
                .iter()
                .all(|d| d.call != "W3VD" || d.verdict != Verdict::Spotted),
            "a heard spot is never a `spotted` decision: {decisions:?}"
        );
    }
}

#[test]
fn man618_heard_spot_never_busts_a_rival() {
    // W3VE, one edit from W3VD, calls CQ twice 20 Hz away just after W3VD
    // was spotted on track 1.
    let rival = |v: &mut Validator| {
        on_track(
            v,
            2,
            FREQ + 20.0,
            &[
                (120, &["CQ", "CQ", "DE", "W3VE", "W3VE", "K"][..]),
                (150, &["CQ", "CQ", "DE", "W3VE", "W3VE", "K"][..]),
            ],
        )
    };
    let bust_validator = || {
        let mut v = build(4, RepetitionCount::EveryCopy).with_bust_suppression(true);
        v.record_decisions(true);
        v
    };

    // Control: a canonical W3VD spot busts W3VE.
    let mut v = bust_validator();
    let mut spots = on_track(&mut v, 1, FREQ, &[(60, DE_W3VD), (90, DE_W3VD)]);
    spots.extend(rival(&mut v));
    let decisions = v.take_decisions();
    assert!(
        spots.iter().all(|s| s.callsign != "W3VE"),
        "control: W3VE is a bust of the canonical W3VD: {spots:?}"
    );
    assert!(
        decisions
            .iter()
            .any(|d| d.call == "W3VE" && d.reason == Some(Reason::Bust)),
        "{decisions:?}"
    );

    // A heard W3VD does not: it never enters the bust ledger.
    let mut v = bust_validator();
    let mut spots = on_track(&mut v, 1, FREQ, &repeated(4, 30, BARE));
    assert_eq!(heard_spots(&spots, "W3VD").len(), 1, "{spots:?}");
    spots.extend(rival(&mut v));
    let decisions = v.take_decisions();
    assert!(
        decisions
            .iter()
            .all(|d| d.call != "W3VE" || d.reason != Some(Reason::Bust)),
        "{decisions:?}"
    );
    assert!(
        spots.iter().any(|s| s.callsign == "W3VE"
            && s.spot_type == SpotType::Cq
            && s.policy_level == SpotPolicy::Canonical),
        "W3VE spots canonically: {spots:?}"
    );
}
