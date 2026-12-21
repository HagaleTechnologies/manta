//! Daily UTC receiver frequency sets and the live retune coordinator.
use crate::config::BandSet;
use crate::hpsdr_group::{MemberTuner, RetuneApplied};
use anyhow::Result;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Default)]
pub(crate) struct BandSets {
    pub sets: Vec<BandSet>,
}

impl BandSets {
    pub fn new(mut sets: Vec<BandSet>) -> Self {
        sets.sort_by_key(|set| set.at_minute);
        Self { sets }
    }

    pub fn active_at(&self, now: SystemTime) -> Option<&BandSet> {
        let minute = utc_minute(now);
        self.sets
            .iter()
            .rev()
            .find(|s| s.at_minute <= minute)
            .or_else(|| self.sets.last())
    }

    pub fn next_transition_after(&self, now: SystemTime) -> Option<SystemTime> {
        let day = now.duration_since(UNIX_EPOCH).ok()?.as_secs() / 86_400 * 86_400;
        self.sets
            .iter()
            .map(|s| UNIX_EPOCH + Duration::from_secs(day + u64::from(s.at_minute) * 60))
            .find(|t| *t > now)
            .or_else(|| {
                self.sets.first().map(|s| {
                    UNIX_EPOCH + Duration::from_secs(day + 86_400 + u64::from(s.at_minute) * 60)
                })
            })
    }
}

fn utc_minute(now: SystemTime) -> u16 {
    ((now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() % 86_400) / 60) as u16
}

pub(crate) trait Tune: Send + Sync {
    fn retune(&self, hz: f64) -> Result<RetuneApplied>;
}
impl Tune for MemberTuner {
    fn retune(&self, hz: f64) -> Result<RetuneApplied> {
        MemberTuner::retune(self, hz)
    }
}

struct Input {
    name: String,
    base: f64,
    current: f64,
    tuner: Option<Arc<dyn Tune>>,
    /// A retune returned `Deferred` and has not been applied yet.
    deferred: bool,
}
struct State {
    sets: BandSets,
    inputs: Vec<Input>,
    active: Option<String>,
}
#[cfg(test)]
type TunerInput = (String, f64, Option<Arc<dyn Tune>>);
type CurrentInput = (String, f64, f64, Option<Arc<dyn Tune>>);
pub(crate) struct Retuner(Mutex<State>);

