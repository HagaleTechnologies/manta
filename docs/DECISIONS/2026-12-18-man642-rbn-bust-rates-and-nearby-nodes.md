# MAN-642: RBN skimmer programs' bust rates, and manta beside nearby nodes

Manta was graded against RBN as a whole. That gave maintainers no per-program accuracy baseline and no comparison with nearby skimmers hearing the same propagation. This decision adds two offline views over public files. See the [RBN comparison runbook](../RUNBOOKS/rbn-comparison.md).

## Decisions

- **D1 — Command and engine.** `manta bench rbn-busts` reads one daily RBN CSV and the public node list; the pure `manta_server::rbn_compare::bust` engine finds busts. No radio or service is needed.
- **D2 — One edit.** A rival callsign is exactly one Levenshtein edit away. Two-edit extensions are excluded because their evidence is weaker.
- **D3 — Few all day, many nearby.** A candidate call was heard by at most 2 distinct nodes in the file. A rival must have at least 6 distinct nodes within 500 Hz and 300 seconds of the candidate spot. Bounds are inclusive and flags can change these thresholds.
- **D4 — Per-spot denominator.** Each counted CQ or DX CW row is a spot, including repeats by one node. Bust rate is bust rows divided by counted rows.
- **D5 — Current software name.** Join the spotter to the node list by its exact normalized call, including SSID. `sk_ver` versions beginning with 1 group as Skimmer Server, 2 as CW Skimmer, and UberSDR variants group as UberSDR Skimmer. Other version suffixes are removed. A listed empty value is `(blank sk_ver)`; an absent exact call is `(not on node list)`.
- **D6 — Local public files.** The command never downloads. The operator unzips RBN's daily archive and saves `nodes/detail_json.php`; its file name supplies the printed node-list date. RBN has no software history, so the report attributes past spots to today's listed software.
- **D7 — Archive rows and units.** The archive must have `callsign`, `freq`, `dx`, `date`, `mode` and `tx_mode`. Count only CW rows of type CQ or DX; other CW rows and non-CW rows are reported separately. Frequency in kHz is rounded to Hz; the RBN `(N rows)` trailer is ignored.
- **D8 — Explicit paired extension.** `manta grade --paired --per-node` appends per-node text and JSON; without the flag, paired output is unchanged. Rows follow sorted `--spotter` order.
- **D9 — Same independent jury.** For each node, manta spots and that node's reports are both graded by the other RBN spotters. Exclude every SSID of the node's and manta's stations, plus operator exclusions. `match` and `disagree` both count as corroborated calls. Divide matched spots by the explicit window's minutes.
- **D10 — Distinct calls per band.** Both, manta-only and node-only are set counts of `(call, band)` inside the window and passband. The node's calls must pass manta's plausible-callsign grammar.
- **D11 — Required inputs.** `--per-node` needs `--paired`, `--rbn`, `--start` and `--end`; a single-skimmer transcript provides no independent jury.
- **D12 — Reproducible fixtures.** Hand-worked synthetic files test thresholds and the paired metrics. A pinned 253-row excerpt of the real 2026-12-17 archive tests the bust rule. A real W5AU canonical spot capture was unavailable, so the nearby-node example uses the same node name with synthetic spots.

## Full-day benchmark

The public `20261217.csv` archive was downloaded from `https://data.reversebeacon.net/rbn_history/20261217.zip` on 2026-12-18. Its ZIP SHA-256 is `1b0178d0ed4857d7fecb02a00dd2c05ea681488c85bacbb2955c6ca7accf3b07`. The unzipped CSV SHA-256 is `a34e753a8764c04f9fa0b9370d79e1eb8c767ea01f35265a79a0a70780d54a33`. The node list was fetched from `https://www.reversebeacon.net/nodes/detail_json.php` on 2026-12-18. It had 304 entries at fetch time. The committed excerpt's SHA-256 is `db2b7d4f4adf6dbe90821012a5b6ebb4eacc04538fe164bb9fc3483a4f794339`.

Run `manta bench rbn-busts --rbn 20261217.csv --nodes nodes-2026-12-18.json` from the two downloaded files. The count independent of the node list is 378748 CW CQ and DX spots from 277 spotters, of which 1566 are busts (0.41%). The Rust command completed in 2 seconds in a debug build on 2026-12-18. The current node list has 304 entries; program rows can change when that list changes. The full-day totals are 378748 spots from 277 spotters and 1566 busts.

| Software | Nodes | Spots | Busts | Bust rate |
|---|---:|---:|---:|---:|
| Skimmer Server | 189 | 266881 | 1321 | 0.49% |
| UberSDR Skimmer | 41 | 76955 | 82 | 0.11% |
| 0.2.1 | 1 | 5560 | 53 | 0.95% |
| SparkGap | 3 | 5526 | 9 | 0.16% |
| CW Skimmer | 15 | 4567 | 11 | 0.24% |
| (not on node list) | 13 | 4300 | 21 | 0.49% |
| (blank sk_ver) | 3 | 3768 | 13 | 0.35% |
| dcskim | 2 | 3209 | 25 | 0.78% |
| saturn-wspr | 1 | 1980 | 9 | 0.45% |
| VKVSkimmer_CW | 5 | 1969 | 6 | 0.30% |
| Ditty | 1 | 1872 | 5 | 0.27% |
| 6.4 | 1 | 1739 | 6 | 0.35% |
| CW-Xray | 1 | 421 | 5 | 1.19% |
| SkyNet | 1 | 1 | 0 | 0.00% |
| total | 277 | 378748 | 1566 | 0.41% |

Rust sensitivity runs on the same full-day files show the total busts change with thresholds:

| `--few-nodes` | `--many-nodes` | `--within-hz` | `--within-secs` | Busts |
|---:|---:|---:|---:|---:|
| 2 | 6 | 500 | 300 | 1566 |
| 1 | 6 | 500 | 300 | 1105 |
| 3 | 5 | 500 | 300 | 1913 |

## Out of scope

The command does not download files, read ZIP archives, compute per-hour or per-node bust rates, or add live metrics. It does not apply a two-edit bust rule. Manta's decode output is unchanged.

## Open external step

When W5AU's canonical 40 m spot capture exists, run `manta grade --paired --per-node --spots <W5AU-spots.jsonl> --rbn 20261217.csv --spotter K5TR --spotter N5RZ --passband-khz 7000-7300 --start 2026-12-17T03:00:00Z --end 2026-12-17T04:00:00Z` and record the observed comparison. No such capture was available here.
