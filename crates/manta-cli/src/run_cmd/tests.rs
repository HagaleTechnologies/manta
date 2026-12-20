use super::*;

#[test]
fn conditioned_metric_registration_matches_producible_marks() {
    use manta_dsp::condition::{ConditioningConfig, StageMode};
    for (mode, impulse_marks, dc_marks) in [
        (StageMode::Off, 0, 0),
        (StageMode::Observe, 2, 0),
        (StageMode::Apply, 3, 1),
    ] {
        let metrics = manta_server::metrics::Metrics::new();
        publish_conditioned(
            &metrics,
            "rx",
            &ConditioningConfig {
                impulse: mode,
                dc: mode,
                ..Default::default()
            },
            &manta_engine::ConditioningObserver::default(),
        );
        let text = metrics.render_prometheus_text();
        let samples: Vec<_> = text
            .lines()
            .filter(|l| l.starts_with("manta_input_conditioned_samples_total{"))
            .collect();
        assert_eq!(
            samples
                .iter()
                .filter(|l| l.contains("stage=\"impulse\""))
                .count(),
            impulse_marks
        );
        assert_eq!(
            samples
                .iter()
                .filter(|l| l.contains("stage=\"dc\""))
                .count(),
            dc_marks
        );
        assert!(samples.iter().all(|l| l.ends_with(" 0")));
    }
}

/// MAN-634 (AC8): the loss warning fires on an input's first loss, stays
/// silent for a second loss inside 60 s, and fires again after it.
#[test]
fn the_loss_warning_fires_once_then_at_most_every_60_s() {
    use crate::run_cmd::{LostSampleWarning, LOST_SAMPLE_WARN_INTERVAL};
    use std::time::Duration;

    let mut w = LostSampleWarning::new();
    let t0 = std::time::Instant::now();
    // No loss yet: silent.
    assert!(!w.due(0, t0));
    // First loss: fires.
    assert!(w.due(185_022, t0 + Duration::from_secs(1)));
    // A second loss inside 60 s: silent.
    assert!(!w.due(186_022, t0 + Duration::from_secs(10)));
    assert!(!w.due(186_022, t0 + Duration::from_secs(30)));
    // The interval itself has not passed: still silent, even for new loss.
    assert!(!w.due(
        187_022,
        t0 + LOST_SAMPLE_WARN_INTERVAL - Duration::from_secs(1)
    ));
    // After the interval: fires again.
    assert!(w.due(
        188_022,
        t0 + LOST_SAMPLE_WARN_INTERVAL + Duration::from_secs(1)
    ));
    // No new loss after that: silent again.
    assert!(!w.due(188_022, t0 + LOST_SAMPLE_WARN_INTERVAL * 3));
    assert_eq!(
        LostSampleWarning::line("20m", 185_022),
        "warning: input 20m lost 185022 samples before the decoder (dropped packets or \
         capture-queue overrun); counted in manta_input_lost_samples_total and marked as \
         gaps in its recording metadata (warning limited to once per 60 s)"
    );
}

#[test]
fn falling_behind_warning_names_and_flushes_the_sample_count() {
    use crate::run_cmd::LostSampleWarning;
    use std::time::{Duration, Instant};

    let mut warning = LostSampleWarning::new();
    let start = Instant::now();
    assert!(warning.protocol1_lines("20m", 0, false, start).is_empty());
    let entry = warning.protocol1_lines("20m", 2_000, true, start + Duration::from_secs(1));
    assert_eq!(entry, ["warning: input 20m is falling behind; 2000 samples lost before the decoder since startup"]);
    assert!(warning
        .protocol1_lines("20m", 3_000, true, start + Duration::from_secs(2))
        .is_empty());
    assert!(warning
        .protocol1_lines("20m", 3_000, false, start + Duration::from_secs(3))
        .is_empty());
    let deferred = warning.protocol1_lines("20m", 3_000, false, start + Duration::from_secs(61));
    assert_eq!(deferred.len(), 1);
    assert!(deferred[0].contains("lost 3000 samples"));
    assert!(warning
        .protocol1_lines("20m", 3_000, false, start + Duration::from_secs(122))
        .is_empty());
    let zero = warning.protocol1_lines("40m", 0, true, start + Duration::from_secs(123));
    assert_eq!(
        zero,
        ["warning: input 40m is falling behind; 0 samples lost before the decoder since startup"]
    );
}

#[test]
fn input_health_poll_publishes_and_clears_current_protocol_1_lag() {
    use crate::run_cmd::{publish_input_health_snapshot, LostSampleWarning};
    use manta_server::metrics::{InputHealth, Metrics};
    use std::time::Instant;

    let metrics = Metrics::new();
    let mut warning = LostSampleWarning::new();
    let now = Instant::now();
    for expected in [Some(true), Some(false), None] {
        publish_input_health_snapshot(
            &metrics,
            "20m",
            InputHealth {
                falling_behind: expected,
                ..Default::default()
            },
            &mut warning,
            now,
        );
        assert_eq!(metrics.input_falling_behind("20m"), expected);
    }
}

/// MAN-685 review: a protocol-1 generation can receive IQ, lose samples
/// and detach between one-second polls, so every snapshot shows no lag
/// observation. Its identity comes from the input's counters, and an
/// increase inside the cooldown is still reported once it ends.
#[test]
fn a_protocol_1_input_detached_between_polls_still_reports_deferred_loss() {
    use crate::run_cmd::LostSampleWarning;
    use manta_server::metrics::InputHealth;
    use std::time::{Duration, Instant};

    let detached = |lost_samples| InputHealth {
        lost_samples,
        falling_behind: None,
        ..Default::default()
    };
    let mut warning = LostSampleWarning::new();
    // What `poll_input_health` sets from `InputHealthTotals::reports_receive_lag`.
    warning.protocol1 = true;
    let start = Instant::now();
    let first = warning.snapshot_lines("20m", &detached(100), start);
    assert_eq!(first.len(), 1);
    assert!(first[0].contains("lost 100 samples"), "{first:?}");
    assert!(warning
        .snapshot_lines("20m", &detached(200), start + Duration::from_secs(1))
        .is_empty());
    let deferred = warning.snapshot_lines("20m", &detached(200), start + Duration::from_secs(61));
    assert_eq!(deferred.len(), 1);
    assert!(deferred[0].contains("lost 200 samples"), "{deferred:?}");
}
