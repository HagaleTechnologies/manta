# MAN-612: a station answering on the same frequency is decoded with its own timing

Date: 2026-12-16. Ticket: MAN-612. Baseline: main `786e496`. Status:
accepted, on by default in the `legacy` and `edge-legacy` engines (no
config key).

## Problem

A track keeps one `TrackDecoder`, and so one learned timing, for as long as
its signal's drop stays under the engine's 5 s `hang_ms`
(`crates/manta-engine/src/track.rs`, `Lifecycle::on_hop`). When the second
station of a QSO answers on the same frequency within that window, its
transmission continues on the first sender's track and is read with the
first sender's timing. A 16 WPM answerer's standard 3-dit character gap
measures about 4.7 of a 25 WPM sender's dits, past the learned
character/word boundary, so its words split letter by letter
(`CQ CQ CQ DE ED1P ED1P K T O 1 P DE` for `ED1P DE TO1P TO1P K`; on air,
`W A 4Q K V` for WA4QKV answering NZ0T). In the other direction a faster
answerer's character gaps read as element gaps and its letters merge
(`L1P` for `ED1P` after a 16 WPM sender). The dit centroid follows the new
sender at 0.15 per mark, so the damage lasts the first one to three words.
Pauses of 5 s and more were already correct: the DORMANT wake leases a
fresh decoder (MAN-108).

## Decision

A closed silence that may be a turn boundary re-opens speed estimation, and
the resumed signal's own marks decide whose timing reads it
(`crates/manta-decode/src/decoder.rs`, `maybe_arm_turn_recheck`,
`buffer_turn_run`, `resolve_turn_recheck`; SPEC §4.1 **Turn-boundary
recheck**).

1. **Trigger.** A live word gap the 7-dit flush resolved, whose closed
   length is at least `TURN_BOUNDARY_MS` (1200 ms) and which
   `SenderTiming::is_pause` calls a pause (at least `max(15, 4 x char gap)`
   dits). 1.2 s is below every bench turn pause
   (`scripts/spot_bench/synth.py` draws 1.5-4.0 s) and the ticket's 2 s and
   3 s, and above a standard-spacing 7-dit word gap from 7 WPM up; below
   7 WPM the 15-dit `is_pause` floor is what keeps ordinary word gaps from
   arming a recheck.
2. **Buffer.** The learned `SpeedTracker` is held aside, a fresh one is
   installed, and the resumed runs buffer in `pending` as warm-up buffers
   them; marks feed the fresh tracker only. The flush has already emptied
   the character in progress, so nothing else runs while they buffer.
3. **Resolve** when the fresh dit/dah pair is ready and confirmed
   (`SpeedTracker::is_confirmed`), or after `TURN_RECHECK_MAX_MARKS` (16)
   marks, or at end-of-signal, an input gap (MAN-202) or a bookkeeping close
   (`finish_speed_only`).
   - **Adopt** the fresh estimate only when its pair is confirmed and its
     dit is outside `TURN_CORROBORATE_RATIO` (0.8-1.25) of the learned
     dit: a different station is answering. The gap classifier, the flushed
     one-character-word gaps and the sender timing reset (`on_speed_switch`,
     as a MAN-544 bank switch resets them), the bank's challengers are
     cleared, and the reported speed is reseeded from the replayed gaps
     (MAN-265).
   - **Restore** the learned tracker otherwise. The same sender's turn keeps
     its timing: no fresh start, and its `TimingUpdate` observation counts
     continue across the pause.
4. **Replay** the buffered runs in order. On restore they go through the
   live path (the restored tracker has not seen their marks); on adopt as
   the warm-up replay sends them (the fresh tracker has). A buffered space
   that outran the flush threshold inside a word is replayed as the live
   flush handled it, not through `classify` (pitfall 2 below). A pause
   inside the buffer opens no second recheck.

Why these values:

- **Confirmed-only adopt.** A unimodal bootstrap's dit-assumed guess (an
  all-dah opening such as `TO`) can be wrong by 3x; it must never replace a
  learned scale. A dah-heavy `TO1P` opening confirms its pair at `1`'s dit,
  mark 6, well inside the 16-mark cap.
- **Ratio band.** Same-sender fresh estimates land within a few percent of
  the learned dit. 25 -> 20 WPM (ratio 1.25) stays inside, where today's
  timing already decodes it; the ticket's 25 -> 16 (1.56) and 16 -> 25
  (0.64) fall outside.
