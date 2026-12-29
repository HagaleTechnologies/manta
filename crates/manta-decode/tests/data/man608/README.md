# MAN-608 key-transition fixtures

Replay fixtures for `tests/man608_gap_replay.rs`. Each `.keys` file holds one
recorded track's raw key decisions as hop counts. It contains no audio, IQ or
envelope amplitudes. The test feeds them through the production decoder
(`TrackDecoder::push_envelope`) as a two-level envelope. Every replay first
checks that the decoder reproduces the recorded decisions hop for hop.

## Format

```
segment <first sample> <hops fed>
<hop offset> <0|1>
...
```

- A `segment` is one decoder's life. It starts at the decoder's first decided
  hop (`first: true` in the export). An engine track that wakes from DORMANT
  leases a fresh decoder, so one track can have several segments.
- `<first sample>` is the input sample counter of that hop at 96 kS/s
  (256 samples a hop).
- Each following line is a hop offset into the segment and the key decision
  from that hop on (`1` key down, `0` key up).
- `<hops fed>` is how many hops the replay feeds before `finish()`. It is
  either the cut below, or 2 s of key-up after the last decision, capped one
  hop short of the track's next segment.

## How they were made

- Build: main `dbc3ada4` plus the `decode --key-transitions` export from this
  PR. The export adds `KeyTransition` events and leaves every other event and
  every spot byte-identical, which was checked on the full clean capture.
- Command: `manta decode <capture> --json --key-transitions`, with the
  default config and the legacy engine.
- Track ids below are from that run. The PR #696 measurement runs
  (`2c02883a` base, `852be6ec` head) numbered the same NZ0T tracks 267,
  10895, 25585 and 26463.
- Trimming: whole decoder segments only. A segment starts from a fresh
  decoder, so it needs no earlier context for timing learning. Segments
  holding no copy under test were dropped. Where `cut` is given, the last
  kept segment was cut that many seconds after the last copy under test ended.

## Captures

Neither capture is in the repository.

| Capture | sha256 | Start (UTC) | Centre |
|---|---|---|---|
| `rp40m_20261216_0045z_clean.cf32` | `f6a9291de817e2efb7395fd2ba2bff25d5b3ad3cc3975e06fab6de06afdab917` | 2026-12-16 00:45:52.698Z | 7.030 MHz, 96 kS/s cf32 |
| `rp40m_20261216_0009z_ft8gaps.cf32` | `3f9c85bef084276c32e1fe1b9032e1dba9501cc3e943a263244fea2938dac994` | 2026-12-16 00:09:06.844Z | 7.030 MHz, 96 kS/s cf32 |

## Fixtures

Spans are in seconds into the capture.

| File | Capture | Track | Frequency | Segments kept (s) | Cut | Decisions |
|---|---|---|---|---|---|---|
| `nz0t_t290.keys` | clean | 290 | 7035.56 kHz | 61.94–172.79, 203.01–249.83 | 3 s after the copy at 243.91 s | 1016 |
| `nz0t_t10828.keys` | clean | 10828 | 7035.55 kHz | 438.28–485.84 | 3 s after the copy at 479.94 s | 295 |
| `nz0t_t25371.keys` | clean | 25371 | 7035.53 kHz | 1201.40–1248.44 | none (whole track) | 345 |
| `nz0t_t26314.keys` | clean | 26314 | 7035.54 kHz | 1278.12–1320.83 | 3 s after the copy at 1314.94 s | 288 |
| `wb5nhh_t17211.keys` | clean | 17211 | 7054.00 kHz | 833.77–886.30, 890.66–912.74 | none (whole track) | 460 |
| `k4ewg_t34629.keys` | ft8gaps | 34629 | 7003.99 kHz | five segments, 1667.18–1794.95 | none (whole track) | 652 |
| `ragchew_t2.keys` | clean | 2 | 7046.00 kHz | 0.00–100.71 | 6 s after `SAY HITO` at 94.71 s | 1026 |

Dropped segments: track 290's segment at 6.96–61.94 s held only NZ0T copies
that main and `852be6ec` both split. Its segment at 179.56–203.01 s held no
NZ0T copy.

## Expected words

Expectations are the words a human reads on air. They do not copy what main
decodes.

- **NZ0T** (`nz0t_*`): the call is `NZ0T`. His long 0→T gap is a character
  gap, never a word gap. So is a long gap before his digit (`NZ | 0`,
  `N | Z | 0`). When these fixtures were made, main (`dbc3ada4`) decoded 7
  copies whole: 157.60, 161.83, 166.76 and 239.77 s (t290), 475.76 s
  (t10828), and 1310.65 and 1314.94 s (t26314). `852be6ec` split 6 of them
  as `NZ0 T`; only 239.77 s stayed whole. Main had 5 copies that were whole
  and bounded on both sides.
  - Guarded: every one of the 22 copies in the four fixtures is whole
    (`nz0t_every_copy_is_whole`). Each of the 7 copies above stays whole,
    the t25371 copy at 1241.72 s is whole, and the fixtures hold at least 5
    cleanly bounded copies.
  - History: main at `dbc3ada4` split 15 of the 22 copies. MAN-653 left 2
    split, both before the digit (`NZ 0 T`): t290 at 211.09 s and t10828
    at 446.40 s. MAN-698 fixed both, and both copies are now asserted
    bounded on both sides.
- **WB5NHH** (`wb5nhh_t17211`): main has 4 copies, none split, and 2 bounded
  on both sides. The other two read `CQDEWB5NHH`. This guards against getting
  worse than main.
- **K4EWG** (`k4ewg_t34629`): main has 2 copies, both whole and bounded.
  This guards against getting worse than main.
- **Ragchew** (`ragchew_t2`):
  - `THERE IS A STORM`: main reads `THEREIS A STORM` and `852be6ec` reads
    `THEREISASTORM`. Guarded: main's breaks before `A` and before `STORM`.
    Target: `THERE | IS`.
  - `SAY HI TO`: main reads `SAY HITO` and `852be6ec` reads `SAYHIT O`.
    Guarded: `SAY | HITO`, and no break inside `SAY`, `HI` or `TO`. Target:
    `HI | TO`.
  - `ANYWAY HAV A SKED`: main reads `ANYWAYHAV ASKEDO…` and `852be6ec` reads
    `ANY WAY HAV A SKED O…`. Guarded since MAN-653: the breaks before `HAV`,
    `A` and `SKED`. `ANY WAY` against `ANYWAY` is the sender's own spacing
    and is not asserted.
