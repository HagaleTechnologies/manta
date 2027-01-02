# Required IQ recordings: stop the run when the recording cannot continue

> **Amended by MAN-625** ([2027-01-02-man625-crash-interrupted-iq-recordings.md](2027-01-02-man625-crash-interrupted-iq-recordings.md)): a `.partial` sidecar with a header and no end record now replays as its complete prefix.

Date: 2026-12-17. Amends MAN-309 D3
([2026-10-19-man309-iq-recording-and-replay.md](2026-10-19-man309-iq-recording-and-replay.md)).

**Status:** accepted. `--record-required` / `[input] record_required` is
off by default.

## Problem

On 2026-12-16 `manta listen --record-iq` hit `Operation not permitted`
writing its payload, warned once and kept decoding for the rest of the
hour: about 20 minutes of a planned RBN-graded capture were lost, and the
metadata stayed `.partial`, so even the captured prefix did not replay.

## Decisions

- **D1 — opt in, per input.** `--record-required` (one input) and
  `record_required` in `[input]` or each `[[input]]` (default `false`).
  `MANTA_INPUT_RECORD_REQUIRED` overrides the file for a single input; the
  flag turns the policy on over a resolved `false`. A source flag that
  replaces the configured input drops both recording keys; recording flags
  given again still apply. `--record-required` on a multi-input run is
  refused. A required policy without a destination fails before any input
  or listener opens, in `run` and in `config check`.
- **D2 — stop as a signal would.** A required recording's payload write
  failure, or a full writer queue, sets the run's shared stop flag (before
  any recovery I/O or notice), so the run drains through its normal
  shutdown and deadlines and exits 1. In a multi-input daemon the flag is
  shared, so every input stops and healthy recordings close as `stopped`.
- **D3 — keep the prefix, with the v1 `stopped` reason.** After a payload
  write or final-flush failure the writer drops the buffered bytes unwritten
  (`BufWriter::into_parts`, so closing cannot retry the write), cuts the
  payload at its last complete cf32 frame, flushes the metadata once, keeps
  the header and the gaps at or before the kept count (a bounded line scan),
  appends `end` with `stopped` and publishes through the MAN-453 claim. A new
  `writefailed` reason was rejected: existing builds refuse unknown reasons,
  and the CLI error already carries the cause.
- **D4 — never claim an unclosed pair.** A metadata, recovery or publication
  failure leaves the `.partial` name and reports `Could not close
  recording: ...`; a timed-out `finish` cancels publication for good, as
  MAN-453 does for any recording.
- **D5 — recovery reopens by path.** The recovery step reopens the payload
  and partial metadata by path rather than through the writer's handles,
  so the sink seams the tests replace stay plain writers. If the
  filesystem refuses the reopen, the close-failure path reports it.

## Out of scope

Hardware failure detection, fsync durability, recovery after forced process
death, the bench watchdog and automatic restarts.

## Evidence

- `crates/manta-input/src/recording.rs`:
  `required_payload_failure_closes_at_the_last_complete_frame`,
  `a_required_recording_reports_a_close_failure`,
  `required_queue_backpressure_requests_stop_and_closes_the_prefix`,
  `a_timeout_cancels_required_prefix_publication`.
- `crates/manta-cli/tests/iq_recording.rs`:
  `a_required_recording_write_failure_stops_listen_and_keeps_a_replayable_prefix`,
  `a_required_recording_failure_stops_the_multi_input_daemon`,
  `record_required_respects_config_env_and_source_replacement`,
  `record_required_without_a_destination_is_rejected_before_io`,
  `a_required_recording_with_healthy_storage_finishes_at_eof`; the optional
  behaviour stays covered by `a_recording_write_failure_keeps_decoding_and_fails_the_run`
  and `one_failing_recording_of_a_multi_input_daemon_leaves_the_other`.
- `crates/manta-cli/src/recording/tests.rs`:
  `required_failure_reports_whether_the_prefix_was_saved`.