- **Restore, not reset, for the same sender.** A cold restart at every
  turn costs hand-sent and bug-keyed senders their learned spacing (the
  research measured 134 Levenshtein edits over 48 same-sender two-turn
  scenes with the retained decoder against 145 or more with a fresh one).

## Pitfalls the implementation must keep avoiding

1. **Arm after the one-character-word bookkeeping.** The trigger sits in
   `process_run`'s `word_flushed` arm, which observes the flushed
   one-character-word gap (`observe_single_flush`) after the word gap.
   Arming between the two divides by the fresh tracker's dit, 0 before
   readiness, and pushes `inf` into the Farnsworth rebuild. The closed
   length is staged in `turn_boundary_at` and armed by `on_run` after the
   whole arm ran. Symptom if violated: `legacy_bootstraps_heavy_farnsworth`
   and `legacy_heavy_farnsworth_survives_a_dropped_dit` merge every word.
2. **The replay must re-run the flush.** A buffered space that outran
   `flush_threshold_dits x unit` was flushed live by `check_flush` at the
   threshold crossing; `classify` never saw it. `replay_flush_gap` mirrors
   `check_flush` (`check_flush_edge` for `edge-legacy`) at that crossing,
   then the `word_flushed` arm learns the closed length. Sent through
   `classify` instead, the Farnsworth statistics starve and a pause folds
   into the gap pair. Symptom if violated: the four Farnsworth/pause tests
   named below split every character into its own word.

## Measured (this branch)

- Ideal-envelope sweep, `TO1P DE ED1P ED1P K` answering `CQ CQ CQ DE ED1P
  ED1P K` (hops per dit 18 -> 28/30/32/34/38, 28 -> 18, 22 -> 34,
  16 -> 28; 2 s and 3 s pauses): without the recheck 0 of 16 exact
  (`T O1P`, `T O 1P`, `T TTT 1 P`; `P` for `TO1P` after the slower
  sender); with it 16 of 16.
- `crates/manta-engine/tests/turn_boundary.rs`, keyer fist at 20 dB through
  the full pipeline: 25 -> 16 WPM after 2 s, seeds 1-3, exact with the
  recheck; seed 1 reads `T O1P DE ED1P ED1P K` without it. 25 -> 25 WPM
  after 3 s stays exact.
- Unchanged: all `manta-decode` unit tests (including the four
  Farnsworth/pause tests `legacy_bootstraps_heavy_farnsworth`,
  `legacy_heavy_farnsworth_survives_a_dropped_dit`,
  `legacy_pauses_after_one_char_words_do_not_merge_later_words`,
  `legacy_one_char_words_after_a_false_rebuild_do_not_confirm_it`),
  `speed_step` (MAN-544), `golden_vw` and `docs_consistency`.

The plan's prototype (same design, measured with the research's two-turn
generator) reported the ticket's literal scene 4/6 -> 6/6 exact over
seeds 1-6 and a 30-scene speed-ratio sweep 13/30 -> 30/30; that generator is
not in the repository and was not rerun here.

## Known limits (accepted, not fixed here)

- **Latency while buffering.** The resumed signal's characters wait until
  the fresh pair confirms, 16 marks arrive or the track ends. A short turn
  (`R`, `TU`, `K`) followed by more silence under the 5 s hang waits for the
  next mark or the track's close. Nothing is lost; it is late.
- **A second pause inside the buffer opens no recheck of its own.** If a
  short answer of under 5 marks is followed by another pause and the first
  sender, the fresh estimate can mix both senders' marks. The cap and the
  confirmed-only adopt bound it; a per-pause resolution is a follow-up.
- **Outlier marks in the fresh init.** A noise blip that passes debounce
  can land in the fresh tracker's 5-mark init, as it can in a new track's
  warm-up, and push the fresh dit outside the band. The cost is the
  same-sender cold reset the DORMANT wake already does at 5 s.
- **Demod threshold before readiness.** The demod keeps the learned dit
  until resolution, as a fresh track's warm-up keeps its default; the lag
  ends at the fresh pair's readiness.

## Not covered

- Fading channels and hand-sent answerers at a different speed were not
  measured. A Farnsworth-spaced answerer at a different speed was not
  measured either: the trigger also arms on a heavy-Farnsworth sender's own
  long word gaps, and restores there (the four tests above).
- The 2026-12-16 40 m recording's `W A 4Q K V` case: the recording is not in
  the repository.
- MAN-608 (per-sender spacing) and the HSMM engine's own timing.
- The thresholds are internal constants, not TOML keys.
