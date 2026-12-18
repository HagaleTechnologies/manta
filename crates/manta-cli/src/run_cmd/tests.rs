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
