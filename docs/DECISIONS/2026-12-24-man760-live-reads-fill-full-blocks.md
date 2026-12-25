# MAN-760: live reads fill full blocks, and an empty batch does not wake the decoder pool

## Status

Implemented. The engine-harness cost table below was measured in a cloud container. The owner gates were run on 2026-12-24 (results under Owner gates): B1 passes (the Pi 4 live run is 1.07 times its replay, against 1.62 for `origin/main` the same evening), B2 misses (the M4 Pro live run is 5.0 times its replay, against 4.3 for `origin/main`, although its absolute live cost falls from 2.16 to 0.80 cores), and B3 passes (the decode A/B gate on the frozen corpus scores identically to `origin/main`, and every corpus recording decodes the same at 20 and 2,048 samples per read). The antennas were disconnected for every live run, so the radio delivered receiver noise only.

## Context

A file input gives the engine 2,048 samples per read. An HPSDR protocol 1 input returns what one radio packet carried: 72 samples per receiver with two receivers, 38 with four, 20 with eight. Both live loops (`listen_with_observers` and `run_input_front` in `crates/manta-engine/src/listen.rs`) treated every read as its own batch: channelize, run the track manager, enter the rayon decoder pool, send the batch on. The same work then ran 28 to 100 times as often as for the same samples from a file, and `TrackManager::drain_pool` entered the pool every time, even with nothing queued (`par_bridge` over an empty iterator still injects a job, wakes the workers and blocks the caller). Measured on 2026-12-23 against a Red Pitaya 122-16 with no antenna: two live bands cost a Raspberry Pi 4 1.65 times the replay of their recording, and eight cost an Apple M4 Pro 3.9 times. The live decode also depended on the packet size: on a two-signal scene, reads of 20, 38 or 72 samples put 11 of 239 events in a different position from 2,048-sample reads.

## Decision

1. **D1. One engine-side fill, `BlockFill` (`crates/manta-engine/src/block_fill.rs`), used by both live loops.** It is not a source wrapper: the continuity hooks are single-slot and describe the most recent read, so a wrapper that makes several inner reads would lose all but the last report. Every source that returns what is queued (HPSDR, ka9q-radio, SDRconnect, TCI, SoapySDR, audio) gets the fix with no change of its own.
2. **D2. A block never spans a continuity report.** The rules:
   - no read is offered more room than the block has left, so blocks fall on the same sample boundaries whatever the read size;
   - a read that reports missing samples, an unknown gap or a discontinuity, or the first read after a stall, ends the held block before itself; its samples open the next block at offset 0, where the loops' continuity handling has always run;
   - the first read after a stall carries at least a zero-length discontinuity (MAN-201);
   - a stall, the end of the stream, a read error and a stop request each hand over the held samples as a block first, then report themselves;
   - nothing is read after a stop is seen.

   A recording reader ends a read at each gap record (MAN-529), so a file replay keeps exactly its earlier batches. The cost is one short block per reported loss on a live stream.

   A reconnecting source reports its outage to the health sink, which zeroes `manta_active_tracks`, inside the read that stalls. The held samples are processed after that read, so the loops do not republish the active-track count for a block handed over ahead of a stall (`BlockFill::stall_follows`): it would show ghost tracks for the outage (MAN-251). The stall teardown that follows closes every track.
3. **D3. No wall-clock flush.** `IqSource::read` blocks and cannot be interrupted without a reader thread, and a timer would make batch boundaries depend on host timing again. Holding a partial block adds at most one block of radio time before processing: 21.3 ms at 96 kS/s, 42.7 ms at 48 kS/s, 170.7 ms at 12 kS/s. A file replayed with `realtime = true` already waits that long. A source that goes quiet ends the block through its own stall report, end of stream or error. A tighter bound needs MAN-685's receive worker.
4. **D4. The block stays 2,048 samples (`CHUNK_SAMPLES`).** It is the file shape the ticket compares against; changing it would move file decoding.
5. **D5. `drain_pool` returns early when no track holds a decoder with queued input or lead-in.** The condition is exactly the parallel pass's own filter, so the events cannot change. The return sits after the refinement feed, so retention is untouched. Inline single items, pool sizing and `close_all`'s pass stay with MAN-754.

`crates/manta-input/src/hpsdr.rs` is not touched: draft PR #722 (MAN-685) rewrites that receive path.

## Evidence

