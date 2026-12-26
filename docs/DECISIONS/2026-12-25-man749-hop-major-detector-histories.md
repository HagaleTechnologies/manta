# MAN-749: the detector's per-hop histories are stored hop-major, not channel-major

Date: 2026-12-25. Ticket: MAN-749, from the MAN-747 Pi 4 profile.

## Context

Each hop, the detector writes one value per channel into three per-hop
histories. All three were stored one channel after another, so a hop's
1,024 writes landed one cache line apart per channel — 608 B between
channels for the rise windows (`m = 38` doubles), 1,500 B for the RTTY
buffer and the co-modulation ring — and every write missed the L1. The
ticket's Pi 4 profile (at `096b083e`, 96 kS/s, share of all CPU samples):

| Site | 160 m alone | 20 m alone | Four bands at once |
| -- | -- | -- | -- |
| Rise windows (`PowerLooks::push`) | 11.5% | 10.1% | 11.9% |
| Co-modulation history write (`CoModDetector::push_hop`) | 2.6% | 2.0% | 3.3% |
| RTTY detector history write (`FskDetector::push_snr`) | 1.4% | 1.0% | 1.3% |

Both read-back sides also walked the channel-major rows one channel at a
time: the co-modulation ring is read back per channel by `evaluate`,
`speech_regions`, `diag_best_rho` and `comodulated_with_span`, and the
RTTY buffer by `end_block`, `judge` and `tone_pos`.

## Decision

- **D1. All three sites go hop-major** (`ring[slot * n + channel]`), one
  commit each: rise windows, RTTY buffer, co-modulation ring. The
  co-modulation ring additionally keeps the `proto3` design the plan
  phase measured: the hot channels' centred rows are gathered in blocks
  of 16 hot channels, the `centred` scratch is kept between evaluations
  (up to `n * COMOD_WINDOW_HOPS * 8` bytes, the size the old code
  allocated at every evaluation), and `speech_regions` fills its
  envelopes in one pass over the ring, 8 slots at a time.
- **D2. The accumulation-order rule.** Every per-channel accumulator
  receives its slots in ascending slot order and starts from the value
  the old loop started from: `-0.0` where the old code used
  `Iterator::sum` (the rise-window rebase, the RTTY block means — both
  verified to fold from `-0.0` on rustc 1.98.0), `0.0` for the explicit
  `0.0f64` loops (co-modulation mean, `ss`, the speech envelopes),
  `NEG_INFINITY` for the peak. Each speech envelope's `env[t]` still
  adds its hot channels in ascending `j`. A reader that took a channel's
  row as a contiguous slice gets the same values in the same order from
  a gathered copy (`FskDetector::rows` at each block end,
  `CoModDetector::row(j)` for the live diagnostics). Loop nesting may
  change; order and starting values may not.
- **D3. Public API unchanged.** No `pub fn` signature changed in
  `floor.rs`, `fsk.rs` or `comod.rs`; no caller under `manta-engine/` or
  `manta-cli/` was edited.
- **D4. Co-modulation no-regression rule (D6 of the plan).** Phase 3
  stays only if the all-hot `comod` bench is no more than 5% slower than
  base and the quiet bench is faster. Three interleaved rounds on the
  branch's own code (Measurements, below) put the all-hot median at
  +3.6% and the quiet median at -63%. By the plan's test, the median of
  the rounds, the rule holds and Phase 3 stays. The single all-hot
  rounds ran +5.8%, +2.3% and -6.0%, a spread wider than the 5% limit,
  so this loaded shared host cannot rule out an all-hot regression of a
  few percent. The plan phase's single run of the same design measured
  -1% and -3% all hot. The maintainer's M3 settles the all-hot cost on
  the Pi 4.
- **D5. No `CHANGELOG.md` entry and no SPEC edit.** The decode output
  does not change (below), as MAN-748's D7 and MAN-526's D10 decided.
  The Decisions Index workflow adds this file's row after merge.

## Decode output

- **AC1, rise windows:** `hop_major_looks_match_the_channel_major_reference_bit_for_bit`
  keeps the channel-major implementation as a test-only reference and
  compares `recent`/`previous` with `to_bits()` after every hop, for
  `m` in {1, 2, 23, 38, 375}, over `9m + 1` hops with 60 dB level steps.
  37 passed (`cargo test -p manta-dsp --lib --locked floor`). Mutation
  check: with the rebase's slot iteration reversed, the test fails on
  the first rebase (`m=23 hop=45`); restored, it passes.
- **AC2, RTTY:** `hop_major_buffer_keeps_every_output` hashes every
  observable output (per-hop return, block means, pair states, signal
  fields, hard spans) into a 64-bit FNV-1a digest pinned on unchanged
  code (`0xf50b15c7f6542a50`). The fixture uses exact complex points
  rather than platform sine and cosine to generate phase advances.
  Both RTTY pairs reach the marking threshold.
