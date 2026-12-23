//! MAN-673: `[spot] misread_hold`. An unknown call one edit from a call
//! active within 100 Hz in the last hour, copied fewer than three times
//! with its differing character below 0.80 confidence, is a probable
//! misread: it is admitted at permissive (kept off canonical outputs) and
//! decided as withheld for `misread` with the active call as its rival.
//! A call heard three times, or whose differing character was copied
//! clearly, is never held. Decision record
//! `docs/DECISIONS/2026-12-22-man673-probable-misreads.md`.

use std::sync::Arc;

use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_decode::tree::Glyph;
use manta_spot::{
    ActiveCalls, Decision, Reason, RepetitionCount, Spot, SpotPolicy, SpotType, Validator, Verdict,
};

const FS: f64 = 96_000.0;
const CTY_FIXTURE: &str = "\
United States:    5:  8: NA:  40.0:  75.0:  5.0:  K:
    K,W,N,AA,AB,AC;
";
/// The operator's MASTER.SCP: K9JB, K9JBA and W5ZZ. K9JBX, K9JD and
/// W5ZZZ are not on it.
const SCP: &str = "K9JB\nK9JBA\nW5ZZ\n";
/// Where K9JB calls.
const FREQ: f64 = 14_025_000.0;
/// Where the misread is copied: 12 Hz from K9JB.
const NEAR: f64 = 14_025_012.0;
/// Where W5ZZ and W5ZZZ call.
const W_FREQ: f64 = 7_026_400.0;
/// One second in samples.
const SEC: u64 = 96_000;
const CLEAN: f32 = 0.95;
const LOW: f32 = 0.40;

/// A per-character confidence: `(word, char index) -> confidence`.
type Conf<'a> = &'a dyn Fn(&str, usize) -> f32;

fn flat(c: f32) -> impl Fn(&str, usize) -> f32 {
    move |_, _| c
}

fn word_events(track_id: u32, text: &str, start_ts: u64, conf: Conf) -> (Vec<DecoderEvent>, u64) {
    let mut events = Vec::new();
    let mut ts = start_ts;
    for (i, c) in text.chars().enumerate() {
        events.push(DecoderEvent::char_decoded(
            track_id,
            ts,
            Glyph::Char(c),
            conf(text, i),
        ));
        ts += 100;
    }
    events.push(DecoderEvent::word_boundary(track_id, ts));
    ts += 100;
    (events, ts)
}

fn transmission_events(
    track_id: u32,
    words: &[&str],
    start_ts: u64,
    conf: Conf,
) -> (Vec<DecoderEvent>, u64) {
    let mut events = Vec::new();
    let mut ts = start_ts;
    for word in words {
        let (mut w_events, next_ts) = word_events(track_id, word, ts, conf);
        events.append(&mut w_events);
        ts = next_ts;
    }
    (events, ts)
}

