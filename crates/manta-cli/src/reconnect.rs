//! MAN-73: keep a live input source alive across disconnects. A read error
//! from the wrapped source is not fatal -- it's retried forever (until
//! Ctrl-C) with `manta_server::backoff`'s shared 1s->60s policy, reusing
//! the same policy the outbound RBN uplink (`uplink.rs`) already uses.
//! Health transitions (`manta_source_health`) are reported through a
//! caller-supplied sink, and a reconnect reports the outage, in samples,
//! via `IqSource::take_discontinuity()` so `manta_engine::listen` can keep
//! spot timestamps wall-clock-true without splicing or zero-filling the
//! gap. Never wraps file replay: its errors and EOF are deterministic and
//! must reach `listen()` unchanged.
//!
//! Time and sleeping are behind the `ReconnectEnv` trait so the state
//! machine's tests run instantly, with no real sleeping.
//!
//! MAN-252: each reopen runs on its own short-lived `reopen-<kind>` thread
//! while `read()` waits for it in `REAL_ENV_SLEEP_SLICE` slices, checking
//! `stop` between them. A stop request that lands mid-reopen -- a stalled
//! DNS lookup, TCP connect, WebSocket handshake or driver open -- ends
//! `read()` with EOF at once and abandons the attempt, because the daemon
//! starts draining its clients only after `listen()` returns.
//!
//! MAN-533: every lost connection's error is classified -- a source that
//! kept reading without a usable sample (`manta_input::NoUsableSamples`)
//! or any other read failure -- and reported through an optional loss sink
//! before the unhealthy edge, so `/status` can show why the source was
//! dropped and reopened.

use manta_input::{InputHealthCounters, IqSource};
use manta_server::backoff::{next_backoff, AttemptOutcome, INITIAL_BACKOFF};
use manta_server::metrics::{InputHealth, SourceLossReason};
use num_complex::Complex32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Wall clock + interruptible sleep, injected so tests run instantly and
/// deterministically instead of depending on real time.
pub(crate) trait ReconnectEnv {
    fn now(&mut self) -> Instant;
    /// A `Send` read on this env's clock, taken where the reopen worker
    /// timestamps its entry into the open call (MAN-259 review round):
    /// the outage's base must be sampled there, not on the reading
    /// thread before the spawn, or the worker's scheduling delay --
    /// during which nothing acquires -- is dropped from the outage.
    fn clock(&self) -> Box<dyn Fn() -> Instant + Send>;
    /// Sleep up to `d`, checking `stop` as it goes. Returns `false` as
    /// soon as `stop` is observed set (the sleep may not have run for the
    /// full duration), `true` otherwise.
    fn sleep(&mut self, d: Duration, stop: &AtomicBool) -> bool;
}

/// Real wall clock, sleeping in short slices so a `stop` set mid-backoff
/// is noticed promptly (bounds Ctrl-C latency during backoff to the slice
/// length) rather than only after the full backoff duration elapses.
pub(crate) struct RealEnv;

/// How often a wait during an outage checks `stop`: `RealEnv::sleep`'s
/// backoff slices and, in real time whatever the env, the wait for a reopen
/// running on its own thread (MAN-252). Bounds the stop latency of both.
const REAL_ENV_SLEEP_SLICE: Duration = Duration::from_millis(100);

impl ReconnectEnv for RealEnv {
    fn now(&mut self) -> Instant {
        Instant::now()
    }

    fn clock(&self) -> Box<dyn Fn() -> Instant + Send> {
        Box::new(Instant::now)
    }

    fn sleep(&mut self, d: Duration, stop: &AtomicBool) -> bool {
        let deadline = Instant::now() + d;
        loop {
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            std::thread::sleep(REAL_ENV_SLEEP_SLICE.min(deadline - now));
        }
    }
}

/// A source as an opener builds it: `Send`, because MAN-252 runs every
/// reopen on its own thread and hands the result to the decode thread.
pub(crate) type SendSource = Box<dyn IqSource + Send>;
pub(crate) type Opener = Box<dyn FnMut() -> anyhow::Result<SendSource> + Send>;
pub(crate) type HealthSink = Box<dyn FnMut(bool)>;

/// MAN-533: told the reason of every lost connection (D9), before the
/// unhealthy edge. `Send` so multi-input and grouped HPSDR can share it.
pub(crate) type LossSink = Box<dyn FnMut(SourceLossReason) + Send>;

/// MAN-533: the `/status` reason for a lost connection's error.
pub(crate) fn loss_reason(err: &anyhow::Error) -> SourceLossReason {
    if manta_input::is_no_usable_samples(err) {
        SourceLossReason::NoUsableSamples
    } else {
        SourceLossReason::ReadFailed
    }
}

/// A reopen running on its own thread (MAN-252). The `Instant` the
/// worker sends with its result is its entry into the open call: the
/// outage's base (MAN-259 review round), which must include the
/// worker's scheduling delay.
struct PendingReopen {
    rx: mpsc::Receiver<(Instant, anyhow::Result<SendSource>)>,
    worker: JoinHandle<()>,
}

/// MAN-228: a source's MAN-56 input-health counters summed over every
/// connection a `ReconnectingSource` makes. Each reopen builds a new device
/// with its own fresh `InputHealthCounters`, so a handle taken from one
/// connection freezes at the first reconnect; this is the one handle that
/// stays current for the whole process.
///
/// `snapshot()` reads the live connection's atomics directly rather than
/// syncing a copy after each `read()` returns: HPSDR counts malformed
/// datagrams *inside* a `read()` that never returns while no valid packet
/// arrives, and those counts must still reach `/metrics`.
pub(crate) struct InputHealthTotals {
    state: Mutex<TotalsState>,
}

struct TotalsState {
    /// Final counts of every connection already lost.
    retired: InputHealth,
    /// The live connection's own counters; `None` during an outage.
    current: Option<Arc<InputHealthCounters>>,
}

fn add_health(a: InputHealth, b: InputHealth) -> InputHealth {
    InputHealth {
        queue_dropped_samples: a.queue_dropped_samples + b.queue_dropped_samples,
        dropped_packets: a.dropped_packets + b.dropped_packets,
        gaps_detected: a.gaps_detected + b.gaps_detected,
        malformed_packets: a.malformed_packets + b.malformed_packets,
        lost_samples: a.lost_samples + b.lost_samples,
    }
}

impl InputHealthTotals {
    pub(crate) fn new(first: Arc<InputHealthCounters>) -> Self {
        InputHealthTotals {
            state: Mutex::new(TotalsState {
                retired: InputHealth::default(),
                current: Some(first),
            }),
        }
    }

    /// Totals starting from `first`'s counters, or `None` when it counts
    /// nothing (MAN-56's "absent means not measured").
    pub(crate) fn for_source(first: &dyn IqSource) -> Option<Arc<Self>> {
        first
            .health_counters()
            .map(|counters| Arc::new(Self::new(counters)))
    }

    /// Retired connections' totals plus the live connection's counts so
    /// far. Monotonic: `retire_current` folds a lost connection's final
    /// counts in under the same lock, so the sum never dips.
    pub(crate) fn snapshot(&self) -> InputHealth {
        let state = self.state.lock().expect("input health lock poisoned");
        match &state.current {
            Some(counters) => add_health(state.retired, crate::input_health_of(counters)),
            None => state.retired,
        }
    }

    /// The live connection was lost (and already dropped, so its counts
    /// are final): fold them into `retired`.
    pub(crate) fn retire_current(&self) {
        let mut state = self.state.lock().expect("input health lock poisoned");
        if let Some(counters) = state.current.take() {
            state.retired = add_health(state.retired, crate::input_health_of(&counters));
        }
    }

    /// A reopened connection's counters, which start at 0. Only ever
    /// called after `retire_current`, so nothing still attached is lost.
    pub(crate) fn attach(&self, counters: Option<Arc<InputHealthCounters>>) {
        let mut state = self.state.lock().expect("input health lock poisoned");
        debug_assert!(
            state.current.is_none(),
            "attach without retiring the lost connection first"
        );
        state.current = counters;
    }
}

/// Wraps a live `IqSource`, reopening it with backoff whenever it errors.
/// `listen()` never observes the intermediate error: from its perspective
/// `read()` just returns real samples a little later than usual, after an
/// outage reported once via `take_discontinuity()`. A stop during an
/// outage returns end of stream with that outage still pending (MAN-258).
///
/// MAN-252: the opener runs on a `reopen-<kind>` thread, never on the
/// reading thread, and `read()` returns EOF within one
/// `REAL_ENV_SLEEP_SLICE` of a stop request during the backoff or the
/// reopen, without waiting for the reopen to return: the daemon's client
/// drain starts only after `listen()` returns, and a reopen can take tens
/// of seconds (Kiwi) or have no bound at all (an HPSDR or ka9q hostname
/// lookup, a SoapySDR driver open). An abandoned attempt finishes on its
/// own thread, or dies with the process.
pub(crate) struct ReconnectingSource<E: ReconnectEnv = RealEnv> {
    /// The source's name in log lines: its type, or with several inputs
    /// (MAN-13) the input's name.
    name: String,
    inner: Option<Box<dyn IqSource>>,
    /// Shared with the reopen thread, which locks it for the call; kept
    /// here rather than moved into the thread so a failed spawn loses
    /// nothing (MAN-252).
    opener: Arc<Mutex<Opener>>,
    /// The reopen in flight, if any. Never more than one: `read()` starts
    /// an attempt only when none is pending.
    reopen: Option<PendingReopen>,
    stop: Arc<AtomicBool>,
    env: E,
    on_health: HealthSink,
    /// MAN-533: called with the reason of every lost connection, before
    /// `on_health(false)`; `None` (the default) records nothing.
    on_loss: Option<LossSink>,
    reported_healthy: bool,
    fs: f64,
    center_freq_hz: f64,
    /// MAN-733 D9: the inner source owns its centre (a TCI radio program),
    /// so `center_freq_hz` follows it after every read and a reopen at
    /// another centre is a retune, not a fatal error. Off by default.
    follows_centre: bool,
    /// MAN-312: the first connection's `rf_passband_hz`, reported through
    /// outages like `fs`/`center_freq_hz`, so `listen`'s static-crash
    /// detector judges the real passband (a KiwiSDR's ±5 kHz, rig audio's
    /// one-sided band) rather than the trait's full-Nyquist default.
    rf_passband_hz: (f64, f64),
    /// MAN-196: the first connection's `trusted_band_hz`, reported through
    /// outages with `rf_passband_hz` (every reopen rebuilds the same
    /// decimator, so the band is stable across reconnects; `None` for a
    /// non-decimated source stays `None`).
    trusted_band_hz: Option<(f64, f64)>,
    /// MAN-273: the first connection's `analytic_guard_hz`.
    analytic_guard_hz: f64,
    /// MAN-648: the first connection's `iq_swapped` (every reopen goes
    /// through the same `iq_swap` setting), so a recording made through
    /// this wrapper is marked as already swapped.
    iq_swapped: bool,
    /// MAN-686: the first connection's `device_sample_rate_hz`; a reopen
    /// reporting another value ends the run like a changed `fs`.
    device_sample_rate_hz: Option<f64>,
    backoff: Duration,
    max_backoff: Duration,
    /// MAN-686: set by a cap below the shared 60 s ceiling. A failed
    /// attempt's own open time then counts against the next wait, so
    /// attempts start at most `max_backoff` apart.
    pace_from_attempt_start: bool,
    /// When the reopen in flight started (paced sources only).
    attempt_started: Option<Instant>,
    /// Open time of the last failed attempt, taken off the next wait.
    open_time_credit: Duration,
    /// When the current `inner` returned its first real sample since it
    /// was (re)opened, on the env clock; `None` until then. Decides
    /// `Disconnected { up_for }` vs `NeverConnected` the next time it
    /// errors, mirroring `uplink.rs`'s own "reached login" distinction, and
    /// whether it stayed up `STABLE_UPTIME` -- the only loss that restarts
    /// the ladder (MAN-770).
    productive_since: Option<Instant>,
    /// The wait the current connection's attempt slept before it opened;
    /// `Duration::ZERO` for the original source. A short productive loss
    /// climbs one rung above it, so a receiver that sends a little and
    /// hangs up is not retried once a second forever (MAN-770).
    attempt_rung: Duration,
    /// Whether the current `inner` came from `opener` (a reconnect) rather
    /// than being the original source passed to `new`/`with_env` -- gates
    /// the pre-first-read stop check (MAN-252): a stop that lands before
    /// the reopened source has returned data ends the stream with the
    /// outage still pending (MAN-258).
    reopened: bool,
    /// Where a reconnect's outage ends (MAN-259): the reopened source's
    /// acquisition start -- the reopen worker's entry into its open
    /// call, plus that call's `acquisition_start_offset()`. `Some` only
    /// while the current `inner` came from `opener` (a reconnect)
    /// rather than being the original source passed to `new`/`with_env`
    /// and has not yet returned data -- only a reconnected source's
    /// first successful read produces a discontinuity, which takes it.
    resumption_anchor: Option<Instant>,
    last_ok: Instant,
    /// This wrapper's own outage plus any the inner source reported
    /// (MAN-305), pending for `take_discontinuity()`.
    discontinuity: Option<u64>,
    /// MAN-305: the inner source's spliced losses, pending for
    /// `take_missing_samples()`.
    missing: Option<u64>,
    /// MAN-202: the current inner source's unknown-length loss, pending for
    /// `take_unknown_gap()`.
    unknown_gap: bool,
    /// MAN-201: a stream that was delivering has just been lost, pending
    /// for `take_stalled()`.
    stalled: bool,
    /// MAN-201: return from `read` to report a stall. Off only for tests of
    /// the outage itself, which read straight through it.
    report_stalls: bool,
    /// MAN-228: `None` when the first source counts nothing (MAN-56's
    /// "absent means not measured").
    input_health: Option<Arc<InputHealthTotals>>,
}

