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
  The first omitted term `r^7/7` bounds the truncation error. Since
  `r < 1/128`, this term is less than `2.54e-16`, which contributes less
  than `1.2e-15` dB before rounding.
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
- **D5. Corpus qualification.** The absolute error against `power_db` is
  at most `2e-13` dB on the tested finite nonnegative powers.
  Rounding differences can affect threshold and half-dB histogram
  comparisons. Shipping waits on the frozen-corpus `ab_gate.sh` result
  (AC2) and the Pi 4 profile (AC1). The 46 fingerprints in Synthetic
  decode checks, identical to main's, become the confirmed golden
  reference once AC2 passes.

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

- **Numerical tests, release profile.** `cargo test --release -p
  manta-engine --locked --lib hop_power_db` passes both tests with the same
  measured maximum, `5.684341886080802e-14` dB.
- **MAN-398 grid (AC4).** The before arm printed 288 `GRID` rows. The
  after arm, run with `MAN398_GRID_BASELINE` set to them, printed
  `identical 288 288`, `better 0 0`, `worse 0 0` at 14 s and 30 s, and its
  288 rows are byte-identical to the before arm's.
- **Determinism (AC5).** `json_output_is_valid_and_deterministic_across_three_runs`
  passes on the after arm.
- **Fingerprints (AC6).** Both arms printed 46 `FINGERPRINT` rows
  (V1–V10, V8w, V31, V34, V51 and VR1–VR8, both engines). The sorted
  before and after sets are byte-identical: no vector moved, so no
  field-level change needs explaining and no exact expected output needs
  re-pinning. The last-bit differences D5 allows did not reach any
  threshold or histogram edge on these vectors. The candidate set is:

