# MAN-591: a stop signal within half a second of the first is the same stop request

> **Amended by MAN-625** ([2027-01-02-man625-crash-interrupted-iq-recordings.md](2027-01-02-man625-crash-interrupted-iq-recordings.md)): a `.partial` sidecar with a header and no end record now replays as its complete prefix.

## Context

MAN-232 D4 made every second stop signal call `_exit` immediately. GNU
`timeout -s INT` or `-s TERM` sends a signal to the child and then to its
process group (`kill(child, SIG)` followed by `kill(0, SIG)`). When both
reach manta during a busy decode, the second skips IQ recording finalization:
the payload exists, but the metadata writer leaves an empty `.partial` file.
In the reproducer, 80 of 80 runs on main exited 130 or 143. A single signal
finished cleanly in 40 of 40 runs, typically in 11–23 ms for a file source.

## Decision

Amend MAN-232 D4: Unix stop handlers treat any stop signal within 500 ms of
the first as the same request, including mixed signal types. A stop signal
at least 500 ms later still calls `_exit(128 + signal)` from the handler,
even if the decode thread is blocked on stdout. The handler uses
`clock_gettime(CLOCK_MONOTONIC)` and an atomic compare-exchange to establish
the first stop time without locks or allocation. One registration performs
the stop store and timing decision, preserving MAN-232's nested-handler rule.

The 130 / 143 / 129 exit-status row in MAN-232 now applies to a second
SIGINT / SIGTERM / SIGHUP (where SIGHUP is a stop signal) at least 500 ms
after the first. A duplicate inside that window is part of the same stop
request: it neither forces an exit nor changes the drain, which determines
the exit status as without it (0 when it completes, 141 when a closed
stdout stopped the run first).

Windows console handling remains unchanged. A forced exit or SIGKILL still
ends the process without waiting for recording finalization: a recording
whose sidecar was already published stays replayable, because publication
happens on the writer thread and can precede process exit (the recording
guide's shutdown notes describe how); one still finalizing leaves a
`.partial` that replay refuses.

## Evidence

`a_timeout_style_sigint_keeps_the_recording_replayable` and
`a_timeout_style_sigterm_keeps_the_recording_replayable` exercise the two
signals and verify metadata, payload size and replay. The two
`a_duplicate_sig*_within_half_a_second_still_drains_a_recording_*` tests
pin the busy stdout and daemon paths. The existing MAN-232 second-signal
tests and `stop_signal_forces_exit_only_half_a_second_after_the_first` pin
the later forced exit and exact boundary.
