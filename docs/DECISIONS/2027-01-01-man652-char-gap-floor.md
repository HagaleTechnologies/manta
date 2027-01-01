# MAN-652: a per-sender character-gap floor under the word threshold

Date: 2027-01-01. Ticket: MAN-652, which replaces MAN-608 (PR #696,
closed).

## Context

On the 2026-12-16 40 m recording, hand-sent and bug-keyed stations space
their characters irregularly. One word threshold splits and merges words on
the same station. The measured gaps, from `manta decode`'s timing line:

| station | character gap (dits) | word gap (dits) |
| -- | -- | -- |
| NZ0T | 3.95 ± 1.02 | 8.61 ± 2.03 |
| WB5NHH | 3.12 ± 0.34 | 6.13 ± 2.32 |
| K4EWG | 3.19 ± 0.39 | 7.16 ± 2.09 |

PR #696 (heads 54cb87ed and 852be6ec) let NZ0T's word-gap boundary fall
into his character-gap tail. On the capture host it gave 29 copies split as
`NZ0 T`, against 24 on base `2c02883a` (MAN-649 counting, MAN-651 replay).

Base `2c02883a` predates four fixes that main `6b661b0` carries: MAN-653
(the callsign-prefix raise and corroborated short breaks), MAN-637
(ungated sender gap training), MAN-738 (the prefix raise cap) and MAN-698
(the pre-digit join). On main, the seven December 16 fixtures in
`crates/manta-decode/tests/data/man608/` already decode all 22 NZ0T copies
whole.

## Decision

The word threshold `GapClassifier::classify_probed` selects (an active
Farnsworth pair boundary, else the sender boundary, else `WORD_GAP_DITS`
5.0) is raised to at least the sender's character-gap floor: the learned
mean plus 2 learned standard deviations of the character gaps classified
on their own length. SPEC §4.2 **Character-gap floor** states the rule.

- `SenderTiming` keeps a sixth `ClassStats`, `floor_char`, trained by
  `learn_gap_in_context` from unprotected character gaps only.
  `char_gap_floor_dits` reports `mean + 2 sd` after 20 of them.
- `TrackDecoder::observe_gap_in_context` passes `protected = scale > 1.0`
  from `process_run` and refreshes both the sender boundary and the floor.
  `reset_sender_timing` clears the floor.
- `learn_gap` is `learn_gap_in_context(.., false)`. The class mapping stays
  in one method, so MAN-637 Decision 3 still holds.

### Decisions taken

1. **k = 2.0**, the ticket's "mean plus 2 standard deviations". k 2.5 and
   3.0 break ragchew guards (table below). k 2.0 keeps every guard.
2. **The floor learns from unprotected character gaps only.** A gap kept in
   a call by the MAN-653 callsign rule (`scale > 1.0`) is not evidence of
   the sender's spacing. It still trains `SenderTiming`'s character class,
   as MAN-653 decided, so `sender_word_dits`, `prefix_raise_cap_dits`,
   `is_pause` and the `TimingUpdate` output are unchanged. The floor class
   is not part of `TimingEstimates`, so no JSON field is added.
