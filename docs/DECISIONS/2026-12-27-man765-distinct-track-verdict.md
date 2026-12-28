# MAN-765: a diagnostic switch for the distinct-track rule and a pre-registered keep-or-restore verdict

Date: 2026-12-27. Ticket: MAN-765. Baseline: main `2bfb9a3`. Status:
accepted. The switch ships on by default (no decoder output change); the
verdict waits on the bench run under [Outstanding](#outstanding). The
default change it picks ships in a follow-up PR under MAN-765, as MAN-764
followed [MAN-755](2026-12-23-man755-busy-band-recall-ladder.md).

## Problem

MAN-621 (`7650c542`) made an unlisted call's station-memory confirmations
count once per track instead of once per separate transmission. The
MAN-755 bench verdict measured that rung on the old range against its
parent: on h21_rp20m_d17 plus h23_rp20m_d20 with the real v10dw
(`station_memory_unlisted_copies = 3`) it cost 4 RBN-matched spots
(99 to 95) and removed no false spot (2 to 2). MAN-755 step 6 accepts a
loss only when false spots fall at least as much as matches fall, so it
filed this ticket. The 0.1.0 known-issue list already carries the loss
(`CHANGELOG.md`).

Main has since moved: the MAN-764 record gives main's numbers on the same
two slices under `progress-trend.py compare` as 98 / 3 before MAN-764 and
108 / 3 after. Absolute 99 / 2 from the ticket cannot be a gate on main,
because unrelated commits moved both numbers.

The ticket allows two ways to close, and the research found they pull
against each other. At `station_memory_unlisted_copies = 3`, the spots the
rule withholds are almost exactly the spots MAN-621's own scenario 1 says
to withhold: all earlier self-IDs on one other track. Of 43,012 lost
decisions in a 200,000-case random differential test at copies = 3,
43,006 had that shape and 6 had an overlap shape. No refinement of
"distinct tracks" can keep MAN-621 scenario 1 and also recover those
calls, unless it uses information the count does not have (signal
quality, timing). So the choice is a measurement, not a code fix: keep
the rule if the full held-out corpus shows it removes at least as many
false spots as it costs matches, otherwise restore the pre-MAN-621 count
as the default. The corpus, the RBN files and the real `v10dw.toml` exist
only on the bench host, so this PR ships the measuring switch and fixes
the verdict before anyone sees the bench numbers.

## Evidence before the bench run

The plan phase patched main with exactly this design and replayed probe
schedules through `memory_validator(false).with_station_memory(600)
.with_station_memory_unlisted_copies(copies)`, tracks 10 Hz apart
(`cargo test -p manta-spot --lib --locked probe_man765 -- --nocapture`,
each worktree with its own `CARGO_TARGET_DIR` because a shared one
silently reuses one test binary across worktrees):

| Probe (copies = 3 unless noted) | switch on (main) | switch off (parent `7650c54^`) |
| --- | --- | --- |
| P1 T1@0, T1@180, T2@300 (MAN-621 scenario 1) | withheld | T2 spotted, `StationMemory` |
| P3 T1@0, T2@120, T1@240, T2@360, T1@480, T2@600 | never spotted | spotted at T2@360 |
| P4 T1@0, T2@120, T3@240 | T3 spotted | T3 spotted |
| P5 five self-IDs on T1 only | never spotted | never spotted |
| P7 copies = 2: T1@0, T2@120 | T2 spotted | T2 spotted |
| P8 copies = 4: T1@0, T1@120, T2@240, T2@360, T3@480 | T3 withheld | T3 spotted |
| P9 T1@0, T2@120, T2@240, T1@360 | never spotted | T1@360 spotted |
| L1/L2 listed arm, copies = 3 / 0 | spotted | spotted (same) |

"Off" equals the parent's column on every schedule and "on" equals
main's; the listed arm is the same both ways. With the switch at its
default, every existing `manta-spot` test and golden passed unedited.

The research's differential test (fixed-seed random schedules, a
brute-force exact oracle) adds: the bounded search in
`count_distinct_disjoint` returned the exact maximum in all 203,000
cases, so the loss is the rule's meaning, not a search bug; and the
current count is never larger than the old count, so the rule can only
withhold. No evidence anywhere in the repository shows the rule removing
a false spot: MAN-621's record lists its live-RBN grading as outstanding,
and the MAN-755 bench shows false spots at 2 and 2 across the rung.

