//! MAN-612: turn boundaries. The second station of a QSO answers on the
//! same frequency after a pause, at its own speed; the track's decoder must
//! read the answer with the answerer's timing, not the first sender's.
//!
//! The scene: `key_text_turns(TEXT, ..)`, the first turn at 25 WPM, a pause
//! of exact zeros, the answer at its own speed; 5 kHz complex NCO at
//! 96 kS/s, `scene::mix` with AWGN at 20 dB, `decode_samples` with
//! `PipelineConfig::default()`. A pause under the engine's 5 s `hang_ms`
//! keeps one track (and one decoder) across both turns. "Answer text" is
//! the busiest track's `CharDecoded` and `WordBoundary` events at or after
//! the answer's first sample, as `speed_step.rs` reads its post-step text.
use manta_decode::decoder::events_to_text;
use manta_decode::events::DecoderEvent;
use manta_engine::{decode_samples, PipelineConfig};
use manta_testkit::keyer::{key_text_turns, KeyerSpec};
use manta_testkit::scene::{mix, place_envelope};

const FS: f64 = 96_000.0;
const OFFSET_HZ: f64 = 5_000.0;
const SNR_2500_DB: f32 = 20.0;
/// The answer opens on `TO1P`, the word the first sender's timing splits
/// (the ticket's answer turn `ED1P DE TO1P TO1P K`, reordered as the
/// research's speed-ratio sweep keys it).
const TEXT: &str = "TO1P DE ED1P ED1P K";
const FIRST_TURN_S: f64 = 8.0;
const ANSWER_S: f64 = 16.0;

fn event_ts(e: &DecoderEvent) -> Option<u64> {
    match e {
        DecoderEvent::CharDecoded { sample_ts, .. }
        | DecoderEvent::WordBoundary { sample_ts, .. } => Some(*sample_ts),
        _ => None,
    }
}

fn event_track(e: &DecoderEvent) -> Option<u32> {
    match e {
        DecoderEvent::CharDecoded { track_id, .. }
        | DecoderEvent::WordBoundary { track_id, .. } => Some(*track_id),
        _ => None,
    }
}

/// The track with the most `CharDecoded` events at or after `from`; ties
/// to the lowest track id (deterministic).
fn busiest_track(events: &[DecoderEvent], from: u64) -> Option<u32> {
    let mut counts: Vec<(u32, usize)> = Vec::new();
    for e in events {
        if let DecoderEvent::CharDecoded {
            track_id,
            sample_ts,
            ..
        } = e
        {
            if *sample_ts < from {
                continue;
            }
            match counts.iter_mut().find(|(t, _)| t == track_id) {
                Some((_, n)) => *n += 1,
                None => counts.push((*track_id, 1)),
            }
        }
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
        .map(|(t, _)| t)
}

/// The busiest track's text from `from` on.
fn answer_text(events: &[DecoderEvent], from: u64) -> String {
    let Some(track) = busiest_track(events, from) else {
        return String::new();
    };
    let answer: Vec<DecoderEvent> = events
        .iter()
        .filter(|e| event_track(e) == Some(track) && event_ts(e).is_some_and(|ts| ts >= from))
        .cloned()
        .collect();
    events_to_text(&answer).trim().to_string()
}

/// Decode a two-turn exchange with `cfg`; returns the decoded answer text
/// and the answer's keyed text.
fn decode_turns(
    first_wpm: f32,
    answer_wpm: f32,
    pause_ms: f64,
    seed: u64,
    cfg: &PipelineConfig,
) -> (String, String) {
    let turns = [
        (KeyerSpec::new(first_wpm), FIRST_TURN_S),
        (KeyerSpec::new(answer_wpm), ANSWER_S),
    ];
    let k = key_text_turns(TEXT, &turns, pause_ms, FS).unwrap();
    let sig = place_envelope(&k.env, OFFSET_HZ, SNR_2500_DB, FS);
    let iq = mix(&[&sig], sig.len(), Some(seed));
    let report = decode_samples(&iq, FS, 0.0, cfg).unwrap();
    (
        answer_text(&report.events, k.steps[0] as u64),
        k.texts[1].clone(),
    )
}

/// Ticket scenario 1: a 16 WPM answerer after a 25 WPM sender and a 2 s
/// pause is decoded with its own word boundaries (`TO1P`, not `T O 1 P`).
#[test]
fn answerer_at_16_wpm_after_a_2s_pause_decodes_with_its_own_timing() {
    for seed in 1..=3 {
        let (decoded, keyed) = decode_turns(25.0, 16.0, 2000.0, seed, &PipelineConfig::default());
        assert!(keyed.starts_with(TEXT), "{keyed}");
        assert_eq!(decoded, keyed, "seed {seed}");
        assert!(
            decoded.split(' ').any(|w| w == "TO1P"),
            "seed {seed}: {decoded}"
        );
    }
}

/// Ticket scenario 2, end to end: the same sender after a 3 s pause keeps
/// its learned timing and its turn decodes exactly.
#[test]
fn same_sender_turn_keeps_exact_text() {
    for seed in 1..=3 {
        let (decoded, keyed) = decode_turns(25.0, 25.0, 3000.0, seed, &PipelineConfig::default());
        assert_eq!(decoded, keyed, "seed {seed}");
    }
}

/// MAN-755: `PipelineConfig.decode.turn_recheck = false`
/// (`manta decode --without turn-recheck`), as the MAN-612 diagnostic
/// switch's off arm.
fn recheck_off() -> PipelineConfig {
    let mut cfg = PipelineConfig::default();
    cfg.decode.turn_recheck = false;
    cfg
}

/// MAN-755: the switch reaches the track decoders through
/// `decode_samples`. With the recheck off, the 16 WPM answer is read with
/// the 25 WPM sender's timing and `TO1P` splits, MAN-612's "before".
#[test]
fn turn_recheck_off_reads_the_answer_with_the_first_senders_timing() {
    let (decoded, keyed) = decode_turns(25.0, 16.0, 2000.0, 1, &recheck_off());
    assert_eq!(keyed, "TO1P DE ED1P ED1P K TO");
    assert_ne!(decoded, keyed);
    assert_eq!(decoded, "T O1P DE ED1P ED1P K TO");
}

/// MAN-755: the same sender's turn needs no recheck, so it stays exact
/// with the switch off.
#[test]
fn turn_recheck_off_keeps_a_same_sender_turn_exact() {
    for seed in 1..=3 {
        let (decoded, keyed) = decode_turns(25.0, 25.0, 3000.0, seed, &recheck_off());
        assert_eq!(decoded, keyed, "seed {seed}");
    }
}
