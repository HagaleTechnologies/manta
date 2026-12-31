# MAN-754: each input decodes its tracks on its own thread, not in a shared pool

## Status

Implemented. The cost and identity evidence below was measured in a cloud container, not on the ticket's hardware. The owner gates G1-G3 (Pi 4 four-band run, idle-board `cpu_budget` comparison, frozen-corpus A/B gate) are pending.

## Context

`TrackManager::drain_pool` (once per `process_hops` batch) and `TrackManager::close_all` (once per stream end) handed every decodable track to rayon's process-wide global pool with `par_bridge()` and blocked until it finished. The pool had one thread per CPU, and nothing in the repository sized it. With several inputs, every input thread handed its batch to the same pool every 2,048 samples (47 times a second per 96 kS/s band) and slept until it finished, so the pool threads competed with the input threads for the same cores and every hand-off was a pair of wake-ups.

The ticket's figures, quoted from MAN-754 and not re-measured here:

| Pi 4 (`ross`), four 96 kS/s bands at once, unpaced, origin/main `096b083e` | Four pool threads (default) | One pool thread (`RAYON_NUM_THREADS=1`) |
| -- | -- | -- |
| CPU-seconds | 1,030.3 (27.5 s system) | 1,018.8 (15.1 s system) |
| Wall time | 337 s | 307 s |
| Spots | 66 | the same 66 |

On the Pi 4, track decoding on the pool threads was 2.3% of a 20 m run's CPU samples and the hand-off plus bookkeeping on the input thread 3.8%. The ticket comment's Apple M4 Pro figures (12 pool threads, also quoted): the default pool doubled a one-band decode's CPU (20 m: 17.4-18.0 CPU-s against 10.9 with one pool thread, 66% of running samples in the yield call), and even the single-input 300-signal `cpu_budget` scene decoded cheaper with one pool thread (12.2 against 7.1-7.3 CPU-s), byte-identically.

The work handed off is small. In this ticket's plan-phase prototype a batch's decoding took 22-49 µs on average for a band and 99 µs for the 300-signal scene: 0.88 s of decoding in a 24.15 CPU-s four-band run, 0.28 s in the scene.

## Decision

1. **D1. Decode inline, always, with no threshold.** `drain_pool` runs each decoding track's lead-in (MAN-199) and then its `pending` queue through its decoder in a plain loop on the calling thread, in `track_id` order. `close_all` closes every track the same way. A hand-off costs more than the work it moves at every batch size measured: a threshold of 8 work items measured no better than `origin/main` (busy bands queue 17-64 decodable tracks per batch, so most batches still went to the pool), and the largest batch measured, the 300-track scene, was itself cheaper and faster inline.
2. **D2. No pool to size and no knob.** Sizing a pool from the number of inputs gives zero extra threads whenever inputs are at least as many as cores, which is inline. For a single input every pool measured cost more CPU than inline. No config key, CLI flag or environment variable is added.
3. **D3. `rayon` is a dependency of the `ftx` feature only.** `crates/manta-engine/Cargo.toml` declares `rayon = { workspace = true, optional = true }` and `ftx = ["dep:pancetta-ft8", "dep:rayon"]`, so in a default build no CW code path can reach a rayon pool. The FT8/FT4 tap (`crates/manta-engine/src/ftx/tap.rs`) is compiled in every build, so its one-thread `ftx-decode-pool` is now built only with `ftx`. Without that feature no real FT8/FT4 decoder is linked (`ftx::new_decoder` returns `None`) and there is no internal parallelism to confine, so a test's stand-in decoder runs on the `ftx-decode` thread. `Cargo.lock` does not change.
4. **D4. Names.** `drain_pool` and `close_all` keep their names: "decoder pool" in ARCHITECTURE.md §10 names the set of leased decoders and is cited across decision records. The test-only counter `pool_passes` is now `decode_passes`, and MAN-760's two tests are now `drain_pool_runs_no_decode_pass_without_queued_input` and `drain_pool_runs_one_decode_pass_when_a_decoding_track_has_input`, with their assertions unchanged.
5. **D5. The regression test counts threads, not time.** `crates/manta-engine/tests/decode_threads.rs` asserts that a two-input `listen_inputs` replay and a `decode_samples` run leave the process with as many threads as before. Rayon's global pool keeps its threads for the life of the process, so the test fails on the old code on any host. It is Linux only (it reads `/proc/self/task`) and holds a single `#[test]` so the harness's own threads cannot move the count.
6. **D6. `decode_wav_formats.rs` no longer sets `RAYON_NUM_THREADS=2`.** Decoding starts no worker threads, so nothing is left for the variable to limit; the test now checks the default configuration under its 96 MiB address-space cap. `MALLOC_ARENA_MAX=1` stays.

