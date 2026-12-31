# MAN-831: each channel's floor push waits on one cache miss instead of three, and the quartile cache covers a bin range

Date: 2026-12-31. Ticket: MAN-831, the Pi 4 target MAN-826 moved off MAN-751.

## Context

MAN-751 (PR #801) cut the decimated floor update on the Raspberry Pi 4
from 14.93–15.21 to 5.71–5.99 CPU-seconds for the first 300 s of the
2026-12-20 13Z 160 m recording at 96 kS/s
([MAN-751 record](2026-12-27-man751-quartile-cursor.md)). The target is
under 4 CPU-seconds. About 3.5 CPU-seconds were attributed to
`ChannelFloor::push`. That is about 762 ns per channel-push over 7.68 M
channel-pushes; the target is 521 ns.

The plan phase measured where the cost goes with callgrind and a
Pi 4-shaped simulated cache (`--I1=49152,3,64 --D1=32768,2,64
--LL=1048576,16,64`, collection toggled on
`FloorBank::update_holding_reference`, the 60 s prefix of the s40 scene
below, fat-LTO main). Each channel-push cost about 612 instructions and
7.0 last-level misses: 940.0 M Ir, 22.18 M D1 misses and 10.76 M L2
misses in total. The lines with the most L2 misses on main:

| Line (main) | L2 misses |
| -- | -- |
| `if self.filled == RING_LEN` | 1.53 M |
| `self.ring[self.ring_pos]` | 1.36 M |
| `self.hist[evict_bin]` | 1.28 M |
| `self.q_bin` | 1.19 M |
| `self.members[rank - 1]` | 0.62 M |
| rebuild scan `if b == bin` | 0.54 M |

Three of those misses form a dependent chain inside `push`: `ring_pos`
must arrive before `ring[ring_pos]` can load, and that must arrive before
`hist[evict_bin]` can load. MAN-751's `ChannelFloor` let Rust place the
hot scalars across three cache lines of a 3,064-byte record (`ring_pos`
at 2536, `filled` 2544, `lead_silent` 3052, `q_bin` 3054, `below` 3056).
Separately, scratch counters on main over the 2-minute s40 decode found
208,805 bin moves in 3,069,952 reads (6.8 %), each of which rescanned all
250 ring entries. The block median sorted a 32-entry stack copy 64 times
per decimated hop at 1,024 channels.

## Decision

- **D1. Candidate: bank slot, aligned layout, range cache and selection
  median, keeping `ring`.** It was the fastest arm in the plan phase's
  prototypes and keeps every guard. Each part targets one measured cost:
  the three-deep miss chain, the scattered scalar lines, the 6.8 %
  rescans and the 64 sorts per decimated hop.
- **D2. Layout.** `ChannelFloor` is `#[repr(C, align(64))]` with the
  fields in this order. Every scalar a push or read touches and
  `members[0..4]` share the first cache line, so after the bank-passed
  slot (D4) a push waits on one dependent miss, not three. The record
  grows from 3,064 to 3,072 bytes (8 kB more per 1,024 channels).

  | Field | Offset (x86-64) |
  | -- | -- |
  | `ring_pos: usize` | 0 |
  | `filled: usize` | 8 |
  | `lo_bin: u16` | 16 |
  | `hi_bin: u16` | 18 |
  | `below: u16` | 20 |
  | `lead_silent: u16` | 22 |
  | `members_valid: bool` | 24 |
  | `members_len: u8` | 25 |
  | `members: [f64; 32]` | 32 |
  | `hist: [u8; 280]` | 288 |
  | `ring: [u16; 250]` | 568 |
  | `vals: [f64; 250]` | 1072 |

  Size 3,072, alignment 64, measured with `offset_of!` in a scratch test
  on this branch. The plan's prototype table put `members` at 24; with the
  plan's field order the `bool` and `u8` take bytes 24 and 25 and
  `members` aligns to 32, so the first line holds four `members` entries
  instead of five. The record size is the same.
- **D3. Range cache (replaces MAN-751 D4).**
  - `below` is the number of ring entries in bins below `lo_bin`.
  - While `members_valid`, `members[..members_len]` is exactly the ring
    entries of bins `lo_bin..=hi_bin` in `f64::total_cmp` order, with
    `1 <= lo_bin <= hi_bin` and `members_len <= MEMBER_CAP` (32).
  - A fresh channel starts at `lo_bin = hi_bin = 0`, `below = 0`,
    invalid.

  For bins 1 and up the `total_cmp` order agrees with (bin, `total_cmp`)
  order: NaN and −inf sit in bin 0, and ±0 and +inf share bin 279. So
  `members[r - below - 1]` is the scan's answer whenever
  `below < r <= below + members_len`, and such a read does no histogram
  walk and no ring scan. A push into a bin below `lo_bin` adjusts `below`;
  a push into the range inserts into or removes from `members`, and an
  insert into a full cache invalidates it.

  Any other read calls `reposition`, which walks the histogram from
  `lo_bin` to the rank's bin. Bin 0 returns its centre. A bin holding more
  than `MEMBER_CAP` entries selects with `nth_in_bin` and leaves
  `lo_bin = hi_bin` at that bin, invalid. Otherwise the range grows
  alternately up (while `hi + 1 < 280`) and down (while `lo > 1`), each
  step only if the total stays at or below `MEMBER_FILL = 24`, until
  neither grows; then one ring pass rebuilds `members` and the read
  indexes it. The headroom of 8 entries lets pushes into the range
  accumulate before the cache overflows.
- **D4. Bank slot.** Every channel pushes on every decimated hop from
  `FloorBank::new`, so at the bank's decimated hop
  `d = hop_counter / 15` every ring's next slot is `d % 250`. The bank
  computes it once per decimated hop and calls `push_at(pos, v)`, which
  `debug_assert_eq!`s `pos` against the record's `ring_pos`. `push`
  survives only as a `#[cfg(test)]` wrapper,
  `self.push_at(self.ring_pos, v)`, so no test body changed.
- **D5. Selection median.** `median` copies the block to a 32-entry stack
  buffer and runs `select_nth_unstable_by(n / 2)` with the old comparator
  (`partial_cmp(..).unwrap()`); for even `n` the lower middle is the
  maximum of the lower part. Values equal under `partial_cmp` have equal
  bits except −0.0 and +0.0, whose order only the stable sort fixes. A
  zero result therefore returns `median_by_sort`, the old body kept
  verbatim; any nonzero result that sums a zero with a nonzero value is
  exact either way. A NaN still panics through `unwrap` for `n >= 2`.
- **D6. Bench.** `floor_gate` keeps its two groups byte-identical and adds
  `floor_update_cold/96khz_1s_1024ch`. It warms the bank like
  `floor_update`, then uses `iter_custom` to sum one byte per 64 bytes of
  a 64 MiB buffer before each decimated hop and times only
  `FloorBank::update`. It is a proxy for a bank that does not fit the
  Pi 4's 1 MB L2, and the maintainer can also run it on the Pi 4 under test in minutes.

`ring` stays (plan Decision 2). Dropping it recomputes each entry's bin
with `floor` on every rescan. In the plan phase's prototypes that was 27 %
to 45 % slower warm on x86, and 15 % slower with an exact range test
(`t >= b && (top || t < b + 1)` on `bin_index`'s own quotient). On
baseline x86-64 `f64::floor` lowers to a software routine (about 39 M Ir
in the toggled region); on aarch64 it is one `frintm`. If M1 misses, this
is the first follow-up lever: it saves one cache line per push and 500 B
per channel.

## Decode output

`quartile_cursor_matches_the_scan_bit_for_bit` passes with its body
unchanged in both profiles
(`cargo test -p manta-dsp --lib --locked floor` and
`cargo test --release -p manta-dsp --lib --locked floor`: 39 passed each,
the 38 existing floor tests plus the new median test). It compares the
range-cache read with the frozen pre-MAN-751 scan after every push and in
the sparse pass, over all ten MAN-751 streams and 0, 40, 80 or 120
leading silent pushes. The dev-profile oracle still checks every read in
every workspace test that decodes, and `push_at` checks the bank slot on
every push; `cargo test -p manta-engine --locked --lib` passed in the dev
profile (685 passed, 1 ignored).

The test catches range-cache bugs without the debug oracle. Each mutation
below was applied alone in a scratch worktree, run under
`cargo test --release -p manta-dsp --lib --locked floor`, and reverted:

| Mutation | Result | First failing assertion |
| -- | -- | -- |
| (a) `cursor_leave` never removes the evicted value from `members` | 38 passed, 1 failed | `quartile_cursor_matches_the_scan_bit_for_bit`: `stationary seed 1 push 367 floor (every_push=true)` |
| (b) `cursor_leave` never decrements `below` | 36 passed, 3 failed | `quartile_cursor_matches_the_scan_bit_for_bit`: `stationary seed 1 push 250 floor (every_push=true)` |
| (c) `reposition` sets `members_valid` without calling `rebuild_members` | 27 passed, 12 failed | `effective_floor_follows_real_input_past_leading_silence`: `left: -90.0` |
| (d) `cursor_enter` maintains `members` only for `bin == lo_bin` | 35 passed, 4 failed | `floor_tracks_any_input_scale_exactly`: `x1.0046: channel 4 rise floor moved -0.019160888104153173 dB, not 0.03986347647060956` |
| median zero fallback removed | 38 passed, 1 failed | `selection_median_matches_the_sort_bit_for_bit`: `n 17 block [...]` |

The new `selection_median_matches_the_sort_bit_for_bit` compares `median`
with `median_by_sort` over 4,000 random blocks of each length 1 to 32,
drawn from a pool with both signed zeros, ±inf, repeats and noise, and
requires more than 1,000 zero results.

AC6. The 96 kS/s, 1,024-channel scene
`python3 -I scripts/spot_bench/synth.py <dir>/s40 --seed 7 --minutes 2`
(16 stations, 40 transmissions) decoded with
`RAYON_NUM_THREADS=1 manta decode s40.cf32 --json` on the Phase 1 base
(`c76fe30`, the test and bench with no production change) and on this
branch: 588,010 bytes on both, SHA-256
`4d146347a80feb4208996da8a529ef9f9b36de113cdada0b098d45c6a9181087`,
`cmp` identical. That is also the output the plan phase recorded for
main `5d482f1`. Both were release builds (the pinned fat-LTO profile)
with `cargo build --release -p manta-cli --locked`, each in its own
worktree and target directory.

AC5. `crates/manta-cli/tests/decode_fingerprints.rs` ran in its paired
mode on the same two release binaries
(`MANTA_FINGERPRINT_BASE_BIN` = Phase 1 base `c76fe30`,
`MANTA_FINGERPRINT_CANDIDATE_BIN` = this branch, test executable from
`cargo test --release -p manta-cli --test decode_fingerprints --locked`,
run with `decode_fingerprints --exact --ignored --nocapture`). Each of the
23 vectors was rendered once and decoded by both builds with both
engines. All 46 runs succeeded with byte-identical stdout (`test result:
ok`, 750 s). The 46 `FINGERPRINT` lines, `LC_ALL=C sort`ed, have SHA-256
`7b19aeead667f6bd335d03e301730789c60ea3b8bfb9ec2f84f04820b4f1ae32`.

## Measurements

No Cortex-A72 run is possible from the cloud container this was built in.
The host was an AMD Ryzen 9 5950X (32 logical CPUs) shared with other
tenants, load average 33 to 39 during the runs, rustc 1.98.0.

`floor_update/96khz_1s_1024ch` times `FloorBank::update` alone at 1,024
channels, one second (375 hops) per iteration. Base is the branch's
Phase 1 commit `c76fe30`, so the bench source is the same on both sides.
Both executables were built with
`cargo bench -p manta-dsp --bench floor_gate --locked --no-run` in
separate target directories, then alternated:
`<exe> --bench floor_update --warm-up-time 1 --measurement-time 3 --noplot`.

| Round | Base | Branch | Ratio |
| -- | -- | -- | -- |
| 1 | 2.148 ms | 1.472 ms | 1.46 |
| 2 | 2.196 ms | 1.397 ms | 1.57 |
| 3 | 2.394 ms | 1.736 ms | 1.38 |

Median ratio: 1.46. The same executables with
`--bench floor_update_cold` (64 MiB untimed eviction before each
decimated hop), alternated the same way:

| Round | Base | Branch |
| -- | -- | -- |
| 1 | 7.17 ms | 7.28 ms |
| 2 | 7.45 ms | 6.51 ms |
| 3 | 6.89 ms | 6.85 ms |

The cold group carries no threshold. This host's caches are far larger
than the Pi 4's 1 MB L2, so the x86 cold number is only a proxy. The arms
cannot be separated at this noise, as in the plan phase (±25 %).

Plan-phase measurements, quoted from the plan (not rerun here):

| Check | Result |
| -- | -- |
| callgrind, Pi 4 cache, 60 s s40 prefix, non-LTO main against the partial candidate without the range cache | 993.7 M → 848.3 M Ir (−14.6 %); 22.35 M → 16.50 M D1 misses (−26 %); 10.62 M → 9.66 M L2 misses (−9 %); decode stdout identical |
| Scratch counters, main, s40 decode | 3,069,952 pushes and reads; 208,805 bin moves, each a rebuild (6.8 %); 0 `nth_in_bin` fallbacks; a push touched `members` on 75,510 (2.5 %) |
| `floor_update` warm, main against the full candidate, 3 rounds | 4.55, 3.96, 4.47 ms against 2.70, 2.66, 2.66 ms (1.68x, 1.49x, 1.68x) |

Cachegrind does not model miss latency or overlap, so it cannot show the
layout's main gain: the serial chain shrinks from three dependent misses
to about one. The range cache comes on top of the partial candidate's
numbers: it removes most of the 6.8 % rescans, the second-largest L2
source (0.54 M scan misses plus 0.62 M `members` misses), and the
histogram walk on most reads.

## Maintainer checks

These need the Pi 4 under test, `perf` and the recording archive. The
merge is not held for them, following MAN-748, MAN-749 and MAN-751: the
tests above show the output cannot move. If M1 lands at or above 4.0
CPU-s, file a follow-up with the profile; the first lever is removing
`ring` (above).

- **M1 (ticket scenario 1).** Build current main and the PR head the same
  way: `cargo build --release -p manta-cli --locked` with Rust 1.98.0,
  the pinned fat-LTO profile, `CARGO_PROFILE_RELEASE_DEBUG=true` and
  `RUSTFLAGS="-C force-frame-pointers=yes"`. Input: the first 230,400,000
  bytes of `20261220/rp160_13.cf32` (300 s at 96 kS/s), with the original
  centre and rate passed explicitly if the prefix has no sidecar. Config:
  the bench `v10dw.toml` as `dec.toml`. On the idle, stock-clock Pi 4,
  alternate three runs per arm:
  `perf record -F 199 -e cycles:u -g --user-callchains -o <arm>.perf.data -- /usr/bin/time -f '%U %S %e' -o <arm>.time manta decode <prefix>.cf32 --config dec.toml --json`.
  Cost per run is the inclusive (children) user-cycle share of
  `FloorBank::update_holding_reference` times that run's user CPU. The
  candidate's median must be under 4.0 CPU-s. Record both ranges, and the
  `ChannelFloor` frame split if `push_at` and `reposition` stay separate
  frames.
  - Main: 
  - Branch: 
- **M2 (ticket scenario 2).** Decode all 162 frozen-corpus outputs on
  both builds, 54 slices × 3 configs, with
  `manta decode <recording> --config <slice-config> --json`. `cmp` every
  pair, then run
  `/Volumes/data/manta-rec/bench/tools/ab_gate.sh <before> <after>` and
  require `GATE PASS`.
  - Byte-identical outputs: 
  - RBN gate: 
