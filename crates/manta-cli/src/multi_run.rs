//! MAN-13: `manta run` with several `[[input]]` entries. Every input opens
//! and decodes on its own thread (`manta_engine::open_inputs`/
//! `listen_inputs`) and all of them feed one validator, so a station heard
//! by two inputs is spotted once on the one spot output. A live input that
//! drops out reconnects on its own thread (`ReconnectingSource`) and logs
//! its health edges; an input that ends in error stops only itself.
//! A daemon's SIGHUP reload (MAN-78), the scheduled list refresh (MAN-316),
//! RTTY marks (MAN-314), each input's `manta_input_*` counters (MAN-56) and
//! the live-state stream (MAN-324, one `bandState` per input) work as with
//! one input.

use crate::reconnect::{InputHealthTotals, LossSink, ReconnectingSource};
use crate::stdio::errln;
use crate::{
    fmt, logging, resolve::wrap_file_replay, resolve::ReplayMode, resolve::ResolvedInput,
    resolve::SpotResolved, source_spec::LiveSourceSpec, text_lines, RunLists,
};
use anyhow::{bail, Result};
use manta_engine::{InputSpec, PipelineConfig, RttyObserver, SessionClock, SharedObservers};
use manta_input::IqSource;
use manta_server::metrics::Metrics;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

/// MAN-309: each recorded input's completion handle, kept outside the
/// source the engine owns. `None` once `run` has taken them: an opener
/// still running after that (a failed startup detaches it) records nothing.
type RecordingSlots = Arc<Mutex<Option<Vec<Option<manta_input::RecordingHandle>>>>>;

/// MAN-309: takes every handle the openers stored, closing the slots.
fn take_recordings(slots: &RecordingSlots) -> Vec<manta_input::RecordingHandle> {
    slots
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .collect()
}

/// MAN-309: when `run` returns early (a failed startup, or an error before
/// the normal shutdown takes the handles), finalizes every recording still
/// held, as the one-input path does on a decode error, and removes each
/// one that finished with no samples, so those do not refuse the next
/// start (`discard_empty_recording` keeps and reports any other outcome).
struct UnwindRecordings(RecordingSlots);

impl Drop for UnwindRecordings {
    fn drop(&mut self) {
        let handles = take_recordings(&self.0);
        if handles.is_empty() {
            return;
        }
        let deadline = crate::recording::close_recordings(&handles);
        for handle in handles {
            crate::recording::discard_empty_recording(handle, deadline);
        }
    }
}

/// What `run` hands the multi-input path.
pub(crate) struct MultiRun<'a> {
    pub inputs: &'a [ResolvedInput],
    pub band_sets: Option<crate::band_sets::BandSets>,
    pub selected_band_set: Option<String>,
    pub retune_base_frequencies: Vec<Option<f64>>,
    pub recording: Option<crate::config::RecordingConfig>,
    /// `--replay-epoch`/`input.replay_epoch`, for recordings' start times.
    pub replay_epoch: Option<i64>,
    pub hpsdr_allocations: Vec<crate::config::HpsdrAllocation>,
    pub replay: ReplayMode,
    pub cfg: &'a PipelineConfig,
    pub json: bool,
    /// `--decoded-text`: with a `[server]` table, decoded text is logged
    /// only when asked (MAN-123), as in the one-input path.
    pub decoded_text: bool,
    /// `Some` with a `[server]` table: one telnet/JSON/metrics server for
    /// every input.
    pub server: Option<ServerSetup>,
    /// MAN-316: the lists every input's spots are checked against, and the
    /// refresher to start once the servers are up.
    pub run_lists: RunLists,
    pub spot: &'a SpotResolved,
    /// MAN-318: `[callsign_lookup]`, started for live inputs only.
    pub callsign_lookup: Option<&'a crate::config::CallsignLookupConfig>,
    /// MAN-78: what a SIGHUP reload re-resolves with; `Some` on Unix.
    pub reload: Option<ReloadSetup>,
}

/// MAN-78: startup's view of the config, for `reload::ReloadContext`.
/// Built on Unix only: elsewhere there is no SIGHUP.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct ReloadSetup {
    pub config_path: Option<std::path::PathBuf>,
    pub cli: crate::resolve::CliOverrides,
    pub cli_engine: Option<manta_decode::decoder::Engine>,
    pub vars: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    pub startup_raw: toml::Table,
}

/// The `[server]` side of a multi-input daemon.
pub(crate) struct ServerSetup {
    pub cfg: manta_server::config::ServerConfig,
    pub rbn_uplink: Vec<manta_server::config::RbnUplinkConfig>,
    pub rbn_compare: Option<manta_server::config::RbnCompareConfig>,
    /// MAN-320: the relay blocks, run like the single-input path's.
    pub relays: crate::spot_server::RelayConfigs,
    /// MAN-142: `[pskreporter]` and `[[wsjtx_output]]`, run like the
    /// single-input path's.
    pub outputs: crate::spot_outputs::SpotOutputs,
    pub replay_epoch: Option<i64>,
}

/// The session nonce for several replayed files: each file's own nonce,
/// folded in config order, so the same files give the same spot ids.
#[cfg(test)]
fn replay_nonce(paths: &[&std::path::Path]) -> Result<u128> {
    replay_nonce_with(paths, &[])
}

/// As `replay_nonce`, but a file whose nonce its source took at its first
/// open (`captured`, aligned with `paths`) keeps that one. MAN-625: a
/// recording still being written then hashes the prefix its source
/// replays, not a longer one a later open would see.
fn replay_nonce_with(paths: &[&std::path::Path], captured: &[Option<u128>]) -> Result<u128> {
    let mut nonce: u128 = 0;
    for (index, path) in paths.iter().enumerate() {
        let one = match captured.get(index).copied().flatten() {
            Some(one) => one,
            None => crate::session_epoch::session_nonce_for_replay_path(path)?,
        };
        nonce = nonce.rotate_left(1) ^ one;
    }
    Ok(nonce)
}

/// `input "b" (b.wav) carries no frequency of its own`: with several
/// inputs every one needs an RF reference, or its frequencies cannot be
/// compared with the others'.
pub(crate) fn check_rf_references(inputs: &[ResolvedInput]) -> Result<()> {
    for input in inputs {
        if input.dial_freq_hz.is_none() && !input.spec.is_rf_aware() {
            let what = match &input.spec {
                LiveSourceSpec::File { path, .. } => format!(" ({})", path.display()),
                _ => String::new(),
            };
            let section = if inputs.len() == 1 {
                "input"
            } else {
                "[[input]]"
            };
            bail!(
                "input {}{what} carries no frequency of its own: set center_freq_hz in its {section} entry",
                fmt::quoted(&input.name)
            );
        }
    }
    Ok(())
}

/// The sum of per-input counters (`manta_active_tracks`, D9).
fn sum(counters: &[Arc<AtomicU64>]) -> u64 {
    counters.iter().map(|c| c.load(Ordering::Relaxed)).sum()
}

/// Each input's open-completion time after the earliest one (the session
/// epoch), in input order; an input with no time reads zero.
/// MAN-310: where a split band plan's stream starts new tracks, as an
/// absolute kHz range: its spawn band within the trusted band (or the RF
/// passband when the source is not decimated).
fn spawn_band_line(input: &manta_engine::OpenedInput) -> Option<String> {
    use manta_server::band_plan::exact_khz;
    let (own_lo, own_hi) = input.spawn_band_hz?;
    let (lo, hi) = input.trusted_band_hz.unwrap_or(input.rf_passband_hz);
    let (lo, hi) = (lo.max(own_lo), hi.min(own_hi));
    Some(format!(
        "input {}: new tracks start only from {} to {} kHz; the rest of its passband is nearer \
         another stream's centre",
        input.name,
        exact_khz(input.center_freq_hz + lo),
        exact_khz(input.center_freq_hz + hi)
    ))
}

fn live_offsets(opened_at: &[Option<Instant>]) -> Vec<Duration> {
    let epoch = opened_at.iter().flatten().min().copied();
    opened_at
        .iter()
        .map(|t| match (t, epoch) {
            (Some(t), Some(e)) => t.saturating_duration_since(e),
            _ => Duration::ZERO,
        })
        .collect()
}

/// Two inputs' marks closer than this are one RTTY signal heard twice (a
/// station in two receivers' overlap): well under the narrowest standard
/// shift, 170 Hz.
const SAME_RTTY_MARK_HZ: f64 = 50.0;

/// MAN-314: every input's marked RTTY frequencies, in input order;
/// `manta_rtty_signals` counts their union.
#[derive(Default)]
struct RttyMarks(Mutex<Vec<Vec<f64>>>);

impl RttyMarks {
    fn new(n: usize) -> Self {
        Self(Mutex::new(vec![Vec::new(); n]))
    }

