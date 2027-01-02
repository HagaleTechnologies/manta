# Runbook: the real-audio corpus (MAN-119)

The real-audio corpus is a few off-air recordings that manta decodes and
scores against ground truth: B2 (15 minutes of CQ WW CW 2025 on 40 m, IQ,
with RBN's own spots as truth), WPX (10 minutes of a WPX CW contest, IQ, no
truth) and VP8GEO (5 minutes of a pileup, mono audio, truth pending a hand
transcript). The audio is not in git. `crates/manta-testkit/audio-corpus/manifest.json`
pins each file by SHA-256 and holds its score floors.

For: contributors with a local copy of the recordings, and the maintainer
who hosts them for the nightly `corpus.yml` workflow.

Corpus details and provenance:
[crates/manta-testkit/audio-corpus/README.md](../../crates/manta-testkit/audio-corpus/README.md).
Decision record:
[2026-10-14-man119-streaming-wav-and-real-audio-corpus](../DECISIONS/2026-10-14-man119-streaming-wav-and-real-audio-corpus.md).

## 1. Using a local copy

Put the recordings in one directory under the names `manifest.json` gives
them. B2 is the as-received file, `B2_20251129_000000_7080kHz.source.wav`,
not the older PCM16 conversion. `crates/manta-testkit/audio-corpus/` itself
works: `.gitignore` keeps the audio there out of git.

B2's truth, `ground-truth/B2_20251129_000000_7080kHz.rbn.csv`, is RBN's data
and not in git (MAN-249). Build it first with the recipe in the corpus
README's
[*Ground truth*](../../crates/manta-testkit/audio-corpus/README.md#ground-truth)
section; without it, `score` reports B2 as `cannot score against …`.

Check a pinned file is the one the manifest means:

```sh
sha256sum crates/manta-testkit/audio-corpus/B2_20251129_000000_7080kHz.source.wav
# 74eba71e00fede9cab8067f9ff5a043396066015bbf8c23232788279b9f1c5f2
```

Stream every IQ recording end to end through `WavIqSource`. The test checks
each file's channels, rate and bit depth against the manifest, that the
frame count equals the header's, and that the samples are non-zero and
within ±1.0. It prints one `<file>: <n> frames streamed` line per file:

```sh
MANTA_CORPUS_DIR="$PWD/crates/manta-testkit/audio-corpus" \
  cargo test --release --locked -p manta-testkit --test real_audio_corpus -- --nocapture
```

`MANTA_CORPUS_DIR` must be an absolute path. Cargo runs the test from
`crates/manta-testkit`, so a relative path resolves there and finds none
of the recordings.

With `MANTA_CORPUS_DIR` unset the test only parses the manifest and prints
`skipping: MANTA_CORPUS_DIR is not set`. Set to a directory holding none of
the recordings, it fails with `holds none of the manifest's recordings`.

Decode and score everything present:

```sh
cargo build --release --locked -p manta-cli
python3 scripts/corpus.py score \
  --corpus-dir crates/manta-testkit/audio-corpus \
  --manta target/release/manta \
  --json-out /tmp/corpus-results.json
```

`score` runs `manta decode <file> --json` for each IQ recording (with
`--center-freq-hz` when the manifest gives one) and `manta run --source
<file> --json` for each audio recording. It prints a Markdown table: exit
code, spot count and wall time per file, and for B2 the precision and recall
against all RBN spotters and against K5TR alone. Exit codes: 0 when every
decode succeeded and every floor held, 1 when a decode failed or a floor was
missed (the message names the floor), 2 when the directory holds no
manifest recording.

To decode B2 by hand, give its centre frequency; `WavIqSource` does not read
the frequency embedded in the WAV:

```sh
target/release/manta decode \
  crates/manta-testkit/audio-corpus/B2_20251129_000000_7080kHz.source.wav \
  --center-freq-hz 7080000 --json > b2.json
scripts/score-against-rbn.py b2.json \
  crates/manta-testkit/audio-corpus/ground-truth/B2_20251129_000000_7080kHz.rbn.csv \
  --capture-start 2025-11-29T00:00:00Z --sample-rate-hz 192000
```

`manta decode` streams the file, so a 1 GB recording decodes in under
20 MiB of memory. B2 takes several minutes in a release build.

## 2. Pinning a recording

`scripts/corpus.py fetch` downloads only entries with a `sha256`, so pin a
recording before uploading it. WPX and VP8GEO are not pinned yet.

1. Hash the exact file you will upload:
   ```sh
   sha256sum wpx_cw_iq_96khz.wav
   ```
2. In `manifest.json`, set the entry's `sha256` to that hash (64 lowercase
   hex characters). Check `sample_rate_hz` and, for `iq` entries,
   `bits_per_sample` (16, 24 or 32) against the file.
