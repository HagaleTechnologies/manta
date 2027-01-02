# MAN-735: the RBN grade scores canonical spots by default

Date: 2027-01-02. Ticket: MAN-735. Baseline: main `e572f7c01cb0824bb1dbc7745bbf0ddd8196fb05`. Status: accepted.

## Problem

W1AW, the ARRL headquarters station, sends scheduled CW bulletins and code practice, including on 21.0675 MHz. On 2026-12-21 at 20Z and 21Z, and on 2026-12-22 at 14Z, the hourly 15 m grades of both field radios (Red Pitaya 122-16 and RSP1B) counted 1–2 W1AW spots an hour as false spots. RBN skimmers never spot these transmissions, so no scorer rule can make them true positives.

manta already leaves W1AW out of canonical (RBN-style) output. MAN-635 (docs/DECISIONS/2026-12-18-man635-w1aw-permissive-only.md) caps every exact `W1AW` CW spot at `permissive`, at every frequency, and merged on 2026-12-19, before the sightings. Telnet, `sh/dx`, the RBN uplink, live `[rbn_compare]` and the default `:7301` stream never carry it. `manta decode --json` still lists it, with `"policyLevel":"permissive"` (docs/CLI-JSON.md).

The false spots came from the grade. `scripts/score-against-rbn.py` scored every spot in a decode report by default, permissive ones included. `--policy canonical` arrived with MAN-680 on 2026-12-22 (`464c492`), after the 2026-12-21 grades, and the default stayed `all`.

## Evidence

Run on `e572f7c` with a synthetic 15 m recording: 48 kS/s centred on 21.050 MHz, W1AW looping `QST QST QST DE W1AW W1AW W1AW AR` at 18 WPM on 21.0675 MHz, and a K5ARH CQ on 21.030 MHz.

- `manta decode --json` reported K5ARH `cq` `canonical` and W1AW `de` `permissive`. The observation file recorded W1AW `withheld`/`repetition` three times, then `withheld`/`w1aw` once, and never `spotted`. The ticket's canonical scenario already holds.
- With an RBN CSV that holds only K5ARH, the default grade printed `manta spots: 2`, `false positives: 1` and listed W1AW as a sample false positive. `--policy canonical` printed `manta spots: 1` and `false positives: 0`.
- The same bulletin words with K5ARH in place of W1AW were spotted `canonical`. A bulletin self-identifies with `DE W1AW`, and the code-practice preamble (`VVV VVV CQ CQ CQ DE W1AW`) decodes as W1AW `cq`. A rule on the frame cannot separate a bulletin from an ordinary call.
- The original field recordings and the off-repo hourly driver were not available, so the 2026-12-21 and 2026-12-22 hours were not re-graded.

## Decision

1. D1. No admission change. A CQ/TEST/DE frame requirement would not stop bulletins, because they carry `DE W1AW`, and it would drop real spots. MAN-635 rejected a schedule denylist, and its all-frequency rule already covers 21.0675 MHz.
2. D2. The scorer's command line scores canonical spots by default. When `--policy` is absent, `main()` uses `canonical`: spots whose `policyLevel` is `permissive` count in neither matched nor false, and a spot with no `policyLevel` counts as canonical. An RBN grade scores what an RBN-style output sends, the same population MAN-643's bust rate counts. `--policy all` reproduces a grade made before MAN-735, apart from the header line below. `score_report()` keeps `policy="all"` as its default, so the callers that import it (`scripts/corpus.py`, `scripts/progress-trend.py`, `scripts/ensemble.py`) keep their numbers. The nightly trend history stays comparable, for the reason MAN-731 keeps `progress-trend.py` on the strict rule: a scoring change mid-history would read as a decoder change.
3. D3. Every decode-report grade prints `policy:` after `min_spotters:`: `policy: canonical` by default, `policy: all` with `--policy all`. An old grade and a new one are told apart by their header, following PR #161's rule that the header states every resolved filter.
4. D4. No new daemon test. Routing depends only on `policyLevel`, and `man635_canonical_outputs_omit_w1aw` and `man635_permissive_json_keeps_w1aw` (`crates/manta-cli/tests/live_state_acceptance.rs`) already cover it. The new tests prove that a 15 m bulletin gets that level.

This partly supersedes MAN-731's record (docs/DECISIONS/2026-12-29-man731-repeat-spots-between-rbn-reports.md), which says `policy:` prints only when not `all`.

## What changes in a grade

| Line | Before | After |
|---|---|---|
| `policy:` | Printed only with `--policy canonical` | Always printed |
| `manta spots:` | Every spot in the report | Spots that are not `permissive` |
| true and false positives, false-spot rate, precision, RBN near, corroborated | Over every spot | Over the scored spots |
| recall, false negatives | A truth bin counts as found when any spot matched it | A truth bin counts as found only when a scored spot matched it |
| truth bins, bust rate | Unchanged | Unchanged. The bust rate already counted only canonical CW CQ spots. |

With default settings only an exact `W1AW` call is `permissive` in a single-setting decode, and RBN never reports W1AW, so recall does not move there. With `[spot] misread_hold` on (MAN-673, default off), a probable misread is `permissive` too, and an agreement ensemble's single-member calls are `permissive` (MAN-729). A truth bin that only such a spot matched becomes a false negative in the default grade, because a canonical output never sent that spot. `--policy all` gives the old recall.

## Not in scope

Other bulletin or code-practice stations, portable `W1AW/n` calls, FT8/FT4 and relayed spots keep MAN-635's treatment; an extension needs field evidence. The node-log path (`manta grade`) reads the canonical `:7301` archive and is unchanged. The off-repo hourly driver picks up the new default when its tools checkout updates, with no new flag.

## Tests

- `man735_bulletin_frame_caps_w1aw_not_other_calls` (`crates/manta-spot/src/validator.rs`): the bulletin frame on 21.0675 MHz gives W1AW one `permissive` `de` spot, one `withheld`/`w1aw` decision and no `spotted`; the same frame from K5ARH is spotted `canonical`.
- `a_15m_w1aw_bulletin_spots_only_at_permissive` (`crates/manta-cli/tests/man735_w1aw_bulletin.rs`): the real `manta decode` on the 60 s 15 m recording above.
- `ScorePolicyTests.test_the_cli_scores_canonical_spots_by_default` (`scripts/tests/test_ensemble_tools.py`): the default grade prints `policy: canonical`, `manta spots: 1`, `false positives: 0`; `--policy all` prints `policy: all`, `manta spots: 2`, `false positives: 1` and lists W1AW.
- `scripts/tests/test_corpus.py`: five exact-output expectations gain the `policy: canonical` line.
