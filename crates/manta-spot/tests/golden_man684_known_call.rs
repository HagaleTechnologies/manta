//! MAN-684: `[spot] known_call_copies`. A strong (6 dB or more) CQ/DE
//! self-ID of a MASTER.SCP call is confirmed once that many separate
//! transmissions of it were copied exactly within 100 Hz and the last hour,
//! on any track and whatever its pattern tier. Decision record
//! `docs/DECISIONS/2026-12-20-man684-known-call-copies.md`.

use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_decode::tree::Glyph;
use manta_spot::{
    Confirmation, Decision, EmissionState, RefinedWord, RepetitionCount, Spot, SpotPolicy,
    SpotType, Validator, Verdict,
};

const FS: f64 = 96_000.0;
const CTY_FIXTURE: &str = "\
United States:    5:  8: NA:  40.0:  75.0:  5.0:  K:
    K,W,N,AA,AB,AC;
";
/// The operator's MASTER.SCP: W5ABC (common tier), KB5GA (listed) and
/// AB2KLK (unlisted).
const SCP: &str = "W5ABC\nKB5GA\nAB2KLK\n";
const FREQ: f64 = 14_012_340.0;
/// Twenty minutes in samples.
const TWENTY_MIN: u64 = 115_200_000;
/// 120 s in samples.
const TWO_MIN: u64 = 11_520_000;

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

fn seed_meta(v: &mut Validator, track_id: u32, freq_hz: f64, snr_2500_db: f32, ts: u64) {
    v.ingest(&DecoderEvent::TrackMeta {
        track_id,
        sample_ts: ts,
        snr_2500_db,
        freq_hz,
        last_char_ts: ts,
    });
}

fn spots_from(v: &mut Validator, events: &[DecoderEvent]) -> Vec<Spot> {
    events.iter().flat_map(|e| v.ingest(e)).collect()
}

fn close(v: &mut Validator, track_id: u32) -> Vec<Spot> {
    v.ingest(&DecoderEvent::TrackClosed {
        track_id,
        closure: ClosureKind::SignalEnded,
    })
}

fn cq(call: &str) -> [&str; 6] {
    ["CQ", "CQ", "DE", call, call, "K"]
}

/// One transmission of `words` on a new track, then the track's close.
fn turn_on_new_track(
    v: &mut Validator,
    track_id: u32,
    freq_hz: f64,
    snr_db: f32,
    start_ts: u64,
    words: &[&str],
) -> Vec<Spot> {
    seed_meta(v, track_id, freq_hz, snr_db, start_ts);
    let (events, _) = transmission_events(track_id, words, start_ts);
    let mut spots = spots_from(v, &events);
    spots.extend(close(v, track_id));
    spots
}

fn validator() -> Validator {
    let mut v = Validator::new(FS, CTY_FIXTURE, Some(SCP));
    v.record_decisions(true);
    v
}

fn known_validator() -> Validator {
    let mut v = Validator::new(FS, CTY_FIXTURE, Some(SCP)).with_known_call_copies(2);
    v.record_decisions(true);
    v
}

fn spotted_decisions(decisions: &[Decision], call: &str) -> Vec<Decision> {
    decisions
        .iter()
        .filter(|d| d.call == call && d.verdict == Verdict::Spotted)
        .cloned()
        .collect()
}

fn assert_one_known_call_spot(spots: &[Spot], decisions: &[Decision], call: &str) {
    let mine: Vec<_> = spots.iter().filter(|s| s.callsign == call).collect();
    assert_eq!(mine.len(), 1, "one {call} spot expected, got {spots:?}");
    assert_eq!(mine[0].spot_type, SpotType::Cq);
    assert_eq!(mine[0].emission_state, EmissionState::Confirmed);
    assert_eq!(mine[0].policy_level, SpotPolicy::Canonical);
    let spotted = spotted_decisions(decisions, call);
    assert_eq!(spotted.len(), 1, "got {decisions:?}");
    assert_eq!(spotted[0].confirmation, Some(Confirmation::KnownCall));
}

