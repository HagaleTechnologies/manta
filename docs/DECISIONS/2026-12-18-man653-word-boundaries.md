# MAN-653: keep a call whole across a long prefix gap, and recover corroborated short word breaks

Date: 2026-12-18. Ticket
[MAN-653](https://linear.app/hagale/issue/MAN-653): per-sender word-gap
learning split NZ0T's call at his long `0 → T` gap, and PR #696 (MAN-608,
head `852be6ec`) made it worse. This ticket supersedes PR #696. None of its
posterior, training gates or confidence changes are carried over.

## Why gap length alone cannot decide it

The MAN-608 replay fixtures (`crates/manta-decode/tests/data/man608/`) hold
key-transition timings only. They need opposite decisions at the same
lengths. NZ0T's real `DE | NZ0T` word gaps measure 5.6 to 5.8 dits, while
his `0 | T` gap inside the call reaches 7.85 dits. The ragchew sender needs
a word break at 5.03 dits (`SAY | HIT`) and a character gap at 5.35 dits
(`HIT | O`). No variance floor, word prior or threshold on gap length meets
the five guards. The left context does: the word so far ends in a callsign
prefix (`NZ0`, or fused `CQDENZ0`) with no suffix yet.

## Decision 1: raise the word threshold after an incomplete callsign prefix

Legacy and EdgeLegacy (`TrackDecoder::process_run`), for a closed gap:

- When the gap reaches the classifier's character minimum
  (`GapClassifier::char_gap_dits`, 2.0 dits), the pending character is
  decoded first, at the same gap-start sample counter as before. An element
  gap emits nothing.
- The decoder keeps the last three text glyphs of the current word
  (`word_tail`, uppercased ASCII). Every `emit_char` path feeds it the
  acoustic winner. A garble, a prosign or a glyph that is not a letter or
  digit clears it, and so does every word boundary: classified, flushed,
  replay flush, EdgeLegacy flush and input loss.
- The tail is an incomplete call when it ends in a digit right after two
  letters, or right after one letter from `B F G I K M N R W` with no letter
  before it. Suffix matching lets a fused `CQDENZ0` count. The one-letter
  list excludes `S9`, `Q5` and similar report shapes.
- For that shape only, `GapClassifier::classify_scaled` multiplies the word
  threshold `classify` would select (active Farnsworth pair, then sender
  boundary, then nominal 5.0) by `CALLSIGN_PREFIX_WORD_SCALE = 1.5`, capped
  at the effective flush limit (`flush_threshold_dits`). A gap at the flush
  stays a word gap. `classify` is `classify_scaled` at scale 1.0.
- Learning is unchanged in shape. Each closed gap is still one Farnsworth
  observation and one `observe_gap` call, with the final class. A closed gap
  that completes an already-flushed space takes the original route. The
  open-space flushes, pause censoring and the rebuilt-pair checks are
  unchanged.

The state is three bytes per track decoder and adds no latency: the
character the gap ends was always emitted when that gap closed.

The research prototype gave the same fixture result for every scale from
1.3 to 2.0. 1.5 keeps a Farnsworth-scaled sender proportional. A scale was
chosen over an absolute floor because the selected threshold already moves
with the sender's spacing.

### Measured on the replay fixtures

`cargo test -p manta-decode --locked --test man608_gap_replay`:

| Test | main | this change |
| --- | --- | --- |
| `nz0t_call_is_never_split_at_his_long_char_gap` | pass | pass |
| `wb5nhh_call_stays_whole` | pass | pass |
| `k4ewg_call_stays_whole` | pass | pass |
| `storm_keeps_mains_breaks` | pass | pass |
| `say_hi_to_keeps_mains_breaks` | pass | pass |
| `nz0t_t25371_copy_is_whole` | fails (`WA4QKV DE NZ0 T`) | pass, now enabled |
| `nz0t_every_copy_is_whole` | 15 of 22 split | 2 of 22 split, still ignored |
| `anyway_hav_a_sked_breaks` | fails | pass with decision 2, now enabled |
| `storm_there_is_breaks`, `say_hi_to_hi_to_break` | fail | fail, still ignored |

The two residual splits are `NZ 0 T` on track 290 at 211.09 s and track
10828 at 446.40 s. The break there is at `Z | 0` (4.50 and 5.19 dits),
where the word so far is `NZ` and has no digit to match yet. The prototype
diff of the gap log against main changed 14 gaps of 1,849, every one an
`NZ0 | T` gap moving from word to character. WB5NHH, K4EWG and the ragchew
fixture had no changed gap.

Unit tests: `callsign_scale_uses_existing_word_threshold` (`timing.rs`) and
`callsign_prefix_extends_closed_gap_only` and
`callsign_prefix_context_ends_at_discontinuity` (`decoder.rs`).

