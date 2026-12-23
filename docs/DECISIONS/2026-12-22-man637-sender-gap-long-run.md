# MAN-637: keep ungated sender gap training and guard long transmissions

Date: 2026-12-22. Ticket
[MAN-637](https://linear.app/hagale/issue/MAN-637): the sender gap model
should keep tracking a sender's spacing over a long transmission. `main`
already does. This ticket keeps MAN-315's ungated training, moves it into
one method, and adds a guard that fails the drift the ticket reports.

## Premise

The ticket describes the model in PR #696 (MAN-608, head `852be6ec`). That
PR closed unmerged on 2026-12-18, and MAN-653 superseded it without carrying
over its posterior, training gates or confidence changes
(`docs/DECISIONS/2026-12-18-man653-word-boundaries.md`). `main` runs MAN-315
D2's training: every labelled gap trains its class
(`docs/DECISIONS/2026-10-11-man315-sender-timing.md`).

The ticket's "merges 6.1% to 14.7%" compares `main`'s classifier with the
gated one, both at 600 words. It does not compare 60 words with 600 on one
model. On `main`, the merge rate does not rise over a long send.

## Measured

`crates/manta-decode/tests/man637_sender_long_run.rs` drives the production
`GapClassifier` and `SenderTiming::learn_gap` in decoder order (flush or
classify, then learn, then refresh the sender boundary) over synthetic gap
streams with a fixed 60 ms dit. The streams are 600 words of NZ0T-like
spacing (char 3.95 ± 1.02, word 8.61 ± 2.03 dits), with 2 to 5 character
gaps per word. The tightening stream switches at word 300 to char 2.8 ± 0.4
and word 5.0 ± 0.8 dits. Rates are pooled over 100 fixed seeds. A gap
counts once 30 true character gaps and 5 true word gaps precede it. A merge
is a true word gap not classified as a word gap; a split is a true character
gap classified as one. Rerun:

```sh
cargo test -p manta-decode --locked --test man637_sender_long_run measure_sender_gap_rules -- --ignored --nocapture
```

| Rule | merge % 0-60 / 60-600 / 540-600 | split % 0-60 / 60-600 | word@60 / word@600, char@600 | tightening: word@360, merge % 300-360 / 360-600 |
| --- | --- | --- | --- | --- |
| Production | 6.80 / 7.22 / 6.77 | 8.41 / 8.56 | 8.26 / 8.32, 3.87 | 5.07, 11.4 / 6.3 |
| Man608Gated | 11.37 / 14.80 / 14.63 | 3.90 / 1.24 | 9.16 / 9.19, 4.03 | 5.76, 39.6 / 11.0 |
| FrozenAfterWord(200) | 6.80 / 7.47 / 6.95 | 8.41 / 8.76 | 8.26 / 8.34, 3.89 | 8.34, 38.9 / 43.3 |

`Man608Gated` is a test-only replica of PR #696's posterior and its
0.30/0.70 training gate, built on the public `SenderTiming::estimates`.
`FrozenAfterWord(200)` learns as production does until word 200, then
learns nothing.

Production on the ticket's seed `0x5EED1234` alone: merges 2/53 in words
0-60, 34/540 in words 60-600 and 36/593 overall (6.1%); splits 202/2090
(9.7%). These are the ticket's "old" figures.

The replica's plateau has a closed-form cause (MAN-637 research): the word
class trains only from gaps at or above the P(word) = 0.70 point, about 6.45
dits. A normal(8.61, 2.03) truncated at 6.45 has mean 9.15 and sd 1.63,
which is where the learned class settles. It is a fixed point, not a
runaway.

On these streams the Farnsworth long-gap pair decides about 15% of gaps
after the first 40, and the sender boundary decides the rest.

## Decision 1: no confidence gate

The scenario's second clause ("ambiguous gaps still cannot reinforce their
own label") protected MAN-608's AC5 gate, which is not on `main`. On `main`
about 478 gaps per 600-word NZ0T-like run (about 18%) train their label from
within 15% of the word threshold in force. MAN-637 planning measured the
gate that clause implies: a dead band that stops gaps within a factor `k` of
the threshold `classify` used from training either class. This is a scratch
measurement from MAN-637 planning, not committed code.

Pooled over 100 seeds, 600 words NZ0T-like:

| Rule | merge % 0-60 / 60-600 / 540-600 | split % 0-60 / 60-600 | errors per run | char / word at end | near-threshold gaps trained per run |
| --- | --- | --- | --- | --- | --- |
| `main` | 6.80 / 7.22 / 6.77 | 8.41 / 8.56 | 219.3 | 3.87 / 8.32 | 478.2 (within ±15%) |
| band 1.05 | 7.51 / 7.70 / 6.92 | 7.75 / 7.91 | 208.7 | 3.81 / 8.55 | 0 |
| band 1.10 | 7.44 / 7.83 / 7.08 | 7.62 / 7.69 | 204.9 | 3.74 / 8.77 | 0 |
| band 1.15 | 7.53 / 7.78 / 7.05 | 7.70 / 7.64 | 204.1 | 3.65 / 8.95 | 0 |
| band 1.25 | 6.84 / 7.10 / 6.35 | 8.31 / 8.25 | 212.6 | 3.47 / 9.17 | 0 |

WB5NHH-like, K4EWG-like and standard 3/7 spacing moved by at most 0.1 point
for every band. Merge % in the 60 words after a tightening at word 300:

| Tightening | `main` | 1.05 | 1.10 | 1.15 | 1.25 |
| --- | --- | --- | --- | --- | --- |
| to 3.2/6.0 | 7.3 | 7.7 | 7.9 | 8.1 | 8.5 |
| to 2.8/5.0 | 11.4 | 12.3 | 13.4 | 14.4 | 16.1 |
| word only to 6.5 | 8.6 | 9.9 | 10.6 | 11.1 | 11.7 |
| word only to 5.5 | 20.2 | 24.5 | 31.0 | 37.6 | 44.5 |

A scratch band in `TrackDecoder::observe_gap` changed the `man608_gap_replay`
`print_replayed_text` output against `main` in these lines only:

- `k` = 1.05, `nz0t_t25371[0]`: `TI ENICE` became `TI E NICE`.
- `k` = 1.10: the same, plus `ragchew_t2[0]` `READY FOR` became `READYFOR`
  and `SAY HITO I` became `SAY HITOI`.

So `main` keeps ungated training, because a gate:

- does not change drift: merges in words 60-600 sit 0.19 to 0.39 points
  above words 0-60, against 0.42 for `main`;
- raises the merge rate this ticket wants down: 7.22% becomes 7.70% to
  7.83% over words 60-600 for `k` from 1.05 to 1.15;
- slows following a sender who tightens: after a word-only tightening to
  5.5 dits, the first 60 words merge 20.2% on `main` and 24.5% to 44.5%
  with a band;
- removes two word breaks `main` decodes in the ragchew fixture at
  `k` = 1.10;
- cannot be measured on the 2026-12-16 40 m recording the ticket names,
  which is not a corpus entry.

## Decision 2: the guard and its bounds

`man637_sender_long_run` runs on every `cargo test`:

- `long_nz0t_transmission_keeps_word_gaps_apart`: production merges in
  words 60-600, and in words 540-600, are at most the words 0-60 rate plus
  1.0 point.
- `long_nz0t_transmission_tracks_the_word_spacing`: the mean learned word
  class after 600 words is within 0.5 dits of the true 8.61, and within 0.5
  dits of its value after 60 words.
- `sender_who_tightens_is_followed_without_a_reset`: after the word-300
  tightening, the learned word class at word 360 is within 0.5 dits of 5.0,
  and merges in words 360-600 are at most the words 0-60 rate plus 1.0
  point. The harness has no reset path.

The 1.0-point tolerance: the bounds compare pooled rates over about 5,300
counted word gaps in words 0-60 and about 54,000 in words 60-600. The
standard error of their difference is about 0.37 points, so `main`'s +0.42
is noise (about 1.1 standard errors) and a zero bound would fail it. The
MAN-608 replica's +3.43 is about 8 standard errors at its higher base rate.
A 1.0-point bound (about 2.7 standard errors) separates them.

Two negative controls prove the guard can fail:

- `man608_far_side_training_fails_the_long_run_guard`: the replica sees
  gaps with posterior inside (0.30, 0.70) and trains none of them, so it
  meets the scenario's second clause. It still fails the merge bound
  (14.80% against 11.37% + 1.0), and its word class ends further from 8.61
  than production's (9.19 against 8.32).
- `a_model_that_stops_learning_fails_the_tightening_guard`: freezing after
  word 200 leaves the word class at 8.34 dits after word 360 and merges
  43.3% in words 360-600, failing both tightening bounds.

The guard drives the gap model, not a decoder replay. A 600-word run
through `TrackDecoder::push_envelope` is about a million hops per seed, and
the replay fixtures hold at most 57 word boundaries per segment.

## Decision 3: one training rule

`SenderTiming::learn_gap` (`crates/manta-decode/src/timing.rs`) is the only
code that maps a closed gap's class to a timing class and trains it.
`TrackDecoder::observe_gap` calls it and refreshes the classifier's sender
boundary only when it returns `true`. It returns `false` only for a pause.
Not refreshing on a pause matters: the decoder replaces the classifier on
its own at badlock recovery (`decoder.rs`, `self.gaps =
GapClassifier::new()` in `process_run`) and at a speed switch, so the
classifier's sender boundary can be `None` while the sender model is not.
Refreshing on a pause would restore it early and change decode output.
Decode output is byte-identical to `main`.

## Re-landing a gated or posterior model

Any later gated or posterior model must:

- pass `man637_sender_long_run` unchanged;
- keep the `man608_gap_replay` guards;
- be replayed on the 2026-12-16 40 m capture, against `main` with the same
  settings, once that capture is a corpus entry.

## Not measured

- The 2026-12-16 recording: it is not in
  `crates/manta-testkit/audio-corpus/manifest.json`.
- The full pipeline: `scripts/spot_bench/synth.py` needs NumPy, absent in
  the planning container.
- Context correlation: real senders' gaps correlate with context (the NZ0T
  `0 | T` gap), and the generator draws them independently.

## For MAN-640

MAN-637 changes no gap classification or training, so MAN-640's "after
MAN-608/MAN-637 gap changes land" re-measure has nothing new from this
ticket.