/// W5ABC two CQs 20 minutes apart on two tracks.
fn scene_twenty_minutes(v: &mut Validator, call: &str, second_freq: f64) -> Vec<Spot> {
    let mut spots = turn_on_new_track(v, 1, FREQ, 9.0, 0, &cq(call));
    spots.extend(turn_on_new_track(
        v,
        2,
        second_freq,
        9.0,
        TWENTY_MIN,
        &cq(call),
    ));
    spots
}

/// KB5GA two CQs 3 s apart on one track.
fn scene_listed_one_track(v: &mut Validator) -> Vec<Spot> {
    seed_meta(v, 1, FREQ, 9.0, 0);
    let (first, end) = transmission_events(1, &cq("KB5GA"), 0);
    let mut spots = spots_from(v, &first);
    let (second, _) = transmission_events(1, &cq("KB5GA"), end + 288_000);
    spots.extend(spots_from(v, &second));
    spots.extend(close(v, 1));
    spots
}

/// AB2KLK two CQs 120 s apart on two tracks.
fn scene_unlisted_two_tracks(v: &mut Validator) -> Vec<Spot> {
    let mut spots = turn_on_new_track(v, 1, FREQ, 9.0, 0, &cq("AB2KLK"));
    spots.extend(turn_on_new_track(v, 2, FREQ, 9.0, TWO_MIN, &cq("AB2KLK")));
    spots
}

#[test]
fn man684_known_call_spots_after_two_cqs_twenty_minutes_apart() {
    let mut v = known_validator();
    let spots = scene_twenty_minutes(&mut v, "W5ABC", FREQ);
    let decisions = v.take_decisions();
    assert_one_known_call_spot(&spots, &decisions, "W5ABC");
    let spotted = spotted_decisions(&decisions, "W5ABC");
    assert_eq!(spotted[0].reps, Some(1));
    assert_eq!(spotted[0].track_id, 2, "the spot is the second CQ's");
}

#[test]
fn man684_listed_known_call_spots_after_two_cqs_on_one_track() {
    let mut v = known_validator();
    let spots = scene_listed_one_track(&mut v);
    let decisions = v.take_decisions();
    assert_one_known_call_spot(&spots, &decisions, "KB5GA");
}

#[test]
fn man684_operator_listed_unlisted_call_spots_after_two_cqs() {
    let mut v = known_validator();
    let spots = scene_unlisted_two_tracks(&mut v);
    let decisions = v.take_decisions();
    assert_one_known_call_spot(&spots, &decisions, "AB2KLK");
}

#[test]
fn man684_without_the_key_nothing_changes() {
    type Scene = fn(&mut Validator) -> Vec<Spot>;
    let scenes: [Scene; 3] = [
        |v| scene_twenty_minutes(v, "W5ABC", FREQ),
        scene_listed_one_track,
        scene_unlisted_two_tracks,
    ];
    for scene in scenes {
        let mut off = validator();
        let off_spots = scene(&mut off);
        let mut zero = Validator::new(FS, CTY_FIXTURE, Some(SCP)).with_known_call_copies(0);
        zero.record_decisions(true);
        let zero_spots = scene(&mut zero);
        assert!(off_spots.is_empty(), "got {off_spots:?}");
        assert!(zero_spots.is_empty(), "got {zero_spots:?}");
        let off_decisions = off.take_decisions();
        assert!(!off_decisions.is_empty());
        assert_eq!(off_decisions, zero.take_decisions());
    }
}

#[test]
fn man684_single_cq_with_doubled_call_is_not_spotted() {
    let mut v = known_validator();
    let spots = turn_on_new_track(&mut v, 1, FREQ, 9.0, 0, &cq("KB5GA"));
    assert!(spots.is_empty(), "got {spots:?}");
}