| Vector | Engine | Exit | Bytes | SHA-256 of stdout |
| -- | -- | -- | -- | -- |
| v1 | hsmm | 0 | 207533 | `adc0d2f945555ab341215ce0565468ab55fdc4657aedfe9b6f542ea9f7211cc8` |
| v1 | legacy | 0 | 80556 | `f8cb7ab5efbd8d4269dfbf81d5068ddc5827b5cae5f744f78e062ea7cca764f5` |
| v10 | hsmm | 0 | 185518 | `52c0ce4b21bf60c4575dcd56f0e6b3c7cffeb75c40f10c3380a56fc66ce42dfa` |
| v10 | legacy | 0 | 76251 | `a2310b8463d0fe6189be52d966ca850e5731fe0cb0d63877396c5de2d4c3018e` |
| v2 | hsmm | 0 | 262796 | `8710f563355b0f6bf2ce80145b52b86d93a76a199c5f5e75dfe93c04ffb43d9a` |
| v2 | legacy | 0 | 71294 | `96bb412e4066c0eeddc33639a91af6602ff91d18c6232590e0127c968f535298` |
| v3 | hsmm | 0 | 109460 | `4f2a6379d9febf6ba83387aaa3ef5e0b21aa4125588eb1be58e402daff2af229` |
| v3 | legacy | 0 | 71799 | `76c04242023ea7796849827e0719159bc7e7f88bb872a0a0df6ded0288914e5d` |
| v31 | hsmm | 0 | 208683 | `7afa54c20fdec36e275f9f9c4f47ec20dd1d02bbef32b32427266dd3839185cc` |
| v31 | legacy | 0 | 81911 | `18f5b0c3f1aa32293dbed939dfff643c1f9a8310b8b31b3b80eeadd2e3d22d96` |
| v34 | hsmm | 0 | 215252 | `4089961854afc80679369347b3e576c8c46509ee660f37e73530bb3a1c205a68` |
| v34 | legacy | 0 | 76864 | `06b6ce8a7932c1496ae6217de57db7c6aa76000f138e8d7fd084fef9ba3e0f71` |
| v4 | hsmm | 0 | 254128 | `e39eba2a9de07c57ce30731b74bc9f361805dd79cb4e53887614b3344de98819` |
| v4 | legacy | 0 | 86199 | `db513be189063ddf98baaa4d9deb6a54a6195ea330d2a56a402ee64e0fa92fb3` |
| v5 | hsmm | 0 | 244617 | `e49764125cbd95bfa352f45fb245450b43187aaba2c04cceee786bcce47948a2` |
| v5 | legacy | 0 | 84018 | `2a1e8fb3cdf3634d7ea6341d905cb1fa37fc5c514d615cddadf4f79b499dd68d` |
| v51 | hsmm | 0 | 218696 | `21229cbbe4238b835f78966974472699fa55dfa9737ef10ece47e3233b9361a2` |
| v51 | legacy | 0 | 69112 | `67b200b15a5bfd21ebb337e88bf626bf7b79f1f859a089f0b8a6020ae4368024` |
| v6 | hsmm | 0 | 229005 | `057f3ece7bc07c74a4cb94ad3a9299466000f2c87761b7a12d664e84994426ed` |
| v6 | legacy | 0 | 80519 | `05c14d810b5273cb9ae98cf292bcce6aa3a24abdb81963adc195a7b9d1de653d` |
| v7 | hsmm | 0 | 510634 | `d17b1f6160d41e4319c3c0cb47edd0973c9fad3a6343226f35d91f7565c67f47` |
| v7 | legacy | 0 | 176960 | `2290da11f0337d033c73b98df8d91c0831ba2a23b6dbca19a71521a66b2e86ce` |
| v8 | hsmm | 0 | 11220249 | `7391fae5dc8d19595359c25bf6149ce8ba7f816929cee936254280af924b2b52` |
| v8 | legacy | 0 | 4137494 | `f9ad1d9f5447ceae294e14551eb45318a83948e1bb23689e277b88894ae2c794` |
| v8w | hsmm | 0 | 11539656 | `a1b06fe784fd8873e7012940d0a40f6feaff00b75f23dcb4bd5f5d7bc9752d3a` |
| v8w | legacy | 0 | 4341817 | `345400cd512a8d874de1808aea9f1f7d4704aef79481ed4f888ec63a14f6f150` |
| v9 | hsmm | 0 | 219103 | `c041f58cd619e71b496fc8327d488650c37ac9aa54bdcafe806c58c7de1353d9` |
| v9 | legacy | 0 | 68502 | `aae7b77d716c8e7870c3b1875297b0ab807594638837e2cdb8a7e450f6c5d60e` |
| vr1 | hsmm | 0 | 368031 | `5e3f8bd057a5f3a1436f150bd9c04d20f8fab50baf38a2936cf58e0a3f0bbf07` |
| vr1 | legacy | 0 | 113337 | `40b6621df658a59b167845726733bc64a4ec30400be159ed24a0179514fcf5d5` |
| vr2 | hsmm | 0 | 372882 | `19ae14eb002685ef099859e43f6acee6f75e5755afece1c03e1cc68686b32583` |
| vr2 | legacy | 0 | 120652 | `8512de9efff8c8c1a0f30ec0e3d9fc8b4264f009ef4d32e6920badbc0e43d71b` |
| vr3 | hsmm | 0 | 309048 | `5d6bdff1d61d623d573a4c05dc4014640116ba49b7395f4a640debfdee3208cf` |
| vr3 | legacy | 0 | 90516 | `bdb964ecc1dbbe4170df3b40fac57ace3e44589307d44fe77eb2221c302653ad` |
| vr4 | hsmm | 0 | 322566 | `0358800ec618672afc7302633c7dd1055a956a3cf28b7acd5e76e6c681d5c240` |
| vr4 | legacy | 0 | 99099 | `8ed298ce059fe0386087b2685cc28cdf47e5d257d915ae207b1831847e1f25b3` |
| vr5 | hsmm | 0 | 314773 | `ddb0a2a121c87898ae04321da033cafcee9aface0a6acfd9953a44dd5acd56dc` |
| vr5 | legacy | 0 | 66830 | `5f5d54c9eb941682067d005fac962037069db9f5a94789eb12e15359215d6e81` |
| vr6a | hsmm | 0 | 289232 | `0496627af1ebd4d7893996dc88d66724c6a515ab59ccfb5c8c59fd29665995fc` |
| vr6a | legacy | 0 | 93860 | `f0b038621a7bfe6a097e2e9156ca1dba5883bd3daa1fd39429f20a68cd470d41` |
| vr6b | hsmm | 0 | 258457 | `180fbff1374e4c25d006848bef53e86bd0284c2bfbfff912afa9441a4ae317a2` |
| vr6b | legacy | 0 | 91256 | `23c61378d9eb1f332e13ecf207953a57acfa904c99731af574ea3f2384270e59` |
| vr7 | hsmm | 0 | 368386 | `f7cb2026aba172421d9118413a0099f9f049ad679ac398b92ee015e30a28fe8b` |
| vr7 | legacy | 0 | 100731 | `d3bc75b783818e6743202f0ae25a35be05ccde49380a9ed6ab32a6eeb264b9cf` |
| vr8 | hsmm | 0 | 301831 | `34006bb7c9642ace0ed2e264a1992a1d219c2b00457e312d89280ed79553e9bb` |
| vr8 | legacy | 0 | 95719 | `50dcd4c35f041c15f26a666aff380957efdec95e0033c5b0d0bab3e78a729574` |

Because no vector moved, decoder output on the synthetic vectors is
unchanged and `CHANGELOG.md` gets no decoder-output entry. If the corpus
run shows spot changes, that entry is added with the AC2 result.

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
- **AC6 (golden reference): provisional.** The 46-row fingerprint set in
  Synthetic decode checks becomes the golden reference when AC2 passes.
  Until then it is a candidate. Rerun `decode_fingerprints` on the final
  build after the bench pass and check it against that table.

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
