# MAN-615: the spot-yield bench scores a slot's text in decode order when its kHz label jitters

Date: 2027-01-02. Ticket: MAN-615. Baseline: main `45f7e311d19e56e19e62bf86d847e3a912eb9782`. Status: accepted.

## Problem

`scripts/spot_bench/score.py` collected the decoded lines of `manta listen` stderr in a dict keyed by each line's kHz label, then built a slot's text by walking that dict. Lines came out grouped by first-seen label, not in the order `listen` printed them. The label is the track's latest frequency estimate rounded to 0.1 kHz (`khz` in `crates/manta-server/src/human.rs`, refreshed by each `TrackMeta` in `crates/manta-cli/src/text_lines.rs`), so a station near a rounding boundary can print `7030.0`, `7030.1`, `7030.0` on three lines of one transmission. The scorer read those as lines 1, 3, 2. A correct three-line transcript at 7030050 Hz scored CER 0.667 instead of 0.000. Character error rate and the word-boundary alignment both depend on order; spot recall, false spots and missed calls come from the observations file and do not.

## Decision

1. D1. `score.py` keeps the decoded lines as a list of `(label_hz, text)` in print order. A slot's text joins every line whose label is within 60 Hz of the slot, in that order. The 60 Hz test is unchanged, so each slot receives the same set of lines as before; only their order can differ.
2. D2. The 60 Hz window stays: 50 Hz of label rounding plus 10 Hz of margin. It is what keeps both labels of a jittering track in the slot.
3. D3. The truth grouping, the parser and the observation-based spot report are unchanged. The bench README states the input order and the window.

## Rescore

Built with `cargo build --release -p manta-cli --locked` at the baseline. Scenes come from `python3 -I scripts/spot_bench/synth.py OUT <args>` with NumPy 2.6.0. Each scene was decoded under two profiles:

- default: `manta listen --source OUT.cf32 --source-iq` for text, and `manta decode OUT.cf32 --observations OBS.jsonl` for spots.
- canonical: the README's canonical TOML (`[spot] repetition_fusion = true`, `resegment = true`, `[detector] neighbour_mask = true`, no `[server]` table). Text came from `manta run --source OUT.cf32 --source-iq --config canonical.toml --decoded-text`, and spots from `manta decode OUT.cf32 --observations OBS.jsonl --config canonical.toml`.

The baseline `score.py` and the fixed one then scored the same truth, stderr and observation files with `--per-slot --by-fist`. Their full reports were compared byte for byte.

| Scene | `synth.py` arguments | Profile | CER | Weak slot CER | Boundary P / R | Spot recall, false | Old vs new report |
|---|---|---|---|---|---|---|---|
| pair +140 Hz | `--seed 3 --minutes 8 --wpm 20 --offsets 0,140 --snrs 30,10` | default | 1.204 | 2.408 | 1.000 / 0.964 | 0/2, 0 | identical |
| | | canonical | 0.002 | 0.004 | 1.000 / 0.964 | 2/2, 0 | identical |
| pair +180 Hz | same, `--offsets 0,180` | default | 0.340 | 0.680 | 0.988 / 0.964 | 1/2, 0 | identical |
| | | canonical | 0.000 | 0.000 | 1.000 / 0.964 | 2/2, 0 | identical |
| pair +250 Hz | same, `--offsets 0,250` | default | 0.004 | 0.009 | 1.000 / 0.964 | 1/2, 0 | identical |
| | | canonical | 0.000 | 0.000 | 1.000 / 0.964 | 2/2, 0 | identical |
| pair +300 Hz | same, `--offsets 0,300` | default | 0.000 | 0.000 | 1.000 / 0.964 | 1/2, 0 | identical |
| | | canonical | 0.000 | 0.000 | 1.000 / 0.964 | 2/2, 0 | identical |
| lone control | `--seed 3 --minutes 8 --wpm 20 --offsets 0 --snrs 30` | default | 0.000 | n/a | 1.000 / 0.929 | 0/1, 0 | identical |
| | | canonical | 0.000 | n/a | 1.000 / 0.929 | 1/1, 0 | identical |
| fist keyer | `--seed 5 --minutes 8 --fists keyer` | default | 0.000 | n/a | 1.000 / 1.000 | 13/16, 0 | identical |
| | | canonical | 0.000 | n/a | 1.000 / 1.000 | 13/16, 0 | identical |
| fist K4EWG-like | `--seed 5 --minutes 8 --fists k4ewg` | default | 0.006 | n/a | 0.999 / 0.891 | 14/16, 0 | identical |
| | | canonical | 0.006 | n/a | 0.999 / 0.891 | 14/16, 0 | identical |
| fist bug | `--seed 5 --minutes 8 --fists bug` | default | 0.070 | n/a | 1.000 / 0.771 | 4/16, 0 | identical |
| | | canonical | 0.071 | n/a | 1.000 / 0.769 | 10/16, 0 | identical |
| fist heavy hand | `--seed 5 --minutes 8 --fists heavy` | default | 0.027 | n/a | 0.883 / 0.930 | 10/16, 0 | identical |
| | | canonical | 0.027 | n/a | 0.883 / 0.930 | 13/16, 1 (`W2I`) | identical |

