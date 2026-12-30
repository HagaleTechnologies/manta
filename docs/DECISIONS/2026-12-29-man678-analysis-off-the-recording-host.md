# MAN-678: Analysis runs off the recording host

The hourly grader, nightly gate and A/B gate have shared the recording host with live recording. At load about 22, the live input thread lost about 27 seconds of I/Q per hour before MAN-736 raised its priority (`crates/manta-engine/src/thread_priority.rs`). Priority does not remove analysis work from the machine.

## Decision

The station operator chooses a separate macOS or Linux release-target host without CI job slots. The existing drivers and bench tree live outside this repository. The operator moves them after choosing the host. Each driver starts with `scripts/analysis-host.py check` and reads recordings through a read-only recording-store mount or copy. `check` refuses the recording host, any live manta, a mismatched build and unreadable recordings. No decoder or recorder default changes.

`audit` on the recording host reports zero analysis processes in every sample over the hourly and nightly window and over an A/B gate. This is the ticket's analysis-load measure. The existing `ensemble.py run-check --baseline` measures dropped input samples beside it. A clean audit with dropped samples points to another cause.

The classifier covers `manta decode`, bench, grade, gen, oracle and beacons, file replay through run, the in-repo scorers and the external A/B and pass drivers. `--also` names the private hourly caller. It excludes `ensemble.py run-check` and `field-node.py` monitoring, plus CI `cargo` work. A live `manta run`, `listen` or `soak` without `--source` blocks the check. Config-file replay appears live because the command line does not reveal its source.

The preflight checks the 12-digit build ID from `manta --version`, opens the newest complete payload or WAV, and reads 64 KiB. A `.meta.jsonl.partial` marks a chunk still recording. The audit samples every 5 seconds by default and writes one fsynced JSON line per sample. Sampling can miss a short standalone command, so the operator names long-running private drivers with `--also`. The audit cannot see work inside another process's threads.

Before moving an existing baseline, run identical builds and fixed plus held-out slices on both hosts. Use `progress-trend.py compare`. Require `Matched change` and `False change` of `+0` and no differing matched calls. If parity differs, start a new TSV and two-build baseline. An A/B gate runs both builds on one host and needs no cross-host parity check.

## What I ran

The local Python suite exercises the classifier, failed `ps`, fake-clock audit windows, real `ps` against a sleeping scorer, preflight failures and CI wiring. `scripts/analysis-host.py audit` returns a failing summary when it sees a scorer. The [analysis-host runbook](../RUNBOOKS/analysis-host.md) gives the operator commands and evidence to collect. Mac CI runs the real `ps` tests on macOS; this container cannot exercise that host.

## Cutover record

The operator appends a dated `## Cutover (<date>)` section with the chosen host, build, mount, preflight PASS and recording-host FAIL lines, the 24-hour and A/B audit summaries and ledger hashes, the `ensemble.py run-check --baseline` dropped-sample lines, and parity result. The host is not selected in this code change.
