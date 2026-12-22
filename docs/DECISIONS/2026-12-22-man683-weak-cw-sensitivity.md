# MAN-683: weak steady CW below 0 dB in 500 Hz, measured baseline and a pulse-matched frontend screen

Date: 2026-12-22. Ticket: MAN-683. Related: MAN-671 (injected-CW bench),
MAN-112 (steered frontend), MAN-116 (sensitivity benchmark), MAN-684
(known-call copies).

**Status:** open. The shipped decoder is unchanged: `decode.engine`
stays `legacy`, the steered frontend stays off, and the new
`DecodeConfig::steered_pulse_hops` research switch defaults to `0`. The
pulse-matched frontend misses the plan's Phase 2 screen, so per the plan's
stop rule weak admission (Phase 3) was not loosened. The bench-host gates
(set-s1 injected copy and precision, live `ab_gate.sh`) did not run: the
bench inputs are not reachable from the cloud runner, so they are
**blocked on bench inputs**.

## Recipe

`crates/manta-engine/tests/man683_weak_cw.rs`. Each scene is 30 s of the
trial's noise, then the ten MAN-116 sensitivity stations (AWGN, the
suite's offsets, so station 0 sits on a channel centre and station 8 is
0.467 of a channel off one). Each station keys one
`CQ CQ DE <call> <call> K`, the stations start 0.5 s apart, and 4 s of
silence follows. Seeds 1 and 2 are development scenes and seed 3 is the
holdback. A seed also picks its ten calls (`series_calls(seed)`), so the
holdback's calls differ from the development calls. The frozen grid is
20, 25 and 30 WPM at -3, -2, -1, -0.25, 0 and +3 dB SNR in 500 Hz. The
reference render is scaled by `gain_for_snr_2500(snr_500 - 10 log10 5)`.

A station counts as one copy when its exact call is a whole token in
one track's decoded text, inside its keying window plus 4 s and within
150 Hz of its carrier. Substrings, other frequencies, other times and
duplicates do not add copies (`scorer_counts_whole_calls_once_per_station`).
A spot whose call, frequency and time fail the truth match is false. A
wrong call at a transmitting station's frequency is a bust. A lease is a
`TrackPromoted`, which is emitted when a track qualifies and leases its
decoder.

```sh
# Fast scorer and scene tests (also in the workspace suite):
cargo test --locked -p manta-engine --test man683_weak_cw
# Precision controls (AC2) and the scene check, in release:
cargo test --release --locked -p manta-engine --test man683_weak_cw
# The red AC1 target and the full grid; MAN683_ARM=baseline|steered|pulse<N>,
# MAN683_SEEDS=1,2 restricts the grid to the development seeds:
cargo test --release --locked -p manta-engine --test man683_weak_cw -- --ignored --nocapture
```

The measurements below used `CARGO_PROFILE_RELEASE_LTO=off
CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16` on main `64ea3d8`.

## Baseline (shipped pipeline)

The copies across all three seeds, out of 30 stations per cell:

| WPM | -3 | -2 | -1 | -0.25 | 0 | +3 |
|---|---|---|---|---|---|---|
| 20 | 0 | 0 | 0 | 0 | 0 | 21 |
| 25 | 0 | 0 | 0 | 0 | 2 | 22 |
| 30 | 0 | 0 | 1 | 1 | 3 | 23 |

No scene produced a false spot or a bust. Single-CQ scenes produce no
spots at all, because the repetition gate needs more than one message
(MAN-684). The loss happens at two stages:

- At -2 and -3 dB, 0 to 2 decoders are leased per scene of ten. This is
  a detection and admission loss.
- At -1 to 0 dB, 2 to 7 decoders are leased per scene, all on a station,
  and they still copy almost nothing. This is an acoustic and timing loss
  after admission.

Lowering admission alone would only lease more decoders that cannot yet
copy.

The frozen holdback baseline in the AC1 test is as follows. At negative
SNR it copies only station 2 at 30 WPM, at -0.25 and at -1 dB. The +3 dB
strong control copies stations {2,3,4,5,6,7,9} at 20 WPM,
{2,3,5,6,7,9} at 25 WPM and {0,2,3,4,5,6,7,9} at 30 WPM.

