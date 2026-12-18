# MAN-608: word gaps are judged against each sender's own spacing

Date: 2026-12-17. Ticket: MAN-608.

**Status:** accepted. MAN-649 supplied both recording comparisons for
`54cb87ed`, the revision before the posterior eligibility fix below.

## Problem

On the 2026-12-16 40 m recording, hand-sent and bug-keyed stations spaced
irregularly enough that one fixed word-gap rule split and merged words on the
same station. Manta's own timing estimator measured NZ0T at char gap
3.95 ± 1.02 dits and word gap 8.61 ± 2.03, WB5NHH at 3.12 ± 0.34 and
6.13 ± 2.32, and K4EWG at 3.19 ± 0.39 and 7.16 ± 2.09
([MAN-607](2026-12-16-man607-resegmentation-and-spot-yield.md)).

`GapClassifier::classify` decided every closed gap with a hard threshold: the
Farnsworth pair's geometric boundary when the pair was active, else the
MAN-315 D4 sender boundary, else 5 dits. Every one of those senders has a
word/char ratio above the pair's 1.8 activation bar, so in steady state the
pair's boundary decided and the sender boundary never did. The word event's
`confidence` was a constant `1.0` for the legacy engine.

## Decision

D1. **A posterior from the sender's own clusters.** Once a track's
`SenderTiming` holds at least 20 char gaps and 5 word gaps,
`GapClassifier::classify_with_sender` scores a closed gap of `u ≥ 2.0` dits
with two normal likelihoods in log dits. Each class uses `m = ln(mean)` and
`v = max(0.10², ln(1 + var/mean²))`. The gap's log length is clamped to
`[m_char, m_word]`, and
`z = 0.5 · (ln(v_char/v_word) + (x − m_char)²/v_char − (x − m_word)²/v_word) + ln(0.40/0.60)`
goes through a stable sigmoid. `P(word) ≥ 0.5` makes the gap a word gap, and
this overrides the active Farnsworth pair. The code is
`word_gap_posterior_from` and `SenderTiming::word_gap_posterior` in
`crates/manta-decode/src/timing.rs`.

- Log space: in linear units the wide word class dominates the shared tail
  and puts `P(word) = 0.70` at 4.0 dits for WB5NHH, far below its word mean
  (MAN-608 research). In log space the ambiguous band sits between the two
  clusters, as the code's existing geometric-mean boundaries do.
- Class-specific variances keep a bug sender's tight character spacing.
- A fixed, mildly character-favouring prior of 0.40. A prior taken from the
  class counts follows the classifier's own labels and reinforced mistakes in
  the planning probe.
- The clamp makes the score monotone and stops either tail from reversing.
  The variance floor gives a class of identical observations a width.
- The function declines non-finite or non-positive gaps, non-positive or
  unordered means, negative or non-finite variances, and models that cannot
  classify each centre as its own class. The character centre must have
  negative log-odds and the word centre must have nonnegative log-odds.
  A replay showed why D4's training gates cannot determine score
  eligibility. The original 0.70 minimum at the word centre discarded
  a usable 0.4875 posterior and emitted a hard word boundary instead.

D2. **When the hard boundaries still decide.** The old precedence (active
pair, sender boundary, 5 dits) decides, and the word event keeps `1.0`, for an
element gap, during warm-up, when D1 declines, while a flush-built pair awaits
confirmation or is disproved by this gap, for the trailing truncated space at
`finish()`, and for every gap the open-space flush resolves. The flush still
fires at its threshold, which a shaped pair still scales.

D3. **The posterior rides the existing event.** A gap D1 classifies as a word
gap emits `WordBoundary` with `confidence = P(word)`, in `[0.5, 1.0]`. No new
event, field or type. Old logs without `confidence` still deserialize with
`1.0`. A gap D1 classifies as a character gap emits no word event.

D4. **Confidence-gated training.** Once D1 decides, a character gap trains the
char-gap class only at `P(word) ≤ 0.30`, and a word gap trains the word-gap
class only at `P(word) ≥ 0.70`. A flushed gap's completed length is scored
without passing through the classifier again and trains under the same gate.
Hard-boundary decisions train as before, so warm-up bootstraps. The pause
rule and the truncated-space rule are unchanged. The long-gap pair, the speed
bank and the rebuild bookkeeping see every gap exactly as before.
`timing.charGap.n` and `timing.wordGap.n` count accepted observations, so an
ambiguous gap is decoded but not counted. Clamping can keep every score
below the word class's training threshold or above the character class's
training threshold. Learning for that class can resume if updates to the
other class restore separation or a timing reset restarts warm-up.

D5. **Resets.** The posterior reads the track's `SenderTiming` directly. A
drift re-init or a bank switch empties it and restarts the warm-up, with no
second cache. A same-sender turn restore (MAN-612) keeps it.

## Benches

**Synthetic gap streams (original implementation).** The research phase's Appendix A
generator (xorshift64*, Box-Muller, 60 words of 2 to 5 characters) drew gaps
from each sender's moments. A temporary in-crate test ran the production
`GapClassifier`, `SenderTiming`, flush threshold and training in decoder
order, once with `classify` and ungated training (old) and once with
`classify_with_sender` and the D4 gate (new). Errors are counted after the
first 30 true char gaps and 5 true word gaps. Merges are word gaps read as
character gaps; splits are character gaps read as word gaps.

