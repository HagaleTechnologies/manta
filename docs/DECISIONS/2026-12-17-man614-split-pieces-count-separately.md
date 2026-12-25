# MAN-614: copies of a call split from one fused word count as separate repetitions

Date: 2026-12-17. Ticket: MAN-614 (found by Codex review round 2 on
manta#669, deferred per the review convergence policy).

**Status:** accepted. The B2 before/after measurement is outstanding (see
Consequences).

## Problem

With `[spot] resegment = true` (MAN-607), a fused word such as
`IO0AIO0ATEST` is split into `IO0A IO0A TEST`. `split_word` in
`crates/manta-spot/src/validator.rs` gives each piece a share of the word's
sample span in proportion to its characters. Each piece ended exactly where
the next one started, so adjacent pieces shared one boundary sample.

Spans are closed intervals (`gate::overlaps`, MAN-200 D2), so a shared
sample reads as "the same samples decoded again". Three consumers dropped
the second copy as a replay of the first:

- the repetition gate (`RepetitionGate::record_span`);
- the rival support ledger (`SupportLedger::observe_span`), which also saw
  every piece end at the fused word's boundary, not at its own end;
- the fusion lattice (`EvidenceLattice::add`), which filed it as a
  duplicate.

Under `[spot] repetition_count = "every_copy"` (MAN-609) a doubled call is
meant to count twice, as CW Skimmer counts it. It counted once.

## Decision

1. `split_word` ends every non-last piece one sample before the next piece
   starts: `at(r.end).saturating_sub(1).max(at(r.start))`. The clamp keeps
   a piece from ending before it starts. The last piece keeps the word's
   end, as before.
2. The `WordBoundary` arm passes each completed piece's own `end_ts` to the
   ledger, instead of the fused word's boundary sample. For an unsplit
   word `end_ts` is already that boundary, so nothing changes there.

`gate::overlaps` stays closed. Making it half-open would change the gate,
the ledger and the lattice at once, and a zero-width span would no longer
overlap itself. Real consecutive words never share a sample; only split
pieces did.

Strict counting is unchanged: its message word gap of 3 folds two copies
with consecutive word numbers into one repetition, in the gate and in the
ledger. Replays still count once: an exact or shifted replay of a counted
piece overlaps that piece's span.

## Evidence

One track decodes `IO0AIO0ATEST` as a single word (characters at sample
1000, 1100, ..., boundary at 2200), with re-segmentation on. Measured on
this branch with a scratch test, before and after the change:

| Setting | Piece spans | `IO0A` reps (1st, 2nd) | Spots | Ledger reps / conf sum | Lattice added / duplicates |
|---|---|---|---|---|---|
| `every_copy`, before | (1000,1400) (1400,1800) (1800,2200) | 1, 1 | 0 | 1 / 0.95 | n/a |
| `every_copy`, after | (1000,1399) (1400,1799) (1800,2200) | 1, 2 (spotted) | 1 | 2 / 1.9 | n/a |
| `every_copy` + fusion, before | as above | 1, 1 | 0 | 1 / 0.95 | 1 / 1 |
| `every_copy` + fusion, after | as above | 1, 2 (spotted) | 1 | 2 / 1.9 | 2 / 0 |
| strict + fusion, before | as above | 1, 1 | 0 | 1 / 0.95 | 1 / 1 |
| strict + fusion, after | as above | 1, 1 | 0 | 1 / 0.95 | 2 / 0 |

Tests that pin this:

- `validator::tests::two_copies_split_from_one_fused_word_count_as_two_repetitions`:
  disjoint piece spans, the second copy at `reps == 2` and spotted, one
  `IO0A` spot, ledger `reps == 2`.
- `validator::tests::split_copies_still_count_once_under_strict`: both
  copies withheld for repetition at `reps == 1`, no spot, ledger
  `reps == 1`.
- `validator::tests::split_copies_are_separate_fusion_lattice_copies`: with
  fusion on, the lattice adds both copies (2 added, 0 duplicates) under
  either counting rule.
- `gate::tests::spans_sharing_one_sample_count_once`: spans that share one
  sample still count once.
- `gate::tests::a_replay_of_disjoint_pieces_still_counts_once`: two
  disjoint pieces count 2; an exact and a shifted replay leave it at 2.

All `manta-spot` tests pass (439 lib tests and the nine golden files).

## Consequences

- Decoder output changes only with `resegment` on, so the default profile
  (`resegment` off) is unchanged. With `every_copy` (the permissive
  profile), a call doubled inside one fused word now spots on its second
  copy.
- With `repetition_fusion` on, the lattice now keeps the second copy as an
  observation instead of a duplicate, under either counting rule. It does
  not add a repetition under strict counting, but it is one more vote in
  the lattice's per-position majority. That can move a fused result in the
  canonical profile, though no test here shows it doing so. Two copies
  of a call sent with clean word spacing already reach the lattice as two
  copies; split pieces now match them.
- B2 is not measured. The recording
  (`B2_20251129_000000_7080kHz.source.wav`, SHA-256 in
  `crates/manta-testkit/audio-corpus/manifest.json`) and its RBN truth are
  not in git, and this change was built where neither was available. The
  ticket expects a small gain in true spots for the permissive profile. The
  baselines to compare against
  ([MAN-607 record](2026-12-16-man607-resegmentation-and-spot-yield.md)):
  permissive 406 true / 11 false (97.4%), canonical 385 true / 7 false
  (98.2%). Recipe, run on this branch and on its base with each profile
  from `scripts/spot_bench/README.md`:

  ```sh
  cargo build --release --locked -p manta-cli
  target/release/manta decode crates/manta-testkit/audio-corpus/B2_20251129_000000_7080kHz.source.wav \
    --config <profile.toml> --center-freq-hz 7080000 --json > b2.json
  python3 scripts/score-against-rbn.py b2.json \
    crates/manta-testkit/audio-corpus/ground-truth/B2_20251129_000000_7080kHz.rbn.csv \
    --capture-start 2025-11-29T00:00:00Z --sample-rate-hz 192000
  ```

  Watch the false-spot count: doubled calls now give the ledger more
  support, which can change variant arbitration.
- Per-character timestamps for split pieces, instead of interpolation,
  stay open as the MAN-607 record lists them.

MAN-755: `manta decode --without split-copies` turns this change off on one decode, for measurement; see [the MAN-755 record](2026-12-23-man755-busy-band-recall-ladder.md).
