# MAN-729: the agreement ensemble in one process, and the station-hour rule

Date: 2026-12-22

MAN-672 found that keeping a call only when two of three decoder settings
agree on it found 7% more RBN-confirmed calls than the best single setting
at the same precision. MAN-680 planned an agreement ensemble that runs
several settings in one process. Decision MAN-727 (option A) split the
work: PR #741 landed the agreement stage (`manta_spot::ensemble`), the
ensemble types and `decoder_groups`, and `scripts/ensemble.py gate` and
`run-check`. MAN-729 carries the rest. This record keeps the MAN-680 plan's
decisions D1 to D4 and D6 to D17 and replaces D5.

## What this change lands

- **Refinement sharing (P1, replaces D5).** `RefineScheduler::step` reads
  its retention through `&RefineBuffers`. The compiler then proves that a
  scheduler never changes the buffers it reads, so one retention per
  decoder group serves one scheduler per member. Each member refines on
  its group's retention, stream position and drop points, which is exactly
  what a single-config run of its settings reads. Retention memory grows
  with the number of groups, not members. `SharedRefine` on the
  multi-input path behaves as before.
- **The offline ensemble decode.** With `PipelineConfig.ensemble` set,
  `decode_source_observed` runs one channelizer feeding one track manager
  per decoder group. Each group numbers its tracks from its own id block
  (`TrackIdSpace::for_group`). Each member has its own validator fed its
  group's events. The group's first member refines through the manager's
  scheduler, and every other member through its own scheduler on the same
  retention (`TrackManager::refine_step_with`). After each batch every
  member's new spots go to one `Agreement` in member order, and its output
  is the report's `spots`. `DecodeReport.ensemble` holds the rule and each
  member's own spots and decoder group. Events, text, timing and RTTY come
  from `primary`'s group, so they equal the single-config decode. Without
  `[ensemble]` the code path and every output are unchanged.
- **No signal (P7).** An ensemble decode reports "no keyed CW signal" only
  when no decoder group produced decoder output and no RTTY was marked.
- **Station-hour tooling (P9).** `scripts/ensemble.py run-check` gains
  `--baseline`, `--pid`, `--sample-every` and `--json-out`, and a new
  `station-compare` applies the rule below.

- **The `[ensemble]` table (plan Phase 2).** `config::load` reads and
  checks the table (members, names, `agree`, `freq_hz`, `window_s`,
  profile paths beside the file) and refuses `MANTA_ENSEMBLE_*`.
  `crate::ensemble` reads the profiles, refuses one that sets a `[spot]`
  list key or nests its own `[ensemble]`, notes its other tables, and
  builds the members after the final prior and `emit_key_transitions`
  (P3). `manta decode --config` applies the table and prints the
  `ensemble` JSON key and per-level counts; `manta config check` prints
  one `ensemble:` line with the decoder-group count. `manta run` and
  `manta config check` refuse the table on a single input (P5); `manta
  decode` applies it to its one recording.

The ensemble on `listen_inputs`, the per-setting CPU families on
`/metrics`, and the `busy seconds` line are not in this change. Until the
live path builds the ensemble, `manta run` refuses `[ensemble]` with any
number of inputs, before any source or listener opens, rather than run
without it. The default stays off.

### Scope cut (MAN-757, 2026-12-23)

Tony decided (ask MAN-757) to land this change as opt-in: the ensemble is
off unless a config adds `[ensemble]`, and no default changes. The rest of
the MAN-680 plan moves to MAN-759, held until the station is back on the
air (about 2027-01-02): the ensemble on `manta run` / `listen_inputs`
(plan Phase 3), the per-setting CPU families on `/metrics` (plan Phase 4),
the replay-corpus gate and the station hour (both under "Outstanding").

## Decisions

- **P1** One retention per decoder group, one scheduler per member, the
  owner's clock (above).
- **P2** In the live path, single-consumer inputs fan out: one operator
  list replacement reaches every member's validator, one callsign-lookup
  answer reaches every member's held spot, and the decode-quality observer
  counts the primary member only.
- **P3** Members are built after the final language prior exists, so a
  member whose prior settings equal the main config's shares its prior and
  stays in its decoder group.
- **P4** Profiles are read only by the commands that apply the table
  (`decode`, `run`, `config check`), never by `soak`, `doctor` or a reload.
- **P5** `manta run` refuses `[ensemble]` with a single input.
- **P6** Error text follows the binary's existing `error: ` form.
- **P7** No signal looks at every decoder group (above).
- **P8** The busy meters count a group's track-manager time divided equally
  among its members plus each member's own validator and refinement time;
  the shared meter counts the channelizer and the agreement stage.
- **P9** The station-hour rule (under "Outstanding").
- **P10** The replay-corpus procedure (under "Outstanding").
- **P11** No default changes until both procedures pass.
- **P12** This record's name and place.
- **P13** `manta run` logs the ensemble line at startup.
- **P14** Only `decode` and `run` attach the ensemble.
- **P15** Live list updates apply once per batch in ensemble mode.
- **P16** The wiki's spot-validation page points here once the table lands.

## What was measured

In the implement container (32 visible CPUs, a cgroup quota of 2 CPUs,
dev profile):

1. Refinement parity on 24 scenes of the standing sensitivity set: the
   single-input manager-owned refinement and the multi-input
   `SharedRefine` gave identical spots and events on all 24. Their
   refinement counters differed on one scene (one episode admitted against
   none), because their clocks differ (newest hop against samples read).