| Seed | Sender | Old merges | Old splits | New merges | New splits |
| --- | --- | --- | --- | --- | --- |
| `0x5EED1234` | NZ0T-like | 2/53 (3.8%) | 20/201 (10.0%) | 3/53 (5.7%) | 6/201 (3.0%) |
| `0x5EED1234` | WB5NHH-like | 12/53 (22.6%) | 0/201 | 12/53 (22.6%) | 0/201 |
| `0x5EED1234` | K4EWG-like | 5/53 (9.4%) | 0/201 | 4/53 (7.5%) | 1/201 (0.5%) |
| `0x5EED1234` | 3.0 ± 0.3 / 7.0 ± 0.7 | 0/53 | 0/201 | 0/53 | 0/201 |
| `0x7` | NZ0T-like | 1/53 (1.9%) | 43/187 (23.0%) | 2/53 (3.8%) | 27/187 (14.4%) |
| `0x7` | WB5NHH-like | 8/53 (15.1%) | 0/187 | 7/53 (13.2%) | 1/187 (0.5%) |
| `0x7` | K4EWG-like | 3/53 (5.7%) | 1/187 (0.5%) | 3/53 (5.7%) | 1/187 (0.5%) |
| `0x63` | NZ0T-like | 5/53 (9.4%) | 9/183 (4.9%) | 6/53 (11.3%) | 5/183 (2.7%) |
| `0x63` | WB5NHH-like | 14/53 (26.4%) | 0/183 | 11/53 (20.8%) | 1/183 (0.5%) |
| `0x63` | K4EWG-like | 5/53 (9.4%) | 0/183 | 6/53 (11.3%) | 0/183 |

Combined boundary errors fall for the NZ0T-like sender on every seed (22 to
9, 44 to 29, 14 to 11), trading splits for a few merges. WB5NHH-like and
K4EWG-like senders move by at most three errors either way. Standard spacing
has no errors under either rule. The flush resolved the same word gaps in
both runs (42, 21, 30 and 27 at seed `0x5EED1234`), since D2 leaves it
unchanged. These are gap-stream measurements, not whole-pipeline decodes or
the recording.

A longer stream shows a drift the 60-word runs hide. At 600 words (seed
`0x5EED1234`), combined errors fall for NZ0T-like (238 to 129) and
WB5NHH-like (130 to 113) senders and rise slightly for K4EWG-like (63 to
67). But NZ0T-like merges rise from 36/593 (6.1%) to 87/593 (14.7%) while
its splits fall from 202/2090 (9.7%) to 42/2090 (2.0%). The D4 gate trains
each class only from its confident side, so the learned word class narrows
and moves up (9.14 ± 1.52 dits against a true 8.61 ± 2.03), and more short
word gaps score as characters over time. New gaps that pass D4 update the
model in place. When changed spacing puts new gaps outside the training
gate, those gaps cannot move the estimates. A timing reset restarts warm-up.

WB5NHH-like merges are mostly unchanged. Its learned word class is wide
(± 2.32 dits) and centred well above the gaps it merges, and the 0.40 prior
leans toward characters. The MAN-607 resegmentation still repairs those
fused words downstream, and the posterior now tells a consumer which
boundaries are uncertain.

**Deterministic decoder tests.** `standard_spacing_survives_sender_gap_adaptation`
decodes 4 × `CQ CQ DE W1AW W1AW K` at 3/7 spacing exactly, with at least six
word decisions made by the adapted model. The `golden_vr` suite (VR1 to VR8
word-boundary goldens) passes with its existing ignores (7 passed, 4
ignored).

**Whole-pipeline synthetic cross-check (not run).** The plan's fixed-seed
`scripts/spot_bench/synth.py` scene (`keyer`, `k4ewg`, `bug` and `heavy`
fists), replayed through both binaries, needs NumPy, which this worker does
not have (`import numpy` fails). It stays a follow-up comparison, distinct
from B2 and the recording.

**B2 (MAN-649, before this fix).** The owner's run on the manifest-pinned
`B2_20251129_000000_7080kHz.source.wav` with regenerated RBN truth
reported 326 spots, 99.1% all-RBN precision and 11.45% recall on
`54cb87ed`. Base `2c02883a` scored 306 spots, 99.0% precision and
11.45% recall. Both pass the manifest floors of 50 spots, 0.20 precision
and 0.02 recall. The owner also reported a separate passing comparison
on a PCM16 conversion. The fixtures were unavailable for a replay of
this fix.

```sh
cargo build --release --locked -p manta-cli
python3 scripts/corpus.py score --corpus-dir "$corpus_dir" --manta target/release/manta --json-out "$bench_dir/corpus-results.json"
```

**2026-12-16 40 m recording (MAN-649, before this fix).** On the clean
capture, the owner's all-RBN spot precision rose from 85.7% to 100% and
recall held at 3.23%. Both revisions scored 100% precision and 0.79%
recall on the capture with FT8 gaps. The owner used known callsign copies
as a segmentation proxy because independent boundary labels were
unavailable. NZ0T had fewer clean copies (five to two) and more splits.
WB5NHH and K4EWG showed no gain. These comparisons cover `54cb87ed`.
The capture bytes were unavailable for a corpus entry or a replay of
this fix.

## Consequences

- Decoder output changes for senders whose spacing overlaps: a gap the old
  rule called a word can now end a character and the reverse
  (`CHANGELOG.md`, `### Decoder output`).
- `WordBoundary.confidence` is no longer constant for the legacy engine
  (`docs/CLI-JSON.md`). SPEC §4.1b and §4.2 record the deviation.
- No configuration switch. `decode.engine` stays `legacy`; the HSMM engine
  is untouched.
- The segmentation-tolerant parser work consumes `WordBoundary.confidence`.
  MAN-607 resegmentation is the parser groundwork on main.
