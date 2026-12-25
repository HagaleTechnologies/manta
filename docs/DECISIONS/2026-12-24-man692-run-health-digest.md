# MAN-692: the daily digest reports each radio's gap seconds, reconnects and memory by UTC day

Date: 2026-12-24. Ticket
[MAN-692](https://linear.app/hagale/issue/MAN-692): maintainers should see a
week of continuous running on real radios reported the same way decode
quality is.

## What ships

`scripts/field-node.py digest --ledger PATH [--days N] [--node NAME]` reads
the field-node ledger that `sample` already writes every minute and prints a
`### Run health (last 7 days)` Markdown section. It has one row per radio per
complete UTC day with the gap seconds, the reconnect count and the manta
process's memory. Any day whose memory is more than 10% over the first day of
the current manta process is flagged. The operator appends its stdout to the
host's daily digest, as MAN-676 does for decode quality
([runbook section 7](../RUNBOOKS/secondary-skimmer-field-node.md#daily-run-health-digest-man-692)).

Nothing changes in `manta`, `/metrics`, `/status`, the sampler, the ledger
format or `REQUIRED_METRICS`. The weekly `report` and its JSON stay
byte-identical.

## Decisions

- **D1. A `digest` subcommand of `scripts/field-node.py`, reading the
  existing ledger.** The ledger already carries per-radio counters and RSS
  every minute, so no daemon, metric, sampler, ledger-schema or
  `REQUIRED_METRICS` change is needed. The test module and its CI steps
  already exist.
- **D2. A radio is a key of the ledger's `source_*` maps,** that is, the
  `source` label: the `[[input]]` `name`, or the receiver type for a single
  `[input]`.
- **D3. Gap seconds are completed outage seconds from
  `manta_source_down_seconds_total`.** For each same-process pair `(a, b)` of
  reachable samples, the radio's positive delta `d` is placed on the interval
  `(b.ts - d, b.ts]` and split at UTC midnights. The counter rises only when
  an outage ends, so crediting `d` to one day put a 30-hour outage on a single
  day. Placement error is at most one sample interval. Seconds are never
  placed before the process's own start. Sample-loss counters
  (`manta_input_*`) stay out: they count samples, are absent for sources
  without a loss model, and are not in the ledger.
- **D4. Reconnects are positive deltas of `manta_source_outages_total`,
  credited to the UTC day holding the instant just before `b.ts`.** In
  integers the day index is `ceil(b.ts / 86400) - 1`, so a rise on a sample at
  exactly 00:00:00 belongs to the day that just ended. `/status`
  `losses_total` is not used: it is not scraped, and it counts each failed
  reopen while down.
- **D5. Same-process pairs only.** A pair whose `start_time` differs adds
  nothing, as in `report`. That loses at most one interval of counts at a
  restart. The restart is listed as `Restarts: N (process started <ISO>, ...)`
  when the new `start_time` is at or after 00:00 of the first shown day.
- **D6. Memory for a day** is the upper median (`sorted[len // 2]`, as in
  `report`) of that day's `rss_kb` values, from the last manta process that
  ran that day only. Only reachable samples with a `start_time` count, and
  `rss_kb` counts only as an integer greater than 0. The figure is repeated
  on every radio row and labelled as the process's.
- **D7. The baseline is the first UTC day in the ledger on which the current
  process has a memory sample.** The current process is the `start_time` of
  the newest reachable sample. The baseline holds even when that day is
  partial or outside the shown days. A shown day is compared only when its
  memory comes from the current process; otherwise it reads `earlier run`
  and never flags. The flag test is `100 * (m - base) > 10 * base` on
  integers. This is the ticket's "first day" of a run without a restart, and
  leak detection needs growth since the start: a 1.5% daily leak still flags
  after a week, which a sliding baseline would hide.
- **D8. Growth is displayed in hundredths of a percent, rounded up:**
  `h = -((-10000 * (m - base)) // base)`. A flagged day never reads
  `+10.00%`, and exactly +10% reads `+10.00%` unflagged. The cost is that
  13.333% reads `+13.34%`.
- **D9. Shown days are the last `--days` (default 7) complete UTC days.** A
  complete day is one strictly before the UTC day of the newest ledger
  sample, and no shown day is earlier than the first sample's day. `Full day`
  is `yes` when the first ledger sample is at or before the day's 00:00 and
  the day holds a reachable sample with a `start_time`. Rows sort by radio,
  then day. Radios are the union of `source_*` keys in reachable samples at
  or after the first shown day's 00:00; with none, one row per day shows `-`.
  `|` in a radio name is escaped. No wall clock is read, so the output depends
  only on the ledger.
- **D10. States and exit codes.** A rendered table, the empty state and the
  no-complete-day state exit 0, flagged days included (MAN-676 also exits 0
  on a flag). An unreadable ledger prints the unavailable section on stdout,
  the error on stderr, and exits 2. A bad flag exits 2 with nothing on
  stdout. Interior corrupt ledger lines add a closing count line and exit 0.
- **D11. An outage still running is named, not estimated.** A radio with
  `source_health == 0` at the newest reachable sample gets a
  `Down at the newest sample` line, because its seconds are not in the
  counter yet.
- **D12. One ledger per invocation, and `--node` names the section.** A
  station running one daemon per radio gets one section per daemon, and its
  memory is then exactly per radio. Two single-`[input]` daemons would both
  label their radio by receiver type, so the title tells them apart.
  `--node` must be non-empty after stripping and on one line.
- **D13. The weekly `report` and its JSON stay byte-identical.** MAN-96's
  verdict code is not touched.
- **D14. The 7-day acceptance on the station's radios is a hand step.** It is
  listed under "Open steps" below.

The layout (one row per radio per day, the process memory repeated on each
radio's row), complete days only, and the per-process baseline were the
plan's defaults for review; they are what ships.

## Reproduction

On a synthetic week (two radios, four outages, 1009 samples at 600 s), the
naive rule that credits each counter delta to the later sample's day put
radio-b's whole 108000 s outage on 2026-01-06. Placing it back in time gives
43200 s on 2026-01-05 and 64800 s on 2026-01-06. Each radio's per-day gap
seconds and reconnects, summed over all days, equal `report`'s
`source_outages.by_source` for the same ledger (radio-a 7320 s / 2, radio-b
108000 s / 2), with and without a restart.
`scripts/tests/test_field_node.py` (`RunHealthDigestTests`) pins this week's
section byte for byte.

## Open steps

- Hand-run acceptance, owned by the station operator: let manta run on the
  station's radios for 7 days without a restart, with
  `manta-field-ledger.service` recording `--rss-unit`. Then run
  `python3 /opt/manta/scripts/field-node.py digest --ledger /var/lib/manta-field/ledger.jsonl`,
  confirm one row per radio per day with gap seconds, reconnects and memory,
  and keep the output with the date and the node's name here.