2. Offline refinement on against off on 18 rendered scenes gave identical
   spots, so only the synthetic late-rescue scenes tell refinement paths
   apart. `one_retention_serves_two_schedulers_as_two_retentions_would`
   (`crates/manta-engine/tests/man208_late_rescue.rs`) is the proof that
   one retention serves two schedulers.
3. The two-station scene (K9JB calling CQ throughout, W6RIF sending one CQ,
   22 WPM, 12 dB, 96 kS/s, 60 s, seed `0x5EED_0681`) with `primary`, a
   `v10dw` stand-in and a `v11dw` stand-in at `agree = 2`: the ensemble
   decode's spots are W6RIF at `permissive`, K9JB at `permissive`, then K9JB
   at `canonical` once (`crates/manta-engine/tests/ensemble.rs`). Each
   member's spots equal its single-config decode once the group's id
   offset is removed.

## Outstanding

Both procedures need equipment the repository does not hold. A person runs
them after the `[ensemble]` table and the per-setting CPU families land,
and records the results here.

### Replay-corpus gate

For each graded hour, decode it once with the ensemble:
`manta decode <hour> --json --config ensemble.toml > <hour>.json`, where
`ensemble.toml` is an empty main config plus `[ensemble]` naming the real
`v10dw.toml` and `v11dw.toml` profiles. One decode yields the ensemble's
spots and every member's spots from identical samples. Then run
`python3 scripts/ensemble.py gate manifest.json`, with the manifest shape
in the script's docstring. PASS needs the ensemble's precision to be at
least the reference member's and strictly more matched calls (MAN-680
D14). If `ab_gate.sh` exists on the bench host, run one hour through both
and record that they agree. A corpus PASS plus a station-hour PASS is the
precondition for proposing a default change, which is a separate ticket.

### Station hour

The station host's load will not be low any time soon, so the ensemble is
judged under the host's normal load: each hour on its own gates, with a
single-setting hour deciding only whether a failure belongs to the
ensemble.

- Setup: the station host, one radio, eight protocol-1 `[[input]]` entries
  at 96 kS/s, and `[server]` with a metrics port. Run A is the production
  config without `[ensemble]`. Run B is the same file plus `[ensemble]`
  with the members under test. The same binary runs both (the
  `manta_build_info` labels must match). Nothing is quiesced. B starts no
  more than 300 s after A ends.
- Each run: start manta and wait until all eight sources report both drop
  families. Then run `python3 scripts/ensemble.py run-check --url
  http://127.0.0.1:<port>/metrics --duration 3600 --sample-rate-hz 96000
  --expect-sources 8 --pid <manta pid> --json-out <A|B>.json`, with
  `--baseline` for A.
- Gates for each run, on the start-to-end scrape delta: (G1)
  `manta_start_time_seconds` is unchanged; (G2) the `manta_uptime_seconds`
  delta is 3600 s within 60 s; (G3) each of the eight sources reports
  `manta_input_queue_dropped_samples_total` and
  `manta_input_lost_samples_total` in the end scrape and neither grew; (G4)
  the p99 of `manta_decode_latency_seconds`, interpolated as Prometheus's
  `histogram_quantile` does, is at most 2048 / 96000 s (21.33 ms). Run B
  also needs (G5) every member's `manta_ensemble_member_busy_seconds_total`
  in both scrapes.
- Verdict, from `python3 scripts/ensemble.py station-compare A.json
  B.json`: A and B pass gives PASS. A passes and B fails gives FAIL: the
  ensemble does not fit under the host's normal load. Both fail gives
  INCONCLUSIVE. A fails and B passes gives PASS with the note that the
  background load differed between the hours. The command refuses a pair
  from different builds, a pair more than 300 s apart and a pair with
  different source sets.
- Re-runs: an INCONCLUSIVE pair is re-run at another time of day. After
  three INCONCLUSIVE pairs, record here that the station host lacks
  capacity for the single setting under its normal load, file a capacity
  ticket, and keep the default off. A FAIL stands for that binary and
  member set; the next lever is profiles whose decoder settings match, so
  members share one track manager.
- Reported, never gated: each member's busy seconds and share of one core
  and the shared share; manta process cores for A and B and their
  difference; online cores and manta's ceiling (the smaller of its
  affinity and the tightest `cpu.max` quota on its cgroup path); mean host
  busy cores, mean spare cores and the lowest interval's spare cores; mean
  other busy cores; the CPU pressure `some` share; load average at start
  and end; the front-end real-time ratio; the shares of latency
  observations at or under 10 ms and 25 ms. Notes: `thin headroom` when
  B's lowest spare cores is under 0.5 or B's manta process cores exceeds
  0.8 of the ceiling; `load differed` when mean other busy cores differ by
  more than 1.0 core between A and B.
- Why: drops come first because the multi-input latency span ends before
  the back end's validator work, so back-end saturation shows only as
  back-pressure and then queue drops. Process CPU from the kernel is the
  cross-check on the busy meters, which use the monotonic clock and so
  overstate CPU when the host is overloaded.

## Limits

- The busy meters are an upper bound on CPU under load.
- The `manta_decode_latency_seconds` HELP text says the span includes
  validation, which is wrong on the multi-input path.
- HPSDR chunks can be shorter than 2048 samples, so G4 is a full-chunk
  bound.
