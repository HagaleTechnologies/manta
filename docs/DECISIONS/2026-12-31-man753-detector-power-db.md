# MAN-753: the detector's hop sweep converts channel power to dB without a libm logarithm

Date: 2026-12-31. Ticket: MAN-753, one of the MAN-747 Pi 4 profile
breakdown tickets (siblings MAN-748, MAN-749, MAN-750, MAN-751).

## Context

Every hop, `TrackManager::step_hop` converts all 1,024 channel powers of a
96 kS/s band to dB with `manta_dsp::channelizer::power_db`, SPEC §1.3's
`10*log10(P + 1e-20)` in f64. That is 384,000 double-precision `log10`
calls a second per band. The values feed the crash detector, the gate's
smoothing, the floor histogram, the RTTY and co-modulation detectors and
the neighbour-edge mask. On a Raspberry Pi 4, at origin/main `096b083e`,
the C library's logarithm routines took 5.1 % of the user-cycle samples
of a 75 CPU-second `manta decode` of the first 300 s of the 2026-12-20 13Z
160 m recording: about 3.8 CPU-seconds. The ticket's target is under
1.5 CPU-seconds on the same run.

## Decision

- **D1. A table-and-series f64 conversion, private to the hop sweep.**
  `hop_power_db` in `crates/manta-engine/src/track.rs` computes the same
  quantity without calling libm. `P + 1e-20` (`power_linear`) is a
  positive normal f64 for every finite nonnegative f32, zero and
  subnormals included. Its bits split exactly into `2^e * m` with `m` in
  `[1, 2)`. The top seven fraction bits pick an anchor `c = 1 + i/128`,
  and `r = (m - c)/c` lies in `[0, 1/128)`; `m - c` is exact. The result
  is `e*10*log10(2) + 10*log10(c) + 10*log10(e)*ln(1 + r)`, with
  `ln(1 + r)` from its alternating series through `r^6/6` in Horner order.
  The omitted `r^7/7` term is under `2.5e-16`, or `1.2e-15` dB, before
  rounding.
- **D2. The table is built at compile time.** `HOP_DB_TABLE` holds
  `(1/c, 10*log10(c))` for the 128 anchors. A `const fn` computes
  `ln(c) = 2*atanh(z)`, `z = (c - 1)/(c + 1) < 1/3`, by its odd series
  through `z^35/35`, where the first omitted term is under `1e-18`.
  Nothing runs at startup and no libm call is involved.
- **D3. Exceptional inputs keep the reference.** A negative, infinite or
  NaN power goes to `power_db` itself, so it gets the exact old result:
  finite while `P + 1e-20` stays positive, NaN past that, `+inf` for
  `+inf`, NaN for `-inf` and NaN. The channelizer never produces these;
  the branch keeps the behaviour identical if it ever does.
- **D4. Only the hop sweep changes.** `power_db` keeps its formula and
  stays the reference for fine-frequency interpolation, the spectrum
  feeds, gain setup and listening diagnostics, and it is the oracle the
  new tests compare against. Per-track `spectral_ref_power` (a `powf`
  round trip, only for a non-Legacy engine with positive `spectral_beta`)
  is separate work and unchanged.
- **D5. Not bit-identical, so gated on the corpus.** The new value agrees
  with `power_db` to within a few ulp of the dB value, not bit for bit.
  Threshold and half-dB histogram comparisons can therefore flip on a
  value that lies within `2e-13` dB of an edge. Shipping waits on the
  frozen-corpus `ab_gate.sh` result (AC2) and the Pi 4 profile (AC1); the
  fingerprints below become the golden reference once AC2 passes.

The table-free alternative from the plan (reduce `m` into
`[1/sqrt(2), sqrt(2))` and sum `2*atanh(z)` to `z^17/17`) was not built:
the table candidate met the numerical bound and the synthetic checks, so
there was no first-candidate failure to fall back from.

## Numerical check

`hop_power_db_matches_reference` compares the new conversion with
`power_db` over 1,101,083 finite nonnegative f32 powers: signed zeros,
the smallest and largest subnormals, `f32::MIN_POSITIVE`, the epsilon's
neighbourhood, unit power, `f32::MAX`, both sides of every lookup anchor
(and so every power of two) at every one of the 254 normal exponents, the
half-dB edges from -200 dB to the top of the f32 range, and an evenly
spaced sweep of 1,000,004 bit patterns. Every result is finite and within
`2e-13` dB. The measured maximum is `5.684341886080802e-14` dB at
`f32::MAX` (385.3 dB), one ulp of the dB value there. Silence and unit
power keep `power_db_matches_spec_epsilon`'s `1e-9` and `1e-6` pins. The
test passes in the dev and release profiles.

The bound is discriminating. Over the same cases a conversion that drops
the epsilon misses it in 451,569 cases and a single-precision conversion
in 1,031,807 (a standalone probe with the test's case list).

`hop_power_db_preserves_exceptional_inputs` checks D3 bit for bit, and
NaN by classification.

## Speed in the implementation container

A standalone `rustc -O` fill loop over 1,024 powers on the x86_64
implementation host (shared with other builds during the run) measured
24.3–24.6 ns per channel for `power_db` and 13.8–13.9 ns for
`hop_power_db`. The ticket's figure is the Pi 4 profile below; the x86
number only shows that the new path is not slower.

## Synthetic decode checks

Both arms were built from the same tree with rustc 1.98.0 and the pinned
fat-LTO release profile on x86_64 Linux: before is main `4a6f1cc`, after
is this change.

<!-- MAN753-AB-RESULTS -->

## Bench-host status

- **AC1 (Pi 4 profile): pending.** It needs ross and the 160 m
  recording. Run three before and three after `perf record -F 199 -e
  cycles:u -g --user-callchains` decodes of the first 230,400,000 bytes of
  `20261220/rp160_13.cf32` with bench `v10dw.toml`, count samples whose
  leaf or call chain is in glibc's `log`/`log10` family once each, and
  multiply the share by each run's user CPU seconds. The candidate
  median must be under 1.5 CPU-seconds.
- **AC2 (frozen corpus): pending.** Run
  `/Volumes/data/manta-rec/bench/tools/ab_gate.sh <before> <after>` on
  the analysis host for default, `v10dw` and `v11dw`. It must print
  `GATE PASS`.
- **AC6 (golden reference): provisional.** The fingerprint set above
  becomes the golden reference when AC2 passes. Until then it is a
  candidate.

## How to repeat

```sh
cargo test -p manta-engine --locked --lib hop_power_db -- --nocapture
cargo test --release -p manta-engine --locked --lib hop_power_db
cargo test --release -p manta-engine --locked --test man398_grid -- man398_grid --exact --ignored --nocapture
cargo test --release -p manta-cli --locked --test decode_fingerprints -- decode_fingerprints --exact --ignored --nocapture
```

Run the grid on the before arm first and pass its `^GRID` rows to the
after arm as `MAN398_GRID_BASELINE=<file>`. Leave
`MANTA_FINGERPRINT_BASE_BIN` and `MANTA_FINGERPRINT_CANDIDATE_BIN` unset
for the fingerprint runs. coppa stays at `f8a4d16d`; the fading fixtures
are unchanged.
