//! UTC chunk planning and ranked selection for scheduled IQ recording.
use crate::config::RecordingConfig;
use manta_input::recording::{ChunkCommand, ChunkControl, ChunkExtra, When};
use manta_input::recording_format::{ChunkInfo, MetadataRecord};
use manta_server::band::band_for_freq_hz;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Candidate {
    pub input: String,
    pub band: String,
    pub center_freq_hz: f64,
    pub spots_previous_period: u64,
    pub recorded_seconds_window: f64,
    pub rank: usize,
    pub chosen: bool,
    pub reason: String,
    pub summary: String,
}

pub(crate) fn select(candidates: &mut [Candidate], max_bands: usize, contest: &[String]) {
    candidates.sort_by(|a, b| {
        let ca = contest.contains(&a.band);
        let cb = contest.contains(&b.band);
        cb.cmp(&ca)
            .then_with(|| b.spots_previous_period.cmp(&a.spots_previous_period))
            .then_with(|| {
                a.recorded_seconds_window
                    .total_cmp(&b.recorded_seconds_window)
            })
    });
    let best_out = candidates.get(max_bands).cloned();
    let total = candidates.len();
    for (i, candidate) in candidates.iter_mut().enumerate() {
        candidate.rank = i + 1;
        candidate.chosen = i < max_bands;
        candidate.reason = if max_bands >= total {
            "all"
        } else if contest.contains(&candidate.band)
            && best_out
                .as_ref()
                .is_some_and(|b| !contest.contains(&b.band))
        {
            "contest"
        } else if best_out
            .as_ref()
            .is_some_and(|b| candidate.spots_previous_period != b.spots_previous_period)
        {
            "activity"
        } else if best_out
            .as_ref()
            .is_some_and(|b| candidate.recorded_seconds_window != b.recorded_seconds_window)
        {
            "least_recorded"
        } else {
            "order"
        }
        .into();
        candidate.summary = match candidate.reason.as_str() {
            "contest" => format!("{} is a listed contest band", candidate.band),
            "activity" => format!(
                "{} spots on {} in the previous period",
                candidate.spots_previous_period, candidate.band
            ),
            "least_recorded" => format!(
                "{:.1} h recorded on {} in the window",
                candidate.recorded_seconds_window / 3600.0,
                candidate.band
            ),
            "all" => "every input fits within max_bands".into(),
            _ => "config order broke the tie".into(),
        };
    }
}

#[derive(Default)]
pub(crate) struct BandActivity(Mutex<BTreeMap<String, u64>>);
impl BandActivity {
    pub fn record(&self, hz: f64) {
        let band = band_for_freq_hz(hz);
        *self.0.lock().unwrap().entry(band.into()).or_default() += 1;
    }
    pub fn drain(&self) -> BTreeMap<String, u64> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

pub(crate) struct Ledger;
impl Ledger {
    #[cfg(test)]
    pub fn seconds(dir: &Path, now: SystemTime, days: u32) -> BTreeMap<String, f64> {
        Self::seconds_and_paths(dir, now, days).0
    }
    /// The totals and the metadata paths they counted.
    pub fn seconds_and_paths(
        dir: &Path,
        now: SystemTime,
        days: u32,
    ) -> (BTreeMap<String, f64>, BTreeSet<PathBuf>) {
        let mut totals = BTreeMap::new();
        let mut counted = BTreeSet::new();
        let start = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(u64::from(days) * 86_400);
        let Ok(dates) = std::fs::read_dir(dir) else {
            return (totals, counted);
        };
        for date in dates.flatten() {
            let Ok(files) = std::fs::read_dir(date.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if !path.to_string_lossy().ends_with(".cf32.meta.jsonl") {
                    continue;
                }
                let Ok(content) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let mut header = None;
                let mut samples = None;
                for line in content.lines() {
                    match serde_json::from_str::<MetadataRecord>(line) {
                        Ok(MetadataRecord::Header(h)) => header = Some(h),
                        Ok(MetadataRecord::End { sample_count, .. }) => {
                            samples = Some(sample_count)
                        }
                        _ => {}
                    }
                }
                if let (Some(h), Some(n)) = (header, samples) {
                    if h.start_unix_seconds < start as i64
                        || h.start_unix_seconds
                            > now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
                    {
                        continue;
                    }
                    let band = h
                        .band
                        .unwrap_or_else(|| band_for_freq_hz(h.center_freq_hz).into());
                    *totals.entry(band).or_default() += n as f64 / h.sample_rate_hz;
                    counted.insert(path);
                }
            }
        }
        (totals, counted)
    }
}

fn utc_parts(t: SystemTime) -> (i64, u32, u32, u32, u32) {
    let secs = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32)
}
fn stamp(t: SystemTime) -> (String, String, String) {
    let (y, m, d, h, min) = utc_parts(t);
    (
        format!("{y:04}{m:02}{d:02}"),
        format!("{h:02}{min:02}"),
        format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:00Z"),
    )
}
pub(crate) fn chunk_path(dir: &Path, input: &str, at: SystemTime) -> anyhow::Result<PathBuf> {
    let (day, hhmm, _) = stamp(at);
    let folder = dir.join(day);
    std::fs::create_dir_all(&folder)?;
    for suffix in 1..=99 {
        let name = if suffix == 1 {
            format!("{input}_{hhmm}.cf32")
        } else {
            format!("{input}_{hhmm}-{suffix}.cf32")
        };
        let path = folder.join(name);
        if !path.exists() && !path.with_extension("cf32.meta.jsonl").exists() {
            return Ok(path);
        }
    }
    anyhow::bail!("all 99 chunk names already exist for {input} at {hhmm}")
}

const FREE_SPACE_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const BYTES_PER_GB: u64 = 1_000_000_000;
pub(crate) type FreeSpaceProbe = Arc<dyn Fn(&Path) -> std::io::Result<u64> + Send + Sync>;

