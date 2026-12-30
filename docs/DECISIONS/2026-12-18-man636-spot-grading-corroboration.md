# MAN-636: a call two independent receivers hear is "corroborated, not in RBN", not a false spot

> **Partly superseded by MAN-731** (2026-12-29-man731-repeat-spots-between-rbn-reports.md): precision and `tp` also count a strict miss between two RBN reports of its call on its frequency; recall and the truth-bin counts stay strict.

Date: 2026-12-18. Ticket
[MAN-636](https://linear.app/hagale/issue/MAN-636): on 2026-12-17 W0RH,
KA3L, KO4LBS and WW9R counted as canonical false spots on both receivers
in the same hours. Two radios agreeing on a call is strong evidence the
station was on the air and RBN missed it, so the false-spot rate
overstated real decode errors. This matters before canonical becomes the
default (Tony, 2026-12-16).

## Decision

`scripts/score-against-rbn.py` (decode-report mode) puts each primary spot
in exactly one of four outcomes, checked in this order:

| Outcome | Rule |
| --- | --- |
| true positive | Strict match against the selected RBN reference: same call, within `--freq-tol-hz` (500 Hz) and `--time-tol-s` (90 s). Unchanged. |
| RBN near | A strict miss whose call is in the supplied CSV within 900 s and 1000 Hz, from any spotter and before the `--spotter`/`--min-spotters` filters. |
| corroborated, not in RBN | A remaining spot whose call an `--also-heard-by` report holds in the same amateur band within 120 s and 1000 Hz. |
| false positive | Everything else. |

`false-spot rate` is false positives over all primary spots; every primary
occurrence counts once and an empty report gives 0.000%. `confirmed
elsewhere` is RBN near plus corroborated. Both evidence windows are
inclusive and fixed: `--freq-tol-hz` and `--time-tol-s` tune the strict
pass only.

Scope (Tony Hagale, 2026-12-18): report both evidence kinds as "confirmed
elsewhere", separately from true false spots. Tony's audit of 125 graded
hours counted 80 canonical false spots, of which 31 were RBN near and 12
heard by both receivers. The recordings and CSV were not available to this
ticket, so these figures are reported context, not reproduced here.

## What stays the same

- Precision, recall, the truth-bin count, the excluded-row count and the
  unmatched truth keys are the strict figures. `score_report`'s `fp` list
  still holds every strict miss, so `scripts/corpus.py` and its floors are
  unchanged.
- `--node-log` (the `manta grade` wrapper), live `rbn_compare`, `spotGrade`
  and the `:7301` stream are untouched. `--node-log` refuses
  `--also-heard-by`.

## Details

- **Independence.** Only the primary's spots are counted. Peer spots form
  an index: one peer observation may support several primary spots, and
  several matching peer spots add no extra credit. A peer that is the
  primary file (symlink and hard-link aliases included) or repeats another
  peer exits 2 before any grade prints. A primary's own repeats never
  corroborate each other.
- **Clocks.** Each peer report brings its own capture start and sample
  rate, so receivers with different start times and rates line up in UTC.
- **Bad peers.** A peer report that cannot be read, is not a decode report,
  has a non-numeric frequency, or has spots but none in an amateur band
  (an audio decode without its dial frequency) exits 2 and names the file.
  A wrong peer fails loudly rather than corroborating nothing.
- **Bands.** The receiver pass requires both frequencies in one amateur
  allocation, edges inclusive, from a copy of
  `crates/manta-server/src/band.rs`. A peer spot 700 Hz below the 20 m edge
  does not corroborate a primary spot 500 Hz above it.
- **Bins.** The strict pass searched kHz bins 0 and ±1. Python's
  half-to-even `round` puts 14,040,500 Hz and 14,041,500 Hz two bins apart,
  so the evidence passes search ±2 bins and then check the real deltas.
  The strict pass keeps its old bins, so strict scores do not move.

## Results on the fixture

`scripts/tests/test_corpus.py::ReceiverEvidenceTests` builds the
ticket's hour: a 122-16 report (12:00 UTC start, 192 kS/s) and an RSP1B
report (12:58 UTC start, 48 kS/s).

| Call | 122-16 spot | Evidence | Outcome |
| --- | --- | --- | --- |
| K1ABC | 14 020.00 kHz, 12:10:00 | RBN 30 s later | true positive |
| KA3L | 14 030.00 kHz, 12:15:00 | RBN 600 s and 400 Hz away | RBN near |
| W0RH | 14 041.25 kHz, 12:59:20 | RSP1B 80 s and 250 Hz away, across the hour | corroborated, not in RBN |
| K9ZZZ | 14 037.00 kHz, 12:20:00 | none | false positive |

Strict precision stays 25.000% and recall 50.000%. The false-spot rate is
25.000% (1 of 4), against 75.000% when every strict miss counted. With the
RSP1B as primary and the 122-16 as peer, W0RH is corroborated and the
false-spot rate is 0.000%.

## Limits

- Two receivers can share a decoder error (the same software, the same
  band conditions, sometimes the same antenna), so a corroborated call is
  evidence the station was on the air, not proof.
- Evidence reaches only as far as the reports and CSV supplied. The
  operator pads the peer reports by two minutes and the CSV by 15 minutes
  around the hour; the runbook says how
  ([real-audio-corpus.md §7](../RUNBOOKS/real-audio-corpus.md)).
- A copied report from the same receiver is not independent. File
  identity catches aliases, not copies.
