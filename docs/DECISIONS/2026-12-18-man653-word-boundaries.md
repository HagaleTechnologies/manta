# MAN-653: a long gap after an incomplete callsign prefix stays inside the call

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
| `anyway_hav_a_sked_breaks` | fails | fails, still ignored |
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

## Decision 2: the corroborated short-break stage is a follow-up

The plan's second phase holds decoded text so that two similar, contrasting
character gaps around one real word break can both become word breaks
(`ANYWAY HAV A SKED`). It needs a bounded held-text buffer with a
three-second hop deadline, release on input loss, turn pause, regime change
and end of track, and the same decisions on every emission path. This
change does not build it, so `anyway_hav_a_sked_breaks` stays ignored and
the ticket's third scenario is only half met (NZ0T on track 25371). The
offline probe parameters from the plan (contrast 1.30, agreement 1.20,
reach four glyphs, four-dit floor) are the starting point for the
follow-up.

## Recording verification status

Pending on aldebaran, as the ticket requires; the cloud phases cannot run
it:

- B2 corpus: `python3 scripts/corpus.py score` against the manifest-pinned
  B2 WAV and regenerated all-RBN truth. Every floor must pass with no
  scorer errors, and false positives must be at most base's three (`EA2AZ`,
  `PA4V`, `E7CW`).
- December 16 40 m captures: the owner's MAN-608 replay, reporting cleanly
  bounded NZ0T copies, total and inside-call splits, word-break deltas and
  the WB5NHH and K4EWG controls.

The committed `.keys` fixtures stay valid: the replay's hop-for-hop
key-transition check still passes, so segmentation did not change.
