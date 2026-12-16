# MAN-607: callsigns lost to word spacing are recovered by re-segmentation; spot yield roughly doubles at the same precision

Date: 2026-12-16. Ticket: MAN-607 (with measurements for MAN-609, MAN-611 and MAN-612).

**Status:** proposed. The prototype is behind experiment switches; nothing
changes by default.

## Problem

On a clean 30-minute 40 m recording (Red Pitaya, 2026-12-16, I/Q swapped per
MAN-606), manta copied hand-sent and bug-keyed CW correctly but spotted only
6 stations. The characters were right; the word boundaries were not. manta's
own timing estimator shows why: character and word gaps overlap for real
senders (NZ0T: character gaps 3.95 +- 1.02 dits, word gaps 8.61 +- 2.03;
WB5NHH: 3.12 +- 0.34 and 6.13 +- 2.32). One fixed rule both split calls
(`NZ 0 T`) and fused them with their frame (`CQCQDEWB5NHH`). Contest
operators fuse whole exchanges (`IO0AIO0ATEST`, `TUEI7M`, `5NN14TUEF6T`).

## What the prototype does

`crates/manta-spot/src/resegment.rs`, applied as each word completes and
before any role latches:

1. **Split** leading `CQ`/`DE` off a fused word (`CQCQDEWB5NHH`).
2. **Decompose** a fused exchange into keywords (`CQ DE TU TEST CONTEST WPX
   WW DX QRZ 5NN TNX UP K R 73`), plausible calls and a serial after `5NN`:
   the reading with the most reference-list (MASTER.SCP) calls, then the
   fewest pieces; ties leave the word alone. Two different calls may sit
   side by side only when both are on the list; an exact doubled call
   (`OT2AOT2A`) is its own evidence.
3. **Join** up to five fragments into one call (`NZ 0 T`) only when the
   reference list holds the result. Guards from the corpora: never absorb a
   complete call; extend a complete call only by one letter, and only when
   the list knows the result and not the head (`K4EW G`, not `HD2A EE`); no
   runs of E/I/T dit noise; the first fragment has a letter; at least four
   characters. Unrestricted joins produced junk (`E5EQ`) that, through the
   MAN-104 sign-off rule, cost a real spot on B2.

Experimental, measured separately:

- `MANTA_EXPERIMENT_TEST_FRAME=1`: `<call> TEST` (`TU IO4M IO4M TEST`) reads
  as the running station's CQ self-ID. This reverses one MAN-104 test
  expectation (the runner in `TU W5AU TEST K1ABC` is now spotted; the next
  caller still is not) and needs a decision.
- `MANTA_EXPERIMENT_SKIMMER_COUNT=1` (MAN-609): message word gap 1, so a
  doubled call and every separate copy count, as CW Skimmer counts.

## Measurements

B2 (15 min of CQ WW CW 2025, RBN truth from the 2025-11-29 archive):

| Setting | True | False | Precision | Recall (all RBN) | Recall vs K5TR |
|---|---|---|---|---|---|
| Default | 164 | 2 | 98.8% | 6.8% | 19.6% |
| Fusion + re-segmentation (CQ/DE split, joins) | 190 | 4 | 97.9% | 7.4% | 22.0% |
| + exchange decomposition | 280 | 5 | 98.2% | 10.1% | 31.1% |
| + `<call> TEST` frame | 317 | 5 | 98.4% | 11.2% | 34.5% |
| + digital-window filter off | 359 | 6 | 98.4% | 12.4% | 38.8% |
| + fillers, keyword-only, doubled calls (**v4**) | 364 | 6 | 98.4% | 12.7% | 40.2% |
| v4 + Skimmer-style counting (**v5**) | 390 | 11 | 97.3% | 13.3% | 43.1% |
| v4 + `[decode] prior = "on"` | 331 | 5 | 98.5% | 12.1% | 36.8% |
| v4 + `[decode] engine = "hsmm"` | 324 | 21 | 93.9% | 11.5% | 34.5% |

Distinct spotted calls, default vs v4 vs v5, with nothing lost anywhere:
clean 40 m 6 / 13 / 16; 40 m with FT8 transmit gaps 1 / 5 / 8; WPX 32 / 62 /
65. Synthetic hand-keyed scenes (16 stations each, known truth), default vs
v5: keyer 16 / 16, K4EWG-like 14 / 15, bug 8 / 15, heavy hand 11 / 15, with
no false spot in any scene.

Miss attribution against K5TR (the phase that lost each call it spotted),
default vs v4: segmentation 15 -> 5, withheld for repetition 31 -> 11,
uncertain role 19 -> 9, no track 22 -> 0 (19 of those were inside the
digital windows, MAN-611); garbled 24 -> 21 and not decoded 13 -> 12 are
decoder limits this work does not touch.

## What limits the decoder

On clean synthetic signals the legacy decoder is near-perfect: character
error rate about 0% from 15 to 40 WPM down to 0 dB SNR. Two equal 20 dB
stations decode perfectly from 140 Hz apart (100 Hz and closer fails, near
the keying bandwidth). The remaining contest misses are weak and crowded:
on B2, garbled calls have median SNR 2.8 dB and about 7 other tracks
within 300 Hz. The mechanism (MAN-613): a strong neighbour's keying-edge
energy 140 to 250 Hz away is read as fast keying in a weak station's track
during the weak station's pauses, which corrupts its speed estimate and its
next transmission. A 10 dB station beside a 30 dB one: 154% character error
rate at 140 Hz, 161% at 180 Hz, 25% at 250 Hz, 0% from 300 Hz. In crowded
synthetic scenes manta made no false spot at all; crowding costs recall,
not precision.

## Consequences

- Canonical spots: v4 (98.4%). Permissive spots: v5 (97.3%). MAN-610 builds
  the per-output policy.
- The digital-window filter cost 19 of K5TR's calls in a contest; MAN-611.
- The HSMM engine segments better but garbles more at contest speeds; its
  soft gaps are the input MAN-608 should use, not its character model.
- The next decoder gain is MAN-613 (neighbour key clicks), not character
  modelling: the decoder already copies clean signals near-perfectly.
- Before shipping: a `[spot]` config key instead of the environment switch,
  per-character timestamps for split pieces instead of interpolation, and
  the 2026-12-16 40 m recording as a corpus entry with RBN truth.