Output order cannot change: the `(sample_ts, track_id)` sort (SPEC §6 rule 6) orders events of different tracks, and events of one track come from one decoder call sequence whether that runs in `flat_map_iter` or in a loop, with `sort_by_key` stable.

## Evidence

Host: a shared x86-64 cloud container with a 6-CPU cgroup quota (`/sys/fs/cgroup/cpu.max` = `600000 100000`), so the old default pool had 6 threads. The host's load average was 25-30 during the runs. Builds: `origin/main` `43d94cf3` ("base") and this branch, both built with `CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 cargo build --release -p manta-cli --locked`, the faster profile the root `Cargo.toml` documents as giving the same decode output. CPU is user + system time from the child's `wait4` rusage; wall time is a monotonic clock. Inputs were rendered with `manta-testkit::scene::render_scene` by two scratch examples (not committed; procedure in the plan's Appendix A).

### Four bands, four-input `manta run`, `realtime = false` (AC4)

Four synthetic 120 s, 96 kS/s cf32 bands with 4, 25, 50 and 30 keyed CW signals (160, 40, 20 and 15 m), five alternating rounds of the three modes:

| Build and mode | Wall, median [range] (s) | CPU, median [range] (s) | System, median (s) | Voluntary context switches, median | Spots |
| -- | -- | -- | -- | -- | -- |
| base, default pool (6 threads) | 8.23 [6.14-9.78] | 27.30 [26.32-27.43] | 2.65 | 90,489 | 101, same SHA-256 prefix `3e60aac6291fd1e7` in all 15 runs |
| base, `RAYON_NUM_THREADS=1` | 7.96 [6.48-13.72] | 23.84 [22.23-25.93] | 0.85 | 45,390 | same |
| this branch | **5.91** [5.44-8.65] | **21.60** [19.98-24.49] | 0.39 | 9,101 | same |

The branch won every paired round against both base modes. Against the default pool it saved 0.37-3.19 s of wall and 2.24-6.97 CPU-s per round; against the one-thread pool, 1.04-5.07 s and 1.45-2.25 CPU-s.

### The 300-signal `cpu_budget` scene, `manta decode --json` (AC5, AC3(c))

`cpu_budget_scene()` from `crates/manta-engine/tests/cpu_budget.rs` (60 s, 192 kS/s, 300 signals, seed `0x4350_555F_4250_5431`) written to cf32 and decoded with `--iq-format cf32 --sample-rate-hz 192000 --center-freq-hz 14200000 --json`, six alternating rounds:

| Build and mode | Wall, median [range] (s) | CPU, median [range] (s) | System, median (s) | Output |
| -- | -- | -- | -- | -- |
| base, default pool | 14.11 [12.74-14.76] | 15.35 [14.44-15.68] | 1.05 | 12,181,111 bytes, `cmp`-identical in all 18 runs |
| base, `RAYON_NUM_THREADS=1` | 14.35 [10.70-16.87] | 13.99 [10.72-15.93] | 0.25 | same |
| this branch | **13.01** [11.30-13.77] | **12.99** [11.29-13.72] | 0.12 | same |

The branch used less CPU than the default pool in 6 of 6 paired rounds (1.68-3.15 CPU-s less, 15% at the median) and less wall time in 6 of 6. Against the one-thread pool it used less CPU in 5 of 6 rounds (round 1 was 0.57 CPU-s more).

### Byte identity (AC3)

- `manta decode --json` on each synthetic band, base against branch: `cmp`-identical. 160 m 344,139 bytes, 40 m 2,013,763, 20 m 3,952,622, 15 m 2,336,799.
- The scene output above: identical across all 18 runs of both builds.
- `decode_fingerprints` in MAN-761 paired mode (`MANTA_FINGERPRINT_JOBS=6 MANTA_FINGERPRINT_BASE_BIN=<base manta> MANTA_FINGERPRINT_CANDIDATE_BIN=<branch manta> cargo test --release -p manta-cli --locked --test decode_fingerprints -- --ignored --nocapture`): `test decode_fingerprints ... ok` with 46 `FINGERPRINT` lines (23 vectors, legacy and hsmm engines), every base output byte-identical to the branch's; 919 s.
- The workspace suite passes with no test's expected values edited. The only test edits are the AC2 renames and the comment and environment edits in `decode_wav_formats.rs`, `man117_alloc_per_hop.rs` and `read_size_cost.rs`.

### Threads (AC1)

`cargo test --release -p manta-engine --locked --test decode_threads` on base, with the test file copied in: `assertion left == right failed: listen_inputs left threads running`, `left: 8`, `right: 2` (6 pool threads). On this branch: `test result: ok. 1 passed`.

### The `cpu_budget` test binary (AC5)

This branch, `cargo test --release -p manta-engine --locked --test cpu_budget -- --ignored --nocapture --exact cpu_budget_mac_under_half_core` (LTO off, 16 codegen units), once, on the same loaded container: `test result: ok. 1 passed`.

```text
cpu_budget: 300 tracks sustained across most of the run (scene has 300 signals)
cpu_budget: 15.59s wall / 59.98s steady-state audio (60.00s scene minus 0.0s detector warmup) = 0.260x realtime wall-clock (Mac budget: < 0.5x)
cpu_budget: 14.62s (user+sys) CPU / 59.98s steady-state audio = 0.244x core-seconds (Pi4 budget: < 1.0x; Mac budget: < 0.5x)
```

The test binary was not used for the comparison: it renders its scene before every measurement, and on a shared container the load swings dominate a single run (the plan phase saw 8.78 to 15.48 CPU-s across three runs of the same build). The exported-scene rounds above compare the builds instead.

## Owner gates

Validate does not score these; they need hardware and data no container reaches. Pending.

- **G1 (ticket scenario 1, Pi 4).** On `ross`, take the first 300 s of the 2026-12-20 13Z recordings of 160, 40, 20 and 15 m. Run `manta run --config cfg4.toml` with four `type = "file"` inputs and `realtime = false`, three times each, alternating, with this branch's build and with `origin/main` under `RAYON_NUM_THREADS=1`, both native fat-LTO builds. Pass: every branch run takes at most 310 s of wall time; the branch's median CPU-seconds are no higher than `origin/main`'s one-thread median; the `SPOT:` lines are identical.
- **G2 (ticket scenario 2, idle board).** Run `cargo test --release -p manta-engine --locked --test cpu_budget -- --ignored --nocapture` per `docs/RUNBOOKS/m2-pi4-cpu-budget.md`, three times before and three times after the change, alternating, on the same idle Pi 4. Pass: the branch's median `core-seconds` ratio is no higher than `origin/main`'s, and both builds print `300 tracks sustained`.
- **G3 (quality gate).** Run `/Volumes/data/manta-rec/bench/tools/ab_gate.sh <origin/main build> <branch build>`. Pass: it prints `GATE PASS`, and `manta decode --json` is byte-identical between the builds on every frozen-corpus recording.

## Notes

- `RAYON_NUM_THREADS` no longer affects manta: the CW decode path starts no pool, and the `ftx` tap's pool sets an explicit one-thread count, which ignores the variable. `scripts/release-profile-ab.py` and `scripts/build-arm64-pgo.sh` still set it to `1`; their `1` and `all` modes now decode the same way. They are not edited.
- Per-thread profiles now attribute decode CPU to the input that owns it. Rayon's workers inherited the name of whichever input thread first touched the pool, so a name-based split folded every input's pool CPU into that one band.
- `DecodeQualityObserver`'s floating-point `rail_ratio_sum` is now summed in a fixed order within an input (it is write-only from the decode path, so decoding is unaffected).
- The "Target, not built" ring-and-thread design in ARCHITECTURE.md §10 stays a target. Per-batch decode work is about 20-100 µs, which any future worker design must beat once hand-off cost is counted.

## Follow-ups

- None filed. If G1 misses 310 s with this change, the remaining Pi 4 cost is per-hop detector and track work, which MAN-748 to MAN-753 own.
