# MAN-755: two diagnostic switches and a pre-registered verdict for the busy-band recall loss

Date: 2026-12-23. Ticket: MAN-755. Baseline: main `b5f9d03`. Status:
accepted. The switches ship off by default (no decoder output change); the
verdict waits on the bench run under [Outstanding](#outstanding).

## Problem

The held-out A/B on corpus v2 (33 slices, scored against RBN) finished on
2026-12-23. It compares `5d49bba8` (built 2026-12-16) with `cd0e8c27`
(built 2026-12-19, the live build), in matched / false spots:

| profile | `5d49bba8` | `cd0e8c27` |
|---|---|---|
| v10dw | 259 / 38 | 235 / 36 |
| v11dw | 290 / 46 | 275 / 51 |
| default | 153 / 17 | 150 / 18 |

The ticket's gate is v10dw: at least 259 matched with no more than 38
false. `cd0e8c27` fails it by 24 matched (-9%). The loss sits on busy 20 m
slices: `h21_rp20m_d17` lost 7 matched spots (47 to 40), `h23_rp20m_d20`
lost 5 (60 to 55) and `h22_rp20m_d19` lost 2. False spots barely moved, so
this is a recall loss, not a precision gain. MAN-748 to MAN-754 gate on
`bench/tools/ab_gate.sh`, so their baseline depends on how this loss is
settled.

## Evidence before the bench run

None of the held-out corpus, its RBN files, `ab_gate.sh` or the real
`v10dw.toml` is in the repository or reachable from a cloud container.
Everything below ran on synthetic scenes.

**Which commits change output.** `5d49bba8..cd0e8c27` holds 19
crate-touching commits. Under a v10dw-like profile (`resegment`,
`repetition_fusion`, `neighbour_mask`) only three change file-replay
output; the others are off by default, pinned byte-identical, or gave
identical spot lists:

| commit | ticket | change |
|---|---|---|
| `fc0ed2b5` | MAN-612 | re-estimate the speed after a pause of 1.2 s or more (same-frequency answerer) |
| `b4404d07` | MAN-614 | pieces split from one fused word get disjoint spans and count as separate copies |
| `86a263b7` | MAN-633 | exact noise floor, so output no longer depends on input level |

MAN-621 (`7650c542`, station memory requires distinct tracks) and MAN-639
(`f0cb9715`, single-copy canonical) act only when the profile sets
`station_memory_unlisted_copies >= 2` or an allowlist.

**Research proxy.** Release builds of the base, nine intermediate commits,
the live build and main, on four 8-minute synthetic busy-band scenes with a
v10-style stand-in profile and a loose 300 Hz match: 197 matched (base), 203
(live), 205 (main). MAN-612 gained four calls and lost one; MAN-614 changed
5 to 12 spot tuples per scene and gained one station; MAN-633 changed 2 to 5
tuples per scene with no station gained or lost. The proxy does not
reproduce the -9%.

**Scratch switches on main (planning phase).** With MAN-612's recheck
patched out, five MAN-612 unit tests failed with MAN-612's "before" text
(`... K T O1P DE ED1P ED1P K`, `... K L1P DE TO1P TO1P K`), and the engine
scene read seed 1's answer as `T O1P DE ED1P ED1P K TO`. With split pieces
touching again, `split_copies_are_separate_fusion_lattice_copies` failed
with MAN-614's "before" lattice row `(1, 1)`. A busy synthetic scene (16
stations plus 2 interfering CQers per slot, 78 transmissions, 96 kS/s):

| arm | matched / false | calls | spot list against main |
|---|---|---|---|
| v10, main | 35 / 0 | 21 | |
| v10, recheck off | 35 / 0 | 21 | differs (timing) |
| v10, shared spans | 35 / 0 | 21 | differs (timing) |
| v10, both off | 35 / 0 | 21 | differs (timing) |
| default, main | 26 / 0 | 16 | |
| default, recheck off | 22 / 0 | 14 | lost KA0CB and WD0WQG |

Both changes are live on main. On this proxy turning either off recovers
nothing, and turning the recheck off costs two stations under the default
profile. So no revert is made on this evidence.

## Decision

- **D1. Measure on main, do not revert blind.** `fc0ed2b5` and `b4404d07`
  no longer revert cleanly on main, and MAN-638, MAN-640, MAN-644, MAN-653
  and MAN-712 now build on those code paths, so "main minus X" has to be a
  switch, not a revert.