fn seed_meta(v: &mut Validator, track_id: u32, freq_hz: f64, ts: u64) {
    v.ingest(&DecoderEvent::TrackMeta {
        track_id,
        sample_ts: ts,
        snr_2500_db: 9.0,
        freq_hz,
        last_char_ts: ts,
    });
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

fn cq(call: &str) -> [&str; 6] {
    ["CQ", "CQ", "DE", call, call, "K"]
}

/// Transmissions of `words` on a new track, starting at each of `starts`,
/// then the track's close.
fn transmissions_on_new_track(
    v: &mut Validator,
    track_id: u32,
    freq_hz: f64,
    starts: &[u64],
    words: &[&str],
    conf: Conf,
) -> Vec<Spot> {
    seed_meta(v, track_id, freq_hz, starts[0]);
    let mut spots = Vec::new();
    for &start in starts {
        let (events, _) = transmission_events(track_id, words, start, conf);
        spots.extend(spots_from(v, &events));
    }
    spots.extend(close(v, track_id));
    spots
}

/// Two clean CQs of `call` 3 s apart on a new track, starting at `start`.
fn spotted_cleanly(
    v: &mut Validator,
    track_id: u32,
    freq_hz: f64,
    call: &str,
    start: u64,
) -> Vec<Spot> {
    transmissions_on_new_track(
        v,
        track_id,
        freq_hz,
        &[start, start + 3 * SEC],
        &cq(call),
        &flat(CLEAN),
    )
}

/// Two CQs of `call` 30 s apart on a new track at `freq_hz`.
fn two_cqs(
    v: &mut Validator,
    track_id: u32,
    freq_hz: f64,
    call: &str,
    start: u64,
    conf: Conf,
) -> Vec<Spot> {
    transmissions_on_new_track(
        v,
        track_id,
        freq_hz,
        &[start, start + 30 * SEC],
        &cq(call),
        conf,
    )
}

/// Three CQs of `call` 40 s apart (within 5 minutes) on one track.
fn three_cqs(
    v: &mut Validator,
    track_id: u32,
    freq_hz: f64,
    call: &str,
    start: u64,
    conf: Conf,
) -> Vec<Spot> {
    transmissions_on_new_track(
        v,
        track_id,
        freq_hz,
        &[start, start + 40 * SEC, start + 80 * SEC],
        &cq(call),
        conf,
    )
}

fn build(misread: bool, count: RepetitionCount, active: Option<&str>) -> Validator {
    let mut v = Validator::new(FS, CTY_FIXTURE, Some(SCP))
        .with_repetition_count(count)
        .with_misread_hold(misread)
        .with_active_calls(active.map(|text| Arc::new(ActiveCalls::parse(text))));
    v.record_decisions(true);
    v
}

fn on() -> Validator {
    build(true, RepetitionCount::Strict, None)
}

fn off() -> Validator {
    build(false, RepetitionCount::Strict, None)
}

fn spots_of<'a>(spots: &'a [Spot], call: &str) -> Vec<&'a Spot> {
    spots.iter().filter(|s| s.callsign == call).collect()
}

fn at_level(spots: &[Spot], call: &str, level: SpotPolicy) -> usize {
    spots_of(spots, call)
        .iter()
        .filter(|s| s.policy_level == level)
        .count()
}

fn misreads<'a>(decisions: &'a [Decision], call: &str) -> Vec<&'a Decision> {
    decisions
        .iter()
        .filter(|d| d.call == call && d.reason == Some(Reason::Misread))
        .collect()
}

/// K9JB spotted canonically at `FREQ`, from `start`.
fn k9jb_spotted(v: &mut Validator, start: u64) -> Vec<Spot> {
    let spots = spotted_cleanly(v, 1, FREQ, "K9JB", start);
    assert_eq!(
        at_level(&spots, "K9JB", SpotPolicy::Canonical),
        1,
        "K9JB must spot canonically once: {spots:?}"
    );
    spots
}

/// One held misread of `call`: no canonical spot, one permissive spot, one
/// withheld `misread` decision naming `rival`.
fn assert_held(spots: &[Spot], decisions: &[Decision], call: &str, rival: &str) {
    assert_eq!(
        at_level(spots, call, SpotPolicy::Canonical),
        0,
        "no canonical {call}: {spots:?}"
    );
    let mine = spots_of(spots, call);
    assert_eq!(mine.len(), 1, "one {call} spot: {spots:?}");
    assert_eq!(mine[0].policy_level, SpotPolicy::Permissive);
    let held = misreads(decisions, call);
    assert_eq!(
        held.len(),
        1,
        "one misread decision about {call}: {decisions:?}"
    );
    assert_eq!(held[0].verdict, Verdict::Withheld);
    assert_eq!(held[0].reason, Some(Reason::Misread));
    assert_eq!(held[0].rival.as_ref().map(|r| r.call.as_str()), Some(rival));
}