3. Run the manifest checks and the gated test on the file:
   ```sh
   python3 -m unittest scripts.tests.test_corpus -v
   MANTA_CORPUS_DIR="$(cd <dir> >/dev/null && pwd)" cargo test --release --locked -p manta-testkit --test real_audio_corpus -- --nocapture
   ```
   The gated test fails if the header disagrees with the manifest. The
   `cd <dir> >/dev/null && pwd` makes the path absolute, which the test
   needs; the redirect drops the path `cd` echoes when `CDPATH` is set.
4. Commit the manifest change. A pin changes only with the file: uploading a
   re-encoded or trimmed copy needs a new hash.

## 3. Hosting after rights are confirmed

Nothing is uploaded until the volunteer operator's redistribution
permission is recorded. Do the steps in order.

1. Record the permission in the corpus README's *Provenance and licensing*
   section, and merge that change. If the permission covers only some
   recordings, upload only those. Without it, stop here.
2. Create a prerelease that is not marked latest. The release workflows
   trigger only on `v[0-9]*` tags, so the `corpus-v1` tag builds nothing:
   ```sh
   gh release create corpus-v1 --prerelease --latest=false \
     --title "Test corpus (not a manta release)" \
     --notes "Real-audio test recordings for manta's nightly corpus.yml. Not a manta release. Provenance and licence: crates/manta-testkit/audio-corpus/README.md."
   ```
3. Upload the pinned files under their manifest names. Each release asset
   must be under 2 GiB:
   ```sh
   gh release upload corpus-v1 B2_20251129_000000_7080kHz.source.wav
   ```
4. Check the hosted copy matches its pin:
   ```sh
   python3 scripts/corpus.py fetch --dest "$(mktemp -d)" \
     --base-url https://github.com/HagaleTechnologies/manta/releases/download/corpus-v1
   ```
5. Add a step to `corpus.yml`, before `score`, that builds B2's truth CSV
   with the corpus README's *Ground truth* recipe. The CSV is not in git
   (MAN-249), so without that step every nightly run reports B2 as
   `cannot score against …`.
6. Set the repository variable that turns the workflow on:
   ```sh
   gh variable set MANTA_CORPUS_BASE_URL \
     --body https://github.com/HagaleTechnologies/manta/releases/download/corpus-v1
   ```
7. Run the workflow once instead of waiting for the night:
   ```sh
   gh workflow run corpus.yml
   gh run watch
   ```

Release assets have no bandwidth cap, which is why the corpus is not in Git
LFS: a nightly uncached 1.4 GB pull uses LFS's free 10 GiB a month in about
a week (decision D4).

## 4. Reading a nightly result and tightening floors

`corpus.yml` runs at 07:41 UTC and on `workflow_dispatch`. It fetches,
builds, runs the gated test, then `corpus.py score`. It is not a required
check; a failure shows as a red run on the Actions page.

- The run's summary page shows `score`'s Markdown table.
- The `corpus-results` artifact holds `corpus-results.json`, the full
  results:
  ```sh
  gh run download <run-id> -n corpus-results
  ```
- A `fetch` failure names the file and the expected and actual hashes: the
  hosted copy changed, or the pin is wrong.
- A gated-test failure means `WavIqSource` could not stream a real file to
  its end, or the header disagrees with the manifest. That is a bug to fix
  in the reader, not a reason to convert the file.
- A `score` failure names the decode that failed or the floor that was
  missed.

B2's floors (`min_spots` 50, `min_precision` 0.20, `min_recall` 0.02) and
WPX's (`min_spots` 10) are catastrophe floors, set well under the stale
2026-09 baseline. After the first hosted run (FU-1), set each floor to that
run's measured value minus a margin, say why in the commit, and record the
measured numbers in the corpus README's *Ground truth* section. A later
change that moves the numbers on purpose updates the floors in the same
pull request.

## 5. Transcribing VP8GEO

VP8GEO has no RBN reference, so its ground truth is a hand transcript. It
takes about a day of listening.

1. Open `vp8geo_cw_48khz.wav` in an editor with a spectrogram view, such as
   Audacity (track menu → *Spectrogram*). The spectrogram gives each
   signal's pitch and start and end times.
