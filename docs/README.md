# manta documentation

Where to start depends on what you came to do. Each section below names one
entry point, then the documents to read next.

## Operators — running a node

Start here: [README "Run it as a node"](../README.md#run-it-as-a-node)

Then:

- [CONFIG.md](CONFIG.md): every config key, its default, and which commands
  and engines it affects.
- [METRICS.md](METRICS.md): every `/metrics` family, plus `/healthz` and
  `/status`.
- [packaging/README.md](../packaging/README.md): running unattended under
  systemd, launchd or Docker Compose, from a release archive or from the
  Debian package.
- [Keeping cty.dat and MASTER.SCP current](../packaging/README.md#keeping-ctydat-and-masterscp-current):
  downloading newer country-prefix and known-call lists without a release
  (MAN-316).
- [RUNBOOKS/monitoring.md](RUNBOOKS/monitoring.md): a ready Grafana dashboard
  and Prometheus alerts.
- [GUIDES/sdrconnect.md](GUIDES/sdrconnect.md): receiving SDRplay RSP IQ from SDRconnect headless.
- [GUIDES/tci.md](GUIDES/tci.md): receiving IQ from a radio program's TCI server (ExpertSDR, AetherSDR).
- [GUIDES/rtl_tcp.md](GUIDES/rtl_tcp.md): receiving an RTL-SDR dongle's IQ from an rtl_tcp server on another machine (MAN-732).
- [GUIDES/ka9q-radio.md](GUIDES/ka9q-radio.md): feeding manta one
  ka9q-radio (radiod) channel over multicast.
- [GUIDES/multiple-receivers.md](GUIDES/multiple-receivers.md): one daemon
  reading several SDRs, or several channels of one SDR, into one spot
  output (MAN-13).
- [GUIDES/iq-recording.md](GUIDES/iq-recording.md): recording a session's
  IQ with `run --record-iq`, replaying it, and reading headerless cf32/ci16
  files (MAN-309).
- [OBSERVATIONS.md](OBSERVATIONS.md): why each callsign candidate was or
  was not spotted, written by `decode --observations` (MAN-207).
- [GUIDES/n1mm-spectrum.md](GUIDES/n1mm-spectrum.md): sending a receiver's
  spectrum to N1MM+'s Spectrum Display, as CW Skimmer does (MAN-141).
- [GUIDES/pskreporter-and-lan-loggers.md](GUIDES/pskreporter-and-lan-loggers.md):
  reporting spots to PSKReporter, and sending them to LAN loggers such as
  GridTracker as WSJT-X UDP (MAN-142).
- The [runbooks](#runbooks) below.
- `manta <command> --help` for every flag, or `man manta` once the man
  pages are installed
  ([README](../README.md#tab-completion-and-man-pages)).

## Contributors — changing the code

Start here: [ARCHITECTURE.md](../ARCHITECTURE.md)

Then:

- [AGENTS.md](../AGENTS.md): project status, multi-agent rules and the
  review-convergence policy.
- [DECISIONS/README.md](DECISIONS/README.md): every dated decision record,
  newest first.
- [wiki/INDEX.md](../wiki/INDEX.md): accumulated gotchas, manta's canonical wiki.
  GitHub's Wiki tab is not used; disabling it remains an owner step
  ([MAN-152](DECISIONS/2026-10-13-man152-one-wiki.md)). The wiki points at
  the code and these docs; it loses any conflict with them.
- [CHANGELOG.md](../CHANGELOG.md): changes, and the rule for when decoder
  output may change.
- [SPOT-SCHEMA.md](SPOT-SCHEMA.md): the JSON spot stream, if you are
  building a consumer.
- [LIVE-STATE.md](LIVE-STATE.md): the live-state stream, if you are
  building a dashboard.

## Researchers — the algorithms and how they're measured

Start here: [SPEC-decode-core.md](SPEC-decode-core.md)

Then:

- [SPEC-decode-core-v2.md](SPEC-decode-core-v2.md): the experimental
  `edge-legacy` and `hsmm` decode engines.
- [ROADMAP.md](../ROADMAP.md): milestones M0 to M4 and their acceptance
  gates.
- `manta bench sensitivity`: the recall/CER-vs-SNR table on synthetic
  signals, regenerable from any build
  ([decision record](DECISIONS/2026-10-10-man116-sensitivity-benchmark.md)).
- `manta decode --weak-report KEY`: for each injected station in an
  answer key, the step that lost it (track start, decoder or copy), with
  totals per 3 dB SNR band
  ([decision record](DECISIONS/2026-12-23-man742-weak-signal-report.md)).
- [DECISIONS/README.md](DECISIONS/README.md): the measurement and gate
  records, such as the decode-core-v2 stage-2 gate.
- [archive/plans/](archive/plans/): an archive of the plans and design
  specs AI agents wrote for the July to September 2026 work. A historical
  record, not normative; the SPEC files and decision records are.

## Reference

| Document | What it answers |
|---|---|
| [CONFIG.md](CONFIG.md) | What a config key does, its default, and whether it is wired to behaviour yet. |
| [METRICS.md](METRICS.md) | What a `/metrics` family measures, its labels, and when it has samples. |
| [SPOT-SCHEMA.md](SPOT-SCHEMA.md) | Every field of the `:7301` JSON Lines / WebSocket spot message. |
| [CLI-JSON.md](CLI-JSON.md) | Every field of `manta decode --json`, `manta run --json` and `manta doctor --json`, for scripts. |
| [LIVE-STATE.md](LIVE-STATE.md) | The opt-in live-state stream on `[server].live_port` for dashboards: band noise floor and activity, each track's text and candidates, and why each candidate was or was not spotted. |
| [SPEC-decode-core.md §9](SPEC-decode-core.md#9-configuration-keys) | The normative decode-core defaults and the keys that are still compile-time constants. |
| [COMPARISON.md](COMPARISON.md) | Neutral links to SparkSDR, sdroxide, OpenWebRX+/csdr-skimmer and sdrainer — manta makes no capability claims about them (MAN-360). |

## Runbooks

| Runbook | For | Use it when |
|---|---|---|
| [network-exposure.md](RUNBOOKS/network-exposure.md) | Operators | Deciding which listeners to expose, and to whom. |
| [node-health.md](RUNBOOKS/node-health.md) | Operators | Telling whether a running node is healthy from `/healthz` and `/metrics`. |
| [uplink-health.md](RUNBOOKS/uplink-health.md) | Operators | Checking an RBN uplink with `manta status`. |
| [monitoring.md](RUNBOOKS/monitoring.md) | Operators | Setting up the shipped Grafana dashboard and Prometheus alerts (MAN-129). |
| [setup-checks.md](RUNBOOKS/setup-checks.md) | Operators | Checking a whole setup with `manta doctor` before and after installing it as a service (MAN-126). |
| [rbn-comparison.md](RUNBOOKS/rbn-comparison.md) | Operators | Grading a live node's spots against the RBN feed with `[rbn_compare]`, and replaying a node's spot log with `manta grade` (MAN-301); the paired report against a co-located skimmer with `manta grade --paired` (MAN-97); per-program bust rates with `manta bench rbn-busts` and the per-node comparison with `--per-node` (MAN-642). |
| [aggregator-swap.md](RUNBOOKS/aggregator-swap.md) | Operators | Checking an admitted Aggregator’s upstream swap from Skimmer to manta (MAN-17). |
| [secondary-skimmer-field-node.md](RUNBOOKS/secondary-skimmer-field-node.md) | Operators | Running a 30-day secondary-skimmer field node behind an RBN Aggregator (MAN-96). Its kit is in [RUNBOOKS/field-node/](RUNBOOKS/field-node/). |
| [m1-w1aw-live-copy.md](RUNBOOKS/m1-w1aw-live-copy.md) | Contributors | Running the M1 manual acceptance: a live W1AW copy. |
| [m2-pi4-cpu-budget.md](RUNBOOKS/m2-pi4-cpu-budget.md) | Contributors | Running the M2 Raspberry Pi 4 CPU-budget gate. |
| [aggregator-rbn-capture.md](RUNBOOKS/aggregator-rbn-capture.md) | Contributors | Checking the experimental RBN uplink against a consenting Aggregator operator's recorded RBN traffic (MAN-90). |
| [real-audio-corpus.md](RUNBOOKS/real-audio-corpus.md) | Contributors | Using, pinning, hosting and scoring the real-audio corpus, and transcribing VP8GEO (MAN-119). |
| [analysis-host.md](RUNBOOKS/analysis-host.md) | Contributors | Running grading, the nightly gate and A/B runs on a machine other than the recording host, and proving it (MAN-678). |
| [release.md](RUNBOOKS/release.md) | Maintainers | Cutting a release. |
| [ci-trust-boundary.md](RUNBOOKS/ci-trust-boundary.md) | Maintainers | Changing CI or the repository's one-time trust settings. |
| [fleet-checkout-rename.md](RUNBOOKS/fleet-checkout-rename.md) | Maintainers | Moving an old `skimmer` checkout to `manta` (MAN-27). |
