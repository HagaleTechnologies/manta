# MAN-673: a probable misread of a known active call is held back from canonical output (`[spot] misread_hold`)

Date: 2026-12-22. Ticket: MAN-673. Related: MAN-635 (W1AW at
`permissive`, the route this reuses), MAN-642 (bust distance), MAN-684
(known-call copies, the graded hours), MAN-610 (policy levels), MAN-624
(below-bar first copies), MAN-636 (RBN-near and corroborated exclusions).

**Status:** accepted. `[spot] misread_hold` is off by default. The grading
on the 12-17 to 12-19 hours is outstanding; the default flips, in a
follow-up, only when `scripts/ensemble.py paired` passes on them.

## Problem

Most false spots are near-miss misreads of a real call on the air at that
frequency: K9JBX next to K9JB, one extra or wrong letter. The validator
already has `[spot] bust_suppression` (MAN-642), but it looks back only
300 s, ignores list membership, confidence and repeat count, and blocks a
clean call repeated three times when it is one edit from a nearby spot.
The ticket asks for a check against what is known to exist and how
plausible it is right now, that catches misreads without dropping real
stations.

## Reproduction

A scratch test drove the `Validator` with decoder events: fixture
MASTER.SCP `K9JB`, `W5ZZ`; K9JB copied cleanly in two CQs at 14 025 000 Hz
and spotted canonically; then K9JBX at 0.40 character confidence on new
tracks at the same frequency ("-" is no spot):

| K9JBX scene | default | `bust_suppression` | `every_copy` | `every_copy` + bust |
|---|---|---|---|---|
| one CQ `CQ DE K9JBX K`, 60 s after K9JB | - (`repetition`) | - (`repetition`) | - (`repetition`) | - (`repetition`) |
| one CQ with a doubled call, 60 s after | - (`repetition`) | - | canonical | - (`bust`) |
| one CQ with a doubled call, 900 s after | - | - | canonical | canonical |
| two CQs 30 s apart, 60 s after | canonical | - (`bust`) | canonical | - (`bust`) |
| two CQs 30 s apart, 900 s after | canonical | canonical | canonical | canonical |

The misread reaches canonical output from one transmission under
`every_copy` and from two under the default; bust suppression catches it
only inside 300 s.

W5ZZZ, three clean (0.95) CQs on one track:

| W5ZZZ scene | default | `bust_suppression` |
|---|---|---|
| 40 s apart, no W5ZZ | canonical at the 2nd copy | canonical |
| 40 s apart, W5ZZ spotted 20 s earlier on the frequency | canonical | - (`bust` on every copy, even at 3 copies) |
| 120 s apart (each copy alone in the 90 s gate window) | - (`repetition`) | - (`repetition`) |

Character confidence of `CQ CQ DE K9JB K9JB K` keyed at 20 WPM and decoded
with the default config (seed 1; seed 2 agreed within 0.05):

| SNR (2500 Hz) | K9JB character confidences | word geometric mean |
|---|---|---|
| +3 dB | 0.30, 0.30, 0.30, 0.30 | 0.30 |
| +9 dB | 0.57, 0.30, 0.53, 0.53 / 0.54, 0.55, 0.56, 0.43 | 0.47 / 0.52 |
| +15 dB | 0.85, 0.50, 0.83, 0.83 / 0.84, 0.85, 0.82, 0.82 | 0.74 / 0.83 |
| +25 dB | 1.00, 0.94, 1.00, 1.00 | 0.98 |

Confidence follows SNR and floors at 0.30 (as MAN-684 D2 and MAN-639
found), so it cannot be the main test.

## Decisions

- **D1. A level cap, not a withhold.** A probable misread that would
  otherwise publish is admitted at `permissive` (as MAN-635 does for W1AW)
  and decided once as `withheld`/`misread`, with `rival` naming the active
  call and its support on the candidate's track (0 when it has none
  there). Canonical outputs (telnet, RBN uplink, PSKReporter, the default
  JSON stream) omit it; permissive outputs (CLI JSON, local WSJT-X, a
  `json_spot_policy = "permissive"` stream) keep it. W1AW keeps
  precedence: a W1AW spot is decided `w1aw`.
- **D2. Where it runs.** After bust suppression and before the stale guard
  and dedupe, on the ordinary, refinement (MAN-208) and fused (MAN-200)
  paths. The level is capped before dedupe, so dedupe stores it at
  `permissive` and a later canonical copy promotes once (MAN-610 D3). A
  spot held for a callsign lookup (MAN-318) keeps its mark when released.
  A candidate below the repetition bar keeps its `repetition` decision: no
  level publishes a below-bar copy until MAN-624.
- **D3. Who is held.** A non-allowlisted, non-beacon candidate C when:
  1. C is unknown: not on the validator's current MASTER.SCP, not an
     active-calls entry while entries are in effect, and not spotted at
     `canonical` by this node within the last 3600 s at any frequency;
  2. a rival R exists: R differs from C, is one edit away
     (`variant::levenshtein`, MAN-642 D2's bust distance), and is active
     within 100 Hz of C: a `canonical` spot by this node at or before C's
     sample time and no more than 3600 s before it (earliest first), else
     an active-calls entry while in effect (nearest frequency first, then
     file order);
  3. C's evidence is weak: fewer than 3 separate copies (the gate's
     message-distinct `reps`) and the differing character copied below
     0.80 confidence.
  List membership exempts C but is not required of R: an R this node or
  RBN already validated is stronger evidence than membership.