`git fetch --refetch origin main` repaired the clone when old blobs were
missing; an implementer who needs `7650c542` should run it first.

## Decision

- **D1. Measure on main with a switch. Do not revert and do not change a
  default in this PR.** The only measurement of the rule is the MAN-755
  rung pair on the old range. Main differs from that range by dozens of
  output-changing commits, including MAN-764, which recovered 10 matched
  spots on these same slices. The switch measures "main minus the rule"
  on the build that would ship, and its "off" is the parent's own line of
  code (`disjoint_count` over the same filter), proven equal on nine
  schedules. This follows MAN-755 D1 and MAN-825 D1.
- **D2. Read the ticket's numbers against the build without the rule.**
  99 / 2 is what `7650c54^`, the old-range build without the rule, scored.
  Main scored 108 / 3 on the same slices after MAN-764 (`compare`). The
  3rd false spot appeared between the old range and main, and the rule's
  own rung did not add it (2 to 2). On main, "at least 99 matched, at
  most 2 false" therefore means "at least as many matched as
  `main --without distinct-tracks`, and no more false". Absolute 99 / 2
  cannot be a gate on main, because unrelated commits moved both numbers.
- **D3. Exact comparisons on one build, not MAN-755's 3-spot threshold.**
  MAN-755's thresholds absorbed movement between different builds. Here
  both arms are the same binary, decode is deterministic (AGENTS.md), and
  every difference comes from the rule or its effect on later dedupe,
  bust and misread state. The ticket's own scenario is exact ("at least
  99").
- **D4. The keep-or-restore criterion is MAN-755 step 6's, applied on the
  full held-out v2 corpus.** The rule stays when the false spots it
  removes are at least the matched spots it costs (G ≥ R). The ticket
  requires evidence that the rule removes false spots somewhere before
  the loss is accepted, and G ≥ R > 0 is that evidence. If the rule costs
  nothing net on the corpus (R ≤ 0), there is no loss to accept.
- **D5. No `station_memory_unlisted_copies = 2` arm.** Under either
  count, copies = 2 means one earlier self-ID on another track. That is
  the "memory without the MASTER.SCP gate" setting the 2026-12-16 record
  measured on B2 at +10 true and +12 false spots, from systematic
  garbles. It would cost 66 more full-corpus decodes to re-measure a
  setting already known to admit garbles. This departs from the
  research's D4 step 4.
- **D6. Both real profiles decide.** Both set
  `station_memory_unlisted_copies = 3` (ticket), and a default change
  affects both. Step 0 checks that, and a profile that does not set it
  (or sets it to 2 or less) drops out, because the two counts agree
  there.
- **D7. Restore means the parent's count, nothing in between.** The
  parent's count already needs at least two distinct tracks, the current
  one and one other, so one track's repeated garble cannot confirm itself
  under either count. A rule between the two (spacing, confidence or SNR
  of same-track repeats) needs the lost calls' timing, which no cloud
  phase can read. That is a new ticket if the record's per-call lists
  suggest one, and is not part of this verdict.
- **D8. Names, order and placement.** The value is `distinct-tracks`,
  appended after `final-element` so MAN-825's order stays valid. The
  switch is a `Validator` field with `with_distinct_tracks`, set from a
  `PipelineConfig.distinct_tracks` field (Rust-only, default `true`). The
  count is a second `StationMemory` method, `prior_transmissions`, so
  `prior_occurrences` and its tests stay unedited. The validator chooses
  between the two methods in `station_memory_confirms`.

## Verdict rule

Fixed before anyone sees the bench numbers.

**Inputs.** Held-out corpus v2, its RBN references, the real `v10dw.toml`
and `v11dw.toml`, and `scripts/progress-trend.py compare` (MAN-676's
strict rule). Record `manta --version` of the build used and the path of
each input.

