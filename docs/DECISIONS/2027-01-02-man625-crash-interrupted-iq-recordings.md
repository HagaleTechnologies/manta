# MAN-625: crash-interrupted IQ recordings replay as their complete prefix

Date: 2027-01-02. Amends MAN-309 D3
([2026-10-19-man309-iq-recording-and-replay.md](2026-10-19-man309-iq-recording-and-replay.md)),
MAN-591 ([2026-11-27-man591-duplicate-stop-signal.md](2026-11-27-man591-duplicate-stop-signal.md))
and MAN-617 ([2026-12-17-man617-required-iq-recording.md](2026-12-17-man617-required-iq-recording.md)).

**Status:** accepted.

## Problem

On 2026-12-17 manta aborted at 03:20Z when the SDRplay service stopped
responding. The 20-minute RSP1B `--record-iq` capture was left with an
empty `.meta.jsonl.partial`: the metadata header sat in a write buffer
until shutdown. No tool read the recording until its rate, centre and
start were rebuilt by hand.

## Decisions

- **D1: flush the header and each gap.** The writer flushes the header
  line to the partial sidecar before it writes any payload, and each gap
  record before the samples after it. A flush failure is a sidecar fault
  and follows the existing optional (warn, keep decoding) and required
  (stop the run) policies. Payload buffering, end-after-payload ordering,
  publication and no-overwrite rules are unchanged. This is process-death
  durability only; no `fsync` is added.
- **D2: read a header with no end record.** `RecordingMetadata::open`
  selects the final sidecar, falling back to the partial one only on
  `NotFound`. A partial with a complete header and no end record is an
  unfinished recording: `sample_count` is the whole frames the payload
  held at open, `reason` is `None`, and only gaps at or before that count
  are replayed. The reader skips an unterminated last line within the
  line length limit and validates every complete line. A partial with a
  complete end record gets the same checks as a finished one.
- **D3: one warning, same identity.** `decode` and `run` print
  `warning: IQ recording PATH has no end record. Reading N complete
  samples. The recorder may still be running.` once per input. The spot
  nonce hashes the replayed prefix, canonical header, retained gaps and
  `end N`, so it equals a finalized copy's. Beacon and dataset timelines
  use the same view. Dataset and funnel provenance digest the sidecar
  bytes from the corresponding open, including any torn tail.
- **D4: legacy recordings.** An empty or header-less partial fails with a
  pointer to headerless recovery in `docs/GUIDES/iq-recording.md`.

## Evidence

- `recording_header_is_flushed_before_payload`,
  `recording_gap_is_flushed_before_following_payload` and
  `header_flush_failure_uses_recording_failure_policy` in
  `crates/manta-input/src/recording.rs`.
- `unfinished_recording_reads_only_the_complete_frames_visible_at_open`,
  `unfinished_recording_replays_only_gaps_in_the_snapshot`,
  `final_sidecar_wins_and_any_complete_end_is_checked` and
  `unfinished_metadata_still_requires_valid_complete_records` in
  `crates/manta-input/tests/recording_format.rs`.
- `a_killed_recording_decodes_like_its_finalized_prefix` and
  `an_empty_partial_points_to_headerless_recovery` in
  `crates/manta-cli/tests/iq_recording.rs`: a real `manta run
  --record-iq` child killed with SIGKILL decodes to the same JSON as its
  finalized prefix.
- `an_unfinished_recording_hashes_only_its_replayable_prefix` in
  `crates/manta-cli/src/session_epoch/tests.rs` and
  `funnel_hashes_the_selected_recording_sidecar` in
  `crates/manta-cli/src/funnel_cmd.rs`.