impl Retuner {
    #[cfg(test)]
    pub fn new(sets: BandSets, inputs: Vec<TunerInput>, now: SystemTime) -> Self {
        let active = sets.active_at(now).map(|s| s.name.clone());
        let overrides = sets.active_at(now).map(|s| &s.receivers);
        let with_current = inputs
            .into_iter()
            .map(|(name, base, tuner)| {
                let current = overrides
                    .and_then(|o| o.get(&name))
                    .copied()
                    .unwrap_or(base);
                (name, base, current, tuner)
            })
            .collect();
        Self::new_with_current(sets, with_current, active)
    }
    pub fn new_with_current(
        sets: BandSets,
        inputs: Vec<CurrentInput>,
        active: Option<String>,
    ) -> Self {
        Self(Mutex::new(State {
            inputs: inputs
                .into_iter()
                .map(|(name, base, current, tuner)| Input {
                    name,
                    base,
                    current,
                    tuner,
                    deferred: false,
                })
                .collect(),
            sets,
            active,
        }))
    }
    pub fn log_startup(&self, now: SystemTime) {
        let state = self.0.lock().unwrap();
        if let Some(active) = state.sets.active_at(now) {
            let next = state.sets.next_transition_after(now).and_then(|time| {
                state
                    .sets
                    .active_at(time)
                    .map(|set| (set.name.clone(), utc_minute(time)))
            });
            if let Some((name, minute)) = next {
                tracing::info!(target: "manta::band_sets", "band set \"{}\" is in effect (since {:02}:{:02} UTC); \"{}\" takes over at {:02}:{:02} UTC", active.name, active.at_minute / 60, active.at_minute % 60, name, minute / 60, minute % 60);
            }
        }
    }
    pub fn names(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .inputs
            .iter()
            .map(|i| i.name.clone())
            .collect()
    }
    pub fn base_frequencies(&self) -> Vec<f64> {
        self.0
            .lock()
            .unwrap()
            .inputs
            .iter()
            .map(|i| i.base)
            .collect()
    }
    pub fn live_inputs(&self) -> Vec<bool> {
        self.0
            .lock()
            .unwrap()
            .inputs
            .iter()
            .map(|i| i.tuner.is_some())
            .collect()
    }
    /// Recording uses the registered source centre for inputs without a tuner.
    pub fn targets_at(&self, now: SystemTime) -> BTreeMap<String, f64> {
        let state = self.0.lock().unwrap();
        let overrides = state.sets.active_at(now).map(|s| &s.receivers);
        state
            .inputs
            .iter()
            .filter(|i| i.tuner.is_some())
            .map(|i| {
                let hz = overrides
                    .and_then(|o| o.get(&i.name))
                    .copied()
                    .unwrap_or(i.base);
                (i.name.clone(), hz)
            })
            .collect()
    }
    /// Installs a reloaded config and applies it under one lock, so the
    /// schedule thread cannot take the reload's retunes (and their report).
    pub fn replace_and_converge(
        &self,
        sets: BandSets,
        base: &[f64],
        now: SystemTime,
    ) -> Vec<(String, f64, f64)> {
        let mut state = self.0.lock().unwrap();
        state.sets = sets;
        for (i, hz) in state.inputs.iter_mut().zip(base) {
            i.base = *hz;
        }
        Self::converge_locked(&mut state, now)
    }
    pub fn converge(&self, now: SystemTime) -> Vec<(String, f64, f64)> {
        Self::converge_locked(&mut self.0.lock().unwrap(), now)
    }
    fn converge_locked(state: &mut State, now: SystemTime) -> Vec<(String, f64, f64)> {
        let active = state.sets.active_at(now);
        let new_name = active.map(|s| s.name.clone());
        let overrides: BTreeMap<String, f64> =
            active.map(|s| s.receivers.clone()).unwrap_or_default();
        let mut applied = Vec::new();
        for input in &mut state.inputs {
            let desired = overrides.get(&input.name).copied().unwrap_or(input.base);
            if desired == input.current {
                input.deferred = false;
                continue;
            }
            let Some(tuner) = &input.tuner else {
                continue;
            };
            match tuner.retune(desired) {
                Ok(RetuneApplied::Live) => {
                    if std::mem::take(&mut input.deferred) {
                        tracing::info!(target: "manta::band_sets", "input {}: radio reopened; retuned {} -> {} Hz", input.name, input.current, desired);
                    }
                    applied.push((input.name.clone(), input.current, desired));
                    input.current = desired;
                }
                Ok(RetuneApplied::AtReconnect) => {
                    input.deferred = false;
                    tracing::info!(target: "manta::band_sets", "input {}: radio is reconnecting; it reopens at {} Hz", input.name, desired);
                    applied.push((input.name.clone(), input.current, desired));
                    input.current = desired;
                }
                // A reopen is in flight: nothing changed, so a later
                // converge (the schedule thread's next tick) retries.
                Ok(RetuneApplied::Deferred) => {
                    if !std::mem::replace(&mut input.deferred, true) {
                        tracing::info!(target: "manta::band_sets", "input {}: radio is reopening; retune to {} Hz waits until it is open", input.name, desired);
                    }
                }
                Err(e) => {
                    tracing::warn!(target: "manta::band_sets", "input {}: retune to {} Hz failed: {e:#}; it stays at {} Hz", input.name, desired, input.current)
                }
            }
        }
        if new_name != state.active {
            if let Some(name) = &new_name {
                let minute = utc_minute(now);
                let changes = applied
                    .iter()
                    .map(|(n, a, b)| format!("{n} {a} -> {b} Hz"))
                    .collect::<Vec<_>>()
                    .join(", ");
                tracing::info!(target: "manta::band_sets", "band set \"{name}\" takes effect at {:02}:{:02} UTC: {changes}", minute / 60, minute % 60);
            }
            state.active = new_name;
        }
        applied
    }
}

