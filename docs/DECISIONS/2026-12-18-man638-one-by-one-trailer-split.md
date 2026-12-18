# MAN-638: split a `K` or `E` trailer fused onto a US 1x1 special-event call

Date: 2026-12-18. Ticket: MAN-638 (2026-12-17 audit of canonical false
spots).

**Status:** accepted. Not yet graded on the 2026-12-17 recordings, which
were not available where this was built (see Consequences).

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

MASTER.SCP (`crates/manta-spot/data/master.scp`, 50,001 calls): 121 calls
match `[KNW][0-9][A-Z]K`, 103 match `[KNW][0-9][A-Z]E` and 19 match
`[KNW][0-9][A-Z]EE`. `W2T`, `W2TK`, `W2TE` and `W2TEE` are absent.

## Decision

- **D1. Where the split happens.** At word completion in the validator's
  `WordBoundary` arm, on every piece the existing path produces: after
  `split_word` when `[spot] resegment` is on, and on the whole word when it
  is off. The ticket's "canonical mode" is the spot policy level every spot
  carries today, and the default profile spotted `W2TK` too, so a
  profile-gated fix would leave the bug in the default output. The split
  happens before the rival ledger observes the word, so `W2TK` is never a
  candidate or a rival, and `support.rs` is unchanged.
- **D2. The rule** (`resegment::split_trailer`). Split a word into
  `[0..3, 3..4]` only when all of these hold: the word is exactly 4 ASCII
  characters; its first 3 are a US 1x1 shape (`K`, `N` or `W`, a digit, a
  letter); the 4th is `K` or `E`; the reference list does not hold the
  whole word; and `ok_call` (plausible, allocated, not blocklisted) accepts
  the head. The split `K` is a word of its own, so it ends the turn exactly
  as it does after a normal word gap.
- **D3. `EE` is out of scope.** `<1x1>EE` is a 1x3 call shape, the most
  common US format. A prototype that also split it busted the repo's own
  test calls `K5AEE`, `K5BEE` and `K5CEE`
  (`validator::tests::dedupe_sweeps_periodically_even_when_no_track_ever_closes`
  and `a_track_left_open_pins_dedupe_memory_for_at_most_the_lag_cap`).
  `W2TEE` needs a support-based rule and is a follow-up (MAN-657). The ticket's
  scenario sends `W2T K`, so its "does not spot W2TEE" clause holds without
  it.
- **D4. Accepted residual risk.** An unlisted real 1x2 call ending in `K` or
  `E` (for example a `W2TK` holder not on MASTER.SCP) now spots as its 1x1
  head. The reference-list guard protects the 121 + 103 listed ones. With
  no reference list loaded, every such word splits. The risk is not
  hypothetical: the repo's RBN fixtures name `N1AE` (an RBN skimmer node,
  `crates/manta-cli/tests/fixtures/rbn_busts/rbn-20261217.csv`) and `K7EK`,
  neither on MASTER.SCP. The unit test pins `N1AE` splitting, so the
  support-based follow-up (D3, MAN-657) has a baseline to change: it should split
  only when the 1x1 head is also heard alone, and keep a whole word the
  track or station memory already confirmed.
- **D5. Unchanged.** `join_len` still refuses to rejoin `W2T` + `K` (`K` is
  a keyword) and `W2T` + `E` (the extension guard needs the joined call on
  the reference list). Leading-`E` head glue (`EW2T`, which is on
  MASTER.SCP) is a separate defect and is not handled here. Gap
  classification in `manta-decode` is not changed.

## Consequences

- Decoder output changes (CHANGELOG `### Decoder output`): a fused
  `<1x1>K` or `<1x1>E` the reference list does not hold spots as the 1x1
  call, under every profile.
- `crates/manta-spot/tests/golden_man638_trailer.rs` pins the validator
  behaviour with hand-built events, with `resegment` off and on, and checks
  that a listed `K0IK` still spots whole with the bundled tables.
- Grading against the 2026-12-17 recordings
  (`/Volumes/data/manta-rec/20261217/`) is outstanding; the recordings were
  not available in the build environment.
