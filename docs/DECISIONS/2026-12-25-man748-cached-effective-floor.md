# MAN-748: the floor bank caches each channel's effective floor at the decimated push

Date: 2026-12-25. Ticket: MAN-748, from the MAN-747 Pi 4 profile.

## Context

`FloorBank::effective_floor_db(k)` computed SPEC §2.2's effective floor
`F[k]` on every call. To do it, it read two counters (`filled` and
`lead_silent`, through `usable_len()`) from channel `k`'s `ChannelFloor`
record. That record is about 2,800 bytes (`vals` 250 × f64, `ring` 250 ×
u16, `hist` 280 × u8), so a sweep over 1,024 channels touches a new cache
line per channel. The detector makes about three such sweeps per hop:
`Gate::judge`, `Gate::ema_rise`, the FSK detector's `push_hop` and the
track manager's per-hop SNR passes. Every input of `F[k]` changes only in
the decimated branch of `update_holding_reference`, once every
`DECIMATION_HOPS = 15` hops.

On the Pi 4 the profile put 20.9 % of a quiet 160 m band's CPU samples in
this read, 16.0 % of a busy 20 m band's, and 33.9 % (345 of 1,030 CPU-s)
of four bands decoded at once, where the four decoders share one cache and
memory bus.

## Decision

- **D1. A flat cache.** `FloorBank` gains `effective_floor_db: Vec<f64>`,
  one value per channel, the same name as the public accessor (Rust's
  getter convention, and the shape of MAN-526's `rise_floor_db`). The
  accessor keeps its signature and returns the cached value, so no caller
  changes.
- **D2. The formula moves verbatim.** It now lives in a private
  `compute_effective_floor_db(k)`, with no algebraic rewrite. A last-bit
  difference would move `Gate::refresh_threshold`'s bit-keyed threshold
  cache (MAN-526 D4), so the value must be the same bits, not merely close.
- **D3. Refresh order.** The decimated branch refreshes the cache after
  the block-floor loop and before the rise-floor loop. `compute_rise_floor_db`
  reads `effective_floor_db`, so the rise floor must see this push's value.
  The effective floor reads `block_floor_db`, so the block floors must be
  current first. Each wrong order fails a test:
  `rise_threshold_is_recomputed_only_when_the_floor_changes` catches a
  refresh after the rise loop, and
  `cached_effective_floor_matches_the_recompute_every_hop` with
  `raw_channel_floor_preserves_quartile_when_neighbors_lower_effective_floor`
  catches one before the block-floor loop.
- **D4. Initial value `HIST_MIN_DB`.** On a fresh bank the formula gives
  `min(-140, -140 + 3) = -140` with the seed branch off (`seed_pushes == 0`).
  The new test asserts this before the first update.
- **D5. `#[inline]` on the accessor,** so the `dev` and bench profiles,
  which have no LTO, inline it across crates as the fat-LTO release profile
  already does. It cannot change a value.
- **D6. The rule for new code.** Any new write to `FloorBank` state outside
  the decimated branch must refresh `effective_floor_db` and then
  `rise_floor_db`, in that order.
- **D7. No `CHANGELOG.md` entry.** MAN-83's rule lists decoder-output
  changes only, as MAN-526's D10 decided, and no output changed (below).

Out of scope, each in its own ticket: MAN-749's rise-window history layout,
MAN-750's speech-band sine table, MAN-751's quartile rescan, and MAN-754's
thread-pool spinning.

## Decode output

The cache is exact by construction: the same expression over the same
inputs, evaluated once per decimated push instead of once per call.
`cached_effective_floor_matches_the_recompute_every_hop` checks the cached
value against the uncached formula, bit for bit, for all 70 channels (two
full blocks and a partial third) on a fresh bank and after each of 4,511
hops. The hops cover leading digital silence, partial silence, a 6 dB
band-wide step, a keyed carrier and a crash hold every fifth hop.

Base `74c06d2` against this branch, each built in its own worktree and
`CARGO_TARGET_DIR`:
`MANTA_FINGERPRINT_JOBS=8 cargo test --release -p manta-cli --locked --test decode_fingerprints -- --ignored --nocapture | grep ^FINGERPRINT | sort`.
Both builds wrote 46 `FINGERPRINT` lines (23 vectors: V1-V10, V8w, V31,
V34, V51 and VR1-VR8, each under the `legacy` and `hsmm` engines, with exit
code, stdout bytes and stdout SHA-256 per run). `cmp` found the two sorted
files identical: both hash to `92c08d60dc8a` (first 12 hex digits of the
file's SHA-256). Branch build: commit `4917464`, the floor change alone.

The workspace's golden and determinism tests pass unchanged on this
branch. They compare runs of one binary, so they cannot see a
base-to-branch change; the fingerprint `cmp` is the evidence for the
ticket's second scenario on the synthetic vectors. The frozen bench corpus
is M2 below.

## Measurements

No Cortex-A72 run is possible from the cloud container this was built in.
The plan phase measured the change on an AMD x86 host (32 logical CPUs,
load average about 17), with `RAYON_NUM_THREADS=1` and five alternating
rounds on a 30 s synthetic 96 kS/s recording with five keyed carriers:

| Run | Before | After |
|---|---|---|
| `manta decode --json`, CPU minimum | 2.07 s | 1.84 s (-11 %) |
| `manta run`, four file inputs, `realtime = false`, CPU minimum | 9.0 s | 8.3 s (-8 %) |

Both runs gave the same output before and after (the same SHA-256 for
`decode --json`, the same 20 `SPOT` lines for `run`). The x86 saving is
small because a Zen 3 core's large L3 holds the strided records; the Pi 4
is the case this change targets. With the default thread pool the
four-input run showed no measurable change, which is MAN-754's pool
spinning.

For the Pi 4 four-band run, the ticket's own numbers give a projection,
not a measurement: 1,030 CPU-s less the 345 CPU-s in this read is about
685 CPU-s, and about 224 s of wall time.

## Follow-up

These need the `ross` Pi 4 and the recordings under `/Volumes/data/manta-rec`,
so the maintainer runs them on the branch or after merge, with the commands
in the ticket:

- **M1** (ticket scenario 1): `manta run` with the four 2026-12-20 13Z
  bands (160, 40, 20, 15 m) as file inputs, `realtime = false`, uses at most
  750 CPU-s and finishes in under 300 s of wall time. If it lands above
  750 CPU-s, the next steps are MAN-749 and MAN-750, not a wider change here.
- **M2** (ticket scenario 2 on the real corpus): `manta decode --json` is
  `cmp` identical on the frozen bench corpus before and after, and
  `/Volumes/data/manta-rec/bench/tools/ab_gate.sh <before> <after>` prints
  `GATE PASS`.

The merge is not held for M1 or M2: the per-hop test and the fingerprint
`cmp` show the output cannot move, and every host measured so far shows a
saving.
