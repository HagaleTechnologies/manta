# MAN-683: weak steady CW below 0 dB in 500 Hz

Date: 2026-12-22. Ticket: MAN-683. Related: MAN-671 (injected-CW bench),
MAN-112 (steered frontend), MAN-116 (sensitivity benchmark), MAN-684
(known-call copies).

**Status:** The candidate is on the ticket branch. Synthetic verification
and bench-host release qualification are separate. The MAN-671 set-s1
and graded live hours are **blocked on bench inputs**. Keep MAN-683 open
until both bench-host gates pass. The candidate still uses the legacy
decoder and current spot rules.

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

## Earlier production-only frontend comparison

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

The production-only pulse15 arm copies 26 of 240 negative-SNR
development stations. At -3 and -2 dB the original detector prevents
the comparison from testing the frontend because no decoder is leased.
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

## Phase 2 oracle screen

```sh
cargo test --release --locked -p manta-engine --test man683_weak_cw \
  -- --ignored --nocapture weak_oracle_screen
```

The oracle uses identical IQ in each arm, the true carrier, and seeded
WPM. Raw uses the rounded PFB bin. The steered FIR and pulse path use two
phase-aligned bins. The pulse path uses a centered 23-, 18- or 15-hop
window at 20, 25 or 30 WPM, respectively. The duration-constrained
alternative normalizes pulse power against one second of the same
channelized noise prelude. It compares 1- and 3-dit marks and 1-, 3- and
7-dit spaces with no more than one dit of total lookahead. The score
counts exact tokens from one decoder inside the frozen window.

| Oracle arm | 20 WPM | 25 WPM | 30 WPM | Total |
|---|---:|---:|---:|---:|
| Raw bin | 0/80 | 3/80 | 2/80 | 5/240 |
| Steered FIR | 5/80 | 2/80 | 13/80 | 20/240 |
| Pulse envelope | 51/80 | 48/80 | 28/80 | 127/240 |
| Duration evidence at 4 times mean noise | 48/80 | 47/80 | 30/80 | 125/240 |
| KnownTransitions | 80/80 | 80/80 | 80/80 | 240/240 |

The pulse envelope clears 120 copies and improves both endpoint speeds.
Known transitions copy every call, which places the remaining oracle
loss before text formation. Keep the pulse envelope for the legacy
decoder. Use normalized mark and space evidence to qualify weak probes.

## Phase 3 candidate

Ordinary track admission runs first. The weak scan starts with a
settled floor, runs every 15 hops, and keeps up to 16 pending probes.
A probe has two seconds to show a stable carrier and three timed marks
with intervening spaces. A probe holds no decoder or ownership. The
rolling pulse bank shares the same phase-aligned hop across the three
widths. Admission replays the probe's buffered observations through the
existing decoder input delay, then continues with the selected width.
Already-admitted isolated weak tracks can use the 15-hop frontend
without changing their admission. The 13.5 dB steering ceiling uses
this fixture's default 11.5 dB rise plus 2 dB of margin.

The comparison uses `MAN683_SEEDS=1,2 MAN683_ARM=<arm>` with
`cargo test --release --locked -p manta-engine --test man683_weak_cw -- --ignored --nocapture weak_grid`.
The selected settings use 9.5 dB weak rise and hysteresis at 4 and 2.5
times estimated pulse noise for mark start and end. The first
workspace gate found extra tracks near -21.2 kHz in both decimated
goldens. Admission now verifies carrier coherence over eight hops,
where the PFB noise is less correlated. Both unchanged goldens pass
with that check.

| Development arm | Copies below 0 dB / 240 |
|---|---:|
| Baseline | 0 |
| Frontend only | 20 |
| Admission only | 0 |
| Combined, 10.5 dB weak rise | 26 |
| Combined, 9.5 dB weak rise | 42 |
| Combined, 8.5 dB weak rise | 38 |

At 9.5 dB, the combined arm beats the single arms and the prior
unrestricted pulse15 arm's 26 copies. Each arm in the sweep emits zero
false or busted spots on these scenes. In the seed 3 acceptance test,
the candidate copies 1, 7 and 4 station/SNR pairs below 0 dB at 20, 25 and 30 WPM
against 0, 0 and 2 before the change.
At 30 WPM, one baseline copy is lost and three new pairs are copied.
The +3 dB controls retain every original copy.

The work-count test observes zero probes during mature silence and
a maximum of 16 pending probes across 64 simultaneous eligible
peaks. No probe in that dense carrier control leases a decoder.

The 192 kS/s, 300-track Criterion quick profile on the same VM
reported 5.06 s per unrestricted replay at the branch baseline and
3.14 s on the candidate with the coherence check. With restricted
coverage the estimates were 2.38 s and 1.96 s. These runs shared the VM
with other verification work, so they give a rough cost comparison.
The Pi 4 budget remains a separate measurement.

The default candidate remains subject to the two bench-host gates.
The mainline release keeps the baseline until those gates pass.

## Bench-host gates

These gates have not run. `/Volumes/data/manta-rec/bench`,
`tools/inject_ab.sh`, `tools/ab_gate.sh` and the set-s1 manifest are not
in this repository or the cloud runner. The 44 against 35 cohort
discrepancy in the ticket is unverified. MAN-683 stays open until a
candidate copies at least 22 of the 44 set-s1 stations at -3 to 0 dB
with zero false calls and zero busts, and holds live-hour precision.