Read-size dependence, full `Vec<DecoderEvent>` equality against 2,048 samples per read, `two_signal_30s`:

| Path | Before (origin/main `b8429f5`, this change's tests run against it) | After |
| -- | -- | -- |
| `listen_inputs`, reads of 20, 38, 72 | 11 of 239 events in a different position, first at index 22 | equal, and the same batch count |
| `listen`, reads of 20, 38, 72 | 11 of 239 differ | equal, and the same batch count |
| Both loops, the irregular schedule `[97, 1500, 4000, 333, 2048, 1, 1999, 777]` | not reached (the test stops at the 20-sample failure) | equal |
| Both loops, 150 ms lost at 12 s as an unknown gap, a 1,200-sample discontinuity or a spliced loss, reads of 20 and 72 | at 20: 6 differ (unknown gap), 9 (discontinuity), 6 (spliced loss), in both loops | equal |
| `decode_source`, reads of 20 (`v1_30s` and `two_signal_30s`) | equal | equal (events and spots) |

Tests: `crates/manta-engine/tests/read_size_invariance.rs`, the `block_fill` unit tests, `track_lifecycle_observer_counts_one_chunk_per_block_whatever_the_read_size` in `listen.rs`, and the two `drain_pool_*` tests added in `track.rs`. At 2,048 samples per read the batch boundaries are the ones the loops used before, so file decoding does not move: every existing test passes, and all but one pass unedited.

The one edited test is `rtty_observer_publishes_marks_and_clears_on_segment_restart` in `listen.rs`; its assertion is unchanged. Its source (`GapSource`) reports a discontinuity after a 25 s segment whose end does not fall on a block boundary. Under D2 the read that reports the discontinuity ends the held block (the segment's tail) before itself, so the source's `gap_taken` flag is already set when that short block is processed. The test read "the flag is set" as "this batch is after the gap", which held only while every read was its own batch. The edit adds `sample_ts >= 2_400_000` (the segment's end) to that condition, so the first batch it counts as after the gap is the first one stamped there. The plan said this test would stay unedited; this is the deviation.

### Cost by read size

CPU-seconds (user plus system, `getrusage`) for `listen_inputs` with one input over a 30 s scene at 96 kS/s, unpaced, from `crates/manta-engine/tests/read_size_cost.rs` (`#[ignore]`). Release build with `CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16`, x86_64 Linux cloud container with a 6-CPU quota on a shared host. Each cell is the median of three runs; the ratio is to the 2,048 cell of the same build, scene and pool.

Measured 2026-12-24, both builds' test binaries run back to back under the same load (the branch, then `origin/main` `b8429f5` with only this test file added), pool sizes 1, 2 and 4. The engine's integration tests were running on the same host at the time.

| Pool | Build | `two_signal_30s` 2048 / 72 / 20 (CPU-s) | Ratio 72 / 20 | `noise_30s` 2048 / 72 / 20 (CPU-s) | Ratio 72 / 20 |
| -- | -- | -- | -- | -- | -- |
| 1 | origin/main | 1.60 / 3.03 / 5.85 | 1.90 / 3.67 | 1.92 / 3.21 / 5.84 | 1.67 / 3.04 |
| 1 | this change | 1.74 / 1.71 / 1.79 | 0.98 / 1.03 | 1.35 / 1.51 / 1.16 | 1.12 / 0.86 |
| 2 | origin/main | 2.29 / 3.43 / 6.17 | 1.50 / 2.70 | 2.26 / 3.18 / 5.79 | 1.41 / 2.56 |
| 2 | this change | 2.16 / 2.33 / 2.13 | 1.08 / 0.99 | 1.61 / 1.68 / 1.88 | 1.05 / 1.17 |
| 2 | this change, rerun alone | 1.99 / 1.99 / 2.00 | 1.00 / 1.00 | 1.66 / 1.76 / 1.79 | 1.06 / 1.08 |
| 4 | origin/main | 2.33 / 3.42 / 6.97 | 1.47 / 2.99 | 2.03 / 4.19 / 7.65 | 2.06 / 3.77 |
| 4 | this change | 2.15 / 2.11 / 2.14 | 0.98 / 1.00 | 1.90 / 1.91 / 1.89 | 1.00 / 0.99 |

On `origin/main` every packet-sized cell costs 1.4 to 3.8 times its 2,048 cell, and the 20-sample cells at pools 2 and 4 are 2.56 to 3.77 times. With this change every packet-sized cell is within 0.86 to 1.12 of its 2,048 cell, except one: noise at pool 2 and 20 samples per read, 1.17 in the shared run. A rerun of the pool-2 branch binary alone, a minute later, gave 1.08 for that cell. Host noise on this container is about ±0.3 CPU-s per cell, which is the size of that difference.

## Latency metric

`manta_decode_latency_seconds` is observed once per processed block. For a live input that is now one observation per 2,048 samples instead of one per packet. Captured in the plan phase with a prototype of the fill, with `listen_inputs`, one input, the two-signal 30 s scene, unpaced, 2-thread pool, release build:

| Source read size | Build | `_count` | `_sum` (s) | Mean per observation |
| -- | -- | -- | -- | -- |
| 2,048 (file shape) | origin/main | 1,313 | 1.694 | 1.29 ms |
| 2,048 (file shape) | this change | 1,313 | 2.015 | 1.54 ms |
| 72 | origin/main | 37,334 | 2.369 | 0.063 ms |
| 72 | this change | 1,313 | 1.810 | 1.38 ms |
| 20 (HPSDR protocol 1, eight receivers) | origin/main | 134,400 | 3.392 | 0.025 ms |
| 20 | this change | 1,313 | 1.946 | 1.48 ms |

The 2,048 rows differ only by host noise. For a live input the `_count` rate falls to about `sample rate / 2048` (46.9 a second at 96 kS/s), a typical observation rises from tens of microseconds to about a millisecond, and the `_sum` rate (the decode thread's busy time) falls. `docs/METRICS.md` says so.

## Owner gates

- **B1** (ticket scenario 1). Raspberry Pi 4, two 96 kHz HPSDR protocol 1 receivers from the Red Pitaya. The live run must use at most 1.15 times the CPU-seconds of the replay.
- **B2** (ticket scenario 2). Apple M4 Pro, eight receivers, same procedure. At most 1.25 times.
- **B3** (quality gate). `/Volumes/data/manta-rec/bench/tools/ab_gate.sh <origin/main build> <this build>` prints `GATE PASS`, and `MANTA_READ_SIZE_CORPUS=<frozen corpus directory> cargo test --release -p manta-engine --locked --test read_size_invariance -- --ignored corpus_recordings_decode_the_same_at_20_and_2048_samples_per_read` passes (scenario 3 on every corpus recording).

Procedure for B1 and B2:

1. `manta run --config live.toml`, with one `[[input]]` per receiver: `type = "hpsdr"`, `protocol = "1"`, `host = "<radio>"`, `freq_hz = <centre>`, `rate_hz = 96000.0`, `record_iq = "<dir>/<band>.cf32"`. Run it for 120 s and take its CPU from `/proc/<pid>/stat` (Linux) or `ps -o utime,stime` (macOS) over the window from 10 s to 110 s.
2. `manta run --config replay.toml`, with the same `[[input]]` names as `type = "file"`, `iq = true`, `path = "<dir>/<band>.cf32"` and `realtime = true`, over the same window.
3. Record user and system time separately, the ratio, and the `manta_input_*` loss counters from each run.

### Results (2026-12-24)

Builds: this branch with `origin/main` merged (`637a7ae3`) and `origin/main` (`74c06d2b`), release profile as committed (fat LTO). The Pi 4 builds were native; the M4 Pro builds were the bench host's. Configs as in the procedure, plus a loopback-only `[server]` so the `manta_input_*` counters are served; `iq_swap = true` as the station runs this radio. Bands: two (40 m and 20 m) on the Pi 4, eight (160 m to 10 m) on the M4 Pro. Each row is one 120 s run; CPU is over the 10 s to 110 s window, so 100 s of wall time.

**Caveat on every live row:** the antennas were disconnected, so the radio delivered receiver noise only. The live loop, socket and channelizer costs do not depend on the input; decoder load does, and on noise it is close to its minimum. With signals the replay's cost rises and the live run's residual over it should stay about the same, so these ratios are upper bounds for a busy band, not typical values.

| Host | Build | Run | User (s) | System (s) | Total (CPU-s) | Cores | Live / replay |
| -- | -- | -- | -- | -- | -- | -- | -- |
| Pi 4, 2 receivers | this change | live | 87.14 | 3.60 | 90.74 | 0.907 | **1.071** |
| | | replay | 83.86 | 0.84 | 84.70 | 0.847 | |
| | this change, repeat | live | 86.95 | 3.17 | 90.12 | 0.901 | **1.070** |
| | | replay | 83.42 | 0.82 | 84.24 | 0.842 | |
| | `origin/main` | live | 105.86 | 32.51 | 138.37 | 1.384 | 1.619 |
| | | replay | 83.07 | 2.40 | 85.47 | 0.855 | |
| M4 Pro, 8 receivers | this change | live | 44.75 | 35.57 | 80.32 | 0.803 | **5.02** |
| | | replay | 15.38 | 0.61 | 15.99 | 0.160 | |
| | this change, live without `record_iq` | live | 24.87 | 24.59 | 49.46 | 0.495 | 3.09 (against the replay above) |
| | `origin/main` | live | 63.19 | 152.98 | 216.17 | 2.162 | 4.32 |
| | | replay | 21.99 | 28.03 | 50.02 | 0.500 | |

Loss counters (`manta_input_dropped_packets_total`, `_gaps_detected_total`, `_lost_samples_total`, `_queue_dropped_samples_total`, `_malformed_packets_total`) were 0 on every input of every live run, except the first Pi 4 run of this change: 37 dropped packets, 9 gaps and 2,664 lost samples on each of the two receivers (both receivers share each protocol 1 packet). Its repeat lost nothing, and both runs cost the same, so the loss did not move the CPU figure.

- **B1: pass.** 1.071 and 1.070, against the 1.15 limit; `origin/main` measured 1.619 the same evening (1.65 on 2026-12-23). This change removed 47 CPU-s of the live run's 53 CPU-s excess over its replay, most of it system time (32.5 s to 3.6 s).
- **B2: miss.** 5.02 against the 1.25 limit, worse than `origin/main`'s 4.32 because the replay got cheaper faster than the live run: the empty-pool skip took the replay from 50.0 to 16.0 CPU-s (its system time from 28.0 s to 0.6 s), and the fill took the live run from 216.2 to 80.3 CPU-s. The live run's residual over its replay is 64.3 CPU-s per 100 s (0.64 cores). The run without `record_iq` splits it: recording eight bands costs 30.9 CPU-s (0.31 cores) and the rest, 33.5 CPU-s (0.33 cores, 24.6 s of it system time), is the HPSDR receive path and the live loop at about 4,800 packets a second. Neither part grows with signals, so the ratio cannot reach 1.25 on a busy band either: the replay would have to cost 2.6 cores.
- **B3: pass.** `CORPUS=v2 ab_gate.sh <origin/main 74c06d2b> <637a7ae3>` on the bench host's frozen corpus `v2` (33 slices, 99 decodes per build, each scored against RBN) printed `GATE PASS`. Totals, matched / false spots, before and after: v10dw 244 / 43 and 244 / 43, v11dw 283 / 62 and 283 / 62, default 169 / 19 and 169 / 19; every slice's v10dw score is identical. `corpus_recordings_decode_the_same_at_20_and_2048_samples_per_read` with `MANTA_READ_SIZE_CORPUS` set to the same corpus reported `same` (events and spots from `decode_source`, events from `listen_inputs`) for all 33 recordings and no `DIFFERENT`. It ran in four invocations of the release test binary over disjoint parts of the corpus, to finish sooner on a shared host: the first covered 14 recordings and was stopped once its last one reported `same`; the other three (4, 7 and 8 recordings) each ended `test result: ok`.

## Follow-ups

- B2 missed (5.02 against 1.25, loss counters flat), so the residual is filed as the follow-ups describe: about 0.33 cores of HPSDR receive-path and live-loop cost for eight receivers, mostly system time, against MAN-685's receive worker; and about 0.31 cores for `record_iq` on eight bands, which the replay does not pay. The owner files both with these numbers.
- If B1 misses 1.15 with flat loss counters, the remaining gap is the HPSDR source's own per-packet cost: the per-packet `vec![Vec::new(); receivers]` and the per-sample `VecDeque` copies (research measured the source alone at 0.035, 0.062 and 0.085 cores for 2, 4 and 8 receivers). The owner files that against MAN-685's receive worker, with the measured residual.
- MAN-754 keeps the rest of the decoder pool hand-off: running a single work item inline, the pool size, and `close_all`'s pass.