    /// Replaces input `index`'s marks; returns the union to publish,
    /// ascending, a mark another input also reports counted once.
    fn set(&self, index: usize, marks_hz: Vec<f64>) -> Vec<f64> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = all.get_mut(index) {
            *slot = marks_hz;
        }
        let mut marks: Vec<f64> = all.iter().flatten().copied().collect();
        marks.sort_by(f64::total_cmp);
        marks.dedup_by(|b, a| *b - *a < SAME_RTTY_MARK_HZ);
        marks
    }
}

/// What one input's health sink updates besides its own flag.
struct InputHealthState {
    healthy: Arc<Vec<AtomicBool>>,
    tracks: Vec<Arc<AtomicU64>>,
    rtty: Arc<RttyMarks>,
    metrics: Arc<OnceLock<Arc<Metrics>>>,
}

/// MAN-73 per input: the `ReconnectingSource` health sink of input
/// `index`. A down edge zeroes only this input's track count and RTTY
/// marks (its thread is blocked reconnecting, so it cannot publish them
/// itself, MAN-45) and republishes the sums; every edge after the first
/// report logs the `k of n inputs decoding` line.
fn input_health_sink(
    index: usize,
    name: String,
    state: InputHealthState,
) -> Box<dyn FnMut(bool) + Send> {
    let InputHealthState {
        healthy,
        tracks,
        rtty,
        metrics,
    } = state;
    // The first healthy report of a source that started unconfirmed is
    // its start, not a recovery.
    let mut ever_up = false;
    // The report at construction is the initial state.
    let mut constructed = false;
    Box::new(move |up| {
        let initial = !std::mem::replace(&mut constructed, true);
        let union = (!up).then(|| {
            tracks[index].store(0, Ordering::Relaxed);
            rtty.set(index, Vec::new())
        });
        let was = healthy[index].swap(up, Ordering::Relaxed);
        if let Some(metrics) = metrics.get() {
            if let Some(union) = &union {
                metrics.set_active_tracks(sum(&tracks));
                metrics.set_rtty_signals(union);
            }
            metrics.set_source_health(&name, up);
        }
        let recovered = !initial && up && !was && ever_up;
        let lost = !initial && !up && was;
        ever_up |= up;
        if recovered {
            tracing::info!("input {name}: back; {}", decoding_line(&healthy));
        } else if lost {
            tracing::warn!("input {name}: lost; retrying, {}", decoding_line(&healthy));
        }
    })
}

/// MAN-533 per input: the loss sink of the input named `name`, recording
/// each lost connection's reason for `/status` `sources[]` once the
/// daemon's `Metrics` exists (as `input_health_sink` does).
fn input_loss_sink(name: String, metrics: Arc<OnceLock<Arc<Metrics>>>) -> LossSink {
    Box::new(move |reason| {
        if let Some(metrics) = metrics.get() {
            metrics.record_source_loss(&name, reason);
        }
    })
}

/// `{decoding} of {configured} inputs decoding`.
fn decoding_line(healthy: &[AtomicBool]) -> String {
    let decoding = healthy.iter().filter(|h| h.load(Ordering::Relaxed)).count();
    format!("{decoding} of {} inputs decoding", healthy.len())
}

/// An input that has ended while others may still run delivers no more
/// samples: `manta_source_health` reads 0 for it from here on, and the
/// inputs still running keep their own state. A clean end after a stop
/// request is the daemon's shutdown, not a failure, so it is left alone as
/// the one-input path's `record_terminal_source_health` leaves it (no
/// outage counted).
fn publish_input_end(metrics: &Metrics, name: &str, result: &Result<()>, stopping: bool) {
    if result.is_err() || !stopping {
        metrics.set_source_health_terminal(name, false);
    }
}

/// An ended input decodes nothing more, whether it ended cleanly or not:
/// its track count and RTTY marks leave `manta_active_tracks` and
/// `manta_rtty_signals`, which the other inputs' batches keep publishing as
/// sums. A clean end's last batch already zeroed them; an error or a panic
/// sent none.
fn retire_input_gauges(
    metrics: &Metrics,
    index: usize,
    tracks: &[Arc<AtomicU64>],
    rtty: &RttyMarks,
) {
    tracks[index].store(0, Ordering::Relaxed);
    let union = rtty.set(index, Vec::new());
    metrics.set_active_tracks(sum(tracks));
    metrics.set_rtty_signals(&union);
}

/// MAN-14: distinct callsigns counted per input before the set stops
/// growing (8 bytes each), so a Pi 4's memory stays bounded.
const MAX_DISTINCT_CALLS_PER_INPUT: usize = 20_000;

/// MAN-14: how often the silent-input check samples the inputs.
const SILENT_INPUT_TICK: Duration = Duration::from_secs(1);

