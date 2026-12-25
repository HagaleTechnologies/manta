# MAN-758: a KiwiSDR stream runs at 12 kS/s, not 96 kS/s

Date: 2026-12-24. Ticket
[MAN-758](https://linear.app/hagale/issue/MAN-758): a KiwiSDR band should
cost a small board in proportion to the 10 kHz it carries, not a full
96 kHz band.

A KiwiSDR sends about 12,000 IQ samples a second carrying a ±5 kHz
passband. Until this change `KiwiIqSource` resampled that stream to a fixed
96,000 S/s, so the engine ran its 1,024-channel channelizer and detector
where 128 channels cover the same band. Now the source resamples to
12,000 S/s by default (`N = 128`, the same 93.75 Hz spacing and 375 Hz hop
rate, so every downstream timing constant is unchanged). Nothing under
`crates/manta-engine/src/` or `crates/manta-dsp/src/` changed: the engine
already takes `fs` from the source, and the channelizer already accepted
12,000 and 24,000 (SPEC §1.1 now lists both rows).

## Context: where a KiwiSDR band's CPU went

The ticket's profile, measured by the owner on a Raspberry Pi 4 (`ross`,
idle), `manta run` against a public KiwiSDR on 7,030 kHz for 300 s,
`perf record -F 199 -e cycles -g`:

| Where the time goes | Share of samples |
| -- | -- |
| Per-hop detector sweep over all 1,024 channels | 33.3% |
| Noise-floor read, quartile and reference updates, gate | about 18% |
| Channelizer and its FFT | about 10% |
| Power to dB (`log`, `log10`) | about 5.5% |
| Upsampling 12 kHz to 96 kHz (resampler, its FFTs and transpose) | about 9% |
| Kernel (decoder-pool wake-ups, network) | 5.6% |
| WebSocket read and sample conversion | under 1% |

CPU: 66.0 s user + 3.7 s system in 300 s, 0.23 of a core. Only about 107
of the 1,024 channels can hold a signal; the rest are swept, floor-tracked
and judged every hop for nothing. The ticket's limit is 30 CPU-seconds in
the same 300 s.

## The rule

1. **Reduce N at the source, not in the detector.** Resampling to a lower
   table rate removes the 1,024-point FFT, the empty channels' sweeps and
   most of the resampler cost. Skipping channels inside the detector would
   keep the FFT and the resampler and touch every per-hop sweep.
2. **12,000 S/s by default; 24,000 S/s when the input sets
   `digital_modes`.** 12,000 is the only rate whose Pi 4 projection meets
   the 30 CPU-second limit. 24,000 is the lowest rate the FT8/FT4
   demodulator accepts (`manta_engine::ftx::RATE_STEP_HZ`); at 12,000 an
   FT8 window would print `not attempted: its 12000 S/s rate is not a
   multiple of 24000`. The floor applies to every stream of an input that
   sets `digital_modes`, including band-plan streams with no FT8 window;
   those still cost well under half of the old 96 kS/s path. A source flag
   that replaces a typed `[input]` drops `digital_modes`, so it streams at
   12,000, matching how `run` already ignores the typed input's
   `digital_modes` in that case.
3. **`capture_rate_hz` picks the KiwiSDR stream rate when it is 12000,
   24000, 48000 or 96000.** The resampler then targets that rate directly
   and no decimator runs, so there is no `decimated capture` startup line.
   `capture_rate_hz = 96000` is today's exact path: it reproduced
   `origin/main`'s JSON byte for byte in the plan-phase prototype. Any
   other value decimates from the chosen stream rate as before (6000, 3000
   and 1500 from 12,000, or from 24,000 with `digital_modes`). A value no
   power of two reaches, such as 192000, still fails at startup, now naming
   the native rate 12000. Every value a KiwiSDR input accepted before still
   starts.
4. **The resampler always runs**, even when a receiver reports exactly the
   stream rate. Real receivers report 11,998.86 to 11,998.96 Hz, and one
   code path keeps the MAN-529 lost-frame clock
   ([decision](2026-11-10-man529-kiwi-ka9q-lost-packet-clock.md)) as it
   is: the loss is converted to output samples at the stream rate, so a
   3-frame gap at 11,999 Hz reports 1,536 samples at 12,000 S/s, and the
   0.5 s splice limit is 6,000 samples there.