/// `call` spotted canonically, never held.
fn assert_not_held(spots: &[Spot], decisions: &[Decision], call: &str) {
    assert!(
        at_level(spots, call, SpotPolicy::Canonical) >= 1,
        "a canonical {call}: {spots:?}"
    );
    assert_eq!(
        at_level(spots, call, SpotPolicy::Permissive),
        0,
        "no permissive {call}: {spots:?}"
    );
    assert!(
        misreads(decisions, call).is_empty(),
        "no misread decision about {call}: {decisions:?}"
    );
}

// --- Scenes, shared with `man673_without_the_key_nothing_changes`. ---

fn scene_one_transmission(v: &mut Validator) -> Vec<Spot> {
    let mut spots = k9jb_spotted(v, 0);
    spots.extend(transmissions_on_new_track(
        v,
        2,
        NEAR,
        &[900 * SEC],
        &cq("K9JBX"),
        &flat(LOW),
    ));
    spots
}

fn scene_two_transmissions(v: &mut Validator, after_s: u64) -> Vec<Spot> {
    let mut spots = k9jb_spotted(v, 0);
    spots.extend(two_cqs(v, 2, NEAR, "K9JBX", after_s * SEC, &flat(LOW)));
    spots
}

fn scene_active_only(v: &mut Validator, at_s: u64) -> Vec<Spot> {
    two_cqs(v, 2, NEAR, "K9JBX", at_s * SEC, &flat(LOW))
}

fn scene_single_copy(v: &mut Validator) -> Vec<Spot> {
    let mut spots = k9jb_spotted(v, 0);
    spots.extend(transmissions_on_new_track(
        v,
        2,
        NEAR,
        &[60 * SEC],
        &cq("K9JBX"),
        &flat(LOW),
    ));
    spots
}

fn scene_w5zzz(v: &mut Validator, with_rival: bool, conf: f32) -> Vec<Spot> {
    let mut spots = Vec::new();
    let start = if with_rival {
        spots.extend(spotted_cleanly(v, 4, W_FREQ, "W5ZZ", 0));
        assert_eq!(
            at_level(&spots, "W5ZZ", SpotPolicy::Canonical),
            1,
            "{spots:?}"
        );
        // W5ZZ spots at its second CQ, about 3 s in; W5ZZZ calls 20 s later.
        23 * SEC
    } else {
        0
    };
    spots.extend(three_cqs(v, 5, W_FREQ, "W5ZZZ", start, &flat(conf)));
    spots
}

fn scene_permissive_held_rival(v: &mut Validator) -> Vec<Spot> {
    let mut spots = k9jb_spotted(v, 0);
    spots.extend(two_cqs(v, 2, NEAR, "K9JD", 60 * SEC, &flat(LOW)));
    spots.extend(two_cqs(v, 3, NEAR, "K9JDX", 150 * SEC, &flat(LOW)));
    spots
}

fn scene_permissive_w1aw(v: &mut Validator) -> Vec<Spot> {
    let mut spots = spotted_cleanly(v, 1, FREQ, "W1AW", 0);
    spots.extend(two_cqs(v, 2, NEAR, "W1AX", 60 * SEC, &flat(LOW)));
    spots
}

fn scene_clear_differing_character(v: &mut Validator) -> Vec<Spot> {
    let x_clear = |word: &str, i: usize| {
        if word == "K9JBX" && i == 4 {
            0.85
        } else {
            LOW
        }
    };
    let mut spots = k9jb_spotted(v, 0);
    spots.extend(two_cqs(v, 2, NEAR, "K9JBX", 60 * SEC, &x_clear));
    spots
}

// --- AC1 ---

#[test]
fn man673_one_low_confidence_transmission_of_a_misread_is_held_from_canonical() {
    let mut v = build(true, RepetitionCount::EveryCopy, None);
    let spots = scene_one_transmission(&mut v);
    let decisions = v.take_decisions();
    assert_held(&spots, &decisions, "K9JBX", "K9JB");

    // Without the key the same events spot K9JBX canonically.
    let mut v = build(false, RepetitionCount::EveryCopy, None);
    let spots = scene_one_transmission(&mut v);
    let mine = spots_of(&spots, "K9JBX");
    assert_eq!(mine.len(), 1, "{spots:?}");
    assert_eq!(mine[0].policy_level, SpotPolicy::Canonical);
    assert!(misreads(&v.take_decisions(), "K9JBX").is_empty());
}

