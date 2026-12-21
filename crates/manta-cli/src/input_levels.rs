//! Translation from engine input measurements to the operator status model.
use manta_engine::input_levels::InputLevelObserver;
use manta_engine::{BandSample, LiveRecord, LiveStateSink, SourceClock};
use manta_server::metrics::Metrics;
use manta_server::status_doc::{BandLevelStatus, LevelWarning, RadioSettingStatus};
use manta_server::status_doc::{ClippingStatus, InputLevelStatus};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{mpsc, Arc};

/// A bounded, nonblocking copy of the engine's calibrated once-per-second
/// band tap, one queue per input so no input crowds out another's readings.
pub(crate) struct FloorSink {
    txs: Vec<mpsc::SyncSender<FloorMessage>>,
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
            if let (Some(observer), Some(tx)) =
                (self.observers.get(sample.input), self.txs.get(sample.input))
            {
                let _ = tx.try_send(FloorMessage {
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

/// Stream seconds of band readings each input may queue between the
/// once-per-second drains; a reading the full queue drops resets that
/// input's history.
const FLOOR_QUEUE_SECONDS: usize = 8;

/// The floor sink and each input's receiver, in input order.
pub(crate) fn floor_channel(
    delegate: Option<Arc<dyn LiveStateSink>>,
    observers: Vec<Arc<InputLevelObserver>>,
) -> (Arc<dyn LiveStateSink>, Vec<mpsc::Receiver<FloorMessage>>) {
    let (txs, rxs) = observers
        .iter()
        .map(|_| mpsc::sync_channel(FLOOR_QUEUE_SECONDS))
        .unzip();
    (
        Arc::new(FloorSink {
            txs,
            delegate,
            observers,
        }),
        rxs,
    )
}

/// One input's stream-second clock. Band samples arrive stamped on the
/// session's common clock; history counts the input's own stream seconds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FloorClock {
    pub(crate) source: SourceClock,
    pub(crate) sample_rate_hz: f64,
}

impl FloorClock {
    /// One input alone: its band samples count its own samples.
    pub(crate) fn single(sample_rate_hz: f64) -> Self {
        Self {
            source: SourceClock::IDENTITY,
            sample_rate_hz,
        }
    }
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
    clocks: &[FloorClock],
    replay: &[bool],
    observers: &[Arc<InputLevelObserver>],
    history: &mut [FloorHistory],
    rx: &[mpsc::Receiver<FloorMessage>],
) {
    for message in rx.iter().flat_map(mpsc::Receiver::try_iter) {
        let mut sample = message.sample;
        let i = sample.input;
        if let (Some(name), Some(clock), Some(replay), Some(history)) = (
            names.get(i),
            clocks.get(i),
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
            // MAN-688: a multi-input sample is on the common clock; its
            // stream seconds are the input's own.
            sample.sample_ts = clock.source.to_local(sample.sample_ts);
            let bands = history.observe(&sample, clock.sample_rate_hz, *replay, agc);
            metrics.update_input_level(name, |row| row.bands = bands);
        }
    }
}

pub(crate) fn publish_sdrconnect_settings(
    metrics: &Metrics,
    name: &str,
    rx: &mpsc::Receiver<(u64, manta_input::sdrconnect::ReportedSettings)>,
    generation: &std::sync::atomic::AtomicU64,
    latest: &mut Option<(u64, manta_input::sdrconnect::ReportedSettings)>,
) {
    while let Ok((n, status)) = rx.try_recv() {
        if n == generation.load(std::sync::atomic::Ordering::Acquire) {
            *latest = Some((n, status));
        }
    }
    if latest
        .as_ref()
        .is_some_and(|(n, _)| *n != generation.load(std::sync::atomic::Ordering::Acquire))
    {
        *latest = None;
    }
    if let Some((_, status)) = latest.as_ref() {
        let settings = status
            .lna_state
            .map(|value| {
                vec![RadioSettingStatus {
                    name: "lna_state".into(),
                    value: serde_json::json!(value),
                    unit: None,
                    provenance: "reported".into(),
                }]
            })
            .unwrap_or_default();
        metrics.update_input_level(name, |row| {
            if row.available && row.settings != settings {
                row.settings = settings;
                row.bands.clear();
            }
        });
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
            &[FloorClock::single(1.0)],
            &[false],
            &observers,
            &mut histories,
            std::slice::from_ref(&rx),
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
            &[FloorClock::single(1.0)],
            &[false],
            &observers,
            &mut histories,
            std::slice::from_ref(&rx),
        );
        assert!(metrics.input_level("radio").unwrap().bands.is_empty());
    }

    /// `n` live inputs with samples, each with a status row.
    fn live_inputs(n: usize) -> (Metrics, Vec<String>, Vec<Arc<InputLevelObserver>>) {
        let metrics = Metrics::new();
        let names: Vec<String> = (0..n).map(|i| format!("radio{i}")).collect();
        let observers: Vec<_> = names
            .iter()
            .map(|name| {
                metrics.set_source_health(name, true);
                let observer = Arc::new(InputLevelObserver::default());
                let mut clipping = manta_engine::input_levels::ClippingAccumulator::new(1.0 / 60.0);
                clipping.observe(&[num_complex::Complex32::new(0.0, 0.0)], &observer);
                publish(&metrics, name, &observer);
                observer
            })
            .collect();
        (metrics, names, observers)
    }

    fn band_reading(input: usize, sample_ts: u64) -> LiveRecord {
        LiveRecord::Bands(BandSample {
            input,
            ..floor_sample(sample_ts, -92.4)
        })
    }

    #[test]
    fn mixed_rate_inputs_on_one_band_each_build_floor_history() {
        // A 192 kS/s and a 48 kS/s input on 80 m, the slower one opened
        // 0.37 s later: the engine stamps both on the 192 kS/s common clock,
        // each on the batch that crossed one of its own stream seconds.
        let (metrics, names, observers) = live_inputs(2);
        let rates = [192_000.0, 48_000.0];
        let session = manta_engine::SessionClock::Live {
            offsets: vec![
                std::time::Duration::ZERO,
                std::time::Duration::from_millis(370),
            ],
        };
        let sources = session.source_clocks(192_000.0, &rates).unwrap();
        let clocks: Vec<FloorClock> = sources
            .iter()
            .zip(rates)
            .map(|(&source, sample_rate_hz)| FloorClock {
                source,
                sample_rate_hz,
            })
            .collect();
        let replay = [false, false];
        let (sink, rx) = floor_channel(None, observers.clone());
        let mut histories = vec![FloorHistory::default(), FloorHistory::default()];
        for second in 1..=363 * 60u64 {
            for (input, (source, fs)) in sources.iter().zip(rates).enumerate() {
                let fs = fs as u64;
                let late = (second * 7919 + input as u64 * 104_729) % (fs * 7 / 10);
                sink.publish(band_reading(input, source.to_common(second * fs + late)));
            }
            drain_floor(
                &metrics,
                &names,
                &clocks,
                &replay,
                &observers,
                &mut histories,
                &rx,
            );
        }
        for name in &names {
            let row = metrics.input_level(name).unwrap();
            assert_eq!(row.bands.len(), 1, "{name}");
            assert_eq!(row.bands[0].band, "80m", "{name}");
            assert_eq!(row.bands[0].history_minutes, 360, "{name}");
            assert_eq!(
                row.bands[0].warning.as_ref().map(|w| w.code.as_str()),
                Some("receiver_noise_limited"),
                "{name}"
            );
        }
    }

    #[test]
    fn floor_queue_holds_a_second_from_every_input() {
        // Every input's reading for one second survives, even beside an
        // unpaced file input that floods its own queue first.
        let n = manta_engine::MAX_INPUTS;
        let (metrics, names, observers) = live_inputs(n);
        let clocks = vec![FloorClock::single(1.0); n];
        let replay = vec![false; n];
        let (sink, rx) = floor_channel(None, observers.clone());
        let mut histories: Vec<_> = (0..n).map(|_| FloorHistory::default()).collect();
        for second in 1..=(FLOOR_QUEUE_SECONDS * n) as u64 {
            sink.publish(band_reading(0, second));
        }
        for input in 1..n {
            sink.publish(band_reading(input, 1));
        }
        drain_floor(
            &metrics,
            &names,
            &clocks,
            &replay,
            &observers,
            &mut histories,
            &rx,
        );
        for name in &names {
            assert_eq!(metrics.input_level(name).unwrap().bands.len(), 1, "{name}");
        }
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
    fn sdrconnect_settings_publish_the_reported_lna_state() {
        let metrics = Metrics::new();
        metrics.set_input_levels(InputLevelStatus {
            name: "sdrconnect".into(),
            available: true,
            clipping: ClippingStatus::measured(None),
            bands: vec![],
            settings: vec![],
        });
        let (tx, rx) = mpsc::sync_channel(2);
        let generation = std::sync::atomic::AtomicU64::new(1);
        tx.send((
            1,
            manta_input::sdrconnect::ReportedSettings { lna_state: Some(4) },
        ))
        .unwrap();
        publish_sdrconnect_settings(&metrics, "sdrconnect", &rx, &generation, &mut None);
        let row = metrics.input_level("sdrconnect").unwrap();
        assert_eq!(row.settings.len(), 1);
        assert_eq!(row.settings[0].name, "lna_state");
        assert_eq!(row.settings[0].value, serde_json::json!(4));
        assert_eq!(row.settings[0].provenance, "reported");
    }
    #[test]
    fn a_stale_generations_sdrconnect_report_is_dropped() {
        let metrics = Metrics::new();
        metrics.set_input_levels(InputLevelStatus {
            name: "sdrconnect".into(),
            available: true,
            clipping: ClippingStatus::measured(None),
            bands: vec![],
            settings: vec![],
        });
        let (tx, rx) = mpsc::sync_channel(2);
        let generation = std::sync::atomic::AtomicU64::new(2);
        tx.send((
            1,
            manta_input::sdrconnect::ReportedSettings { lna_state: Some(4) },
        ))
        .unwrap();
        publish_sdrconnect_settings(&metrics, "sdrconnect", &rx, &generation, &mut None);
        assert!(metrics
            .input_level("sdrconnect")
            .unwrap()
            .settings
            .is_empty());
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
