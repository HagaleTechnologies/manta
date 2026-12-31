# Runbook: running analysis off the recording host (MAN-678)

For: contributors and the station operator. See the [MAN-678 decision record](../DECISIONS/2026-12-29-man678-analysis-off-the-recording-host.md).

## What counts as analysis

None of these jobs runs on the recording host. The public corpus job already runs on `ubuntu-latest`.

| Job | Work |
|---|---|
| Hourly grade | `manta decode <hour>.cf32 --json`, then `scripts/score-against-rbn.py` |
| Spot-log grade | `manta grade --spots ... --rbn ...` |
| Pass gate | `pr_gate.sh` on corpus v1 |
| Nightly gate and trend | Pass gate, then `scripts/progress-trend.py nightly` over v1 and held-out v2 slices |
| A/B gate | `ab_gate.sh <base> <candidate>` over the frozen v2 slices |
| Recall ladders | `manta decode --without ...`, then `scripts/progress-trend.py compare` |
| Owner procedures | `manta decode` on graded hours and `scripts/ensemble.py paired` |

## Choosing the host

Choose a machine other than the recording host with no CI job slots. Do not put long CPU burners on a CI host. It must run macOS or Linux on one of the release targets: `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu` or `aarch64-unknown-linux-gnu`. Install Python 3.9 or later and use a wired link to the recording store. Replaying one hour from eight 96 kS/s inputs in ten minutes needs about 37 MB/s. A slower host is acceptable, but the A/B gate already takes days on the M4 Pro.

On a host that does other work, pass `--jobs` to `manta bench sensitivity`; it otherwise uses every CPU it sees. A decode uses one thread per input (MAN-754), so it needs no thread limit.

## Getting manta for the host

Use the release archive for that target, or check out the exact gate commit and run `cargo build --release --locked -p manta-cli`. Confirm `manta --version` shows the expected 12-digit git build ID. Before every job, run `scripts/analysis-host.py check --build <12-digit id>` with the other options below.

## Reading the recordings

Mount the recording store's share or the recording volume read-only over SMB or NFS. `manta decode` reads sequentially from a mount. For headerless IQ, use a named pipe with explicit format and rate. `manta decode` opens its argument as a file path, so `-` is not stdin.

```sh
mkfifo input.cf32
ssh <host> cat <file> > input.cf32 &
manta decode input.cf32 --iq-format cf32 --sample-rate-hz <rate> --center-freq-hz <hz>
wait
rm input.cf32
```

Copy a payload and its `.meta.jsonl` together. A chunk still open on the recorder has only `.meta.jsonl.partial`; wait for it to close. `check` reads 64 KiB of the newest complete payload or WAV and fails if it cannot read the mount.

## Moving the bench tree

Keep relative layout because manifests resolve paths relative to themselves. Carry `bench/nightly-sets.json`, `bench/heldout-v2-sets.json`, `bench/frozen-sets.json`, `bench/cfg/`, `bench/inject/set-s1`, `bench/tools/ab_gate.sh`, `bench/tools/pr_gate.sh`, `corpus/v1`, `corpus/v2`, `bench/logs/` and `bench/trend.tsv`. Keep per-slice held-out reports private as the [corpus runbook](real-audio-corpus.md) requires.

## Parity before moving a baseline

With the same build on both machines, run the fixed and held-out slices in `bench/nightly-sets.json`. Put each host's reports in its own directory and name each file `<slice-id>.json`.

```sh
python3 scripts/progress-trend.py compare --sets bench/nightly-sets.json \
  --arm recording=reports/recording --arm analysis=reports/analysis
```

Require `Matched change` and `False change` of `+0`, and `none` under `Calls whose matched count differs`. If they differ, start a new trend TSV with a new two-build baseline. An A/B gate compares both builds on the same host and needs no cross-host parity run. Like-for-like builds can also use the [decode fingerprint tests](../../crates/manta-cli/tests/decode_fingerprints.rs). Across different OS or arch, [the decode spec](../SPEC-decode-core.md) promises decoded-text equality, not identical bytes.

## Driver preamble

Put this first in each hourly, nightly and A/B driver. Set `RECORDING_HOST` to the recording machine's hostname, `RECORDINGS_DIR` to the read-only recording mount and `BUILD` to the expected 12-digit build ID. Keep the analysis tooling checkout on the analysis host.

```sh
python3 "$TOOLS/scripts/analysis-host.py" check --recording-host "$RECORDING_HOST" \
  --recordings "$RECORDINGS_DIR" --build "$BUILD" || exit 1
```

Do not export a variable whose name starts with `MANTA_` to point at the repository. `manta run` refuses unknown variables: `error: unrecognized environment variable MANTA_REPO`.

## Proving the recording host stays clear

On the recording host, `check --recording-host "$RECORDING_HOST"` must fail. Then sample a day that includes 24 hourly grades and one nightly run. Repeat over one complete A/B run. Name the hourly caller with `--also` so the audit catches it even between short decoder processes.

```sh
python3 scripts/analysis-host.py audit --duration-s 86400 --interval-s 5 \
  --ledger audit-<date>.jsonl --also <hourly caller name>
```

Over the same day, run the recorder health monitor for at least one hour:

```sh
python3 scripts/ensemble.py run-check --baseline --url http://127.0.0.1:<metrics port>/metrics \
  --duration 3600 --sample-rate-hz <rate> --expect-sources <n>
```

Record each source's `input samples dropped` line. `field-node.py digest` adds gap seconds and reconnects per radio. If input drops while the audit passes, file a separate ticket for the other load.

## What to record

Append `## Cutover (<date>)` to the MAN-678 decision record. Include host name, OS and arch, the `manta --version` line, mount path, the `check` PASS line from that host and its FAIL line on the recording host. Add both audit summary lines, their ledger SHA-256 values, the `run-check` drop lines and the parity result.

## Known limits

The classifier matches a script as the program or an interpreter's script argument. When `ps` flattens a path that contains spaces, the classifier checks that the reconstructed path points to a file. Use absolute paths for tools in directories with spaces so the audit can resolve them from its own working directory. A replay hidden behind `manta run --config` looks live from the command line. A process can start and end between audit samples; keep `--also` on long-running drivers. The audit sees processes, not threads within another process. It measures analysis load, not total host CPU.