## Protocol constants kept

- `SET AR OK in=<audio_rate> out=96000` still goes out at every stream
  rate. It is the value verified against live receivers
  ([KiwiSDR input pins](2026-07-25-m2-kiwisdr-input-pins.md)), nothing in
  manta reads it back, and changing bytes sent to real receivers cannot be
  tested without one.
- The reported `sample_rate` plausibility range stays 1,000 to 96,000 Hz
  at every stream rate. It bounds the receiver's clock, not manta's stream,
  so a receiver whose clock rounds to 12,001 Hz still connects at 12,000.
- `KiwiIqSource::connect` takes the stream rate as an argument and refuses
  one outside 12000, 24000, 48000 and 96000 before any socket I/O. The
  SND parser, `RESAMPLER_CHUNK` and the reconnect rules are unchanged.

## Parity

The ticket's second scenario asks that a KiwiSDR stream spot the same
callsigns after the change. Different channel counts and resampler ratios
make the output not byte-identical by nature, so the gate is the callsign
set. `crates/manta-cli/tests/kiwi_stream_rate.rs` serves one SND stream
from a loopback fake receiver (`sample_rate=11998.937786`, unpaced), reads
it through `KiwiIqSource` at 96000, 24000 and 12000, and decodes each
offline with `manta_engine::decode_samples`, which does not depend on read
sizes, so the comparison is deterministic:

- `thirteen_stations_spot_the_same_calls_at_every_kiwi_rate` (CI): 13
  stations across ±4.4 kHz, 5 to 22 dB SNR (2500 Hz), 16 to 30 WPM, 10 dB
  QSB at 0.2 Hz on four, 60 s plus a 3 s noise tail. The 96000 set must
  hold at least 10 calls, every set must be a subset of the injected calls,
  and the 24000 and 12000 sets must equal it.
- `a_dense_band_spots_the_same_calls_at_every_kiwi_rate` (CI): 24 stations
  about 400 Hz apart, 4 to 22 dB, 16 to 28 WPM, QSB on every third, 90 s,
  seed 1; baseline at least 20 calls, sets equal. Seeds 2 and 3 are
  `#[ignore]` twins.
- `a_96k_kiwi_capture_replays_to_the_same_calls_at_12000` (CI): the
  13-station stream read at 96000 (what a `--record-iq` file of a KiwiSDR
  input held before this change), decimated by 8, served again reporting
  `sample_rate=12000.000`, and read at 12000; the sets must be equal.
- `a_recorded_kiwi_band_spots_the_same_calls_at_every_kiwi_rate`
  (`#[ignore]`, owner gate): the same decimate-and-replay comparison on a
  real 96 kS/s recording named by `MANTA_KIWI_RECORDING`.

Plan-phase prototype results (the same harness on a prototype of this
design): 13 stations, 60 s: the same 12 calls at every rate (DL1ABC, 8 dB
with QSB, missed at all three); 120 s: the same 13. Dense seeds 1, 2 and 3:
24/24, 23/24 and 24/24, the same at every rate. Three repeat runs gave
identical output.

Implement run (this branch, two runs, identical output): 13 stations,
60 s: the same 12 calls at 96000, 24000 and 12000 (DL1ABC missed at all
three again), every stream 62.00 s long. Dense seed 1: 24/24 at every rate;
seed 2: 23 at every rate; seed 3: 24 at every rate. The 96 kS/s capture and
its 12 kS/s replay: the same 12 calls.

**Gate rule for a real recording.** Equal callsign sets pass. A difference
does not pass on its own: the owner lists each differing call here, with
its SNR and whether RBN heard it, and decides. The CI scenes require strict
equality.

## CPU

Measured by the implement run on 2026-12-24, on this branch and on its
base `7791cbf`, both built with `cargo build --release -p manta-cli --bin
manta` and the same profile override (`CARGO_PROFILE_RELEASE_LTO=off`,
`CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16`, to fit the run's time; the
shipped profile is fat LTO, which shifts both builds alike).

Setup: x86, 32 threads, a shared host at load average 25 to 42; `manta run
--kiwi-host --kiwi-freq-hz 7030000 --json` against a loopback fake KiwiSDR
(`sample_rate=11998.937786`, real-time pacing), 118 s per run, all ten runs
started at the same moment. Absolute x86 seconds say nothing about a Pi 4;
ratios between runs made at the same moment are usable.