- **D2. Only MAN-612 and MAN-614 get switches.** MAN-633 reverts cleanly,
  so the bench can build main plus `git revert 86a263b7` if the ladder
  points there. MAN-621 and MAN-639 act only under profile settings the
  ladder's first step checks.
- **D3. `turn-recheck` off.** `DecodeConfig::turn_recheck` (Rust-only,
  default `true`). Off, a qualifying pause (the same tests as on) is
  processed as a closing space, MAN-653's gap-note break is still set, and
  no fresh speed tracker is installed. Only MAN-612's speed re-estimate
  goes; the learned timing carries into the answer.
- **D4. `split-copies` off.** `Validator::with_split_copies(false)`, set
  from `PipelineConfig.split_copies` (Rust-only, default `true`). Off,
  every non-last piece from the five splitters ends at the next piece's
  start, and the support ledger observes each piece with the fused word's
  own end (the `WordBoundary` sample), as `5d49bba8` did. The repetition
  gate, the ledger and the fusion lattice then treat neighbouring pieces as
  the same samples. Unsplit words are unchanged.
- **D5. A `decode`-only flag.** `manta decode --without
  turn-recheck|split-copies` (repeatable, or comma-separated), following
  `decode --key-transitions`. No TOML key, environment variable,
  `config init` line or `run` behaviour. `--without` applies to the
  decode's own pipeline and, when the profile has an `[ensemble]` table
  (MAN-729), to every member setting too.
- **D6. Provenance.** The `decode --json` report lists the values under
  `without`, each once, in the order `turn-recheck`, `split-copies`. The
  key is omitted without the flag, so a default report keeps its shape.
- **D7. `progress-trend.py compare`.** It scores several arms on chosen
  slices with the per-slice rule `nightly` uses (MAN-676: 15-minute RBN
  window, strict 500 Hz / 90 s, primary-receiver and peer exclusions), and
  lists the calls each arm lost or gained against the first arm. It
  reports and does not judge, and it refuses an arm whose reports disagree
  on `without`.

## Verdict rule

Fixed before anyone sees the bench numbers.

Notation: M(arm) and F(arm) are matched and false spots from `progress-trend.py compare`, summed over h21_rp20m_d17 and h23_rp20m_d20 under the real `v10dw.toml`. R(X) = M(main --without X) - M(main), and E(X) = F(main --without X) - F(main).

1. **Read the profile.** Paste the `[spot]`, `[detector]` and `[decode]` keys of the real `v10dw.toml` and `v11dw.toml` into the record. If either sets `station_memory_unlisted_copies >= 2`, add the MAN-621 rungs (`7650c542^`, `7650c542`) to step 6. If either has an allowlist, add the MAN-639 rungs (`f0cb9715^`, `f0cb9715`).
2. **Stage 1.** Decode h21 and h23 with v10dw for three arms: `main`, `main --without turn-recheck` and `main --without split-copies`. That is six decodes. Reuse the `5d49bba8` and `cd0e8c27` reports from the 12-23 v2 A/B run as arms `base` and `live` if they were kept; decode them otherwise.
3. **Has main changed the picture?** Let L = M(base) - M(main). If L <= 2, main has recovered on these slices. Skip to step 5 with no switch.
4. **Which switch recovers?** A switch X recovers when R(X) >= 3 and E(X) <= 1.
   - If neither recovers, go to step 6.
   - If both recover, decode `main --without turn-recheck,split-copies` on h21 and h23. Use both if that arm beats each single switch by at least 3 matched with E <= 1. Otherwise use the single switch with the larger R - E. On a tie, use `split-copies`, the narrower change.
   - **Tune before turning off, for `turn-recheck`.** Build main with `TURN_BOUNDARY_MS = 2000.0` and decode h21 and h23. If it recovers at least R(turn-recheck) - 1 with E <= 1, the candidate is that tune, which keeps MAN-612's fix for 2 s and 3 s answer pauses. Otherwise the candidate is the recheck off by default.
   - **Scope check, for `split-copies`.** Decode h21 and h23 with v11dw for `main` and `main --without split-copies`. If R >= 0 under v11dw, the candidate is disjoint spans off for every profile. If R < 0, the candidate is disjoint spans off only under `repetition_count = "strict"`, since MAN-614 was written for `every_copy`.
   - Confirm the candidate on h22_rp20m_d19, where it must not lose matched spots against main.