#[test]
fn man684_every_copy_counts_the_doubled_call() {
    // Builder order: the known-call memory takes the word gap whichever
    // builder runs first. KB5GA is listed (needs 3), so the 90 s gate's
    // two every_copy copies do not confirm it; the route does.
    let mut v = Validator::new(FS, CTY_FIXTURE, Some(SCP))
        .with_known_call_copies(2)
        .with_repetition_count(RepetitionCount::EveryCopy);
    v.record_decisions(true);
    let spots = turn_on_new_track(&mut v, 1, FREQ, 9.0, 0, &cq("KB5GA"));
    let decisions = v.take_decisions();
    assert_one_known_call_spot(&spots, &decisions, "KB5GA");
}

#[test]
fn man684_call_not_on_the_known_list_is_not_spotted() {
    let mut v = known_validator();
    let spots = scene_twenty_minutes(&mut v, "W5ZZQ", FREQ);
    assert!(spots.is_empty(), "got {spots:?}");
}

#[test]
fn man684_weak_copy_does_not_count() {
    let mut v = known_validator();
    let mut spots = turn_on_new_track(&mut v, 1, FREQ, 5.0, 0, &cq("W5ABC"));
    spots.extend(turn_on_new_track(
        &mut v,
        2,
        FREQ,
        9.0,
        TWENTY_MIN,
        &cq("W5ABC"),
    ));
    assert!(spots.is_empty(), "got {spots:?}");
}

#[test]
fn man684_one_transmission_on_two_tracks_counts_once() {
    let mut v = known_validator();
    seed_meta(&mut v, 1, FREQ, 9.0, 0);
    seed_meta(&mut v, 2, FREQ + 30.0, 9.0, 0);
    let (a, _) = transmission_events(1, &cq("W5ABC"), 0);
    let (b, _) = transmission_events(2, &cq("W5ABC"), 0);
    let mut spots = Vec::new();
    for (ea, eb) in a.iter().zip(b.iter()) {
        spots.extend(v.ingest(ea));
        spots.extend(v.ingest(eb));
    }
    spots.extend(close(&mut v, 1));
    spots.extend(close(&mut v, 2));
    assert!(spots.is_empty(), "got {spots:?}");
}

#[test]
fn man684_copies_more_than_an_hour_apart_do_not_count() {
    let mut v = known_validator();
    let mut spots = turn_on_new_track(&mut v, 1, FREQ, 9.0, 0, &cq("W5ABC"));
    spots.extend(turn_on_new_track(
        &mut v,
        2,
        FREQ,
        9.0,
        3_601 * FS as u64,
        &cq("W5ABC"),
    ));
    assert!(spots.is_empty(), "got {spots:?}");
}

#[test]
fn man684_noise_dominated_window_does_not_confirm() {
    let mut v = known_validator();
    let noisy = ["TTT", "TTT", "TTT", "DE", "W5ABC", "K"];
    let mut spots = turn_on_new_track(&mut v, 1, FREQ, 9.0, 0, &noisy);
    spots.extend(turn_on_new_track(&mut v, 2, FREQ, 9.0, TWENTY_MIN, &noisy));
    assert!(spots.is_empty(), "got {spots:?}");
    // Control: the same two self-IDs without the noise words spot.
    let mut clean = known_validator();
    let words = ["DE", "W5ABC", "K"];
    let mut spots = turn_on_new_track(&mut clean, 1, FREQ, 9.0, 0, &words);
    spots.extend(turn_on_new_track(
        &mut clean, 2, FREQ, 9.0, TWENTY_MIN, &words,
    ));
    assert!(spots.iter().any(|s| s.callsign == "W5ABC"), "got {spots:?}");
}

/// A copy from a noise-dominated window is not recorded, so it does not
/// count toward a later clean copy either.
#[test]
fn man684_noise_window_copy_does_not_count_later() {
    let mut v = known_validator();
    let noisy = ["TTT", "TTT", "TTT", "DE", "W5ABC", "K"];
    let mut spots = turn_on_new_track(&mut v, 1, FREQ, 9.0, 0, &noisy);
    spots.extend(turn_on_new_track(
        &mut v,
        2,
        FREQ,
        9.0,
        TWENTY_MIN,
        &["DE", "W5ABC", "K"],
    ));
    assert!(spots.is_empty(), "got {spots:?}");
}