- **D4. The differing character.** Equal lengths: the first index where C
  and R differ. C one longer: the first index where C differs from R or R
  ends. C one shorter (a dropped character): no character, so the copy is
  weak. When the confidences do not line up one per character of C (a
  resegmented or trailer-split call), the word's geometric mean stands in.
  0.80 is roughly a +15 dB copy, so only strong, clear copies are released
  by it.
- **D5. Recency is sample time.** The window is one hour of `sample_ts`.
  Active-calls entries describe the hour before the run and are in effect
  while `sample_ts` is within the first 3600 s, then expire. The validator
  has no wall clock (SPEC-decode-core §6 rule 2) and file input stays
  byte-identical.
- **D6. Never block a clean repeated call.** Three separate copies always
  release. A held call is never dropped, only kept off canonical output. A
  held misread is recorded in neither the bust ledger nor the activity
  ledger, so it cannot suppress or shadow another call. `bust_suppression`
  keeps its meaning (follow-up below).
- **D7. Sources.** MASTER.SCP (bundled, `scp_path`, `--scp`, refreshed or
  cached) is the known-call list; this node's canonical spots and the
  optional `[spot] active_calls_path` file are the activity. Nothing new
  is bundled: the bundled SCP's terms are recorded in
  `crates/manta-spot/data/SOURCES.md`; LoTW's activity list and RBN's data
  terms were not verified, and the active-calls file is the operator's own
  download.
- **D8. Default off.** Canonical output feeds the RBN uplink and the
  ticket's own measure is the graded hours, which cannot run in CI.
- **D9. The startup line.** With the key on, `run` and `decode` print one
  `known calls:` line after the lists are chosen, naming the MASTER.SCP
  copy (built in, cache, file, pinned) with its snapshot date and age in
  days, and the active-calls file with its entry count, skipped lines and
  age in minutes. Offline, `run` starts from the cached MASTER.SCP
  (MAN-316) and the line names that copy and its age. Nothing changes in
  the `lists:` line.
- **D10. Scope of scenario 2.** Three clean transmissions 40 s apart spot.
  Three copies more than 90 s apart do not spot today with or without
  this rule; that is the repetition window (MAN-684), unchanged here.
- **D11. Ensemble members** inherit the main config's `misread_hold` and
  active calls, as they do lists and reference tables.
- **D12. The gate tool.** `scripts/ensemble.py paired` is the grading
  verdict: summed false spots must strictly fall and summed matched spots
  move no more than 2% of the base either way.

Constants (`crates/manta-spot/src/memory.rs`): `MISREAD_WINDOW_SECONDS =
3600`, `MISREAD_MAX_HZ = 100`, `MISREAD_RELEASE_REPS = 3`,
`MISREAD_CLEAR_CONFIDENCE = 0.80`. Both boundaries (100 Hz, 3600 s) are
inclusive.

## Configuration

```toml
[spot]
misread_hold = true
# Calls heard active in the hour before the run, one "CALL FREQ_KHZ" per line.
active_calls_path = "active-calls.txt"
```

`MANTA_SPOT_MISREAD_HOLD` and `MANTA_SPOT_ACTIVE_CALLS_PATH` set them for
live commands. Both are restart-only. `active_calls_path` is read only
with `misread_hold` on; a missing file supplies no activity, any other
read error stops startup.

## Owner procedure (graded hours)

For each graded hour H from 2026-12-17 to 2026-12-19 (the hours MAN-684
grades, recordings and RBN daily dumps on the bench host), and for each
profile BASE (`bench/cfg/v10dw.toml`, `bench/cfg/v11dw.toml`, an empty
config):

```sh
cargo build --release --locked -p manta-cli
awk -F, -v from="<H minus 1 h>" -v to="<H>" \
  'NR>1 && $13=="CW" && ($9=="CQ"||$9=="DX") && $11>=from && $11<to {print $6, $4}' \
  <rbn-day>.csv > active-<H>.txt
# CAND = BASE + [spot] misread_hold = true, active_calls_path = "active-<H>.txt"
manta decode <H>.cf32 --json --config BASE --observations base-<H>.obs.jsonl > base-<H>.json
manta decode <H>.cf32 --json --config CAND --observations cand-<H>.obs.jsonl > cand-<H>.json
python3 scripts/ensemble.py paired graded-hours.json
```

The activity file must come from the hour before H, never from H itself,
or the grade would use its own answer. Also run CAND without
`active_calls_path` to separate the two activity sources. Pass is the
ticket's rule as the tool computes it: summed false spots strictly fall
and summed matched spots move no more than 2%. List each call CAND holds
that BASE spotted, with its rival, from `cand-<H>.obs.jsonl`'s `misread`
records. The table goes in a follow-up record.

## Follow-ups

- Feed `[rbn_compare]`'s live RBN feed into the validator as activity.
- Carry the mark on the spot itself (`misreadOf` in CLI JSON and on the
  `:7301` stream).
- `bust_suppression` blocks a clean call repeated three times when it is
  one edit from a nearby spot; changing that needs its own grading.
- Flip `misread_hold` on by default, with a CHANGELOG `### Decoder output`
  entry, when the paired gate passes.
- The release count is the repetition gate's own `reps`. Under the default
  `repetition_count = "strict"` that is separate transmissions; under
  `"every_copy"` every copy counts, so one low-confidence transmission
  sending a misread three times (`DE K9JBX K9JBX K9JBX K`) is released.
  Counting transmissions for the hold whatever `repetition_count` says is a
  follow-up if the graded hours show `every_copy` misreads.
