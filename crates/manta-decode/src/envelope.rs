//! Per-track demodulation: normalization, dual-EMA keying threshold,
//! hysteresis + debounce, element stream. SPEC §3.

use crate::{ms_to_hops, HOP_MS};
use std::collections::VecDeque;

/// SPEC §9 `[decode]` table defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct DemodConfig {
    /// Half-width of the keying decision band, as a fraction of the keying
    /// depth (E_hi - E_lo). SPEC §3.3 **\[DEVIATION\]**: replaces the
    /// multiplicative 1.25/0.80 band -- see
    /// docs/DECISIONS/2026-09-07-man103-keying-edge-placement.md.
    pub hyst_frac: f32,
    pub debounce_ms: f64,
    pub tau_lo_ms: f64,
    pub tau_hi_init_ms: f64,
    pub tau_hi_bounds_ms: (f64, f64),
    /// MAN-619: `E_hi`'s downward time constant, ms -- the fast-attack/
    /// slow-decay rail asymmetry. `None` (the default, and the shipped
    /// state) keeps the symmetric rail: `E_hi` moves with the same alpha
    /// on rises and falls, and decode is bit-identical to the pre-MAN-619
    /// behaviour. When set, a sample above `E_hi` still uses the (dit-
    /// tracked) attack alpha, but a sample below it decays `E_hi` toward
    /// the sample with this fixed tau, so the keying threshold falls slowly
    /// after strong keying and adjacent-keying leakage into a key-up
    /// track's channel stays below the key-down bound for longer. The
    /// measured value is 10000 ms (92 -> 0 noise characters at +150 Hz
    /// neighbour spacing in the MAN-619 scenes); it does not clear a
    /// one-channel (93.75 Hz) leak (90 -> 163). See
    /// docs/DECISIONS/2026-12-18-man619-noise-run-attribution.md.
    pub tau_hi_decay_ms: Option<f64>,
}

impl Default for DemodConfig {
    fn default() -> Self {
        DemodConfig {
            hyst_frac: 0.15,
            debounce_ms: 12.0,
            tau_lo_ms: 500.0,
            tau_hi_init_ms: 200.0,
            tau_hi_bounds_ms: (100.0, 400.0),
            tau_hi_decay_ms: None,
        }
    }
}

/// A completed mark or space run at 375 Hz. SPEC §3.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub mark: bool,
    /// Input-stream sample counter of the run's leading edge. SPEC §3.4.
    pub start_ts: u64,
    pub hops: u32,
}

pub(crate) fn alpha_from_tau_ms(tau_ms: f64) -> f32 {
    (1.0 - (-HOP_MS / tau_ms).exp()) as f32
}

/// Nearest-rank quantile on a sorted slice (pinned decision 6).
fn quantile_nearest_rank(sorted: &[f32], q: f64) -> f32 {
    let n = sorted.len();
    let idx = ((q * n as f64).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    sorted[idx]
}

const INIT_HOPS: usize = 375; // SPEC §3.2: rails from the first 1 s
const AREF_HOPS: usize = 188; // SPEC §3.1: A_ref from the first 500 ms (ms_to_hops(500))
const MIN_KEYING_RATIO: f32 = 2.0; // SPEC §3.2: < 6 dB apparent depth -> pre-decode
const E_LO_FLOOR: f32 = 1e-6;
/// SPEC §3.2 (MAN-213): fade-evidence floor, as a multiple of the rails'
/// geometric mean -- exactly the pre-MAN-103 key-down threshold
/// `1.25*sqrt(E_hi*E_lo)`, so the fade margin MAN-103 traded away is
/// restored without moving the key decision itself.
const FADE_FLOOR_RATIO: f32 = 1.25;
/// SPEC §2.3: `10*log10(2500/93.75)`, the channel (93.75 Hz) to 2500 Hz
/// reference-bandwidth conversion. `pub` (MAN-102) so `manta-engine` can
/// convert its own floor-based `S - F` estimate with the identical
/// constant `Demod::snr_2500_db` uses, rather than risking the two
/// drifting apart under a second, independently-defined copy.
pub const SNR_BW_CORR_DB: f32 = 14.3;

enum Phase {
    /// Collecting the first INIT_HOPS; retries every INIT_HOPS on failure
    /// (pinned decision 10).
    Init {
        buf: Vec<(f32, u64)>,
        hops_until_attempt: usize,
    },
    Running,
}

/// MAN-820: the first key-down shorter than the debounce window that
/// [`Demod`] merged into a confirmed space (SPEC §3.3). The demodulator's
/// runs are unchanged by it: the legacy decoder reads this record only to
/// offer the character before the space with that mark appended as its
/// restored final element (`CharDecoded::restored`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AbsorbedMark {
    /// The confirmed space's start, the start of the merged run.
    pub(crate) space_start_ts: u64,
    /// Space hops before the absorbed mark (the confirmed `held` run).
    pub(crate) lead_hops: u32,
    /// The absorbed mark's hops, under the debounce window.
    pub(crate) mark_hops: u32,
}

