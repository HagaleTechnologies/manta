# MAN-764: a fresh speed estimate after a turn pause must be corroborated by the turn's own gaps

Date: 2026-12-25. Ticket: MAN-764. Baseline: main `30d681db`. Status:
accepted. Changes decoder output.

## Problem

The MAN-755 bench verdict
([record](2026-12-23-man755-busy-band-recall-ladder.md)) found that
`fc0ed2b5` (MAN-612, the speed re-estimate after a pause of 1.2 s or more,
[record](2026-12-16-man612-turn-boundary-timing-recheck.md)) costs 8
RBN-matched spots on the busy 20 m slices `h21_rp20m_d17` and
`h23_rp20m_d20` under v10dw: 107 matched / 2 false at its parent, 99 / 2
at `fc0ed2b5`. On main, `manta decode --without turn-recheck` won back 7
matched and 1 false on those slices (98 / 3 to 105 / 2), and 12 matched for
1 more false on held-out v2 through `ab_gate.sh` (244 / 43 to 256 / 44).

## Root cause

Instrumenting `resolve_turn_recheck` on main and decoding `h21_rp20m_d17`
with v10dw (a bench-only trace build, not committed): 497 rechecks armed,
179 of them adopted the fresh estimate. The adopted fresh pairs were mostly
not a new sender. The fresh `SpeedTracker` sees marks only, and on a busy
band its five-mark init often holds one noise blip of 5 to 12 hops (13 to
32 ms) that passed the 12 ms debounce. `ClusterPair::initialize` splits at
the largest ratio, so the blip alone becomes the dit cluster. The sender's
real dits land in the dah cluster, the ratio constraint re-anchors the dah
at three blip-dits, and the pair confirms. Its dit is a third of the
learned one, well outside the 0.8 to 1.25 band, so MAN-612 adopted it.
Typical trace lines (marks and gaps in 2.67 ms hops):

| learned dit | fresh dit | buffered marks | buffered gaps |
|---|---|---|---|
| 65.7 ms | 26.7 ms | 81, 84, 29, **10**, 57 | 30, 28, 30, 7 |
| 75.5 ms | 32.0 ms | **12**, 85, 84, 85, 85 | 112, 28, 27, 140 |
| 65.6 ms | 20.0 ms | **5**, 77, 28, 86, 31 | 95, 33, 28, 26 |

Read with the adopted scale, every real dit is a dah and every element gap
(one real dit, three blip-dits) a character gap. The turn decodes as a run
of `T`s and the speed report jumps to the 60 WPM clamp, then decays at the
tracker's 0.15 per mark over tens of characters. A station's `CQ ... DE
<call> <call> K` after a pause became `CQ TTTA AT T TTT T TT TTT T TTT TTTT
...`, and the call was lost. Of the four h21 calls `fc0ed2b5` lost spots
on, two were traced to the track level, and both show blip-seeded
adoptions at the pauses just before the spots main misses.

The gaps of the same turn disagree with the blip scale: its element gaps
sit at about one learned dit (28 to 30 hops for a 29-hop dit) and at about
three fresh dits. A noise blip moves one mark, not the gaps around the real
elements.

## Decision

A fresh estimate is adopted only when the buffered turn's own gaps
corroborate it (`fresh_timing_explains_gaps`, `crates/manta-decode/src/decoder.rs`;
SPEC §4.1 **Turn-boundary recheck**):

- Take the completed inter-mark gaps of the buffer (`completed_gaps_ms`, as
  MAN-402 does over the warm-up buffer).
- Count the element gaps each dit finds: gaps between 1/√3 and √3 of it
  (`TURN_ELEMENT_GAP_DITS`, the log-scale midpoints between 1/3, 1 and 3
  dits). The dit is `dit_estimate_ms`, the unit gaps are classified in.
- Adopt only when the fresh dit finds at least one element gap and at least
  as many as the learned dit does. Otherwise restore, as for a fresh
  estimate inside the ratio band.

Why these bounds: a genuine answerer at another speed keeps adopting.
After a 16 WPM sender (28 hops per dit), a 25 WPM answerer's element gaps
(18 hops) measure 0.64 learned dits and count for both. Its character gaps
(54 hops) measure 1.93 learned dits: under a 2-dit bound they would count
as element gaps for the learned dit only and veto the adoption (the MAN-612
test `turn_answerer_at_a_faster_speed_does_not_merge_letters` failed that
way during development). √3 keeps them out. A 2:1 speed change puts the
other sender's element gaps at 0.5 or 2 learned dits, outside the band.

## Measurements