impl ReconnectingSource<RealEnv> {
    pub(crate) fn new(
        name: impl Into<String>,
        first: Box<dyn IqSource>,
        opener: Opener,
        stop: Arc<AtomicBool>,
        initial_healthy: bool,
        on_health: HealthSink,
    ) -> Self {
        let mut source = Self::with_env(
            name,
            first,
            opener,
            stop,
            initial_healthy,
            on_health,
            RealEnv,
        );
        source.report_stalls = true;
        source
    }
}

impl<E: ReconnectEnv> ReconnectingSource<E> {
    pub(crate) fn with_env(
        name: impl Into<String>,
        first: Box<dyn IqSource>,
        opener: Opener,
        stop: Arc<AtomicBool>,
        initial_healthy: bool,
        mut on_health: HealthSink,
        mut env: E,
    ) -> Self {
        on_health(initial_healthy);
        let fs = first.sample_rate();
        let center_freq_hz = first.center_freq_hz();
        let rf_passband_hz = first.rf_passband_hz();
        let trusted_band_hz = first.trusted_band_hz();
        let analytic_guard_hz = first.analytic_guard_hz();
        let iq_swapped = first.iq_swapped();
        let device_sample_rate_hz = first.device_sample_rate_hz();
        let last_ok = env.now();
        let input_health = InputHealthTotals::for_source(first.as_ref());
        ReconnectingSource {
            name: name.into(),
            inner: Some(first),
            opener: Arc::new(Mutex::new(opener)),
            reopen: None,
            stop,
            env,
            on_health,
            on_loss: None,
            reported_healthy: initial_healthy,
            fs,
            center_freq_hz,
            follows_centre: false,
            rf_passband_hz,
            trusted_band_hz,
            analytic_guard_hz,
            iq_swapped,
            device_sample_rate_hz,
            backoff: INITIAL_BACKOFF,
            max_backoff: Duration::from_secs(60),
            pace_from_attempt_start: false,
            attempt_started: None,
            open_time_credit: Duration::ZERO,
            productive_since: None,
            attempt_rung: Duration::ZERO,
            reopened: false,
            resumption_anchor: None,
            last_ok,
            discontinuity: None,
            missing: None,
            unknown_gap: false,
            stalled: false,
            report_stalls: false,
            input_health,
        }
    }

    /// MAN-228: the input-health counters summed over every connection, for
    /// the daemon's `manta_input_*` poller. Deliberately not exposed as
    /// `IqSource::health_counters()`: that returns one connection's handle,
    /// which goes stale at the next reconnect -- the bug this replaces.
    pub(crate) fn input_health(&self) -> Option<Arc<InputHealthTotals>> {
        self.input_health.clone()
    }

    /// MAN-533: report every lost connection's reason through `sink`,
    /// called once per `source <name> lost:` line (a failed reopen attempt
    /// is not a loss) and before the unhealthy edge.
    pub(crate) fn with_max_backoff(mut self, cap: Duration) -> Self {
        self.max_backoff = cap;
        self.pace_from_attempt_start = cap < Duration::from_secs(60);
        self
    }

    /// MAN-733 D9: let the inner source's centre move (see `follows_centre`).
    /// The engine rebuilds its segment at the new centre on the discontinuity
    /// the move or the outage reports.
    pub(crate) fn with_moving_centre(mut self) -> Self {
        self.follows_centre = true;
        self
    }

    /// Copy the inner source's centre when it owns it (MAN-733 D9).
    fn follow_centre(&mut self) {
        if self.follows_centre {
            if let Some(inner) = &self.inner {
                self.center_freq_hz = inner.center_freq_hz();
            }
        }
    }

    pub(crate) fn with_loss_sink(mut self, sink: LossSink) -> Self {
        self.on_loss = Some(sink);
        self
    }

    fn report_health(&mut self, healthy: bool) {
        if healthy != self.reported_healthy {
            (self.on_health)(healthy);
            self.reported_healthy = healthy;
        }
    }

    /// MAN-305: fold the gap reports the inner source left for the read
    /// that just returned into this wrapper's own. An inner outage adds to
    /// any outage of this wrapper's still pending (until MAN-305 it was
    /// dropped, so no live source's gap report reached `listen()`), and a
    /// spliced loss is passed through.
    fn absorb_inner_gaps(&mut self) {
        let Some(inner) = self.inner.as_mut() else {
            return;
        };
        if let Some(k) = inner.take_discontinuity() {
            *self.discontinuity.get_or_insert(0) += k;
        }
        if let Some(k) = inner.take_missing_samples() {
            *self.missing.get_or_insert(0) += k;
        }
        // MAN-202: forwarded from the current inner only; one a lost inner
        // left pending is dropped with it, inside the reopen's outage.
        self.unknown_gap |= inner.take_unknown_gap();
    }

    /// MAN-258: a stop before the source came back ends the stream with
    /// the outage still pending (its length so far, in samples), so
    /// `listen()` closes the open tracks with the outage teardown rather
    /// than as an end of signal. Returns the `0` the caller hands back.
    fn end_during_outage(&mut self) -> usize {
        let outage = self.env.now().duration_since(self.last_ok);
        self.discontinuity = Some((outage.as_secs_f64() * self.fs).round() as u64);
        0
    }

    /// Starts one reopen on its own `reopen-<kind>` thread (MAN-252).
    fn spawn_reopen(&self) -> std::io::Result<PendingReopen> {
        let (tx, rx) = mpsc::channel();
        let opener = self.opener.clone();
        let clock = self.env.clock();
        let worker = std::thread::Builder::new()
            .name(format!("reopen-{}", self.name))
            .spawn(move || {
                let mut opener = opener.lock().expect("reopen lock poisoned");
                // MAN-259 review round: the outage's base is this
                // thread's entry into the open call. Sampled on the
                // reading thread before the spawn it missed the OS's
                // scheduling delay for this worker -- signal-silent
                // time the outage must keep -- and every later spot
                // landed early by that delay.
                let base = clock();
                let result = opener();
                // The receiver is gone once a stop abandoned this
                // attempt: the late source is then dropped here, on
                // this thread.
                let _ = tx.send((base, result));
            })?;
        Ok(PendingReopen { rx, worker })
    }

    /// Waits for the pending reopen, checking `stop` every
    /// `REAL_ENV_SLEEP_SLICE`. `None` once `stop` is set: the attempt stays
    /// pending and is left to finish (or die with the process) on its own.
    /// An opener panic is re-raised here, on the reading thread, as it was
    /// when the opener ran on it.
    ///
    /// A result that arrives while the receive is waiting does not override
    /// a stop observed in that same window: the late source is dropped here
    /// rather than installed and read after the stop request (MAN-252).
    fn await_reopen(&mut self) -> Option<(Instant, anyhow::Result<SendSource>)> {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return None;
            }
            let pending = self.reopen.as_ref().expect("a reopen is in flight");
            match pending.rx.recv_timeout(REAL_ENV_SLEEP_SLICE) {
                Ok(result) => {
                    // The worker has finished, so this is the intentional
                    // detach after a result, not a leak: dropping
                    // `PendingReopen` detaches its already-exited thread.
                    self.reopen = None;
                    if self.stop.load(Ordering::Relaxed) {
                        // `result` (a source, `Send` by construction) is
                        // disposed of here, never read.
                        return None;
                    }
                    return Some(result);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    let pending = self.reopen.take().expect("checked above");
                    match pending.worker.join() {
                        Err(payload) => std::panic::resume_unwind(payload),
                        Ok(()) => unreachable!("the reopen thread always sends its result"),
                    }
                }
            }
        }
    }

    /// A reopen attempt failed before producing a source: back off and say
    /// when the next attempt runs.
    fn attempt_failed(&mut self, cause: &str) {
        self.backoff =
            next_backoff(self.backoff, &AttemptOutcome::NeverConnected).min(self.max_backoff);
        if let Some(started) = self.attempt_started.take() {
            self.open_time_credit = self.env.now().saturating_duration_since(started);
        }
        let wait = self.backoff.saturating_sub(self.open_time_credit);
        crate::logging::warning(&format!(
            "source {} reconnect attempt failed: {}; retrying in {}s",
            self.name,
            cause,
            wait.as_secs_f64().ceil() as u64
        ));
    }
}

impl<E: ReconnectEnv> IqSource for ReconnectingSource<E> {
    fn sample_rate(&self) -> f64 {
        self.fs
    }

    fn center_freq_hz(&self) -> f64 {
        self.center_freq_hz
    }

    fn rf_passband_hz(&self) -> (f64, f64) {
        self.rf_passband_hz
    }

    /// MAN-196: the first connection's trusted band, forwarded like
    /// `rf_passband_hz` above so a decimated reconnecting source's spawn
    /// veto survives outages.
    fn trusted_band_hz(&self) -> Option<(f64, f64)> {
        self.trusted_band_hz
    }

    /// MAN-273: the first connection's analytic guard, snapshotted like
    /// `trusted_band_hz` above.
    fn analytic_guard_hz(&self) -> f64 {
        self.analytic_guard_hz
    }

    fn iq_swapped(&self) -> bool {
        self.iq_swapped
    }

    fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.inner.is_none() {
                if self.reopen.is_none() {
                    let wait = self
                        .backoff
                        .saturating_sub(std::mem::take(&mut self.open_time_credit));
                    self.attempt_rung = self.backoff;
                    if !self.env.sleep(wait, &self.stop) {
                        // Ctrl-C during the outage: end of stream, with the
                        // outage left pending (MAN-258).
                        return Ok(self.end_during_outage());
                    }
                    if self.pace_from_attempt_start {
                        self.attempt_started = Some(self.env.now());
                    }
                    match self.spawn_reopen() {
                        Ok(pending) => self.reopen = Some(pending),
                        Err(e) => {
                            self.attempt_failed(&format!("could not start the reopen thread: {e}"));
                            continue;
                        }
                    }
                }
                let Some((base, opened)) = self.await_reopen() else {
                    // Ctrl-C mid-reopen (MAN-252): end of stream without
                    // waiting for the attempt to return, with the outage
                    // left pending (MAN-258).
                    return Ok(self.end_during_outage());
                };
                match opened {
                    Ok(src) => {
                        if src.sample_rate() != self.fs {
                            anyhow::bail!(
                                "source {} reopened with a different sample rate \
                                 ({} Hz, expected {} Hz)",
                                self.name,
                                src.sample_rate(),
                                self.fs
                            );
                        }
                        // MAN-686 (D6): a resampling source can keep its
                        // output rate while its device rate changes.
                        if src.device_sample_rate_hz() != self.device_sample_rate_hz {
                            let rate =
                                |r: Option<f64>| r.map_or("none".to_string(), |r| r.to_string());
                            anyhow::bail!(
                                "source {} reopened with a different device sample rate \
                                 ({} Hz, expected {} Hz)",
                                self.name,
                                rate(src.device_sample_rate_hz()),
                                rate(self.device_sample_rate_hz)
                            );
                        }
                        if !self.follows_centre && src.center_freq_hz() != self.center_freq_hz {
                            anyhow::bail!(
                                "source {} reopened with a different center frequency \
                                 ({}, expected {})",
                                self.name,
                                manta_server::human::khz(src.center_freq_hz()),
                                manta_server::human::khz(self.center_freq_hz)
                            );
                        }
                        // MAN-140 (D14): the passband is reported from the first
                        // connection, so a reopen onto a different filter would
                        // leave it stale; end the run as a retune does.
                        if src.rf_passband_hz() != self.rf_passband_hz {
                            let (lo, hi) = src.rf_passband_hz();
                            let (lo0, hi0) = self.rf_passband_hz;
                            anyhow::bail!(
                                "source {} reopened with a different passband \
                                 ({lo} .. {hi} Hz, expected {lo0} .. {hi0} Hz)",
                                self.name
                            );
                        }
                        if let Some(totals) = &self.input_health {
                            totals.attach(src.health_counters());
                        }
                        // MAN-259: the outage ends where the reopened
                        // source began acquiring -- the reopen worker's
                        // entry into the open call (`base`, which keeps
                        // the worker's scheduling delay in the outage)
                        // plus the open call's own report of how far
                        // in that was. Clamped to now, so no driver can
                        // end it in the future.
                        let now = self.env.now();
                        self.resumption_anchor = Some(
                            base.checked_add(src.acquisition_start_offset())
                                .map_or(now, |anchor| anchor.min(now)),
                        );
                        self.inner = Some(src as Box<dyn IqSource>);
                        self.productive_since = None;
                        self.reopened = true;
                        continue;
                    }
                    Err(e) => {
                        self.attempt_failed(&crate::fmt::cause_text(&e));
                        continue;
                    }
                }
            }

