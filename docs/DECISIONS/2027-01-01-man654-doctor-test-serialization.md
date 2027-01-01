# MAN-654: the doctor_checks tests run one at a time behind a file-local serial guard

Date: 2027-01-01
Ticket: MAN-654 (bug, test infrastructure)
Status: implemented and proved on Linux in a 32-core cloud container;
the Ubuntu and macOS required checks run on the pull request, not here,
and the root cause of the original CI failure stays unproven (D7).
Extends: [MAN-523](2026-11-11-man523-loopback-test-stability.md) D2
(claimed band; nothing at user level can stop a non-cooperating
holder) and [MAN-569](2026-11-20-man569-daemon-test-port-handoffs.md);
the band and cross-process claim themselves are the thoughts research
records for MAN-333 and MAN-383.

## Context

`json_adds_checks_and_keeps_every_existing_key` failed once on main CI
(run 50333376728, macOS shard 4, `dbc3ada4`; the same sha passed twice
that day) with `telnet port: FAIL — 127.0.0.1:20576 is already in use`,
exit 1 instead of 0. The ticket blames `free_port()`/`free_ports()`
(bind port 0, read the port, drop the listener) and the held-port test
binding `127.0.0.1:0`. That description is stale: since MAN-333 and
MAN-383 those helpers draw from a private claimed band, and the held
listener's OS-assigned port cannot fall in it. The real run bound ports
20512-20584 in order, so nothing held a band port when the earlier tests
drew theirs; only this test's first port was taken, and the holder was
never identified.

The leading explanation is an inherited socket. On macOS, Rust's std
creates a socket and marks it close-on-exec in a second call, and
`Command` spawns with `posix_spawn` without
`POSIX_SPAWN_CLOEXEC_DEFAULT`. A `manta` child spawned by one test
thread while another is inside `next_band_port`'s transient TCP bind
inherits that listener; the allocator's later `drop` closes only its own
descriptor, the child keeps the port bound, and the next doctor's port
probe reports `is already in use`. On Linux `socket()` passes
`SOCK_CLOEXEC` atomically, so this container cannot hit the real window;
the forced-inheritance experiment below models it.

## Decisions

1. **D1. Serialize the whole file, not just the port-drawing tests.**
   `static SERIAL: Mutex<()>` plus a `serial()` helper, and every
   top-level `#[test]` starts with `let _serial = serial();`, held to the
   end of the body. The port-free tests still spawn children (that is
   what makes them the inheriting process), so serializing only the
   port-drawing tests would leave a spawn beside every draw. One
   standard-library lock covers all spawn sites with no new dependency.
2. **D2. Poison recovery and lock order.** `serial()` recovers a
   poisoned mutex (`unwrap_or_else(|p| p.into_inner)`), as
   `band_sets_hpsdr.rs` does, so the test that panicked reports its own
   failure and the rest still run. Lock order is `SERIAL` then `BAND`,
   never the reverse: the allocator test's worker threads and the
   `--exact` child test keep their own concurrency (the child gets its
   own process-local mutex), so
   `concurrent_port_handouts_are_distinct_and_inside_the_band` and
   `another_process_is_never_issued_a_port_this_one_holds` are unchanged
   in what they exercise.
3. **D3. Doctor and the held-port tests are untouched.** The probe
   `crates/manta-cli/src/doctor_checks.rs:354` stays a real bind; a
   "skip port" or pre-bound-socket option would hide the behaviour the
   file exists to test (MAN-383 rejected the same idea).
   `assert_held_port_is_named` still binds `127.0.0.1:0` and asserts
   exit 1, the FAIL line and the fix text, and
   `json_adds_checks_and_keeps_every_existing_key` now also looks the
   three port rows up by name and asserts `PASS` and
   `127.0.0.1:<port> is free` for each, so the free-port expectation is
   pinned, not implied.
4. **D4. A source guard keeps the guard.**
   `every_test_takes_the_serial_guard_first` parses this file's own
   source with `syn::parse_file` (the `output_style_guard.rs` pattern)
   and requires `let _serial = serial();` as the first statement of
   every `#[test]`, itself included, naming any function that bypasses
   the mutex.
5. **D5. No `serial_test` dependency.** It would add a dev-dependency,
   a `Cargo.lock` and Supply Chain change, for what one static mutex
   already does.
6. **D6. Text refreshed.** The file header explains the guard and cites
   this record; the band comment's port count is corrected to 73 (2048
   band ports still leave headroom for about 28 processes).
7. **D7. The cause stays unproven and the scope stays narrow.** The
   record treats the inherited-socket window as the working explanation,
   not a reproduction on macOS; after merge, the next main-branch
   `macos-shards` runs are the platform evidence, as in MAN-523 D5. The
   adjacent allocator in `src/test_ports.rs` and the daemon tests that
   use it (`multi_input_hpsdr`, `band_sets_hpsdr`, `health_command`,
   `docker_image`) have the same transient-TCP-plus-concurrent-spawn
   shape with children that live for a whole test; they are out of scope
   and unchanged.

## Evidence

All on this Linux container (rustc 1.98.0, 32 cores); `cargo build
--all-targets --locked` passes. The doctor test binary is
`target/debug/deps/doctor_checks-*`, invoked by absolute path from
`crates/manta-cli` with `--test-threads=4` and no filter.

- The guarded binary, 50 consecutive full-binary runs: 50 of 50 pass
  (18 tests each, 9 m 54 s wall).
- Forced inheritance (the scratch mutant the plan specifies, not in the
  patch: `fcntl(F_SETFD, 0)` plus a 2 ms sleep on the allocator's
  transient TCP listener, then `FD_CLOEXEC` restored), 20 runs per
  variant at four test threads:
  - the pre-MAN-654 file: 20 of 20 runs fail, with the ticket's own
    text (`FAIL  telnet port: 127.0.0.1:205xx is already in use`) from
    `an_unreachable_ntp_server_is_a_warning_not_a_failure`,
    `an_unreachable_uplink_is_named_with_its_fix` (the reverse failure:
    a leaked listener on its closed port accepts) and
    `healthy_setup_passes_every_check`;
  - this change: 0 of 20 runs fail.
- The unmodified file, with or without the guard, passes on Linux (the
  research's 124 runs, plus the 50 above): the Linux loop shows no new
  failure, and the mutant comparison is the discriminating proof
  available off macOS.

Any edit to non-test lines in this file makes
`scripts/socket-test-repeat.py` repeat every test in the target ten
times as `--exact` (one test per process, about 83 s on Linux): those
repeats cannot exercise inter-test concurrency, and the whole-file
guard costs about two seconds a run (the file was 8 s parallel and is
now about 10 s).
