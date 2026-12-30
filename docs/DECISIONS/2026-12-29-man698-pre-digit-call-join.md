# MAN-698: keep a call whole when the long gap comes before its digit

Date: 2026-12-29. Ticket
[MAN-698](https://linear.app/hagale/issue/MAN-698): three NZ0T copies on the
December 16 captures still split before the call's digit. This record
extends decision 1 of
[MAN-653](2026-12-18-man653-word-boundaries.md) (raise the word threshold
after an incomplete callsign prefix). That record is not rewritten.

## Problem

MAN-653's prefix raise applies only once a digit has been decoded
(`NZ0 | T`). The residual splits break before the digit:

- `NZ 0 T` on track 290 at 211.09 s of the clean capture.
- `NZ 0 T` on track 10828 at 446.40 s of the clean capture.
- `N Z 0T` on track 16534.

The
[MAN-670 capture-host report](https://github.com/HagaleTechnologies/manta/pull/711#issuecomment-7880136102)
names all three on both `cd0e8c27` and `2e529404`. The MAN-608 replay
fixtures (`crates/manta-decode/tests/data/man608/`) hold tracks 290 and
10828. Track 16534 is not in them.

At `Z | 0` the word so far is `NZ`. It has no digit, so no raise applies.
That word break also clears the decoder's word tail. The `0 | T` gap is
then judged with the tail `0` and misses the raise as well.

### Measured gaps

Measured on main `b2baa556` with temporary prints in
`TrackDecoder::process_run`, since reverted. Gaps and thresholds are in
dits.

| gap | t290 | word threshold | t10828 | word threshold | class |
|---|---|---|---|---|---|
| `DE \| N` | 5.17 | 4.53 | 5.83 | 5.00 | word |
| `N \| Z` | 3.53 | 4.44 | 3.28 | 4.93 | char |
| `Z \| 0` | 4.50 | 4.50 | 5.19 | 4.90 | word |
| `0 \| T` | 5.65 | 4.39 | 5.38 | 4.81 | word |

- The Farnsworth pair is active in both copies. The threshold is the pair
  boundary, not the sender boundary (5.5).
- Under the raise, both `Z | 0` and `0 | T` would be character gaps. The
  raised threshold is `min(1.5 × threshold, flush 7.0, cap 8.1 to 8.9)`,
  which is 6.6 to 7.0 dits here.
- Later copies in the same segments stay whole. Their `Z | 0` gaps are 3.6
  to 5.0 dits, under a threshold that has risen to 5.1 to 6.5.
- Both failures are the first NZ0T copy of a fresh decoder segment.
- Neither split comes from the live flush. Both are closed-gap
  classifications.

Gap length alone cannot decide it. The `Z | 0` gaps (4.50 and 5.19) are
shorter than the same sender's real `DE | N` word gaps (5.17 and 5.83).
MAN-653's record shows the same overlap for `0 | T`. The decision needs
context.

## Decision: a callsign prefix join in the text stage

The short-break stage (`ShortBreaks`, fed by `TrackDecoder::deliver_text`)
gets a second decision next to pairing: the prefix join.

- **Shape.** A word starts with exactly two letters, then one digit, then a
  letter. A lone letter before the digit never joins (see D3).
- **Gaps.** The gap between the two letters is a character gap. The gaps
  after the second letter and after the digit are character gaps or word
  gaps with room. At least one is a word gap. A word break between the two
  letters always stays (D10). A word break after `TU` or `CQ` always stays
  (D11).
- **Word start.** The first letter follows a word event or the start of
  the stream. A letter after a gap with no timing record, a garble or a
  prosign, with no word event after it, does not start a word (D10).
- **Room.** A word gap has room when it is shorter than the threshold the
  MAN-653 raise would select for it. That is `1.5` times the selected word
  threshold, capped at the flush limit and at `0.9` times the sender's
  expected word gap (MAN-738), and never below the unscaled threshold.
- **Join.** When the shape completes, its word breaks are dropped.
- **Exception.** When the letter after the digit is `N` and the next glyph
  is also `N`, nothing joins. This keeps the `5NN`, `4NN` and `3NN`
  cut-number reports apart.
- **Hold.** While a join is pending, text is held in order for at most 6 s
  (2250 hops). End of track, input loss, a tracker regime change, a garble,
  a prosign, a word gap without room or the deadline releases it exactly as
  classified.
- **Learning.** Classification, timing learning, key transitions and every
  non-text event are unchanged. A joined gap is still learned as a word
  gap.

The join can only remove word breaks inside this callsign shape. It cannot
split a copy that main decodes whole.

### D1. A join in the delivery stage, not a decoder-side deferral

A decoder-side hold would have to defer `observe_gap`, the word state,
`confirm_rebuilt` and the boundary event across five reset paths. For
`N | Z | 0` it would also have to hold `Z`'s `CharDecoded` anyway. The stage
already holds text in order, with bounded memory and a deadline. It already
releases at end of track, input loss, regime change, garble and prosign.

Keeping learning as on main means the join cannot ripple into later
classifications. This differs from MAN-653 decision 1, where a gap kept
inside a call is learned as a character gap.

### D2. Evidence per gap: room

Room is computed inside the classifier call that classifies the gap
(`GapClassifier::classify_probed`, which returns the class and the room
flag). `classify_scaled` delegates to it at probe scale 1.0. Room uses the
same pre-gap statistics as the class, after the rebuilt-pair disproof
reset. It is never computed by a second call, because classification
updates the Farnsworth pair.

Flushed word breaks, added short breaks and pause breaks carry no room.
They never join.

### D3. The shape

The first letter starts a word when the gap before it is a classified
word break, or when a word event or the start of the stream comes before
it. After MAN-835 a hard boundary with no word event (a gap with no timing
record, a garble or a prosign) is not a word start (D10).

The plan allowed a lone letter from MAN-653's list (`B F G I K M N R W`).
The full workspace gate showed why it must not join. In the SPEC §7 V8w
faded pileup, track 12 is `N4UMU`. A fade cut the `N`'s dah, so the decoder
read `DE I 4UMU`, and the join spotted the bogus call `I4UMU`
(`golden_v8w`: `v8w_pileup_fading_spots_no_bogus_callsigns`,
`man490_v8w_recovers_n3nxi_without_bogus` and
`v8w_with_repetition_fusion_on_stays_at_zero_bogus` failed). A lone letter
is the shape a misread first letter leaves, so the join needs exactly two
letters before the digit. The ticket targets `NZ 0 T` have two. With this
rule `golden_v8w` passes again. The `N` then `N` exception follows the spot grammar, which
leaves `TU5NN` to word segmentation (`crates/manta-spot/src/grammar.rs`).

A joined word gap becomes a protected character gap with no word event.
Every other gap inside the joined call is protected too, so short-break
pairing cannot cut the call again. The `N` then `N` check stops at a word
gap without room after the `N`: there the call ends, and the next word's
`N` does not make it a report (`NZ` 6 `5N` 10 `NA` reads `NZ5N NA`).

When short-break pairing commits a pair, it releases text only up to the
first word gap a pending join may still drop. That gap is decided on the
next pass, so pairing never releases a call before its join is decided.

### D4. Hold only what a join can change

A held glyph whose trailing gap is a character gap is released as before.
The stage remembers how many letters of the current word it has already
released. It holds a glyph for the join only while its trailing gap is a
word gap with room and the shape is still possible. Text that cannot be
part of a join is not delayed.

### D5. A 6 s join deadline

`PREFIX_JOIN_DEADLINE_HOPS = 2250`, 6 s at 2.67 ms a hop. It applies while
the first held glyph is held for a join. Every other hold keeps the 3 s
`SHORT_BREAK_DEADLINE_HOPS`. A shape is at most four glyphs, inside
`SHORT_BREAK_MAX_GLYPHS`.

The deadline was swept on a scratch prototype against
`nz0t_every_copy_is_whole`:

| deadline (hops) | deadline (s) | result |
|---|---|---|
| 1125 | 3.0 | fail |
| 1500 | 4.0 | pass |
| 1875 | 5.0 | pass |
| 2250 | 6.0 | pass, chosen |
| 3000 | 8.0 | pass |

The 3 s short-break deadline is too short. The hold from `Z`'s arrival to
`T`'s arrival measured 3.27 s (t290) and 3.29 s (t10828). `T`'s single mark
waits in the demodulator until the next mark ends the 1.57 s pause after
it. 4 s passes the fixtures, but not the about 4.2 s that `N Z 0T` needs at
NZ0T's speed. That figure is estimated from his measured element and gap
lengths.

### D6. Turn pause

When a live turn pause closes without a turn replay or timing change,
`deliver_text` pushes and resolves the current batch first. It then
releases held text and marks a hard boundary. The batch includes the
glyph before the pause. Before this reorder, the pause after `T`
released the held `Z` and `0` before `T` arrived, and every deadline in
the sweep failed.

A regime change, speed switch or turn-recheck replay releases held text
before delivering the batch. A replay delivers glyphs from the resumed
turn even when the tracker restores its learned speed. Those glyphs can
still pair with later glyphs from the same turn.

### D7. Gating

The stage runs when the engine is not HSMM, the held-readings prior is off,
and `short_breaks` or `prefix_gap` is on. `short_breaks` gates pairing.
`prefix_gap` gates the join.

- `manta decode --without prefix-gap` turns the join off together with
  MAN-653's raise. The join is the same callsign-prefix mechanism, just as
  MAN-738's cap was folded into `prefix-gap`
  ([MAN-825](2026-12-26-man825-night-40m-recall-ladder.md) D2).
- `manta decode --without short-breaks` turns only pairing off. The join
  still runs.
- No new `--without` value. The set and order of values are unchanged.
- HSMM and the held-readings prior get no join. This is a documented limit,
  as for MAN-653 decision 2.

### D8. Known cost

A two-letter word followed by a digit-letter token joins when every
gap between them is under the raised threshold. Examples from an irregular
hand sender: `IS 5W`, `HR 5W` and `AT 5PM`. Only the cut-number report and
a word break after `TU` or `CQ` (D11) are excluded. Other cut-number forms
(`5NT`) are not excluded.

A keyer's 7-dit word gap (or a 6-dit contest gap) is above the cap of `0.9`
times the sender's word gap, so it does not join.

Live text that may be a split call waits until the shape completes or
fails, for at most 6 s. The short-break hold is 3 s.

### D9. No audio and no new fixture

The fixtures stay key timings only. A track 16534 `.keys` export
(`manta decode <capture> --json --key-transitions`) is an optional owner
follow-up. Until then a synthetic test keys its shape.

### D10. Owner replay and the MAN-835 fix

The owner replayed main `b2baa556` against `418688f8` on the capture host
on 2026-12-30 (PR #831). Tracks 290 and 10828 read `NZ0T`, and
`VU 2 GSM`, `KR 4NJB` and `NQ 5A` became whole. No whole NZ0T copy split,
WB5NHH and K4EWG matched main, and B2 kept the same four false calls. The
replay also found side effects. Tony's decision on MAN-835: fix them and
accept track 16534 as a known miss.

**Known miss: track 16534.** At 798 s it still reads `N Z 0T`. Its `N | Z`
and `Z | 0` gaps measure about 8.0 and 7.8 dits, and a join takes only gaps
with room, under about 7 dits. The limit is not widened to reach it. Since
this fix a word break between the two letters never joins either, so
`N Z 0T` stays split at any gap length. This replaces the ticket's
requirement that track 16534 read as one word.

**A stray letter joined a good call.** On the FT8-gap capture `C N8OO`,
`T N7HRK`, `B N8OZ` and `N W5T` became `CN8OO`, `TN7HRK`, `BN8OZ` and
`NW5T`. The join counted two letters before the digit even when a word
break separated them. Now the gap between the two letters must be a
character gap. Every repair the replay showed keeps its two letters
together (`NZ 0 T`, `VU 2 GSM`, `KR 4NJB`, `NQ 5A`).

**A real word break was removed.** On the clean capture `CQ W1AW/1` became
`CQW1AW/1`. Cause, from the code: the `C | Q` gap had no timing record
(no gap note), so `C` was held with a hard gap. The stage then counted
`Q` as the first letter of a new word, and `Q`, a word gap with room,
`W1A` matched the shape. Two rules now stop it. The stray-letter rule
keeps the `Q | W` break. And a letter after a gap with no timing record, a
garble or a prosign starts a word only when a word event came first, so
`C`, no record, `QW` 6 `1A` reads `CQW 1A` instead of `CQW1A`.

**Track 22592 stayed open longer.** On the FT8-gap capture this track
decoded 150 more characters with the join. Read from the code and not
traced on the capture: the engine's track lifetime rules react to text
events when they reach the engine, not to their sample counters
(`crates/manta-engine/src/track.rs`, the `CharDecoded` arm of the event
loop). The silent close (`note_char_decoded`, about 30 s) and the unkeyed
close (`last_char_hop`, about 10 s) both restart when a held glyph is
released, so a 6 s join hold moves them later. A joined word can also pass
the spot grammar's `is_plausible`, which latches `callsign_read` and turns
the unkeyed close off for the rest of the track. Either can carry a track
into the next over. So the claim that only text events change holds for the
decoder's output, not for the engine's track lifetimes. The stray-letter
joins this fix removes were on the same capture, so the next owner replay
reports whether track 22592 still differs.

### D11. `TU` and `CQ` keep their word break

The second owner replay (main `24958817` against `f4119f5d`, 2026-12-30,
PR #831) passed the three checks below. On B2 it also counted `TU`, `CQ`,
`CO` or `EU` stuck to a following call that starts with a digit 25 times,
against 6 on main (`TU9A7A`, `CQ9A4M`, `TU4Z5LA`). On B2 9A4M was spotted
204 s later, near two copies that became `CQ9A4M`; that link was not traced.

Tony's decision on PR #831, 2026-12-30: fix it in this PR. A word break after
a word that is exactly `TU` or `CQ` always stays, and the text is released at
once instead of waiting for the shape. The two words are a fixed list. `CO`
and `EU` are not on it.

Cost: a call whose own prefix is `TU` or `CQ` (`TU2`, `CQ7`) and that is keyed
with a word gap before its digit stays split, as on main. With a character
gap there, a later word gap after the digit still joins (`TU2 CI`).

## Measured on the replay fixtures

`cargo test -p manta-decode --locked --test man608_gap_replay` passes 9
tests and ignores 3: `storm_there_is_breaks`, `say_hi_to_hi_to_break` and
`print_replayed_text`. The 9 are the seven earlier guards, the now-enabled
`nz0t_every_copy_is_whole` and the new
`replayed_text_changes_only_pre_digit_copies`.

- `nz0t_every_copy_is_whole` is enabled. It finds exactly 22 copies, and
  the copies at 211.09 s (t290) and 446.40 s (t10828) are bounded on both
  sides.
- Every MAN-608 and MAN-653 guard keeps its assertions, with the hop-for-hop
  key-transition check.
- `replayed_text_changes_only_pre_digit_copies` pins the two changed lines.

The replayed text of all seven fixtures was diffed against main with
`print_replayed_text`. Only these two lines differ:

```text
Before (main b2baa556)
nz0t_t290[1]:   CQ CQ CQ DE NZ 0 T CQ CQ CQDENZ0T CQ CQ CQDEN D0T NZ0T NZ0T K
nz0t_t10828[0]: CQ CQ CQDE NZ 0 T CQ CQ CQ DE NZ0T CQ CQ CQDENZ0T NZ0T NZ0T K

After
nz0t_t290[1]:   CQ CQ CQ DE NZ0T CQ CQ CQDENZ0T CQ CQ CQDEN D0T NZ0T NZ0T K
nz0t_t10828[0]: CQ CQ CQDE NZ0T CQ CQ CQ DE NZ0T CQ CQ CQDENZ0T NZ0T NZ0T K
```

JSON `events` readers see two fewer `WordBoundary` events in each example.
Every `CharDecoded` keeps its sample counter.

Unit tests in `crates/manta-decode/src/decoder.rs`:

- `prefix_join_keeps_a_call_whole_before_its_digit`: `NZ` 6 `0T`,
  `CQ` 7 `NZ` 6 `0` 6 `T`, `NZ` 6 `0` 5.2 `T`, `KC` 6 `4X` and
  `NZ` 6 `5N` 10 `NA` (gaps in dits) read `NZ0T`, `CQ NZ0T`, `NZ0T`,
  `KC4X` and `NZ5N NA`.
- `prefix_join_leaves_other_word_breaks`: `NZ` 7 `0T` (MAN-738 cap),
  `DE` 6 `NZ0T`, `ES` 6 `73`, `UR` 6 `599`, `S` 6 `9A`, `K` 6 `4X`,
  `I` 6 `4UMU`, `C` 6 `N8OO`, `T` 6 `N7HRK`, `N` 6 `W5T`, `N` 6 `Z` 6 `0T`,
  `TU` 6 `5NN`, `R` 6 `5NN` and `NZ` 10 `0T` (flush) stay split.
- `prefix_join_needs_a_known_word_start`: `C`, a gap with no timing record,
  then `QW` 6 `1A` reads `CQW 1A`, and `Q` 6 `W1A` reads `CQ W1A`. With a
  flushed word event after `C`, `QW` 6 `1A` reads `C QW1A`.
- `prefix_join_after_a_garble_needs_its_word_event`: after a garbled
  character, `NZ` 6 `0T` reads `NZ0T` when a word event follows the garble
  and `NZ 0T` when none does.
- `prefix_join_releases_original_events_when_unconfirmed` and
  `prefix_join_resolves_before_a_turn_pause`, fed one hop at a time.
- `prefix_join_changes_text_events_only`.
- New rows in `prefix_gap_off_ends_the_word_at_a_long_prefix_gap` and
  `short_breaks_off_delivers_text_as_classified`.

At standard spacing the word boundary is 5.0 dits and the raised threshold
is `min(7.5, 7.0, 0.9 × 7 = 6.3) = 6.3`. A 6-dit gap has room and a 7-dit
gap does not.

One planned synthetic case was adjusted, as the plan allowed (adjust the
keyed gap, not the rule). A bare `NZ` 6 `0` 6 `T` reads `NZ 0 T`. Its
6-dit `NZ | 0` gap is the only word gap the sender has shown, so MAN-738's
cap is `0.9 × 6 = 5.4` dits and the 6-dit `0 | T` gap has no room. Keyed
after a real 7-dit word gap (`CQ` 7 `NZ` 6 `0` 6 `T`), as a sender keys a
call after `DE` or `CQ`, it reads `CQ NZ0T`. Under the 5.4-dit cap
(`NZ` 6 `0` 5.2 `T`) it reads `NZ0T`. The fixture copies have real word
gaps before the call and join.

### No changed expectation

`turn_recheck_off_reads_the_answer_with_the_learned_timing` row 1 reads
`... K T O1P DE ED1P ED1P K`, as on main. The first version of this change
read it `TO1P`. Since MAN-835 the break between `T` and `O` is between the
two letters before the digit, so it stays.

## Pending owner verification

The December 16 clean and FT8-gap captures and the B2 WAV are not in the
repository. These checks run on the capture host and stay pending until
the PR carries their results for the current head (MAN-835: another owner
replay is due after the D10 fix):

1. Tracks 290 and 10828 each decode NZ0T as one word. Track 16534 is a
   known miss (D10) and is reported, not required.
2. No NZ0T copy that main decodes whole is split, and the WB5NHH and K4EWG
   controls match main.
3. The B2 false-call list is no longer than main's.

Procedure:

1. Decode both December 16 captures with main and the branch
   (`manta decode <capture> --json`, default config, legacy engine). With
   the owner's MAN-608 counters, report the cleanly bounded NZ0T copies,
   total and inside-call splits, tracks 290, 10828 and 16534, the WB5NHH
   and K4EWG controls, and the whole-file word-break deltas.
2. Run the B2 corpus score and false-call check exactly as in the MAN-653
   plan's external section (`scripts/corpus.py score`, then
   `scripts/score-against-rbn.py` on the saved B2 decode report).
3. Post both results on the PR before merge.