#[derive(Clone, Serialize)]
struct PauseRecord {
    reason: &'static str,
    at_utc: String,
    free_bytes: u64,
    min_free_gb: u64,
}
#[derive(Clone, Serialize)]
struct Selection {
    chunk_start_utc: String,
    chunk_minutes: u32,
    started_by: String,
    max_bands: usize,
    contest_bands: Vec<String>,
    window_days: u32,
    candidates: Vec<Candidate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    paused: Option<PauseRecord>,
}
#[derive(Default)]
struct SpaceState {
    pause: Option<PauseRecord>,
    last_check: Option<SystemTime>,
    read_failed: bool,
    current: Option<(PathBuf, Selection)>,
}
fn publish_selection(path: &Path, selection: &Selection) -> anyhow::Result<()> {
    let partial = path.with_extension("json.partial");
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&partial, serde_json::to_vec_pretty(selection)?)?;
    std::fs::rename(&partial, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&partial);
    })?;
    Ok(())
}
fn exact_stamp(now: SystemTime) -> String {
    let (_, _, minute) = stamp(now);
    let second = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() % 60;
    minute.replace(":00Z", &format!(":{second:02}Z"))
}
fn tenths_gb(bytes: u64) -> String {
    let tenths = bytes / 100_000_000;
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// A closed chunk whose writer a finisher thread is still collecting.
type Finishing = (manta_input::RecordingHeader, u64, PathBuf);

pub(crate) struct ChunkController {
    config: Mutex<RecordingConfig>,
    inputs: Mutex<Vec<(String, f64, ChunkControl)>>,
    order: Vec<String>,
    activity: BandActivity,
    last_chunk: Mutex<Option<u64>>,
    /// Locked before `inputs`; held by `plan` across its ledger read.
    finishing: Arc<Mutex<Vec<Finishing>>>,
    probe: FreeSpaceProbe,
    space: Mutex<SpaceState>,
}
impl ChunkController {
    pub fn new(config: RecordingConfig, order: Vec<String>) -> Self {
        Self::build(config, order, Arc::new(crate::free_space::available_bytes))
    }
    #[cfg(test)]
    pub(crate) fn with_probe(
        config: RecordingConfig,
        order: Vec<String>,
        probe: FreeSpaceProbe,
    ) -> Self {
        Self::build(config, order, probe)
    }
    fn build(config: RecordingConfig, order: Vec<String>, probe: FreeSpaceProbe) -> Self {
        Self {
            config: Mutex::new(config),
            inputs: Mutex::new(Vec::new()),
            order,
            activity: BandActivity::default(),
            last_chunk: Mutex::new(None),
            finishing: Arc::default(),
            probe,
            space: Mutex::new(SpaceState::default()),
        }
    }
    pub fn register(&self, name: String, hz: f64, control: ChunkControl) {
        let mut inputs = self.inputs.lock().unwrap();
        inputs.push((name, hz, control));
        inputs.sort_by_key(|(name, _, _)| {
            self.order
                .iter()
                .position(|entry| entry == name)
                .unwrap_or(usize::MAX)
        });
    }
    pub fn update_centres(&self, retunes: &[(String, f64, f64)]) {
        let mut inputs = self.inputs.lock().unwrap();
        for (name, _, new) in retunes {
            if let Some((_, current, _)) = inputs.iter_mut().find(|(input, _, _)| input == name) {
                *current = *new;
            }
        }
    }
    pub fn record(&self, hz: f64) {
        self.activity.record(hz);
    }
    pub fn policy(&self) -> RecordingConfig {
        self.config.lock().unwrap().clone()
    }
    pub fn update(&self, max_bands: usize, contest_bands: Vec<String>, min_free_gb: u64) {
        let mut config = self.config.lock().unwrap();
        config.max_bands = max_bands;
        config.contest_bands = contest_bands;
        config.min_free_gb = min_free_gb;
    }
    pub fn tick(&self, now: SystemTime, target: &BTreeMap<String, f64>) {
        let config = self.policy();
        let minute = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / 60;
        let chunk = minute / u64::from(config.chunk_minutes);
        let mut last = self.last_chunk.lock().unwrap();
        if *last == Some(chunk) {
            self.check_space(now, &config, false);
            self.reap();
            return;
        }
        let started_by = if last.is_none() {
            "startup"
        } else {
            "boundary"
        };
        *last = Some(chunk);
        drop(last);
        self.check_space(now, &config, true);
        if let Err(e) = self.plan(now, started_by, target) {
            tracing::warn!(target: "manta::chunk_recording", "recording chunk plan failed: {e:#}");
        }
        self.reap();
    }
    fn check_space(&self, now: SystemTime, config: &RecordingConfig, boundary: bool) {
        let due = {
            let state = self.space.lock().unwrap();
            config.min_free_gb != 0
                && (boundary
                    || (state.pause.is_none()
                        && state.last_check.is_none_or(|last| {
                            now.duration_since(last)
                                .map_or(true, |elapsed| elapsed >= FREE_SPACE_CHECK_INTERVAL)
                        })))
        };
        if config.min_free_gb == 0 {
            let mut state = self.space.lock().unwrap();
            if boundary && state.pause.take().is_some() {
                tracing::info!(target: "manta::chunk_recording", "recording resumed: min_free_gb is 0, so free space is not checked");
            }
            state.last_check = None;
            state.read_failed = false;
            return;
        }
        if !due {
            return;
        }
        let reading = (self.probe)(&config.dir);
        let mut state = self.space.lock().unwrap();
        state.last_check = Some(now);
        let mut rewrite = None;
        match reading {
            Err(error) => {
                if !state.read_failed {
                    tracing::warn!(target: "manta::chunk_recording", "cannot read free space in {}: {error}; recording stays as it is until a later check can read it", config.dir.display());
                }
                state.read_failed = true;
            }
            Ok(bytes) => {
                state.read_failed = false;
                if bytes < config.min_free_gb * BYTES_PER_GB {
                    if state.pause.is_none() {
                        tracing::warn!(target: "manta::chunk_recording", "recording paused: {} has {} GB free, below the {} GB min_free_gb floor; open chunks are closed and none starts until a chunk boundary finds {} GB free (min_free_gb = 0 turns the check off)", config.dir.display(), tenths_gb(bytes), config.min_free_gb, config.min_free_gb);
                    }
                    state.pause = Some(PauseRecord {
                        reason: "low_disk_space",
                        at_utc: exact_stamp(now),
                        free_bytes: bytes,
                        min_free_gb: config.min_free_gb,
                    });
                    if !boundary {
                        let pause = state.pause.clone();
                        if let Some((path, selection)) = &mut state.current {
                            selection.paused = pause;
                            rewrite = Some((path.clone(), selection.clone()));
                        }
                    }
                } else if boundary && state.pause.take().is_some() {
                    tracing::info!(target: "manta::chunk_recording", "recording resumed: {} has {} GB free, at or above the {} GB min_free_gb floor", config.dir.display(), tenths_gb(bytes), config.min_free_gb);
                }
            }
        }
        let stop = !boundary && state.pause.is_some();
        drop(state);
        if stop {
            for (_, _, control) in self.inputs.lock().unwrap().iter() {
                control.post(ChunkCommand::Stop { when: When::Now });
            }
        }
        if let Some((path, selection)) = rewrite {
            if let Err(error) = publish_selection(&path, &selection) {
                tracing::warn!(target: "manta::chunk_recording", "the pause could not be recorded in {}: {error}", path.display());
            }
        }
    }
    pub fn plan(
        &self,
        now: SystemTime,
        started_by: &str,
        target: &BTreeMap<String, f64>,
    ) -> anyhow::Result<()> {
        let config = self.policy();
        let pause = {
            let mut space = self.space.lock().unwrap();
            // Only this chunk's successful publication can be annotated.
            space.current = None;
            space.pause.clone()
        };
        let activity = self.activity.drain();
        // A finisher removes its entry only after publishing, under this
        // lock: each closed chunk is in the ledger or in a list, not both.
        let finishing = self.finishing.lock().unwrap();
        let (mut history, published) =
            Ledger::seconds_and_paths(&config.dir, now, config.history_days);
        let inputs = self.inputs.lock().unwrap();
        let cutoff = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(u64::from(config.history_days) * 86_400);
        let unpublished =
            |(_, _, path): &Finishing| !published.contains(&manta_input::metadata_path(path));
        let finished = finishing
            .iter()
            .filter(|entry| unpublished(entry))
            .map(|(header, samples, _)| (header.clone(), *samples))
            .collect::<Vec<_>>();
        drop(finishing);
        let mut counted = Vec::new();
        for (_, _, control) in inputs.iter() {
            // A closed chunk counts here until the ledger has read its
            // published metadata, so it is counted exactly once.
            let (open, closed) = control.recorded_chunks();
            let closed = closed
                .into_iter()
                .filter(unpublished)
                .map(|(header, samples, _)| (header, samples));
            counted.extend(open.into_iter().chain(closed));
        }
        for (header, samples) in counted.into_iter().chain(finished) {
            if header.start_unix_seconds >= cutoff as i64 && header.sample_rate_hz > 0.0 {
                let band = header
                    .band
                    .unwrap_or_else(|| band_for_freq_hz(header.center_freq_hz).into());
                *history.entry(band).or_default() += samples as f64 / header.sample_rate_hz;
            }
        }
        if inputs.is_empty() {
            return Ok(());
        }
        let mut candidates = inputs
            .iter()
            .map(|(name, old, _)| {
                let center = target.get(name).copied().unwrap_or(*old);
                let band = band_for_freq_hz(center).to_string();
                Candidate {
                    input: name.clone(),
                    band: band.clone(),
                    center_freq_hz: center,
                    spots_previous_period: *activity.get(&band).unwrap_or(&0),
                    recorded_seconds_window: *history.get(&band).unwrap_or(&0.0),
                    rank: 0,
                    chosen: false,
                    reason: String::new(),
                    summary: String::new(),
                }
            })
            .collect::<Vec<_>>();
        select(&mut candidates, config.max_bands, &config.contest_bands);
        if pause.is_some() {
            for candidate in &mut candidates {
                candidate.chosen = false;
            }
        }
        let (day, hhmm, iso) = stamp(now);
        let selection = Selection {
            chunk_start_utc: iso.clone(),
            chunk_minutes: config.chunk_minutes,
            started_by: started_by.into(),
            max_bands: config.max_bands,
            contest_bands: config.contest_bands.clone(),
            window_days: config.history_days,
            candidates: candidates.clone(),
            paused: pause.clone(),
        };
        let folder = config.dir.join(day);
        let path = folder.join(format!("selection_{hhmm}.json"));
        if let Err(e) = publish_selection(&path, &selection) {
            for (_, _, control) in inputs.iter() {
                control.post(ChunkCommand::Stop { when: When::Now });
            }
            return Err(e);
        }
        drop(inputs);
        self.space.lock().unwrap().current = Some((path, selection));
        let inputs = self.inputs.lock().unwrap();
        if pause.is_some() {
            for (_, _, control) in inputs.iter() {
                control.post(ChunkCommand::Stop { when: When::Now });
            }
            return Ok(());
        }
        let chosen = candidates
            .iter()
            .filter(|c| c.chosen)
            .map(|c| format!("{} ({}: {})", c.input, c.reason, c.summary))
            .collect::<Vec<_>>()
            .join(", ");
        let excluded = candidates
            .iter()
            .filter(|c| !c.chosen)
            .map(|c| c.input.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        tracing::info!(target: "manta::chunk_recording", "recording chunk {iso} ({started_by}): {chosen}; not recording {excluded}");
        for (name, old, control) in inputs.iter() {
            let c = candidates.iter().find(|c| &c.input == name).unwrap();
            // The tuner can accept a change before the source reports
            // samples at that centre. Check the actual centre on starts
            // even when the controller already has the requested value.
            let when = if c.center_freq_hz != *old || (c.chosen && target.contains_key(name)) {
                When::CentreIs {
                    hz: c.center_freq_hz,
                    give_up_after: Duration::from_secs(2),
                }
            } else {
                When::Now
            };
            if c.chosen {
                // One input's naming failure stops only that input; every
                // other input still gets its command for this chunk.
                let path = match chunk_path(&config.dir, name, now) {
                    Ok(path) => path,
                    Err(e) => {
                        tracing::warn!(target: "manta::chunk_recording", "input {name}: recording chunk could not be named: {e:#}; it records nothing until the next chunk");
                        control.post(ChunkCommand::Stop { when });
                        continue;
                    }
                };
                control.post(ChunkCommand::Start {
                    path,
                    extra: Box::new(ChunkExtra {
                        input: name.clone(),
                        band: c.band.clone(),
                        chunk: ChunkInfo {
                            started_by: started_by.into(),
                            chunk_start_utc: iso.clone(),
                            chunk_minutes: config.chunk_minutes,
                            reason: c.reason.clone(),
                            rank: c.rank,
                            of: candidates.len(),
                            max_bands: config.max_bands,
                            spots_previous_period: c.spots_previous_period,
                            previous_period_s: u64::from(config.chunk_minutes) * 60,
                            recorded_seconds_window: c.recorded_seconds_window,
                            window_days: config.history_days,
                            contest_bands: config.contest_bands.clone(),
                            summary: c.summary.clone(),
                        },
                    }),
                    when,
                });
            } else {
                control.post(ChunkCommand::Stop { when });
            }
        }
        Ok(())
    }
    /// Hands closed chunks to finisher threads, so a slow writer never
    /// holds up the schedule thread's next plan or retune.
    pub fn reap(&self) {
        let mut finishing = self.finishing.lock().unwrap();
        for (_, _, control) in self.inputs.lock().unwrap().iter() {
            for closed in control.take_closed() {
                let path = closed.handle.path().to_path_buf();
                finishing.push((closed.header, closed.samples, path.clone()));
                let list = Arc::clone(&self.finishing);
                let entry = path.clone();
                let handle = closed.handle;
                let spawned = std::thread::Builder::new()
                    .name("manta-chunk-finish".into())
                    .spawn(move || {
                        crate::recording::discard_empty_recording(
                            handle,
                            std::time::Instant::now() + Duration::from_secs(30),
                        );
                        list.lock().unwrap().retain(|(_, _, p)| p != &entry);
                    });
                if let Err(e) = spawned {
                    // The dropped handle closes its queue; the writer still
                    // publishes, and the ledger counts it from then on.
                    finishing.retain(|(_, _, p)| p != &path);
                    tracing::warn!(target: "manta::chunk_recording", "IQ chunk {} is finishing without a finisher thread: {e}", path.display());
                }
            }
        }
    }
    /// Waits until every finisher thread `reap` started is done, or `until`.
    pub fn wait_finishing(&self, until: std::time::Instant) {
        while !self.finishing.lock().unwrap().is_empty() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    /// Closes every chunk at shutdown and returns their handles, for the
    /// caller to finish by the run's shared recording deadline.
    pub fn close_all(&self) -> Vec<manta_input::RecordingHandle> {
        self.inputs
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, _, control)| control.close_all())
            .collect()
    }
    pub fn namer(&self) -> manta_input::ChunkNamer {
        let dir = self.config.lock().unwrap().dir.clone();
        Arc::new(move |input, hz| {
            Ok((
                chunk_path(&dir, input, SystemTime::now())?,
                band_for_freq_hz(hz).into(),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manta_input::IqSource;
    fn candidate(input: &str, band: &str, spots: u64, recorded: f64) -> Candidate {
        Candidate {
            input: input.into(),
            band: band.into(),
            center_freq_hz: 7_025_000.0,
            spots_previous_period: spots,
            recorded_seconds_window: recorded,
            rank: 0,
            chosen: false,
            reason: String::new(),
            summary: String::new(),
        }
    }
    #[test]
    fn select_records_every_input_when_max_bands_covers_them() {
        let mut c = vec![
            candidate("rx1", "40m", 0, 0.0),
            candidate("rx2", "20m", 4, 3.0),
        ];
        select(&mut c, 8, &[]);
        assert!(c.iter().all(|c| c.chosen && c.reason == "all"));
    }
    #[test]
    fn select_reason_names_the_key_that_beat_the_best_band_left_out() {
        let mut c = vec![
            candidate("contest", "10m", 0, 100.0),
            candidate("busy", "20m", 10, 100.0),
            candidate("quiet", "40m", 0, 0.0),
        ];
        select(&mut c, 1, &["10m".into()]);
        assert_eq!(c[0].reason, "contest");
        select(&mut c, 2, &[]);
        assert_eq!(c[0].reason, "activity");
        let mut c = vec![candidate("a", "20m", 0, 1.0), candidate("b", "40m", 0, 2.0)];
        select(&mut c, 1, &[]);
        assert_eq!(c[0].reason, "least_recorded");
        let mut c = vec![candidate("a", "20m", 0, 0.0), candidate("b", "40m", 0, 0.0)];
        select(&mut c, 1, &[]);
        assert_eq!(c[0].reason, "order");
    }
    #[test]
    fn contest_bands_beyond_max_bands_fall_to_the_activity_order() {
        let mut c = vec![
            candidate("a", "10m", 1, 0.0),
            candidate("b", "40m", 10, 0.0),
            candidate("c", "20m", 5, 0.0),
        ];
        select(&mut c, 1, &["10m".into(), "40m".into()]);
        assert_eq!(c[0].input, "b");
        assert_eq!(c.iter().filter(|c| c.chosen).count(), 1);
    }
    #[test]
    fn chunk_paths_never_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let first = chunk_path(dir.path(), "rx1", now).unwrap();
        std::fs::write(&first, b"").unwrap();
        let second = chunk_path(dir.path(), "rx1", now).unwrap();
        assert!(second.to_string_lossy().ends_with("-2.cf32"));
        std::fs::write(&second, b"").unwrap();
        let third = chunk_path(dir.path(), "rx1", now).unwrap();
        assert!(third.to_string_lossy().ends_with("-3.cf32"));
    }
    fn seed(dir: &Path, name: &str, start: i64, center: f64, band: Option<&str>) {
        let path = dir.join(format!("{name}.cf32.meta.jsonl"));
        let header = manta_input::recording_format::RecordingHeader {
            schema: "manta-iq.v1".into(),
            sample_format: "cf32_le".into(),
            sample_rate_hz: 48_000.0,
            center_freq_hz: center,
            start_unix_seconds: start,
            start_nanoseconds: 0,
            rf_passband_hz: [-24_000.0, 24_000.0],
            trusted_band_hz: None,
            analytic_guard_hz: 0.0,
            iq_swapped: false,
            input: None,
            band: band.map(str::to_string),
            chunk: None,
        };
        let body = format!(
            "{}{}",
            MetadataRecord::Header(header).to_line(),
            MetadataRecord::End {
                sample_count: 48_000,
                reason: manta_input::recording_format::EndReason::Stopped
            }
            .to_line()
        );
        std::fs::write(path, body).unwrap();
    }
    #[test]
    fn ledger_counts_only_the_trailing_window() {
        let dir = tempfile::tempdir().unwrap();
        let day = dir.path().join("20260101");
        std::fs::create_dir(&day).unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let epoch = now.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        seed(&day, "old", epoch - 8 * 86_400, 7_025_000.0, Some("40m"));
        seed(&day, "recent", epoch - 6 * 86_400, 7_025_000.0, Some("40m"));
        assert_eq!(Ledger::seconds(dir.path(), now, 7).get("40m"), Some(&1.0));
    }
    #[test]
    fn ledger_reads_band_from_header_or_centre() {
        let dir = tempfile::tempdir().unwrap();
        let day = dir.path().join("20260101");
        std::fs::create_dir(&day).unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let epoch = now.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        seed(&day, "with", epoch - 60, 14_025_000.0, Some("40m"));
        seed(&day, "without", epoch - 60, 14_025_000.0, None);
        let totals = Ledger::seconds(dir.path(), now, 7);
        assert_eq!(totals.get("40m"), Some(&1.0));
        assert_eq!(totals.get("20m"), Some(&1.0));
    }
    fn finish_all(handles: Vec<manta_input::RecordingHandle>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        for handle in handles {
            crate::recording::discard_empty_recording(handle, deadline);
        }
    }
    struct Script {
        centres: Vec<f64>,
        pos: usize,
    }
    impl manta_input::IqSource for Script {
        fn sample_rate(&self) -> f64 {
            1000.0
        }
        fn center_freq_hz(&self) -> f64 {
            self.centres[self.pos.min(self.centres.len() - 1)]
        }
        fn read(&mut self, buf: &mut [num_complex::Complex32]) -> anyhow::Result<usize> {
            if self.pos + 1 >= self.centres.len() {
                return Ok(0);
            }
            self.pos += 1;
            buf[0] = num_complex::Complex32::new(self.pos as f32, 0.0);
            Ok(1)
        }
    }
    fn controls(
        dir: &Path,
        count: usize,
        max: usize,
        target: Option<f64>,
    ) -> (
        ChunkController,
        Vec<(manta_input::ChunkedRecordingSource<Script>, ChunkControl)>,
    ) {
        let config = RecordingConfig {
            dir: dir.into(),
            max_bands: max,
            chunk_minutes: 1,
            history_days: 7,
            contest_bands: vec!["40m".into()],
            min_free_gb: 0,
        };
        let names = (0..count).map(|i| format!("rx{i}")).collect::<Vec<_>>();
        let controller = ChunkController::new(config, names.clone());
        let mut sources = Vec::new();
        for (i, name) in names.into_iter().enumerate() {
            let hz = if i == 0 {
                7_025_000.0
            } else {
                14_025_000.0 + (i as f64) * 1000.0
            };
            let (source, control) = manta_input::start_chunked_recording(
                Box::new(Script {
                    centres: vec![hz, hz, if i == 0 { target.unwrap_or(hz) } else { hz }],
                    pos: 0,
                }),
                UNIX_EPOCH + Duration::from_secs(1_800_000_000),
                None,
                controller.namer(),
            );
            controller.register(name, hz, control.clone());
            sources.push((source, control));
        }
        (controller, sources)
    }
    #[test]
    fn one_input_rotates_on_utc_hour_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let controller = ChunkController::new(
            RecordingConfig {
                dir: dir.path().into(),
                max_bands: 1,
                chunk_minutes: 60,
                history_days: 7,
                contest_bands: vec![],
                min_free_gb: 0,
            },
            vec!["rx1".into()],
        );
        let hz = 14_050_000.0;
        let start = UNIX_EPOCH + Duration::from_secs(1_798_497_420);
        let (mut source, control) = manta_input::start_chunked_recording(
            Box::new(Script {
                centres: vec![hz; 5],
                pos: 0,
            }),
            start,
            None,
            controller.namer(),
        );
        controller.register("rx1".into(), hz, control);
        let mut buf = [num_complex::Complex32::default(); 2];
        for (at, cause, hhmm) in [
            (start, "startup", "2237"),
            (
                UNIX_EPOCH + Duration::from_secs(1_798_498_800),
                "boundary",
                "2300",
            ),
            (
                UNIX_EPOCH + Duration::from_secs(1_798_502_400),
                "boundary",
                "0000",
            ),
        ] {
            controller.plan(at, cause, &BTreeMap::new()).unwrap();
            assert_eq!(source.read(&mut buf).unwrap(), 1);
            let folder = dir.path().join(stamp(at).0);
            let selection: serde_json::Value = serde_json::from_slice(
                &std::fs::read(folder.join(format!("selection_{hhmm}.json"))).unwrap(),
            )
            .unwrap();
            assert_eq!(selection["candidates"][0]["input"], "rx1");
            assert_eq!(selection["candidates"][0]["reason"], "all");
        }
        finish_all(controller.close_all());
        for (day, hhmm) in [
            ("20261228", "2237"),
            ("20261228", "2300"),
            ("20261229", "0000"),
        ] {
            let path = dir.path().join(day).join(format!("rx1_{hhmm}.cf32"));
            let summary = manta_input::read_recording_summary(&path).unwrap();
            assert!(summary.sample_count > 0);
            assert_eq!(
                std::fs::metadata(&path).unwrap().len(),
                summary.sample_count * 8
            );
            assert_eq!(summary.header.input.as_deref(), Some("rx1"));
            assert_eq!(summary.header.center_freq_hz, hz);
            assert_eq!(
                summary.header.chunk.unwrap().started_by,
                if hhmm == "2237" {
                    "startup"
                } else {
                    "boundary"
                }
            );
        }
        let first = dir.path().join("20261228/rx1_2237.cf32");
        let original = std::fs::read(&first).unwrap();
        let second = chunk_path(dir.path(), "rx1", start).unwrap();
        assert!(second.ends_with("rx1_2237-2.cf32"));
        assert_eq!(std::fs::read(first).unwrap(), original);
    }
    #[test]
    fn a_boundary_records_four_of_eight_and_writes_the_selection_file() {
        let dir = tempfile::tempdir().unwrap();
        let (controller, mut sources) = controls(dir.path(), 8, 4, None);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        controller.plan(now, "boundary", &BTreeMap::new()).unwrap();
        let (_, hhmm, _) = stamp(now);
        let path = dir
            .path()
            .join(stamp(now).0)
            .join(format!("selection_{hhmm}.json"));
        let selection: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(selection["candidates"].as_array().unwrap().len(), 8);
        assert!(selection.get("paused").is_none());
        let mut buf = [num_complex::Complex32::new(0.0, 0.0); 2];
        for (source, _) in &mut sources {
            source.read(&mut buf).unwrap();
        }
        let chosen = sources
            .iter()
            .filter(|(_, control)| control.open_chunk().is_some())
            .count();
        assert_eq!(chosen, 4);
        assert_eq!(
            selection["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| c["chosen"] == true)
                .count(),
            4
        );
        finish_all(controller.close_all());
    }
    #[test]
    fn fixed_inputs_are_ranked_and_recorded_at_their_registered_centres() {
        let dir = tempfile::tempdir().unwrap();
        let (controller, mut sources) = controls(dir.path(), 2, 1, None);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let retuner = crate::band_sets::Retuner::new_with_current(
            Default::default(),
            vec![
                ("rx0".into(), 0.0, 0.0, None),
                ("rx1".into(), 0.0, 0.0, None),
            ],
            None,
        );
        let targets = retuner.targets_at(now);
        controller.record(14_026_000.0);
        controller.plan(now, "boundary", &targets).unwrap();

        let (day, hhmm, _) = stamp(now);
        let selection: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join(day).join(format!("selection_{hhmm}.json"))).unwrap(),
        )
        .unwrap();
        let candidates = selection["candidates"].as_array().unwrap();
        assert_eq!(candidates[0]["band"], "40m");
        assert_eq!(candidates[0]["reason"], "contest");
        assert_eq!(candidates[1]["band"], "20m");
        assert_eq!(candidates[1]["spots_previous_period"], 1);

        let mut buf = [num_complex::Complex32::default(); 2];
        sources[0].0.read(&mut buf).unwrap();
        let (header, _) = sources[0].1.open_chunk().unwrap();
        assert_eq!(header.center_freq_hz, 7_025_000.0);
        assert_eq!(header.band.as_deref(), Some("40m"));
        finish_all(controller.close_all());
    }
    #[test]
    fn a_boundary_that_is_also_a_band_switch_waits_for_the_new_centres() {
        let dir = tempfile::tempdir().unwrap();
        let (controller, mut sources) = controls(dir.path(), 2, 1, Some(3_525_000.0));
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let target = BTreeMap::from([("rx0".to_string(), 3_525_000.0)]);
        controller.plan(now, "boundary", &target).unwrap();
        let mut buf = [num_complex::Complex32::new(0.0, 0.0); 2];
        sources[0].0.read(&mut buf).unwrap();
        assert!(sources[0].1.open_chunk().is_none());
        sources[0].0.read(&mut buf).unwrap();
        let header = sources[0].1.open_chunk().unwrap().0;
        assert_eq!(header.center_freq_hz, 3_525_000.0);
        finish_all(controller.close_all());
    }
    #[test]
    fn a_boundary_waits_for_samples_after_the_tuner_has_accepted_the_change() {
        let dir = tempfile::tempdir().unwrap();
        let (controller, mut sources) = controls(dir.path(), 2, 1, Some(3_525_000.0));
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        // The tuner accepted the new centre, but the source is still
        // reporting its old centre until the next sample discontinuity.
        controller.update_centres(&[("rx0".into(), 7_025_000.0, 3_525_000.0)]);
        controller.update(1, vec!["80m".into()], 0);
        let target = BTreeMap::from([("rx0".to_string(), 3_525_000.0)]);
        controller.plan(now, "boundary", &target).unwrap();

        let mut buf = [num_complex::Complex32::default(); 2];
        sources[0].0.read(&mut buf).unwrap();
        assert!(sources[0].1.open_chunk().is_none());
        sources[0].0.read(&mut buf).unwrap();
        let (header, _) = sources[0].1.open_chunk().unwrap();
        assert_eq!(header.center_freq_hz, 3_525_000.0);
        assert_eq!(header.band.as_deref(), Some("80m"));
        finish_all(controller.close_all());
    }
    #[test]
    fn a_closed_chunk_counts_once_whether_or_not_its_metadata_is_published() {
        let dir = tempfile::tempdir().unwrap();
        let (controller, mut sources) = controls(dir.path(), 2, 2, None);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        controller.plan(now, "startup", &BTreeMap::new()).unwrap();
        let mut buf = [num_complex::Complex32::new(0.0, 0.0); 2];
        sources[0].0.read(&mut buf).unwrap();
        sources[0].1.post(ChunkCommand::Stop { when: When::Now });
        sources[0].0.read(&mut buf).unwrap();
        assert!(sources[0].1.open_chunk().is_none());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !Ledger::seconds(dir.path(), now, 7).contains_key("40m") {
            assert!(
                std::time::Instant::now() < deadline,
                "metadata never published"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let (day, hhmm, _) = stamp(now);
        let meta = dir
            .path()
            .join(&day)
            .join(format!("rx0_{hhmm}.cf32.meta.jsonl"));
        let hidden = meta.with_extension("hidden");
        let recorded = |minute: u64| {
            let at = now + Duration::from_secs(60 * minute);
            controller.plan(at, "boundary", &BTreeMap::new()).unwrap();
            let (day, hhmm, _) = stamp(at);
            let selection: serde_json::Value = serde_json::from_slice(
                &std::fs::read(dir.path().join(day).join(format!("selection_{hhmm}.json")))
                    .unwrap(),
            )
            .unwrap();
            selection["candidates"][0]["recorded_seconds_window"]
                .as_f64()
                .unwrap()
        };
        // Not yet published: the closed chunk itself is counted.
        std::fs::rename(&meta, &hidden).unwrap();
        assert_eq!(recorded(1), 0.001);
        // Published: counted from its metadata, not twice.
        std::fs::rename(&hidden, &meta).unwrap();
        assert_eq!(recorded(2), 0.001);
        // Reaped: a finisher thread collects it, and it still counts once.
        controller.reap();
        assert_eq!(recorded(3), 0.001);
        controller.wait_finishing(std::time::Instant::now() + Duration::from_secs(5));
        assert!(controller.finishing.lock().unwrap().is_empty());
        finish_all(controller.close_all());
    }
    #[test]
    fn a_naming_failure_still_stops_the_excluded_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let (controller, mut sources) = controls(dir.path(), 3, 3, None);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        controller.plan(now, "startup", &BTreeMap::new()).unwrap();
        let mut buf = [num_complex::Complex32::new(0.0, 0.0); 2];
        for (source, _) in &mut sources {
            source.read(&mut buf).unwrap();
        }
        assert!(sources.iter().all(|(_, c)| c.open_chunk().is_some()));

        // rx0 (the contest band, ranked first) has no name left next minute.
        let next = now + Duration::from_secs(60);
        let (day, hhmm, _) = stamp(next);
        std::fs::create_dir_all(dir.path().join(&day)).unwrap();
        std::fs::write(dir.path().join(&day).join(format!("rx0_{hhmm}.cf32")), b"").unwrap();
        for suffix in 2..=99 {
            let name = format!("rx0_{hhmm}-{suffix}.cf32");
            std::fs::write(dir.path().join(&day).join(name), b"").unwrap();
        }
        controller.update(2, vec!["40m".into()], 0);
        controller.plan(next, "boundary", &BTreeMap::new()).unwrap();
        for (source, _) in &mut sources {
            source.read(&mut buf).unwrap();
        }
        assert!(sources[0].1.open_chunk().is_none());
        assert!(sources[1].1.open_chunk().is_some());
        assert!(sources[2].1.open_chunk().is_none());
        finish_all(controller.close_all());
    }
    #[test]
    fn a_selection_file_failure_does_not_leave_old_chunks_recording() {
        let dir = tempfile::tempdir().unwrap();
        let (controller, mut sources) = controls(dir.path(), 2, 2, None);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        controller.plan(now, "startup", &BTreeMap::new()).unwrap();
        let mut buf = [num_complex::Complex32::default(); 2];
        for (source, control) in &mut sources {
            source.read(&mut buf).unwrap();
            assert!(control.open_chunk().is_some());
        }

        let next = now + Duration::from_secs(60);
        let (day, hhmm, _) = stamp(next);
        let selection = dir.path().join(day).join(format!("selection_{hhmm}.json"));
        std::fs::create_dir_all(&selection).unwrap();
        controller.update(1, vec!["40m".into()], 0);
        assert!(controller.plan(next, "boundary", &BTreeMap::new()).is_err());
        assert!(!selection.with_extension("json.partial").exists());
        for (source, control) in &mut sources {
            source.read(&mut buf).unwrap();
            assert!(control.open_chunk().is_none());
        }
        finish_all(controller.close_all());
    }
    #[test]
    fn select_ranks_contest_then_activity_then_least_recorded_then_order() {
        let mut c = (0..8)
            .map(|i| Candidate {
                input: format!("rx{i}"),
                band: if i == 7 { "10m" } else { "40m" }.into(),
                center_freq_hz: 0.0,
                spots_previous_period: i as u64,
                recorded_seconds_window: 0.0,
                rank: 0,
                chosen: false,
                reason: String::new(),
                summary: String::new(),
            })
            .collect::<Vec<_>>();
        select(&mut c, 4, &["10m".into()]);
        assert_eq!(
            c.iter()
                .filter(|c| c.chosen)
                .map(|c| c.input.as_str())
                .collect::<Vec<_>>(),
            vec!["rx7", "rx6", "rx5", "rx4"]
        );
    }
    struct Endless {
        hz: f64,
        n: u32,
    }
    impl manta_input::IqSource for Endless {
        fn sample_rate(&self) -> f64 {
            1000.0
        }
        fn center_freq_hz(&self) -> f64 {
            self.hz
        }
        fn read(&mut self, buf: &mut [num_complex::Complex32]) -> anyhow::Result<usize> {
            self.n += 1;
            buf[0] = num_complex::Complex32::new(self.n as f32, 0.0);
            Ok(1)
        }
    }
    struct ProbeFixture {
        bytes: Arc<std::sync::atomic::AtomicU64>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        fail: Arc<std::sync::atomic::AtomicBool>,
    }
    impl ProbeFixture {
        fn new(gb: u64) -> Self {
            Self {
                bytes: Arc::new(std::sync::atomic::AtomicU64::new(gb * BYTES_PER_GB)),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                fail: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }
        }
        fn probe(&self) -> FreeSpaceProbe {
            let bytes = self.bytes.clone();
            let calls = self.calls.clone();
            let fail = self.fail.clone();
            Arc::new(move |_| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if fail.load(std::sync::atomic::Ordering::SeqCst) {
                    Err(std::io::Error::other("probe failed"))
                } else {
                    Ok(bytes.load(std::sync::atomic::Ordering::SeqCst))
                }
            })
        }
        fn set(&self, gb: u64) {
            self.bytes
                .store(gb * BYTES_PER_GB, std::sync::atomic::Ordering::SeqCst);
        }
        fn count(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }
    type EndlessPair = (manta_input::ChunkedRecordingSource<Endless>, ChunkControl);
    fn controls_with(
        dir: &Path,
        count: usize,
        max: usize,
        min: u64,
        probe: FreeSpaceProbe,
    ) -> (ChunkController, Vec<EndlessPair>) {
        let config = RecordingConfig {
            dir: dir.into(),
            max_bands: max,
            min_free_gb: min,
            chunk_minutes: 1,
            history_days: 7,
            contest_bands: vec![],
        };
        let names = (0..count).map(|i| format!("rx{i}")).collect::<Vec<_>>();
        let controller = ChunkController::with_probe(config, names.clone(), probe);
        let mut pairs = Vec::new();
        for (i, name) in names.into_iter().enumerate() {
            let hz = 14_050_000.0 + i as f64 * 1000.0;
            let (source, control) = manta_input::start_chunked_recording(
                Box::new(Endless { hz, n: 0 }),
                UNIX_EPOCH + Duration::from_secs(1_800_000_000),
                None,
                controller.namer(),
            );
            controller.register(name, hz, control.clone());
            pairs.push((source, control));
        }
        (controller, pairs)
    }
    fn read_all(pairs: &mut [EndlessPair]) {
        let mut buf = [num_complex::Complex32::default(); 1];
        for (source, _) in pairs {
            assert_eq!(source.read(&mut buf).unwrap(), 1);
        }
    }
    fn selection_at(dir: &Path, now: SystemTime) -> serde_json::Value {
        let (day, hhmm, _) = stamp(now);
        serde_json::from_slice(
            &std::fs::read(dir.join(day).join(format!("selection_{hhmm}.json"))).unwrap(),
        )
        .unwrap()
    }
    #[test]
    fn a_boundary_below_the_floor_starts_no_chunk_and_warns_once() {
        let dir = tempfile::tempdir().unwrap();
        let probe = ProbeFixture::new(40);
        let (controller, mut pairs) = controls_with(dir.path(), 4, 4, 20, probe.probe());
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let (_, logs) = crate::test_support::capture_logs(|| {
            controller.tick(now, &BTreeMap::new());
            read_all(&mut pairs);
            probe.set(12);
            controller.tick(now + Duration::from_secs(60), &BTreeMap::new());
            let mut sample = [num_complex::Complex32::default(); 1];
            for (source, _) in &mut pairs {
                assert_eq!(source.read(&mut sample).unwrap(), 1);
                assert_eq!(sample[0].re, 2.0);
            }
            assert!(pairs.iter().all(|(_, c)| c.open_chunk().is_none()));
            let selection = selection_at(dir.path(), now + Duration::from_secs(60));
            assert_eq!(selection["paused"]["free_bytes"], 12 * BYTES_PER_GB);
            assert_eq!(selection["paused"]["min_free_gb"], 20);
            assert!(selection["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["chosen"] == false));
            controller.tick(now + Duration::from_secs(90), &BTreeMap::new());
            assert_eq!(probe.count(), 2);
            controller.tick(now + Duration::from_secs(120), &BTreeMap::new());
            assert!(selection_at(dir.path(), now + Duration::from_secs(120))
                .get("paused")
                .is_some());
        });
        assert_eq!(logs.matches("recording paused:").count(), 1);
        assert!(
            logs.contains("12.0 GB free")
                && logs.contains("20 GB min_free_gb floor")
                && logs.contains(&dir.path().display().to_string())
        );
        finish_all(controller.close_all());
    }
    #[test]
    fn a_check_below_the_floor_closes_open_chunks_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let probe = ProbeFixture::new(40);
        let (controller, mut pairs) = controls_with(dir.path(), 4, 4, 20, probe.probe());
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let (_, logs) = crate::test_support::capture_logs(|| {
            controller.tick(now, &BTreeMap::new());
            for _ in 0..20 {
                read_all(&mut pairs);
            }
            probe.set(12);
            controller.tick(now + Duration::from_secs(29), &BTreeMap::new());
            assert_eq!(probe.count(), 1);
            controller.tick(now + Duration::from_secs(30), &BTreeMap::new());
            assert_eq!(probe.count(), 2);
            read_all(&mut pairs);
            controller.reap();
            controller.wait_finishing(std::time::Instant::now() + Duration::from_secs(5));
            let selection = selection_at(dir.path(), now);
            assert_eq!(selection["paused"]["free_bytes"], 12 * BYTES_PER_GB);
            assert!(selection["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["chosen"] == true));
            let (day, hhmm, _) = stamp(now);
            for (i, (source, _)) in pairs.iter_mut().enumerate() {
                let path = dir.path().join(&day).join(format!("rx{i}_{hhmm}.cf32"));
                let summary = manta_input::read_recording_summary(&path).unwrap();
                assert_eq!(
                    summary.reason,
                    Some(manta_input::recording_format::EndReason::Stopped)
                );
                let size = std::fs::metadata(&path).unwrap().len();
                assert_eq!(size, summary.sample_count * 8);
                for _ in 0..50 {
                    source
                        .read(&mut [num_complex::Complex32::default(); 1])
                        .unwrap();
                }
                assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
                assert!(!path.with_extension("cf32.meta.jsonl.partial").exists());
            }
        });
        assert_eq!(logs.matches("recording paused:").count(), 1);
        finish_all(controller.close_all());
    }
    #[test]
    fn a_failed_boundary_publish_keeps_the_previous_selection_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let probe = ProbeFixture::new(40);
        let (controller, mut pairs) = controls_with(dir.path(), 1, 1, 20, probe.probe());
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        controller.tick(now, &BTreeMap::new());
        read_all(&mut pairs);
        let previous = selection_at(dir.path(), now);
        assert!(previous.get("paused").is_none());

        let next = now + Duration::from_secs(60);
        let (day, hhmm, _) = stamp(next);
        std::fs::create_dir_all(dir.path().join(day).join(format!("selection_{hhmm}.json")))
            .unwrap();
        controller.tick(next, &BTreeMap::new());
        read_all(&mut pairs);
        assert!(pairs[0].1.open_chunk().is_none());

        probe.set(12);
        controller.tick(next + Duration::from_secs(30), &BTreeMap::new());
        assert!(controller.space.lock().unwrap().pause.is_some());
        assert_eq!(selection_at(dir.path(), now), previous);
        finish_all(controller.close_all());
    }
    #[test]
    fn recording_resumes_at_the_first_boundary_with_space() {
        let dir = tempfile::tempdir().unwrap();
        let probe = ProbeFixture::new(12);
        let (controller, mut pairs) = controls_with(dir.path(), 4, 4, 20, probe.probe());
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let (_, logs) = crate::test_support::capture_logs(|| {
            controller.tick(now, &BTreeMap::new());
            read_all(&mut pairs);
            controller.tick(now + Duration::from_secs(30), &BTreeMap::new());
            assert_eq!(probe.count(), 1);
            controller.update(3, vec![], 20);
            probe.set(40);
            controller.tick(now + Duration::from_secs(60), &BTreeMap::new());
            read_all(&mut pairs);
            assert_eq!(
                pairs
                    .iter()
                    .filter(|(_, c)| c.open_chunk().is_some())
                    .count(),
                3
            );
            let selection = selection_at(dir.path(), now + Duration::from_secs(60));
            assert!(selection.get("paused").is_none());
            assert_eq!(
                selection["candidates"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|c| c["chosen"] == true)
                    .count(),
                3
            );
        });
        assert_eq!(logs.matches("recording resumed:").count(), 1);
        assert!(logs.contains("40.0 GB free"));
        finish_all(controller.close_all());
    }
    #[test]
    fn a_zero_floor_never_reads_free_space() {
        let dir = tempfile::tempdir().unwrap();
        let probe = ProbeFixture::new(0);
        let (controller, mut pairs) = controls_with(dir.path(), 2, 2, 0, probe.probe());
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        for offset in [0, 30, 60] {
            controller.tick(now + Duration::from_secs(offset), &BTreeMap::new());
            read_all(&mut pairs);
        }
        assert_eq!(probe.count(), 0);
        assert!(pairs.iter().all(|(_, c)| c.open_chunk().is_some()));
        finish_all(controller.close_all());
    }
    #[test]
    fn an_unreadable_volume_warns_once_and_changes_nothing() {
        use std::sync::atomic::Ordering::SeqCst;
        let dir = tempfile::tempdir().unwrap();
        let probe = ProbeFixture::new(40);
        let (controller, mut pairs) = controls_with(dir.path(), 2, 2, 20, probe.probe());
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let (_, logs) = crate::test_support::capture_logs(|| {
            probe.fail.store(true, SeqCst);
            controller.tick(now, &BTreeMap::new());
            read_all(&mut pairs);
            assert!(pairs.iter().all(|(_, c)| c.open_chunk().is_some()));
            controller.tick(now + Duration::from_secs(30), &BTreeMap::new());
            probe.fail.store(false, SeqCst);
            controller.tick(now + Duration::from_secs(60), &BTreeMap::new());
            probe.fail.store(true, SeqCst);
            controller.tick(now + Duration::from_secs(90), &BTreeMap::new());
            probe.fail.store(false, SeqCst);
            probe.set(12);
            controller.tick(now + Duration::from_secs(120), &BTreeMap::new());
            let previous =
                selection_at(dir.path(), now + Duration::from_secs(120))["paused"].clone();
            probe.fail.store(true, SeqCst);
            controller.tick(now + Duration::from_secs(180), &BTreeMap::new());
            assert_eq!(
                selection_at(dir.path(), now + Duration::from_secs(180))["paused"],
                previous
            );
        });
        assert_eq!(logs.matches("cannot read free space in").count(), 3);
        finish_all(controller.close_all());
    }
}