- **AC3, co-modulation:** `hop_major_ring_keeps_every_output` pins the
  portable outputs to a digest from unchanged code (`0xa6101415c3905978`) over a
  scene with a syllable block, a speech-rate block, independent tones
  and an all-hot stretch. The test hashes the live reads every 7th hop
  and the state at every evaluation. It compares the speech magnitudes
  bit for bit with an envelope summed from a channel-major reference
  using the same host DFT. Sine and cosine can round differently on
  different platforms.
- **Digests re-checked against the old layout:** both tests, spliced
  unchanged into the channel-major `fsk.rs` and `comod.rs` at
  `abb475ae`, pass there too
  (`cargo test -p manta-dsp --lib --locked -- hop_major`: 2 passed), so
  each pinned digest describes the old code's output.
- **AC4, whole decoder:** `decode_fingerprints` on this branch (46
  runs: 23 vectors, two engines) produced the same sorted `FINGERPRINT`
  output as `origin/main` `abb475ae`: SHA-256
  `a9aae36fd52f08b3f77556e03ef0560321fd65928db4f32b1b8ba9c8e52bea65`.
  The base side is the hash both the research and plan phases measured
  at `abb475ae`; the branch side was measured in the implement
  container.

## Measurements

AC6, the co-modulation no-regression rule, measured on 2026-12-26 on a
shared 32-thread x86 host (`nproc` 32, load average 15 to 29 from other
tenants during the runs; x86 figures, not Pi 4). Base is `abb475ae`,
the branch's merge base, so both builds share one `Cargo.lock`; the
branch is `6651dfc4`. Each build was compiled in its own worktree and
`CARGO_TARGET_DIR` with
`cargo bench -p manta-dsp --locked --bench comod --no-run`, then each
bench executable ran one scene at a time with `--bench <scene> --noplot`
(criterion, `sample_size(10)`, n = 2048, 60 s of hops per iteration),
alternating builds scene by scene. Round 1 and round 3 ran base first,
round 2 ran the branch first. Each cell is criterion's point estimate
for that round; the summary column is the median of the three rounds.

| `comod` scene, n = 2048 | build | round 1 | round 2 | round 3 | median | change |
| -- | -- | -- | -- | -- | -- | -- |
| `192khz_60s_all_hot` | base | 5.483 s | 5.553 s | 5.336 s | 5.483 s | |
| | branch | 5.802 s | 5.682 s | 5.017 s | 5.682 s | +3.6% |
| `192khz_60s_quiet` | base | 360.9 ms | 359.9 ms | 348.1 ms | 359.9 ms | |
| | branch | 131.4 ms | 132.1 ms | 137.2 ms | 132.1 ms | -63% |
| `192khz_60s_10blocks_300tones` | base | 1.695 s | 1.748 s | 1.872 s | 1.748 s | |
| | branch | 1.513 s | 1.395 s | 1.920 s | 1.513 s | -13% |

The all-hot rounds swing from +5.8% to -6.0% with the host's load.
Round 1 alone was over the 5% limit; the median of the three rounds,
the figure AC6 judges, is +3.6% and under it. The spread is wider than
the limit, so these rounds show no large regression but cannot exclude
a small one. In round 3, criterion's per-sample median sat within 0.7%
of its point estimate on every all-hot and quiet run (base all hot
5.301 s median against 5.336 s, branch 5.015 s against 5.017 s).

The plan phase's earlier bench table (same kind of host, load 17-36,
criterion, one round per build, base and candidate interleaved;
x86 figures, not Pi 4):

| `comod` scene, n = 1024 | base | proto3 (this design) |
| -- | -- | -- |
| quiet (ring write + mean/peak) | 195 / 180 ms | 59 ms |
| quiet, n = 2048 | 407 / 340 ms | 119 ms |
| all hot, n = 1024 | 2.93 / 2.74 s | 2.66 s (-3%) |
| all hot, n = 2048 | 5.86 / 5.26 s | 5.20 s (-1%) |

The first two prototype designs regressed the all-hot scene 18-27%
(zeroing a freshly allocated 3-6 MB `centred` buffer per evaluation, and
a serial per-`env[t]` add chain); the kept scratch and the 8-slot
envelope sums removed both. A cache model of the write phase at
Cortex-A72 geometry puts the three histories' L1D misses per hop at
4,096 channel-major and about 400 hop-major.

## Follow-up (M1 to M3, on the Pi 4)

The merge is not held for these, as MAN-748 decided for its own follow-up.

- **M1** (ticket scenario 1): fresh baseline at current `origin/main`
  first (MAN-748 moved the profile's denominator), then
  `perf record -F 199 -e cycles:u -g --user-callchains -- manta decode
  rp160_13.cf32 --config dec.toml --json` on this branch: the
  rise-window update costs under 3 CPU-seconds.
- **M2** (ticket scenario 2): `manta decode --json` is `cmp` identical
  on the frozen bench corpus before and after, and
  `/Volumes/data/manta-rec/bench/tools/ab_gate.sh <before> <after>`
  prints `GATE PASS`.
- **M3** (the ticket's "measure each before and after"): the `comod.rs`
  push and `fsk.rs` push lines' sample shares on 160 m alone, 20 m alone
  and the four-band `manta run`, before and after; and the `comod`
  benches re-run interleaved on an idle host to confirm D4.