/// Per-track demodulator: raw envelope samples in, keyed mark/space runs
/// out. SPEC §3.
pub struct Demod {
    cfg: DemodConfig,
    phase: Phase,
    raw_ring: VecDeque<f32>, // last AREF_HOPS raw samples, for re-estimation
    a_ref: f32,
    e_hi: f32,
    e_lo: f32,
    alpha_hi: f32,
    /// MAN-619: `E_hi`'s downward alpha. With `tau_hi_decay_ms` unset this
    /// always equals `alpha_hi` (symmetric rail, bit-identical to the
    /// pre-MAN-619 behaviour); when set it is fixed at the configured tau
    /// and never re-scaled by `set_dit_ms`.
    alpha_decay: f32,
    alpha_lo: f32,
    key_down: bool,
    open: Option<Run>,
    held: Option<Run>,
    reest_done: bool,
    debounce_hops: u32,
    /// MAN-213: consecutive hops whose sample sits between the fade floor
    /// and the key-down bound, and their sum (SPEC §3.2 fade re-anchor).
    fade_run: u32,
    fade_sum: f32,
    /// MAN-608: when recording, the raw key decisions not yet taken --
    /// `(sample_ts, key_down, first)` for the first decided hop (`first`
    /// set) and every change after it (`record_key_transitions`). `None`:
    /// not recording.
    key_transitions: Option<Vec<(u64, bool, bool)>>,
    /// MAN-608: whether `step` has decided any hop yet.
    decided: bool,
    /// MAN-820: the first sub-debounce mark merged into the most recent
    /// confirmed space that absorbed one (see [`AbsorbedMark`]).
    absorbed: Option<AbsorbedMark>,
}

impl Demod {
    /// A demodulator awaiting its first INIT_HOPS of samples to initialize.
    /// SPEC §3.1–§3.2.
    pub fn new(cfg: DemodConfig) -> Self {
        let alpha_hi = alpha_from_tau_ms(cfg.tau_hi_init_ms);
        let alpha_decay = cfg
            .tau_hi_decay_ms
            .map(alpha_from_tau_ms)
            .unwrap_or(alpha_hi);
        let alpha_lo = alpha_from_tau_ms(cfg.tau_lo_ms);
        let debounce_hops = ms_to_hops(cfg.debounce_ms);
        Demod {
            cfg,
            phase: Phase::Init {
                buf: Vec::with_capacity(INIT_HOPS),
                hops_until_attempt: INIT_HOPS,
            },
            raw_ring: VecDeque::with_capacity(AREF_HOPS),
            a_ref: 1.0,
            e_hi: 0.0,
            e_lo: 0.0,
            alpha_hi,
            alpha_decay,
            alpha_lo,
            key_down: false,
            open: None,
            held: None,
            reest_done: false,
            debounce_hops,
            fade_run: 0,
            fade_sum: 0.0,
            key_transitions: None,
            decided: false,
            absorbed: None,
        }
    }

    /// MAN-820: the first sub-debounce mark merged into the space that
    /// started at `space_start_ts`, if that space absorbed one. Never
    /// changes a run the demodulator emits.
    pub(crate) fn absorbed_mark(&self, space_start_ts: u64) -> Option<AbsorbedMark> {
        self.absorbed.filter(|a| a.space_start_ts == space_start_ts)
    }

    /// The debounce window in hops (SPEC §3.3, `ms_to_hops(debounce_ms)`).
    pub(crate) fn debounce_hops(&self) -> u32 {
        self.debounce_hops
    }

    /// MAN-608: start recording raw key decisions for
    /// `take_key_transitions`. Diagnostic only: decisions are unchanged.
    pub(crate) fn record_key_transitions(&mut self) {
        self.key_transitions.get_or_insert_with(Vec::new);
    }