3. **"Measure" in Scenario 1 means the timing model's reported estimate**
   (`TimingEstimates`, the `mean ± sd` of `manta decode`'s timing line,
   where the ticket's figures came from). The unit test pins the literal
   5.99 with those estimates. The production-loop tests pin the behaviour.
   The EMA learns NZ0T's sd as about 0.80, not 1.02, because the boundary
   truncates the class, so the loop floor averages about 5.5 dits. Pushing
   it to 6.0 (k 2.6 and up) breaks real-fixture guards, so it is recorded
   here rather than chased.
4. **Warm-up: 20 unprotected character gaps** (MAN-608's figure). 10, 20
   and 30 gave the same replay text and MAN-637 results; NZ0T split moved
   by at most 0.2 points.
5. **The floor applies to the selected threshold on both paths** (pair and
   sender boundary), before the callsign-prefix scale. `farnsworth_active`
   holds for 88% of the NZ0T fixture gaps, so a floor on the sender
   boundary alone would miss most real gaps. The probe threshold reads the
   same floored value. The flush is unchanged: a gap at the flush is still
   a word gap.
6. **No posterior in this ticket.** `WordBoundary.confidence` has no reader
   on main, and the parser ticket that would read it could not be
   identified. A posterior written into an unread field cannot be verified,
   so `confidence` stays 1.0. MAN-608's posterior (between 0.2 and 0.8 in
   the overlap) is the follow-up for whichever ticket consumes
   `confidence`.
7. **The capture-host comparison includes main as well as base.** The bar is
   base `2c02883a`, as the ticket says. Main `6b661b0` is added because it
   already carries the four fixes above.
8. **The regression test from the NZ0T statistics** is the unit test with
   the exact estimates plus the production-loop tests on streams drawn
   from them. The measurement below is the per-sender gap distribution
   measured before the estimator changed.

## Evidence

### Prototype variants (plan phase, 100 seeds and the seven fixtures)

| Floor variant | man608 replay guards (9) | replay text vs main | MAN-637 guards | NZ0T 5-dit char / merge % / split % |
| -- | -- | -- | -- | -- |
| none (main) | pass | same | pass | 81 / 7.19 / 8.55 |
| k 2.0 on the full char class | 1 fails: `replayed_text_changes_only_pre_digit_copies` (`NZ0T K` became `NZ0TK`) | 1 line | pass | 95 / 8.75 / 4.86 |
| k 2.5 on the full char class | 2 fail (adds `say_hi_to_keeps_mains_breaks`) | 5 lines | pass | 100 / 12.44 / 2.19 |
| **k 2.0, unprotected char gaps only, N 20** (chosen) | **pass** | **identical, all 7 fixtures** | **pass** | **95 / 8.75 / 4.86** |
| k 2.5, unprotected | 1 fails (`say_hi_to_keeps_mains_breaks`; `ES H EY` became `ESH EY`) | 2 lines | not run | n/a |
| k 3.0, unprotected | 2 fail (adds `storm_keeps_mains_breaks`) | 2 lines | not run | n/a |

Cause of the full-class regression, from a gap log on `nz0t_t290`: the
protected `0 | T` gap of 7.85 dits (scale 1.5) classified `InterChar` and
trained the character class. The floor jumped from 6.07 to 7.93 dits, and
the next gap, the real `NZ0T | K` word gap at 7.64 dits, merged.
`timing::tests::protected_char_gap_does_not_raise_the_floor` pins this
case.

On the real fixtures the chosen floor raised the threshold on 42 gaps (12
on `nz0t_t25371`, 30 on `ragchew_t2`) and changed the class of none. The
fixtures cannot show a gain; only the capture-host replay measures real-data
benefit.

### Per-sender floor (`measure_char_gap_floor`, as implemented)

`cargo test -p manta-decode --locked --test man637_sender_long_run
measure_char_gap_floor -- --ignored --nocapture`, 100 seeds of 600 words,
the MAN-637 generator:

| Sender (600 words) | rule | threshold p10 / median / p90 (dits) | 5-dit gap is char | learned char | floor mean | merge % / split % |
| --- | --- | --- | --- | --- | --- | --- |
| NZ0T | floor | 5.18 / 5.89 / 6.22 | 95 of 100 | 3.93 ± 0.80 | 5.53 | 8.75 / 4.86 |
| NZ0T | no floor | 4.69 / 5.66 / 6.15 | 81 of 100 | 3.87 ± 0.78 | 5.42 | 7.19 / 8.55 |
| WB5NHH | floor | 4.30 / 4.47 / 4.60 | 0 of 100 | 3.14 ± 0.35 | 3.84 | 23.35 / 0.01 |
| WB5NHH | no floor | 4.30 / 4.47 / 4.60 | 0 of 100 | 3.14 ± 0.35 | 3.84 | 23.35 / 0.01 |
| K4EWG | floor | 4.45 / 4.62 / 4.74 | 0 of 100 | 3.22 ± 0.38 | 3.98 | 10.92 / 0.03 |
| K4EWG | no floor | 4.45 / 4.62 / 4.74 | 0 of 100 | 3.22 ± 0.38 | 3.98 | 10.92 / 0.03 |
| 3/7 | floor | 4.58 / 4.58 / 4.58 | 0 of 100 | 3.00 ± 0.00 | 3.00 | 0.00 / 0.00 |
| 3/7 | no floor | 4.58 / 4.58 / 4.58 | 0 of 100 | 3.00 ± 0.00 | 3.00 | 0.00 / 0.00 |

"no floor" is `Rule::NoFloor`, the pre-MAN-652 rule. Its "floor mean" is
what the model would report; the classifier never sees it.

### MAN-637 guard table (`measure_sender_gap_rules`)

| Rule | merge % 0-60 / 60-600 / 540-600 | split % 0-60 / 60-600 | word@60 / word@600, char@600 | tightening: word@360, merge % 300-360 / 360-600 |
| --- | --- | --- | --- | --- |
| Production | 8.13 / 8.81 / 8.13 | 5.47 / 4.80 | 8.57 / 8.61, 3.93 | 5.08, 12.4 / 6.4 |
| NoFloor | 6.80 / 7.22 / 6.77 | 8.41 / 8.56 | 8.26 / 8.32, 3.87 | 5.07, 11.4 / 6.3 |
| Man608Gated | 11.37 / 14.80 / 14.63 | 3.90 / 1.24 | 9.16 / 9.19, 4.03 | 5.76, 39.6 / 11.0 |
| FrozenAfterWord(200) | 8.13 / 9.39 / 9.07 | 5.47 / 4.24 | 8.57 / 8.67, 3.96 | 8.67, 78.1 / 79.7 |

The `NoFloor` row equals the Production row the MAN-637 record measured
on main. The floor trades about 1.6 points of NZ0T merges for 3.8 points
of splits, and the late merge rate stays within 1 point of the early one,
so the MAN-637 guards hold unchanged.

### Senders whose classes overlap more than NZ0T's

The floor learns from gaps the floored threshold classified, so the
self-review checked that it does not ratchet upward. A scratch run of the
same harness (30 seeds of 600 words, not kept as a test) gave:

| character / word gap (dits) | merge % no floor -> floor | split % no floor -> floor | floor (dits) | true mean + 2 sd |
| -- | -- | -- | -- | -- |
| 4.0 ± 1.3 / 6.5 ± 1.5 | 10.2 -> 30.9 | 33.0 -> 11.5 | 5.62 | 6.6 |
| 4.5 ± 1.5 / 7.0 ± 1.5 | 8.2 -> 35.4 | 39.9 -> 11.8 | 6.48 | 7.5 |
| 3.5 ± 1.2 / 6.0 ± 1.0 | 3.7 -> 18.9 | 28.2 -> 13.1 | 4.96 | 5.9 |
| 3.95 ± 1.02 / 8.61 ± 2.03 (NZ0T) | 6.9 -> 8.4 | 8.9 -> 5.0 | 5.58 | 5.99 |

The floor stays below each sender's true mean plus 2 sd, the bar Scenario
1 sets, so it does not run away. It trades merges for splits. With about
3.5 character gaps per word gap, total gap errors per 100 words fall from
126 to 71, 148 to 77 and 102 to 65. No threshold separates classes that
overlap this much. The B2 corpus score and the capture-host replay are the
real-data checks on the trade.

### Main's replayed text (all seven fixtures)

`cargo test -p manta-decode --locked --test man608_gap_replay -- --ignored
--nocapture print` on `6b661b0`. The candidate prints the same bytes;
`replayed_text_matches_main_on_every_fixture` pins them.

```text
nz0t_t290[0]: CQ CQ CQ DE NZ0T CQ CQ CQ DE NZ0T CQ CQ CQDE EZ0T NZ0T NZ0T K NI IKE V T EAKENM X CQ CQ CQ DENZGT 2Q CQ CQ DE NG | DENZ0T CQ CQDENZ0T NZ0T NZ0T K
nz0t_t290[1]: CQ CQ CQ DE NZ0T CQ CQ CQDENZ0T CQ CQ CQDEN D0T NZ0T NZ0T K
nz0t_t10828[0]: CQ CQ CQDE NZ0T CQ CQ CQ DE NZ0T CQ CQ CQDENZ0T NZ0T NZ0T K
nz0t_t25371[0]: R R TNX JIM FER TI ENICE QS HPE CUSO MC ES H EY 73 | WA4QKV DE NZ0T | E
nz0t_t26314[0]: CQ CQ CQ DE NZ0T CQ CQ CQ IENZ0T CQ CQ CQDENZ0T NZ0T NZG
wb5nhh_t17211[0]: G QRL? Q' ? QRL | IE S IE CQ CQ CQDEWB5NHH WB5NHH | NT
wb5nhh_t17211[1]: CQCQCQDEWB5NHH WB5NHH | NT
k4ewg_t34629[0]: SE K4EWG FB KANTI ES GREAT TO SEE U TOD
k4ewg_t34629[1]: ET ESUR RSN 5 5 9 5 5 9 BUT BAN
k4ewg_t34629[2]: TAM T AJ M O O M M M M O O T OF THE DAY ES 1I
k4ewg_t34629[3]: AHW CPY KANTI ?VU2GSM DE K4EWG K
k4ewg_t34629[4]: SI YI E
ragchew_t2[0]: EHEE ALL Y: GUYS T WHILE CW ENGHI= V B ANM THEREIS A STORM COMING= WIND P ECKS UG AR:N 8 PO OI PM HERE= ES TSESNOW T OW T OO = ANYWAY HAV A SKEDONTSECOMPUTER SONEED TO GET READY FOR M NIAT ESIAMSURE M: | E CWED EUM OAT H I= SAY HITO I DOI OB THT
```

## Guards

- `crates/manta-decode/src/timing.rs`:
  `char_gap_floor_holds_nz0t_boundary_above_two_sd`,
  `char_gap_floor_lifts_an_active_farnsworth_pair`,
  `protected_char_gap_does_not_raise_the_floor`,
  `char_gap_floor_warms_up_on_unprotected_gaps_and_resets`.
- `crates/manta-decode/tests/man637_sender_long_run.rs`:
  `nz0t_boundary_never_cuts_into_learned_char_gaps`,
  `nz0t_five_dit_gap_reads_as_a_char_gap`,
  `narrow_senders_are_unchanged_by_the_char_gap_floor`, each with a
  `Rule::NoFloor` control that fails where it applies. The five MAN-637
  guards pass with their bounds unchanged.
- `crates/manta-decode/tests/man608_gap_replay.rs`: the nine enabled
  guards, plus `replayed_text_matches_main_on_every_fixture`.

## Capture-host replay

The PR stays a draft until this passes. The private recordings never leave
the owner's capture host.

1. Build the candidate branch, base `2c02883a` and main `6b661b0` in
   release (`cargo build --release --locked -p manta-cli`).
2. Check the capture: `sha256sum rp40m_20261216_0045z_clean.cf32` must
   print `f6a9291de817e2efb7395fd2ba2bff25d5b3ad3cc3975e06fab6de06afdab917`.
3. For each build, run `manta decode --json` on the capture with the
   settings MAN-651 used.
4. Count NZ0T, WB5NHH and K4EWG copies with the MAN-649 counting: clean,
   split, and split as `NZ0 T`.
5. Bars: NZ0T has at least 5 clean copies and fewer than 32 split copies;
   no more `NZ0 T` splits than base's 24; WB5NHH and K4EWG each have no
   fewer clean and no more split copies than base, and than main.

B2 corpus, where `MANTA_CORPUS_BASE_URL` is set:

1. `python3 scripts/corpus.py fetch`, then `python3 scripts/corpus.py
   score` for the candidate and main. Every B2 floor must pass
   (`min_spots 50`, `min_precision 0.20`, `min_recall 0.02`).
2. `python3 scripts/score-against-rbn.py` lists false calls. No false call
   may be absent from main's and base's lists (base: EA2AZ, PA4V, E7CW).

Results (the operator fills these in):

| build | NZ0T clean | NZ0T split | `NZ0 T` | WB5NHH clean / split | K4EWG clean / split | B2 spots / precision / recall | B2 false calls |
| -- | -- | -- | -- | -- | -- | -- | -- |
| candidate | | | | | | | |
| base `2c02883a` | | | 24 (MAN-651) | | | | EA2AZ, PA4V, E7CW |
| main `6b661b0` | | | | | | | |

## Out of scope

- Any change to `learn_gap`'s class mapping, `sender_word_dits`, the
  Farnsworth pair, the flush, the prefix raise, short breaks or the
  MAN-698 join.
- A word-gap posterior, or any change to `WordBoundary.confidence`.
- The HSMM engine, which stays non-default.
- A config key for `word_gap_dits` or the floor's k: both stay constants.
- The ignored targets `storm_there_is_breaks` and `say_hi_to_hi_to_break`.
