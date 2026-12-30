# MAN-791: a spot time no clock can hold no longer locks up the spot history, and a recording dated after 2100 is refused as a replay epoch

Date: 2026-12-28. Ticket: MAN-791. Baseline: main `cac65d38dedf359d65d848f2f6154dce9b3509a7`. Status: accepted.

## Problem

The 2026-12-25 security scan's F1 (CWE-248 and CWE-1284 parts) and F68 found an unchecked sample-time addition under the spot-history lock and an unbounded recording-header epoch. An out-of-range time could panic during `sh/dx 20m`, poison history, and make later publications panic until restart. The planning probe reproduced this cascade.

## Decision

1. D1. `unix_ts_for` saturates at `i64::MAX` when elapsed time or wall-time addition cannot be represented. A time before 1970 reads as zero.
2. D2. Telnet minutes windows use a sample range computed by binary search over the monotone conversion before taking the history lock. This preserves whole-second and subsecond boundaries.
3. D3. Every bus mutex recovers a poisoned guard. A grade renderer runs before its sequence is committed, so a panic consumes no sequence number.
4. D4. Native recording headers can supply a replay epoch only from 1970-01-01T00:00:00Z through 2100-01-01T00:00:00Z, inclusive on whole seconds. Every `manta run` without an explicit epoch checks the upper bound, including plain replay. The check reads the declared seconds before platform clock validation, so the error can name the UTC and Unix start time. An explicit epoch overrides the calendar bound for otherwise valid recordings.
5. D5. FT8/FT4 slot conversion uses checked wall-time addition and saturates its sample count on overflow.
6. D6. Comments describing the old panic are updated to describe saturation and the calendar bound.
7. D7. The sample-range helper stays within `manta-server`; the replay bound is shared within `manta-cli` only.

## Residual

Bounding how much lost time a receiver may claim remains the separate MAN-529 follow-up. The Windows wall-clock ceiling near year 30828 is based on the pinned Rust standard library source, not a Windows test. Plain-file modification times after 2100 remain accepted.

## Tests

`a_minutes_window_survives_a_spot_heard_past_the_clock_ceiling`, `an_unrepresentable_heard_time_does_not_stop_history_or_later_spots`, `unix_ts_for_saturates_a_time_no_clock_can_hold`, `sample_ts_range_for_selects_exactly_what_unix_ts_for_puts_in_the_window`, `a_poisoned_bus_lock_does_not_stop_later_publishes`, `an_ftx_slot_past_the_clock_ceiling_does_not_panic`, `a_native_recording_that_starts_after_2100_is_refused_naming_its_start`, and `a_recording_whose_header_starts_in_9999_is_refused_before_it_replays` cover the new behavior. Existing minutes-window and replay tests guard prior behavior.
