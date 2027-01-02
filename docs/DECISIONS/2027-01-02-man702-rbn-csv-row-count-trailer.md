# MAN-702: an RBN CSV that keeps its (N rows) line grades instead of crashing

Date: 2027-01-02. Ticket: MAN-702. Baseline: main `e40ff7a4b53fe026483f7f37261959af14f57adf`. Status: accepted.

## Problem

RBN's daily dump ends with a `(N rows)` line. `csv.DictReader` in `load_rbn_truth` (`scripts/score-against-rbn.py`) reads that line as a row whose `callsign` holds the whole line and whose other fields are `None`. The hourly grade then stopped with `AttributeError: 'NoneType' object has no attribute 'upper'` at `row["dx"].upper()` and exited 1. Grading the 7-spot report of `scripts/tests/test_corpus.py` against `crates/manta-cli/tests/fixtures/rbn_busts/rbn-20261217.csv`, which ends `(48 rows)`, reproduced it. The same file without that line printed the grade. `--spotter` and `--min-spotters` crashed too, because `score_report` loads the CSV a second time without filters. The committed real-data excerpt keeps `(398234 rows)`, and runbook §7 (`docs/RUNBOOKS/real-audio-corpus.md`) did not say to strip it. `manta bench rbn-busts` already skips the line with `is_trailer` (`crates/manta-cli/src/bench_rbn.rs`).

## Decision

1. D1. `load_rbn_truth` skips a row whose `callsign`, trimmed, matches `_RBN_TRAILER`, the pattern `load_rbn_day` already uses to mirror Rust's `is_trailer`. The skip is the first statement of the row loop, before the spotter filter, so the unfiltered second load skips it as well. A CSV with the line now grades exactly as the same CSV without it.
2. D2. Only the trailer is skipped. `(1 row)`, a count that is not all ASCII digits, and a whitespace-only line still reach the row loop and fail as before, as Rust does not treat them as trailers either. The scorer does not skip every row whose `dx` is `None`, because that would hide a truncated data row that should still fail.

The script's docstring and runbook §7 now say the CSV may keep the line and that it is skipped.

## Residual

`scripts/progress-trend.py` reads the same CSV with its own `DictReader` and raises a `TypeError` on the trailer. `scripts/shadow-compare.py` and `manta grade` count the trailer as one extra non-CW row. These are left to the follow-up "The progress trend should score a slice whose RBN CSV keeps RBN's row-count trailer".

## Tests

`BustRateTests.test_grade_reads_a_csv_that_keeps_rbns_row_count_trailer` (`scripts/tests/test_corpus.py`) checks that `load_rbn_truth` returns the same rows and excluded count with and without the `(48 rows)` line, that the grade's stdout matches the trailer-free run with no filter, with `--spotter N1AA` and with `--min-spotters 2`, and that the real-data excerpt grades with exit 0.
