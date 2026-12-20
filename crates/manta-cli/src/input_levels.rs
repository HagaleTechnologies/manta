//! Translation from engine input measurements to the operator status model.
use manta_engine::input_levels::InputLevelObserver;
use manta_engine::{BandSample, LiveRecord, LiveStateSink};
use manta_server::metrics::Metrics;
use manta_server::status_doc::{BandLevelStatus, LevelWarning, RadioSettingStatus};
use manta_server::status_doc::{ClippingStatus, InputLevelStatus};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{mpsc, Arc};

/// A bounded, nonblocking copy of the engine's calibrated once-per-second band tap.
pub(crate) struct FloorSink {
    tx: mpsc::SyncSender<FloorMessage>,
    delegate: Option<Arc<dyn LiveStateSink>>,
    observers: Vec<Arc<InputLevelObserver>>,
}

pub(crate) struct FloorMessage {
    sample: BandSample,
    generation: u64,
}

impl LiveStateSink for FloorSink {
    fn wants_records(&self) -> bool {
        true
    }

    fn publish(&self, record: LiveRecord) {
        if let LiveRecord::Bands(sample) = &record {
            if let Some(observer) = self.observers.get(sample.input) {
                let _ = self.tx.try_send(FloorMessage {
                    sample: sample.clone(),
                    generation: observer.generation(),
                });
            }
        }
        if let Some(delegate) = &self.delegate {
            if delegate.wants_records() {
                delegate.publish(record);
            }
        }
    }
}

pub(crate) fn floor_channel(
    delegate: Option<Arc<dyn LiveStateSink>>,
    observers: Vec<Arc<InputLevelObserver>>,
) -> (Arc<dyn LiveStateSink>, mpsc::Receiver<FloorMessage>) {
    let (tx, rx) = mpsc::sync_channel(8);
    (
        Arc::new(FloorSink {
            tx,
            delegate,
            observers,
        }),
        rx,
    )
}

#[derive(Default)]
struct BandHistory {
    minute: Option<u64>,
    seconds: Vec<f64>,
    medians: VecDeque<f64>,
    latest: f64,
}

#[derive(Default)]
pub(crate) struct FloorHistory {
    bands: BTreeMap<String, BandHistory>,
    last_second: Option<u64>,
    settle_until: Option<u64>,
    settings: Vec<RadioSettingStatus>,
    generation: Option<u64>,
}

impl FloorHistory {
    pub(crate) fn reset(&mut self) {
        self.bands.clear();
        self.last_second = None;
        self.settle_until = None;
    }

    pub(crate) fn observe(
        &mut self,
        sample: &BandSample,
        sample_rate_hz: f64,
        replay: bool,
        agc: bool,
    ) -> Vec<BandLevelStatus> {
        if !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
            return Vec::new();
        }
        let second = (sample.sample_ts as f64 / sample_rate_hz).floor() as u64;
        if let Some(previous) = self.last_second {
            if second != previous + 1 {
                self.reset();
            }
        }
        self.last_second = Some(second);
        let settle = *self.settle_until.get_or_insert(second + 10);
        let mut groups: BTreeMap<&'static str, Vec<f32>> = BTreeMap::new();
        for channel in &sample.channels {
            let band = manta_server::band::band_for_freq_hz(channel.freq_hz.round());
            if band != "unknown" && channel.floor_db.is_finite() {
                groups.entry(band).or_default().push(channel.floor_db);
            }
        }
        self.bands
            .retain(|band, _| groups.contains_key(band.as_str()));
        for (band, floors) in groups {
            let mut floors = floors;
            let level = median_f32(&mut floors);
            let entry = self.bands.entry(band.to_owned()).or_default();
            entry.latest = level;
            if second < settle || replay || agc || level <= -139.0 {
                entry.seconds.clear();
                entry.medians.clear();
                entry.minute = None;
                continue;
            }
            let minute = second / 60;
            if let Some(old) = entry.minute {
                if minute != old {
                    if entry.seconds.len() == 60 {
                        entry.medians.push_back(median_f64(&mut entry.seconds));
                        if entry.medians.len() > 360 {
                            entry.medians.pop_front();
                        }
                    } else {
                        entry.medians.clear();
                    }
                    entry.seconds.clear();
                }
            }
            entry.minute = Some(minute);
            entry.seconds.push(level);
        }
        let mut rows: Vec<_> = self
            .bands
            .iter()
            .map(|(band, entry)| {
                let excluded = if replay {
                    "replay"
                } else if agc {
                    "agc"
                } else if entry.latest <= -139.0 {
                    "silence"
                } else if entry.medians.len() == 360 {
                    "complete"
                } else {
                    "collecting"
                };
                let range = if entry.medians.len() == 360 {
                    Some(
                        entry
                            .medians
                            .iter()
                            .copied()
                            .fold(f64::NEG_INFINITY, f64::max)
                            - entry.medians.iter().copied().fold(f64::INFINITY, f64::min),
                    )
                } else {
                    None
                };
                BandLevelStatus {
                    band: band.clone(),
                    noise_floor_dbfs: Some(entry.latest),
                    history_minutes: entry.medians.len() as u16,
                    range_db: range,
                    history_state: excluded.into(),
                    warning: range.filter(|n| *n < 1.0).map(|_| LevelWarning {
                        code: "receiver_noise_limited".into(),
                        message: "Receiver-noise-limited.".into(),
                        advice: "Check the antenna, filters and preamp.".into(),
                    }),
                }
            })
            .collect();
        rows.sort_by_key(|row: &BandLevelStatus| {
            manta_server::band::allocations()
                .iter()
                .position(|(name, _, _)| *name == row.band)
                .unwrap_or(usize::MAX)
        });
        rows
    }
}

