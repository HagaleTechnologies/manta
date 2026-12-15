# MAN-600: the macOS protocol-2 held-tail and Kiwi no-usable-samples flakes

Date: 2026-12-15. Ticket: MAN-600.

## Context

The required `test (macos-latest)` check failed on PRs with no Rust
change. Three causes were behind it, each reproduced or measured in a
Linux x86-64 cloud container while planning.

1. **Protocol-2 held-tail test.**
   `a_protocol2_held_tail_spots_within_five_seconds_before_same_session_resume`
   (`crates/manta-cli/tests/hpsdr_protocol2_acceptance.rs`) failed in
   episode 0 on CI run 47544648885 (Dependabot PR #651: no spot, the
   `recv_timeout` panic) and CI run 49190009646 (main at `a870fa97`: the
   spot came at about 5.0 s, the latency assert). Episode 0 is when the
   binary's six sibling tests start their own real-time 192 kS/s daemons
   on the 3-vCPU runner. Under that contention the held-tail daemon either
   dropped input, so the word was lost and no spot came, or fell behind,
   so the spot landed late.
   - Unloaded, 3 CPUs: 32 of 32 episodes spotted 4.604-4.610 s after the
     last send, about 390 ms of margin, with no datagrams dropped.
   - Whole binary, 2 CPUs per lane, `RUST_TEST_THREADS=3`, today's test:
     1 of 8 passed. Seven failures dropped 139-907 datagrams and never
     spotted. One dropped none and was simply late.
   - A scratch exclusive guard alone: 14 of 16 passed. Both failures
     dropped about 540 datagrams in episode 0, and in every gated run that
     reached episode 1 the drop count had not grown since episode 0, so
     the drops happen at daemon startup.
   - Guard plus a 3 s noise lead-in: 8 of 8 passed, one of them with 463
     startup drops.
   - This container grants only 416 KiB of `SO_RCVBUF` (about 0.23 s of
     IQ), so Linux drops sooner than a 4 MiB macOS grant would.
2. **Kiwi no-usable-samples test.** CI run 49458461907 failed at
   `crates/manta-cli/tests/man570/daemon.rs:159` because the daemon exited
   at startup with `KiwiSDR WebSocket handshake: Interrupted handshake
   (WouldBlock)`. `KiwiIqSource::connect` set the 250 ms streaming read
   timeout before the WebSocket upgrade, and a timed-out read during the
   upgrade is fatal. So an upgrade reply slower than 250 ms stopped
   `manta run`. That is a product bug: a real KiwiSDR more than 250 ms away
   hits it too. A fake answering the upgrade 0.6 s late reproduced the CI
   message; 0.05 s passed.
3. **A hung shard.** CI run 49465931694 shard 4 sat in
   `reload::tests::stop_during_list_read_ignores_the_reload_before_drain`
   from 05:02 until it was cancelled at 05:54, holding the job until its
   90-minute limit.

The owner widened the scope on the ticket on 2026-12-15: "Cover both
tests in this ticket" (04:53:20Z), and "Add a per-job timeout (for
example 30 minutes) along with the flake fix" (05:54:56Z).

## Decisions

- **D1: the held-tail test owns the runner inside its binary.** A
  `static RUNNER: RwLock<()>` gates every test in
  `hpsdr_protocol2_acceptance.rs`. The held-tail test takes the write side
  (`own_runner`) for its whole body; the six others take the read side
  (`share_runner`), so they still run in parallel with each other. Both
  recover from a poisoned lock.
- **D2: a 3 s noise-only lead-in before the first word.** Daemon startup
  (the 2 s calibration fill and its processing) is over before the word
  whose tail is timed. Episode 0's `sampleTs` range still starts at 0.
- **D3: every failure in the episode loop carries context.** The message
  names the episode and call, gives `manta_input_dropped_packets_total`
  and `manta_input_gaps_detected_total` for `hpsdr` from a fresh
  `/metrics` scrape, then the daemon's stderr and that scrape. It is
  built only on failure. A starved runner (datagrams dropped) now reads
  differently from a release regression (none dropped, no spot).