#[test]
fn man684_copy_over_100_hz_away_does_not_count() {
    let mut v = known_validator();
    let spots = scene_twenty_minutes(&mut v, "W5ABC", FREQ + 150.0);
    assert!(spots.is_empty(), "got {spots:?}");
}

#[test]
fn man684_other_routes_keep_their_label() {
    let mut v = Validator::new(FS, CTY_FIXTURE, Some(SCP))
        .with_known_call_copies(2)
        .with_station_memory(600);
    v.record_decisions(true);
    let mut spots = turn_on_new_track(&mut v, 1, FREQ, 9.0, 0, &cq("W5ABC"));
    spots.extend(turn_on_new_track(
        &mut v,
        2,
        FREQ,
        9.0,
        TWO_MIN,
        &cq("W5ABC"),
    ));
    let mine: Vec<_> = spots.iter().filter(|s| s.callsign == "W5ABC").collect();
    assert_eq!(mine.len(), 1, "got {spots:?}");
    let decisions = v.take_decisions();
    let spotted = spotted_decisions(&decisions, "W5ABC");
    assert_eq!(spotted.len(), 1, "got {decisions:?}");
    assert_eq!(spotted[0].confirmation, Some(Confirmation::StationMemory));
}

/// The sample span of word `seq` (0-based) in a transmission of `words`
/// starting at `start_ts`, as `transmission_events` lays it out.
fn word_span(words: &[&str], seq: usize, start_ts: u64) -> (u64, u64) {
    let mut ts = start_ts;
    for (i, word) in words.iter().enumerate() {
        let end = ts + 100 * word.len() as u64;
        if i == seq {
            return (ts, end);
        }
        ts = end + 100;
    }
    unreachable!("seq {seq} past the transmission")
}

fn refined(call: &str, span: (u64, u64)) -> RefinedWord {
    RefinedWord {
        call: call.into(),
        confidences: vec![0.95; call.len()],
        span,
        word_confidence: 0.95,
        hypothesis: "test",
    }
}

#[test]
fn man684_refined_reading_to_a_known_call_uses_the_route() {
    let mut v = known_validator();
    let mut spots = turn_on_new_track(&mut v, 1, FREQ, 9.0, 0, &cq("W5ABC"));
    seed_meta(&mut v, 2, FREQ, 9.0, TWENTY_MIN);
    let busted = cq("W5ABQ");
    let (events, end) = transmission_events(2, &busted, TWENTY_MIN);
    spots.extend(spots_from(&mut v, &events));
    assert!(spots.is_empty(), "got {spots:?}");
    let span = word_span(&busted, 3, TWENTY_MIN);
    let spots = v.apply_refinement(2, 3, refined("W5ABC", span), end);
    let decisions = v.take_decisions();
    assert_one_known_call_spot(&spots, &decisions, "W5ABC");
}

#[test]
fn man684_reading_refined_away_stops_counting() {
    let mut v = known_validator();
    seed_meta(&mut v, 1, FREQ, 9.0, 0);
    let words = cq("W5ABC");
    let (events, end) = transmission_events(1, &words, 0);
    let mut spots = spots_from(&mut v, &events);
    for seq in [3, 4] {
        let span = word_span(&words, seq, 0);
        spots.extend(v.apply_refinement(1, seq as u64, refined("W5ABQ", span), end));
    }
    spots.extend(close(&mut v, 1));
    spots.extend(turn_on_new_track(
        &mut v,
        2,
        FREQ,
        9.0,
        TWENTY_MIN,
        &cq("W5ABC"),
    ));
    assert!(spots.iter().all(|s| s.callsign != "W5ABC"), "got {spots:?}");
}