**Notation.** `main` is the first main build that carries this PR.
`main-dt` is the same binary with `--without distinct-tracks`. M(arm) and
F(arm) are `compare`'s Matched and False summed over the slices a step
names. R = M(main-dt) − M(main) is the matched spots the rule costs.
G = F(main-dt) − F(main) is the false spots the rule removes. A profile
is *affected* when it sets `station_memory_s > 0` and
`station_memory_unlisted_copies >= 3`.

0. **Profiles.** Paste the `[spot]` keys `station_memory_s` and
   `station_memory_unlisted_copies` of the real `v10dw.toml` and
   `v11dw.toml` into the record. If neither profile is affected, the rule
   cannot change a spot under them. Record that and close MAN-765.
1. **The ticket's slices.** Decode h21_rp20m_d17 and h23_rp20m_d20 with
   v10dw for `main` and `main-dt` (four decodes; use v11dw if v10dw is
   not affected) and run `compare`. If R ≤ 0 and G ≥ 0, the ticket's
   scenario holds on main (D2): record the numbers and the per-call
   lists, and close MAN-765 with no default change. Otherwise go to
   step 2.
2. **The full held-out v2 corpus.** Decode all 33 held-out v2 slices for
   `main` and `main-dt` with each affected profile, and run `compare`
   once per profile. Reuse `main` reports of the same build if the bench
   kept them. A report is reusable only when its build ID matches.
   - If G ≥ R for every affected profile, **accept**: the rule stays as
     the default. Record both profiles' M, F, R, G and the per-call
     lists. MAN-765 closes on the record update.
   - Otherwise **restore**: go to step 3.
3. **Restore.** A follow-up PR under MAN-765 makes the parent's count the
   default, as in the table below. MAN-765 closes on its merge, once B2
   holds on the bench.

In every outcome, paste `compare`'s full output for each step run,
including "Calls whose matched count differs".

## Follow-up per verdict

| outcome | change | MAN-765 |
|---|---|---|
| step 0: no affected profile | none; the record says why | closes on the record update |
| step 1: main already holds the scenario | none; record M, F, R, G and the call lists | closes on the record update |
| step 2: accept | none; the rule and `--without distinct-tracks` stay; record both profiles' numbers | closes on the record update |
| step 3: restore | follow-up PR, below | closes on merge once B2 holds |

The restore follow-up PR:

- `Validator::new` and `PipelineConfig::default()` set
  `distinct_tracks = false`. The Rust bool and `with_distinct_tracks`
  stay.
- It removes `distinct-tracks` from `manta decode --without` and from the
  docs that list the values (MAN-755's rule: a value goes with the
  follow-up that removes or replaces its behaviour).
- MAN-621's validator tests (`validator.rs`'s
  `an_unlisted_call_needs_its_configured_number_of_tracks` and
  `an_unlisted_call_heard_on_two_tracks_does_not_meet_three`) set
  `with_distinct_tracks(true)`, and this PR's AC3-AC5 tests read their
  default and off cases the other way round. The memory tests of
  `prior_occurrences` are unchanged.
- The text of `with_station_memory_unlisted_copies`,
  `PipelineConfig.station_memory_unlisted_copies`, the `docs/CONFIG.md`
  row, the SPEC §9 `[spot]` comment and the `memory.rs` module doc changes
  from "distinct tracks" to "separate transmissions, on at least one
  track besides the current one".
- `CHANGELOG.md` gets a `### Decoder output` entry with the step 1 and
  step 2 numbers.
- The MAN-765 record's `Outstanding` gets the outcome and says it
  supersedes MAN-621's decision.
- B2 for this PR: its build's reports on h21 and h23 have the same
  `spots` as its parent decoded with `--without distinct-tracks`.

## Outstanding

The bench run (B1) fills this table; the runbook's
"Distinct-track verdict (MAN-765)" section holds the commands.

| step | profile | slices | main M/F | main-dt M/F | R | G | verdict |
|---|---|---|---|---|---|---|---|