13-station scene (the parity test's 60 s scene plus its 3 s tail, looped),
user + sys CPU-seconds:

| Build and rate | CPU | Against base default |
| -- | -- | -- |
| base default (96 kS/s) | 8.19 s | — |
| branch `--capture-rate-hz 96000` | 8.48 s | +4% |
| branch `--capture-rate-hz 24000` | 3.75 s | -54% |
| branch default (12 kS/s) | 3.08 s | -62% |
| base `--capture-rate-hz 12000` (old decimator route) | 4.70 s | -43% |

All five runs spotted the same 13 calls (DL1ABC, EA3ABC, F5XYZ, G4ABC,
JA1XYZ, K1TTT, LZ1ABC, OH2BH, PY2AA, UA3XYZ, VK2GR, W1AW, ZS6XYZ). The
branch default used 36% of the branch's own 96000 run.

Noise only:

| Build and rate | CPU | Against base default |
| -- | -- | -- |
| base default (96 kS/s) | 6.44 s | — |
| branch `--capture-rate-hz 96000` | 6.45 s | 0% |
| branch `--capture-rate-hz 24000` | 2.20 s | -66% |
| branch default (12 kS/s) | 1.33 s | -79% |
| base `--capture-rate-hz 12000` (old decimator route) | 3.09 s | -52% |

No run spotted anything. The branch default used 21% of the branch's own
96000 run.

`cmp` of the base build's default JSON against the branch's
`--capture-rate-hz 96000` JSON: byte-identical for both scenes (5,721
lines of events and spots with stations, 32 lines on noise).

The plan-phase prototype of the same design measured the same shape
(13 stations: -54% at 24000 and -63% at 12000; noise: -67% and -79%).

**Raspberry Pi 4 projection.** The research phase fitted `CPU = F + V *
N / 1024` to its x86 runs (within 5% across three scenes at both rates)
and applied it to the ticket's Pi 4 profile: about 24.4 CPU-seconds in
300 s at 12,000 S/s (meets the 30 s limit) and 30.8 s at 24,000 S/s
(misses narrowly, inside the projection error). This is a projection, not
a measurement.

**Raspberry Pi 4 measured:** not measured. Owner step 1 fills this in.

**`ab_gate.sh` on the frozen 96 kS/s bench corpus:** not run. Owner step 2
fills this in. Those inputs do not go through the KiwiSDR source, and this
change touches no engine or DSP source file.

## What was not tested

- A real KiwiSDR: its anti-alias roll-off near ±5 kHz, its real clock
  drift, real QRM and real fading. Every stream here came from a loopback
  fake receiver carrying synthetic signals (Watterson fading was not used;
  QSB was a 0.2 Hz sine).
- A Raspberry Pi 4 or any ARM host.
- macOS's FFT code path for the parity scenes, until CI runs them there. A
  call-set difference on macOS is a real parity finding at a marginal
  signal, to investigate rather than retry.

## Owner steps

1. **Raspberry Pi 4 (the ticket's host).** `manta run --config
   kiwi_live.toml` with `[input] type = "kiwi"`, `freq_hz = 7030000.0` for
   300 s; CPU from `/proc/<pid>/stat` or `time`. Pass: at most 30
   CPU-seconds. Optionally repeat the ticket's `perf record -F 199 -e
   cycles -g` on a frame-pointer build. Record the result above.
2. **Frozen bench corpus.** `/Volumes/data/manta-rec/bench/tools/ab_gate.sh
   <origin/main build> <branch build>` must print `GATE PASS`. Record the
   result above.
3. **Real-RF recording gate.** On the new build, record 30 minutes of a
   KiwiSDR band you may use, with `capture_rate_hz = 96000` and
   `record_iq = "kiwi-7030.cf32"`. Then run
   `MANTA_KIWI_RECORDING=kiwi-7030.cf32 cargo test --release -p manta-cli
   --locked --test kiwi_stream_rate a_recorded_kiwi_band -- --ignored
   --nocapture` and apply the gate rule under "Parity".
4. **Optionally re-run the CPU table** on the merged build, with the
   shipped release profile, using the paired-run method above.
