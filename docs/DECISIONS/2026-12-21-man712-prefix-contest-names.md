# MAN-712: a country-prefix contest name after CQ is part of the CQ, and CQ is never fused into the call (`[spot] contest_names`)

Status: accepted. `[spot] contest_names` is off by default. Grading on the 2026-12-19 9A DX Contest hours and held-out recordings is outstanding. A follow-up may flip the default only after that grading passes.

## Problem and reproduction

The ticket's 2026-12-21 grading of the RSP1B 15 m 14Z hour counted 523 correct and 13 false spots. Five prominent false calls were `9ATEST`, `CQ9A`, `CQ9A3J`, `E2F` and `UE9AA`. The first three arise from short word gaps in `CQ 9A TEST` or `CQ 9A3J`. `9A` is also a DXCC prefix, so a generic keyword rule would damage real portable calls.

The following synthetic validator replay uses eight copies with two seconds between copies and bundled cty.dat and MASTER.SCP. A dash means no spot. Both the default and canonical profiles are shown.

| Words as decoded | today default | today canonical | key on, default | key on, canonical |
| --- | --- | --- | --- | --- |
| `CQ9A TEST 9A3SMS 9A3SMS` | CQ9A | CQ9A | 9A3SMS | 9A3SMS |
| `CQ 9ATEST 9A3SMS 9A3SMS` | 9ATEST | 9ATEST | 9A3SMS | 9A3SMS |
| `CQ9A3J CQ9A3J TEST` | CQ9A3J | CQ9A3J | 9A3J | 9A3J |
| `CQCQ9A3J CQCQ9A3J TEST` | - | CQ9A3J | 9A3J | 9A3J |
| `CQ 9ACQ 9A` | 9ACQ | 9ACQ | - | - |
| `CQ 9A 9A3SMS 9A3SMS` | - | - | 9A3SMS | 9A3SMS |
| `CQ TEST 9A1A 9A1A` | 9A1A | 9A1A | 9A1A | 9A1A |
| `CQ 9A DE 9A3SMS 9A3SMS K` | 9A3SMS (DE) | 9A3SMS (DE) | 9A3SMS (CQ) | 9A3SMS (CQ) |
| `CQ TEST CQ9A CQ9A` (real station) | CQ9A | CQ9A | CQ9A | CQ9A |
| `CQ 9A/DL1ABC 9A/DL1ABC` | 9A/DL1ABC | 9A/DL1ABC | 9A/DL1ABC | 9A/DL1ABC |
| `CQ9A CQ9A TEST` (repeated, nothing else) | CQ9A | CQ9A | CQ9A | CQ9A |

The following synthetic keyed-audio scenes use 25 WPM, 20 dB AWGN, eight copies and the specified gaps in dits. The default and canonical columns show the unchanged key-off path.

| Scene (gap after each word, dits) | today default | today canonical | key, default | key, canonical |
| --- | --- | --- | --- | --- |
| `CQ 9A TEST 9A3SMS 9A3SMS` (7 7 7 7) | 9A3SMS | 9A3SMS | 9A3SMS | 9A3SMS |
| same, CQ gap 4 | **CQ9A** | **CQ9A** | 9A3SMS | 9A3SMS |
| same, gap after 9A 4 | **9ATEST** | **9ATEST** | 9A3SMS | 9A3SMS |
| same, CQ and 9A gaps 4 | - | **CQ9A** | 9A3SMS | 9A3SMS |
| `CQ 9A3J 9A3J TEST`, CQ gap 4 or 3 | 9A3J | 9A3J | 9A3J | 9A3J |
| `CQ 9A3J 9A3J`, CQ gap 4 | - | - | 9A3J | 9A3J |
| `CQ TEST 9A1A 9A1A` (7 7 7) | 9A1A | 9A1A | 9A1A | 9A1A |
| same, CQ gap 4 | - | 9A1A | - | 9A1A |
| `CQ 9A 9A3SMS 9A3SMS` (7 7 7) | - | - | 9A3SMS | 9A3SMS |
| `CQ 9A TEST`, CQ gap 4 | - | **CQ9A** | - | - |
| `CQ 9A CQ 9A 9A3SMS 9A3SMS`, name gaps 4 | **9ACQ** | **9ACQ** | - | - |
| real `CQ TEST CQ9A CQ9A` | CQ9A | CQ9A | CQ9A | CQ9A |
| `CQ 9A/DL1ABC 9A/DL1ABC` | 9A/DL1ABC | 9A/DL1ABC | 9A/DL1ABC | 9A/DL1ABC |
| `CQ OM TEST OM3CW OM3CW`, CQ gap 4 | OM3CW | OM3CW | OM3CW | OM3CW |