fn median_f32(values: &mut [f32]) -> f64 {
    values.sort_by(f32::total_cmp);
    let n = values.len();
    if n % 2 == 1 {
        f64::from(values[n / 2])
    } else {
        (f64::from(values[n / 2 - 1]) + f64::from(values[n / 2])) / 2.0
    }
}

fn median_f64(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    }
}

pub(crate) fn drain_floor(
    metrics: &Metrics,
    names: &[String],
    rates: &[f64],
    replay: &[bool],
    observers: &[Arc<InputLevelObserver>],
    history: &mut [FloorHistory],
    rx: &mpsc::Receiver<FloorMessage>,
) {
    while let Ok(message) = rx.try_recv() {
        let sample = message.sample;
        let i = sample.input;
        if let (Some(name), Some(rate), Some(replay), Some(history)) = (
            names.get(i),
            rates.get(i),
            replay.get(i),
            history.get_mut(i),
        ) {
            let Some(observer) = observers.get(i) else {
                continue;
            };
            if message.generation != observer.generation() {
                continue;
            }
            if history.generation != Some(message.generation) {
                history.reset();
                history.generation = Some(message.generation);
            }
            if !metrics.input_level(name).is_some_and(|row| row.available) {
                history.reset();
                continue;
            }
            let settings = metrics
                .input_level(name)
                .map(|row| row.settings)
                .unwrap_or_default();
            if history.settings != settings {
                history.reset();
                history.settings = settings;
            }
            let agc = metrics.input_level(name).is_some_and(|row| {
                row.settings.iter().any(|setting| {
                    (setting.name == "agc" || setting.name == "rf_agc") && setting.value == true
                })
            });
            let bands = history.observe(&sample, *rate, *replay, agc);
            metrics.update_input_level(name, |row| row.bands = bands);
        }
    }
}

pub(crate) fn publish_ka9q_settings(
    metrics: &Metrics,
    name: &str,
    rx: &mpsc::Receiver<(u64, manta_input::ka9q::wire::ChannelStatus)>,
    generation: &std::sync::atomic::AtomicU64,
) {
    let mut latest = None;
    while let Ok((reported_generation, status)) = rx.try_recv() {
        if reported_generation == generation.load(std::sync::atomic::Ordering::Acquire) {
            latest = Some(status);
        }
    }
    let Some(status) = latest else {
        return;
    };
    let mut settings = Vec::new();
    let mut number = |name: &str, value: Option<f64>| {
        if let Some(value) = value.filter(|v| v.is_finite()) {
            settings.push(RadioSettingStatus {
                name: name.into(),
                value: serde_json::json!(value),
                unit: Some("dB".into()),
                provenance: "reported".into(),
            });
        }
    };
    number("rf_gain", status.rf_gain);
    number("gain", status.gain);
    number("attenuator", status.rf_atten);
    number("lna_gain", status.lna_gain.map(f64::from));
    number("mixer_gain", status.mixer_gain.map(f64::from));
    number("if_gain", status.if_gain.map(f64::from));
    for (name, value) in [("agc", status.agc), ("rf_agc", status.rf_agc)] {
        if let Some(value) = value {
            settings.push(RadioSettingStatus {
                name: name.into(),
                value: serde_json::json!(value),
                unit: None,
                provenance: "reported".into(),
            });
        }
    }
    metrics.update_input_level(name, |row| {
        if row.available && row.settings != settings {
            row.settings = settings;
            row.bands.clear();
        }
    });
}

