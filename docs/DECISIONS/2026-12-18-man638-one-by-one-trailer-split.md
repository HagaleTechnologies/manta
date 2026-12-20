# MAN-638: split a `K` or `E` trailer fused onto a US 1x1 special-event call

Date: 2026-12-18. Ticket: MAN-638 (2026-12-17 audit of canonical false
spots).

**Status:** accepted. The owner replayed the first version (PR #708 at
`70a2525f`) on two 2026-12-17 clips (MAN-668): it removed the false `W2TK`
but spotted no `W2T` in either clip. D6 below fixes the cause for the
cleanly copied clip. The revised version is not yet graded on the
recordings (see Consequences).

## Problem

RBN logged the special-event call `W2T` all day on 2026-12-17. manta spotted
it as `W2TK` (rp20m_22 21:14:43Z, rp20m_23 22:51:16Z, rp40m_23 23:03:04Z)
and `W2TEE` (rp20m_21 20:43:42Z), each as a canonical CQ spot.

The sender keys the go-ahead `K` (or a dit `E`) about 2 to 2.5 dits after
the call. The decoder's gap classifier reads that gap as a character gap
and emits one word, `W2TK`. Nothing downstream split a trailing token:
`split_fused` only strips leading frames, `decompose` needs 5 or more
characters, and `join_len` only joins. `W2TK` passed grammar, cty and
repetition and was published.

## Reproduction

Synthesized audio through `manta_engine::decode_samples`: 8 cycles of
`CQ POTA CQ DE W2T`, a gap, the trailer and a 2 s pause; 20 WPM, SNR 20 dB,
96 kS/s, centre 14 060 000 Hz, signal at 14 052 000 Hz, noise seed 7.
"Canonical profile" means `resegment = true` and
`repetition_fusion = true`.

| Scene | before (both profiles) | after (both profiles) |
|---|---|---|
| `K` after a 7-dit gap (control) | `W2T` (0.86) | `W2T` (0.86) |
| `K` after 2.5 dits | **`W2TK`** (0.73) | `W2T` (0.87) |
| `K` after 2.0 dits | **`W2TK`** (0.69) | `W2T` (0.97) |
| `E` after 2.5 dits | **`W2TE`** (0.69) | `W2T` (0.87) |
| `K` gaps 2.5, 2.5, 7 per cycle (mixed habit) | **`W2TK`** only | `W2T` (0.97) |
| `K` after 2.5 dits, SNR 5 dB, canonical | not run | `W2T` (0.35) |
| listed `K0IK` + `K` after 7 dits (default) | not run | `K0IK` (0.64), kept whole |
| `EE` after 2.5 dits | **`W2TEE`** (0.59) | unchanged (D3) |

Every spot above is `spotType Cq`, `policyLevel canonical`, at 14052.0 kHz.
`crates/manta-engine/tests/man638_one_by_one_trailer.rs` pins the 2.5-dit
`K`, the 2.5-dit `E` and the mixed-habit rows under both profiles.

MASTER.SCP (`crates/manta-spot/data/master.scp`, 50,000 calls): 121 calls
match `[KNW][0-9][A-Z]K`, 103 match `[KNW][0-9][A-Z]E` and 19 match
`[KNW][0-9][A-Z]EE`. `W2T`, `W2TK`, `W2TE` and `W2TEE` are absent.

### The owner's replay of the first version (MAN-668)

The owner decoded two 2026-12-17 clips on their bench host with PR #708 at
`70a2525f` and with main at `e0983085`, canonical profile (`resegment`,
`repetition_fusion` and `neighbour_mask` on). The comment on MAN-638
holds the commands and outputs; the IQ is not in this repository.

| Clip | main | first version |
|---|---|---|
| rp20m_23 22:47–22:52Z, `W2T` at 14051.0 kHz | `W2TK` (canonical CQ, 22:51:17Z) | none |
| rp20m_22 21:10–21:17Z, `W2T` at 14052.0 kHz | none | none |

Neither binary spotted `W2TEE`. The decoder copied `CQ DE W2T K` as
separate words in rp20m_22, so the missing `W2T` was not a trailer
problem. Replaying the owner's timestamped words through the validator
(`crates/manta-spot/tests/golden_man638_trailer.rs`) found two causes:

- `W2T`'s pattern `W2@` is not in `patterns.lst`, so it needed 5
  repetitions within 90 s (MAN-95). `W2TK`'s pattern `W2@@` is common and
  needed 2, which is why main spotted the fused form. A station that sends
  its call once per CQ, 44 to 81 s apart, cannot reach 5 in 90 s. In
  rp20m_22 `W2T` reached 3, the third from `CQDEW2TK` after the split.
- In rp20m_23 `CQCQSEW2TK` stays whole (`SE` is not a frame), so `W2T` has
  2 copies. Even at 2 it loses variant arbitration to the two unsplit
  `W2TEE` words (`Rival { call: "W2TEE", reps: 1 }`).

## Decision

- **D1. Where the split happens.** At word completion in the validator's
  `WordBoundary` arm, on every piece the existing path produces: after
  `split_word` when `[spot] resegment` is on, and on the whole word when it
  is off. The ticket's "canonical mode" is the spot policy level every spot
  carries today, and the default profile spotted `W2TK` too, so a
  profile-gated fix would leave the bug in the default output. The split
  happens before the rival ledger observes the word, so a split word never
  becomes a candidate or a rival in its fused form.