pub(crate) fn spawn_schedule(
    retuner: Arc<Retuner>,
    chunks: Option<Arc<crate::chunk_recording::ChunkController>>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    std::thread::Builder::new()
        .name("manta-schedule".into())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let now = SystemTime::now();
                if let Some(chunks) = &chunks {
                    chunks.tick(now, &retuner.targets_at(now));
                }
                let retunes = retuner.converge(now);
                if let Some(chunks) = &chunks {
                    chunks.update_centres(&retunes);
                }
                let next = retuner.0.lock().unwrap().sets.next_transition_after(now);
                let sleep = next
                    .and_then(|time| time.duration_since(now).ok())
                    .unwrap_or(Duration::from_secs(1))
                    .min(Duration::from_secs(1));
                std::thread::sleep(sleep);
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn at(day: u64, minute: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(day * 86_400 + minute * 60)
    }
    /// Defers its first `n` retunes, as a radio whose reopen is in flight.
    struct Reopening(Mutex<usize>);
    impl Tune for Reopening {
        fn retune(&self, _hz: f64) -> Result<RetuneApplied> {
            let mut left = self.0.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                Ok(RetuneApplied::Deferred)
            } else {
                Ok(RetuneApplied::Live)
            }
        }
    }
    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Capture;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }
    #[test]
    fn a_deferred_retune_is_logged_once_and_again_when_applied() {
        let mut night = BTreeMap::new();
        night.insert("rx1".into(), 3_525_000.0);
        let sets = BandSets::new(vec![
            BandSet {
                name: "day".into(),
                at_minute: 420,
                receivers: BTreeMap::new(),
            },
            BandSet {
                name: "night".into(),
                at_minute: 1260,
                receivers: night,
            },
        ]);
        let tuner = Arc::new(Reopening(Mutex::new(3)));
        let retuner = Retuner::new(
            sets,
            vec![("rx1".into(), 14_025_000.0, Some(tuner as Arc<dyn Tune>))],
            at(5, 1200),
        );
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sub = tracing_subscriber::fmt()
            .with_writer(Capture(buf.clone()))
            .with_ansi(false)
            .finish();
        let applied = tracing::subscriber::with_default(sub, || {
            (0..4)
                .map(|_| retuner.converge(at(5, 1260)))
                .collect::<Vec<_>>()
        });
        assert!(applied[..3].iter().all(Vec::is_empty));
        assert_eq!(
            applied[3],
            vec![("rx1".to_string(), 14_025_000.0, 3_525_000.0)]
        );
        let log = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert_eq!(log.matches("waits until it is open").count(), 1, "{log}");
        assert_eq!(
            log.matches("radio reopened; retuned 14025000 -> 3525000 Hz")
                .count(),
            1,
            "{log}"
        );
    }
    struct Fake(Mutex<Vec<f64>>, bool);
    impl Tune for Fake {
        fn retune(&self, hz: f64) -> Result<RetuneApplied> {
            self.0.lock().unwrap().push(hz);
            if self.1 {
                anyhow::bail!("radio offline")
            } else {
                Ok(RetuneApplied::Live)
            }
        }
    }
    fn switcher(fail: bool) -> (Retuner, Arc<Fake>) {
        let mut night = BTreeMap::new();
        night.insert("rx1".into(), 3_525_000.0);
        let sets = BandSets::new(vec![
            BandSet {
                name: "day".into(),
                at_minute: 420,
                receivers: BTreeMap::new(),
            },
            BandSet {
                name: "night".into(),
                at_minute: 1260,
                receivers: night,
            },
        ]);
        let fake = Arc::new(Fake(Mutex::new(Vec::new()), fail));
        let inputs = vec![
            (
                "rx1".into(),
                14_025_000.0,
                Some(fake.clone() as Arc<dyn Tune>),
            ),
            ("rx2".into(), 7_025_000.0, None),
        ];
        (Retuner::new(sets, inputs, at(5, 1200)), fake)
    }
    #[test]
    fn the_last_set_of_the_day_carries_past_midnight() {
        let (retuner, _) = switcher(false);
        assert_eq!(
            retuner.targets_at(at(6, 180)),
            BTreeMap::from([("rx1".into(), 3_525_000.0)])
        );
    }
    #[test]
    fn a_switch_retunes_only_receivers_whose_frequency_changes() {
        let (retuner, fake) = switcher(false);
        assert_eq!(retuner.converge(at(5, 1260)).len(), 1);
        assert!(retuner.converge(at(5, 1261)).is_empty());
        assert_eq!(*fake.0.lock().unwrap(), vec![3_525_000.0]);
    }
    #[test]
    fn startup_opens_on_the_set_in_effect() {
        let (retuner, fake) = switcher(false);
        assert_eq!(
            retuner.targets_at(at(5, 1200)),
            BTreeMap::from([("rx1".into(), 14_025_000.0)])
        );
        assert!(retuner.converge(at(5, 1200)).is_empty());
        assert!(fake.0.lock().unwrap().is_empty());
    }
    #[test]
    fn a_failed_retune_is_logged_and_the_frequency_kept() {
        let (retuner, fake) = switcher(true);
        assert!(retuner.converge(at(5, 1260)).is_empty());
        assert!(retuner.converge(at(5, 1260)).is_empty());
        assert_eq!(*fake.0.lock().unwrap(), vec![3_525_000.0, 3_525_000.0]);
    }
    #[test]
    fn a_reload_reports_the_retune_it_installs() {
        let (retuner, fake) = switcher(false);
        let sets = retuner.0.lock().unwrap().sets.clone();
        // The schedule thread's next converge must find nothing left to take.
        assert_eq!(
            retuner.replace_and_converge(sets, &[21_025_000.0, 7_025_000.0], at(5, 1200)),
            vec![("rx1".to_string(), 14_025_000.0, 21_025_000.0)]
        );
        assert!(retuner.converge(at(5, 1200)).is_empty());
        assert_eq!(*fake.0.lock().unwrap(), vec![21_025_000.0]);
    }
    #[test]
    fn the_night_set_takes_over_at_exactly_21_00_utc() {
        let sets = BandSets::new(vec![
            BandSet {
                name: "night".into(),
                at_minute: 1260,
                receivers: BTreeMap::new(),
            },
            BandSet {
                name: "day".into(),
                at_minute: 420,
                receivers: BTreeMap::new(),
            },
        ]);
        assert_eq!(sets.active_at(at(5, 1259)).unwrap().name, "day");
        assert_eq!(sets.active_at(at(5, 1260)).unwrap().name, "night");
        assert_eq!(sets.active_at(at(6, 180)).unwrap().name, "night");
        assert_eq!(sets.next_transition_after(at(5, 1259)), Some(at(5, 1260)));
    }
}
