# MAN-820: a copy that lost its final dit to the debounce joins the clean copy it matches

Date: 2026-12-26. Ticket: MAN-820. Baseline: main `beae970`. Status:
accepted. Changes decoder output.

## Problem

MAN-818 ([record](2026-12-25-man818-kiwi-hop-phase-parity.md)) found a weak
call (−7.5 dB, 31 WPM) on the 20 m KiwiSDR recording that the decoder copies
in full and that is still spotted or withheld depending only on where the
2.67 ms analysis hop grid falls on its keying: shifting the stream start by
a quarter hop flips it, at every KiwiSDR rate. In three of the four phases
the last character of the second copy loses a dit, the copy reads as a
different valid call, and both copies are withheld by the 2-copy repetition
rule.

## Root cause

The demodulator's debounce (SPEC §3.3, 12 ms = 5 hops at the default) merges
any run shorter than 5 hops into its neighbours
(`crates/manta-decode/src/envelope.rs`, `Demod::step`'s merge branch). A
weak final dit truncated by noise measures about 4.3 hops, so it reads as 4
or 5 hops depending on the hop grid's phase. At 4 hops the debounce absorbs
it into the space that ends the character, and `C` (`-.-.`) reads `K`
(`-.-`). Almost every Morse prefix is a glyph, so the beam sees a clean `K`
with no ambiguity; the damaged copy reads `DL3ABK`, a valid call, at the
same 0.3 confidence floor every weak word has. The repetition gate keys on
the exact string, so the clean copy (`DL3ABC`) stays at 1 of 2. Track birth,
confirmation and the decoder lease are unaffected (MAN-818's diagnosis).

The research's two-copy testkit scene reproduces it (`CQ DE DL3ABC DL3ABC K`,
31 WPM, −4 dB, copies 72 s apart, 12 kS/s, seed 4): the raw key transitions
of the damaged copy's last `C` are `M39 s20 M11 s16 M43 s24 M4 s107` at
shift 0 (read `K`) and `M38 s21 M11 s16 M43 s23 M5 s106` at shift 16 (read
`C`).

## Decision

The debounce is unchanged. Evidence is added on top of it, in two places:

1. **Decoder (legacy engine).** `Demod` records the first sub-debounce mark
   a confirmed space absorbs (`AbsorbedMark`: the space's start, the lead
   space before the mark and the mark's hops). No run changes. When the
   space that ends a character holds such a mark of at least
   `debounce_hops − 2` hops (3 at the default), one element gap after the
   character's last mark (lead under a character gap) and followed by at
   least a character gap (for a closed space), the decoder also decodes the
   character with that mark appended. If that reads as a different ASCII
   letter or digit, `CharDecoded` carries it in `restored: Option<Glyph>`, a
   Rust-only field that is never serialized. Both paths that end a
   character on a space are covered: the closed gap (`process_run`) and the
   7-dit flush (`check_flush`). The primary glyph, text, timing and
   confidence are unchanged, and the absorbed mark trains nothing.
   `DecodeConfig::restore_final_element` (default `true`, no TOML key)
   switches it.
2. **Validator.** When a candidate is withheld for `repetition`, there is no
   fused winner, and one of its characters has a restored glyph, the call
   read with the first such glyph (`Y`) is checked: not the candidate, not
   blocklisted, allowlisted or plausible and allocated, and with at least
   one counted copy in the repetition gate's window ending at this copy's
   own end. Then the copy is re-read as `Y` through MAN-208's refinement
   path (`apply_refinement_inner`): its support moves to `Y`, `Y` is
   re-evaluated through the normal checks, and the observation log gets a
   `cause: "refined"` revision whose trace context ends with the hypothesis
   label `final-element` (`FINAL_ELEMENT_HYPOTHESIS`). The re-read clears
   the word's restored glyphs, so a word is re-read at most once.

The restored reading alone never creates a spot: it only lets a copy join a
reading another copy already read as its primary text. A false spot would
need one copy that reads `Y` outright and a second copy of `X` with a short
blip in exactly the right place.

`apply_refinement_inner` now takes the reference time for its support
snapshot. MAN-208 passes `None` (the validator clock, as before, byte for
byte); the re-read passes the copy's end. In seed 4 the decision happens
about 3 s after the copy ends (word end 990784, recorded at 1027008 at
12 kS/s), and MAN-818's real pair is about 89 s apart, so counting at the
clock would drop a pair the gate counts at the copy's end.

## Measurements

The plan phase prototyped this design behind environment variables on
`115bbce` (release build, research's scenes, four quarter-hop starts 0, 8,
16, 24 samples at 12 kS/s). Histogram `{phases spotted out of 4: scenes}`:

| Scene set (40 seeds unless noted) | Main | This design | Other-call spots, main / design |
|---|---|---|---|
| DL3ABC −4 dB | `{0:15, 1:5, 2:4, 3:8, 4:8}` | `{0:15, 1:4, 2:4, 3:8, 4:9}` (seed 4: 1 → 4) | 0 / 0 |
| DL3ABC −5 dB | `{0:35, 1:2, 3:2, 4:1}` | `{0:34, 1:3, 3:2, 4:1}` (seed 4: 0 → 1) | 0 / 0 |
| DL3ABS −4 dB | `{0:12, 1:4, 2:7, 3:5, 4:12}` | identical | 0 / 0 |
| DL3ABH −4 dB | `{0:13, 1:3, 2:5, 3:6, 4:13}` | identical | 0 / 0 |
| DL3ABK −4 dB (control: true call ends in `K`) | `{0:16, 1:3, 2:3, 3:6, 4:12}` | identical | 0 / 0 |
| DL3ABS −5 dB | `{0:32, 1:4, 2:1, 3:1, 4:2}` | identical | 0 / 0 |
| DL3ABC −4 dB at 96 kS/s, 24 seeds, shifts 0/64/128/192 | `{0:13, 1:2, 2:3, 4:6}` | identical | 0 / 0 |

On this branch, `crates/manta-engine/tests/man820_final_element_hop_phase.rs`
renders seed 4 of the DL3ABC −4 dB set with the research's generator and
decodes it at the four phases through `manta_engine::decode_samples`: it
prints `MAN-820 DL3ABC: restore on 4/4 phases, off 1/4`, with no other call
spotted in any phase (AC6).

The lost-final-dit class is rare in these scenes (about 1 seed in 40 at
−4 dB). The other scenes spotted in 1 to 3 phases fail for other reasons
(insertions, word breaks, mid-word dits) that this ticket does not name and
this change does not touch.

## Alternatives rejected

- **D1. Change the debounce.** Every global setting the research measured
  (3, 4, 6 hops) is worse or mixed. Keeping a short final mark as the
  primary reading recovered seed 4 but lost seeds 12, 14 and 20 (a blip
  after the `E` of `DE` became a dit): 16 → 14 scenes in at least 3 phases.
  Interpolated sub-hop run lengths would make the decision phase-independent
  but at the 12 ms threshold would drop the ticket's call in every phase
  (its mark measures about 4.3 hops).
- **D2. Decide in the decoder alone.** The decoder cannot tell a faded final
  dit from a noise blip: both are 3 to 4 hop marks at the confidence floor,
  and blips after `E` were the common restoration in the census. A second
  copy that read the restored call outright can.
- **D3. Pair through the existing opt-ins.** `repetition_count =
  "every_copy"` and `repetition_fusion` were rejected by the research for
  precision (fusion produced `DL3AC`).
- **D8. Put the restored glyph in `alternatives`.** `docs/CLI-JSON.md`
  documents `alternatives` as empty for legacy and `docs/OBSERVATIONS.md`
  says the legacy engine offers none. It would change both public outputs
  and admit those words to MAN-208 replays and the fusion lattice.

## Limits

- **D5. Only the later copy is re-read.** The ticket's real case is a
  damaged later copy. A damaged earlier copy usually sits on a closed track,
  and `Validator` drops a track's words on `TrackClosed`, so re-reading it
  needs new gate state. No scene in the census had that order.
- The MAN-317 prior path (`prior_enabled`, default off) leaves `restored`
  `None`, and `edge-legacy`/`hsmm` never set it.
- **D6. Restore minimum 3 hops** (`debounce_hops − 2`). 1, 3 and 4 measured
  the same on DL3ABC −4 dB; lower values offer many more noise restorations
  (291 against 72 over 160 decodes) for no measured gain.

## Golden and fixture tests

No golden or fixture expectation was changed for this branch: the only edits
to existing tests add `restored: None` to literal `CharDecoded`
constructions and a `restore_final_element` row to `same_settings`' field
test, and `bash scripts/pre-push.sh` is the gate that checks the rest.
The `decode_fingerprints` comparison and the sensitivity bench
(`manta bench sensitivity --conditions awgn,good,poor --wpm 18,25,31,35
--snr-db -3,0,2,4,6,9 --duration-s 60 --trials 5`, main against the branch)
did not fit the implement phase's time budget; both are listed under owner
steps.

## Review guards

Two guards were added after self-review, beyond the plan's design. The
re-read happens only when the restored call's counted copies plus this copy
reach its repetition requirement (`counted + 1 >= required_reps`), which at
the default level is the plan's "at least one counted copy"; at a stricter
tier it keeps a re-read that cannot spot from moving support off the decoded
reading. A re-read word's refinement hint is cleared, so a MAN-208 replay,
which reads only primary glyphs, cannot move it back.

## Owner steps

Neither the 20 m recording nor the v2 frozen corpus is in the CI container.
Fill these in when they are run.

1. **The ticket's first criterion (real recording).**
   `MANTA_KIWI_RECORDING=<the MAN-758 20 m 96 kS/s recording> cargo test --release -p manta-cli --test kiwi_stream_rate a_recorded_kiwi_band_spots_the_same_calls_at_every_kiwi_rate -- --ignored --nocapture`
   passes when it prints `C: 3/4 phases` or `4/4` under `96000 S/s`. Copy
   the printed report here, the 24000 and 12000 lines included.
2. **The ticket's second criterion (frozen corpus).**
   `/Volumes/data/manta-rec/bench/tools/ab_gate.sh <origin/main build> <branch build>`
   passes when it prints `GATE PASS` and, for each of v10dw, v11dw and
   default, the branch's matched count is at least main's and its false
   count at most main's. Record the per-profile table and every slice whose
   counts moved.
3. **Fingerprints.**
   `cargo test --release -p manta-cli --test decode_fingerprints -- --ignored --nocapture | grep ^FINGERPRINT`
   on main and on the branch; list every vector whose fingerprint differs
   and why.
4. **Sensitivity bench.** `manta bench sensitivity --conditions
   awgn,good,poor --wpm 18,25,31,35 --snr-db -3,0,2,4,6,9 --duration-s 60
   --trials 5` on main and on the branch; record both recall and bogus-spot
   tables.