/// 64-bit FNV-1a: a deterministic, dependency-free callsign hash.
fn fnv1a64(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// MAN-14: attributes each published spot to the input whose track
/// produced it -- input `i` of `n` numbers its tracks `1+i, 1+i+n, ...`
/// (MAN-13 D3) -- and counts its spots and distinct callsigns.
struct HearingCounters {
    calls: Vec<std::collections::BTreeSet<u64>>,
    cap_warned: Vec<bool>,
}

impl HearingCounters {
    fn new(n: usize) -> Self {
        Self {
            calls: vec![std::collections::BTreeSet::new(); n],
            cap_warned: vec![false; n],
        }
    }

    fn record(&mut self, metrics: &Metrics, names: &[String], spot: &manta_spot::Spot) {
        let input = (spot.track_id.saturating_sub(1) % names.len().max(1) as u32) as usize;
        let Some(name) = names.get(input) else {
            return;
        };
        metrics.record_input_spot(name);
        let hash = fnv1a64(&spot.callsign);
        let calls = &mut self.calls[input];
        if calls.contains(&hash) {
            return;
        }
        if calls.len() >= MAX_DISTINCT_CALLS_PER_INPUT {
            if !self.cap_warned[input] {
                self.cap_warned[input] = true;
                logging::warning(&format!(
                    "warning: input {name}: {MAX_DISTINCT_CALLS_PER_INPUT} distinct calls \
                     heard; manta_input_distinct_calls_total{{source=\"{name}\"}} stops \
                     counting new ones"
                ));
            }
            return;
        }
        calls.insert(hash);
        metrics.record_input_distinct_call(name);
    }
}

/// Each input's published spot and cross-input dedupe totals, in `names` order.
fn input_hearing_totals(metrics: &Metrics, names: &[String]) -> (Vec<u64>, Vec<u64>) {
    let rows = metrics.input_hearing();
    names
        .iter()
        .map(|name| {
            rows.iter()
                .find(|r| &r.name == name)
                .map_or((0, 0), |r| (r.spots, r.cross_input_dupes))
        })
        .unzip()
}

/// MAN-14: the silent-input check, once a second until the run stops.
fn spawn_silent_watch(
    rt: &tokio::runtime::Runtime,
    metrics: Arc<Metrics>,
    names: Vec<String>,
    healthy: Arc<Vec<AtomicBool>>,
    stop: Arc<AtomicBool>,
    window: Duration,
) {
    use crate::silent::{recovered_line, silent_warning, SilentNote, SilentWatch};
    rt.spawn(async move {
        let (spots, dupes) = input_hearing_totals(&metrics, &names);
        let mut watch = SilentWatch::new(window, Instant::now(), &spots, &dupes);
        loop {
            tokio::time::sleep(SILENT_INPUT_TICK).await;
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let up: Vec<bool> = healthy.iter().map(|h| h.load(Ordering::Relaxed)).collect();
            let (spots, dupes) = input_hearing_totals(&metrics, &names);
            for note in watch.tick(Instant::now(), &spots, &dupes, &up) {
                match note {
                    SilentNote::Silent {
                        input,
                        other,
                        other_spots,
                    } => {
                        metrics.set_input_silent(&names[input], true);
                        logging::warning(&silent_warning(
                            &names[input],
                            window,
                            &names[other],
                            other_spots,
                        ));
                    }
                    SilentNote::Recovered { input, silent_for } => {
                        metrics.set_input_silent(&names[input], false);
                        tracing::info!("{}", recovered_line(&names[input], silent_for));
                    }
                    SilentNote::Cleared { input } => {
                        metrics.set_input_silent(&names[input], false);
                    }
                }
            }
        }
    });
}

/// Runs every input until each has ended. Exit 0 when every input ended
/// cleanly; an input that ended in error makes the run fail, naming it.
pub(crate) fn run(m: MultiRun<'_>) -> Result<std::process::ExitCode> {
    check_rf_references(m.inputs)?;
    let n = m.inputs.len();
    let names: Vec<String> = m.inputs.iter().map(|i| i.name.clone()).collect();
    // MAN-632: a file input that is a named pipe is a live stream too.
    let live = m.inputs.iter().any(|i| {
        i.spec.is_reconnectable()
            || matches!(&i.spec, LiveSourceSpec::File { path, .. }
                if crate::session_epoch::is_live_stream_path(path))
    });
    // MAN-78: a daemon's SIGHUP is a reload, handled on the reload thread
    // alone: blocked here, before the input threads and the servers start,
    // so each inherits the mask (`reload::mask_sighup`).
    #[cfg(unix)]
    if m.server.is_some() {
        use anyhow::Context as _;
        crate::reload::mask_sighup(libc::SIG_BLOCK)
            .context("blocking SIGHUP on the decode threads")?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    // MAN-232: on Unix every stop signal is signal-hook's
    // (`install_unix_signal_handlers`); ctrlc is Windows-only, for console
    // events, and a second event exits at once, as on the one-input path.
    #[cfg(unix)]
    let reload_signals = crate::install_unix_signal_handlers(&stop, m.server.is_some())?;
    #[cfg(windows)]
    {
        let stop_handler = stop.clone();
        let signalled = AtomicBool::new(false);
        ctrlc::set_handler(move || {
            if signalled.swap(true, Ordering::Relaxed) {
                std::process::exit(130);
            }
            stop_handler.store(true, Ordering::Relaxed);
        })?;
    }
    // Each input's last reported health; "k of n inputs decoding" counts
    // the healthy ones. A `ReconnectingSource` reports its initial state at
    // construction, so only a change of state is an edge worth a log line.
    let healthy: Arc<Vec<AtomicBool>> = Arc::new((0..n).map(|_| AtomicBool::new(true)).collect());
    let opened_at: Arc<Mutex<Vec<Option<Instant>>>> = Arc::new(Mutex::new(vec![None; n]));
    // MAN-625: a replay served to clients takes each recording's nonce from
    // the snapshot its source opened, as the one-input path does.
    let need_nonce = m.server.is_some() && !live;
    let replay_nonces: Arc<Mutex<Vec<Option<u128>>>> = Arc::new(Mutex::new(vec![None; n]));
    // Set once the server is up; the health sinks run on input threads.
    let metrics_slot: Arc<OnceLock<Arc<Metrics>>> = Arc::new(OnceLock::new());
    let crashes: Vec<Arc<AtomicU64>> = (0..n).map(|_| Arc::new(AtomicU64::new(0))).collect();
    // MAN-234: each input's replaced-sample count, read on the back end's
    // thread after each of its batches, as the one-input path reads one
    // counter; `bad_warned` holds what the one-time warning already named.
    let bad: Vec<Arc<AtomicU64>> = (0..n).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let conditioned: Vec<_> = (0..n)
        .map(|_| Arc::new(manta_engine::ConditioningObserver::default()))
        .collect();
    let bad_warned: Vec<std::cell::Cell<u64>> = (0..n).map(|_| std::cell::Cell::new(0)).collect();
    // Each input's active-track count; `manta_active_tracks` is their sum
    // (D9). A lost input's health sink zeroes only its own count.
    let lifecycles: Vec<_> = (0..n)
        .map(|_| Arc::new(manta_engine::TrackLifecycleObserver::default()))
        .collect();
    let tracks: Vec<Arc<AtomicU64>> = (0..n).map(|_| Arc::new(AtomicU64::new(0))).collect();
    // MAN-314: each input's marked RTTY set; the metric is their union.
    let rtty_observers: Vec<Arc<RttyObserver>> =
        (0..n).map(|_| Arc::new(RttyObserver::default())).collect();
    let rtty_marks = Arc::new(RttyMarks::new(n));
    // MAN-56: each input's packet counters, taken on its own thread at open.
    // MAN-309: a replay's recordings start at the session's epoch.
    let session_file = m.inputs.iter().find_map(|i| match &i.spec {
        LiveSourceSpec::File { path, .. } => Some(path.clone()),
        _ => None,
    });
    let replay_epoch = m.replay_epoch;
    // MAN-309: each recorded input's completion handle; the guard handles
    // every early return from here on.
    let recordings: RecordingSlots = Arc::new(Mutex::new(Some((0..n).map(|_| None).collect())));
    let _unwind_recordings = UnwindRecordings(recordings.clone());
    let input_counters: Arc<Mutex<Vec<Option<Arc<InputHealthTotals>>>>> =
        Arc::new(Mutex::new(vec![None; n]));

    // MAN-141: each feed's socket is bound before any source opens; its
    // sender starts once the input's span is known (after `open_inputs`).
    let mut spectrum_bound = Vec::with_capacity(n);
    for input in m.inputs {
        spectrum_bound.push(match &input.spectrum {
            Some(out) => Some(crate::spectrum_feed::bind(&input.name, out)?),
            None => None,
        });
    }
    let spectrum_late: Vec<Option<Arc<crate::spectrum_feed::LateSink>>> = spectrum_bound
        .iter()
        .map(|b| b.as_ref().map(|_| Arc::default()))
        .collect();
    let level_observers: Vec<_> = (0..n)
        .map(|_| Arc::new(manta_engine::input_levels::InputLevelObserver::default()))
        .collect();
    let mut radio_settings_rx: Vec<_> = m
        .inputs
        .iter()
        .map(|input| {
            if let LiveSourceSpec::Ka9q(ka9q) = &input.spec {
                let (tx, rx) = std::sync::mpsc::sync_channel(8);
                let _ = ka9q.settings_tx.set(tx);
                Some((rx, ka9q.settings_generation.clone()))
            } else {
                None
            }
        })
        .collect();
    let mut sdrconnect_settings_rx: Vec<_> = m
        .inputs
        .iter()
        .map(|input| {
            if let LiveSourceSpec::Sdrconnect(opts) = &input.spec {
                let (tx, rx) = std::sync::mpsc::sync_channel(8);
                let _ = opts.settings_tx.set(tx);
                Some((rx, opts.settings_generation.clone()))
            } else {
                None
            }
        })
        .collect();
    let grouped = crate::hpsdr_group::prepare(
        m.hpsdr_allocations,
        m.inputs,
        stop.clone(),
        |index| {
            input_health_sink(
                index,
                m.inputs[index].name.clone(),
                InputHealthState {
                    healthy: healthy.clone(),
                    tracks: tracks.clone(),
                    rtty: rtty_marks.clone(),
                    metrics: metrics_slot.clone(),
                },
            )
        },
        |index| input_loss_sink(m.inputs[index].name.clone(), metrics_slot.clone()),
    );
    let retuner = {
        let sets = m.band_sets.clone().unwrap_or_default();
        let inputs = m
            .inputs
            .iter()
            .enumerate()
            .map(|(index, input)| {
                let base = m.retune_base_frequencies[index];
                let tuner = base.and_then(|_| {
                    grouped[index]
                        .as_ref()
                        .map(|member| Arc::new(member.tuner()) as Arc<dyn crate::band_sets::Tune>)
                });
                let base = base.unwrap_or_default();
                let current = match &input.spec {
                    LiveSourceSpec::Hpsdr(opts) => opts.freq.unwrap_or(base),
                    _ => base,
                };
                (input.name.clone(), base, current, tuner)
            })
            .collect();
        Arc::new(crate::band_sets::Retuner::new_with_current(
            sets,
            inputs,
            m.selected_band_set.clone(),
        ))
    };
    if m.band_sets.is_some() {
        retuner.log_startup(SystemTime::now());
    }
    let chunks = m.recording.clone().map(|config| {
        Arc::new(crate::chunk_recording::ChunkController::new(
            config,
            names.clone(),
        ))
    });
    let ftx = m
        .inputs
        .iter()
        .any(|i| !i.digital_modes.is_empty())
        .then(|| {
            Arc::new(crate::ftx_run::Session::new(
                m.inputs
                    .iter()
                    .map(|i| (i.name.clone(), i.freq_correction_ppm))
                    .collect(),
            ))
        });
    let specs = m
        .inputs
        .iter()
        .enumerate()
        .zip(grouped)
        .map(|((index, input), grouped)| {
            let spec = input.spec.clone();
            let ftx_spec = input.spec.clone();
            let ftx = ftx.clone();
            let digital_modes = input.digital_modes.clone();
            let input_live = input.spec.is_reconnectable();
            let (capture, dial) = (input.capture_rate_hz, input.dial_freq_hz);
            let record_iq = input.record_iq.clone();
            let chunks = chunks.clone();
            let record_required = input.record_required;
            let recordings = recordings.clone();
            let session_file = session_file.clone();
            let name = input.name.clone();
            let chunk_name = input.name.clone();
            let replay = m.replay;
            let stop = stop.clone();
            let healthy = healthy.clone();
            let opened_at = opened_at.clone();
            let replay_nonces = replay_nonces.clone();
            let health = InputHealthState {
                healthy: healthy.clone(),
                tracks: tracks.clone(),
                rtty: rtty_marks.clone(),
                metrics: metrics_slot.clone(),
            };
            let on_loss = input_loss_sink(input.name.clone(), metrics_slot.clone());
            let input_counters = input_counters.clone();
            let bad = bad[index].clone();
            let iq_cfg = input.conditioning.clone();
            let iq_swap = input.conditioning.iq_swap;
            let iq_warned = Arc::new(std::sync::atomic::AtomicBool::new(false));
            InputSpec {
                cw_policy: input.cw_policy.clone(),
                conditioning: input.conditioning.clone(),
                name: input.name.clone(),
                freq_correction_ppm: input.freq_correction_ppm,
                spawn_band_hz: input.spawn_band_hz,
                observers: manta_engine::InputObservers {
                    input_levels: Some(level_observers[index].clone()),
                    static_crashes: Some(crashes[index].clone()),
                    track_lifecycle: Some(lifecycles[index].clone()),
                    bad_samples: Some(bad),
                    conditioned: Some(conditioned[index].clone()),
                    rtty: Some(rtty_observers[index].clone()),
                    spectrum: spectrum_late[index]
                        .clone()
                        .map(|late| late as Arc<dyn manta_engine::SpectrumSink>),
                    ..Default::default()
                },
                open: Box::new(move || {
                    let record_stop = stop.clone();
                    let (src, acquired_at) = (move || -> Result<(Box<dyn manta_input::IqSource>, std::time::SystemTime)> {
                        if let Some(member) = grouped {
                            let source = member.open()?;
                            // A member claimed after its siblings has still been
                            // acquiring since the shared generation started.
                            if let Ok(mut at) = opened_at.lock() {
                                at[index] = Some(source.acquired_at());
                            }
                            if let Ok(mut slot) = input_counters.lock() {
                                slot[index] = source.input_health();
                            }
                            crate::warn_iq_mismatch(
                                &iq_cfg,
                                source.center_freq_hz(),
                                Some(&name),
                                &iq_warned,
                            );
                            let acquired_at = std::time::SystemTime::now() - source.acquired_at().elapsed();
                            return Ok((Box::new(source) as Box<dyn manta_input::IqSource>, acquired_at));
                        }
                        let opening_at = std::time::SystemTime::now();
                        let (first, nonce) = spec.open_with_replay_nonce(capture, dial, need_nonce)?;
                        if let Ok(mut slot) = replay_nonces.lock() {
                            slot[index] = nonce;
                        }
                        let acquired_at = opening_at + first.acquisition_start_offset();
                        crate::warn_iq_mismatch(
                            &iq_cfg,
                            first.center_freq_hz(),
                            Some(&name),
                            &iq_warned,
                        );
                        if let Ok(mut at) = opened_at.lock() {
                            at[index] = Some(Instant::now());
                        }
                        let reopen = spec.clone();
                        if spec.is_reconnectable() {
                            // As the one-input path: a source that confirms it
                            // is live (Kiwi, ka9q) is healthy once it has.
                            let initial_healthy = first.confirmed_live_handle().is_none();
                            let on_health = input_health_sink(index, name.clone(), health);
                            let iq_name = name.clone();
                            let wrapped = ReconnectingSource::new(
                                name,
                                first,
                                Box::new(move || {
                                    let src = reopen.open(capture, dial)?;
                                    crate::warn_iq_mismatch(
                                        &iq_cfg,
                                        src.center_freq_hz(),
                                        Some(&iq_name),
                                        &iq_warned,
                                    );
                                    Ok(src)
                                }),
                                stop,
                                initial_healthy,
                                on_health,
                            )
                            .with_max_backoff(spec.max_backoff().unwrap_or(std::time::Duration::from_secs(60)));
                            // MAN-733 D9: a TCI program owns its centre.
                            let wrapped = if spec.centre_moves() { wrapped.with_moving_centre() } else { wrapped };
                            let wrapped = wrapped.with_loss_sink(on_loss);
                            if let Ok(mut slot) = input_counters.lock() {
                                slot[index] = wrapped.input_health();
                            }
                            Ok((Box::new(wrapped) as Box<dyn manta_input::IqSource>, acquired_at))
                        } else {
                            if let Ok(mut slot) = input_counters.lock() {
                                slot[index] = InputHealthTotals::for_source(first.as_ref());
                            }
                            let label = match &spec {
                                LiveSourceSpec::File { path, .. } => path.display().to_string(),
                                _ => String::new(),
                            };
                            let src = wrap_file_replay(
                                first,
                                replay,
                                label,
                                Box::new(move || {
                                    Ok(reopen.open(capture, dial)?
                                        as Box<dyn manta_input::IqSource>)
                                }),
                                stop,
                            )?;
                            Ok((src, acquired_at))
                        }
                    })()?;
                    // MAN-648: before recording, so the file holds corrected samples.
                    let src = crate::source_spec::apply_iq_swap(src, iq_swap)?;
                    // Recordings keep their session epoch. FTx slots use this
                    // input's own file metadata or live sample-zero instant.
                    let ftx_epoch = if digital_modes.is_empty() {
                        None
                    } else {
                        Some(crate::session_epoch::resolve_ftx_epoch(&ftx_spec, replay_epoch, acquired_at)?)
                    };
                    let start = if record_iq.is_some() {
                        Some(crate::session_epoch::resolve_epoch(session_file.as_deref(), replay_epoch)?)
                    } else {
                        None
                    };
                    let src: Box<dyn manta_input::IqSource> = if let Some(controller) = &chunks {
                        let namer = controller.namer();
                        let notice: manta_input::RecordingNotice = Box::new(|message| tracing::warn!(target: "manta::chunk_recording", "{message}"));
                        let (wrapped, control) = manta_input::start_chunked_recording(src, acquired_at, Some(notice), namer);
                        controller.register(chunk_name, wrapped.center_freq_hz(), control);
                        Box::new(wrapped)
                    } else if let Some(path) = &record_iq {
                        let mut slots = recordings.lock().unwrap_or_else(PoisonError::into_inner);
                        let Some(slots) = slots.as_mut() else {
                            bail!(
                                "startup failed elsewhere; not recording to {}",
                                path.display()
                            );
                        };
                        let (src, handle) = crate::recording::start_input_recording(
                            src,
                            path,
                            start.expect("recording epoch"),
                            record_stop,
                            record_required,
                        )?;
                        slots[index] = Some(handle);
                        src
                    } else {
                        src
                    };
                    Ok(if let Some(ftx) = &ftx {
                        if digital_modes.is_empty() {
                            src
                        } else {
                            ftx.wrap(
                                index,
                                src,
                                ftx_epoch.expect("FTx epoch"),
                                &digital_modes,
                                input_live,
                            )
                        }
                    } else {
                        src
                    })
                }),
            }
        })
        .collect();

    let opened = manta_engine::open_inputs(specs, stop.clone())?;
    if let Some(controller) = &chunks {
        let now = SystemTime::now();
        controller.tick(now, &retuner.targets_at(now));
    }
    for (index, (input, resolved)) in opened.inputs().iter().zip(m.inputs).enumerate() {
        tracing::info!(
            "{}",
            manta_server::status::format_input_line(
                &input.name,
                resolved.spec.name(),
                input.sample_rate_hz,
                input.center_freq_hz
            )
        );
        // MAN-196: as the one-input path, a decimated input says so -- its
        // rim channels outside the decimator's trusted band are not
        // tracked, and the nominal Nyquist coverage is not coming.
        if let Some((lo, hi)) = input.trusted_band_hz.map(|_| input.rf_passband_hz) {
            tracing::info!(
                "{}",
                crate::source_spec::trusted_band_notice(input.sample_rate_hz, lo, hi)
            );
        }
        // MAN-310: a split band plan's stream starts tracks only on its
        // own side of the split.
        if let Some(line) = spawn_band_line(input) {
            tracing::info!("{line}");
        }
        if let Some(ftx) = &ftx {
            for line in ftx.lines(index) {
                logging::note(&line);
            }
        }
    }
    let clock = if live {
        let at = opened_at.lock().map(|a| a.clone()).unwrap_or_default();
        SessionClock::Live {
            offsets: live_offsets(&at),
        }
    } else {
        SessionClock::Replay
    };
    // Each input's rate, for its own ready line; `listen_inputs` takes
    // `opened` below.
    let rates: Vec<f64> = opened.inputs().iter().map(|i| i.sample_rate_hz).collect();
    let mut shared = SharedObservers::default();
    let lists = m.run_lists.lists.clone();
    let server = match m.server {
        None => None,
        Some(setup) => {
            let first = &opened.inputs()[0];
            let captured = replay_nonces.lock().map(|n| n.clone()).unwrap_or_default();
            let (files, captured): (Vec<&std::path::Path>, Vec<Option<u128>>) = m
                .inputs
                .iter()
                .enumerate()
                .filter_map(|(index, i)| match &i.spec {
                    LiveSourceSpec::File { path, .. } => {
                        Some((path.as_path(), captured.get(index).copied().flatten()))
                    }
                    _ => None,
                })
                .unzip();
            let (epoch, nonce) = if live {
                let earliest = opened_at
                    .lock()
                    .ok()
                    .and_then(|a| a.iter().flatten().min().copied());
                let since = earliest.map_or(std::time::Duration::ZERO, |e| e.elapsed());
                let epoch = SystemTime::now()
                    .checked_sub(since)
                    .unwrap_or_else(SystemTime::now);
                let nonce = epoch
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos());
                (epoch, nonce)
            } else {
                (
                    crate::session_epoch::resolve_epoch(
                        files.first().copied(),
                        setup.replay_epoch,
                    )?,
                    replay_nonce_with(&files, &captured)?,
                )
            };
            let label = names.join(",");
            // D15: SKIMMER/SETT advertises every input's segment.
            let coverage = opened
                .inputs()
                .iter()
                .zip(m.inputs)
                .map(|(o, i)| {
                    let factor = manta_spot::calibration_factor_from_ppm(i.freq_correction_ppm)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    Ok((o.center_freq_hz, o.rf_passband_hz, factor))
                })
                .collect::<Result<Vec<_>>>()?;
            let factor = manta_spot::calibration_factor_from_ppm(m.inputs[0].freq_correction_ppm)
                .map_err(|e| anyhow::anyhow!(e))?;
            let silent_window = setup.cfg.silent_input_window();
            let (rt, server) =
                crate::spot_server::start_spot_server(crate::spot_server::SpotServerParams {
                    cfg: setup.cfg,
                    rbn_uplink_cfgs: setup.rbn_uplink,
                    rbn_compare_cfg: setup.rbn_compare,
                    source: crate::spot_server::SourceInfo {
                        name: &label,
                        sample_rate_hz: opened.common_rate_hz(),
                        dial_freq_hz: first.center_freq_hz,
                        rf_passband_hz: first.rf_passband_hz,
                        freq_calibration: factor,
                        coverage: &coverage,
                        inputs: Some(&names),
                    },
                    epoch,
                    session_nonce: nonce,
                    lists: lists.clone(),
                    pipeline: m.cfg,
                    relays: setup.relays,
                    outputs: setup.outputs,
                })?;
            // MAN-324: one `bandState` per input per stream second, each
            // naming its input; track and decision records as with one.
            let live_delegate = if server.live_addr.is_some() {
                Some(Arc::new(
                    crate::live_state::LiveSink::new(
                        server.bus.clone(),
                        server.metrics.clone(),
                        &server.station_callsign,
                    )
                    .with_sources(&names),
                ) as Arc<dyn manta_engine::LiveStateSink>)
            } else {
                None
            };
            let (floor_sink, floor_rx) =
                crate::input_levels::floor_channel(live_delegate, level_observers.clone());
            shared.live_state = Some(floor_sink);
            // MAN-56: each input's packet counters, keyed by its name;
            // published once now so every series exists from the first
            // scrape. Inputs without a wire-loss model publish none.
            let counters = input_counters.lock().map(|c| c.clone()).unwrap_or_default();
            for (name, counters) in names.iter().zip(counters) {
                let Some(counters) = counters else { continue };
                let metrics = server.metrics.clone();
                let name = name.clone();
                metrics.set_input_health(&name, counters.snapshot());
                let counters = counters.clone();
                rt.spawn(async move {
                    // MAN-634: new lost samples warn, rate-limited per input.
                    let mut warn = crate::run_cmd::LostSampleWarning::new();
                    loop {
                        tokio::time::sleep(crate::INPUT_HEALTH_POLL_INTERVAL).await;
                        crate::run_cmd::poll_input_health(&metrics, &name, &counters, &mut warn);
                    }
                });
            }
            // MAN-308: each input's automatic attenuation, keyed by its name.
            for (name, input) in names.iter().zip(m.inputs) {
                if let Some(attenuation) = input.spec.auto_attenuation() {
                    crate::spawn_attenuation_poller(
                        &rt,
                        server.metrics.clone(),
                        name.clone(),
                        attenuation,
                    );
                }
            }
            // MAN-128: the decode watchdog progresses while any input's
            // front end processes chunks (D9); the poller copies the shared
            // observers into `Metrics`, as the one-input path does.
            let latency = Arc::new(manta_engine::DecodeLatencyObserver::new());
            let quality = Arc::new(manta_engine::DecodeQualityObserver::new());
            server
                .metrics
                .set_decode_latency(crate::latency_histogram_of(&latency.snapshot()));
            server
                .metrics
                .set_decode_quality(crate::decode_quality_of(&quality.snapshot()));
            shared.decode_latency = Some(latency.clone());
            shared.decode_quality = Some(quality.clone());
            // MAN-14: the shared validator's per-input cross-input dedupe
            // withholds, copied into `Metrics` by the same poller.
            let suppressions = Arc::new(manta_engine::SuppressionObserver::new(n));
            shared.suppressions = Some(suppressions.clone());
            let poll_metrics = server.metrics.clone();
            let poll_names = names.clone();
            let poll_kiwi: Vec<bool> = m
                .inputs
                .iter()
                .map(|input| matches!(&input.spec, LiveSourceSpec::Kiwi(_)))
                .collect();
            let floor_names = names.clone();
            // MAN-688: band samples are on the common clock; each input's
            // history counts its own stream seconds.
            let floor_clocks: Vec<crate::input_levels::FloorClock> = clock
                .source_clocks(opened.common_rate_hz(), &rates)?
                .into_iter()
                .zip(&rates)
                .map(
                    |(source, &sample_rate_hz)| crate::input_levels::FloorClock {
                        source,
                        sample_rate_hz,
                    },
                )
                .collect();
            let floor_replay: Vec<bool> = m
                .inputs
                .iter()
                .map(|i| !i.spec.is_reconnectable())
                .collect();
            let floor_observers = level_observers.clone();
            rt.spawn(async move {
                let mut histories: Vec<_> = (0..floor_names.len())
                    .map(|_| crate::input_levels::FloorHistory::default())
                    .collect();
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    crate::input_levels::drain_floor(
                        &poll_metrics,
                        &floor_names,
                        &floor_clocks,
                        &floor_replay,
                        &floor_observers,
                        &mut histories,
                        &floor_rx,
                    );
                }
            });
            let poll_metrics = server.metrics.clone();
            for (name, observer) in names.iter().zip(&level_observers) {
                crate::input_levels::publish(&server.metrics, name, observer);
            }
            for (name, rx) in names.iter().zip(radio_settings_rx.iter_mut()) {
                if let Some((rx, generation)) = rx.take() {
                    let metrics = server.metrics.clone();
                    let name = name.clone();
                    rt.spawn(async move {
                        loop {
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                            crate::input_levels::publish_ka9q_settings(
                                &metrics,
                                &name,
                                &rx,
                                &generation,
                            );
                        }
                    });
                }
            }
            for (name, rx) in names.iter().zip(sdrconnect_settings_rx.iter_mut()) {
                if let Some((rx, generation)) = rx.take() {
                    let metrics = server.metrics.clone();
                    let name = name.clone();
                    rt.spawn(async move {
                        let mut latest = None;
                        loop {
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                            crate::input_levels::publish_sdrconnect_settings(
                                &metrics,
                                &name,
                                &rx,
                                &generation,
                                &mut latest,
                            );
                        }
                    });
                }
            }
            let poll_levels = level_observers.clone();
            rt.spawn(async move {
                loop {
                    tokio::time::sleep(crate::DECODE_LATENCY_POLL_INTERVAL).await;
                    poll_metrics
                        .set_decode_latency(crate::latency_histogram_of(&latency.snapshot()));
                    poll_metrics.set_decode_quality(crate::decode_quality_of(&quality.snapshot()));
                    for (name, count) in poll_names.iter().zip(suppressions.per_input()) {
                        poll_metrics.set_input_cross_input_dupes(name, count);
                    }
                    for (name, observer) in poll_names.iter().zip(&poll_levels) {
                        crate::input_levels::publish(&poll_metrics, name, observer);
                    }
                    for (name, kiwi) in poll_names.iter().zip(&poll_kiwi) {
                        if *kiwi {
                            crate::input_levels::publish_kiwi_agc(&poll_metrics, name);
                        }
                    }
                }
            });
            server.metrics.arm_decode_watchdog();
            // Health edges from here on reach `Metrics` directly; each
            // input's state so far is copied in once.
            let _ = metrics_slot.set(server.metrics.clone());
            for (index, (name, up)) in names.iter().zip(healthy.iter()).enumerate() {
                server
                    .metrics
                    .set_source_health(name, up.load(Ordering::Relaxed));
                // MAN-234: every input's bad-sample series exists from the
                // first scrape, as the one-input path publishes it.
                server.metrics.set_input_bad_samples(name, 0);
                crate::run_cmd::publish_conditioned(
                    &server.metrics,
                    name,
                    &m.inputs[index].conditioning,
                    &conditioned[index],
                );
            }
            // MAN-14: every input's hearing series, at 0, in config order.
            server.metrics.register_input_hearing(&names);
            // MAN-541: the RBN skew reading attributes spots by track id
            // the way `HearingCounters::record` does, and pools each
            // config entry's streams.
            server.metrics.set_rbn_skew_inputs(
                m.inputs
                    .iter()
                    .map(|i| manta_server::metrics::RbnSkewInput {
                        name: i.name.clone(),
                        entry: i.entry.clone(),
                        applied_ppm: i.freq_correction_ppm,
                        replaced_by_flag: false,
                    })
                    .collect(),
            );
            if let Some(window) = silent_window {
                spawn_silent_watch(
                    &rt,
                    server.metrics.clone(),
                    names.clone(),
                    healthy.clone(),
                    stop.clone(),
                    window,
                );
            }
            Some((rt, server))
        }
    };
    // MAN-316: after the `listening:` banner, as with one input.
    shared.reference_lists = crate::start_list_refresh(
        m.run_lists,
        live,
        m.spot,
        server.as_ref().map(|(_, server)| server.metrics.clone()),
        stop.clone(),
    )?;
    // MAN-318: as with one input.
    shared.callsign_lookup = crate::start_callsign_lookup(
        m.callsign_lookup,
        live,
        server.as_ref().map(|(_, server)| server.metrics.clone()),
    )?;
    // MAN-78: with a `[server]` table, SIGHUP reloads the `[spot]` lists
    // every input's spots are checked against and each `dry_run`.
    let operator_lists = Arc::new(manta_engine::OperatorListsUpdate::default());
    let drain_gate = Arc::new(crate::reload::DrainGate::default());
    #[cfg(unix)]
    let reload_enabled = match (reload_signals, &server, m.reload) {
        (Some(signals), Some((_, server)), Some(setup)) => {
            crate::reload::spawn(
                signals,
                crate::reload::ReloadContext {
                    config_path: setup.config_path,
                    cli: setup.cli,
                    cli_engine: setup.cli_engine,
                    vars: setup.vars,
                    startup_raw: setup.startup_raw,
                    lists: operator_lists.clone(),
                    uplinks: server.uplink_dry_run.clone(),
                    retuner: Some(retuner.clone()),
                    chunks: chunks.clone(),
                    drain_gate: drain_gate.clone(),
                    stop: stop.clone(),
                },
            )?;
            true
        }
        _ => false,
    };
    #[cfg(not(unix))]
    let reload_enabled = {
        let _ = m.reload;
        false
    };
    if reload_enabled {
        shared.operator_lists = Some(operator_lists);
    }
    let live_retunable = m.retune_base_frequencies.iter().any(Option::is_some);
    if schedule_thread_needed(
        m.band_sets.is_some(),
        chunks.is_some(),
        reload_enabled,
        live_retunable,
    ) {
        crate::band_sets::spawn_schedule(retuner.clone(), chunks.clone(), stop.clone())?;
    }
    logging::note(&format!(
        "manta: listening on {n} inputs ({}); send SIGINT or SIGTERM to stop{}",
        names.join(", "),
        if reload_enabled {
            if live_retunable {
                ", SIGHUP to reload [spot] lists, dry_run and receiver frequencies"
            } else {
                ", SIGHUP to reload [spot] lists and dry_run"
            }
        } else {
            ""
        }
    ));

    let json = m.json;
    // MAN-123: a daemon logs decoded text only with --decoded-text.
    let print_text = !json && (server.is_none() || m.decoded_text);
    // MAN-232, as the one-input path: stdout lines go through
    // `StopOnClose`, so a closed reader starts the drain through `stop`
    // instead of panicking, and becomes the exit status after it.
    let stdout_lines = crate::stdio::StopOnClose::stdout(stop.clone());
    let mut text = text_lines::TrackLines::default();
    let mut ready = vec![false; n];
    let mut rtty_logs: Vec<crate::RttyLogState> = rates
        .iter()
        .map(|&fs| crate::RttyLogState::new(fs))
        .collect();
    // MAN-141: start each feed from its opened input's span, before the
    // engine produces its first frame.
    let mut spectrum_threads = Vec::new();
    for (index, bound) in spectrum_bound.into_iter().enumerate() {
        let (Some(feed), Some(late)) = (bound, spectrum_late[index].as_ref()) else {
            continue;
        };
        let input = &opened.inputs()[index];
        let started = crate::spectrum_feed::open(
            feed,
            input.sample_rate_hz,
            input.center_freq_hz,
            input.rf_passband_hz,
            m.inputs[index].freq_correction_ppm,
            server.as_ref().map(|(_, server)| server.metrics.as_ref()),
        )?;
        if let Some((sink, thread)) = started {
            late.set(sink);
            spectrum_threads.push(thread);
        }
    }
    if let (Some(ftx), Some((_, server))) = (&ftx, &server) {
        ftx.bind(server.bus.clone(), server.metrics.clone());
    }
    // Only the engine's observers hold the feeds now, so each sender thread
    // ends when `listen_inputs` drops them.
    drop(spectrum_late);
    let stop_ready = stop.clone();
    let stop_end = stop.clone();
    let mut hearing = HearingCounters::new(n);
    let ends = manta_engine::listen_inputs(
        opened,
        m.cfg,
        clock,
        shared,
        |ev| {
            if json {
                stdout_lines.line(format_args!(
                    "{}",
                    serde_json::to_string(ev).unwrap_or_default()
                ));
            } else if print_text {
                if let Some(line) = text.ingest(ev) {
                    // As the one-input path: `--log-format json` makes
                    // every stderr line a JSON record (MAN-124), so the
                    // grouped text rides a `manta::text` event there.
                    if logging::is_json() {
                        tracing::info!(target: "manta::text", "{line}");
                    } else {
                        errln!("{line}");
                    }
                }
            }
        },
        |spot| {
            if let Some(chunks) = &chunks {
                chunks.record(spot.freq_hz);
            }
            if let Some((_, server)) = &server {
                let truncated = server.bus.publish(spot.clone());
                server
                    .metrics
                    .record_history_truncated(truncated.history_truncated as u64);
                server.metrics.record_json_stream_history_truncated(
                    truncated.stream_history_truncated as u64,
                );
                server.metrics.record_spot(spot);
                hearing.record(&server.metrics, &names, spot);
                let cty = server.lists.cty.load();
                if manta_server::spot_message::geography_is_unresolved(&cty, &spot.callsign)
                    || manta_server::spot_message::station_geography_unresolved(
                        &cty,
                        &server.station_callsign,
                    )
                {
                    server.metrics.record_unresolved_geography();
                }
            }
            if json {
                stdout_lines.line(format_args!("{}", fmt::spot_json(spot)));
            } else {
                stdout_lines.line(format_args!("{}", fmt::spot_line(spot)));
            }
        },
        |input, n_tracks| {
            // A batch queued before an outage, handled after the input's
            // health sink zeroed its count and marks, must not bring them
            // back for the whole outage (MAN-45); the first batch after
            // the reconnect publishes them again.
            if healthy[input].load(Ordering::Relaxed) {
                tracks[input].store(n_tracks as u64, Ordering::Relaxed);
                if let Some(marks_hz) = rtty_logs[input].poll(&rtty_observers[input]) {
                    let union = rtty_marks.set(input, marks_hz);
                    if let Some((_, server)) = &server {
                        server.metrics.set_rtty_signals(&union);
                    }
                }
            }
            // MAN-234: warn once at this input's first replaced sample and
            // keep its metric current, as the one-input path does per
            // `on_tracks`.
            let n_bad = bad[input].load(Ordering::Relaxed);
            if n_bad > 0 && bad_warned[input].get() == 0 {
                logging::warning(&fmt::bad_samples_live_warning(
                    &names[input],
                    n_bad,
                    server.is_some(),
                ));
                bad_warned[input].set(n_bad);
            }
            if let Some((_, server)) = &server {
                server.metrics.set_input_bad_samples(&names[input], n_bad);
                crate::run_cmd::publish_conditioned(
                    &server.metrics,
                    &names[input],
                    &m.inputs[input].conditioning,
                    &conditioned[input],
                );
            }
            if let Some((_, server)) = &server {
                server.metrics.set_active_tracks(sum(&tracks));
                server.metrics.set_static_crashes_total(sum(&crashes));
                let closes = lifecycles
                    .iter()
                    .fold(manta_engine::CloseCounts::default(), |sum, obs| {
                        sum + obs.snapshot().close_counts
                    });
                server
                    .metrics
                    .set_track_closes_total(crate::track_closes_of(&closes));
                server.metrics.record_pipeline_batch();
            }
            if !ready[input] && !stop_ready.load(Ordering::Relaxed) {
                ready[input] = true;
                tracing::info!(
                    "{}",
                    manta_server::status::format_pipeline_ready(
                        env!("CARGO_PKG_VERSION"),
                        &names[input],
                        rates[input]
                    )
                );
            }
        },
        |end| {
            if let Some(ftx) = &ftx {
                ftx.input_ended(end.index);
            }
            if let Some((_, server)) = &server {
                retire_input_gauges(&server.metrics, end.index, &tracks, &rtty_marks);
                let stopping = stop_end.load(Ordering::Relaxed);
                publish_input_end(&server.metrics, &end.name, &end.result, stopping);
            }
            // MAN-234: the input's total, only when it grew past the count
            // its first-sample line named (a clean and an error end alike).
            let bad_total = bad[end.index].load(Ordering::Relaxed);
            if bad_total > bad_warned[end.index].get() {
                logging::warning(&fmt::bad_samples_warning(&end.name, bad_total));
                bad_warned[end.index].set(bad_total);
            }
            if let Some(flag) = healthy.get(end.index) {
                flag.store(false, Ordering::Relaxed);
            }
            if let Err(e) = &end.result {
                tracing::error!(
                    "input {}: stopped ({e:#}); {}",
                    end.name,
                    decoding_line(&healthy)
                );
            }
        },
    )?;
    // MAN-78 D7: draining from here on; a later SIGHUP is ignored.
    if let Some(ftx) = &ftx {
        ftx.stop();
    }
    drain_gate.close();
    stop_ready.store(true, Ordering::Relaxed);
    // MAN-309: every input has ended, so every queue is closed; the writers
    // finalize during the drain and are collected after it, by one shared
    // deadline (one failing does not stop the others).
    // MAN-687: scheduled chunks close here too and are finished by the
    // same deadline after the drain, never on this thread before it.
    let chunk_handles = chunks
        .as_ref()
        .map(|chunks| chunks.close_all())
        .unwrap_or_default();
    let handles = take_recordings(&recordings);
    let recording_deadline = crate::recording::close_recordings(&handles);
    for thread in spectrum_threads {
        let _ = thread.join();
    }
    if print_text {
        for line in text.finish() {
            if logging::is_json() {
                tracing::info!(target: "manta::text", "{line}");
            } else {
                errln!("{line}");
            }
        }
    }
    if let Some((rt, server)) = server {
        server.metrics.mark_decode_stopped();
        server.metrics.set_active_tracks(0);
        server.metrics.set_rtty_signals(&[]);
        // MAN-256, as the one-input path: the status task is stopped and
        // joined before client shutdown is broadcast; the comparator joins
        // after, within its bound.
        crate::signal_spot_server_shutdown(&rt, &server);
        crate::shutdown_runtime_after_drain(rt, &server.tasks);
    }
    let recording_result = crate::recording::finish_recordings(handles, recording_deadline);
    // D17: a chunk that did not complete is logged, never the run's error.
    for handle in chunk_handles {
        crate::recording::discard_empty_recording(handle, recording_deadline);
    }
    // Chunks reaped just before the stop finish on their own threads; wait
    // for them within the same deadline and grace.
    if let Some(chunks) = &chunks {
        chunks.wait_finishing(crate::recording::recording_grace_end(recording_deadline));
    }
    if let Some(failed) = ends.iter().find(|e| e.result.is_err()) {
        let e = failed.result.as_ref().err().map(|e| format!("{e:#}"));
        bail!(
            "input {} ended in error: {}",
            fmt::quoted(&failed.name),
            e.unwrap_or_default()
        );
    }
    // MAN-232: a closed stdout reader stopped the run through `stop`; only
    // now, after the drain, does it become the exit status (141 / 1). An
    // input failure still wins, because it is reported first.
    stdout_lines.finish()?;
    // MAN-309: a recording that did not complete fails the run last.
    recording_result?;
    Ok(std::process::ExitCode::SUCCESS)
}