    /// MAN-608: the recorded key decisions since the last call, oldest
    /// first: the first decided hop, then every change. Empty when not
    /// recording.
    pub(crate) fn take_key_transitions(&mut self) -> Vec<(u64, bool, bool)> {
        self.key_transitions
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Whether the rails have initialized and key decisions are flowing.
    /// SPEC §3.2.
    pub fn running(&self) -> bool {
        matches!(self.phase, Phase::Running)
    }

    /// SPEC §3.2: tau_hi = clamp(5 * dit_ms, 100, 400) ms once speed is tracked.
    pub fn set_dit_ms(&mut self, dit_ms: f32) {
        let tau =
            (5.0 * dit_ms as f64).clamp(self.cfg.tau_hi_bounds_ms.0, self.cfg.tau_hi_bounds_ms.1);
        self.alpha_hi = alpha_from_tau_ms(tau);
        // MAN-619: an unset decay tau keeps the rail symmetric under speed
        // tracking too -- the decay alpha follows the attack alpha exactly,
        // so `step`'s branch below is a no-op for the default config.
        if self.cfg.tau_hi_decay_ms.is_none() {
            self.alpha_decay = self.alpha_hi;
        }
    }

    /// Duration of the currently-open space run, if one is open. SPEC §3.4.
    pub fn open_space_hops(&self) -> Option<u32> {
        match self.open {
            Some(r) if !r.mark => Some(r.hops),
            _ => None,
        }
    }

    /// Start timestamp of the currently-open space run, if one is open.
    /// SPEC §3.4.
    pub fn open_space_start_ts(&self) -> Option<u64> {
        match self.open {
            Some(r) if !r.mark => Some(r.start_ts),
            _ => None,
        }
    }

    /// M0 stand-in SNR from the keying rails (pinned decision 8); replaced by
    /// the SPEC §2.3 floor-based estimate at M2.
    pub fn snr_2500_db(&self) -> Option<f32> {
        if !self.running() {
            return None;
        }
        Some(20.0 * (self.e_hi / self.e_lo.max(E_LO_FLOOR)).log10() - SNR_BW_CORR_DB)
    }

    /// MAN-118: the linear keying-rail ratio `E_hi / E_lo` that
    /// `snr_2500_db` is derived from, `None` until the rails initialize.
    /// The rail update keeps `E_hi >= 2*E_lo` (SPEC §3.2), so 2 is the
    /// floor a collapsing keying depth reads (lower only if `E_lo` sinks
    /// under the 1e-6 divisor floor `snr_2500_db` also applies).
    pub fn rail_ratio(&self) -> Option<f32> {
        self.running()
            .then(|| self.e_hi / self.e_lo.max(E_LO_FLOOR))
    }

    /// Feed one raw envelope sample at 375 Hz; returns any runs completed by
    /// it. SPEC §3. Allocates when a run completes; the decoder uses
    /// [`Demod::push_into`] instead.
    pub fn push(&mut self, a_raw: f32, sample_ts: u64) -> Vec<Run> {
        let mut out = Vec::new();
        self.push_into(a_raw, sample_ts, &mut out);
        out
    }

    /// [`Demod::push`], appending the completed runs to `out` (never read or
    /// cleared here) so a caller can reuse one buffer across hops (MAN-117).
    pub fn push_into(&mut self, a_raw: f32, sample_ts: u64, out: &mut Vec<Run>) {
        self.raw_ring.push_back(a_raw);
        if self.raw_ring.len() > AREF_HOPS {
            self.raw_ring.pop_front();
        }
        // Borrow discipline: we can't reassign self.phase while `buf` is
        // borrowed from it, so the attempt path takes ownership of the phase.
        match &mut self.phase {
            Phase::Running => {
                self.step(a_raw, sample_ts, out);
                return;
            }
            Phase::Init {
                buf,
                hops_until_attempt,
            } => {
                buf.push((a_raw, sample_ts));
                *hops_until_attempt -= 1;
                if *hops_until_attempt > 0 {
                    return;
                }
            }
        }
        // Attempt init on the latest INIT_HOPS window.
        let Phase::Init { mut buf, .. } = std::mem::replace(&mut self.phase, Phase::Running) else {
            unreachable!()
        };
        let window = &buf[buf.len() - INIT_HOPS..];
        // SPEC §3.1: A_ref = Q90 over the first 500 ms of the window
        // (pinned decision 10).
        let mut aref_src: Vec<f32> = window[..AREF_HOPS].iter().map(|&(a, _)| a).collect();
        aref_src.sort_by(f32::total_cmp);
        let a_ref = quantile_nearest_rank(&aref_src, 0.90).max(1e-9);
        let mut norm: Vec<f32> = window.iter().map(|&(a, _)| a / a_ref).collect();
        norm.sort_by(f32::total_cmp);
        let e_hi = quantile_nearest_rank(&norm, 0.90);
        let e_lo = quantile_nearest_rank(&norm, 0.10).max(E_LO_FLOOR);
        if e_hi / e_lo >= MIN_KEYING_RATIO {
            self.a_ref = a_ref;
            self.e_hi = e_hi;
            self.e_lo = e_lo;
            // Pinned decision 4: replay the init window so its elements are
            // decoded. Only the successful window replays (decision 10).
            let start = buf.len() - INIT_HOPS;
            for &(a, ts) in &buf[start..] {
                self.step(a, ts, out);
            }
            // self.phase is already Running.
        } else {
            // Keep at most INIT_HOPS of history to bound memory; retry after
            // INIT_HOPS new hops (pinned decision 10).
            let excess = buf.len().saturating_sub(INIT_HOPS);
            buf.drain(..excess);
            self.phase = Phase::Init {
                buf,
                hops_until_attempt: INIT_HOPS,
            };
        }
    }

    /// Takes the currently-`held` run (if any), merging in `open`'s
    /// duration first if `open` is itself a short, sub-`debounce_hops`
    /// reversal -- ordinary debounce noise riding on `held`'s trailing
    /// edge, exactly the case `step`'s live polarity-flip handling
    /// already treats as noise-not-a-new-run. `finish()` performs the
    /// same merge before emitting; matching it here keeps the reported
    /// duration accurate instead of silently short by up to
    /// `debounce_hops` (Codex review on PR #154, round 9). An `open` run
    /// that has ALREADY reached its own `debounce_hops` confirmation is
    /// untouched either way -- that one is a genuinely new, still
    /// unconfirmed run, not noise, and must never be resolved here.
    ///
    /// `held` itself has already passed its own `debounce_hops`
    /// confirmation the moment it was created (see `step`'s polarity-flip
    /// handling) -- genuinely confirmed data. It can, in principle, still
    /// be un-done by a LATER short reversal merging it back into a new
    /// `open` -- but only if more samples arrive. Once nothing more ever
    /// will (a track's true close), that can't happen, so treating `held`
    /// as final at that point is safe (round 8 -- see
    /// `TrackDecoder::finish_speed_only`, the only caller).
    pub(crate) fn take_held(&mut self) -> Option<Run> {
        match self.open {
            Some(open) if open.hops < self.debounce_hops => {
                let mut h = self.held.take()?;
                self.open = None;
                h.hops += open.hops;
                Some(h)
            }
            _ => self.held.take(),
        }
    }

    /// MAN-202: the input stream lost samples of unknown count before the next
    /// `push`. The open run spans the loss, so it is dropped; the caller takes
    /// `held` first (`take_held`), which is debounce-confirmed. An init window
    /// restarts, so its replay never joins runs across the loss. Rails, A_ref
    /// and the key decision are levels, not continuity, and are kept.
    pub(crate) fn break_continuity(&mut self) {
        if let Phase::Init {
            buf,
            hops_until_attempt,
        } = &mut self.phase
        {
            buf.clear();
            *hops_until_attempt = INIT_HOPS;
        }
        self.open = None;
        self.held = None;
        self.fade_run = 0;
        self.fade_sum = 0.0;
        self.absorbed = None;
    }

    /// EOF flush: closes the open run and emits everything held. SPEC §3.4.
    pub fn finish(&mut self) -> Vec<Run> {
        let mut out = Vec::new();
        if let Some(open) = self.open.take() {
            if open.hops >= self.debounce_hops {
                if let Some(h) = self.held.take() {
                    out.push(h);
                }
                out.push(open);
            } else if let Some(mut h) = self.held.take() {
                h.hops += open.hops;
                out.push(h);
            }
        } else if let Some(h) = self.held.take() {
            out.push(h);
        }
        out
    }

    /// Additive symmetric keying-decision band about the linear-amplitude
    /// midpoint of the two rails (MAN-103 D3, replacing the geometric-mean
    /// threshold `T = sqrt(E_hi*E_lo)` for the key decision). Gates the key
    /// decision and bounds the fade re-anchor zone from above; the rail
    /// split itself uses the geometric mean (MAN-213), so an in-band faded
    /// mark still updates a rail instead of freezing both.
    fn decision_band(&self) -> (f32, f32) {
        let lo = self.e_lo.max(E_LO_FLOOR);
        let mid = 0.5 * (self.e_hi + lo);
        let half = self.cfg.hyst_frac * (self.e_hi - lo);
        (mid, half)
    }

    fn step(&mut self, a_raw: f32, sample_ts: u64, out: &mut Vec<Run>) {
        let a = a_raw / self.a_ref;
        // Pinned decision 9 ordering, MAN-103 D3 + MAN-213:
        // (1) rail update against the previous rails (SPEC §3.2). Every
        //     sample updates exactly one rail, split at the geometric mean
        //     `T_cls = sqrt(E_hi*E_lo)` (the pre-MAN-103 classification):
        //     gating the rails on the key-decision band (MAN-103 D5) froze
        //     both rails whenever a mark faded into that band. A sustained
        //     run of `debounce_hops` samples between the old key-down
        //     threshold `1.25*T_cls` and the key-down bound `mid + half` is
        //     a faded mark, and re-anchors `E_hi` to its mean so the band
        //     follows the fade down -- see
        //     docs/DECISIONS/2026-10-05-man213-fade-tracking-keying-rails.md.
        let (mid, half) = self.decision_band();
        let t_cls = (self.e_hi * self.e_lo.max(E_LO_FLOOR)).sqrt();
        if a > t_cls {
            // MAN-619: fast attack, slow decay. A sample above the current
            // `E_hi` pulls the rail up with the (dit-tracked) attack alpha;
            // a sample below it eases the rail down with the decay alpha.
            // With `tau_hi_decay_ms` unset the two alphas are identical and
            // this reduces to the single symmetric EMA, bit for bit.
            let alpha = if a > self.e_hi {
                self.alpha_hi
            } else {
                self.alpha_decay
            };
            self.e_hi += alpha * (a - self.e_hi);
        } else {
            self.e_lo += self.alpha_lo * (a - self.e_lo);
        }
        if a > FADE_FLOOR_RATIO * t_cls && a <= mid + half {
            self.fade_run += 1;
            self.fade_sum += a;
        } else {
            self.fade_run = 0;
            self.fade_sum = 0.0;
        }
        // `max(1)`: a configured `debounce_ms` that rounds to 0 hops must
        // not re-anchor on an empty run (0/0 would make `E_hi` NaN).
        if self.fade_run >= self.debounce_hops.max(1) {
            self.e_hi = self.fade_sum / self.fade_run as f32;
        }
        // (2) rail-collapse floor (SPEC §3.2)
        if self.e_hi < 2.0 * self.e_lo {
            self.e_hi = 2.0 * self.e_lo;
        }
        // (3) SPEC §3.1: one-shot A_ref re-estimation if E_hi drifts 3x.
        if !self.reest_done
            && (self.e_hi > 3.0 || self.e_hi < 1.0 / 3.0)
            && self.raw_ring.len() == AREF_HOPS
        {
            let mut src: Vec<f32> = self.raw_ring.iter().copied().collect();
            src.sort_by(f32::total_cmp);
            let new_ref = quantile_nearest_rank(&src, 0.90).max(1e-9);
            let factor = self.a_ref / new_ref;
            self.e_hi *= factor;
            self.e_lo *= factor;
            self.fade_sum *= factor;
            self.a_ref = new_ref;
            self.reest_done = true;
        }
        // (4) key decision with hysteresis (SPEC §3.3), symmetric about the
        // midpoint (D3): recomputed from the (possibly just-rescaled) rails.
        let (mid, half) = self.decision_band();
        let was_down = self.key_down;
        if self.key_down {
            if a < mid - half {
                self.key_down = false;
            }
        } else if a > mid + half {
            self.key_down = true;
        }
        if let Some(log) = self.key_transitions.as_mut() {
            if !self.decided || was_down != self.key_down {
                log.push((sample_ts, self.key_down, !self.decided));
            }
        }
        self.decided = true;
        // Run bookkeeping with debounce (SPEC §3.3, pinned decision 5).
        match self.open {
            None => {
                self.open = Some(Run {
                    mark: self.key_down,
                    start_ts: sample_ts,
                    hops: 1,
                });
            }
            Some(ref mut open) if open.mark == self.key_down => {
                open.hops += 1;
            }
            Some(open) => {
                // Polarity flip: close `open`.
                if open.hops < self.debounce_hops {
                    match self.held.take() {
                        Some(h) => {
                            // MAN-820: remember the first short key-down a
                            // confirmed space absorbs. The merge below is
                            // unchanged.
                            let recorded = self
                                .absorbed
                                .is_some_and(|a| a.space_start_ts == h.start_ts);
                            if !h.mark && !recorded {
                                self.absorbed = Some(AbsorbedMark {
                                    space_start_ts: h.start_ts,
                                    lead_hops: h.hops,
                                    mark_hops: open.hops,
                                });
                            }
                            // Merge held + short + continuing into held's polarity.
                            self.open = Some(Run {
                                mark: h.mark,
                                start_ts: h.start_ts,
                                hops: h.hops + open.hops + 1,
                            });
                        }
                        None => {
                            // Short leading run: absorbed into the new run
                            // (pinned decision 5).
                            self.open = Some(Run {
                                mark: self.key_down,
                                start_ts: open.start_ts,
                                hops: open.hops + 1,
                            });
                        }
                    }
                } else {
                    if let Some(h) = self.held.take() {
                        out.push(h);
                    }
                    self.held = Some(open);
                    self.open = Some(Run {
                        mark: self.key_down,
                        start_ts: sample_ts,
                        hops: 1,
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed a synthetic envelope: (level, hops) segments at 375 Hz.
    /// Returns all completed runs (including finish()).
    fn run_segments(segs: &[(f32, u32)]) -> Vec<Run> {
        let mut d = Demod::new(DemodConfig::default());
        let mut out = Vec::new();
        let mut ts = 0u64;
        for &(level, hops) in segs {
            for _ in 0..hops {
                out.extend(d.push(level, ts));
                ts += 256; // hop spacing in input samples (96 kS/s)
            }
        }
        out.extend(d.finish());
        out
    }

    #[test]
    fn alpha_constants_match_spec() {
        // SPEC §3.2: alpha_lo = 1 - e^{-2.667/500} = 0.00532
        assert!((alpha_from_tau_ms(500.0) - 0.00532).abs() < 1e-4);
        // SPEC §2.3 gives the same formula shape for tau = 40 ms: 0.0645
        assert!((alpha_from_tau_ms(40.0) - 0.0645).abs() < 5e-4);
    }

    /// MAN-118: the rail ratio is absent until the rails initialize, then
    /// reads at or above the SPEC §3.2 collapse floor of 2.
    #[test]
    fn rail_ratio_is_none_before_init_and_at_least_two_after() {
        let mut d = Demod::new(DemodConfig::default());
        assert_eq!(d.rail_ratio(), None);
        let mut ts = 0u64;
        for _ in 0..40 {
            for &(level, hops) in &[(1.0f32, 30u32), (0.01f32, 30u32)] {
                for _ in 0..hops {
                    d.push(level, ts);
                    ts += 256;
                }
            }
        }
        assert!(d.running(), "40 keyed cycles must initialize the rails");
        let r = d.rail_ratio().expect("running rails report a ratio");
        assert!(r >= 2.0, "rail ratio {r} below the collapse floor");
        let snr = d.snr_2500_db().unwrap();
        assert!(
            (20.0 * r.log10() - SNR_BW_CORR_DB - snr).abs() < 1e-4,
            "snr_2500_db must be derived from this ratio"
        );
    }

    #[test]
    fn clean_keying_yields_alternating_runs() {
        // 30-hop marks at 1.0, 30-hop spaces at 0.01, for 40 cycles (~6.4 s).
        let mut segs = Vec::new();
        for _ in 0..40 {
            segs.push((1.0f32, 30u32));
            segs.push((0.01f32, 30u32));
        }
        let runs = run_segments(&segs);
        assert!(!runs.is_empty(), "no runs emitted");
        // Alternation invariant:
        for w in runs.windows(2) {
            assert_ne!(w[0].mark, w[1].mark, "runs must alternate");
        }
        // Steady-state runs are 30 hops (allow +-2 at rail transients).
        let marks: Vec<&Run> = runs.iter().filter(|r| r.mark).collect();
        assert!(marks.len() >= 35, "got {} marks", marks.len());
        for m in &marks[2..] {
            assert!((28..=32).contains(&m.hops), "mark of {} hops", m.hops);
        }
    }

    #[test]
    fn init_replay_recovers_first_second() {
        // Pinned decision 4: elements inside the first 375-hop init window
        // must be decoded after replay. First mark starts at ts 0.
        let mut segs = Vec::new();
        for _ in 0..10 {
            segs.push((1.0f32, 30u32));
            segs.push((0.01f32, 30u32));
        }
        let runs = run_segments(&segs);
        let first = runs.iter().find(|r| r.mark).unwrap();
        assert_eq!(
            first.start_ts, 0,
            "first mark must be recovered from replay"
        );
    }

    #[test]
    fn debounce_merges_short_dropout() {
        // A 3-hop dropout (8 ms < 12 ms debounce) inside a 60-hop mark must
        // yield ONE mark of ~60 hops, not two. SPEC §3.3.
        let mut segs = vec![(1.0f32, 30u32), (0.01, 30)]; // several clean cycles first
        for _ in 0..8 {
            segs.push((1.0, 30));
            segs.push((0.01, 30));
        }
        segs.push((1.0, 28));
        segs.push((0.01, 3)); // the dropout
        segs.push((1.0, 29));
        segs.push((0.01, 40));
        let runs = run_segments(&segs);
        let big = runs.iter().filter(|r| r.mark && r.hops >= 55).count();
        assert_eq!(big, 1, "dropout must merge into one long mark: {runs:?}");
    }

    /// Codex review on PR #154, round 8: a confirmed run (past its own
    /// debounce check) sits in `held` for one further polarity flip
    /// before it reaches `on_run` live. `take_held` must surface it
    /// directly, without disturbing whatever's still accumulating in
    /// `open`.
    #[test]
    fn take_held_merges_a_short_sub_debounce_open_into_the_held_run() {
        let mut d = Demod::new(DemodConfig::default());
        let mut ts = 0u64;
        // Warm up clean alternating cycles first (same pattern as
        // clean_keying_yields_alternating_runs) so thresholds are
        // established.
        for _ in 0..10 {
            for _ in 0..30 {
                d.push(1.0, ts);
                ts += 256;
            }
            for _ in 0..30 {
                d.push(0.01, ts);
                ts += 256;
            }
        }
        // A fresh, long mark -- confirmed once it flips.
        for _ in 0..30 {
            d.push(1.0, ts);
            ts += 256;
        }
        // One flip: the mark above moves into `held`; a fresh 1-hop space
        // becomes `open` -- well under debounce_hops, ordinary debounce
        // noise riding on the held mark's trailing edge (round 9).
        d.push(0.01, ts);

        let held = d.take_held();
        assert!(
            matches!(held, Some(r) if r.mark && r.hops >= 26),
            "held should merge in the short open space's 1 hop on top of \
             the confirmed ~30-hop mark, got {held:?}"
        );
        assert_eq!(
            d.open_space_hops(),
            None,
            "the short open space's duration was consumed into the merge -- \
             open must be cleared, not left dangling"
        );
    }

    /// Codex review on PR #154, round 9: unlike a short sub-debounce
    /// reversal (merged in above), an `open` run that has ALREADY reached
    /// its own `debounce_hops` confirmation is a genuinely new, separate
    /// run -- not noise -- and `take_held` must never resolve it.
    #[test]
    fn take_held_leaves_an_already_confirmed_open_run_untouched() {
        let mut d = Demod::new(DemodConfig::default());
        let mut ts = 0u64;
        for _ in 0..10 {
            for _ in 0..30 {
                d.push(1.0, ts);
                ts += 256;
            }
            for _ in 0..30 {
                d.push(0.01, ts);
                ts += 256;
            }
        }
        for _ in 0..30 {
            d.push(1.0, ts); // fresh mark, confirmed once it flips
            ts += 256;
        }
        // Flip into a space, then keep feeding it well past debounce_hops
        // -- this space is now itself a genuinely confirmed, separate run.
        for _ in 0..30 {
            d.push(0.01, ts);
            ts += 256;
        }

        let held = d.take_held();
        assert!(
            matches!(held, Some(r) if r.mark && (25..=31).contains(&r.hops)),
            "held must report the original mark's own duration, unmerged, got {held:?}"
        );
        assert_eq!(
            d.open_space_hops(),
            Some(30),
            "an already-confirmed open run must be left untouched, not resolved"
        );
    }

    #[test]
    fn carrier_never_inits() {
        // Constant level: E_hi/E_lo < 2 -> pre-decode forever, no runs. SPEC §3.2.
        let runs = run_segments(&[(0.5, 3000)]);
        assert!(runs.is_empty(), "carrier must not produce runs: {runs:?}");
    }

    #[test]
    fn open_space_is_queryable_for_flush() {
        let mut d = Demod::new(DemodConfig::default());
        let mut ts = 0u64;
        for _ in 0..5 {
            for _ in 0..30 {
                d.push(1.0, ts);
                ts += 256;
            }
            for _ in 0..30 {
                d.push(0.01, ts);
                ts += 256;
            }
        }
        // Now a long open space:
        for _ in 0..100 {
            d.push(0.01, ts);
            ts += 256;
        }
        let h = d.open_space_hops().expect("open space");
        assert!(h >= 90, "open space {h} hops");
        assert!(d.open_space_start_ts().is_some());
    }

    #[test]
    fn snr_estimate_reasonable() {
        let mut d = Demod::new(DemodConfig::default());
        let mut ts = 0u64;
        for _ in 0..20 {
            for _ in 0..30 {
                d.push(1.0, ts);
                ts += 256;
            }
            for _ in 0..30 {
                d.push(0.02, ts); // rails ratio 50 => ~34 dB channel SNR
                ts += 256;
            }
        }
        let snr = d.snr_2500_db().unwrap();
        // 20*log10(50) - 14.3 = 34.0 - 14.3 = 19.7, with EMA settling slack
        assert!((10.0..30.0).contains(&snr), "snr {snr}");
    }

    /// MAN-103 mechanism gate: the old `T = sqrt(E_hi*E_lo)` geometric-mean
    /// threshold sat closer to `E_lo` as keying depth (SNR) grew, so a
    /// rising edge only had to climb a small fraction of the amplitude
    /// range while a falling edge had to decay nearly all the way back down
    /// -- inflating every measured mark, worse at higher depth and wider
    /// transition width (i.e. worse near a channel edge, where the
    /// recovered envelope's rise/fall is slower). The additive band about
    /// the linear-amplitude midpoint (D3) must recover the envelope's true
    /// 50%-crossing mark duration regardless of depth: within ±1 hop for
    /// ramps of up to 6 hops. The 12-hop ramp is a degenerate triangular
    /// pulse (no flat top); MAN-213's fade-tolerant geometric-mean rail
    /// split lets its transition samples pull `E_hi` slightly low, a
    /// measured +2..+3 hop residual bounded here to `0..=3`. Feeds a
    /// synthetic, noiseless, exactly symmetric raised-cosine keyed envelope
    /// and checks the measured mark against the analytically known
    /// 50%-crossing duration -- see
    /// docs/DECISIONS/2026-09-07-man103-keying-edge-placement.md for the
    /// before/after bias tables this test pins, and
    /// docs/DECISIONS/2026-10-05-man213-fade-tracking-keying-rails.md for
    /// the MAN-213 edge-bias table.
    #[test]
    fn keying_edge_placement_is_unbiased_across_depth_and_ramp() {
        const ON_HOPS: u32 = 24;
        const OFF_HOPS: u32 = 24;
        const CYCLES: u32 = 50;
        const SKIP_MARKS: usize = 15; // let rails settle past init transients

        for &depth_db in &[12.0f32, 20.0, 30.0, 40.0] {
            for &ramp_hops in &[2u32, 6, 12] {
                let e_hi = 1.0f32;
                let e_lo = e_hi * 10f32.powf(-depth_db / 20.0);
                let rise = ramp_hops.min(ON_HOPS / 2);
                let true_mark_hops = ON_HOPS - rise;

                let mut d = Demod::new(DemodConfig::default());
                let mut ts = 0u64;
                let mut marks: Vec<u32> = Vec::new();
                for _ in 0..CYCLES {
                    for h in 0..ON_HOPS {
                        let up = if h < rise {
                            0.5 * (1.0 - (std::f32::consts::PI * h as f32 / rise as f32).cos())
                        } else {
                            1.0
                        };
                        let t_rem = ON_HOPS - h;
                        let down = if t_rem < rise {
                            0.5 * (1.0 - (std::f32::consts::PI * t_rem as f32 / rise as f32).cos())
                        } else {
                            1.0
                        };
                        let level = e_lo + up.min(down) * (e_hi - e_lo);
                        for r in d.push(level, ts) {
                            if r.mark {
                                marks.push(r.hops);
                            }
                        }
                        ts += 256;
                    }
                    for _ in 0..OFF_HOPS {
                        for r in d.push(e_lo, ts) {
                            if r.mark {
                                marks.push(r.hops);
                            }
                        }
                        ts += 256;
                    }
                }
                for r in d.finish() {
                    if r.mark {
                        marks.push(r.hops);
                    }
                }

                let steady: Vec<u32> = marks.into_iter().skip(SKIP_MARKS).collect();
                assert!(
                    !steady.is_empty(),
                    "no steady-state marks at depth {depth_db} dB ramp {ramp_hops}"
                );
                for &m in &steady {
                    let bias = m as i64 - true_mark_hops as i64;
                    let ok = if ramp_hops <= 6 {
                        bias.abs() <= 1
                    } else {
                        (0..=3).contains(&bias)
                    };
                    assert!(
                        ok,
                        "depth {depth_db} dB ramp {ramp_hops} hops: measured mark {m} hops, \
                         true 50%-crossing mark {true_mark_hops} hops, bias {bias}"
                    );
                }
            }
        }
    }

    /// MAN-213 Scenario 1: a mark that fades to half its pre-fade amplitude
    /// must pull `E_hi` down to the new level and stay keyed, not stall the
    /// rail at its pre-fade value and vanish inside the decision band.
    #[test]
    fn faded_mark_rail_tracks_down_and_stays_keyed() {
        let mut d = Demod::new(DemodConfig::default());
        let db = d.debounce_hops;
        let mut ts = 0u64;
        let mut runs = Vec::new();
        let mut feed = |d: &mut Demod, level: f32, hops: u32, runs: &mut Vec<Run>| {
            for _ in 0..hops {
                runs.extend(d.push(level, ts));
                ts += 256;
            }
        };
        for _ in 0..30 {
            feed(&mut d, 1.0, 30, &mut runs);
            feed(&mut d, 0.02, 30, &mut runs);
        }
        assert!((d.e_hi - 1.0).abs() < 0.05, "warm-up e_hi {}", d.e_hi);
        // Runs are emitted one confirmation late, so select by timestamp.
        let fade_start_ts = 30 * 60 * 256;
        // 2 * debounce_hops into the fade, the rail has re-anchored and the
        // key is down.
        feed(&mut d, 0.5, 2 * db, &mut runs);
        assert!(d.key_down, "faded mark never keyed down (e_hi {})", d.e_hi);
        feed(&mut d, 0.5, 60 - 2 * db, &mut runs);
        assert!((d.e_hi - 0.5).abs() < 0.05, "e_hi stalled at {}", d.e_hi);
        feed(&mut d, 0.02, 30, &mut runs);
        for _ in 0..5 {
            feed(&mut d, 0.5, 30, &mut runs);
            feed(&mut d, 0.02, 30, &mut runs);
        }
        runs.extend(d.finish());
        let marks: Vec<u32> = runs
            .iter()
            .filter(|r| r.mark && r.start_ts >= fade_start_ts)
            .map(|r| r.hops)
            .collect();
        assert_eq!(marks.len(), 6, "faded marks lost or split: {marks:?}");
        assert!(marks[0] >= 60 - db, "first faded mark {marks:?}");
        for &m in &marks[1..] {
            assert!(m.abs_diff(30) <= 1, "faded mark length {marks:?}");
        }
    }

    /// MAN-619: with `tau_hi_decay_ms` set, `E_hi` rises with the (dit-
    /// tracked) attack alpha and falls with the slower, fixed decay alpha;
    /// with it unset the rail stays symmetric -- a downward step moves
    /// `E_hi` by exactly the alpha an upward step would, so the default
    /// decode is bit-identical to the pre-MAN-619 behaviour.
    #[test]
    fn rail_falls_slowly_and_rises_fast() {
        fn warm_up(d: &mut Demod) {
            let mut ts = 0u64;
            for _ in 0..30 {
                for _ in 0..30 {
                    d.push(1.0, ts);
                    ts += 256;
                }
                for _ in 0..30 {
                    d.push(0.02, ts);
                    ts += 256;
                }
            }
        }

        // Unset (the default): one hop down from a settled rail moves E_hi
        // by the symmetric attack alpha -- the same alpha a hop up uses.
        let mut d = Demod::new(DemodConfig::default());
        warm_up(&mut d);
        assert!((d.e_hi - 1.0).abs() < 0.05, "warm-up e_hi {}", d.e_hi);
        let h = d.e_hi;
        d.push(0.5, 0);
        let alpha = alpha_from_tau_ms(DemodConfig::default().tau_hi_init_ms);
        let expected = h + alpha * (0.5 - h);
        assert!(
            (d.e_hi - expected).abs() < 1e-6,
            "unset decay must keep the symmetric alpha: e_hi {} vs expected {expected}",
            d.e_hi
        );

        // Set: a hop down moves E_hi by the small decay alpha only, a hop
        // up by the full attack alpha.
        let mut d = Demod::new(DemodConfig {
            tau_hi_decay_ms: Some(3000.0),
            ..DemodConfig::default()
        });
        warm_up(&mut d);
        assert!((d.e_hi - 1.0).abs() < 0.05, "warm-up e_hi {}", d.e_hi);
        let h = d.e_hi;
        d.push(0.5, 0);
        let decay = alpha_from_tau_ms(3000.0);
        let expected = h + decay * (0.5 - h);
        assert!(
            (d.e_hi - expected).abs() < 1e-6,
            "down-step must use the decay alpha: e_hi {} vs expected {expected}",
            d.e_hi
        );
        assert!(
            (d.e_hi - h).abs() < 0.01,
            "a 3000 ms decay barely moves the rail in one hop: {} -> {}",
            h,
            d.e_hi
        );

        let mut d = Demod::new(DemodConfig {
            tau_hi_decay_ms: Some(3000.0),
            ..DemodConfig::default()
        });
        warm_up(&mut d);
        let h = d.e_hi;
        d.push(2.0, 0);
        let expected = h + alpha * (2.0 - h);
        assert!(
            (d.e_hi - expected).abs() < 1e-6,
            "up-step must use the attack alpha: e_hi {} vs expected {expected}",
            d.e_hi
        );
        assert!((d.e_hi - h).abs() > 0.01, "up-step must move fast");
        assert!(decay < alpha / 10.0, "decay alpha must be far slower");
    }

    /// MAN-213 review: with `debounce_ms` rounding to 0 hops the fade
    /// re-anchor must still need one in-zone sample, never divide an empty
    /// run (`0/0` NaN would freeze the key and silence the track).
    #[test]
    fn zero_debounce_does_not_poison_e_hi() {
        let mut d = Demod::new(DemodConfig {
            debounce_ms: 0.0,
            ..DemodConfig::default()
        });
        assert_eq!(d.debounce_hops, 0);
        let mut ts = 0u64;
        let mut marks = 0;
        for level in [1.0f32, 0.02, 0.5, 0.02].iter().cycle().take(4 * 40) {
            for _ in 0..30 {
                marks += d.push(*level, ts).iter().filter(|r| r.mark).count();
                ts += 256;
            }
        }
        assert!(d.e_hi.is_finite(), "e_hi {}", d.e_hi);
        assert!(marks > 0, "no marks emitted");
    }

    /// MAN-820: a confirmed space that absorbs a short key-down records the
    /// first one (its lead and length) under the space's start, the runs
    /// stay the debounce's, a later absorbed mark in the same space does not
    /// replace the record, and a continuity break clears it.
    #[test]
    fn a_space_records_the_first_short_mark_it_absorbs() {
        let mut d = Demod::new(DemodConfig::default());
        assert_eq!(d.debounce_hops(), 5);
        let mut ts = 0u64;
        let mut runs = Vec::new();
        let mut feed = |d: &mut Demod, runs: &mut Vec<Run>, level: f32, hops: u32| -> u64 {
            let start = ts;
            for _ in 0..hops {
                runs.extend(d.push(level, ts));
                ts += 256;
            }
            start
        };
        for _ in 0..20 {
            feed(&mut d, &mut runs, 1.0, 30);
            feed(&mut d, &mut runs, 0.01, 30);
        }
        feed(&mut d, &mut runs, 1.0, 30);
        let space = feed(&mut d, &mut runs, 0.01, 10);
        feed(&mut d, &mut runs, 1.0, 4);
        feed(&mut d, &mut runs, 0.01, 12);
        feed(&mut d, &mut runs, 1.0, 3);
        feed(&mut d, &mut runs, 0.01, 30);
        let absorbed = d.absorbed_mark(space).expect("the 4-hop mark is recorded");
        assert_eq!(absorbed.lead_hops, 10);
        assert_eq!(absorbed.mark_hops, 4);
        assert_eq!(d.absorbed_mark(space + 256), None);
        runs.clear();
        feed(&mut d, &mut runs, 1.0, 30);
        feed(&mut d, &mut runs, 0.01, 30);
        let merged = runs
            .iter()
            .find(|r| r.start_ts == space)
            .expect("the merged space is emitted");
        assert!(!merged.mark);
        assert_eq!(merged.hops, 10 + 4 + 12 + 3 + 30);
        d.break_continuity();
        assert_eq!(d.absorbed_mark(space), None);
    }
}
