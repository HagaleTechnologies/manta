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
the resumed signal's marks determine whether to keep the learned timing
(`crates/manta-decode/src/decoder.rs`, `try_close_turn_pause`,
`buffer_turn_run`, `resolve_turn_recheck`; SPEC §4.1 **Turn-boundary
recheck**).

1. **Trigger.** A live gap whose closed length is at least
   `TURN_BOUNDARY_MS` (1200 ms) and which
   `SenderTiming::is_pause` calls a pause (at least `max(15, 4 x char gap)`
   dits). 1.2 s is below every bench turn pause
   (`scripts/spot_bench/synth.py` draws 1.5-4.0 s) and the ticket's 2 s and
   3 s, and above a standard-spacing 7-dit word gap from 7 WPM up; below
   7 WPM the 15-dit `is_pause` floor is what keeps ordinary word gaps from
   arming a recheck. The trigger uses the closed length after a 7-dit
   flush or when the demod held the preceding single mark past that flush.
2. **Buffer.** The learned `SpeedTracker` is held aside, a fresh one is
   installed, and the resumed runs buffer in `pending` as warm-up buffers
   them; marks feed the fresh tracker only. The decoder finishes the
   preceding character before it installs the fresh tracker.
3. **Resolve** when the fresh dit/dah pair is ready and confirmed
   (`SpeedTracker::is_confirmed`), or after `TURN_RECHECK_MAX_MARKS` (16)
   marks, or at the next qualifying pause, end-of-signal, an input gap
   (MAN-202) or a bookkeeping close (`finish_speed_only`). A qualifying
   pause closes the buffered turn before the next turn contributes marks.
   - **Adopt** the fresh estimate only when its pair is confirmed and its
     ratio to the learned dit is outside the inclusive
     `TURN_CORROBORATE_RATIO` band (0.8–1.25). The gap classifier, the flushed
     one-character-word gaps and the sender timing reset (`on_speed_switch`,
     as a MAN-544 bank switch resets them), the bank's challengers are
     cleared, and the reported speed is reseeded from the replayed gaps
     (MAN-265).
   - **Restore** the learned tracker otherwise. Its `TimingUpdate`
     observation counts continue across the pause.
4. **Replay** the buffered runs in order. On restore they go through the
   live path (the restored tracker has not seen their marks); on adopt as
   the warm-up replay sends them (the fresh tracker has). A buffered space
   that outran the flush threshold inside a word is replayed as the live
   flush handled it (pitfall 2 below). The pause that closes a buffered turn
   replays with that turn.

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

1. **Arm after the one-character-word bookkeeping.** The live run path
   checks the pause in the learned tracker's units. It handles the gap,
   including any `observe_single_flush` bookkeeping, before it installs
   the fresh tracker. Before readiness a fresh tracker can have a zero dit
   estimate. Using it for this bookkeeping pushed `inf` into the
   Farnsworth rebuild and merged words in the heavy Farnsworth tests.
2. **The replay must re-run the flush.** A buffered space that outran
   `flush_threshold_dits x unit` was flushed live by `check_flush` at the
   threshold crossing; `classify` never saw it. `replay_flush_gap` mirrors
   `check_flush` (`check_flush_edge` for `edge-legacy`) at that crossing,
   then the `word_flushed` arm learns the closed length. Sent through
   `classify` instead, the Farnsworth statistics starve and a pause folds
   into the gap pair. Symptom if violated: the four Farnsworth/pause tests
   named below split every character into its own word.

## Synthetic measurements

Using the research's Appendix A generator and the repaired build's
`manta decode --json` at 20 dB SNR:

- The literal 25-to-16 WPM exchange decoded exactly on all six seeds.
  The research baseline decoded four of six.
- The 2 s pause sweep decoded all 30 scenes exactly across ten speed
  pairs. The baseline decoded 13 of 30.
- The 25 WPM sender's return after 3 s decoded exactly on all three
  seeds. The element-gap count rose from 40 to 42 at the first
  post-pause timing update on each seed. The dit period stayed between
  48.0 and 48.9 ms at those updates and the preceding ones.
- Across 48 same-speed scenes and four fists, total Levenshtein distance
  matched the retained-timing baseline at 134 edits. The totals were
  0 for keyer, 23 for k4ewg, 75 for bug and 36 for heavy.
- Both validation probes decoded exactly in the corresponding decoder
  tests and in one synthetic IQ scene each. The 25 WPM sender's short
  `TO` survived the following 16 WPM reply. A 25 WPM reply after a
  16 WPM turn ending in `E` began with `ED1P`.

Other checks on this branch:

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

## Known limits (accepted, not fixed here)

- **Latency while buffering.** A short turn can wait for its closing
  pause or the track's close before its characters are emitted. If it
  supplies too few marks to confirm a fresh pair, it uses learned timing.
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

MAN-755: `manta decode --without turn-recheck` turns this change off on one decode, for measurement; see [the MAN-755 record](2026-12-23-man755-busy-band-recall-ladder.md).