/// Whether the `manta-schedule` thread runs. Besides band sets and chunked
/// recording at startup, a SIGHUP reload can add band sets to a daemon that
/// started without them, or retune a receiver while its radio reopens
/// (`RetuneApplied::Deferred`): only that thread's tick applies the next
/// switch or the retry.
fn schedule_thread_needed(
    band_sets: bool,
    chunks: bool,
    reload_enabled: bool,
    live_retunable: bool,
) -> bool {
    band_sets || chunks || (reload_enabled && live_retunable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reloadable_daemon_with_a_retunable_input_runs_the_schedule_thread() {
        // No band sets and no [recording] at startup: SIGHUP can still add
        // band sets whose later switches only the schedule thread applies.
        assert!(schedule_thread_needed(false, false, true, true));
        assert!(!schedule_thread_needed(false, false, true, false));
        assert!(!schedule_thread_needed(false, false, false, true));
        assert!(schedule_thread_needed(true, false, false, false));
        assert!(schedule_thread_needed(false, true, false, false));
    }

    fn spot(callsign: &str, track_id: u32) -> manta_spot::Spot {
        manta_spot::Spot {
            callsign: callsign.to_string(),
            freq_hz: 14_025_000.0,
            snr_db: 20.0,
            wpm: 25.0,
            spot_type: manta_spot::SpotType::Cq,
            confidence: 0.9,
            emission_state: manta_spot::EmissionState::Confirmed,
            policy_level: manta_spot::SpotPolicy::Canonical,
            track_id,
            sample_ts: 0,
            rst: None,
            qrl_query: false,
            mode: manta_spot::SpotMode::Cw,
            baud: None,
        }
    }

    /// MAN-14: a spot counts against the input its track id belongs to
    /// (MAN-13 D3), and a callsign once per input.
    #[test]
    fn hearing_counters_attribute_spots_and_distinct_calls_by_track_id() {
        let names = vec!["alpha".to_string(), "beta".to_string()];
        let metrics = Metrics::new();
        metrics.register_input_hearing(&names);
        let mut hearing = HearingCounters::new(2);
        for (call, track_id) in [("W1AW", 1), ("W1AW", 3), ("K5ARH", 5), ("W1AW", 2)] {
            hearing.record(&metrics, &names, &spot(call, track_id));
        }
        let rows = metrics.input_hearing();
        assert_eq!((rows[0].spots, rows[0].distinct_calls), (3, 2));
        assert_eq!((rows[1].spots, rows[1].distinct_calls), (1, 1));
        metrics.set_input_cross_input_dupes("beta", 2);
        assert_eq!(
            input_hearing_totals(&metrics, &names),
            (vec![3, 1], vec![0, 2])
        );
    }

    #[test]
    fn fnv1a64_matches_the_reference_vectors() {
        assert_eq!(fnv1a64(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64("a"), 0xaf63_dc4c_8601_ec8c);
        assert_ne!(fnv1a64("W1AW"), fnv1a64("W1AX"));
    }

    #[test]
    fn session_nonce_for_one_file_is_todays_and_for_several_hashes_them_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.wav");
        let b = dir.path().join("b.wav");
        std::fs::write(&a, b"first recording").unwrap();
        std::fs::write(&b, b"second recording").unwrap();
        let one = crate::session_epoch::session_nonce_for_replay_path(&a).unwrap();
        assert_eq!(replay_nonce(&[&a]).unwrap(), one);
        let ab = replay_nonce(&[&a, &b]).unwrap();
        assert_eq!(ab, replay_nonce(&[&a, &b]).unwrap());
        assert_ne!(ab, one);
        assert_ne!(ab, replay_nonce(&[&b, &a]).unwrap());
    }

    /// MAN-625: a replayed recording keeps the nonce of the snapshot its
    /// source first opened, so one still being written gets the spot ids of
    /// a finalized copy of the prefix it replays, not of a longer one that a
    /// later open of the same path would see.
    #[test]
    fn replay_nonce_keeps_each_inputs_first_open_snapshot() {
        use manta_input::recording_format::MetadataRecord;
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let header = MetadataRecord::Header(manta_input::RecordingHeader {
            schema: "manta-iq.v1".into(),
            sample_format: "cf32_le".into(),
            sample_rate_hz: 48_000.0,
            center_freq_hz: 14_000_000.0,
            start_unix_seconds: 1_792_407_600,
            start_nanoseconds: 500,
            rf_passband_hz: [-24_000.0, 24_000.0],
            trusted_band_hz: None,
            analytic_guard_hz: 0.0,
            iq_swapped: false,
            input: None,
            band: None,
            chunk: None,
        })
        .to_line();
        let finalized = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, [0u8; 80]).unwrap();
            let end = MetadataRecord::End {
                sample_count: 10,
                reason: manta_input::EndReason::Stopped,
            }
            .to_line();
            std::fs::write(manta_input::metadata_path(&path), format!("{header}{end}")).unwrap();
            path
        };
        let copy = finalized("copy.cf32");
        let other = finalized("other.cf32");
        let growing = dir.path().join("growing.cf32");
        std::fs::write(&growing, [0u8; 80]).unwrap();
        std::fs::write(manta_input::partial_metadata_path(&growing), &header).unwrap();

        let spec = LiveSourceSpec::File {
            path: growing.clone(),
            source_iq: true,
            raw: None,
        };
        let (_source, nonce) = spec.open_with_replay_nonce(None, None, true).unwrap();
        assert!(nonce.is_some());
        // The recorder appends after the source has opened.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&growing)
            .unwrap()
            .write_all(&[0u8; 48])
            .unwrap();

        let expected = replay_nonce(&[&copy, &other]).unwrap();
        assert_eq!(
            replay_nonce_with(&[&growing, &other], &[nonce, None]).unwrap(),
            expected
        );
        assert_ne!(replay_nonce(&[&growing, &other]).unwrap(), expected);
    }

    #[test]
    fn live_offsets_are_measured_from_the_earliest_open() {
        let t0 = Instant::now();
        let at = [
            Some(t0 + Duration::from_millis(250)),
            Some(t0),
            None,
            Some(t0 + Duration::from_secs(2)),
        ];
        assert_eq!(
            live_offsets(&at),
            [
                Duration::from_millis(250),
                Duration::ZERO,
                Duration::ZERO,
                Duration::from_secs(2)
            ]
        );
        assert_eq!(live_offsets(&[None, None]), [Duration::ZERO; 2]);
    }

    fn health_state(n: usize, metrics: &Arc<Metrics>) -> InputHealthState {
        let slot = Arc::new(OnceLock::new());
        let _ = slot.set(metrics.clone());
        InputHealthState {
            healthy: Arc::new((0..n).map(|_| AtomicBool::new(true)).collect()),
            tracks: (0..n).map(|_| Arc::new(AtomicU64::new(0))).collect(),
            rtty: Arc::new(RttyMarks::new(n)),
            metrics: slot,
        }
    }

    #[test]
    fn source_health_sink_zeroes_only_its_own_inputs_tracks() {
        let metrics = Arc::new(Metrics::new());
        let state = health_state(3, &metrics);
        for (i, count) in [4, 5, 6].into_iter().enumerate() {
            state.tracks[i].store(count, Ordering::Relaxed);
        }
        state.rtty.set(0, vec![14_080_000.0]);
        state.rtty.set(1, vec![7_040_000.0]);
        let (tracks, healthy) = (state.tracks.clone(), state.healthy.clone());
        let mut sink = input_health_sink(1, "b".into(), state);
        sink(true); // the report at construction
        assert_eq!(tracks[1].load(Ordering::Relaxed), 5);
        sink(false);
        let counts: Vec<u64> = tracks.iter().map(|t| t.load(Ordering::Relaxed)).collect();
        assert_eq!(counts, [4, 0, 6]);
        assert_eq!(metrics.active_tracks(), 10);
        assert_eq!(metrics.source_health_counts(), (0, 1));
        assert_eq!(decoding_line(&healthy), "2 of 3 inputs decoding");
        sink(true);
        assert_eq!(metrics.source_health_counts(), (1, 1));
    }

    /// MAN-533: an input's loss sink records its reason against its own
    /// name only, once the daemon's `Metrics` is in the slot.
    #[test]
    fn input_loss_sink_records_only_its_own_input() {
        use manta_server::metrics::SourceLossReason;
        let metrics = Arc::new(Metrics::new());
        let slot = Arc::new(OnceLock::new());
        let mut early = input_loss_sink("a".into(), slot.clone());
        // Before the daemon's metrics exist the report is dropped.
        early(SourceLossReason::ReadFailed);
        let _ = slot.set(metrics.clone());
        metrics.set_source_health("a", true);
        metrics.set_source_health("b", true);
        let mut sink = input_loss_sink("b".into(), slot);
        sink(SourceLossReason::NoUsableSamples);
        let rows = metrics.source_snapshot_at(Instant::now());
        let a = rows.iter().find(|r| r.name == "a").unwrap();
        let b = rows.iter().find(|r| r.name == "b").unwrap();
        assert_eq!(a.losses_total, 0);
        assert_eq!(a.last_loss, None);
        assert_eq!(b.losses_total, 1);
        assert_eq!(
            b.last_loss.map(|(reason, _)| reason),
            Some(SourceLossReason::NoUsableSamples)
        );
    }

    #[test]
    fn rtty_marks_publish_the_union_and_a_lost_input_clears_only_its_own() {
        let marks = RttyMarks::new(2);
        assert_eq!(marks.set(0, vec![14_080_000.0]), [14_080_000.0]);
        assert_eq!(
            marks.set(1, vec![7_040_000.0, 7_045_000.0]),
            [7_040_000.0, 7_045_000.0, 14_080_000.0]
        );
        // One signal both receivers mark counts once.
        assert_eq!(marks.set(1, vec![14_080_012.0]), [14_080_000.0]);
        assert_eq!(marks.set(1, Vec::new()), [14_080_000.0]);
    }

    #[test]
    fn an_input_that_ended_cleanly_reads_down_and_the_others_keep_their_state() {
        let metrics = Metrics::new();
        metrics.set_source_health("a", true);
        metrics.set_source_health("b", true);
        publish_input_end(&metrics, "a", &Ok(()), false);
        assert_eq!(metrics.source_health_counts(), (1, 2));
        // Terminal: a late regular write cannot bring it back.
        metrics.set_source_health("a", true);
        assert_eq!(metrics.source_health_counts(), (1, 2));
    }

    #[test]
    fn a_clean_end_at_shutdown_is_not_an_outage_but_an_error_is() {
        let metrics = Metrics::new();
        metrics.set_source_health("a", true);
        metrics.set_source_health("b", true);
        publish_input_end(&metrics, "a", &Ok(()), true);
        assert_eq!(metrics.source_health_counts(), (2, 2));
        publish_input_end(&metrics, "b", &Err(anyhow::anyhow!("boom")), true);
        assert_eq!(metrics.source_health_counts(), (1, 2));
    }

    #[test]
    fn an_ended_input_leaves_the_summed_track_and_rtty_gauges() {
        let metrics = Metrics::new();
        let tracks: Vec<Arc<AtomicU64>> = [4, 5].map(|c| Arc::new(AtomicU64::new(c))).into();
        let marks = RttyMarks::new(2);
        marks.set(0, vec![7_040_000.0]);
        metrics.set_rtty_signals(&marks.set(1, vec![14_080_000.0]));
        metrics.set_active_tracks(sum(&tracks));
        retire_input_gauges(&metrics, 1, &tracks, &marks);
        assert_eq!(metrics.active_tracks(), 4);
        let text = metrics.render_prometheus_text();
        assert!(
            text.contains(r#"manta_rtty_signals{band="20m"} 0"#),
            "{text}"
        );
        assert!(
            text.contains(r#"manta_rtty_signals{band="40m"} 1"#),
            "{text}"
        );
    }

    #[test]
    fn decoding_line_counts_healthy_inputs() {
        let healthy: Vec<AtomicBool> = [true, false, true].map(AtomicBool::new).into();
        assert_eq!(decoding_line(&healthy), "2 of 3 inputs decoding");
        healthy[1].store(true, Ordering::Relaxed);
        assert_eq!(decoding_line(&healthy), "3 of 3 inputs decoding");
    }

    #[test]
    fn a_split_streams_spawn_band_is_logged_in_absolute_khz() {
        let mut input = manta_engine::OpenedInput {
            name: "kiwi-60m-1".into(),
            sample_rate_hz: 96_000.0,
            center_freq_hz: 5_355_250.0,
            rf_passband_hz: (-5_000.0, 5_000.0),
            trusted_band_hz: None,
            spawn_band_hz: Some((f64::NEG_INFINITY, 3_843.75)),
        };
        assert_eq!(
            spawn_band_line(&input).unwrap(),
            "input kiwi-60m-1: new tracks start only from 5350.25 to 5359.094 kHz; the rest of \
             its passband is nearer another stream's centre"
        );
        input.spawn_band_hz = None;
        assert_eq!(spawn_band_line(&input), None);
    }

    #[test]
    fn an_input_without_a_frequency_is_refused_naming_it() {
        let inputs = [ResolvedInput {
            cw_policy: Default::default(),
            conditioning: Default::default(),
            name: "b".into(),
            entry: None,
            digital_modes: Vec::new(),
            spec: LiveSourceSpec::AudioDevice(None),
            freq_correction_ppm: 0.0,
            dial_freq_hz: None,
            capture_rate_hz: None,
            record_iq: None,
            record_required: false,
            spectrum: None,
            spawn_band_hz: None,
        }];
        let err = check_rf_references(&inputs).unwrap_err().to_string();
        assert_eq!(
            err,
            "input \"b\" carries no frequency of its own: set center_freq_hz in its input \
             entry"
        );
    }
}