- **D4: the 5 s bound, its anchor and the single run stay.** The
  `recv_timeout(Duration::from_secs(5).saturating_sub(last_send.elapsed()))`
  and `< Duration::from_secs(5)` checks remain, `last_send` is still the
  fake's last `send_to`, and each episode runs once.
- **D5: each Kiwi WebSocket upgrade read waits up to the handshake's
  10 s.** `connect` sets `UPGRADE_READ_TIMEOUT` (`READ_TIMEOUT` x
  `MAX_CONSECUTIVE_TIMEOUTS`, 10 s) before the upgrade and the 250 ms
  `READ_TIMEOUT` once it completes. A long timeout avoids both the Unix
  (`Interrupted`) and the Windows (`TimedOut`) failure paths. Error texts
  are unchanged. The timeout bounds each read, not the whole upgrade: a
  receiver that trickles its reply could hold the upgrade open before this
  change too (one byte per 250 ms then, one per 10 s now). Unit tests
  `kiwi::tests::a_receiver_slow_to_answer_the_upgrade_still_connects`
  (750 ms late) and
  `kiwi::tests::a_receiver_that_never_answers_the_upgrade_fails_within_the_handshake_budget`
  (fails in under 15 s with `KiwiSDR WebSocket handshake`) pin it.
- **D6: a 30-minute limit per test executable, not per job.**
  `scripts/ci-shards.py` kills any one test executable, or one repeat
  run, after `EXECUTABLE_TIMEOUT_SECONDS` (30 minutes), with the
  processes it started. The result records `timedOut`, the limit and the
  tests libtest reported running for over 60 seconds, and the log gets a
  `::error` line naming the executable. The heaviest executable's Ubuntu
  baseline is 425 s (`ci-test-weights.json`, `manta_engine`).
- **D7: the job's `timeout-minutes: 90` stays.** The 05:54:56Z comment's
  premise, that the macOS shard job has no timeout, is false:
  `.github/workflows/ci-full.yml` sets 90, which MAN-523/568 chose so a
  shard fits ten socket-test repeats (one needed about 74 minutes), and
  `scripts/tests/test_ci_gates.py` pins it on all three OSes. A 30-minute
  job limit would fail those shards. D6 applies the 30 minutes to each
  executable instead.

## Rejected options

- **A wider bound.** The MAN-489 plan forbids "a 5.5 s or ten-second
  acceptance bound", and the 4.5 s soft deadline is product behaviour.
- **A retry.** MAN-572: "No blind retry". A retried timing test hides
  the regression it exists to catch.
- **A daemon-clock metric or log line timing the tail.** It would add a
  product surface for a test's sake.
- **A 30-minute job limit.** See D7.
- **Fixing the hung reload test here.** Its FIFO writer `open` blocks
  forever if the reader never opens. A follow-up ticket filed during
  planning owns it: "Developers should get a bounded failure from the
  reload FIFO unit test on macOS so that a hung test cannot hold the
  merge queue". D6 bounds what it can cost meanwhile.

## Residual risk

A macOS runner that is itself starved can still delay or drop the
isolated daemon's input: in the cloud container one busy loop on one of 3
CPUs failed the isolated test 1 in 9, with or without the lead-in. Such a
failure now prints its latency and input-loss counts. A release
regression looks different: zero drops and no spot. With the daemon
forced never to release the held tail (`SOFT_STALL_AFTER` set to 60 s),
the test still fails inside the 5 s bound with
`no spot within 5 s of the last IQ send`, the loss counts and the
daemon's stderr.

## macOS ledger (scenario 1)

One macOS CI run of this PR gives one ordinary run of the binary plus ten
`--exact` repeats of each of its seven tests (the `RUNNER` guard is a
helper-line change, so `scripts/socket-test-repeat.py` repeats the whole
target). That counts as 11 suite runs. Scenario 1 is met at 50 or more
suite runs with no held-tail failure, so at least five clean macOS CI
runs. Those runs happen only after the PR leaves draft.

| Run id | Head sha | Event | Shard | Ordinary result | Held-tail repeats passed of 10 | `kiwi_no_usable_samples` | Suite runs counted |
| --- | --- | --- | --- | --- | --- | --- | --- |

No rows yet: when this record was written the PR was still a draft, so
no macOS run of it existed. All 50 suite runs (at least five macOS CI
runs) are still to be recorded here.
