---
id: detector-tracks
title: How does the detector and track manager decide what to decode?
kind: subsystem
status: current
maintainer: agent
sources:
  - docs/SPEC-decode-core.md#2-noise-floor--signal-presence-detection
  - ARCHITECTURE.md
verified:
  commit: f182847
  date: 2026-10-30
links:
  - pfb-channelizer
  - decode-chain
---
The detector estimates a per-channel noise floor by order statistics (a quantile over a sliding window — a median-like estimator, so CW keying does not inflate its own floor), gates channels active when smoothed power exceeds the floor by a threshold with hysteresis, and promotes each active channel to a **track** that leases a decoder from a bounded pool. This is what turns a spectrum into a set of things worth decoding. Exact quantile, window, on/off thresholds, hang/gc timers, and track cap are normative config keys in SPEC §2 and §9 — cite, do not restate.

## How it works

- Floor estimator + neighborhood/effective floor + gate: SPEC §2.1–2.3 (`manta-dsp::floor`).
- Track lifecycle state machine (IDLE → CANDIDATE → ACTIVE → HANG → CLOSED): SPEC §2.4 (`manta-engine::track`, now implemented — see `docs/DECISIONS/2026-07-19-m2-detector-track-pool-pins.md`). MAN-108's DORMANT, between HANG and CLOSED, releases a decoded track's decoder but keeps its `track_id` and channels for `detector.reacquire_ms`, so a faded signal resumes under one `track_id` ([decision record](../../docs/DECISIONS/2026-10-17-man108-dormant-track-reacquisition.md)).
- Adjacent-channel ownership so one signal yields exactly one track (no cross-channel ghost decodes): SPEC §2.5. This invariant is a V7/V8w pass criterion — see [[golden-vector-freeze]].
- Track cap with lowest-SNR eviction; merges (SPEC §2.5) and evictions (ARCHITECTURE §4) are counted in-process via `TrackManager::close_counts` (issue #26) — **no silent coverage loss**, exposed as `manta_track_closes_total{reason="evicted"}` and `{reason="merged"}` in [docs/METRICS.md](../../docs/METRICS.md).
- Every close that ever emitted a real `DecoderEvent` also produces a `DecoderEvent::TrackClosed { track_id, closure }` (`closure` is `SignalEnded`, or `Bookkeeping` for a merge, eviction, silent-track GC, RTTY suppression, unkeyed close or source discontinuity, none of which means the signal ended; see SPEC §5 and `ClosureKind` in `manta-decode::events`; `process_hops`/`finish()`, gated on `Track::has_emitted`) — the teardown signal [[spot-validation]]'s per-track_id state depends on. Normative contract: `docs/DECISIONS/2026-09-02-man19-track-closed-teardown-invariant.md`.

## Why it is shaped this way

Order statistics rather than a mean floor is the load-bearing choice: CW is bursty, and a mean would let a strong keyed signal raise the threshold above weaker neighbors. The hysteresis + hang timing exists to survive QSB and inter-word gaps without dropping a track mid-QSO. Active tracks feed the [[decode-chain]].

## Gotchas

- High-SNR PFB skirt leakage can cross the detector threshold outside an
  incumbent's owned channels. MAN-172 adds local-peak spawn eligibility
  and incumbent-wins merge ties; see the
  [decision record](../../docs/DECISIONS/2026-10-11-man172-high-snr-track-churn.md).
- A splatter rule must never close existing tracks: key-up gaps put real
  CW below any relative-level threshold. MAN-314's RTTY shadow therefore
  vetoes spawns only, and closes use the RTTY hard span alone; see the
  [decision record](../../docs/DECISIONS/2026-10-11-man314-rtty-recognition.md)
  and SPEC-decode-core.md §2.6. The spawns-only rule's second instance:
  MAN-196's trusted-band veto (decimated captures) blocks spawns on
  channels whose centre lies beyond the decimator's <= 1 dB boundary and
  touches nothing already running; see the
  [decision record](../../docs/DECISIONS/2026-10-14-man196-decimator-trusted-band.md).
- Start-up: a padded decode path's zero pre-roll hops must stay out of the
  floor (`TrackManager::skip_preroll_hops`); a young ring's lower quartile
  is its minimum, so they would pin the floor near -140 dB. The 25 ms
  default warm-up is safe only together with `FloorBank`'s 1 s
  block-median seed (SPEC §2.2 "Startup"). Never extend the seed on a
  ring's bottom-bin count: one later entry revives a stale seed for 10 s;
  leading silence is left out of the effective floor's quartile instead.
  V8w's 0-bogus and V1's 10 Hz
  frequency gates move with the promotion hop, so re-run them after any
  warm-up change; see the MAN-115
  [decision record](../../docs/DECISIONS/2026-10-11-man115-startup-latency.md).
- Static crashes (MAN-312, SPEC §2.7): judge any band-wide event over the
  source's passband, not every channel. A KiwiSDR's out-of-band channels
  never lift, so an all-channel lower quartile missed its crashes; wherever
  a live source exists, pass `rf_passband_hz()` to the `TrackManager`.
- The crash decoder hold uses the value from before the onset: a crash is
  flagged on its third lifted hop, so the entry just before the flag is
  already lifted. The flag is captured on each decoder input entry when it
  is observed, so it survives the MAN-194 refiner delay.
- Floor rings keep taking their pushes during a crash. Freezing them would
  leave a sustained band-wide rise (a gain step) unable to release.
- Synthetic dense scenes start synchronized (every signal keys its first
  element at t = 0), which a band-wide statistic reads as a crash. Render a
  lead-in and drop it, as `manta-testkit::crash::dense_scene` does, before
  testing one.
- VC3's bogus count depends on the crash draw (five train seeds gave 0, 1,
  4, 1 and 1 under `full`). After touching any crash constant, re-run the
  five-seed sweep, not only the pinned `0x3333`.