### Known cost

A real word that ends in a letter and a digit, followed by a gap between
the word threshold and 1.5 times it (and under the flush), now joins the
next word. `S9` and `Q5` are excluded; `R5` or a `W1`-like token is not. No
such sequence occurs in the fixtures.

A gap the rule keeps inside a call is learned as a character gap, as the
plan requires (one observation per closed gap, with its final class). In
the prototype this moved NZ0T's learned character class (track 10828: 3.98
to 4.70 dits) without changing any other decision in the fixtures. The B2
and December 16 runs on the owner's capture host are the check that it does
not spread.

## Decision 2: corroborated short word breaks

Main reads the ragchew's `ANYWAY HAV A SKED` as `ANYWAYHAV ASKED`. The two
missed breaks (76 and 72 hops) are longer than the character gaps beside
them (55 and 50 hops) but under the word threshold. An isolated-gap rule
also breaks `COMING`; requiring two similar candidates around one real word
break does not.

`ShortBreaks` in `decoder.rs` sits between the shared Legacy and EdgeLegacy
classification path and the event stream (`TrackDecoder::deliver_text`,
called by `push_hop_into`, which serves `push_hop`, `push_envelope` and the
lead-in, and by `note_input_gap`, `finish` and `finish_speed_only`).

- A candidate is a closed character gap of at least 4 dits
  (`SHORT_BREAK_MIN_DITS`) between two letters, at least 1.30 times
  (`SHORT_BREAK_CONTRAST`) the following character gap, and the preceding
  one too unless its left glyph started a word. A gap the callsign rule
  kept inside a call is no candidate.
- Two candidates confirm each other when their durations differ by a ratio
  of at most 1.20 (`SHORT_BREAK_AGREEMENT`), with exactly one original word
  break between them, within four glyphs (`SHORT_BREAK_REACH`) of each. A
  flushed word break can anchor when its timestamp matches the decoded
  glyph it ends. A closed gap is a turn pause only if it meets both the
  1,200 ms threshold and the sender-scaled threshold.
  Both become word breaks stamped at their gaps' start counters with the
  ordinary hard-boundary confidence.
- Nothing is held until a plausible candidate arrives. From then on, text
  and the events after it are held in their original order; only key
  transitions go out at once. The hold ends when the pair confirms or fails, or at ten
  glyphs (`SHORT_BREAK_MAX_GLYPHS`), three seconds of hops
  (`SHORT_BREAK_DEADLINE_HOPS`), an input loss, a turn pause, a tracker
  regime change, a garble or prosign, or the end of the track. An
  unconfirmed gap is released as it was classified. A pair whose last gap
  closes in the same hop as the deadline still confirms. At EOF the
  acoustic classifier still handles a truncated trailing space, but that
  space cannot corroborate a pair.
- Classification, timing learning, key transitions and timing diagnostics
  are untouched: the stage only adds word events. The opt-in held-readings
  prior and the HSMM engine bypass it.

### Measured on the replay fixtures

`anyway_hav_a_sked_breaks` passes and is enabled. Diffing the replayed text
of all seven fixtures against the decision-1 decoder changes exactly one
passage, `ANYWAYHAV ASKED` to `ANYWAY HAV A SKED`. A scratch build swept
contrast 1.25/1.30/1.35, agreement 1.15/1.20/1.25 and reach 3/4/5: all 27
points give the same text on all seven fixtures. Two runs of the replay
give identical output.

Unit tests: `paired_short_gaps_commit_at_original_timestamps` and
`unconfirmed_short_gap_releases_original_events` (isolated candidate,
mismatched pair, end of track, input loss, deadline, callsign-protected
gap), fed one hop at a time, and `short_break_stage_keeps_event_order`.

`storm_there_is_breaks` (`THERE | IS`) and `say_hi_to_hi_to_break`
(`HI | TO`) stay ignored: neither break has a corroborating partner.

## Recording verification status

The capture-host results for `2e529404` are recorded in
[PR #711](https://github.com/HagaleTechnologies/manta/pull/711#issuecomment-7880136102).
The candidate with the short-break fixes still needs its own capture-host run.

- B2 passed every manifest floor without scorer errors. It produced one
  additional false call, `EA2A`, beyond the allowed `EA2AZ`, `PA4V` and `E7CW`.
- The December 16 clean capture rose from 5 to 24 cleanly bounded NZ0T
  copies. The clean and FT8-gap captures together retained three inside-call
  splits that main also made. The WB5NHH and K4EWG control counts matched
  main. The ticket requires preserving whole copies, and the plan's
  full-capture check also requires zero inside-call splits.

The committed `.keys` fixtures stay valid: the replay's hop-for-hop
key-transition check still passes, so segmentation did not change.