pub(crate) fn publish_kiwi_agc(metrics: &Metrics, name: &str) {
    metrics.update_input_level(name, |row| {
        if !row.available {
            return;
        }
        if !row
            .settings
            .iter()
            .any(|setting| setting.name == "agc" && setting.value == true)
        {
            row.bands.clear();
        }
        row.settings.retain(|setting| setting.name != "agc");
        row.settings.push(RadioSettingStatus {
            name: "agc".into(),
            value: serde_json::json!(true),
            unit: None,
            provenance: "set".into(),
        });
    });
}

pub(crate) fn publish(metrics: &Metrics, name: &str, observer: &InputLevelObserver) {
    let healthy = metrics
        .source_snapshot_at(std::time::Instant::now())
        .into_iter()
        .find(|source| source.name == name)
        .is_some_and(|source| source.healthy);
    let available = healthy && observer.has_samples();
    if metrics.input_level(name).is_none() {
        metrics.set_input_levels(InputLevelStatus {
            name: name.to_owned(),
            available: false,
            clipping: ClippingStatus::measured(None),
            bands: Vec::new(),
            settings: Vec::new(),
        });
    }
    metrics.update_input_level(name, |row| {
        row.available = available;
        row.clipping = ClippingStatus::measured_with_warning(
            if available { observer.fraction() } else { None },
            if available { observer.warning() } else { None },
        );
        if !available {
            row.bands.clear();
            row.settings.clear();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn floor_sample(second: u64, floor: f32) -> BandSample {
        BandSample {
            input: 0,
            sample_ts: second,
            channels: vec![manta_engine::ChannelLevel {
                freq_hz: 3_550_000.0,
                floor_db: floor,
                occupied: false,
            }],
            decoding_track_freqs_hz: Vec::new(),
        }
    }

    #[test]
    fn noise_floor_warns_only_after_six_complete_hours_below_one_db() {
        let mut history = FloorHistory::default();
        for second in 0..=361 * 60 {
            let rows = history.observe(&floor_sample(second, -92.4), 1.0, false, false);
            if second < 361 * 60 {
                assert!(rows[0].warning.is_none());
            } else {
                assert_eq!(rows[0].history_minutes, 360);
                assert_eq!(
                    rows[0].warning.as_ref().unwrap().code,
                    "receiver_noise_limited"
                );
            }
        }
    }

    #[test]
    fn floor_range_compares_unrounded_values_at_one_db() {
        let mut below = FloorHistory::default();
        let mut equal = FloorHistory::default();
        let mut below_rows = Vec::new();
        let mut equal_rows = Vec::new();
        for second in 0..=361 * 60 {
            let first_minute = (60..120).contains(&second);
            below_rows = below.observe(
                &floor_sample(second, if first_minute { -92.4 } else { -91.401 }),
                1.0,
                false,
                false,
            );
            equal_rows = equal.observe(
                &floor_sample(second, if first_minute { -92.4 } else { -91.4 }),
                1.0,
                false,
                false,
            );
        }
        assert!(below_rows[0].warning.is_some());
        assert!(equal_rows[0].warning.is_none());
        assert!(equal_rows[0].range_db.unwrap() >= 1.0);
    }

    #[test]
    fn ineligible_floor_readings_never_warn() {
        let mut history = FloorHistory::default();
        for second in 0..=361 * 60 {
            history.observe(&floor_sample(second, -92.4), 1.0, false, false);
        }
        assert!(
            history.observe(&floor_sample(361 * 60 + 1, -92.4), 1.0, true, false)[0]
                .warning
                .is_none()
        );
        assert!(
            history.observe(&floor_sample(361 * 60 + 2, -92.4), 1.0, false, true)[0]
                .warning
                .is_none()
        );
        assert!(
            history.observe(&floor_sample(361 * 60 + 3, -140.0), 1.0, false, false)[0]
                .warning
                .is_none()
        );
    }

    #[test]
    fn floor_history_resets_on_loss_retune_or_setting_change() {
        let mut history = FloorHistory::default();
        for second in 0..=361 * 60 {
            history.observe(&floor_sample(second, -92.4), 1.0, false, false);
        }
        assert!(
            history.observe(&floor_sample(361 * 60 + 1, -92.4), 1.0, false, false)[0]
                .warning
                .is_some()
        );
        let metrics = Metrics::new();
        metrics.set_source_health("radio", true);
        let observer = Arc::new(InputLevelObserver::default());
        let mut clipping = manta_engine::input_levels::ClippingAccumulator::new(1.0 / 60.0);
        clipping.observe(&[num_complex::Complex32::new(0.0, 0.0)], &observer);
        publish(&metrics, "radio", &observer);
        history.generation = Some(observer.generation());
        let (tx, rx) = mpsc::sync_channel(8);
        let names = vec!["radio".to_string()];
        let observers = vec![observer.clone()];
        let mut histories = vec![history];
        // A gain change invalidates the old six-hour window before the new reading.
        metrics.update_input_level("radio", |row| {
            row.settings.push(RadioSettingStatus {
                name: "rf_gain".into(),
                value: serde_json::json!(12.0),
                unit: Some("dB".into()),
                provenance: "reported".into(),
            })
        });
        tx.send(FloorMessage {
            sample: floor_sample(361 * 60 + 2, -92.4),
            generation: 0,
        })
        .unwrap();
        drain_floor(
            &metrics,
            &names,
            &[1.0],
            &[false],
            &observers,
            &mut histories,
            &rx,
        );
        assert_eq!(
            metrics.input_level("radio").unwrap().bands[0].history_minutes,
            0
        );
        // A receive gap advances the generation; a queued old reading cannot restore it.
        observer.reset();
        publish(&metrics, "radio", &observer);
        tx.send(FloorMessage {
            sample: floor_sample(361 * 60 + 3, -92.4),
            generation: 0,
        })
        .unwrap();
        drain_floor(
            &metrics,
            &names,
            &[1.0],
            &[false],
            &observers,
            &mut histories,
            &rx,
        );
        assert!(metrics.input_level("radio").unwrap().bands.is_empty());
    }

    #[test]
    fn daemon_reports_clipping_for_one_input() {
        let metrics = Metrics::new();
        metrics.set_source_health("radio", true);
        let observer = InputLevelObserver::default();
        let mut accumulator = manta_engine::input_levels::ClippingAccumulator::new(100.0 / 60.0);
        let samples = vec![num_complex::Complex32::new(1.0, 0.0); 100];
        accumulator.observe(&samples, &observer);
        publish(&metrics, "radio", &observer);
        let doc = manta_server::status_doc::StatusDoc::from_metrics(&metrics);
        assert_eq!(doc.input_levels.len(), 1);
        assert_eq!(
            doc.input_levels[0]
                .clipping
                .warning
                .as_ref()
                .unwrap()
                .advice,
            "Add attenuation or lower gain."
        );
    }

    #[test]
    fn old_radio_connection_cannot_restore_settings() {
        let metrics = Metrics::new();
        metrics.set_input_levels(InputLevelStatus {
            name: "radio".into(),
            available: true,
            clipping: ClippingStatus::measured(None),
            bands: Vec::new(),
            settings: Vec::new(),
        });
        let (tx, rx) = mpsc::sync_channel(1);
        let status = manta_input::ka9q::wire::ChannelStatus {
            rf_gain: Some(12.0),
            ..Default::default()
        };
        tx.send((1, status)).unwrap();
        let generation = std::sync::atomic::AtomicU64::new(2);
        publish_ka9q_settings(&metrics, "radio", &rx, &generation);
        assert!(metrics.input_level("radio").unwrap().settings.is_empty());
    }
}