- Two worktrees that share one `CARGO_TARGET_DIR` can silently reuse each
  other's path-dependency rlibs; use separate target directories when
  comparing branches (for example `cpu_budget`). See the MAN-312
  [decision record](../../docs/DECISIONS/2026-10-13-man312-static-crash-filter.md).
- MAN-313 lazy lease: with `[detector] non_cw_filter` on, a promoted
  track has no decoder and emits no `TrackPromoted` until it qualifies as
  keyed CW; the event then carries the promotion `sample_ts`/`freq_hz`.
  Tests that expect a decoder or `TrackPromoted` at the promotion hop
  need the filter off. `drain_pool` must skip queued tracks that hold no
  decoder, or it panics on the unwrap.
  MAN-199: tests that count decoder input must expect the lead-in (up
  to 64 recorded pre-promotion hops, uncounted in `hop_count`) ahead of
  `pending`; every close goes through `Track::close`. See the MAN-199
  [decision record](../../docs/DECISIONS/2026-11-02-man199-lead-in-replay-and-one-close-routine.md).
- MAN-313 flatness: the per-track neighbourhood test must tolerate a
  louder neighbour. Requiring `PdB[k]` to beat its ±2/±3 channels kept
  weak CW 300 Hz from a loud RTTY mark from ever qualifying; only a
  neighbourhood within 6 dB counts as flat.
- MAN-313 co-modulation: lags start at 3 so a tone's own key clicks never
  count, and the span's strong test uses window peaks, not means, or a
  loud keyed tone's click skirt forms a span over the tone itself. See
  SPEC-decode-core.md §2.8 and the
  [decision record](../../docs/DECISIONS/2026-10-13-man313-non-cw-rejection.md).
- MAN-372: SPEC §2.8 rule C′ marks a speech-shaped band region like a
  span; `in_speech_band(k)` gates rules D and D′ and vetoes spawns only.
  See the [decision record](../../docs/DECISIONS/2026-10-21-man372-speech-band-veto.md).
- MAN-271 short transmissions: a single 2-character burst can never show
  rule D's `cycles >= 1` (the gate's 40 ms EMA bridges every gap — one
  ACTIVE run) or 150-hop span, so SPEC §2.8 rule D′ qualifies it at the
  first evaluation after the ACTIVE → HANG drop, gated on >= 3 keyed
  marks counted from the queued input — the discriminator that keeps
  single-channel sweep bumps out. A short burst's characters still arrive
  only at its track's genuine `finish()` (the 5-mark speed-tracker quorum
  bootstraps there from 2–4 marks). Don't test short bursts looped: MAN-3
  taught that a looped test passes for an unrelated reason. See SPEC §2.8
  D′/§4.1 and the
  [decision record](../../docs/DECISIONS/2026-10-16-man271-short-transmission-decode.md).

