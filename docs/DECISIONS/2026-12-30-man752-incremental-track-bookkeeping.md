# MAN-752: track bookkeeping is repaired where tracks changed, not rebuilt every hop

Date: 2026-12-30. Ticket
[MAN-752](https://linear.app/hagale/issue/MAN-752): on a busy band the track
manager rebuilt, every hop (375 a second), the channel-to-owner table and the
sorted index of track centres. On 20 m alone on a Pi 4 its per-hop track
bookkeeping was 16.7% of samples, about 24 CPU-seconds of a 145 CPU-second
300 s run (MAN-747 profile, origin/main `096b083e`).

## Decision

This change is the first slice of the MAN-752 plan. It keeps every decision
the detector makes and every byte it decodes, and changes only how three
pieces of bookkeeping are kept.

- **Owner table.** `recompute_ownership` still leaves `owner_of` equal to
  clearing it and writing every track's owned channels in ascending id (the
  highest id wins). It now keeps the `(id, owned channels)` list it last
  built from and repairs only channels whose claimants changed since then
  (a birth, a close, a centre rounding into a new bin), plus every channel
  `spawn` overwrote since then (`owner_overlay`). A repaired channel is
  cleared and refilled from every claimant in ascending id. A hop that
  changed no claim writes no channel. The spawn pass's overlay is unchanged:
  an integer birth still writes its id over all three of its channels,
  and old-only channels of a replaced live id keep their value until the
  next repair. A phase-positioned birth's `recompute_ownership` still
  restores every earlier overlay of the pass.
- **Centre index.** `CenterIndex::refresh` rebuilds an index in place. Ids
  already present keep their previous position order and take their new
  centre, ids that left are dropped, and new ids are appended. One sort then
  restores `(position, id)` order, and it is skipped when that order already
  holds. `(position, id)` is a total order over distinct ids, so the result
  is the index `CenterIndex::new` builds. The manager keeps one index and
  refreshes it at the pre-drive snapshot and at the start of the spawn pass,
  as before. The pre-drive snapshot rule (SPEC-decode-core §2.5) is
  unchanged.
- **Merge index.** Merge used to build a third index after the spawn pass.
  The spawn pass's index already holds every centre after its births, since
  `spawn_positioned` inserts each one. Merge now takes that index. Merge
  reads only its sorted, exact-distance candidate list, so the index's
  internal order cannot change a merge.
- **Spawn scan screen.** The spawn scan's primary slot tests `rise[k]` and
  `is_local_peak(k)` before it computes the phase position and admission.
  Every condition in that conjunction takes `&self` and has no side effect
  outside test-only counters, so the verdicts are the same. The k+1 slot,
  the funnel census and its admission verdicts are unchanged.
- **Neighbour-mask edges.** With `detector.neighbour_mask` on, the hop used
  to compute every channel's keying edge and recent peak, then rotate the
  three-hop lookback, before any track read them. Only the decoder channel
  and the two channels on each side are ever read. `EdgePeakCache` now
  computes a channel on its first read in the hop, with the same
  oldest-first fold and `f64::max` expressions, and the lookback rotates
  after the drive's last read. `nh_push` and its release timing are
  unchanged.

## Equivalence

Test builds check the new paths against the old ones on every hop of every
track test, not only in the new tests. `take_center_index` asserts its
refreshed index equals a fresh `CenterIndex::new` bit for bit. Merge asserts
the spawn pass's index holds exactly the post-spawn centres. Each
neighbour-mask read asserts the hold decision the whole-band pass gives.

| Test | Checks |
| --- | --- |
| `track::tests::incremental_owners_match_the_old_spawn_pass` | 20,000 random steps on a 64-channel manager: integer and phased births, id wraps onto live and unused ids, centre moves across the seam, closes, clears. Each step compares `owner_of` with the old overlay or full rebuild. |
| `track::tests::hop_owner_table_matches_the_old_rebuild` | A churning 512-channel scene through `step_hop`. After every hop `owner_of` equals the old full rebuild. |
| `track::neighbours::tests::incremental_index_matches_a_fresh_snapshot` | 300 sequences of 30 refreshes covering drift, seam crossings, duplicates, births, closes to empty, and tiny negative and non-finite centres. Each refresh's entry bits and `any_near` visit lists equal a fresh build. |
| `track::tests::hop_uses_the_same_centres_at_each_pass` | The churning scene with the in-path checks on, and the drive's pre-drive snapshot. |
| `track::tests::spawn_arbitration_matches_the_old_scan` | Two managers take identical complex hops, one with the old unscreened scan (test-only `spawn_scan_unscreened`). Tracks, centres, owner tables and spawn counts are equal after every hop. |
| `track::tests::on_demand_neighbour_edges_match_the_full_band_pass` | 3,000 random hops with zero to three previous buffers, threshold-exact edges, repeated reads, tiny spans and a stamp wrap. Then a keyed scene through `step_hop` with the mask on, where every read is checked against the whole-band pass taken before rotation. Moving the rotation before the reads fails it. |
| `track::tests::incremental_merge_candidates_match_the_old_scan` | 2,000 rounds of positioned births into the spawn index, id wraps, and centre moves across 1.0, onto ties and over the seam. Merge candidates from the spawn index and from a refreshed index equal the old all-pairs scan. |
| `track::tests::steady_hops_skip_bookkeeping_rebuilds` | At 150 tracks, 20 steady hops and a same-bin drift repair no owner channel and run no centre sort. One close repairs exactly three channels. |

The MAN-524 read-budget tests and every existing track test pass unchanged.

## Bench status

Not measured in the implement container: it has no `perf`, no Pi 4 and no
frozen corpus. These stay open on the ticket:

- the Pi 4 `perf` run on the 300 s 20 m recording (scenario 1, under 10
  CPU-seconds);
- byte-identical `manta decode --json` across the frozen corpus and
  `ab_gate.sh` printing `GATE PASS` (scenario 2);
- the same-host `decode_fingerprints` base/candidate comparison (plan AC8).

## Limits and follow-up

Not done in this slice: one bounded geometry traversal per selection
snapshot for exclusivity, the straddle neighbour and adjacent-peer power,
and a maintained merge-pair set. Those rows of the MAN-747 profile
(exclusive selection, decoder channel choice, merge scan, adjacent-peer
power) are unchanged, and so is the neighbour history push (`nh_push`). Without
them the ticket's under-10-CPU-second target is unlikely to be met.
Each check computes `owned` for every track, so a repair costs O(tracks)
per call, not O(channels + tracks).
