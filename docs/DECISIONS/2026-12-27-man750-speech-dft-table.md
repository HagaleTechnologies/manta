# MAN-750: reuse speech-band DFT coefficients

Date: 2026-12-27. Ticket: MAN-750.

## Context

The co-modulation classifier evaluates each hot region's envelope at 30 frequencies over at most 375 hops. Each evaluation previously called sine and cosine for every frequency and hop. The MAN-747 Pi 4 profile attributed about 14.4 CPU-seconds of a 145 CPU-second busy-band run to the speech-region check. MAN-748 and MAN-749 have since changed the decoder's profile, so that number is historical.

## Decision

Build one process-wide, function-local `OnceLock<Vec<(f64, f64)>>` with 30 contiguous rows of 375 cosine and sine pairs. The first speech-region evaluation builds it at runtime with the host math library. Each angle uses the original expression, `TAU * f64::from(f) * t as f64 / COMOD_HOPS_PER_S`; no period folding or reassociation changes its bits. The builder evaluates each angle's cosine and sine together, as the old loop did, because an optimized build merges such a pair into one `sincos` call (glibc `sincos`; `__sincos_stret` on macOS, whose bits need not match separate `sin` and `cos` calls). The coefficient test compares the pair in one assertion for the same reason; with two assertions its reference called `cos` and `sin` separately on macOS arm64, and the PR's first macOS CI run was red. The DFT keeps frequency outside time, zero-valued real and imaginary accumulators, and the original additions. Rows 6 and 7 remain in the table for simple indexing. The table uses 180,000 bytes of pair storage and is shared across bands. The per-region envelope allocation remains unchanged.

## Decode output

The table and DFT tests compare every coefficient and both magnitude sums bit for bit with a test-only copy of the old loop. The MAN-749 detector digest uses that direct loop as its reference and retains its pinned value. All 46 sorted release-profile `FINGERPRINT` lines match the base build with `cmp`. The ordered `MANTA_MAN372_DIAG=1` trace from `non_cw` also matches: 33,379 diagnostic lines, including 1,277 with marked speech bands. Both runs exited successfully.

## Measurements

On the cloud x86_64 host, the existing `192khz_60s_10blocks_300tones` Criterion benchmark ran three interleaved base/candidate pairs with one-second warm-up and five-second measurement windows. The base used `c134ec8` and the candidate used the same Rust 1.98.0 bench profile. Per-round point estimates were 1.9097/1.0588 s, 1.9701/1.2608 s, and 1.9313/1.1556 s (base/candidate). The median estimates were 1.9313 and 1.1556 s, a 40.2% reduction. The base estimates spanned 1.9097–1.9701 s; candidate estimates spanned 1.0588–1.2608 s. This is a synthetic whole-detector benchmark, not the Pi 4 speech-region CPU-seconds gate.

## Follow-up on bench hardware

On idle Pi 4 `ross`, compare the current-main and candidate release builds with the 300 s 20 m recording, `v10dw.toml`, and `perf record -F 199 -e cycles:u -g --user-callchains`. Count speech-region samples, including callees and inlined code, once each. Multiply the fraction by decoder user plus system CPU time; require under 4 CPU-seconds. On the frozen corpus, compare `manta decode --json` stdout byte for byte for every recording and require `ab_gate.sh` to print `GATE PASS` against the MAN-755 verdict baseline when available. The cloud container has neither board nor recordings.