- MAN-311: common HF digital windows veto candidate births by default in
  both spawn slots. Build the mask in each `TrackManager::new` so offline
  and multi-input paths share it. Tests of signal classifiers whose scenes
  cross these windows need an explicit opt-out. See the
  [decision record](../../docs/DECISIONS/2026-10-19-man311-digital-window-exclusions.md)
  and [config table](../../docs/CONFIG.md#digital-mode-windows).
- MAN-526: `FloorBank::update` and `Gate::update` take the same hop in
  dB and linear units (`&hop.power`); the linear EMA and the gate windows
  never undo `power_db`. `F[k]` (MAN-748), `F_rise` and the gate's linear
  threshold are cached at the decimated push, so any new write to floor
  state outside the decimated branch must refresh `effective_floor_db`,
  then `rise_floor_db`, which reads it. See the
  [MAN-526](../../docs/DECISIONS/2026-11-08-man526-linear-channel-power.md)
  and [MAN-748](../../docs/DECISIONS/2026-12-25-man748-cached-effective-floor.md)
  decision records.
- MAN-749: the detector's three per-hop histories are hop-major
  (`ring[slot * n + channel]`): the rise windows in `PowerLooks`, the
  RTTY buffer in `FskDetector`, the co-modulation ring in
  `CoModDetector`. One hop's writes are consecutive. A new reader of a
  channel's history must gather it in slot order; the FSK detector keeps
  gathered copies in `rows` at each block end, and the co-modulation
  diagnostics gather through `row(j)`. Any per-channel sum must add the
  slots in ascending order from the old starting value (`-0.0` where the
  old code used `.iter().sum()`, `0.0` for the explicit loops,
  `NEG_INFINITY` for the peak), or the decode output moves. See the
  [decision record](../../docs/DECISIONS/2026-12-25-man749-hop-major-detector-histories.md).
- MAN-751: `ChannelFloor` keeps a quartile cursor (`q_bin`, the bin the
  last read's rank fell in, and `below`, the ring entries under it) and a
  sorted copy of that bin's exact values (`members`, at most 32) when
  cached. `push` maintains the count and the valid cache. A typical read
  stays in the same bin or moves a bin or two. A valid cache lets it read
  the value directly. Any new write to a ring or histogram must preserve
  these invariants. Debug builds check every read against
  `quantile_db_scan`, the old scan. See the
  [decision record](../../docs/DECISIONS/2026-12-27-man751-quartile-cursor.md).
- MAN-831: `ChannelFloor` is `repr(C, align(64))` and its field order is
  load-bearing for the Pi 4: every scalar a push or read touches and the
  head of `members` share the record's first cache line. `FloorBank`
  computes the ring slot once per decimated hop and passes it to
  `push_at`, which relies on every channel pushing on every decimated hop.
  `members` now caches the bins `lo_bin..=hi_bin` (MAN-751's `q_bin` is
  `lo_bin`), and `below` counts the entries under `lo_bin`. Any new write
  to a ring or histogram must keep those invariants. The block median uses
  selection and falls back to the stable sort on a zero result. See the
  [decision record](../../docs/DECISIONS/2026-12-31-man831-floor-miss-chain.md).

- MAN-750: the speech-band DFT shares one runtime coefficient table across
  bands. Build each sine and cosine pair from the original, unreduced angle
  expression on the decoding host. Keep the DFT accumulation order and starting
  values, or marked speech bands can change. See the
  [decision record](../../docs/DECISIONS/2026-12-27-man750-speech-dft-table.md).

- MAN-524: ownership, spawn admission and merge read track centres through
  a `CenterIndex` (`track/neighbours.rs`). MAN-752: the manager keeps one
  and refreshes it at the start of the drive and of the spawn pass; merge
  reuses the spawn pass's index. A test that moves `tm.tracks[..].center`
  must build `tm.center_index()` after the move. `owner_of` is repaired
  only where claims changed since the last `recompute_ownership`, and
  `spawn` records each channel it overwrites. Any other direct write to
  `owner_of` must do the same, or the next repair misses it. See the
  [MAN-752 record](../../docs/DECISIONS/2026-12-30-man752-incremental-track-bookkeeping.md). A check written against it must keep the old predicate under an
  exact negation (`short_of(d, r)`, which is `!(d >= r)`, not `d < r`),
  or NaN centres decide differently. See the
  [decision record](../../docs/DECISIONS/2026-11-08-man524-linear-track-neighbour-queries.md).