5. **Full gate.** Run `ab_gate.sh` on held-out v2 with v10dw for the candidate against `5d49bba8`. For a `--without` candidate, use a wrapper binary that appends the flag. Also run v11dw and the default profile, to refresh the ticket's table.
   - If it passes (at least 259 matched, at most 38 false), the follow-up PR under MAN-755 makes the candidate the default: the Rust default flips, or the tune or the strict-only scope ships. It amends the MAN-612 or MAN-614 record with the B2 numbers. MAN-755 closes on that merge.
   - If matched rises by at least 3 over main with false at or below 38, but stays below 259, ship the candidate the same way. Then file a ticket for the rest with the per-call lists from `compare`, and continue at step 6 for the remainder.
   - Otherwise, drop the candidate and go to step 6.
6. **Attribute on the old range.** Build `fc0ed2b5^`, `fc0ed2b5`, `b4404d07^`, `b4404d07`, `86a263b7^` and `86a263b7`, plus the rungs added in step 1. Decode h21 and h23 with v10dw and compare each pair. The rung that drops M by at least 3 with E <= 1 is the cause.
   - **MAN-633:** accept. It removed level-dependent output, which is a determinism fix. Record the trade.
   - **MAN-621 or MAN-639:** accept if that rung's F fell by at least as much as M ("intended precision trade"). Otherwise file a ticket for that commit.
   - **MAN-612 or MAN-614,** although step 4 found no recovery on main: a later commit interacts with it. File a ticket with both per-call lists.
   - **No rung reaches 3:** the loss is spread across commits. Accept it and record the numbers.
   - An "accept" verdict closes MAN-755 with the record updated and the B2 numbers of main as the new reference.
7. **Baseline.** MAN-748 to MAN-754 use, as their `ab_gate.sh` baseline, the first main build that contains the verdict (the follow-up merge, or this PR's merge for an accept verdict).

The thresholds (3 matched, 1 false on h21 plus h23) follow MAN-633's own
A/B, which moved single 12-minute chunks by up to 3 with no regression
intended, against a combined h21 plus h23 loss of 12. h22 lost only 2 and
serves only as the confirmation slice.

## Follow-up per verdict

| verdict | follow-up | MAN-755 |
|---|---|---|
| main recovered (step 3) | none; record the B2 numbers | closes on the record update |
| a switch or tune passes the gate (step 5) | a PR flips the Rust default, or ships the tune or the strict-only scope, and amends the MAN-612 or MAN-614 record | closes on that merge |
| a switch helps by 3 or more but misses 259 | ship it as above, file a ticket for the rest with the `compare` call lists, continue at step 6 | stays open for the remainder |
| MAN-633 is the cause | accept: a determinism fix | closes on the record update |
| MAN-621 or MAN-639 is the cause | accept if F fell as far as M; otherwise file a ticket for that commit | closes on accept |
| MAN-612 or MAN-614 is the cause only on the old range | file a ticket with both call lists (a later commit interacts) | closes once filed |
| no rung reaches 3 | accept a spread loss, record the numbers | closes on the record update |

**Baseline for MAN-748 to MAN-754.** Their `ab_gate.sh` baseline is the
first main build that contains the verdict: the follow-up merge that
changes a default, or this PR's merge for an accept verdict. Not
`5d49bba8`, and not a main build from before the verdict.

`--without` stays after the verdict. A value is removed in the follow-up
that removes or replaces its behaviour, and later A/B tickets may add
values the same way.

## Outstanding

The procedure is in
[the real-audio runbook](../RUNBOOKS/real-audio-corpus.md#busy-band-recall-ladder-man-755).

- **B1.** Run the ladder above on the bench host and paste its
  `progress-trend.py compare` output here with the verdict it gives.
- **B2.** The ticket's scenario: `bench/tools/ab_gate.sh` on held-out v2
  with v10dw, the main build carrying the verdict against `5d49bba8`, gives
  at least 259 matched and at most 38 false spots, or an "accept" verdict
  under the rule is recorded with its numbers.

| arm | without | h21 matched/false | h23 matched/false | sum | R | E |
|---|---|---|---|---|---|---|
| | | | | | | |