## Phase 2 screen: decoder frontend arms

`SteeredFrontend::pulse_matched(N)` keeps MAN-112's phase-aligned
two-channel reconstruction and its 31-hop window. It replaces the 30 Hz
windowed-sinc low-pass with a centred coherent sum of N complex hops, a
boxcar matched to one dit. An even N gets half-weight end taps. The
window stays symmetric about the 15-hop group delay, so
`Track::decoder_input`'s delayed-observation bookkeeping is unchanged.
The arm is selected with `steered_frontend = true` and
`steered_pulse_hops = N`. Both are Rust-only, and both are off by
default.

The development seeds (1 and 2) chose the arm. Each cell is copies out
of 20 stations, at -1 / -0.25 / 0 / +3 dB. Every arm copied nothing at -3
and -2 dB.

| Arm | 20 WPM | 25 WPM | 30 WPM |
|---|---|---|---|
| baseline | 0/0/0/14 | 0/0/1/16 | 0/0/0/15 |
| steered (31-tap sinc) | 0/1/2/18 | 1/3/5/18 | 0/5/7/18 |
| pulse15 | 1/5/7/18 | 3/10/12/18 | 1/6/9/18 |
| pulse18 | 1/8/9/17 | 3/10/10/18 | 0/4/4/16 |
| pulse23 | 1/5/5/17 | 2/6/9/14 | 0/1/1/2 |

pulse15 and pulse18 tie on the negative points (26 copies each). pulse15
is better at 0 dB and at 30 WPM, so it is the chosen arm. pulse23 is
longer than a 30 WPM dit (61 ms against 40 ms) and smears it. No arm
produced a false spot or a bust.

**Screen result: miss.** The plan's Phase 2 screen asks for at least half
of the development stations across the negative SNR points. pulse15
copies 26 of 240, and none at -3 or -2 dB, where no decoder is leased.
On the holdback (seed 3), pulse15 copies 9 more negative-SNR stations at
25 WPM and 4 at 30 WPM, against a baseline of 0 and 2. At 30 WPM it
loses the baseline's station 2 at -1 dB. At 20 WPM it gains nothing below
0 dB, and its +3 dB strong control drops station 7. So `copies_late_weak_calls`
would stay red even with pulse15 as the default.

The precision controls in `preserves_spot_precision` (the single-CQ scene
and the looped one-minute scene at -3, 0 and +3 dB, plus noise alone, at
20 and 30 WPM, seed 1) give zero false and zero busted spots for both
the baseline and pulse15. On the looped +3 dB scene, however, pulse15
spots fewer correct calls than the baseline: 8 against 11 at 20 WPM and
7 against 13 at 30 WPM. That is a spot-recall cost at ordinary SNR, and
a second reason not to make it the default.

## Decision

- Keep production behaviour as shipped. Ship the frozen comparison
  (`man683_weak_cw.rs`) and the pulse-matched variant behind its
  Rust-only switch, both off, so the next round starts from these
  measurements.
- The next step is acoustic and timing work after admission, not a
  lower rise threshold. At -1 to 0 dB, leased decoders exist and copy
  little. The plan's Phase 2 candidate (signed mark/space evidence over
  15/18/23-hop coherent windows, with RF-only phase steering) is that
  work. Phase 3's bounded weak admission matters only once a leased
  weak track copies, because at -2 and -3 dB nothing is leased today.
- Do not tune against seed 3. Its numbers above were read after the arm
  was chosen on seeds 1 and 2.

## Bench-host gates

These gates have not run. `/Volumes/data/manta-rec/bench`,
`tools/inject_ab.sh`, `tools/ab_gate.sh` and the set-s1 manifest are not
in this repository or the cloud runner. The 44 against 35 cohort
discrepancy in the ticket is unverified. MAN-683 stays open until a
candidate copies at least 22 of the 44 set-s1 stations at -3 to 0 dB
with zero false calls and zero busts, and holds live-hour precision.
