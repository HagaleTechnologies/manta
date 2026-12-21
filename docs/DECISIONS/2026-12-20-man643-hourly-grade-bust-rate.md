# MAN-643: the hourly grade reports manta's RBN-consensus bust rate

Date: 2026-12-20. Ticket
[MAN-643](https://linear.app/hagale/issue/MAN-643): manta's false-spot rate
(7.0% canonical on 2026-12-17) counts every spot RBN lacks, including real
stations RBN missed. Other skimmer software is judged by an RBN-consensus
bust rate, which MAN-642 measures per program with `manta bench rbn-busts`
([its record](2026-12-18-man642-rbn-bust-rates-and-nearby-nodes.md)). The
hourly grade now reports the same number for manta, beside the matched and
false counts it already prints.

## Decisions

- **D1. Input.** `scripts/score-against-rbn.py` (decode-report mode) takes
  `--rbn-day PATH`, one unzipped RBN daily CSV. The positional CSV cannot be
  the jury: it is the hour padded by 15 minutes, and rarity counted over 90
  minutes flags more busts than the benchmark's whole day does. A `.zip` is
  refused with an unzip hint, as `manta bench rbn-busts` refuses it.
- **D2. Same rule, fixed.** MAN-642's defaults (at most 2 nodes for the call
  all day; at least 6 nodes for a call one edit away within 500 Hz and
  300 s; bounds inclusive) are constants copied from
  `crates/manta-server/src/rbn_compare/bust.rs`, with a keep-in-sync note on
  both sides. There are no threshold flags, so every hour is comparable with
  the benchmark table.
- **D3. Python port, checked against the Rust goldens.** Decode-report mode
  stays pure Python, so `scripts/corpus.py` and its tests need no binary.
  This follows the script's `_is_plausible_callsign` port of `grammar.rs`.
  The port mirrors Rust's reading of the archive: fields trimmed, ASCII
  uppercase, spotters normalized (`-#` stripped), kHz rounded half away
  from zero to integer Hz, CW rows of mode CQ or DX only, the `(N rows)`
  trailer skipped. It also mirrors `find_busts`: UTF-8 byte length in the
  length pre-filter, and the rival heard by more nodes winning, then the
  smaller call. `BustRateTests.test_port_matches_the_rust_benchmark_goldens`
  reads `expected-synthetic.json` and `expected-excerpt.txt` at run time, so
  a regenerated Rust golden fails it until the port follows. Rejected:
  running `manta bench rbn-busts` with a flag for extra spots. That adds a
  Rust option, a binary dependency in this mode and report-to-CSV
  marshaling, all to run about 40 lines of logic.
- **D4. The report is one node.** Its counted spots join the jury under the
  label `manta (this report)`, which is no callsign and cannot merge with an
  RBN spotter. An RBN node's own rows count toward both rarity and rival
  counts in the benchmark, so the report's do too. Spot time is the UTC
  second, floored; frequency is rounded to integer Hz. `--also-heard-by`
  reports do not join: the benchmark's jury is RBN nodes only.
- **D5. Counted population.** CW (a spot without `mode` is CW), `spotType`
  `cq`, and not `policyLevel` `permissive` (a spot without it is canonical).
  These are the spots a manta node puts in RBN's archive: RBN accepts a
  non-beacon spot only for a station calling CQ or TEST, manta's uplink sends
  CQ and beacon spots by default
  ([MAN-91](2026-10-10-man91-uplink-spot-type-filter.md)), MAN-642 D7 drops
  beacons, and permissive spots never reach the uplink. The output line
  names the population, so it is not read as a share of `manta spots`.
- **D6. One UTC day.** The file's day is the UTC date of its first counted
  row. A counted report spot on another date exits 2. Hourly slices never
  cross midnight, and near midnight the benchmark's own RBN spots lose
  evidence the same way. The `bust day:` line prints the file's counted span,
  so a partial file passed as a day is visible.
- **D7. Opt-in output.** The new lines print only with `--rbn-day`, because
  the rule needs the whole day's file, which the hourly CSV is not. Without
  the flag the output is byte-identical, for `scripts/corpus.py`, the MAN-684
  procedure and the hourly caller outside this repository. The bust
  classification is independent of the four MAN-636 outcomes: a strict true
  positive can be a bust.
- **D8. Limits.** The consensus rule is a heuristic, not ground truth. At an
  hour edge, a rival the report itself spotted in the next hour is one node
  short; this matters only when the rival has exactly 5 RBN nodes. If a node
  uploads to RBN, the operator removes its rows from the day file, as the
  runbook already says for the hour CSV, or its own uploads count as a
  second node for its own spots.

## Output

```
spotters: all
min_spotters: 1
bust day: rbn-20261217.csv, 45 CW CQ and DX spots from 11 spotters, 2026-12-17 01:00:00Z to 02:01:20Z
manta spots: 7
...
false positives: 4
false-spot rate: 57.143%
RBN-consensus busts: 1 of 4 canonical CW CQ spots
bust rate: 25.000%
false negatives: 13
...
```

With samples on, a `--- sample RBN-consensus busts (up to N) ---` section
follows the false-positive samples and names each bust's rival and its node
count. With no counted spot the rate prints `n/a`. `score_report` returns
the same figures under a `bust` key (`None` without `--rbn-day`).

## Fixture result

On MAN-642's synthetic day (`crates/manta-cli/tests/fixtures/rbn_busts/rbn-20261217.csv`)
and a seven-spot hour report, 1 of the 4 canonical CW CQ spots is a bust:
PX2V, rival PX2W at 6 nodes. PX2V is also a strict true positive. W0EA,
which the benchmark flags for K5TR at 2 nodes, is not a bust for the report,
because the report makes it 3 nodes. The port finds exactly the Rust
benchmark's busts on both committed days: 2 of 45 on the synthetic day, and
4 of 253 spots from 139 spotters on the real excerpt.

## Open external step

The owner re-grades the 2026-12-17 hours with `--rbn-day 20261217.csv` (the
unzipped CSV whose SHA-256 the MAN-642 record gives). The recordings and the
hourly caller are not in this repository, so that figure is not here yet.
For scale, the whole 2026-12-17 RBN day measured 0.41% overall and 0.49% for
Skimmer Server.
