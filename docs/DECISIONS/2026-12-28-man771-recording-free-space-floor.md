# MAN-771: scheduled recording pauses below a free-space floor

## Context

Scheduled IQ recording could fill its volume and leave other writers unable to
operate. A full disk also made each chunk fail at its next boundary.

## Decisions

- P1: `[recording] min_free_gb` is a decimal GB floor, default 25; 0 disables.
- P2: Probe process-available bytes with libc on Unix and GetDiskFreeSpaceExW on Windows.
- P3: Inject the probe in unit tests.
- P4: Check at every boundary and every 30 s while chunks are open.
- P5: Close open chunks on low space and record `paused` in selection history.
- P6: Resume at the first boundary with enough space.
- P7: Log one warning per pause and one line on resume.
- P8: A failed probe keeps the current recording state.
- P9: An unpaused selection file keeps its old shape.
- P10: The floor reloads live on SIGHUP.
- P11: `manta config check` shows the floor and how to disable it.
- P12: Existing recording fixtures set the floor to 0.

## Verification and limits

Unit and daemon tests cover stop, replay, selection history, resume and spot
continuity. No real ENOSPC reproduction is possible in the container. The Windows
probe is compiled and tested by CI. A check can arrive 30 s after a drop, permitting about 0.37
GB for 16 inputs at 96 kS/s, plus up to about 17 MiB per input of
queued data on close. Retention is unchanged.
