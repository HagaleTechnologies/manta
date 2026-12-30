# MAN-817: protocol-1 live cost

## Context

MAN-760's M4 Pro run with eight 96 kS/s protocol-1 receivers cost 80.32 CPU-s per 100 s live with recording, 49.46 CPU-s live without recording, and 15.99 CPU-s replaying the same bands. The antennas were disconnected. The residual was 0.31 cores for recording and 0.33 cores for reception and the live loop. The owner decision on 2026-12-25 recorded B2 as a miss.

## Decision

- **D1.** `RecordingSource` gathers reads into 4096-frame messages. A gap, stall, EOF, or drop flushes a held short block. A chunk drops its source before closing its handle. The writer and recording format stay as they are.
- **D2.** One `manta-hpsdr-rx` worker per protocol-1 radio generation reads the socket and demultiplexes packets into every receiver queue. The socket read stays outside the shared state lock. A reused demux buffer avoids per-packet allocation.
- **D3.** A reader waits for at most a 2048-sample block, or stops at a loss mark. Its fill deadline is the lesser of 250 ms and twice the target's sample duration plus 5 ms, measured from the later of the read start and the first queued sample. Queued samples precede a worker error.
- **D4.** Hard-stall and usable-sample budgets accrue only while a reader waits on an empty queue. Keepalives continue without readers; start re-sends still depend on the usable-sample budget.
- **D5.** Retirement wakes readers, joins the worker, then sends stop datagrams. Dropping every handle also lets the worker exit after its bounded socket timeout.
- **D6.** MAN-685 retains the falling-behind advisory, status and metric, kernel receive timestamps, and its busy-hour hardware gate. Those must be rebased onto this receive worker.
- **D7.** Deterministic tests pin batching, continuity, loss and lifecycle. On 2026-12-30, MAN-828 option B allowed PR #807 to proceed without conclusive M4 Pro measurements. Both CPU limits remain unproven.

## Evidence

The MAN-817 research reproduced 48,000, 7,620 and 469 recording messages for 960,000 frames read 20, 126 and 2048 at a time on main. Its worker prototype made 2048-sample reads and reduced the measured eight-receiver receive CPU from 0.10–0.13 cores to about 0.03 cores on an x86_64 Linux host. The host is not the M4 Pro and these figures do not establish the owner limits.

The ignored release profiling harness `eight_receiver_live_read_cost` streamed 4,800 packets/s for 30 s per run on the implement host (x86_64 Linux). The unchanged pinned base was built in a detached scratch worktree with the same harness. These runs were interleaved base/after for three rounds. Each cell is process CPU-s from `getrusage(RUSAGE_SELF)`; recording is the same live run with `record_iq` on every receiver. Each run sent 144,000 packets, delivered every sample to every receiver, and kept all four loss counters at zero.

| Round | Base, plain | Base, recording | After, plain | After, recording |
| --- | ---: | ---: | ---: | ---: |
| 1 | 4.597 | 6.742 | 1.803 | 2.275 |
| 2 | 4.468 | 6.896 | 1.973 | 2.527 |
| 3 | 4.843 | 7.671 | 1.859 | 2.386 |

The base's mean receiver read was about 83–89 samples; after it was 2047 samples, about 47 reads/s per band. A one-second Linux `/proc/self/task/*/stat` sample in round 1 put the base reader threads at 0.12 CPU-s/s and the after receive worker at 0.03 CPU-s/s, with after readers below the 10 ms tick. Process CPU for recording over plain fell from 2.145–2.828 CPU-s per 30 s on the base to 0.472–0.554 CPU-s after. These local figures support the mechanism; they do not replace the M4 Pro owner gates.

The deterministic tests include `packet_sized_reads_reach_the_writer_in_full_blocks`, `the_record_is_byte_identical_at_any_read_size`, `held_samples_reach_the_file_when_the_source_ends_mid_block`, `eight_block_readers_get_whole_blocks_with_no_loss_at_4800_packets_a_second`, `a_slow_reader_does_not_hold_back_its_siblings` and `a_read_waits_for_a_block_then_returns_what_is_queued`.

## Owner gates

Use the MAN-760 procedure on the M4 Pro with eight 96 kS/s protocol-1 receivers, a disconnected antenna and one `[[input]]` per band. For every 120 s run, measure CPU over seconds 10–110 with `ps -o utime,stime`. Record user and system time separately and check every `manta_input_*` loss counter over the same window.

- **G1, recording:** run `manta run --config live.toml` with `record_iq` on all eight bands, then with the same config without `record_iq`. Recording may add at most 10 CPU-s over the 100 s window.
- **G2, reception:** compare the live run without `record_iq` with `manta run --config replay.toml` over G1's recordings. Each replay input uses `type = "file"`, `iq = true`, `realtime = true`. Live may add at most 15 CPU-s, and no input loss counter may increase.

The three 2026-12-28 rounds on the M4 Pro under test were inconclusive at host loads of 6.5 to 13. The G1 deltas were +8.62, −1.89 and −1.80 CPU-s. The G2 deltas were +0.66, +8.03 and +6.72 CPU-s. The live run without recording lost 496 packets in round 1 and zero in rounds 2 and 3. Two attempts to repeat the measurements did not run because the load stayed above 5.

## Follow-ups

MAN-685's advisory and timestamps need to be rebased onto this worker. The owner files any G1 or G2 miss with its measured residual.