2. Transcribe at least 300 s of the 323 s file in the format in the corpus
   README's
   [*Transcript ground truth*](../../crates/manta-testkit/audio-corpus/README.md#transcript-ground-truth)
   section: one row per transmission, `start_s,end_s,pitch_hz,text`. Write
   only copy you are sure of and leave the rest out; do not use
   placeholders. Leave `pitch_hz` empty when you cannot tell.
3. Save it as
   `crates/manta-testkit/audio-corpus/ground-truth/vp8geo_cw_48khz.transcript.csv`.
4. Add the truth to the VP8GEO entry in `manifest.json`:
   ```json
   "truth": {"kind": "transcript", "path": "ground-truth/vp8geo_cw_48khz.transcript.csv"}
   ```
5. Decode and score:
   ```sh
   target/release/manta run --source vp8geo_cw_48khz.wav --json > vp8geo.jsonl
   scripts/score-transcript.py vp8geo.jsonl \
     crates/manta-testkit/audio-corpus/ground-truth/vp8geo_cw_48khz.transcript.csv \
     --sample-rate-hz 48000 --json
   ```
   It reports spot precision, call recall and word recall, matched within
   10 s and 100 Hz (`--time-tol-s`, `--pitch-tol-hz`). Without
   `--dial-freq-hz`, `run` reports each spot's audio pitch as its
   frequency, which is what the transcript's `pitch_hz` holds. Spot
   precision is a lower bound: a caller you could not hear but manta
   copied counts against it.
6. Record the numbers in the corpus README's *Ground truth* section and
   commit the transcript, the manifest change and the README together.
   From then on `scripts/corpus.py score` scores VP8GEO too. Add a
   `min_precision` floor to the entry only after a second run confirms the
   number.

## 6. Finding which stage lost B2's signals (loss funnel)

`manta oracle --funnel PATH` (MAN-198) charges each K5TR episode in B2's
truth to the earliest pipeline stage that lost it. It is a diagnostic, not
a score: nothing gates on it.

1. The oracle reads the centre frequency from a `<name>.json` sidecar next
   to the WAV, not from `--center-freq-hz`. Link B2 into a scratch
   directory outside the repository and write the sidecar there:
   ```sh
   mkdir -p /tmp/b2-funnel
   ln -sf "$PWD/crates/manta-testkit/audio-corpus/B2_20251129_000000_7080kHz.source.wav" \
     /tmp/b2-funnel/b2.wav
   echo '{"center_freq_hz": 7080000.0}' > /tmp/b2-funnel/b2.json
   ```
2. Run the oracle with the funnel:
   ```sh
   target/release/manta oracle /tmp/b2-funnel/b2.wav \
     crates/manta-testkit/audio-corpus/ground-truth/B2_20251129_000000_7080kHz.rbn.csv \
     --spotter K5TR --capture-start 2025-11-29T00:00:00Z \
     --funnel /tmp/b2-funnel/b2.funnel.jsonl
   ```
   stdout is the plain oracle summary, unchanged. One `note: loss funnel:`
   line on stderr gives the per-stage loss counts.
3. Read `/tmp/b2-funnel/b2.funnel.jsonl`: a header, one `lossFunnel` record per episode
   with `lostAt` and `detail`, and a `lossFunnelSummary`. The stages and
   every `detail` value are defined in
   [the decision record](../DECISIONS/2026-11-03-man198-loss-funnel.md).

Do not commit funnel outputs: B2 and its truth are not in the repository,
and the numbers belong in the decision record of the ticket that acts on
them.

## 7. Grading an hour with a second receiver (MAN-636)

**Spots scored (MAN-735).** The grade scores the spots an RBN-style
(canonical) output sends. By default it leaves out spots whose
`policyLevel` is `permissive`, such as W1AW's scheduled bulletins and code
practice (MAN-635), which RBN never spots; a spot with no `policyLevel`
counts as canonical. Recall counts a truth bin as found only when a scored
spot matched it. `--policy all` scores every spot, as grades did before
MAN-735. The header prints `policy:` after `min_spotters:` in every grade.
The decision is in
[its record](../DECISIONS/2027-01-02-man735-rbn-grade-scores-canonical-spots.md).

A strict miss is not always a decode error. `score-against-rbn.py` sorts
every scored primary spot into one of four outcomes, in this order:

1. **true positives**: the strict match against the RBN CSV
   (`--time-tol-s`, default 90 s; `--freq-tol-hz`, default 500 Hz), or
   between two RBN reports of the call on its frequency (MAN-731: each
   within `--bracket-s`, default 900 s, with no report of the call on
   another frequency in between; printed as
   `  between RBN reports on its frequency:`).
2. **RBN near**: the CSV holds the same call within 900 s and 1000 Hz,
   from any spotter, even when `--spotter` or `--min-spotters` narrows the
   strict reference.
3. **corroborated, not in RBN**: an `--also-heard-by` report holds the
   same call in the same amateur band within 120 s and 1000 Hz.
4. **false positives**: everything left. `false-spot rate` is this count
   over the scored primary spots.

The evidence limits are inclusive and fixed: the strict tolerances do not
move them. `confirmed elsewhere` is the sum of outcomes 2 and 3. Recall and
the truth-bin count stay strict. Precision and `scripts/corpus.py`'s matched
counts include spots between RBN reports; `--bracket-s 0` gives the strict
figures. `scripts/progress-trend.py` stays strict.

Grade the 122-16's 12:00-13:00 UTC hour with the RSP1B as the second
receiver:

```sh
scripts/score-against-rbn.py 122-16-1200.json rbn-1145-1315.csv \
  --capture-start 2026-12-17T12:00:00Z --sample-rate-hz 192000 \
  --also-heard-by rsp1b.json 2026-12-17T11:00:00Z 48000
```

- The primary hour slice must keep its original capture start and
  `sampleTs` counters. A slice re-based to zero gives every spot the wrong
  time.
- Give each peer report whole, with its own capture start and sample rate.
  It must cover the scored hour plus at least two minutes either side when
  that audio exists, or a spot near the hour edge loses its corroboration.
- Give the RBN CSV 15 minutes either side of the hour, or a spot near the
  edge loses its RBN-near evidence. The same padding supplies the bracket
  endpoints (MAN-731) for a spot near the hour edge.
- The CSV may keep RBN's closing `(N rows)` line. The grade skips it
  (MAN-702), so there is no need to strip it.
- The CSV and the strict filters set the recall denominator: `RBN truth
  unique call+kHz bins in window` counts the strict reference's bins in the
  CSV you supplied, so a padded CSV adds bins from outside the hour and
  lowers recall and raises false negatives. Read recall from a run with
  the unpadded hour's CSV, or compare recall only between runs padded the
  same way. The padding is for the RBN-near evidence.
- If the primary node uploads its own spots to RBN, remove its skimmer's
  rows from the CSV first. Otherwise its own uploads match its own spots:
  as strict true positives with no `--spotter`, and as RBN near even with
  one, because the RBN-near pass reads every spotter's rows.
- Decode each peer with its RF frequency (`--center-freq-hz` or the dial
  frequency for audio). A peer report whose spots all fall outside the
  amateur bands exits 2.
- `--also-heard-by` repeats for a third receiver. A peer that is the
  primary file (a symlink or hard link included) or repeats another peer
  exits 2. A copied report from the same receiver is not independent
  evidence either; the script cannot detect that, so do not supply one.
- Grade the other direction too: swap the primary and the peer. Both
  directions should list the shared calls as corroborated.

Two receivers can share a decoder error, so a corroborated call is strong
evidence, not proof. The definitions and fixture results are in
[the decision record](../DECISIONS/2026-12-18-man636-spot-grading-corroboration.md).

### Bust rate (MAN-643)

The false-spot rate counts real stations RBN missed. The number other
skimmer software is judged by is MAN-642's RBN-consensus bust rate. Add
`--rbn-day` with the unzipped RBN daily CSV for the hour's UTC day:

```sh
scripts/score-against-rbn.py hour-0100.json rbn-0100.csv \
  --capture-start 2026-12-17T01:00:00Z --sample-rate-hz 192000 \
  --rbn-day rbn-20261217.csv
```

The grade then prints `bust day:` after `policy:`, and
`RBN-consensus busts: B of N canonical CW CQ spots` and `bust rate:`
after `false-spot rate:`. The other lines do not change. With samples on, a
`sample RBN-consensus busts` section lists each bust with its rival call and
that rival's node count.

- **Definition.** A counted spot is a bust when its call was heard by at
  most 2 distinct nodes in the day file plus this report, and a call exactly
  one edit away was heard by at least 6 distinct nodes within 500 Hz and
  300 s of it. Bounds are inclusive. Bust rate is bust spots over counted
  spots, repeats included; with nothing counted it prints `n/a`. This is
  `manta bench rbn-busts`' rule with its defaults, and there are no flags to
  change it.
- **Counted spots.** The report's CW spots with `spotType` `cq` that are not
  `policyLevel` `permissive`: the spots a node would upload to RBN. A spot
  without `mode` counts as CW, and one without `policyLevel` as canonical.
  These spots join the day's CW CQ and DX rows as one more node.
- **One day.** Pass the whole UTC day's file, not the padded hour CSV:
  rarity is counted over the file. Unzip RBN's archive first; a `.zip` exits
  2. A counted spot on another UTC date exits 2. The `bust day:` line prints
  the file's span, so a partial file is visible.
- **A node that uploads to RBN.** Remove its skimmer's rows from the day
  file too, as for the hour CSV. Otherwise its own uploads count as a second
  node for its own spots.
- **Summing hours.** Add the busts and the counted spots across hours, then
  divide. Do not average the hourly rates.

The rule is a heuristic, not ground truth. The decisions and the fixture
result are in
[the decision record](../DECISIONS/2026-12-20-man643-hourly-grade-bust-rate.md).

A move to a host whose parity run differs also starts a new baseline ([analysis-host.md](analysis-host.md#parity-before-moving-a-baseline)).

## Bench-host nightly build progress (MAN-676)

Run the job on the analysis host, never on the recording host ([analysis-host.md](analysis-host.md)).

The private bench nightly job runs the existing pass gate first. For a passed
build, export the same 21 `corpus/v1` slices, the sealed 33 `corpus/v2` slices,
and the fixed MAN-671 set-s1 injection cohort. Keep v2 out of `pr_gate.sh`.
The repository supplies the scorer and digest contract; the bench operator
connects it to the host job. This is separate from the public three-recording
`corpus.yml` workflow above.

Write `bench/nightly-sets.json` with `fixed` and `heldout` arrays of exactly
21 and 33 entries. Each entry has a unique `id`, UTC `capture_start`, positive
`duration_s` and `sample_rate_hz`, and `rbn_csv`. Relative paths resolve from
the manifest. Optional `peers` entries have `report`, UTC `capture_start` and
`sample_rate_hz`; optional `primary_receiver` excludes that spotter's RBN
uploads. The scorer uses a window from 15 minutes before each capture through
15 minutes after its end, strict 500 Hz/90 s matches, and independent peer
reports for false-spot exclusions. `prior_used_hours` is an array of UTC hour
starts known to have been used for development or grading. `inj_total` is the
audited positive size of the eligible set-s1 cohort. Freeze the manifest, RBN
references and injection cohort for a trend series. A change starts a new TSV
and a new two-build baseline.

Write a build packet for one identified binary:

```json
{"build_date":"2026-12-22","commit":"333333333333","reports":{"slice-id":"reports/slice-id.json"},"injected":{"spotted":13,"total":40}}
```

The report map must contain every frozen ID once. `spotted` counts unique
eligible injected stations seen at least once; `total` equals `inj_total`.
The commit is the verified 12-digit lowercase build ID from `manta --version`
or a retained build record. Use the record's UTC build date. The packet's
relative paths resolve from the packet. The manifest's peer paths resolve
from the manifest. Do not substitute a new recording when an old one fails.

```sh
python3 scripts/progress-trend.py nightly --gate-result passed \
  --sets bench/nightly-sets.json --run bench/run-333333333333.json
python3 scripts/progress-trend.py trend
```

Both commands accept `--trend PATH` (default `bench/trend.tsv`). A failed
gate calls `nightly --gate-result failed` and adds no row. A same-commit,
same-date retry prints `Already recorded` and leaves the TSV untouched.
The TSV is replaced atomically under a sibling lock, so the daily digest
can read it while a nightly job writes. Append `trend` stdout to the daily
digest even when its status is 2; log stderr and the nonzero status. Its
unavailable section points the reader to that log. A field node's run-health
section comes from `scripts/field-node.py digest` and is appended the same
way ([secondary-skimmer-field-node.md section 7](secondary-skimmer-field-node.md#daily-run-health-digest-man-692)). It displays 14 builds,
including matched change from the prior recorded build, post-exclusion false
spots, injection counts and recall, and held-out matched and advisory status.

Before enabling the check, audit every v2 capture hour against v1 and the
host's development, peer and PR-grading inventory, including MAN-684 and
MAN-712/MAN-717 replay hours. The script rejects overlap with the supplied
inventory. If the history cannot establish the seal, leave the host check
disabled and record the affected hours. Never silently omit v2 slices.
Resolve the actual December 16 reference and December 18 gated build from
retained bench records; do not infer their IDs from source dates. Pin their
decode profile and reference inputs, stage a fresh TSV away from production,
score those two builds in order, and repeat both to verify exactly two rows.
Then connect subsequent passed nightly builds and the digest. Check that one
real build adds one row, a retry adds none, and PR scoring uses v1 only. Keep
per-slice v2 reports private; publish aggregate results in the digest.

## Busy-band recall ladder (MAN-755)

Narrow a recall loss between builds on a few held-out slices before a full
`ab_gate.sh` run, which takes days. The verdict rule, its thresholds and the
follow-up for each outcome are in
[the MAN-755 record](../DECISIONS/2026-12-23-man755-busy-band-recall-ladder.md);
paste the results into its `Outstanding` section.

Stage 1 decodes the two busy 20 m slices with one main build in three arms:
`main`, `main-tr` (`--without turn-recheck`, MAN-612's speed re-estimate
after a pause off) and `main-sc` (`--without split-copies`, MAN-614's
disjoint spans for split pieces off). Use the real `v10dw.toml` and the
held-out v2 recordings of the two slices:

```sh
manta --version   # record the build ID in the MAN-755 record
for slice in h21_rp20m_d17 h23_rp20m_d20; do
  wav="corpus/v2/$slice.wav"   # that slice's held-out v2 recording
  for arm in main main-tr main-sc; do
    case "$arm" in
      main) without=() ;;
      main-tr) without=(--without turn-recheck) ;;
      main-sc) without=(--without split-copies) ;;
    esac
    mkdir -p "ladder/v10dw/$arm"
    manta decode "$wav" --config v10dw.toml --json "${without[@]}" \
      > "ladder/v10dw/$arm/$slice.json"
  done
done
python3 scripts/progress-trend.py compare --sets bench/nightly-sets.json \
  --slices h21_rp20m_d17,h23_rp20m_d20 \
  --arm main=ladder/v10dw/main --arm main-tr=ladder/v10dw/main-tr \
  --arm main-sc=ladder/v10dw/main-sc
```

`compare` scores each arm with the same per-slice rule as `nightly`. It
prints each arm's `without` values, matched, false and distinct matched
calls with the change against the first arm, then the counts per slice, and
then each call whose matched-spot count differs from the first arm's
(`N4RV 2 -> 1`). It reports and does not judge, and it exits 2 when an arm's
reports disagree on `without`. Later rungs (the `base` and `live` reports,
`--without turn-recheck,split-copies`, v11dw, the confirmation slice
`h22_rp20m_d19`) add `--arm NAME=DIR` pairs to the same call.

`ab_gate.sh` runs a binary, not a flag. To gate a `--without` candidate, point
it at a wrapper that appends the value to `decode` only:

```sh
#!/bin/sh
# manta-without-sc: manta with MAN-614's disjoint split spans off.
if [ "$1" = decode ]; then
  exec /opt/manta/bin/manta "$@" --without split-copies
fi
exec /opt/manta/bin/manta "$@"
```

Replace `/opt/manta/bin/manta` with the main build's path, and
`split-copies` with `turn-recheck` (or `turn-recheck,split-copies`) for the
other candidates. The reports then carry `without`, so a mixed ladder is
caught by `compare`.

## Night 40 m recall ladder (MAN-825)

Find which decoder change since the live build costs the night 40 m
matches, on one main build. The verdict rule, its thresholds and the
default change each outcome ships are in
[the MAN-825 record](../DECISIONS/2026-12-26-man825-night-40m-recall-ladder.md);
paste the results into its `Outstanding` section. Use the real
`v10dw.toml`, the frozen corpus and a `{"slices": [...]}` manifest for its
`c` slices in the entry format of `bench/nightly-sets.json` (written here
as `bench/frozen-sets.json`).

Step 1 reproduces the loss on c01 and c05 with the live build, the release
build and main; step 3 decodes the same two slices with main once per
`--without` value:

```sh
manta --version   # record each build ID in the MAN-825 record
for slice in c01_rp40m_n03 c05_rp40m_n07; do
  wav="corpus/frozen/$slice.wav"   # that slice's frozen-corpus recording
  for arm in main turn-recheck split-copies trailer-split prefix-gap \
      short-breaks exact-pairs contest-splits adjacent-cap turn-gap-check \
      final-element; do
    case "$arm" in
      main) without=() ;;
      *) without=(--without "$arm") ;;
    esac
    mkdir -p "ladder825/v10dw/$arm"
    manta decode "$wav" --config v10dw.toml --json "${without[@]}" \
      > "ladder825/v10dw/$arm/$slice.json"
  done
done
python3 scripts/progress-trend.py compare --sets bench/frozen-sets.json \
  --slices c01_rp40m_n03,c05_rp40m_n07 \
  --arm main=ladder825/v10dw/main \
  --arm trailer-split=ladder825/v10dw/trailer-split \
  --arm turn-gap-check=ladder825/v10dw/turn-gap-check
```

Add one `--arm NAME=DIR` pair per value (all ten), and `live` and `rel`
arms decoded the same way with the `cd0e8c27` and `beae970e` binaries for
step 1. When several values recover, decode the combination with one comma
list (`--without trailer-split,turn-gap-check`) into its own arm.

Step 4 confirms a candidate on the other three night slices: decode
`c02_rp40m_n04`, `c16_rsp40m_n0332` and `c17_rsp40m_n0700` with `main` and
with the candidate's `--without` value, then run `compare` with
`--slices c02_rp40m_n04,c16_rsp40m_n0332,c17_rsp40m_n0700` and the two arms.

Step 5 gates the candidate on the full frozen corpus with the ticket's A/B
tool against `cd0e8c27`. That tool runs a binary, so use a wrapper that
appends the value to `decode` only, as in the MAN-755 section:

```sh
#!/bin/sh
# manta-without-ts: manta with MAN-638's trailer split off.
if [ "$1" = decode ]; then
  exec /opt/manta/bin/manta "$@" --without trailer-split
fi
exec /opt/manta/bin/manta "$@"
```

Step 6, the history ladder, runs only when no switch recovers. Build each
rung, decode c01 and c05 with it, and `compare` each rung with the one
before:

```sh
for rung in cd0e8c27 0ca17f4 197fded 2556eeb 6aeed9d 727f754 5370585 \
    fdde908 beae970e; do
  git worktree add "../manta-$rung" "$rung"
  cargo build --release --locked --manifest-path "../manta-$rung/Cargo.toml" -p manta-cli
  for slice in c01_rp40m_n03 c05_rp40m_n07; do
    mkdir -p "ladder825/v10dw/rung-$rung"
    "../manta-$rung/target/release/manta" decode "corpus/frozen/$slice.wav" \
      --config v10dw.toml --json > "ladder825/v10dw/rung-$rung/$slice.json"
  done
done
```

If a worktree fails with "unable to read sha1 file", the clone lacks old
blobs: run `git fetch --refetch origin main` first.

## Distinct-track verdict (MAN-765)

Decide, on one main build, whether MAN-621's distinct-track rule for
unlisted station-memory confirmations stays or the pre-MAN-621 count
becomes the default again. The verdict rule, its R and G notation and the
default change each outcome ships are in
[the MAN-765 record](../DECISIONS/2026-12-27-man765-distinct-track-verdict.md);
paste the results into its `Outstanding` section.

Step 0, the profile check: the rule can only change a spot under a
profile that sets `station_memory_s > 0` and
`station_memory_unlisted_copies >= 3`. Paste the keys into the record; if
neither real profile is affected, record that and stop:

```sh
grep -E '^(station_memory_s|station_memory_unlisted_copies)' v10dw.toml v11dw.toml
```

Step 1, the ticket's slices, arms `main` (the first main build that
carries the switch) and `main-dt` (the same binary with
`--without distinct-tracks`), v10dw (use v11dw if v10dw is not affected):

```sh
manta --version   # record the build ID in the MAN-765 record
for slice in h21_rp20m_d17 h23_rp20m_d20; do
  wav="corpus/v2/$slice.wav"   # that slice's held-out v2 recording
  for arm in main main-dt; do
    case "$arm" in
      main) without=() ;;
      main-dt) without=(--without distinct-tracks) ;;
    esac
    mkdir -p "ladder765/v10dw/$arm"
    manta decode "$wav" --config v10dw.toml --json "${without[@]}" \
      > "ladder765/v10dw/$arm/$slice.json"
  done
done
python3 scripts/progress-trend.py compare --sets bench/nightly-sets.json \
  --slices h21_rp20m_d17,h23_rp20m_d20 \
  --arm main=ladder765/v10dw/main --arm main-dt=ladder765/v10dw/main-dt
```

If R ≤ 0 and G ≥ 0 there, the ticket's scenario holds on main: paste
`compare`'s output, including the per-call list, into the record and stop.
Otherwise step 2, the full held-out v2 corpus, once per affected profile:

```sh
python3 -c 'import json; s = json.load(open("bench/nightly-sets.json")); \
json.dump({"slices": s["heldout"]}, open("bench/heldout-v2-sets.json", "w"), indent=1)'
for profile in v10dw v11dw; do
  for id in $(python3 -c 'import json; \
print(" ".join(e["id"] for e in json.load(open("bench/heldout-v2-sets.json"))["slices"]))'); do
    wav="corpus/v2/$id.wav"
    for arm in main main-dt; do
      case "$arm" in
        main) without=() ;;
        main-dt) without=(--without distinct-tracks) ;;
      esac
      mkdir -p "ladder765/$profile/$arm"
      manta decode "$wav" --config "$profile.toml" --json "${without[@]}" \
        > "ladder765/$profile/$arm/$id.json"
    done
  done
  python3 scripts/progress-trend.py compare --sets bench/heldout-v2-sets.json \
    --arm main="ladder765/$profile/main" --arm main-dt="ladder765/$profile/main-dt"
done
```

Skip a profile that step 0 found unaffected. Reuse `main` reports of the
same build if the bench kept them; a report is reusable only when its
build ID matches.

A bench tool that takes a binary, not a flag, gets the `main-dt` arm
through a wrapper that appends the value to `decode` only, as in the
MAN-755 section:

```sh
#!/bin/sh
# manta-without-dt: manta with MAN-621's distinct-track count off.
if [ "$1" = decode ]; then
  exec /opt/manta/bin/manta "$@" --without distinct-tracks
fi
exec /opt/manta/bin/manta "$@"
```

Replace `/opt/manta/bin/manta` with the main build's path. The reports
then carry `without`, so a mixed ladder is caught by `compare`.

## Where each injected station is lost (MAN-742)

`manta decode FILE --weak-report KEY.jsonl` prints, after the normal decode,
one row per injected station saying whether a track started within 50 Hz in
the station's window, whether a decoder ran on it, and how many characters
of the call it copied, then totals each step per 3 dB SNR band. It is a
diagnostic, not a score: nothing gates on it. The step rules are defined in
[the decision record](../DECISIONS/2026-12-23-man742-weak-signal-report.md).

The key is JSON Lines, one injected station per line. Blank lines and
unknown fields are ignored:

| Field | Required | Meaning |
|---|---|---|
| `call` | yes | the injected call (`A-Z`, `0-9`, `/`; 1 to 12 characters) |
| `freq_hz` | yes | absolute RF frequency of the carrier, Hz (not kHz) |
| `start_s` | yes | key-down, seconds from the first sample of the file |
| `wpm` | yes | sending speed |
| `snr_db` | yes | the injector's SNR (500 Hz on the bench); used only for the bands |
| `end_s` | no | end of the transmission, seconds from the start of the file |
| `duration_s` | no | length of the transmission; give `end_s` or `duration_s`, not both |

Without an end, the report estimates it from `CQ CQ DE <call> <call> K` at
`wpm` and notes `end estimated`. A key whose field names differ must be
renamed first, for example:

```sh
jq -c '{call: .callsign, freq_hz: .freq, start_s: .t0, wpm: .wpm, snr_db: .snr}' \
  inject/set-s1/40m.key.raw.jsonl > inject/set-s1/40m.key.jsonl
```

A bad key fails before any decoding with `<path>:<line>: <problem>`.

On the analysis host, with the bench's own config:

```sh
manta decode inject/set-s1/40m.wav --config <bench config> \
  --weak-report inject/set-s1/40m.key.jsonl 2> 40m.weak-report.txt
```

The report decodes the file twice: once as `manta decode` always does, and
once more with the write-only track trace attached. Stdout and the spots are
unchanged, and the report's third line says whether its pass emitted the
same spots as the decode. Expect about twice the plain decode's run time.

Reading the band table: each row is a 3 dB band of the key's `snr_db`
(`[-3,0)` holds -0.1 dB, `[0,3)` holds 0 dB), then `all`. `lost_track_start`
counts stations with no track within 50 Hz in their window, `lost_decoder`
stations whose track never got a decoder, and `lost_copy` stations whose
decoder copied less than the full call; each station is counted under
exactly one of them, or under `copied`. The band where `lost_track_start`
takes over from `lost_decoder` or `lost_copy` is where detection, not the
decode chain, starts to limit copy. `pre_existing` counts stations credited
through a track that was already alive when the window opened.

The report measures call text per step, not the spotted-station recall that
`scripts/progress-trend.py` counts: a fully copied call may still not be
spotted. Attach the band table to the next weak-signal ticket; do not commit
bench outputs.
