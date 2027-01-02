# MAN-731: a repeat spot between two RBN reports of its call on its frequency is a true positive

> **Partly superseded by MAN-735** (2027-01-02-man735-rbn-grade-scores-canonical-spots.md): the grade scores canonical spots by default and always prints `policy:`.

Date: 2026-12-29. Ticket
[MAN-731](https://linear.app/hagale/issue/MAN-731): the hourly grade
credited a manta spot only when an RBN row of the same call lay within
500 Hz and 90 s of it. RBN skimmers report a CQing station about every 10
minutes, so manta's correct repeat spots between those reports counted
against precision. On 2026-12-20 W5ESE called CQ on 7060.0 kHz for an hour,
K5TR and N5RZ reported it, and the grade counted 9 of manta's spots of it
as misses in one hour.

## Decision

`scripts/score-against-rbn.py` (decode-report mode) now sorts each primary
spot into one of these outcomes, checked in this order:

| Outcome | Rule |
| --- | --- |
| true positive (strict) | Same call in the selected RBN reference within `--freq-tol-hz` (500 Hz) and `--time-tol-s` (90 s). Unchanged. |
| true positive (between RBN reports on its frequency) | A strict miss where the selected reference has a row of the call within 500 Hz of the spot at or before it and another at or after it, each at most `--bracket-s` (900 s) away, and no row of the call in the CSV, from any spotter, lies more than 500 Hz from the spot between those two rows. New. |
| RBN near | A remaining miss whose call is in the CSV within 900 s and 1000 Hz, from any spotter. Unchanged (MAN-636). |
| corroborated, not in RBN | A remaining spot an `--also-heard-by` report holds in the same band within 120 s and 1000 Hz. Unchanged (MAN-636). |
| false positive | Everything else. |

`true positives:` counts both kinds, and a new line under it,
`  between RBN reports on its frequency: N`, counts the second kind. It is
printed in every decode-report grade, zero included. Precision is all true
positives over manta spots. `--bracket-s` defaults to 900 s, must be finite
and >= 0, and `--bracket-s 0` reproduces the old grade. The header prints
`bracket_s:` only when the value is not 900, as `policy:` is printed only
when not `all`.

The PR #144 guard holds. A station that has left a frequency lends no
credit there: an RBN report of the call on another frequency between the
two endpoints blocks the credit.

Scope (Tony Hagale, 2026-12-22): W1AW's scheduled CW bulletins on
21.0675 MHz are "a related case, not a scorer bug", and go to a separate
ticket if they keep recurring. This ticket does not handle them. The
bracket cannot credit them anyway, because RBN never reports them.

## What stays the same

- Recall, `fn_keys`, the truth-bin count (`RBN truth unique call+kHz bins
  in window`) and the excluded-row count come only from the strict pass.
  Recall still means: did manta spot what RBN heard, when RBN heard it.
- The RBN-near window (900 s, 1000 Hz) and the receiver window (120 s,
  1000 Hz) are unchanged.
- At default settings the printed `false positives:` line and
  `false-spot rate:` do not move. Every bracketed spot has endpoints within
  900 s and 500 Hz in the selected reference, which is inside the RBN-near
  pass's 900 s, 1000 Hz, unfiltered rows. Without the bracket, every such
  spot would have been RBN near, not false. The bracket moves spots from
  `RBN near` to `true positives`.
- `match()` is unchanged, so `scripts/confidence-separation.py` and
  `scripts/shadow-compare.py` grade as before.
- `--node-log` (the `manta grade` wrapper), live `[rbn_compare]`,
  `spotGrade` and `:7301` are untouched. `--node-log` refuses
  `--bracket-s`.
- The nightly progress trend (`scripts/progress-trend.py`, `nightly` and
  `compare`) stays on the strict 90 s rule: `score_entry` passes
  `bracket_s=0`. Its history and held-out anchor were recorded under the
  strict rule, and a rule change mid-history would read as a decoder gain
  of several percent, trigger the held-out check on a scoring change and
  move the anchor.

## Details

- **Endpoints.** Endpoints are rows of the selected reference, after
  `--spotter` and `--min-spotters`, searched in the strict pass's kHz bins
  (0 and ±1) and within `--freq-tol-hz` of the spot. The two endpoints may
  come from different spotters, as in the W5ESE example. Because the bins
  and tolerance are the strict pass's, every bracketed spot would also be a
  strict match at `--time-tol-s` equal to `--bracket-s`: the bracket's
  credit is a subset of a plain wider window's.
- **The frequency-change guard.** "Between" runs from the latest earlier
  endpoint to the earliest later endpoint, both inclusive. A row of the
  same call more than `--freq-tol-hz` from the spot in that span blocks the
  credit, read from every plausible-call row of the CSV before the spotter
  filters (the rows the RBN-near pass reads). Under `--spotter K5TR` a move
  seen only by N5RZ still blocks it. Checking the nearest pair is enough:
  any wider pair's span contains it. Inclusive ends make an off-frequency
  report at the same second as an endpoint block the credit. A row in
  another band counts as another frequency.
- **Skimmer spread.** In the committed RBN excerpt
  `crates/manta-cli/tests/fixtures/rbn_busts/rbn-20261217-excerpt.csv`
  (254 rows, 9,396 same-call row pairs within 60 s), the largest frequency
  disagreement between spotters was 130 Hz, and no pair differed by more
  than 200 Hz. The 500 Hz threshold does not fire on skimmer disagreement
  alone.
- **The result dict.** `score_report` returns a new `bracketed` list:
  copies of the bracketed spots with `rbn_before` and `rbn_after` (the
  bracketing RBN times). `tp` holds the report's own spot dicts in report
  order, strict and bracketed interleaved, and `fp` leaves the bracketed
  spots out, so `len(tp) + len(fp)` is still the spot count. With samples
  on, `--- sample true positives between RBN reports (up to N) ---` follows
  the true-positive sample, each row ending `  RBN HH:MM:SSZ and
  HH:MM:SSZ` so an auditor can check it against the CSV.
- **Other callers.** `scripts/corpus.py` and `scripts/ensemble.py` take
  the new default. Each compares settings or decodes graded in the same run
  under one rule, so the change is uniform within a verdict. Corpus floors
  on precision can only pass more often; recall does not move.

## Results on the fixture

`scripts/tests/test_corpus.py::BracketTests` builds the ticket's hour
(2026-12-20 20:00 UTC, 192 kS/s). RBN: W5ESE on 7060.0 kHz at 20:01 (K5TR),
7060.1 at 20:11 (N5RZ) and 7060.0 at 20:21 (K5TR); K1ABC on 14025.0 at
20:01 and 14040.0 at 20:15; N4RV on 7021.0 at 20:30. manta: W5ESE on
7060.0 at 20:01:30, 20:06 and 20:16; K1ABC on 14025.0 at 20:10; N4RV on
7021.0 at 20:30:20; K9ZZZ on 7037.0 at 20:20, heard by nobody.

| Rule | True positives | Precision | Recall |
| --- | --- | --- | --- |
| strict (`--bracket-s 0`) | 2 of 6 | 33.333% | 50.000% |
| bracket (default) | 4 of 6 | 66.667% | 50.000% |
| plain `--time-tol-s 900 --bracket-s 0` | 5 of 6 | 83.333% | 75.000% |

The bracket credits the two W5ESE spots between reports and keeps K1ABC,
on the frequency it had left, as RBN near. The plain 900 s window credits
K1ABC and raises recall, the two things the ticket rules out.

## Reported measurements

The ticket's figures on the 122-16 corpus (v10dw profile, every graded
hour). The bench recordings and their RBN CSVs are not in the repository,
so these are reported context, not reproduced here.

