# MAN-825: eight more diagnostic switches and a pre-registered verdict for the night 40 m recall loss

Date: 2026-12-26. Ticket: MAN-825. Baseline: main `02bb19d`. Status:
accepted. Every switch ships on by default (no decoder output change); the
verdict waits on the bench run under [Outstanding](#outstanding). The
default change it picks ships in a follow-up PR under MAN-825, as MAN-764
followed [MAN-755](2026-12-23-man755-busy-band-recall-ladder.md).

## Problem

The nightly decode A/B on the frozen corpus (2026-12-26, report
`bench/logs/rebuild_20261226_beae970e7f13.md` on the bench host) compared
v0.2.0 (`beae970e`) with the build that runs live (`cd0e8c27`) on the
canonical v10dw profile, in matched / false spots:

| slice | `cd0e8c27` | `beae970e` | Δ matched | Δ false |
|---|---|---|---|---|
| c01_rp40m_n03 | 140 / 9 | 135 / 9 | -5 | 0 |
| c02_rp40m_n04 | 130 / 2 | 128 / 3 | -2 | +1 |
| c05_rp40m_n07 | 28 / 0 | 23 / 0 | -5 | 0 |
| c16_rsp40m_n0332 | 80 / 5 | 78 / 6 | -2 | +1 |
| c17_rsp40m_n0700 | 12 / 0 | 11 / 0 | -1 | 0 |
| c12_rp20m_d21 | 13 / 2 | 21 / 1 | +8 | -1 |
| c13_rp20m_d22 | 9 / 1 | 14 / 1 | +5 | 0 |
| **total** | **566 / 31** | **565 / 33** | -1 | +2 |

Every night 40 m slice lost matches; the gains are on quiet daytime 20 m.
The go-live build has to keep the night 40 m matches: at least 140, 130,
28, 80 and 12 on c01, c02, c05, c16 and c17, with no more than 31 false
spots over the corpus.

## Evidence before the bench run

The frozen corpus, its RBN files and the real `v10dw.toml` are on the bench
host only. `cd0e8c27..beae970e` holds 62 commits, not the six the ticket
names, and seven default-on changes in it alter file-replay decoder output
under v10dw; main (`02bb19d`) adds an eighth (MAN-820). Old commits no
longer revert cleanly on main.

The plan phase built `cd0e8c27`, `beae970e`, main `02bb19d` and six walk
rungs, and decoded a synthetic night 40 m proxy built on
`scripts/spot_bench/synth.py`: 6-minute, 24 kS/s scenes centred on
7.020 MHz with 20 to 22 slots in 10 kHz, QSOs (answerer at another speed and
up to 40 Hz off), CQers and contest runs, hand-keyed fists, half of the
senders under flat Rayleigh fading (0.1 to 0.8 Hz), and about 1.5 broadband
static crashes per second. `n1`-`n6` keep slots at least 150 Hz apart;
`c1`-`c4` allow 60 Hz and cluster half the slots, so MAN-627's 52-127 Hz
window is exercised; `d1`-`d2` are quiet day-like controls. A canonical spot
matches when its call sent a transmission within 300 Hz whose span, widened
by 5 s before and 60 s after, holds the spot. This is looser than RBN's
rule, has no RBN reference, and the scenes have no splatter, key clicks or
real propagation. Matched / false canonical spots per scene, v10dw
stand-in:

| scene | `cd0e8c27` | +MAN-638 `0ca17f4` | +MAN-653 `197fded` | +MAN-640/644 `2556eeb` | +MAN-738 `6aeed9d` | +MAN-627 `727f754` | `5370585` | +MAN-764 `beae970e` | main `02bb19d` |
|---|---|---|---|---|---|---|---|---|---|
| c1 | 26/0 | 19/7 | 19/7 | 20/7 | 20/7 | 20/7 | 20/7 | 19/7 | 19/7 |
| c2 | 32/0 | 32/0 | 32/0 | 32/0 | 32/0 | 32/0 | 32/0 | 33/0 | 33/0 |
| c3 | 24/1 | 24/1 | 24/1 | 24/1 | 24/1 | 24/1 | 24/1 | 22/1 | 22/1 |
| c4 | 9/0 | 9/0 | 10/0 | 10/0 | 10/0 | 12/0 | 12/0 | 12/0 | 12/0 |
| n1-n6 | 160/4 | 160/4 | 165/3 | 165/3 | 165/3 | 165/3 | 165/3 | 173/3 | 173/3 |
| d1-d2 | 17/1 | 17/1 | 18/1 | 18/1 | 18/1 | 18/1 | 18/1 | 18/1 | 18/1 |
| total | 268/6 | 261/13 | 268/12 | 269/12 | 269/12 | 271/12 | 271/12 | 277/12 | 277/12 |

- The proxy does not reproduce a broad night loss: the release build totals 277/12 against the live build's 268/6. It reproduced two concrete losses.
- **MAN-638** (`0ca17f4`, its rung alone): the strong CQing station `N7NE` (28 dB, faded, 30 WPM) goes from 7 matched spots to 0, and seven false `N7N` spots appear. The trailer split turns the unlisted 1x2 call ending in `E` into its 1x1 head, and D6's 3-repetition tier admits it. `N7NE` is not on MASTER.SCP (`grep -c '^N7NE$' crates/manta-spot/data/master.scp` gives 0). This is MAN-638's accepted risk D4.
- **MAN-764** (`5370585` to `beae970e`): 5 calls lost (`KC2CYD`, `K9OY`, `KB3DR`, `KE2QUD` one spot, `K3WW`), 7 gained, +6 matched net. Four of the five are contest runners or QSO answerers with heavy or bug fists that share a frequency with stations at another speed, under static crashes: the case MAN-764's "Known limits" names.
- MAN-653 gains 7 and loses none; MAN-640/644 lose one re-spot on each of three night calls and gain three; MAN-627 changes spot lists on exactly the four close-neighbour scenes and gains two calls; MAN-738's rung and the `5370585` rung (MAN-748, MAN-760, MAN-818 and the off-by-default changes) leave every score unchanged, and `5370585`'s spot lists are byte-identical to `727f754`'s on all 12 scenes.
- Main's spot lists are byte-identical to `beae970e`'s on all 12 scenes (MAN-820, MAN-749 and MAN-788 change nothing here).

The N7NE trace: `N7NE` (28 dB, faded, 30 WPM) sends `CQ CQ DE N7NE N7NE K`.
With MAN-638, `split_trailer_word` reads `N7NE` as the US 1x1 call `N7N`
with a fused `E` trailer, since `N7NE` is neither on MASTER.SCP nor
allowlisted, and D6's admission tier admits `N7N` at three repetitions. The
unit test
`validator::tests::unlisted_one_by_two_call_ending_in_e_spots_its_head_unless_trailer_split_is_off`
replays the same keying and shows `--without trailer-split` restores
`N7NE`.

Switch preview on main: A scratch build of main with an environment toggle for MAN-764's gap check (inert by default: byte-identical spots to main on all 12 scenes) scored 271/12 with the toggle on, and its per-call changes against main equal the `5370585` rung's exactly. So a switch on main reproduces the history rung, and the later commits do not interact on these scenes. `main --without turn-recheck` (the existing switch) scored 273/12. Neither reaches R ≥ 3 on the proxy. The matching run for MAN-638's split was stopped by the session deadline and was not completed.

## Decision

- **D1. Switch on main, do not revert blind or bisect only history.** The go-live build is a release cut from main, which already differs from `beae970e` by MAN-820, MAN-749 and MAN-788; a history bisect alone would find the commit but not measure "main minus it". Each switch makes the fix a default flip and measures interactions with later changes. The history ladder stays as the fallback (verdict step 6).
- **D2. Which changes get a switch.** Every change in `cd0e8c27..02bb19d` that is default-on under v10dw, changes file-replay output by design, and has no switch yet: MAN-638, MAN-653 (two mechanisms, two switches), MAN-640, MAN-644 (its two splits), MAN-627, MAN-764, MAN-820. Not switched: MAN-637 (record: byte-identical), MAN-748 and MAN-749 (perf; records claim identical output), MAN-760, MAN-736, MAN-758, MAN-818, MAN-822 (live or KiwiSDR input only), MAN-673, MAN-684, MAN-712 (off by default), MAN-729 (needs `[ensemble]`), MAN-644's ungated grammar and exchange roles (no clean seam; the history ladder covers them). MAN-738 is inside MAN-653's prefix raise and goes with `prefix-gap`.
- **D3. Names and order.** Kebab-case names that say what turns off, no ticket numbers in help. Declaration order is history order, appended after MAN-755's two so the existing order tests keep their meaning: `turn-recheck`, `split-copies`, `trailer-split`, `prefix-gap`, `short-breaks`, `exact-pairs`, `contest-splits`, `adjacent-cap`, `turn-gap-check`, `final-element`.
- **D4. What "off" means.** Each switch removes only its change's decision and leaves the rest of the path as it is on main:
  - `trailer-split`: `split_trailer_word` returns the piece unsplit, and a validator helper replaces the six `admission_tier` calls with `tier` (D2 and D6 of MAN-638 together, since D6 exists for the split head).
  - `prefix-gap`: the prefix branch in the gap path is skipped, so `scale` is `1.0` and `flush_dits` infinite, as for any other gap.
  - `short-breaks`: `short_breaks_active()` returns false.
  - `exact-pairs`: the exact-pair block in `complete_raw_word` is skipped and the piece goes through the path it took before MAN-640.
  - `contest-splits`: `split_signoff_word` and `split_cq_trailer_word` are skipped.
  - `adjacent-cap`: `adjacent_limit` is false; the limiter's state may still be seeded, but nothing reads it.
  - `turn-gap-check`: the last clause of the adoption test is dropped.
  - `final-element`: `restore_final_element = false` (the existing bool).
- **D5. Where each bool lives.** Decoder-side switches are `DecodeConfig` fields beside `turn_recheck` (`prefix_gap`, `short_breaks`, `turn_gap_check`), plus `adjacent_cap`, which the track manager reads from its `decode_cfg` at the line that computes `adjacent_limit`. Validator-side switches are `Validator` fields with builders beside `with_split_copies` (`with_trailer_split`, `with_exact_pairs`, `with_contest_splits`), set from same-named `PipelineConfig` fields, like `split_copies`. All Rust-only: no TOML key, no environment variable, no `config init` line.
- **D6. Thresholds.** A switch "recovers" at R ≥ 3 matched with E ≤ 1 false on c01 + c05, MAN-755's thresholds. They follow MAN-633's A/B, where single 12-minute chunks moved by up to 3 with no regression intended; here the two slices lost 10 together.
- **D7. The ticket's two clauses are the gate; the rest is recorded.** c12, c13, the corpus total matched and held-out v2 decide only between candidates that both pass. The ticket ranks the night slices first ("busy-band night hours are where most RBN spots are").
- **D8. The default flip ships in a follow-up PR under MAN-825**, not here, because only the bench run can pick it. This PR changes no default.

The switches, as `manta decode --without` values in declaration (and JSON)
order after MAN-755's two:

| value | change it turns off | where |
|---|---|---|
| `trailer-split` | MAN-638: K/E trailer split and the US 1x1 admission tier | `Validator::with_trailer_split`, `PipelineConfig::trailer_split` |
| `prefix-gap` | MAN-653 (with MAN-738's cap): callsign-prefix gap | `DecodeConfig::prefix_gap` |
| `short-breaks` | MAN-653: short-break stage | `DecodeConfig::short_breaks` |
| `exact-pairs` | MAN-640: exact pairs after a standalone DE | `Validator::with_exact_pairs`, `PipelineConfig::exact_pairs` |
| `contest-splits` | MAN-644: sign-off and CQ-trailer splits | `Validator::with_contest_splits`, `PipelineConfig::contest_splits` |
| `adjacent-cap` | MAN-627: adjacent-channel cap | `DecodeConfig::adjacent_cap`, read by the track manager |
| `turn-gap-check` | MAN-764: gap check on a fresh turn estimate | `DecodeConfig::turn_gap_check` |
| `final-element` | MAN-820: final-element re-read | `DecodeConfig::restore_final_element` |

Ensemble members copy the five decode switches (with `turn_recheck`), and
member pipelines inherit the validator switches from the main config.

Measured "off" readings, each pinned by a test: with `turn-gap-check` off,
MAN-764's blip-seeded answer reads `... K E T TTT TTTTT TTTT TTEE TO1P TO1P K`
again; with `prefix-gap` off, `NZ0` 6 dits `T` reads `NZ0 T`; with
`short-breaks` off, `TEST RIG S OK` reads `TESTRIG SOK`; with `adjacent-cap`
off, MAN-627's +93.75 Hz scene decodes 90 neighbour characters on the
key-up target again (0 with the default); with `contest-splits` off and
three sign-off self-ID copies, `ES73DE` and `K5XXCQ` reach the decision
record as whole words and `K5XX` is not spotted.

Default output is unchanged by construction: every switch defaults on and
every existing test and golden passes with no expectation edited. The
release `decode_fingerprints` comparison of main and this branch was not run
in the implement phase (time budget); run it before the follow-up flip.

## Verdict rule


Fixed before anyone sees the bench numbers.

**Inputs.** The frozen corpus, its RBN references, the real `v10dw.toml` and the scoring tool that wrote `bench/logs/rebuild_20261226_beae970e7f13.md`. Record their paths and `manta --version` of every build used. If the bench has no `progress-trend.py compare` manifest for this corpus, write a `{"slices": [...]}` file in the entry format the runbook gives for `bench/nightly-sets.json`.

**Notation.** `live` is `cd0e8c27`, `rel` is `beae970e`, `main` is the first main build that carries this PR. M(arm) and F(arm) are matched and false spots summed over c01_rp40m_n03 and c05_rp40m_n07 from `progress-trend.py compare`. R(X) = M(main --without X) − M(main), E(X) = F(main --without X) − F(main).

1. **Reproduce.** Decode c01 and c05 with `live`, `rel` and `main` (six decodes) and run `compare` with arms `live`, `rel`, `main`. If M(live) − M(rel) ≥ 3, go on with `compare`'s numbers. Otherwise score the same six reports with the report's tool; if it shows the loss, use that tool's per-slice counts for M and F in every step below and `compare` only for call lists. If neither shows a loss of 3 or more, stop: record both, re-run the ticket's A/B with the same two binaries, and file a ticket about the report; MAN-825 closes on the record update.
2. **Has main recovered?** If `main` matches at least as many as `live` on each of c01 and c05, the candidate is `main` itself: go to step 5.
3. **Switch ladder.** Decode c01 and c05 with `main --without X` for each of the ten values (twenty decodes). X recovers when R(X) ≥ 3 and E(X) ≤ 1.
   - None recovers: go to step 6.
   - One recovers: it is the candidate.
   - Several recover: decode `main --without` all of them together. Use the combination when it beats the best single switch by at least 3 matched with E ≤ 1; otherwise the single switch with the largest R − E; on a tie the smaller E, then the one later in the declaration order.
   - `turn-recheck` and `turn-gap-check` are nested (the first removes the recheck, the second keeps it without the gap check). If both recover, keep the one with the larger R − E; on a tie, `turn-gap-check`, the narrower change.
4. **Confirm.** Decode c02_rp40m_n04, c16_rsp40m_n0332 and c17_rsp40m_n0700 with `main` and with the candidate. The candidate must not lose matched spots against `main` on any of them. If it does, drop the switch that loses them (for a combination, test each member alone on the losing slice) and repeat steps 3-4 once with what remains; if nothing remains, go to step 6.
5. **Gate.** Run the ticket's A/B on the full frozen corpus with v10dw for the candidate against `live`. For a `--without` candidate use a wrapper binary that appends the flag to `decode` only (runbook, MAN-755 section). Record every slice. It passes when (a) c01, c02, c05, c16 and c17 each match at least `live`'s 140, 130, 28, 80 and 12, and (b) the corpus total of false spots is at most 31. Also record c12, c13, the corpus total matched, and held-out v2 with v10dw through `ab_gate.sh` for the candidate and `main`.
   - Both pass: the follow-up PR under MAN-825 makes the candidate the default (table below). MAN-825 closes on its merge once B2 is re-run on main.
   - (a) passes, (b) fails: ship as above, and file a ticket for the false spots with their calls and slices, linked to MAN-825. MAN-825 stays open until a main build meets (b).
   - (a) fails, but the candidate raised the five night slices' matched total by at least 3 over `main` with false at most `main`'s + 1: ship it as above, and continue at step 6 for the remainder. MAN-825 stays open.
   - Otherwise drop the candidate and go to step 6.
   - If two candidates both pass, ship the one with the larger corpus total matched, then the larger held-out v2 matched.
6. **History ladder.** Build the rungs `cd0e8c27`, `0ca17f4`, `197fded`, `2556eeb`, `6aeed9d`, `727f754`, `5370585`, `fdde908`, `beae970e`, decode c01 and c05 with v10dw, and `compare` each rung against the one before. Each rung adds one output-changing change (the record lists every commit in each range). A rung that drops M by at least 3 with E ≤ 1 marks a range: build each crate-touching commit in it and find the commit.
   - The commit has a switch that did not recover on `main` in step 3: a later change interacts with it. File a ticket with both call lists (the rung pair, and `main` against `main --without X`).
   - The commit has no switch: file a ticket for that commit with its call lists and, if its record claims identical output (MAN-637, MAN-748), a `cmp` of the two rungs' reports.
   - No rung drops 3: the loss is spread. Record the rung table and file a ticket for the two largest drops with their call lists.
   - In every case of this step MAN-825 stays open, linked to the ticket filed.

## Follow-up per verdict


| candidate | default change | tests the follow-up adjusts |
|---|---|---|
| `trailer-split` | `Validator` and `PipelineConfig` default `trailer_split = false` (no K/E trailer split, US 1x1 calls back to the unlisted tier); reopen MAN-657 for the W2T case | `man638_one_by_one_trailer.rs`, `golden_man638_trailer.rs`, `admission_tier` users set `with_trailer_split(true)` |
| `prefix-gap` | `DecodeConfig::prefix_gap = false` | MAN-653 and MAN-738 prefix tests set it `true` |
| `short-breaks` | `DecodeConfig::short_breaks = false` | MAN-653 short-break tests set it `true` |
| `exact-pairs` | `exact_pairs = false` | `golden_man640_repeated_calls.rs` sets it `true` |
| `contest-splits` | `contest_splits = false` | `golden_man644_contest_portable.rs` rows 1-2 set it `true` |
| `adjacent-cap` | `DecodeConfig::adjacent_cap = false` | `man619_noise_runs.rs` MAN-627 tests set it `true` |
| `turn-gap-check` | `DecodeConfig::turn_gap_check = false` | MAN-764 test sets it `true` |
| `final-element` | `restore_final_element = false` | `man820_final_element_hop_phase.rs` sets it `true` |
| `turn-recheck` | `DecodeConfig::turn_recheck = false` (MAN-755 D3's off path) | MAN-612 tests set it `true` |
| `split-copies` | `split_copies = false` | MAN-614 tests set it `true` |

In every row the follow-up removes that value from `--without` (MAN-755's rule), keeps the Rust bool with its new default, adds a `### Decoder output` CHANGELOG entry with the gate numbers, and amends the changed ticket's decision record.

## History-ladder rungs

Each rung adds one output-changing change to the one before (`git log
--reverse <prev>..<rung>`):

| rung | adds | commits in the range |
|---|---|---|
| `0ca17f4` | MAN-638 | `0ca17f4` |
| `197fded` | MAN-653 | `0a45525` `34d668a` `174e515` `f48af5f` (MAN-688) `73bbf5b` `0d1a321` (MAN-661) `197fded` |
| `2556eeb` | MAN-640, MAN-644 | `2575d8c` `20c2be7` `eb11866` (MAN-640) `e085963` `fe7c1ff` `bdfdf2a` `4ef0e01` `2556eeb` (MAN-644) |
| `6aeed9d` | MAN-637, MAN-738 | `61f126d` (MAN-684) `2cb1850` `19245e5` `2f4a981` (MAN-708) `675f134` `64ea3d8` `9a6f1a6` `464c492` `35b7da1` (MAN-637) `9a0d200` `d491f54` `a2acd9a` `6aeed9d` (MAN-738) |
| `727f754` | MAN-627 | `949a789` (MAN-736) `727f754` |
| `5370585` | MAN-712, MAN-673, MAN-729, MAN-755, MAN-758, MAN-760, MAN-748, MAN-818 and docs | `096b083` `1bd1fc9` `a3d9670` `a20f029` `7791cbf` `e568712` `7c98ef9` `b5f9d03` `e380578` `e048aef` `1cd5c3b` `b8429f5` `90d5674` `f8f4c94` `717cab7` `6910329` `695a509` `e6610a0` `74c06d2` `1066f39` `cb8b65d` `30d681d` `e7de4e1` `7428f7f` `abf031d` `5370585` |
| `fdde908` | MAN-764 | `fdde908` |
| `beae970e` | MAN-767, MAN-822 | `abb475a` `1297ff3` `115bbce` `beae970` |

## Outstanding

The bench run (B1), then the ticket's gate on main (B2). Paste the
`progress-trend.py compare` output and the verdict below.

| arm | without | c01 M/F | c05 M/F | sum | R | E |
|---|---|---|---|---|---|---|