- **D2. The rule** (`resegment::split_trailer`). Split a word into
  `[0..3, 3..4]` only when all of these hold: the word is exactly 4 ASCII
  characters; its first 3 are a US 1x1 shape (`K`, `N` or `W`, a digit, a
  letter); the 4th is `K` or `E`; neither MASTER.SCP nor the operator
  allowlist holds the whole word; and `ok_call` (plausible, allocated, not
  blocklisted) accepts the head. The split `K` is a word of its own, so it
  ends the turn exactly as it does after a normal word gap.
- **D3. `EE` is out of scope.** `<1x1>EE` is a 1x3 call shape, the most
  common US format. A prototype that also split it busted the repo's own
  test calls `K5AEE`, `K5BEE` and `K5CEE`
  (`validator::tests::dedupe_sweeps_periodically_even_when_no_track_ever_closes`
  and `a_track_left_open_pins_dedupe_memory_for_at_most_the_lag_cap`).
  `W2TEE` needs a support-based rule and is a follow-up (MAN-657). The ticket's
  scenario sends `W2T K`, so its "does not spot W2TEE" clause holds without
  it.
- **D4. Accepted residual risk.** An unlisted real 1x2 call ending in `K` or
  `E` (for example a `W2TK` holder absent from both lists) can spot as its
  1x1 head. The reference-list guard protects the 121 + 103 listed ones.
  The operator allowlist also protects exact calls in either profile when
  MASTER.SCP lacks the call or is unavailable. The risk is not
  hypothetical: the repo's RBN fixtures name `N1AE` (an RBN skimmer node,
  `crates/manta-cli/tests/fixtures/rbn_busts/rbn-20261217.csv`) and `K7EK`,
  neither on MASTER.SCP. The unit test pins `N1AE` splitting without
  either list's protection, so the support-based follow-up (D3, MAN-657)
  has a baseline to change: it should split
  only when the 1x1 head is also heard alone, and keep a whole word the
  track or station memory already confirmed. D6 makes this more likely:
  the split head now spots after 3 copies within 90 s instead of 5.
- **D5. Unchanged.** `join_len` still refuses to rejoin `W2T` + `K` (`K` is
  a keyword) and `W2T` + `E` (the extension guard needs the joined call on
  the reference list). Leading-`E` head glue (`EW2T`, which is on
  MASTER.SCP) is a separate defect and is not handled here. Gap
  classification in `manta-decode` is not changed.
- **D6. US 1x1 calls get the listed repetition tier**
  (`pattern::Table::admission_tier`, used for every repetition requirement
  in the validator). A call that is exactly `K`, `N` or `W`, a digit and a
  letter (a portable suffix is ignored, as in `pattern_of`), whose pattern
  `patterns.lst` does not hold, needs 3 repetitions at
  `validation_level = "normal"` instead of 5. Its decision still reports
  `patternTier` `unlisted`, with `requiredReps` 3. The FCC issues these calls for special events,
  and MASTER.SCP does not carry them, so the missing pattern is not
  evidence that the shape is rare. 3 is the tier `N8@`, the one US 1x1
  pattern the list holds, already has. MAN-95's decision 4 (absence makes
  a pattern unlisted) still holds for every other shape. The common tier
  (2) would have spotted rp20m_22 at its second copy, but it doubles the
  loosening for a 3-character shape that call fragments and noise produce
  more easily, so it waits for a graded run. `patterns.lst` and
  `Table::tier` are unchanged, so list refresh checks still see the raw
  tier.

## Consequences

- Decoder output changes (CHANGELOG `### Decoder output`): a fused
  `<1x1>K` or `<1x1>E` absent from MASTER.SCP and the allowlist can spot
  as the 1x1 call under either profile. An unlisted US 1x1 call spots after 3
  repetitions within 90 s instead of 5 (D6).
- On the owner's rp20m_22 words this version spots `W2T` as a canonical
  CQ at 14052.0 kHz, on its third copy (21:14:38Z). On the rp20m_23 words
  it spots `W2T` as a confirmed canonical CQ at 14051.0 kHz (22:51:11Z),
  and neither `W2TK` nor `W2TEE`. There `CQCQSEW2TK` stays whole, so `W2T`
  has two exact copies, and repetition fusion supplies the third of the 3
  D6 requires (decision `confirmation` `Fused`). With repetition fusion
  off, that window spots nothing. Both clips are pinned in
  `golden_man638_trailer.rs`, which replays them with `resegment`,
  repetition fusion and the bundled tables on. These are text stand-ins
  for the owner's decoder words, not a decode of the recordings.
- `crates/manta-spot/tests/golden_man638_trailer.rs` pins the validator
  behaviour with hand-built events, with `resegment` off and on, and checks
  that a listed `K0IK` still spots whole with the bundled tables.
- Grading this version against the 2026-12-17 recordings
  (`/Volumes/data/manta-rec/20261217/`) is outstanding, for the `W2T`
  spots and for false spots D6 may add on other 1x1-shaped words; the
  recordings were not available in the build environment.