## Decision

- **D1.** Only `exchange::interpret_with_options` reads the nine names `9A`, `OK`, `OM`, `SP`, `UA`, `YO`, `HA`, `LZ`, `PA` as CQ fillers. They stay out of the global keyword list. A name before a digit-led call fragment is not a filler when joining them makes a plausible call. This preserves calls such as `9A/DL1ABC` and avoids capturing `3SMS` from a split `9A3SMS`.
- **D2.** With the key on, a pre-validation split removes every leading `CQ` from an accepted call when the remainder starts with a letter or has a second digit. A remainder that opens with `DE` before a non-digit, or with an activity filler (`POTA`, `TEST`, ...) before a letter, is not split here: with `resegment` on, `resegment::split_fused` strips that prefix, and with it off the word stays whole, so `CQDENZ0T` never yields a `DENZ0T` call. It also separates a listed name from a fused `TEST` or `CQ`. Known whole calls, including CQ9A, remain intact.
- **D3.** An unframed `CQ<name>` before `TEST` is not the station's self-ID. Framed `CQ9A` forms retain their role, as do `CQ7WWA` and other calls outside the nine names.
- **D4.** `[spot] contest_names` is one restart-only boolean, off by default. `MANTA_SPOT_CONTEST_NAMES` overrides the file for live commands. The default changes only after grading.
- **D5.** The option passes from CLI config through `PipelineConfig` and the validator to `exchange::Options`. Existing grammar callers keep the default-off behavior.
- **D6.** Spot types, basis labels, confirmation labels, observation schema and wire formats do not change.
- **D7.** Repeated `CQ9A CQ9A TEST` remains ambiguous and may spot CQ9A. The validator lacks character-gap timing to distinguish the real station from `CQ` plus `9A`. E2F and UE9AA are not reproduced by these fixtures. Operators can blocklist CQ9A for a contest weekend.
- **D8.** Grade each base config against the same config with `contest_names = true` before enabling it in canonical use. Summed over all graded hours, candidate false spots must not exceed base false spots and candidate strict matches must not fall below base matches. On four 9A contest hours, candidate false spots must contain no `9ATEST`, `CQ9A3J` or `9ACQ`; CQ9A false spots must not rise and must fall when base has any. Report bust rate and E2F and UE9AA counts in both arms.

## Calibration outstanding

The recordings and RBN dumps are on the recording bench host, outside CI. The owner grades these before the default changes.

Hours: the 2026-12-19 14Z RSP1B 15 m hour (`/Volumes/data/manta-rec/20261219/`, `rspw15m_140000`), and the 122-16's 20 m, 17 m and 15 m hours at 14Z and 15Z the same day. Held-out recordings: the set `docs/DECISIONS/2026-12-20-man620-learned-cw-decoder-design.md` holds out (B2, `rp20m_03`, the final third of the 2026-12-16 40 m recording, and the held-out 2026-12-16 20 m blocks). Profiles: `BASE` is each of `bench/cfg/v10dw.toml`, `bench/cfg/v11dw.toml` and an empty config; `CAND` is the same file plus `contest_names = true` under `[spot]`.

```sh
cargo build --release --locked -p manta-cli
manta decode <hour> --json --config BASE > base-<hour>.json
manta decode <hour> --json --config CAND > cand-<hour>.json
python3 scripts/score-against-rbn.py base-<hour>.json <rbn-window>.csv --capture-start <hour start> --sample-rate-hz <rate> --rbn-day <rbn-day>.csv
python3 scripts/score-against-rbn.py cand-<hour>.json <rbn-window>.csv --capture-start <hour start> --sample-rate-hz <rate> --rbn-day <rbn-day>.csv
```

Give the RBN window CSV 15 minutes either side of the hour and remove the node's own uploads first (`docs/RUNBOOKS/real-audio-corpus.md`, section 7). Pass (D8): summed over all graded hours per profile pair, `cand_false <= base_false` and `cand_matched >= base_matched`; on the four 9A contest hours, CAND's false list holds no `9ATEST`, `CQ9A3J` or `9ACQ`, and no more `CQ9A` false spots than BASE (strictly fewer when BASE has any). Report the bust rate and the `E2F` and `UE9AA` counts for both arms. The table goes into a follow-up record, and the default flips in that follow-up only if the `v10dw` pair passes.
