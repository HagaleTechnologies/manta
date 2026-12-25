# MAN-818: the 12 kS/s KiwiSDR stream loses no call; the gate was a coin flip

Date: 2026-12-25. Ticket
[MAN-818](https://linear.app/hagale/issue/MAN-818): a KiwiSDR band streamed
at the default 12 kS/s should copy the weak calls the 96 kS/s stream
copies. Follows
[MAN-758](2026-12-24-man758-kiwi-stream-rate.md), whose recorded-band gate
on the 20 m real-RF recording spotted 3 calls at 96000 and 2 at 12000. The
0.2.0 release was held on this ticket.

Calls are replaced by letters, as in the MAN-758 record: A on 14,010.0 kHz
(18 WPM), B on 14,012.0 kHz (27 WPM), C on 14,016.0 kHz (30 to 31 WPM,
1.4 kHz above the 14,014.6 kHz centre), the call the 12000 replay missed.

## Verdict

The 12000 path has no sensitivity loss on this recording. C is a
one-chance call at every rate: each decode copies it in full six or seven
times, the spot validator's repetition gate needs two copies close
together, and only one pair is close enough. Whether that pair is spotted
depends on where the channelizer's 2.67 ms hop grid falls on the keying.
Moving the stream's start by a quarter hop (0.67 ms) turns C on or off at
96000, 48000, 24000 and 12000 alike. The MAN-758 gate decoded each rate
once, so it compared one hop phase at 96000 with another at 12000.

No engine, DSP or input code changed. The gate now decodes each rate at
four hop phases and compares the calls any phase spotted. On this
recording it passes: the same 3 calls at 96000, 24000 and 12000, and C is
spotted in more phases at 12000 than at 96000.

## Where C goes

Recording: the MAN-758 second real-RF attempt, 96,000 S/s, 1,899.2 s, no
gaps. All decodes use `PipelineConfig::default()`.

**Single decodes, one hop phase each** (`decode_samples`, as the MAN-758
gate does). "Halfband" is the capture decimated by `manta_dsp`'s halfband
cascade and decoded directly. "Replay" is the capture decimated by 8 and
served at 12 kS/s through the fake receiver into `KiwiIqSource` at the
given rate.

| Path | Calls |
| -- | -- |
| capture at 96000 | A, B, C |
| halfband 48000, 24000, 12000 | A, B |
| replay at 96000, 48000, 24000, 12000 | A, B |

The replay read at **96000** misses C too. With the same input, the
1,024-channel and the 128-channel paths agree, so the channel count is not
what loses C. The replay changes the input slightly, and that is enough to
flip C.

**Hop-phase sweep.** The capture, halfband-decimated (no replay), decoded
through a source reporting the KiwiSDR's ±5 kHz passband, with the start
moved by 0, 1/4, 2/4 and 3/4 of a hop:

| Rate | Quarter hop | Phases that spot C | Spots of A and B |
| -- | -- | -- | -- |
| 96000 | 64 samples | 1 of 4 (shift 0) | every phase |
| 48000 | 32 samples | 1 of 4 (shift 1/4) | every phase |
| 24000 | 16 samples | 1 of 4 (shift 3/4) | every phase |
| 12000 | 8 samples | 1 of 4 (shift 2/4) | every phase |

Every rate spots C in exactly one phase in four. Which phase moves with
each halfband stage's group delay: 63 input samples at 96 kS/s is 0.66 ms,
about a quarter hop.

**Every step before the spot gate succeeds at every rate.** `manta decode
--weak-report` with a three-line key (one row per call over its RBN
window) on the capture and on the replays at 96000, 48000, 24000 and
12000: every call `track born`, `confirmed yes`, `decoder yes`, copied in
full (C `5/5`), `lost_at -` at every rate. `manta decode --observations`
shows where they part:

| Path | C's framed copies | Decisions |
| -- | -- | -- |
| capture at 96000 | 7 | 6 `withheld: repetition` (1 of 2), 1 `spotted` (2 of 2) |
| replay at 96000, 24000, 12000 | 6 | 6 `withheld: repetition` (1 of 2) |

At 96000 the spotted copy starts at 756 s and its second repetition is the
copy at 667 s. In every replay the 756 s copy loses one dit of the call's
last character, so it reads as a different call (word confidence 0.29 at
every rate), and the 667 s copy stays alone. The replays' other six
copies match the capture's in time, and their word confidences agree to
0.01 across 96000, 24000 and 12000.

**What it is not:**

- Decimation roll-off. The halfband 96 to 48 kS/s output matches the
  capture's own samples to -98.7 dB over the first 120 s, and that stream
  still misses C at shift 0 and spots it at shift 1/4. C is 1.4 kHz from
  the centre, far inside every stage's flat band.
- Channel boundaries. Channel spacing is 93.75 Hz at every rate, and C's
  copies sat at 14,015,998.7 to 14,016,002.8 Hz in the capture and in
  every replay.
- Speed tracking. C's 96000 spot reported 31 WPM, as RBN did, and the
  replays at 96000, 24000 and 12000 copy C's other six copies at the same
  times as the capture. A lost speed lock would not do that.
- The noise floor. The same copy gives the same SNR at every rate (next
  section).

## SNR at each rate

A spot's SNR is that of the copy that was spotted, so the "best SNR" the
MAN-758 gate printed changes with which copy was spotted, not with the
rate. The same copy at each rate, from the hop-phase sweep:

| Call, copy | 96000 | 48000 | 24000 | 12000 |
| -- | -- | -- | -- | -- |
| C, 756 s | -7.5 dB | -7.5 dB | -7.5 dB | -7.4 dB |
| A, 1,398 s | +16.4 dB | +16.4 dB | +16.4 dB | +16.2 dB |
| A, 1,516 s | -9.8 to -10.2 dB | -9.8 to -10.2 dB | -9.8 to -10.1 dB | -9.4 to -10.2 dB |
| B, 1,206 s | -2.2 to -2.3 dB | -2.2 to -2.3 dB | +2.5 dB | +2.4 to +2.6 dB |

A's spot is the 1,398 s copy in the phase that also spots C and the
1,516 s copy otherwise, at every rate. That is why the MAN-758 gate's
12000 run reported A at about -10 dB. C and A carry the same SNR at every
rate. B reads 4.8 dB *higher* at 24000 and 12000 than at 96000 and 48000,
in every phase. That is not a loss and was not traced further.

## The gate rule now

`a_recorded_kiwi_band_spots_the_same_calls_at_every_kiwi_rate` (`#[ignore]`,
`MANTA_KIWI_RECORDING`) decodes:

- the capture at 96000, starting 0, 64, 128 and 192 samples in;
- its decimate-by-8 replay through `KiwiIqSource` at 24000 and at 12000,
  starting 0, 8, 16 and 24 samples into the 12 kS/s stream.

The calls spotted in any phase must be the same at every rate. The report
prints each call's phase count and best SNR per rate. A call that every
phase of one rate misses is a real difference and fails the gate. One
that comes and goes with the phase is reported but does not fail it. The
CI test `the_recorded_band_gate_compares_calls_over_every_hop_phase` pins
the quarter-hop sizes (64, 16 and 8 samples) and both outcomes on spot
lists shaped like this recording. The synthetic CI parity scenes are
unchanged and still require equal sets from a single decode.

Result on this recording (build host, release profile, 228 s):

```
96000 S/s: 3 calls over 4 hop phases: {A, B, C}
  C: 1/4 phases, best SNR -7.48 dB
  A: 4/4 phases, best SNR 16.69 dB
  B: 4/4 phases, best SNR -2.18 dB
24000 S/s: 3 calls over 4 hop phases: {A, B, C}
  C: 2/4 phases, best SNR -5.38 dB
  A: 4/4 phases, best SNR 16.82 dB
  B: 4/4 phases, best SNR 2.63 dB
12000 S/s: 3 calls over 4 hop phases: {A, B, C}
  C: 2/4 phases, best SNR -5.38 dB
  A: 4/4 phases, best SNR 16.53 dB
  B: 4/4 phases, best SNR 2.62 dB
test a_recorded_kiwi_band_spots_the_same_calls_at_every_kiwi_rate ... ok
```

## The 24000 fallback

Not needed. The owner's fallback was a 24000 S/s default if the loss
were real and not quickly fixable. The loss is not specific to 12000, and
24000 shows the same one-phase-in-four behaviour for C (above), so it
would not buy C back. Kept for reference: on the Pi 4 the MAN-758 run
measured 12.06 CPU-seconds per 300 s at 12000 and 61.95 at 96000. 24000
was not measured on the Pi; the x86 ratios in the MAN-758 record (3.75 s
against 3.08 s at 12000) put it near 15 CPU-seconds, still under the
30-second limit.

## Open

- A call copied in full six times in half an hour, spotted or not by a
  0.67 ms shift of the hop grid, is a decoder robustness question at every
  rate. Here it decides between "C" and a call one dit away at word
  confidence 0.29. Fixing it would change decoder output, so it is not
  part of this ticket.
- B's 4.8 dB higher SNR at 24000 and 12000 is unexplained.
- One recording with three calls. A busier band would show whether
  phase-dependent calls are common.