            // A reopened source's outage ends where its acquisition began
            // (MAN-259, `resumption_anchor`), not where its opener returned
            // or its first read began: a driver starts streaming inside its
            // open call (Kiwi's `SET mod=iq`, Soapy's activate, HPSDR's
            // start command, cpal's start, ka9q's data join), the samples
            // captured from then on come back from `read()`, and the engine
            // counts them as it processes them. Counting that span as
            // outage too shifted every later spot timestamp late. The anchor
            // is never later than the first read's start, so PR #207's
            // round-3 rule (the first read's capture time is not outage)
            // still holds. Bound: any delay between the start trigger and
            // the device's first captured sample is excluded from the gap.
            //
            // MAN-252: a stop that landed while the result was being
            // accepted and installed wins over that first read -- it has
            // not started yet, so do not start it after a stop request.
            // The source has returned nothing yet, so the outage is still
            // open and stays pending (MAN-258).
            if self.reopened && self.stop.load(Ordering::Relaxed) {
                return Ok(self.end_during_outage());
            }
            let inner = self.inner.as_mut().expect("checked Some above");
            match inner.read(buf) {
                Ok(0) => {
                    // MAN-201: a stall is not an end of stream.
                    self.stalled = inner.take_stalled();
                    // An inner end of stream may leave a gap pending too
                    // (MAN-258).
                    self.absorb_inner_gaps();
                    self.follow_centre();
                    return Ok(0);
                }
                Ok(n) => {
                    if self.productive_since.is_none() {
                        // The ladder restarts only once this connection has
                        // stayed up `STABLE_UPTIME` (MAN-770), decided at
                        // its loss below.
                        self.productive_since = Some(self.env.now());
                        self.attempt_started = None;
                        if let Some(resumed_at) = self.resumption_anchor.take() {
                            let outage = resumed_at.duration_since(self.last_ok);
                            let gap = (outage.as_secs_f64() * self.fs).round() as u64;
                            self.discontinuity = Some(gap);
                            // MAN-202: the outage covers any unknown
                            // loss from before it.
                            self.unknown_gap = false;
                            self.reopened = false;
                            crate::logging::note(&format!(
                                "source {} reconnected after {:.1}s",
                                self.name,
                                outage.as_secs_f64()
                            ));
                        }
                    }
                    // After this wrapper's own outage, so an inner report
                    // adds to it rather than being overwritten.
                    self.absorb_inner_gaps();
                    self.follow_centre();
                    self.last_ok = self.env.now();
                    self.report_health(true);
                    return Ok(n);
                }
                Err(e) => {
                    let now = self.env.now();
                    let outcome = AttemptOutcome::from_uptime(
                        self.productive_since
                            .take()
                            .map(|since| now.saturating_duration_since(since)),
                    );
                    self.inner = None;
                    if let Some(totals) = &self.input_health {
                        totals.retire_current();
                    }
                    // A short productive loss climbs from the rung this
                    // connection's attempt waited on; a never-productive one
                    // from the current rung; a stable one restarts at 1 s.
                    let below = match outcome {
                        AttemptOutcome::Disconnected { .. } => self.attempt_rung,
                        AttemptOutcome::NeverConnected => self.backoff,
                    };
                    self.backoff = next_backoff(below, &outcome).min(self.max_backoff);
                    // A reopen that failed before its first sample is still
                    // one attempt: its handshake and read count against the
                    // next wait, as a failed open's do.
                    if let Some(started) = self.attempt_started.take() {
                        self.open_time_credit = self.env.now().saturating_duration_since(started);
                    }
                    let reason = loss_reason(&e);
                    crate::logging::warning(&format!(
                        "source {} lost: {}; reconnecting in {}s",
                        self.name,
                        crate::fmt::cause_text(&e),
                        self.backoff
                            .saturating_sub(self.open_time_credit)
                            .as_secs_f64()
                            .ceil() as u64
                    ));
                    // MAN-533 D9: the reason is recorded on every loss, a
                    // never-productive source's repeats included, and
                    // before the unhealthy edge.
                    if let Some(on_loss) = self.on_loss.as_mut() {
                        on_loss(reason);
                    }
                    self.report_health(false);
                    // MAN-201: an outage delivers no hops, so report it now:
                    // the engine settles each track's last call rather than
                    // holding it for however long the outage lasts.
                    if self.report_stalls && matches!(outcome, AttemptOutcome::Disconnected { .. })
                    {
                        self.stalled = true;
                        return Ok(0);
                    }
                }
            }
        }
    }

    fn take_stalled(&mut self) -> bool {
        std::mem::take(&mut self.stalled)
    }

    fn take_discontinuity(&mut self) -> Option<u64> {
        self.discontinuity.take()
    }

    fn take_missing_samples(&mut self) -> Option<u64> {
        self.missing.take()
    }

    fn take_unknown_gap(&mut self) -> bool {
        std::mem::take(&mut self.unknown_gap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manta_server::backoff::STABLE_UPTIME;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::sync::atomic::AtomicUsize;

    struct ScriptedSource {
        fs: f64,
        center_freq_hz: f64,
        device_rate: Option<f64>,
        script: VecDeque<anyhow::Result<Vec<Complex32>>>,
    }

    impl ScriptedSource {
        fn new(fs: f64, center_freq_hz: f64, script: Vec<anyhow::Result<Vec<Complex32>>>) -> Self {
            ScriptedSource {
                fs,
                center_freq_hz,
                device_rate: None,
                script: script.into(),
            }
        }

        fn with_device_rate(mut self, rate: f64) -> Self {
            self.device_rate = Some(rate);
            self
        }
    }

    impl IqSource for ScriptedSource {
        fn sample_rate(&self) -> f64 {
            self.fs
        }
        fn device_sample_rate_hz(&self) -> Option<f64> {
            self.device_rate
        }
        fn center_freq_hz(&self) -> f64 {
            self.center_freq_hz
        }
        fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
            match self.script.pop_front() {
                Some(Ok(samples)) => {
                    let n = samples.len().min(buf.len());
                    buf[..n].copy_from_slice(&samples[..n]);
                    Ok(n)
                }
                Some(Err(e)) => Err(e),
                None => Ok(0),
            }
        }
    }

    fn ok_chunk(n: usize) -> anyhow::Result<Vec<Complex32>> {
        Ok(vec![Complex32::new(0.1, 0.0); n])
    }

    fn err_chunk(msg: &'static str) -> anyhow::Result<Vec<Complex32>> {
        Err(anyhow::anyhow!(msg))
    }

    fn scripted(
        fs: f64,
        center: f64,
        script: Vec<anyhow::Result<Vec<Complex32>>>,
    ) -> ScriptedSource {
        ScriptedSource::new(fs, center, script)
    }

    /// `Arc`/`Mutex`, not `Rc`/`Cell`: a clone travels inside `SlowSource`
    /// through an opener, which runs on the reopen thread (MAN-252).
    #[derive(Clone)]
    struct FakeEnv {
        clock: Arc<Mutex<Instant>>,
        sleeps: Arc<Mutex<Vec<Duration>>>,
    }

    impl FakeEnv {
        fn new() -> Self {
            FakeEnv {
                clock: Arc::new(Mutex::new(Instant::now())),
                sleeps: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn clock_now(&self) -> Instant {
            *self.clock.lock().unwrap()
        }

        fn advance(&self, d: Duration) {
            *self.clock.lock().unwrap() += d;
        }

        fn sleeps_secs(&self) -> Vec<u64> {
            self.sleeps
                .lock()
                .unwrap()
                .iter()
                .map(|d| d.as_secs())
                .collect()
        }
    }

    impl ReconnectEnv for FakeEnv {
        fn now(&mut self) -> Instant {
            self.clock_now()
        }

        fn clock(&self) -> Box<dyn Fn() -> Instant + Send> {
            let clock = Arc::clone(&self.clock);
            Box::new(move || *clock.lock().unwrap())
        }

        fn sleep(&mut self, d: Duration, stop: &AtomicBool) -> bool {
            self.sleeps.lock().unwrap().push(d);
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            self.advance(d);
            !stop.load(Ordering::Relaxed)
        }
    }

    const FS: f64 = 96_000.0;
    const CENTER: f64 = 14_000_000.0;

    fn no_stop() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    fn health_recorder() -> (HealthSink, Rc<RefCell<Vec<bool>>>) {
        let log = Rc::new(RefCell::new(Vec::new()));
        let log_for_sink = log.clone();
        let sink: HealthSink = Box::new(move |h| log_for_sink.borrow_mut().push(h));
        (sink, log)
    }

    /// MAN-533: a `Send` loss recorder, as the daemon's sinks are.
    fn loss_recorder() -> (LossSink, Arc<Mutex<Vec<SourceLossReason>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let log_for_sink = log.clone();
        let sink: LossSink = Box::new(move |r| log_for_sink.lock().unwrap().push(r));
        (sink, log)
    }

    fn useless_chunk() -> anyhow::Result<Vec<Complex32>> {
        Err(manta_input::NoUsableSamples::new("x").into())
    }

    fn opener_from(
        mut sources: VecDeque<anyhow::Result<ScriptedSource>>,
    ) -> (Opener, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_opener = calls.clone();
        let opener: Opener = Box::new(move || {
            calls_for_opener.fetch_add(1, Ordering::Relaxed);
            match sources.pop_front() {
                Some(Ok(src)) => Ok(Box::new(src) as SendSource),
                Some(Err(e)) => Err(e),
                None => panic!("opener called more times than the test scripted"),
            }
        });
        (opener, calls)
    }

    fn buf(n: usize) -> Vec<Complex32> {
        vec![Complex32::new(0.0, 0.0); n]
    }

    /// MAN-533 scenario 1 at the wrapper: a typed no-usable-samples error
    /// is recorded with its reason and the source reopens on the
    /// `Disconnected` rung.
    #[test]
    fn a_no_usable_samples_error_reports_its_reason_and_reopens() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), useless_chunk()]);
        let (opener, calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8)],
        ))]));
        let (health, health_log) = health_recorder();
        let (loss, loss_log) = loss_recorder();
        let env = FakeEnv::new();
        let env_handle = env.clone();
        let mut src = ReconnectingSource::with_env(
            "kiwi",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        )
        .with_loss_sink(loss);

        let mut b = buf(8);
        assert_eq!(src.read(&mut b).unwrap(), 8);
        assert_eq!(src.read(&mut b).unwrap(), 8, "reopened and resumed");
        assert_eq!(
            *loss_log.lock().unwrap(),
            [SourceLossReason::NoUsableSamples]
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(health_log.borrow().clone(), vec![true, false, true]);
        assert_eq!(env_handle.sleeps_secs(), vec![1], "Disconnected rung");
    }

    /// MAN-533 D9: a source that never delivers reports every loss while
    /// it stays unhealthy, and climbs the `NeverConnected` ladder.
    #[test]
    fn a_never_productive_source_reports_each_loss_and_climbs_the_ladder() {
        let first = scripted(FS, CENTER, vec![useless_chunk()]);
        let (opener, calls) = opener_from(VecDeque::from(vec![
            Ok(scripted(FS, CENTER, vec![useless_chunk()])),
            Ok(scripted(FS, CENTER, vec![ok_chunk(8)])),
        ]));
        let (health, health_log) = health_recorder();
        let (loss, loss_log) = loss_recorder();
        let env = FakeEnv::new();
        let env_handle = env.clone();
        let mut src = ReconnectingSource::with_env(
            "kiwi",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        )
        .with_loss_sink(loss);

        assert_eq!(src.read(&mut buf(8)).unwrap(), 8);
        assert_eq!(
            *loss_log.lock().unwrap(),
            [
                SourceLossReason::NoUsableSamples,
                SourceLossReason::NoUsableSamples
            ]
        );
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(env_handle.sleeps_secs(), vec![2, 4]);
        assert_eq!(
            health_log.borrow().iter().filter(|h| !**h).count(),
            1,
            "one unhealthy edge for the whole outage"
        );
    }

    #[test]
    fn any_other_read_error_reports_read_failed() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("boom")]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8)],
        ))]));
        let (health, _health_log) = health_recorder();
        let (loss, loss_log) = loss_recorder();
        let mut src = ReconnectingSource::with_env(
            "kiwi",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        )
        .with_loss_sink(loss);

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        src.read(&mut b).unwrap();
        assert_eq!(*loss_log.lock().unwrap(), [SourceLossReason::ReadFailed]);
    }

    #[test]
    fn a_no_usable_samples_error_under_context_is_still_recognised() {
        let wrapped: anyhow::Result<Vec<Complex32>> =
            Err(anyhow::Error::from(manta_input::NoUsableSamples::new("x")).context("decimator"));
        let first = scripted(FS, CENTER, vec![ok_chunk(8), wrapped]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8)],
        ))]));
        let (health, _health_log) = health_recorder();
        let (loss, loss_log) = loss_recorder();
        let mut src = ReconnectingSource::with_env(
            "kiwi",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        )
        .with_loss_sink(loss);

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        src.read(&mut b).unwrap();
        assert_eq!(
            *loss_log.lock().unwrap(),
            [SourceLossReason::NoUsableSamples]
        );
    }

    /// MAN-533 D9: the loss is recorded before the unhealthy edge, so
    /// `/status` never shows a down source without its reason.
    #[test]
    fn the_loss_is_reported_before_the_unhealthy_edge() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), useless_chunk()]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8)],
        ))]));
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let health_events = events.clone();
        let health: HealthSink =
            Box::new(move |h| health_events.lock().unwrap().push(format!("health({h})")));
        let loss_events = events.clone();
        let loss: LossSink = Box::new(move |r| {
            loss_events
                .lock()
                .unwrap()
                .push(format!("loss({})", r.label()))
        });
        let mut src = ReconnectingSource::with_env(
            "kiwi",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        )
        .with_loss_sink(loss);

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        src.read(&mut b).unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            [
                "health(true)",
                "loss(no usable samples)",
                "health(false)",
                "health(true)"
            ]
        );
    }

    /// MAN-533 D9: a failed reopen attempt is not a lost connection.
    #[test]
    fn a_failed_reopen_attempt_is_not_a_loss() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, calls) = opener_from(VecDeque::from(vec![
            Err(anyhow::anyhow!("refused")),
            Err(anyhow::anyhow!("refused")),
            Ok(scripted(FS, CENTER, vec![ok_chunk(8)])),
        ]));
        let (health, _health_log) = health_recorder();
        let (loss, loss_log) = loss_recorder();
        let mut src = ReconnectingSource::with_env(
            "kiwi",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        )
        .with_loss_sink(loss);

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        assert_eq!(src.read(&mut b).unwrap(), 8);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert_eq!(*loss_log.lock().unwrap(), [SourceLossReason::ReadFailed]);
    }

    #[test]
    fn totals_include_exact_queue_losses() {
        let total = add_health(
            InputHealth {
                queue_dropped_samples: 1200,
                dropped_packets: 3,
                ..Default::default()
            },
            InputHealth {
                queue_dropped_samples: 17,
                dropped_packets: 2,
                ..Default::default()
            },
        );
        assert_eq!(total.queue_dropped_samples, 1217);
        assert_eq!(total.dropped_packets, 5);
    }

    #[test]
    fn inner_discontinuities_survive_reconnect_wrapper_and_eof() {
        struct Gaps {
            reads: usize,
            pending: Option<u64>,
        }
        impl IqSource for Gaps {
            fn sample_rate(&self) -> f64 {
                48000.0
            }
            fn center_freq_hz(&self) -> f64 {
                7e6
            }
            fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
                self.reads += 1;
                self.pending = Some(if self.reads == 1 { 17 } else { 5 });
                if self.reads == 1 {
                    buf[0] = Complex32::new(0.5, 0.0);
                    Ok(1)
                } else {
                    Ok(0)
                }
            }
            fn take_discontinuity(&mut self) -> Option<u64> {
                self.pending.take()
            }
        }
        let mut source = ReconnectingSource::new(
            "queue",
            Box::new(Gaps {
                reads: 0,
                pending: None,
            }),
            Box::new(|| panic!("no transport failure")),
            Arc::new(AtomicBool::new(false)),
            false,
            Box::new(|_| {}),
        );
        assert_eq!(source.read(&mut []).unwrap(), 0);
        assert_eq!(source.take_discontinuity(), None);
        assert_eq!(source.read(&mut buf(4)).unwrap(), 1);
        assert_eq!(source.take_discontinuity(), Some(17));
        assert_eq!(source.take_discontinuity(), None);
        assert_eq!(source.read(&mut buf(4)).unwrap(), 0);
        assert_eq!(source.take_discontinuity(), Some(5));
    }

    /// MAN-305: a `ScriptedSource` that, on its read number `i` (0-based),
    /// leaves pending the outage or spliced loss `gaps`/`missing` hold for
    /// `i`, as a numbered-packet source that detected a loss does.
    struct GapScriptedSource {
        inner: ScriptedSource,
        reads: usize,
        gaps: Vec<(usize, u64)>,
        missing: Vec<(usize, u64)>,
        unknown: Vec<usize>,
        pending_gap: Option<u64>,
        pending_missing: Option<u64>,
        pending_unknown: bool,
    }

    impl GapScriptedSource {
        fn new(script: Vec<anyhow::Result<Vec<Complex32>>>) -> Self {
            GapScriptedSource {
                inner: scripted(FS, CENTER, script),
                reads: 0,
                gaps: Vec::new(),
                missing: Vec::new(),
                unknown: Vec::new(),
                pending_gap: None,
                pending_missing: None,
                pending_unknown: false,
            }
        }
    }

    impl IqSource for GapScriptedSource {
        fn sample_rate(&self) -> f64 {
            self.inner.sample_rate()
        }
        fn center_freq_hz(&self) -> f64 {
            self.inner.center_freq_hz()
        }
        fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
            let i = self.reads;
            self.reads += 1;
            for &(_, k) in self.gaps.iter().filter(|(at, _)| *at == i) {
                *self.pending_gap.get_or_insert(0) += k;
            }
            for &(_, k) in self.missing.iter().filter(|(at, _)| *at == i) {
                *self.pending_missing.get_or_insert(0) += k;
            }
            self.pending_unknown |= self.unknown.contains(&i);
            self.inner.read(buf)
        }
        fn take_discontinuity(&mut self) -> Option<u64> {
            self.pending_gap.take()
        }
        fn take_missing_samples(&mut self) -> Option<u64> {
            self.pending_missing.take()
        }
        fn take_unknown_gap(&mut self) -> bool {
            std::mem::take(&mut self.pending_unknown)
        }
    }

    /// MAN-202: an unknown gap the inner source reports reaches `listen()`
    /// on the read it precedes, once, beside the counted hooks.
    #[test]
    fn inner_unknown_gap_is_forwarded() {
        let mut first = GapScriptedSource::new(vec![ok_chunk(8), ok_chunk(8), ok_chunk(8)]);
        first.unknown.push(1);
        first.missing.push((1, 40));
        let mut src = wrapping(first);
        let mut b = buf(8);
        let mut reports = Vec::new();
        for _ in 0..3 {
            assert_eq!(src.read(&mut b).unwrap(), 8);
            reports.push((
                src.take_missing_samples(),
                src.take_discontinuity(),
                src.take_unknown_gap(),
            ));
        }
        assert_eq!(
            reports,
            vec![
                (None, None, false),
                (Some(40), None, true),
                (None, None, false)
            ]
        );
    }

    /// MAN-202: an unknown gap left pending by an inner source that then
    /// failed is dropped with it; the reopen's discontinuity covers it.
    #[test]
    fn a_reopen_drops_the_lost_inners_unknown_gap() {
        let mut first = GapScriptedSource::new(vec![ok_chunk(8), err_chunk("lost")]);
        first.unknown.push(1);
        let mut reopened = Some(scripted(FS, CENTER, vec![ok_chunk(8)]));
        let opener: Opener =
            Box::new(move || Ok(Box::new(reopened.take().expect("opened once")) as SendSource));
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );
        let mut b = buf(8);
        assert_eq!(src.read(&mut b).unwrap(), 8);
        assert!(!src.take_unknown_gap());
        assert_eq!(src.read(&mut b).unwrap(), 8); // errors, reopens, resumes
        assert!(src.take_discontinuity().is_some());
        assert!(!src.take_unknown_gap(), "covered by the outage");
    }

    /// A `ReconnectingSource` over `first`, with no reopen scripted.
    fn wrapping(first: GapScriptedSource) -> ReconnectingSource<FakeEnv> {
        let (opener, _calls) = opener_from(VecDeque::new());
        let (health, _log) = health_recorder();
        ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        )
    }

    /// MAN-305: an outage the inner source reports itself reaches
    /// `listen()`, once, with the read that returns the post-gap samples.
    /// Until MAN-305 the wrapper returned only its own outage and dropped
    /// this one.
    #[test]
    fn inner_discontinuity_is_forwarded() {
        let mut first = GapScriptedSource::new(vec![ok_chunk(8), ok_chunk(8)]);
        first.gaps.push((1, 11_900));
        let mut src = wrapping(first);
        let mut b = buf(8);
        assert_eq!(src.read(&mut b).unwrap(), 8);
        assert_eq!(src.take_discontinuity(), None);
        assert_eq!(src.read(&mut b).unwrap(), 8);
        assert_eq!(src.take_discontinuity(), Some(11_900));
        assert_eq!(src.take_discontinuity(), None, "reported only once");
        assert_eq!(
            src.take_missing_samples(),
            None,
            "an outage is not a splice"
        );
    }

    /// MAN-305: an inner outage reported on a reopened source's first read
    /// adds to the reconnect's own outage instead of replacing it or being
    /// dropped.
    #[test]
    fn inner_discontinuity_adds_to_a_pending_outage() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let mut reopened = GapScriptedSource::new(vec![ok_chunk(8)]);
        reopened.gaps.push((0, 11_900));
        let mut reopened = Some(reopened);
        let opener: Opener =
            Box::new(move || Ok(Box::new(reopened.take().expect("opened once")) as SendSource));
        let (health, _log) = health_recorder();
        let env = FakeEnv::new();
        let env_handle = env.clone();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap(); // t0: last_ok set here
        let t0 = env_handle.clock_now();
        src.read(&mut b).unwrap(); // errors, sleeps 1s, reopens, resumes
        let outage = ((env_handle.clock_now() - t0).as_secs_f64() * FS).round() as u64;
        assert!(
            outage > 0,
            "test setup: the reconnect must measure an outage"
        );

        assert_eq!(src.take_discontinuity(), Some(outage + 11_900));
        assert_eq!(src.take_discontinuity(), None, "reported only once");
    }

    /// MAN-305: a loss the inner source spliced over is passed through as
    /// a spliced loss, once, and never turned into an outage.
    #[test]
    fn inner_missing_samples_are_forwarded() {
        let mut first = GapScriptedSource::new(vec![ok_chunk(8), ok_chunk(8), ok_chunk(8)]);
        first.missing.push((1, 11_900));
        let mut src = wrapping(first);
        let mut b = buf(8);
        let mut reports = Vec::new();
        for _ in 0..3 {
            assert_eq!(src.read(&mut b).unwrap(), 8);
            reports.push((src.take_missing_samples(), src.take_discontinuity()));
        }
        assert_eq!(
            reports,
            vec![(None, None), (Some(11_900), None), (None, None)]
        );
    }

    /// MAN-312: the wrapper reports the wrapped source's passband, not the
    /// trait's full-Nyquist default.
    #[test]
    fn reports_the_first_sources_rf_passband() {
        struct Narrow(ScriptedSource);
        impl IqSource for Narrow {
            fn sample_rate(&self) -> f64 {
                self.0.sample_rate()
            }
            fn center_freq_hz(&self) -> f64 {
                self.0.center_freq_hz()
            }
            fn rf_passband_hz(&self) -> (f64, f64) {
                (-5000.0, 5000.0)
            }
            fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
                self.0.read(buf)
            }
        }
        let first = Narrow(scripted(FS, CENTER, vec![ok_chunk(8)]));
        let (opener, _calls) = opener_from(VecDeque::new());
        let (health, _log) = health_recorder();
        let src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );
        assert_eq!(src.rf_passband_hz(), (-5000.0, 5000.0));
    }

    /// MAN-648: a swapped source keeps its mirrored passband and its
    /// already-swapped mark through the wrapper, so single-input `run`
    /// advertises the corrected coverage and its recording is marked.
    #[test]
    fn reports_a_swapped_first_sources_band_and_mark() {
        struct OneSided(ScriptedSource);
        impl IqSource for OneSided {
            fn sample_rate(&self) -> f64 {
                self.0.sample_rate()
            }
            fn center_freq_hz(&self) -> f64 {
                self.0.center_freq_hz()
            }
            fn rf_passband_hz(&self) -> (f64, f64) {
                (300.0, 3000.0)
            }
            fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
                self.0.read(buf)
            }
        }
        let first = crate::source_spec::apply_iq_swap(
            Box::new(OneSided(scripted(FS, CENTER, vec![ok_chunk(8)]))),
            true,
        )
        .unwrap();
        let (opener, _calls) = opener_from(VecDeque::new());
        let (health, _log) = health_recorder();
        let src = ReconnectingSource::with_env(
            "test",
            first,
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );
        assert_eq!(src.rf_passband_hz(), (-3000.0, -300.0));
        assert!(src.iq_swapped());
    }

    #[test]
    fn read_error_reopens_and_resumes_returning_samples() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8)],
        ))]));
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        assert_eq!(src.read(&mut b).unwrap(), 8, "first chunk comes through");
        let n = src.read(&mut b).unwrap();
        assert_eq!(n, 8, "the error is retried transparently, not surfaced");
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "the opener must be called exactly once"
        );
    }

    #[test]
    fn first_wait_after_a_productive_connection_drops_is_initial_backoff() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8)],
        ))]));
        let (health, _log) = health_recorder();
        let env = FakeEnv::new();
        let env_handle = env.clone();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap(); // productive
        src.read(&mut b).unwrap(); // errors, reopens, resumes
        assert_eq!(env_handle.sleeps_secs(), vec![1]);
    }

    #[test]
    fn a_capped_source_retries_every_5_s_once_the_ladder_reaches_the_cap() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let mut script: VecDeque<anyhow::Result<ScriptedSource>> =
            (0..6).map(|_| Err(anyhow::anyhow!("refused"))).collect();
        script.push_back(Ok(scripted(FS, CENTER, vec![ok_chunk(8)])));
        let (opener, _) = opener_from(script);
        let (health, _) = health_recorder();
        let env = FakeEnv::new();
        let handle = env.clone();
        let mut src = ReconnectingSource::with_env(
            "sdrconnect",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        )
        .with_max_backoff(Duration::from_secs(5));
        let mut b = buf(8);
        src.read(&mut b).unwrap();
        assert_eq!(src.read(&mut b).unwrap(), 8);
        assert_eq!(handle.sleeps_secs(), vec![1, 2, 4, 5, 5, 5, 5]);
    }

    /// MAN-686: a failed attempt that spent 4 s opening (a slow handshake)
    /// shortens the next wait by those 4 s, so paced attempts start at
    /// most the cap apart.
    #[test]
    fn a_capped_source_counts_a_slow_attempt_against_its_next_wait() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let env = FakeEnv::new();
        let handle = env.clone();
        let clock = env.clone();
        let mut script: VecDeque<anyhow::Result<ScriptedSource>> = (0..4)
            .map(|_| Err(anyhow::anyhow!("slow refusal")))
            .collect();
        script.push_back(Ok(scripted(FS, CENTER, vec![ok_chunk(8)])));
        let opener: Opener = Box::new(move || {
            clock.advance(Duration::from_secs(4));
            match script.pop_front().expect("scripted") {
                Ok(src) => Ok(Box::new(src) as SendSource),
                Err(e) => Err(e),
            }
        });
        let (health, _) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "sdrconnect",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        )
        .with_max_backoff(Duration::from_secs(5));
        let mut b = buf(8);
        src.read(&mut b).unwrap();
        assert_eq!(src.read(&mut b).unwrap(), 8);
        // Waits 2, 4, 5 and 5 s, each less the failed attempt's 4 s.
        assert_eq!(handle.sleeps_secs(), vec![1, 0, 0, 1, 1]);
    }

    /// MAN-686: a reopen that connects after 4 s but fails its first read
    /// is one slow failed attempt too; its time counts against the next
    /// wait.
    #[test]
    fn a_capped_source_counts_a_reopen_that_fails_before_its_first_sample() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let env = FakeEnv::new();
        let handle = env.clone();
        let clock = env.clone();
        let mut script: VecDeque<ScriptedSource> = VecDeque::from(vec![
            scripted(FS, CENTER, vec![err_chunk("closed before IQ")]),
            scripted(FS, CENTER, vec![ok_chunk(8)]),
        ]);
        let opener: Opener = Box::new(move || {
            clock.advance(Duration::from_secs(4));
            Ok(Box::new(script.pop_front().expect("scripted")) as SendSource)
        });
        let (health, _) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "sdrconnect",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        )
        .with_max_backoff(Duration::from_secs(5));
        let mut b = buf(8);
        src.read(&mut b).unwrap();
        assert_eq!(src.read(&mut b).unwrap(), 8);
        // The 2 s wait after the failed first read, less its 4 s attempt.
        assert_eq!(handle.sleeps_secs(), vec![1, 0]);
    }

    /// MAN-686 (D6): an SDRconnect server that moved from 125,000 to
    /// 120,000 S/s still resamples to 96,000 S/s; the reopen check sees
    /// the device rate and ends the run.
    #[test]
    fn reopened_source_with_a_different_device_rate_is_a_fatal_error() {
        let first =
            scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]).with_device_rate(125_000.0);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8)],
        )
        .with_device_rate(120_000.0))]));
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "sdrconnect",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );
        let mut b = buf(8);
        src.read(&mut b).unwrap();
        let err = src.read(&mut b).unwrap_err();
        assert!(
            err.to_string()
                .contains("device sample rate (120000 Hz, expected 125000 Hz)"),
            "got: {err}"
        );
    }

    #[test]
    fn a_capped_source_reports_the_outage_as_a_discontinuity() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, _) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8)],
        ))]));
        let (health, _) = health_recorder();
        let env = FakeEnv::new();
        let handle = env.clone();
        let mut src = ReconnectingSource::with_env(
            "sdrconnect",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        )
        .with_max_backoff(Duration::from_secs(5));
        let mut b = buf(8);
        src.read(&mut b).unwrap();
        handle.advance(Duration::from_secs(3));
        src.read(&mut b).unwrap();
        assert_eq!(src.take_discontinuity(), Some(4 * FS as u64));
    }

    #[test]
    fn failed_reopens_back_off_2_4_8_16_32_60_60_then_reset_after_recovery() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let mut script: VecDeque<anyhow::Result<ScriptedSource>> =
            (0..7).map(|_| Err(anyhow::anyhow!("refused"))).collect();
        script.push_back(Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8), err_chunk("lost again")],
        )));
        script.push_back(Ok(scripted(FS, CENTER, vec![ok_chunk(8)])));
        let (opener, calls) = opener_from(script);
        let (health, _log) = health_recorder();
        let env = FakeEnv::new();
        let env_handle = env.clone();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap(); // productive
        let n = src.read(&mut b).unwrap(); // errors; 7 failed reopens; 8th succeeds
        assert_eq!(n, 8);
        assert_eq!(calls.load(Ordering::Relaxed), 8);
        assert_eq!(env_handle.sleeps_secs(), vec![1, 2, 4, 8, 16, 32, 60, 60]);

        // The recovered source held for `STABLE_UPTIME`, then drops -- the
        // ladder must have reset (MAN-770: a shorter hold would climb).
        env_handle.advance(STABLE_UPTIME);
        let n2 = src.read(&mut b).unwrap();
        assert_eq!(n2, 8);
        assert_eq!(
            env_handle.sleeps_secs().last().copied(),
            Some(1),
            "the ladder must reset to the initial backoff after a productive connection"
        );
    }

    /// MAN-770: `count` sources (the first plus `count - 1` reopened) that
    /// each deliver one chunk and then error, then a source that keeps
    /// delivering. Returns the waits slept, in seconds.
    fn waits_for_sources_that_deliver_and_drop(
        count: usize,
        max_backoff: Option<Duration>,
        hold_before_drop: impl Fn(usize) -> Duration,
    ) -> Vec<u64> {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("hung up")]);
        let mut script: VecDeque<anyhow::Result<ScriptedSource>> = (1..count)
            .map(|_| {
                Ok(scripted(
                    FS,
                    CENTER,
                    vec![ok_chunk(8), err_chunk("hung up")],
                ))
            })
            .collect();
        script.push_back(Ok(scripted(FS, CENTER, vec![ok_chunk(8)])));
        let (opener, calls) = opener_from(script);
        let (health, _log) = health_recorder();
        let env = FakeEnv::new();
        let env_handle = env.clone();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        );
        if let Some(cap) = max_backoff {
            src = src.with_max_backoff(cap);
        }

        let mut b = buf(8);
        for connection in 0..=count {
            // Each read returns the next connection's first chunk (the
            // first read, the original source's).
            assert_eq!(src.read(&mut b).unwrap(), 8, "connection {connection}");
            if connection < count {
                env_handle.advance(hold_before_drop(connection));
            }
        }
        assert_eq!(calls.load(Ordering::Relaxed), count);
        env_handle.sleeps_secs()
    }

    /// MAN-770: a receiver that sends a little and hangs up, again and
    /// again, climbs the ladder like one that refuses the connection --
    /// before, every first sample reset it and the loop retried once a
    /// second forever.
    #[test]
    fn a_source_that_delivers_and_drops_within_a_minute_climbs_the_ladder() {
        let waits = waits_for_sources_that_deliver_and_drop(10, None, |_| Duration::ZERO);
        assert_eq!(waits, vec![1, 2, 4, 8, 16, 32, 60, 60, 60, 60]);
    }

    /// MAN-770: an input capped at 5 s (SDRconnect, TCI) climbs to its cap.
    #[test]
    fn a_capped_source_that_keeps_dropping_climbs_to_its_cap() {
        let waits =
            waits_for_sources_that_deliver_and_drop(5, Some(Duration::from_secs(5)), |_| {
                Duration::from_secs(2)
            });
        assert_eq!(waits, vec![1, 2, 4, 5, 5]);
    }

    /// MAN-770: a connection that held for `STABLE_UPTIME` and then drops
    /// retries after 1 s, and the ladder starts again from the bottom.
    #[test]
    fn a_source_that_held_a_minute_restarts_the_ladder() {
        let waits = waits_for_sources_that_deliver_and_drop(4, None, |connection| {
            if connection == 2 {
                STABLE_UPTIME
            } else {
                Duration::from_secs(5)
            }
        });
        assert_eq!(waits, vec![1, 2, 1, 2]);
    }

    #[test]
    fn a_reopened_source_that_errors_before_any_data_counts_as_never_connected() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![
            Ok(scripted(FS, CENTER, vec![err_chunk("dead on arrival")])),
            Ok(scripted(FS, CENTER, vec![ok_chunk(8)])),
        ]));
        let (health, _log) = health_recorder();
        let env = FakeEnv::new();
        let env_handle = env.clone();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap(); // productive
                                   // Errors -> reopens -> that source errors before any data (counts
                                   // as NeverConnected, so the ladder keeps doubling rather than
                                   // resetting) -> reopens again -> real data.
        let n = src.read(&mut b).unwrap();
        assert_eq!(n, 8);
        assert_eq!(env_handle.sleeps_secs(), vec![1, 2]);
    }

    /// MAN-201: losing a delivering stream is reported at once, not an end
    /// of stream, so the engine settles its tracks before the outage runs.
    #[test]
    fn losing_a_delivering_stream_reports_a_stall_once_then_reconnects() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8)],
        ))]));
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );
        src.report_stalls = true;
        let mut b = buf(8);
        assert_eq!(src.read(&mut b).unwrap(), 8);
        assert!(!src.take_stalled());
        assert_eq!(src.read(&mut b).unwrap(), 0);
        assert!(src.take_stalled());
        assert!(!src.take_stalled());
        assert_eq!(src.read(&mut b).unwrap(), 8);
    }

    /// A source that delivers, reports one soft stall of its own
    /// (MAN-489's source-level report), then keeps waiting on the same
    /// stream: the wrapper forwards the flagged zero without opening a
    /// replacement or waiting out any backoff, and the same inner source
    /// delivers the resume.
    struct StallingSource {
        phase: u32,
        stalled: bool,
    }

    impl IqSource for StallingSource {
        fn sample_rate(&self) -> f64 {
            FS
        }
        fn center_freq_hz(&self) -> f64 {
            CENTER
        }
        fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
            self.phase += 1;
            match self.phase {
                1 => {
                    buf[..8].fill(Complex32::new(0.25, 0.0));
                    Ok(8)
                }
                2 => {
                    self.stalled = true;
                    Ok(0)
                }
                3 => {
                    buf[..4].fill(Complex32::new(0.5, 0.0));
                    Ok(4)
                }
                _ => Ok(0),
            }
        }
        fn take_stalled(&mut self) -> bool {
            std::mem::take(&mut self.stalled)
        }
    }

    #[test]
    fn a_source_soft_stall_is_forwarded_without_opening_a_replacement() {
        let first = StallingSource {
            phase: 0,
            stalled: false,
        };
        // No replacements scripted: the opener panics if the wrapper
        // tries to reconnect on a soft stall (opener_from's contract).
        let (opener, calls) = opener_from(VecDeque::new());
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );
        src.report_stalls = true;
        let mut b = buf(8);
        assert_eq!(src.read(&mut b).unwrap(), 8);
        assert!(!src.take_stalled());
        // The inner soft stall rides the inner `Ok(0)` out unchanged: one
        // report, no reopen, no sleep.
        assert_eq!(src.read(&mut b).unwrap(), 0);
        assert!(src.take_stalled());
        assert!(!src.take_stalled());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        // The same stream resumes.
        assert_eq!(src.read(&mut b).unwrap(), 4);
        assert_eq!(b[0].re, 0.5);
        assert!(!src.take_stalled());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn health_reports_false_on_loss_and_true_on_first_samples_only_on_change() {
        let first = scripted(
            FS,
            CENTER,
            vec![ok_chunk(8), ok_chunk(8), err_chunk("lost")],
        );
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8), ok_chunk(8)],
        ))]));
        let (health, log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        assert_eq!(
            log.borrow().clone(),
            vec![true],
            "initial_healthy reported once at construction"
        );
        src.read(&mut b).unwrap();
        src.read(&mut b).unwrap();
        assert_eq!(
            log.borrow().clone(),
            vec![true],
            "multiple successful reads must not add duplicate entries"
        );
        src.read(&mut b).unwrap(); // errors, reopens, resumes
        assert_eq!(log.borrow().clone(), vec![true, false, true]);
        src.read(&mut b).unwrap(); // another successful read
        assert_eq!(
            log.borrow().clone(),
            vec![true, false, true],
            "no duplicate true entry"
        );
    }

    #[test]
    fn multiple_failed_reopen_attempts_during_one_outage_add_no_duplicate_false() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let mut script: VecDeque<anyhow::Result<ScriptedSource>> =
            (0..3).map(|_| Err(anyhow::anyhow!("refused"))).collect();
        script.push_back(Ok(scripted(FS, CENTER, vec![ok_chunk(8)])));
        let (opener, _calls) = opener_from(script);
        let (health, log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        src.read(&mut b).unwrap();
        assert_eq!(log.borrow().clone(), vec![true, false, true]);
    }

    #[test]
    fn initial_unconfirmed_source_reports_true_on_its_first_samples() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8)]);
        let (opener, calls) = opener_from(VecDeque::new());
        let (health, log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            false,
            health,
            FakeEnv::new(),
        );

        assert_eq!(log.borrow().clone(), vec![false]);
        let mut b = buf(8);
        src.read(&mut b).unwrap();
        assert_eq!(log.borrow().clone(), vec![false, true]);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "no reconnect was involved"
        );
    }

    #[test]
    fn discontinuity_reports_outage_in_samples_once() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8)],
        ))]));
        let (health, _log) = health_recorder();
        let env = FakeEnv::new();
        let env_handle = env.clone();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap(); // t0: last_ok set here
        assert_eq!(
            src.take_discontinuity(),
            None,
            "no reconnect has happened yet"
        );

        env_handle.advance(Duration::from_secs(10)); // simulated stall before the error surfaces
        let t0 = env_handle.clock_now() - Duration::from_secs(10);
        src.read(&mut b).unwrap(); // errors, sleeps 1s (env advances), reopens, resumes
        let t_now = env_handle.clock_now();
        let expected = ((t_now - t0).as_secs_f64() * FS).round() as u64;

        assert_eq!(src.take_discontinuity(), Some(expected));
        assert_eq!(src.take_discontinuity(), None, "reported only once");
    }

    /// A source whose every `read` takes `takes` of virtual time before it
    /// returns, like a reopened Kiwi filling its resampler before its first
    /// output.
    struct SlowSource {
        inner: ScriptedSource,
        env: FakeEnv,
        takes: Duration,
    }

    impl IqSource for SlowSource {
        fn sample_rate(&self) -> f64 {
            self.inner.sample_rate()
        }
        fn center_freq_hz(&self) -> f64 {
            self.inner.center_freq_hz()
        }
        fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
            self.env.advance(self.takes);
            self.inner.read(buf)
        }
    }

    #[test]
    fn discontinuity_excludes_time_the_first_read_spends_capturing_samples() {
        // PR #207 review: the engine counts the samples a reopened source
        // returns as it processes them, so the time its first read spent
        // capturing them must not be counted again in the gap.
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let env = FakeEnv::new();
        let env_handle = env.clone();
        let mut reopened = Some(SlowSource {
            inner: scripted(FS, CENTER, vec![ok_chunk(8)]),
            env: env.clone(),
            takes: Duration::from_millis(1500),
        });
        let opener: Opener = Box::new(move || {
            Ok(Box::new(reopened.take().expect("reopened only once")) as SendSource)
        });
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        let t0 = env_handle.clock_now();
        src.read(&mut b).unwrap(); // errors, sleeps 1s, reopens, first read takes 1.5s
        assert_eq!(
            env_handle.clock_now() - t0,
            INITIAL_BACKOFF + Duration::from_millis(1500),
            "the reopened source's first read must have taken its 1.5s"
        );

        assert_eq!(
            src.take_discontinuity(),
            Some((INITIAL_BACKOFF.as_secs_f64() * FS).round() as u64),
            "the gap ends where the first read began, not where it returned"
        );
    }

    /// A reopened source reporting how far into its open call acquisition
    /// began (MAN-259), like a Kiwi whose handshake precedes `SET mod=iq`.
    struct AcquiringSource {
        inner: ScriptedSource,
        acquisition_start_offset: Duration,
    }

    impl IqSource for AcquiringSource {
        fn sample_rate(&self) -> f64 {
            self.inner.sample_rate()
        }
        fn center_freq_hz(&self) -> f64 {
            self.inner.center_freq_hz()
        }
        fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
            self.inner.read(buf)
        }
        fn acquisition_start_offset(&self) -> Duration {
            self.acquisition_start_offset
        }
    }

    /// The gap reported after one reconnect whose open call takes
    /// `open_takes` of virtual time and returns a source that reports
    /// `acquisition_start_offset` and streams at once.
    fn gap_after_a_slow_reopen(open_takes: Duration, acquisition_start_offset: Duration) -> u64 {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let env = FakeEnv::new();
        let env_for_opener = env.clone();
        let mut reopened = Some(AcquiringSource {
            inner: scripted(FS, CENTER, vec![ok_chunk(8)]),
            acquisition_start_offset,
        });
        let opener: Opener = Box::new(move || {
            env_for_opener.advance(open_takes);
            Ok(Box::new(reopened.take().expect("reopened only once")) as SendSource)
        });
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        src.read(&mut b).unwrap(); // errors, sleeps 1s, reopens (slowly), resumes
        src.take_discontinuity()
            .expect("a reconnect reports its gap")
    }

    fn samples(d: Duration) -> u64 {
        (d.as_secs_f64() * FS).round() as u64
    }

    #[test]
    fn discontinuity_ends_at_acquisition_start_not_opener_return() {
        // MAN-259: the device streams from the start of a 2 s open call, so
        // those 2 s come back as samples; counting them as outage too
        // would shift every later spot timestamp 2 s late.
        assert_eq!(
            gap_after_a_slow_reopen(Duration::from_secs(2), Duration::ZERO),
            samples(INITIAL_BACKOFF),
            "the gap is the backoff alone, not backoff + open time"
        );
    }

    #[test]
    fn pre_acquisition_handshake_time_still_counts_as_outage() {
        // A Kiwi-shaped open: 500 ms of handshake before streaming starts,
        // then 1.5 s of open-time work during which samples already queue.
        assert_eq!(
            gap_after_a_slow_reopen(Duration::from_secs(2), Duration::from_millis(500)),
            samples(INITIAL_BACKOFF + Duration::from_millis(500))
        );
    }

    #[test]
    fn an_offset_longer_than_the_open_call_clamps_to_the_install_instant() {
        // A driver can never push the outage's end past the moment its
        // connection was installed.
        assert_eq!(
            gap_after_a_slow_reopen(Duration::from_secs(2), Duration::from_secs(5)),
            samples(INITIAL_BACKOFF + Duration::from_secs(2))
        );
    }

    /// Models the OS delaying the reopen worker's scheduling (the review
    /// round's case): the first read of the worker's clock handle on the
    /// `reopen-*` worker thread itself advances the shared fake clock by
    /// `delay`, so the worker's entry into the opener sits `delay` after
    /// the spawn returned. A base sampled on the reading thread instead
    /// (the defect under test) never sees the advance, so the test fails
    /// against that design wherever the base is taken from.
    struct DelayedWorkerEnv {
        inner: FakeEnv,
        delay: Duration,
    }

    impl ReconnectEnv for DelayedWorkerEnv {
        fn now(&mut self) -> Instant {
            self.inner.now()
        }

        fn clock(&self) -> Box<dyn Fn() -> Instant + Send> {
            let clock = Arc::clone(&self.inner.clock);
            let delay = self.delay;
            let fired = Arc::new(AtomicBool::new(false));
            Box::new(move || {
                let on_worker = std::thread::current()
                    .name()
                    .is_some_and(|n| n.starts_with("reopen-"));
                if on_worker && !fired.swap(true, Ordering::Relaxed) {
                    *clock.lock().unwrap() += delay;
                }
                *clock.lock().unwrap()
            })
        }

        fn sleep(&mut self, d: Duration, stop: &AtomicBool) -> bool {
            self.inner.sleep(d, stop)
        }
    }

    /// The review round's case (MAN-259): the OS can delay scheduling
    /// the newly spawned reopen worker, and that delay is signal-silent
    /// outage. A base sampled on the reading thread at spawn time
    /// dropped it from the gap, stamping every later spot early by the
    /// delay; the worker timestamps its own entry into the opener.
    #[test]
    fn discontinuity_includes_the_delay_before_the_reopen_worker_enters_the_opener() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let env = DelayedWorkerEnv {
            inner: FakeEnv::new(),
            delay: Duration::from_millis(500),
        };
        let mut reopened = Some(AcquiringSource {
            inner: scripted(FS, CENTER, vec![ok_chunk(8)]),
            acquisition_start_offset: Duration::ZERO,
        });
        let opener: Opener = Box::new(move || {
            Ok(Box::new(reopened.take().expect("reopened only once")) as SendSource)
        });
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env,
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        src.read(&mut b).unwrap(); // errors, sleeps 1s, worker enters 500ms late, resumes
        assert_eq!(
            src.take_discontinuity(),
            Some(samples(INITIAL_BACKOFF + Duration::from_millis(500))),
            "the worker's scheduling delay is outage, not dropped from the gap"
        );
    }

    #[test]
    fn stop_during_backoff_returns_eof_promptly() {
        let first = scripted(FS, CENTER, vec![err_chunk("dead")]);
        let (opener, calls) = opener_from(VecDeque::new());
        let (health, _log) = health_recorder();
        let stop = no_stop();
        stop.store(true, Ordering::Relaxed);
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            stop,
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        assert_eq!(src.read(&mut b).unwrap(), 0);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "the opener must never be called once stop is set"
        );
    }

    /// MAN-258: a stop during the backoff ends the stream with the outage
    /// left pending, so `listen()` tears its tracks down as an outage
    /// rather than as an end of signal.
    #[test]
    fn stop_during_backoff_leaves_the_outage_pending() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, calls) = opener_from(VecDeque::new());
        let (health, _log) = health_recorder();
        let env = FakeEnv::new();
        let env_handle = env.clone();
        let stop = no_stop();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            stop.clone(),
            true,
            health,
            env,
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap(); // last_ok set here
        env_handle.advance(Duration::from_secs(10)); // the stall before the error surfaces
        stop.store(true, Ordering::Relaxed);
        assert_eq!(
            src.read(&mut b).unwrap(),
            0,
            "errors, then stops in the backoff"
        );
        assert_eq!(
            src.take_discontinuity(),
            Some((10.0 * FS).round() as u64),
            "the outage so far is left pending with the end of stream"
        );
        assert_eq!(src.take_discontinuity(), None, "reported only once");
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "the opener must never be called once stop is set"
        );
    }

    /// Serves `samples`, then fails the way a lost receiver does, with the
    /// operator's Ctrl-C (`stop`) landing as the reconnect backoff starts.
    struct LostThenStopped {
        samples: Vec<Complex32>,
        cursor: usize,
        fs: f64,
        center_freq_hz: f64,
        stop: Arc<AtomicBool>,
    }

    impl IqSource for LostThenStopped {
        fn sample_rate(&self) -> f64 {
            self.fs
        }
        fn center_freq_hz(&self) -> f64 {
            self.center_freq_hz
        }
        fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
            if self.cursor == self.samples.len() {
                self.stop.store(true, Ordering::Relaxed);
                anyhow::bail!("receiver lost");
            }
            let n = buf.len().min(self.samples.len() - self.cursor);
            buf[..n].copy_from_slice(&self.samples[self.cursor..self.cursor + n]);
            self.cursor += n;
            Ok(n)
        }
    }

    /// MAN-258's scenario through the real wrapper and the real engine:
    /// V1's CQ is mid-transmission 12 s in when the receiver is lost and
    /// the operator stops manta during the reconnect backoff. The open
    /// tracks close with the outage teardown (`Bookkeeping`, no forced
    /// decode of the trailing element), never as `SignalEnded`, and no
    /// spot is published after the stop.
    #[test]
    fn stop_during_an_outage_closes_tracks_as_bookkeeping_not_signal_ended() {
        use manta_decode::events::{ClosureKind, DecoderEvent};

        let spec = manta_testkit::vectors::v1();
        let rendered = manta_testkit::vectors::render(&spec).unwrap();
        let stop = no_stop();
        let first = LostThenStopped {
            samples: rendered.samples[..(spec.fs * 12.0) as usize].to_vec(),
            cursor: 0,
            fs: spec.fs,
            center_freq_hz: spec.center_freq_hz,
            stop: stop.clone(),
        };
        let (opener, calls) = opener_from(VecDeque::new());
        let (health, _log) = health_recorder();
        let env = FakeEnv::new();
        let env_handle = env.clone();
        let src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            stop.clone(),
            true,
            health,
            env,
        );

        let mut closed_after_stop: Vec<(u32, ClosureKind)> = Vec::new();
        let mut spots_after_stop: Vec<String> = Vec::new();
        manta_engine::listen_with_observers(
            Box::new(src),
            &manta_engine::PipelineConfig::default(),
            stop.clone(),
            manta_engine::ListenObservers::default(),
            |ev| {
                if let DecoderEvent::TrackClosed { track_id, closure } = ev {
                    if stop.load(Ordering::Relaxed) {
                        closed_after_stop.push((*track_id, *closure));
                    }
                }
            },
            |spot| {
                if stop.load(Ordering::Relaxed) {
                    spots_after_stop.push(spot.callsign.clone());
                }
            },
            |_n| {},
        )
        .unwrap();

        assert_eq!(
            env_handle.sleeps_secs(),
            vec![1],
            "test setup: the stop must land in the reconnect backoff"
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "no reopen is attempted after the stop"
        );
        assert!(
            !closed_after_stop.is_empty(),
            "test setup: a track must still be open when the receiver is lost"
        );
        assert!(
            closed_after_stop.iter().all(|(_, closure)| *closure
                == ClosureKind::Bookkeeping {
                    survivor_track_id: None
                }),
            "a stop during an outage must close tracks as Bookkeeping, not SignalEnded: \
             {closed_after_stop:?}"
        );
        assert!(
            spots_after_stop.is_empty(),
            "no spot may be published after the stop: {spots_after_stop:?}"
        );
    }

    /// MAN-252: a stop request that lands while a reopen is in flight ends
    /// `read()` with EOF within one poll slice; it does not wait for the
    /// opener -- a stalled DNS lookup, TCP connect or driver open -- to
    /// return.
    #[test]
    fn stop_during_a_blocked_reopen_returns_eof_without_waiting_for_it() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let opener: Opener = {
            let calls = calls.clone();
            Box::new(move || {
                calls.fetch_add(1, Ordering::Relaxed);
                let _ = entered_tx.send(());
                // Blocks like a stalled connect until the test's very end.
                let _ = release_rx.recv();
                Err(anyhow::anyhow!("released after the test"))
            })
        };
        let (health, _log) = health_recorder();
        let stop = no_stop();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            stop.clone(),
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        assert_eq!(src.read(&mut b).unwrap(), 8, "first chunk comes through");
        let stopper = std::thread::spawn(move || {
            entered_rx
                .recv()
                .expect("the opener must have been entered");
            stop.store(true, Ordering::Relaxed);
            Instant::now()
        });
        assert_eq!(
            src.read(&mut b).unwrap(),
            0,
            "a stop mid-reopen is a clean end, matching EOF"
        );
        let returned_at = Instant::now();
        let stopped_at = stopper.join().expect("the stopper thread ran");
        let latency = returned_at.duration_since(stopped_at);
        eprintln!("read() returned {latency:?} after stop");
        assert!(
            latency < Duration::from_secs(1),
            "read() must return within a poll slice of the stop, not wait for the reopen: {latency:?}"
        );
        // MAN-258: the source never came back, so the outage (the 1 s
        // backoff on the fake clock) is left pending with the end of stream.
        assert_eq!(
            src.take_discontinuity(),
            Some(FS.round() as u64),
            "a stop mid-reopen leaves the outage pending"
        );
        assert_eq!(src.read(&mut b).unwrap(), 0, "still stopped");
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "no second attempt starts while one is pending or after a stop"
        );

        // The abandoned attempt finishes on its own thread; dropping the
        // source neither hangs nor panics.
        release_tx.send(()).expect("the opener is still waiting");
        drop(src);
    }

    /// MAN-252: a stop observed while the reopen result itself was in
    /// flight wins over that result: `read()` ends with EOF, the late
    /// source is disposed of unread, and no connected read starts after
    /// the stop request. Before the fix the arriving result was accepted
    /// and installed, and the new connection's first read -- here an
    /// artificial 500 ms -- ran after the stop.
    #[test]
    fn a_result_arriving_during_the_stop_wait_does_not_override_it() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        struct LateSource {
            reads: Arc<AtomicUsize>,
        }
        impl IqSource for LateSource {
            fn sample_rate(&self) -> f64 {
                FS
            }
            fn center_freq_hz(&self) -> f64 {
                CENTER
            }
            fn read(&mut self, _buf: &mut [Complex32]) -> anyhow::Result<usize> {
                self.reads.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(500));
                Ok(1)
            }
        }
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let calls = Arc::new(AtomicUsize::new(0));
        let late_reads = Arc::new(AtomicUsize::new(0));
        let opener: Opener = {
            let calls = calls.clone();
            let late_reads = late_reads.clone();
            Box::new(move || {
                calls.fetch_add(1, Ordering::Relaxed);
                let _ = entered_tx.send(());
                // The stop lands while the reading thread is inside
                // `recv_timeout`; the result follows it by 30 ms.
                std::thread::sleep(Duration::from_millis(30));
                Ok(Box::new(LateSource {
                    reads: late_reads.clone(),
                }) as SendSource)
            })
        };
        let (health, _log) = health_recorder();
        let stop = no_stop();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            stop.clone(),
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        assert_eq!(src.read(&mut b).unwrap(), 8, "first chunk comes through");
        let stopper = std::thread::spawn(move || {
            entered_rx
                .recv()
                .expect("the opener must have been entered");
            stop.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        assert_eq!(
            src.read(&mut b).unwrap(),
            0,
            "a stop observed while the result was in flight is EOF, not a new connected read"
        );
        let elapsed = started.elapsed();
        stopper.join().expect("the stopper thread ran");
        assert!(
            elapsed < Duration::from_millis(400),
            "read() must not wait out the late source's 500 ms first read: {elapsed:?}"
        );
        assert_eq!(
            late_reads.load(Ordering::Relaxed),
            0,
            "the late source must be disposed of unread"
        );
        assert_eq!(
            src.take_discontinuity(),
            Some(FS.round() as u64),
            "the late source was never read, so the outage (the 1 s backoff on the fake clock) \
             is left pending (MAN-258)"
        );
        assert_eq!(src.read(&mut b).unwrap(), 0, "still stopped");
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "no second attempt starts while one is pending or after a stop"
        );
        drop(src);
    }

    /// MAN-258: a stop that lands after a reopened source is installed but
    /// before its first read (MAN-252's pre-read check) still ends inside
    /// the outage, so it is left pending with the end of stream.
    #[test]
    fn stop_before_a_reopened_sources_first_read_leaves_the_outage_pending() {
        /// Sets `stop` when `read()` inspects it, between the reopen
        /// result arriving and its first read.
        struct StopsWhenInspected {
            stop: Arc<AtomicBool>,
            reads: Arc<AtomicUsize>,
        }
        impl IqSource for StopsWhenInspected {
            fn sample_rate(&self) -> f64 {
                FS
            }
            fn center_freq_hz(&self) -> f64 {
                self.stop.store(true, Ordering::Relaxed);
                CENTER
            }
            fn read(&mut self, _buf: &mut [Complex32]) -> anyhow::Result<usize> {
                self.reads.fetch_add(1, Ordering::Relaxed);
                Ok(1)
            }
        }
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let stop = no_stop();
        let reads = Arc::new(AtomicUsize::new(0));
        let opener: Opener = {
            let stop = stop.clone();
            let reads = reads.clone();
            Box::new(move || {
                Ok(Box::new(StopsWhenInspected {
                    stop: stop.clone(),
                    reads: reads.clone(),
                }) as SendSource)
            })
        };
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            stop.clone(),
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        assert_eq!(src.read(&mut b).unwrap(), 8, "first chunk comes through");
        assert_eq!(
            src.read(&mut b).unwrap(),
            0,
            "the stop wins over the first read"
        );
        assert_eq!(
            reads.load(Ordering::Relaxed),
            0,
            "test setup: the reopened source must be installed but never read"
        );
        assert_eq!(
            src.take_discontinuity(),
            Some(FS.round() as u64),
            "the outage (the 1 s backoff on the fake clock) is left pending"
        );
    }

    /// MAN-252: an opener panic still ends the run, as it did when the
    /// opener ran on the reading thread.
    #[test]
    #[should_panic(expected = "opener blew up")]
    fn a_panicking_opener_panics_the_reading_thread() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let opener: Opener = Box::new(|| panic!("opener blew up"));
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        let _ = src.read(&mut b);
    }

    #[test]
    fn reopened_source_with_a_different_sample_rate_is_a_fatal_error() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            48_000.0,
            CENTER,
            vec![ok_chunk(8)],
        ))]));
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        let err = src.read(&mut b).unwrap_err();
        assert!(
            err.to_string().contains("sample rate"),
            "error must mention the sample rate mismatch, got: {err}"
        );
    }

    #[test]
    fn reopened_source_with_a_different_center_freq_is_a_fatal_error() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER + 1000.0,
            vec![ok_chunk(8)],
        ))]));
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        let err = src.read(&mut b).unwrap_err();
        assert!(
            err.to_string() == format!("source test reopened with a different center frequency ({:.1} kHz, expected {:.1} kHz)", (CENTER + 1000.0) / 1000.0, CENTER / 1000.0),
            "error must mention the center frequency mismatch, got: {err}"
        );
    }

    /// MAN-733: an inner source that owns its centre, as a TCI radio
    /// program does: each read sets the centre and may arm a discontinuity
    /// (shaped like `listen.rs`'s `GapSource::retune_to`).
    struct MovingSource {
        centre: f64,
        gap: Option<u64>,
        script: VecDeque<(f64, Option<u64>, usize)>,
    }

    impl IqSource for MovingSource {
        fn sample_rate(&self) -> f64 {
            FS
        }
        fn center_freq_hz(&self) -> f64 {
            self.centre
        }
        fn take_discontinuity(&mut self) -> Option<u64> {
            self.gap.take()
        }
        fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
            let Some((centre, gap, n)) = self.script.pop_front() else {
                return Ok(0);
            };
            self.centre = centre;
            self.gap = gap;
            let n = n.min(buf.len());
            buf[..n].fill(Complex32::new(0.1, 0.0));
            Ok(n)
        }
    }

    #[test]
    fn a_moving_centre_source_reports_the_inner_centre_after_each_read() {
        let first = MovingSource {
            centre: CENTER,
            gap: None,
            script: VecDeque::from(vec![
                (CENTER, None, 8),
                (CENTER - 7_000_000.0, Some(960), 8),
                (CENTER - 7_000_000.0, None, 8),
            ]),
        };
        let (opener, _calls) = opener_from(VecDeque::new());
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        )
        .with_moving_centre();
        let mut b = buf(8);
        src.read(&mut b).unwrap();
        assert_eq!(src.center_freq_hz(), CENTER);
        assert_eq!(src.take_discontinuity(), None);
        src.read(&mut b).unwrap();
        assert_eq!(src.center_freq_hz(), CENTER - 7_000_000.0);
        assert_eq!(src.take_discontinuity(), Some(960));
        src.read(&mut b).unwrap();
        assert_eq!(src.center_freq_hz(), CENTER - 7_000_000.0);
        assert_eq!(src.take_discontinuity(), None);

        // Without the opt-in the centre stays frozen at the first one.
        let frozen = MovingSource {
            centre: CENTER,
            gap: None,
            script: VecDeque::from(vec![(CENTER - 7_000_000.0, Some(960), 8)]),
        };
        let (opener, _calls) = opener_from(VecDeque::new());
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(frozen),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );
        src.read(&mut b).unwrap();
        assert_eq!(src.center_freq_hz(), CENTER);
    }

    #[test]
    fn a_moving_centre_source_accepts_a_reopen_at_another_centre_as_a_retune() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER + 1000.0,
            vec![ok_chunk(8)],
        ))]));
        let (health, _log) = health_recorder();
        let env = FakeEnv::new();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            env.clone(),
        )
        .with_moving_centre()
        .with_max_backoff(Duration::from_secs(5));
        let mut b = buf(8);
        assert_eq!(src.read(&mut b).unwrap(), 8);
        assert_eq!(src.take_discontinuity(), None);
        assert_eq!(src.read(&mut b).unwrap(), 8, "the reopen is not fatal");
        assert_eq!(src.center_freq_hz(), CENTER + 1000.0);
        let gap = src
            .take_discontinuity()
            .expect("the outage is a discontinuity");
        let slept: u64 = env.sleeps_secs().iter().sum();
        assert_eq!(gap, (slept as f64 * FS).round() as u64);
    }

    #[test]
    fn a_moving_centre_source_still_refuses_a_reopen_at_another_rate() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS / 2.0,
            CENTER + 1000.0,
            vec![ok_chunk(8)],
        ))]));
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        )
        .with_moving_centre();
        let mut b = buf(8);
        src.read(&mut b).unwrap();
        let err = src.read(&mut b).unwrap_err();
        assert!(
            err.to_string()
                .contains("reopened with a different sample rate"),
            "{err}"
        );
    }

    #[test]
    fn reopened_source_with_a_different_passband_is_a_fatal_error() {
        struct Edges(ScriptedSource, (f64, f64));
        impl IqSource for Edges {
            fn sample_rate(&self) -> f64 {
                self.0.sample_rate()
            }
            fn center_freq_hz(&self) -> f64 {
                self.0.center_freq_hz()
            }
            fn rf_passband_hz(&self) -> (f64, f64) {
                self.1
            }
            fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
                self.0.read(buf)
            }
        }
        let first = Edges(
            scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]),
            (-5000.0, 5000.0),
        );
        let reopened: SendSource = Box::new(Edges(
            scripted(FS, CENTER, vec![ok_chunk(8)]),
            (-3000.0, 3000.0),
        ));
        let mut next = Some(reopened);
        let opener: Opener = Box::new(move || {
            next.take()
                .ok_or_else(|| anyhow::anyhow!("no more sources"))
        });
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        let err = src.read(&mut b).unwrap_err();
        assert_eq!(
            err.to_string(),
            "source test reopened with a different passband (-3000 .. 3000 Hz, expected -5000 .. 5000 Hz)"
        );
    }

    /// A device that counts like HPSDR/Kiwi: every `read` records
    /// `dropped_per_read` dropped packets, one gap and one malformed packet
    /// into its own `InputHealthCounters`, fresh per connection.
    struct CountingSource {
        inner: ScriptedSource,
        counters: Arc<InputHealthCounters>,
        dropped_per_read: u64,
    }

    impl CountingSource {
        fn new(script: Vec<anyhow::Result<Vec<Complex32>>>, dropped_per_read: u64) -> Self {
            CountingSource {
                inner: scripted(FS, CENTER, script),
                counters: Arc::new(InputHealthCounters::new()),
                dropped_per_read,
            }
        }
    }

    impl IqSource for CountingSource {
        fn sample_rate(&self) -> f64 {
            self.inner.sample_rate()
        }
        fn center_freq_hz(&self) -> f64 {
            self.inner.center_freq_hz()
        }
        fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
            self.counters.record_dropped(self.dropped_per_read);
            self.counters.record_gap();
            self.counters.record_malformed();
            self.inner.read(buf)
        }
        fn health_counters(&self) -> Option<Arc<InputHealthCounters>> {
            Some(self.counters.clone())
        }
    }

    /// One `CountingSource` per scripted reopen, handed out in order.
    fn counting_opener(sources: Vec<CountingSource>) -> Opener {
        let mut sources = VecDeque::from(sources);
        Box::new(move || {
            Ok(Box::new(
                sources
                    .pop_front()
                    .expect("opener called more times than the test scripted"),
            ) as SendSource)
        })
    }

    fn assert_no_field_dips(earlier: InputHealth, later: InputHealth) {
        assert!(
            later.dropped_packets >= earlier.dropped_packets
                && later.gaps_detected >= earlier.gaps_detected
                && later.malformed_packets >= earlier.malformed_packets,
            "a published counter went backwards: {earlier:?} -> {later:?}"
        );
    }

    #[test]
    fn input_health_sums_every_connection_across_a_reconnect() {
        // MAN-228: the handle the daemon used to poll was the startup
        // connection's, which froze at 2 here while the reopened device's
        // count went unpublished, and the wrapper itself reported `None`.
        let first = CountingSource::new(vec![ok_chunk(8), err_chunk("lost")], 1);
        let c1 = first.counters.clone();
        let second = CountingSource::new(vec![ok_chunk(8), ok_chunk(8)], 1);
        let c2 = second.counters.clone();
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            counting_opener(vec![second]),
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );
        let totals = src
            .input_health()
            .expect("a first source with counters publishes totals");

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        src.read(&mut b).unwrap(); // errors, reopens, resumes on `second`
        assert_eq!(c1.malformed_packets(), 2, "first device: two reads");
        assert_eq!(c2.malformed_packets(), 1, "second device: one read");
        assert_eq!(
            totals.snapshot(),
            add_health(crate::input_health_of(&c1), crate::input_health_of(&c2)),
            "every connection's counts are published, not just the first's"
        );
        assert_eq!(totals.snapshot().malformed_packets, 3);
    }

    #[test]
    fn input_health_reads_the_live_connection_without_a_returning_read() {
        // HPSDR counts malformed datagrams inside a `read()` that does not
        // return until a valid packet arrives, so the totals must read the
        // live device's counters, not a copy synced after `read()` returns.
        let first = CountingSource::new(vec![ok_chunk(8), err_chunk("lost")], 1);
        let second = CountingSource::new(vec![ok_chunk(8)], 1);
        let c2 = second.counters.clone();
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            counting_opener(vec![second]),
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );
        let totals = src.input_health().unwrap();

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        src.read(&mut b).unwrap(); // reconnects onto `second`
        let before = totals.snapshot();

        // The current device counts with no further `read()` returning.
        c2.record_dropped(5);
        c2.record_gap();
        c2.record_malformed();
        let after = totals.snapshot();
        assert_eq!(after.dropped_packets, before.dropped_packets + 5);
        assert_eq!(after.gaps_detected, before.gaps_detected + 1);
        assert_eq!(after.malformed_packets, before.malformed_packets + 1);
    }

    #[test]
    fn input_health_never_dips_across_a_connections_retirement() {
        // The lost device counted more (10 dropped per read) than its
        // replacement ever will in this test: dropping its counts at the
        // reconnect, or losing them during the outage, shows as a dip.
        let first = CountingSource::new(vec![ok_chunk(8), err_chunk("lost")], 10);
        let second = CountingSource::new(vec![ok_chunk(8)], 1);
        let mid_outage: Arc<Mutex<Option<InputHealth>>> = Arc::new(Mutex::new(None));
        let totals_slot: Arc<Mutex<Option<Arc<InputHealthTotals>>>> = Arc::new(Mutex::new(None));
        let opener: Opener = {
            let mut reopen = counting_opener(vec![second]);
            let mid_outage = mid_outage.clone();
            let totals_slot = totals_slot.clone();
            Box::new(move || {
                // Runs mid-outage: the lost device is already retired and
                // the replacement not yet attached.
                let totals = totals_slot.lock().unwrap().clone().expect("slot set below");
                *mid_outage.lock().unwrap() = Some(totals.snapshot());
                reopen()
            })
        };
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );
        let totals = src.input_health().unwrap();
        *totals_slot.lock().unwrap() = Some(totals.clone());

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        let before = totals.snapshot();
        src.read(&mut b).unwrap(); // the losing read: retires, reopens, resumes
        let during = mid_outage.lock().unwrap().expect("the opener ran");
        let after = totals.snapshot();

        assert_no_field_dips(before, during);
        assert_no_field_dips(during, after);
        assert_eq!(
            during.dropped_packets, 20,
            "the outage publishes the lost device's final counts"
        );
        assert_eq!(after.dropped_packets, 21);
    }

    #[test]
    fn a_first_source_without_counters_publishes_no_input_health() {
        // MAN-56's "absent means not measured": no frozen-zero series for a
        // source kind that counts nothing, before or after a reconnect.
        let first = scripted(FS, CENTER, vec![ok_chunk(8), err_chunk("lost")]);
        let (opener, _calls) = opener_from(VecDeque::from(vec![Ok(scripted(
            FS,
            CENTER,
            vec![ok_chunk(8)],
        ))]));
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );
        assert!(src.input_health().is_none());

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        src.read(&mut b).unwrap(); // reconnects
        assert!(src.input_health().is_none());
    }

    #[test]
    fn eof_from_inner_is_passed_through_not_retried() {
        let first = scripted(FS, CENTER, vec![ok_chunk(8), Ok(Vec::new())]);
        let (opener, calls) = opener_from(VecDeque::new());
        let (health, _log) = health_recorder();
        let mut src = ReconnectingSource::with_env(
            "test",
            Box::new(first),
            opener,
            no_stop(),
            true,
            health,
            FakeEnv::new(),
        );

        let mut b = buf(8);
        src.read(&mut b).unwrap();
        assert_eq!(src.read(&mut b).unwrap(), 0);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "EOF must not trigger a reopen"
        );
        assert_eq!(
            src.take_discontinuity(),
            None,
            "the inner source's own EOF is a plain end of stream, with no outage pending"
        );
    }
}
