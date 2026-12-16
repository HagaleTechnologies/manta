# MAN-616: activity words (CWT, POTA, SKCC, ...) are CQ fillers, so their CQers are spotted

Date: 2026-12-16. Ticket: MAN-616.

**Status:** accepted. On by default (no config key): the change only stops
an activity word being taken as a call.

## Problem

`CQ CWT N3QE` framed `CWT` as the CQer (it then failed grammar) and left
`N3QE` unframed, so it was never a candidate. MAN-201 listed POTA, SOTA,
CWT, SST and MST fillers as not done. When the decoder fused the words
(`CWTN3QE`), the fused word passed the callsign grammar and, with
re-segmentation on, was spotted as a false call. On the 2026-12-16 20 m
Red Pitaya recording a CWops CWT session (19:00Z) produced 1,937 such
withheld `CWT` occurrences in 38 minutes.

## Decision

- `context::CQ_FILLER` gains `CWT|SST|MST|POTA|SOTA|WWFF|SKCC`. None
  contains a digit, so the invariant that no filler is a plausible call
  holds (`no_filler_word_is_a_plausible_callsign`).
- `resegment::split_fused` strips one filler of three or more letters
  (`context::FUSED_FILLER`: TEST, CWT, SST, MST, POTA, SOTA, WWFF, SKCC)
  after any leading `CQ`s, only before a letter or the end. No callsign
  has four letters before its digit, so the strip cannot cut a real call.

## Measurements

Chunk `rp20m_03` (2026-12-16 18:56-19:34Z, 14.035 MHz centre), scored with
`scripts/score-against-rbn.py` against RBN spots captured live from the
telnet feed for the same window and passband:

| profile | before: TP / FP / precision / calls | after |
|---|---|---|
| default | 136 / 2 / 98.6% / 46 | 293 / 3 / 99.0% / 87 |
| canonical (fusion, resegment, neighbour mask) | 168 / 5 / 97.1% / 58 | 365 / 4 / 98.9% / 97 |
| permissive (canonical + every_copy) | 179 / 23 / 88.6% / 68 | 376 / 7 / 98.2% / 100 |

B2 (CQ WW-style contest, 40 m): canonical 385/7 and permissive 406/11,
unchanged; default 164/2 -> 226/4 (fused `TEST<call>` words now split).
