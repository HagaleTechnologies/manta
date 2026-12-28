# MAN-794: a long stream gap costs constant work

Date: 2026-12-28. Ticket: MAN-794. Baseline: main `84b1d18797944edf9c2741c1230158211e64f390`. Status: accepted.

## Problem

The 2026-12-25 security scan at `86a263b7` found F4 and F51 (medium), F22 and F94 (low). An FT8/FT4 gap emitted and queued one record per slot, and live-state ticks stepped one second at a time. A source-reported gap could consume memory or stall decoding.

## Baseline

| Probe | Result before the change |
| --- | --- |
| 10 million FT8 slots at 48 kS/s | 10 million callbacks, 79.4 ms in the slicer |
| 1 million slots through the tap | 1,000,001 results, process high-water mark 8,036 to 132,864 kB |
| 10 million slots through the tap | 10,000,001 results, 1.23 s, high-water mark 7,244 to 1,256,960 kB |
| `gap(1)` then `gap(u64::MAX)` at 96 kS/s | overflow panic |
| 1 s audio then `gap(u64::MAX)` at 24 kS/s | overflow panic |
| Tick jump of 2^36, 2^40, 2^44 samples at 96 kS/s | 0.52, 3.18, 51.9 ms; 2^53 projected near 27 s |
| Live tap jump of 2^36, 2^40, 2^44 samples | 0.20, 4.73, 58.3 ms; one Bands record each |
| Standalone release-style tick loop at 2^40, 2^44, 2^48 samples | 5.05 ms, 85 ms, 1.08 s; no return within 20 s near `u64::MAX` |
| Tick near `u64::MAX` | overflow panic in test profile; release loop did not return in 20 s |
| Spliced loss of 20 FT8 slots | 20 decoder calls, 2.6 s |

## Decision

1. D1: A `Slot` and `SlotResult` carry `count`, the number of consecutive incomplete slots represented by one gap record. Other records carry one.
2. D2: The slicer sums carry in `u128`, converts with `try_from`, and uses checked clock arithmetic. Division calculates the count of spanned slots.
3. D3: If a gap exceeds the slicer's clock, it reports the current incomplete slot once and exhausts only that digital window. Input and CW decoding continue. The tap then calls `FtxSink::window_ended` once for that window. The CLI's publisher retires the window's replay watermark there, so other inputs' results no longer wait for the exhausted input to reach EOF.
4. D4: Replay ordering advances a counted run's watermark to the last covered slot start. The sum is exact in `i128` and saturates at `i64::MAX`, so a start before the epoch cannot hide the saturation.
5. D5: The incomplete-cycle metric adds the run count with saturation. Its labels and meaning stay the same.
6. D6: Both live-state consumers use one `TickClock` that finds the next stream-second tick by division and checked arithmetic. An unrepresentable next tick ends tick production.

## Residual

The spliced-loss path still feeds zero IQ through each slot and may take time proportional to the loss; it needs a separate decoding rule (MAN-305 follow-up). The engine's stream-clock additions in `listen.rs` remain unchecked; recordings cap their span at 2^53 samples, and a live source would require roughly 10^11 packets to reach the limit.

## Tests

`a_ten_million_slot_gap_is_one_record_without_per_slot_allocation`, `a_gap_near_u64_max_is_bounded_in_time_and_allocation`, `the_tap_reports_a_ten_million_slot_gap_as_one_result`, `a_ten_million_slot_gap_keeps_later_slots_on_their_boundaries`, `a_gap_spanning_whole_slots_reports_them_as_one_run`, `a_gap_past_the_clock_limit_ends_the_window_without_overflow`, `the_gap_carry_survives_a_u64_max_gap`, `repeated_maximum_gaps_exhaust_the_clock_without_overflow`, `a_gap_past_the_clock_limit_ends_the_window_but_not_the_input`, `the_tap_crosses_gaps_near_u64_max_in_bounded_time_and_allocation`, `a_runs_last_slot_start_saturates`, `an_incomplete_run_counts_every_slot_it_covers`, `an_incomplete_run_moves_the_replay_watermark_to_its_last_slot`, `a_retired_replay_window_stops_holding_back_its_peers`, `ftx_cycle_counts_add_a_run_and_saturate`, `tick_clock_finds_the_next_tick_by_division`, `tick_clock_stops_when_no_later_tick_fits`, `band_tick_crosses_a_2_pow_53_jump_in_one_step`, `band_tick_at_the_top_of_the_clock_stops_without_overflow`.
