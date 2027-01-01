//! Track lifecycle state machine (SPEC §2.4) and adjacent-channel ownership
//! (SPEC §2.5), driving the decoder pool. This task covers only the
//! single-channel FSM in isolation; `TrackManager` (Task 5) wires it to
//! real per-channel floor/gate state and multi-channel ownership.

/// SPEC §9 `[detector]` table, plus ARCHITECTURE §4's track cap (not in the
/// literal SPEC table -- see the plan's Global Constraints).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DetectorConfig {
    /// Rise threshold in dB SNR. **Deviation from SPEC §9's literal 6.0 dB
    /// default (see `impl Default`).**
    pub on_snr_db: f32,
    /// Two dit-scale integration lengths, each in 1..=375 hops.
    pub integrator_hops: [u16; 2],
    /// SPEC §9: off (drop) threshold in dB SNR.
    pub off_snr_db: f32,
    /// SPEC §2.3/§2.4: rise sustained this many hops (~50ms) before CANDIDATE -> ACTIVE.
    pub confirm_hops: u64,
    /// SPEC §2.3/§2.4: drop sustained this many hops (5000ms) before ACTIVE/HANG -> CLOSED,
    /// or, for a track that decoded a character while qualified and
    /// `reacquire_hops > 0`, HANG -> DORMANT (MAN-108).
    pub hang_hops: u64,
    /// SPEC §2.4: no character emitted for this many hops (30000ms) -> CLOSED (garbage collect).
    pub gc_hops: u64,
    /// SPEC §2.2: track creation inhibited for this many hops (25ms) after
    /// the first real (non-pre-roll) hop. MAN-115: was 750 (2000ms).
    pub warmup_hops: u64,
    /// ARCHITECTURE §4 (not SPEC §9): max concurrent ACTIVE tracks.
    pub track_cap: usize,
    /// Not in SPEC §9. MAN-171: a channel whose track just closed
    /// `CloseReason::Silent` (ACTIVE/HANG for `gc_hops` with zero characters
    /// decoded) is barred from spawning a new CANDIDATE for this many hops.
    /// SPEC §2.2's neighborhood-floor clamp (`Track::effective_floor_db`)
    /// deliberately never lets a channel's own quantile raise its
    /// detection threshold by more than 3 dB relative to its neighbors --
    /// correct for a real parked carrier, but it also means a genuinely
    /// stationary, unmodulated interferer (an SDR/USB clock-harmonic
    /// "birdie": confirmed on real RSP1B hardware during MAN-171's
    /// investigation, an fs-independent comb at every exact 8 kHz RF
    /// multiple) keeps satisfying `rise` forever -- `gate.rise[k]` never
    /// clears just because a track already tried and failed to decode it.
    /// Without this cooldown, such a channel spawns, promotes, runs
    /// `gc_hops` with no `CharDecoded`, closes `Silent`, and immediately
    /// re-spawns on the very next hop -- forever, for the life of the
    /// process (measured live: 53% of all `TrackPromoted` events over a
    /// real 90 s RSP1B capture landed within 100 Hz of an exact-8kHz-
    /// multiple channel, each grid point promoting 2-3 times). Silent is
    /// the only `CloseReason` this applies to: `Unconfirmed` never
    /// allocated a decoder at all, `HangExpired`/`Merged`/`Evicted` all
    /// have other, more direct explanations (a real observed RF gap, or
    /// track-manager bookkeeping) that don't imply "this channel is a
    /// standing artifact."
    pub silent_respawn_cooldown_hops: u64,
    /// MAN-314 (SPEC §2.6): recognise two-tone FSK (RTTY) signals and
    /// start no CW track on them or their keying sidebands once marked.
    /// `false` restores the pre-MAN-314 behaviour exactly.
    pub rtty_filter: bool,
    /// MAN-314: how long an FSK signal must last before it is marked as
    /// RTTY, in hops. The detector works in whole 375-hop blocks
    /// (`rtty_dwell_hops / manta_dsp::fsk::BLOCK_HOPS`).
    pub rtty_dwell_hops: u64,
    /// MAN-313 (SPEC §2.8): a newly promoted track leases a decoder and
    /// emits `TrackPromoted` only once it shows CW keying; speech, noise-like
    /// wideband data and swept carriers never qualify, and a qualified track
    /// that stops keying closes `Unkeyed`. `false` restores the pre-MAN-313
    /// behaviour exactly.
    pub non_cw_filter: bool,
    /// Skip common HF FT8, FT4, WSPR and JS8 dial-to-dial+3000 Hz windows
    /// when starting tracks. Uses raw channel RF centers; restart required.
    pub digital_window_filter: bool,
    /// MAN-613: cap a track's decoder input at its pre-edge level while a
    /// neighbour at least `NEIGHBOUR_EDGE_MARGIN_DB` stronger, within
    /// `NEIGHBOUR_EDGE_CH` channels, keys, so the neighbour's keying
    /// splatter is not read as marks. Adds `NEIGHBOUR_MASK_BACK_HOPS` of
    /// decoder latency. Restart required.
    pub neighbour_mask: bool,
    /// MAN-313: with `non_cw_filter` on, both how long a promoted track may
    /// take to qualify as keyed CW (else it closes `NotCw`) and how long a
    /// qualified track may stay key-down with no keying, no decoded
    /// character and no callsign read (else it closes `Unkeyed`), in hops.
    pub unkeyed_close_hops: u64,
    /// MAN-108 (SPEC §2.4): after `hang_hops`, how long a track that decoded
    /// a character while qualified stays DORMANT -- no decoder, identity,
    /// centroid and ownership kept -- waiting to re-acquire its signal. 0
    /// restores the pre-MAN-108 close at `hang_hops` exactly.
    pub reacquire_hops: u64,
    /// MAN-312 (SPEC §2.7): what a band-wide static crash does to track
    /// starts and to running tracks' decoder input. Not in SPEC §9's
    /// original table; `[detector].crash_filter`.
    pub crash_filter: CrashFilter,
    /// MAN-273: DC/Nyquist spawn guard in Hz, both rims: no track spawns on
    /// a channel whose centre lies within this many Hz of DC or of
    /// Nyquist. Not in SPEC §9's table and not operator-settable -- a
    /// property of the source's analytic-signal construction, declared via
    /// `IqSource::analytic_guard_hz` and raised (never lowered) to
    /// `max(configured, source)` in `listen`. 0.0 restores the
    /// pre-MAN-273 behaviour bit-identically.
    pub guard_hz: f64,
}

/// MAN-312 (SPEC §2.7): `[detector].crash_filter`. A crash (at least three
/// quarters of the passband's channels lifted 3 dB or more for 8 ms or
/// more) is detected and counted in every mode; the mode only picks what
/// `TrackManager` does about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CrashFilter {
    /// No track starts on a crash, and running tracks' decoders are held at
    /// their pre-onset input for its first `CRASH_HOLD_MAX_HOPS` hops.
    #[default]
    Full,
    /// No track starts on a crash; running tracks decode it as received.
    StartsOnly,
    /// No filtering: the event stream equals an inactive detector's.
    Off,
}

impl std::str::FromStr for CrashFilter {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "full" => Ok(CrashFilter::Full),
            "starts-only" => Ok(CrashFilter::StartsOnly),
            "off" => Ok(CrashFilter::Off),
            other => Err(format!(
                "unknown crash_filter `{other}`, expected one of `full`, `starts-only`, `off`"
            )),
        }
    }
}

/// MAN-109: the EMA rise path never goes below the 12 dB the old false-track
/// measurements pinned, whatever `on_snr_db` the two-look path uses.
pub const EMA_RISE_MIN_SNR_DB: f32 = 12.0;

impl Default for DetectorConfig {
    /// MAN-109 adds rise from two disjoint linear-power windows. Default
    /// windows are 38 hops at 11.5 dB over the quantile floor. The old EMA
    /// rise stays ORed in at no less than 12 dB (`EMA_RISE_MIN_SNR_DB`), so
    /// a strong onset still rises on its first hops, and confirmation
    /// stays 19 consecutive rise hops (SPEC §2.3/§2.4).
    /// The old 12 dB/19-hop EMA rule suppressed the 298 noise tracks seen
    /// at 6 dB, but its correlated looks limited weak-signal detection.
    /// MAN-166 found V10 Farnsworth bootstrap sensitive to promotion time,
    /// which is why the EMA path and its 19-hop confirmation are kept.
    /// See docs/DECISIONS/2026-10-30-man109-dit-scale-two-look-detector.md.
    ///
    /// **`track_cap` deviates from its prior 500** (ARCHITECTURE §4, not a
    /// SPEC value), raised to 1200, same MAN-166 decision doc. 500 was
    /// never stress-tested against real contest-band signal density: on
    /// the B2 recording it was pinned at its ceiling for the *entire* 15
    /// minutes, forcing 71,149 `evicted` closes (cap pressure alone --
    /// `evict_over_cap()` fires only when `tracks.len() > cap`) as real,
    /// confirmed signals were killed purely to make room for competitors.
    /// `merged` (52,330 closes, `merge_converged()`'s independent
    /// frequency-proximity convergence, SPEC §2.5, always run before
    /// `evict_over_cap()` in `step_hop`) is a *separate* mechanism, not
    /// cap pressure -- the decision doc's own uncapped experiment shows
    /// `merged` closes actually *rose* (52,330 -> 56,739) when the cap was
    /// removed, the opposite of what cap pressure would predict (Codex
    /// review, PR #152, round 10 -- corrected an earlier version of this
    /// comment that conflated the two). Removing the cap entirely on that
    /// same recording measured real organic peak demand at 886 concurrent
    /// active tracks; 1200 keeps meaningful headroom above that without
    /// picking an arbitrarily huge number. (Any relationship to manta's
    /// Pi4 CPU-budget gate, MAN-18/MAN-49, is explicitly out of scope for
    /// this change -- see that decision doc.)
    ///
    /// **`warmup_hops` deviates from SPEC v1's 750 (2 s)**, cut to 9 hops
    /// (25 ms), MAN-115, measured and pinned in
    /// `docs/DECISIONS/2026-10-11-man115-startup-latency.md`. The 2 s
    /// inhibit existed because the floor was garbage early on, and almost
    /// all of that garbage was the channelizer's zero pre-roll: hop 0 is an
    /// all-zero window (-200 dB) and hops 1-31 are partial, and a young
    /// ring's lower quartile is its minimum, so the floor sat near -140 dB
    /// (395 bogus V1 promotions at 0 ms, 391 of them inside the pre-roll).
    /// `TrackManager::skip_preroll_hops` now keeps the pre-roll out of the
    /// floor, and `FloorBank`'s 1 s block-median seed keeps a 1-4 entry
    /// ring from reading a single low chi-squared draw as the floor (0
    /// bogus promotions over 250 pure-noise seeds x 4 s at 0 ms). With
    /// both, the warm-up only has to cover the gate EMA's own first hops.
    /// 9 hops rather than 0: three golden asserts (V8w's 0-bogus, V1's
    /// 10 Hz frequency read and `spots.rs`'s report/spot frequency
    /// agreement) are single draws that move with the hop a track promotes
    /// on, and 25 ms is the value measured to clear all three; 0 ms turns
    /// V8w's garbled fading W8WLR decode into a bogus `<call> T` Beacon
    /// spot. `warmup_ms = 2000` restores the old behaviour.
    ///
    /// **`reacquire_hops` is new with MAN-108** (SPEC §2.4, not in SPEC
    /// v1's §9 table): 3750 hops = 10 s of DORMANT after the 5 s hang for a
    /// track that has decoded a character, so a Watterson-faded signal
    /// keeps one `track_id` instead of respawning per fade. A plain longer
    /// `hang_hops` was measured and rejected: it keeps one track but leaves
    /// a decoder that lost lock in the fade decoding at the wrong speed.
    /// 5 s left 2 of 18 fading scenes split; 10 s and 15 s left none. See
    /// `docs/DECISIONS/2026-10-17-man108-dormant-track-reacquisition.md`.
    /// `reacquire_ms = 0` restores the old behaviour.
    fn default() -> Self {
        DetectorConfig {
            on_snr_db: 11.5,
            integrator_hops: [38, 38],
            off_snr_db: 3.0,
            confirm_hops: 19,
            hang_hops: 1875,
            gc_hops: 11250,
            warmup_hops: 9,
            track_cap: 1200,
            // MAN-171: same order as `gc_hops` itself -- a channel that
            // stayed silent for the whole GC window earns an equally long
            // rest before it's trusted to spawn a fresh CANDIDATE. This
            // roughly halves a persistent artifact's promotion rate
            // (spawn -> gc_hops ACTIVE -> Silent -> cooldown -> repeat)
            // rather than eliminating it -- a channel could, in principle,
            // host a real signal again later, so this is a rate limit, not
            // a permanent denylist.
            silent_respawn_cooldown_hops: 11250,
            crash_filter: CrashFilter::Full,
            // MAN-314: on; 7500 hops = 20 s = 20 detector blocks.
            rtty_filter: true,
            rtty_dwell_hops: 7500,
            // MAN-313: on; 3750 hops = 10 s.
            non_cw_filter: true,
            digital_window_filter: true,
            neighbour_mask: false,
            unkeyed_close_hops: 3750,
            // MAN-108: 3750 hops = 10 s of DORMANT after the hang.
            reacquire_hops: 3750,
            // MAN-273: off; the live-audio source raises it.
            guard_hz: 0.0,
        }
    }
}

/// SPEC §2.4: track lifecycle state at any given hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LifecycleState {
    /// Initial state: rise threshold crossed, confirmation in progress.
    Candidate,
    /// Confirmed active: decoder allocated and decoding.
    Active,
    /// Waiting for recovery: drop threshold sustained, hang timer running.
    Hang,
    /// MAN-108 (SPEC §2.4): the hang timer expired on a track that decoded
    /// a character while qualified. No decoder; identity, centroid and
    /// ownership kept for `reacquire_hops`, waiting for the signal to come
    /// back on an owned channel.
    Dormant,
}

/// SPEC §2.4/§2.5: reason for track closure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseReason {
    Restricted,
    /// Rise never confirmed within `confirm_hops` (SPEC §2.4: CANDIDATE -> IDLE).
    Unconfirmed,
    /// Hang timer expired (SPEC §2.4: HANG -> CLOSED), or, MAN-108, the
    /// re-acquisition window of a DORMANT track did (DORMANT -> CLOSED).
    /// Both are an observed RF gap: `ClosureKind::SignalEnded`.
    HangExpired,
    /// No character emitted for `gc_hops` (SPEC §2.4: garbage collect).
    Silent,
    /// Converged with another track within 1.0 channel; this was the
    /// lower-SNR one (SPEC §2.5).
    Merged,
    /// Track cap exceeded; this was the lowest-current-SNR track
    /// (ARCHITECTURE §4).
    Evicted,
    /// MAN-314 (SPEC §2.6): the track sits on a marked RTTY signal's hard
    /// span.
    Rtty,
    /// MAN-313 (SPEC §2.8): the track never qualified as keyed CW within
    /// `unkeyed_close_hops` of promotion. It never held a decoder.
    NotCw,
    /// MAN-313 (SPEC §2.8): a qualified track stayed key-down for
    /// `unkeyed_close_hops` with no re-rise, no decoded character and no
    /// callsign read.
    Unkeyed,
}

/// MAN-199: how `Track::close` may finish a track's decoder. Only an
/// observed RF gap may resolve an open mark (PR #154 round 7, SPEC §5):
/// forcing a still-open run at a bookkeeping close was found to synthesize
/// a `T`, forming the exact `<call> T` Beacon pattern out of noise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseFlush {
    /// `TrackDecoder::finish`: hang expiry (round 8: a sustained observed
    /// RF gap), DORMANT entry, end of stream.
    Forced,
    /// `TrackDecoder::finish_speed_only`: every bookkeeping close (Silent,
    /// Unkeyed, NotCw, Rtty, Merged, Evicted, a discontinuity). Silent's own
    /// trigger (no character decoded) says nothing about whether the signal
    /// is still there (round 8).
    SpeedOnly,
}

impl CloseReason {
    /// MAN-199: the flush this close reason allows (see [`CloseFlush`]).
    fn flush(self) -> CloseFlush {
        match self {
            CloseReason::HangExpired => CloseFlush::Forced,
            _ => CloseFlush::SpeedOnly,
        }
    }
}

/// Per-`CloseReason` close counters (issue #26: SPEC §2.5 / ARCHITECTURE §4,
/// §8 both describe merges and evictions as "counted" -- this is that count.
/// Per-reason close counts, published through the lifecycle observer and /metrics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CloseCounts {
    pub restricted: u64,
    pub unconfirmed: u64,
    pub hang_expired: u64,
    pub silent: u64,
    pub merged: u64,
    pub evicted: u64,
    /// MAN-314: closed because the track sat on a marked RTTY signal.
    pub rtty: u64,
    /// MAN-313: closed because the track never qualified as keyed CW.
    pub not_cw: u64,
    /// MAN-313: closed because a qualified track stopped keying.
    pub unkeyed: u64,
    /// Hops spent holding leases by tracks closed NotCw or Unkeyed.
    pub false_lease_hops: u64,
    /// Tracks still open at plain source end or stop.
    pub source_end: u64,
    /// Tracks closed by outage teardown, including reconnect, stall and read error.
    pub reconnect: u64,
}

impl std::ops::Add for CloseCounts {
    type Output = Self;

    fn add(self, rhs: Self) -> Self {
        Self {
            restricted: self.restricted + rhs.restricted,
            unconfirmed: self.unconfirmed + rhs.unconfirmed,
            hang_expired: self.hang_expired + rhs.hang_expired,
            silent: self.silent + rhs.silent,
            merged: self.merged + rhs.merged,
            evicted: self.evicted + rhs.evicted,
            rtty: self.rtty + rhs.rtty,
            not_cw: self.not_cw + rhs.not_cw,
            unkeyed: self.unkeyed + rhs.unkeyed,
            false_lease_hops: self.false_lease_hops + rhs.false_lease_hops,
            source_end: self.source_end + rhs.source_end,
            reconnect: self.reconnect + rhs.reconnect,
        }
    }
}

impl CloseCounts {
    fn record(&mut self, reason: CloseReason) {
        match reason {
            CloseReason::Restricted => self.restricted += 1,
            CloseReason::Unconfirmed => self.unconfirmed += 1,
            CloseReason::HangExpired => self.hang_expired += 1,
            CloseReason::Silent => self.silent += 1,
            CloseReason::Merged => self.merged += 1,
            CloseReason::Evicted => self.evicted += 1,
            CloseReason::Rtty => self.rtty += 1,
            CloseReason::NotCw => self.not_cw += 1,
            CloseReason::Unkeyed => self.unkeyed += 1,
        }
    }
}

/// SPEC §2.4: event produced by a single-hop state transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LifecycleEvent {
    /// No state change this hop.
    None,
    /// CANDIDATE -> ACTIVE: lease a decoder from the pool.
    Promoted,
    /// MAN-108 (SPEC §2.4): HANG -> DORMANT this hop: flush and release the
    /// decoder, keep the track.
    Dormant,
    /// MAN-108 (SPEC §2.4): DORMANT -> ACTIVE this hop: lease a fresh
    /// decoder under the same `track_id`.
    Reacquired,
    /// Track closed: cease decoding and release resources.
    Closed(CloseReason),
}

/// One channel-slot's SPEC §2.4 state machine, driven one hop at a time.
/// `Lifecycle` itself has no notion of "channel" or "ownership" -- the
/// caller (`TrackManager`, Task 5) decides which channel feeds `on_hop`
/// each cycle.
pub(crate) struct Lifecycle {
    state: LifecycleState,
    confirm_count: u64,
    hang_count: u64,
    silent_count: u64,
    confirm_hops: u64,
    hang_hops: u64,
    gc_hops: u64,
    /// MAN-108: `DetectorConfig::reacquire_hops`.
    reacquire_hops: u64,
    /// MAN-108: latched once the track decodes a character while
    /// qualified; only such a track goes DORMANT instead of closing.
    reacquirable: bool,
    /// MAN-108: hops spent DORMANT so far.
    dormant_count: u64,
}

impl Lifecycle {
    /// A brand-new CANDIDATE, just born on a rise hop.
    pub(crate) fn new(cfg: &DetectorConfig) -> Self {
        Lifecycle {
            state: LifecycleState::Candidate,
            confirm_count: 1, // this hop's rise already counts as the first
            hang_count: 0,
            silent_count: 0,
            confirm_hops: cfg.confirm_hops,
            hang_hops: cfg.hang_hops,
            gc_hops: cfg.gc_hops,
            reacquire_hops: cfg.reacquire_hops,
            reacquirable: false,
            dormant_count: 0,
        }
    }

    /// MAN-108 (SPEC §2.4): latch this track as worth keeping through a
    /// fade. `TrackManager::process_hops` calls it when a qualified track
    /// decodes a character, batch-granular like `note_char_decoded`.
    pub(crate) fn set_reacquirable(&mut self) {
        self.reacquirable = true;
    }

    /// Query the current lifecycle state.
    // Temporary: no non-test reader yet -- `Track::state` (the only
    // present-day caller of this) is itself unused outside tests until a
    // later task filters/reports tracks by lifecycle state.
    #[allow(dead_code)]
    pub(crate) fn state(&self) -> LifecycleState {
        self.state
    }

    /// SPEC §2.4 GC-timer reset, driven by the *actual* decode result rather
    /// than a per-hop guess. `step_hop` advances the silent/GC counter every
    /// hop with `char_emitted = false`, because the decoder pool runs only
    /// *after* the whole hop batch -- so at hop time it cannot yet know
    /// whether a character was decoded. `TrackManager::process_hops` calls
    /// this once the batch's `CharDecoded` events are in hand, for every
    /// track that emitted one, keeping a continuously-decoding signal's GC
    /// timer from ever expiring. Without it the counter only ever climbs and
    /// every ACTIVE track is force-closed `CloseReason::Silent` after
    /// `gc_hops` (~30 s), fragmenting one continuous signal into a fresh
    /// track every 30 s.
    pub(crate) fn note_char_decoded(&mut self) {
        self.silent_count = 0;
    }

    /// MAN-312 + MAN-108 (SPEC §2.4/§2.7): one suppressed-crash hop for a
    /// DORMANT track. The gate's EMA is held through a static crash, so
    /// this hop's `rise` is not evidence the signal came back: the wake
    /// confirmation holds, neither advancing nor resetting, exactly as a
    /// CANDIDATE's confirm window freezes on the same hops. The expiry
    /// timer keeps aging -- a HANG track's hang timer runs on held hops
    /// too -- so a crash cannot stretch the re-acquisition window either.
    pub(crate) fn age_dormant(&mut self) -> LifecycleEvent {
        debug_assert_eq!(self.state, LifecycleState::Dormant);
        self.dormant_count += 1;
        if self.dormant_count >= self.reacquire_hops {
            return LifecycleEvent::Closed(CloseReason::HangExpired);
        }
        LifecycleEvent::None
    }

    /// Advance one hop. `rise`/`drop` are this hop's gate booleans for the
    /// channel currently feeding this track (its owned max-power channel,
    /// per SPEC §2.5). `char_emitted` marks whether a character was decoded
    /// this hop (drives the §2.4 GC timer; always pass `false` while
    /// CANDIDATE, since nothing is being decoded yet).
    pub(crate) fn on_hop(&mut self, rise: bool, drop: bool, char_emitted: bool) -> LifecycleEvent {
        match self.state {
            LifecycleState::Candidate => {
                if rise {
                    self.confirm_count += 1;
                    if self.confirm_count >= self.confirm_hops {
                        self.state = LifecycleState::Active;
                        return LifecycleEvent::Promoted;
                    }
                } else {
                    return LifecycleEvent::Closed(CloseReason::Unconfirmed);
                }
                LifecycleEvent::None
            }
            LifecycleState::Active => {
                if char_emitted {
                    self.silent_count = 0;
                } else {
                    self.silent_count += 1;
                    if self.silent_count >= self.gc_hops {
                        return LifecycleEvent::Closed(CloseReason::Silent);
                    }
                }
                if drop {
                    self.state = LifecycleState::Hang;
                    self.hang_count = 1;
                }
                LifecycleEvent::None
            }
            LifecycleState::Hang => {
                if char_emitted {
                    self.silent_count = 0;
                } else {
                    self.silent_count += 1;
                    if self.silent_count >= self.gc_hops {
                        return LifecycleEvent::Closed(CloseReason::Silent);
                    }
                }
                if rise {
                    self.state = LifecycleState::Active;
                    self.hang_count = 0;
                } else {
                    self.hang_count += 1;
                    if self.hang_count >= self.hang_hops {
                        // MAN-108: a track that has decoded keeps its
                        // identity through the fade instead of closing.
                        if self.reacquirable && self.reacquire_hops > 0 {
                            self.state = LifecycleState::Dormant;
                            self.dormant_count = 0;
                            self.confirm_count = 0;
                            return LifecycleEvent::Dormant;
                        }
                        return LifecycleEvent::Closed(CloseReason::HangExpired);
                    }
                }
                LifecycleEvent::None
            }
            // MAN-108 (SPEC §2.4): no decoder runs, so the GC timer holds.
            // Waking needs the same `confirm_hops` of sustained rise a
            // fresh CANDIDATE needs: the decoder is sensitive to the hop it
            // starts on (MAN-166), and a single-hop wake was measured to
            // lose word boundaries.
            LifecycleState::Dormant => {
                if rise {
                    self.confirm_count += 1;
                    if self.confirm_count >= self.confirm_hops {
                        self.state = LifecycleState::Active;
                        self.hang_count = 0;
                        self.silent_count = 0;
                        return LifecycleEvent::Reacquired;
                    }
                } else {
                    self.confirm_count = 0;
                }
                self.dormant_count += 1;
                if self.dormant_count >= self.reacquire_hops {
                    return LifecycleEvent::Closed(CloseReason::HangExpired);
                }
                LifecycleEvent::None
            }
        }
    }
}

use manta_decode::decoder::{DecodeConfig, Engine, TrackDecoder};
use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_dsp::channelizer::{
    interpolate_offset, odd_channel_sign_correction, phase_lag_product, phase_position, power_db,
    power_linear, HopOutput,
};
use manta_dsp::comod::CoModDetector;
use manta_dsp::crash::{CrashDetector, CRASH_MIN_HOPS};
use manta_dsp::floor::{FloorBank, Gate};
use manta_dsp::frontend::SteeredFrontend;
use manta_dsp::fsk::{FskDetector, BLOCK_HOPS as FSK_BLOCK_HOPS};
use manta_dsp::refine::{Refiner, GROUP_DELAY_HOPS};
use num_complex::Complex64;
use smallvec::{smallvec, SmallVec};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use crate::quality::DecodeQualityObserver;

mod neighbours;
use neighbours::CenterIndex;

/// `(amplitude, raw_power, spectral_ref_power, sample_ts, current_snr_db,
/// freq_hz, crash)` -- one `decoder_input`/refiner-backlog entry (MAN-194;
/// `current_snr_db` added for MAN-102 compatibility -- see `decoder_input`'s
/// doc comment; `freq_hz` is MAN-211's centroid of the hop at `sample_ts`,
/// captured per entry the same way; `crash` is MAN-312's hold flag, also
/// captured per entry, see `Track::queue_input`). Named to keep
/// `SmallVec<[DecoderInputEntry; 1]>` under clippy's `type_complexity`
/// threshold, which a bare tuple-in-a-SmallVec this wide trips.
type DecoderInputEntry = (f32, f32, Option<f32>, u64, f32, f64, bool);

/// MAN-199: how many recorded hops a newly leased decoder replays (171 ms
/// at 375 hops/s). The smallest depth that decoded the first character in
/// all 225 cases of the decision record's grid (48 missed one at 3 dB).
pub(crate) const LEAD_IN_HOPS: usize = 64;

/// One `Track::pending` entry: `(amplitude, raw_power, spectral_ref_power,
/// sample_ts, snr_db, freq_hz)`.
type PendingEntry = (f32, f32, Option<f32>, u64, f32, f64);

/// MAN-199: one lead-in entry, `(amplitude, raw_power, sample_ts)`.
type LeadInEntry = (f32, f32, u64);

/// MAN-30: the first sample a lead-in at calibrated `hz` may replay. `None`
/// when `hz` was already admitted before the last coverage change (or there
/// was none), so a continuously admitted track keeps its full lead-in.
fn cw_lead_in_floor(
    change: &Option<(u64, Option<std::sync::Arc<crate::cw_segments::Ranges>>)>,
    hz: f64,
) -> Option<u64> {
    match change {
        Some((at, previous)) if previous.as_ref().is_some_and(|r| !r.contains(hz)) => Some(*at),
        _ => None,
    }
}

/// MAN-199: why a requested hop is not in the [`HopHistory`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotRecorded {
    /// Before this segment's first recorded hop: stream start, pre-roll, or
    /// a segment rebuilt after a discontinuity.
    BeforeSegment,
    /// Before an unknown-length input gap (MAN-202); hops across it are not
    /// contiguous with these.
    BeforeInputGap,
    /// Older than the history keeps.
    Overwritten,
}

/// MAN-199: the history's answer for one hop index. "Not recorded" and
/// "not yet known" are different answers, so a hop that was never captured
/// is never confused with one that has not arrived. Production code checks
/// only the variant (`Track::build_lead_in`'s invariant); tests read the
/// payloads.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug)]
pub(crate) enum HopRecord<'a> {
    Recorded(&'a RecordedHop),
    NotRecorded(NotRecorded),
    /// Newer than the newest recorded hop: it has not arrived. Never read
    /// as silence.
    NotYetKnown,
}

/// MAN-199: one hop as `step_hop` saw it.
#[derive(Debug)]
pub(crate) struct RecordedHop {
    pub(crate) m: u64,
    pub(crate) sample_ts: u64,
    pub(crate) power: Vec<f32>,
    /// MAN-312: the decoder hold was on for this hop.
    pub(crate) hold: bool,
}

/// MAN-199: where a track's lead-in stopped short of the full depth.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeadInCut {
    /// No lead-in built yet, or the full depth was available.
    Full,
    /// The history did not reach back far enough, for this reason.
    NotRecorded(NotRecorded),
    /// A decoder on these channels already consumed the hops up to here.
    AlreadyFed(u64),
}

/// MAN-199: the last `capacity` hops `step_hop` saw, oldest first, in hop
/// order with no holes. Storage is recycled: `record` reuses the evicted
/// entry's buffer, so steady state does not allocate. Owned by the
/// per-segment `TrackManager`, so it starts empty after a discontinuity.
pub(crate) struct HopHistory {
    hops: VecDeque<RecordedHop>,
    capacity: usize,
    /// Why hops before the oldest are absent.
    before_oldest: NotRecorded,
}

impl HopHistory {
    pub(crate) fn new(capacity: usize) -> Self {
        HopHistory {
            hops: VecDeque::with_capacity(capacity),
            capacity,
            before_oldest: NotRecorded::BeforeSegment,
        }
    }

    /// Record hop `m`. Hops arrive in order; a recycled buffer takes the
    /// new spectrum when the history is full.
    pub(crate) fn record(&mut self, m: u64, sample_ts: u64, power: &[f32], hold: bool) {
        if self.capacity == 0 {
            self.before_oldest = NotRecorded::Overwritten;
            return;
        }
        let mut entry = if self.hops.len() >= self.capacity {
            self.before_oldest = NotRecorded::Overwritten;
            self.hops.pop_front().expect("full history has a front")
        } else {
            RecordedHop {
                m: 0,
                sample_ts: 0,
                power: Vec::with_capacity(power.len()),
                hold: false,
            }
        };
        entry.m = m;
        entry.sample_ts = sample_ts;
        entry.power.clear();
        entry.power.extend_from_slice(power);
        entry.hold = hold;
        self.hops.push_back(entry);
    }

    /// An unknown-length input gap (MAN-202): every recorded hop precedes
    /// it, so none may be replayed as contiguous with what follows.
    pub(crate) fn break_at_input_gap(&mut self) {
        self.hops.clear();
        self.before_oldest = NotRecorded::BeforeInputGap;
    }

    /// The record for hop `m`.
    pub(crate) fn get(&self, m: u64) -> HopRecord<'_> {
        match (self.hops.front(), self.hops.back()) {
            (Some(front), Some(back)) => {
                if m > back.m {
                    HopRecord::NotYetKnown
                } else if m < front.m {
                    HopRecord::NotRecorded(self.before_oldest)
                } else {
                    HopRecord::Recorded(&self.hops[(m - front.m) as usize])
                }
            }
            _ => HopRecord::NotRecorded(self.before_oldest),
        }
    }

    /// The last `depth` recorded hops older than `m`, oldest first, and the
    /// reason the history does not reach back `depth` hops if it does not.
    pub(crate) fn before(
        &self,
        m: u64,
        depth: usize,
    ) -> (impl Iterator<Item = &RecordedHop>, Option<NotRecorded>) {
        let older = self.hops.iter().take_while(|h| h.m < m).count();
        let start = older.saturating_sub(depth);
        let short = (older < depth).then_some(self.before_oldest);
        (self.hops.range(start..older), short)
    }
}

/// One tracked signal. Owns channels `{round(center)-1, round(center),
/// round(center)+1}` per SPEC §2.5; `center` is a live, per-hop EMA of the
/// fine-frequency-interpolated channel position (fast enough to follow
/// realistic drift, e.g. SPEC §7 V9's 50 Hz/min). `Track::freq_hz` also
/// reports this same EMA converted to absolute Hz (Task 9 remediation --
/// see that function's doc comment for why this deviates from SPEC §1.4's
/// literal lifetime-average formula).
pub(crate) struct Track {
    /// This track's stable identity (SPEC §5/§6), assigned once at birth by
    /// `TrackManager::spawn` and carried into every `DecoderEvent` it emits.
    // Temporary: no non-test reader of the field itself yet -- callers
    // identify a track by its `BTreeMap` key, not this field, until a later
    // task needs the id independent of that map.
    #[allow(dead_code)]
    pub(crate) id: u32,
    lifecycle: Lifecycle,
    /// Live, per-hop EMA of the fine-frequency channel position (see the
    /// struct doc above); drives `owned`/`select_channel` ownership.
    pub(crate) center: f64,
    /// This hop's SNR estimate for the track's selected channel (SPEC
    /// §2.5), used by `merge_converged`/`evict_over_cap` tie-breaks.
    pub(crate) current_snr_db: f32,
    /// MAN-102: running maximum of `current_snr_db` since this track's
    /// last `TrackMeta`, maintained by `drain_pool` (not `step_hop` --
    /// see `pending`'s doc comment: the reset must happen at the exact hop
    /// `TrackMeta` is emitted, which `step_hop` cannot know in advance).
    /// `TrackMeta` fires once per 375 hops at an arbitrary phase of the
    /// keying, and `current_snr_db` is a 40 ms EMA that decays to the floor
    /// on every key-up -- sampling it instantaneously swings ~35 dB between
    /// key-down and key-up (measured; see the MAN-102 decision record). The
    /// peak over the interval is the settled key-down level, which is what
    /// RBN/CW Skimmer report.
    pub(crate) snr_peak_db: f32,
    /// The channel index this track first spawned on (SPEC §2.1); the
    /// anchor for `Track::freq_hz`'s absolute-Hz conversion.
    pub(crate) birth_channel: usize,
    /// The track's leased decoder, allocated on CANDIDATE -> ACTIVE
    /// promotion (SPEC §2.4/§5); `None` before promotion.
    decoder: Option<TrackDecoder>,
    /// `(amplitude, raw_power, spectral_ref_power, sample_ts,
    /// current_snr_db_at_that_hop, freq_hz)` queued this hop-batch by `step_hop`,
    /// drained once per `process_hops` call by `drain_pool` (ARCHITECTURE
    /// §10's decoder pool). `raw_power` is kept separate from `amplitude`
    /// (rather than derived as `amplitude * amplitude`) so the noise
    /// tracker always sees the tracked channel's real, full-bandwidth power
    /// even when `amplitude` is a narrowband-refined value (Codex review,
    /// PR #178) -- see `decoder_input`'s doc comment. `spectral_ref_power`
    /// (SPEC v2 §2.2's min-of-six-neighbors reference, linear) is computed
    /// by `step_hop` from `FloorBank`, not `decoder_input` (a `Track`
    /// method with no access to the floor bank, a `TrackManager` field) --
    /// always `Some` since `FloorBank` has a real value for every channel
    /// from construction onward (Codex review, PR #178: this was
    /// hard-coded `None` before, so `NoiseTracker`'s spectral-discounting
    /// branch never activated). The *raw* per-hop SNR (MAN-102) is queued,
    /// not a pre-computed peak: `drain_pool` walks a track's items in
    /// order, maintaining `snr_peak_db` and resetting it the instant that
    /// item's decoder push crosses a SPEC §5 reporting boundary
    /// (`hop_count() % META_INTERVAL_HOPS == 0`), so the window boundary
    /// lines up with the real report regardless of where a `process_hops`
    /// batch happens to end, and two boundaries inside one
    /// batch each get their own reset. (MAN-102 review round 1, findings
    /// 2/3: an earlier version paired a pre-accumulated peak here and
    /// reset it once per `drain_pool` call at batch end, which made the
    /// reported value depend on the caller's chunk size -- `decode_samples`
    /// uses 4096-sample chunks, `listen`/`soak_metrics` use their own --
    /// contradicting SPEC §6's determinism rule. Review round 2, finding 2:
    /// resetting only when `TrackMeta` actually emits left the window
    /// unbounded while `!Demod::running()`, so the reset now keys off the
    /// boundary itself, which fires every interval regardless.)
    /// `freq_hz` is the track's centroid at the hop the entry describes,
    /// set on the decoder before that entry's `push_hop` so `TrackMeta`
    /// pairs it with the same hop's `sample_ts` (MAN-211).
    /// MAN-117: `drain_pool` drains it in place and keeps its capacity up
    /// to `PENDING_RETAIN_ENTRIES`, so `queue_input` does not regrow it
    /// from zero every batch.
    pending: Vec<(f32, f32, Option<f32>, u64, f32, f64)>,
    /// MAN-202: unknown-length input gaps this track has yet to apply, as
    /// the `sample_ts` of the first post-gap hop (`TrackManager::note_input_gap`).
    /// The pending drains call `TrackDecoder::note_input_gap` before the
    /// first entry stamped at or after each one, so the gap lands at the
    /// same hop whatever the batch split or the decoder lease timing.
    input_gaps: VecDeque<u64>,
    /// MAN-199: recorded hops from before this track's promotion (or its
    /// DORMANT wake), oldest first, which its decoder replays ahead of
    /// `pending` through `TrackDecoder::push_lead_in_hop`. Kept apart from
    /// `pending` so MAN-313 qualification never counts its marks, and not
    /// counted in the decoder's report cadence.
    lead_in: Vec<LeadInEntry>,
    /// MAN-199: where the last lead-in stopped short of the full depth.
    #[cfg_attr(not(test), allow(dead_code))]
    lead_in_cut: LeadInCut,
    /// MAN-30: the uncalibrated frequency the coverage check admitted this
    /// track at (its spawn phase position), used until its own phase
    /// estimate is usable.
    cw_admitted_hz: Option<f64>,
    /// Set by `process_hops` once `drain_pool` has actually produced a
    /// `DecoderEvent` for this track. Distinct from `decoder.is_some()`:
    /// a track promoted and then merged/evicted within the *same*
    /// `process_hops` batch never gets a `drain_pool` pass before it's
    /// removed (that only runs once, after every hop in the batch), so it
    /// can have an allocated decoder yet have emitted nothing at all
    /// (MAN-19 review round 1). `TrackClosed` emission checks this, not
    /// decoder presence. Also set when an emitting merge loser names this
    /// track as its survivor (MAN-174): consumers may hold state for it
    /// from that moment, so it owes its own `TrackClosed`.
    has_emitted: bool,
    /// MAN-168 (SPEC v2 §3): this track's narrowband amplitude refiner,
    /// lazily constructed the first time `decoder_input` runs with
    /// `refine_bw_hz > 0.0`. `None` when refinement is disabled (the
    /// default) or not yet constructed.
    refiner: Option<Refiner>,
    steered: Option<SteeredFrontend>,
    /// The integer owned channel `refiner` was last fed from. A change
    /// here -- NOT a fractional `center` EMA nudge -- is what resets the
    /// refiner's FIR history/phase accumulator (SPEC v2 §3: "a change of
    /// c resets the FIR history"). Using the integer channel as the reset
    /// trigger, rather than every `center` update, keeps the reset-caused
    /// ramp-in transient (the FIR needs `GROUP_DELAY_HOPS * 2 + 1` hops to
    /// refill) rare -- it only fires on a real max-power-channel switch,
    /// not on continuous sub-channel drift.
    refiner_channel: Option<usize>,
    /// Real (non-zero-padded) hops fed to `refiner` since its last reset:
    /// `decoder_input` withholds any report at all until this reaches
    /// `GROUP_DELAY_HOPS` (there is no valid delayed observation before
    /// then), reports the raw magnitude of the due delayed hop while this
    /// is between `GROUP_DELAY_HOPS` and `TAPS`, and reports the FIR's own
    /// output once it reaches `TAPS` (the full window is real) -- see
    /// `decoder_input`'s doc comment for the complete MAN-194 protocol.
    /// Reset to 0 alongside `refiner.reset()`.
    refiner_hops_since_reset: u64,
    /// MAN-194: buffered-but-not-yet-reported `(raw_amp, raw_power,
    /// spectral_ref_power, sample_ts, current_snr_db, freq_hz, crash)`
    /// entries, oldest first, one pushed per
    /// hop fed to `refiner`. Holds at most `GROUP_DELAY_HOPS` entries at any
    /// instant once steady state is reached (one is popped the same hop one
    /// is pushed, from `refiner_hops_since_reset > GROUP_DELAY_HOPS` on).
    /// `spectral_ref_power` is captured PER ENTRY, at the instant the hop
    /// was actually observed (MAN-194 fix: local codex review found the old
    /// design -- one `spectral_ref_power` value applied uniformly to a
    /// whole drained burst by the caller, recomputed from whatever
    /// centroid happens to be current at pop/drain time -- corrupts
    /// `NoiseTracker`'s discounting for a reset-drained old channel's
    /// entries when the old and new channels' noise floors differ). Drained
    /// in full (see `drain_refiner_backlog`/`drain_refiner_into_pending`)
    /// whenever this track's refiner stops receiving new input: a channel
    /// reset (inside `decoder_input` itself), or a closure/end-of-stream
    /// (`TrackManager`, Task 3/4).
    refiner_backlog: VecDeque<DecoderInputEntry>,
    /// MAN-312 (SPEC §2.7): the last `CRASH_MIN_HOPS` crash-free
    /// `(amplitude, raw_power)` pairs queued for the decoder, oldest first.
    /// A crash is only declared after `CRASH_MIN_HOPS` lifted hops, so the
    /// front entry is the value from before the lift crossed the threshold:
    /// the one `queue_input` substitutes for every held crash entry.
    clean_hist: VecDeque<(f32, f32)>,
    /// MAN-613: the decoder-input delay line, the sample timestamps of
    /// recent neighbour edges, the newest marked hop's timestamp, the hop
    /// size in samples, and the last unmasked `(amplitude, raw_power)`.
    nh_ring: VecDeque<DecoderInputEntry>,
    nh_edges: VecDeque<u64>,
    nh_now_ts: u64,
    nh_hop_samples: u64,
    nh_last_clean: Option<(f32, f32)>,
    /// MAN-627: the adjacent-leakage limiter for the legacy raw decoder
    /// feed (see `AdjacentLimiter`).
    adj_limit: AdjacentLimiter,
    /// MAN-118: how much of this track's `TrackDecoder::garble_count` has
    /// already been added to the decode-quality observer, so each drain
    /// publishes only the new garbles. See `publish_garbles`.
    garbles_published: u32,
    /// MAN-313 (SPEC §2.8): keying evidence, created at promotion when
    /// `DetectorConfig::non_cw_filter` is on; `None` otherwise (and for a
    /// CANDIDATE).
    keying: Option<KeyingEvidence>,
    /// MAN-313: this promoted track qualified as keyed CW and holds a
    /// decoder. Set at promotion when the filter is off.
    qualified: bool,
    /// MAN-114 (SPEC §1.4): power-weighted EMA (`CENTER_EMA_ALPHA`) of
    /// absolute-frame lag-1 phase products (`phase_lag_product`) of the
    /// selected channel, fed by key-down hops at or above
    /// `FINE_FREQ_MIN_SNR_DB`; supplies frequency evidence for reporting and
    /// split admission. Individual gated products also steer the centroid. Zero until the first
    /// such hop. A merge survivor keeps its own (D5).
    phase_z: Complex64,
    /// MAN-112: ungated phase positions seen while CANDIDATE, for the
    /// isolated-promotion re-seed. Cleared at promotion.
    confirm_positions: Vec<f64>,
    envelope: VecDeque<(u64, f32)>,
    /// MAN-114 (Codex review, PR #346): `phase_z` before each of the last
    /// `CRASH_MIN_HOPS - 1` unsuppressed hops, oldest first. A crash is
    /// only declared on its `CRASH_MIN_HOPS`-th lifted hop, so on that hop
    /// the front entry is `phase_z` from before the lift began: the value
    /// `rollback_phase` restores, as `clean_hist` does for the decoder.
    phase_hist: VecDeque<Complex64>,
}

/// MAN-118: adds `decoder`'s garbles since the last call to `quality`, and
/// moves `published` up to match. A no-op without an observer.
fn publish_garbles(
    decoder: &TrackDecoder,
    published: &mut u32,
    quality: Option<&DecodeQualityObserver>,
) {
    if let Some(q) = quality {
        let total = decoder.garble_count;
        q.add_garbles(u64::from(total.saturating_sub(*published)));
        *published = total;
    }
}

/// MAN-118: one rail-ratio sample per track per SPEC §5 reporting interval
/// (1 Hz), on the hop `TrackMeta` fires on. Called after every queued hop's
/// `push_hop`, in `drain_pool` and `Track::close`'s flush, so a
/// boundary is sampled whichever path drains it. `None` before the rails
/// initialize and for engines without them records nothing. Without an
/// observer it returns before the boundary test, so those paths pay only
/// the `Option` check per hop.
fn sample_rail_ratio_at_boundary(decoder: &TrackDecoder, quality: Option<&DecodeQualityObserver>) {
    let Some(q) = quality else {
        return;
    };
    if !decoder
        .hop_count()
        .is_multiple_of(manta_decode::META_INTERVAL_HOPS)
    {
        return;
    }
    if let Some(ratio) = decoder.rail_ratio() {
        q.observe_rail_ratio(ratio);
    }
}

/// SPEC §1.1 f(k) mapping: signed channel offset from center, FFT bin order.
fn wrapped_channel_offset(k: usize, n_channels: usize) -> f64 {
    let half = n_channels as i64 / 2;
    let signed = ((k as i64 + half).rem_euclid(n_channels as i64)) - half;
    signed as f64
}

/// MAN-313 (SPEC §2.8): a keying cycle is an ACTIVE run of at most this
/// many hops (3 s at 375 hops/s), then HANG, then a re-rise.
pub const MAX_MARK_HOPS: u64 = 1125;
/// MAN-313: ACTIVE hops a track needs since the previous classifier
/// evaluation to qualify at this one.
pub const QUALIFY_MIN_ACTIVE_HOPS: u64 = 8;
/// MAN-313: key-down hops the frequency-slope fit needs.
pub const SLOPE_MIN_SAMPLES: u64 = 20;
/// MAN-313: the largest |frequency slope| over key-down hops a qualifying
/// track may show, in Hz/s. Rejects swept carriers.
pub const MAX_SWEEP_HZ_PER_S: f64 = 75.0;
/// MAN-313: the key-down hops must span at least this many hops.
pub const KEYDOWN_SPAN_MIN_HOPS: u64 = 150;
/// MAN-313: a key-down hop is non-flat when the strongest of the channels
/// two and three away differs from the track's channel by at least this
/// many dB (either way: a much louder neighbour is a different signal).
pub const ISO_DB: f64 = 6.0;
/// MAN-313: the fraction of key-down hops that must be non-flat.
pub const ISO_MIN_FRACTION: f64 = 0.5;
/// MAN-313: the most queued decoder inputs a track awaiting qualification
/// keeps (20 s of hops, twice the default `unkeyed_close_hops`, so the
/// default never reaches it). Only a raised `unkeyed_close_ms` can: the
/// oldest entries are then dropped, and a track that qualifies that late
/// is decoded from at most 20 s back.
pub const MAX_UNQUALIFIED_BACKLOG: usize = 7500;

/// MAN-117: `pending` capacity a decoding track keeps across batches, so
/// `queue_input` does not regrow it every batch. 64 entries cover every
/// batch up to 64 hops (`decode_samples` batches 8); a larger one-off
/// backlog (a MAN-313 qualification wait, a large live read) is released.
const PENDING_RETAIN_ENTRIES: usize = 64;
/// MAN-271 (SPEC §2.8 D′): the few debounced key-down runs ("keyed
/// marks") a short transmission must show inside its queued input to
/// qualify through rule D′. Measured to reject every swept-carrier track
/// while keeping all but two of 175 CW short evaluations -- see
/// docs/DECISIONS/2026-10-16-man271-short-transmission-decode.md.
pub const SHORT_MIN_MARKS: u64 = 3;
/// MAN-271 (SPEC §2.8 D′): hops a key-down or key-up run must last before
/// the keyed-marks counter counts it -- Demod's own run-debounce shape
/// (SPEC §3.2/§3.3), so "a mark" means what the decoder will see.
pub const SHORT_MARK_DEBOUNCE_HOPS: u32 = 4;
/// MAN-271 (SPEC §2.8 D′): the keyed-marks hysteresis half-band, as a
/// fraction of the Q10-Q90 rail gap.
pub const SHORT_HYST_FRAC: f32 = 0.15;
/// MAN-271 (SPEC §2.8 D′): the Q90/Q10 ratio the queued input must show
/// before any mark is counted at all -- flat (unkeyed) input has no marks.
pub const SHORT_MIN_KEYING_RATIO: f32 = 2.0;

/// MAN-372 research diagnostics: set `MANTA_MAN372_DIAG=1` to print each
/// classifier evaluation's hot runs, marked spans, and every unqualified
/// track's qualification gates to stderr.
fn man372_diag() -> bool {
    static DIAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DIAG.get_or_init(|| std::env::var("MANTA_MAN372_DIAG").is_ok())
}

/// MAN-271 (SPEC §2.8 D′): keyed marks in a track's queued post-promotion
/// input (`Track::pending`). MAN-199: it takes the queue, not the track,
/// so the lead-in is never read and replayed pre-promotion marks never help
/// a track qualify.
fn queued_keyed_marks(pending: &[PendingEntry]) -> u64 {
    keyed_marks(&pending.iter().map(|p| p.0).collect::<Vec<f32>>())
}

/// MAN-271 (SPEC §2.8 D′): count the debounced key-down runs ("keyed
/// marks") in a track's queued decoder input, with Demod-style relative
/// rails: nearest-rank Q90/Q10 quantiles over a copy (Q10 floored at
/// 1e-12), no count at all when `Q90 < SHORT_MIN_KEYING_RATIO * Q10`, a
/// midpoint threshold with ±`SHORT_HYST_FRAC` hysteresis, and
/// `SHORT_MARK_DEBOUNCE_HOPS` of debounce on both the key-down run that
/// starts a mark and the key-up run that must separate two marks. A pure
/// function of data the track already holds (`pending` is never drained
/// before qualification, so the count is chunk-size invariant), computed
/// with `total_cmp` so it is deterministic. A swept carrier crossing one
/// channel is one smooth bump and counts one; a real short CW message
/// counts its dits and dahs.
fn keyed_marks(amps: &[f32]) -> u64 {
    let n = amps.len();
    if n < 2 {
        return 0;
    }
    let mut sorted = amps.to_vec();
    let rank = |p: f32| ((p * n as f32).ceil() as usize).clamp(1, n) - 1;
    let (lo_i, hi_i) = (rank(0.10), rank(0.90));
    let _ = sorted.select_nth_unstable_by(lo_i, f32::total_cmp);
    let lo = sorted[lo_i].max(1e-12);
    let _ = sorted.select_nth_unstable_by(hi_i, f32::total_cmp);
    let hi = sorted[hi_i];
    if hi < SHORT_MIN_KEYING_RATIO * lo {
        return 0;
    }
    let mid = 0.5 * (hi + lo);
    let half = SHORT_HYST_FRAC * (hi - lo);
    let (mut down, mut run, mut marks, mut counted) = (false, 0u32, 0u64, false);
    for &a in amps {
        let now_down = if down {
            a >= mid - half
        } else {
            a > mid + half
        };
        if now_down == down {
            run += 1;
        } else {
            // A key-up run shorter than the debounce is a dip inside a
            // mark, not a gap between two marks.
            if now_down && run >= SHORT_MARK_DEBOUNCE_HOPS {
                counted = false;
            }
            down = now_down;
            run = 1;
        }
        if down && !counted && run >= SHORT_MARK_DEBOUNCE_HOPS {
            marks += 1;
            counted = true;
        }
    }
    marks
}

/// MAN-112: a channel within this many channels of the selected one that
/// is louder by at least `KEYDOWN_DOMINANCE_DB` means the selected channel
/// is reading another carrier's skirt or a swept carrier's filter ringing,
/// not this track's own key-down.
const KEYDOWN_DOMINANCE_CH: usize = 2;
/// MAN-112: see `KEYDOWN_DOMINANCE_CH`.
const KEYDOWN_DOMINANCE_DB: f64 = 10.0;
/// MAN-112: key-down evidence lies within this many dB of the track's
/// strongest key-down hop so far.
const KEYDOWN_LEVEL_SPAN_DB: f64 = 30.0;
/// MAN-112 (SPEC §2.8 D′): a key-down mark ends when the SNR stays this
/// many dB under the mark's own maximum, and the next starts when it stays
/// this many dB over the gap's minimum. Relative to the local extremes, so
/// a fast element gap that the channel filter keeps above `on_snr_db`
/// still separates two marks, and one loud onset sets no level for later
/// marks.
const KEYDOWN_MARK_SWING_DB: f64 = 10.0;

/// MAN-112 (SPEC §2.8): is `k` dominated by a nearby louder channel? Such a
/// hop is not keying evidence for the track on `k`: frequency-anchored
/// association keeps a swept carrier's track in place after the carrier
/// has moved on, and its edge channel keeps reading the departed carrier.
/// MAN-613: a neighbour channel's power must change by at
/// least this much within `NEIGHBOUR_EDGE_LOOKBACK` hops to count as a
/// keying edge.
const NEIGHBOUR_EDGE_DB: f64 = 10.0;
/// MAN-613: hops compared for a neighbour edge (a 5 ms raised-cosine edge
/// through the channelizer settles in about three 2.67 ms hops).
const NEIGHBOUR_EDGE_LOOKBACK: usize = 3;
/// MAN-613: the edge channel must peak at least this far above the
/// track's own channel for its clicks to matter.
const NEIGHBOUR_EDGE_MARGIN_DB: f64 = 15.0;
/// MAN-613: channels either side searched (2 x 93.75 Hz). 3 also fixed
/// the pair bench; 2 leaves 300 Hz neighbours, whose splatter is harmless,
/// unmasked.
const NEIGHBOUR_EDGE_CH: usize = 2;
/// MAN-613: hops masked after the last neighbour edge (the delay line's
/// lookback already covers the splatter; 0 measured best).
const NEIGHBOUR_HOLD_TAIL_HOPS: u64 = 0;
/// MAN-613: hops of decoder-input delay, all maskable by a later edge (a
/// falling edge's splatter led the neighbour's channel drop by ~5 hops).
const NEIGHBOUR_MASK_BACK_HOPS: u64 = 6;

/// MAN-627: a peer track counts as the one-channel neighbour when its
/// centre sits this many channels or more from both the target's guard
/// centre and its live centre. The lower bound excludes observations of
/// the target's own carrier.
const ADJ_LIMIT_MIN_CH: f64 = 0.55;
/// MAN-627: the far edge of that window. The guard centre keeps a +150 Hz
/// (1.6 channel) neighbour outside it even when the live centroid drifts
/// toward the neighbour.
const ADJ_LIMIT_MAX_CH: f64 = 1.35;
/// MAN-627: per-hop decay of the retained peer peak (375 Hz hop rate: a
/// time constant of about 0.9 s), so the peer's own key-up gaps and
/// keying edges still have a reference level.
const ADJ_LIMIT_PEAK_DECAY: f32 = 0.997;
/// MAN-627: the retained peak must exceed the decoder channel's floor
/// power by this linear factor (20 dB) before the limiter acts.
const ADJ_LIMIT_PEAK_OVER_FLOOR: f32 = 100.0;
/// MAN-627: the target's home-channel power must sit below this fraction
/// of the retained peak (about -14 dB) for the hop to count as leakage.
const ADJ_LIMIT_HOME_FRACTION: f32 = 0.04;
/// MAN-627 (Codex review, PR #748): unheld hops whose pre-update peak the
/// limiter remembers. A crash is declared on its `CRASH_MIN_HOPS`-th lifted
/// hop, so these are the lifted hops before it.
const ADJ_LIMIT_ONSET_HOPS: usize = CRASH_MIN_HOPS as usize - 1;

/// MAN-627: per-track state for the adjacent-leakage limiter on the legacy
/// raw decoder feed. A one-channel neighbour's keying leaks into the
/// target's channel as a strong in-band signal, so a key-up target would
/// otherwise decode its neighbour. The limiter compares the target's home
/// power with a short-lived peak of the neighbour's home power and, when
/// the neighbour explains the energy, caps the decoder amplitude at the
/// channel floor. Constant size; lives for one decoder lease.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct AdjacentLimiter {
    /// The target's centre when its decoder was leased (promotion, after
    /// the MAN-112 reseed, or reacquisition). `None` disables the limiter.
    guard: Option<f64>,
    /// Retained peer home-channel power, linear; 0 when no peer qualifies.
    peak: f32,
    /// The hop counter of the last update, to detect input gaps.
    last_hop: Option<u64>,
    /// The peak before each of the last `ADJ_LIMIT_ONSET_HOPS` unheld
    /// hops, oldest first; `onset_len` entries are valid. The first held
    /// hop restores the front entry: the peak from before the crash's
    /// unflagged lifted hops (Codex review, PR #748).
    onset: [f32; ADJ_LIMIT_ONSET_HOPS],
    onset_len: usize,
}

impl AdjacentLimiter {
    /// Start a decoder lease at `center`.
    fn seed(&mut self, center: f64) {
        *self = Self {
            guard: Some(center),
            ..Self::default()
        };
    }

    /// End the decoder lease (dormancy): no guard, no peak.
    fn release(&mut self) {
        *self = Self::default();
    }

    /// A MAN-202 unknown-length input gap: drop the retained peak and the
    /// hop it was last updated on, keeping the lease's guard. The hop
    /// counter does not skip at such a gap, so `update` cannot see it.
    fn clear_peak(&mut self) {
        self.peak = 0.0;
        self.last_hop = None;
        self.onset_len = 0;
    }

    /// Fold one hop's eligible peer power into the retained peak. A
    /// skipped hop clears the peak first; no eligible peer clears it; a
    /// crash-held hop only decays it (it neither establishes nor raises
    /// the peak). The first held hop is the crash's declaration hop: it
    /// first restores the peak from before the `ADJ_LIMIT_ONSET_HOPS`
    /// unheld lifted hops ahead of it, decayed as if they had been held
    /// (Codex review, PR #748).
    fn update(&mut self, hop: u64, peer_power: Option<f32>, held: bool) {
        if self.last_hop.is_some_and(|h| h.wrapping_add(1) != hop) {
            self.peak = 0.0;
            self.onset_len = 0;
        }
        self.last_hop = Some(hop);
        let Some(p) = peer_power else {
            self.peak = 0.0;
            self.onset_len = 0;
            return;
        };
        if held {
            if self.onset_len > 0 {
                self.peak = self.onset[0] * ADJ_LIMIT_PEAK_DECAY.powi(self.onset_len as i32);
                self.onset_len = 0;
            }
            self.peak *= ADJ_LIMIT_PEAK_DECAY;
        } else {
            if self.onset_len == ADJ_LIMIT_ONSET_HOPS {
                self.onset.copy_within(1.., 0);
                self.onset_len -= 1;
            }
            self.onset[self.onset_len] = self.peak;
            self.onset_len += 1;
            self.peak = p.max(ADJ_LIMIT_PEAK_DECAY * self.peak);
        }
    }

    /// The amplitude to feed: `amp` unless the retained peak dominates the
    /// floor and the target's home channel, in which case the quieter of
    /// `amp` and the floor amplitude. `floor_power` runs only then.
    fn limit(&self, amp: f32, home_power: f32, floor_power: impl FnOnce() -> f32) -> f32 {
        if self.peak <= 0.0 || home_power >= ADJ_LIMIT_HOME_FRACTION * self.peak {
            return amp;
        }
        let floor = floor_power();
        if self.peak > ADJ_LIMIT_PEAK_OVER_FLOOR * floor {
            amp.min(floor.sqrt())
        } else {
            amp
        }
    }
}

/// MAN-627: a floor in dB as linear power (the inverse of `power_db`).
fn floor_power(floor_db: f64) -> f32 {
    10f64.powf(floor_db / 10.0) as f32
}

/// MAN-753: `10*log10(e)`, the dB value of one neper of `ln`.
const DB_PER_NEPER: f64 = 10.0 * std::f64::consts::LOG10_E;
/// MAN-753: `10*log10(2)`, the dB value of one binary octave of power.
const DB_PER_OCTAVE: f64 = 10.0 * std::f64::consts::LOG10_2;
/// MAN-753: the 52 fraction bits of an f64.
const F64_FRACTION_MASK: u64 = (1 << 52) - 1;
/// MAN-753: the top seven fraction bits, which pick `HOP_DB_TABLE`'s anchor.
const HOP_DB_ANCHOR_MASK: u64 = 0x7f << 45;
/// MAN-753: the bits of `1.0`; or-ed onto a fraction, a value in `[1, 2)`.
const F64_ONE_BITS: u64 = 1023 << 52;

/// MAN-753: `(1/c, 10*log10(c))` for the 128 binary anchors
/// `c = 1 + i/128` that `hop_power_db` reduces a mantissa to. Built at
/// compile time from `ln(c) = 2*atanh(z)`, `z = (c - 1)/(c + 1) < 1/3`,
/// by the odd series through `z^35/35`; the first omitted term is under
/// `1e-18`, so each entry is the f64 rounding of its exact value to within
/// a few ulp. No libm call runs at runtime.
const HOP_DB_TABLE: [(f64, f64); 128] = hop_db_table();

const fn hop_db_table() -> [(f64, f64); 128] {
    let mut table = [(0.0, 0.0); 128];
    let mut i = 0;
    while i < 128 {
        let c = 1.0 + i as f64 / 128.0;
        let z = (c - 1.0) / (c + 1.0);
        let z2 = z * z;
        // Horner over z + z^3/3 + ... + z^35/35.
        let mut sum = 0.0;
        let mut d = 35;
        while d >= 1 {
            sum = sum * z2 + 1.0 / d as f64;
            d -= 2;
        }
        table[i] = (1.0 / c, 2.0 * z * sum * DB_PER_NEPER);
        i += 1;
    }
    table
}

/// MAN-753: SPEC §1.3's `10*log10(P + 1e-20)` (`power_db`) for the
/// detector's full-band hop sweep, without a libm logarithm on the path
/// every finite nonnegative power takes. `power_db` cost a quiet 160 m band
/// ~3.8 of 75 CPU-seconds on a Pi 4 (1,024 channels x 375 hops/s).
///
/// `P + 1e-20` (`power_linear`) is a positive normal f64 for every finite
/// nonnegative f32, zero and subnormals included. It splits exactly into
/// `2^e * m`, `m` in `[1, 2)`; the top seven fraction bits pick the anchor
/// `c = 1 + i/128 <= m`, so `r = (m - c)/c` lies in `[0, 1/128)` (`m - c` is
/// exact). Then `10*log10(P + 1e-20) = e*10*log10(2) + 10*log10(c) +
/// 10*log10(e)*ln(1 + r)`, with `ln(1 + r)` from its alternating series
/// through `r^6/6`. The first omitted term `r^7/7` bounds the truncation
/// error and is less than `2.54e-16` for `r < 1/128`. This contributes less
/// than `1.2e-15` dB before rounding. The absolute error against `power_db`
/// is at most `2e-13` dB on the inputs in `hop_power_db_matches_reference`.
///
/// Negative, infinite and NaN powers keep `power_db`'s exact result. Other
/// `power_db` callers (fine-frequency interpolation, spectrum feeds, gain
/// setup, diagnostics) stay on the reference.
#[inline]
fn hop_power_db(power: f32) -> f64 {
    if !(power >= 0.0 && power.is_finite()) {
        return power_db(power);
    }
    let bits = power_linear(power).to_bits();
    // Positive and normal: the sign bit is clear and the biased exponent is
    // in 1..=2046.
    let exponent = ((bits >> 52) as i32 - 1023) as f64;
    let mantissa = f64::from_bits((bits & F64_FRACTION_MASK) | F64_ONE_BITS);
    let anchor = f64::from_bits((bits & HOP_DB_ANCHOR_MASK) | F64_ONE_BITS);
    let (inv_anchor, anchor_db) = HOP_DB_TABLE[((bits & HOP_DB_ANCHOR_MASK) >> 45) as usize];
    let r = (mantissa - anchor) * inv_anchor;
    let ln_1p =
        r * (1.0 + r * (-0.5 + r * (1.0 / 3.0 + r * (-0.25 + r * (0.2 + r * (-1.0 / 6.0))))));
    exponent * DB_PER_OCTAVE + (anchor_db + ln_1p * DB_PER_NEPER)
}

/// Selection's empty three-channel window still rules out a peer
/// within 1.35 channels after a move of at most one channel.
fn adjacent_peer_may_exist(
    center: f64,
    centers: &CenterIndex,
    n: usize,
    isolated_at: Option<f64>,
) -> bool {
    !isolated_at.is_some_and(|old| {
        centers.supports_bounds(center) && channel_distance(center, old, n) <= 1.0
    })
}

/// MAN-627: the largest home-channel power among the tracks that sit one
/// channel from the target: `ADJ_LIMIT_MIN_CH..=ADJ_LIMIT_MAX_CH` from both
/// its `guard` and live `center`, on a different rounded channel. Reads
/// only the indexed neighbourhood. `None` when no track qualifies.
fn adjacent_peer_power(
    id: u32,
    center: f64,
    guard: f64,
    centers: &CenterIndex,
    power: &[f32],
) -> Option<f32> {
    let n = power.len();
    if n == 0 {
        return None;
    }
    let home = |c: f64| (c.round() as i64).rem_euclid(n as i64) as usize;
    let own = home(center);
    let within = |d: f64| (ADJ_LIMIT_MIN_CH..=ADJ_LIMIT_MAX_CH).contains(&d);
    let mut best: Option<f32> = None;
    centers.any_near(center, ADJ_LIMIT_MAX_CH, |other, c| {
        if other != id
            && within(channel_distance(c, center, n))
            && within(channel_distance(c, guard, n))
        {
            let k = home(c);
            if k != own {
                let p = power[k];
                best = Some(best.map_or(p, |b| b.max(p)));
            }
        }
        false
    });
    best
}

/// MAN-613: per channel, `(edge peak, recent peak)`. The recent peak is
/// the largest of its current and lookback power; the edge peak is the
/// same when the channel moved by `NEIGHBOUR_EDGE_DB` or more over the
/// lookback (a keying edge), else negative infinity. `past` is oldest
/// first.
#[cfg(test)]
fn neighbour_edge_peaks(now: &[f64], past: &VecDeque<Vec<f64>>, out: &mut Vec<(f64, f64)>) {
    out.clear();
    out.extend((0..now.len()).map(|j| neighbour_edge_peak(now, past, j)));
}

/// `neighbour_edge_peaks` for channel `j` alone: its largest keying edge
/// (or `-inf`) and its recent peak, folding `past` oldest first.
fn neighbour_edge_peak(now: &[f64], past: &VecDeque<Vec<f64>>, j: usize) -> (f64, f64) {
    let db = now[j];
    let mut edge = f64::NEG_INFINITY;
    let mut recent = db;
    for old in past {
        if let Some(&o) = old.get(j) {
            recent = recent.max(o);
            if (db - o).abs() >= NEIGHBOUR_EDGE_DB {
                edge = edge.max(db.max(o));
            }
        }
    }
    (edge, recent)
}

/// MAN-752: this hop's `neighbour_edge_peaks`, computed per channel on its
/// first read instead of across the band. Only the channels around a
/// decoder channel are ever read. A channel is valid while its stamp equals
/// `hop`; `begin_hop` invalidates every channel at once.
#[derive(Default)]
struct EdgePeakCache {
    peaks: Vec<(f64, f64)>,
    stamp: Vec<u32>,
    hop: u32,
}

impl EdgePeakCache {
    fn begin_hop(&mut self, n: usize) {
        self.peaks.resize(n, (f64::NEG_INFINITY, f64::NEG_INFINITY));
        self.stamp.resize(n, 0);
        self.hop = self.hop.wrapping_add(1);
        if self.hop == 0 {
            // A wrapped stamp could match a channel computed 2^32 hops ago.
            self.stamp.fill(0);
            self.hop = 1;
        }
    }

    fn get(&mut self, now: &[f64], past: &VecDeque<Vec<f64>>, j: usize) -> (f64, f64) {
        if self.stamp[j] != self.hop {
            self.peaks[j] = neighbour_edge_peak(now, past, j);
            self.stamp[j] = self.hop;
        }
        self.peaks[j]
    }

    /// `neighbour_edge_near` over this hop's peaks. `past` must still be
    /// the lookback `now` is compared against (rotated after the last read).
    fn near(&mut self, now: &[f64], past: &VecDeque<Vec<f64>>, k: usize) -> bool {
        let n = now.len();
        if n == 0 || k >= n {
            return false;
        }
        let floor = self.get(now, past, k).1 + NEIGHBOUR_EDGE_MARGIN_DB;
        (1..=NEIGHBOUR_EDGE_CH.min(n / 2)).any(|d| {
            self.get(now, past, (k + d) % n).0 >= floor
                || self.get(now, past, (k + n - d) % n).0 >= floor
        })
    }
}

/// MAN-613: whether a channel within `NEIGHBOUR_EDGE_CH` of `k` (not `k`)
/// has a keying edge peaking `NEIGHBOUR_EDGE_MARGIN_DB` above `k`'s own
/// recent peak. Against the recent peak, not the current power, so a
/// track's own falling edge (its skirt channels' past exceeding its fallen
/// present) never holds it. MAN-752: production reads `EdgePeakCache::near`.
#[cfg(test)]
fn neighbour_edge_near(edge_peaks: &[(f64, f64)], k: usize) -> bool {
    let n = edge_peaks.len();
    if n == 0 || k >= n {
        return false;
    }
    let floor = edge_peaks[k].1 + NEIGHBOUR_EDGE_MARGIN_DB;
    (1..=NEIGHBOUR_EDGE_CH.min(n / 2))
        .any(|d| edge_peaks[(k + d) % n].0 >= floor || edge_peaks[(k + n - d) % n].0 >= floor)
}

fn neighbor_dominates(power_db: &[f64], k: usize) -> bool {
    let n = power_db.len();
    (1..=KEYDOWN_DOMINANCE_CH).any(|d| {
        [power_db[(k + d) % n], power_db[(k + n - d) % n]]
            .into_iter()
            .any(|p| p - power_db[k] >= KEYDOWN_DOMINANCE_DB)
    })
}

/// MAN-112: the median of `positions` when there are at least
/// `RESEED_MIN_OBS` and their interquartile range is at most
/// `RESEED_MAX_IQR_CH`; `None` otherwise.
fn agreeing_median(mut positions: Vec<f64>) -> Option<f64> {
    let n = positions.len();
    if n < RESEED_MIN_OBS {
        return None;
    }
    positions.sort_by(f64::total_cmp);
    let (q1, q3) = (positions[n / 4], positions[(3 * n) / 4]);
    (q3 - q1 <= RESEED_MAX_IQR_CH).then_some(positions[n / 2])
}

/// MAN-313 (SPEC §2.8): one promoted track's evidence that it is keyed CW,
/// plus the state its unkeyed close reads. Every field is integer-hop
/// driven and summed in a fixed order, so the decision is deterministic.
#[derive(Debug, Clone)]
struct KeyingEvidence {
    /// `sample_ts` of the promotion hop, carried by the lazy
    /// `TrackPromoted`.
    promo_ts: u64,
    /// Centroid frequency at promotion, carried by the lazy
    /// `TrackPromoted`.
    promo_freq_hz: f64,
    /// `hop_counter` at promotion; the `NotCw` timeout counts from here.
    promo_hop: u64,
    /// HANG -> ACTIVE transitions whose preceding ACTIVE run was at most
    /// `MAX_MARK_HOPS`.
    cycles: u64,
    /// Length of the current (or, during HANG, the last) ACTIVE run.
    active_run: u64,
    /// ACTIVE hops since the last classifier evaluation.
    active_hops_since_eval: u64,
    /// MAN-271 (SPEC §2.8 D′): the track dropped ACTIVE → HANG since the
    /// last classifier evaluation. Set in `on_hop`, cleared alongside
    /// `active_hops_since_eval` at every evaluation, so the short rule
    /// fires only at the first evaluation after a drop -- where the
    /// co-modulation verdict is contemporaneous with the burst.
    dropped_since_eval: bool,
    /// Hop of the first key-down sample; `t` in the slope fit is relative
    /// to it.
    first_keydown_hop: Option<u64>,
    /// Least-squares running sums over key-down hops: n, Σt, Σf, Σt², Σtf.
    n: u64,
    sum_t: f64,
    sum_f: f64,
    sum_tt: f64,
    sum_tf: f64,
    /// Span of the key-down samples, in hops (last t).
    t_last: u64,
    /// Key-down hops whose neighbourhood was not flat (Discovery 7).
    non_flat: u64,
    /// MAN-112 (SPEC §2.8 D′): debounced key-down marks in the evidence
    /// hops themselves (`note_keydown`): the count, whether a mark is in
    /// progress, the current mark's maximum or gap's minimum SNR, and how
    /// many consecutive hops have met the opposite transition.
    keydown_marks: u64,
    keydown_now: bool,
    keydown_extreme_db: f64,
    keydown_switch_hops: u32,
    /// MAN-112: the strongest key-down SNR so far, in dB.
    peak_keydown_snr_db: f64,
    /// Hop of the promotion or the latest HANG -> ACTIVE re-rise.
    last_rise_hop: u64,
    /// `hop_counter` at the end of the latest batch that decoded a
    /// character (batch-granular).
    last_char_hop: u64,
    /// The word being decoded.
    word: String,
    /// A decoded word passed `manta_spot::grammar::is_plausible`.
    callsign_read: bool,
}

impl KeyingEvidence {
    fn new(promo_ts: u64, promo_freq_hz: f64, promo_hop: u64) -> Self {
        KeyingEvidence {
            promo_ts,
            promo_freq_hz,
            promo_hop,
            cycles: 0,
            active_run: 0,
            active_hops_since_eval: 0,
            dropped_since_eval: false,
            first_keydown_hop: None,
            n: 0,
            sum_t: 0.0,
            sum_f: 0.0,
            sum_tt: 0.0,
            sum_tf: 0.0,
            t_last: 0,
            non_flat: 0,
            keydown_marks: 0,
            keydown_now: false,
            keydown_extreme_db: f64::NEG_INFINITY,
            keydown_switch_hops: 0,
            peak_keydown_snr_db: f64::NEG_INFINITY,
            last_rise_hop: promo_hop,
            last_char_hop: 0,
            word: String::new(),
            callsign_read: false,
        }
    }

    /// One hop of a promoted track. `prev`/`now` are its lifecycle state
    /// before and after this hop's `on_hop`; `k` its selected channel;
    /// `keydown` whether `power_db[k]` cleared the floor by `on_snr_db`.
    /// Cycle and re-rise bookkeeping always run; the slope and flatness
    /// sums only until the track qualifies.
    #[allow(clippy::too_many_arguments)]
    fn on_hop(
        &mut self,
        hop: u64,
        prev: LifecycleState,
        now: LifecycleState,
        qualified: bool,
        k: usize,
        birth_channel: usize,
        keydown: bool,
        snr_db: f64,
        power: &[f32],
        power_db: &[f64],
    ) {
        // MAN-108: a DORMANT track's wake is a re-rise too, so a woken
        // track without a callsign is not closed `Unkeyed` at once.
        if matches!(prev, LifecycleState::Hang | LifecycleState::Dormant)
            && now == LifecycleState::Active
        {
            if self.active_run <= MAX_MARK_HOPS {
                self.cycles += 1;
            }
            self.active_run = 0;
            self.last_rise_hop = hop;
        }
        if prev == LifecycleState::Active && now == LifecycleState::Hang {
            // MAN-271 (SPEC §2.8 D′): the first evaluation after this drop
            // is where the short-transmission rule may fire.
            self.dropped_since_eval = true;
        }
        if now == LifecycleState::Active {
            self.active_run += 1;
            self.active_hops_since_eval += 1;
        }
        if qualified {
            return;
        }
        self.note_keydown(if keydown { snr_db } else { f64::NEG_INFINITY });
        if !keydown {
            return;
        }
        let n_ch = power.len();
        let first = *self.first_keydown_hop.get_or_insert(hop);
        let t = (hop - first) as f64;
        let offset = wrapped_channel_offset((k + n_ch - birth_channel % n_ch) % n_ch, n_ch);
        let fine = interpolate_offset(
            power[(k + n_ch - 1) % n_ch],
            power[k],
            power[(k + 1) % n_ch],
        )
        .unwrap_or(0.0);
        let f = offset + fine;
        self.n += 1;
        self.sum_t += t;
        self.sum_f += f;
        self.sum_tt += t * t;
        self.sum_tf += t * f;
        self.t_last = hop - first;
        let side = [2, 3]
            .iter()
            .flat_map(|&d| [power_db[(k + d) % n_ch], power_db[(k + n_ch - d) % n_ch]])
            .fold(f64::NEG_INFINITY, f64::max);
        if (power_db[k] - side).abs() >= ISO_DB {
            self.non_flat += 1;
        }
    }

    /// MAN-112: a hop far below this track's strongest key-down is the
    /// far skirt of a carrier that has left, not this track's key-down.
    /// Raises the running peak for every admitted hop.
    fn admits_keydown_level(&mut self, snr_db: f64) -> bool {
        if snr_db < self.peak_keydown_snr_db - KEYDOWN_LEVEL_SPAN_DB {
            return false;
        }
        self.peak_keydown_snr_db = self.peak_keydown_snr_db.max(snr_db);
        true
    }

    /// MAN-112 (SPEC §2.8 D′): count marks in this track's own key-down
    /// evidence. `snr_db` is the hop's SNR when it is a key-down hop and
    /// `NEG_INFINITY` otherwise. A mark ends after
    /// `SHORT_MARK_DEBOUNCE_HOPS` hops at least `KEYDOWN_MARK_SWING_DB`
    /// under its maximum; the next begins, and counts, after as many hops
    /// that far over the gap's minimum. A swept carrier crossing the channel
    /// is one mark however its decoder-input amplitude ripples.
    fn note_keydown(&mut self, snr_db: f64) {
        let switching = if self.keydown_now {
            snr_db <= self.keydown_extreme_db - KEYDOWN_MARK_SWING_DB
        } else {
            snr_db.is_finite() && snr_db >= self.keydown_extreme_db + KEYDOWN_MARK_SWING_DB
        };
        if !switching {
            self.keydown_switch_hops = 0;
            self.keydown_extreme_db = if self.keydown_now {
                self.keydown_extreme_db.max(snr_db)
            } else {
                self.keydown_extreme_db.min(snr_db)
            };
            return;
        }
        self.keydown_switch_hops += 1;
        if self.keydown_switch_hops >= SHORT_MARK_DEBOUNCE_HOPS {
            self.keydown_now = !self.keydown_now;
            self.keydown_switch_hops = 0;
            self.keydown_extreme_db = snr_db;
            if self.keydown_now {
                self.keydown_marks += 1;
            }
        }
    }

    /// Least-squares frequency slope over the key-down hops, in Hz/s.
    /// The channelizer is 4x oversampled (hop = N/4), so hops/s is
    /// `4 * spacing` (375 at 96 kHz / 1024 channels). `0.0` with fewer
    /// than two distinct times.
    fn slope_hz_s(&self, spacing_hz: f64) -> f64 {
        let n = self.n as f64;
        let denom = n * self.sum_tt - self.sum_t * self.sum_t;
        if self.n < 2 || denom <= 0.0 {
            return 0.0;
        }
        let ch_per_hop = (n * self.sum_tf - self.sum_t * self.sum_f) / denom;
        ch_per_hop * spacing_hz * (4.0 * spacing_hz)
    }

    /// Fraction of key-down hops whose neighbourhood was not flat.
    fn non_flat_fraction(&self) -> f64 {
        if self.n == 0 {
            return 0.0;
        }
        self.non_flat as f64 / self.n as f64
    }

    /// MAN-372 diagnostics: gate-by-gate qualification verdicts.
    fn diag_gates(&self, comod: &CoModDetector, k: usize, spacing_hz: f64) -> String {
        format!(
            "cycles>={} active_se>={} !in_span={} !speech={} !comod_ws={} n>={} |slope|<={} t_last>={} nf>={:.2}",
            self.cycles >= 1,
            self.active_hops_since_eval >= QUALIFY_MIN_ACTIVE_HOPS,
            !comod.in_span(k),
            !comod.in_speech_band(k),
            !comod.comodulated_with_span(k),
            self.n >= SLOPE_MIN_SAMPLES,
            self.slope_hz_s(spacing_hz).abs() <= MAX_SWEEP_HZ_PER_S,
            self.t_last >= KEYDOWN_SPAN_MIN_HOPS,
            self.non_flat_fraction(),
        )
    }

    /// SPEC §2.8's qualification rule, checked at a classifier evaluation
    /// for a track whose centre channel is `k`.
    fn qualifies(&self, comod: &CoModDetector, k: usize, spacing_hz: f64) -> bool {
        self.cycles >= 1
            && self.active_hops_since_eval >= QUALIFY_MIN_ACTIVE_HOPS
            && !comod.in_span(k)
            && !comod.in_speech_band(k)
            && !comod.comodulated_with_span(k)
            && self.n >= SLOPE_MIN_SAMPLES
            && self.slope_hz_s(spacing_hz).abs() <= MAX_SWEEP_HZ_PER_S
            && self.t_last >= KEYDOWN_SPAN_MIN_HOPS
            && self.non_flat_fraction() >= ISO_MIN_FRACTION
    }

    /// MAN-271 (SPEC §2.8 D′): the slope tolerance for a short keyed
    /// burst whose key-down span sits under `KEYDOWN_SPAN_MIN_HOPS`. A
    /// least-squares slope's standard error over evenly keyed samples
    /// grows as span^-1.5, so the tolerance scales up by the same factor,
    /// keeping the 150-hop reference span's noise margin. Swept carriers
    /// stay out through the keyed-marks count, not the slope.
    fn short_slope_tolerance(&self) -> f64 {
        if self.t_last >= KEYDOWN_SPAN_MIN_HOPS {
            MAX_SWEEP_HZ_PER_S
        } else {
            MAX_SWEEP_HZ_PER_S
                * (KEYDOWN_SPAN_MIN_HOPS as f64 / self.t_last.max(1) as f64).powf(1.5)
        }
    }

    /// MAN-271 (SPEC §2.8 D′): the short-transmission qualification rule,
    /// checked at the same classifier evaluations as `qualifies`. A
    /// promoted track that has just dropped ACTIVE → HANG after one ACTIVE
    /// run of at most `MAX_MARK_HOPS` qualifies without `cycles` or a
    /// 150-hop key-down span: a single short burst can neither re-rise nor
    /// span that long. Every spectral check stays, and `keyed_marks`
    /// (counted from the track's queued input by the caller) must find at
    /// least `SHORT_MIN_MARKS` debounced marks -- the measured
    /// discriminator between a short CW message and a swept carrier
    /// crossing one channel. The slope limit scales with the short span
    /// (`short_slope_tolerance`).
    fn qualifies_short(
        &self,
        comod: &CoModDetector,
        k: usize,
        spacing_hz: f64,
        state: LifecycleState,
        keyed_marks: u64,
    ) -> bool {
        state == LifecycleState::Hang
            && self.dropped_since_eval
            && self.active_run <= MAX_MARK_HOPS
            && !comod.in_span(k)
            && !comod.in_speech_band(k)
            && !comod.comodulated_with_span(k)
            && self.n >= SLOPE_MIN_SAMPLES
            && self.slope_hz_s(spacing_hz).abs() <= self.short_slope_tolerance()
            && self.non_flat_fraction() >= ISO_MIN_FRACTION
            && keyed_marks >= SHORT_MIN_MARKS
            && self.keydown_marks >= SHORT_MIN_MARKS
    }

    /// A decoded character (`None` for a prosign) at batch-end hop `hop`.
    /// A space ends the current word.
    fn note_char(&mut self, hop: u64, c: Option<char>) {
        self.last_char_hop = hop;
        match c {
            Some(' ') => self.end_word(),
            Some(c) => {
                self.word.push(c);
                if !self.callsign_read && manta_spot::grammar::is_plausible(&self.word) {
                    self.callsign_read = true;
                }
            }
            None => self.end_word(),
        }
    }

    /// A word boundary (or a space): the current word is complete.
    fn end_word(&mut self) {
        if !self.callsign_read && manta_spot::grammar::is_plausible(&self.word) {
            self.callsign_read = true;
        }
        self.word.clear();
    }
}

/// SPEC §2.5: a live centroid EMA responsive enough to follow realistic
/// drift (V9: 50 Hz/min == ~0.0089 channels/s at 93.75 Hz spacing) with
/// negligible lag relative to the 375 Hz hop rate; tuned empirically
/// against V9 in Task 9 and pinned there.
const CENTER_EMA_ALPHA: f64 = 0.01;

/// SPEC §1.4: only key-down hops at or above this SNR feed the spot-frequency estimator.
const FINE_FREQ_MIN_SNR_DB: f64 = 6.0;

/// MAN-112: reject phase observations pulled toward a neighboring carrier.
const CENTROID_OUTLIER_CH: f64 = 0.6;
/// MAN-112: with no other track's centre this close (the F1 neighbor
/// distance), a birth or a promotion is isolated.
const ISOLATION_CH: f64 = 2.5;
/// MAN-112: confirm-window phase positions an isolated promotion needs to
/// re-seed its centre, and the largest interquartile spread they may show.
const RESEED_MIN_OBS: usize = 8;
const RESEED_MAX_IQR_CH: f64 = 0.2;
const SPLIT_MIN_CH: f64 = 0.8;
/// MAN-112: the straddle override applies only to a neighbor closer than
/// this. Farther away, the channel facing it sits outside the neighbor's
/// main lobe, and the away channel's off-carrier phase reading biases the
/// centroid toward the straddle that selected it.
const STRADDLE_NEIGHBOR_CH: f64 = 2.0;
/// The supported close-pair region starts at 100 Hz. An owned peak at
/// one channel spacing can be a keyed carrier's sidelobe (MAN-112).
const SPLIT_MIN_FREQ_CH: f64 = 100.0 / manta_dsp::channelizer::CHANNEL_SPACING_HZ;
const ENVELOPE_HOPS: usize = 750;
const MERGE_ALWAYS_CH: f64 = 0.5;
const MERGE_MIN_ENVELOPE_CORR: f64 = 0.6;

/// MAN-524: which per-hop check read a track record (test accounting only).
#[derive(Clone, Copy)]
enum NearPass {
    Ownership = 0,
    Spawn = 1,
    Merge = 2,
}

#[cfg(test)]
thread_local! {
    static NEAR_READS: [std::cell::Cell<u64>; 3] = const {
        [std::cell::Cell::new(0), std::cell::Cell::new(0), std::cell::Cell::new(0)]
    };
}

#[cfg(test)]
fn note_near_read(pass: NearPass) {
    NEAR_READS.with(|r| r[pass as usize].set(r[pass as usize].get() + 1));
}

#[cfg(not(test))]
#[inline(always)]
fn note_near_read(_: NearPass) {}

/// MAN-524: exactly `!(d >= r)`, NaN included (true when either is NaN):
/// the negation of an old `all(.. >= r)` scan's per-track test.
fn short_of(d: f64, r: f64) -> bool {
    !matches!(
        d.partial_cmp(&r),
        Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
    )
}

fn channel_distance(a: f64, b: f64, n: usize) -> f64 {
    let span = n as f64;
    let d = (a - b).abs();
    // Most pairs are inside one FFT span. The association checks call this
    // only for nearby tracks (MAN-524 `CenterIndex`); still avoid a
    // floating-point remainder except at an unwrapped boundary.
    let d = if d > span { d.rem_euclid(span) } else { d };
    d.min(span - d)
}

/// Compare only contemporaneous unsuppressed observations, including tracks
/// born at different times. Constant envelopes provide no merge evidence.
fn envelope_correlation(a: &VecDeque<(u64, f32)>, b: &VecDeque<(u64, f32)>) -> Option<f64> {
    let (mut i, mut j) = (0, 0);
    let (mut count, mut sx, mut sy, mut sxx, mut syy, mut sxy) = (0, 0.0, 0.0, 0.0, 0.0, 0.0);
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                let (x, y) = (a[i].1 as f64, b[j].1 as f64);
                count += 1;
                sx += x;
                sy += y;
                sxx += x * x;
                syy += y * y;
                sxy += x * y;
                i += 1;
                j += 1;
            }
        }
    }
    if count < 150 {
        return None;
    }
    let n = count as f64;
    let variance = ((n * sxx - sx * sx) * (n * syy - sy * sy)).sqrt();
    (variance > 0.0).then(|| (n * sxy - sx * sy) / variance)
}

/// MAN-324: one channel's state for the live-state stream's band rollup,
/// read by `TrackManager::take_channel_levels`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelLevel {
    /// The channel's centre, Hz, uncalibrated (the caller applies the
    /// frequency calibration).
    pub freq_hz: f64,
    /// `FloorBank::effective_floor_db` for the channel: dB of per-channel
    /// power, not calibrated to dBm.
    pub floor_db: f32,
    /// The detector's rise test passed on at least one hop since the
    /// previous take.
    pub occupied: bool,
}

impl Track {
    /// A brand-new track: `Lifecycle` seeded fresh, `center` initialized to
    /// its birth channel, decoder unleased. SPEC §2.4/§2.5.
    fn new(id: u32, birth_channel: usize, cfg: &DetectorConfig) -> Self {
        Track {
            id,
            lifecycle: Lifecycle::new(cfg),
            center: birth_channel as f64,
            current_snr_db: 0.0,
            // Deliberately below any real SNR reading (rather than 0.0) so
            // `drain_pool`'s `.max()` against the first queued item is a
            // no-op clamp, not an accidental floor -- a genuinely negative
            // first reading (a weak signal just past the gate) must survive.
            snr_peak_db: f32::NEG_INFINITY,
            birth_channel,
            decoder: None,
            pending: Vec::new(),
            input_gaps: VecDeque::new(),
            lead_in: Vec::new(),
            cw_admitted_hz: None,
            lead_in_cut: LeadInCut::Full,
            has_emitted: false,
            refiner: None,
            steered: None,
            refiner_channel: None,
            refiner_hops_since_reset: 0,
            refiner_backlog: VecDeque::new(),
            clean_hist: VecDeque::new(),
            nh_ring: VecDeque::new(),
            nh_edges: VecDeque::new(),
            nh_now_ts: 0,
            nh_hop_samples: 0,
            nh_last_clean: None,
            adj_limit: AdjacentLimiter::default(),
            garbles_published: 0,
            keying: None,
            qualified: false,
            phase_z: Complex64::new(0.0, 0.0),
            confirm_positions: Vec::new(),
            envelope: VecDeque::new(),
            phase_hist: VecDeque::new(),
        }
    }

    /// The amplitude(s) to feed this hop's decoder push, the RAW
    /// (unrefined) power of the detector's owned channel `k` for the noise
    /// tracker, and the `sample_ts` each amplitude corresponds to (MAN-168/
    /// MAN-194, SPEC v2 §3). Falls back to a single `(raw_amp, raw_power,
    /// spectral_ref_power, sample_ts)` entry from the same channel when
    /// refinement is disabled (`refine_bw_hz <= 0.0`, the default) -- so
    /// `raw_power` always matches SPEC v2 §2.1's "tracked channel"
    /// regardless of whether refinement is active. `TrackDecoder::push_hop`'s calibrated `NoiseTracker` expects
    /// the full-bandwidth channel's power; the refiner's 30 Hz (vs the
    /// channel's ~93.75 Hz) passband integrates substantially less noise
    /// power by design, so `raw_power` must NOT come from the narrowband-
    /// filtered amplitude (Codex review, PR #178: measured ~8.6 dB low).
    ///
    /// **MAN-194: returns a burst, not a single entry.** `Refiner::push`'s
    /// output at hop `t` is evidence about hop `t - GROUP_DELAY_HOPS`, not
    /// hop `t` (a property of the FIR's linear phase, not a design choice --
    /// see `refine.rs`'s module doc). A one-report-per-hop interface cannot
    /// represent "no valid delayed observation yet" or "flush everything
    /// buffered, the source just stopped" -- exactly what correct delay
    /// compensation needs at track birth, a channel reset, and end of
    /// stream. `decoder_input` instead maintains `refiner_backlog`, a small
    /// ring of not-yet-reported `(raw_amp, raw_power, spectral_ref_power,
    /// sample_ts)` entries, one pushed per real hop fed to `refiner`:
    ///
    /// - While fewer than `GROUP_DELAY_HOPS` real hops have been fed since
    ///   the last reset, nothing is popped: this call returns an empty
    ///   `SmallVec`. There is no valid delayed observation yet, and reporting a
    ///   same-hop raw substitute here (PR #178's original stopgap) is
    ///   exactly what caused a content discontinuity at the warm-up/
    ///   converged transition (MAN-194) -- reporting nothing avoids ever
    ///   needing to contradict it later.
    /// - Once `GROUP_DELAY_HOPS` real hops have been fed, exactly one entry
    ///   pops per call (steady one-report-per-hop cadence, matching the
    ///   pre-MAN-194 interface's cardinality): the due delayed hop's raw
    ///   magnitude while its FIR window is still partly zero-padded
    ///   (`refiner_hops_since_reset < TAPS`), or the FIR's own output
    ///   (`refiner.push`'s return value THIS call, which already IS the
    ///   correct value for the due delayed hop) once the window is fully
    ///   real (`refiner_hops_since_reset >= TAPS`).
    /// - A channel reset (the centroid's rounded channel changes) first
    ///   drains every entry still in `refiner_backlog` -- up to
    ///   `GROUP_DELAY_HOPS` real, already-observed hops that will never get
    ///   more future context to improve their FIR quality, reported at raw
    ///   quality -- prepended to this call's own (necessarily empty, since
    ///   the new channel's counter just reset to 0) contribution. See
    ///   `drain_refiner_backlog`/`drain_refiner_into_pending` for the same
    ///   drain used by `TrackManager` at end-of-stream and every other
    ///   closure path (Task 3/4).
    ///
    /// **MAN-194 correctness fix (local codex review):** `spectral_ref_power`
    /// is now a PARAMETER, captured into each backlog entry at push time
    /// instead of being recomputed by the caller from the CURRENT centroid
    /// when an entry is later popped/drained. This matters for correctness,
    /// not just precision: in the reset-drain case above, the entries this
    /// call drains from the OLD channel and the (empty) contribution from
    /// the NEW channel used to be returned in one `Vec` and tagged
    /// uniformly by the caller with a spectral reference computed from the
    /// NEW centroid -- wrong for the old channel's samples whenever the two
    /// channels' noise floors differ. Tagging at observation time means
    /// every entry always carries the reference that was actually correct
    /// when it was observed. Strictly more accurate even in the steady-
    /// state (non-reset) case too: previously the value was computed at
    /// DEQUEUE time from a possibly-already-drifted centroid; now it's
    /// captured at the instant each hop was truly observed.
    ///
    /// **`snr_db` (MAN-102, merged after this branch was cut) gets the same
    /// per-entry-capture treatment, for the same reason (Codex review, PR
    /// #183).** MAN-102 added a 5th field to this entry, the raw per-hop
    /// SNR `TrackManager::drain_pool`/`Track::close` use for
    /// peak-hold `TrackMeta` reporting. An earlier version of this branch's
    /// merge-conflict resolution paired every entry with the CALLER's
    /// current-hop `current_snr_db` at push/drain time instead of capturing
    /// it per-entry -- since a delay-compensated entry describes a hop
    /// `GROUP_DELAY_HOPS` in the past, this systematically shifted SNR
    /// evidence `GROUP_DELAY_HOPS` hops forward in EVERY steady-state push,
    /// not just on a reset: near a 375-hop `TrackMeta` reporting boundary,
    /// a handful of hops' true SNR could be attributed to the wrong side of
    /// the window. Capturing `snr_db` at push time (like `spectral_ref_power`
    /// above) closes this exactly the same way. `freq_hz` (MAN-211) is
    /// captured the same way, so a delayed or reset-drained entry reports
    /// its own hop's centroid in `TrackMeta`, not the caller's current one.
    // MAN-312: `crash` is captured per entry, like `spectral_ref_power`
    // and `snr_db` above, so it cannot be applied after the fact.
    #[allow(clippy::too_many_arguments)]
    fn decoder_input(
        &mut self,
        k: usize,
        hop: &HopOutput,
        sample_ts: u64,
        refine_bw_hz: f32,
        spectral_ref_power: Option<f32>,
        snr_db: f32,
        freq_hz: f64,
        crash: bool,
    ) -> SmallVec<[DecoderInputEntry; 1]> {
        let home = (self.center.round() as i64).rem_euclid(hop.power.len() as i64) as usize;
        let raw_power = hop.power[if self.steered.is_some() { home } else { k }];
        if refine_bw_hz <= 0.0 && self.steered.is_none() {
            return smallvec![(
                raw_power.sqrt(),
                raw_power,
                spectral_ref_power,
                sample_ts,
                snr_db,
                freq_hz,
                crash
            )];
        }
        // SPEC v2 §3 requires `c = round(c_f)`: refine the CENTROID
        // channel, not `k` (the instantaneous max-power channel used for
        // detector ownership/gating elsewhere) -- see the original MAN-168
        // wiring comment (Codex review, PR #161) for why `k` can flicker
        // independently of the true centroid.
        let c = (self.center.round() as i64).rem_euclid(hop.power.len() as i64) as usize;
        let delta = (self.center - self.center.round()) as f32;

        let mut out: SmallVec<[DecoderInputEntry; 1]> = SmallVec::new();
        if self.steered.is_none() && self.refiner_channel != Some(c) {
            out.extend(self.refiner_backlog.drain(..));
        }

        let refined_amp = if let Some(frontend) = &mut self.steered {
            let n = hop.power.len();
            let partner = if self.center >= self.center.round() {
                (c + 1) % n
            } else {
                (c + n - 1) % n
            };
            // Absolute-frame reconstruction retains history on a home change.
            // No backlog drain/reset is needed in this path.
            frontend.push(hop.x[c], hop.x[partner], c, partner, self.center, hop.m)
        } else {
            let refiner = self
                .refiner
                .get_or_insert_with(|| Refiner::new(refine_bw_hz, delta));
            if self.refiner_channel != Some(c) {
                refiner.reset();
                self.refiner_hops_since_reset = 0;
            }
            refiner.set_delta(delta);
            refiner.push(hop.x[c] * odd_channel_sign_correction(hop.m, c))
        };
        self.refiner_channel = Some(c);
        self.refiner_hops_since_reset += 1;
        let n = self.refiner_hops_since_reset;

        self.refiner_backlog.push_back((
            hop.power[c].sqrt(),
            raw_power,
            spectral_ref_power,
            sample_ts,
            snr_db,
            freq_hz,
            crash,
        ));
        let delay = if self.steered.is_some() {
            manta_dsp::frontend::GROUP_DELAY_HOPS
        } else {
            GROUP_DELAY_HOPS
        };
        debug_assert!(
            self.refiner_backlog.len() <= delay + 1,
            "refiner_backlog must never hold more than GROUP_DELAY_HOPS + 1 entries \
             (one push then one pop per call once steady state is reached)"
        );

        let d = delay as u64;
        if n > d {
            let (
                due_raw_amp,
                due_raw_power,
                due_spectral_ref_power,
                due_ts,
                due_snr_db,
                due_freq_hz,
                due_crash,
            ) = self.refiner_backlog.pop_front().expect(
                "backlog must hold an entry once n > GROUP_DELAY_HOPS: exactly one is \
                     pushed per call and none are popped until this threshold",
            );
            let full_history_hops = 2 * d + 1; // == TAPS
            let amp = if n >= full_history_hops {
                refined_amp
            } else {
                due_raw_amp
            };
            out.push((
                amp,
                due_raw_power,
                due_spectral_ref_power,
                due_ts,
                due_snr_db,
                due_freq_hz,
                due_crash,
            ));
        }
        out
    }

    /// MAN-194: pop every buffered-but-undelivered `(raw_amp, raw_power,
    /// spectral_ref_power, sample_ts, current_snr_db, freq_hz, crash)`
    /// entry, in order, at raw quality --
    /// used both when `decoder_input` detects a channel reset (folded
    /// transparently into its own returned `SmallVec`, above) and by
    /// `TrackManager` at every other point this track's refiner stops
    /// receiving new input (see `drain_refiner_into_pending`). No attempt is
    /// made to improve FIR quality for these: no more real input is ever
    /// coming from this source, so the window can never become more real
    /// than it already is.
    fn drain_refiner_backlog(&mut self) -> Vec<DecoderInputEntry> {
        self.refiner_backlog.drain(..).collect()
    }

    /// MAN-194: `TrackManager`-facing wrapper around `drain_refiner_backlog`
    /// that appends every drained entry straight into `pending`. Takes no
    /// parameters: each backlog entry already carries its OWN
    /// `spectral_ref_power`, `current_snr_db` and `freq_hz` (MAN-211), all
    /// captured by `decoder_input` at the instant that hop was actually
    /// observed (Codex
    /// review, PR #183: an earlier version of this fix applied `snr_db`
    /// uniformly at drain/dequeue time instead of capturing it per-entry --
    /// exactly the bug already fixed for `spectral_ref_power`, just not yet
    /// extended to MAN-102's field when it merged in). `pending`'s tuple
    /// shape now matches the backlog's exactly, so there is no per-entry
    /// re-tagging left to do here at all. Called at every point a track's
    /// refiner stops receiving new input: `TrackManager::step_hop`'s
    /// closure handling (below), `merge_converged`, `evict_over_cap`, and
    /// `TrackManager::finish` (Task 4) -- NOT inside `decoder_input`'s own
    /// reset handling, which folds its drain directly into its own returned
    /// `SmallVec` instead.
    fn drain_refiner_into_pending(&mut self) {
        // MAN-613: the delay line's entries precede the refiner backlog's.
        self.nh_flush();
        for e in self.drain_refiner_backlog() {
            self.queue_input(e);
        }
    }

    /// MAN-627: the adjacent-leakage limiter, applied to one hop's legacy
    /// raw decoder burst before the MAN-613 mask or the MAN-312 crash hold
    /// consumes it. Updates the retained peer peak from the eligible
    /// one-channel neighbour (`adjacent_peer_power`) and caps each entry's
    /// amplitude at the decoder channel's floor amplitude when the peer
    /// explains the target's home-channel energy. Every entry stays, in
    /// order, with its raw power, timestamp, SNR, frequency and crash flag;
    /// crash-held entries keep their amplitude for the hold path. Inert
    /// until a decoder lease seeds the guard centre.
    #[allow(clippy::too_many_arguments)]
    fn limit_adjacent_leakage(
        &mut self,
        id: u32,
        burst: &mut [DecoderInputEntry],
        centers: &CenterIndex,
        power: &[f32],
        hop_index: u64,
        held: bool,
        isolated_at: Option<f64>,
        floor_power: impl Fn() -> f32,
    ) {
        let Some(guard) = self.adj_limit.guard else {
            return;
        };
        let peer = if adjacent_peer_may_exist(self.center, centers, power.len(), isolated_at) {
            adjacent_peer_power(id, self.center, guard, centers, power)
        } else {
            None
        };
        #[cfg(test)]
        assert_eq!(
            peer.map(f32::to_bits),
            adjacent_peer_power(id, self.center, guard, centers, power).map(f32::to_bits),
        );
        self.adj_limit.update(hop_index, peer, held);
        if power.is_empty() {
            return;
        }
        let home = (self.center.round() as i64).rem_euclid(power.len() as i64) as usize;
        let home_power = power[home];
        for e in burst.iter_mut().filter(|e| !e.6) {
            e.0 = self.adj_limit.limit(e.0, home_power, &floor_power);
        }
    }

    /// MAN-312 (SPEC §2.7): the crash hold for one decoder input, shared by
    /// `queue_input` and the MAN-199 lead-in so `clean_hist` runs on from
    /// the lead-in into the promotion hop. A held hop takes the oldest
    /// clean `(amplitude, raw_power)`; a clean hop is remembered.
    /// MAN-613: note this hop's neighbour edge, if any, by its sample
    /// timestamp. Entries are masked by their own timestamps, so a decoder
    /// input delayed by the refiner or steered frontend still meets the
    /// edge from its own RF time.
    fn nh_mark(&mut self, edge: bool, sample_ts: u64) {
        self.nh_now_ts = sample_ts;
        if edge {
            self.nh_edges.push_back(sample_ts);
        }
    }

    /// MAN-613: whether an edge falls within the mask window of an entry
    /// at `ts`: up to `BACK` hops after it (a falling edge's splatter
    /// reaches this channel before the neighbour's own channel power
    /// drops), or up to `TAIL` hops before it.
    fn nh_masked(&self, ts: u64, hop_samples: u64) -> bool {
        let lo = ts.saturating_sub(NEIGHBOUR_HOLD_TAIL_HOPS * hop_samples);
        let hi = ts + NEIGHBOUR_MASK_BACK_HOPS * hop_samples;
        self.nh_edges
            .iter()
            .any(|&e| (e > ts && e <= hi) || (e >= lo && e < ts))
    }

    /// MAN-613: queue one decoder input entry behind the delay line and
    /// release every entry no later edge can still mask: one whose
    /// timestamp is `BACK` hops or more behind the newest marked hop.
    fn nh_push(&mut self, e: DecoderInputEntry, hop_samples: u64) {
        self.nh_ring.push_back(e);
        let horizon = NEIGHBOUR_MASK_BACK_HOPS * hop_samples;
        while self
            .nh_ring
            .front()
            .is_some_and(|f| f.3 + horizon <= self.nh_now_ts)
        {
            if let Some(e) = self.nh_ring.pop_front() {
                let masked = self.nh_masked(e.3, hop_samples);
                self.nh_release(e, masked);
            }
        }
        // Edges older than every remaining entry's window are spent.
        let oldest = self.nh_ring.front().map_or(self.nh_now_ts, |f| f.3);
        let keep_from = oldest.saturating_sub(NEIGHBOUR_HOLD_TAIL_HOPS * hop_samples);
        while self.nh_edges.front().is_some_and(|&e| e < keep_from) {
            self.nh_edges.pop_front();
        }
        self.nh_hop_samples = hop_samples;
    }

    /// MAN-613: a masked entry is capped at the last unmasked entry's
    /// amplitude and power (the track's own state before the neighbour's
    /// splatter).
    fn nh_release(&mut self, mut e: DecoderInputEntry, masked: bool) {
        if masked {
            if let Some((amp, raw)) = self.nh_last_clean {
                // Cap, not freeze: a burst above the pre-edge level is
                // clipped, while the track's own falling edge passes.
                // Freezing measured worse on B2 (timing of the track's own
                // edges inside the mask).
                e.0 = e.0.min(amp);
                e.1 = e.1.min(raw);
            }
        } else {
            self.nh_last_clean = Some((e.0, e.1));
        }
        self.queue_input(e);
    }

    /// MAN-613: release the whole delay line, in order, masked by the
    /// edges known so far.
    fn nh_flush(&mut self) {
        while let Some(e) = self.nh_ring.pop_front() {
            let masked = self.nh_masked(e.3, self.nh_hop_samples);
            self.nh_release(e, masked);
        }
        self.nh_edges.clear();
    }

    fn hold_crash(&mut self, amp: f32, raw_power: f32, crash: bool) -> (f32, f32) {
        if crash {
            if let Some(&held) = self.clean_hist.front() {
                return held;
            }
        } else {
            self.clean_hist.push_back((amp, raw_power));
            if self.clean_hist.len() > CRASH_MIN_HOPS as usize {
                self.clean_hist.pop_front();
            }
        }
        (amp, raw_power)
    }

    /// MAN-199 x MAN-112: the channel a lead-in hop replays -- the live
    /// feed's decoder-channel chain (`select_exclusive`, `select_straddle_channel`,
    /// `decoder_channel`, `select_straddle_channel`) against this hop's
    /// track `centers`, so a close neighbour's stronger channel is no more
    /// replayed into this decoder than it is fed live. The live feed's
    /// phase-lag outlier check needs the complex hop, which `HopHistory`
    /// does not keep, so it is not applied here. With no other track this
    /// is `select_live_channel`.
    #[cfg(test)]
    fn lead_in_channel_old(
        &self,
        power: &[f32],
        centers: &CenterIndex,
        cooldown: &[u64],
        now: u64,
        n: usize,
    ) -> usize {
        let k = self.select_exclusive(centers, power, cooldown, now, n);
        let k = self.select_straddle_channel(k, centers, cooldown, now, n);
        let k = self.decoder_channel(k, centers, cooldown, now, n);
        self.select_straddle_channel(k, centers, cooldown, now, n)
    }

    /// MAN-199: build this track's lead-in from `history`: the last `depth`
    /// recorded hops before `m`, minus any hop a decoder on this track's
    /// channels already consumed (`last_fed_hop`, so a DORMANT wake or an
    /// eviction respawn never re-reads input), each on the owned channel the
    /// live decoder feed would select (`lead_in_channel`) and through the
    /// crash hold.
    /// Recorded hops only: nothing synthetic is ever replayed, and the
    /// shortfall keeps its reason.
    #[allow(clippy::too_many_arguments)]
    fn build_lead_in(
        &mut self,
        history: &HopHistory,
        centers: &CenterIndex,
        last_fed_hop: &[Option<u64>],
        channel_cooldown_until: &[u64],
        hop_counter: u64,
        m: u64,
        depth: usize,
        n: usize,
    ) {
        self.lead_in.clear();
        self.lead_in_cut = LeadInCut::Full;
        // `step_hop` records hop `m` only after its promotions and wakes, so
        // the lead-in can never hold the hop it is built at (it is not yet
        // known, or not recorded when the history is empty after a gap).
        debug_assert!(
            !matches!(history.get(m), HopRecord::Recorded(_)),
            "hop {m} must not be recorded before its own lead-in is built"
        );
        if depth == 0 {
            return;
        }
        let fed = self
            .owned(n)
            .into_iter()
            .filter_map(|ch| last_fed_hop.get(ch).copied().flatten())
            .max();
        let (hops, short) = history.before(m, depth);
        if let Some(reason) = short {
            self.lead_in_cut = LeadInCut::NotRecorded(reason);
        }
        let mut selection = None;
        for h in hops {
            if fed.is_some_and(|f| h.m <= f) {
                self.lead_in_cut = LeadInCut::AlreadyFed(fed.unwrap_or(0));
                continue;
            }
            let (geometry, straddle, decoder) = selection.get_or_insert_with(|| {
                let geometry = self.channel_geometry(centers, n);
                let straddle = geometry.straddle_override(channel_cooldown_until, hop_counter);
                let decoder = geometry.decoder_override(channel_cooldown_until, hop_counter);
                (geometry, straddle, decoder)
            });
            let selected =
                geometry.select_exclusive(self, &h.power, channel_cooldown_until, hop_counter, n);
            let k = straddle.unwrap_or(selected);
            let k = decoder.unwrap_or(k);
            let k = straddle.unwrap_or(k);
            let raw_power = h.power[k];
            let (amp, raw_power) = self.hold_crash(raw_power.sqrt(), raw_power, h.hold);
            self.lead_in.push((amp, raw_power, h.sample_ts));
        }
    }

    /// MAN-30: drop lead-in entries from before `floor`, the sample this
    /// track's frequency was admitted from.
    fn trim_lead_in_before(&mut self, floor: u64) {
        self.lead_in.retain(|&(_, _, ts)| ts >= floor);
    }

    /// MAN-312 (SPEC §2.7): queue one decoder input entry onto `pending`,
    /// applying `crash_filter = "full"`'s decoder hold. An entry observed
    /// on a held crash hop (its `crash` flag, captured when the hop was
    /// observed so it stays right under the MAN-194 refiner delay) keeps
    /// its timestamp and SNR but takes `(amplitude, raw_power)` from
    /// before the band-wide lift crossed the threshold: the channelizer
    /// smears a crash over every channel for tens of hops, and the decoder
    /// would otherwise read that energy as a mark. The pre-onset value,
    /// not zero, so a crash inside a mark does not split it into two.
    fn queue_input(&mut self, e: DecoderInputEntry) {
        let (amp, raw_power, spectral_ref_power, sample_ts, snr_db, freq_hz, crash) = e;
        let (amp, raw_power) = self.hold_crash(amp, raw_power, crash);
        self.pending.push((
            amp,
            raw_power,
            spectral_ref_power,
            sample_ts,
            snr_db,
            freq_hz,
        ));
    }

    /// MAN-199: the one close routine, for every way a track's decoder
    /// stops: end of stream, a discontinuity, DORMANT entry and every
    /// `CloseReason`. Drains the refiner backlog into `pending` (MAN-194:
    /// a buffered-but-undelivered real observation is not dropped with the
    /// removed `Track`), pushes the lead-in and then `pending` through the
    /// decoder (MAN-202 gap markers in order, then any left), finishes the
    /// decoder as `flush` allows (see [`CloseFlush`]) and publishes garbles
    /// (MAN-118). Without the drain, `finish()`'s "true final speed" could
    /// be stale by up to a full batch's worth of queued samples (Codex
    /// review on PR #154, round 6), exactly the state a held-back
    /// `manta-spot` Beacon-WPM candidate needs at `TrackClosed` time.
    ///
    /// `has_emitted` is set if the flush produced an event, so a caller's
    /// MAN-19 `TrackClosed` gate counts the close's own output, as
    /// `close_all` always has: the flush's events come first, so "a
    /// `TrackClosed` only for a track that produced another event" still
    /// holds literally. A track holding no decoder (a candidate, a DORMANT
    /// track, or MAN-313 unqualified) drops its queues and returns nothing.
    fn close(
        &mut self,
        flush: CloseFlush,
        quality: Option<&DecodeQualityObserver>,
    ) -> Vec<DecoderEvent> {
        self.drain_refiner_into_pending();
        let lead_in = std::mem::take(&mut self.lead_in);
        let mut pending = std::mem::take(&mut self.pending);
        let Some(decoder) = self.decoder.as_mut() else {
            self.input_gaps.clear();
            return Vec::new();
        };
        let mut events: Vec<DecoderEvent> = Vec::new();
        push_lead_in(decoder, lead_in, &mut events);
        push_pending(
            decoder,
            &mut self.snr_peak_db,
            &mut pending,
            &mut self.input_gaps,
            quality,
            &mut events,
        );
        apply_remaining_gaps(decoder, &mut self.input_gaps, &mut events);
        events.extend(match flush {
            CloseFlush::Forced => decoder.finish(),
            CloseFlush::SpeedOnly => decoder.finish_speed_only(),
        });
        publish_garbles(decoder, &mut self.garbles_published, quality);
        self.has_emitted |= !events.is_empty();
        events
    }

    /// MAN-202: an unknown-length input gap reaches this track at the hop
    /// stamped `first_ts`. The refiner's backlog is drained into `pending`
    /// first (MAN-194's order: those entries are pre-gap and complete),
    /// then the refiner, the crash hold's clean history, the phase history
    /// and the MAN-627 limiter's retained peak are reset, because their
    /// windows would span the splice. The decoder applies the gap when its
    /// pending drain reaches `first_ts`.
    /// A track holding no decoder and no queued entry (a DORMANT track, or a
    /// candidate that has queued nothing) has no state spanning the gap, so
    /// it takes no marker: otherwise the decoder it leases later would
    /// start in the post-gap resync and drop its first word for nothing.
    fn note_input_gap(&mut self, first_ts: u64) {
        self.drain_refiner_into_pending();
        if let Some(refiner) = self.refiner.as_mut() {
            refiner.reset();
        }
        self.refiner_hops_since_reset = 0;
        self.clean_hist.clear();
        self.phase_hist.clear();
        // MAN-627: a pre-gap neighbour peak must not cap post-gap input.
        self.adj_limit.clear_peak();
        if self.decoder.is_some() || !self.pending.is_empty() || !self.lead_in.is_empty() {
            self.input_gaps.push_back(first_ts);
        }
    }

    /// MAN-108 (SPEC §2.4): HANG -> DORMANT. Flushes the decoder exactly as
    /// a `HangExpired` close does (`Track::close` with `CloseFlush::Forced`:
    /// the hang is an observed RF gap) and drops
    /// it, resetting the per-decoder state a fresh decoder must not
    /// inherit. Identity, centroid, ownership, keying evidence and
    /// `has_emitted` are kept. Returns the flush.
    fn go_dormant(&mut self, quality: Option<&DecodeQualityObserver>) -> Vec<DecoderEvent> {
        let events = self.close(CloseFlush::Forced, quality);
        self.decoder = None;
        self.adj_limit.release();
        self.pending.clear();
        self.lead_in.clear();
        self.input_gaps.clear();
        self.refiner = None;
        if self.steered.is_some() {
            self.steered = Some(SteeredFrontend::default());
        }
        self.envelope.clear();
        self.refiner_channel = None;
        self.refiner_hops_since_reset = 0;
        self.clean_hist.clear();
        self.snr_peak_db = f32::NEG_INFINITY;
        self.garbles_published = 0;
        events
    }

    /// MAN-108 (SPEC §2.4): DORMANT -> ACTIVE. Leases a fresh decoder under
    /// the same `id`, deliberately not the old one's timing: a decoder that
    /// lost lock in the fade was measured to stay at the wrong speed.
    fn reacquire(&mut self, id: u32, cfg: &DecodeConfig, freq_hz: f64) {
        let mut decoder = TrackDecoder::new(id, cfg.clone());
        decoder.set_freq_hz(freq_hz);
        self.decoder = Some(decoder);
        // MAN-627: a fresh lease guards from the track's current centre.
        self.adj_limit.seed(self.center);
    }

    /// Query the current lifecycle state. SPEC §2.4.
    // Temporary: no non-test caller yet until a later task filters/reports
    // tracks by lifecycle state (e.g. spot output limited to ACTIVE tracks).
    #[allow(dead_code)]
    pub(crate) fn state(&self) -> LifecycleState {
        self.lifecycle.state()
    }

    /// SPEC §2.5: owned channel indices for this hop's ownership checks.
    /// Wraps modulo `n_channels`: the channelizer's channel index is a
    /// circular FFT bin ordering over the full complex baseband (SPEC
    /// §1.1), so channel 0 and channel `n_channels-1` are genuinely
    /// frequency-adjacent, as are the ±Nyquist bins at the midpoint.
    fn owned(&self, n_channels: usize) -> [usize; 3] {
        let c = self.center.round() as i64;
        let n = n_channels as i64;
        [
            ((c - 1).rem_euclid(n)) as usize,
            (c.rem_euclid(n)) as usize,
            ((c + 1).rem_euclid(n)) as usize,
        ]
    }

    /// Max-power channel among this track's owned set this hop. SPEC §2.5
    /// ("max-power selection").
    fn select_channel(&self, power: &[f32], n_channels: usize) -> usize {
        let owned = self.owned(n_channels);
        owned
            .into_iter()
            .max_by(|&a, &b| power[a].partial_cmp(&power[b]).unwrap())
            .unwrap()
    }

    /// MAN-197 (Codex review, PR #301): the live-track counterpart of the
    /// spawn gate's `spawn_window_cooling_down`. A candidate born two bins
    /// from a cooling channel passes the spawn gate legitimately, yet a
    /// stronger neighbour can drag `center` across the rounding boundary
    /// until `owned` includes that channel -- so a live track's max-power
    /// selection must skip channels still serving a post-`Silent`
    /// cooldown, or the track keeps decoding the silenced birdie for a
    /// whole extra GC cycle inside the cooldown window. Identical to
    /// `select_channel` unless the max-power owned channel is cooling
    /// (only the absorbed-birdie case changes). Falls back to the plain
    /// max-power channel when *every* owned channel is cooling (possible
    /// only for a track that predates the close or drifted fully onto the
    /// cooldown window; the spawn gate blocks fresh births there).
    fn select_live_channel(
        &self,
        power: &[f32],
        n_channels: usize,
        channel_cooldown_until: &[u64],
        hop_counter: u64,
    ) -> usize {
        let plain = self.select_channel(power, n_channels);
        if channel_cooldown_until[plain] <= hop_counter {
            return plain;
        }
        self.owned(n_channels)
            .into_iter()
            .filter(|&ch| channel_cooldown_until[ch] <= hop_counter)
            .max_by(|&a, &b| power[a].partial_cmp(&power[b]).unwrap())
            .unwrap_or(plain)
    }

    /// MAN-112: cooldown first, then nearest-centre association, with ids
    /// breaking exact ties. MAN-524: only a track within `own` of `k` can
    /// break exclusivity, so the index visits just those; the predicate is
    /// the old `all` body under an exact negation.
    fn channel_exclusive(&self, k: usize, centers: &CenterIndex, n: usize) -> bool {
        let own = channel_distance(k as f64, self.center, n);
        !centers.any_near(k as f64, own, |id, center| {
            note_near_read(NearPass::Ownership);
            id != self.id && {
                let other = channel_distance(k as f64, center, n);
                !(own < other || (own == other && self.id < id))
            }
        })
    }

    #[cfg(test)]
    fn select_exclusive(
        &self,
        centers: &CenterIndex,
        power: &[f32],
        cooldown: &[u64],
        now: u64,
        n: usize,
    ) -> usize {
        self.owned(n)
            .into_iter()
            .filter(|&k| cooldown[k] <= now && self.channel_exclusive(k, centers, n))
            .max_by(|&a, &b| power[a].total_cmp(&power[b]))
            .unwrap_or_else(|| self.select_live_channel(power, n, cooldown, now))
    }

    /// F1: isolated tracks retain the drift/fading-tolerant selected input.
    /// Use the home channel only when a neighboring track can contaminate it.
    #[cfg(test)]
    fn decoder_channel(
        &self,
        selected: usize,
        centers: &CenterIndex,
        cooldown: &[u64],
        now: u64,
        n: usize,
    ) -> usize {
        let home = (self.center.round() as i64).rem_euclid(n as i64) as usize;
        let neighbor = self.has_decoder_neighbor(centers, n);
        if neighbor && cooldown[home] <= now && self.channel_exclusive(home, centers, n) {
            home
        } else {
            selected
        }
    }

    /// A straddle channel facing a close neighbor carries its keying
    /// sidebands. Select the opposite straddle channel consistently across
    /// key-up and key-down, retaining exclusivity and cooldown checks.
    #[cfg(test)]
    fn select_straddle_channel(
        &self,
        selected: usize,
        centers: &CenterIndex,
        cooldown: &[u64],
        now: u64,
        n: usize,
    ) -> usize {
        if !self.is_straddled() {
            return selected;
        }
        let candidate = self.straddle_candidate(centers, n).unwrap_or(selected);
        if cooldown[candidate] <= now && self.channel_exclusive(candidate, centers, n) {
            candidate
        } else {
            selected
        }
    }

    fn has_decoder_neighbor(&self, centers: &CenterIndex, n: usize) -> bool {
        centers.any_near(self.center, 2.5, |id, c| {
            note_near_read(NearPass::Ownership);
            id != self.id && channel_distance(c, self.center, n) < 2.5
        })
    }

    fn straddle_candidate(&self, centers: &CenterIndex, n: usize) -> Option<usize> {
        if !self.is_straddled() {
            return None;
        }
        let mut nearest = StraddleNeighbor::default();
        centers.any_near(self.center, STRADDLE_NEIGHBOR_CH, |id, center| {
            note_near_read(NearPass::Ownership);
            if id != self.id {
                nearest.consider(id, center, channel_distance(center, self.center, n));
            }
            false
        });
        nearest.channel_away(self.center, n)
    }

    fn is_straddled(&self) -> bool {
        // Preserve the old fall-through for unordered (non-finite) centres.
        !matches!(
            (self.center - self.center.round()).abs().partial_cmp(&0.40),
            Some(std::cmp::Ordering::Less)
        )
    }

    /// Share one bounded visit across the three owned channels and both
    /// decoder overrides. A competitor that ties or beats an owned channel
    /// (at most 1.5 channels away) is within 3.0 channels by the circular
    /// triangle inequality. Include slack for both legacy window edges.
    fn channel_geometry(&self, centers: &CenterIndex, n: usize) -> ChannelGeometry {
        let owned = self.owned(n);
        if !centers.supports_bounds(self.center) {
            let exclusive = owned.map(|k| self.channel_exclusive(k, centers, n));
            return ChannelGeometry {
                owned,
                exclusive,
                neighbor: self.has_decoder_neighbor(centers, n),
                straddle: self.straddle_candidate(centers, n).filter(|&k| {
                    match owned.iter().position(|&ch| ch == k) {
                        Some(i) => exclusive[i],
                        None => self.channel_exclusive(k, centers, n),
                    }
                }),
                isolated_at: None,
            };
        }

        let mut own_distances = None;
        let mut exclusive = [true; 3];
        let mut neighbor = false;
        let mut nearest = StraddleNeighbor::default();
        let straddled = self.is_straddled();
        centers.any_near(
            self.center,
            3.0 + 2.0 * neighbours::NEAR_SLACK_CH,
            |id, center| {
                note_near_read(NearPass::Ownership);
                if id == self.id {
                    return false;
                }
                let own = own_distances.get_or_insert_with(|| {
                    owned.map(|k| channel_distance(k as f64, self.center, n))
                });
                for (i, &k) in owned.iter().enumerate() {
                    if exclusive[i] {
                        let other = channel_distance(k as f64, center, n);
                        exclusive[i] = own[i] < other || (own[i] == other && self.id < id);
                    }
                }
                let distance = channel_distance(center, self.center, n);
                neighbor |= distance < 2.5;
                if straddled {
                    nearest.consider(id, center, distance);
                }
                false
            },
        );
        ChannelGeometry {
            owned,
            exclusive,
            neighbor,
            straddle: nearest.channel_away(self.center, n).filter(|&candidate| {
                owned
                    .iter()
                    .zip(exclusive)
                    .any(|(&k, exclusive)| k == candidate && exclusive)
            }),
            isolated_at: own_distances.is_none().then_some(self.center),
        }
    }

    fn observe_phase(&mut self, z: Complex64, snr_db: f64) {
        if snr_db >= FINE_FREQ_MIN_SNR_DB {
            self.update_centroid_phase(z);
        }
    }

    fn update_centroid_phase(&mut self, z: Complex64) {
        if let Some(raw) = phase_position(z, self.center) {
            if (raw - self.center).abs() <= CENTROID_OUTLIER_CH {
                self.center += CENTER_EMA_ALPHA * (raw - self.center);
                self.update_phase(z);
            }
        }
    }

    /// Power-only synthetic-hop fallback for the centroid. Live complex
    /// observations use the gated phase position instead (MAN-112).
    fn update_centroid(&mut self, k: usize, power: &[f32], n_channels: usize) {
        let k_minus = (k + n_channels - 1) % n_channels;
        let k_plus = (k + 1) % n_channels;
        if let Some(delta) = interpolate_offset(power[k_minus], power[k], power[k_plus]) {
            let raw = k as f64 + delta;
            self.center += CENTER_EMA_ALPHA * (raw - self.center);
        }
    }

    /// Fold one gated hop's `phase_lag_product` into `phase_z` (MAN-114).
    /// The product is not normalised, so a hop weighs in by its power:
    /// low-power keying transitions pull the estimate less than steady
    /// key-down.
    fn update_phase(&mut self, z: Complex64) {
        self.phase_z += CENTER_EMA_ALPHA * (z - self.phase_z);
    }

    /// Record `phase_z` at the start of an unsuppressed hop, before that
    /// hop's `update_phase` (MAN-114, Codex review PR #346).
    fn note_phase(&mut self) {
        self.phase_hist.push_back(self.phase_z);
        if self.phase_hist.len() > CRASH_MIN_HOPS as usize - 1 {
            self.phase_hist.pop_front();
        }
    }

    /// On the hop a crash is declared, undo the phase products of its
    /// `CRASH_MIN_HOPS - 1` lifted hops before it (MAN-114, Codex review
    /// PR #346). They were not yet flagged, and `phase_z` is power-weighted:
    /// a +100 dB crash's onset hops put a +6 dB signal's spot 19 Hz off
    /// (`freq_across_channel.rs`). `freq_hz` reports from `phase_hist`'s
    /// front, so nothing already queued carries those two hops either.
    fn rollback_phase(&mut self) {
        if let Some(&z) = self.phase_hist.front() {
            self.phase_z = z;
        }
        self.phase_hist.clear();
    }

    /// Absolute Hz for this track's current fine-frequency estimate,
    /// reported as `TrackDecoder`'s live `TrackMeta.freq_hz` (SPEC §5).
    /// `step_hop` calls this every hop a decoder exists to keep it current.
    ///
    /// **MAN-114: the reported position is the phase estimator, not
    /// `center`.** `phase_position(phase_z, center)` -- the argument of the
    /// power-weighted EMA of lag-1 phase products, unwrapped nearest
    /// `center` -- replaces SPEC §1.4's dB-domain parabola for the spot
    /// frequency. The parabola stays the ownership centroid (`center`), but
    /// AWGN on its weak neighbour bins biased it by up to ~38 Hz at
    /// fractional offsets inside a channel, on every channel table; the
    /// phase estimator measures within ~4 Hz across the channel (see
    /// `docs/DECISIONS/2026-10-17-man114-phase-difference-spot-frequency.md`).
    /// Falls back to `center` while `phase_z` is still zero (no gated hop
    /// yet, or power-only test hops with an empty `x`).
    ///
    /// **Deviates from SPEC §1.4's literal formula.** §1.4 specifies a
    /// lifetime power-weighted running mean with no decay
    /// (`Σ(k₀+δ_m)·P₀[m] / ΣP₀[m]`, accumulated from track birth). That
    /// formula is structurally incompatible with SPEC §7 V9's own "final
    /// freq within ±15 Hz of the drifted end frequency" pass criterion: an
    /// undecayed lifetime average of a linearly-drifting quantity converges
    /// toward the midpoint of the observed range, not the current/final
    /// value (measured 48.3 Hz error on V9's 120 s / 100 Hz drift, ~3x over
    /// tolerance). Both `center` and `phase_z` are live EMAs at the same
    /// `CENTER_EMA_ALPHA` instead, so the report tracks ongoing drift. See
    /// `docs/DECISIONS/2026-07-19-m2-detector-track-pool-pins.md` (item 5)
    /// for the full rationale.
    ///
    /// **Reported two unsuppressed hops late (MAN-114, Codex review PR
    /// #346).** The phase used is `phase_hist`'s front entry -- `phase_z`
    /// before the last `CRASH_MIN_HOPS - 1` unsuppressed hops -- not the
    /// live `phase_z`. Those are exactly the hops a crash declared on the
    /// next hop has `rollback_phase` undo, so no report (a queued
    /// `TrackMeta` entry, a promotion, the live state) ever carries their
    /// phase products before the crash detector has had its say on them.
    /// After a rollback, and through a crash, `phase_hist` is empty and the
    /// (already restored) `phase_z` is used. At α = 0.01 the two-hop lag is
    /// far below the estimator's own time constant.
    fn freq_hz(&self, center_freq_hz: f64, channel_spacing_hz: f64, n_channels: usize) -> f64 {
        let z = self.phase_hist.front().copied().unwrap_or(self.phase_z);
        let pos = phase_position(z, self.center).unwrap_or(self.center);
        let k0_freq = center_freq_hz
            + wrapped_channel_offset(self.birth_channel, n_channels) * channel_spacing_hz;
        k0_freq + (pos - self.birth_channel as f64) * channel_spacing_hz
    }

    /// MAN-30: the frequency the CW coverage check judges. `freq_hz` falls
    /// back to the channel centroid while no phase estimate exists; for an
    /// isolated birth (left on the integer channel centre) that can sit
    /// outside coverage the spawn admitted it into, so the admitted
    /// frequency stands until the track's own estimate is usable.
    fn cw_coverage_hz(
        &self,
        center_freq_hz: f64,
        channel_spacing_hz: f64,
        n_channels: usize,
    ) -> f64 {
        let z = self.phase_hist.front().copied().unwrap_or(self.phase_z);
        match self.cw_admitted_hz {
            Some(hz) if phase_position(z, self.center).is_none() => hz,
            _ => self.freq_hz(center_freq_hz, channel_spacing_hz, n_channels),
        }
    }
}

/// Centre-only facts for one selection snapshot. Power, phase and cooldown
/// remain inputs to the selection that uses these facts.
struct ChannelGeometry {
    owned: [usize; 3],
    exclusive: [bool; 3],
    neighbor: bool,
    straddle: Option<usize>,
    isolated_at: Option<f64>,
}

impl ChannelGeometry {
    fn eligible<'a>(&self, cooldown: &'a [u64], now: u64) -> impl Iterator<Item = usize> + use<'a> {
        self.owned
            .into_iter()
            .zip(self.exclusive)
            .filter_map(move |(k, exclusive)| (exclusive && cooldown[k] <= now).then_some(k))
    }

    fn select_exclusive(
        &self,
        track: &Track,
        power: &[f32],
        cooldown: &[u64],
        now: u64,
        n: usize,
    ) -> usize {
        self.eligible(cooldown, now)
            .max_by(|&a, &b| power[a].total_cmp(&power[b]))
            .unwrap_or_else(|| track.select_live_channel(power, n, cooldown, now))
    }

    fn straddle_override(&self, cooldown: &[u64], now: u64) -> Option<usize> {
        self.straddle
            .filter(|&candidate| cooldown[candidate] <= now)
    }

    fn decoder_override(&self, cooldown: &[u64], now: u64) -> Option<usize> {
        let home = self.owned[1];
        (self.neighbor && self.exclusive[1] && cooldown[home] <= now).then_some(home)
    }
}

struct StraddleNeighbor {
    distance: f64,
    peer: Option<(u32, f64)>,
}

impl Default for StraddleNeighbor {
    fn default() -> Self {
        Self {
            distance: STRADDLE_NEIGHBOR_CH,
            peer: None,
        }
    }
}

impl StraddleNeighbor {
    fn consider(&mut self, id: u32, center: f64, distance: f64) {
        // At equal distance the lower id wins. A first peer exactly at
        // STRADDLE_NEIGHBOR_CH is outside the strict threshold.
        let skip = distance > self.distance
            || (distance == self.distance && self.peer.is_none_or(|(best, _)| id > best));
        if !skip {
            self.distance = distance;
            self.peer = Some((id, center));
        }
    }

    fn channel_away(&self, center: f64, n: usize) -> Option<usize> {
        let (_, peer) = self.peer?;
        let span = n as f64;
        let direction = (peer - center + span / 2.0).rem_euclid(span) - span / 2.0;
        let away = if direction > 0.0 {
            center.floor()
        } else {
            center.ceil()
        };
        Some((away as i64).rem_euclid(n as i64) as usize)
    }
}

/// MAN-524: what one hop's per-track channel selection
/// (`TrackManager::select_channels`) reads besides the track itself: the
/// pre-loop centre snapshot, this hop and its lag partner, the floor and
/// the respawn cooldowns.
struct HopSelection<'a> {
    centers: &'a CenterIndex,
    hop: &'a HopOutput,
    prev_hop: Option<&'a HopOutput>,
    power_db: &'a [f64],
    floor: &'a FloorBank,
    cooldown: &'a [u64],
    now: u64,
    n: usize,
}

impl HopSelection<'_> {
    /// Before the neighbor has its own track, its stronger channel
    /// must not train this track: `k` feeds tracking (envelope, rise,
    /// SNR, phase) as well as decoder input. Reject measured carriers
    /// outside this identity's centroid gate, just as centroid
    /// updates do.
    fn phase_matches(&self, track: &Track, ch: usize) -> bool {
        if channel_distance(ch as f64, track.center, self.n) <= 1.0 {
            return true;
        }
        let floor = self.floor.effective_floor_db(ch);
        if self.power_db[ch] - floor < FINE_FREQ_MIN_SNR_DB
            || self
                .prev_hop
                .is_none_or(|prev| power_db(prev.power[ch]) - floor < FINE_FREQ_MIN_SNR_DB)
        {
            return true;
        }
        self.prev_hop
            .and_then(|prev| phase_lag_product(prev, self.hop, ch))
            .and_then(|z| phase_position(z, track.center))
            .is_none_or(|pos| (pos - track.center).abs() <= CENTROID_OUTLIER_CH)
    }
}

/// Orchestrates SPEC §2's real detector across all channels: per-channel
/// floor + gate (`manta-dsp::floor`), per-channel lifecycle state
/// machines (`Lifecycle`), and §2.5 adjacent-channel ownership, driving a
/// rayon-parallel decoder pool (ARCHITECTURE §10) via `process_hops`.
pub struct TrackManager {
    floor: FloorBank,
    gate: Gate,
    tracks: BTreeMap<u32, Track>,
    /// channel -> owning track_id, recomputed each hop. SPEC §2.5.
    owner_of: Vec<Option<u32>>,
    /// MAN-752: `(id, owned channels)` of every track, ascending id, as of
    /// the last `recompute_ownership`: the table `owner_of` was last made
    /// equal to. The next call repairs only the channels whose claimants
    /// differ from it.
    owner_claims: Vec<(u32, [usize; 3])>,
    /// MAN-752: channels `spawn` wrote since the last `recompute_ownership`.
    owner_overlay: Vec<usize>,
    /// MAN-752: `recompute_ownership` scratch: the next `owner_claims`,
    /// the channels to repair, and a per-channel mark (all false between
    /// calls).
    owner_claims_next: Vec<(u32, [usize; 3])>,
    owner_touched: Vec<usize>,
    owner_mark: Vec<bool>,
    /// MAN-752: the neighbour index's buffers, refreshed per pass instead
    /// of rebuilt. Its contents never outlive the pass that refreshed it.
    center_scratch: CenterIndex,
    merge_pairs: neighbours::MergePairs,
    next_id: u32,
    /// MAN-13 (D3): the first id this manager's input owns and the step
    /// between its ids (`crate::multi::TrackIdSpace`). `1`/`1` with one
    /// input, today's numbering.
    id_first: u32,
    id_stride: u32,
    /// MAN-680 (D6): the exclusive upper id of this manager's block;
    /// `None` wraps only at u32 overflow.
    id_limit: Option<u32>,
    cfg: DetectorConfig,
    decode_cfg: DecodeConfig,
    hop_counter: u64,
    cw_policy: crate::cw_segments::Policy,
    cw_clock: crate::cw_segments::Clock,
    cw_epoch: i64,
    cw_epoch_nanoseconds: u32,
    cw_ranges: Option<std::sync::Arc<crate::cw_segments::Ranges>>,
    /// The last coverage change: the first sample it applies to and the
    /// ranges before it, so a lead-in never replays hops from before a
    /// frequency was admitted.
    cw_change: Option<(u64, Option<std::sync::Arc<crate::cw_segments::Ranges>>)>,
    cw_factor: f64,
    cw_fs: f64,
    center_freq_hz: f64,
    /// Hz per channel (`fs / n_channels`), the unit `Track::freq_hz` (SPEC
    /// §1.1/§1.4) converts its channel-index centroid into absolute Hz.
    channel_spacing_hz: f64,
    /// Issue #26: per-`CloseReason` close counts, read via `close_counts`.
    close_counts: CloseCounts,
    /// MAN-198: the loss funnel's trace; `None` (the default) records
    /// nothing.
    funnel: Option<std::sync::Arc<crate::funnel::FunnelTrace>>,
    /// MAN-198: the current hop's `sample_ts`, kept only while `funnel` is
    /// set, for close records made outside `step_hop`'s own scope.
    funnel_ts: u64,
    /// MAN-171: channel -> hop_counter before which a new CANDIDATE may not
    /// spawn on that channel, set on a `CloseReason::Silent` closure (see
    /// `DetectorConfig::silent_respawn_cooldown_hops`). `0` (the default,
    /// always `<= hop_counter`) means no active cooldown.
    channel_cooldown_until: Vec<u64>,
    /// MAN-115: channelizer hops with `m` below this are the zero-padding
    /// pre-roll and are skipped by `process_hops`. See `skip_preroll_hops`.
    preroll_hops: u64,
    /// MAN-118: where garbles and per-track rail ratios are published.
    /// `None` (the default) skips both. See `set_quality_observer`.
    quality: Option<Arc<DecodeQualityObserver>>,
    /// MAN-314 (SPEC §2.6): the RTTY detector, `None` when
    /// `DetectorConfig::rtty_filter` is off.
    fsk: Option<FskDetector>,
    /// MAN-314: every RTTY signal ever marked, in marking order (the
    /// oldest cleared entries are dropped past `RTTY_LOG_CAP` while
    /// `rtty_log_capped`).
    rtty_log: Vec<RttyLogEntry>,
    /// MAN-314: apply `RTTY_LOG_CAP` to `rtty_log`; true unless
    /// `keep_full_rtty_history` was called.
    rtty_log_capped: bool,
    /// MAN-314: bumped whenever a block changes the marked set or a marked
    /// signal's metadata.
    rtty_changes: u64,
    /// MAN-314: sample timestamp of the hop whose block made the latest
    /// `rtty_changes` bump; 0 before the first.
    rtty_changed_sample_ts: u64,
    /// MAN-313 (SPEC §2.8): the band co-modulation classifier, `None` when
    /// `DetectorConfig::non_cw_filter` is off.
    comod: Option<CoModDetector>,
    /// MAN-313: per-hop gate-smoothed SNR handed to `comod`, reused.
    comod_snr_buf: Vec<f64>,
    /// MAN-313: every CANDIDATE -> ACTIVE confirmation so far, qualified as
    /// keyed CW or not. Never reset. See `confirmations`.
    confirmations: u64,
    /// MAN-324: per channel, whether the rise test passed on any hop since
    /// the last `take_channel_levels`. `None` (the default) skips it; no
    /// decode logic reads it.
    rise_seen: Option<Vec<bool>>,
    /// MAN-324: per channel, whether its centre lies inside the source's
    /// RF passband, for `take_channel_levels`. `None` (full Nyquist band,
    /// the default) reports every channel.
    rf_channels: Option<Vec<bool>>,
    /// MAN-196: per channel, whether its centre lies inside the source's
    /// trusted band -- the band inside which the source's own filtering
    /// keeps channels within 1 dB of flat (a decimator's transition band
    /// beyond it corrupts frequency estimates, spawns duplicate tracks
    /// and folds above-Nyquist carriers into promotions). `None` (the
    /// default, no boundary supplied) vetoes nothing, so every
    /// non-decimated source is behaviour-identical to before. Read by the
    /// spawn scan ONLY (`trusted_vetoes_spawn`): never a close path,
    /// never a decode hold -- the MAN-314 key-up-gap lesson.
    trusted_channels: Option<Vec<bool>>,
    /// MAN-273: per channel, whether its centre lies within the analytic
    /// front end's DC/Nyquist guard (`set_guard_hz`). `None` (guard 0.0,
    /// the default) vetoes nothing. Spawn scan only, like
    /// `trusted_channels`.
    guard_channels: Option<Vec<bool>>,
    /// MAN-311: raw RF channel centers inside digital windows, spawn-only.
    /// Built once per receiver; disabled filtering allocates no mask.
    digital_channels: Option<Vec<bool>>,
    /// MAN-273 D3: whether the source is analytic (built from real input,
    /// `IqSource::analytic_guard_hz() > 0.0`), so channel `k`'s mirror
    /// `(n - k) % n` carries only the image of whatever sits on `k`.
    /// Spawn scan only (`mirror_vetoes_spawn`). Off by default.
    mirror_image_guard: bool,
    /// MAN-273: spawns per birth channel since construction, and their
    /// total -- the spawn census tests assert on (test builds only; not a
    /// metric).
    #[cfg(test)]
    spawns_by_channel: Vec<u64>,
    /// MAN-752: channels `recompute_ownership` repaired since construction
    /// (test builds only; the steady-hop test asserts none).
    #[cfg(test)]
    owner_repairs: u64,
    /// MAN-752 (test builds only): run the spawn scan without its
    /// rise/local-peak screen, as before MAN-752, for differential tests.
    #[cfg(test)]
    spawn_scan_unscreened: bool,
    /// MAN-752: neighbour-mask reads checked against the whole-band pass
    /// (test builds only).
    #[cfg(test)]
    edge_reads_checked: u64,
    total_spawns: u64,
    /// MAN-312 (SPEC §2.7): the band-wide static-crash detector. Every
    /// channel is live until `set_rf_passband_hz` narrows it to the
    /// source's real passband.
    crash: CrashDetector,
    /// MAN-108 (SPEC §2.4): the flush of every decoder released at
    /// HANG -> DORMANT since the last `process_hops` drained it. Kept apart
    /// from `drain_pool`'s output and placed ahead of it, so the old
    /// decoder's events (a `SpeedUpdate` sorts at ts 0) cannot sort after a
    /// same-batch woken decoder's under the batch's stable sort.
    dormant_flush: Vec<DecoderEvent>,
    /// MAN-202: hops at which an unknown-length input gap applies
    /// (`note_input_gap`), oldest first.
    input_gap_hops: VecDeque<u64>,
    /// MAN-202: how many unknown-length input gaps this manager has applied.
    continuity_epoch: u64,
    /// MAN-108: DORMANT -> ACTIVE re-acquisitions so far. See
    /// `reacquisition_count`; counted in test builds only.
    #[cfg(test)]
    reacquisitions: u64,
    /// MAN-114: the previous hop `step_hop` saw, the lag partner of
    /// `phase_lag_product`. Kept across `process_hops` calls so chunking
    /// cannot change a track's frequency; its buffers are reused hop to
    /// hop.
    prev_hop: Option<HopOutput>,
    /// MAN-613: the last `NEIGHBOUR_EDGE_LOOKBACK` hops' per-channel power
    /// in dB, oldest first, and this hop's edge peaks
    /// (`neighbour_edge_peaks`). Empty unless the experiment is on.
    /// MAN-752: the peaks are computed per channel on first read, and the
    /// lookback rotates after the drive's last read.
    edge_past_db: VecDeque<Vec<f64>>,
    edge_peaks: EdgePeakCache,
    /// MAN-199: the last `LEAD_IN_HOPS` hops' power spectra, from which a
    /// newly leased decoder's lead-in is built.
    history: HopHistory,
    /// MAN-199: how many recorded hops a lead-in replays (`LEAD_IN_HOPS`).
    lead_in_hops: usize,
    /// MAN-199: per channel, the last hop at which a track centred there
    /// queued decoder input. A lead-in starts after it.
    last_fed_hop: Vec<Option<u64>>,
    /// MAN-208: per-track retained decoder inputs for refinement replay.
    refine_buf: crate::refine::RefineBuffers,
    refine_now_ts: u64,
    /// MAN-208: the deterministic, budget-bounded refinement scheduler.
    refine: crate::refine::RefineScheduler,
    /// MAN-208, multi-input front ends: `Some` routes what this manager
    /// would retain to the shared back end instead (`take_refine_feed`).
    refine_export: Option<Vec<crate::refine::RefineFeed>>,
    /// MAN-760: how often `drain_pool` entered the rayon pool. Tests only:
    /// it pins that a batch with nothing queued does not wake the pool.
    #[cfg(test)]
    pool_passes: u64,
}

/// MAN-312 (SPEC §2.7): the channels inside `rf_passband_hz` with one
/// channel of margin at each edge, or every channel when the passband
/// covers the full Nyquist band (the `IqSource` default; file, Soapy and
/// HPSDR sources; `DecimatingSource`'s clamp). A band-wide event has to be
/// judged where the source carries RF: outside a KiwiSDR's ±5 kHz the
/// channels hold only the stream's residual noise, which a crash never
/// lifts, so an all-channel quartile would miss every crash there.
fn crash_live_set(
    sample_rate_hz: f64,
    rf_passband_hz: (f64, f64),
    n_channels: usize,
) -> Vec<usize> {
    let (lo, hi) = rf_passband_hz;
    if lo <= -sample_rate_hz / 2.0 && hi >= sample_rate_hz / 2.0 {
        return (0..n_channels).collect();
    }
    let spacing = sample_rate_hz / n_channels as f64;
    (0..n_channels)
        .filter(|&k| {
            let f = wrapped_channel_offset(k, n_channels) * spacing;
            f >= lo + spacing && f <= hi - spacing
        })
        .collect()
}

/// MAN-312 (SPEC §2.7): how many channels the static-crash detector would
/// judge for a source at `sample_rate_hz` reporting `rf_passband_hz` --
/// the rule `TrackManager::set_rf_passband_hz` applies. Below
/// `CRASH_MIN_LIVE_CHANNELS` the detector is inactive; `manta run` uses
/// this to say so once at start-up.
pub fn crash_live_channels(sample_rate_hz: f64, rf_passband_hz: (f64, f64)) -> usize {
    let n_channels =
        ((sample_rate_hz / manta_dsp::channelizer::CHANNEL_SPACING_HZ).round() as usize).max(1);
    crash_live_set(sample_rate_hz, rf_passband_hz, n_channels).len()
}

/// MAN-314: bound on `TrackManager::rtty_signals` for a long-running
/// daemon; past it the oldest cleared entries are dropped. Not applied
/// after `TrackManager::keep_full_rtty_history`.
const RTTY_LOG_CAP: usize = 4096;

/// MAN-314: one RTTY signal the detector marked (SPEC §2.6). Frequencies
/// are absolute Hz before any ppm calibration.
#[derive(Debug, Clone, PartialEq)]
pub struct RttyLogEntry {
    /// Latest diagnostic text decoded after recognition, at most 256 characters.
    pub decoded_text: String,
    /// `manta_dsp::fsk::FskSignal::id`, stable while the signal is marked.
    pub id: u32,
    /// Upper tone.
    pub mark_hz: f64,
    /// Lower tone.
    pub space_hz: f64,
    /// Nearest standard shift (170/200/425/450/850 Hz).
    pub shift_hz: f64,
    /// `mark_hz - space_hz` as measured.
    pub measured_shift_hz: f64,
    /// Sample timestamp of the hop that marked it.
    pub marked_sample_ts: u64,
    /// Sample timestamp of the hop that cleared it; `None` while marked.
    pub cleared_sample_ts: Option<u64>,
}

/// MAN-273 D3: how much stronger (raw `hop.power`, dB) a channel must be
/// than every channel within one of its mirror before an analytic source
/// may spawn on it.
const MIRROR_POWER_MARGIN_DB: f32 = 3.0;

/// MAN-196: per-channel mask, true iff the channel's centre
/// (`wrapped_channel_offset(k, n) * spacing`, SPEC §1.1 f(k)) lies inside
/// `[lo, hi]`. The shared body of `set_rf_passband_hz`'s reporting mask
/// and `set_trusted_band_hz`'s veto mask (the crash set keeps its own
/// margin-channel variant in `crash_live_set`: a band-wide quartile
/// judgment wants one channel of margin, a per-channel centre test does
/// not).
fn channels_within(channel_spacing_hz: f64, lo: f64, hi: f64, n: usize) -> Vec<bool> {
    (0..n)
        .map(|k| {
            let f = wrapped_channel_offset(k, n) * channel_spacing_hz;
            f >= lo && f <= hi
        })
        .collect()
}

impl crate::refine::RefinePass for TrackManager {
    fn refine_pass(&mut self, validator: &mut manta_spot::Validator) -> Vec<manta_spot::Spot> {
        self.refine_step(validator)
    }
}

impl TrackManager {
    /// A fresh manager over `n_channels` channels, configured per
    /// `DetectorConfig`, with a decoder pool configured per `DecodeConfig`.
    /// SPEC §2, §5.
    pub fn new(
        n_channels: usize,
        fs: f64,
        center_freq_hz: f64,
        detector_cfg: DetectorConfig,
        decode_cfg: DecodeConfig,
    ) -> Self {
        let refine_buf = crate::refine::RefineBuffers::new(&decode_cfg.refine);
        let refine = crate::refine::RefineScheduler::new(&decode_cfg, fs);
        TrackManager {
            floor: FloorBank::new(n_channels),
            gate: Gate::new(
                n_channels,
                detector_cfg.on_snr_db,
                detector_cfg.off_snr_db,
                &detector_cfg.integrator_hops,
            )
            .with_ema_rise(detector_cfg.on_snr_db.max(EMA_RISE_MIN_SNR_DB)),
            tracks: BTreeMap::new(),
            owner_of: vec![None; n_channels],
            owner_claims: Vec::new(),
            owner_overlay: Vec::new(),
            owner_claims_next: Vec::new(),
            owner_touched: Vec::new(),
            owner_mark: vec![false; n_channels],
            center_scratch: CenterIndex::default(),
            merge_pairs: neighbours::MergePairs::default(),
            next_id: 1,
            id_first: 1,
            id_stride: 1,
            id_limit: None,
            cfg: detector_cfg,
            decode_cfg,
            hop_counter: 0,
            center_freq_hz,
            channel_spacing_hz: fs / n_channels as f64,
            cw_policy: Default::default(),
            cw_clock: Default::default(),
            cw_epoch: 0,
            cw_epoch_nanoseconds: 0,
            cw_ranges: None,
            cw_change: None,
            cw_factor: 1.0,
            cw_fs: fs,
            close_counts: CloseCounts::default(),
            funnel: None,
            funnel_ts: 0,
            channel_cooldown_until: vec![0; n_channels],
            preroll_hops: 0,
            quality: None,
            fsk: detector_cfg.rtty_filter.then(|| {
                let blocks = detector_cfg.rtty_dwell_hops / FSK_BLOCK_HOPS as u64;
                FskDetector::new(n_channels, u32::try_from(blocks).unwrap_or(u32::MAX))
            }),
            rtty_log: Vec::new(),
            rtty_log_capped: true,
            rtty_changes: 0,
            rtty_changed_sample_ts: 0,
            rise_seen: None,
            rf_channels: None,
            trusted_channels: None,
            guard_channels: None,
            digital_channels: detector_cfg.digital_window_filter.then(|| {
                (0..n_channels)
                    .map(|k| {
                        crate::digital_windows::contains(
                            center_freq_hz
                                + wrapped_channel_offset(k, n_channels) * fs / n_channels as f64,
                        )
                    })
                    .collect()
            }),
            mirror_image_guard: false,
            #[cfg(test)]
            spawns_by_channel: vec![0; n_channels],
            #[cfg(test)]
            owner_repairs: 0,
            #[cfg(test)]
            spawn_scan_unscreened: false,
            #[cfg(test)]
            edge_reads_checked: 0,
            total_spawns: 0,
            crash: CrashDetector::new(n_channels),
            dormant_flush: Vec::new(),
            input_gap_hops: VecDeque::new(),
            continuity_epoch: 0,
            #[cfg(test)]
            reacquisitions: 0,
            prev_hop: None,
            edge_past_db: VecDeque::new(),
            edge_peaks: EdgePeakCache::default(),
            history: HopHistory::new(LEAD_IN_HOPS),
            lead_in_hops: LEAD_IN_HOPS,
            last_fed_hop: vec![None; n_channels],
            comod: detector_cfg
                .non_cw_filter
                .then(|| CoModDetector::new(n_channels)),
            comod_snr_buf: Vec::with_capacity(n_channels),
            confirmations: 0,
            refine_buf,
            refine_now_ts: 0,
            refine,
            refine_export: None,
            #[cfg(test)]
            pool_passes: 0,
        }
    }

    /// MAN-313: how many tracks the detector has confirmed (CANDIDATE ->
    /// ACTIVE) so far, whether or not they went on to qualify as keyed CW
    /// and emit `TrackPromoted`. Doctor reads it to tell "signals, but none
    /// keyed CW" (`NotCw`) apart from "no signal at all".
    pub fn confirmations(&self) -> u64 {
        self.confirmations
    }

    /// MAN-324: start recording, per channel, whether the rise test passed
    /// on any hop, for `take_channel_levels`' `occupied`. Write-only from
    /// the detector's point of view, so events are unchanged.
    pub fn enable_occupancy_window(&mut self) {
        self.rise_seen = Some(vec![false; self.n_channels()]);
    }

    /// MAN-324: every channel's centre (raw Hz), effective noise floor and
    /// occupancy since the previous take, ascending in frequency. Only
    /// channels whose centre lies inside the source's RF passband
    /// (`set_rf_passband_hz`), so band state never describes spectrum the
    /// source does not deliver. Resets the occupancy window. `occupied` is
    /// always false unless `enable_occupancy_window` was called.
    pub fn take_channel_levels(&mut self) -> Vec<ChannelLevel> {
        let n = self.n_channels();
        let mut levels: Vec<ChannelLevel> = (0..n)
            .filter(|&k| self.rf_channels.as_ref().is_none_or(|r| r[k]))
            .map(|k| ChannelLevel {
                freq_hz: self.center_freq_hz
                    + wrapped_channel_offset(k, n) * self.channel_spacing_hz,
                floor_db: self.floor.effective_floor_db(k) as f32,
                occupied: self.rise_seen.as_ref().is_some_and(|r| r[k]),
            })
            .collect();
        levels.sort_by(|a, b| a.freq_hz.total_cmp(&b.freq_hz));
        if let Some(r) = self.rise_seen.as_mut() {
            r.iter_mut().for_each(|x| *x = false);
        }
        levels
    }

    /// Whether a track is still open, including a bare promotion that
    /// will not receive TrackClosed. Used to retire live-tap state.
    pub(crate) fn contains_track(&self, track_id: u32) -> bool {
        self.tracks.contains_key(&track_id)
    }

    /// MAN-324: the raw frequency of every track holding a decoder (the
    /// tracks `decoding_track_count` counts), in track-id order.
    pub fn decoding_track_freqs_hz(&self) -> Vec<f64> {
        let n = self.n_channels();
        self.tracks
            .values()
            .filter(|t| t.decoder.is_some())
            .map(|t| t.freq_hz(self.center_freq_hz, self.channel_spacing_hz, n))
            .collect()
    }

    /// MAN-312 (SPEC §2.7): judge static crashes over the channels inside
    /// the source's real RF passband (`IqSource::rf_passband_hz`, Hz
    /// relative to the centre). See `crash_live_set` for the rule.
    pub fn set_rf_passband_hz(&mut self, lo: f64, hi: f64) {
        let n = self.n_channels();
        let fs = self.channel_spacing_hz * n as f64;
        self.crash.set_live(crash_live_set(fs, (lo, hi), n));
        // MAN-324: live band state covers the delivered passband only.
        self.rf_channels = if lo <= -fs / 2.0 && hi >= fs / 2.0 {
            None
        } else {
            Some(channels_within(self.channel_spacing_hz, lo, hi, n))
        };
    }

    /// MAN-196: never spawn a candidate on a channel whose centre lies
    /// outside `[lo, hi]` (Hz relative to the centre) -- the source's
    /// trusted band, the band inside which its own filtering keeps
    /// channels within 1 dB of flat. `listen` supplies it from
    /// `IqSource::trusted_band_hz`, exactly as it supplies the RF
    /// passband above. **Spawns only**: no close path, no decode hold --
    /// a track that already exists on an untrusted channel keeps
    /// decoding (the MAN-314 splatter-shadow lesson: applying a veto to
    /// running tracks killed real CW in key-up gaps). A band covering
    /// the full Nyquist clears the mask, making the call a no-op --
    /// pinning that no-op is `unset_trusted_band_is_bit_identical_to_today`.
    pub fn set_trusted_band_hz(&mut self, lo: f64, hi: f64) {
        let n = self.n_channels();
        let fs = self.channel_spacing_hz * n as f64;
        self.trusted_channels = if lo <= -fs / 2.0 && hi >= fs / 2.0 {
            None
        } else {
            Some(channels_within(self.channel_spacing_hz, lo, hi, n))
        };
    }

    /// MAN-196: may no candidate spawn on channel `k`? True when a
    /// trusted band was supplied and `k`'s centre lies outside it. The
    /// RTTY-veto slot's shape (`rtty_vetoes_spawn`); consulted by the
    /// spawn scan only.
    fn trusted_vetoes_spawn(&self, k: usize) -> bool {
        self.trusted_channels.as_ref().is_some_and(|t| !t[k])
    }

    /// MAN-273: never spawn a candidate on a channel whose whole band lies
    /// within `guard_hz` of DC or of Nyquist -- where the source's
    /// real-to-analytic front end (`manta-dsp::hilbert`) leaks a real
    /// tone's negative-frequency image. `listen` supplies
    /// `max(DetectorConfig::guard_hz, IqSource::analytic_guard_hz)`.
    /// **Spawns only**, as `set_trusted_band_hz`: a running track on a
    /// guarded channel keeps decoding. `guard_hz <= 0.0` clears the mask
    /// (a no-op, pinned by `guard_zero_is_bit_identical_to_today`).
    ///
    /// The Nyquist rim yields to an installed trusted band (call
    /// `set_trusted_band_hz` first, as `listen`'s `new_segment` does): the
    /// leak it guards sat at the analytic front end's *input*-rate Nyquist,
    /// which a decimating source's stopband has already removed, so at a
    /// decimated rate the rim may not veto a channel the source's own
    /// filtering vouches for. Without the yield, `--capture-rate-hz` at
    /// 6000 Hz or below on rig audio masked the top of the advertised
    /// band (at 1500 Hz, every channel). The DC rim is unconditional:
    /// the near-DC leak survives decimation unchanged.
    pub fn set_guard_hz(&mut self, guard_hz: f64) {
        let n = self.n_channels();
        let spacing = self.channel_spacing_hz;
        let half = spacing * n as f64 / 2.0;
        // A channel straddling the guard edge keeps spawning: a 600 Hz
        // sidetone (channel 6 at 48 kHz, 515-609 Hz) must stay skimmable,
        // and the FIR already clears its contract floor there.
        self.guard_channels = (guard_hz > 0.0).then(|| {
            (0..n)
                .map(|k| {
                    let f = (wrapped_channel_offset(k, n) * spacing).abs();
                    f + spacing / 2.0 < guard_hz
                        || (f - spacing / 2.0 > half - guard_hz
                            && self.trusted_channels.as_ref().is_none_or(|t| !t[k]))
                })
                .collect()
        });
    }

    /// MAN-273: may no candidate spawn on channel `k`? True when a guard
    /// was set and `k`'s whole band lies inside it. Consulted by the spawn
    /// scan only.
    fn guard_vetoes_spawn(&self, k: usize) -> bool {
        self.guard_channels.as_ref().is_some_and(|g| g[k])
    }

    /// MAN-311: only the birth channel is masked; existing tracks may drift.
    fn digital_vetoes_spawn(&self, k: usize) -> bool {
        self.digital_channels.as_ref().is_some_and(|mask| mask[k])
    }

    /// MAN-273 D3: veto spawns on the mirror image of a stronger or owned
    /// channel -- for an analytic source only (`analytic` true when the
    /// source declares `IqSource::analytic_guard_hz() > 0.0`). Real audio
    /// has no negative frequencies, so its analytic signal's channel
    /// `(n - k) % n` holds only `k`'s leaked image; the Hilbert FIR also
    /// strips the noise there, so the image can clear its own local floor.
    /// Never enabled from `DetectorConfig::guard_hz`: a complex-IQ source
    /// carries real signals on both sides of DC.
    pub fn set_mirror_image_guard(&mut self, analytic: bool) {
        self.mirror_image_guard = analytic;
    }

    /// MAN-273 D3: may no candidate spawn on channel `k` because it is the
    /// image of its mirror? True when the mirror guard is on and a channel
    /// within one of `k`'s mirror is owned by a track, or its raw power
    /// this hop is within `MIRROR_POWER_MARGIN_DB` of `k`'s or above it
    /// (an ambiguous comparison defers the spawn to a later hop).
    fn mirror_vetoes_spawn(&self, k: usize, power: &[f32]) -> bool {
        if !self.mirror_image_guard {
            return false;
        }
        let n = self.n_channels();
        let m = (n - k) % n;
        let margin = 10f32.powf(MIRROR_POWER_MARGIN_DB / 10.0);
        [n - 1, 0, 1].iter().any(|&d| {
            let j = (m + d) % n;
            self.owner_of[j].is_some() || power[j] * margin >= power[k]
        })
    }

    /// MAN-273: spawns per birth channel since construction (the census).
    #[cfg(test)]
    pub(crate) fn spawns_by_channel(&self) -> &[u64] {
        &self.spawns_by_channel
    }

    /// MAN-273: every spawn since construction, the census's sum.
    pub(crate) fn total_spawns(&self) -> u64 {
        self.total_spawns
    }

    /// MAN-312: static crashes detected by this manager so far, in every
    /// `crash_filter` mode (including `"off"`).
    pub fn static_crash_count(&self) -> u64 {
        self.crash.count()
    }

    /// MAN-314: how many blocks changed the marked RTTY set or a marked
    /// signal's metadata; a consumer re-reads `rtty_signals` when this
    /// moves.
    pub fn rtty_changes(&self) -> u64 {
        self.rtty_changes
    }

    /// MAN-314: sample timestamp of the hop whose block made the latest
    /// `rtty_changes` bump, so the stream time at which `rtty_signals`
    /// last changed; 0 before the first change.
    pub fn rtty_changed_sample_ts(&self) -> u64 {
        self.rtty_changed_sample_ts
    }

    /// MAN-314: every RTTY signal marked so far (SPEC §2.6), in marking
    /// order; the currently marked set is the entries whose
    /// `cleared_sample_ts` is `None`. Past `RTTY_LOG_CAP` entries the
    /// oldest cleared ones are dropped, unless `keep_full_rtty_history`
    /// was called.
    pub fn rtty_signals(&self) -> &[RttyLogEntry] {
        &self.rtty_log
    }

    /// MAN-314: keep every `rtty_signals` entry instead of dropping the
    /// oldest cleared ones past `RTTY_LOG_CAP`. For `decode_samples`,
    /// whose `DecodeReport::rtty` lists every marked signal of a finite
    /// input; a stream keeps the cap. Call it before the first
    /// `process_hops`: entries already dropped are not restored.
    pub fn keep_full_rtty_history(&mut self) {
        self.rtty_log_capped = false;
    }

    /// MAN-314: sync `rtty_log` with the detector's marked set after a
    /// block that changed it.
    fn update_rtty_log(&mut self, sample_ts: u64) {
        let Some(fsk) = self.fsk.as_ref() else {
            return;
        };
        let n = self.owner_of.len() as f64;
        let to_hz =
            |j: f64| self.center_freq_hz + (j - (n / 2.0).floor()) * self.channel_spacing_hz;
        for e in self.rtty_log.iter_mut() {
            if e.cleared_sample_ts.is_none() && !fsk.signals().iter().any(|s| s.id == e.id) {
                e.cleared_sample_ts = Some(sample_ts);
            }
        }
        for s in fsk.signals() {
            let mark_hz = to_hz(s.high_j);
            let space_hz = to_hz(s.low_j);
            match self
                .rtty_log
                .iter_mut()
                .find(|e| e.id == s.id && e.cleared_sample_ts.is_none())
            {
                Some(e) => {
                    e.decoded_text.clone_from(&s.decoded_text);
                    e.mark_hz = mark_hz;
                    e.space_hz = space_hz;
                    e.shift_hz = s.nominal_shift_hz;
                    e.measured_shift_hz = s.measured_shift_hz;
                }
                None => self.rtty_log.push(RttyLogEntry {
                    id: s.id,
                    decoded_text: s.decoded_text.clone(),
                    mark_hz,
                    space_hz,
                    shift_hz: s.nominal_shift_hz,
                    measured_shift_hz: s.measured_shift_hz,
                    marked_sample_ts: sample_ts,
                    cleared_sample_ts: None,
                }),
            }
        }
        while self.rtty_log_capped && self.rtty_log.len() > RTTY_LOG_CAP {
            match self
                .rtty_log
                .iter()
                .position(|e| e.cleared_sample_ts.is_some())
            {
                Some(i) => {
                    self.rtty_log.remove(i);
                }
                None => break,
            }
        }
        self.rtty_changes += 1;
        self.rtty_changed_sample_ts = sample_ts;
    }

    /// MAN-313/MAN-372 (SPEC §2.8): may no CW candidate spawn on channel
    /// `k`? True inside a marked co-modulated (speech) span or a marked
    /// speech band. Spawns only (MAN-314's lesson): an existing or
    /// already-qualified track inside a later-marked band keeps its
    /// decoder until `NotCw`/`Unkeyed` close it.
    fn comod_vetoes_spawn(&self, k: usize) -> bool {
        self.comod
            .as_ref()
            .is_some_and(|c| c.in_span(k) || c.in_speech_band(k))
    }

    /// MAN-314 (SPEC §2.6): may no CW candidate spawn on channel `k`? True
    /// inside a marked RTTY signal's hard span, or inside its shadow below
    /// the shadow depth.
    fn rtty_vetoes_spawn(&self, k: usize) -> bool {
        let Some(fsk) = self.fsk.as_ref() else {
            return false;
        };
        fsk.in_hard_span(k)
            || fsk.shadow_vetoes_spawn(
                k,
                self.gate.smoothed_db(k) - self.floor.effective_floor_db(k),
            )
    }

    fn n_channels(&self) -> usize {
        self.owner_of.len()
    }

    /// The id the next spawned track will receive. MAN-73: used by
    /// `listen()`'s segment restart to carry the id sequence across a
    /// discontinuity, so a fresh segment's `TrackManager` never reuses an
    /// id from the segment it replaced.
    pub fn next_track_id(&self) -> u32 {
        self.next_id
    }

    /// Resume track id assignment from `next` instead of this manager's
    /// default of 1. MAN-73: used by `listen()`'s segment restart so ids
    /// are never reused within a session.
    pub fn resume_track_ids_from(&mut self, next: u32) {
        self.next_id = next;
    }

    /// MAN-13 (D3): number this manager's tracks `space.first`,
    /// `space.first + space.stride`, ... so several inputs feeding one
    /// validator never share a track id. Restarts the sequence at
    /// `space.first`; a segment restart then resumes from
    /// `next_track_id()`, which keeps the input's residue.
    pub(crate) fn set_track_id_space(&mut self, space: crate::multi::TrackIdSpace) {
        self.id_first = space.first.max(1);
        self.id_stride = space.stride.max(1);
        self.id_limit = space.limit;
        self.next_id = self.id_first;
    }

    /// Ignore every channelizer hop with `m < n`. MAN-115: callers that
    /// prepend `filter_len` zero samples (`decode_samples`, `listen`'s
    /// segments, `soak`) pass their `pad_hops`. Those hops' windows are
    /// all-zero or partial, read as -200 dB or far below the real noise,
    /// and would otherwise drag the floor (SPEC §2.1) to garbage and count
    /// against `warmup_hops`. Skipped hops never reach the floor, the gate
    /// or `hop_counter`.
    pub fn skip_preroll_hops(&mut self, n: u64) {
        self.preroll_hops = n;
    }

    /// MAN-118: publish every decoder's garbles, and each `Legacy` track's
    /// rail ratio once per SPEC §5 reporting interval, to `quality`. The
    /// observer is write-only from here, so decode output is unchanged.
    pub fn set_quality_observer(&mut self, quality: Option<Arc<DecodeQualityObserver>>) {
        self.quality = quality;
    }

    /// SPEC v2 §2.2's min-of-six-neighbors spectral reference for a
    /// track's centroid channel, converted from dB to linear power (the
    /// unit `NoiseTracker::push`'s `spectral_ref_power` expects). Always
    /// `Some` since `FloorBank::spectral_reference_db` has a real value
    /// for every channel from construction onward. A free function (not
    /// a `TrackManager` method) taking `&FloorBank` directly, so call
    /// sites that already hold a mutable borrow of one `self.tracks`
    /// entry (via `self.tracks.get_mut`) can still call this with
    /// `&self.floor` -- a method call would instead borrow all of `self`,
    /// conflicting with that live `self.tracks` borrow.
    ///
    /// Centered on the rounded CENTROID channel (matching
    /// `decoder_input`'s own `c = round(c_f)`), NOT `k` (Codex review,
    /// PR #178 round 4): `k` is the instantaneous max-power channel and
    /// can flicker on noise/QRM even while the true centroid stays put --
    /// the guard band this reference defines must stay centered on where
    /// the track actually is, not wherever `k` momentarily points. A
    /// populated-neighbor probe measured -50 dB at `k` vs the correct
    /// -90 dB at the centroid when the two differed.
    ///
    /// Callers must only invoke this where the result will actually be
    /// consumed (a decoder-present, non-`Legacy`-engine push) -- Codex
    /// review, PR #178 round 4: computing this unconditionally for every
    /// open track on every hop (including `Legacy`, which never reads
    /// `spectral_ref_power`, and CANDIDATE tracks with no decoder to feed
    /// it to) wasted ~225k-900k transcendental evaluations/sec at
    /// 300-1200 tracks.
    fn spectral_ref_power(floor: &FloorBank, center: f64) -> Option<f32> {
        let c = center.round() as usize;
        Some(10f64.powf(floor.spectral_reference_db(c) / 10.0) as f32)
    }

    /// Issue #26: per-`CloseReason` counts of every track closed so far
    /// (`Unconfirmed`/`HangExpired`/`Silent` from `Lifecycle`'s state
    /// machine, `Merged`/`Evicted` from `merge_converged`/`evict_over_cap`).
    /// SPEC §2.5 and ARCHITECTURE §4/§8 both describe these closes as
    /// "counted" -- this is the count. Published by `TrackLifecycleObserver`
    /// for soak metrics and /metrics, including source-end and outage closes.
    pub fn close_counts(&self) -> CloseCounts {
        self.close_counts
    }

    /// Count of tracks currently open (`self.tracks`, SPEC §2.5). Alongside
    /// `close_counts`, this is what MAN-19's 24h soak needs visible at
    /// every sample interval -- ROADMAP.md's M2 accept criterion ("track
    /// count and evictions visible in metrics").
    pub fn active_track_count(&self) -> usize {
        self.tracks.len()
    }

    /// MAN-13: the ids of every track this manager still holds, in id
    /// order, for a multi-input live tap's bookkeeping.
    pub(crate) fn track_ids(&self) -> Vec<u32> {
        self.tracks.keys().copied().collect()
    }

    /// Count of tracks the manager has actually *promoted* -- every track
    /// holding a leased decoder, i.e. in `LifecycleState::Active` or
    /// `Hang` (the decoder is leased on CANDIDATE -> ACTIVE and kept
    /// across HANG, `step_hop`; with `DetectorConfig::non_cw_filter` on,
    /// MAN-313 defers the lease until the track qualifies as keyed CW, so
    /// a promoted track still awaiting qualification is not counted; a
    /// MAN-108 DORMANT track has released its decoder, so it is not
    /// counted either until it wakes). This is the daemon's live
    /// `manta_active_tracks` gauge (MAN-122), and it is deliberately a
    /// *lifecycle* count rather than one derived from the decoder event
    /// stream: a promoted track whose demodulator has not latched yet
    /// emits no `TrackMeta`/`CharDecoded` at all, and `TrackManager` can
    /// legitimately hold it ACTIVE until the ~30 s `gc_hops` silent GC --
    /// so a weak or unmodulated signal that a decoder is genuinely
    /// working on would report zero if the count were derived from
    /// emitted events (MAN-122 review round 1).
    ///
    /// Distinct from `active_track_count()`, which counts *every* entry in
    /// `self.tracks` including unconfirmed CANDIDATEs. Candidates are
    /// noise-blip rise crossings that mostly close `Unconfirmed` within
    /// `confirm_hops` (~50 ms) without ever leasing a decoder; counting
    /// them in an operator-facing "is it decoding?" line would inflate it
    /// with signals nothing is decoding. `active_track_count` keeps its
    /// existing meaning for `soak_metrics`' peak/eviction accounting.
    pub fn decoding_track_count(&self) -> usize {
        self.tracks.values().filter(|t| t.decoder.is_some()).count()
    }

    /// MAN-108 (SPEC §2.4): DORMANT -> ACTIVE re-acquisitions so far, each
    /// a faded signal that came back under its old `track_id` instead of
    /// spawning a new track. A test accessor: not exported as a metric.
    #[cfg(test)]
    pub(crate) fn reacquisition_count(&self) -> u64 {
        self.reacquisitions
    }

    /// Make `owner_of` what clearing it and writing every track's owned
    /// channels in ascending id gives: each channel's highest-id claimant.
    /// SPEC §2.5.
    ///
    /// MAN-752: that table depends only on each track's id and owned
    /// channels, so only channels whose claimants changed since the last
    /// call (a birth, a close, a centre rounding to a new bin) or that
    /// `spawn` overwrote since then can differ. Those are cleared and
    /// refilled from every claimant in ascending id; every other channel
    /// already holds its answer. A hop that changed no claim writes nothing.
    fn recompute_ownership(&mut self) {
        let n = self.n_channels();
        let mut next = std::mem::take(&mut self.owner_claims_next);
        next.clear();
        next.extend(self.tracks.iter().map(|(&id, t)| (id, t.owned(n))));
        let mut touched = std::mem::take(&mut self.owner_touched);
        let mut mark = std::mem::take(&mut self.owner_mark);
        touched.clear();
        let mut touch = |chs: &[usize]| {
            for &ch in chs {
                if !mark[ch] {
                    mark[ch] = true;
                    touched.push(ch);
                }
            }
        };
        touch(&self.owner_overlay);
        self.owner_overlay.clear();
        // Both lists ascend by id: one merge walk finds every changed claim.
        let old = &self.owner_claims;
        let (mut i, mut j) = (0, 0);
        while i < old.len() || j < next.len() {
            match (old.get(i), next.get(j)) {
                (Some((a, was)), Some((b, now))) if a == b => {
                    if was != now {
                        touch(was);
                        touch(now);
                    }
                    i += 1;
                    j += 1;
                }
                (Some((a, was)), Some((b, _))) if a < b => {
                    touch(was);
                    i += 1;
                }
                (Some((_, was)), None) => {
                    touch(was);
                    i += 1;
                }
                (_, Some((_, now))) => {
                    touch(now);
                    j += 1;
                }
                (None, None) => unreachable!(),
            }
        }
        if !touched.is_empty() {
            #[cfg(test)]
            {
                self.owner_repairs += touched.len() as u64;
            }
            for &ch in &touched {
                self.owner_of[ch] = None;
            }
            for &(id, owned) in &next {
                for ch in owned {
                    if mark[ch] {
                        self.owner_of[ch] = Some(id);
                    }
                }
            }
            for &ch in &touched {
                mark[ch] = false;
            }
        }
        self.owner_claims_next = std::mem::replace(&mut self.owner_claims, next);
        self.owner_touched = touched;
        self.owner_mark = mark;
    }

    /// MAN-752: the neighbour index of every open track's centre now, in the
    /// manager's reused buffers. Hand it back with `self.center_scratch =`
    /// once the pass is over.
    fn take_center_index(&mut self) -> CenterIndex {
        let mut index = std::mem::take(&mut self.center_scratch);
        index.refresh(
            self.tracks.iter().map(|(&id, t)| (id, t.center)),
            self.n_channels(),
        );
        // MAN-752: every test hop checks the refresh against a fresh build.
        #[cfg(test)]
        index.assert_fresh(
            self.tracks.iter().map(|(&id, t)| (id, t.center)),
            "refreshed centre index",
        );
        index
    }

    /// One hop: update floor/gate, drive every track's lifecycle, spawn new
    /// CANDIDATEs, apply ownership/merge, evict over cap. Newly-ACTIVE
    /// tracks lease a decoder; every currently-ACTIVE track queues this
    /// hop's `(magnitude, sample_ts)` onto its own `pending` (drained later,
    /// once per hop-batch, by `drain_pool`) -- `char_emitted` (GC timer
    /// input) is always `false` here; the decoder pool runs after this
    /// whole batch, so no per-hop decode result is available yet to feed
    /// back into the same hop's lifecycle bookkeeping.
    #[allow(clippy::type_complexity)]
    fn step_hop(
        &mut self,
        hop: &HopOutput,
        sample_ts: u64,
    ) -> (
        Vec<(u32, ClosureKind)>,
        Vec<DecoderEvent>,
        Vec<DecoderEvent>,
    ) {
        self.refine_now_ts = self.refine_now_ts.max(sample_ts);
        let mut promoted_events: Vec<DecoderEvent> = Vec::new();
        if self.funnel.is_some() {
            self.funnel_ts = sample_ts;
        }
        assert_eq!(
            hop.power.len(),
            self.n_channels(),
            "TrackManager::step_hop: hop.power length {} does not match n_channels {}",
            hop.power.len(),
            self.n_channels()
        );
        // MAN-753: one dB value per channel in FFT order. The conversion
        // skips the libm logarithm for finite nonnegative powers.
        let power_db_vals: Vec<f64> = hop.power.iter().map(|&p| hop_power_db(p)).collect();
        // MAN-114: the lag partner for this hop's phase products; put back,
        // holding this hop, at the end.
        let prev_hop = self.prev_hop.take();
        // MAN-312 (SPEC §2.7): a static crash is band-wide, so each channel
        // judging it on its own (the gate's 19-hop confirm) cannot reject
        // it -- the channelizer smears a few-ms crash over ~85 ms of every
        // channel at once. The detector judges the whole passband per hop,
        // armed from `warmup_hops` like the spawn scan. While it reports a
        // crash, "starts-only" and "full" hold the gate's EMA (rise/drop are
        // recomputed from the held state against the current floor) so no
        // channel rises on it; "full" also holds the spectral reference and
        // each running track's decoder input (`Track::queue_input`). The
        // floor rings keep receiving pushes, so a sustained level change
        // still releases at `CRASH_MAX_HOPS`.
        let crash_hop = self
            .crash
            .update(&power_db_vals, self.hop_counter >= self.cfg.warmup_hops);
        let suppress = crash_hop.suppress() && self.cfg.crash_filter != CrashFilter::Off;
        // MAN-114 (Codex review, PR #346): the hop this crash was declared
        // on; each track's phase sum drops the lifted hops before it.
        let crash_onset = suppress && crash_hop.run_hops == 1;
        let hold = crash_hop.hold_decoder() && self.cfg.crash_filter == CrashFilter::Full;
        // MAN-613: this hop's neighbour keying edges.
        let neighbour_hold = self.cfg.neighbour_mask;
        let hop_samples = (self.cw_fs * manta_decode::HOP_MS / 1000.0).round() as u64;
        if neighbour_hold {
            // MAN-752: computed on demand against the lookback as it stands
            // now; the lookback rotates after the drive's last read.
            self.edge_peaks.begin_hop(power_db_vals.len());
        }
        // MAN-752 (test builds): the old whole-band pass, against which
        // every on-demand read below is checked.
        #[cfg(test)]
        let edge_oracle: Vec<(f64, f64)> = {
            let mut v = Vec::new();
            if neighbour_hold {
                neighbour_edge_peaks(&power_db_vals, &self.edge_past_db, &mut v);
            }
            v
        };
        self.floor
            .update_holding_reference(&power_db_vals, &hop.power, hold);
        let (rise, drop) = if suppress {
            self.gate.hold(&self.floor)
        } else {
            self.gate.update(&power_db_vals, &hop.power, &self.floor)
        };
        // MAN-324: the live-state occupancy window; one `Option` check
        // when off.
        if let Some(seen) = self.rise_seen.as_mut() {
            for (s, &r) in seen.iter_mut().zip(&rise) {
                *s |= r;
            }
        }
        // MAN-314 (SPEC §2.6): feed the RTTY detector the same power and
        // floor; a block that changed the marked set updates the log.
        if let Some(fsk) = self.fsk.as_mut() {
            if fsk.push_hop(hop, &power_db_vals, &self.floor) {
                self.update_rtty_log(sample_ts);
            }
        }
        // MAN-313 (SPEC §2.8): feed the co-modulation classifier every
        // channel's gate-smoothed SNR; `true` when it evaluated this hop.
        let comod_evaluated = if let Some(comod) = self.comod.as_mut() {
            self.comod_snr_buf.clear();
            self.comod_snr_buf.extend(
                (0..self.owner_of.len())
                    .map(|k| self.gate.smoothed_db(k) - self.floor.effective_floor_db(k)),
            );
            comod.push_hop(&self.comod_snr_buf)
        } else {
            false
        };
        // MAN-171 (Codex review, PR #174 round 4, correct): clear a
        // channel's respawn cooldown the moment its own `rise` genuinely
        // drops. `CloseReason::Silent` does NOT prove the RF signal ended
        // -- only `HangExpired` does (see this file's other comments on
        // that exact distinction) -- so a track that closes Silent while a
        // real, weak/marginal signal just wasn't producing decoded
        // characters, and *then* that signal actually ends, must not keep
        // blocking a genuinely different station that shows up on the same
        // channel during the remaining cooldown window. A true stationary
        // artifact's `rise` never drops on its own, so this never touches
        // its cooldown.
        for (k, &r) in rise.iter().enumerate() {
            if !r && self.channel_cooldown_until[k] > 0 {
                self.channel_cooldown_until[k] = 0;
            }
        }
        self.recompute_ownership();

        let past_warmup = self.hop_counter >= self.cfg.warmup_hops;
        self.hop_counter += 1;
        // MAN-168 (SPEC v2 §3): read once per hop-batch, not per track --
        // it doesn't vary per track and `Track::decoder_input` needs it
        // without also needing a borrow of `self.decode_cfg` alongside
        // `self.tracks.get_mut(&id)`.
        let refine_bw_hz = self.decode_cfg.refine_bw_hz;
        // Codex review, PR #178 round 4: `Engine::Legacy` (the default)
        // ignores `spectral_ref_power` entirely (`push_envelope_legacy`
        // never reads it), and a CANDIDATE track (no decoder yet) never
        // queues it either -- computing `FloorBank::spectral_reference_db`
        // (a six-neighbor scan plus `log10`/`powf`) unconditionally for
        // every open track on every hop wasted ~225k-900k transcendental
        // evaluations/sec at 300-1200 tracks for callers that can never
        // consume the result. Gated at each push site below (Promoted /
        // decoder-present) instead of computed here for every track.
        // MAN-195: spectral_beta = 0.0 (the documented "no spectral discount"
        // setting) makes NoiseTracker::push discard the term, so skip the scan.
        let compute_spectral_ref_power = !matches!(self.decode_cfg.engine, Engine::Legacy)
            && self.decode_cfg.noise.spectral_beta > 0.0;
        // MAN-627: the adjacent-leakage limiter runs on the legacy engine's
        // raw-channel feed only; the complex frontends and other engines
        // keep their own paths. MAN-825: `--without adjacent-cap` clears
        // `decode.adjacent_cap` and turns the limiter off.
        let adjacent_limit = self.decode_cfg.adjacent_cap
            && matches!(self.decode_cfg.engine, Engine::Legacy)
            && refine_bw_hz <= 0.0;

        // Drive existing tracks; collect closures to apply after the loop
        // (avoids mutating `self.tracks` while iterating it).
        let mut closed: Vec<u32> = Vec::new();
        // Codex review on PR #154, round 8: `Silent` (no character
        // decoded for `gc_hops`) does NOT imply an observed RF gap the
        // way `HangExpired` (sustained `drop` for `hang_hops`) does -- it
        // can fire on a track that's still ACTIVE with a real, continuous
        // signal, just not producing decoded characters. Only
        // `HangExpired` may use the forcing flush
        // (`CloseReason::flush`); `Silent` takes the speed-only one, same as
        // Merged/Evicted.
        let mut close_reasons: std::collections::HashMap<u32, CloseReason> =
            std::collections::HashMap::new();
        // MAN-108: for the DORMANT-entry flush inside the loop.
        let dormant_quality = self.quality.clone();
        let ids: Vec<u32> = self.tracks.keys().copied().collect();
        // MAN-524: the pre-loop snapshot of every centre, as a neighbour index.
        let centers = self.take_center_index();
        for id in ids {
            let n = self.n_channels();
            let track = self.tracks.get_mut(&id).unwrap();
            let sel = HopSelection {
                centers: &centers,
                hop,
                prev_hop: prev_hop.as_ref(),
                power_db: &power_db_vals,
                floor: &self.floor,
                cooldown: &self.channel_cooldown_until,
                now: self.hop_counter,
                n,
            };
            let geometry = track.channel_geometry(sel.centers, sel.n);
            let (k, k_dec) = Self::select_channels(track, &sel, &geometry);
            let prev_state = track.lifecycle.state();
            // MAN-312: a crash's energy would drag the centroid toward
            // wherever the smear happens to peak this hop. MAN-108: a
            // DORMANT track's centroid and spot-frequency phase sum are
            // frozen (including on its wake hop): the frequency it held is
            // what re-acquisition matches on, and noise or a neighbour must
            // not drag it away.
            if crash_onset {
                track.rollback_phase();
            } else if !suppress && prev_state != LifecycleState::Dormant {
                // Power-only synthetic hops have no phase observation.
                if hop.x.is_empty() {
                    track.update_centroid(k, &hop.power, n);
                }
                track
                    .envelope
                    .push_back((self.hop_counter, power_db_vals[k] as f32));
                if track.envelope.len() > ENVELOPE_HOPS {
                    track.envelope.pop_front();
                }
                track.note_phase();
                // MAN-114 (SPEC §1.4): key-down hops at >= 6 dB feed the
                // spot-frequency estimator.
                if power_db_vals[k] - self.floor.effective_floor_db(k) >= FINE_FREQ_MIN_SNR_DB {
                    if let Some(z) = prev_hop.as_ref().and_then(|p| phase_lag_product(p, hop, k)) {
                        if prev_state == LifecycleState::Candidate {
                            if let Some(pos) = phase_position(z, track.center) {
                                track.confirm_positions.push(pos);
                            }
                        }
                        track.observe_phase(z, power_db_vals[k] - self.floor.effective_floor_db(k));
                    }
                }
            }
            if self.cw_ranges.as_ref().is_some_and(|r| {
                !r.contains(
                    track.cw_coverage_hz(self.center_freq_hz, self.channel_spacing_hz, n)
                        * self.cw_factor,
                )
            }) {
                self.close_counts.record(CloseReason::Restricted);
                close_reasons.insert(id, CloseReason::Restricted);
                closed.push(id);
                continue;
            }
            let f = self.floor.effective_floor_db(k);
            track.current_snr_db = (self.gate.smoothed_db(k) - f) as f32;
            // MAN-313 (SPEC §2.8 A): a track awaiting qualification has no
            // decoder, so "no character decoded" says nothing about it yet;
            // hold its garbage-collect timer at zero. `NotCw` bounds its
            // life instead, and the timer starts at qualification.
            if track.keying.is_some() && !track.qualified {
                track.lifecycle.note_char_decoded();
            }
            let char_emitted = false; // GC timer input; refined below once a decoder exists.
                                      // MAN-312: a CANDIDATE's confirm window is frozen through a
                                      // crash rather than counted for or against it; ACTIVE/HANG
                                      // tracks step on the held rise/drop so their hang timers run.
                                      // MAN-108 (review round 1, PR #344): a DORMANT track's wake
                                      // confirmation freezes the same way -- the held `rise` is not
                                      // evidence the signal returned -- while its expiry timer keeps
                                      // aging (`Lifecycle::age_dormant`), as a HANG track's does.
                                      // MAN-109: the two-look windows stay full through a key-up gap,
                                      // so their rise would pull a HANG track back to ACTIVE on every
                                      // gap hop. They confirm a CANDIDATE and wake a DORMANT track;
                                      // ACTIVE/HANG keep the EMA rise.
            let rise_k = match prev_state {
                LifecycleState::Candidate | LifecycleState::Dormant => rise[k],
                _ => self.gate.ema_rise(k, &self.floor),
            };
            let mut event = if suppress {
                match prev_state {
                    LifecycleState::Candidate => LifecycleEvent::None,
                    LifecycleState::Dormant => track.lifecycle.age_dormant(),
                    _ => track.lifecycle.on_hop(rise_k, drop[k], char_emitted),
                }
            } else {
                track.lifecycle.on_hop(rise_k, drop[k], char_emitted)
            };
            // MAN-108 (SPEC §2.4): DORMANT entry flushes and releases the
            // decoder (the flush goes ahead of this batch's pool output);
            // a wake leases a fresh one. Either way the hop then proceeds
            // as a no-transition hop, so a woken track's decoder takes this
            // hop's input in the `None` arm below.
            match event {
                LifecycleEvent::Dormant => {
                    self.dormant_flush
                        .extend(track.go_dormant(dormant_quality.as_deref()));
                    event = LifecycleEvent::None;
                }
                LifecycleEvent::Reacquired => {
                    let freq_hz = track.freq_hz(self.center_freq_hz, self.channel_spacing_hz, n);
                    track.reacquire(id, &self.decode_cfg, freq_hz);
                    // MAN-199: the woken decoder replays the recorded hops
                    // since its released decoder's last input.
                    track.build_lead_in(
                        &self.history,
                        &centers,
                        &self.last_fed_hop,
                        &self.channel_cooldown_until,
                        self.hop_counter,
                        hop.m,
                        self.lead_in_hops,
                        n,
                    );
                    if let Some(floor) = cw_lead_in_floor(&self.cw_change, freq_hz * self.cw_factor)
                    {
                        track.trim_lead_in_before(floor);
                    }
                    #[cfg(test)]
                    {
                        self.reacquisitions += 1;
                    }
                    event = LifecycleEvent::None;
                }
                _ => {}
            }
            // MAN-313 (SPEC §2.8): keying evidence for a promoted track, then
            // the two filter-only closes. `keying` is `None` with the filter
            // off, so none of this runs there.
            let hop_now = self.hop_counter;
            let qualified = track.qualified;
            if let Some(ev) = track.keying.as_mut() {
                let snr_db = power_db_vals[k] - self.floor.effective_floor_db(k);
                let keydown = snr_db >= f64::from(self.cfg.on_snr_db)
                    && !neighbor_dominates(&power_db_vals, k)
                    && ev.admits_keydown_level(snr_db);
                ev.on_hop(
                    hop_now,
                    prev_state,
                    track.lifecycle.state(),
                    qualified,
                    k,
                    track.birth_channel,
                    keydown,
                    snr_db,
                    &hop.power,
                    &power_db_vals,
                );
                if event == LifecycleEvent::None {
                    if !qualified {
                        if hop_now - ev.promo_hop >= self.cfg.unkeyed_close_hops {
                            event = LifecycleEvent::Closed(CloseReason::NotCw);
                        }
                    } else if track.lifecycle.state() == LifecycleState::Active
                        && !ev.callsign_read
                        && hop_now - ev.last_rise_hop.max(ev.last_char_hop)
                            >= self.cfg.unkeyed_close_hops
                    {
                        event = LifecycleEvent::Closed(CloseReason::Unkeyed);
                    }
                }
            }
            match event {
                // MAN-108: handled right after `on_hop` above.
                LifecycleEvent::Dormant | LifecycleEvent::Reacquired => {
                    unreachable!("DORMANT entry and wake are handled before this match")
                }
                LifecycleEvent::Closed(reason) => {
                    self.note_close(id, reason);
                    close_reasons.insert(id, reason);
                    closed.push(id);
                }
                LifecycleEvent::Promoted => {
                    // MAN-313: every detector confirmation, qualified or not.
                    self.confirmations += 1;
                    if let Some(trace) = &self.funnel {
                        trace.push(crate::funnel::TrackTraceRecord::Confirmed {
                            track_id: id,
                            sample_ts,
                        });
                    }
                    // MAN-112: an isolated promotion re-seeds its centre from
                    // the confirm window's agreeing phase positions. A birth
                    // on the carrier's skirt channel more than 0.6 channel
                    // away could otherwise never pass the centroid gate.
                    let isolated =
                        !centers.any_near(track.center, ISOLATION_CH, |other, center| {
                            note_near_read(NearPass::Ownership);
                            other != id
                                && short_of(channel_distance(center, track.center, n), ISOLATION_CH)
                        });
                    let positions = std::mem::take(&mut track.confirm_positions);
                    if isolated {
                        if let Some(c) = agreeing_median(positions) {
                            track.center = c;
                        }
                    }
                    // MAN-627: the adjacent-leakage limiter's guard centre,
                    // kept for this decoder lease.
                    track.adj_limit.seed(track.center);
                    // SPEC §1.1/§5 (freq_hz's doc comment covers the §1.4
                    // deviation): seed TrackMeta.freq_hz from this track's
                    // own centroid EMA (already warm from its
                    // CANDIDATE-period update_centroid calls above), not the
                    // pipeline's raw center_freq_hz -- every track otherwise
                    // reports the same wrong frequency regardless of which
                    // channel it actually lives on. MAN-211: captured into
                    // this hop's queued entry (`decoder_input` below), not
                    // written to the decoder here: the drain sets it before
                    // this entry's own `push_hop`, so a `TrackMeta` pairs it
                    // with this hop's `sample_ts`.
                    let freq_hz = track.freq_hz(self.center_freq_hz, self.channel_spacing_hz, n);
                    let coverage_hz =
                        track.cw_coverage_hz(self.center_freq_hz, self.channel_spacing_hz, n);
                    if self
                        .cw_ranges
                        .as_ref()
                        .is_some_and(|r| !r.contains(coverage_hz * self.cw_factor))
                    {
                        self.close_counts.record(CloseReason::Restricted);
                        close_reasons.insert(id, CloseReason::Restricted);
                        closed.push(id);
                        continue;
                    }
                    // MAN-313 (SPEC §2.8): with the filter on, the decoder is
                    // leased (and `TrackPromoted` emitted) only once the track
                    // qualifies as keyed CW; until then its input queues in
                    // `pending`. With the filter off, both happen here.
                    if self.cfg.non_cw_filter {
                        track.keying =
                            Some(KeyingEvidence::new(sample_ts, freq_hz, self.hop_counter));
                    } else {
                        track.qualified = true;
                        track.decoder = Some(TrackDecoder::new(id, self.decode_cfg.clone()));
                    }
                    // MAN-199: the recorded hops before this one, which the
                    // decoder (now, or at MAN-313 qualification) replays
                    // ahead of its queued input.
                    track.build_lead_in(
                        &self.history,
                        &centers,
                        &self.last_fed_hop,
                        &self.channel_cooldown_until,
                        self.hop_counter,
                        hop.m,
                        self.lead_in_hops,
                        n,
                    );
                    if let Some(floor) = cw_lead_in_floor(&self.cw_change, freq_hz * self.cw_factor)
                    {
                        track.trim_lead_in_before(floor);
                    }
                    let spectral_ref_power = compute_spectral_ref_power
                        .then(|| Self::spectral_ref_power(&self.floor, track.center))
                        .flatten();
                    // MAN-102: `current_snr_db` is passed INTO decoder_input
                    // and captured per-entry in the backlog (Codex review,
                    // PR #183 -- see decoder_input's doc comment), not
                    // re-applied uniformly here after the fact. MAN-211:
                    // `freq_hz` likewise.
                    let mut burst = track.decoder_input(
                        k_dec,
                        hop,
                        sample_ts,
                        refine_bw_hz,
                        spectral_ref_power,
                        track.current_snr_db,
                        freq_hz,
                        hold,
                    );
                    if adjacent_limit && track.steered.is_none() {
                        let floor = &self.floor;
                        track.limit_adjacent_leakage(
                            id,
                            &mut burst,
                            &centers,
                            &hop.power,
                            self.hop_counter,
                            hold,
                            geometry.isolated_at,
                            || floor_power(floor.effective_floor_db(k_dec)),
                        );
                    }
                    if neighbour_hold {
                        let held = self
                            .edge_peaks
                            .near(&power_db_vals, &self.edge_past_db, k_dec);
                        #[cfg(test)]
                        {
                            assert_eq!(held, neighbour_edge_near(&edge_oracle, k_dec));
                            self.edge_reads_checked += 1;
                        }
                        track.nh_mark(held, sample_ts);
                        for e in burst {
                            track.nh_push(e, hop_samples);
                        }
                    } else {
                        for e in burst {
                            track.queue_input(e);
                        }
                    }
                    self.last_fed_hop[track.owned(n)[1]] = Some(hop.m);
                    // With the filter on, deferred to qualification (MAN-313,
                    // see above), carrying this hop's `sample_ts`/`freq_hz`.
                    // With it off, emitted unconditionally here, at the
                    // exact hop the detector made this decision -- NOT gated by
                    // `has_emitted`/TrackClosed's same-batch-merge filter
                    // (MAN-19) further down. A track promoted and merged
                    // away within this same `process_hops` call still
                    // really was promoted; that's exactly the ground truth
                    // `doctor()`'s NoSignal check needs and the other event
                    // kinds can't reliably provide (see events.rs's doc
                    // comment on this variant).
                    if !self.cfg.non_cw_filter {
                        promoted_events.push(DecoderEvent::TrackPromoted {
                            track_id: id,
                            sample_ts,
                            freq_hz,
                        });
                    }
                }
                LifecycleEvent::None => {
                    // Feed the decoder every hop once it exists (ACTIVE *or*
                    // HANG), not only while ACTIVE. `TrackDecoder` times its
                    // runs by hop *count* (`run.hops * HOP_MS`), so any hop
                    // silently skipped while the track sits in HANG (every
                    // inter-character/inter-word key-up gap, where the EMA
                    // decays below `off_snr_db`) would shorten the following
                    // space run and collapse character boundaries. During
                    // HANG the selected channel simply carries noise-floor
                    // magnitude, which the demod correctly reads as a space --
                    // so the continuous feed keeps the decoder's timeline
                    // hole-free. SPEC §3.3/§4.1 timing depends on this.
                    // MAN-313: a promoted track awaiting qualification queues
                    // too, so the decoder leased at qualification replays the
                    // whole track from its promotion hop.
                    let awaiting = track.keying.is_some() && !track.qualified;
                    if track.decoder.is_some() || awaiting {
                        // TrackMeta.freq_hz tracks the centroid (SPEC §5's
                        // 1 Hz cadence reports the *current* centroid, not a
                        // frozen promotion-time snapshot). MAN-211: this
                        // hop's centroid is captured into this hop's queued
                        // entry, so the report pairs it with this hop's
                        // `sample_ts` however long the entry waits in
                        // `pending` or the refiner backlog.
                        let freq_hz =
                            track.freq_hz(self.center_freq_hz, self.channel_spacing_hz, n);
                        let spectral_ref_power = compute_spectral_ref_power
                            .then(|| Self::spectral_ref_power(&self.floor, track.center))
                            .flatten();
                        // MAN-102 (see the Promoted arm above for the full
                        // rationale): current_snr_db and (MAN-211) freq_hz
                        // passed INTO decoder_input, captured per-entry.
                        let mut burst = track.decoder_input(
                            k_dec,
                            hop,
                            sample_ts,
                            refine_bw_hz,
                            spectral_ref_power,
                            track.current_snr_db,
                            freq_hz,
                            hold,
                        );
                        if adjacent_limit && track.steered.is_none() {
                            let floor = &self.floor;
                            track.limit_adjacent_leakage(
                                id,
                                &mut burst,
                                &centers,
                                &hop.power,
                                self.hop_counter,
                                hold,
                                geometry.isolated_at,
                                || floor_power(floor.effective_floor_db(k_dec)),
                            );
                        }
                        if neighbour_hold {
                            let held =
                                self.edge_peaks
                                    .near(&power_db_vals, &self.edge_past_db, k_dec);
                            #[cfg(test)]
                            {
                                assert_eq!(held, neighbour_edge_near(&edge_oracle, k_dec));
                                self.edge_reads_checked += 1;
                            }
                            track.nh_mark(held, sample_ts);
                            for e in burst {
                                track.nh_push(e, hop_samples);
                            }
                        } else {
                            for e in burst {
                                track.queue_input(e);
                            }
                        }
                        self.last_fed_hop[track.owned(n)[1]] = Some(hop.m);
                        // MAN-313: bound the unqualified backlog, trimming
                        // in quarter-cap steps so the copy is amortised.
                        if awaiting
                            && track.pending.len()
                                > MAX_UNQUALIFIED_BACKLOG + MAX_UNQUALIFIED_BACKLOG / 4
                        {
                            let excess = track.pending.len() - MAX_UNQUALIFIED_BACKLOG;
                            track.pending.drain(..excess);
                            // MAN-199: the queue no longer starts at the
                            // promotion hop, so the lead-in before it is no
                            // longer contiguous with it.
                            track.lead_in.clear();
                            track.lead_in_cut = LeadInCut::NotRecorded(NotRecorded::Overwritten);
                        }
                    }
                }
            }
        }
        self.center_scratch = centers;
        // MAN-613: this hop joins the lookback once the drive has read it.
        if neighbour_hold {
            if self.edge_past_db.len() == NEIGHBOUR_EDGE_LOOKBACK {
                if let Some(mut oldest) = self.edge_past_db.pop_front() {
                    oldest.clear();
                    oldest.extend_from_slice(&power_db_vals);
                    self.edge_past_db.push_back(oldest);
                }
            } else {
                self.edge_past_db.push_back(power_db_vals.clone());
            }
        }
        // MAN-19: only report a close as `TrackClosed`-worthy if the track
        // actually emitted a real event (`has_emitted`, which since MAN-199
        // includes the close's own flush, or was named as a merge survivor
        // -- MAN-174, see `merge_converged`), not merely whether it was
        // ever promoted (`decoder.is_some()`) -- a track
        // promoted and then merged/evicted within this *same*
        // `process_hops` batch never gets a `drain_pool` pass before it's
        // removed here (that runs once, after every hop in the batch), so
        // it can have an allocated decoder yet have produced nothing at
        // all (round 1 review). A CANDIDATE that closes Unconfirmed
        // without ever being promoted never appeared in the event stream
        // either; surfacing a `TrackClosed` for either case would
        // introduce a track_id into the stream that callers like
        // `decode_samples` (which picks the *lowest* track_id present as
        // its single-track report) never used to see, silently changing
        // which track gets reported.
        // Codex review on PR #154, round 5: a track closed here
        // (HangExpired/Silent -- Merged/Evicted below have the matching
        // fix) previously had its `TrackDecoder` silently dropped without
        // ever calling `finish()`, discarding any buffered demod/beam
        // state -- including the true final speed estimate a held-back
        // `manta-spot` Beacon-WPM candidate needs to retry against
        // (SPEC-decode-core.md §5's `finish()` contract was previously
        // only honored at overall stream end, in `TrackManager::finish`
        // below). Draining it here and threading the events out gives
        // every closure path the same guarantee `TrackManager::finish`
        // already had. `Track::close` (round 6; MAN-199) also drains any
        // samples still queued in `pending` THIS batch first -- without
        // that, `finish()` alone would reflect only whatever the decoder
        // processed as of the end of the PREVIOUS `process_hops` batch.
        // MAN-313 (SPEC §2.8): at each classifier evaluation, qualify every
        // promoted, unqualified track that shows keyed-CW evidence: lease
        // its decoder (the next `drain_pool` replays its queued input) and
        // emit its deferred `TrackPromoted`. Every unqualified track's
        // per-evaluation ACTIVE count restarts.
        if comod_evaluated {
            if let Some(comod) = self.comod.as_ref() {
                let n = self.n_channels();
                let spacing = self.channel_spacing_hz;
                if man372_diag() {
                    // MAN-270: no Debug renderings in output paths, even
                    // env-gated diagnostics.
                    let ranges = |v: &[(usize, usize)]| {
                        v.iter()
                            .map(|(a, b)| format!("[{a}..{b}]"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    };
                    eprintln!(
                        "[man372] eval hop={} hot_runs={} spans={}",
                        self.hop_counter,
                        ranges(&comod.diag_hot_runs()),
                        ranges(&comod.spans())
                    );
                    let regions = comod
                        .diag_speech_regions()
                        .iter()
                        .map(|r| {
                            format!("[{}..{} h{} r{:.2}]", r.first_k, r.last_k, r.hot, r.ratio())
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    eprintln!(
                        "[man372] eval hop={} speech_regions={regions} speech_bands={}",
                        self.hop_counter,
                        ranges(&comod.diag_speech_bands())
                    );
                    if let Ok(band) = std::env::var("MANTA_MAN372_BAND") {
                        let mut it = band.split(':');
                        if let (Some(lo), Some(hi)) = (it.next(), it.next()) {
                            let (lo, hi) = (
                                lo.parse::<usize>().unwrap_or(0),
                                hi.parse::<usize>().unwrap_or(0),
                            );
                            let prof: Vec<String> = (lo..=hi)
                                .map(|k| {
                                    let (m, _, _) = comod.diag_channel(k);
                                    format!("{}:{m:.0}", k)
                                })
                                .collect();
                            eprintln!("[man372] band {}..{} mean {}", lo, hi, prof.join(" "));
                        }
                    }
                }
                for (&id, track) in self.tracks.iter_mut() {
                    if track.qualified || close_reasons.contains_key(&id) {
                        continue;
                    }
                    // MAN-271 (SPEC §2.8 D′): `state` is read before the
                    // `ev` borrow below (`track.state()` borrows the whole
                    // track); `pending` and `keying` are field-disjoint.
                    let state = track.state();
                    let Some(ev) = track.keying.as_mut() else {
                        continue;
                    };
                    let k = (track.center.round() as i64).rem_euclid(n as i64) as usize;
                    // MAN-271 (SPEC §2.8 D′): the keyed-marks count from
                    // the queued input is needed only at the first
                    // evaluation after an ACTIVE → HANG drop of an
                    // unqualified track; everywhere else it stays 0, so
                    // the quantile selection never runs.
                    let marks = if state == LifecycleState::Hang && ev.dropped_since_eval {
                        queued_keyed_marks(&track.pending)
                    } else {
                        0
                    };
                    let qualifies = ev.qualifies(comod, k, spacing)
                        || ev.qualifies_short(comod, k, spacing, state, marks);
                    if man372_diag() {
                        let (mean, peak, count) = comod.diag_channel(k);
                        let state_tag = match state {
                            LifecycleState::Candidate => "C",
                            LifecycleState::Active => "A",
                            LifecycleState::Hang => "H",
                            LifecycleState::Dormant => "D",
                        };
                        eprintln!(
                            "[man372]   id={id} k={k} state={state_tag} D={} Dp={} | slope={:.1} n={} t_last={} mean={mean:.1} peak={peak:.1} count={count} rho={:.2} marks={marks} kd_marks={} qual={qualifies} || {}",
                            ev.qualifies(comod, k, spacing),
                            ev.qualifies_short(comod, k, spacing, state, marks),
                            ev.slope_hz_s(spacing),
                            ev.n,
                            ev.t_last,
                            comod.diag_best_rho(k),
                            ev.keydown_marks,
                            ev.diag_gates(comod, k, spacing),
                        );
                    }
                    ev.active_hops_since_eval = 0;
                    ev.dropped_since_eval = false;
                    if qualifies {
                        let (promo_ts, promo_freq_hz) = (ev.promo_ts, ev.promo_freq_hz);
                        let freq_hz = track.freq_hz(self.center_freq_hz, spacing, n);
                        track.qualified = true;
                        let mut decoder = TrackDecoder::new(id, self.decode_cfg.clone());
                        decoder.set_freq_hz(freq_hz);
                        track.decoder = Some(decoder);
                        promoted_events.push(DecoderEvent::TrackPromoted {
                            track_id: id,
                            sample_ts: promo_ts,
                            freq_hz: promo_freq_hz,
                        });
                    }
                }
            }
        }
        // MAN-314 (SPEC §2.4/§2.6): close every open track whose centre
        // channel sits on a marked RTTY signal's hard span. Hard span only:
        // the splatter shadow must never close an existing track, since a
        // real CW track's key-up gaps put it below any relative level.
        if let Some(fsk) = self.fsk.as_ref() {
            let n = self.n_channels();
            for (&id, track) in &self.tracks {
                if !close_reasons.contains_key(&id) && fsk.in_hard_span(track.owned(n)[1]) {
                    if let Some(trace) = &self.funnel {
                        trace.push(crate::funnel::TrackTraceRecord::Closed {
                            track_id: id,
                            sample_ts,
                            reason: CloseReason::Rtty.into(),
                        });
                    }
                    self.close_counts.record(CloseReason::Rtty);
                    close_reasons.insert(id, CloseReason::Rtty);
                    closed.push(id);
                }
            }
        }
        // MAN-199: every close goes through `close_track`, which flushes
        // first and gates the `TrackClosed` on the result.
        let mut closure_flush_events: Vec<DecoderEvent> = Vec::new();
        let mut closed_with_kind: Vec<(u32, ClosureKind)> = Vec::new();
        for id in closed {
            let Some(&reason) = close_reasons.get(&id) else {
                continue;
            };
            let (kind, events) = self.close_track(id, reason, None);
            closure_flush_events.extend(events);
            closed_with_kind.extend(kind);
        }
        self.recompute_ownership();
        let near = self.spawn_pass(
            &rise,
            hop,
            prev_hop.as_ref(),
            past_warmup,
            suppress,
            sample_ts,
        );
        self.recompute_ownership();
        // MAN-199: `close_track` maps each reason to its `ClosureKind`
        // (round 10: only HangExpired is `SignalEnded`).
        // MAN-752: the spawn pass's index already holds every centre after
        // its births, the snapshot merge would build.
        let (merged_ids, merged_flush) = self.merge_converged_with(near);
        closed_with_kind.extend(merged_ids);
        closure_flush_events.extend(merged_flush);
        let (evicted_ids, evicted_flush) = self.evict_over_cap();
        closed_with_kind.extend(evicted_ids);
        closure_flush_events.extend(evicted_flush);
        // MAN-114: this hop is the next hop's lag partner; reuse the
        // previous hop's buffers rather than allocating a fresh copy.
        let mut slot = prev_hop.unwrap_or_else(|| HopOutput {
            m: 0,
            x: Vec::new(),
            power: Vec::new(),
        });
        slot.m = hop.m;
        slot.x.clone_from(&hop.x);
        slot.power.clone_from(&hop.power);
        self.prev_hop = Some(slot);
        // MAN-199: recorded after this hop's promotions, so a lead-in built
        // at hop `m` holds only hops before it.
        self.history.record(hop.m, sample_ts, &hop.power, hold);
        (closed_with_kind, promoted_events, closure_flush_events)
    }

    /// One track's tracking channel `k` and decoder channel `k_dec` for
    /// this hop, read against the pre-loop centre snapshot `sel.centers`.
    /// MAN-524: moved out of `step_hop`.
    fn select_channels(
        track: &Track,
        sel: &HopSelection<'_>,
        geometry: &ChannelGeometry,
    ) -> (usize, usize) {
        let power = &sel.hop.power;
        let k = geometry.select_exclusive(track, power, sel.cooldown, sel.now, sel.n);
        let k = if sel.phase_matches(track, k) {
            k
        } else {
            geometry
                .eligible(sel.cooldown, sel.now)
                .filter(|&ch| sel.phase_matches(track, ch))
                .max_by(|&a, &b| power[a].total_cmp(&power[b]))
                .unwrap_or(k)
        };
        let straddle = geometry.straddle_override(sel.cooldown, sel.now);
        let k = straddle.unwrap_or(k);
        let k_dec = geometry
            .decoder_override(sel.cooldown, sel.now)
            .unwrap_or(k);
        (k, straddle.unwrap_or(k_dec))
    }

    #[cfg(test)]
    fn select_channels_old(track: &Track, sel: &HopSelection<'_>) -> (usize, usize) {
        let n = sel.n;
        // MAN-197: selection skips channels still serving a post-Silent
        // cooldown, so a track whose window drifted onto a silenced
        // birdie cannot keep decoding it inside the cooldown window.
        let k = track.select_exclusive(sel.centers, &sel.hop.power, sel.cooldown, sel.now, n);
        let k = if sel.phase_matches(track, k) {
            k
        } else {
            track
                .owned(n)
                .into_iter()
                .filter(|&ch| {
                    sel.cooldown[ch] <= sel.now
                        && track.channel_exclusive(ch, sel.centers, n)
                        && sel.phase_matches(track, ch)
                })
                .max_by(|&a, &b| sel.hop.power[a].total_cmp(&sel.hop.power[b]))
                .unwrap_or(k)
        };
        // A stronger neighbor can contaminate one side of a straddle.
        let k = track.select_straddle_channel(k, sel.centers, sel.cooldown, sel.now, n);
        let k_dec = track.decoder_channel(k, sel.centers, sel.cooldown, sel.now, n);
        let k_dec = track.select_straddle_channel(k_dec, sel.centers, sel.cooldown, sel.now, n);
        (k, k_dec)
    }

    /// The hop's spawn scan, run after its closes' `recompute_ownership`;
    /// the caller recomputes ownership again afterwards. MAN-524: moved out
    /// of `step_hop`.
    fn spawn_pass(
        &mut self,
        rise: &[bool],
        hop: &HopOutput,
        prev_hop: Option<&HopOutput>,
        past_warmup: bool,
        suppress: bool,
        sample_ts: u64,
    ) -> CenterIndex {
        // SPEC §2.5 / MAN-172: scan rising, unowned local maxima of the
        // gate's smoothed power. Falling leakage skirts cannot start a
        // spawn decision. Preserve the same-hop adjacent-rise arbitration.
        // MAN-312: no track starts during a static crash ("starts-only"
        // and "full"). MAN-197: the respawn cooldown gates a candidate's
        // whole prospective ownership window, not just its birth channel.
        // MAN-196: no track starts on a channel outside the source's
        // trusted band, in both the k and k+1 slots -- the same-hop
        // adjacent-rise arbitration must not route around the veto.
        // MAN-273: likewise the analytic front end's DC/Nyquist guard.
        // MAN-198: a new condition here also belongs in
        // `trace_spawn_vetoes`, or the funnel reports its refusals as noRise.
        // Each channel's owner and, MAN-112, the scan's admission verdict
        // for a rising one, taken before this hop's spawns move ownership.
        // Only with a trace.
        // MAN-524: the spawn pass's neighbour index, kept in step with each
        // spawn by `spawn_positioned`. MAN-752: returned for the merge pass.
        let mut near = self.take_center_index();
        let before: Option<Vec<(Option<u32>, Option<crate::funnel::SpawnVeto>)>> =
            self.funnel.as_ref().map(|_| {
                (0..self.n_channels())
                    .map(|k| {
                        let veto = if rise[k] {
                            self.admission_veto(
                                k,
                                self.spawn_phase_position(k, hop, prev_hop),
                                &near,
                            )
                        } else {
                            None
                        };
                        (self.owner_of[k], veto)
                    })
                    .collect()
            });
        if past_warmup && !suppress {
            let n = self.n_channels();
            let mut k = 0;
            while k < n {
                // MAN-752: every condition below is pure, so testing the
                // cheap rise and local-peak ones first changes no verdict;
                // any other channel skips the phase position and admission.
                // Test builds can turn this off to replay the old scan.
                #[cfg(test)]
                let screen = !self.spawn_scan_unscreened;
                #[cfg(not(test))]
                let screen = true;
                if screen && !(rise[k] && self.is_local_peak(k)) {
                    k += 1;
                    continue;
                }
                // MAN-524: the phase position is pure; evaluate it once.
                let pos_k = if rise[k] {
                    self.spawn_phase_position(k, hop, prev_hop)
                } else {
                    None
                };
                if rise[k]
                    && self.cw_spawn_admits(k, pos_k)
                    && self.spawn_admits(k, pos_k, &near)
                    && !self.spawn_window_cooling_down(k)
                    && self.is_local_peak(k)
                    && !self.rtty_vetoes_spawn(k)
                    && !self.comod_vetoes_spawn(k)
                    && !self.trusted_vetoes_spawn(k)
                    && !self.guard_vetoes_spawn(k)
                    && !self.digital_vetoes_spawn(k)
                    && !self.mirror_vetoes_spawn(k, &hop.power)
                {
                    let mut winner = k;
                    let pos_k1 = if k + 1 < n && rise[k + 1] {
                        self.spawn_phase_position(k + 1, hop, prev_hop)
                    } else {
                        None
                    };
                    if k + 1 < n
                        && rise[k + 1]
                        && self.cw_spawn_admits(k + 1, pos_k1)
                        && self.spawn_admits(k + 1, pos_k1, &near)
                        && !self.spawn_window_cooling_down(k + 1)
                        && !self.rtty_vetoes_spawn(k + 1)
                        && !self.comod_vetoes_spawn(k + 1)
                        && !self.trusted_vetoes_spawn(k + 1)
                        && !self.guard_vetoes_spawn(k + 1)
                        && !self.digital_vetoes_spawn(k + 1)
                        && !self.mirror_vetoes_spawn(k + 1, &hop.power)
                    {
                        let mut phase = pos_k;
                        if hop.power[k + 1] > hop.power[winner] {
                            winner = k + 1;
                            phase = pos_k1;
                        }
                        // both channels claimed by this decision; skip past k+1
                        // next iteration so we don't re-evaluate it as its own birth.
                        let id = self.spawn_positioned(winner, phase, &mut near);
                        self.trace_spawn(id, winner, sample_ts);
                        k += 2;
                        continue;
                    }
                    let id = self.spawn_positioned(winner, pos_k, &mut near);
                    self.trace_spawn(id, winner, sample_ts);
                }
                k += 1;
            }
        }
        if let Some(before) = before {
            self.trace_spawn_vetoes(rise, &before, past_warmup, suppress, &hop.power, sample_ts);
        }
        near
    }

    /// MAN-172 / SPEC §2.5: a rising channel must be a local maximum of
    /// smoothed power to start a spawn decision (ties qualify). Same-hop
    /// pairing still chooses between adjacent rises by raw power. At high SNR a
    /// tone's falling skirt crosses the rise threshold outside its owned
    /// channels; suppressing those births prevents duplicate decoders.
    /// Neighbours wrap, like `Track::owned`.
    /// See docs/DECISIONS/2026-10-11-man172-high-snr-track-churn.md.
    fn is_local_peak(&self, k: usize) -> bool {
        let n = self.n_channels();
        let s = self.gate.smoothed_db(k);
        s >= self.gate.smoothed_db((k + n - 1) % n) && s >= self.gate.smoothed_db((k + 1) % n)
    }

    /// A split needs two key-down complex observations. A local maximum
    /// on a loud carrier's skirt is not evidence of an independent carrier.
    fn spawn_phase_position(
        &self,
        k: usize,
        hop: &HopOutput,
        prev: Option<&HopOutput>,
    ) -> Option<f64> {
        let prev = prev?;
        let floor = self.floor.effective_floor_db(k);
        if power_db(*prev.power.get(k)?) - floor < FINE_FREQ_MIN_SNR_DB
            || power_db(hop.power[k]) - floor < FINE_FREQ_MIN_SNR_DB
        {
            return None;
        }
        phase_position(phase_lag_product(prev, hop, k)?, k as f64)
    }

    /// MAN-112: both the peak channel and its measured carrier must be
    /// separate from the owner. Dormant identities retain their window.
    fn spawn_admits(&self, k: usize, position: Option<f64>, near: &CenterIndex) -> bool {
        if self.birth_isolated(k, near) {
            return self.owner_of[k].is_none();
        }
        // A distant carrier's sidelobe cannot claim this bin's identity.
        // Empty complex observations retain power-only detector test semantics.
        if position.is_some_and(|pos| {
            channel_distance(pos, k as f64, self.n_channels()) > CENTROID_OUTLIER_CH
        }) {
            return false;
        }
        self.owner_of[k].is_none()
            || (self.is_local_peak(k)
                && position.is_some_and(|pos| {
                    // MAN-524: a track owning `k` has its centre within 1.5
                    // channels of it; 2.0 is a superset, and the old
                    // per-track expression runs under an exact negation.
                    !near.any_near(k as f64, 2.0, |id, _| {
                        note_near_read(NearPass::Spawn);
                        let t = &self.tracks[&id];
                        !(!t.owned(self.n_channels()).contains(&k)
                            || (t.lifecycle.state() != LifecycleState::Dormant
                                && t.phase_z.norm_sqr() > 0.0
                                && channel_distance(k as f64, t.center, self.n_channels())
                                    >= SPLIT_MIN_CH
                                && channel_distance(pos, t.center, self.n_channels())
                                    >= SPLIT_MIN_FREQ_CH))
                    })
                }))
    }

    /// MAN-198: why `spawn_admits` refuses `k`, or `None` when it admits:
    /// a non-isolated rise whose phase position is a far sidelobe, else a
    /// channel a track owns without a split. Same conditions, same order.
    fn admission_veto(
        &self,
        k: usize,
        position: Option<f64>,
        near: &CenterIndex,
    ) -> Option<crate::funnel::SpawnVeto> {
        use crate::funnel::SpawnVeto as V;
        if self.spawn_admits(k, position, near) {
            return None;
        }
        let sidelobe = !self.birth_isolated(k, near)
            && position.is_some_and(|pos| {
                channel_distance(pos, k as f64, self.n_channels()) > CENTROID_OUTLIER_CH
            });
        Some(if sidelobe {
            V::SidelobePosition
        } else {
            V::OwnedByTrack
        })
    }

    /// MAN-112: no open track's centre is within `ISOLATION_CH` of `k`.
    /// MAN-524: `near` holds every open track's current centre.
    fn birth_isolated(&self, k: usize, near: &CenterIndex) -> bool {
        let n = self.n_channels();
        !near.any_near(k as f64, ISOLATION_CH, |_, c| {
            note_near_read(NearPass::Spawn);
            short_of(channel_distance(c, k as f64, n), ISOLATION_CH)
        })
    }

    /// MAN-524: every open track's centre now, ascending id, as a
    /// neighbour index, built fresh. MAN-752: production passes refresh the
    /// manager's reused index (`take_center_index`); tests compare against
    /// this.
    #[cfg(test)]
    fn center_index(&self) -> CenterIndex {
        CenterIndex::new(
            self.tracks.iter().map(|(&id, t)| (id, t.center)),
            self.n_channels(),
        )
    }

    /// MAN-171: is `k` still serving out a post-`Silent`-closure spawn
    /// cooldown (`DetectorConfig::silent_respawn_cooldown_hops`)?
    fn channel_cooling_down(&self, k: usize) -> bool {
        self.channel_cooldown_until[k] > self.hop_counter
    }

    /// MAN-197: would a CANDIDATE born on `k` immediately come to own a
    /// channel still serving a post-`Silent` cooldown? `Track::owned` is
    /// the wrapping 3-channel window `{k-1, k, k+1}`, so gating only the
    /// birth channel let a neighbour-born candidate absorb the cooling
    /// channel via `select_channel`'s max-power rule and track it for a
    /// full illegitimate promote/decode cycle inside the cooldown window.
    fn spawn_window_cooling_down(&self, k: usize) -> bool {
        let n = self.n_channels();
        [(k + n - 1) % n, k, (k + 1) % n]
            .into_iter()
            .any(|ch| self.channel_cooling_down(ch))
    }

    /// Bootstrap identity from the same two gated complex observations used
    /// for spawn admission. An integer-bin seed can lock a straddling birth
    /// onto a neighbor's skirt before the slow centroid EMA settles.
    /// MAN-524: `phase` is `spawn_phase_position(k, ..)`, evaluated once by
    /// the scan; `near` gains the new track at its final centre.
    fn spawn_positioned(&mut self, k: usize, phase: Option<f64>, near: &mut CenterIndex) -> u32 {
        let position = if self.birth_isolated(k, near) {
            None
        } else {
            phase
        };
        // MAN-30: the frequency `cw_spawn_admits` judged this birth at.
        let admitted_hz = self.cw_ranges.is_some().then(|| self.position_hz(k, phase));
        let id = self.spawn(k);
        self.tracks.get_mut(&id).unwrap().cw_admitted_hz = admitted_hz;
        if let Some(position) = position {
            self.tracks.get_mut(&id).unwrap().center = position;
            self.recompute_ownership();
        }
        near.insert(id, self.tracks[&id].center);
        id
    }

    /// Birth a new CANDIDATE track on `birth_channel`. Its `current_snr_db`
    /// is seeded from this hop's live gate/floor state (not left at
    /// `Track::new`'s placeholder `0.0`) so a track born this same hop is
    /// not unfairly evicted against a mature incumbent by
    /// `evict_over_cap`/`merge_converged`, which both compare
    /// `current_snr_db` and would otherwise always prefer any already-driven
    /// track over one that (correctly, but only from next hop on) hasn't
    /// had `current_snr_db` populated yet.
    fn spawn(&mut self, birth_channel: usize) -> u32 {
        let id = self.next_id;
        // MAN-13 (D3): step by the input's stride; on overflow the input
        // wraps to its own first id, never into another input's ids.
        // MAN-680 (D6): an ensemble group also wraps before its block's
        // limit, never into another group's ids.
        self.next_id = self
            .next_id
            .checked_add(self.id_stride)
            .filter(|&next| self.id_limit.is_none_or(|limit| next < limit))
            .unwrap_or(self.id_first);
        let mut track = Track::new(id, birth_channel, &self.cfg);
        if self.decode_cfg.steered_frontend {
            track.steered = Some(SteeredFrontend::default());
        }
        #[cfg(test)]
        {
            self.spawns_by_channel[birth_channel] += 1;
        }
        self.total_spawns += 1;
        let f = self.floor.effective_floor_db(birth_channel);
        track.current_snr_db = (self.gate.smoothed_db(birth_channel) - f) as f32;
        // `snr_peak_db` is left at `Track::new`'s `NEG_INFINITY`: it is only
        // ever read/updated by `drain_pool`, which `.max()`s it against the
        // first queued `current_snr_db` the moment this track's decoder
        // exists -- nothing reads it before then.
        // MAN-752: the next `recompute_ownership` repairs these, since
        // `id` may lose them or be gone by then.
        for ch in track.owned(self.n_channels()) {
            self.owner_of[ch] = Some(id);
            self.owner_overlay.push(ch);
        }
        self.tracks.insert(id, track);
        id
    }

    /// MAN-198: the trace's candidate-birth record; nothing without a trace.
    fn trace_spawn(&self, id: u32, birth_channel: usize, sample_ts: u64) {
        if let Some(trace) = &self.funnel {
            let n = self.n_channels();
            trace.push(crate::funnel::TrackTraceRecord::Spawned {
                track_id: id,
                freq_hz: self.center_freq_hz
                    + wrapped_channel_offset(birth_channel, n) * self.channel_spacing_hz,
                sample_ts,
            });
        }
    }

    /// MAN-198: the trace's spawn-veto census, run after the spawn scan.
    /// A rising channel a track born this hop claimed (its owner differs
    /// from the owner in `before`) was the scan's to spawn, not a refusal.
    /// `before` also carries the scan's admission verdict. Every
    /// other rising channel failed a scan condition; this names one, source
    /// masks first, then the scan's own order. Reads state only.
    fn trace_spawn_vetoes(
        &self,
        rise: &[bool],
        before: &[(Option<u32>, Option<crate::funnel::SpawnVeto>)],
        past_warmup: bool,
        suppress: bool,
        power: &[f32],
        sample_ts: u64,
    ) {
        use crate::funnel::SpawnVeto as V;
        let Some(trace) = &self.funnel else {
            return;
        };
        let n = self.n_channels();
        let fs = self.channel_spacing_hz * n as f64;
        let second = (sample_ts as f64 / fs) as u64;
        let refused = (0..n)
            .filter(|&k| rise[k] && self.owner_of[k] == before[k].0)
            .filter_map(|k| {
                let veto = if self.trusted_vetoes_spawn(k) {
                    V::TrustedBand
                } else if self.guard_vetoes_spawn(k) {
                    V::AnalyticGuard
                } else if self.digital_vetoes_spawn(k) {
                    V::DigitalWindow
                } else if self.mirror_vetoes_spawn(k, power) {
                    V::MirrorImage
                } else if !past_warmup {
                    V::Warmup
                } else if suppress {
                    V::StaticCrash
                } else if let Some(v) = before[k].1 {
                    v
                } else if self.spawn_window_cooling_down(k) {
                    V::CoolingDown
                } else if !self.is_local_peak(k) {
                    V::NotLocalPeak
                } else if self.rtty_vetoes_spawn(k) {
                    V::Rtty
                } else if self.comod_vetoes_spawn(k) {
                    V::CoModulated
                } else {
                    return None;
                };
                let f =
                    self.center_freq_hz + wrapped_channel_offset(k, n) * self.channel_spacing_hz;
                Some((second, (f * 100.0).round() as i64, veto))
            });
        trace.vetoes(refused);
    }

    /// Counts one close and, MAN-198, traces it when a trace is set.
    fn note_close(&mut self, id: u32, reason: CloseReason) {
        self.close_counts.record(reason);
        if let Some(trace) = &self.funnel {
            trace.push(crate::funnel::TrackTraceRecord::Closed {
                track_id: id,
                sample_ts: self.funnel_ts,
                reason: reason.into(),
            });
        }
    }

    /// MAN-198: attach (or, with `None`, detach) the loss funnel's write-only
    /// trace. Decoding is unchanged either way.
    pub fn set_funnel_trace(&mut self, trace: Option<std::sync::Arc<crate::funnel::FunnelTrace>>) {
        self.funnel = trace;
    }

    /// MAN-199: close one track by `reason` through `Track::close`: the
    /// shared body of `step_hop`'s closures, `merge_converged` and
    /// `evict_over_cap`. The caller has already counted the close in
    /// `close_counts` and the MAN-198 funnel trace (`note_close`). Returns the closed id with its `ClosureKind` iff the
    /// track emitted a real event before or during this flush (MAN-19), plus
    /// the flush. `survivor` is a merge loser's surviving track.
    fn close_track(
        &mut self,
        id: u32,
        reason: CloseReason,
        survivor: Option<u32>,
    ) -> (Option<(u32, ClosureKind)>, Vec<DecoderEvent>) {
        let Some(mut track) = self.tracks.remove(&id) else {
            return (None, Vec::new());
        };
        // MAN-208: the track's retained replay inputs leave with it.
        self.refine_buf.drop_track(id);
        // MAN-171: a track that ran the full GC window with zero decoded
        // characters is very likely a stationary artifact (birdie/spur),
        // not real CW -- bar its channels from immediately re-spawning a
        // fresh CANDIDATE (see `DetectorConfig::silent_respawn_cooldown_hops`'s
        // doc for why `rise` alone can never clear on its own for a channel
        // like this). Applied whether or not a `TrackClosed` follows: that
        // gate is about whether the event is worth surfacing downstream,
        // not about whether this channel just proved itself not real CW.
        // MAN-313: `Unkeyed` and `NotCw` likewise mark a channel holding
        // energy that is not keyed CW.
        if matches!(
            reason,
            CloseReason::Silent | CloseReason::Unkeyed | CloseReason::NotCw
        ) {
            let until = self.hop_counter + self.cfg.silent_respawn_cooldown_hops;
            let n = self.channel_cooldown_until.len();
            for ch in track.owned(n) {
                self.channel_cooldown_until[ch] = until;
            }
        }
        if matches!(reason, CloseReason::NotCw | CloseReason::Unkeyed) {
            if let Some(ev) = &track.keying {
                self.close_counts.false_lease_hops += self.hop_counter.saturating_sub(ev.promo_hop);
            }
        }
        // MAN-30: a track that left the source's CW coverage drops its
        // decoder/refiner queues without manufacturing a final word.
        if reason == CloseReason::Restricted {
            let kind = track.has_emitted.then_some((
                id,
                ClosureKind::Bookkeeping {
                    survivor_track_id: None,
                },
            ));
            return (kind, Vec::new());
        }
        // Only a genuine, sustained observed RF gap (HangExpired) may force
        // an in-progress mark to resolve (round 8). MAN-108: a DORMANT
        // track's expiry is `HangExpired` too; its decoder was already
        // flushed at DORMANT entry (`Track::go_dormant`), so this flushes
        // nothing more.
        let events = track.close(reason.flush(), self.quality.as_deref());
        if !track.has_emitted {
            return (None, events);
        }
        // Round 10 (PR #154, Codex): only HangExpired is a genuine observed
        // RF gap -- proof the signal actually ended. Silent fires after
        // 30 s of no decoded character, which a continuous carrier
        // satisfies as well as a real end of signal, so it is `Bookkeeping`
        // like Merged/Evicted: its pending beacons are counted and
        // discarded, never resolved against a stale speed.
        let kind = if reason == CloseReason::HangExpired {
            ClosureKind::SignalEnded
        } else {
            // MAN-174: the loser's TrackClosed names `survivor` to every
            // consumer, which may create per-track_id state for it
            // (manta-spot migrates pending beacons there). The survivor
            // therefore owes its own TrackClosed even if it has emitted
            // nothing yet. A survivor can only be a loser in a later merge
            // pair, so it is still in `self.tracks`.
            if let Some(s) = survivor.and_then(|s| self.tracks.get_mut(&s)) {
                s.has_emitted = true;
            }
            ClosureKind::Bookkeeping {
                survivor_track_id: survivor,
            }
        };
        (Some((id, kind)), events)
    }

    /// SPEC §2.5: merge below 0.5 channel unconditionally, or below 1.0
    /// with correlated keying envelopes (MAN-112). The lower-current-SNR
    /// one is closed. Returns the closed ids (with
    /// `ClosureKind::Bookkeeping` naming the surviving track -- round 9,
    /// PR #154: the loser's identity may continue there, so a consumer
    /// holding deferred per-identity evidence must migrate it rather than
    /// judge it now) plus any final `finish()` events their decoders
    /// produced (round 5 -- see `step_hop`'s matching comment).
    #[cfg(test)]
    fn merge_converged(&mut self) -> (Vec<(u32, ClosureKind)>, Vec<DecoderEvent>) {
        let near = self.take_center_index();
        self.merge_converged_with(near)
    }

    /// `merge_converged` with `near` already holding every open track's
    /// current centre (MAN-752: the spawn pass's index). Merge reads only
    /// the candidate set, which is sorted and checked against exact
    /// distances, so the index's internal order cannot change the result.
    fn merge_converged_with(
        &mut self,
        near: CenterIndex,
    ) -> (Vec<(u32, ClosureKind)>, Vec<DecoderEvent>) {
        let had_tracks = !self.tracks.is_empty();
        let mut to_close: Vec<(u32, u32)> = Vec::new(); // (loser, survivor)
        {
            // MAN-524: only pairs closer than one channel; every other pair
            // had `distance >= 1.0` and hit no branch in the all-pairs loop.
            debug_assert_eq!(near.by_id().len(), self.tracks.len());
            // MAN-752: every test merge checks the spawn pass's index holds
            // exactly the centres a fresh snapshot would.
            #[cfg(test)]
            assert!(
                near.by_id()
                    .iter()
                    .map(|&(id, c)| (id, c.to_bits()))
                    .eq(self.tracks.iter().map(|(&id, t)| (id, t.center.to_bits()))),
                "merge index differs from the post-spawn centres"
            );
            let n = self.n_channels();
            let mut fallback = Vec::new();
            let candidates =
                Self::potential_merge_pairs(&mut self.merge_pairs, &near, n, &mut fallback);
            for (a, b) in candidates {
                note_near_read(NearPass::Merge);
                if to_close.iter().any(|&(loser, _)| loser == a || loser == b) {
                    continue;
                }
                let (ca, cb) = (self.tracks[&a].center, self.tracks[&b].center);
                // Correlation is O(750), only for pairs closer than one channel.
                let distance = channel_distance(ca, cb, n);
                if distance < MERGE_ALWAYS_CH
                    || (distance < 1.0
                        && envelope_correlation(
                            &self.tracks[&a].envelope,
                            &self.tracks[&b].envelope,
                        )
                        .is_some_and(|r| r >= MERGE_MIN_ENVELOPE_CORR))
                {
                    // MAN-172: ids are ascending, so `a` is the incumbent.
                    // Converged tracks often select the same channel and tie
                    // exactly. Keep its established decoder on that tie.
                    // MAN-313 (SPEC §2.8): with the filter on, a qualified
                    // track beats an unqualified one regardless of SNR.
                    let (qa, qb) = (self.tracks[&a].qualified, self.tracks[&b].qualified);
                    let (loser, survivor) = if self.cfg.non_cw_filter && qa != qb {
                        if qa {
                            (b, a)
                        } else {
                            (a, b)
                        }
                    } else if self.tracks[&a].current_snr_db < self.tracks[&b].current_snr_db {
                        (a, b)
                    } else {
                        (b, a)
                    };
                    to_close.push((loser, survivor));
                }
            }
        }
        self.center_scratch = near;
        // MAN-19/MAN-199: a merge loser is `TrackClosed`-worthy only if it
        // emitted a real event, its close's own flush included (a track
        // promoted this same batch can be merged away before ever getting
        // a `drain_pool` pass; with nothing to flush it stays unreported).
        let mut flush_events: Vec<DecoderEvent> = Vec::new();
        let mut ever_emitted_closed = Vec::new();
        for (loser, survivor) in to_close {
            self.note_close(loser, CloseReason::Merged);
            let (kind, events) = self.close_track(loser, CloseReason::Merged, Some(survivor));
            flush_events.extend(events);
            ever_emitted_closed.extend(kind);
        }
        if had_tracks {
            self.recompute_ownership();
        }
        (ever_emitted_closed, flush_events)
    }

    /// Visit potential pairs in ascending id order. Unbounded snapshots use
    /// the original exact scan. `near` is the post-spawn snapshot, so only
    /// the bin changes visible at this merge boundary need to be applied.
    fn potential_merge_pairs<'a>(
        merge_pairs: &'a mut neighbours::MergePairs,
        near: &CenterIndex,
        n: usize,
        fallback: &'a mut Vec<(u32, u32)>,
    ) -> impl Iterator<Item = (u32, u32)> + use<'a> {
        let maintained = merge_pairs.refresh(near);
        if maintained.is_none() {
            for &(a, ca) in near.by_id() {
                near.any_near(ca, 1.0, |b, cb| {
                    note_near_read(NearPass::Merge);
                    if b > a && channel_distance(ca, cb, n) < 1.0 {
                        fallback.push((a, b));
                    }
                    false
                });
            }
            fallback.sort_unstable();
            fallback.dedup();
        }
        maintained
            .into_iter()
            .flatten()
            .chain(fallback.iter())
            .copied()
    }

    #[cfg(test)]
    fn merge_candidates(&mut self, near: &CenterIndex) -> Vec<(u32, u32)> {
        let n = self.n_channels();
        let mut fallback = Vec::new();
        Self::potential_merge_pairs(&mut self.merge_pairs, near, n, &mut fallback)
            .filter(|&(a, b)| {
                channel_distance(self.tracks[&a].center, self.tracks[&b].center, n) < 1.0
            })
            .collect()
    }

    /// SPEC §2.4/ARCHITECTURE §4: track cap with lowest-current-SNR
    /// eviction. Returns the evicted ids plus any final `finish()` events
    /// their decoders produced (Codex review on PR #154, round 5 -- see
    /// `step_hop`'s matching comment).
    fn evict_over_cap(&mut self) -> (Vec<(u32, ClosureKind)>, Vec<DecoderEvent>) {
        let mut evicted = Vec::new();
        let mut flush_events: Vec<DecoderEvent> = Vec::new();
        while self.tracks.len() > self.cfg.track_cap {
            let loser = *self
                .tracks
                .iter()
                .min_by(|(_, a), (_, b)| a.current_snr_db.partial_cmp(&b.current_snr_db).unwrap())
                .map(|(id, _)| id)
                .unwrap();
            self.note_close(loser, CloseReason::Evicted);
            // No survivor -- an eviction just stops tracking this identity,
            // with no successor to migrate deferred evidence to (round 9).
            let (kind, events) = self.close_track(loser, CloseReason::Evicted, None);
            flush_events.extend(events);
            evicted.extend(kind);
        }
        self.recompute_ownership();
        (evicted, flush_events)
    }

    /// Process one `Channelizer::process()` slice: sequential per-hop
    /// state-machine bookkeeping (ownership/promotion/eviction), then a
    /// single rayon-parallel decode pass across all currently-queued
    /// ACTIVE tracks (the decoder pool -- ARCHITECTURE §10), then
    /// resequence by `(sample_ts, track_id)` per SPEC §6 rule 6.
    /// `hop_to_sample_ts` mirrors the existing `decode_samples`/`listen`
    /// convention of converting a channelizer hop index to a raw-sample
    /// timestamp.
    /// Install immutable source coverage and its clock for every segment.
    pub(crate) fn set_cw_policy(&mut self, cfg: &crate::PipelineConfig) {
        self.cw_policy = cfg.cw_policy.clone();
        self.cw_clock = cfg.cw_clock;
        self.cw_epoch = cfg.cw_epoch;
        self.cw_epoch_nanoseconds = cfg.cw_epoch_nanoseconds;
        self.cw_factor = 1.0 + cfg.freq_correction_ppm * 1e-6;
        self.cw_ranges = self.cw_policy.active_at(cfg.cw_epoch);
    }

    /// Uncalibrated frequency of channel position `position` (else `k`).
    fn position_hz(&self, k: usize, position: Option<f64>) -> f64 {
        let n = self.n_channels() as f64;
        let p = position.unwrap_or(k as f64);
        let offset = (p + n / 2.0).rem_euclid(n) - n / 2.0;
        self.center_freq_hz + offset * self.channel_spacing_hz
    }

    fn cw_spawn_admits(&self, k: usize, position: Option<f64>) -> bool {
        let hz = self.position_hz(k, position) * self.cw_factor;
        self.cw_ranges.as_ref().is_none_or(|r| r.contains(hz))
    }

    pub fn process_hops(
        &mut self,
        hops: &[HopOutput],
        hop_to_sample_ts: impl Fn(u64) -> u64,
    ) -> Vec<DecoderEvent> {
        if !self.cw_policy.scheduled() {
            return self.process_hops_inner(hops, hop_to_sample_ts);
        }
        let live = if self.cw_clock == crate::cw_segments::Clock::Live {
            Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
                    .min(i64::MAX as u64) as i64,
            )
        } else {
            None
        };
        self.process_hops_at(hops, hop_to_sample_ts, live)
    }

    // Injectable UTC batch time keeps live transitions testable without sleeping.
    fn process_hops_at(
        &mut self,
        hops: &[HopOutput],
        hop_to_sample_ts: impl Fn(u64) -> u64,
        live: Option<i64>,
    ) -> Vec<DecoderEvent> {
        let mut out = Vec::new();
        let mut start = 0;
        while start < hops.len() {
            let at = |h: &HopOutput| {
                live.unwrap_or_else(|| {
                    self.cw_epoch.saturating_add(
                        (hop_to_sample_ts(h.m) as f64 / self.cw_fs
                            + f64::from(self.cw_epoch_nanoseconds) * 1e-9)
                            .floor()
                            .min(i64::MAX as f64) as i64,
                    )
                })
            };
            let utc = at(&hops[start]);
            let selected = self.cw_policy.active_at(utc);
            let next = self.cw_policy.next_transition_after(utc);
            let mut end = start + 1;
            while end < hops.len() && at(&hops[end]) < next {
                end += 1;
            }
            if selected != self.cw_ranges {
                let previous = std::mem::replace(&mut self.cw_ranges, selected);
                self.cw_change = Some((hop_to_sample_ts(hops[start].m), previous));
            }
            out.extend(self.process_hops_inner(&hops[start..end], &hop_to_sample_ts));
            start = end;
        }
        out
    }

    fn process_hops_inner(
        &mut self,
        hops: &[HopOutput],
        hop_to_sample_ts: impl Fn(u64) -> u64,
    ) -> Vec<DecoderEvent> {
        let mut closed_ids: Vec<(u32, ClosureKind)> = Vec::new();
        let mut promoted_events: Vec<DecoderEvent> = Vec::new();
        let mut closure_flush_events: Vec<DecoderEvent> = Vec::new();
        for h in hops {
            if h.m < self.preroll_hops {
                continue;
            }
            // MAN-202: an unknown-length input gap applies at the first hop
            // holding a post-gap sample, before that hop's bookkeeping, so
            // where the caller's read or batch boundaries fall cannot move it.
            while self.input_gap_hops.front().is_some_and(|&g| h.m >= g) {
                self.input_gap_hops.pop_front();
                self.continuity_epoch += 1;
                self.history.break_at_input_gap();
                let ts = hop_to_sample_ts(h.m);
                for t in self.tracks.values_mut() {
                    t.note_input_gap(ts);
                }
            }
            let (closed, promoted, closure_flush) = self.step_hop(h, hop_to_sample_ts(h.m));
            closed_ids.extend(closed);
            promoted_events.extend(promoted);
            closure_flush_events.extend(closure_flush);
        }
        let pool_events = self.drain_pool();
        // MAN-108: this batch's DORMANT-entry flushes, taken here so the
        // loop below also runs over them: a DORMANT track lives on, so a
        // word or callsign its released decoder completed must reach its
        // MAN-313 `KeyingEvidence`, or the woken decoder's first word would
        // be appended to the stale partial one.
        let dormant_flush = std::mem::take(&mut self.dormant_flush);
        // SPEC §2.4 GC timer: reset the silent counter for every track that
        // actually decoded a character this batch. `step_hop` advances it
        // every hop with `char_emitted = false` (the pool has not run yet),
        // so this post-pool reset is the only thing that keeps a
        // continuously-decoding signal from being force-closed
        // `CloseReason::Silent` after `gc_hops` and re-spawned as a new track.
        //
        // Also marks `has_emitted` for MAN-19's `TrackClosed` filter (see
        // `step_hop`'s comment on `closed.retain`) -- every event kind
        // here counts as real output, not just `CharDecoded`. A track
        // closed by a LATER `process_hops` call reads whatever this set,
        // which is exactly what "did this track ever actually emit
        // anything" needs; a track promoted and closed within THIS same
        // call never reaches this loop before being removed, so it
        // correctly stays `false`. `events` here is still just
        // `drain_pool()`'s output (decoder-produced events only) --
        // `promoted_events` is deliberately extended in AFTER this loop,
        // not before, so a bare promotion (no decoder output at all before
        // a same-batch merge/evict) does NOT set `has_emitted` and does
        // NOT retroactively earn that track a `TrackClosed` -- preserving
        // MAN-19's exclusion. `TrackPromoted` is real, permanent signal
        // for a *different* consumer (`doctor()`'s NoSignal check) with no
        // per-track_id state to leak (manta-spot's `Validator` treats it as
        // a pure no-op, never touching `self.tracks`).
        for e in dormant_flush.iter().chain(&pool_events) {
            if let Some(t) = self.tracks.get_mut(&event_track_id(e)) {
                t.has_emitted = true;
            }
            match e {
                DecoderEvent::CharDecoded {
                    track_id, glyph, ..
                } => {
                    if let Some(t) = self.tracks.get_mut(track_id) {
                        t.lifecycle.note_char_decoded();
                        // MAN-108 (SPEC §2.4): a qualified track that has
                        // decoded a character goes DORMANT, not CLOSED, when
                        // its hang timer runs out. Batch-granular, like the
                        // GC reset above (SPEC §2.8 G precedent).
                        if t.qualified {
                            t.lifecycle.set_reacquirable();
                        }
                        // MAN-313: the unkeyed close's character timer and
                        // callsign read.
                        if let Some(ev) = t.keying.as_mut() {
                            ev.note_char(self.hop_counter, glyph.text_char());
                        }
                    }
                }
                DecoderEvent::WordBoundary { track_id, .. } => {
                    if let Some(ev) = self
                        .tracks
                        .get_mut(track_id)
                        .and_then(|t| t.keying.as_mut())
                    {
                        ev.end_word();
                    }
                }
                _ => {}
            }
        }
        // Per-track promotion timestamp, for `effective_sort_ts` below --
        // only tracks promoted THIS batch appear here, which is exactly
        // the set `effective_sort_ts` needs to special-case (see its doc
        // comment).
        let promoted_ts_by_track: std::collections::HashMap<u32, u64> = promoted_events
            .iter()
            .map(|e| (event_track_id(e), event_sample_ts(e)))
            .collect();
        // MAN-108: this batch's DORMANT-entry flushes go first, so the
        // stable sort keeps a released decoder's events ahead of a
        // same-batch woken decoder's wherever their keys tie.
        let mut events = dormant_flush;
        events.extend(pool_events);
        events.extend(promoted_events);
        // Final `finish()` events from tracks closed THIS batch via
        // HangExpired/Silent/Merged/Evicted (Codex review on PR #154,
        // round 5) -- kept out of `promoted_ts_by_track`'s source data
        // above deliberately: these events' own `event_sample_ts` (0 for
        // SpeedUpdate) must not overwrite a same-track genuine promotion
        // timestamp were one to exist this same batch (it can't in
        // practice -- a track promoted and closed within the same batch
        // never reaches `has_emitted`, per the existing MAN-19 exclusion
        // below -- but keeping this a separate vector makes that
        // non-interaction structural rather than incidental).
        events.extend(closure_flush_events);
        // MAN-19: emit one `TrackClosed` per track closed this batch (any
        // CloseReason) so downstream per-track_id state (`manta-spot`'s
        // `Validator::tracks`, `RepetitionGate::seen`) has a signal to
        // free it -- see events.rs's TrackClosed doc for the unbounded-
        // growth bug this fixes. Re-sorted with the rest per SPEC §6 rule
        // 6; `event_sample_ts` gives these no ordering claim of their own
        // (synthetic `u64::MAX`, same treatment as `SpeedUpdate`'s
        // synthetic `0` -- see that function's doc; `TrackMeta` now
        // carries a real timestamp, MAN-102 review round 2). Among
        // themselves, a merge loser's `TrackClosed` sorts before its
        // survivor's own same-batch `TrackClosed` (MAN-174) -- see
        // `sequence_batch`.
        sequence_batch(events, closed_ids, &promoted_ts_by_track)
    }

    /// Flush every track's decoder (SPEC §5 end-of-stream). Call once,
    /// after the last `process_hops`.
    pub fn finish(&mut self) -> Vec<DecoderEvent> {
        self.close_all(false)
    }

    /// Close every track at a source discontinuity (MAN-73: a live source
    /// reconnected after an outage), not a stream end. A transport gap is
    /// not evidence the RF signal ended -- the same transmission can still
    /// be on the air when samples resume (PR #207 review) -- so each track
    /// closes like a Merged/Evicted one: `CloseFlush::SpeedOnly` (no
    /// forced decode of a truncated trailing element) and
    /// `ClosureKind::Bookkeeping` with no survivor, which keeps
    /// `manta-spot`'s `Validator` from reading the post-reconnect track as a
    /// distinct message. Its pending beacons are discarded and counted
    /// (`pending_beacon_lost_to_eviction`, as for an Evicted/Silent close),
    /// never resolved against a truncated track's speed. Under the
    /// `EdgeLegacy`/`Hsmm` engines `TrackDecoder::finish_speed_only` flushes
    /// nothing (MAN-169), so those engines' buffered output is dropped here
    /// as at a merge/eviction. As with `finish`, the manager holds no tracks
    /// afterwards.
    pub fn finish_for_discontinuity(&mut self) -> Vec<DecoderEvent> {
        self.close_all(true)
    }

    /// MAN-202: the input lost samples of unknown count immediately before
    /// data sample `data_pos` of this segment; `first_hop` is
    /// [`first_hop_after_gap`]`(data_pos, hop)`, the first hop whose window
    /// holds a post-gap sample. At that hop every track then present has
    /// its continuity-dependent decode state invalidated
    /// (`TrackDecoder::note_input_gap`; refiner and crash history reset).
    /// No track closes and the sample clock does not move: the count is
    /// unknown, so there is nothing to advance by.
    pub fn note_input_gap(&mut self, first_hop: u64) {
        if let Some(&back) = self.input_gap_hops.back() {
            debug_assert!(first_hop >= back, "gap hops must not go backwards");
            if back == first_hop {
                return;
            }
        }
        self.input_gap_hops.push_back(first_hop);
        // MAN-208: no hop recorded before an unknown-length loss is
        // contiguous with what follows, for any track's refinement replay.
        match self.refine_export.as_mut() {
            Some(feed) => feed.push(crate::refine::RefineFeed::InputGap),
            None => self.refine_buf.break_at_input_gap(),
        }
    }

    /// MAN-208, multi-input sessions: this manager's front end hands its
    /// retention to the shared back end, where the validator and the
    /// scheduler live (`crate::refine::SharedRefine`), instead of retaining
    /// locally. `take_refine_feed` drains it with each batch.
    pub(crate) fn export_refine_feed(&mut self) {
        self.refine_export = Some(Vec::new());
    }

    /// The retention feed since the last call (empty unless exporting),
    /// `sample_ts` still on this input's local clock.
    pub(crate) fn take_refine_feed(&mut self) -> Vec<crate::refine::RefineFeed> {
        self.refine_export
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// MAN-208 tests: places this manager's stream position (the newest
    /// hop stepped) without stepping hops.
    #[cfg(test)]
    pub(crate) fn set_refine_stream_position(&mut self, sample_ts: u64) {
        self.refine_now_ts = sample_ts;
    }

    /// MAN-208: the scheduler's cumulative counters.
    #[cfg(test)]
    pub(crate) fn refine_counters(&self) -> crate::refine::RefineCounters {
        *self.refine.counters()
    }

    /// MAN-208: one refinement scheduler pass after a batch's decoder
    /// events reached the validator. Returns any spots the pass rescued.
    /// The pass's availability time is this manager's own stream position
    /// (the newest hop it has stepped), never a timestamp read off the
    /// batch's events: `TrackClosed` sorts at `u64::MAX`, and taking it as
    /// the clock expired every retained episode and the cap bookkeeping
    /// whenever any unrelated track closed (validate round 2, PR #520). A
    /// no-op returning nothing while `[decode.refine] enabled = false`.
    pub fn refine_step(&mut self, validator: &mut manta_spot::Validator) -> Vec<manta_spot::Spot> {
        let before = *self.refine.counters();
        let spots = self.refine.step(
            &self.refine_buf,
            validator,
            &self.decode_cfg,
            self.refine_now_ts,
        );
        crate::refine::publish_refine_deltas(
            self.quality.as_deref(),
            &before,
            self.refine.counters(),
        );
        spots
    }

    /// MAN-729 (plan P1): one refinement pass for another ensemble member
    /// of this manager's decoder group, through that member's own
    /// `scheduler` on this manager's retention, stream position and
    /// decode settings -- exactly what a single-config run of the member's
    /// settings would read. Publishes no quality deltas: only the primary
    /// member reports decode quality (plan P2).
    pub(crate) fn refine_step_with(
        &self,
        scheduler: &mut crate::refine::RefineScheduler,
        validator: &mut manta_spot::Validator,
    ) -> Vec<manta_spot::Spot> {
        scheduler.step(
            &self.refine_buf,
            validator,
            &self.decode_cfg,
            self.refine_now_ts,
        )
    }

    /// MAN-199: replay `depth` recorded hops at each lease instead of
    /// `LEAD_IN_HOPS` (at most the history's capacity).
    #[cfg(test)]
    fn set_lead_in_hops(&mut self, depth: usize) {
        self.lead_in_hops = depth;
    }

    /// MAN-202: how many unknown-length input gaps this manager has applied.
    /// Read by tests; the engine itself keys nothing off it yet (the event
    /// epoch is a follow-up).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn continuity_epoch(&self) -> u64 {
        self.continuity_epoch
    }

    /// Shared body of `finish` (`discontinuity == false`: genuine stream
    /// end, `SignalEnded`) and `finish_for_discontinuity` (`true`).
    fn close_all(&mut self, discontinuity: bool) -> Vec<DecoderEvent> {
        // The final partial detector block may contain diagnostic characters
        // newer than the last one-second recognition notification.
        if let Some(fsk) = &self.fsk {
            for entry in &mut self.rtty_log {
                if let Some(signal) = fsk.signals().iter().find(|s| s.id == entry.id) {
                    entry.decoded_text.clone_from(&signal.decoded_text);
                }
            }
        }
        use rayon::prelude::*;
        // MAN-194: end-of-stream is another point where every remaining
        // track's refiner stops receiving new input -- drain each one's
        // backlog into pending before flushing, same as every other
        // closure path (Task 3). Done as a plain sequential pass first
        // (cheap: at most GROUP_DELAY_HOPS entries per track) so the
        // parallel decode pass below sees a fully-populated `pending`.
        // MAN-202: a gap noted but not yet reached still applies, after
        // every queued entry, so the flush forces nothing across it.
        if !self.input_gap_hops.is_empty() {
            self.continuity_epoch += self.input_gap_hops.len() as u64;
            self.input_gap_hops.clear();
            for track in self.tracks.values_mut() {
                track.note_input_gap(u64::MAX);
            }
        }
        // MAN-199: `Track::close` drains the refiner backlog, the lead-in
        // and `pending` through the decoder before finishing it. A
        // discontinuity is not evidence the RF signal ended (MAN-73).
        let quality = self.quality.as_deref();
        let flush = if discontinuity {
            CloseFlush::SpeedOnly
        } else {
            CloseFlush::Forced
        };
        let flushed: Vec<DecoderEvent> = self
            .tracks
            .values_mut()
            .par_bridge()
            .flat_map_iter(|t| t.close(flush, quality))
            .collect();
        // MAN-108: a DORMANT-entry flush not yet drained by `process_hops`
        // (only possible when `step_hop` ran outside it) goes first.
        let mut events = std::mem::take(&mut self.dormant_flush);
        events.extend(flushed);
        events.sort_by_key(|e| (event_sample_ts(e), event_track_id(e)));
        // MAN-19 round 3: honor the same teardown contract `process_hops`
        // does -- a track still open when the stream ends (EOF/Ctrl-C/
        // error) must still get its `TrackClosed` if it ever emitted a
        // real event, including one this very flush just produced (mark
        // `has_emitted` from `events` first, same as `process_hops`).
        // Without this, a caller that keeps the `Validator`/
        // `RepetitionGate` alive past `finish()` (this crate's own
        // `listen()` doesn't, but the contract shouldn't depend on that)
        // would leak exactly the state this whole mechanism exists to
        // free.
        for e in &events {
            if let Some(t) = self.tracks.get_mut(&event_track_id(e)) {
                t.has_emitted = true;
            }
        }
        let closed_ids: Vec<u32> = self
            .tracks
            .iter()
            .filter(|(_, t)| t.has_emitted)
            .map(|(&id, _)| id)
            .collect();
        // MAN-19 round 7: append, then apply ONE consistent global
        // `(sample_ts, track_id)` sort (SPEC-decode-core.md §6 rule 6) --
        // round 4's version appended without re-sorting specifically to
        // dodge `TrackClosed`'s old ts=0 treatment (which would've put a
        // track's own closure *before* the real content this same flush
        // just produced for it), but that broke the spec's single-global-
        // sort requirement. Now that `event_sample_ts` gives `TrackClosed`
        // a synthetic `u64::MAX` (guaranteed after every real event, for
        // every track, not just this one), a normal full re-sort is safe
        // and correct again.
        events.extend(
            closed_ids
                .into_iter()
                .map(|track_id| DecoderEvent::TrackClosed {
                    track_id,
                    // Overall stream end -- always a genuine end-of-signal
                    // (round 9). A discontinuity is not (MAN-73).
                    closure: if discontinuity {
                        ClosureKind::Bookkeeping {
                            survivor_track_id: None,
                        }
                    } else {
                        ClosureKind::SignalEnded
                    },
                }),
        );
        events.sort_by_key(|e| (event_sample_ts(e), event_track_id(e)));
        let n_closed = self.tracks.len() as u64;
        if discontinuity {
            self.close_counts.reconnect += n_closed;
        } else {
            self.close_counts.source_end += n_closed;
        }
        self.tracks.clear();
        events
    }

    /// Drain every track's `pending` queue through its decoder, in
    /// parallel (ARCHITECTURE §10's decoder pool: tracks are work items,
    /// decoders are independent `Send` state machines processed in any
    /// order). Called once per `process_hops` batch, against the *current*
    /// `self.tracks` map -- after this batch's merges/evictions have
    /// already removed any tracks whose `pending` would otherwise be
    /// stale, so there is no path to draining a since-removed track's
    /// queue. MAN-760: the parallel pass is skipped when no decoding track
    /// has queued input or lead-in, so an empty batch never wakes the pool.
    fn drain_pool(&mut self) -> Vec<DecoderEvent> {
        use rayon::prelude::*;
        let quality = self.quality.as_deref();
        // MAN-208: the entries about to reach a decoder are exactly the
        // observations a refinement replay needs -- record them (by
        // track_id; `values_mut` below loses the key) before the parallel
        // pass consumes them. Retention is off at `lookback_secs == 0`.
        if self.decode_cfg.refine.enabled && self.decode_cfg.refine.lookback_secs > 0.0 {
            // MAN-525: recorded straight from the tracks, in the same
            // order, with no intermediate `Vec` (disjoint field borrows).
            let feed = self
                .tracks
                .iter()
                .filter(|(_, t)| t.decoder.is_some())
                .flat_map(|(id, t)| {
                    t.pending.iter().map(move |e| {
                        (
                            *id,
                            crate::refine::replay_entry((e.0, e.1, e.2, e.3, e.4, e.5, false)),
                        )
                    })
                });
            match self.refine_export.as_mut() {
                Some(out) => {
                    out.extend(feed.map(|(id, e)| crate::refine::RefineFeed::Entry(id, e)))
                }
                None => {
                    for (id, entry) in feed {
                        self.refine_buf.record(id, entry);
                    }
                }
            }
        }
        // MAN-760: nothing to decode, so do not wake the pool: `par_bridge`
        // over an empty iterator still injects a job, wakes the workers and
        // blocks this thread until they finish. The condition is exactly the
        // `filter_map` below, so the events cannot change.
        if !self
            .tracks
            .values()
            .any(|t| t.decoder.is_some() && !(t.pending.is_empty() && t.lead_in.is_empty()))
        {
            return Vec::new();
        }
        #[cfg(test)]
        {
            self.pool_passes += 1;
        }
        let mut events: Vec<DecoderEvent> = self
            .tracks
            .values_mut()
            .filter_map(|t| {
                // MAN-313: a track awaiting qualification keeps its queue
                // until a decoder is leased.
                // MAN-199: the lead-in goes through first.
                let decoder = t.decoder.as_mut()?;
                if t.pending.is_empty() && t.lead_in.is_empty() {
                    None
                } else {
                    let lead_in = std::mem::take(&mut t.lead_in);
                    // MAN-117: drained in place by `push_pending`, which
                    // keeps its capacity for the next batch.
                    Some((
                        decoder,
                        &mut t.snr_peak_db,
                        &mut t.garbles_published,
                        &mut t.input_gaps,
                        lead_in,
                        &mut t.pending,
                    ))
                }
            })
            .par_bridge()
            .flat_map_iter(
                |(decoder, peak, garbles_published, gaps, lead_in, pending)| {
                    let mut out = Vec::new();
                    push_lead_in(decoder, lead_in, &mut out);
                    push_pending(decoder, peak, pending, gaps, quality, &mut out);
                    publish_garbles(decoder, garbles_published, quality);
                    out
                },
            )
            .collect();
        events.sort_by_key(|e| (event_sample_ts(e), event_track_id(e)));
        events
    }
}

/// MAN-199: push a track's lead-in through its decoder, ahead of its
/// `pending` queue. No SNR, frequency or rail-ratio bookkeeping: those
/// follow the report cadence, which the lead-in does not advance. Recorded
/// hops carry no spectral reference (not recorded, so `None`, never a
/// substitute). Every entry precedes every MAN-202 gap marker: the history
/// is cleared at each gap.
fn push_lead_in(
    decoder: &mut TrackDecoder,
    lead_in: Vec<LeadInEntry>,
    out: &mut Vec<DecoderEvent>,
) {
    for (amp, raw_power, ts) in lead_in {
        decoder.push_lead_in_hop_into(amp, raw_power, None, ts, out);
    }
}

/// Push one track's queued `pending` entries through its decoder: the
/// shared body of `TrackManager::drain_pool` and `Track::close`.
///
/// MAN-102: SPEC §2.3's floor-based estimate, in the 2500 Hz reference
/// bandwidth, held at its peak since this track's last SPEC §5 reporting
/// boundary (see `snr_peak_db`'s and `pending`'s doc comments on `Track`).
/// The reset below is keyed to the boundary itself (`hop_count() %
/// META_INTERVAL_HOPS == 0`), not to `TrackMeta` actually being emitted:
/// before `Demod::running()` (init/retrying, SPEC §3.2) no `TrackMeta`
/// fires at all, and resetting only on emission left the peak window
/// unbounded for however long init took instead of one interval (review
/// round 2, finding 2). This still lands on the exact hop a report fires
/// when one does (review round 1 findings 2/3): the boundary check is the
/// same hop the decoder itself gates `TrackMeta` emission on. Consumed only
/// by the `Legacy` engine (`TrackDecoder::tick_meta`); `EdgeLegacy`/`Hsmm`
/// source their own SPEC v2 §2.3 evidence-derived estimate instead, so this
/// call is harmless but inert for those two engines. MAN-211: each entry's
/// own hop's centroid is set first, so a `TrackMeta` the push emits pairs
/// it with the same hop's `sample_ts`.
///
/// MAN-202: every gap marker in `gaps` is applied
/// (`TrackDecoder::note_input_gap`) before the first entry stamped at or
/// after it, so one copy of this loop applies gaps for all three callers.
///
/// MAN-117: `pending` is drained in place and keeps its capacity up to
/// `PENDING_RETAIN_ENTRIES`; each hop's events go straight into `out`.
fn push_pending(
    decoder: &mut TrackDecoder,
    peak: &mut f32,
    pending: &mut Vec<PendingEntry>,
    gaps: &mut VecDeque<u64>,
    quality: Option<&DecodeQualityObserver>,
    out: &mut Vec<DecoderEvent>,
) {
    for (amp, raw_power, spectral_ref_power, ts, snr_db, freq_hz) in pending.drain(..) {
        while gaps.front().is_some_and(|&g| ts >= g) {
            gaps.pop_front();
            out.extend(decoder.note_input_gap());
        }
        *peak = peak.max(snr_db);
        decoder.set_snr_2500_db(*peak - manta_decode::SNR_BW_CORR_DB);
        decoder.set_freq_hz(freq_hz);
        decoder.push_hop_into(amp, raw_power, spectral_ref_power, ts, out);
        if decoder
            .hop_count()
            .is_multiple_of(manta_decode::META_INTERVAL_HOPS)
        {
            *peak = f32::NEG_INFINITY;
        }
        sample_rail_ratio_at_boundary(decoder, quality);
    }
    pending.shrink_to(PENDING_RETAIN_ENTRIES);
}

/// MAN-202: a track closing before its decoder reached a gap marker's hop
/// still applies the gap, so the closing flush forces nothing from a run
/// that spans it.
fn apply_remaining_gaps(
    decoder: &mut TrackDecoder,
    gaps: &mut VecDeque<u64>,
    out: &mut Vec<DecoderEvent>,
) {
    while gaps.pop_front().is_some() {
        out.extend(decoder.note_input_gap());
    }
}

/// MAN-202: the first hop whose window holds data sample `data_pos`. Hop `m`
/// is computed from channelizer input `[m·hop, m·hop + filter_len)`
/// (`Channelizer::process`), and every segment feeds `filter_len` zeros
/// before data sample 0, so hop `m` covers data `[m·hop − filter_len,
/// m·hop)` and the first one reaching `data_pos` is `data_pos / hop + 1`.
pub(crate) fn first_hop_after_gap(data_pos: u64, hop: u64) -> u64 {
    data_pos / hop + 1
}

/// SPEC §6 rule 6 resequencing key: the sample timestamp an event is
/// anchored to, `0` for `SpeedUpdate` (no inherent timestamp -- sorts
/// first among ties on `event_track_id`), or `u64::MAX` for `TrackClosed`
/// -- a synthetic "after everything" marker, not `0` (round 7 review):
/// `TrackClosed` isn't anchored to a real timestamp either, but unlike
/// `SpeedUpdate` it must never sort before another real event for the
/// SAME track_id (a track's own final `CharDecoded`/`WordBoundary`,
/// `finish()`'s flush) -- doing so lets a consumer free that track's state
/// and then recreate it processing the trailing events, with nothing left
/// to ever clean that up again (the exact leak this whole mechanism exists
/// to prevent). `MAX` guarantees that regardless of how large a real
/// `sample_ts` grows. This is what lets `finish()` (and `process_hops`)
/// apply ONE consistent `(sample_ts, track_id)` sort across the whole
/// batch (SPEC-decode-core.md §6 rule 6) instead of the append-without-
/// re-sorting workaround round 4 used.
///
/// `TrackMeta` carries a real `sample_ts` rather than tying at `0` like
/// `SpeedUpdate` (MAN-102 review round 2 finding: pinning it to `0` sorted
/// every `TrackMeta` ahead of its *entire* emitting batch, including
/// earlier-hop `CharDecoded`/`WordBoundary` events from the same batch, so
/// a just-reset/just-reported SNR value could retroactively attach to
/// characters decoded before it -- with the magnitude of the error
/// depending on the caller's chunk size (`decode_samples` vs.
/// `listen`/`soak_metrics`)).
pub(crate) fn event_sample_ts(e: &DecoderEvent) -> u64 {
    match e {
        DecoderEvent::CharDecoded { sample_ts, .. }
        | DecoderEvent::WordBoundary { sample_ts, .. }
        | DecoderEvent::TrackPromoted { sample_ts, .. }
        | DecoderEvent::TrackMeta { sample_ts, .. }
        | DecoderEvent::ReadingsHeld { sample_ts, .. }
        | DecoderEvent::TimingUpdate { sample_ts, .. }
        | DecoderEvent::KeyTransition { sample_ts, .. } => *sample_ts,
        DecoderEvent::SpeedUpdate { .. } => 0,
        DecoderEvent::TrackClosed { .. } => u64::MAX,
    }
}

/// `SpeedUpdate`/`TrackMeta` carry no real timestamp of their own (0,
/// "no ordering claim" -- true whenever their track had no same-batch
/// promotion, the overwhelming common case, left completely unchanged
/// here). But when the SAME track also has a `TrackPromoted` THIS batch,
/// sorting them at a flat 0 can place them before that promotion's real,
/// later timestamp -- backwards, since promotion logically precedes any
/// output the newly-created decoder produces. Two earlier attempts got
/// this wrong: pinning `TrackPromoted` to 0 too "fixed" same-track order
/// but broke cross-track order (a promotion could then sort before an
/// unrelated OTHER track's genuinely-earlier event, round-7 review); a
/// post-sort remove/insert pass fixed that but could itself jump a
/// promotion across an unrelated track's real, intervening timestamp
/// (round-8 review) -- neither extra pass composes safely with a plain
/// `(sample_ts, track_id)` sort.
///
/// The actual fix: express it ENTIRELY as a sort key, no post-processing.
/// A pinned event borrows its OWN track's same-batch promotion timestamp
/// (if one exists) instead of a flat 0 -- landing it in the correct
/// global chronological neighborhood, exactly where that promotion
/// already correctly sorts -- and an explicit tier (`TrackPromoted` = 0,
/// everything else = 1) breaks the resulting tie in the promotion's
/// favor. A single total-order sort composes safely by construction;
/// there is nothing left to accidentally disturb.
fn effective_sort_ts(
    e: &DecoderEvent,
    promoted_ts_by_track: &std::collections::HashMap<u32, u64>,
) -> u64 {
    match e {
        // `TrackMeta` now carries a real `sample_ts` (MAN-102 review round
        // 2) and falls through to `event_sample_ts` below like any other
        // real-timestamped event -- it no longer needs the same-batch
        // promotion-timestamp pin `SpeedUpdate` still does (Codex review,
        // PR #134 round 1: pinning it here silently overrode that real
        // timestamp, so a `TrackMeta` after an earlier `CharDecoded`/
        // `WordBoundary` in the same batch sorted to the front instead of
        // where it actually happened, letting `Validator` apply the new
        // peak-held SNR to an earlier spot depending on batch chunking).
        // MAN-199: a decoder leased this batch replays its lead-in, whose
        // events carry timestamps from before its promotion. Every event of
        // a same-batch promoted track except the promotion itself and its
        // `TrackClosed` therefore sorts no earlier than that promotion; for
        // `SpeedUpdate` (0) this is the pin above, and for any event after
        // the promotion hop it is its own timestamp.
        DecoderEvent::TrackPromoted { .. } | DecoderEvent::TrackClosed { .. } => event_sample_ts(e),
        other => {
            let ts = event_sample_ts(other);
            promoted_ts_by_track
                .get(&event_track_id(other))
                .map_or(ts, |&p| ts.max(p))
        }
    }
}

/// SPEC §6 rule 6 resequencing for one `process_hops` batch, plus
/// MAN-174: a merge loser's `TrackClosed` sorts before its survivor's own
/// same-batch `TrackClosed`, so a consumer migrating the loser's deferred
/// evidence (manta-spot's pending beacons) finds the survivor still open.
/// Every other event keeps `(sample_ts, track_id, tier)` order: the
/// second key is non-zero only for a `TrackClosed`, and every
/// `TrackClosed` already sorts after every other event of the batch (its
/// synthetic `u64::MAX` timestamp, see `event_sample_ts`), so it reorders
/// closures among themselves and nothing else. Independent closures stay
/// in `track_id` order.
fn sequence_batch(
    mut events: Vec<DecoderEvent>,
    closed_ids: Vec<(u32, ClosureKind)>,
    promoted_ts_by_track: &std::collections::HashMap<u32, u64>,
) -> Vec<DecoderEvent> {
    let depth = closure_depths(&closed_ids);
    events.extend(
        closed_ids
            .into_iter()
            .map(|(track_id, closure)| DecoderEvent::TrackClosed { track_id, closure }),
    );
    events.sort_by_key(|e| {
        let closure_depth = match e {
            DecoderEvent::TrackClosed { track_id, .. } => depth.get(track_id).copied().unwrap_or(0),
            _ => 0,
        };
        (
            effective_sort_ts(e, promoted_ts_by_track),
            std::cmp::Reverse(closure_depth),
            event_track_id(e),
            event_kind_tier(e),
        )
    });
    events
}

/// For each track closed this batch: how many same-batch merge hops lead
/// from it, survivor to survivor, before reaching a track that is not
/// itself closed this batch (or that closed with no survivor). 0 for a
/// non-merge closure, or a merge whose survivor stays open. A loser's
/// depth is always its survivor's plus one, so sorting closures by
/// descending depth puts every loser ahead of its survivor (MAN-174).
/// The walk is bounded by the number of closures, so a malformed cycle
/// cannot hang it; only `BTreeMap`s are used (SPEC §6 rule 3).
fn closure_depths(closed: &[(u32, ClosureKind)]) -> BTreeMap<u32, usize> {
    let survivor_of: BTreeMap<u32, Option<u32>> = closed
        .iter()
        .map(|&(track_id, closure)| {
            let survivor = match closure {
                ClosureKind::Bookkeeping { survivor_track_id } => survivor_track_id,
                ClosureKind::SignalEnded => None,
            };
            (track_id, survivor)
        })
        .collect();
    survivor_of
        .keys()
        .map(|&track_id| {
            let mut depth = 0;
            let mut current = track_id;
            while depth < closed.len() {
                match survivor_of.get(&current).copied().flatten() {
                    Some(survivor) if survivor_of.contains_key(&survivor) => {
                        depth += 1;
                        current = survivor;
                    }
                    _ => break,
                }
            }
            (track_id, depth)
        })
        .collect()
}

/// Tertiary sort key, after `(effective_sort_ts, track_id)`: `TrackPromoted`
/// sorts before every other kind whenever they tie (which only happens
/// when a pinned event borrows its own track's promotion timestamp via
/// `effective_sort_ts` above, or by pure numeric coincidence -- itself
/// harmless, since SPEC doesn't define a relative order for two
/// genuinely-identical real timestamps beyond `(sample_ts, track_id)`).
fn event_kind_tier(e: &DecoderEvent) -> u8 {
    match e {
        DecoderEvent::TrackPromoted { .. } => 0,
        _ => 1,
    }
}

/// SPEC §6 rule 6 resequencing key: the owning track's id, every
/// `DecoderEvent` variant carries one.
pub(crate) fn event_track_id(e: &DecoderEvent) -> u32 {
    match e {
        DecoderEvent::CharDecoded { track_id, .. }
        | DecoderEvent::WordBoundary { track_id, .. }
        | DecoderEvent::SpeedUpdate { track_id, .. }
        | DecoderEvent::TrackMeta { track_id, .. }
        | DecoderEvent::ReadingsHeld { track_id, .. }
        | DecoderEvent::TimingUpdate { track_id, .. }
        | DecoderEvent::KeyTransition { track_id, .. }
        | DecoderEvent::TrackPromoted { track_id, .. }
        | DecoderEvent::TrackClosed { track_id, .. } => *track_id,
    }
}

#[cfg(test)]
mod tests {
    /// MAN-613: edge peaks over a 16-channel spectrum after `past` hops.
    fn edges(past: &[Vec<f64>], now: &[f64]) -> Vec<(f64, f64)> {
        let past: VecDeque<Vec<f64>> = past.iter().cloned().collect();
        let mut out = Vec::new();
        neighbour_edge_peaks(now, &past, &mut out);
        out
    }

    /// MAN-613: a neighbour two channels away rising 40 dB marks a weak
    /// silent track; three channels away, or 10 dB above it, does not.
    #[test]
    fn a_strong_neighbour_edge_within_two_channels_is_seen() {
        let quiet = vec![-70.0; 16];
        let mut rise = quiet.clone();
        rise[7] = -30.0;
        let e = edges(&[quiet.clone(), quiet.clone(), quiet.clone()], &rise);
        assert!(neighbour_edge_near(&e, 5));
        assert!(neighbour_edge_near(&e, 9));
        assert!(!neighbour_edge_near(&e, 4), "three channels away");
        let mut small = quiet.clone();
        small[7] = -58.0;
        let e = edges(&[quiet.clone(), quiet.clone(), quiet.clone()], &small);
        assert!(!neighbour_edge_near(&e, 5), "only 12 dB above the track");
    }

    /// MAN-613: a track's own falling edge, whose skirt channel's past
    /// peak exceeds the track's fallen present, never marks it.
    #[test]
    fn a_tracks_own_falling_edge_is_not_a_neighbour_edge() {
        let mut mark = vec![-70.0; 16];
        mark[5] = -30.0;
        mark[6] = -40.0;
        mark[4] = -40.0;
        let quiet = vec![-70.0; 16];
        let e = edges(&[mark.clone(), mark.clone(), mark], &quiet);
        assert!(!neighbour_edge_near(&e, 5));
    }

    // MAN-13 (D3): interleaved track ids.

    fn id_space_manager() -> TrackManager {
        TrackManager::new(64, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default())
    }

    fn spawned_ids(tm: &mut TrackManager, n: usize) -> Vec<u32> {
        (0..n)
            .map(|k| {
                let id = tm.next_track_id();
                tm.spawn(5 + 8 * k);
                id
            })
            .collect()
    }

    #[test]
    fn pair_true_confirmation_and_dormant_wake_use_configured_count() {
        for count in [2, 19] {
            let cfg = DetectorConfig {
                confirm_hops: count,
                ..DetectorConfig::default()
            };
            let mut life = Lifecycle::new(&cfg);
            for _ in 1..count - 1 {
                assert_eq!(life.on_hop(true, false, false), LifecycleEvent::None);
            }
            assert_eq!(life.on_hop(true, false, false), LifecycleEvent::Promoted);
            life.state = LifecycleState::Dormant;
            life.confirm_count = 0;
            for _ in 1..count {
                assert_eq!(life.on_hop(true, false, false), LifecycleEvent::None);
            }
            assert_eq!(life.on_hop(true, false, false), LifecycleEvent::Reacquired);
            let mut missed = Lifecycle::new(&cfg);
            assert_eq!(
                missed.on_hop(false, true, false),
                LifecycleEvent::Closed(CloseReason::Unconfirmed)
            );
        }
    }

    #[test]
    fn track_ids_interleave_by_input() {
        let mut tm = id_space_manager();
        tm.set_track_id_space(crate::multi::TrackIdSpace {
            first: 2,
            stride: 3,
            limit: None,
        });
        assert_eq!(spawned_ids(&mut tm, 3), vec![2, 5, 8]);
        let mut ids: Vec<u32> = tm.tracks.keys().copied().collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![2, 5, 8]);
    }

    #[test]
    fn one_input_track_ids_are_todays_numbering() {
        let mut tm = id_space_manager();
        tm.set_track_id_space(crate::multi::TrackIdSpace::SINGLE);
        assert_eq!(spawned_ids(&mut tm, 3), vec![1, 2, 3]);
        let mut fresh = id_space_manager();
        assert_eq!(spawned_ids(&mut fresh, 3), vec![1, 2, 3]);
    }

    #[test]
    fn resume_after_discontinuity_keeps_the_input_residue() {
        let space = crate::multi::TrackIdSpace {
            first: 3,
            stride: 4,
            limit: None,
        };
        let mut tm = id_space_manager();
        tm.set_track_id_space(space);
        spawned_ids(&mut tm, 2);
        tm.finish_for_discontinuity();
        let next = tm.next_track_id();
        let mut seg = id_space_manager();
        seg.set_track_id_space(space);
        seg.resume_track_ids_from(next);
        for id in spawned_ids(&mut seg, 3) {
            assert_eq!(id % 4, 3, "id {id} left input 2's residue");
            assert!(id >= next);
        }
    }

    #[test]
    fn track_id_overflow_wraps_to_the_inputs_first_id() {
        let mut tm = id_space_manager();
        tm.set_track_id_space(crate::multi::TrackIdSpace {
            first: 2,
            stride: 3,
            limit: None,
        });
        tm.resume_track_ids_from(u32::MAX - 1);
        tm.spawn(5);
        assert_eq!(tm.next_track_id(), 2);
    }

    /// MAN-680 (D6): every decoder group's ids keep the input residue,
    /// stay inside the group's block, and wrap to the group's first id
    /// before leaving it.
    #[test]
    fn group_track_ids_keep_the_input_residue_and_wrap_inside_their_block() {
        use crate::multi::{TrackIdSpace, GROUP_ID_BLOCK, MAX_DECODER_GROUPS};
        for inputs in [1usize, 3, 8] {
            let n = inputs as u32;
            let block = (GROUP_ID_BLOCK / n) * n;
            for group in 0..MAX_DECODER_GROUPS {
                let low = 1 + group as u32 * block;
                for input in 0..inputs {
                    let space = TrackIdSpace::for_group(input, inputs, group);
                    assert_eq!(space.first, low + input as u32);
                    assert_eq!(space.stride, n);
                    assert_eq!(space.limit, Some(low + block));
                    let mut tm = id_space_manager();
                    tm.set_track_id_space(space);
                    for id in spawned_ids(&mut tm, 3) {
                        assert_eq!((id - 1) % n, input as u32, "id {id} left input {input}");
                        assert!(
                            (low..low + block).contains(&id),
                            "id {id} left group {group}"
                        );
                    }
                    // The last id of the input inside the block, then the wrap.
                    let last = low + block - n + input as u32;
                    tm.resume_track_ids_from(last);
                    assert_eq!(spawned_ids(&mut tm, 2), vec![last, space.first]);
                }
            }
        }
        // Without an ensemble the space has no limit, as before.
        assert_eq!(TrackIdSpace::for_input(1, 3).limit, None);
        assert_eq!(TrackIdSpace::SINGLE.limit, None);
    }

    use super::*;

    /// MAN-753: finite nonnegative powers for `hop_power_db`'s oracle test:
    /// signed zeros, the subnormal and normal edges, the epsilon's
    /// neighbourhood, unit and maximum power, both sides of every lookup
    /// anchor and power of two, half-dB histogram edges, and an evenly
    /// spaced sweep over every f32 exponent and mantissa.
    fn hop_power_db_cases() -> Vec<f32> {
        let mut bits: Vec<u32> = Vec::new();
        let mut around = |b: u32| {
            bits.extend([b.saturating_sub(1), b, b.saturating_add(1)]);
        };
        for p in [
            0.0f32,
            -0.0,
            f32::from_bits(1),
            f32::from_bits(0x007f_ffff),
            f32::MIN_POSITIVE,
            1e-21,
            1e-20,
            1e-19,
            1e-12,
            1.0,
            f32::MAX,
        ] {
            around(p.to_bits());
        }
        // Every biased exponent: each of the 128 lookup anchors (the top
        // seven of the 23 fraction bits) and its neighbours, the power of
        // two among them.
        for exp in 1u32..=254 {
            for anchor in 0u32..128 {
                around((exp << 23) | (anchor << 16));
            }
        }
        // Half-dB floor-histogram edges from -200 dB (the epsilon) to the
        // top of the f32 range.
        for step in -400i32..=770 {
            let p = 10f64.powf(f64::from(step) * 0.05) as f32;
            if p.is_finite() {
                around(p.to_bits());
            }
        }
        // An evenly spaced sweep of nonnegative finite bit patterns.
        let top = f32::MAX.to_bits();
        let stride = top / 1_000_003;
        bits.extend((0..=1_000_003u32).map(|i| (i * stride).min(top)));
        bits.into_iter()
            .map(f32::from_bits)
            .filter(|p| p.is_finite() && *p >= 0.0)
            .collect()
    }

    /// MAN-753: the detector's table-and-series conversion stays within
    /// `2e-13` dB of SPEC §1.3's `power_db` on the sampled powers
    /// and keeps `power_db_matches_spec_epsilon`'s silence and
    /// unit-power pins.
    #[test]
    fn hop_power_db_matches_reference() {
        let cases = hop_power_db_cases();
        assert!(cases.len() > 1_000_000, "only {} cases", cases.len());
        let mut worst = (0.0f64, 0.0f32);
        for p in cases {
            let got = hop_power_db(p);
            let want = power_db(p);
            assert!(got.is_finite(), "hop_power_db({p:e}) = {got}");
            let err = (got - want).abs();
            assert!(
                err <= 2e-13,
                "hop_power_db({p:e}) = {got:.17e}, power_db = {want:.17e}, error {err:e} dB"
            );
            if err > worst.0 {
                worst = (err, p);
            }
        }
        assert!((hop_power_db(0.0) - (-200.0)).abs() < 1e-9);
        assert!((hop_power_db(-0.0) - (-200.0)).abs() < 1e-9);
        assert!(hop_power_db(1.0).abs() < 1e-6);
        eprintln!("hop_power_db max error {:e} dB at {:e}", worst.0, worst.1);
    }

    /// MAN-753: negative, infinite and NaN powers take `power_db`'s exact
    /// result: finite where `P + 1e-20` is still positive, NaN past it,
    /// `+inf` for `+inf`, NaN for `-inf` and NaN.
    #[test]
    fn hop_power_db_preserves_exceptional_inputs() {
        for p in [
            -1e-21f32,
            -9.9e-21,
            -1.01e-20,
            -1e-19,
            -1.0,
            f32::MIN,
            -f32::from_bits(1),
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            -f32::NAN,
        ] {
            let got = hop_power_db(p);
            let want = power_db(p);
            if want.is_nan() {
                assert!(got.is_nan(), "hop_power_db({p:e}) = {got}, want NaN");
            } else {
                assert_eq!(got.to_bits(), want.to_bits(), "hop_power_db({p:e})");
            }
        }
        // Both sides of the zero-argument boundary are exercised.
        assert!(power_db(-1e-21).is_finite());
        assert!(power_db(-1e-19).is_nan());
        assert_eq!(hop_power_db(f32::INFINITY), f64::INFINITY);
    }

    #[test]
    fn close_counts_adds_every_reason() {
        let a = CloseCounts {
            restricted: 0,
            unconfirmed: 1,
            hang_expired: 2,
            silent: 3,
            merged: 4,
            evicted: 5,
            rtty: 6,
            not_cw: 7,
            unkeyed: 8,
            false_lease_hops: 9,
            source_end: 10,
            reconnect: 11,
        };
        let b = CloseCounts {
            restricted: 0,
            unconfirmed: 10,
            hang_expired: 20,
            silent: 30,
            merged: 40,
            evicted: 50,
            rtty: 60,
            not_cw: 70,
            unkeyed: 80,
            false_lease_hops: 90,
            source_end: 100,
            reconnect: 110,
        };
        assert_eq!(
            a + b,
            CloseCounts {
                restricted: 0,
                unconfirmed: 11,
                hang_expired: 22,
                silent: 33,
                merged: 44,
                evicted: 55,
                rtty: 66,
                not_cw: 77,
                unkeyed: 88,
                false_lease_hops: 99,
                source_end: 110,
                reconnect: 121,
            }
        );
    }

    #[test]
    fn default_detector_config_has_rtty_on_and_7500_dwell_hops() {
        let d = DetectorConfig::default();
        assert!(d.rtty_filter);
        assert_eq!(d.rtty_dwell_hops, 7500);
        assert_eq!(d.rtty_dwell_hops / FSK_BLOCK_HOPS as u64, 20);
    }

    /// MAN-314: a 30 dB RTTY signal's tracks close as `CloseReason::Rtty`
    /// once it is marked, counted in `CloseCounts::rtty`, and its marked
    /// entry lands in `rtty_signals`.
    #[test]
    fn rtty_close_is_counted_and_bookkeeping() {
        use manta_testkit::fsk::{add_fsk, FskSpec};
        let fs = 96_000.0;
        let (mut iq, _) = manta_testkit::scene::render_scene(&[], fs, 40.0, Some(11)).unwrap();
        add_fsk(
            &mut iq,
            fs,
            &FskSpec {
                mark_below_space: false,
                mark_offset_hz: 15_000.0,
                shift_hz: 170.0,
                baud: 45.45,
                snr_2500_db: 30.0,
                text: "CQ TEST DE W1AW W1AW RYRYRY 599 001 ".into(),
                start_s: 0.0,
                watterson: None,
                seed: 1,
            },
        );
        let mut ch = manta_dsp::channelizer::Channelizer::new(fs, 0.0).unwrap();
        let hop = ch.hop() as u64;
        let mut tm = TrackManager::new(
            ch.n_channels(),
            fs,
            0.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        let mut events = Vec::new();
        for chunk in iq.chunks(4096) {
            events.extend(tm.process_hops(&ch.process(chunk), |m| m * hop));
        }
        assert_eq!(tm.rtty_signals().len(), 1, "{:?}", tm.rtty_signals());
        assert!(tm.rtty_changes() >= 1);
        assert!(tm.close_counts().rtty >= 1, "{:?}", tm.close_counts());

        let off = DetectorConfig {
            rtty_filter: false,
            ..DetectorConfig::default()
        };
        let mut ch = manta_dsp::channelizer::Channelizer::new(fs, 0.0).unwrap();
        let mut tm_off = TrackManager::new(ch.n_channels(), fs, 0.0, off, DecodeConfig::default());
        for chunk in iq.chunks(4096) {
            tm_off.process_hops(&ch.process(chunk), |m| m * hop);
        }
        assert!(tm_off.rtty_signals().is_empty());
        assert_eq!(tm_off.close_counts().rtty, 0);
    }

    /// MAN-314: past `RTTY_LOG_CAP` a stream's log drops the oldest
    /// cleared entries; after `keep_full_rtty_history` (what
    /// `decode_samples` calls) every entry stays.
    #[test]
    fn rtty_log_cap_is_lifted_by_keep_full_rtty_history() {
        let fill = |tm: &mut TrackManager| {
            for id in 0..=RTTY_LOG_CAP as u32 {
                tm.rtty_log.push(RttyLogEntry {
                    decoded_text: String::new(),
                    id,
                    mark_hz: 14_085_170.0,
                    space_hz: 14_085_000.0,
                    shift_hz: 170.0,
                    measured_shift_hz: 170.0,
                    marked_sample_ts: u64::from(id),
                    cleared_sample_ts: Some(u64::from(id) + 1),
                });
            }
            tm.update_rtty_log(RTTY_LOG_CAP as u64 + 2);
        };
        let new_tm = || {
            TrackManager::new(
                64,
                96_000.0,
                0.0,
                DetectorConfig::default(),
                DecodeConfig::default(),
            )
        };

        let mut stream = new_tm();
        fill(&mut stream);
        assert_eq!(stream.rtty_signals().len(), RTTY_LOG_CAP);
        assert_eq!(stream.rtty_signals()[0].id, 1);

        let mut file = new_tm();
        file.keep_full_rtty_history();
        fill(&mut file);
        assert_eq!(file.rtty_signals().len(), RTTY_LOG_CAP + 1);
        assert_eq!(file.rtty_signals()[0].id, 0);
    }

    fn cfg() -> DetectorConfig {
        DetectorConfig {
            confirm_hops: 5,
            hang_hops: 10,
            gc_hops: 20,
            ..DetectorConfig::default()
        }
    }

    /// `DetectorConfig::default()` with the MAN-313 non-CW filter off:
    /// promotion leases a decoder and emits `TrackPromoted` at once, as
    /// before MAN-313.
    fn default_filter_off() -> DetectorConfig {
        DetectorConfig {
            non_cw_filter: false,
            ..DetectorConfig::default()
        }
    }

    /// MAN-118 PR #277 review: a closing track's flush drains its queued
    /// hops through the decoder, so a 1 Hz reporting boundary it crosses
    /// must reach `manta_track_rail_ratio` just as one `drain_pool` crosses
    /// does. One interval of keyed envelope initializes the `Legacy` rails
    /// by its last hop, the boundary, so each path records one sample.
    #[test]
    fn every_pending_drain_samples_the_rail_ratio_at_a_reporting_boundary() {
        let keyed: Vec<f32> = (0..12)
            .flat_map(|_| [1.0f32; 15].into_iter().chain([0.01f32; 15]))
            .chain([1.0f32; 15])
            .collect();
        assert_eq!(keyed.len() as u64, manta_decode::META_INTERVAL_HOPS);
        let queue = || -> Vec<(f32, f32, Option<f32>, u64, f32, f64)> {
            keyed
                .iter()
                .enumerate()
                .map(|(i, &a)| (a, a * a, None, i as u64 * 256, 20.0, 0.0))
                .collect()
        };
        let rail_samples = |path: &str| {
            let obs = Arc::new(DecodeQualityObserver::new());
            let mut tm =
                TrackManager::new(64, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
            tm.set_quality_observer(Some(obs.clone()));
            tm.spawn(10);
            let track = tm.tracks.values_mut().next().unwrap();
            track.decoder = Some(TrackDecoder::new(track.id, DecodeConfig::default()));
            track.pending = queue();
            match path {
                "drain_pool" => drop(tm.drain_pool()),
                "finish_decoder" => drop(track.close(CloseFlush::Forced, Some(&obs))),
                _ => drop(track.close(CloseFlush::SpeedOnly, Some(&obs))),
            }
            obs.snapshot().rail_ratio_count
        };
        for path in ["drain_pool", "finish_decoder", "finish_decoder_speed_only"] {
            assert_eq!(
                rail_samples(path),
                1,
                "{path} must sample the boundary it crosses"
            );
        }
    }

    /// MAN-211: each drain path sets the decoder's frequency from the
    /// entry it is about to push, so the `TrackMeta` a reporting boundary
    /// emits carries the centroid of the same hop as its `sample_ts`, not
    /// whatever `step_hop` last saw. Same keyed interval as the rail-ratio
    /// test above; entry `i` carries `14_000_000 + i` Hz, so the one report
    /// at the interval's last hop must read `14_000_374` Hz.
    #[test]
    fn every_pending_drain_sets_track_meta_freq_from_its_own_entry() {
        let keyed: Vec<f32> = (0..12)
            .flat_map(|_| [1.0f32; 15].into_iter().chain([0.01f32; 15]))
            .chain([1.0f32; 15])
            .collect();
        let last = manta_decode::META_INTERVAL_HOPS - 1;
        assert_eq!(keyed.len() as u64, last + 1);
        let queue = || -> Vec<(f32, f32, Option<f32>, u64, f32, f64)> {
            keyed
                .iter()
                .enumerate()
                .map(|(i, &a)| {
                    let freq_hz = 14_000_000.0 + i as f64;
                    (a, a * a, None, i as u64 * 256, 20.0, freq_hz)
                })
                .collect()
        };
        let metas = |path: &str| -> Vec<(u64, f64)> {
            let mut tm =
                TrackManager::new(64, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
            tm.spawn(10);
            let track = tm.tracks.values_mut().next().unwrap();
            track.decoder = Some(TrackDecoder::new(track.id, DecodeConfig::default()));
            track.pending = queue();
            let events = match path {
                "drain_pool" => tm.drain_pool(),
                "finish_decoder" => track.close(CloseFlush::Forced, None),
                _ => track.close(CloseFlush::SpeedOnly, None),
            };
            events
                .into_iter()
                .filter_map(|e| match e {
                    DecoderEvent::TrackMeta {
                        sample_ts, freq_hz, ..
                    } => Some((sample_ts, freq_hz)),
                    _ => None,
                })
                .collect()
        };
        for path in ["drain_pool", "finish_decoder", "finish_decoder_speed_only"] {
            assert_eq!(
                metas(path),
                vec![(last * 256, 14_000_000.0 + last as f64)],
                "{path} must report the frequency of the entry whose sample_ts it reports"
            );
        }
    }

    #[test]
    fn freq_hz_falls_back_to_center_without_phase() {
        // MAN-114: no gated hop yet (`phase_z == 0`) reports `center`, so
        // power-only test hops keep their pre-MAN-114 values.
        let mut track = Track::new(1, 5, &cfg());
        track.center = 5.25;
        assert_eq!(track.phase_z, Complex64::new(0.0, 0.0));
        let got = track.freq_hz(14_000_000.0, 93.75, 64);
        assert!(
            (got - (14_000_000.0 + 5.25 * 93.75)).abs() < 1e-9,
            "got {got}"
        );
    }

    #[test]
    fn freq_hz_uses_phase_position_when_accumulated() {
        // MAN-114: an accumulated phase product for channel position
        // `center + 0.3` reports that position, not `center`.
        let mut track = Track::new(1, 5, &cfg());
        track.center = 5.1;
        let pos = track.center + 0.3;
        let z = Complex64::from_polar(0.7, std::f64::consts::TAU * pos / 4.0);
        for _ in 0..1000 {
            track.update_phase(z);
        }
        let got = track.freq_hz(14_000_000.0, 93.75, 64);
        assert!(
            (got - (14_000_000.0 + pos * 93.75)).abs() < 1e-6,
            "got {got}, want {}",
            14_000_000.0 + pos * 93.75
        );
        // Same on the negative-frequency side: channel 60 of 64 is -4.
        let mut track = Track::new(1, 60, &cfg());
        track.center = 59.8;
        let pos = track.center + 0.3;
        track.update_phase(Complex64::from_polar(
            0.7,
            std::f64::consts::TAU * pos / 4.0,
        ));
        let got = track.freq_hz(14_000_000.0, 93.75, 64);
        let want = 14_000_000.0 + (pos - 64.0) * 93.75;
        assert!((got - want).abs() < 1e-6, "got {got}, want {want}");
    }

    #[test]
    fn freq_hz_never_reports_the_two_hops_a_crash_onset_rolls_back() {
        // MAN-114 (Codex review, PR #346, round 2): a crash is declared on
        // its third lifted hop, after the first two have already folded
        // into `phase_z` and been queued with a `freq_hz`. Those per-hop
        // reports must not carry the lifted hops' phase products: neither
        // on the lifted hops themselves nor after the rollback.
        let mut track = Track::new(1, 5, &cfg());
        track.center = 5.1;
        let pos = track.center + 0.3;
        let clean = Complex64::from_polar(0.7, std::f64::consts::TAU * pos / 4.0);
        for _ in 0..1000 {
            track.note_phase();
            track.update_phase(clean);
        }
        let want = track.freq_hz(14_000_000.0, 93.75, 64);
        assert!(
            (want - (14_000_000.0 + pos * 93.75)).abs() < 1e-6,
            "got {want}"
        );
        // Two lifted hops at a wildly different phase and +100 dB.
        let lifted = Complex64::from_polar(1e10, std::f64::consts::TAU * (pos + 0.45) / 4.0);
        for hop in 0..2 {
            track.note_phase();
            track.update_phase(lifted);
            let got = track.freq_hz(14_000_000.0, 93.75, 64);
            assert!(
                (got - want).abs() < 1e-6,
                "lifted hop {hop} reported {got}, want {want}"
            );
        }
        // Crash onset: rollback, then suppressed hops.
        track.rollback_phase();
        let got = track.freq_hz(14_000_000.0, 93.75, 64);
        assert!(
            (got - want).abs() < 1e-6,
            "onset reported {got}, want {want}"
        );
        // Back to clean hops after the crash.
        track.note_phase();
        track.update_phase(clean);
        let got = track.freq_hz(14_000_000.0, 93.75, 64);
        assert!(
            (got - want).abs() < 1e-6,
            "post-crash reported {got}, want {want}"
        );
    }

    /// MAN-627 AC7: with a retained strong peak from a one-channel peer,
    /// the limiter clips only the contaminated amplitude and keeps every
    /// entry, in order, with its raw power, timestamp, SNR, frequency and
    /// crash flag. Covers a valid target mark, a weak leaked sample, a
    /// same-carrier and an absent peer, a peer outside the anchored window,
    /// peer removal, a skipped hop, a MAN-202 input gap, a crash-held hop
    /// and wraparound at the channel array boundary.
    #[test]
    fn adjacent_leakage_limit_preserves_input_entries() {
        const N: usize = 64;
        let entry = |amp: f32, raw: f32, ts: u64, crash: bool| -> DecoderInputEntry {
            (amp, raw, Some(2.5), ts, 17.0, 14_012_000.25, crash)
        };
        let floor = || 1.0f32;
        // One hop: target home power `home`, peer home power `peer` at
        // channel `peer_k`; returns the limited burst.
        let feed = |t: &mut Track,
                    centers: &CenterIndex,
                    home: f32,
                    peer: f32,
                    peer_k: usize,
                    hop: u64,
                    burst: Vec<DecoderInputEntry>|
         -> Vec<DecoderInputEntry> {
            let mut power = vec![1.0f32; N];
            let own = (t.center.round() as i64).rem_euclid(N as i64) as usize;
            power[own] = home;
            power[peer_k] = peer;
            let mut b = burst;
            let held = b.iter().any(|e| e.6);
            t.limit_adjacent_leakage(1, &mut b, centers, &power, hop, held, None, floor);
            b
        };
        let leak = 50.0f32;
        let strong = 10_000.0f32;

        // No lease yet: the limiter is inert.
        let mut t = Track::new(1, 10, &cfg());
        let pair = CenterIndex::new([(1, 10.0), (2, 11.0)], N);
        let e = entry(leak.sqrt(), leak, 0, false);
        assert_eq!(feed(&mut t, &pair, leak, strong, 11, 0, vec![e]), vec![e]);

        // Leased at 10.0 beside a strong peer at 11.0.
        t.adj_limit.seed(10.0);
        // A valid target mark: home power well above 0.04 x peak.
        let mark = entry(5_000f32.sqrt(), 5_000.0, 512, false);
        assert_eq!(
            feed(&mut t, &pair, 5_000.0, strong, 11, 1, vec![mark]),
            vec![mark]
        );
        // A weak leaked sample, two entries in one burst: each is capped at
        // the floor amplitude; everything else and the order survive.
        let a = entry(leak.sqrt(), leak, 1024, false);
        let b = entry(0.5, 0.25, 1536, false);
        let got = feed(&mut t, &pair, leak, strong, 11, 2, vec![a, b]);
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0],
            (1.0, a.1, a.2, a.3, a.4, a.5, a.6),
            "clipped to floor"
        );
        assert_eq!(got[1], b, "already below the floor amplitude");
        // The peer keys up: the retained peak still explains the leak.
        let got = feed(&mut t, &pair, leak, 1.0, 11, 3, vec![a]);
        assert_eq!(got[0].0, 1.0, "the retained peak bridges the peer's key-up");
        // A crash-held hop keeps its amplitude for the hold path and does
        // not raise the peak.
        let held = entry(leak.sqrt(), leak, 2048, true);
        assert_eq!(
            feed(&mut t, &pair, leak, 1e9, 11, 4, vec![held]),
            vec![held]
        );
        assert!(
            t.adj_limit.peak < strong,
            "a held hop must not raise the peak"
        );

        // A skipped hop index clears the retained peak: with the peer keyed
        // up, the leaked sample passes unchanged.
        let got = feed(&mut t, &pair, leak, 1.0, 11, 6, vec![a]);
        assert_eq!(got, vec![a], "a skipped hop clears the peak");

        // A MAN-202 input gap does not skip a hop index: `process_hops`
        // calls `Track::note_input_gap` on every track, then `step_hop`
        // advances the counter by one. The gap itself must clear the peak
        // (the guard stays), so the contiguous next hop passes the leak.
        feed(&mut t, &pair, leak, strong, 11, 7, vec![a]);
        assert_eq!(feed(&mut t, &pair, leak, 1.0, 11, 8, vec![a])[0].0, 1.0);
        t.note_input_gap(4096);
        assert_eq!(t.adj_limit.guard, Some(10.0), "the gap keeps the lease");
        let got = feed(&mut t, &pair, leak, 1.0, 11, 9, vec![a]);
        assert_eq!(got, vec![a], "an input gap clears the peak");

        // Re-establish, then remove the peer: the peak clears with it.
        feed(&mut t, &pair, leak, strong, 11, 10, vec![a]);
        let alone = CenterIndex::new([(1, 10.0)], N);
        assert_eq!(feed(&mut t, &alone, leak, strong, 11, 11, vec![a]), vec![a]);

        // A same-carrier observation (0.3 channel away) is no peer.
        let same = CenterIndex::new([(1, 10.0), (2, 10.3)], N);
        assert_eq!(feed(&mut t, &same, leak, strong, 10, 12, vec![a]), vec![a]);

        // A peer 1.2 channels from the drifted live centre but 1.6 from the
        // guard centre is outside the anchored window.
        t.center = 10.4;
        let far = CenterIndex::new([(1, 10.4), (2, 11.6)], N);
        assert_eq!(feed(&mut t, &far, leak, strong, 12, 13, vec![a]), vec![a]);
        t.center = 10.0;

        // Wraparound at the channel array boundary: a target on channel 0
        // and a peer on channel 63 are one channel apart.
        let mut w = Track::new(1, 0, &cfg());
        w.center = 0.0;
        w.adj_limit.seed(0.0);
        let wrap = CenterIndex::new([(1, 0.0), (2, 63.0)], N);
        let got = feed(&mut w, &wrap, leak, strong, 63, 0, vec![a]);
        assert_eq!(got[0], (1.0, a.1, a.2, a.3, a.4, a.5, a.6), "wraps");
        // And a lease that ends at dormancy disables it.
        w.adj_limit.release();
        assert_eq!(feed(&mut w, &wrap, leak, strong, 63, 1, vec![a]), vec![a]);
    }

    /// MAN-627 (Codex review, PR #748): a crash is declared only on its
    /// `CRASH_MIN_HOPS`-th lifted hop, so the lifted hops before it reach
    /// the limiter unheld. On the declaration hop the retained peer peak
    /// goes back to its pre-onset value, as `rollback_phase` does for the
    /// phase sum. Otherwise the crash's power stays in the peak and caps
    /// the target's real marks for seconds after the crash ends.
    #[test]
    fn adjacent_leakage_limit_drops_crash_onset_peak() {
        const N: usize = 64;
        let floor = || 1.0f32;
        let pair = CenterIndex::new([(1, 10.0), (2, 11.0)], N);
        let mut t = Track::new(1, 10, &cfg());
        t.adj_limit.seed(10.0);
        // One hop: target home power `home`, peer home power `peer`, one
        // entry of power `home` flagged `crash`; returns its amplitude.
        let mut feed = |hop: u64, home: f32, peer: f32, crash: bool| -> f32 {
            let mut power = vec![1.0f32; N];
            power[10] = home;
            power[11] = peer;
            let mut b = vec![(home.sqrt(), home, None, hop * 256, 0.0, 0.0, crash)];
            t.limit_adjacent_leakage(1, &mut b, &pair, &power, hop, crash, None, floor);
            b[0].0
        };
        let peer = 1_000.0f32;
        let mark = 500.0f32;
        let crash = 1e7f32;
        for hop in 0..10 {
            assert_eq!(feed(hop, mark, peer, false), mark.sqrt());
        }
        // The crash's lifted hops before its declaration are not held.
        let onset = CRASH_MIN_HOPS - 1;
        for hop in 10..10 + onset {
            feed(hop, crash, crash, false);
        }
        // From the declaration hop on, the decoder input is held.
        for hop in 10 + onset..20 {
            feed(hop, crash, crash, true);
        }
        // After the crash the target's mark passes unchanged.
        assert_eq!(
            feed(20, mark, peer, false),
            mark.sqrt(),
            "crash-onset power must not stay in the retained peak"
        );
        // The pre-onset peak still bridges the peer's key-up: a weak leak
        // is capped at the floor amplitude.
        assert_eq!(feed(21, 30.0, 1.0, false), 1.0);
    }

    #[test]
    fn decoder_input_bypasses_the_refiner_when_disabled() {
        // MAN-168: refine_bw_hz <= 0.0 (the default) must fall back to the
        // raw owned-channel magnitude exactly as before, and never
        // construct a Refiner at all.
        let mut track = Track::new(1, 5, &cfg());
        let h = hop_with_x(0, vec![num_complex::Complex32::new(3.0, 4.0); 8]); // |z|=5
        let out = track.decoder_input(5, &h, 1000, 0.0, None, 0.0, 0.0, false);
        let expected: SmallVec<[DecoderInputEntry; 1]> =
            smallvec![(5.0, 25.0, None, 1000, 0.0, 0.0, false)];
        assert_eq!(out, expected);
        assert!(track.refiner.is_none());
    }

    #[test]
    fn decoder_input_does_not_reset_the_refiner_on_center_drift_alone() {
        // MAN-168 (Codex review on PR #161's MAN-168 ticket design):
        // resetting must be keyed on the INTEGER owned channel changing,
        // not the continuous `center` EMA -- otherwise every hop's
        // fractional drift would retrigger the FIR ramp-in transient.
        let mut track = Track::new(1, 5, &cfg());
        let h = hop_with_x(0, vec![num_complex::Complex32::new(1.0, 0.0); 8]);
        track.decoder_input(5, &h, 0, 30.0, None, 0.0, 0.0, false);
        assert_eq!(track.refiner_hops_since_reset, 1);
        // Drift center within the same integer channel k=5 across several
        // more hops -- the counter must keep GROWING (never cleared by a
        // spurious reset) since `refiner_channel` stays `Some(5)`.
        for i in 1..4u64 {
            track.center += 0.1;
            track.decoder_input(5, &h, i * 512, 30.0, None, 0.0, 0.0, false);
        }
        assert_eq!(
            track.refiner_hops_since_reset, 4,
            "center drift within the same channel must not reset the hop counter"
        );
        assert_eq!(track.refiner_channel, Some(5));
    }

    #[test]
    fn decoder_input_resets_on_a_real_channel_change() {
        // A genuine centroid-channel switch (round(center) changes) must
        // reset the refiner's FIR/phase and hop counter, per SPEC v2 §3.
        // `k` (the raw ownership channel) is passed but no longer drives
        // refiner selection at all -- SPEC v2 §3 requires `c = round(c_f)`,
        // so only `center` crossing a rounding boundary can trigger this.
        let mut track = Track::new(1, 5, &cfg());
        let h = hop_with_x(0, vec![num_complex::Complex32::new(1.0, 0.0); 8]);
        track.decoder_input(5, &h, 0, 30.0, None, 0.0, 0.0, false);
        track.decoder_input(5, &h, 512, 30.0, None, 0.0, 0.0, false);
        assert_eq!(track.refiner_hops_since_reset, 2);
        track.center = 6.0; // centroid crosses the rounding boundary 5 -> 6
        track.decoder_input(5, &h, 1024, 30.0, None, 0.0, 0.0, false);
        assert_eq!(
            track.refiner_hops_since_reset, 1,
            "a real centroid-channel change must reset the hop counter, not just increment it"
        );
        assert_eq!(track.refiner_channel, Some(6));
    }

    #[test]
    fn decoder_input_delays_reported_sample_ts_by_group_delay_hops() {
        // MAN-194: decoder_input now reports the CORRECTLY delayed
        // sample_ts (GROUP_DELAY_HOPS behind the hop it was fed on), not
        // the current hop's own ts (PR #178's since-superseded stopgap) --
        // Refiner::push's output at hop t is evidence about hop t - D.
        let mut track = Track::new(1, 5, &cfg());
        let h = hop_with_x(0, vec![num_complex::Complex32::new(1.0, 0.0); 8]);
        let d = GROUP_DELAY_HOPS as u64;
        let mut reported_ts: Vec<u64> = Vec::new();
        for i in 0..(d + 3) {
            let sample_ts = 1000 + i * 512;
            let out = track.decoder_input(5, &h, sample_ts, 30.0, None, 0.0, 0.0, false);
            reported_ts.extend(out.into_iter().map(|(_, _, _, ts, _, _, _)| ts));
        }
        // Hops 0..D-1 report nothing (no valid delayed observation yet);
        // hop D reports hop 0's ts, hop D+1 reports hop 1's ts, hop D+2
        // reports hop 2's ts.
        let expected: Vec<u64> = (0..3).map(|i| 1000 + i * 512).collect();
        assert_eq!(
            reported_ts, expected,
            "must report delayed timestamps starting from hop 0, once due"
        );
    }

    #[test]
    fn decoder_input_withholds_any_report_until_a_delayed_observation_exists() {
        // MAN-194: hops 0..GROUP_DELAY_HOPS-1 have no valid delayed
        // observation at all (there's nothing D hops in the past yet) --
        // decoder_input must report NOTHING for them, not a same-hop raw
        // substitute (the old stopgap this replaces, which caused a
        // content discontinuity at the warm-up/converged transition).
        let mut track = Track::new(1, 5, &cfg());
        let raw = num_complex::Complex32::new(3.0, 4.0); // |raw| = 5
        let h = hop_with_x(0, vec![raw; 8]);
        for i in 0..GROUP_DELAY_HOPS as u64 {
            let out = track.decoder_input(5, &h, i * 512, 30.0, None, 0.0, 0.0, false);
            assert!(
                out.is_empty(),
                "warm-up hop {i} must report nothing, not a same-hop raw substitute"
            );
        }
    }

    #[test]
    fn decoder_input_reports_raw_magnitude_for_a_not_yet_fully_converged_delayed_hop() {
        // Once a delayed observation becomes due (h >= GROUP_DELAY_HOPS)
        // but its FIR window is still partly zero-padded (h < TAPS), report
        // the RAW magnitude of that delayed hop -- real evidence, correctly
        // time-labeled -- not the FIR's own ramp-in transient (Codex
        // review, PR #178: a ramp-in transient measured ~40% below
        // steady-state amplitude on a constant tone).
        let mut track = Track::new(1, 5, &cfg());
        let raw = num_complex::Complex32::new(3.0, 4.0); // |raw| = 5, power = 25
        let h = hop_with_x(0, vec![raw; 8]);
        let d = GROUP_DELAY_HOPS as u64;
        let full_history_hops = 2 * d + 1;
        for i in 0..full_history_hops {
            let out = track.decoder_input(5, &h, i * 512, 30.0, None, 0.0, 0.0, false);
            if i >= d {
                let expected: SmallVec<[DecoderInputEntry; 1]> =
                    smallvec![(5.0, 25.0, None, (i - d) * 512, 0.0, 0.0, false)];
                assert_eq!(
                    out, expected,
                    "hop {i} (before full convergence at {full_history_hops}) must report the \
                     raw magnitude of its due delayed hop, not a partially-converged FIR output"
                );
            } else {
                assert!(out.is_empty());
            }
        }
    }

    #[test]
    fn decoder_input_does_not_replay_one_observation_as_multiple_delayed_hops() {
        // Regression guard for the exact bug three PR #178 review rounds
        // found: each delayed hop must report ITS OWN raw observation, not
        // a single stale one replayed across several due hops.
        let mut track = Track::new(1, 5, &cfg());
        let loud = num_complex::Complex32::new(3.0, 4.0); // |loud| = 5, power = 25
        let quiet = num_complex::Complex32::new(0.03, 0.04); // |quiet| = 0.05, power = 0.0025
        let h_loud = hop_with_x(0, vec![loud; 8]);
        let h_quiet = hop_with_x(0, vec![quiet; 8]);
        let d = GROUP_DELAY_HOPS as u64;

        track.decoder_input(5, &h_loud, 0, 30.0, None, 0.0, 0.0, false); // hop 0: loud
        for i in 1..d {
            track.decoder_input(5, &h_quiet, i * 512, 30.0, None, 0.0, 0.0, false);
            // hops 1..D-1: quiet
        }
        // Hop D: due observation is hop 0's (loud).
        let out_d = track.decoder_input(5, &h_quiet, d * 512, 30.0, None, 0.0, 0.0, false);
        let expected_d: SmallVec<[DecoderInputEntry; 1]> =
            smallvec![(5.0, 25.0, None, 0, 0.0, 0.0, false)];
        assert_eq!(
            out_d, expected_d,
            "hop D must report hop 0's loud observation"
        );
        // Hop D+1: due observation is hop 1's (quiet), not hop 0's replayed.
        let out_d1 = track.decoder_input(5, &h_quiet, (d + 1) * 512, 30.0, None, 0.0, 0.0, false);
        let expected_d1: SmallVec<[DecoderInputEntry; 1]> =
            smallvec![(0.05, 0.0025, None, 512, 0.0, 0.0, false)];
        assert_eq!(
            out_d1, expected_d1,
            "hop D+1 must report hop 1's OWN quiet observation, not hop 0's loud one replayed"
        );
    }

    #[test]
    fn decoder_input_reports_refined_amp_once_fully_converged() {
        // Full convergence needs TAPS == 2*GROUP_DELAY_HOPS+1 real hops fed
        // to the refiner since reset -- one hop past the raw-magnitude
        // regime the previous tests cover, the due delayed hop's window is
        // fully real and decoder_input must report the FIR's own output.
        let mut track = Track::new(1, 5, &cfg());
        let raw = num_complex::Complex32::new(3.0, 4.0); // |raw| = 5
        let h = hop_with_x(0, vec![raw; 8]);
        let d = GROUP_DELAY_HOPS as u64;
        let full_history_hops = 2 * d + 1;
        for _ in 0..(full_history_hops - 1) {
            track.decoder_input(5, &h, 0, 30.0, None, 0.0, 0.0, false);
        }
        let out = track.decoder_input(5, &h, 0, 30.0, None, 0.0, 0.0, false);
        assert_eq!(out.len(), 1);
        let (amp, _, _, _, _, _, _) = out[0];
        assert!(
            amp.is_finite() && amp > 0.0,
            "post-convergence amplitude must be a real, finite, positive refined value"
        );
    }

    #[test]
    fn decoder_input_reset_drains_the_old_channels_backlog() {
        // MAN-194: a real centroid-channel change must not silently drop
        // the old channel's buffered-but-undelivered backlog -- it must be
        // flushed (raw-quality, since no more real input will ever arrive
        // for it) as part of the SAME call that detects the reset.
        let mut track = Track::new(1, 5, &cfg());
        let h = hop_with_x(0, vec![num_complex::Complex32::new(3.0, 4.0); 8]); // |raw|=5, power=25
                                                                               // Feed 3 hops on channel 5 (n=1..3, all < D=5, all buffered, none
                                                                               // popped yet).
        for i in 0..3u64 {
            let out = track.decoder_input(5, &h, i * 512, 30.0, None, 0.0, 0.0, false);
            assert!(out.is_empty());
        }
        // Reassign to channel 6: the reset must drain exactly those 3
        // buffered hops (raw magnitude, their own original timestamps),
        // even though the new channel's own contribution this hop is
        // itself not yet due.
        track.center = 6.0;
        let out = track.decoder_input(6, &h, 3 * 512, 30.0, None, 0.0, 0.0, false);
        let expected: SmallVec<[DecoderInputEntry; 1]> = smallvec![
            (5.0, 25.0, None, 0, 0.0, 0.0, false),
            (5.0, 25.0, None, 512, 0.0, 0.0, false),
            (5.0, 25.0, None, 1024, 0.0, 0.0, false)
        ];
        assert_eq!(
            out, expected,
            "reset must drain the old channel's backlog in order, before starting the new one"
        );
    }

    #[test]
    fn decoder_input_raw_power_uses_the_owned_channel_k_even_when_it_differs_from_the_centroid() {
        // Codex review, PR #178: TrackDecoder's calibrated NoiseTracker
        // needs the tracked channel's real, full-bandwidth power (SPEC v2
        // §2.1), not a refined value -- confirmed here with k and c set to
        // channels with clearly different powers.
        let mut track = Track::new(1, 5, &cfg()); // center stays 5.0 -> c=5
        let mut samples = vec![num_complex::Complex32::new(1.0, 0.0); 8];
        samples[5] = num_complex::Complex32::new(3.0, 4.0); // channel c=5: power 25
        samples[6] = num_complex::Complex32::new(1.0, 0.0); // channel k=6: power 1
        let h = hop_with_x(0, samples);
        let d = GROUP_DELAY_HOPS as u64;
        let mut last_out: SmallVec<[DecoderInputEntry; 1]> = SmallVec::new();
        for i in 0..=d {
            last_out = track.decoder_input(6, &h, i * 512, 30.0, None, 0.0, 0.0, false);
        }
        let expected: SmallVec<[DecoderInputEntry; 1]> =
            smallvec![(5.0, 1.0, None, 0, 0.0, 0.0, false)];
        assert_eq!(
            last_out, expected,
            "raw_power must come from k=6 (power 1), not c=5 (power 25) or any refined value"
        );
    }

    #[test]
    fn decoder_input_applies_the_odd_channel_sign_correction() {
        // The real channelizer's rotation step bakes the checkerboard sign
        // artifact into `HopOutput::x[k]` itself; a synthetic `HopOutput`
        // for a physically-constant tone must reproduce that same artifact
        // to exercise decoder_input's fix. decoder_input must undo it
        // before the refiner sees the sample.
        let raw = num_complex::Complex32::new(1.0, 0.0);
        let mean_amp = |channel: usize| -> f32 {
            let mut track = Track::new(1, channel, &cfg());
            let mut sum = 0.0f32;
            let mut count = 0u32;
            for m in 0..200u64 {
                let artifacted = raw * odd_channel_sign_correction(m, channel);
                let h = hop_with_x(m, vec![artifacted; 8]);
                let out = track.decoder_input(channel, &h, m * 512, 30.0, None, 0.0, 0.0, false);
                if m > 50 {
                    for (amp, _, _, _, _, _, _) in out {
                        sum += amp;
                        count += 1;
                    }
                }
            }
            sum / count as f32
        };
        let even = mean_amp(4);
        let odd = mean_amp(5);
        assert!(
            (odd - even).abs() < 1e-3,
            "odd-channel track must match even-channel amplitude once \
             odd_channel_sign_correction is applied to decoder_input's \
             refiner feed, got odd={odd} even={even}"
        );
    }

    #[test]
    fn drain_refiner_into_pending_flushes_the_full_backlog() {
        // MAN-194: verifies the primitive TrackManager::finish (Task 4) and
        // the closure-handling paths below rely on -- draining a track's
        // refiner backlog directly into `pending`. Each backlog entry
        // already carries its own `spectral_ref_power`/`current_snr_db`,
        // captured by `decoder_input` at the instant it was observed;
        // there is nothing left for this drain to apply separately.
        let mut track = Track::new(1, 5, &cfg());
        let h = hop_with_x(0, vec![num_complex::Complex32::new(3.0, 4.0); 8]); // |raw|=5, power=25
        let d = GROUP_DELAY_HOPS as u64;
        // Steady state: backlog holds exactly d entries once n > d.
        for i in 0..(d + 3) {
            track.decoder_input(5, &h, i * 512, 30.0, None, 0.0, 0.0, false);
        }
        assert_eq!(track.refiner_backlog.len(), d as usize);
        track.drain_refiner_into_pending();
        assert!(
            track.refiner_backlog.is_empty(),
            "drain must flush the entire backlog"
        );
        assert_eq!(
            track.pending.len(),
            d as usize,
            "drain must deliver every buffered-but-undelivered hop into pending"
        );
    }

    #[test]
    fn promotes_after_confirm_hops_of_sustained_rise() {
        let mut lc = Lifecycle::new(&cfg()); // hop 1 (birth) already counted
        for _ in 0..3 {
            assert_eq!(lc.on_hop(true, false, false), LifecycleEvent::None);
        }
        assert_eq!(lc.on_hop(true, false, false), LifecycleEvent::Promoted); // hop 5
        assert_eq!(lc.state(), LifecycleState::Active);
    }

    #[test]
    fn candidate_closes_unconfirmed_on_any_non_rise_hop() {
        let mut lc = Lifecycle::new(&cfg());
        assert_eq!(lc.on_hop(true, false, false), LifecycleEvent::None);
        assert_eq!(
            lc.on_hop(false, true, false),
            LifecycleEvent::Closed(CloseReason::Unconfirmed)
        );
    }

    #[test]
    fn active_to_hang_to_active_resets_hang_timer() {
        let mut lc = Lifecycle::new(&cfg());
        for _ in 0..3 {
            lc.on_hop(true, false, false);
        }
        assert_eq!(lc.on_hop(true, false, false), LifecycleEvent::Promoted);
        assert_eq!(lc.on_hop(false, true, true), LifecycleEvent::None); // -> HANG
        assert_eq!(lc.state(), LifecycleState::Hang);
        for _ in 0..8 {
            assert_eq!(lc.on_hop(false, true, true), LifecycleEvent::None); // still within hang_hops=10
        }
        assert_eq!(lc.on_hop(true, false, true), LifecycleEvent::None); // recovers -> ACTIVE
        assert_eq!(lc.state(), LifecycleState::Active);
    }

    #[test]
    fn hang_expires_after_hang_hops() {
        let mut lc = Lifecycle::new(&cfg());
        for _ in 0..3 {
            lc.on_hop(true, false, false);
        }
        lc.on_hop(true, false, false); // Promoted
        lc.on_hop(false, true, true); // -> HANG, hang_count=1
        for _ in 0..8 {
            assert_eq!(lc.on_hop(false, true, true), LifecycleEvent::None); // hang_count 2..9
        }
        assert_eq!(
            lc.on_hop(false, true, true),
            LifecycleEvent::Closed(CloseReason::HangExpired)
        ); // hang_count=10 >= hang_hops=10
    }

    // ---- MAN-108 (SPEC §2.4): DORMANT ----

    /// `cfg()` with an 8-hop re-acquisition window.
    fn reacq_cfg() -> DetectorConfig {
        DetectorConfig {
            reacquire_hops: 8,
            ..cfg()
        }
    }

    /// Promoted, then one drop hop: HANG with `hang_count == 1`.
    fn lc_in_hang(cfg: &DetectorConfig, reacquirable: bool) -> Lifecycle {
        let mut lc = Lifecycle::new(cfg);
        for _ in 0..4 {
            lc.on_hop(true, false, false); // the 4th promotes
        }
        if reacquirable {
            lc.set_reacquirable();
        }
        lc.on_hop(false, true, true); // -> HANG, hang_count=1
        assert_eq!(lc.state(), LifecycleState::Hang);
        lc
    }

    /// HANG run out on a reacquirable track: DORMANT.
    fn lc_dormant(cfg: &DetectorConfig) -> Lifecycle {
        let mut lc = lc_in_hang(cfg, true);
        for _ in 0..(cfg.hang_hops - 2) {
            assert_eq!(lc.on_hop(false, true, true), LifecycleEvent::None);
        }
        assert_eq!(lc.on_hop(false, true, true), LifecycleEvent::Dormant);
        lc
    }

    #[test]
    fn reacquirable_track_goes_dormant_instead_of_closing() {
        let lc = lc_dormant(&reacq_cfg());
        assert_eq!(lc.state(), LifecycleState::Dormant);
    }

    #[test]
    fn dormant_track_reacquires_after_confirm_hops_of_rise() {
        // A 20-hop window: the 4 + 1 + 4 non-waking hops below would
        // otherwise run out `reacq_cfg()`'s 8.
        let cfg = DetectorConfig {
            reacquire_hops: 20,
            ..cfg()
        };
        let mut lc = lc_dormant(&cfg);
        for _ in 0..4 {
            assert_eq!(lc.on_hop(true, false, false), LifecycleEvent::None);
        }
        // A gap resets the wake count.
        assert_eq!(lc.on_hop(false, true, false), LifecycleEvent::None);
        for _ in 0..4 {
            assert_eq!(lc.on_hop(true, false, false), LifecycleEvent::None);
        }
        assert_eq!(lc.state(), LifecycleState::Dormant);
        assert_eq!(lc.on_hop(true, false, false), LifecycleEvent::Reacquired);
        assert_eq!(lc.state(), LifecycleState::Active);
    }

    #[test]
    fn dormant_track_closes_hang_expired_after_reacquire_hops() {
        let mut lc = lc_dormant(&reacq_cfg());
        for _ in 0..7 {
            assert_eq!(lc.on_hop(false, true, false), LifecycleEvent::None);
        }
        assert_eq!(
            lc.on_hop(false, true, false),
            LifecycleEvent::Closed(CloseReason::HangExpired)
        ); // dormant_count=8 >= reacquire_hops=8
    }

    #[test]
    fn dormant_does_not_advance_the_gc_timer() {
        // A 30-hop window, longer than `gc_hops` (20): a GC timer running
        // while DORMANT would close it `Silent` first.
        let cfg = DetectorConfig {
            reacquire_hops: 30,
            ..cfg()
        };
        let mut lc = lc_dormant(&cfg);
        for _ in 0..29 {
            assert_eq!(lc.on_hop(false, true, false), LifecycleEvent::None);
        }
        assert_eq!(
            lc.on_hop(false, true, false),
            LifecycleEvent::Closed(CloseReason::HangExpired)
        );
    }

    #[test]
    fn unreacquirable_track_still_closes_at_hang_hops() {
        let mut lc = lc_in_hang(&reacq_cfg(), false);
        for _ in 0..8 {
            assert_eq!(lc.on_hop(false, true, true), LifecycleEvent::None);
        }
        assert_eq!(
            lc.on_hop(false, true, true),
            LifecycleEvent::Closed(CloseReason::HangExpired)
        );
    }

    #[test]
    fn reacquire_hops_zero_closes_at_hang_hops_even_when_reacquirable() {
        let cfg = DetectorConfig {
            reacquire_hops: 0,
            ..cfg()
        };
        let mut lc = lc_in_hang(&cfg, true);
        for _ in 0..8 {
            assert_eq!(lc.on_hop(false, true, true), LifecycleEvent::None);
        }
        assert_eq!(
            lc.on_hop(false, true, true),
            LifecycleEvent::Closed(CloseReason::HangExpired)
        );
    }

    #[test]
    fn garbage_collected_after_gc_hops_silent() {
        let mut lc = Lifecycle::new(&cfg());
        for _ in 0..3 {
            lc.on_hop(true, false, false);
        }
        lc.on_hop(true, false, false); // Promoted, ACTIVE
        for _ in 0..19 {
            assert_eq!(lc.on_hop(true, false, false), LifecycleEvent::None); // no char emitted, silent_count 1..19
        }
        assert_eq!(
            lc.on_hop(true, false, false),
            LifecycleEvent::Closed(CloseReason::Silent)
        ); // silent_count=20 >= gc_hops=20
    }

    #[test]
    fn char_emission_resets_silent_counter() {
        let mut lc = Lifecycle::new(&cfg());
        for _ in 0..3 {
            lc.on_hop(true, false, false);
        }
        lc.on_hop(true, false, false); // Promoted
        for _ in 0..19 {
            lc.on_hop(true, false, false);
        }
        assert_eq!(lc.on_hop(true, false, true), LifecycleEvent::None); // char emitted at what would be the GC boundary -- resets
        for _ in 0..19 {
            assert_eq!(lc.on_hop(true, false, false), LifecycleEvent::None);
        }
    }

    use manta_decode::decoder::DecodeConfig;
    use manta_dsp::channelizer::HopOutput;

    fn hop(m: u64, power: Vec<f32>) -> HopOutput {
        HopOutput {
            m,
            x: vec![],
            power,
        }
    }

    /// Like `hop`, but also populates the complex spectrum `x` -- needed
    /// for MAN-168's `decoder_input` tests, which read `hop.x[k]` (every
    /// other existing test only reads `hop.power`).
    fn hop_with_x(m: u64, x: Vec<num_complex::Complex32>) -> HopOutput {
        let power = x.iter().map(|c| c.norm_sqr()).collect();
        HopOutput { m, x, power }
    }

    #[test]
    fn circular_distance_wraps_phase_centres_at_the_fft_boundary() {
        for (a, b) in [(0.1, 63.9), (-0.1, 64.1), (128.1, -0.1)] {
            assert!((channel_distance(a, b, 64) - 0.2).abs() < 1e-10);
        }
    }
    #[test]
    fn exclusive_selection_never_reads_a_channel_nearer_another_track() {
        let mut a = Track::new(1, 107, &DetectorConfig::default());
        let mut b = Track::new(2, 109, &DetectorConfig::default());
        b.center = 108.6;
        a.center = 107.0;
        let centers = CenterIndex::new([(1, 107.0), (2, 108.6)], 1024);
        let mut power = vec![0.0; 1024];
        power[107] = 1.0;
        power[108] = 10.0;
        assert_eq!(
            a.select_exclusive(&centers, &power, &vec![0; 1024], 0, 1024),
            107
        );
        assert_eq!(
            b.select_exclusive(&centers, &power, &vec![0; 1024], 0, 1024),
            108
        );
    }

    #[test]
    fn untracked_neighbor_cannot_train_a_straddling_tracks_decoder() {
        let mut tm = TrackManager::new(
            1024,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.spawn(108);
        tm.tracks.get_mut(&1).unwrap().center = 107.52;
        let spectrum = |m| {
            let mut x = vec![num_complex::Complex32::new(0.0, 0.0); 1024];
            for (k, pos, amp) in [(107, 107.5, 1.0), (108, 107.5, 0.9), (109, 108.833, 3.0)] {
                x[k] = num_complex::Complex32::from_polar(
                    amp,
                    (std::f64::consts::FRAC_PI_2 * (pos - k as f64) * m as f64) as f32,
                ) * odd_channel_sign_correction(m, k);
            }
            hop_with_x(m, x)
        };
        tm.prev_hop = Some(spectrum(0));
        tm.step_hop(&spectrum(1), 1);
        let observed_db = tm.tracks[&1].envelope.back().unwrap().1;
        assert!(
            observed_db.abs() < 1e-4,
            "must read the 0 dB own carrier, not the stronger untracked neighbor: {observed_db}"
        );
    }

    #[test]
    fn phase_centroid_rejects_an_outlier_more_than_0_6_channel_away() {
        let mut t = Track::new(1, 107, &DetectorConfig::default());
        t.update_centroid_phase(Complex64::from_polar(
            1.0,
            std::f64::consts::FRAC_PI_2 * 108.6,
        ));
        assert_eq!(t.center, 107.0);
        assert_eq!(t.phase_z, Complex64::new(0.0, 0.0));
    }

    #[test]
    fn phase_centroid_ignores_a_neighbour_one_channel_away() {
        let mut t = Track::new(1, 107, &DetectorConfig::default());
        let centers = CenterIndex::new([(1, 107.0), (2, 108.07)], 1024);
        let spectrum = |m| {
            let mut x = vec![num_complex::Complex32::new(0.0, 0.0); 1024];
            for (k, pos, amp) in [(107, 107.0, 1.0), (108, 108.07, 3.0)] {
                x[k] = num_complex::Complex32::from_polar(
                    amp,
                    (std::f64::consts::FRAC_PI_2 * (pos - k as f64) * m as f64) as f32,
                ) * odd_channel_sign_correction(m, k);
            }
            hop_with_x(m, x)
        };
        let mut prev = spectrum(0);
        for m in 1..2001 {
            let h = spectrum(m);
            let k = t.select_exclusive(&centers, &h.power, &[0; 1024], m, 1024);
            assert_eq!(k, 107, "the stronger neighbor must not be selected");
            t.observe_phase(phase_lag_product(&prev, &h, k).unwrap(), 20.0);
            prev = h;
        }
        assert!((t.center - 107.0).abs() < 0.05);
    }

    #[test]
    fn envelope_correlation_needs_shared_variable_history() {
        let a: VecDeque<_> = (0..750).map(|i| (i, (i % 7) as f32)).collect();
        let b: VecDeque<_> = (0..750).map(|i| (i, (i % 11) as f32)).collect();
        assert!((envelope_correlation(&a, &a).unwrap() - 1.0).abs() < 1e-6);
        assert!(envelope_correlation(&a, &b).unwrap().abs() < 0.05);
        assert!(envelope_correlation(&a, &a.iter().take(149).copied().collect()).is_none());
        let shifted = a.iter().map(|&(i, x)| (i + 1000, x)).collect();
        assert!(envelope_correlation(&a, &shifted).is_none());
    }

    /// MAN-524: `count` steady +22 dB tones spaced `2048 / count` channels
    /// apart on a 192 kS/s grid, driven until every one is an ACTIVE track.
    /// Digital windows are off so no tone falls in an FT8/FT4 veto.
    fn linear_work_scene(count: usize) -> (TrackManager, Vec<f32>, u64) {
        let n = 2048;
        let cfg = DetectorConfig {
            digital_window_filter: false,
            ..DetectorConfig::default()
        };
        let mut tm = TrackManager::new(n, 192_000.0, 14_000_000.0, cfg, DecodeConfig::default());
        feed_warmup(&mut tm, n);
        let tones: Vec<(usize, f32)> = (0..count).map(|i| (3 + (n / count) * i, 22.0)).collect();
        let power = strong_on_all(n, &tones);
        let start = 250u64 * 15;
        for m in start..start + 60 {
            tm.step_hop(&hop(m, power.clone()), m);
        }
        assert_eq!(tm.tracks.len(), count);
        assert!(tm
            .tracks
            .values()
            .all(|t| t.lifecycle.state() == LifecycleState::Active));
        (tm, power, start + 60)
    }

    /// MAN-524: reads per pass (ownership, spawn, merge) during `f`.
    fn near_reads(f: impl FnOnce()) -> [u64; 3] {
        NEAR_READS.with(|r| r.iter().for_each(|c| c.set(0)));
        f();
        NEAR_READS.with(|r| [r[0].get(), r[1].get(), r[2].get()])
    }

    /// MAN-524: (integer-centre hop, straddled hop) reads at `count` tracks.
    fn hop_reads(count: usize) -> ([u64; 3], [u64; 3]) {
        let (mut tm, power, m) = linear_work_scene(count);
        let plain = near_reads(|| {
            tm.step_hop(&hop(m, power.clone()), m);
        });
        for t in tm.tracks.values_mut() {
            t.center = t.center.round() + 0.45;
        }
        let straddled = near_reads(|| {
            tm.step_hop(&hop(m + 1, power.clone()), m + 1);
        });
        (plain, straddled)
    }

    fn assert_linear(what: &str, small: u64, large: u64, per_track: u64, floor: u64) {
        assert!(
            large <= per_track * 300 && large * 2 <= small * 5 && large >= floor,
            "{what}: {small} reads at 150 tracks, {large} at 300 (budget {per_track}/track, floor {floor})"
        );
    }

    #[test]
    fn ownership_reads_per_hop_are_linear_in_tracks() {
        let (p150, s150) = hop_reads(150);
        let (p300, s300) = hop_reads(300);
        eprintln!(
            "MAN-524 ownership reads: plain {p150:?} -> {p300:?}, straddled {s150:?} -> {s300:?}"
        );
        assert_linear("ownership (integer centres)", p150[0], p300[0], 16, 300);
        assert_linear("ownership (straddled)", s150[0], s300[0], 16, 300);
        assert_eq!(
            (p300[0], s300[0]),
            (300, 300),
            "one geometry walk per isolated track"
        );
    }

    #[test]
    fn spawn_admission_reads_per_hop_are_linear_in_tracks() {
        let reads = |count: usize| {
            let (mut tm, power, m) = linear_work_scene(count);
            let in_hop = near_reads(|| {
                tm.step_hop(&hop(m, power.clone()), m);
            });
            let near = tm.center_index();
            let ks: Vec<usize> = (0..count).map(|i| 3 + (2048 / count) * i).collect();
            let direct = near_reads(|| {
                for &k in &ks {
                    tm.spawn_admits(k, Some(k as f64), &near);
                }
            });
            (in_hop[1], direct[1])
        };
        let (h150, d150) = reads(150);
        let (h300, d300) = reads(300);
        eprintln!("MAN-524 spawn reads: in hop {h150} -> {h300}, direct {d150} -> {d300}");
        assert_linear("spawn (in hop)", h150, h300, 8, 150);
        assert_linear("spawn (direct spawn_admits)", d150, d300, 8, 150);
    }

    #[test]
    fn merge_reads_per_hop_are_linear_in_tracks() {
        let (p150, _) = hop_reads(150);
        let (p300, _) = hop_reads(300);
        eprintln!("MAN-524 merge reads: {} -> {}", p150[2], p300[2]);
        assert_linear("merge", p150[2], p300[2], 4, 0);
        assert_eq!(
            (p150[2], p300[2]),
            (0, 0),
            "separated tracks have no potential pairs"
        );
    }

    /// MAN-752 AC3: compare live selection and the actual replay buffer
    /// against the per-query chain, using frozen peer centres in both.
    #[test]
    fn channel_choices_match_the_old_chain() {
        use num_complex::Complex32;

        type Scene = (usize, f64, f64, &'static [(u32, f64)]);
        let scenes: &[Scene] = &[
            (64, 10.49, 10.49, &[(3, 12.98)]),
            (64, 10.49, 10.49, &[(3, 12.995)]),
            (64, 0.40, 0.40, &[(3, 2.399_999)]),
            (64, 0.40, 0.40, &[(3, 2.4)]),
            (64, 63.51, 63.51, &[(3, 0.49), (1, 62.53)]),
            (64, 0.5, 0.5, &[(1, 63.5), (3, 1.5)]),
            (64, 10.5, 10.5, &[(1, 10.5), (3, 10.5)]),
            (64, 10.49, 10.60, &[(1, 11.50), (3, 9.00)]),
            (64, 10.0, 9.60, &[(1, 7.62), (3, 12.1)]),
            (64, 10.3, 10.3, &[(3, f64::NAN), (1, 9.25)]),
            (64, 10.45, 10.45, &[(3, 330.75), (1, 9.25)]),
            (4, 3.50, 3.50, &[(1, 0.50), (3, 2.50)]),
            (2, -0.50, -0.50, &[(3, 1.00)]),
            (64, 30.0, 30.0, &[]),
        ];
        let mut rejected_phase = false;
        for &(n, frozen, live, peers) in scenes {
            let mut entries = peers.to_vec();
            entries.push((2, frozen));
            entries.sort_by_key(|&(id, _)| id);
            let centers = CenterIndex::new(entries, n);
            let mut track = Track::new(2, 0, &cfg());
            track.center = live;
            let tm = TrackManager::new(n, 48_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
            let spectrum = |m| {
                let x = (0..n)
                    .map(|k| {
                        Complex32::from_polar(100.0 + k as f32, m as f32 * 1.30)
                            * odd_channel_sign_correction(m, k)
                    })
                    .collect();
                hop_with_x(m, x)
            };
            let prev = spectrum(0);
            let current = spectrum(1);
            let db: Vec<_> = current.power.iter().map(|&p| power_db(p)).collect();
            let mut history = HopHistory::new(4);
            for m in 0..4 {
                let power: Vec<_> = (0..n).map(|k| (1 + (k + m as usize) % n) as f32).collect();
                history.record(m, m, &power, false);
            }

            for cooldown in [
                vec![0; n],
                (0..n).map(|k| (k % 2) as u64 + 1).collect(),
                vec![3; n],
            ] {
                for now in 0..=3 {
                    let geometry = track.channel_geometry(&centers, n);
                    // Compare geometry itself so tests catch stale predicates
                    // even on inputs whose final channel happens to coincide.
                    assert_eq!(
                        geometry.exclusive,
                        track
                            .owned(n)
                            .map(|k| track.channel_exclusive(k, &centers, n))
                    );
                    assert_eq!(geometry.neighbor, track.has_decoder_neighbor(&centers, n));
                    for hop in [&current, &hop(1, vec![current.power[0]; n])] {
                        let sel = HopSelection {
                            centers: &centers,
                            hop,
                            prev_hop: Some(&prev),
                            power_db: &db,
                            floor: &tm.floor,
                            cooldown: &cooldown,
                            now,
                            n,
                        };
                        rejected_phase |= track
                            .owned(n)
                            .into_iter()
                            .any(|k| !sel.phase_matches(&track, k));
                        assert_eq!(
                            TrackManager::select_channels(&track, &sel, &geometry),
                            TrackManager::select_channels_old(&track, &sel),
                            "live centre {live}, peers {peers:?}, now {now}",
                        );
                    }
                    let expected: Vec<_> = history
                        .before(4, 4)
                        .0
                        .map(|h| {
                            let k =
                                track.lead_in_channel_old(&h.power, &centers, &cooldown, now, n);
                            (h.power[k], h.sample_ts)
                        })
                        .collect();
                    track.build_lead_in(
                        &history,
                        &centers,
                        &vec![None; n],
                        &cooldown,
                        now,
                        4,
                        4,
                        n,
                    );
                    assert_eq!(
                        track
                            .lead_in
                            .iter()
                            .map(|&(_, power, ts)| (power, ts))
                            .collect::<Vec<_>>(),
                        expected,
                        "replay centre {live}, peers {peers:?}, now {now}",
                    );
                }
            }
        }
        assert!(rejected_phase, "fixture must exercise phase rejection");
    }

    /// MAN-752: the old `recompute_ownership`: clear the table, then write
    /// every track's owned channels in ascending id, the last write winning.
    fn old_owner_table(tm: &TrackManager) -> Vec<Option<u32>> {
        let n = tm.n_channels();
        let mut owner = vec![None; n];
        for (&id, t) in &tm.tracks {
            for ch in t.owned(n) {
                owner[ch] = Some(id);
            }
        }
        owner
    }

    /// MAN-752 AC1: the repaired table equals the old one at every read:
    /// after each integer birth (the old overlay, old-only slots of a
    /// replaced live id kept), after each phased birth (the old full
    /// rebuild, restoring earlier overlays too), and after every rebuild
    /// point, through centre moves across the FFT seam, closes of winning
    /// and non-winning claimants, id wraps onto live and unused ids, and
    /// clears.
    #[test]
    fn incremental_owners_match_the_old_spawn_pass() {
        const N: usize = 64;
        let mut tm = TrackManager::new(
            N,
            48_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.recompute_ownership();
        assert_eq!(tm.owner_of, old_owner_table(&tm), "empty manager");
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let (mut overlays, mut phased, mut wraps) = (0, 0, 0);
        for round in 0..20_000 {
            let r = next();
            let live: Vec<u32> = tm.tracks.keys().copied().collect();
            let pick = |r: u64| live[(r >> 8) as usize % live.len()];
            match r % 10 {
                0 | 1 => {
                    let mut expected = tm.owner_of.clone();
                    if r % 7 == 0 && !live.is_empty() {
                        // A MAN-13 wrap onto a live id; `spawn` replaces it.
                        tm.next_id = pick(r);
                        wraps += 1;
                    } else if r % 11 == 0 {
                        tm.next_id = 1 + (r >> 20) as u32 % 4;
                    }
                    let id = tm.spawn((next() % N as u64) as usize);
                    for ch in tm.tracks[&id].owned(N) {
                        expected[ch] = Some(id);
                    }
                    overlays += 1;
                    assert_eq!(tm.owner_of, expected, "round {round}: integer birth");
                }
                2 => {
                    let k = (next() % N as u64) as usize;
                    let phase = k as f64 + ((next() % 1000) as f64 / 1000.0 - 0.5) * 1.4;
                    let mut near = tm.center_index();
                    let isolated = tm.birth_isolated(k, &near);
                    let mut expected = tm.owner_of.clone();
                    let id = tm.spawn_positioned(k, Some(phase), &mut near);
                    if isolated {
                        for ch in tm.tracks[&id].owned(N) {
                            expected[ch] = Some(id);
                        }
                    } else {
                        // The old path rebuilt the whole table here, even
                        // when the phase centre kept the home bin.
                        expected = old_owner_table(&tm);
                        phased += 1;
                    }
                    assert_eq!(tm.owner_of, expected, "round {round}: phased birth");
                }
                3..=5 if !live.is_empty() => {
                    let id = pick(r);
                    let c = tm.tracks[&id].center;
                    let moved = match next() % 6 {
                        0 => c + 0.003,
                        1 => c.round() + 0.5,
                        2 => -0.4 - (next() % 100) as f64 / 1000.0,
                        3 => N as f64 - 0.5 + (next() % 100) as f64 / 100.0,
                        4 => (next() % (3 * N as u64)) as f64 / 3.0 - N as f64 / 2.0,
                        _ => -1e-17,
                    };
                    tm.tracks.get_mut(&id).unwrap().center = moved;
                }
                6 if !live.is_empty() => {
                    tm.tracks.remove(&pick(r));
                }
                7 if r % 50 == 7 => tm.tracks.clear(),
                _ => {}
            }
            if r % 3 != 0 {
                tm.recompute_ownership();
                assert_eq!(tm.owner_of, old_owner_table(&tm), "round {round}: rebuild");
            }
        }
        assert!(
            overlays > 1000 && phased > 100 && wraps > 50,
            "{overlays} {phased} {wraps}"
        );
    }

    /// MAN-752: a busy scene through the real hop: tones that start, move a
    /// bin, cross the FFT seam, converge to merge, and stop. `check` runs
    /// after every hop.
    fn churn_scene(mut check: impl FnMut(&TrackManager, u64)) -> TrackManager {
        let n = 512;
        let cfg = DetectorConfig {
            digital_window_filter: false,
            ..DetectorConfig::default()
        };
        let mut tm = TrackManager::new(n, 48_000.0, 14_000_000.0, cfg, DecodeConfig::default());
        feed_warmup(&mut tm, n);
        let start = 250u64 * 15;
        for step in 0..900u64 {
            let mut tones: Vec<(usize, f32)> = Vec::new();
            for (i, base) in [40usize, 41, 120, 300, 511, 0, 200].into_iter().enumerate() {
                let on = !(step / (60 + 17 * i as u64) + i as u64).is_multiple_of(3);
                if on {
                    let shift = if (step / 90) % 2 == 1 && i % 2 == 0 {
                        1
                    } else {
                        0
                    };
                    tones.push(((base + shift) % n, 22.0 + i as f32));
                }
            }
            // A pair converging inside one channel, for merges.
            if (step / 150) % 2 == 0 {
                tones.push((260, 20.0));
                tones.push((261, 19.0));
            }
            let m = start + step;
            tm.step_hop(&hop(m, strong_on_all(n, &tones)), m);
            check(&tm, m);
        }
        tm
    }

    /// MAN-752 AC1 through the real hop: the table at the end of every hop
    /// is the old full rebuild.
    #[test]
    fn hop_owner_table_matches_the_old_rebuild() {
        let mut births = 0;
        let tm = churn_scene(|tm, m| {
            assert_eq!(tm.owner_of, old_owner_table(tm), "hop {m}");
            births = births.max(tm.total_spawns);
        });
        assert!(births > 5, "the scene should churn tracks: {births} births");
        assert!(tm.owner_repairs > 0);
    }

    /// MAN-752 AC2: each pass of a churning hop reads the centres a fresh
    /// index would hold: `take_center_index` and the merge pass check that
    /// on every test hop, so this scene (closes, centroid moves, births,
    /// merges) exercises it. The drive still reads the pre-drive snapshot.
    #[test]
    fn hop_uses_the_same_centres_at_each_pass() {
        let mut changed_hops = 0u64;
        let mut last: Vec<(u32, u64)> = Vec::new();
        churn_scene(|tm, _| {
            let now: Vec<(u32, u64)> = tm
                .tracks
                .iter()
                .map(|(&id, t)| (id, t.center.to_bits()))
                .collect();
            if now != last {
                changed_hops += 1;
            }
            last = now;
        });
        assert!(changed_hops > 20, "{changed_hops} hops changed a centre");
        // A later track still sees an earlier track's pre-drive centre:
        // the drive reads one snapshot taken before any track moves.
        let mut tm = TrackManager::new(
            1024,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        let a = tm.spawn(100);
        let b = tm.spawn(103);
        tm.recompute_ownership();
        let centers = tm.take_center_index();
        tm.tracks.get_mut(&a).unwrap().center = 102.9;
        assert!(centers.any_near(103.0, 3.5, |id, c| id == a && c == 100.0));
        assert!(!centers.any_near(103.0, 3.5, |id, c| id == a && c == 102.9));
        assert!(centers.any_near(103.0, 0.0, |id, _| id == b));
    }

    /// MAN-752 AC7: a steady hop (no birth, close or bin change) repairs no
    /// owner channel and runs no centre sort; a real membership change
    /// repairs only the channels it touched.
    #[test]
    fn steady_hops_skip_bookkeeping_rebuilds() {
        let (mut tm, power, m) = linear_work_scene(150);
        let repairs = tm.owner_repairs;
        let sorts = neighbours::sorts();
        let merge_builds = tm.merge_pairs.builds;
        let merge_repairs = tm.merge_pairs.member_repairs;
        assert!(merge_builds > 0);
        assert!(merge_repairs >= 150);
        for i in 0..20 {
            tm.step_hop(&hop(m + i, power.clone()), m + i);
        }
        assert_eq!(tm.tracks.len(), 150);
        assert_eq!(tm.owner_repairs, repairs, "steady hops repaired owners");
        assert_eq!(neighbours::sorts(), sorts, "steady hops sorted centres");
        assert_eq!(tm.owner_of, old_owner_table(&tm));
        // Same-bin drift moves raw centres without reordering them.
        for t in tm.tracks.values_mut() {
            t.center += 0.01;
        }
        tm.step_hop(&hop(m + 20, power.clone()), m + 20);
        assert_eq!(tm.owner_repairs, repairs, "same-bin drift repaired owners");
        assert_eq!(neighbours::sorts(), sorts, "same-bin drift sorted centres");
        assert_eq!(tm.merge_pairs.builds, merge_builds);
        assert_eq!(tm.merge_pairs.member_repairs, merge_repairs);
        // One close repairs that track's three channels and nothing else.
        let gone = *tm.tracks.keys().nth(70).unwrap();
        tm.tracks.remove(&gone);
        tm.recompute_ownership();
        assert_eq!(tm.owner_repairs, repairs + 3);
        assert_eq!(tm.owner_of, old_owner_table(&tm));
        let near = tm.take_center_index();
        tm.merge_converged_with(near);
        assert_eq!(tm.merge_pairs.builds, merge_builds);
        assert_eq!(tm.merge_pairs.member_repairs, merge_repairs + 1);
    }

    /// MAN-752 AC6: the screened spawn scan births the same tracks, in the
    /// same order, at the same centres, as the old unscreened one. Two
    /// managers take identical complex hops (fractional carriers, so phase
    /// positions and split admission run; adjacent rises, so the k+1 slot
    /// arbitrates; skirts that rise without being a local maximum).
    #[test]
    fn spawn_arbitration_matches_the_old_scan() {
        use num_complex::Complex32;
        let n = 256;
        // A short hang closes tracks between key-ups, so channels re-spawn.
        let cfg = DetectorConfig {
            digital_window_filter: false,
            hang_hops: 30,
            ..DetectorConfig::default()
        };
        let make = |unscreened: bool| {
            let mut tm = TrackManager::new(n, 48_000.0, 14_000_000.0, cfg, DecodeConfig::default());
            tm.spawn_scan_unscreened = unscreened;
            tm
        };
        let (mut new, mut old) = (make(false), make(true));
        let mut state = 0x0123_4567_89AB_CDEFu64;
        let mut noise = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f32 / (1u64 << 53) as f32
        };
        let mut checked_births = 0;
        for m in 0..(250u64 * 15 + 2400) {
            let warm = m >= 250 * 15;
            let step = m.saturating_sub(250 * 15);
            let mut x: Vec<Complex32> = (0..n)
                .map(|_| Complex32::from_polar(3e-5, noise() * std::f32::consts::TAU))
                .collect();
            if warm {
                // (channel, fractional offset, amplitude, on-period)
                for (i, &(k, frac, amp, period)) in [
                    (30usize, 0.0f32, 0.05f32, 70u64),
                    (31, 0.3, 0.04, 90),
                    (80, 0.45, 0.06, 110),
                    (81, -0.2, 0.07, 110),
                    (150, 0.1, 0.05, 130),
                    (152, -0.4, 0.03, 60),
                    (255, 0.2, 0.05, 80),
                ]
                .iter()
                .enumerate()
                {
                    if (step / period + i as u64).is_multiple_of(3) {
                        continue;
                    }
                    let phase = std::f32::consts::TAU * frac * step as f32 / 4.0;
                    x[k] += Complex32::from_polar(amp, phase);
                    // A skirt that rises with the tone without peaking.
                    x[(k + 2) % n] += Complex32::from_polar(amp * 0.3, phase);
                }
                // Fading triplets that key on together: the middle channel
                // rises without being a local maximum, and its raw power
                // sometimes beats the left one's, so the k+1 slot pairs and
                // can win.
                for (j, base) in [190usize, 210, 230].into_iter().enumerate() {
                    if step % (160 + 20 * j as u64) >= 40 {
                        continue;
                    }
                    for (d, amp) in [(0usize, 0.05f32), (1, 0.035), (2, 0.06)] {
                        let fade = 0.4 + 1.2 * noise();
                        x[base + d] += Complex32::from_polar(amp * fade, noise() * 0.1);
                    }
                }
            }
            let h = hop_with_x(m, x);
            new.step_hop(&h, m);
            old.step_hop(&h, m);
            let tracks = |tm: &TrackManager| -> Vec<(u32, u64, LifecycleState)> {
                tm.tracks
                    .iter()
                    .map(|(&id, t)| (id, t.center.to_bits(), t.lifecycle.state()))
                    .collect()
            };
            assert_eq!(tracks(&new), tracks(&old), "hop {m}");
            assert_eq!(new.owner_of, old.owner_of, "hop {m}");
            assert_eq!(new.total_spawns, old.total_spawns, "hop {m}");
            assert_eq!(new.spawns_by_channel, old.spawns_by_channel, "hop {m}");
            checked_births = new.total_spawns;
        }
        assert!(checked_births > 5, "{checked_births} births");
    }

    /// MAN-752 AC5: per-channel on-demand edge peaks give every hold
    /// decision the whole-band pass gave: zero to three previous buffers,
    /// edges exactly at the threshold, repeated reads and several decoder
    /// channels in one hop, wrapped neighbours, tiny spans, and a stamp
    /// wrap. Then a keyed scene through `step_hop` with the mask on checks
    /// every production read against the whole-band pass taken before the
    /// lookback rotates.
    #[test]
    fn on_demand_neighbour_edges_match_the_full_band_pass() {
        let mut state = 0xDEAD_BEEF_CAFE_F00Du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut cache = EdgePeakCache::default();
        let mut held = 0;
        for round in 0..3000 {
            let n = [1usize, 2, 3, 5, 9, 64][(next() % 6) as usize];
            // Multiples of 5 dB, so differences land exactly on the 10 dB
            // edge and 15 dB margin thresholds.
            let level = |r: u64| -90.0 + 5.0 * (r % 16) as f64;
            let now: Vec<f64> = (0..n).map(|_| level(next())).collect();
            let depth = next() % 4;
            let past: VecDeque<Vec<f64>> = (0..depth)
                .map(|_| (0..n).map(|_| level(next())).collect())
                .collect();
            let mut full = Vec::new();
            neighbour_edge_peaks(&now, &past, &mut full);
            if round % 500 == 0 {
                cache.hop = u32::MAX;
                cache.stamp.iter_mut().for_each(|s| *s = 0);
            }
            cache.begin_hop(n);
            for _ in 0..(1 + next() % (2 * n as u64)) {
                let k = (next() % (n as u64 + 1)) as usize;
                let want = neighbour_edge_near(&full, k);
                held += usize::from(want);
                assert_eq!(cache.near(&now, &past, k), want, "round {round} k {k}");
            }
            for (j, &(edge, recent)) in full.iter().enumerate() {
                let (a, b) = cache.get(&now, &past, j);
                assert_eq!(
                    (a.to_bits(), b.to_bits()),
                    (edge.to_bits(), recent.to_bits())
                );
            }
        }
        assert!(held > 100, "{held} holds");

        let n = 128;
        let cfg = DetectorConfig {
            neighbour_mask: true,
            digital_window_filter: false,
            ..DetectorConfig::default()
        };
        let mut tm = TrackManager::new(n, 48_000.0, 14_000_000.0, cfg, DecodeConfig::default());
        feed_warmup(&mut tm, n);
        let start = 250u64 * 15;
        for step in 0..1500u64 {
            let mut tones = vec![(40usize, 22.0f32), (70, 24.0), (127, 22.0)];
            // Keyed neighbours one and two channels away.
            if (step / 7) % 2 == 0 {
                tones.push((41, 40.0));
                tones.push((72, 42.0));
                tones.push((1, 40.0));
            }
            let m = start + step;
            tm.step_hop(&hop(m, strong_on_all(n, &tones)), m);
        }
        assert!(
            tm.edge_reads_checked > 500,
            "{} reads",
            tm.edge_reads_checked
        );
    }

    /// MAN-752 AC4: merge candidates read from the reused indexes (the
    /// spawn pass's, grown by `spawn_positioned`, and one refreshed after
    /// centres move) are the old all-pairs scan's pairs, ascending, through
    /// motion across 1.0 within a bin, exact ties, seam pairs, id wraps and
    /// three-way clusters.
    #[test]
    fn incremental_merge_candidates_match_the_old_scan() {
        const N: usize = 64;
        let old_scan = |tm: &TrackManager| -> Vec<(u32, u32)> {
            let centers: Vec<(u32, f64)> =
                tm.tracks.iter().map(|(&id, t)| (id, t.center)).collect();
            let mut pairs = Vec::new();
            for (i, &(a, ca)) in centers.iter().enumerate() {
                for &(b, cb) in &centers[i + 1..] {
                    if channel_distance(ca, cb, N) < 1.0 {
                        pairs.push((a.min(b), a.max(b)));
                    }
                }
            }
            pairs.sort_unstable();
            pairs
        };
        let mut state = 0x5151_7A7A_0F0F_3C3Cu64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut tm = TrackManager::new(
            N,
            48_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        let mut pairs_seen = 0;
        for round in 0..2000 {
            if round % 40 == 0 {
                tm.tracks.clear();
            }
            if next() % 9 == 0 {
                tm.next_id = 1 + (next() % 6) as u32;
            }
            let mut near = tm.take_center_index();
            for _ in 0..(next() % 4) {
                let k = (next() % N as u64) as usize;
                let phase = k as f64 + ((next() % 9) as f64 - 4.0) / 8.0;
                tm.spawn_positioned(k, Some(phase), &mut near);
            }
            let found = tm.merge_candidates(&near);
            assert_eq!(found, old_scan(&tm), "round {round}: spawn index");
            pairs_seen += found.len();
            tm.center_scratch = near;
            // Move some centres: across 1.0 inside a bin, onto exact ties,
            // across the seam.
            let ids: Vec<u32> = tm.tracks.keys().copied().collect();
            for id in ids {
                let c = tm.tracks[&id].center;
                tm.tracks.get_mut(&id).unwrap().center = match next() % 6 {
                    0 => c + 0.02,
                    1 => c - 0.02,
                    2 => c.floor() + 0.999,
                    3 => (c + N as f64 - 0.3).rem_euclid(N as f64) - 0.5,
                    _ => c,
                };
            }
            let near = tm.take_center_index();
            assert_eq!(
                tm.merge_candidates(&near),
                old_scan(&tm),
                "round {round}: refreshed"
            );
            tm.center_scratch = near;
        }
        assert!(pairs_seen > 200, "{pairs_seen} candidate pairs");
    }

    #[test]
    fn merge_pairs_survive_same_bin_drift_and_only_repair_changed_members() {
        let mut tm = TrackManager::new(64, 48_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
        tm.spawn(63);
        tm.spawn(0);
        tm.spawn(27);
        tm.tracks.get_mut(&1).unwrap().center = 63.49;
        tm.tracks.get_mut(&2).unwrap().center = 0.5;
        let near = tm.take_center_index();
        assert!(tm.merge_candidates(&near).is_empty());
        let repairs = tm.merge_pairs.member_repairs;
        tm.center_scratch = near;

        tm.tracks.get_mut(&1).unwrap().center = 63.51;
        let near = tm.take_center_index();
        assert_eq!(tm.merge_candidates(&near), [(1, 2)]);
        let counters = near_reads(|| {
            let track = &tm.tracks[&2];
            let geometry = track.channel_geometry(&near, 64);
            assert!(geometry.straddle.is_some());
            tm.merge_converged_with(near);
        });
        assert_eq!(counters[0], 2, "one geometry visit per nearby track");
        assert_eq!(counters[2], 1, "one potential pair visited");
        assert_eq!(tm.merge_pairs.member_repairs, repairs);

        tm.tracks.get_mut(&1).unwrap().center = 15.0;
        let near = tm.take_center_index();
        assert!(tm.merge_candidates(&near).is_empty());
        assert_eq!(tm.merge_pairs.member_repairs, repairs + 1);
    }

    #[test]
    fn straddle_tie_goes_to_the_lower_id_in_any_order() {
        // Track 1 at 101.5 and track 3 at 99.5 are both exactly 1.0 from
        // track 2; position order meets track 3 first. The old id-order
        // loop picks track 1, faces away from it and returns channel 100.
        let mut t = Track::new(2, 100, &DetectorConfig::default());
        t.center = 100.5;
        let centers = CenterIndex::new([(1, 101.5), (2, 100.5), (3, 99.5)], 1024);
        assert_eq!(
            t.select_straddle_channel(101, &centers, &[0; 1024], 0, 1024),
            100
        );
    }

    #[test]
    fn spawn_positioned_keeps_the_spawn_index_in_step() {
        let check = |tm: &TrackManager, near: &CenterIndex| {
            let fresh = tm.center_index();
            assert_eq!(near.by_id(), fresh.by_id());
            for k2 in 95..=110 {
                assert_eq!(tm.birth_isolated(k2, near), tm.birth_isolated(k2, &fresh));
                assert_eq!(
                    tm.spawn_admits(k2, Some(k2 as f64), near),
                    tm.spawn_admits(k2, Some(k2 as f64), &fresh)
                );
            }
        };
        let mut tm = TrackManager::new(
            1024,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.spawn(100);
        let mut near = tm.center_index();
        let id = tm.spawn_positioned(102, Some(101.6), &mut near);
        assert_eq!(tm.tracks[&id].center, 101.6);
        check(&tm, &near);
        // An id that sorts before an existing one, as after a MAN-13 wrap.
        tm.tracks.remove(&1);
        tm.recompute_ownership();
        tm.next_id = 1;
        let mut near = tm.center_index();
        let id = tm.spawn_positioned(99, Some(99.4), &mut near);
        assert_eq!(id, 1);
        check(&tm, &near);
    }

    #[test]
    fn merge_candidates_are_the_close_pairs_in_id_order() {
        let n = 64;
        let mut tm = TrackManager::new(
            n,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        let centers: [f64; 9] = [63.8, 0.3, 20.0, 20.5, 21.5, 40.0, 40.4, 40.8, 10.0];
        for &c in &centers {
            let id = tm.spawn(c.round() as usize % n);
            tm.tracks.get_mut(&id).unwrap().center = c;
        }
        // Ids out of positional order.
        tm.tracks.get_mut(&9).unwrap().center = 63.5;
        let all: Vec<(u32, f64)> = tm.tracks.iter().map(|(&id, t)| (id, t.center)).collect();
        let mut expected = Vec::new();
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                if channel_distance(all[i].1, all[j].1, n) < 1.0 {
                    expected.push((all[i].0, all[j].0));
                }
            }
        }
        assert_eq!(tm.merge_candidates(&tm.center_index()), expected);
        assert!(expected.contains(&(1, 2)) && expected.contains(&(3, 4)));
        assert!(
            !expected.contains(&(4, 5)),
            "exactly 1.0 apart never merges"
        );
    }

    #[test]
    fn a_three_way_merge_closes_the_same_losers_in_the_same_order() {
        // The old all-pairs loop at 915db0e: (1,2) closes 1 into 2, (1,3)
        // is skipped (1 already lost), (2,3) closes 2 into 3. Visiting
        // (2,3) first would close 2 and leave 1 and 3.
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        for (c, snr) in [(10.0, 10.0), (10.3, 20.0), (10.6, 30.0)] {
            let id = tm.spawn(10);
            let t = tm.tracks.get_mut(&id).unwrap();
            t.center = c;
            t.current_snr_db = snr;
        }
        assert_eq!(
            tm.merge_candidates(&tm.center_index()),
            [(1, 2), (1, 3), (2, 3)]
        );
        tm.merge_converged();
        assert_eq!(tm.tracks.keys().copied().collect::<Vec<_>>(), [3]);
    }

    fn close_merge_tracks() -> TrackManager {
        let mut tm = TrackManager::new(
            64,
            96000.0,
            14000000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.spawn(10);
        tm.spawn(20);
        tm.tracks.get_mut(&1).unwrap().center = 10.0;
        tm.tracks.get_mut(&2).unwrap().center = 10.7;
        tm
    }
    #[test]
    fn uncorrelated_tracks_0_7_channel_apart_do_not_merge() {
        let mut tm = close_merge_tracks();
        for id in [1, 2] {
            tm.tracks.get_mut(&id).unwrap().envelope = (0..750)
                .map(|i| (i, (i % if id == 1 { 7 } else { 11 }) as f32))
                .collect();
        }
        tm.merge_converged();
        assert_eq!(tm.tracks.len(), 2);
    }
    #[test]
    fn correlated_tracks_0_7_channel_apart_merge() {
        let mut tm = close_merge_tracks();
        for t in tm.tracks.values_mut() {
            t.envelope = (0..750).map(|i| (i, (i % 7) as f32)).collect();
        }
        tm.merge_converged();
        assert_eq!(tm.tracks.len(), 1);
        assert!(tm.tracks.contains_key(&1));
    }
    #[test]
    fn merge_waits_for_150_hops_of_shared_history() {
        let mut tm = close_merge_tracks();
        for t in tm.tracks.values_mut() {
            t.envelope = (0..10).map(|i| (i, (i % 7) as f32)).collect();
        }
        tm.merge_converged();
        assert_eq!(tm.tracks.len(), 2);
    }
    #[test]
    fn tracks_under_half_a_channel_apart_merge_unconditionally() {
        let mut tm = close_merge_tracks();
        tm.tracks.get_mut(&2).unwrap().center = 10.4;
        tm.merge_converged();
        assert_eq!(tm.tracks.len(), 1);
    }

    #[test]
    fn owned_channel_far_from_the_owner_centre_may_spawn() {
        let mut tm = close_merge_tracks();
        tm.tracks.remove(&2);
        assert!(
            !tm.spawn_admits(12, Some(10.0), &tm.center_index()),
            "a remote sidelobe has the carrier's phase, not the peak bin's"
        );
        assert!(
            !tm.spawn_admits(11, Some(11.07), &tm.center_index()),
            "no frequency evidence for a split yet"
        );
        tm.tracks.get_mut(&1).unwrap().phase_z = Complex64::new(1.0, 0.0);
        assert!(tm.spawn_admits(11, Some(11.07), &tm.center_index()));
        assert!(
            !tm.spawn_admits(11, Some(10.0), &tm.center_index()),
            "a skirt has the owner's phase position"
        );
        assert!(!tm.spawn_admits(11, None, &tm.center_index()));
        tm.tracks.get_mut(&1).unwrap().center = 10.5;
        assert!(!tm.spawn_admits(11, Some(11.07), &tm.center_index()));
    }
    /// MAN-198 after MAN-112: the funnel's spawn-veto census names what
    /// `spawn_admits` refused, not bare ownership. A split-admitted owned
    /// channel is no refusal, and a skirt rise is `sidelobePosition`.
    #[test]
    fn funnel_census_mirrors_spawn_admission() {
        use crate::funnel::SpawnVeto as V;
        let mut tm = close_merge_tracks();
        tm.tracks.remove(&2);
        assert_eq!(
            tm.admission_veto(12, Some(10.0), &tm.center_index()),
            Some(V::SidelobePosition)
        );
        assert_eq!(
            tm.admission_veto(11, Some(11.07), &tm.center_index()),
            Some(V::OwnedByTrack)
        );
        tm.tracks.get_mut(&1).unwrap().phase_z = Complex64::new(1.0, 0.0);
        assert!(tm.owner_of[11].is_some());
        assert_eq!(tm.admission_veto(11, Some(11.07), &tm.center_index()), None);
        assert_eq!(
            tm.admission_veto(11, Some(10.0), &tm.center_index()),
            Some(V::SidelobePosition)
        );
        // Isolated and unowned: admitted whatever the position says.
        assert_eq!(tm.admission_veto(40, Some(30.0), &tm.center_index()), None);
    }
    #[test]
    fn off_midpoint_neighbor_does_not_force_the_outer_straddle_channel() {
        let mut t = Track::new(1, 107, &DetectorConfig::default());
        // Restored V7 is at 106.667. Small centroid noise must not switch
        // its decoder to 106, where transition sidelobes bias phase tracking.
        t.center = 106.64;
        let centers = CenterIndex::new([(1, t.center), (2, 108.27)], 1024);
        assert_eq!(
            t.select_straddle_channel(107, &centers, &[0; 1024], 0, 1024),
            107
        );
    }

    /// MAN-112: the isolated-promotion re-seed needs enough agreeing
    /// confirm-window positions; a scattered or short set keeps the centre.
    #[test]
    fn agreeing_median_needs_enough_tight_positions() {
        let tight = vec![
            1013.1, 1013.15, 1013.12, 1013.08, 1013.2, 1013.11, 1013.13, 1013.1,
        ];
        assert_eq!(agreeing_median(tight.clone()), Some(1013.12));
        assert_eq!(agreeing_median(tight[..7].to_vec()), None);
        let scattered = vec![
            1012.5, 1013.8, 1013.1, 1012.9, 1013.6, 1012.7, 1013.4, 1013.0,
        ];
        assert_eq!(agreeing_median(scattered), None);
    }

    /// MAN-112: a birth with no track within 2.5 channels keeps the
    /// pre-MAN-112 unowned-peak rule, so one rising-edge phase position can
    /// neither veto it nor seed it; near a track the phase veto stays.
    #[test]
    fn isolated_birth_ignores_its_phase_position() {
        let mut tm = TrackManager::new(
            1024,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        assert!(tm.spawn_admits(25, Some(23.96), &tm.center_index()));
        tm.spawn(27);
        tm.recompute_ownership();
        assert!(!tm.spawn_admits(25, Some(23.96), &tm.center_index()));
    }

    /// MAN-112: a neighbor two or more channels away does not move a
    /// straddling track off its selected channel. In the quarter-bin 200 Hz
    /// pair the override read the upper track from its away channel, whose
    /// biased phase pulled the centre up to 109.5 and the spot 18 Hz high.
    #[test]
    fn straddle_override_ignores_a_neighbor_two_channels_away() {
        let mut t = Track::new(2, 109, &DetectorConfig::default());
        t.center = 109.42;
        let far = CenterIndex::new([(1, 107.25), (2, t.center)], 1024);
        assert_eq!(
            t.select_straddle_channel(109, &far, &[0; 1024], 0, 1024),
            109
        );
        let near = CenterIndex::new([(1, 107.6), (2, t.center)], 1024);
        assert_eq!(
            t.select_straddle_channel(109, &near, &[0; 1024], 0, 1024),
            110
        );
    }

    #[test]
    fn stronger_neighbor_does_not_choose_the_contaminated_straddle_channel() {
        let mut t = Track::new(1, 11, &DetectorConfig::default());
        t.center = 10.55;
        let centers = CenterIndex::new([(1, 10.55), (2, 12.15)], 64);
        assert_eq!(t.select_straddle_channel(11, &centers, &[0; 64], 0, 64), 10);
        let mut cooldown = [0; 64];
        cooldown[10] = 100;
        assert_eq!(
            t.select_straddle_channel(11, &centers, &cooldown, 0, 64),
            11
        );
    }

    #[test]
    fn phase_centroid_holds_through_key_up() {
        let mut t = Track::new(1, 10, &DetectorConfig::default());
        let z = Complex64::from_polar(1.0, std::f64::consts::FRAC_PI_2 * 10.5);
        t.observe_phase(z, 5.9);
        assert_eq!(t.center, 10.0);
        assert_eq!(t.phase_z, Complex64::new(0.0, 0.0));
        t.observe_phase(z, 6.0);
        assert!(t.center > 10.0);
    }
    #[test]
    fn decoder_reads_the_home_channel_not_the_neighbours_sidebands() {
        let mut t = Track::new(1, 10, &DetectorConfig::default());
        let mut power = vec![1.0; 64];
        power[11] = 100.0;
        let h = hop(0, power);
        let k = t.decoder_channel(
            11,
            &CenterIndex::new([(1, 10.0), (2, 12.0)], 64),
            &[0; 64],
            0,
            64,
        );
        assert_eq!(k, 10);
        assert_eq!(
            t.decoder_channel(11, &CenterIndex::new([(1, 10.0)], 64), &[0; 64], 0, 64),
            11
        );
        let own = t.decoder_input(k, &h, 0, 0.0, None, 0.0, 0.0, false);
        assert_eq!(own[0].0, 1.0);
    }
    #[test]
    fn decoder_input_steered_delays_reported_sample_ts_by_group_delay() {
        let mut t = Track::new(1, 10, &DetectorConfig::default());
        t.steered = Some(SteeredFrontend::default());
        let d = manta_dsp::frontend::GROUP_DELAY_HOPS as u64;
        for m in 0..40 {
            let h = hop_with_x(m, vec![num_complex::Complex32::new(1.0, 0.0); 64]);
            let out = t.decoder_input(10, &h, m * 128, 0.0, None, m as f32, 0.0, false);
            if m < d {
                assert!(out.is_empty());
            } else {
                assert_eq!(out.len(), 1);
                assert_eq!(out[0].3, (m - d) * 128);
                assert_eq!(out[0].4, (m - d) as f32);
            }
        }
    }
    #[test]
    fn steered_partner_wraps_with_an_unwrapped_centroid() {
        let mut t = Track::new(1, 63, &DetectorConfig::default());
        t.center = 63.9;
        t.steered = Some(SteeredFrontend::default());
        for m in 0..60 {
            let mut x = vec![num_complex::Complex32::new(0.0, 0.0); 64];
            for k in [0, 63] {
                x[k] = num_complex::Complex32::from_polar(
                    0.5,
                    (std::f64::consts::FRAC_PI_2 * (63.9 - k as f64) * m as f64) as f32,
                ) * odd_channel_sign_correction(m, k);
            }
            let h = hop_with_x(m, x);
            let out = t.decoder_input(0, &h, m * 128, 0.0, None, 0.0, 0.0, false);
            if m > 40 {
                assert!((out[0].0 - 1.0).abs() < 0.001, "hop {m}: {}", out[0].0);
            }
        }
    }

    #[test]
    fn decoder_input_steered_drains_its_backlog_on_close() {
        let mut t = Track::new(1, 10, &DetectorConfig::default());
        t.steered = Some(SteeredFrontend::default());
        for m in 0..10 {
            let h = hop_with_x(m, vec![num_complex::Complex32::new(1.0, 0.0); 64]);
            assert!(t
                .decoder_input(10, &h, m * 128, 0.0, None, 0.0, 0.0, false)
                .is_empty());
        }
        let drained = t.drain_refiner_backlog();
        assert_eq!(drained.len(), 10);
        assert_eq!(
            drained.iter().map(|e| e.3).collect::<Vec<_>>(),
            (0..10).map(|m| m * 128).collect::<Vec<_>>()
        );
        assert!(t.drain_refiner_backlog().is_empty());
    }

    fn quiet_power(n: usize) -> Vec<f32> {
        vec![1e-9; n] // ~ -90 dBFS
    }

    fn feed_warmup(tm: &mut TrackManager, n: usize) {
        let hops_needed = 250u64 * 15; // floor ring fill, same as manta-dsp::floor tests
        for m in 0..hops_needed {
            tm.step_hop(&hop(m, quiet_power(n)), m);
        }
    }

    fn digital_window_manager(center: f64, cfg: DetectorConfig) -> TrackManager {
        TrackManager::new(512, 48_000.0, center, cfg, DecodeConfig::default())
    }

    #[test]
    fn digital_window_opt_out_and_other_filters_are_independent() {
        for digital in [true, false] {
            for classifiers in [true, false] {
                let mut tm = digital_window_manager(
                    14_070_000.0,
                    DetectorConfig {
                        digital_window_filter: digital,
                        non_cw_filter: classifiers,
                        rtty_filter: classifiers,
                        ..DetectorConfig::default()
                    },
                );
                assert_eq!(tm.digital_channels.is_some(), digital);
                feed_warmup(&mut tm, 512);
                for m in 3750..3810 {
                    tm.step_hop(&hop(m, strong_on(512, 48)), m);
                    if digital {
                        assert_eq!(tm.total_spawns(), 0);
                    }
                }
                assert_eq!(tm.spawns_by_channel()[48], u64::from(!digital));
                assert_eq!(tm.total_spawns(), u64::from(!digital));
            }
        }
    }

    #[test]
    fn digital_window_receiver_centers_and_wrapped_offsets() {
        // The same RF signal falls in the positive and negative channel halves.
        for (center, excluded, allowed) in [(14_070_000.0, 48, 32), (14_080_500.0, 448, 432)] {
            let mut tm = digital_window_manager(center, DetectorConfig::default());
            assert!(tm.digital_vetoes_spawn(excluded));
            assert!(!tm.digital_vetoes_spawn(allowed));
            feed_warmup(&mut tm, 512);
            for m in 3750..3810 {
                tm.step_hop(
                    &hop(m, strong_on_all(512, &[(excluded, 20.0), (allowed, 20.0)])),
                    m,
                );
                assert_eq!(tm.spawns_by_channel()[excluded], 0);
            }
            assert_eq!(tm.total_spawns(), 1);
            assert_eq!(tm.spawns_by_channel()[allowed], 1);
        }
        let a = digital_window_manager(14_070_000.0, DetectorConfig::default());
        let b = digital_window_manager(14_050_000.0, DetectorConfig::default());
        assert!(a.digital_vetoes_spawn(48));
        assert!(!b.digital_vetoes_spawn(48));
    }

    #[test]
    fn digital_window_vetoes_both_spawn_arbitration_slots() {
        // Both positive and wrapped-negative boundaries. k is allowed and
        // k+1 excluded. Seed the gate before spawning so k remains the local
        // smoothed peak while k+1 has the greater instantaneous power.
        for (center, k) in [(14_070_000.0, 42), (14_080_000.0, 447)] {
            for enabled in [true, false] {
                let mut tm = digital_window_manager(
                    center,
                    DetectorConfig {
                        digital_window_filter: enabled,
                        warmup_hops: 3810,
                        ..DetectorConfig::default()
                    },
                );
                feed_warmup(&mut tm, 512);
                for m in 3750..3810 {
                    tm.step_hop(&hop(m, strong_on_all(512, &[(k, 22.0), (k + 1, 20.0)])), m);
                }
                assert_eq!(tm.total_spawns(), 0);
                tm.step_hop(
                    &hop(3810, strong_on_all(512, &[(k, 22.0), (k + 1, 23.0)])),
                    3810,
                );
                assert!(tm.is_local_peak(k), "test must exercise k+1 arbitration");
                assert_eq!(tm.total_spawns(), 1);
                assert_eq!(tm.spawns_by_channel()[k], u64::from(enabled));
                assert_eq!(tm.spawns_by_channel()[k + 1], u64::from(!enabled));
            }
            // Both candidates excluded: neither scan leg may create a track.
            let mut tm = digital_window_manager(center, DetectorConfig::default());
            feed_warmup(&mut tm, 512);
            for m in 3750..3810 {
                tm.step_hop(
                    &hop(m, strong_on_all(512, &[(k + 1, 20.0), (k + 2, 23.0)])),
                    m,
                );
                assert_eq!(tm.total_spawns(), 0);
            }
        }
    }

    #[test]
    fn digital_window_allowed_spawning_matches_opt_out() {
        let run = |enabled| {
            let mut tm = digital_window_manager(
                14_070_000.0,
                DetectorConfig {
                    digital_window_filter: enabled,
                    ..DetectorConfig::default()
                },
            );
            feed_warmup(&mut tm, 512);
            let hops: Vec<_> = (3750..3950).map(|m| hop(m, strong_on(512, 32))).collect();
            let events = tm.process_hops(&hops, |m| m);
            assert_eq!(tm.total_spawns(), 1);
            (events, tm.spawns_by_channel().to_vec())
        };
        assert_eq!(run(true), run(false));
    }

    #[test]
    fn digital_window_continuous_14074500_starts_no_candidate() {
        let mut tm = TrackManager::new(
            512,
            48_000.0,
            14_070_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, 512);
        for m in 3750..3810 {
            tm.step_hop(&hop(m, strong_on(512, 48)), m);
            assert_eq!(tm.total_spawns(), 0, "14074.5 kHz spawned at hop {m}");
        }
    }

    #[test]
    fn spawns_and_promotes_a_track_on_a_strong_channel() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0); // +20 dB above the ~-90 dBFS floor
                                                    // Window is generous enough to cover the EMA settle time: at the
                                                    // on_snr_db=12.0 default the gate's tau=40ms EMA must climb ~14 hops
                                                    // from the -90 dB floor before the first rise, then confirm_hops=19
                                                    // more sustained rise hops before promotion (~33 hops total).
        let mut promoted = false;
        for m in (250 * 15)..(250 * 15 + 60) {
            tm.step_hop(&hop(m, power.clone()), m);
            if tm
                .tracks
                .values()
                .any(|t| t.state() == LifecycleState::Active)
            {
                promoted = true;
                break;
            }
        }
        assert!(
            promoted,
            "a strong channel should spawn and promote a track"
        );
        assert_eq!(tm.tracks.len(), 1);
    }

    /// MAN-30 (Codex P2 on #510): a frequency admitted by a coverage change
    /// replays no lead-in from before the change; one admitted on both sides
    /// keeps its full lead-in.
    #[test]
    fn cw_lead_in_never_replays_hops_from_before_admission() {
        use crate::cw_segments::Ranges;
        let before = Some(std::sync::Arc::new(
            Ranges::new(vec![(14_000_000., 14_010_000.)]).unwrap(),
        ));
        let change = Some((1_000u64, before));
        assert_eq!(cw_lead_in_floor(&change, 14_020_000.), Some(1_000));
        assert_eq!(cw_lead_in_floor(&change, 14_005_000.), None);
        assert_eq!(cw_lead_in_floor(&None, 14_020_000.), None);
        // Full coverage before the change admitted everything.
        assert_eq!(cw_lead_in_floor(&Some((1_000, None)), 14_020_000.), None);

        let mut tm = trusted_band_manager(512);
        feed_warmup(&mut tm, 512);
        let id = tm.spawn(10);
        let track = tm.tracks.get_mut(&id).unwrap();
        track.lead_in = vec![
            (1.0, 1.0, 900),
            (1.0, 1.0, 999),
            (1.0, 1.0, 1_000),
            (1.0, 1.0, 1_100),
        ];
        track.trim_lead_in_before(1_000);
        let kept: Vec<u64> = track.lead_in.iter().map(|e| e.2).collect();
        assert_eq!(kept, vec![1_000, 1_100]);
    }

    fn cw_test_config(ranges: Vec<(f64, f64)>) -> crate::PipelineConfig {
        crate::PipelineConfig {
            cw_policy: crate::cw_segments::Policy::new(
                Some(crate::cw_segments::Ranges::new(ranges).unwrap()),
                vec![],
                vec![],
            )
            .unwrap(),
            ..Default::default()
        }
    }

    /// MAN-30 (Codex P1 on #510): an isolated carrier whose fine phase
    /// position is inside coverage but whose channel centre is outside it is
    /// admitted at spawn by its phase position. Until the candidate's own
    /// phase estimate is usable, its coverage check must keep that admitted
    /// frequency, not fall back to the channel centroid and restrict (and
    /// respawn) it every hop.
    #[test]
    fn cw_segments_keep_an_admitted_candidate_until_its_estimator_is_usable() {
        use manta_dsp::channelizer::odd_channel_sign_correction;
        let n = 512;
        let (k, p) = (10usize, 10.25f64);
        // 14 MHz + 10.25 * 93.75 Hz = 14 000 960.9375 Hz; centre 14 000 937.5 Hz.
        let mut tm = trusted_band_manager(n);
        feed_warmup(&mut tm, n);
        tm.set_cw_policy(&cw_test_config(vec![(14_000_950., 14_001_000.)]));
        let quiet = (1e-9f32).sqrt();
        let amp = (1e-6f32).sqrt(); // +30 dB over the floor
        let step = std::f64::consts::TAU * (p - k as f64) / 4.0;
        let start = 250u64 * 15;
        for m in start..start + 60 {
            let x: Vec<num_complex::Complex32> = (0..n)
                .map(|ch| {
                    if ch == k {
                        let ph = (step * m as f64) as f32;
                        num_complex::Complex32::from_polar(amp, ph)
                            * odd_channel_sign_correction(m, ch)
                    } else {
                        num_complex::Complex32::new(quiet, 0.0)
                    }
                })
                .collect();
            tm.step_hop(&hop_with_x(m, x), m);
        }
        assert_eq!(tm.close_counts.restricted, 0, "{:?}", tm.close_counts);
        assert!(
            tm.tracks
                .values()
                .any(|t| t.birth_channel == k && t.lifecycle.state != LifecycleState::Candidate),
            "the admitted carrier should confirm: {:?}",
            tm.tracks
                .values()
                .map(|t| (t.birth_channel, t.lifecycle.state))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn cw_segments_switch_inside_batch_preserves_survivor_and_drops_old_work() {
        use crate::cw_segments::{Policy, Ranges};
        let r = |v| Ranges::new(v).unwrap();
        let mut tm = trusted_band_manager(512);
        feed_warmup(&mut tm, 512);
        tm.spawn(10);
        tm.spawn(30);
        let old = *tm
            .tracks
            .iter()
            .find(|(_, t)| t.birth_channel == 10)
            .unwrap()
            .0;
        let kept = *tm
            .tracks
            .iter()
            .find(|(_, t)| t.birth_channel == 30)
            .unwrap()
            .0;
        for (&id, t) in &mut tm.tracks {
            t.lifecycle.state = LifecycleState::Active;
            t.has_emitted = true;
            t.decoder = Some(TrackDecoder::new(id, DecodeConfig::default()));
        }
        let cfg = crate::PipelineConfig {
            cw_epoch: 59,
            cw_policy: Policy::new(
                None,
                vec![
                    (0, r(vec![(14_000_900., 14_002_900.)])),
                    (1, r(vec![(14_002_700., 14_002_900.)])),
                ],
                vec![],
            )
            .unwrap(),
            ..Default::default()
        };
        tm.set_cw_policy(&cfg);
        let hops: Vec<_> = (4000..4020)
            .map(|m| hop(m, strong_on_all(512, &[(10, 30.), (30, 30.)])))
            .collect();
        let events = tm.process_hops(&hops, |m| (m - 4000) * 4800);
        assert!(!tm.tracks.contains_key(&old));
        assert!(tm.tracks.contains_key(&kept));
        assert_eq!(tm.close_counts.restricted, 1);
        assert!(events.iter().any(|e|matches!(e,DecoderEvent::TrackClosed{track_id,closure:ClosureKind::Bookkeeping{survivor_track_id:None}} if *track_id==old)));
        // No pending sample at or beyond the switch survives revocation.
        assert_eq!(tm.decoding_track_count(), 1);
    }

    #[test]
    fn cw_segments_static_union_reduces_candidate_and_decoder_work() {
        let run = |restricted: bool| {
            let mut tm = trusted_band_manager(512);
            feed_warmup(&mut tm, 512);
            if restricted {
                tm.set_cw_policy(&cw_test_config(vec![
                    (14_000_900., 14_001_000.),
                    (14_002_700., 14_002_900.),
                ]));
            }
            let mut work = 0;
            for m in 3750..3900 {
                tm.step_hop(
                    &hop(m, strong_on_all(512, &[(10, 30.), (20, 30.), (30, 30.)])),
                    m,
                );
                work += tm.tracks.values().map(|t| t.pending.len()).sum::<usize>();
                if restricted {
                    assert!(tm.tracks.values().all(|t| t.birth_channel != 20));
                }
            }
            (tm.total_spawns(), tm.decoding_track_count(), work)
        };
        let full = run(false);
        let restricted = run(true);
        assert!(
            restricted.0 < full.0 && restricted.1 < full.1 && restricted.2 < full.2,
            "{restricted:?} vs {full:?}"
        );
    }

    #[test]
    fn cw_segments_injected_live_clock_handles_jumps_and_resume_after_stall() {
        use crate::cw_segments::{Policy, Ranges};
        let r = |v| Ranges::new(v).unwrap();
        let mut tm = trusted_band_manager(512);
        feed_warmup(&mut tm, 512);
        let cfg = crate::PipelineConfig {
            cw_policy: Policy::new(
                None,
                vec![
                    (0, r(vec![(14_000_900., 14_001_000.)])),
                    (1, Ranges::default()),
                ],
                vec![],
            )
            .unwrap(),
            ..Default::default()
        };
        tm.set_cw_policy(&cfg);
        // No sleeps: injected UTC is sampled at batch entry, including a resumed read.
        tm.process_hops_at(&[hop(4000, quiet_power(512))], |m| m, Some(30));
        assert!(tm.cw_spawn_admits(10, None));
        tm.process_hops_at(&[hop(4001, quiet_power(512))], |m| m, Some(60));
        assert!(!tm.cw_spawn_admits(10, None));
        tm.process_hops_at(&[hop(4002, quiet_power(512))], |m| m, Some(20));
        assert!(tm.cw_spawn_admits(10, None));
        tm.process_hops_at(&[hop(4003, quiet_power(512))], |m| m, Some(86460));
        assert!(!tm.cw_spawn_admits(10, None));
    }

    #[test]
    fn cw_segments_both_arbitration_slots_and_drift_reentry() {
        for k in [10, 500] {
            let hz = 14_000_000. + wrapped_channel_offset(k, 512) * 93.75;
            let births = births_after(
                |tm| tm.set_cw_policy(&cw_test_config(vec![(hz - 1., hz + 1.)])),
                strong_on_all(512, &[(k, 22.), (k + 1, 30.)]),
            );
            assert!(births.iter().all(|&ch| ch == k), "{births:?}");
            let mut tm = trusted_band_manager(512);
            feed_warmup(&mut tm, 512);
            tm.set_cw_policy(&cw_test_config(vec![(hz - 1., hz + 1.)]));
            tm.spawn(k);
            let id = tm.next_id - 1;
            tm.tracks.get_mut(&id).unwrap().center = (k + 1) as f64;
            tm.step_hop(&hop(4000, strong_on(512, k + 1)), 4000);
            assert!(!tm.tracks.contains_key(&id));
            assert_eq!(tm.close_counts.restricted, 1);
            assert!(!tm.spawn_window_cooling_down(k));
            // Returning RF is allowed to create a fresh identity.
            tm.spawn(k);
            assert!(tm.tracks.keys().all(|&new| new != id));
        }
    }

    #[test]
    fn cw_segments_native_fractional_epoch_crosses_at_the_first_corrected_hop() {
        use crate::cw_segments::{Policy, Ranges};
        let mut tm = trusted_band_manager(512);
        let cfg = crate::PipelineConfig {
            cw_epoch: 59,
            cw_epoch_nanoseconds: 900_000_000,
            cw_policy: Policy::new(
                None,
                vec![
                    (0, Ranges::new(vec![(14_000_900., 14_001_000.)]).unwrap()),
                    (1, Ranges::default()),
                ],
                vec![],
            )
            .unwrap(),
            ..Default::default()
        };
        tm.set_cw_policy(&cfg);
        tm.process_hops_at(&[hop(0, quiet_power(512))], |m| m * 4800, None);
        assert!(tm.cw_spawn_admits(10, None));
        tm.process_hops_at(&[hop(1, quiet_power(512))], |m| m * 4800, None);
        assert!(!tm.cw_spawn_admits(10, None));
    }

    #[test]
    fn cw_segments_absent_policy_preserves_control_events_byte_for_byte() {
        let run = |install: bool| {
            let mut tm = trusted_band_manager(512);
            feed_warmup(&mut tm, 512);
            if install {
                tm.set_cw_policy(&crate::PipelineConfig::default());
            }
            let hops: Vec<_> = (3750..3900).map(|m| hop(m, strong_on(512, 10))).collect();
            format!("{:?}", tm.process_hops(&hops, |m| m * 256))
        };
        assert_eq!(run(false).as_bytes(), run(true).as_bytes());
    }

    #[test]
    fn cw_segments_wrapped_fractional_endpoints_and_calibration() {
        let mut tm = trusted_band_manager(512);
        let hz = 14_000_000.0 + 10.25 * 93.75;
        tm.set_cw_policy(&cw_test_config(vec![(hz, hz + 10.)]));
        assert!(tm.cw_spawn_admits(10, Some(10.25)));
        assert!(!tm.cw_spawn_admits(10, None));
        assert!(!tm.cw_spawn_admits(11, None));
        let hz = 14_000_000.0 - 10.5 * 93.75;
        tm.set_cw_policy(&cw_test_config(vec![(hz - 10., hz)]));
        assert!(tm.cw_spawn_admits(502, Some(501.5)));
        assert!(!tm.cw_spawn_admits(502, None));
        let mut cfg = cw_test_config(vec![(hz * 1.00001 - 0.1, hz * 1.00001 + 0.1)]);
        cfg.freq_correction_ppm = 10.;
        tm.set_cw_policy(&cfg);
        assert!(tm.cw_spawn_admits(502, Some(501.5)));
    }

    #[test]
    fn cw_segments_revoke_all_states_without_flush_or_cooldown() {
        for state in [
            LifecycleState::Candidate,
            LifecycleState::Active,
            LifecycleState::Hang,
            LifecycleState::Dormant,
        ] {
            let mut tm = trusted_band_manager(512);
            feed_warmup(&mut tm, 512);
            tm.spawn(10);
            tm.spawn(30);
            let ids: Vec<_> = tm.tracks.keys().copied().collect();
            let excluded = *ids
                .iter()
                .find(|id| tm.tracks[id].birth_channel == 10)
                .unwrap();
            let kept = *ids
                .iter()
                .find(|id| tm.tracks[id].birth_channel == 30)
                .unwrap();
            tm.tracks.get_mut(&kept).unwrap().lifecycle.state = LifecycleState::Active;
            let t = tm.tracks.get_mut(&excluded).unwrap();
            t.lifecycle.state = state;
            t.has_emitted = true;
            t.decoder = Some(TrackDecoder::new(excluded, DecodeConfig::default()));
            t.pending.push((0., 0., None, 0, 0., 14_000_937.5));
            tm.set_cw_policy(&cw_test_config(vec![(14_002_000., 14_004_000.)]));
            let (closed, _, flush) = tm.step_hop(&hop(4000, strong_on(512, 30)), 4000);
            assert!(!tm.tracks.contains_key(&excluded));
            assert!(tm.tracks.contains_key(&kept));
            assert!(flush.is_empty());
            assert!(closed.contains(&(
                excluded,
                ClosureKind::Bookkeeping {
                    survivor_track_id: None
                }
            )));
            assert_eq!(tm.close_counts.restricted, 1);
            assert!(tm.channel_cooldown_until.iter().all(|&v| v == 0));
        }
    }

    #[test]
    fn cw_segments_empty_policy_prevents_candidates_and_releases_tracks() {
        let births = births_after(
            |tm| tm.set_cw_policy(&cw_test_config(vec![])),
            strong_on_all(512, &[(10, 30.), (30, 30.)]),
        );
        assert!(births.is_empty());
        assert_eq!(
            births_after(|_| {}, strong_on_all(512, &[(10, 30.), (30, 30.)])).len(),
            2
        );
    }

    // ---- MAN-196: trusted-band spawn veto ----

    /// 512 channels at 48 kS/s: the channel grid the decimated path
    /// actually uses, with channel centres at `k' * 93.75` Hz.
    /// Filter off: these cells drive steady unkeyed carriers, which the
    /// MAN-313 non-CW filter (rightly) never qualifies.
    fn trusted_band_manager(n: usize) -> TrackManager {
        TrackManager::new(
            n,
            (n as f64) * 93.75,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig::default(),
        )
    }

    fn strong_on(n: usize, k: usize) -> Vec<f32> {
        let mut power = quiet_power(n);
        power[k] = 1e-9 * 10f32.powf(20.0 / 10.0); // +20 dB above the floor
        power
    }

    /// MAN-196: a rising local peak outside the trusted band never
    /// spawns. Channel 251 of a 512-channel 48 kS/s grid has its centre
    /// at 251 * 93.75 = 23 531.25 Hz -- the -22.8 dB point of the
    /// decimator's transition band and where the duplicate-track
    /// regression was measured.
    #[test]
    fn spawn_beyond_the_trusted_band_is_vetoed() {
        let trusted = manta_dsp::decimate::TRUSTED_HALF_BAND_FRACTION * 48_000.0;
        let start = 250u64 * 15;
        for k in [251usize] {
            // Control (no trusted band supplied): a track spawns.
            let mut control = trusted_band_manager(512);
            feed_warmup(&mut control, 512);
            for m in start..start + 60 {
                control.step_hop(&hop(m, strong_on(512, k)), m);
            }
            assert!(
                !control.tracks.is_empty(),
                "control (no trusted band) must spawn on channel {k}"
            );

            // With the trusted band: zero tracks, ever.
            let mut vetoed = trusted_band_manager(512);
            feed_warmup(&mut vetoed, 512);
            vetoed.set_trusted_band_hz(-trusted, trusted);
            for m in start..start + 60 {
                vetoed.step_hop(&hop(m, strong_on(512, k)), m);
            }
            assert!(
                vetoed.tracks.is_empty(),
                "channel {k} (centre {} Hz) lies beyond the trusted band {trusted} Hz",
                k as f64 * 93.75
            );
        }
    }

    // ---- MAN-273: analytic DC/Nyquist guard, mirror veto, census ----

    /// Run 60 hops of `power` through a warmed 512-channel manager after
    /// `setup`, returning the birth channels of every track left open.
    fn births_after(setup: impl Fn(&mut TrackManager), power: Vec<f32>) -> Vec<usize> {
        let start = 250u64 * 15;
        let mut tm = trusted_band_manager(512);
        feed_warmup(&mut tm, 512);
        setup(&mut tm);
        for m in start..start + 60 {
            tm.step_hop(&hop(m, power.clone()), m);
        }
        let mut births: Vec<usize> = tm.tracks.values().map(|t| t.birth_channel).collect();
        births.sort_unstable();
        births
    }

    fn strong_on_all(n: usize, ks: &[(usize, f32)]) -> Vec<f32> {
        let mut power = quiet_power(n);
        for &(k, db) in ks {
            power[k] = 1e-9 * 10f32.powf(db / 10.0);
        }
        power
    }

    #[test]
    fn guard_hz_masks_exactly_the_two_rims() {
        let n = 512;
        let mut tm = trusted_band_manager(n);
        tm.set_guard_hz(600.0);
        let mut guarded = 0;
        for k in 0..n {
            let f = (wrapped_channel_offset(k, n) * 93.75).abs();
            let want = f + 46.875 < 600.0 || f - 46.875 > 24_000.0 - 600.0;
            assert_eq!(tm.guard_vetoes_spawn(k), want, "channel {k} ({f} Hz)");
            guarded += usize::from(want);
        }
        // 11 channels about DC (|k'| <= 5) and 11 about Nyquist (|k'| >= 251).
        assert_eq!(guarded, 22);
        // Channel 6 (562.5 Hz, the 600 Hz sidetone's channel) straddles the
        // guard edge and still spawns.
        assert!(!tm.guard_vetoes_spawn(6));
        assert!(tm.guard_vetoes_spawn(5));
        tm.set_guard_hz(0.0);
        assert!((0..n).all(|k| !tm.guard_vetoes_spawn(k)));
    }

    /// MAN-273 remediate: a decimated capture's trusted band must win over
    /// the analytic guard's Nyquist rim. `DecimatingSource` forwards the
    /// 48 kHz Hilbert guard (600 Hz) unchanged, but the leak that rim
    /// guards sat at the *input* rate's Nyquist, which the decimator's
    /// stopband already removed -- applied at the decimated rate's own
    /// Nyquist it masked the top of the advertised band (at 6000 Hz:
    /// channels 27-28, 2484-2672 Hz, inside the trusted band that runs to
    /// 2715.6 Hz; at 1500 Hz it covered every channel). The DC rim is
    /// unconditional: the near-DC leak survives decimation unchanged.
    #[test]
    fn guard_nyquist_rim_yields_to_the_trusted_band() {
        // The 6000 Hz decimated-audio shape: 64 channels of 93.75 Hz,
        // trusted band as DecimatingSource(AudioIqSource) reports it
        // (the audio passband 300..3000 Hz clipped to the decimator's
        // 0.4526 * 6000 Hz trusted half-bandwidth).
        let n = 64;
        let mut tm = trusted_band_manager(n);
        tm.set_trusted_band_hz(300.0, 2715.6);
        tm.set_guard_hz(600.0);
        for k in 0..n {
            let signed = wrapped_channel_offset(k, n) * 93.75;
            let f = signed.abs();
            let dc_rim = f + 46.875 < 600.0;
            // `channels_within` tests the signed centre against the
            // one-sided band, exactly as the code under test does.
            let trusted = (300.0..=2715.6).contains(&signed);
            let want = dc_rim || (f - 46.875 > 3000.0 - 600.0 && !trusted);
            assert_eq!(tm.guard_vetoes_spawn(k), want, "channel {k} ({signed} Hz)");
        }
        // The top of the advertised band is trusted and spawns; before
        // the yield both of these were Nyquist-rim masked.
        assert!(!tm.guard_vetoes_spawn(27)); // 2484-2578 Hz
        assert!(!tm.guard_vetoes_spawn(28)); // 2578-2672 Hz
                                             // The DC rim still bites inside the trusted band: the near-DC
                                             // leak is real at any decimated rate.
        assert!(tm.guard_vetoes_spawn(3)); // 234-375 Hz
                                           // Without a trusted band the rim applies in full (48 kHz audio).
        let mut plain = trusted_band_manager(512);
        plain.set_guard_hz(600.0);
        let f = (wrapped_channel_offset(252, 512) * 93.75).abs();
        assert!(f - 46.875 > 24_000.0 - 600.0);
        assert!(plain.guard_vetoes_spawn(252));
    }

    #[test]
    fn guard_zero_is_bit_identical_to_today() {
        let n = 512;
        let start = 250u64 * 15;
        let hops: Vec<HopOutput> = {
            let mut hs: Vec<HopOutput> = (0..start).map(|m| hop(m, quiet_power(n))).collect();
            hs.extend((start..start + 200).map(|m| hop(m, strong_on(n, 3))));
            hs
        };
        let run = |set: bool| -> Vec<DecoderEvent> {
            let mut tm = trusted_band_manager(n);
            if set {
                tm.set_guard_hz(0.0);
                tm.set_mirror_image_guard(false);
            }
            tm.process_hops(&hops, |m| m)
        };
        let events = run(true);
        assert_eq!(events, run(false));
        assert!(!events.is_empty(), "channel 3 must spawn with no guard");
    }

    #[test]
    fn guard_vetoes_both_spawn_scan_slots() {
        // Adjacent rises on two guarded channels, at each rim: the k+1
        // arbitration slot must not route around the veto.
        for pair in [(4usize, 5usize), (252, 253), (259, 260)] {
            let power = strong_on_all(512, &[(pair.0, 20.0), (pair.1, 23.0)]);
            assert!(
                !births_after(|_| {}, power.clone()).is_empty(),
                "control must spawn on {pair:?}"
            );
            assert_eq!(
                births_after(|tm| tm.set_guard_hz(600.0), power),
                Vec::<usize>::new(),
                "guarded pair {pair:?} spawned"
            );
        }
        // The channel straddling the DC rim (k = 6, 562.5 Hz) still spawns.
        let power = strong_on_all(512, &[(6, 20.0)]);
        assert_eq!(births_after(|tm| tm.set_guard_hz(600.0), power), vec![6]);
    }

    #[test]
    fn guard_wraps_at_the_channel_array_ends() {
        for k in [0usize, 511] {
            let power = strong_on(512, k);
            assert!(
                !births_after(|_| {}, power.clone()).is_empty(),
                "control {k}"
            );
            assert!(
                births_after(|tm| tm.set_guard_hz(600.0), power).is_empty(),
                "channel {k} lies inside the DC guard"
            );
        }
    }

    #[test]
    fn mirror_guard_vetoes_the_image_of_a_stronger_channel() {
        // +750 Hz (k = 8) at +50 dB, its mirror (k = 504) at +20 dB: both
        // local peaks above the floor. Without the mirror guard both spawn;
        // with it only the real tone does.
        let power = strong_on_all(512, &[(8, 50.0), (504, 20.0)]);
        assert_eq!(births_after(|_| {}, power.clone()), vec![8, 504]);
        assert_eq!(
            births_after(|tm| tm.set_mirror_image_guard(true), power),
            vec![8]
        );
    }

    #[test]
    fn mirror_guard_vetoes_the_image_of_an_owned_channel() {
        // The real tone spawns first; its image rises later, one channel
        // off the exact mirror -- the owned-window check still vetoes it.
        let start = 250u64 * 15;
        let mut tm = trusted_band_manager(512);
        feed_warmup(&mut tm, 512);
        tm.set_mirror_image_guard(true);
        for m in start..start + 30 {
            tm.step_hop(&hop(m, strong_on(512, 8)), m);
        }
        let late = strong_on_all(512, &[(8, 20.0), (505, 25.0)]);
        for m in start + 30..start + 90 {
            tm.step_hop(&hop(m, late.clone()), m);
        }
        let births: Vec<usize> = tm.tracks.values().map(|t| t.birth_channel).collect();
        assert_eq!(births, vec![8]);
    }

    #[test]
    fn census_counts_every_spawn_per_channel() {
        let mut tm = trusted_band_manager(512);
        tm.spawn(10);
        tm.spawn(40);
        tm.spawn(10);
        assert_eq!(tm.spawns_by_channel()[10], 2);
        assert_eq!(tm.spawns_by_channel()[40], 1);
        assert_eq!(tm.total_spawns(), 3);
        assert_eq!(
            tm.spawns_by_channel().iter().sum::<u64>(),
            tm.total_spawns()
        );
    }

    /// MAN-196: the veto is spawns-only -- narrowing the trusted band
    /// under a running track neither closes it nor holds its decode. The
    /// MAN-314 key-up-gap lesson, pinned: a rule applied to running
    /// tracks kills real CW in its key-up gaps.
    #[test]
    fn trusted_band_veto_never_closes_an_existing_track() {
        let mut tm = trusted_band_manager(512);
        feed_warmup(&mut tm, 512);
        let start = 250u64 * 15;
        // Spawn + promote well inside the band first.
        for m in start..start + 60 {
            tm.step_hop(&hop(m, strong_on(512, 10)), m);
        }
        assert!(tm
            .tracks
            .values()
            .any(|t| t.state() == LifecycleState::Active));

        // Narrow the trusted band to exclude channel 10 mid-run, as if it
        // had always been outside, and keep feeding the same carrier.
        tm.set_trusted_band_hz(-100.0, 100.0);
        let hops: Vec<HopOutput> = (start + 60..start + 160)
            .map(|m| hop(m, strong_on(512, 10)))
            .collect();
        let events = tm.process_hops(&hops, |m| m);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, DecoderEvent::TrackClosed { .. })),
            "narrowing the trusted band must not close the running track: {events:?}"
        );
        assert!(
            tm.decoding_track_count() >= 1,
            "the track outside the (re)narrowed band keeps its decoder"
        );
    }

    /// MAN-196: unset (or full-Nyquist) trusted band is bit-identical to
    /// today -- the no-decimator path is a no-op by construction.
    #[test]
    fn unset_trusted_band_is_bit_identical_to_today() {
        let n = 512;
        let start = 250u64 * 15;
        let hops: Vec<HopOutput> = {
            let mut hs: Vec<HopOutput> = (0..start).map(|m| hop(m, quiet_power(n))).collect();
            hs.extend((start..start + 200).map(|m| hop(m, strong_on(n, 200))));
            hs
        };
        let run = |full_band: bool| -> Vec<DecoderEvent> {
            let mut tm = trusted_band_manager(n);
            if full_band {
                // Covers the full Nyquist: the setter's documented no-op
                // arm, and exactly what a boundary-holding source whose
                // band happens to span everything would report.
                tm.set_trusted_band_hz(-24_000.0, 24_000.0);
            }
            tm.process_hops(&hops, |m| m)
        };
        assert_eq!(run(true), run(false));
    }

    /// MAN-196: boundary granularity is the channel centre, with no
    /// margin channel either side (the crash live set's +1-channel margin
    /// exists for quartile judgment, a different purpose). Channel 231's
    /// centre (231 * 93.75 = 21 656.25 Hz) is the last inside the
    /// 21 724.8 Hz boundary; channel 232's (21 750.0 Hz) is the first
    /// outside. Channels 232-255 per side (24 of 256) are conceded.
    #[test]
    fn boundary_granularity_is_the_channel_centre() {
        let trusted = manta_dsp::decimate::TRUSTED_HALF_BAND_FRACTION * 48_000.0;
        let start = 250u64 * 15;
        for (k, inside) in [(230usize, true), (231usize, true), (232usize, false)] {
            let mut tm = trusted_band_manager(512);
            feed_warmup(&mut tm, 512);
            tm.set_trusted_band_hz(-trusted, trusted);
            for m in start..start + 60 {
                tm.step_hop(&hop(m, strong_on(512, k)), m);
            }
            assert_eq!(
                tm.tracks.is_empty(),
                !inside,
                "channel {k} (centre {} Hz) vs boundary {trusted} Hz",
                k as f64 * 93.75
            );
        }
    }

    /// MAN-122 review round 1, the exact failure the reviewer described: a
    /// steady unmodulated carrier promotes a real track and leases it a
    /// real decoder, but the demodulator never latches, so the decoder
    /// emits *nothing* -- no `TrackMeta` (withheld until `snr_2500_db()` is
    /// `Some`), no `CharDecoded`, nothing. `TrackManager` legitimately
    /// holds that track ACTIVE until the ~30 s `gc_hops` GC. Any count
    /// derived from the `DecoderEvent` stream therefore reports 0 while a
    /// decoder is genuinely running; `decoding_track_count()` reports 1.
    #[test]
    fn decoding_track_count_sees_a_promoted_track_that_has_emitted_nothing() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        let start = 250 * 15;
        let hops: Vec<HopOutput> = (start..start + 120)
            .map(|m| hop(m, power.clone()))
            .collect();
        let events = tm.process_hops(&hops, |m| m);

        // `TrackPromoted` is a state-machine event `process_hops` emits for
        // `doctor()`'s NoSignal check (2026-09-09 decision doc), NOT decoder
        // output -- the point here is that the *decoder* produced nothing.
        let decoded: Vec<&DecoderEvent> = events
            .iter()
            .filter(|e| !matches!(e, DecoderEvent::TrackPromoted { .. }))
            .collect();
        assert!(
            decoded.is_empty(),
            "an unmodulated carrier must not decode anything -- got {decoded:?}"
        );
        assert_eq!(
            tm.decoding_track_count(),
            1,
            "the promoted track holds a leased decoder and must be counted \
             even though its decoder has emitted no event"
        );
        // The distinction this method exists for: `active_track_count()`
        // is a different question (every entry, CANDIDATEs included) and
        // keeps its own meaning for soak_metrics.
        assert!(tm.active_track_count() >= tm.decoding_track_count());
    }

    #[test]
    fn decoding_track_count_excludes_unpromoted_candidates() {
        let cfg = DetectorConfig {
            confirm_hops: 10_000, // nothing promotes within this test
            ..DetectorConfig::default()
        };
        let mut tm = TrackManager::new(64, 96_000.0, 14_000_000.0, cfg, DecodeConfig::default());
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        for m in (250 * 15)..(250 * 15 + 60) {
            tm.step_hop(&hop(m, power.clone()), m);
        }
        assert_eq!(tm.active_track_count(), 1, "a CANDIDATE exists");
        assert_eq!(
            tm.decoding_track_count(),
            0,
            "a CANDIDATE has leased no decoder and nothing is decoding it"
        );
    }

    /// `step_hop` itself must return a `TrackPromoted` event at the exact
    /// hop it promotes -- `manta_engine::doctor()`'s NoSignal check
    /// (2026-09-09) depends on this being real, ground-truth signal, not
    /// just an internal state-machine transition nothing outside
    /// `TrackManager` ever observes.
    // ---- MAN-324: live-state accessors ----

    #[test]
    fn channel_levels_cover_every_channel_in_ascending_frequency() {
        let fs = 96_000.0;
        let center = 14_000_000.0;
        let ch = manta_dsp::channelizer::Channelizer::new(fs, center).unwrap();
        let n = ch.n_channels();
        let mut tm = TrackManager::new(
            n,
            fs,
            center,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        let levels = tm.take_channel_levels();
        assert_eq!(levels.len(), n);
        for w in levels.windows(2) {
            assert!((w[1].freq_hz - w[0].freq_hz - 93.75).abs() < 1e-6, "{w:?}");
        }
        let mut expected: Vec<f64> = (0..n).map(|k| ch.channel_freq_hz(k)).collect();
        expected.sort_by(f64::total_cmp);
        for (l, e) in levels.iter().zip(&expected) {
            assert!((l.freq_hz - e).abs() < 1e-6);
            assert!(!l.occupied, "occupancy is off by default");
        }
    }

    /// Codex P2 on #281: an audio or KiwiSDR source delivers RF only inside
    /// its passband; band state must not report the rest of the
    /// channelizer span.
    #[test]
    fn channel_levels_cover_only_the_source_rf_passband() {
        let fs = 48_000.0;
        let center = 14_000_000.0;
        let n = manta_dsp::channelizer::Channelizer::new(fs, center)
            .unwrap()
            .n_channels();
        let mut tm = TrackManager::new(
            n,
            fs,
            center,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.set_rf_passband_hz(300.0, 2700.0);
        let levels = tm.take_channel_levels();
        assert!(!levels.is_empty());
        for l in &levels {
            let off = l.freq_hz - center;
            assert!((300.0..=2700.0).contains(&off), "{l:?}");
        }
        // ~2400 Hz of passband at 93.75 Hz spacing.
        assert!((25..=27).contains(&levels.len()), "{}", levels.len());
        tm.set_rf_passband_hz(-fs / 2.0, fs / 2.0);
        assert_eq!(
            tm.take_channel_levels().len(),
            n,
            "full band: every channel"
        );
    }

    #[test]
    fn occupancy_window_reports_a_channel_that_rose_once_then_resets() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.enable_occupancy_window();
        feed_warmup(&mut tm, 64);
        tm.take_channel_levels();
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(30.0 / 10.0);
        let m0 = 250 * 15;
        // A short burst (smoothed power must cross on_snr_db once).
        for m in m0..(m0 + 30) {
            tm.step_hop(&hop(m, power.clone()), m);
        }
        for m in (m0 + 30)..(m0 + 400) {
            tm.step_hop(&hop(m, quiet_power(64)), m);
        }
        let levels = tm.take_channel_levels();
        let occupied: Vec<usize> = levels
            .iter()
            .enumerate()
            .filter(|(_, l)| l.occupied)
            .map(|(i, _)| i)
            .collect();
        let k10_freq = 14_000_000.0 + wrapped_channel_offset(10, 64) * 1500.0;
        assert!(
            levels
                .iter()
                .any(|l| l.occupied && (l.freq_hz - k10_freq).abs() < 1e-6),
            "{occupied:?}"
        );
        for m in (m0 + 400)..(m0 + 800) {
            tm.step_hop(&hop(m, quiet_power(64)), m);
        }
        assert!(tm.take_channel_levels().iter().all(|l| !l.occupied));
    }

    #[test]
    fn occupancy_tracking_never_changes_events() {
        let run = |occupancy: bool| {
            let mut tm = TrackManager::new(
                64,
                96_000.0,
                14_000_000.0,
                DetectorConfig::default(),
                DecodeConfig::default(),
            );
            if occupancy {
                tm.enable_occupancy_window();
            }
            let mut out = Vec::new();
            for m in 0..(250 * 15 + 2_000) {
                let mut power = quiet_power(64);
                if m >= 250 * 15 && (m / 40) % 2 == 0 {
                    power[10] = 1e-9 * 10f32.powf(25.0 / 10.0);
                }
                let (closed, promoted, flush) = tm.step_hop(&hop(m, power), m);
                out.push(format!("{closed:?}{promoted:?}{flush:?}"));
            }
            out.push(format!("{:?}", tm.finish()));
            out
        };
        assert_eq!(run(false), run(true));
    }

    #[test]
    fn decoding_track_freqs_lists_only_tracks_holding_a_decoder() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, 64);
        assert!(tm.decoding_track_freqs_hz().is_empty());
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        let mut m = 250 * 15;
        let mut saw_candidate = false;
        while tm.decoding_track_count() == 0 && m < 250 * 15 + 400 {
            tm.step_hop(&hop(m, power.clone()), m);
            if tm.active_track_count() > tm.decoding_track_count() {
                // A CANDIDATE holds no decoder yet.
                saw_candidate = true;
                assert!(tm.decoding_track_freqs_hz().is_empty());
            }
            m += 1;
        }
        assert!(saw_candidate);
        let freqs = tm.decoding_track_freqs_hz();
        assert_eq!(freqs.len(), tm.decoding_track_count());
        assert_eq!(freqs.len(), 1);
        let k10_freq = 14_000_000.0 + wrapped_channel_offset(10, 64) * 1500.0;
        assert!((freqs[0] - k10_freq).abs() < 1500.0, "{freqs:?}");
    }

    #[test]
    fn step_hop_emits_track_promoted_at_the_promotion_hop() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        let mut saw_promotion = false;
        for m in (250 * 15)..(250 * 15 + 60) {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            if promoted
                .iter()
                .any(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
            {
                saw_promotion = true;
                break;
            }
        }
        assert!(
            saw_promotion,
            "step_hop must return a TrackPromoted event at the hop it promotes a track"
        );
    }

    use manta_dsp::channelizer::Channelizer;
    use num_complex::Complex32;

    /// MAN-202: a keyed "PARIS " stream at 20 WPM on channel 10 (dit = 22
    /// hops), one bool per hop, `len` hops long.
    fn paris_keying(len: usize) -> Vec<bool> {
        let code = |c: char| match c {
            'P' => ".--.",
            'A' => ".-",
            'R' => ".-.",
            'I' => "..",
            'S' => "...",
            _ => "",
        };
        let dit = 22;
        let mut out = Vec::new();
        while out.len() < len {
            for w in ["PARIS"] {
                for ch in w.chars() {
                    for e in code(ch).chars() {
                        let on = if e == '.' { dit } else { 3 * dit };
                        out.extend(std::iter::repeat_n(true, on));
                        out.extend(std::iter::repeat_n(false, dit));
                    }
                    out.extend(std::iter::repeat_n(false, 2 * dit));
                }
                out.extend(std::iter::repeat_n(false, 4 * dit));
            }
        }
        out.truncate(len);
        out
    }

    /// MAN-202: a warmed-up 64-channel manager and the keyed hops after
    /// warm-up, starting at hop `250 * 15`.
    fn keyed_manager(len: usize) -> (TrackManager, Vec<HopOutput>) {
        let n = 64;
        let mut tm = TrackManager::new(
            n,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, n);
        let start = 250u64 * 15;
        let hops = paris_keying(len)
            .into_iter()
            .enumerate()
            .map(|(i, on)| {
                let mut power = quiet_power(n);
                if on {
                    power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
                }
                hop(start + i as u64, power)
            })
            .collect();
        (tm, hops)
    }

    #[test]
    fn first_hop_after_gap_is_the_first_hop_holding_a_post_gap_sample() {
        let probe = Channelizer::new(96_000.0, 0.0).unwrap();
        let (hop, filter_len) = (probe.hop() as u64, probe.filter_len());
        for g in [0, 1, hop - 1, hop, 3 * hop + 5, 10_000] {
            let mut ch = Channelizer::new(96_000.0, 0.0).unwrap();
            let mut input = vec![Complex32::new(0.0, 0.0); filter_len + g as usize];
            input.push(Complex32::new(1.0, 0.0));
            input.extend(std::iter::repeat_n(Complex32::new(0.0, 0.0), filter_len));
            let first = ch
                .process(&input)
                .into_iter()
                .find(|h| h.power.iter().any(|&p| p > 0.0))
                .map(|h| h.m);
            assert_eq!(first, Some(first_hop_after_gap(g, hop)), "g = {g}");
        }
    }

    #[test]
    fn note_input_gap_applies_at_the_same_hop_whatever_the_batch_split() {
        let len = 6_000;
        let gap_at = 250u64 * 15 + 4_000;
        let run = |split: Option<u64>| {
            let (mut tm, hops) = keyed_manager(len);
            tm.note_input_gap(gap_at);
            let mut events = Vec::new();
            let at = split.map_or(hops.len(), |s| hops.iter().position(|h| h.m == s).unwrap());
            for batch in [&hops[..at], &hops[at..]] {
                events.extend(tm.process_hops(batch, |m| m * 256));
            }
            let epoch = tm.continuity_epoch();
            let decoders: Vec<u32> = tm
                .tracks
                .values()
                .filter_map(|t| t.decoder.as_ref().map(|d| d.continuity_epoch()))
                .collect();
            (skeleton_of(&events), epoch, decoders)
        };
        let (whole, epoch, decoders) = run(None);
        assert!(whole.iter().any(|e| e.starts_with('C')), "{whole:?}");
        assert!(
            !whole.iter().any(|e| e.starts_with('X')),
            "the gap closed a track"
        );
        assert_eq!(epoch, 1);
        assert_eq!(decoders, vec![1], "one track, its decoder invalidated once");
        for split in [gap_at - 1, gap_at, gap_at + 1] {
            assert_eq!(run(Some(split)).0, whole, "split at {split}");
        }
    }

    /// `TrackPromoted`, `CharDecoded`, `WordBoundary` and `TrackClosed`, in
    /// order, as `crates/manta-engine/tests/support/man202.rs` reads them.
    fn skeleton_of(events: &[DecoderEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::TrackPromoted {
                    track_id,
                    sample_ts,
                    ..
                } => Some(format!("P{track_id}@{sample_ts}")),
                DecoderEvent::CharDecoded {
                    track_id,
                    sample_ts,
                    glyph,
                    ..
                } => Some(format!("C{track_id}@{sample_ts}:{glyph:?}")),
                DecoderEvent::WordBoundary {
                    track_id,
                    sample_ts,
                    ..
                } => Some(format!("W{track_id}@{sample_ts}")),
                DecoderEvent::TrackClosed { track_id, closure } => {
                    Some(format!("X{track_id}:{closure:?}"))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_gap_pending_at_finish_is_applied_before_the_flush() {
        // The stream ends inside a dah, with a gap noted for a hop never
        // reached: the closing flush must not force that dah into a
        // character, and the gap still counts.
        let (mut tm, hops) = keyed_manager(6_000);
        let mid_dah = hops
            .windows(40)
            .rposition(|w| w.iter().all(|h| h.power[10] > 1e-8))
            .unwrap()
            + 40;
        let events = tm.process_hops(&hops[..mid_dah], |m| m * 256);
        assert!(skeleton_of(&events).iter().any(|e| e.starts_with('C')));
        let last_char_ts = events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded { sample_ts, .. } => Some(*sample_ts),
                _ => None,
            })
            .max()
            .unwrap();
        tm.note_input_gap(u64::MAX / 512);
        let flush = tm.finish();
        assert_eq!(tm.continuity_epoch(), 1);
        let dah_start_ts = hops[..mid_dah]
            .iter()
            .rev()
            .take_while(|h| h.power[10] > 1e-8)
            .last()
            .unwrap()
            .m
            * 256;
        for e in &flush {
            if let DecoderEvent::CharDecoded { sample_ts, .. } = e {
                assert!(
                    *sample_ts < dah_start_ts && *sample_ts >= last_char_ts,
                    "the flush forced a character from the dah open at the gap: {e:?}"
                );
            }
        }
    }

    #[test]
    fn a_track_with_no_decoder_and_no_queue_takes_no_gap_marker() {
        let (mut tm, hops) = keyed_manager(3_000);
        tm.process_hops(&hops[..2_000], |m| m * 256);
        let id = *tm.tracks.keys().next().unwrap();
        let t = tm.tracks.get_mut(&id).unwrap();
        t.decoder = None;
        t.pending.clear();
        t.note_input_gap(hops[2_000].m * 256);
        assert!(t.input_gaps.is_empty(), "nothing spans the gap");
    }

    #[test]
    fn input_gap_drains_the_refiners_backlog_before_resetting_it() {
        let n = 64;
        let mut tm = TrackManager::new(
            n,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig {
                refine_bw_hz: 30.0,
                ..DecodeConfig::default()
            },
        );
        let mk_hop = |m: u64, power: &Vec<f32>| {
            let x: Vec<num_complex::Complex32> = power
                .iter()
                .map(|&p| num_complex::Complex32::new(p.sqrt(), 0.0))
                .collect();
            hop_with_x(m, x)
        };
        feed_warmup(&mut tm, n);
        let mut power = quiet_power(n);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        let mut m = 250 * 15;
        loop {
            tm.step_hop(&mk_hop(m, &power), m);
            m += 1;
            if tm
                .tracks
                .values()
                .any(|t| t.state() == LifecycleState::Active)
            {
                break;
            }
        }
        let id = *tm.tracks.keys().next().unwrap();
        for _ in 0..(GROUP_DELAY_HOPS as u64 + 5) {
            tm.step_hop(&mk_hop(m, &power), m);
            m += 1;
        }
        let t = tm.tracks.get_mut(&id).unwrap();
        let backlog = t.refiner_backlog.len();
        assert!(backlog > 0, "the refiner must hold a backlog");
        let pending_before = t.pending.len();
        t.note_input_gap(m * 256);
        assert_eq!(
            t.pending.len(),
            pending_before + backlog,
            "backlog drained first"
        );
        assert!(t.refiner_backlog.is_empty());
        assert_eq!(
            t.refiner_hops_since_reset, 0,
            "refiner reset after the drain"
        );
        assert!(t.clean_hist.is_empty() && t.phase_hist.is_empty());
        assert_eq!(t.input_gaps.front(), Some(&(m * 256)));
    }

    #[test]
    fn a_gap_marker_waits_in_an_unleased_tracks_queue() {
        // A track whose decoder is not leased (MAN-313) keeps its gap
        // markers; once leased, the gap applies before the first post-gap
        // entry.
        let (mut tm, hops) = keyed_manager(3_000);
        tm.process_hops(&hops[..2_000], |m| m * 256);
        let id = *tm.tracks.keys().next().unwrap();
        let t = tm.tracks.get_mut(&id).unwrap();
        let leased = t.decoder.take().expect("the keyed track decodes");
        // A pre-gap entry still queued for the lease.
        let before = hops[1_999].m * 256;
        t.pending.push((1.0, 1.0, None, before, 20.0, 14_000_000.0));
        t.note_input_gap(hops[2_000].m * 256);
        tm.process_hops(&hops[2_000..2_500], |m| m * 256);
        let t = tm.tracks.get_mut(&id).unwrap();
        assert_eq!(t.input_gaps.len(), 1, "the marker waits for the lease");
        t.decoder = Some(leased);
        tm.process_hops(&hops[2_500..], |m| m * 256);
        let t = &tm.tracks[&id];
        assert!(t.input_gaps.is_empty());
        assert_eq!(t.decoder.as_ref().unwrap().continuity_epoch(), 1);
    }

    #[test]
    fn step_hop_reset_drains_the_refiners_backlog_into_pending() {
        // Engine-level regression test for MAN-194 Scenario 1 (the
        // ticket's own Gherkin): a mid-mark channel reassignment must not
        // silently drop the refiner's buffered-but-undelivered backlog.
        let n = 64;
        let mut tm = TrackManager::new(
            n,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig {
                refine_bw_hz: 30.0,
                ..DecodeConfig::default()
            },
        );
        // decoder_input's refine-enabled path reads hop.x[c], so every
        // hop fed to a promoted track needs real complex spectrum data,
        // not the bare `hop()` helper (empty `x`, which would panic on
        // index-out-of-bounds). Build x from power so HopOutput::power
        // matches exactly (norm_sqr of the real value p.sqrt() is p).
        let mk_hop = |m: u64, power: &Vec<f32>| {
            let x: Vec<num_complex::Complex32> = power
                .iter()
                .map(|&p| num_complex::Complex32::new(p.sqrt(), 0.0))
                .collect();
            hop_with_x(m, x)
        };
        feed_warmup(&mut tm, n);
        let mut power = quiet_power(n);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        let mut m = 250 * 15;
        loop {
            tm.step_hop(&mk_hop(m, &power), m);
            m += 1;
            if tm
                .tracks
                .values()
                .any(|t| t.state() == LifecycleState::Active)
            {
                break;
            }
        }
        let id = *tm.tracks.keys().next().unwrap();
        let d = GROUP_DELAY_HOPS as u64;
        // Run well past GROUP_DELAY_HOPS so the backlog reaches steady
        // state (exactly d entries buffered at any instant).
        for _ in 0..(d + 5) {
            tm.step_hop(&mk_hop(m, &power), m);
            m += 1;
        }
        let pending_before = tm.tracks.get(&id).unwrap().pending.len();
        tm.step_hop(&mk_hop(m, &power), m); // one more normal hop
        m += 1;
        let pending_after_normal_hop = tm.tracks.get(&id).unwrap().pending.len();
        assert_eq!(
            pending_after_normal_hop - pending_before,
            1,
            "a steady-state hop with no reset must deliver exactly one pending entry"
        );

        // Force a channel reassignment: move the strong signal to channel
        // 11 and directly set the track's live centroid EMA to force the
        // rounding-boundary crossing this same hop (isolating the reset
        // from the EMA's normal, much slower settling behavior, which this
        // test isn't about).
        let mut power2 = quiet_power(n);
        power2[11] = 1e-9 * 10f32.powf(20.0 / 10.0);
        tm.tracks.get_mut(&id).unwrap().center = 11.0;
        tm.step_hop(&mk_hop(m, &power2), m);
        let pending_after_reset_hop = tm.tracks.get(&id).unwrap().pending.len();
        assert_eq!(
            pending_after_reset_hop - pending_after_normal_hop,
            d as usize,
            "a reset hop must drain the full backlog ({d} entries), not just deliver \
             one entry and silently drop the rest"
        );
    }

    #[test]
    fn step_hop_closure_drains_the_refiners_backlog_before_finishing() {
        // MAN-194: step_hop's own closure handling (the `closed.retain`
        // closure, below) drains a closing track's refiner backlog into
        // `pending` BEFORE calling finish_decoder/finish_decoder_speed_only
        // -- if a future edit moved the drain after the flush, a real
        // buffered-but-undelivered observation would be silently discarded
        // along with the rest of the removed `Track`, exactly the bug
        // class this branch exists to fix. Uses the same withheld-final-
        // dit technique as `finish_drains_every_remaining_tracks_refiner_
        // backlog_before_flushing` above: the decoded text must genuinely
        // end in "S", not truncate to "I", which is only possible if the
        // backlog's withheld dit actually reached the decoder before the
        // flush.
        let small_cfg = cfg(); // confirm_hops=5, hang_hops=10, gc_hops=20
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            small_cfg,
            DecodeConfig::default(),
        );
        tm.spawn(10);
        let id = *tm.tracks.keys().next().unwrap();
        let env = rect_envelope_hops("PARIS", 18);
        // Withhold exactly the final dit of "S", same split point as the
        // `finish()` sibling test -- fed live via push_envelope up through
        // the second dit and its trailing gap (decoded so far: "PARI" plus
        // ".." == glyph I), with the third dit's real evidence seeded
        // directly into `refiner_backlog` below instead.
        let split = env.len() - 18;
        let mut decoder = TrackDecoder::new(id, DecodeConfig::default());
        for (i, &a) in env[..split].iter().enumerate() {
            decoder.push_envelope(a, i as u64);
        }
        {
            let track = tm.tracks.get_mut(&id).unwrap();
            // Force this track straight to ACTIVE (bypassing the
            // detector's own rise/gate confirmation machinery, which this
            // test isn't about) -- same field-level technique the
            // standalone Lifecycle tests above use.
            for _ in 1..small_cfg.confirm_hops {
                track.lifecycle.on_hop(true, false, false);
            }
            assert_eq!(
                track.state(),
                LifecycleState::Active,
                "test setup: track must be ACTIVE before driving it to closure"
            );
            // Seed the withheld final dit directly into refiner_backlog,
            // exactly the shape Track::decoder_input leaves behind
            // mid-burst (Task 1).
            for (j, &a) in env[split..].iter().enumerate() {
                track.refiner_backlog.push_back((
                    a,
                    a * a,
                    None,
                    (split + j) as u64,
                    0.0,
                    0.0,
                    false,
                ));
            }
            track.has_emitted = true;
            // Decoder deliberately NOT attached yet -- keeps the
            // intervening step_hop hops below (needed to genuinely drive
            // HangExpired through real step_hop) from queuing extra noise
            // samples into `pending` ahead of the backlog's real content,
            // which would pollute the decode timeline this test isolates.
        }

        // Real, uniform-quiet power: FloorBank/Gate both seed directly
        // from this very first hop's own sample (no warm-up needed), so
        // every hop's SNR reads ~0 dB -- `drop` (SPEC §2.3) immediately
        // and forever, exactly the sustained-drop condition step_hop's own
        // real ACTIVE -> HANG -> HangExpired path needs, with nothing
        // hand-rolled about the transition itself.
        let n = 64;
        let quiet = quiet_power(n);
        let mut m = 0u64;
        for _ in 0..(small_cfg.hang_hops - 1) {
            tm.step_hop(&hop(m, quiet.clone()), m);
            m += 1;
        }
        assert_eq!(
            tm.tracks.get(&id).unwrap().state(),
            LifecycleState::Hang,
            "test setup: track must be HANG, one hop away from HangExpired"
        );
        // Attach the decoder now, right before the closing hop -- the
        // drain this test targets happens inside THIS call, in step_hop's
        // real `closed.retain` closure.
        tm.tracks.get_mut(&id).unwrap().decoder = Some(decoder);

        let (closed, _, flush_events) = tm.step_hop(&hop(m, quiet.clone()), m);
        assert_eq!(
            closed,
            vec![(id, ClosureKind::SignalEnded)],
            "expected step_hop's own closure handling to close this track as HangExpired"
        );
        let decoded: String = flush_events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded { glyph, .. } => glyph.text_char(),
                _ => None,
            })
            .collect();
        assert!(
            decoded.ends_with('S'),
            "the backlog's final withheld dit must still reach the decoder before step_hop's \
             closure flush, so the track closes out decoding \"S\", not silently truncating to \
             \"I\" from a dropped backlog -- got decoded={decoded:?}, flush_events={flush_events:?}"
        );
    }

    #[test]
    fn finish_drains_every_remaining_tracks_refiner_backlog_before_flushing() {
        // MAN-194 Scenario 2 (EOF): TrackManager::finish must not silently
        // drop a still-open track's buffered-but-undelivered refiner
        // backlog -- decoder_input's own unit tests (Task 1) already cover
        // the underlying delay math exhaustively, so this is purely a
        // wiring check: does `finish()` actually route `refiner_backlog`
        // through the decoder before flushing?
        //
        // Deviation from the plan's original brief: that version drove a
        // constant-amplitude synthetic carrier through `step_hop` in a
        // loop and asserted a `TrackClosed` appeared in `finish()`'s
        // output. Empirically (verified by running it against both the
        // old and the new `finish()`), that never happens either way: the
        // Legacy engine's `Demod` requires >= `MIN_KEYING_RATIO` (2.0)
        // amplitude spread over its first 375-hop calibration window
        // before it ever leaves `Phase::Init` and can emit a `Run`
        // (envelope.rs); a truly constant carrier has a spread of 1.0 and
        // never calibrates, backlog drained or not, so `has_emitted`
        // never becomes true and the assertion cannot distinguish correct
        // from buggy code. Replaced with the same direct
        // decoder/backlog-seeding pattern already used by
        // `merge_converged_drains_queued_pending_samples_before_finishing`
        // just above -- real Morse envelope data (`rect_envelope_hops`),
        // fed far enough to calibrate and decode "PARI", with the final
        // letter's evidence withheld from the decoder and placed directly
        // in `refiner_backlog` instead of being pushed live.
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.spawn(10);
        let id = *tm.tracks.keys().next().unwrap();
        {
            let track = tm.tracks.get_mut(&id).unwrap();
            track.decoder = Some(TrackDecoder::new(id, DecodeConfig::default()));
            let env = rect_envelope_hops("PARIS", 18);
            // "S" is the pattern "..." (3 dits, 18 hops each, separated by
            // 1-dit gaps): withhold exactly the final dit so the decoder,
            // fed only up through the second dit and its trailing gap,
            // has seen only ".." (glyph I) -- the third dit is real
            // evidence that must still reach the decoder through the
            // backlog for the track to correctly close out as "S", not
            // silently truncate to "I".
            let split = env.len() - 18;
            let decoder = track.decoder.as_mut().unwrap();
            for (i, &a) in env[..split].iter().enumerate() {
                decoder.push_envelope(a, i as u64);
            }
            // MAN-194: seed `refiner_backlog` directly with the withheld
            // tail, exactly the shape `Track::decoder_input` leaves behind
            // mid-burst (Task 1) -- `(amp, raw_power, spectral_ref_power,
            // sample_ts)` entries -- rather than routing it through
            // `decoder_input` itself (already covered by Task 1's own
            // exhaustive unit tests).
            for (j, &a) in env[split..].iter().enumerate() {
                track.refiner_backlog.push_back((
                    a,
                    a * a,
                    None,
                    (split + j) as u64,
                    0.0,
                    0.0,
                    false,
                ));
            }
            track.has_emitted = true;
        }
        let backlog_len = tm.tracks.get(&id).unwrap().refiner_backlog.len();
        assert_eq!(
            backlog_len, 18,
            "sanity check: the track must have a full backlog of undelivered hops before EOF"
        );

        let events = tm.finish();
        assert!(
            tm.tracks.is_empty(),
            "finish() must still clear all tracks after draining"
        );
        let decoded: String = events
            .iter()
            .filter(|e| event_track_id(e) == id)
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded { glyph, .. } => glyph.text_char(),
                _ => None,
            })
            .collect();
        assert!(
            decoded.ends_with('S'),
            "the backlog's final withheld dit must still reach the decoder so the \
             track closes out decoding \"S\", not silently truncate to \"I\" from \
             a dropped backlog -- got decoded={decoded:?}, events={events:?}"
        );
    }

    /// MAN-210 (Codex review, PR #303): V51 -- the CLI-level golden gate in
    /// `manta-cli`'s `golden_v7_v9_v10.rs` -- proves the refine-enabled path
    /// runs end-to-end, but the JSON report it asserts on cannot pin the
    /// MAN-194 drain protocols themselves: measured on this exact scene, the
    /// end-of-stream backlog is trailing silence (the last keyed character
    /// closes ~0.24 s before EOF), and a backlog dropped at a reset or at
    /// EOF costs at most ~6 x `GROUP_DELAY_HOPS` hops of envelope, inside
    /// V51's CER bar -- so a regression that drops `refiner_backlog` at a
    /// channel reset or at EOF would leave V51 green. This test closes that
    /// gap one layer down, where the drains are directly observable: the
    /// real V9 drift scene (the exact `render_v9_drift` fixture V51
    /// decodes) through the real channelizer and `TrackManager`, refiner
    /// on, one hop per `process_hops` call:
    ///
    /// - the drift's channel crossing really resets the refiner mid-scene
    ///   with hops still held at the moment of the reset (the reset-drain
    ///   path runs with real work to do);
    /// - delivery is exactly-once: after every hop, the refined run's
    ///   delivered-plus-held hops (decoder `hop_count` + `pending` +
    ///   `refiner_backlog`) equal the refine-off control run's -- a
    ///   backlog dropped or duplicated at ANY reset diverges here and
    ///   never recovers;
    /// - a non-empty backlog is still held when the stream ends (the
    ///   end-of-stream drain has real work; its delivery wiring into the
    ///   decoder is pinned by
    ///   `finish_drains_every_remaining_tracks_refiner_backlog_before_flushing`
    ///   above).
    #[test]
    fn real_drift_scene_drains_refiner_backlog_at_resets_and_eof() {
        // Per-hop drain state of the decoding track: (delivered decoder
        // hop_count, queued pending, held refiner_backlog, refiner
        // channel) -- `None` while no track is promoted.
        type Snap = Option<(u64, usize, usize, Option<usize>)>;
        let spec = manta_testkit::vectors::v9();
        let rendered = manta_testkit::vectors::render_v9_drift(&spec).unwrap();

        // Decode the scene once at `refine_bw_hz`, hop by hop, snapshotting
        // after every `process_hops`.
        let run = |refine_bw_hz: f32| -> Vec<Snap> {
            let mut ch =
                manta_dsp::channelizer::Channelizer::new(spec.fs, spec.center_freq_hz).unwrap();
            let hop = ch.hop() as u64;
            let pad_hops = (ch.filter_len() as u64).div_ceil(hop);
            let mut padded = vec![num_complex::Complex32::new(0.0, 0.0); ch.filter_len()];
            padded.extend_from_slice(&rendered.samples);
            let decode = DecodeConfig {
                refine_bw_hz,
                ..DecodeConfig::default()
            };
            let mut tm = TrackManager::new(
                ch.n_channels(),
                spec.fs,
                spec.center_freq_hz,
                DetectorConfig::default(),
                decode,
            );
            tm.skip_preroll_hops(pad_hops);
            let mut snaps = Vec::new();
            for chunk in padded.chunks(hop as usize) {
                let hops = ch.process(chunk);
                tm.process_hops(&hops, |m| m.saturating_sub(pad_hops) * hop);
                let decoding = tm.tracks.values().filter(|t| t.decoder.is_some()).count();
                assert!(
                    decoding <= 1,
                    "V9 is a single-signal scene: at most one decoding track"
                );
                snaps.push(tm.tracks.values().find_map(|t| {
                    t.decoder.as_ref().map(|d| {
                        (
                            d.hop_count(),
                            t.pending.len(),
                            t.refiner_backlog.len(),
                            t.refiner_channel,
                        )
                    })
                }));
            }
            let backlog_at_eof = snaps
                .last()
                .and_then(|s| s.map(|(_, _, b, _)| b))
                .unwrap_or(0);
            if refine_bw_hz > 0.0 {
                assert!(
                    backlog_at_eof > 0,
                    "sanity: at EOF the refiner must still hold hops for the EOF drain"
                );
            } else {
                assert_eq!(
                    backlog_at_eof, 0,
                    "sanity: refine-off never holds a backlog"
                );
            }
            tm.finish();
            assert!(tm.tracks.is_empty(), "finish() must clear all tracks");
            snaps
        };

        let refined = run(30.0);
        let control = run(0.0);
        assert_eq!(refined.len(), control.len());

        // Promotion parity: both decodes promote their decoding track at
        // the same hop, and it stays live to EOF in both (V9 never closes
        // mid-scene), so the per-hop comparison below is like-for-like.
        let promote_at = |v: &[Snap]| v.iter().position(Option::is_some).expect("no promotion");
        assert_eq!(promote_at(&refined), promote_at(&control));
        for (i, (r, c)) in refined.iter().zip(&control).enumerate() {
            assert_eq!(
                r.is_some(),
                c.is_some(),
                "hop {i}: track lifetime must not depend on refine_bw_hz"
            );
        }

        // Reset drain: the refined run's refiner channel must change
        // mid-scene with hops still held at the moment of the change --
        // V9's +50 Hz/min drift crossing the channel grid, firing
        // `decoder_input`'s reset-drain branch through the real
        // channelizer with a real backlog to deliver.
        let resets_with_backlog = refined
            .windows(2)
            .filter(|w| match (w[0], w[1]) {
                (Some((_, _, held, prev_ch)), Some((_, _, _, ch))) => prev_ch != ch && held > 0,
                _ => false,
            })
            .count();
        assert!(
            resets_with_backlog >= 1,
            "the drift's channel crossing must reset the refiner with a \
             non-empty backlog at least once mid-scene"
        );
        // The control never engages the refiner at all.
        assert!(control.iter().all(|s| s
            .map(|(_, _, backlog, ch)| backlog == 0 && ch.is_none())
            .unwrap_or(true)));

        // Exactly-once delivery: the refiner may delay hops
        // (GROUP_DELAY_HOPS) and re-issue them at raw quality on a drain,
        // but every hop the refine-off decode delivers must be delivered
        // exactly once refine-on too -- nothing dropped at a reset drain,
        // nothing duplicated by a double drain.
        for (i, (r, c)) in refined.iter().zip(&control).enumerate() {
            let (Some((rh, rp, rb, _)), Some((ch, cp, _, _))) = (r, c) else {
                continue;
            };
            assert_eq!(
                rh + *rp as u64 + *rb as u64,
                ch + *cp as u64,
                "hop {i}: delivered ({rh}) + pending ({rp}) + backlog ({rb}) \
                 must equal the refine-off decode's deliveries ({ch} + {cp}): the \
                 refiner must deliver every held hop exactly once"
            );
        }
    }

    /// Regression, MAN-171: a channel that stays `rise`-true forever (a
    /// stationary, never-decoding interferer -- confirmed live as a real
    /// ~8kHz-spaced SDR/USB clock-harmonic comb on RSP1B hardware) must not
    /// spawn a fresh CANDIDATE the instant its previous track closes
    /// `Silent`. Without `silent_respawn_cooldown_hops`, `rise[k]` never
    /// clearing is exactly what let such a channel spawn/promote/run
    /// `gc_hops` with zero decoded characters/close `Silent`/immediately
    /// re-spawn, forever, for the life of the process (measured live: 53%
    /// of all `TrackPromoted` events over a real 90 s capture landed on
    /// this exact grid, most points promoting 2-3 times).
    #[test]
    fn silent_close_starts_a_respawn_cooldown_on_that_channel() {
        let n = 64;
        let mut tm = TrackManager::new(
            n,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, n);
        let mut power = quiet_power(n);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0); // +20 dB above floor, never decoded (no process_hops/drain_pool call)

        let mut m = 250u64 * 15;
        let mut promotions = 0u32;
        let mut saw_close = false;
        // Run well past a full promote -> gc_hops(11250) Silent-close cycle,
        // driving step_hop directly (bypassing process_hops/drain_pool, so
        // no char is ever decoded -- the same "never produces real content"
        // signature a stationary artifact has). A never-decoding track's
        // `has_emitted` stays false forever, so `step_hop`'s own `closed`
        // return value (MAN-19-filtered on `has_emitted`) never surfaces
        // this closure -- `tracks.len()` dropping back to 0 is the only
        // reliable signal here.
        for _ in 0..12_000 {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            promotions += promoted
                .iter()
                .filter(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
                .count() as u32;
            m += 1;
            if promotions > 0 && tm.tracks.is_empty() {
                saw_close = true;
                break;
            }
        }
        assert_eq!(
            promotions, 1,
            "expected exactly one promotion before the Silent close"
        );
        assert!(
            saw_close,
            "expected the track to close (Silent) within the run window"
        );
        assert_eq!(tm.tracks.len(), 0, "the closed track must be gone");

        // Immediately after the close, the channel is STILL rise-true --
        // without the cooldown fix this respawns and promotes again inside
        // a handful of hops (confirm_hops=19). It must not.
        for _ in 0..30 {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            assert!(
                promoted.is_empty(),
                "channel 10 re-promoted at hop {m}, only {} hops after its Silent close -- \
                 the post-Silent respawn cooldown did not hold",
                m - (250 * 15)
            );
            m += 1;
        }

        // Once the cooldown (silent_respawn_cooldown_hops = gc_hops =
        // 11250) has fully elapsed, the channel must be allowed to spawn
        // again -- this is a rate limit, not a permanent denylist.
        let mut repromoted = false;
        for _ in 0..(11_250 + 150) {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            if promoted
                .iter()
                .any(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
            {
                repromoted = true;
                break;
            }
            m += 1;
        }
        assert!(
            repromoted,
            "channel 10 never re-promoted even after the full cooldown window elapsed"
        );
    }

    /// Regression, MAN-171 (Codex review, PR #174 round 4): `CloseReason::
    /// Silent` does not prove the RF signal actually ended -- a real, weak/
    /// marginal signal can close Silent (30s with no decoded character)
    /// while still genuinely present, or shortly before it actually ends.
    /// The respawn cooldown must not keep blocking a genuinely *different*
    /// station that shows up on the same channel once the old signal's own
    /// `rise` has dropped -- that drop is the real observed RF gap the
    /// cooldown's persistent-artifact rationale depends on. Only a channel
    /// whose `rise` never drops (a true stationary artifact) should still
    /// be blocked for the full cooldown window (covered by the sibling
    /// test above).
    #[test]
    fn respawn_cooldown_clears_once_the_channel_actually_goes_quiet() {
        let n = 64;
        let mut tm = TrackManager::new(
            n,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, n);
        let mut power = quiet_power(n);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0); // +20 dB above floor, never decoded

        let mut m = 250u64 * 15;
        let mut promotions = 0u32;
        for _ in 0..12_000 {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            promotions += promoted
                .iter()
                .filter(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
                .count() as u32;
            m += 1;
            if promotions > 0 && tm.tracks.is_empty() {
                break;
            }
        }
        assert_eq!(
            promotions, 1,
            "expected exactly one promotion before the Silent close"
        );
        assert_eq!(tm.tracks.len(), 0, "the closed track must be gone");

        // The old signal genuinely ends -- channel 10 goes quiet, `rise`
        // drops. A few hops is enough for the gate's EMA to settle below
        // threshold given the +20 dB jump.
        let quiet = quiet_power(n);
        for _ in 0..40 {
            tm.step_hop(&hop(m, quiet.clone()), m);
            m += 1;
        }

        // A genuinely different station now starts on the same channel,
        // well within what would still be the flat cooldown window (30s =
        // 11250 hops) -- it must be allowed to promote normally, not be
        // silently suppressed by a cooldown that no longer applies.
        let mut repromoted = false;
        for _ in 0..60 {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            if promoted
                .iter()
                .any(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
            {
                repromoted = true;
                break;
            }
            m += 1;
        }
        assert!(
            repromoted,
            "a new signal on channel 10 was suppressed by a stale cooldown after the old \
             signal's rise genuinely dropped -- the cooldown must clear on a real RF gap"
        );
    }

    /// Regression, MAN-197: a spawn candidate's prospective 3-channel
    /// ownership window must not intersect any channel still serving a
    /// post-`Silent` cooldown. Arming (`step_hop`'s Silent-close retain)
    /// and living (`Track::owned`/`select_channel`) are window-granularity
    /// operations, but the spawn gate checked only the birth channel -- so
    /// after a birdie on channel 10 closed Silent (arming {9,10,11}) and the
    /// round-4 per-channel clear released 9 and 11 (their own `rise` was
    /// false), a candidate born on 9 passed the gate and absorbed still-
    /// cooling channel 10 via `select_channel`'s max-power rule, tracking
    /// the birdie for a full illegitimate promote/decode cycle inside the
    /// cooldown window. Measured pre-fix: spawn at hop 15050 while channel
    /// 10's cooldown was armed until 26282.
    #[test]
    fn neighbour_spawn_cannot_absorb_a_cooling_down_channel() {
        let n = 64;
        let mut tm = TrackManager::new(
            n,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, n);
        let mut power = quiet_power(n);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0); // birdie: +20 dB, never decodes

        // One full promote -> gc_hops Silent-close cycle, driving step_hop
        // directly so no character is ever decoded (same harness as the
        // sibling MAN-171 tests).
        let mut m = 250u64 * 15;
        let mut promotions = 0u32;
        for _ in 0..12_000 {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            promotions += promoted
                .iter()
                .filter(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
                .count() as u32;
            m += 1;
            if promotions > 0 && tm.tracks.is_empty() {
                break;
            }
        }
        assert_eq!(
            promotions, 1,
            "expected exactly one promotion before the Silent close"
        );
        assert_eq!(tm.tracks.len(), 0, "the closed track must be gone");

        // One more hop: 9/11 cooldowns clear (own rise false), 10 stays armed.
        tm.step_hop(&hop(m, power.clone()), m);
        m += 1;
        assert!(
            tm.channel_cooling_down(10),
            "channel 10 must still be cooling down"
        );
        let until = tm.channel_cooldown_until[10];

        // A strong new signal appears on channel 9 (strong enough to be a
        // local peak against the birdie). Its prospective window {8,9,10}
        // intersects the cooling channel, so no track may spawn before
        // expiry. NOTE: `step_hop` increments hop_counter before the spawn
        // scan, so the gate sees the cooldown expired on calls with
        // m + 1 >= until -- stop one hop short.
        let mut neighbour = power.clone();
        neighbour[9] = 1e-9 * 10f32.powf(30.0 / 10.0);
        while m + 1 < until {
            tm.step_hop(&hop(m, neighbour.clone()), m);
            m += 1;
            assert!(
                tm.tracks.is_empty(),
                "MAN-197: a candidate spawned on channel 9 at hop {m} while channel 10's \
                 cooldown (until {until}) was still armed"
            );
        }
        // Rate limit, not denylist: once the cooldown expires the channel-9
        // signal must be allowed to spawn and promote.
        let mut repromoted = false;
        for _ in 0..300 {
            let (_, promoted, _) = tm.step_hop(&hop(m, neighbour.clone()), m);
            m += 1;
            if promoted
                .iter()
                .any(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
            {
                repromoted = true;
                break;
            }
        }
        assert!(
            repromoted,
            "channel 9 never promoted even after channel 10's cooldown expired"
        );
    }

    /// Regression, MAN-197 (Codex review, PR #301): the respawn cooldown
    /// must also police a *live* track's input selection, not just the
    /// birth-time window. A candidate born two bins away from the cooling
    /// channel passes `spawn_window_cooling_down` legitimately (its
    /// prospective window does not intersect the cooldown), but a stronger
    /// signal on the intervening bin drags `center` across the rounding
    /// boundary via `update_centroid` until `Track::owned` expands to
    /// include the cooling birdie channel -- and once the intervening
    /// signal ends, `select_channel`'s max-power rule feeds the decoder
    /// from the birdie for a whole extra illegitimate GC cycle inside the
    /// cooldown window, exactly the absorption the spawn gate closed.
    #[test]
    fn drifting_track_cannot_take_input_from_a_cooling_down_channel() {
        let n = 64;
        let mut tm = TrackManager::new(
            n,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, n);
        let mut power = quiet_power(n);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0); // birdie: +20 dB, never decodes

        // Phase A: one promote -> gc_hops Silent-close cycle on the birdie,
        // arming the {9,10,11} cooldown (same harness as the sibling test).
        let mut m = 250u64 * 15;
        let mut promotions = 0u32;
        for _ in 0..12_000 {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            promotions += promoted
                .iter()
                .filter(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
                .count() as u32;
            m += 1;
            if promotions > 0 && tm.tracks.is_empty() {
                break;
            }
        }
        assert_eq!(
            promotions, 1,
            "expected exactly one promotion before the Silent close"
        );
        assert_eq!(tm.tracks.len(), 0, "the closed track must be gone");
        // One more hop: 9/11 cooldowns clear (own rise false), 10 stays armed.
        tm.step_hop(&hop(m, power.clone()), m);
        m += 1;
        assert!(
            tm.channel_cooling_down(10),
            "channel 10 must still be cooling down"
        );
        let until = tm.channel_cooldown_until[10];

        // Phase B: a new signal on channel 8 -- two bins from the birdie, so
        // its prospective window {7,8,9} is legitimately clean and it must
        // spawn and promote (the accepted neighbour trade-off, not a bypass).
        let mut neighbour = power.clone();
        neighbour[8] = 1e-9 * 10f32.powf(30.0 / 10.0);
        let mut neighbour_promoted = false;
        for _ in 0..600 {
            let (_, promoted, _) = tm.step_hop(&hop(m, neighbour.clone()), m);
            m += 1;
            if promoted
                .iter()
                .any(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
            {
                neighbour_promoted = true;
                break;
            }
        }
        assert!(
            neighbour_promoted,
            "channel 8 never promoted (clean prospective window; it must spawn)"
        );

        // Phase C: a stronger signal on the intervening bin 9. Channel 9 is
        // owned by the channel-8 track, so it is absorbed rather than
        // spawned; `update_centroid` drags center from 8.0 toward ~8.8 until
        // `center.round() == 9` and the owned window becomes {8,9,10}.
        let mut dragging = neighbour.clone();
        dragging[9] = 1e-9 * 10f32.powf(40.0 / 10.0);
        for _ in 0..300 {
            tm.step_hop(&hop(m, dragging.clone()), m);
            m += 1;
        }
        assert_eq!(
            tm.tracks.len(),
            1,
            "the channel-8 track must still be the only live track"
        );
        let track = tm.tracks.values().next().unwrap();
        assert!(
            track.owned(n).contains(&10),
            "expected the dragged track's window to include cooling channel 10 (center {})",
            track.center
        );

        // Phase D: the real signals end; only the still-cooling birdie on
        // channel 10 remains. The track may NOT take its input from the
        // cooling channel: without enforcement it stayed ACTIVE on the
        // birdie for a whole extra gc_hops cycle; with it, the de-selected
        // track must close (HangExpired) within hang_hops.
        for _ in 0..2500 {
            tm.step_hop(&hop(m, power.clone()), m);
            m += 1;
        }
        assert!(
            tm.tracks.is_empty(),
            "MAN-197: a live track was still being driven by cooling channel 10 \
             (expected a hang close within hang_hops = 1875 hops)"
        );
        assert_eq!(
            tm.channel_cooldown_until[10], until,
            "no Silent re-arm may extend the cooldown out of an illegitimate cycle"
        );
        assert!(
            m < until,
            "test must run inside the cooldown window, not past its expiry"
        );
    }

    #[test]
    fn step_hop_populates_spectral_ref_power_instead_of_hard_coded_none() {
        // Codex review, PR #178: `pending`'s spectral_ref_power was
        // hard-coded `None` at both `decoder_input` push sites in
        // `step_hop`, so `NoiseTracker`'s SPEC v2 §2.2 spectral-
        // discounting branch (`max(N_temp, β·N_spec)`) never activated
        // for the edge-legacy/hsmm engines -- QRM/clicks weren't
        // discounted as the spec requires. `Engine::Hsmm` here (not
        // `DecodeConfig::default()`'s `Legacy`) is required for this
        // assertion to be meaningful post round-4's perf fix, which
        // correctly stops computing spectral_ref_power for Legacy.
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig {
                engine: Engine::Hsmm,
                ..DecodeConfig::default()
            },
        );
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        let mut promoted_id = None;
        for m in (250 * 15)..(250 * 15 + 60) {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            if let Some(id) = promoted.iter().find_map(|e| match e {
                DecoderEvent::TrackPromoted { track_id, .. } => Some(*track_id),
                _ => None,
            }) {
                promoted_id = Some(id);
                break;
            }
        }
        let id = promoted_id.expect("must promote a track within the loop");
        let track = tm.tracks.get(&id).unwrap();
        let (_, _, spectral_ref_power, _, _, _) = *track
            .pending
            .last()
            .expect("the promotion hop itself must have queued a pending entry");
        assert!(
            spectral_ref_power.is_some(),
            "spectral_ref_power must be populated from FloorBank, not hard-coded None"
        );
    }

    #[test]
    fn spectral_ref_power_centers_on_the_centroid_not_the_flickering_owned_channel() {
        // Codex review, PR #178 round 4: `select_channel` only ever picks
        // within the track's owned window {c-1, c, c+1} (`c =
        // round(center)`), so `k` and `c` can differ by at most one
        // channel -- but SPEC v2 §2.2's spectral reference must stay
        // centered on `c`, not wherever `k` momentarily points, or a
        // strong neighbor just inside `k`'s guard band (but outside
        // `c`'s) spuriously elevates the reference and suppresses valid
        // evidence. This reproduces Codex's own `FloorBank` probe: with
        // channels [7,8,9,13,14,15] loud (-50 dB) and everything else at
        // the -90 dB floor, c=10's neighbor set {6,7,8,12,13,14} still
        // has two quiet escapes (6, 12) and correctly reads -90 dB;
        // k=11's neighbor set {7,8,9,13,14,15} is entirely loud and would
        // (incorrectly) read -50 dB if used instead. `Engine::Hsmm` (not
        // `DecodeConfig::default()`'s `Legacy`) so round 4's perf fix
        // doesn't skip computing spectral_ref_power entirely.
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig {
                engine: Engine::Hsmm,
                ..DecodeConfig::default()
            },
        );
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        let mut promoted_id = None;
        for m in (250 * 15)..(250 * 15 + 60) {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            if let Some(id) = promoted.iter().find_map(|e| match e {
                DecoderEvent::TrackPromoted { track_id, .. } => Some(*track_id),
                _ => None,
            }) {
                promoted_id = Some(id);
                break;
            }
        }
        let id = promoted_id.expect("must promote a track within the loop");
        {
            let track = tm.tracks.get_mut(&id).unwrap();
            track.center = 10.0; // pin exactly at c=10, sidestepping interpolation drift
        }

        let floor = 1e-9f32; // -90 dB
        let loud = 1e-9 * 10f32.powf(40.0 / 10.0); // -50 dB
        let mid = 1e-9 * 10f32.powf(50.0 / 10.0); // -40 dB (channel 10)
        let strong = 1e-9 * 10f32.powf(60.0 / 10.0); // -30 dB (channel 11, the k-winner)
        let mut divergent_power = vec![floor; 64];
        for &ch in &[7usize, 8, 9, 13, 14, 15] {
            divergent_power[ch] = loud;
        }
        divergent_power[10] = mid;
        divergent_power[11] = strong; // max in owned window {9,10,11} -> k=11

        let m2 = 250 * 15 + 60;
        tm.step_hop(&hop(m2, divergent_power), m2);

        let track = tm.tracks.get(&id).unwrap();
        let (_, _, spectral_ref_power, _, _, _) = *track
            .pending
            .last()
            .expect("this hop must have queued a pending entry");
        let ref_db = 10.0 * spectral_ref_power.unwrap().log10();
        assert!(
            ref_db < -80.0,
            "spectral reference must stay centered on the centroid c=10 (correct: ~-90 dB), not \
             the flickering owned channel k=11 (buggy: ~-50 dB); got {ref_db} dB"
        );
    }

    #[test]
    fn step_hop_skips_spectral_ref_power_for_the_legacy_engine() {
        // Codex review, PR #178 round 4: `Engine::Legacy` never reads
        // `spectral_ref_power` (`push_envelope_legacy` doesn't accept
        // it), so computing `FloorBank::spectral_reference_db` (a
        // six-neighbor scan plus `log10`/`powf`) for every open Legacy
        // track on every hop was pure waste -- measured at ~225k-900k
        // unnecessary transcendental evaluations/sec at 300-1200 tracks.
        // `DecodeConfig::default()`'s engine is `Legacy`.
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        let mut promoted_id = None;
        for m in (250 * 15)..(250 * 15 + 60) {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            if let Some(id) = promoted.iter().find_map(|e| match e {
                DecoderEvent::TrackPromoted { track_id, .. } => Some(*track_id),
                _ => None,
            }) {
                promoted_id = Some(id);
                break;
            }
        }
        let id = promoted_id.expect("must promote a track within the loop");
        let track = tm.tracks.get(&id).unwrap();
        let (_, _, spectral_ref_power, _, _, _) = *track
            .pending
            .last()
            .expect("the promotion hop itself must have queued a pending entry");
        assert!(
            spectral_ref_power.is_none(),
            "the Legacy engine must never pay for computing spectral_ref_power"
        );
    }

    #[test]
    fn step_hop_skips_spectral_ref_power_when_spectral_beta_is_zero() {
        // MAN-195: `spectral_beta = 0.0` is the documented way to disable the
        // spectral discount, and `NoiseTracker::push` reduces to the `None`
        // branch when it is 0 (`max(n_temp, 0.0 * b_spec * r) == n_temp`), so
        // computing `FloorBank::spectral_reference_db` anyway is the same waste
        // class the Legacy gate above closed (PR #178 round 4).
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig {
                engine: Engine::Hsmm,
                noise: manta_decode::noise::NoiseConfig {
                    spectral_beta: 0.0,
                    ..manta_decode::noise::NoiseConfig::default()
                },
                ..DecodeConfig::default()
            },
        );
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        let mut promoted_id = None;
        for m in (250 * 15)..(250 * 15 + 60) {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            if let Some(id) = promoted.iter().find_map(|e| match e {
                DecoderEvent::TrackPromoted { track_id, .. } => Some(*track_id),
                _ => None,
            }) {
                promoted_id = Some(id);
                break;
            }
        }
        let id = promoted_id.expect("must promote a track within the loop");
        let track = tm.tracks.get(&id).unwrap();
        let (_, _, spectral_ref_power, _, _, _) = *track
            .pending
            .last()
            .expect("the promotion hop itself must have queued a pending entry");
        assert!(
            spectral_ref_power.is_none(),
            "spectral_beta = 0.0 must skip computing spectral_ref_power (MAN-195)"
        );
    }

    #[test]
    fn leakage_skirt_beside_an_owned_channel_does_not_spawn() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        for (k, db) in [(19, 30.0), (20, 40.0), (21, 30.0), (22, 15.0)] {
            power[k] = 1e-9 * 10f32.powf(db / 10.0);
        }
        let mut promotions = 0;
        for m in (250 * 15)..(250 * 15 + 400) {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            promotions += promoted.len();
        }
        assert_eq!(
            promotions, 1,
            "a falling leakage skirt must not create another track"
        );
        assert_eq!(
            tm.close_counts().merged,
            0,
            "one signal must not churn through merges"
        );
    }

    #[test]
    fn a_real_second_peak_three_channels_away_still_spawns() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            default_filter_off(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        for (k, db) in [(19, 30.0), (20, 40.0), (21, 30.0), (22, 5.0), (23, 20.0)] {
            power[k] = 1e-9 * 10f32.powf(db / 10.0);
        }
        let mut promotions = 0;
        for m in (250 * 15)..(250 * 15 + 400) {
            let (_, promoted, _) = tm.step_hop(&hop(m, power.clone()), m);
            promotions += promoted.len();
        }
        assert_eq!(
            promotions, 2,
            "an independent local maximum must still promote"
        );
    }

    #[test]
    fn adjacent_strong_channel_is_absorbed_not_a_new_track() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        power[11] = 1e-9 * 10f32.powf(15.0 / 10.0); // weaker neighbor, inside the owned window
        for m in (250 * 15)..(250 * 15 + 25) {
            tm.step_hop(&hop(m, power.clone()), m);
        }
        assert_eq!(
            tm.tracks.len(),
            1,
            "channel 11 is inside channel 10's owned window {{9,10,11}} and must be absorbed"
        );
    }

    #[test]
    fn two_well_separated_strong_channels_yield_two_tracks() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0);
        power[40] = 1e-9 * 10f32.powf(20.0 / 10.0);
        for m in (250 * 15)..(250 * 15 + 25) {
            tm.step_hop(&hop(m, power.clone()), m);
        }
        assert_eq!(tm.tracks.len(), 2);
    }

    #[test]
    fn track_cap_evicts_lowest_snr() {
        let cfg = DetectorConfig {
            track_cap: 1,
            ..DetectorConfig::default()
        };
        let mut tm = TrackManager::new(64, 96_000.0, 14_000_000.0, cfg, DecodeConfig::default());
        feed_warmup(&mut tm, 64);
        let mut power = quiet_power(64);
        power[10] = 1e-9 * 10f32.powf(20.0 / 10.0); // strong, spawns first
        for m in (250 * 15)..(250 * 15 + 25) {
            tm.step_hop(&hop(m, power.clone()), m);
        }
        assert_eq!(tm.tracks.len(), 1);
        power[40] = 1e-9 * 10f32.powf(25.0 / 10.0); // stronger second signal, over cap
        for m in (250 * 15 + 25)..(250 * 15 + 50) {
            tm.step_hop(&hop(m, power.clone()), m);
        }
        assert_eq!(
            tm.tracks.len(),
            1,
            "cap=1 must hold even with a second strong signal"
        );
        assert!(
            tm.tracks.values().next().unwrap().birth_channel == 40,
            "the lower-SNR (weaker) track must be the one evicted"
        );
        assert!(
            tm.close_counts().evicted >= 1,
            "issue #26: eviction must be counted, got {:?}",
            tm.close_counts()
        );
    }

    /// MAN-194: `evict_over_cap` must drain an evicted track's REFINER
    /// BACKLOG into `pending` before calling `finish_decoder_speed_only` --
    /// same reasoning and same discriminating technique as
    /// `merge_converged_drains_refiner_backlog_before_finishing` above: a
    /// completely fresh decoder that never saw a single hop cannot produce
    /// a `SpeedUpdate`/held-run event on its own, so non-empty
    /// `flush_events` can only mean the backlog's samples genuinely
    /// reached the decoder through `push_hop` before the flush. Capable of
    /// failing: moving the drain to after `finish_decoder_speed_only()` in
    /// `evict_over_cap` leaves `pending` empty at flush time, and the
    /// untouched fresh decoder then reports nothing.
    #[test]
    fn evict_over_cap_drains_refiner_backlog_before_finishing() {
        let det_cfg = DetectorConfig {
            track_cap: 1,
            ..DetectorConfig::default()
        };
        let mut tm =
            TrackManager::new(64, 96_000.0, 14_000_000.0, det_cfg, DecodeConfig::default());
        tm.spawn(10);
        tm.spawn(40);
        let mut ids: Vec<u32> = tm.tracks.keys().copied().collect();
        ids.sort();
        let (weak_id, strong_id) = (ids[0], ids[1]);

        {
            let weak = tm.tracks.get_mut(&weak_id).unwrap();
            weak.current_snr_db = 8.0; // lower SNR -> evicted first
            weak.decoder = Some(TrackDecoder::new(weak_id, DecodeConfig::default()));
            // Seeded directly into refiner_backlog, NOT `pending` -- see
            // the matching merge_converged test's doc comment for why this
            // is the discriminating part.
            weak.refiner_backlog = rect_envelope_hops("PARIS", 18)
                .into_iter()
                .enumerate()
                .map(|(i, a)| (a, a * a, None, i as u64, 0.0, 0.0, false))
                .collect();
            weak.has_emitted = true;
        }
        {
            let strong = tm.tracks.get_mut(&strong_id).unwrap();
            strong.current_snr_db = 18.0;
        }

        let (evicted, flush_events) = tm.evict_over_cap();
        assert_eq!(
            evicted,
            vec![(
                weak_id,
                ClosureKind::Bookkeeping {
                    survivor_track_id: None
                }
            )],
            "the lower-SNR track must be the one evicted, with no survivor to migrate to"
        );
        assert!(
            !flush_events.is_empty(),
            "evict_over_cap must drain the refiner backlog into pending through the decoder \
             before finishing -- a fresh decoder that never saw a hop cannot produce this output \
             on its own, got nothing"
        );
    }

    #[test]
    fn merge_on_an_exact_snr_tie_keeps_the_older_track() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.spawn(10);
        tm.spawn(40);
        for (id, center) in [(1, 20.4), (2, 20.8)] {
            let track = tm.tracks.get_mut(&id).unwrap();
            track.center = center;
            track.current_snr_db = 18.0;
            track.has_emitted = true;
        }
        let (closed, _) = tm.merge_converged();
        assert!(
            tm.tracks.contains_key(&1),
            "the incumbent decoder must survive an exact SNR tie"
        );
        assert!(!tm.tracks.contains_key(&2));
        assert_eq!(tm.close_counts().merged, 1);
        assert_eq!(
            closed,
            vec![(
                2,
                ClosureKind::Bookkeeping {
                    survivor_track_id: Some(1)
                }
            )]
        );
    }

    /// MAN-174 fixture: a `TrackManager` holding tracks 1..=n, each with
    /// a hand-set `(center, current_snr_db, has_emitted)`.
    fn man174_tracks(track_cap: usize, setup: &[(f64, f32, bool)]) -> TrackManager {
        let det_cfg = DetectorConfig {
            track_cap,
            ..DetectorConfig::default()
        };
        let mut tm =
            TrackManager::new(64, 96_000.0, 14_000_000.0, det_cfg, DecodeConfig::default());
        for (i, &(center, snr, emitted)) in setup.iter().enumerate() {
            tm.spawn(10 + 20 * i);
            let track = tm.tracks.get_mut(&(i as u32 + 1)).unwrap();
            track.center = center;
            track.current_snr_db = snr;
            track.has_emitted = emitted;
            // MAN-112: these closure-order fixtures represent one correlated signal.
            track.envelope = (0..150).map(|i| (i, (i % 7) as f32)).collect();
        }
        tm
    }

    fn closed_order(events: &[DecoderEvent]) -> Vec<u32> {
        events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::TrackClosed { track_id, .. } => Some(*track_id),
                _ => None,
            })
            .collect()
    }

    fn merged_into(survivor: u32) -> ClosureKind {
        ClosureKind::Bookkeeping {
            survivor_track_id: Some(survivor),
        }
    }

    /// MAN-174 finding 1: three tracks converge in one hop. Track 2 merges
    /// into track 1, then track 1 into track 3. Track 2's closure must
    /// reach consumers first, or its migrated evidence lands on track 1
    /// after track 1 has already closed.
    #[test]
    fn chained_merge_closures_are_sequenced_loser_before_survivor() {
        let mut tm = man174_tracks(
            8,
            &[(20.4, 12.0, true), (20.9, 8.0, true), (21.3, 18.0, true)],
        );
        let (closed, _) = tm.merge_converged();
        assert_eq!(closed, vec![(2, merged_into(1)), (1, merged_into(3))]);
        let events = sequence_batch(Vec::new(), closed, &std::collections::HashMap::new());
        assert_eq!(closed_order(&events), vec![2, 1]);
    }

    /// MAN-174: a survivor that also closes this batch (here
    /// `SignalEnded`) sorts after its loser; independent closures keep
    /// `track_id` order.
    #[test]
    fn a_merge_losers_closure_precedes_its_survivors_same_batch_close() {
        let closed = vec![
            (5, ClosureKind::SignalEnded),
            (2, merged_into(1)),
            (
                4,
                ClosureKind::Bookkeeping {
                    survivor_track_id: None,
                },
            ),
            (1, ClosureKind::SignalEnded),
        ];
        let events = vec![
            DecoderEvent::word_boundary(5, 100),
            DecoderEvent::word_boundary(1, 50),
        ];
        let events = sequence_batch(events, closed, &std::collections::HashMap::new());
        assert_eq!(closed_order(&events), vec![2, 1, 4, 5]);
        assert!(
            matches!(events[0], DecoderEvent::WordBoundary { track_id: 1, .. })
                && matches!(events[1], DecoderEvent::WordBoundary { track_id: 5, .. }),
            "non-closure events keep (sample_ts, track_id) order ahead of every closure: {events:?}"
        );
    }

    /// MAN-174 finding 1, end to end: real `merge_converged` output,
    /// sequenced, into a real `Validator`. Track 2's deferred Beacon must
    /// resolve at the final survivor's (track 3's) close.
    #[test]
    fn chained_merge_resolves_the_deferred_beacon_at_the_final_survivor() {
        let mut tm = man174_tracks(
            8,
            &[(20.4, 12.0, true), (20.9, 8.0, true), (21.3, 18.0, true)],
        );
        let (closed, _) = tm.merge_converged();
        let closures = sequence_batch(Vec::new(), closed, &std::collections::HashMap::new());

        let mut v = manta_spot::Validator::bundled(96_000.0);
        let meta = |track_id| DecoderEvent::TrackMeta {
            track_id,
            sample_ts: 0,
            snr_2500_db: 20.0,
            freq_hz: 14_000_000.0,
            last_char_ts: 0,
        };
        let mut events = vec![
            meta(2),
            DecoderEvent::SpeedUpdate {
                track_id: 2,
                wpm: 22.0,
            },
        ];
        let mut ts = 1_000;
        for word in ["V", "V", "V", "K5ARH"] {
            for c in word.chars() {
                events.push(DecoderEvent::char_decoded(
                    2,
                    ts,
                    manta_decode::tree::Glyph::Char(c),
                    0.95,
                ));
                ts += 100;
            }
            events.push(DecoderEvent::word_boundary(2, ts));
            ts += 100;
        }
        events.extend(closures);
        events.extend([
            meta(3),
            DecoderEvent::SpeedUpdate {
                track_id: 3,
                wpm: 25.0,
            },
            DecoderEvent::TrackClosed {
                track_id: 3,
                closure: ClosureKind::SignalEnded,
            },
        ]);
        let spots: Vec<_> = events.iter().flat_map(|e| v.ingest(e)).collect();
        assert_eq!(spots.len(), 1, "got {spots:?}");
        assert_eq!(spots[0].callsign, "K5ARH");
        assert_eq!(spots[0].spot_type, manta_spot::SpotType::Beacon);
    }

    /// MAN-174 finding 1b: track 1 merges into track 2, which has emitted
    /// nothing. Track 2 is now named to consumers, so when it later merges
    /// into track 3 it must get its own `TrackClosed`.
    #[test]
    fn a_never_emitted_merge_survivor_gets_its_own_closure_when_it_merges() {
        let mut tm = man174_tracks(
            8,
            &[(20.4, 8.0, true), (20.9, 12.0, false), (40.0, 18.0, false)],
        );
        let (closed, _) = tm.merge_converged();
        assert_eq!(closed, vec![(1, merged_into(2))]);
        tm.tracks.get_mut(&3).unwrap().center = 21.3;
        let (closed, _) = tm.merge_converged();
        assert_eq!(closed, vec![(2, merged_into(3))]);
    }

    /// MAN-174 finding 1b, eviction path: the never-emitted survivor of a
    /// merge is evicted, and still owes its `TrackClosed`.
    #[test]
    fn a_never_emitted_merge_survivor_gets_its_own_closure_when_evicted() {
        let mut tm = man174_tracks(
            1,
            &[(20.4, 8.0, true), (20.9, 12.0, false), (40.0, 18.0, false)],
        );
        let (closed, _) = tm.merge_converged();
        assert_eq!(closed, vec![(1, merged_into(2))]);
        let (evicted, _) = tm.evict_over_cap();
        assert_eq!(
            evicted,
            vec![(
                2,
                ClosureKind::Bookkeeping {
                    survivor_track_id: None
                }
            )]
        );
    }

    #[test]
    fn merge_closes_the_lower_snr_track_when_centers_converge() {
        // SPEC §2.5: "Two tracks whose centers converge within 1.0 channel
        // (interference or drift-collision) are merged: the lower-SNR
        // track is CLOSED with reason `merged`."
        //
        // A full step_hop-driven simulation (spawn two well-separated
        // tracks, then walk one track's selected channel toward the other
        // hop by hop via the real select_channel/update_centroid path) was
        // tried first and found impractical: `Track::owned`'s +/-1-channel
        // ownership window and the 1.0-channel merge threshold are
        // numerically coincident, so by the time a walked track's center is
        // within 1.0 of the target's, its *own owned window already
        // contains the target's channel* (the window flips half a channel
        // *before* the merge threshold fires). `select_channel` then picks
        // the stronger track's peak channel for *both* tracks, so their
        // `current_snr_db` reads become exactly, bit-for-bit tied at the
        // moment of merge, and the actual survivor is decided by BTreeMap
        // id order, not SNR -- and the stronger signal reliably reaches its
        // rise threshold (and so spawns, and gets its id) first, which is
        // the id the old tie-break closed (fixed by MAN-172). Confirmed across
        // several parameter choices while developing this test; not a
        // tautology to route around, a real property of this design when
        // two tracks are driven onto the *same physical channel*.
        //
        // So this test exercises `merge_converged` directly, against real
        // `Track` state built the normal way (`TrackManager::spawn`, same
        // constructor path `step_hop` itself uses), with `center` then set
        // by hand to the converged pair `update_centroid` would eventually
        // produce over many hops of real (non-colliding) drift -- e.g. two
        // signals converging from opposite directions without yet sharing a
        // channel. This isolates and directly verifies the SPEC §2.5
        // "converge -> merge -> lower SNR closes" logic without depending
        // on gate/floor EMA timing or the window-overlap collision above.
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.spawn(10);
        tm.spawn(40); // any two non-adjacent channels; overwritten below
        assert_eq!(
            tm.tracks.len(),
            2,
            "two spawns on non-adjacent channels must yield two tracks"
        );

        let mut ids: Vec<u32> = tm.tracks.keys().copied().collect();
        ids.sort();
        let (weak_id, strong_id) = (ids[0], ids[1]);
        {
            let weak = tm.tracks.get_mut(&weak_id).unwrap();
            weak.center = 20.4;
            weak.current_snr_db = 8.0;
        }
        {
            let strong = tm.tracks.get_mut(&strong_id).unwrap();
            strong.center = 20.8; // MAN-112: inside unconditional 0.5-channel merge radius.
            strong.current_snr_db = 18.0;
        }

        tm.merge_converged();

        assert_eq!(
            tm.tracks.len(),
            1,
            "converged centers (within 1.0 channel) must merge to a single track (SPEC §2.5)"
        );
        let survivor = tm.tracks.values().next().unwrap();
        assert_eq!(
            survivor.current_snr_db, 18.0,
            "the higher-SNR track must survive; the lower-SNR one must be closed"
        );
        assert_eq!(survivor.center, 20.8);
        assert_eq!(
            tm.close_counts().merged,
            1,
            "issue #26: merge must be counted"
        );
    }

    /// MAN-115: hops below `skip_preroll_hops`' bound are the zero-padding
    /// pre-roll. They must not count toward `warmup_hops` nor reach the
    /// floor: a -200 dB all-zero window would otherwise become the young
    /// ring's lower quartile.
    #[test]
    fn preroll_hops_do_not_advance_hop_counter_or_floor() {
        let n = 64;
        let mut tm = TrackManager::new(
            n,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.skip_preroll_hops(32);
        let zeros: Vec<HopOutput> = (0..32).map(|m| hop(m, vec![0.0; n])).collect();
        tm.process_hops(&zeros, |m| m * 256);
        assert_eq!(
            tm.hop_counter, 0,
            "pre-roll hops must not advance hop_counter"
        );
        assert_eq!(
            tm.floor.channel_floor_db(0),
            -140.0,
            "pre-roll hops must not reach the floor"
        );
        tm.process_hops(&[hop(32, quiet_power(n))], |m| m * 256);
        assert_eq!(
            tm.hop_counter, 1,
            "the first real hop is hop 0 of the segment"
        );
        assert!(
            (tm.floor.channel_floor_db(0) - -90.0).abs() < 0.5,
            "the first real hop seeds the ring at the real -90 dB noise, got {}",
            tm.floor.channel_floor_db(0)
        );
    }

    /// MAN-73: `listen()`'s segment restart resumes id assignment from the
    /// prior segment's `next_track_id()` so ids are never reused within a
    /// session.
    #[test]
    fn resume_track_ids_from_continues_numbering() {
        use manta_dsp::channelizer::Channelizer;
        let spec = manta_testkit::vectors::v1();
        let rendered = manta_testkit::vectors::render(&spec).unwrap();
        let mut ch = Channelizer::new(spec.fs, spec.center_freq_hz).unwrap();
        let hop_samples = ch.hop() as u64;
        let mut tm = TrackManager::new(
            ch.n_channels(),
            spec.fs,
            spec.center_freq_hz,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.resume_track_ids_from(42);
        let mut all_events = Vec::new();
        for chunk in rendered.samples.chunks(4096) {
            let hops = ch.process(chunk);
            all_events.extend(tm.process_hops(&hops, |m| m * hop_samples));
        }
        all_events.extend(tm.finish());
        let first_track_meta_id = all_events
            .iter()
            .find_map(|e| match e {
                DecoderEvent::TrackMeta { track_id, .. } => Some(*track_id),
                _ => None,
            })
            .expect("V1 should produce at least one TrackMeta event");
        assert_eq!(first_track_meta_id, 42);
    }

    /// Minimal rectangular CW envelope, one amplitude sample per HOP (not
    /// per raw sample) -- mirrors `manta_decode::decoder`'s own private
    /// test helper of the same shape, duplicated here since it isn't
    /// exported across the crate boundary. Just enough to get a
    /// `TrackDecoder`'s speed tracker ready (needs 5 marks).
    /// Real inter-character gaps included (unlike a single-character
    /// helper), so earlier characters can decode live via ordinary
    /// `push_envelope` calls -- but deliberately no final trailing gap,
    /// so the LAST character's last mark element stays genuinely "open"
    /// (matches a real mid-transmission truncation, e.g. a merge/eviction
    /// landing mid-character). Round 7: this distinction between "real
    /// gaps already observed" and "still open, no gap yet" is exactly
    /// what `finish_speed_only` must respect and `finish` legitimately
    /// may not.
    fn rect_envelope_hops(text: &str, dit_hops: u32) -> Vec<f32> {
        let mut env = Vec::new();
        let mut push = |level: f32, hops: u32| {
            for _ in 0..hops {
                env.push(level);
            }
        };
        let chars: Vec<char> = text.chars().collect();
        for (ci, c) in chars.iter().enumerate() {
            let pat = manta_decode::tree::pattern_for(*c).unwrap();
            let els: Vec<char> = pat.chars().collect();
            for (ei, e) in els.iter().enumerate() {
                push(1.0, if *e == '.' { dit_hops } else { 3 * dit_hops });
                if ei < els.len() - 1 {
                    push(0.0, dit_hops);
                }
            }
            if ci < chars.len() - 1 {
                push(0.0, 3 * dit_hops);
            }
        }
        env
    }

    /// Codex review on PR #154, round 5: a track closed via `merge_converged`
    /// previously had its `TrackDecoder` silently dropped without calling
    /// `finish()`, discarding its true final speed estimate -- exactly the
    /// state a held-back `manta-spot` Beacon-WPM candidate needs to retry
    /// against once the track legitimately closes (not just at overall
    /// stream EOF, which `TrackManager::finish` already handled).
    #[test]
    fn merge_converged_never_fabricates_a_character_from_a_dangling_mark() {
        // "PARIS" with real inter-character gaps but no final trailing
        // gap: P/A/R/I decode live during setup; "S" is genuinely still
        // open (mid-mark) when merge happens -- exactly the round-7
        // scenario (a merge/eviction landing mid-character).
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.spawn(10);
        tm.spawn(40);
        let mut ids: Vec<u32> = tm.tracks.keys().copied().collect();
        ids.sort();
        let (weak_id, strong_id) = (ids[0], ids[1]);

        {
            let weak = tm.tracks.get_mut(&weak_id).unwrap();
            weak.center = 20.4;
            weak.current_snr_db = 8.0;
            let mut decoder = TrackDecoder::new(weak_id, DecodeConfig::default());
            for (i, &a) in rect_envelope_hops("PARIS", 18).iter().enumerate() {
                decoder.push_envelope(a, i as u64);
            }
            weak.decoder = Some(decoder);
            weak.has_emitted = true;
        }
        {
            let strong = tm.tracks.get_mut(&strong_id).unwrap();
            strong.center = 20.8; // MAN-112: inside unconditional 0.5-channel merge radius.
            strong.current_snr_db = 18.0;
        }

        let (closed, flush_events) = tm.merge_converged();
        assert_eq!(
            closed,
            vec![(
                weak_id,
                ClosureKind::Bookkeeping {
                    survivor_track_id: Some(strong_id)
                }
            )],
            "merge_converged must name the surviving track (round 9) so the \
             loser's deferred evidence can be migrated to it"
        );
        // Before this fix, merge_converged called the full (forcing)
        // `finish()`, which would resolve "S"'s dangling mark into a
        // fabricated character/word that was never actually confirmed by
        // a real on-air gap.
        assert!(
            !flush_events
                .iter()
                .any(|e| matches!(e, DecoderEvent::CharDecoded { .. } | DecoderEvent::WordBoundary { .. })),
            "merge_converged must never fabricate a character/word from an in-progress mark, got {flush_events:?}"
        );
        assert!(
            flush_events.iter().all(|e| event_track_id(e) == weak_id),
            "flush events must belong to the closed track, got {flush_events:?}"
        );
    }

    /// Codex review on PR #154, round 6: `step_hop` queues each hop's
    /// sample into `track.pending`, drained through the decoder only once
    /// per `process_hops` batch via `drain_pool` -- which never runs for a
    /// track closed mid-batch (it removes the track first). Simulates
    /// that exact scenario: samples queued in `pending`, never yet fed to
    /// the decoder, at the moment of merge closure.
    #[test]
    fn merge_converged_drains_queued_pending_samples_before_finishing() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.spawn(10);
        tm.spawn(40);
        let mut ids: Vec<u32> = tm.tracks.keys().copied().collect();
        ids.sort();
        let (weak_id, strong_id) = (ids[0], ids[1]);

        {
            let weak = tm.tracks.get_mut(&weak_id).unwrap();
            weak.center = 20.4;
            weak.current_snr_db = 8.0;
            weak.decoder = Some(TrackDecoder::new(weak_id, DecodeConfig::default()));
            // Queued exactly as `step_hop` would (amplitude, raw_power,
            // spectral_ref_power, sample_ts, current_snr_db, freq_hz)
            // tuples in `pending` -- NOT fed through push_hop yet.
            let snr = weak.current_snr_db;
            weak.pending = rect_envelope_hops("PARIS", 18)
                .into_iter()
                .enumerate()
                .map(|(i, a)| (a, a * a, None, i as u64, snr, 0.0))
                .collect();
            weak.has_emitted = true;
        }
        {
            let strong = tm.tracks.get_mut(&strong_id).unwrap();
            strong.center = 20.8; // MAN-112: inside unconditional 0.5-channel merge radius.
            strong.current_snr_db = 18.0;
        }

        let (closed, flush_events) = tm.merge_converged();
        assert_eq!(
            closed,
            vec![(
                weak_id,
                ClosureKind::Bookkeeping {
                    survivor_track_id: Some(strong_id)
                }
            )],
            "merge_converged must name the surviving track (round 9) so the \
             loser's deferred evidence can be migrated to it"
        );
        // Before this fix, the queued `pending` samples were discarded
        // along with the rest of the removed `Track` -- `finish()` alone
        // (on a decoder that never saw a single push_envelope call) would
        // produce nothing.
        assert!(
            !flush_events.is_empty(),
            "merge_converged must drain queued pending samples through the decoder before finishing, got nothing"
        );
    }

    /// MAN-194: `merge_converged` must drain a merge-loser's REFINER
    /// BACKLOG into `pending` before calling `finish_decoder_speed_only` --
    /// the sibling test above already proves finishing drains queued
    /// `pending`; this proves the NEW backlog -> pending wiring
    /// specifically. Uses a completely fresh decoder (`TrackDecoder::new`,
    /// no live `push_envelope` calls at all) with all of "PARIS" seeded
    /// directly into `refiner_backlog` -- a decoder that has never seen a
    /// single hop cannot produce a `SpeedUpdate`/held-run event on its own
    /// (a fresh `Demod` has no held run, and `SpeedTracker::wpm()` starts
    /// `None`), so `flush_events` non-empty can ONLY mean the backlog's
    /// samples genuinely reached the decoder through `push_hop` before
    /// `finish_decoder_speed_only` ran. This is capable of failing: moving
    /// `drain_refiner_into_pending()` to after `finish_decoder_speed_only()`
    /// in `merge_converged` leaves `pending` empty at flush time, and the
    /// untouched fresh decoder then reports nothing.
    #[test]
    fn merge_converged_drains_refiner_backlog_before_finishing() {
        let mut tm = TrackManager::new(
            64,
            96_000.0,
            14_000_000.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        tm.spawn(10);
        tm.spawn(40);
        let mut ids: Vec<u32> = tm.tracks.keys().copied().collect();
        ids.sort();
        let (weak_id, strong_id) = (ids[0], ids[1]);

        {
            let weak = tm.tracks.get_mut(&weak_id).unwrap();
            weak.center = 20.4;
            weak.current_snr_db = 8.0;
            weak.decoder = Some(TrackDecoder::new(weak_id, DecodeConfig::default()));
            // Seeded directly into refiner_backlog (exactly the shape
            // `Track::decoder_input` leaves behind), NOT `pending` -- this
            // is what distinguishes this test from the sibling above,
            // which already covers finish_decoder_speed_only's own
            // pending-draining behavior.
            weak.refiner_backlog = rect_envelope_hops("PARIS", 18)
                .into_iter()
                .enumerate()
                .map(|(i, a)| (a, a * a, None, i as u64, 0.0, 0.0, false))
                .collect();
            weak.has_emitted = true;
        }
        {
            let strong = tm.tracks.get_mut(&strong_id).unwrap();
            strong.center = 20.8; // MAN-112: inside unconditional 0.5-channel merge radius.
            strong.current_snr_db = 18.0;
        }

        let (closed, flush_events) = tm.merge_converged();
        assert_eq!(
            closed,
            vec![(
                weak_id,
                ClosureKind::Bookkeeping {
                    survivor_track_id: Some(strong_id)
                }
            )],
            "merge_converged must name the surviving track (round 9) so the \
             loser's deferred evidence can be migrated to it"
        );
        assert!(
            !flush_events.is_empty(),
            "merge_converged must drain the refiner backlog into pending through the decoder \
             before finishing -- a fresh decoder that never saw a hop cannot produce this output \
             on its own, got nothing"
        );
    }

    /// Full-scale end-to-end detector test: a real 1024-channel, 120 s render
    /// of SPEC §7's V1 golden vector (one clean +20 dB CW signal) must yield
    /// exactly one track that decodes V1's text. Formerly `#[ignore]`d
    /// because `DetectorConfig::default()`'s literal SPEC §9 thresholds
    /// spawned 298 spurious ACTIVE tracks here; three fixes now make it pass
    /// (all recorded on `impl Default for DetectorConfig`, `Lifecycle::
    /// note_char_decoded`, and `TrackManager::step_hop`'s envelope-feed):
    /// (1) `on_snr_db` retuned 6.0 -> 12.0 against the channelizer's real
    /// per-hop variance; (2) the decoder is fed every hop while ACTIVE *or*
    /// HANG (a hole-free timeline for `TrackDecoder`'s hop-count timing);
    /// (3) the GC/silent timer is reset from actual `CharDecoded` results, so
    /// a continuously-keyed signal is not force-closed every `gc_hops` (~30 s)
    /// and re-spawned as a new track.
    ///
    /// CER is asserted `< 0.02`, not `== 0.0`. Under the old 2 s floor warmup
    /// (`warmup_hops = 750`) the leading ~2.66 s of the 120 s stream (warmup
    /// plus confirm) was structurally unrecoverable -- a deterministic ~0.0155
    /// CER floor (measured identical across five noise seeds). MAN-115's
    /// 9-hop warmup promotes near the start of the stream, so only the
    /// first, mid-element character is still at risk; the bound is kept.
    #[test]
    fn active_track_decodes_real_text() {
        use manta_dsp::channelizer::Channelizer;
        let spec = manta_testkit::vectors::v1();
        let rendered = manta_testkit::vectors::render(&spec).unwrap();
        let mut ch = Channelizer::new(spec.fs, spec.center_freq_hz).unwrap();
        let hop_samples = ch.hop() as u64;
        let mut tm = TrackManager::new(
            ch.n_channels(),
            spec.fs,
            spec.center_freq_hz,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        // Match production startup: exclude the channelizer zero pre-roll.
        tm.skip_preroll_hops((ch.filter_len() / ch.hop()) as u64);
        let mut all_events = Vec::new();
        for chunk in rendered.samples.chunks(4096) {
            let hops = ch.process(chunk);
            all_events.extend(tm.process_hops(&hops, |m| m * hop_samples));
        }
        all_events.extend(tm.finish());
        let track_ids: std::collections::BTreeSet<u32> =
            all_events.iter().map(event_track_id).collect();
        assert_eq!(
            track_ids.len(),
            1,
            "V1 is single-signal, expected exactly 1 track"
        );
        let text = manta_decode::decoder::events_to_text(&all_events);
        let cer = manta_testkit::cer::cer(&rendered.keyed_texts[0], &text);
        assert!(
            cer < 0.02,
            "expected CER < 0.02 (pre-MAN-115 2 s warmup floor was ~0.0155), got {cer:.4}\nexpected {:?}\ngot      {:?}",
            rendered.keyed_texts[0],
            text
        );
    }

    /// Regression (round-7 review): an earlier fix for the same-track
    /// ordering problem below (pinning `TrackPromoted` to ts=0, like
    /// SpeedUpdate/TrackMeta) broke this instead -- a DIFFERENT track's
    /// genuinely-earlier real-timestamped `CharDecoded` must still sort
    /// before a LATER track's `TrackPromoted`, honoring `TrackPromoted`'s
    /// real, meaningful timestamp for cross-track (SPEC §6 rule 6, global)
    /// ordering.
    /// Sorts `events` exactly as `process_hops` does: builds the
    /// per-track promotion-timestamp map, then applies the same
    /// `(effective_sort_ts, track_id, event_kind_tier)` key.
    fn sort_like_process_hops(events: &mut [DecoderEvent]) {
        let promoted_ts_by_track: std::collections::HashMap<u32, u64> = events
            .iter()
            .filter(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
            .map(|e| (event_track_id(e), event_sample_ts(e)))
            .collect();
        events.sort_by_key(|e| {
            (
                effective_sort_ts(e, &promoted_ts_by_track),
                event_track_id(e),
                event_kind_tier(e),
            )
        });
    }

    #[test]
    fn sort_preserves_cross_track_chronological_order() {
        let mut events = vec![
            DecoderEvent::TrackPromoted {
                track_id: 2,
                sample_ts: 100,
                freq_hz: 14_012_340.0,
            },
            DecoderEvent::CharDecoded {
                track_id: 1,
                sample_ts: 50,
                glyph: manta_decode::tree::Glyph::Char('W'),
                confidence: 1.0,
                alternatives: Vec::new(),
                restored: None,
            },
        ];
        sort_like_process_hops(&mut events);
        let char_idx = events
            .iter()
            .position(|e| matches!(e, DecoderEvent::CharDecoded { .. }))
            .unwrap();
        let promoted_idx = events
            .iter()
            .position(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
            .unwrap();
        assert!(
            char_idx < promoted_idx,
            "track 1's real ts=50 CharDecoded must sort before track 2's real ts=100 \
             TrackPromoted -- global chronological order, not per-track"
        );
    }

    /// Regression (round-6 review, still required after later fixes):
    /// within the SAME track, a promotion must still sort before that
    /// track's own same-batch SpeedUpdate/TrackMeta (both pinned at
    /// ts=0 by default), even though `TrackPromoted` now carries its own
    /// real, larger timestamp.
    #[test]
    fn sort_puts_a_promotion_before_its_own_tracks_pinned_events() {
        let mut events = vec![
            DecoderEvent::SpeedUpdate {
                track_id: 5,
                wpm: 20.0,
            },
            DecoderEvent::TrackPromoted {
                track_id: 5,
                sample_ts: 5000,
                freq_hz: 14_012_340.0,
            },
        ];
        sort_like_process_hops(&mut events);
        assert!(
            matches!(events[0], DecoderEvent::TrackPromoted { .. }),
            "TrackPromoted must sort before its own track's SpeedUpdate, got {events:?}"
        );
    }

    /// Regression (round-8 review): the exact scenario an earlier
    /// remove/insert-based fix for the test above got wrong -- track 2
    /// has a pinned SpeedUpdate AND is promoted (ts=100) in the same
    /// batch; track 1 has a real CharDecoded at ts=50, chronologically
    /// BETWEEN the pinned event's old ts=0 and the promotion's ts=100.
    /// The promotion must still land before its own track's SpeedUpdate,
    /// but must NOT jump across track 1's genuinely-earlier event to do
    /// it.
    #[test]
    fn sort_does_not_jump_a_promotion_across_an_earlier_unrelated_track_event() {
        let mut events = vec![
            DecoderEvent::SpeedUpdate {
                track_id: 2,
                wpm: 20.0,
            },
            DecoderEvent::CharDecoded {
                track_id: 1,
                sample_ts: 50,
                glyph: manta_decode::tree::Glyph::Char('W'),
                confidence: 1.0,
                alternatives: Vec::new(),
                restored: None,
            },
            DecoderEvent::TrackPromoted {
                track_id: 2,
                sample_ts: 100,
                freq_hz: 14_012_340.0,
            },
        ];
        sort_like_process_hops(&mut events);
        let char1_idx = events
            .iter()
            .position(|e| matches!(e, DecoderEvent::CharDecoded { track_id: 1, .. }))
            .unwrap();
        let promoted2_idx = events
            .iter()
            .position(|e| matches!(e, DecoderEvent::TrackPromoted { track_id: 2, .. }))
            .unwrap();
        let speedupdate2_idx = events
            .iter()
            .position(|e| matches!(e, DecoderEvent::SpeedUpdate { track_id: 2, .. }))
            .unwrap();
        assert!(
            char1_idx < promoted2_idx,
            "track 1's real ts=50 CharDecoded must still sort before track 2's ts=100 \
             TrackPromoted, got {events:?}"
        );
        assert!(
            promoted2_idx < speedupdate2_idx,
            "track 2's TrackPromoted must still sort before its own track's SpeedUpdate, got \
             {events:?}"
        );
    }

    /// Regression (round-9 review): at an EQUAL effective timestamp
    /// across different tracks, `track_id` must be compared before the
    /// kind tier -- SPEC §6 rule 6 is `(sample_ts, track_id)`, not
    /// `(sample_ts, kind, track_id)`. Track 1's real ts=100 CharDecoded
    /// and track 2's ts=100 TrackPromoted tie on timestamp; track 1 must
    /// win the tie-break since 1 < 2, even though `TrackPromoted`'s own
    /// kind tier would otherwise put it first.
    #[test]
    fn sort_breaks_ties_by_track_id_before_kind() {
        let mut events = vec![
            DecoderEvent::TrackPromoted {
                track_id: 2,
                sample_ts: 100,
                freq_hz: 14_012_340.0,
            },
            DecoderEvent::CharDecoded {
                track_id: 1,
                sample_ts: 100,
                glyph: manta_decode::tree::Glyph::Char('W'),
                confidence: 1.0,
                alternatives: Vec::new(),
                restored: None,
            },
        ];
        sort_like_process_hops(&mut events);
        assert!(
            matches!(events[0], DecoderEvent::CharDecoded { track_id: 1, .. }),
            "track 1's CharDecoded must sort before track 2's TrackPromoted at an equal \
             timestamp (track_id 1 < 2), got {events:?}"
        );
    }

    /// Regression (round-6 review): a single `process_hops` call spanning
    /// enough hops to include both a track's promotion and its first
    /// decoder-output event (a long unchunked batch -- e.g. `listen()`'s
    /// single startup-calibration `process_hops` call, or a caller feeding
    /// large chunks) must never sort that later decoder update before the
    /// `TrackPromoted` that logically preceded it.
    ///
    /// MAN-171 (Codex review, PR #174 round 1): originally rendered the
    /// full 120 s V1 vector as one unchunked batch. Since `note_char_
    /// decoded()` (the GC/silent-timer reset) only ever runs *after*
    /// `drain_pool()`, which a single-call batch defers to the very end,
    /// EVERY track promoted inside that one call was structurally doomed
    /// to close `Silent` at exactly `gc_hops` (30 s) regardless of real
    /// decode progress -- V1's real signal cycled through 4 promote/
    /// Silent-close births (at 2.06 s, 32.16 s, 62.29 s, 92.34 s) before
    /// the *file* ran out, an artifact of this test's own oversized batch
    /// with nothing to do with real decode convergence (confirmed:
    /// `manta-cli/tests/golden_v1.rs`'s `v1_passes_end_to_end_from_wav`
    /// decodes the same V1 vector through production's real 4096-sample
    /// chunking as a single, continuous track_id 1). A short (10 s, well
    /// under `gc_hops`) render still spans plenty of hops past warmup
    /// (2 s) + confirm (~50 ms) for a promotion and its own real decoder
    /// output to land in the one batch this test's actual point requires
    /// -- without ever needing a track to survive `gc_hops` unassisted.
    #[test]
    fn process_hops_orders_track_promoted_before_same_batch_decoder_updates() {
        use manta_dsp::channelizer::Channelizer;
        use manta_testkit::scene::{render_scene, SignalSpec};
        let fs = 96_000.0;
        let center_freq_hz = 14_000_000.0;
        let sig = SignalSpec {
            dit_units: 1.0,
            element_gap_units: 1.0,
            text: "CQ CQ DE W1AW W1AW K".into(),
            loop_text: true,
            wpm: 20.0,
            offset_hz: 12_340.0,
            snr_2500_db: 20.0,
            jitter: None,
            qsb: None,
            watterson: None,
            char_wpm: None,
            weight: 3.0,
            char_gap_units: 3.0,
            word_gap_units: 7.0,
            rise_ms: 5.0,
        };
        let (samples, _texts) =
            render_scene(std::slice::from_ref(&sig), fs, 10.0, Some(0x534B_494D_5631)).unwrap();
        let mut ch = Channelizer::new(fs, center_freq_hz).unwrap();
        let hop_samples = ch.hop() as u64;
        let mut tm = TrackManager::new(
            ch.n_channels(),
            fs,
            center_freq_hz,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        // The whole (short) render as ONE process_hops call (not chunked
        // the way listen()'s real-time main loop feeds it) -- guarantees
        // this track's promotion and its first decoder-output event land
        // in the same returned batch, without needing a track to survive
        // a full `gc_hops` unassisted (see the doc comment above).
        let hops = ch.process(&samples);
        let events = tm.process_hops(&hops, |m| m * hop_samples);
        let promoted_idx = events
            .iter()
            .position(|e| matches!(e, DecoderEvent::TrackPromoted { .. }));
        let first_decoder_update_idx = events.iter().position(|e| {
            matches!(
                e,
                DecoderEvent::TrackMeta { .. }
                    | DecoderEvent::SpeedUpdate { .. }
                    | DecoderEvent::CharDecoded { .. }
                    | DecoderEvent::WordBoundary { .. }
            )
        });
        let (Some(promoted_idx), Some(decoder_idx)) = (promoted_idx, first_decoder_update_idx)
        else {
            panic!(
                "expected both a TrackPromoted and at least one decoder-output event in this \
                 batch -- got {events:?}"
            );
        };
        assert!(
            promoted_idx < decoder_idx,
            "TrackPromoted (index {promoted_idx}) must sort before the first decoder-output \
             event (index {decoder_idx})"
        );
    }

    /// MAN-102 review round 1, findings 2/3 (regression): `TrackMeta`'s
    /// reported SNR must not depend on the caller's `process_hops` chunk
    /// size. `decode_samples` chunks raw samples at 4096; `listen`/
    /// `soak_metrics` use their own (2048) chunking. Neither
    /// `chunking_determinism.rs` nor `channelizer_chunking_determinism.rs`
    /// reaches this layer -- both drive `TrackDecoder`/`Channelizer`
    /// directly and never construct a `TrackManager`.
    #[test]
    fn track_meta_snr_is_invariant_to_process_hops_chunk_size() {
        use manta_dsp::channelizer::Channelizer;

        fn snr_events_at_chunk_size(chunk_samples: usize) -> Vec<f32> {
            let spec = manta_testkit::vectors::v1();
            let rendered = manta_testkit::vectors::render(&spec).unwrap();
            let mut ch = Channelizer::new(spec.fs, spec.center_freq_hz).unwrap();
            let hop_samples = ch.hop() as u64;
            let mut tm = TrackManager::new(
                ch.n_channels(),
                spec.fs,
                spec.center_freq_hz,
                DetectorConfig::default(),
                DecodeConfig::default(),
            );
            let mut all_events = Vec::new();
            for chunk in rendered.samples.chunks(chunk_samples) {
                let hops = ch.process(chunk);
                all_events.extend(tm.process_hops(&hops, |m| m * hop_samples));
            }
            all_events.extend(tm.finish());
            all_events
                .into_iter()
                .filter_map(|e| match e {
                    DecoderEvent::TrackMeta { snr_2500_db, .. } => Some(snr_2500_db),
                    _ => None,
                })
                .collect()
        }

        // 4096 mirrors decode_samples's CHUNK_SAMPLES; 2048 mirrors listen/
        // soak_metrics's own chunk size -- the exact pair the review
        // finding measured diverging (3/117 TrackMetas, up to 0.29 dB).
        let at_4096 = snr_events_at_chunk_size(4096);
        let at_2048 = snr_events_at_chunk_size(2048);
        assert!(
            !at_4096.is_empty(),
            "V1 should produce at least one TrackMeta"
        );
        assert_eq!(
            at_4096, at_2048,
            "TrackMeta.snr_2500_db must not depend on the caller's process_hops chunk size"
        );
    }

    /// MAN-211 (regression): `TrackMeta.freq_hz` must not depend on the
    /// caller's `process_hops` chunk size either. Before the fix `step_hop`
    /// wrote each hop's centroid to the decoder live, so a report drained
    /// from an older queued entry carried the batch's last centroid while
    /// its `sample_ts` named its own hop: 60 of V1's and V4's 119
    /// `TrackMeta`s differed between 4096 and 2048 (up to 8.1 Hz), and 59
    /// of V9's with the refiner on (up to 5.0 Hz). V9 with the refiner also
    /// covers the MAN-194 `refiner_backlog` delay and a drifting centroid.
    #[test]
    fn track_meta_freq_hz_is_invariant_to_process_hops_chunk_size() {
        use manta_dsp::channelizer::Channelizer;
        use manta_testkit::vectors::{self, RenderedVector, VectorSpec};

        fn metas_at_chunk_size(
            spec: &VectorSpec,
            rendered: &RenderedVector,
            decode_cfg: &DecodeConfig,
            chunk_samples: usize,
        ) -> Vec<(u32, u64, f64)> {
            let mut ch = Channelizer::new(spec.fs, spec.center_freq_hz).unwrap();
            let hop_samples = ch.hop() as u64;
            let mut tm = TrackManager::new(
                ch.n_channels(),
                spec.fs,
                spec.center_freq_hz,
                DetectorConfig::default(),
                decode_cfg.clone(),
            );
            let mut all_events = Vec::new();
            for chunk in rendered.samples.chunks(chunk_samples) {
                let hops = ch.process(chunk);
                all_events.extend(tm.process_hops(&hops, |m| m * hop_samples));
            }
            all_events.extend(tm.finish());
            all_events
                .into_iter()
                .filter_map(|e| match e {
                    DecoderEvent::TrackMeta {
                        track_id,
                        sample_ts,
                        freq_hz,
                        ..
                    } => Some((track_id, sample_ts, freq_hz)),
                    _ => None,
                })
                .collect()
        }

        let refined = DecodeConfig {
            refine_bw_hz: 30.0,
            ..DecodeConfig::default()
        };
        let v1 = vectors::v1();
        let v4 = vectors::v4();
        let v9 = vectors::v9();
        let cases = [
            (
                "V1",
                vectors::render(&v1).unwrap(),
                &v1,
                DecodeConfig::default(),
            ),
            (
                "V4",
                vectors::render(&v4).unwrap(),
                &v4,
                DecodeConfig::default(),
            ),
            (
                "V9 refined",
                vectors::render_v9_drift(&v9).unwrap(),
                &v9,
                refined,
            ),
        ];
        for (name, rendered, spec, decode_cfg) in &cases {
            // 4096 mirrors decode_samples's CHUNK_SAMPLES; 2048 mirrors
            // listen/soak_metrics's own chunk size.
            let at_4096 = metas_at_chunk_size(spec, rendered, decode_cfg, 4096);
            let at_2048 = metas_at_chunk_size(spec, rendered, decode_cfg, 2048);
            assert!(
                !at_4096.is_empty(),
                "{name} should produce at least one TrackMeta"
            );
            assert_eq!(
                at_4096, at_2048,
                "{name}: TrackMeta.freq_hz must not depend on the caller's process_hops chunk size"
            );
        }
    }

    #[test]
    fn finish_and_finish_for_discontinuity_count_every_open_track() {
        use manta_dsp::channelizer::Channelizer;
        let spec = manta_testkit::vectors::v1();
        let rendered = manta_testkit::vectors::render(&spec).unwrap();
        for discontinuity in [false, true] {
            let mut ch = Channelizer::new(spec.fs, spec.center_freq_hz).unwrap();
            let hop = ch.hop() as u64;
            let mut tm = TrackManager::new(
                ch.n_channels(),
                spec.fs,
                spec.center_freq_hz,
                DetectorConfig::default(),
                DecodeConfig::default(),
            );
            for chunk in rendered.samples.chunks(4096) {
                tm.process_hops(&ch.process(chunk), |m| m * hop);
            }
            let n = tm.active_track_count() as u64;
            assert!(n >= 1);
            let before = tm.close_counts();
            for _ in 0..2 {
                if discontinuity {
                    tm.finish_for_discontinuity();
                } else {
                    tm.finish();
                }
                let c = tm.close_counts();
                assert_eq!(
                    c.source_end - before.source_end,
                    if discontinuity { 0 } else { n }
                );
                assert_eq!(
                    c.reconnect - before.reconnect,
                    if discontinuity { n } else { 0 }
                );
                assert_eq!(
                    c.restricted
                        + c.unconfirmed
                        + c.hang_expired
                        + c.silent
                        + c.merged
                        + c.evicted
                        + c.rtty
                        + c.not_cw
                        + c.unkeyed
                        + c.source_end
                        + c.reconnect,
                    tm.total_spawns()
                );
            }
        }
    }

    /// MAN-19 round 4: `finish()`'s own `TrackClosed` must be ordered
    /// after every other event it emits for the same track_id -- a
    /// `TrackClosed` sorted in *before* that track's final `CharDecoded`/
    /// `WordBoundary` (both carry real, positive timestamps;
    /// `TrackClosed` sorts at ts=0) would let a consumer see the closure
    /// first, free the track's state, then recreate it processing the
    /// trailing events, with nothing left to ever clean that up again --
    /// reintroducing the exact leak this mechanism exists to prevent.
    #[test]
    fn finish_orders_track_closed_after_every_other_event_for_that_track() {
        use manta_dsp::channelizer::Channelizer;
        let spec = manta_testkit::vectors::v1();
        let rendered = manta_testkit::vectors::render(&spec).unwrap();
        let mut ch = Channelizer::new(spec.fs, spec.center_freq_hz).unwrap();
        let hop_samples = ch.hop() as u64;
        let mut tm = TrackManager::new(
            ch.n_channels(),
            spec.fs,
            spec.center_freq_hz,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        for chunk in rendered.samples.chunks(4096) {
            let hops = ch.process(chunk);
            tm.process_hops(&hops, |m| m * hop_samples);
        }
        let finish_events = tm.finish();
        assert!(
            finish_events
                .iter()
                .any(|e| matches!(e, DecoderEvent::TrackClosed { .. })),
            "V1's track should still be open at EOF, so finish() should close it"
        );

        let mut closed: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        for e in &finish_events {
            let id = event_track_id(e);
            if matches!(e, DecoderEvent::TrackClosed { .. }) {
                closed.insert(id);
            } else {
                assert!(
                    !closed.contains(&id),
                    "track {id} got a real event after its own TrackClosed -- \
                     finish() must order TrackClosed after every other event for that track"
                );
            }
        }
    }

    // ---- MAN-313 (SPEC §2.8): non-CW filter ----

    const NC_N: usize = 64;
    /// Channel 10's absolute Hz at 96 kHz / 64 channels (1500 Hz spacing).
    const NC_CH10_HZ: f64 = 14_015_000.0;

    fn nc_db(db: f32) -> f32 {
        1e-9 * 10f32.powf(db / 10.0)
    }

    fn nc_mgr(cfg: DetectorConfig) -> TrackManager {
        let mut tm = TrackManager::new(NC_N, 96_000.0, 14_000_000.0, cfg, DecodeConfig::default());
        feed_warmup(&mut tm, NC_N);
        tm
    }

    fn nc_cfg(unkeyed_close_hops: u64) -> DetectorConfig {
        DetectorConfig {
            unkeyed_close_hops,
            ..DetectorConfig::default()
        }
    }

    /// 40 hops key-down, 40 key-up.
    fn nc_keyed(i: u64) -> bool {
        (i / 40).is_multiple_of(2)
    }

    /// Steps `hops` hops after warm-up (`m` continues from it); `power(i)`
    /// is hop `i`'s power, `each(tm, i)` runs after each step. Returns
    /// every `TrackPromoted`.
    fn nc_drive(
        tm: &mut TrackManager,
        start: u64,
        hops: u64,
        mut power: impl FnMut(u64) -> Vec<f32>,
        mut each: impl FnMut(&mut TrackManager, u64),
    ) -> Vec<DecoderEvent> {
        let mut promoted = Vec::new();
        for i in 0..hops {
            let m = 250 * 15 + start + i;
            let (_, p, _) = tm.step_hop(&hop(m, power(i)), m);
            promoted.extend(p);
            each(tm, i);
        }
        promoted
    }

    fn nc_tone(ch: usize, on: bool, db: f32) -> Vec<f32> {
        let mut p = quiet_power(NC_N);
        if on {
            p[ch] = nc_db(db);
        }
        p
    }

    /// Keyed on channel 10 until it qualifies (at most 1500 hops); returns
    /// the hops used.
    fn nc_qualify(tm: &mut TrackManager) -> u64 {
        let mut used = 0;
        let mut done = false;
        for i in 0..1500 {
            if done {
                break;
            }
            let p = nc_drive(tm, i, 1, |_| nc_tone(10, nc_keyed(i), 30.0), |_, _| {});
            done = !p.is_empty();
            used = i + 1;
        }
        assert!(done, "the keyed tone never qualified");
        // Finish on a key-down hop so the steady carrier continues it.
        while !nc_keyed(used) {
            nc_drive(tm, used, 1, |_| nc_tone(10, false, 30.0), |_, _| {});
            used += 1;
        }
        used
    }

    #[test]
    fn keyed_tone_qualifies_and_emits_track_promoted_with_its_promotion_ts() {
        let mut tm = nc_mgr(DetectorConfig::default());
        let mut promo: Option<(u64, f64)> = None;
        let mut qualified_at = None;
        let promoted = nc_drive(
            &mut tm,
            0,
            1500,
            |i| nc_tone(10, nc_keyed(i), 30.0),
            |tm, i| {
                for t in tm.tracks.values() {
                    if let Some(ev) = t.keying.as_ref() {
                        promo.get_or_insert((ev.promo_ts, ev.promo_freq_hz));
                        if t.qualified && qualified_at.is_none() {
                            qualified_at = Some(i);
                        }
                    }
                }
            },
        );
        let (promo_ts, promo_freq) = promo.expect("the keyed tone was promoted");
        assert_eq!(promoted.len(), 1, "{promoted:?}");
        match &promoted[0] {
            DecoderEvent::TrackPromoted {
                sample_ts, freq_hz, ..
            } => {
                assert_eq!(*sample_ts, promo_ts);
                assert_eq!(*freq_hz, promo_freq);
                assert!((freq_hz - NC_CH10_HZ).abs() < 1500.0, "{freq_hz}");
            }
            e => panic!("{e:?}"),
        }
        let q = qualified_at.unwrap();
        assert!(250 * 15 + q > promo_ts, "qualified after promotion");
        assert_eq!(tm.decoding_track_count(), 1);
    }

    #[test]
    fn short_gc_does_not_close_a_track_awaiting_qualification() {
        // gc_hops (60) far below the time a keyed tone takes to qualify:
        // the silent GC must not close it before it can.
        let mut tm = nc_mgr(DetectorConfig {
            gc_hops: 60,
            ..DetectorConfig::default()
        });
        let promoted = nc_drive(
            &mut tm,
            0,
            1500,
            |i| nc_tone(10, nc_keyed(i), 30.0),
            |_, _| {},
        );
        // The first track qualifies. (Once qualified it has a decoder, so
        // the 60-hop GC applies to it as before: this step-only harness
        // decodes nothing, so it then closes `Silent` and respawns.)
        assert!(
            matches!(
                promoted.first(),
                Some(DecoderEvent::TrackPromoted { track_id: 1, .. })
            ),
            "{promoted:?}"
        );
    }

    #[test]
    fn steady_tone_never_emits_track_promoted_and_closes_not_cw_at_timeout() {
        let mut tm = nc_mgr(nc_cfg(1000));
        let mut promo_hop = None;
        let mut closed_at = None;
        let promoted = nc_drive(
            &mut tm,
            0,
            1300,
            |_| nc_tone(10, true, 30.0),
            |tm, _| {
                if let Some(ev) = tm.tracks.values().find_map(|t| t.keying.as_ref()) {
                    promo_hop.get_or_insert(ev.promo_hop);
                }
                if tm.close_counts().not_cw == 1 && closed_at.is_none() {
                    closed_at = Some(tm.hop_counter);
                }
            },
        );
        assert!(promoted.is_empty(), "{promoted:?}");
        assert_eq!(tm.close_counts().not_cw, 1);
        assert_eq!(closed_at.unwrap() - promo_hop.unwrap(), 1000);
        assert_eq!(tm.close_counts().false_lease_hops, 1000);
        assert!(tm.confirmations() >= 1);
    }

    #[test]
    fn unqualified_track_is_not_a_decoding_track() {
        let mut tm = nc_mgr(DetectorConfig::default());
        nc_drive(&mut tm, 0, 300, |_| nc_tone(10, true, 30.0), |_, _| {});
        assert!(tm
            .tracks
            .values()
            .any(|t| t.state() == LifecycleState::Active && t.keying.is_some()));
        assert_eq!(tm.decoding_track_count(), 0);
        assert!(tm.tracks.values().all(|t| t.decoder.is_none()));
    }

    #[test]
    fn moving_peak_does_not_qualify() {
        // A keyed carrier stepping one channel every 40 hops.
        let mut tm = nc_mgr(DetectorConfig::default());
        let promoted = nc_drive(
            &mut tm,
            0,
            1600,
            |i| nc_tone(5 + (i / 40) as usize % 50, nc_keyed(i / 2), 30.0),
            |_, _| {},
        );
        assert!(promoted.is_empty(), "{promoted:?}");
        // The slope itself: 0.025 channel/hop at 1500 Hz spacing is far
        // past MAX_SWEEP_HZ_PER_S.
        let mut ev = KeyingEvidence::new(0, 0.0, 0);
        for t in 0..200u64 {
            ev.n += 1;
            let (tt, f) = (t as f64, t as f64 * 0.025);
            ev.sum_t += tt;
            ev.sum_f += f;
            ev.sum_tt += tt * tt;
            ev.sum_tf += tt * f;
        }
        assert!((ev.slope_hz_s(93.75) - 0.025 * 93.75 * 375.0).abs() < 1e-6);
        assert!(ev.slope_hz_s(93.75).abs() > MAX_SWEEP_HZ_PER_S);
    }

    #[test]
    fn flat_wideband_block_does_not_qualify() {
        let mut tm = nc_mgr(DetectorConfig::default());
        let promoted = nc_drive(
            &mut tm,
            0,
            1500,
            |i| {
                let mut p = quiet_power(NC_N);
                if nc_keyed(i) {
                    p[10..=30].iter_mut().for_each(|x| *x = nc_db(30.0));
                }
                p
            },
            |_, _| {},
        );
        assert!(promoted.is_empty(), "{promoted:?}");
    }

    // ---- MAN-271 (SPEC §2.8 D′): short-transmission qualification ----

    /// Four debounced plateaus separated by debounced gaps: four marks.
    #[test]
    fn keyed_marks_counts_on_off_keying() {
        let mut amps = Vec::new();
        for _ in 0..4 {
            amps.extend(std::iter::repeat_n(10.0_f32, 12));
            amps.extend(std::iter::repeat_n(1.0_f32, 12));
        }
        amps.extend(std::iter::repeat_n(1.0_f32, 200));
        assert_eq!(keyed_marks(&amps), 4);
    }

    /// A smooth raised-cosine bump over a floor -- a swept carrier's shape
    /// in one channel -- counts one mark, not several.
    #[test]
    fn keyed_marks_counts_a_single_bump_as_one() {
        let mut amps = vec![1.0_f32; 50];
        for i in 0..100 {
            let t = i as f32 / 99.0;
            amps.push(1.0 + 9.0 * (1.0 - (std::f32::consts::PI * t).cos()) / 2.0);
        }
        amps.extend(std::iter::repeat_n(1.0_f32, 50));
        assert_eq!(keyed_marks(&amps), 1);
    }

    /// Flat input, or Q90 < 2*Q10, has no keying depth and no marks.
    #[test]
    fn keyed_marks_needs_keying_depth() {
        assert_eq!(keyed_marks(&vec![5.0_f32; 300]), 0);
        let mut amps = Vec::new();
        for _ in 0..150 {
            amps.push(1.0_f32);
            amps.push(1.5_f32);
        }
        // Q10 = 1.0, Q90 = 1.5 < 2 * 1.0: not keyed.
        assert_eq!(keyed_marks(&amps), 0);
    }

    /// Dips shorter than the debounce do not split a mark in two.
    #[test]
    fn keyed_marks_debounces_short_dips() {
        let mut amps = Vec::new();
        for _ in 0..10 {
            amps.extend(std::iter::repeat_n(10.0_f32, 10));
            amps.extend(std::iter::repeat_n(1.0_f32, 2));
        }
        assert_eq!(keyed_marks(&amps), 1);
    }

    /// A `KeyingEvidence` whose key-down samples (all non-flat, freshly
    /// dropped, short ACTIVE run) follow `slope_ch_per_hop` channels per
    /// hop over a key-down span of `t_last` hops.
    fn short_evidence(t_last: u64, slope_ch_per_hop: f64) -> KeyingEvidence {
        let mut ev = KeyingEvidence::new(0, 0.0, 0);
        ev.dropped_since_eval = true;
        ev.active_run = 40;
        ev.t_last = t_last;
        for t in 0..=t_last {
            let (tt, f) = (t as f64, t as f64 * slope_ch_per_hop);
            ev.n += 1;
            ev.sum_t += tt;
            ev.sum_f += f;
            ev.sum_tt += tt * tt;
            ev.sum_tf += tt * f;
            ev.non_flat += 1;
        }
        ev.keydown_marks = SHORT_MIN_MARKS;
        ev
    }

    /// MAN-112: D′ also needs `SHORT_MIN_MARKS` debounced key-down runs in
    /// the evidence hops. A swept carrier's decoder input can ripple into
    /// several `keyed_marks` while its key-down evidence is one run.
    #[test]
    fn short_rule_needs_marks_in_the_keydown_evidence() {
        let comod = CoModDetector::new(NC_N);
        let mut ev = short_evidence(120, 0.0);
        ev.keydown_marks = SHORT_MIN_MARKS - 1;
        assert!(!ev.qualifies_short(&comod, 10, 1500.0, LifecycleState::Hang, 6));
    }

    /// MAN-112: marks debounce like `keyed_marks`, count once however long
    /// they last, and follow the local level: a loud onset sets no
    /// threshold for later, quieter marks, and a 6 dB ripple is no gap.
    #[test]
    fn keydown_marks_debounce_and_follow_the_local_level() {
        let mut ev = KeyingEvidence::new(0, 0.0, 0);
        let feed = |db: f64, hops: usize, ev: &mut KeyingEvidence| {
            for _ in 0..hops {
                ev.note_keydown(db);
            }
        };
        feed(124.0, 20, &mut ev);
        assert_eq!(ev.keydown_marks, 1);
        feed(f64::NEG_INFINITY, 2, &mut ev); // shorter than the debounce
        feed(108.0, 10, &mut ev);
        assert_eq!(ev.keydown_marks, 1);
        feed(60.0, 8, &mut ev); // a gap the filter keeps above on_snr_db
        feed(108.0, 3, &mut ev); // too short to count yet
        assert_eq!(ev.keydown_marks, 1);
        feed(108.0, 1, &mut ev);
        assert_eq!(ev.keydown_marks, 2);
        for i in 0..40 {
            feed(if i % 8 < 4 { 13.0 } else { 19.0 }, 1, &mut ev);
        }
        assert_eq!(ev.keydown_marks, 2, "a 6 dB ripple is one mark");
    }

    /// MAN-112: a hop 30 dB under the strongest key-down so far is not
    /// key-down evidence, and it does not lower the running peak.
    #[test]
    fn keydown_level_rejects_a_departed_carriers_far_skirt() {
        let mut ev = KeyingEvidence::new(0, 0.0, 0);
        assert!(ev.admits_keydown_level(56.0));
        assert!(!ev.admits_keydown_level(12.0));
        assert!(ev.admits_keydown_level(27.0));
        assert_eq!(ev.peak_keydown_snr_db, 56.0);
    }

    /// MAN-112: a channel within two channels and 10 dB louder dominates
    /// the selected one; three channels away, or 9 dB louder, does not.
    #[test]
    fn neighbor_dominance_window_and_margin() {
        let mut p = vec![0.0_f64; 16];
        p[8] = 20.0;
        p[10] = 30.0;
        assert!(neighbor_dominates(&p, 8));
        p[10] = 29.0;
        assert!(!neighbor_dominates(&p, 8));
        p[10] = 0.0;
        p[5] = 60.0;
        assert!(!neighbor_dominates(&p, 8));
        p[15] = 40.0; // wraps: channel 15 is one below channel 0
        assert!(neighbor_dominates(&p, 0));
    }

    /// D′ fires only at the first evaluation after an ACTIVE → HANG drop,
    /// only in HANG, and needs `SHORT_MIN_MARKS` keyed marks.
    #[test]
    fn short_rule_requires_a_fresh_drop() {
        let comod = CoModDetector::new(NC_N);
        let ev = short_evidence(120, 0.0);
        assert!(ev.qualifies_short(&comod, 10, 1500.0, LifecycleState::Hang, 3));
        let mut ev = ev;
        ev.dropped_since_eval = false;
        assert!(!ev.qualifies_short(&comod, 10, 1500.0, LifecycleState::Hang, 3));
        let ev = short_evidence(120, 0.0);
        assert!(!ev.qualifies_short(&comod, 10, 1500.0, LifecycleState::Active, 3));
        assert!(!ev.qualifies_short(
            &comod,
            10,
            1500.0,
            LifecycleState::Hang,
            SHORT_MIN_MARKS - 1
        ));
    }

    /// One ACTIVE run longer than `MAX_MARK_HOPS` is not a mark any more:
    /// that is an unkeyed carrier, not a short transmission.
    #[test]
    fn short_rule_rejects_long_marks() {
        let comod = CoModDetector::new(NC_N);
        let mut ev = short_evidence(120, 0.0);
        ev.active_run = MAX_MARK_HOPS + 1;
        assert!(!ev.qualifies_short(&comod, 10, 1500.0, LifecycleState::Hang, 3));
    }

    /// A co-modulated span (or being inside one) blocks D′ exactly as it
    /// blocks rule D: the spectral checks are not waived for short bursts.
    #[test]
    fn short_rule_rejects_spans_and_comodulation() {
        // Drive a wideband keyed block until the comod span covers ch 20
        // (the same scene as `spawn_is_vetoed_inside_a_comod_span`).
        let mut tm = nc_mgr(DetectorConfig::default());
        nc_drive(
            &mut tm,
            0,
            600,
            |i| {
                let mut p = quiet_power(NC_N);
                if nc_keyed(i) {
                    p[10..=30].iter_mut().for_each(|x| *x = nc_db(30.0));
                }
                p
            },
            |_, _| {},
        );
        let comod = tm.comod.as_ref().unwrap();
        assert!(comod.in_span(20));
        let ev = short_evidence(120, 0.0);
        assert!(!ev.qualifies_short(comod, 20, 1500.0, LifecycleState::Hang, 3));
    }

    /// The D′ slope tolerance is `MAX_SWEEP_HZ_PER_S` at the reference
    /// span and scales as (150/t_last)^1.5 below it.
    #[test]
    fn short_rule_slope_tolerance_scales_with_span() {
        let ev = short_evidence(150, 0.0);
        assert_eq!(ev.short_slope_tolerance(), MAX_SWEEP_HZ_PER_S);
        let ev = short_evidence(150 + 1, 0.0);
        assert_eq!(ev.short_slope_tolerance(), MAX_SWEEP_HZ_PER_S);
        let ev = short_evidence(119, 0.0);
        let expected = MAX_SWEEP_HZ_PER_S * (150.0_f64 / 119.0).powf(1.5);
        assert!((ev.short_slope_tolerance() - expected).abs() < 1e-9);
        // 75 * (150/119)^1.5 ~= 106 Hz/s.
        assert!((ev.short_slope_tolerance() - 106.0).abs() < 1.0);
        // A 90 Hz/s drift passes at t_last = 119 and fails at 150.
        let comod = CoModDetector::new(NC_N);
        let spacing = 93.75;
        let ch = 90.0 / (spacing * 4.0 * spacing);
        let ev = short_evidence(119, ch);
        assert!(ev.qualifies_short(&comod, 10, spacing, LifecycleState::Hang, 3));
        let ev = short_evidence(150, ch);
        assert!(!ev.qualifies_short(&comod, 10, spacing, LifecycleState::Hang, 3));
    }

    /// The ticket's own case, end to end through `Channelizer` +
    /// `TrackManager`: a single-shot "DA" @ 35 WPM qualifies through D′
    /// (exactly one `TrackPromoted`) and decodes at least one character at
    /// `finish()`. On main the track closed `HangExpired` with zero events.
    #[test]
    fn short_keyed_burst_qualifies_and_decodes() {
        use manta_dsp::channelizer::Channelizer;
        let sig = manta_testkit::scene::SignalSpec {
            text: "DA".into(),
            loop_text: false,
            wpm: 35.0,
            offset_hz: 14_000.0,
            snr_2500_db: 28.3,
            jitter: None,
            qsb: None,
            watterson: None,
            char_wpm: None,
            weight: 3.0,
            char_gap_units: 3.0,
            word_gap_units: 7.0,
            rise_ms: 5.0,
            dit_units: 1.0,
            element_gap_units: 1.0,
        };
        let (samples, _) = manta_testkit::scene::render_scene(
            std::slice::from_ref(&sig),
            96_000.0,
            3.0,
            Some(63032404875482),
        )
        .unwrap();
        let mut ch = Channelizer::new(96_000.0, 0.0).unwrap();
        let hop_samples = ch.hop() as u64;
        let mut tm = TrackManager::new(
            ch.n_channels(),
            96_000.0,
            0.0,
            DetectorConfig::default(),
            DecodeConfig::default(),
        );
        let mut all_events = Vec::new();
        for chunk in samples.chunks(4096) {
            let hops = ch.process(chunk);
            all_events.extend(tm.process_hops(&hops, |m| m * hop_samples));
        }
        all_events.extend(tm.finish());
        let promoted = all_events
            .iter()
            .filter(|e| matches!(e, DecoderEvent::TrackPromoted { .. }))
            .count();
        let chars = all_events
            .iter()
            .filter(|e| matches!(e, DecoderEvent::CharDecoded { .. }))
            .count();
        assert_eq!(
            promoted, 1,
            "expected exactly one promotion: {all_events:?}"
        );
        assert!(chars >= 1, "zero CharDecoded: {all_events:?}");
    }

    #[test]
    fn louder_neighbour_three_channels_away_does_not_block_qualification() {
        let mut tm = nc_mgr(DetectorConfig::default());
        let promoted = nc_drive(
            &mut tm,
            0,
            1500,
            |i| {
                let mut p = nc_tone(10, nc_keyed(i), 20.0);
                p[13] = nc_db(40.0);
                p
            },
            |_, _| {},
        );
        assert!(
            promoted.iter().any(|e| matches!(e,
                DecoderEvent::TrackPromoted { freq_hz, .. } if (freq_hz - NC_CH10_HZ).abs() < 1500.0)),
            "{promoted:?}"
        );
    }

    #[test]
    fn spawn_is_vetoed_inside_a_comod_span() {
        let mut tm = nc_mgr(DetectorConfig::default());
        nc_drive(
            &mut tm,
            0,
            600,
            |i| {
                let mut p = quiet_power(NC_N);
                if nc_keyed(i) {
                    p[10..=30].iter_mut().for_each(|x| *x = nc_db(30.0));
                }
                p
            },
            |_, _| {},
        );
        assert!(tm.comod.as_ref().unwrap().in_span(20));
        assert!(tm.comod_vetoes_spawn(20));
        assert!(!tm.comod_vetoes_spawn(50));
        let off = nc_mgr(default_filter_off());
        assert!(!off.comod_vetoes_spawn(20));
    }

    #[test]
    fn merge_keeps_the_qualified_track() {
        for (filter, expect_survivor) in [(true, 1u32), (false, 2u32)] {
            let mut tm = nc_mgr(DetectorConfig {
                non_cw_filter: filter,
                ..DetectorConfig::default()
            });
            let cfg = tm.cfg;
            let mut a = Track::new(1, 10, &cfg);
            a.current_snr_db = 10.0;
            a.qualified = true;
            let mut b = Track::new(2, 10, &cfg);
            b.center = 10.4;
            b.current_snr_db = 20.0;
            b.keying = Some(KeyingEvidence::new(0, 0.0, 0));
            tm.tracks.insert(1, a);
            tm.tracks.insert(2, b);
            tm.merge_converged();
            let left: Vec<u32> = tm.tracks.keys().copied().collect();
            assert_eq!(left, vec![expect_survivor], "filter {filter}");
        }
    }

    #[test]
    fn drain_pool_skips_queued_tracks_without_a_decoder() {
        let mut tm = nc_mgr(DetectorConfig::default());
        let cfg = tm.cfg;
        let mut t = Track::new(1, 10, &cfg);
        t.keying = Some(KeyingEvidence::new(0, 0.0, 0));
        t.pending.push((1.0, 1.0, None, 0, 10.0, 0.0));
        tm.tracks.insert(1, t);
        assert!(tm.drain_pool().is_empty());
        assert_eq!(tm.tracks[&1].pending.len(), 1);
    }

    /// MAN-760: a batch with nothing queued returns no events and does not
    /// enter the rayon pool, with or without a decoding track.
    #[test]
    fn drain_pool_does_not_enter_the_pool_without_queued_input() {
        let mut tm = mgr_with_one_decoding_track();
        assert!(tm.drain_pool().is_empty());
        assert_eq!(tm.pool_passes, 0);
        let mut bare = nc_mgr(DetectorConfig::default());
        assert!(bare.drain_pool().is_empty());
        assert_eq!(bare.pool_passes, 0);
        // A queued track without a decoder is no work for the pool either
        // (`drain_pool_skips_queued_tracks_without_a_decoder`).
        let cfg = bare.cfg;
        let mut t = Track::new(2, 10, &cfg);
        t.keying = Some(KeyingEvidence::new(0, 0.0, 0));
        t.pending.push((1.0, 1.0, None, 0, 10.0, 0.0));
        bare.tracks.insert(2, t);
        assert!(bare.drain_pool().is_empty());
        assert_eq!(bare.pool_passes, 0);
    }

    /// MAN-760: a decoding track with queued input takes exactly one pass,
    /// and its decoder sees every queued hop.
    #[test]
    fn drain_pool_enters_the_pool_once_when_a_decoding_track_has_input() {
        let mut tm = mgr_with_one_decoding_track();
        queue_and_drain(&mut tm, 0, 8);
        assert_eq!(tm.pool_passes, 1);
        assert_eq!(tm.tracks[&1].decoder.as_ref().unwrap().hop_count(), 8);
        // The next, empty batch does not enter the pool again.
        assert!(tm.drain_pool().is_empty());
        assert_eq!(tm.pool_passes, 1);
    }

    /// MAN-117: a manager holding one decoding track (track 1, decoder
    /// leased), for the `pending` recycling tests below.
    fn mgr_with_one_decoding_track() -> TrackManager {
        let mut tm = nc_mgr(DetectorConfig::default());
        let cfg = tm.cfg;
        let mut t = Track::new(1, 10, &cfg);
        t.keying = Some(KeyingEvidence::new(0, 0.0, 0));
        t.decoder = Some(TrackDecoder::new(1, DecodeConfig::default()));
        tm.tracks.insert(1, t);
        tm
    }

    /// MAN-117: queue `hops` entries on track 1 as `queue_input` would,
    /// then run the decoder pool once, as `process_hops` does per batch.
    fn queue_and_drain(tm: &mut TrackManager, first_hop: u64, hops: u64) {
        let t = tm.tracks.get_mut(&1).unwrap();
        for m in first_hop..first_hop + hops {
            let amp = if (m / 20) % 2 == 0 { 1.0 } else { 0.05 };
            t.pending
                .push((amp, amp * amp, Some(1e-6), m * 256, 20.0, 14_000_000.0));
        }
        tm.drain_pool();
    }

    #[test]
    fn drain_pool_keeps_each_decoding_tracks_pending_capacity() {
        let mut tm = mgr_with_one_decoding_track();
        for batch in 0..2u64 {
            queue_and_drain(&mut tm, batch * 8, 8);
            let t = &tm.tracks[&1];
            assert_eq!(t.pending.len(), 0, "batch {batch}: pending not drained");
            assert!(
                t.pending.capacity() >= 8,
                "batch {batch}: capacity {} after the pool ran",
                t.pending.capacity()
            );
            assert_eq!(t.decoder.as_ref().unwrap().hop_count(), (batch + 1) * 8);
        }
    }

    #[test]
    fn drain_pool_releases_a_pending_backlog_above_the_retention_bound() {
        let mut tm = mgr_with_one_decoding_track();
        queue_and_drain(&mut tm, 0, 200);
        let t = &tm.tracks[&1];
        assert_eq!(t.pending.len(), 0);
        assert!(
            t.pending.capacity() <= PENDING_RETAIN_ENTRIES,
            "capacity {} kept after a 200-hop backlog",
            t.pending.capacity()
        );
        assert_eq!(t.decoder.as_ref().unwrap().hop_count(), 200);
    }

    #[test]
    fn unqualified_backlog_is_bounded() {
        let mut tm = nc_mgr(nc_cfg(20_000));
        let mut most = 0;
        nc_drive(
            &mut tm,
            0,
            12_000,
            |_| nc_tone(10, true, 30.0),
            |tm, _| {
                for t in tm.tracks.values() {
                    most = most.max(t.pending.len());
                }
            },
        );
        assert_eq!(tm.close_counts().not_cw, 0);
        assert!(most > MAX_UNQUALIFIED_BACKLOG, "{most}");
        assert!(
            most <= MAX_UNQUALIFIED_BACKLOG + MAX_UNQUALIFIED_BACKLOG / 4,
            "{most}"
        );
    }

    #[test]
    fn unqualified_track_at_finish_emits_nothing() {
        let mut tm = nc_mgr(DetectorConfig::default());
        let mut events = Vec::new();
        for i in 0..400u64 {
            let m = 250 * 15 + i;
            events.extend(tm.process_hops(&[hop(m, nc_tone(10, true, 30.0))], |m| m));
        }
        assert!(tm
            .tracks
            .values()
            .any(|t| t.keying.is_some() && !t.pending.is_empty()));
        events.extend(tm.finish());
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn confirmations_count_every_promotion_qualified_or_not() {
        for filter in [true, false] {
            let mut tm = nc_mgr(DetectorConfig {
                non_cw_filter: filter,
                ..DetectorConfig::default()
            });
            let promoted = nc_drive(
                &mut tm,
                0,
                1500,
                |i| {
                    let mut p = nc_tone(10, nc_keyed(i), 30.0);
                    p[40] = nc_db(30.0);
                    p
                },
                |_, _| {},
            );
            assert_eq!(tm.confirmations(), 2, "filter {filter}");
            assert_eq!(
                promoted.len(),
                if filter { 1 } else { 2 },
                "filter {filter}"
            );
        }
    }

    #[test]
    fn filter_on_is_deterministic() {
        let run = || {
            let mut tm = nc_mgr(nc_cfg(1000));
            let promoted = nc_drive(
                &mut tm,
                0,
                2000,
                |i| {
                    let mut p = nc_tone(10, nc_keyed(i), 30.0);
                    p[40] = nc_db(30.0);
                    if nc_keyed(i / 3) {
                        p[20..=30].iter_mut().for_each(|x| *x = nc_db(25.0));
                    }
                    p
                },
                |_, _| {},
            );
            format!(
                "{promoted:?} {:?} {}",
                tm.close_counts(),
                tm.confirmations()
            )
        };
        assert_eq!(run(), run());
    }

    /// Qualify a keyed tone, then key down for good; returns the hop
    /// counter when `unkeyed` first counted and the last re-rise hop.
    fn nc_unkeyed_run(
        cfg: DetectorConfig,
        steady_hops: u64,
        mut at: impl FnMut(&mut TrackManager, u64),
    ) -> (TrackManager, Option<(u64, u64)>) {
        let mut tm = nc_mgr(cfg);
        let used = nc_qualify(&mut tm);
        let mut last_rise = 0;
        let mut closed = None;
        nc_drive(
            &mut tm,
            used,
            steady_hops,
            |_| nc_tone(10, true, 30.0),
            |tm, i| {
                at(tm, i);
                if let Some(ev) = tm.tracks.values().find_map(|t| t.keying.as_ref()) {
                    last_rise = ev.last_rise_hop.max(ev.last_char_hop);
                }
                if tm.close_counts().unkeyed == 1 && closed.is_none() {
                    closed = Some((tm.hop_counter, last_rise));
                    // MAN-171 cooldown on the closed track's channel.
                    assert!(tm.channel_cooldown_until[10] > tm.hop_counter);
                }
            },
        );
        (tm, closed)
    }

    #[test]
    fn unkeyed_active_track_closes_after_unkeyed_close_hops() {
        let (tm, closed) = nc_unkeyed_run(nc_cfg(500), 800, |_, _| {});
        let (at, last_rise) = closed.expect("closed Unkeyed");
        assert_eq!(at - last_rise, 500);
        assert_eq!(tm.close_counts().unkeyed, 1);
    }

    #[test]
    fn callsign_read_suppresses_the_unkeyed_close() {
        let (tm, closed) = nc_unkeyed_run(nc_cfg(500), 1200, |tm, i| {
            if i == 0 {
                let ev = tm
                    .tracks
                    .values_mut()
                    .find_map(|t| t.keying.as_mut())
                    .unwrap();
                for c in "K5ARH".chars() {
                    ev.note_char(0, Some(c));
                }
                ev.end_word();
                assert!(ev.callsign_read);
            }
        });
        assert!(closed.is_none());
        assert_eq!(tm.close_counts().unkeyed, 0);
    }

    #[test]
    fn decoded_characters_restart_the_unkeyed_timer() {
        let mut char_hop = 0;
        let (_, closed) = nc_unkeyed_run(nc_cfg(500), 1200, |tm, i| {
            if i == 300 {
                char_hop = tm.hop_counter;
                let ev = tm
                    .tracks
                    .values_mut()
                    .find_map(|t| t.keying.as_mut())
                    .unwrap();
                ev.note_char(char_hop, Some('E'));
            }
        });
        let (at, _) = closed.expect("closed Unkeyed");
        assert_eq!(at, char_hop + 500);
    }

    #[test]
    fn unkeyed_close_starts_the_respawn_cooldown() {
        // `nc_unkeyed_run` asserts the cooldown at the close hop.
        let (tm, closed) = nc_unkeyed_run(nc_cfg(500), 800, |_, _| {});
        assert!(closed.is_some());
        assert!(tm.channel_cooldown_until[10] > 0);
        assert!(tm.tracks.values().all(|t| t.birth_channel.abs_diff(10) > 1));
    }

    #[test]
    fn filter_off_never_closes_unkeyed() {
        let mut tm = nc_mgr(DetectorConfig {
            non_cw_filter: false,
            unkeyed_close_hops: 500,
            ..DetectorConfig::default()
        });
        nc_drive(
            &mut tm,
            0,
            600,
            |i| nc_tone(10, nc_keyed(i), 30.0),
            |_, _| {},
        );
        nc_drive(&mut tm, 600, 1500, |_| nc_tone(10, true, 30.0), |_, _| {});
        let c = tm.close_counts();
        assert_eq!((c.unkeyed, c.not_cw), (0, 0));
        assert!(tm.tracks.values().all(|t| t.keying.is_none()));
    }

    // ---- MAN-108 (SPEC §2.4): DORMANT re-acquisition, TrackManager ----

    /// Per-hop key state for `text`: `dit` hops per dit, 3-dit character
    /// and 7-dit word gaps, and a trailing 7-dit gap.
    fn rq_keying(text: &str, dit: usize) -> Vec<bool> {
        let mut out = Vec::new();
        let mut push = |on: bool, hops: usize| out.extend(std::iter::repeat_n(on, hops));
        for (wi, word) in text.split(' ').enumerate() {
            if wi > 0 {
                push(false, 7 * dit);
            }
            for (ci, c) in word.chars().enumerate() {
                if ci > 0 {
                    push(false, 3 * dit);
                }
                let pat = manta_decode::tree::pattern_for(c).unwrap();
                for (ei, e) in pat.chars().enumerate() {
                    if ei > 0 {
                        push(false, dit);
                    }
                    push(true, if e == '.' { dit } else { 3 * dit });
                }
            }
        }
        push(false, 7 * dit);
        out
    }

    /// `text` keyed at +30 dB on channel `ch`, one power vector per hop.
    fn rq_keyed(text: &str, dit: usize, ch: usize) -> Vec<Vec<f32>> {
        rq_keying(text, dit)
            .into_iter()
            .map(|on| nc_tone(ch, on, 30.0))
            .collect()
    }

    fn rq_quiet(hops: u64) -> Vec<Vec<f32>> {
        (0..hops).map(|_| quiet_power(NC_N)).collect()
    }

    /// 22-hop dits: ~17 WPM.
    const RQ_DIT: usize = 22;
    const RQ_TEXT: &str = "CQ DE W1AW W1AW K";

    /// A warmed-up 64-channel manager, MAN-313 filter off (the decoder is
    /// leased at promotion) unless `cfg` says otherwise.
    fn rq_mgr(reacquire_hops: u64) -> TrackManager {
        nc_mgr(DetectorConfig {
            non_cw_filter: false,
            reacquire_hops,
            ..DetectorConfig::default()
        })
    }

    /// Feeds `powers` through `process_hops` in `batch`-hop slices; `m`
    /// continues from `tm.hop_counter`. `each` runs after every slice.
    fn rq_feed(
        tm: &mut TrackManager,
        powers: &[Vec<f32>],
        batch: usize,
        mut each: impl FnMut(&TrackManager, &[DecoderEvent]),
    ) -> Vec<DecoderEvent> {
        let mut events = Vec::new();
        for slice in powers.chunks(batch) {
            let hops: Vec<HopOutput> = slice
                .iter()
                .enumerate()
                .map(|(i, p)| hop(tm.hop_counter + i as u64, p.clone()))
                .collect();
            let out = tm.process_hops(&hops, |m| m);
            each(tm, &out);
            events.extend(out);
        }
        events
    }

    fn rq_promoted_ids(events: &[DecoderEvent]) -> Vec<u32> {
        events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::TrackPromoted { track_id, .. } => Some(*track_id),
                _ => None,
            })
            .collect()
    }

    fn rq_chars(events: &[DecoderEvent], after_ts: u64) -> Vec<(u32, char)> {
        events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded {
                    track_id,
                    sample_ts,
                    glyph,
                    ..
                } if *sample_ts > after_ts => glyph.text_char().map(|c| (*track_id, c)),
                _ => None,
            })
            .collect()
    }

    /// Keyed, `gap` quiet hops, keyed again, in 16-hop batches (`decode`'s
    /// 4096-sample chunks). Returns the batch events, the `finish()`
    /// events and the hop the second transmission starts on.
    fn rq_fade_scene(
        tm: &mut TrackManager,
        gap: u64,
        second_ch: usize,
    ) -> (Vec<DecoderEvent>, Vec<DecoderEvent>, u64) {
        let mut events = rq_feed(tm, &rq_keyed(RQ_TEXT, RQ_DIT, 10), 16, |_, _| {});
        events.extend(rq_feed(tm, &rq_quiet(gap), 16, |_, _| {}));
        let back = tm.hop_counter;
        events.extend(rq_feed(
            tm,
            &rq_keyed(RQ_TEXT, RQ_DIT, second_ch),
            16,
            |_, _| {},
        ));
        let fin = tm.finish();
        (events, fin, back)
    }

    #[test]
    fn fading_decoded_track_is_reacquired_under_the_same_id() {
        let mut tm = rq_mgr(DetectorConfig::default().reacquire_hops);
        // 8 s: past the 5 s hang, inside the 10 s window.
        let (events, fin, back) = rq_fade_scene(&mut tm, 3000, 10);
        let promoted = rq_promoted_ids(&events);
        assert_eq!(promoted.len(), 1, "{promoted:?}");
        let id = promoted[0];
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, DecoderEvent::TrackClosed { .. })),
            "no track may close before finish()"
        );
        assert_eq!(tm.reacquisition_count(), 1);
        let after = rq_chars(&events, back);
        assert!(!after.is_empty(), "the second transmission decoded nothing");
        assert!(after.iter().all(|&(t, _)| t == id), "{after:?}");
        assert!(fin.contains(&DecoderEvent::TrackClosed {
            track_id: id,
            closure: ClosureKind::SignalEnded,
        }));
    }

    #[test]
    fn gap_longer_than_hang_plus_reacquire_closes_signal_ended_and_respawns() {
        let cfg = DetectorConfig::default();
        let mut tm = rq_mgr(cfg.reacquire_hops);
        // Keyed, then 16 s of quiet, one hop per batch so each hop's state
        // is seen: the drop hop is the last ACTIVE -> HANG.
        let mut scene = rq_keyed(RQ_TEXT, RQ_DIT, 10);
        scene.extend(rq_quiet(6000));
        let mut prev = BTreeMap::new();
        let mut drop_hop = BTreeMap::new();
        let mut close_hop = None;
        let mut events = rq_feed(&mut tm, &scene, 1, |tm, out| {
            for (&id, t) in &tm.tracks {
                if prev.get(&id) == Some(&LifecycleState::Active)
                    && t.state() == LifecycleState::Hang
                {
                    drop_hop.insert(id, tm.hop_counter);
                }
                prev.insert(id, t.state());
            }
            for e in out {
                if let DecoderEvent::TrackClosed {
                    track_id,
                    closure: ClosureKind::SignalEnded,
                } = e
                {
                    close_hop = Some((*track_id, tm.hop_counter));
                }
            }
        });
        let id = rq_promoted_ids(&events)[0];
        let (closed_id, close_hop) = close_hop.expect("closed SignalEnded");
        assert_eq!(closed_id, id);
        let drop_hop = drop_hop[&id];
        // The drop hop is the hang's first hop.
        assert_eq!(close_hop - drop_hop + 1, cfg.hang_hops + cfg.reacquire_hops);
        events.extend(rq_feed(
            &mut tm,
            &rq_keyed(RQ_TEXT, RQ_DIT, 10),
            16,
            |_, _| {},
        ));
        let promoted = rq_promoted_ids(&events);
        assert_eq!(promoted.len(), 2, "{promoted:?}");
        assert_ne!(promoted[1], id);
        assert_eq!(tm.reacquisition_count(), 0);
    }

    #[test]
    fn undecoded_track_closes_at_hang_hops_as_before() {
        let cfg = DetectorConfig::default();
        let mut tm = rq_mgr(cfg.reacquire_hops);
        // An unmodulated carrier: promoted, never decodes a character.
        let carrier: Vec<Vec<f32>> = (0..600).map(|_| nc_tone(10, true, 30.0)).collect();
        let events = rq_feed(&mut tm, &carrier, 16, |_, _| {});
        assert!(rq_chars(&events, 0).is_empty());
        let id = rq_promoted_ids(&events)[0];
        let mut drop_hop = None;
        let mut gone_hop = None;
        rq_feed(&mut tm, &rq_quiet(3000), 1, |tm, _| {
            match tm.tracks.get(&id) {
                Some(t) if t.state() == LifecycleState::Hang && drop_hop.is_none() => {
                    drop_hop = Some(tm.hop_counter);
                }
                None if gone_hop.is_none() => gone_hop = Some(tm.hop_counter),
                _ => {}
            }
        });
        assert_eq!(gone_hop.unwrap() - drop_hop.unwrap() + 1, cfg.hang_hops);
        assert_eq!(tm.close_counts().hang_expired, 1);
        assert_eq!(tm.reacquisition_count(), 0);
    }

    #[test]
    fn dormant_track_has_no_decoder_and_frozen_centroid() {
        let cfg = DetectorConfig::default();
        let mut tm = rq_mgr(cfg.reacquire_hops);
        let events = rq_feed(&mut tm, &rq_keyed(RQ_TEXT, RQ_DIT, 10), 16, |_, _| {});
        let id = rq_promoted_ids(&events)[0];
        rq_feed(&mut tm, &rq_quiet(cfg.hang_hops + 200), 16, |_, _| {});
        let track = &tm.tracks[&id];
        assert_eq!(track.state(), LifecycleState::Dormant);
        assert!(track.decoder.is_none());
        assert_eq!(tm.decoding_track_count(), 0);
        let center = track.center;
        // A +20 dB neighbour two channels up (MAN-197's drag) for 2000
        // hops: the dormant centroid must not move.
        let neighbour: Vec<Vec<f32>> = (0..2000).map(|_| nc_tone(12, true, 20.0)).collect();
        rq_feed(&mut tm, &neighbour, 1, |tm, _| {
            let t = &tm.tracks[&id];
            assert_eq!(t.state(), LifecycleState::Dormant);
            assert_eq!(t.center, center);
        });
    }

    /// Runs keyed text then `quiet` hops; the batch events.
    fn rq_fade_out(reacquire_hops: u64, quiet: u64) -> Vec<DecoderEvent> {
        let mut tm = rq_mgr(reacquire_hops);
        let mut events = rq_feed(&mut tm, &rq_keyed(RQ_TEXT, RQ_DIT, 10), 16, |_, _| {});
        events.extend(rq_feed(&mut tm, &rq_quiet(quiet), 16, |_, _| {}));
        events
    }

    #[test]
    fn dormancy_flush_matches_hang_expired_flush() {
        let quiet = DetectorConfig::default().hang_hops + 100;
        let dormant = rq_fade_out(DetectorConfig::default().reacquire_hops, quiet);
        let closed = rq_fade_out(0, quiet);
        assert!(closed
            .iter()
            .any(|e| matches!(e, DecoderEvent::TrackClosed { .. })));
        let without_close: Vec<DecoderEvent> = closed
            .into_iter()
            .filter(|e| !matches!(e, DecoderEvent::TrackClosed { .. }))
            .collect();
        assert_eq!(dormant, without_close);
    }

    #[test]
    fn woken_track_is_not_closed_unkeyed_immediately() {
        // MAN-313 filter on; this step-only harness decodes nothing, so
        // the reacquirable latch is set by hand.
        let cfg = nc_cfg(500);
        let mut tm = nc_mgr(cfg);
        let used = nc_qualify(&mut tm);
        let id = *tm.tracks.keys().next().unwrap();
        tm.tracks.get_mut(&id).unwrap().lifecycle.set_reacquirable();
        nc_drive(
            &mut tm,
            used,
            cfg.hang_hops + 100,
            |_| quiet_power(NC_N),
            |_, _| {},
        );
        assert_eq!(tm.tracks[&id].state(), LifecycleState::Dormant);
        // Key down for good: wake, then no further keying.
        let start = used + cfg.hang_hops + 100;
        let mut woke = None;
        nc_drive(
            &mut tm,
            start,
            600,
            |_| nc_tone(10, true, 30.0),
            |tm, _| {
                if woke.is_none() && tm.tracks[&id].state() == LifecycleState::Active {
                    woke = Some(tm.hop_counter);
                }
                if let Some(w) = woke {
                    if tm.hop_counter - w < cfg.unkeyed_close_hops {
                        assert!(
                            tm.tracks.contains_key(&id),
                            "closed at {}",
                            tm.hop_counter - w
                        );
                    }
                }
            },
        );
        assert!(woke.is_some());
        assert_eq!(tm.reacquisition_count(), 1);
        assert_eq!(
            tm.close_counts().unkeyed,
            1,
            "it still closes Unkeyed later"
        );
    }

    fn rq_speed_updates(events: &[DecoderEvent], id: u32) -> Vec<f32> {
        events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::SpeedUpdate { track_id, wpm } if *track_id == id => Some(*wpm),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn dormancy_and_wake_in_one_batch_keep_old_decoder_events_first() {
        let hang = DetectorConfig::default().hang_hops;
        // Batch A: the old signal speeds up (14-hop dits) and fades past
        // the hang, so the old decoder's `SpeedUpdate`s (sort key ts 0) all
        // come out of the DORMANT-entry flush. Batch B: the signal returns
        // slower (30-hop dits), so the woken decoder reports its own.
        let mut a = rq_keyed("W1AW W1AW W1AW", 14, 10);
        a.extend(rq_quiet(hang + 200));
        let b = rq_keyed(RQ_TEXT, 30, 10);
        let run = |batches: &[Vec<Vec<f32>>]| {
            let mut tm = rq_mgr(DetectorConfig::default().reacquire_hops);
            let events = rq_feed(&mut tm, &rq_keyed(RQ_TEXT, RQ_DIT, 10), 16, |_, _| {});
            let id = rq_promoted_ids(&events)[0];
            let out: Vec<Vec<DecoderEvent>> = batches
                .iter()
                .map(|batch| rq_feed(&mut tm, batch, batch.len(), |_, _| {}))
                .collect();
            assert_eq!(tm.reacquisition_count(), 1);
            (id, out)
        };
        let (id, split) = run(&[a.clone(), b.clone()]);
        let old = rq_speed_updates(&split[0], id);
        let new = rq_speed_updates(&split[1], id);
        assert!(!old.is_empty() && !new.is_empty(), "{old:?} {new:?}");
        let mut ab = a;
        ab.extend(b);
        let (_, one) = run(&[ab]);
        let both = rq_speed_updates(&one[0], id);
        assert_eq!(both, [old, new].concat());
    }

    #[test]
    fn second_station_inside_the_window_wakes_the_dormant_track() {
        // The accepted trade-off (MAN-108 D5): a different station keying up
        // on an owned channel inside the window wakes the old track.
        let mut tm = rq_mgr(DetectorConfig::default().reacquire_hops);
        let (events, _, back) = rq_fade_scene(&mut tm, 3000, 11);
        let promoted = rq_promoted_ids(&events);
        assert_eq!(promoted.len(), 1, "{promoted:?}");
        let after = rq_chars(&events, back);
        assert!(!after.is_empty());
        assert!(after.iter().all(|&(t, _)| t == promoted[0]), "{after:?}");
        assert_eq!(tm.reacquisition_count(), 1);
    }

    #[test]
    fn reacquire_zero_is_pre_man108() {
        let mut tm = rq_mgr(0);
        let (events, _, _) = rq_fade_scene(&mut tm, 3000, 10);
        let promoted = rq_promoted_ids(&events);
        assert_eq!(promoted.len(), 2, "{promoted:?}");
        let (first, second) = (promoted[0], promoted[1]);
        assert_ne!(first, second);
        let close = events
            .iter()
            .position(|e| {
                *e == DecoderEvent::TrackClosed {
                    track_id: first,
                    closure: ClosureKind::SignalEnded,
                }
            })
            .expect("the first track closes SignalEnded");
        let second_promo = events
            .iter()
            .position(|e| matches!(e, DecoderEvent::TrackPromoted { track_id, .. } if *track_id == second))
            .unwrap();
        assert!(close < second_promo);
        assert_eq!(tm.reacquisition_count(), 0);
    }

    /// MAN-312 (SPEC §2.7): the live-channel rule. Rig audio is too narrow
    /// for the detector; a KiwiSDR's ±5 kHz holds 105 channels with one
    /// channel of margin; a full-Nyquist source is every channel.
    #[test]
    fn crash_live_channels_follows_the_passband() {
        assert!(
            crash_live_channels(48_000.0, (300.0, 3000.0))
                < manta_dsp::crash::CRASH_MIN_LIVE_CHANNELS
        );
        assert_eq!(crash_live_channels(96_000.0, (-5000.0, 5000.0)), 105);
        assert_eq!(crash_live_channels(96_000.0, (-48_000.0, 48_000.0)), 1024);
    }

    // ---- MAN-108 review round 1 (PR #344): DORMANT vs MAN-312's
    // suppressed static crashes ----

    /// The static-crash detector arms on `CRASH_MIN_LIVE_CHANNELS` (96)
    /// live channels; the 64-channel `NC_N` harness cannot fire one, so
    /// these tests run a 128-channel manager.
    const SC_N: usize = 128;

    /// A band-wide static crash: every channel lifted `db` over the
    /// -90 dBFS quiet floor, peaking `peak_extra_db` higher on `peak_ch`
    /// (a real crash's channelizer smear peaks somewhere; here it lands
    /// on the tracked channel, so the dormant track's max-power
    /// selection keeps reading it).
    fn sc_crash(db: f32, peak_ch: usize, peak_extra_db: f32) -> Vec<f32> {
        let mut p = vec![1e-9 * 10f32.powf(db / 10.0); SC_N];
        p[peak_ch] *= 10f32.powf(peak_extra_db / 10.0);
        p
    }

    /// The quiet floor with a +30 dB tone on channel 10.
    fn sc_tone() -> Vec<f32> {
        let mut p = quiet_power(SC_N);
        p[10] = nc_db(30.0);
        p
    }

    /// A promoted, qualified track on channel 10 (non-CW filter off, RTTY
    /// filter off -- pure lifecycle), latched `reacquirable` by hand (this
    /// step-only harness decodes nothing, like
    /// `woken_track_is_not_closed_unkeyed_immediately`), then faded quiet
    /// for `quiet_hops` hops so it sits DORMANT.
    fn sc_dormant_track(cfg: &DetectorConfig, quiet_hops: u64) -> (TrackManager, u32) {
        let mut tm = TrackManager::new(SC_N, 96_000.0, 14_000_000.0, *cfg, DecodeConfig::default());
        feed_warmup(&mut tm, SC_N);
        let mut id = None;
        for i in 0..60 {
            let m = 250 * 15 + i;
            let (_, promoted, _) = tm.step_hop(&hop(m, sc_tone()), m);
            if let Some(DecoderEvent::TrackPromoted { track_id, .. }) = promoted.first() {
                id = Some(*track_id);
            }
        }
        let id = id.expect("the tone never promoted");
        tm.tracks.get_mut(&id).unwrap().lifecycle.set_reacquirable();
        for i in 0..quiet_hops {
            let m = 250 * 15 + 60 + i;
            let p = quiet_power(SC_N);
            tm.step_hop(&hop(m, p), m);
        }
        assert_eq!(
            tm.tracks[&id].state(),
            LifecycleState::Dormant,
            "the fade must have reached DORMANT"
        );
        (tm, id)
    }

    /// A crash that starts before the wake's 19 confirm hops are done must
    /// not finish them: the gate's EMA is held through a suppressed crash,
    /// so its `rise` is not evidence the signal returned (MAN-312 freezes
    /// a CANDIDATE's confirm window for exactly this reason). The signal
    /// here is gone -- only the crash remains, peaking on the dormant
    /// track's own channel.
    #[test]
    fn suppressed_crash_cannot_finish_dormant_wake_confirmation() {
        let cfg = DetectorConfig {
            hang_hops: 10,
            confirm_hops: 19,
            non_cw_filter: false,
            rtty_filter: false,
            ..DetectorConfig::default()
        };
        // 70 quiet hops: the max-power tie moves selection to a flat
        // floor-level channel, `drop` fires at once, `hang_hops` more
        // hops reach DORMANT (~11), leaving ~59 of the window aged.
        let (mut tm, id) = sc_dormant_track(&cfg, 70);
        // The signal returns: the EMA needs ~14 hops to cross the rise
        // threshold again, then 4 more confirm hops accrue (of 19)...
        for _ in 0..17 {
            let m = tm.hop_counter;
            tm.step_hop(&hop(m, sc_tone()), m);
        }
        // ...then it disappears under a 20-hop band-wide crash.
        for i in 0..20 {
            let m = tm.hop_counter;
            tm.step_hop(&hop(m, sc_crash(26.0, 10, 4.0)), m);
            assert_eq!(
                tm.tracks.get(&id).map(|t| t.state()),
                Some(LifecycleState::Dormant),
                "suppressed crash hop {i}: the crash must not wake the track"
            );
        }
        assert_eq!(tm.static_crash_count(), 1);
        assert_eq!(tm.reacquisition_count(), 0);
        // After the crash the signal really returns: the wake still works.
        for _ in 0..(cfg.confirm_hops + 10) {
            let m = tm.hop_counter;
            tm.step_hop(&hop(m, sc_tone()), m);
        }
        assert_eq!(tm.tracks[&id].state(), LifecycleState::Active);
        assert_eq!(tm.reacquisition_count(), 1);
    }

    /// The freeze must not freeze the window itself: a suppressed crash
    /// still ages `reacquire_hops`, so a crash longer than the remaining
    /// window closes the track `HangExpired` mid-crash, as a HANG track's
    /// hang timer runs on the same held hops.
    #[test]
    fn suppressed_crash_still_ages_the_dormant_expiry() {
        let cfg = DetectorConfig {
            hang_hops: 10,
            confirm_hops: 19,
            non_cw_filter: false,
            reacquire_hops: 15,
            rtty_filter: false,
            ..DetectorConfig::default()
        };
        // 18 quiet hops: DORMANT from ~hop 11, ~7 of the 15 window hops
        // aged.
        let (mut tm, id) = sc_dormant_track(&cfg, 18);
        for _ in 0..20 {
            let m = tm.hop_counter;
            tm.step_hop(&hop(m, sc_crash(26.0, 10, 4.0)), m);
        }
        assert!(!tm.tracks.contains_key(&id), "the window must expire");
        assert_eq!(tm.close_counts().hang_expired, 1);
        assert_eq!(tm.static_crash_count(), 1);
        assert_eq!(tm.reacquisition_count(), 0);
    }

    // ---- MAN-199: one close routine ----

    /// MAN-199: a manager holding one track (plus, for a merge, its
    /// survivor) whose decoder was fed `PARIS` with no trailing gap, so `S`
    /// is still an open character: "PARI" decoded live, `S` buffered.
    fn man199_buffered(has_emitted: bool, survivor: bool) -> (TrackManager, u32) {
        let mut tm = TrackManager::new(64, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
        tm.spawn(10);
        if survivor {
            tm.spawn(40);
        }
        let id = *tm.tracks.keys().next().unwrap();
        let mut decoder = TrackDecoder::new(id, DecodeConfig::default());
        let live: String = rect_envelope_hops("PARIS", 18)
            .iter()
            .enumerate()
            .flat_map(|(i, &a)| decoder.push_envelope(a, i as u64))
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded { glyph, .. } => glyph.text_char(),
                _ => None,
            })
            .collect();
        assert_eq!(live, "PARI", "fixture: S must still be buffered");
        let track = tm.tracks.get_mut(&id).unwrap();
        track.decoder = Some(decoder);
        track.qualified = true;
        track.has_emitted = has_emitted;
        (tm, id)
    }

    fn man199_text(events: &[DecoderEvent]) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                DecoderEvent::CharDecoded { glyph, .. } => glyph.text_char(),
                _ => None,
            })
            .collect()
    }

    /// MAN-199: every close site flushes through `Track::close`, so for the
    /// same track state every forced close produces the same flush, every
    /// speed-only close the same flush, and a `TrackClosed` (or a reported
    /// closed id) follows iff the track had emitted or the flush produced
    /// an event -- whether or not it had emitted before.
    #[test]
    fn every_close_site_flushes_the_same_way_for_the_same_state() {
        for has_emitted in [true, false] {
            let mut forced: Vec<(String, Vec<DecoderEvent>)> = Vec::new();
            let mut speed_only: Vec<(String, Vec<DecoderEvent>)> = Vec::new();
            // `finish` / `finish_for_discontinuity`: split the flush from
            // the closures.
            for discontinuity in [false, true] {
                let (mut tm, id) = man199_buffered(has_emitted, false);
                let all = if discontinuity {
                    tm.finish_for_discontinuity()
                } else {
                    tm.finish()
                };
                let (closes, flush): (Vec<_>, Vec<_>) = all
                    .into_iter()
                    .partition(|e| matches!(e, DecoderEvent::TrackClosed { .. }));
                assert_eq!(
                    closes.len(),
                    usize::from(has_emitted || !flush.is_empty()),
                    "discontinuity={discontinuity} has_emitted={has_emitted}: {closes:?}"
                );
                assert!(closes.iter().all(|e| event_track_id(e) == id));
                let site = format!("close_all(discontinuity={discontinuity})");
                if discontinuity {
                    speed_only.push((site, flush));
                } else {
                    forced.push((site, flush));
                }
            }
            // DORMANT entry: a forced flush, and the track lives on.
            {
                let (mut tm, id) = man199_buffered(has_emitted, false);
                let flush = tm.tracks.get_mut(&id).unwrap().go_dormant(None);
                forced.push(("go_dormant".into(), flush));
            }
            for reason in [
                CloseReason::HangExpired,
                CloseReason::Silent,
                CloseReason::Unkeyed,
                CloseReason::NotCw,
                CloseReason::Rtty,
                CloseReason::Merged,
                CloseReason::Evicted,
            ] {
                let merged = reason == CloseReason::Merged;
                let (mut tm, id) = man199_buffered(has_emitted, merged);
                let survivor = merged.then(|| *tm.tracks.keys().nth(1).unwrap());
                let (closed, flush) = tm.close_track(id, reason, survivor);
                assert!(
                    !tm.tracks.contains_key(&id),
                    "{reason:?} must remove the track"
                );
                assert_eq!(
                    closed.is_some(),
                    has_emitted || !flush.is_empty(),
                    "{reason:?} has_emitted={has_emitted}: closed={closed:?}"
                );
                if let Some((_, kind)) = closed {
                    let want = if reason == CloseReason::HangExpired {
                        ClosureKind::SignalEnded
                    } else {
                        ClosureKind::Bookkeeping {
                            survivor_track_id: survivor,
                        }
                    };
                    assert_eq!(kind, want, "{reason:?}");
                }
                if let Some(s) = survivor {
                    assert!(
                        tm.tracks[&s].has_emitted,
                        "MAN-174: a reported merge names its survivor, which then owes a TrackClosed"
                    );
                }
                let site = format!("close_track({reason:?})");
                if reason.flush() == CloseFlush::Forced {
                    forced.push((site, flush));
                } else {
                    speed_only.push((site, flush));
                }
            }
            assert_eq!(forced.len(), 3);
            assert_eq!(speed_only.len(), 7);
            // `close_all` returns its flush in SPEC §6 order; compare every
            // site's flush in that order.
            for (_, flush) in forced.iter_mut().chain(speed_only.iter_mut()) {
                flush.sort_by_key(|e| (event_sample_ts(e), event_track_id(e)));
            }
            for (site, flush) in &forced {
                assert_eq!(
                    man199_text(flush),
                    "S",
                    "{site} (has_emitted={has_emitted}) must force the buffered S out: {flush:?}"
                );
                assert_eq!(flush, &forced[0].1, "{site} must flush as {}", forced[0].0);
            }
            for (site, flush) in &speed_only {
                assert_eq!(
                    man199_text(flush),
                    "",
                    "{site} (has_emitted={has_emitted}) must not force an open mark (PR #154 \
                     round 7): {flush:?}"
                );
                assert!(
                    !flush.is_empty(),
                    "{site}: the speed-only flush reports the final speed"
                );
                assert_eq!(
                    flush, &speed_only[0].1,
                    "{site} must flush as {}",
                    speed_only[0].0
                );
            }
        }
    }

    /// MAN-199, the ticket's second scenario end to end: a track that has
    /// not yet emitted, with a decoded character buffered, closes by hang
    /// expiry inside `process_hops`; the buffered character is emitted
    /// before its `TrackClosed`.
    #[test]
    fn hang_expiry_emits_the_buffered_character_before_track_closed() {
        let small_cfg = cfg(); // confirm_hops=5, hang_hops=10
        let (mut tm, id) = man199_buffered(false, false);
        let decoder = tm.tracks.get_mut(&id).unwrap().decoder.take();
        {
            let track = tm.tracks.get_mut(&id).unwrap();
            for _ in 1..small_cfg.confirm_hops {
                track.lifecycle.on_hop(true, false, false);
            }
            assert_eq!(track.state(), LifecycleState::Active);
        }
        let n = 64;
        let quiet = quiet_power(n);
        let mut m = 0u64;
        for _ in 0..(small_cfg.hang_hops - 1) {
            tm.step_hop(&hop(m, quiet.clone()), m);
            m += 1;
        }
        assert_eq!(tm.tracks[&id].state(), LifecycleState::Hang);
        let track = tm.tracks.get_mut(&id).unwrap();
        track.decoder = decoder;
        track.has_emitted = false;
        let events = tm.process_hops(&[hop(m, quiet.clone())], |m| m);
        let s_at = events.iter().position(|e| {
            matches!(e, DecoderEvent::CharDecoded { track_id, glyph, .. }
                if *track_id == id && glyph.text_char() == Some('S'))
        });
        let closed_at = events.iter().position(|e| {
            matches!(
                e,
                DecoderEvent::TrackClosed {
                    track_id,
                    closure: ClosureKind::SignalEnded,
                } if *track_id == id
            )
        });
        let (Some(s_at), Some(closed_at)) = (s_at, closed_at) else {
            panic!("expected the buffered S and a SignalEnded TrackClosed, got {events:?}");
        };
        assert!(s_at < closed_at, "S must precede the close: {events:?}");
    }

    /// MAN-19 kept: a track promoted (filter off) and merged away in the
    /// same batch, with too little input for `Demod`'s init window, closes
    /// with nothing to flush and so gets no `TrackClosed`.
    #[test]
    fn a_close_with_nothing_to_flush_still_emits_no_track_closed() {
        let mut tm = TrackManager::new(64, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
        tm.spawn(10);
        tm.spawn(40);
        let ids: Vec<u32> = tm.tracks.keys().copied().collect();
        let (loser, survivor) = (ids[0], ids[1]);
        let track = tm.tracks.get_mut(&loser).unwrap();
        track.decoder = Some(TrackDecoder::new(loser, DecodeConfig::default()));
        track.qualified = true;
        track.pending = (0..100u64)
            .map(|i| (1.0, 1.0, None, i, 20.0, 14_000_000.0))
            .collect();
        let (closed, flush) = tm.close_track(loser, CloseReason::Merged, Some(survivor));
        assert!(flush.is_empty(), "nothing to flush: {flush:?}");
        assert_eq!(closed, None);
        assert!(!tm.tracks[&survivor].has_emitted);
    }

    /// MAN-313 kept: a promoted, unqualified track (no decoder) with a
    /// full queue closes `NotCw` with no events.
    #[test]
    fn unqualified_track_closed_not_cw_emits_nothing() {
        let mut tm = TrackManager::new(64, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
        tm.spawn(10);
        let id = *tm.tracks.keys().next().unwrap();
        let track = tm.tracks.get_mut(&id).unwrap();
        track.pending = rect_envelope_hops("PARIS", 18)
            .iter()
            .enumerate()
            .map(|(i, &a)| (a, a * a, None, i as u64, 20.0, 14_000_000.0))
            .collect();
        track.lead_in = vec![(1.0, 1.0, 0)];
        let (closed, flush) = tm.close_track(id, CloseReason::NotCw, None);
        assert_eq!(closed, None);
        assert!(flush.is_empty(), "{flush:?}");
    }

    // ---- MAN-199: hop history and the lead-in ----

    #[test]
    fn hop_history_distinguishes_not_yet_known_from_not_recorded() {
        let mut h = HopHistory::new(LEAD_IN_HOPS);
        assert!(matches!(
            h.get(0),
            HopRecord::NotRecorded(NotRecorded::BeforeSegment)
        ));
        for m in 10..=20u64 {
            h.record(m, m * 256, &[m as f32; 4], false);
        }
        assert!(matches!(h.get(21), HopRecord::NotYetKnown));
        assert!(matches!(
            h.get(9),
            HopRecord::NotRecorded(NotRecorded::BeforeSegment)
        ));
        match h.get(15) {
            HopRecord::Recorded(r) => {
                assert_eq!((r.m, r.sample_ts, r.power[0]), (15, 15 * 256, 15.0));
            }
            other => panic!("hop 15 is recorded, got {other:?}"),
        }
        let (before, short) = h.before(16, 4);
        assert_eq!(
            before.map(|r| r.m).collect::<Vec<_>>(),
            vec![12, 13, 14, 15]
        );
        assert_eq!(short, None);
        let (before, short) = h.before(16, 10);
        assert_eq!(before.count(), 6);
        assert_eq!(short, Some(NotRecorded::BeforeSegment));
        for m in 21..=90u64 {
            h.record(m, m * 256, &[m as f32; 4], false);
        }
        assert!(matches!(
            h.get(10),
            HopRecord::NotRecorded(NotRecorded::Overwritten)
        ));
        assert!(matches!(h.get(90), HopRecord::Recorded(_)));
        h.break_at_input_gap();
        for m in 91..=95u64 {
            h.record(m, m * 256, &[m as f32; 4], false);
        }
        assert!(matches!(
            h.get(90),
            HopRecord::NotRecorded(NotRecorded::BeforeInputGap)
        ));
        let (before, short) = h.before(96, LEAD_IN_HOPS);
        assert_eq!(before.count(), 5);
        assert_eq!(short, Some(NotRecorded::BeforeInputGap));

        // Pre-roll hops never reach `step_hop`, so they are never recorded.
        let mut tm = TrackManager::new(64, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
        tm.skip_preroll_hops(30);
        let hops: Vec<HopOutput> = (0..40).map(|m| hop(m, quiet_power(64))).collect();
        tm.process_hops(&hops, |m| m);
        assert!(matches!(
            tm.history.get(29),
            HopRecord::NotRecorded(NotRecorded::BeforeSegment)
        ));
        assert!(matches!(tm.history.get(30), HopRecord::Recorded(_)));
        assert!(matches!(tm.history.get(40), HopRecord::NotYetKnown));
    }

    /// MAN-199, the ticket's first scenario: energy steps up on channel 10
    /// after the floor has warmed; the candidate is born and confirmed some
    /// hops later. At promotion the track's lead-in holds the recorded hops
    /// before the promotion hop, every energy hop among them, ahead of the
    /// promotion hop's own queued entry; the first drain feeds them through
    /// the decoder without counting them toward its report cadence.
    #[test]
    fn promotion_replays_the_recorded_pre_promotion_hops_first() {
        let n = 64;
        let det = DetectorConfig {
            non_cw_filter: false,
            ..DetectorConfig::default()
        };
        let mut tm = TrackManager::new(n, 96_000.0, 14_000_000.0, det, DecodeConfig::default());
        feed_warmup(&mut tm, n);
        let onset = 250u64 * 15;
        let mut keyed = quiet_power(n);
        keyed[10] *= 100.0; // +20 dB
        let mut birth = None;
        let mut promoted = None;
        for m in onset..onset + 200 {
            tm.step_hop(&hop(m, keyed.clone()), m);
            if birth.is_none() && !tm.tracks.is_empty() {
                birth = Some(m);
            }
            if tm.tracks.values().any(|t| t.decoder.is_some()) {
                promoted = Some(m);
                break;
            }
        }
        let (Some(birth), Some(promoted)) = (birth, promoted) else {
            panic!("the step must spawn and promote a track: birth={birth:?}");
        };
        // Measured on efa79c4 (plan): birth 13 hops and promotion 31 hops
        // after onset. A detector change shows here first.
        assert_eq!((birth - onset, promoted - onset), (13, 31));
        let track = tm.tracks.values().find(|t| t.decoder.is_some()).unwrap();
        let ts: Vec<u64> = track.lead_in.iter().map(|&(_, _, ts)| ts).collect();
        let want: Vec<u64> = (promoted - LEAD_IN_HOPS as u64..promoted).collect();
        assert_eq!(
            ts, want,
            "the 64 recorded hops before promotion, oldest first"
        );
        assert!(
            (onset..promoted).all(|m| ts.contains(&m)),
            "every pre-promotion energy hop is replayed"
        );
        assert_eq!(track.lead_in_cut, LeadInCut::Full);
        assert_eq!(track.pending.first().map(|e| e.3), Some(promoted));
        let id = track.id;
        tm.drain_pool();
        let track = &tm.tracks[&id];
        assert!(track.lead_in.is_empty() && track.pending.is_empty());
        assert_eq!(
            track.decoder.as_ref().unwrap().hop_count(),
            1,
            "only the promotion hop counts toward the report cadence"
        );
    }

    /// MAN-199: a lead-in at stream start is short, holds only recorded
    /// hops (no synthetic entry), and says why it is short.
    #[test]
    fn lead_in_is_short_at_stream_start_and_says_why() {
        let n = 64;
        let mut tm = TrackManager::new(n, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
        let mut keyed = quiet_power(n);
        keyed[10] *= 100.0;
        for m in 0..20u64 {
            tm.history.record(m, m, &keyed, false);
        }
        tm.spawn(10);
        let id = *tm.tracks.keys().next().unwrap();
        let track = tm.tracks.get_mut(&id).unwrap();
        track.build_lead_in(
            &tm.history,
            &CenterIndex::new([], n),
            &tm.last_fed_hop,
            &tm.channel_cooldown_until,
            tm.hop_counter,
            20,
            LEAD_IN_HOPS,
            n,
        );
        assert_eq!(track.lead_in.len(), 20);
        assert_eq!(
            track.lead_in_cut,
            LeadInCut::NotRecorded(NotRecorded::BeforeSegment)
        );
        assert!(track
            .lead_in
            .iter()
            .all(|&(a, p, _)| p == keyed[10] && a == p.sqrt()));
    }

    /// MAN-199 x MAN-112: a lead-in replays the channel the live decoder
    /// feed would select, so a close neighbour's stronger channel inside
    /// this track's window is not replayed into its decoder. Fails if
    /// `build_lead_in` goes back to plain max-power selection (it would
    /// read channel 11).
    #[test]
    fn lead_in_skips_a_close_neighbours_channel() {
        let n = 64;
        let mut tm = TrackManager::new(n, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
        let mut power = quiet_power(n);
        power[10] *= 50.0;
        power[11] *= 400.0;
        for m in 0..20u64 {
            tm.history.record(m, m, &power, false);
        }
        tm.spawn(10);
        let id = *tm.tracks.keys().next().unwrap();
        let neighbour = id + 1_000;
        let centers = CenterIndex::new([(id, 10.0), (neighbour, 11.2)], n);
        let track = tm.tracks.get_mut(&id).unwrap();
        assert!(track.owned(n).contains(&11));
        track.build_lead_in(
            &tm.history,
            &centers,
            &tm.last_fed_hop,
            &tm.channel_cooldown_until,
            tm.hop_counter,
            20,
            LEAD_IN_HOPS,
            n,
        );
        assert_eq!(track.lead_in.len(), 20);
        assert!(
            track.lead_in.iter().all(|&(_, p, _)| p == power[10]),
            "lead-in read the neighbour's channel"
        );
    }

    /// MAN-199: an unknown input gap cuts the lead-in; every entry is
    /// recorded after it.
    #[test]
    fn an_input_gap_cuts_the_lead_in() {
        let n = 64;
        let mut tm = TrackManager::new(n, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
        let hops: Vec<HopOutput> = (0..40).map(|m| hop(m, quiet_power(n))).collect();
        tm.note_input_gap(20);
        tm.process_hops(&hops, |m| m);
        assert!(matches!(
            tm.history.get(19),
            HopRecord::NotRecorded(NotRecorded::BeforeInputGap)
        ));
        tm.spawn(10);
        let id = *tm.tracks.keys().next().unwrap();
        let track = tm.tracks.get_mut(&id).unwrap();
        track.build_lead_in(
            &tm.history,
            &CenterIndex::new([], n),
            &tm.last_fed_hop,
            &tm.channel_cooldown_until,
            tm.hop_counter,
            40,
            LEAD_IN_HOPS,
            n,
        );
        assert_eq!(track.lead_in.len(), 20);
        assert!(track.lead_in.iter().all(|&(_, _, ts)| ts >= 20));
        assert_eq!(
            track.lead_in_cut,
            LeadInCut::NotRecorded(NotRecorded::BeforeInputGap)
        );
    }

    /// MAN-199: a lead-in never re-reads hops a decoder on the same
    /// channels already consumed (DORMANT wake, eviction respawn).
    #[test]
    fn lead_in_skips_hops_a_previous_decoder_consumed() {
        let n = 64;
        let mut tm = TrackManager::new(n, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
        for m in 0..100u64 {
            tm.history.record(m, m, &quiet_power(n), false);
        }
        tm.last_fed_hop[11] = Some(80);
        tm.spawn(10);
        let id = *tm.tracks.keys().next().unwrap();
        let track = tm.tracks.get_mut(&id).unwrap();
        track.build_lead_in(
            &tm.history,
            &CenterIndex::new([], n),
            &tm.last_fed_hop,
            &tm.channel_cooldown_until,
            tm.hop_counter,
            100,
            LEAD_IN_HOPS,
            n,
        );
        let ts: Vec<u64> = track.lead_in.iter().map(|&(_, _, ts)| ts).collect();
        assert_eq!(ts, (81..100).collect::<Vec<u64>>());
        assert_eq!(track.lead_in_cut, LeadInCut::AlreadyFed(80));
    }

    /// MAN-199: the lead-in reaches the decoder ahead of the queued input,
    /// so a text split across the two decodes whole.
    #[test]
    fn lead_in_reaches_the_decoder_before_post_promotion_input() {
        let env = rect_envelope_hops("PARIS", 18);
        let env: Vec<f32> = env.into_iter().chain([0.0f32; 18 * 8]).collect();
        let k = env.len() / 2;
        let mut track = Track::new(1, 10, &cfg());
        track.decoder = Some(TrackDecoder::new(1, DecodeConfig::default()));
        track.lead_in = env[..k]
            .iter()
            .enumerate()
            .map(|(i, &a)| (a, a * a, i as u64))
            .collect();
        track.pending = env[k..]
            .iter()
            .enumerate()
            .map(|(i, &a)| (a, a * a, None, (k + i) as u64, 20.0, 14_000_000.0))
            .collect();
        let events = track.close(CloseFlush::Forced, None);
        assert_eq!(man199_text(&events), "PARIS");
        assert_eq!(
            track.decoder.as_ref().unwrap().hop_count(),
            (env.len() - k) as u64,
            "lead-in hops do not count toward the report cadence"
        );
    }

    /// MAN-199: a lead-in entry on a held crash hop takes the previous
    /// clean hop's values, and the hold history runs on into the queue.
    #[test]
    fn lead_in_takes_the_crash_hold() {
        let n = 64;
        let mut tm = TrackManager::new(n, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
        let mut clean = quiet_power(n);
        clean[10] = 4.0;
        let mut crash = quiet_power(n);
        crash[10] = 100.0;
        tm.history.record(0, 0, &clean, false);
        tm.history.record(1, 1, &crash, true);
        tm.spawn(10);
        let id = *tm.tracks.keys().next().unwrap();
        let track = tm.tracks.get_mut(&id).unwrap();
        track.build_lead_in(
            &tm.history,
            &CenterIndex::new([], n),
            &tm.last_fed_hop,
            &tm.channel_cooldown_until,
            tm.hop_counter,
            2,
            LEAD_IN_HOPS,
            n,
        );
        assert_eq!(track.lead_in, vec![(2.0, 4.0, 0), (2.0, 4.0, 1)]);
        assert_eq!(track.clean_hist.back(), Some(&(2.0, 4.0)));
    }

    /// MAN-199: in a batch, a track's events sort no earlier than its
    /// same-batch `TrackPromoted`, so lead-in output stamped before the
    /// promotion hop still follows it.
    #[test]
    fn a_tracks_promotion_sorts_before_its_lead_in_output() {
        let events = vec![
            DecoderEvent::word_boundary(1, 100),
            DecoderEvent::TrackPromoted {
                track_id: 1,
                sample_ts: 150,
                freq_hz: 14_000_000.0,
            },
            DecoderEvent::word_boundary(2, 120),
        ];
        let promoted: std::collections::HashMap<u32, u64> = [(1, 150)].into_iter().collect();
        let events = sequence_batch(events, Vec::new(), &promoted);
        let order: Vec<(u32, bool)> = events
            .iter()
            .map(|e| {
                (
                    event_track_id(e),
                    matches!(e, DecoderEvent::TrackPromoted { .. }),
                )
            })
            .collect();
        assert_eq!(order, vec![(2, false), (1, true), (1, false)]);
    }

    /// MAN-199: the lead-in is built from recorded power, never through the
    /// refiner: it neither feeds nor resets the refiner's delay line.
    #[test]
    fn lead_in_bypasses_the_refiner() {
        let n = 64;
        let mut tm = TrackManager::new(n, 96_000.0, 14_000_000.0, cfg(), DecodeConfig::default());
        let mut keyed = quiet_power(n);
        keyed[10] = 9.0;
        for m in 0..10u64 {
            tm.history.record(m, m, &keyed, false);
        }
        tm.spawn(10);
        let id = *tm.tracks.keys().next().unwrap();
        let track = tm.tracks.get_mut(&id).unwrap();
        track.refiner = Some(Refiner::new(100.0, 0.0));
        track.refiner_channel = Some(10);
        track.refiner_hops_since_reset = 3;
        track.build_lead_in(
            &tm.history,
            &CenterIndex::new([], n),
            &tm.last_fed_hop,
            &tm.channel_cooldown_until,
            tm.hop_counter,
            10,
            LEAD_IN_HOPS,
            n,
        );
        assert!(track.lead_in.iter().all(|&(a, p, _)| (a, p) == (3.0, 9.0)));
        assert_eq!(track.refiner_hops_since_reset, 3);
        assert!(track.refiner_backlog.is_empty());
        assert_eq!(track.refiner_channel, Some(10));
    }

    /// MAN-199: the lead-in does not move the SPEC §5 report cadence: the
    /// same keyed scene through a manager with and without it reports
    /// `TrackMeta` at the same timestamps.
    #[test]
    fn lead_in_does_not_move_track_meta() {
        use manta_dsp::channelizer::Channelizer;
        use manta_testkit::scene::{render_scene, SignalSpec};
        let fs = 96_000.0;
        let center_freq_hz = 14_000_000.0;
        let sig = SignalSpec {
            dit_units: 1.0,
            element_gap_units: 1.0,
            text: "CQ CQ DE W1AW W1AW K".into(),
            loop_text: true,
            wpm: 20.0,
            offset_hz: 12_340.0,
            snr_2500_db: 20.0,
            jitter: None,
            qsb: None,
            watterson: None,
            char_wpm: None,
            weight: 3.0,
            char_gap_units: 3.0,
            word_gap_units: 7.0,
            rise_ms: 5.0,
        };
        let (samples, _) =
            render_scene(std::slice::from_ref(&sig), fs, 8.0, Some(0x4D41_4E31_3939)).unwrap();
        let metas = |depth: usize| -> Vec<u64> {
            let mut ch = Channelizer::new(fs, center_freq_hz).unwrap();
            let hop_samples = ch.hop() as u64;
            let mut tm = TrackManager::new(
                ch.n_channels(),
                fs,
                center_freq_hz,
                DetectorConfig::default(),
                DecodeConfig::default(),
            );
            tm.set_lead_in_hops(depth);
            let hops = ch.process(&samples);
            let mut events = tm.process_hops(&hops, |m| m * hop_samples);
            events.extend(tm.finish());
            events
                .iter()
                .filter_map(|e| match e {
                    DecoderEvent::TrackMeta { sample_ts, .. } => Some(*sample_ts),
                    _ => None,
                })
                .collect()
        };
        let with = metas(LEAD_IN_HOPS);
        assert!(!with.is_empty(), "the scene reports TrackMeta");
        assert_eq!(with, metas(0));
    }

    /// MAN-199: a woken DORMANT track's lead-in for a wake `gap` quiet hops
    /// after the first transmission: (DORMANT entry hop, wake hop, lead-in
    /// timestamps, cut). The wake part is stepped hop by hop so the lead-in
    /// can be read before a drain consumes it.
    fn man199_wake(gap: u64) -> (u64, u64, Vec<u64>, LeadInCut) {
        let mut tm = rq_mgr(DetectorConfig::default().reacquire_hops);
        let first = rq_feed(&mut tm, &rq_keyed(RQ_TEXT, RQ_DIT, 10), 16, |_, _| {});
        let id = rq_promoted_ids(&first)[0];
        let mut dormant_at = None;
        let wake: Vec<Vec<f32>> = rq_quiet(gap)
            .into_iter()
            .chain(rq_keyed(RQ_TEXT, RQ_DIT, 10))
            .collect();
        for p in wake {
            let m = tm.hop_counter;
            tm.step_hop(&hop(m, p), m);
            let t = &tm.tracks[&id];
            if dormant_at.is_none() && t.state() == LifecycleState::Dormant {
                dormant_at = Some(m);
            }
            if tm.reacquisition_count() == 1 {
                let ts = t.lead_in.iter().map(|&(_, _, ts)| ts).collect();
                return (dormant_at.unwrap(), m, ts, t.lead_in_cut);
            }
        }
        panic!("the second transmission must wake track {id}");
    }

    /// MAN-199: a woken DORMANT track replays only hops after its released
    /// decoder's last input; a wake long after DORMANT entry gets the full
    /// depth.
    #[test]
    fn a_woken_dormant_track_replays_only_hops_after_its_release() {
        let hang = DetectorConfig::default().hang_hops;
        // `rq_keyed` ends in its own quiet tail, so DORMANT entry comes
        // before `gap` ends: this gap resumes keying soon after entry.
        let (dormant, wake, ts, cut) = man199_wake(hang - 130);
        assert!(
            wake - dormant < LEAD_IN_HOPS as u64,
            "quick wake: {dormant}..{wake}"
        );
        assert_eq!(ts, (dormant..wake).collect::<Vec<u64>>());
        assert_eq!(cut, LeadInCut::AlreadyFed(dormant - 1));

        let (dormant, wake, ts, cut) = man199_wake(hang + 200);
        assert!(wake - dormant >= LEAD_IN_HOPS as u64);
        assert_eq!(ts, (wake - LEAD_IN_HOPS as u64..wake).collect::<Vec<u64>>());
        assert_eq!(cut, LeadInCut::Full);
    }

    /// MAN-199: MAN-313 qualification's D′ count reads only the queued
    /// post-promotion input, never the lead-in: keyed marks replayed from
    /// before promotion cannot make a single bump qualify.
    #[test]
    fn qualification_does_not_count_lead_in_marks() {
        let mut track = Track::new(1, 10, &cfg());
        let mut keyed = Vec::new();
        for _ in 0..4 {
            keyed.extend(std::iter::repeat_n(10.0_f32, 12));
            keyed.extend(std::iter::repeat_n(1.0_f32, 12));
        }
        track.lead_in = keyed
            .iter()
            .enumerate()
            .map(|(i, &a)| (a, a * a, i as u64))
            .collect();
        // One smooth bump over the floor: a swept carrier's shape.
        track.pending = (0..120u64)
            .map(|i| {
                let x = (i as f32 - 60.0) / 20.0;
                let a = 1.0 + 9.0 * (-x * x).exp();
                (a, a * a, None, 1000 + i, 20.0, 14_000_000.0)
            })
            .collect();
        assert_eq!(queued_keyed_marks(&track.pending), 1);
        let all: Vec<f32> = keyed
            .iter()
            .copied()
            .chain(track.pending.iter().map(|p| p.0))
            .collect();
        assert!(
            keyed_marks(&all) >= 4,
            "fixture: the lead-in holds keyed marks"
        );
    }
}