#[test]
fn man673_two_low_confidence_transmissions_of_a_misread_are_held() {
    for after_s in [60, 900] {
        let mut v = on();
        let spots = scene_two_transmissions(&mut v, after_s);
        let decisions = v.take_decisions();
        assert_held(&spots, &decisions, "K9JBX", "K9JB");
        let rival = misreads(&decisions, "K9JBX")[0].rival.clone().unwrap();
        // K9JB was heard on another track: no support on K9JBX's track.
        assert_eq!(rival.support.reps, 0, "{after_s} s");

        let mut v = off();
        let spots = scene_two_transmissions(&mut v, after_s);
        assert_eq!(
            at_level(&spots, "K9JBX", SpotPolicy::Canonical),
            1,
            "{after_s} s, key off: {spots:?}"
        );
    }
}

#[test]
fn man673_a_call_in_the_active_calls_snapshot_is_a_rival() {
    // K9JB was never heard by this node; RBN heard it in the hour before.
    let active = Some("# calls RBN reported in the hour before the run\nK9JB 14025.0\n");
    let mut v = build(true, RepetitionCount::Strict, active);
    let spots = scene_active_only(&mut v, 60);
    let decisions = v.take_decisions();
    assert!(spots_of(&spots, "K9JB").is_empty());
    assert_held(&spots, &decisions, "K9JBX", "K9JB");
    let rival = misreads(&decisions, "K9JBX")[0].rival.clone().unwrap();
    assert_eq!(rival.support.reps, 0);
    assert_eq!(rival.support.conf_sum, 0.0);

    // Entries are in effect for the first hour of sample time only.
    let mut v = build(true, RepetitionCount::Strict, active);
    let spots = scene_active_only(&mut v, 3_700);
    assert_not_held(&spots, &v.take_decisions(), "K9JBX");
}

#[test]
fn man673_a_single_copy_below_the_bar_stays_withheld_for_repetition() {
    for key in [true, false] {
        let mut v = build(key, RepetitionCount::Strict, None);
        let spots = scene_single_copy(&mut v);
        let decisions = v.take_decisions();
        assert!(
            spots_of(&spots, "K9JBX").is_empty(),
            "key {key}: no K9JBX spot at any level: {spots:?}"
        );
        assert!(
            decisions
                .iter()
                .any(|d| d.call == "K9JBX" && d.reason == Some(Reason::Repetition)),
            "key {key}: {decisions:?}"
        );
        assert!(misreads(&decisions, "K9JBX").is_empty(), "key {key}");
    }
}

// --- AC2 ---

#[test]
fn man673_a_clean_new_call_heard_three_times_spots_canonical() {
    for with_rival in [false, true] {
        let mut v = on();
        let spots = scene_w5zzz(&mut v, with_rival, CLEAN);
        let decisions = v.take_decisions();
        let mine = spots_of(&spots, "W5ZZZ");
        assert_eq!(mine.len(), 1, "rival {with_rival}: {spots:?}");
        assert_eq!(mine[0].policy_level, SpotPolicy::Canonical);
        assert!(
            misreads(&decisions, "W5ZZZ").is_empty(),
            "rival {with_rival}: {decisions:?}"
        );
    }
}

#[test]
fn man673_a_repeated_call_is_released_at_three_copies() {
    let mut v = on();
    let spots = scene_w5zzz(&mut v, true, LOW);
    let decisions = v.take_decisions();
    let levels: Vec<SpotPolicy> = spots_of(&spots, "W5ZZZ")
        .iter()
        .map(|s| s.policy_level)
        .collect();
    assert_eq!(
        levels,
        vec![SpotPolicy::Permissive, SpotPolicy::Canonical],
        "held at the second copy, promoted once at the third: {spots:?}"
    );
    let held = misreads(&decisions, "W5ZZZ");
    assert_eq!(held.len(), 1, "{decisions:?}");
    assert_eq!(held[0].rival.as_ref().unwrap().call, "W5ZZ");
    assert_eq!(held[0].reps, Some(2));
    let spotted: Vec<_> = decisions
        .iter()
        .filter(|d| d.call == "W5ZZZ" && d.verdict == Verdict::Spotted)
        .collect();
    assert_eq!(spotted.len(), 1, "{decisions:?}");
    assert_eq!(spotted[0].reps, Some(3));
}

