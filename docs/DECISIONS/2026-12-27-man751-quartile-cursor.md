# MAN-751: each channel's noise-floor quartile is kept current by a cursor instead of a rescan

Date: 2026-12-27. Ticket: MAN-751, from the MAN-747 Pi 4 profile.

## Context

Every 15th hop (`DECIMATION_HOPS`), `FloorBank::update_holding_reference`
pushes one value into each channel's 250-entry ring and reads the ring's
lower quartile (SPEC §2.1). The read walked the 280-bin histogram from bin
0, zero-filled a 2 kB buffer, scanned all 250 stored values for the
quartile's bin and ran a selection to return the exact stored value
(MAN-633). Only one value had entered and one had left since the last
read.

On the Pi 4 the ticket's profile put 21.4 % of a quiet 160 m band's CPU
samples in the decimated floor update, 17.0 % in the quartile lookup alone
(about 16 CPU-s of a 75 CPU-s run). The research phase found the ring scan
and the selection to be about 85 % of the lookup.

## Decision

- **D1. A cursor with a sorted cache (the research's design B).** Each
  `ChannelFloor` carries `q_bin` (the bin the last read's rank fell in),
  `below` (ring entries in bins below `q_bin`) and `members` (a sorted
  copy of `q_bin`'s exact values). `push` keeps `below` and `members`
  current. A read starts at `q_bin`, steps down or up the histogram until
  the rank falls in a bin, and indexes `members`. The design the ticket's
  agent note suggested (the bin and the count only) measured 1.3x to 1.9x
  in the research, because an entry entering or leaving below the
  quartile's bin shifts the rank inside it and forces a rescan on about
  40 % of reads.
- **D2. `MEMBER_CAP = 32`.** Stationary noise puts about 6 to 8 of the 250
  ring entries in the quartile's 0.5 dB bin (the research measured a mean
  of 7.5). A bin holding more than 32 entries (a near-constant input)
  reads through the old `nth_in_bin` scan, at today's cost. The cache adds
  264 bytes per channel (2,800 to 3,064 bytes, about 270 kB per 1,024
  channels).
- **D3. One cursor serves both reads.** Leaving out `skip` bottom-bin
  entries makes the read's target the `(target + skip)`-th smallest entry
  of the whole ring, so the raw floor (`skip = 0`) and the usable floor
  (`skip = lead_silent`) read from one cursor. After a block first seeds,
  the two reads can land in different bins until the remaining leading
  entries age out, within one 10 s ring window. A bin change invalidates
  the cache. The read rebuilds it for a nonzero bin holding at most 32
  entries. Bin 0 returns its centre and an over-capacity bin uses the scan.
- **D4. Invariants.** `below` is the number of ring entries in bins below
  `q_bin`. While `members_valid` is set, `members[..members_len]` is
  exactly `q_bin`'s ring entries in `f64::total_cmp` order. A fresh channel
  starts at `q_bin = 0`, `below = 0`, `members_valid = false`, which is
  where the old walk started, so the first read needs no separate path.
  Bins are monotone in value and `total_cmp` is a total order on bit
  patterns, so finding the same order statistic gives the same bits. Bin
  0 still reads as its centre, so NaN (which maps to bin 0) never reaches
  the cache.
- **D5. The debug oracle.** The old read stays as
  `ChannelFloor::quantile_db_scan`, and `quantile_db` ends with
  `debug_assert_eq!` on the bits of both reads. It is compiled in every
  profile, not behind `#[cfg(debug_assertions)]`, because
  `debug_assert_eq!` type-checks its arguments in release too. In release
  the call is dead code and the optimiser drops it. In the dev profile
  every test in every crate that runs a `FloorBank` checks each read
  against the old scan.
- **D6. A frozen test reference.** The test module keeps `ScanFloor`, the
  pre-MAN-751 `ChannelFloor` copied verbatim (less `usable_len`).
  `quartile_cursor_matches_the_scan_bit_for_bit` checks the raw floor
  after every push and the usable floor while leading silence remains.
  A second pass over the same inputs skips about a third of reads to
  check cursor catch-up. The reference is independent of production
  code, so it also catches a bookkeeping bug in `push` that the in-place
  oracle would share.
- **D7. One pass per channel and a stack block median.** The decimated
  branch pushes and reads each channel in one visit, and `median` sorts a
  `[f64; BLOCK_CHANNELS]` stack copy with the same stable sort and
  comparator instead of a heap `Vec`. Both give the same bits by
  construction: each channel's reads depend only on its own ring and its
  block's seed count, which the seed loop settles first. Neither showed a
  gain above the x86 host's noise; they stay for the Pi 4, where the
  first saves a second visit to each 3 kB channel record per push and the
  second saves 64 heap allocations per push at 1,024 channels.
- **D8. The rule for new code.** Any new write to a `ChannelFloor`'s
  ring or histogram must keep `below` and `members` true to D4, and the
  differential test and the oracle must keep passing. Otherwise the
  floor's bits move.
- **D9. No `CHANGELOG.md` entry.** MAN-83's rule lists decoder-output
  changes only (MAN-526 D10, MAN-748 D7), and no output changed (below).

`floor_db` and `usable_floor_db` now take `&mut self`. They are private to
the module; every public signature of `FloorBank` and `Gate` is unchanged,
so no caller changes. `manta check`, `manta doctor` and gain setup build
their own `FloorBank` and get the change through it.

## Decode output

`quartile_cursor_matches_the_scan_bit_for_bit` passes in both the dev and
release profiles. It covers stationary noise, keyed carriers, 6 dB level
steps, repeated values over ten bins, a constant input, bottom-bin silence
mixed in, exact 0.5 dB bin edges, ±inf with ±0.0, a slow drift, a
quartile bin too full for the cache, the partial ring, and 0, 40, 80 or
120 leading silent pushes. It compares 504,000 raw floors in the
every-push pass and 334,270 in the sparse pass, with usable-floor
comparisons while leading silence remains.

The test catches cache bugs without the debug oracle. Each mutation below
was applied alone, run under
`cargo test --release -p manta-dsp --lib --locked floor`, and reverted:

| Mutation | Result | AC1 test's failing assertion |
| -- | -- | -- |
| (a) `cursor_leave` never removes the evicted value from `members` | 36 passed, 2 failed (with `floor_tracks_any_input_scale_exactly`) | the raw-floor `assert_eq!` (`... floor`) |
| (b) `cursor_leave` never decrements `below` | 35 passed, 3 failed (with `floor_tracks_any_input_scale_exactly`, `channelized_noise_calibrates_linear_mean_against_quantile_floor`) | the raw-floor `assert_eq!` (`... floor`) |
| (c) `quantile_db` keeps `members` valid after the cursor moves | 32 passed, 6 failed (five others, three by slice-index panics) | the usable-floor `assert_eq!` (`... usable`) |

A 96 kS/s, 1,024-channel scene with callsign traffic
(`python3 -I scripts/spot_bench/synth.py <dir>/s40 --seed 7 --minutes 2`:
16 stations, 40 transmissions) decoded with
`RAYON_NUM_THREADS=1 manta decode s40.cf32 --json` gave the same output on
the merge base `2bfb9a3` and on this branch, three runs each: 588,083
bytes, SHA-256
`7948f3d126f758c159594eb7123397cb88192ebe42bef037e1f8c5f7c6654c6e`,
5 spots, `cmp` identical. Both sides were release builds with
`CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16`,
each in its own worktree and target directory.

The 46-run `decode_fingerprints` comparison (23 vectors, two engines) did
not run in the implement phase: on this shared host each side takes about
44 minutes, and the phase's time went to the repository gate. The plan
phase ran it on the same production code (with one redundant init flag
that D4 removed) against `eb38840`: both sides wrote 46 identical lines,
sorted-file SHA-256 `a9aae36fd52f08b3f77556e03ef0560321fd65928db4f32b1b8ba9c8e52bea65`.
The dev-profile oracle (D5) also checks every floor read of every
workspace test that decodes, against the old scan, in the repository
gate.

## Measurements

No Cortex-A72 run is possible from the cloud container this was built in.
The x86 host was an AMD Ryzen 9 5950X (32 logical CPUs) shared with other
tenants, load average 24 to 27.

`floor_update/96khz_1s_1024ch` (`crates/manta-dsp/benches/floor_gate.rs`)
times `FloorBank::update` alone at 1,024 channels, one second (375 hops)
per iteration. Base is the branch's first commit (the test and the bench,
no production change). Both executables were built with
`cargo bench -p manta-dsp --bench floor_gate --locked --no-run` in separate
target directories, then alternated:
`<exe> --bench floor_update --warm-up-time 1 --measurement-time 4 --noplot`.

| Round | Base | Branch | Ratio |
| -- | -- | -- | -- |
| 1 | 9.87 ms | 2.03 ms | 4.85 |
| 2 | 10.09 ms | 2.01 ms | 5.02 |
| 3 | 11.88 ms | 2.15 ms | 5.52 |

Median ratio: 5.02. The MAN-526 `floor_gate/192khz_1s_2048ch` group
(`power_db`, floor and gate at 2,048 channels), once per side: 80.6 ms
base, 22.5 ms branch.

End to end, the 96 kS/s scene above (`RAYON_NUM_THREADS=1`, user CPU,
three alternating rounds): base 4.83, 4.86, 4.57 s; branch 3.98, 3.76,
3.78 s (about 20 % less).

Projection for the Pi 4, not a measurement: the x86 floor-only ratio of
4.9x to 5.5x applied to the ticket's 16 CPU-s gives about 2.9 to 3.3 CPU-s.
The old read pulled about 40 cache lines per channel per push (2.5 kB of
`ring` and `vals`) through a 1 MB L2 that cannot hold 2.9 MB of floor
state; a push and a cursor read together touch six to eight.

## Maintainer checks and follow-up

The maintainer recorded these results on MAN-751 for base `2bfb9a3` and
PR #801 head `893af776`. The ticket gives the location of the profiles
and replay evidence.

- **M1.** On the Raspberry Pi 4, the first 300 s of the 96 kS/s 160 m
  recording took 14.93 to 15.21 CPU-seconds in
  `FloorBank::update_holding_reference` on the base and 5.71 to 5.99 on
  the branch. The measurement uses the inclusive `perf` user-space cycle
  share times the run's user CPU time. The branch missed the target of
  under 4 CPU-seconds. The profile attributed about 3.5 CPU-seconds to
  `ChannelFloor::push`.
- **M2.** All 162 frozen-corpus `manta decode --json` outputs were
  byte-identical across v1, v2, and the three configurations. The v1
  `ab_gate.sh` run printed `GATE PASS` with the same matched and false spot
  counts on both builds. The v2 gate did not finish.

MAN-826 accepted the measured improvement for PR #801 and moved the
under-4-CPU-second target to MAN-831.