| Day | False at 90 s | False if RBN heard the call within 15 min | Precision now | Precision corrected |
| --- | --- | --- | --- | --- |
| 2026-12-19 | 202 | 123 | 96.5% | 97.9% |
| 2026-12-20 | 204 | 112 | 96.9% | 98.3% |

The "within 15 min" column is a plain 900 s tolerance, an upper bound. The
bracket should land between the two columns.

## Limits

- Sparse RBN rows show continuity, not proof. A station can leave and
  return between two reports without RBN seeing it.
- Brackets reach only as far as the CSV supplied. Pad it 15 minutes either
  side of the hour, as the runbook already asks
  ([real-audio-corpus.md §7](../RUNBOOKS/real-audio-corpus.md)), or a spot
  near the hour edge loses its later or earlier endpoint.
- A `--bracket-s` above 900 can credit spots the RBN-near pass would not
  have reached, and so move spots out of `false_spots`.

## Follow-ups

- Regrade the bench `grades.log` on the analysis host. For each graded
  122-16 chunk of 2026-12-19 and 2026-12-20, grade
  `dec/<chunk>.v10dw.clip.json` against `dec/<chunk>.rbn.csv` once with
  `--bracket-s 0` and once with the default. `RBN truth unique call+kHz
  bins in window` minus `false negatives` must be equal in the two runs;
  any difference is a bug. Then replace the canonical-mode grades that feed
  the go-live decision with the default run's figures.
- Move the nightly trend to the bracket rule only with a new trend file.