// --- AC4 ---

#[test]
fn man673_without_the_key_nothing_changes() {
    type Scene = fn(&mut Validator) -> Vec<Spot>;
    let scenes: [(RepetitionCount, Scene); 12] = [
        (RepetitionCount::EveryCopy, scene_one_transmission),
        (RepetitionCount::Strict, |v| scene_two_transmissions(v, 60)),
        (RepetitionCount::Strict, |v| scene_two_transmissions(v, 900)),
        (RepetitionCount::Strict, |v| scene_active_only(v, 60)),
        (RepetitionCount::Strict, scene_single_copy),
        (RepetitionCount::Strict, |v| scene_w5zzz(v, false, CLEAN)),
        (RepetitionCount::Strict, |v| scene_w5zzz(v, true, CLEAN)),
        (RepetitionCount::Strict, |v| scene_w5zzz(v, true, LOW)),
        (RepetitionCount::Strict, scene_permissive_held_rival),
        (RepetitionCount::Strict, scene_permissive_w1aw),
        (RepetitionCount::Strict, scene_clear_differing_character),
        (RepetitionCount::EveryCopy, |v| {
            scene_two_transmissions(v, 60)
        }),
    ];
    for (i, (count, scene)) in scenes.into_iter().enumerate() {
        // A validator built without the new builder calls.
        let mut bare = Validator::new(FS, CTY_FIXTURE, Some(SCP)).with_repetition_count(count);
        bare.record_decisions(true);
        let bare_spots = scene(&mut bare);
        // The key off, with an active-calls snapshot that is never read.
        let mut unset = build(false, count, Some("K9JB 14025.0\nW5ZZ 7026.4\n"));
        let unset_spots = scene(&mut unset);
        assert_eq!(bare_spots, unset_spots, "scene {i}");
        let bare_decisions = bare.take_decisions();
        assert!(!bare_decisions.is_empty(), "scene {i}");
        assert_eq!(bare_decisions, unset.take_decisions(), "scene {i}");
        assert!(
            bare_spots
                .iter()
                .all(|s| s.policy_level == SpotPolicy::Canonical || s.callsign == "W1AW"),
            "scene {i}: only W1AW is ever permissive without the key: {bare_spots:?}"
        );
    }
}

// --- AC5 ---