All 18 seeded pair and fist comparisons are byte-identical, so spot recall, false spots, missed calls and every text metric are the same under both scorers. No track in these scenes printed a label that left one value and came back to it. Only the default pair +140 Hz run had a track with two labels at all, and its change came on the last line, which keeps grouped order equal to print order.

Positive control: the pair +250 Hz with `--seed 11 --minutes 2` (otherwise as above), where the weak track printed `7030.3`, `7030.3`, `7030.2`, `7030.3`, `7030.3`. Under both profiles the weak slot (7030250 Hz) went from CER 0.137 to 0.000 and the scene from 0.088 to 0.020. Word-boundary precision 0.955 and recall 0.976, spot recall 2/2, no false spot and no missed call were the same under both scorers.

## The MAN-607 figures

`docs/DECISIONS/2026-12-16-man607-resegmentation-and-spot-yield.md` is left as written. Its fist-scene figures (keyer 16 / 16, K4EWG-like 14 / 15, bug 8 / 15, heavy hand 11 / 15) are distinct spotted calls from the observations file, which this change cannot move. Its pair-bench CERs (0.63 / 0.69 at 140 Hz and the rest, and "every weak station at 0.01-0.02 CER") came from runs whose seeds, durations and profiles it does not record, so they cannot be reproduced exactly. The runs above are seeded comparisons made at this baseline, not a reproduction of those figures. They agree in direction: without the neighbour mask the weak station degrades at 140 and 180 Hz and recovers by 300 Hz, and with the canonical profile every weak slot is at 0.004 CER or better.

## Residual

A track's first line can carry a label outside the 60 Hz window while its estimate is still the birth channel's centre, and a line without a kHz or WPM label is not read at all. Both drop lines rather than reorder them, and this change leaves them as they were.

## Tests

`scripts/tests/test_spot_bench_score.py` writes truth, listen stderr and observation files and runs `score.py --per-slot` with `python3 -I`. `test_jitter_preserves_slot_order` scores labels `7030.0`, `7030.1`, `7030.0` at 7030050 Hz as CER 0.000 (the baseline scorer gave 0.667). `test_slot_frequency_window` includes a `7030.0` line exactly 60 Hz from the slot, and leaves one 61 Hz away out while a `7030.1` line supplies the text. `test_interleaved_slots_keep_their_own_order` interleaves two slots, and `test_stable_label_scores_zero` is the stable-label baseline. The suite runs in `ubuntu-support` and `macos-support` (`.github/workflows/ci-full.yml`) and in `scripts/pre-push.sh`.