Bench host, release builds, real `v10dw.toml`; `progress-trend.py compare`
(MAN-676 rule) for h21 + h23, `ab_gate.sh` on held-out v2 for the gate.

**h21 + h23, v10dw (`compare`):**

| arm | h21 M / F | h23 M / F | sum M / F |
|---|---|---|---|
| `fc0ed2b5^` | 47 / 1 | 60 / 1 | 107 / 2 |
| main `30d681db` | 41 / 2 | 57 / 1 | 98 / 3 |
| main `--without turn-recheck` | 45 / 1 | 60 / 1 | 105 / 2 |
| this change | 46 / 2 | 62 / 1 | 108 / 3 |

Against main the change gains 10 matched spots on 6 calls and loses none.
Of the 9 calls whose matched count `fc0ed2b5` changed, it restores 5; one
h23 call stays at 1 of the parent's 3 matched spots. One h23 call gains 3
spots over both main and the parent.

**Held-out v2 (`ab_gate.sh`, against main):**

Main `30d681db` against this change. Main's decodes are the cached
`74c06d2b` reports: origin/main's decode was byte-identical to them on 7
slice/profile pairs, and `74c06d2b..30d681db` touches only KiwiSDR input
and CLI code. Slices with no change are omitted.

| slice | v10dw main | v10dw this change | Δ matched | Δ false |
|---|---|---|---|---|
| h11_rp40m_e23 | 11 / 1 | 11 / 2 | +0 | +1 |
| h19_rp30m_n02 | 4 / 0 | 5 / 0 | +1 | +0 |
| h20_rp20m_d16 | 10 / 3 | 11 / 3 | +1 | +0 |
| h21_rp20m_d17 | 41 / 5 | 46 / 5 | +5 | +0 |
| h22_rp20m_d19 | 22 / 7 | 23 / 7 | +1 | +0 |
| h23_rp20m_d20 | 57 / 1 | 62 / 2 | +5 | +1 |
| h26_rp17m_d16 | 5 / 2 | 7 / 2 | +2 | +0 |

| build | v10dw M / F | v11dw M / F | default M / F |
|---|---|---|---|
| `5d49bba8` (12-16 build, MAN-755 base) | 259 / 38 | 290 / 46 | 153 / 17 |
| main `30d681db` | 244 / 43 | 283 / 62 | 169 / 19 |
| main `--without turn-recheck` (MAN-755) | 256 / 44 | 295 / 60 | 165 / 19 |
| this change | 259 / 45 | 298 / 63 | 168 / 20 |

Under `compare`'s rule over all 33 slices (v10dw): main 244 / 29, this
change 259 / 30, `5d49bba8` 259 / 26. Every call that gains matched spots
against main is one main had lost against `5d49bba8`, except one h23 call
that gains 3 over both.

The two new false spots on the gate scorer are both readings of a call in
a turn main decoded as `T` runs:

- h23: a `DE` spot of a call that RBN spotted on the same slice, 320 Hz
  and 109 s away, outside the gate scorer's tolerance. `compare` files it
  under `rbn_near`, not as a false spot.
- h11: a `DE` spot of a station signing on a busy CQing station's frequency
  (`... 73 73 DE <call>`), the same-frequency answerer MAN-612 is about.
  The call is not in any RBN file of the corpus, as expected of a station
  that does not call CQ; main read the same stretch as `TTATTTTT T TTT TTT
  ...`. It is counted as false and could not be verified.

The ticket's second criterion (matched at least 247, false at most 43) is
met for matched (259) and missed for false (45).

## Known limits

- **The extra false spot on h21 predates this change.** Main and this
  change both report one more false spot on h21 than `fc0ed2b5^`,
  `fc0ed2b5` and `--without turn-recheck`: a bust of a real call, spotted
  twice instead of once. The decoded text of that track is identical in both arms. The first
  spot is decided while the track's frequency is fading at the end of a
  transmission, so it carries a frequency 37 Hz below the word's own span,
  and the dedupe does not join the second spot to it. Which moment the
  validator decides at depends on the track's word count, which any
  buffered recheck can shift by one. Ticket criterion "at most 2 false"
  on h21 + h23 is therefore not met (3, as on main).
- **An answerer at another speed behind a noise blip** keeps the learned
  timing for its turn, as with the recheck off: the gaps veto the blip
  scale, and the answerer's real scale was never estimated. The tracker
  then follows the new sender at 0.15 per mark, as before MAN-612.
- The thresholds are internal constants, not TOML keys. The trace build
  that counted adoptions is not in the repository.