#[test]
fn man673_known_candidates_are_never_held() {
    // On MASTER.SCP: K9JBA is one edit from K9JB but listed.
    let mut v = on();
    let mut spots = k9jb_spotted(&mut v, 0);
    spots.extend(two_cqs(&mut v, 2, NEAR, "K9JBA", 60 * SEC, &flat(LOW)));
    assert_not_held(&spots, &v.take_decisions(), "K9JBA");

    // Allowlisted.
    let mut v = on();
    v.allowlist("K9JBX");
    let mut spots = k9jb_spotted(&mut v, 0);
    spots.extend(two_cqs(&mut v, 2, NEAR, "K9JBX", 60 * SEC, &flat(LOW)));
    assert_not_held(&spots, &v.take_decisions(), "K9JBX");

    // A beacon.
    let mut v = on();
    let mut spots = k9jb_spotted(&mut v, 0);
    spots.extend(transmissions_on_new_track(
        &mut v,
        2,
        NEAR,
        &[60 * SEC],
        &["V", "V", "V", "K9JBX"],
        &flat(LOW),
    ));
    let decisions = v.take_decisions();
    let beacon: Vec<_> = spots_of(&spots, "K9JBX");
    assert_eq!(beacon.len(), 1, "{spots:?} {decisions:?}");
    assert_eq!(beacon[0].spot_type, SpotType::Beacon);
    assert_not_held(&spots, &decisions, "K9JBX");

    // Listed in the active-calls snapshot (at another frequency).
    let mut v = build(true, RepetitionCount::Strict, Some("K9JBX 7026.0\n"));
    let mut spots = k9jb_spotted(&mut v, 0);
    spots.extend(two_cqs(&mut v, 2, NEAR, "K9JBX", 60 * SEC, &flat(LOW)));
    assert_not_held(&spots, &v.take_decisions(), "K9JBX");

    // Spotted canonically by this node earlier in the hour, elsewhere.
    let mut v = on();
    let mut spots = spotted_cleanly(&mut v, 7, W_FREQ, "K9JBX", 0);
    assert_eq!(
        at_level(&spots, "K9JBX", SpotPolicy::Canonical),
        1,
        "{spots:?}"
    );
    spots.extend(k9jb_spotted(&mut v, 30 * SEC));
    spots.extend(two_cqs(&mut v, 2, NEAR, "K9JBX", 120 * SEC, &flat(LOW)));
    let decisions = v.take_decisions();
    assert_eq!(
        at_level(&spots, "K9JBX", SpotPolicy::Canonical),
        2,
        "both K9JBX spots canonical: {spots:?}"
    );
    assert!(misreads(&decisions, "K9JBX").is_empty(), "{decisions:?}");
}

// --- AC6 ---

#[test]
fn man673_permissive_spots_are_not_rivals() {
    // W1AW is capped at permissive (MAN-635), so it is not active.
    let mut v = on();
    let spots = scene_permissive_w1aw(&mut v);
    let decisions = v.take_decisions();
    assert_eq!(
        at_level(&spots, "W1AW", SpotPolicy::Permissive),
        1,
        "{spots:?}"
    );
    assert_not_held(&spots, &decisions, "W1AX");

    // A held misread (K9JD of K9JB) is not active either: K9JDX, one edit
    // from K9JD and two from K9JB, has no rival.
    let mut v = on();
    let spots = scene_permissive_held_rival(&mut v);
    let decisions = v.take_decisions();
    assert_held(&spots, &decisions, "K9JD", "K9JB");
    assert_not_held(&spots, &decisions, "K9JDX");
}

// --- AC7 ---

#[test]
fn man673_a_clearly_copied_differing_character_is_not_held() {
    // K9JBX with its X copied at 0.85 (the rest at 0.40): heard clearly.
    let mut v = on();
    let spots = scene_clear_differing_character(&mut v);
    assert_not_held(&spots, &v.take_decisions(), "K9JBX");

    // K9JD for K9JB with the D at 0.40 (the rest clean): held.
    let d_low = |word: &str, i: usize| {
        if word == "K9JD" && i == 3 {
            LOW
        } else {
            CLEAN
        }
    };
    let mut v = on();
    let mut spots = k9jb_spotted(&mut v, 0);
    spots.extend(two_cqs(&mut v, 2, NEAR, "K9JD", 60 * SEC, &d_low));
    assert_held(&spots, &v.take_decisions(), "K9JD", "K9JB");

    // A dropped character: nothing to measure, so held even when every
    // character is clean. K9JA for K9JBA (listed, spotted here): K9J for
    // K9JB would be an unlisted-tier 1x1 call, which two copies never
    // publish at any level, so it shows nothing about the hold.
    let mut v = on();
    let mut spots = spotted_cleanly(&mut v, 1, FREQ, "K9JBA", 0);
    assert_eq!(
        at_level(&spots, "K9JBA", SpotPolicy::Canonical),
        1,
        "{spots:?}"
    );
    spots.extend(two_cqs(&mut v, 2, NEAR, "K9JA", 60 * SEC, &flat(CLEAN)));
    assert_held(&spots, &v.take_decisions(), "K9JA", "K9JBA");
}
