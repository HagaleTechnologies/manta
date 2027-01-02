# Recording IQ and replaying it

`manta run --record-iq PATH` writes the IQ it decodes to a file while it
decodes. `manta decode` and `manta run --source PATH --source-iq` replay
that recording later, producing the same output on every run. The same
commands also read headerless complex-float32 (`cf32`) and complex-int16
(`ci16`) files from other software, given their sample rate and centre
frequency on the command line (MAN-309).

## Record a session

```sh
manta run --dial-freq-hz 14000000 \
  --record-iq session.cf32 --json >spots.jsonl 2>session.log
```

Recording is off by default and is chosen when `run` starts; there is no
command to start or stop it mid-session. It works with every input:
rig audio, KiwiSDR, SoapySDR, HPSDR, ka9q-radio and file replay. The
recorder sits where samples enter the decoder, after Hilbert conversion,
resampling, `--capture-rate-hz` decimation, the dial override and
reconnect handling, so the recording holds exactly what was decoded.

`session.log` gains two lines; the spot output is unchanged:

```text
recording IQ to session.cf32; metadata: session.cf32.meta.jsonl
recording finished: session.cf32, 5760000 samples
```

The finished line appears only once the metadata is complete. 5 760 000
samples is 120 s at 48 kS/s.

### Where it writes

- The samples go to `PATH` exactly as given (`--record-iq` or `record_iq`).
- The metadata goes to `PATH.meta.jsonl`: the suffix is appended to the
  whole path, so `session.cf32` gets `session.cf32.meta.jsonl`. While the
  session runs it is `PATH.meta.jsonl.partial`, renamed only after the
  last record is flushed. Since MAN-625 the header line is flushed to the
  partial file before the first sample is written, and each gap before the
  samples after it, so a crash leaves metadata that replay can read (see
  [Replaying an interrupted recording](#replaying-an-interrupted-recording)).
- Neither file is ever overwritten. If `PATH`, its metadata or the partial
  marker exists, `run` exits 1 before it opens the input:

  ```text
  error: IQ recording destination already exists: session.cf32
  ```

  A restarted service therefore needs a new filename, or the old pair moved
  away first.
- If the recording cannot start after the input opens (the directory
  refuses the file, or the system has no thread left for the writer),
  `run` exits 1 and removes what it created, so the same destination
  works on the next start.
- The directory must already exist and be writable by the service; manta
  creates no directories and does not rotate files. Under systemd, add the
  capture directory to the unit's writable paths, for example
  `ReadWritePaths=/var/lib/manta/captures`, and record to
  `/var/lib/manta/captures/session.cf32`.
- Copy or move the two files together:

  ```sh
  cp /var/lib/manta/captures/session.cf32 \
     /var/lib/manta/captures/session.cf32.meta.jsonl /srv/archive/
  ```

A service sets it in its config instead; changing it needs a restart:

```toml
[input]
type = "audio"
center_freq_hz = 14000000
record_iq = "captures/session.cf32"
```

A relative `record_iq` in a config file is relative to that file's
directory; from `--record-iq` or `MANTA_INPUT_RECORD_IQ` it is relative to
the working directory. The precedence is the usual command line >
environment > file. A source flag (`--source`, `--kiwi-host`, ...) that
replaces the configured input also drops its `record_iq`, file or
environment; give `--record-iq` to record the new source. `manta config
check` shows the resolved path and creates nothing. Only `run` records: `check`, `calibrate`, `soak` and
`doctor` print a note that they ignore `record_iq`.

With several receivers, put `record_iq` in each `[[input]]` entry that
should be recorded, each with its own file; two entries cannot share one
(however the path is spelled), and `--record-iq` (one file) is refused.
If startup fails after the inputs opened (a busy port, say), `run`
removes the recordings it created that finished with no samples, so the
restart can use the same names; one whose write failed is left, as at
shutdown. Each recording replays on its own
at its own start time; replaying several together uses the first input's
start time, as any multi-file replay does (MAN-13), not the original
staggered start of each receiver.

### Stopping the run when the recording fails (MAN-617)

By default a recording that cannot be written (or whose writer falls
behind) warns once, decoding continues, and `run` exits 1 at the end. A
capture that matters more than the live spots can ask the run to stop
instead, with `--record-required` or `record_required = true` next to
`record_iq`:

```console
$ manta listen --source v1.wav --source-iq --json --realtime --loop \
    --record-iq ./session.cf32 --record-required >/dev/null
manta: listening; send SIGINT or SIGTERM to stop
recording IQ to ./session.cf32; metadata: ./session.cf32.meta.jsonl
error: required IQ recording ./session.cf32 stopped: write failed: File too large (os error 27). Saved 262144 samples.
$ echo $?
1
```

- After a write failure the run shuts down as on a stop signal. The writer
  drops what it had buffered, cuts the payload at its last complete
  sample, keeps the gaps up to there and closes the metadata with
  `"reason":"stopped"`, so the saved prefix replays like any recording.
- If the pair cannot be closed (the metadata cannot be written or
  renamed), the error says `Could not close recording: ...` and the
  metadata keeps its `.partial` name; nothing claims the prefix was saved.
- A full writer queue warns `writer queue full for PATH. Stopping the run.`
  and ends as `backpressure`, as without the option.
- It needs a destination: `--record-required` without `--record-iq` or
  `record_iq`, or `record_required = true` without `record_iq`, fails
  before any input opens, and `manta config check` reports the same error.
  `MANTA_INPUT_RECORD_REQUIRED` overrides the file for a single input; a
  source flag that replaces the configured input drops both keys. With
  several receivers set `record_required` per `[[input]]`; one required
  input's failure stops the whole run, and the other recordings close as
  `stopped`.

### Disk use

The payload is 8 bytes per complex sample: 1.38 GB per hour at 48 kS/s,
2.76 GB at 96 kS/s and 5.53 GB at 192 kS/s. The metadata is a few hundred
bytes plus one short line per input gap. `record_iq` has no length cap; the
free disk space is its limit. Scheduled `[recording]` stops earlier at its
`min_free_gb` floor.

### If storage cannot keep up

The decoder never waits for the disk. Each recorded input queues at most
16 MiB of samples for its writer thread. When that queue is full, the
recording stops, keeping everything written so far, and decoding carries
on:

```text
warning: IQ recording stopped: writer queue full; decoding continues
```

A write error stops the recording the same way:

```text
warning: IQ recording stopped: write failed for session.cf32: <cause>; decoding continues
```

Either way `run` exits 1 at the end, after a final
`error: IQ recording session.cf32 is incomplete: it stopped early (see the warning above)`
for a failed write, so a script recording a finite
session does not mistake it for a complete capture. A stopped-on-backlog
recording is finalized with `"reason":"backpressure"` and replays as the
contiguous part it holds. A failed write leaves the `.partial` metadata,
which replays as an unfinished recording: the complete samples on disk.

One SIGINT or SIGTERM finalizes a live recording, including when sent by
GNU `timeout -s INT` or `timeout -s TERM`. A second stop signal 500 ms or
more after the first, or a SIGKILL, ends the process at once without
waiting for finalization. What is left depends on how far finalization
got: the writer can publish the sidecar before the process exits — it
finishes while the run drains, as the shutdown notes below describe — and
a forced exit after publication leaves a complete, replayable recording
with no `.partial`, while one before it leaves the payload with a
`.meta.jsonl.partial` sidecar that has a header and no end record. Replay
reads such a recording in place, as described in
[Replaying an interrupted recording](#replaying-an-interrupted-recording).
The samples still in the writer's queue or its 1 MiB buffer when the
process died are lost, as is anything after the last complete frame.

A recording made before MAN-625 whose sidecar was never published has an
empty `.partial`, and replay refuses it:

```text
error: capture.cf32.meta.jsonl.partial has no complete header record. See docs/GUIDES/iq-recording.md for headerless IQ recovery.
```

To recover it, copy the payload by itself (trimmed to whole 8-byte frames
if needed) and specify its original format, sample rate and centre, for
example:

```sh
cp capture.cf32 detached.cf32
manta decode detached.cf32 --iq-format cf32 --sample-rate-hz 96000 --center-freq-hz 14000000
```

At shutdown, `run` closes its recordings when decoding ends and gives
them 5 s in total to finish, however many inputs record. They finish
while the clients drain, so only what the drain leaves of those 5 s is
waited out after it, and the systemd unit's `TimeoutStopSec=60` still
covers the 50 s client drain and the runtime shutdown. If a recording
does not finish in time:

```text
warning: IQ recording finalization timed out: session.cf32; completion is unconfirmed
```

A recording reported this way was not published and will not be: its
metadata stays `.partial`, which replays as an unfinished recording. A writer that had already
begun publishing when the 5 s ran out gets up to 2 s more and is reported
as it ended. Only on a filesystem where publishing blocks longer than
that (a hung disk, which every recording of the run shares) can a
recording still appear after the warning.

## Scheduled recording with `[recording]`

For one receiver, create the capture directory and use a scheduled recording:

```sh
mkdir -p captures
```

```toml
[input]
name = "rx1"
type = "hpsdr"
host = "192.168.1.40"
protocol = "1"
freq_hz = 14050000.0
rate_hz = 48000.0

[recording]
dir = "captures"
max_bands = 1
chunk_minutes = 60
```

The relative directory is beside the config. The first chunk starts at the
startup minute; later chunks start on UTC boundaries, including date rollover.
The sole receiver has selection reason `all`. A collision gets a numeric
suffix without overwriting the prior pair. Recordings remain until removed.

For any live-input daemon, `[recording]` selects up to `max_bands` live inputs
at each UTC chunk boundary. `contest_bands` rank first, followed by spots
heard during the previous chunk, least recorded time over `history_days`, and
config order. Contest bands count against the cap. `chunk_minutes` defaults
to 60 and must divide an hour. `[recording]` cannot be combined with an
input's `record_iq` or `record_required`.

```toml
[recording]
dir = "/data/manta-rec"
max_bands = 4
contest_bands = ["40m"]
chunk_minutes = 60
history_days = 7
min_free_gb = 20
```

`min_free_gb` defaults to `25` whole decimal GB. Free space is checked at each
chunk boundary and every 30 s while recording. Below the floor, no new chunk
starts, open chunks close with replayable metadata, and one warning names the
directory, free space and floor. Each skipped `selection_HHMM.json` gains a
`paused` field. Recording resumes at the first chunk boundary with enough
space, with one `recording resumed` line. Decoding and spots continue.

Size the floor for `max_bands` times GB per hour per input times
`chunk_minutes / 60`, plus room for other writers. The 25 GB default covers
one hour of four inputs at 192 kS/s or eight at 96 kS/s. The 30 s check
interval permits about 0.37 GB of additional data for 16 inputs at 96 kS/s,
plus about 17 MiB per input of queued data at close. Set `min_free_gb = 0`
to disable the check. If the free-space read fails, recording keeps its
current state and logs one warning until the next successful read.

The directory must already exist. manta creates a `YYYYMMDD` folder and
writes `<input>_<HHMM>.cf32` with its `.meta.jsonl` sidecar. A name that
exists gets a `-2` suffix, then `-3`, without overwriting. Each planned
chunk also writes `selection_HHMM.json` atomically. That file lists every
candidate, chosen or not, with activity, recorded time, rank and the reason
for the choice. Chunk headers add `input`, `band` and `chunk` fields to the
existing metadata. A retuned input rolls to a new file at the first read
from the new centre; its new header says `started_by = "retune"` and keeps
the current selection. A write failure ends that chunk with a warning while
decoding continues; the next chunk may record again. manta does not delete
old recordings or enforce retention.

The statements above that `record_iq` has no command to start or stop it
mid-session and does not rotate files still apply to `record_iq`.

## Replay a recording

```sh
manta decode session.cf32 --json >first.json
manta decode session.cf32 --json >second.json
cmp first.json second.json

manta run --source session.cf32 --source-iq --json >events.jsonl 2>replay.log
```

The metadata is found next to the file, whatever its extension, and
supplies the sample rate, centre frequency, start time, the input's
passband and its spawn guards (an audio-derived recording keeps the
600 Hz DC/Nyquist guard of MAN-273). `--center-freq-hz` (`decode`) or
`--dial-freq-hz` (`run`) moves only the RF origin.

Each command gives the same bytes on every run of the same binary with
the same configuration and reference lists. `decode` and `run` batch
differently, so their outputs are not compared with each other.

Under `run --config` with a `[server]` table, spot timestamps start at
the recorded start time, not the file's modification time, so a copied
pair keeps its timestamps. With no explicit replay epoch, `manta run`
refuses a recording whose whole Unix seconds exceed the cutoff at
2100-01-01T00:00:00Z, even without a `[server]` table. When the recording
supplies a replay epoch, its start must also be at or after
1970-01-01T00:00:00Z. The error names the declared start time. Use
`--replay-epoch` to override the date range for a recording whose metadata
is otherwise valid.

```text
error: far.cf32 records a start time of 9999-12-31T23:59:59Z (Unix 253402300799), outside 1970-01-01T00:00:00Z through 2100-01-01T00:00:00Z, which can't be used as a replay epoch -- pass --replay-epoch explicitly instead
```

The spot ids' session nonce covers the samples and the metadata's header, gaps
and sample count, not the file's name, how the capture ended (`reason`)
or how the metadata lines are formatted.

A recording whose metadata is missing or malformed is refused. A
malformed complete line is named by file and line number.

### Replaying an interrupted recording

A recording whose process died before it finished (a crash or SIGKILL;
power loss is not covered, since nothing is synced to disk) has only
`PATH.meta.jsonl.partial`, with a header and no end record (MAN-625).
`decode`, `run --source PATH --source-iq`, `beacons`, `dataset export` and
`oracle` read it in place and print one warning:

```text
warning: IQ recording crash.cf32 has no end record. Reading 1048576 complete samples. The recorder may still be running.
```

The replay reads the whole 8-byte frames the payload held when it was
opened and the gaps inside them; a torn last metadata line and a partial
last frame are ignored. A recording still being written reads the same
way, as a snapshot: bytes appended after the open are not read, and each
command that reopens the file may see a longer snapshot, so use a stopped
or copied pair for repeatable multi-pass processing. Keep the payload and
its `.partial` together. When both sidecar names exist, the final
`PATH.meta.jsonl` wins, and a `.partial` with an end record is checked as
strictly as a finished recording. The spot ids' nonce and the recording
epoch are those of a finalized copy of the same prefix. The dataset
manifest's `recordingMetaSha256` and the loss funnel's `sidecarSha256`
digest the sidecar that was read, `.partial` included.

Programs using `manta_input::read_recording_summary` see
`reason: None` for an unfinished recording and `Some(reason)` otherwise.

A payload copied without its metadata is just headerless cf32: import it
with `--iq-format cf32`, below. Its timing, gaps and guards are lost.

### Input gaps

When a live input drops out and reconnects, the engine closes the tracks
it had and starts again with its sample clock moved on by the outage
(MAN-73). The recording keeps a `gap` record at that point, and
`run --source` replays it the same way: the outage is not spliced out and
not filled with zeros. A loss the input reports without a sample count
(for example a SoapySDR overflow, `take_unknown_gap`, MAN-202) reaches the
live engine, which drops the character the loss cut instead of decoding
through it, but not the recording: a replay runs the samples on either
side of it together.

A loss the input splices over and counts instead (MAN-305: HPSDR
protocol 2's lost datagrams; MAN-529: KiwiSDR's lost SND frames and
ka9q-radio's lost RTP packets; MAN-634: HPSDR protocol 1's lost Metis
packets; `take_missing_samples`) moves the live engine's clock on without
closing tracks, and since MAN-634 the recording carries it too, as a
`gap` record with `spliced: true` at the hole's position: a replay
advances its sample clock by `missing_samples` without closing tracks,
so timestamps after the loss are wall-clock-true. Before MAN-634 such a
loss left no record, and a replay ran the spliced samples together, so
its timestamps after the loss were early by the lost duration. A loss of
0.5 s or more on these inputs is reported as a discontinuity instead, and
the recording writes it as a plain `gap` record. A splice and a break at
one position are one record: the break subsumes the splice, with the
counts summed. A stream
that stops long enough for the engine to close its tracks and then resumes
with no reconnect (ka9q after 5 s, MAN-201) leaves a zero-length `gap` record,
so a replay closes its tracks there too; its timestamps after the pause are
early by the pause.

A loss at the very tail of a stream counts -- in
`manta_input_lost_samples_total`, the status line's `input_lost_samples=`
field and the `recording finished:` line's lost clause -- but leaves no gap
record: a report describes samples lost before the samples a `read()`
returns, and after the last sample no such read exists. A loss reported on
the source's last read is the exception: it lands as a terminal gap record
at `sample_count`.

`manta decode` handles them the same way: it closes its tracks at each
gap, as a discontinuity rather than an end of signal, and starts a fresh
segment whose timestamps continue after the missing samples and whose
track ids follow on. The spot validator spans every segment, so a call
repeated across a short outage is still a duplicate. A recording without
gaps decodes exactly as before.

Two limits apply to recordings with gaps, spliced ones included -- a
recording with any gap record still refuses decimation and `oracle`:

- They replay only at their recorded rate, because the decimator does not
  carry gaps:

  ```text
  error: cannot decimate an IQ recording with gaps; replay at its recorded sample rate
  ```

- `manta oracle` reads one continuous capture and refuses them.

`--realtime` waits out each gap once, as the outage took that long live.
A stop signal ends that wait within about 0.1 s, so a long recorded
outage does not hold up shutdown.
`--loop` keeps a gap at the end of the recording and reports it at the
start of the next pass.

### Finding out why a station was not spotted

Replay the recording with `--observations` to write why each callsign
candidate was or was not spotted (MAN-207,
[OBSERVATIONS.md](../OBSERVATIONS.md)):

```sh
manta decode session.cf32 --observations session.jsonl
jq -c 'select(.call=="K5ARH")' session.jsonl
jq -c 'select(.trackId==12)' session.jsonl
```

Each line names the candidate, its `decision` and `reason` (for example
`withheld` for `repetition`: only one copy was heard), and the earlier
copies the repetition gate counted. A call heard only as the station being
called is a `notCandidate` line with its `role` (`addressee`). Add
`--observation-text` for the decoded characters.

## Check the NCDXF beacons in a recording

The 18 NCDXF/IARU beacons share 14.100, 18.110, 21.150, 24.930 and
28.200 MHz on a fixed 3-minute schedule. Each sends its call at 100 W and
then four one-second dashes at 100, 10, 1 and 0.1 W
([schedule](https://www.ncdxf.org/beacon/beaconschedule.html)). A
recording that holds a beacon frequency is a free check of the receiver
and the antenna against known power levels:

```sh
manta beacons session.cf32
manta beacons session.cf32 --json >beacons.json
```

The command reads the recording's start time and centre frequency from
`session.cf32.meta.jsonl`, places each beacon's 10-second slot on the
recording's clock, and prints one row per beacon and one column per band.
A cell reads, for example, `heard (call), 8 dB, 1 W`: the beacon was heard,
its 100 W dash was 8 dB over the noise in 2500 Hz, and the 1 W dash was the
lowest heard with every higher dash heard. `call` means the beacon's call
was decoded in its slot; `schedule` means its call and dashes were measured
in its slot but the call was not decoded. `power unclear` means a higher
dash was missed while a lower one was heard, so no step is claimed.

One band per recording is the usual case: a receiver centred near 14.1 MHz
covers the 20 m beacon and nothing else, so the other four columns read
`not covered`. `not covered` is never `not heard`: the recording did not
hold that frequency, or held no whole, gap-free slot of that beacon on it.
`not heard` means a covered slot held nothing; a beacon can be off the
air, so it does not prove the band was closed.

The beacon calls the decoder reads check the recording's clock. When they
fall within 2 s of their slots, the clock line reads `matches` and the
slots are placed by the measured offset. When they are further off, the
command warns that the clock does not match the schedule and reports no
power steps; check the clock of the host that made the recording. With no
beacon call decoded at all, the clock is `not verified`, and slots are
placed by the recording's start time.

`--search-ppm` (default 50) sets how far from each beacon frequency the
measurement looks; widen it for a receiver without a
temperature-compensated oscillator. `--json` prints one object, described
in [CLI-JSON.md](../CLI-JSON.md). The command needs a recording made with
`manta run --record-iq`: a WAV or headerless file has no start time, and is
refused.

## Export labelled clips for a learned reader

A learned decoder needs labelled examples, and a station that records its
passband and is graded against RBN already has them: every call RBN
spotted, at a known time and frequency. `manta dataset export` turns one
recording and the RBN reports for its time into labelled clips:

```sh
manta dataset export 20261217/rx1_1300.cf32 --rbn rbn-20261217.csv \
    --out /srv/station/dataset --exclude-spotter N0DE
```

`--rbn` takes RBN's daily CSV, or any CSV with its columns (`callsign`,
`freq`, `dx`, `date`, `mode`, `tx_mode`, and optionally `db` and `speed`).
Only CW `CQ` and `DX` rows become clips; beacon and other rows still keep
negative clips away from their frequency. `--exclude-spotter` drops a
spotter's reports, such as the station's own node.

For each call, the reports that agree within 50 Hz make one transmission.
Its clip runs from 20 s before the first report to 20 s after the last, at
most 60 s, centred on the reports' median frequency. The export writes,
under the output folder:

- `clips/<day>/<id>.cf32` with its `.meta.jsonl`: the clip as a 1500 Hz
  manta IQ recording, so `manta decode` reads it;
- `clips/<day>/<id>.wav`: the same clip as 3000 Hz mono audio, the clip
  frequency at 750 Hz;
- `manifest/<recording id>.jsonl`: one line per clip with its call, RBN's
  median speed and SNR (500 Hz), frequency, times and label, between a
  header line and a summary line ([CLI-JSON.md](../CLI-JSON.md));
- `split.json`: the train/test side of every UTC day.

Each spotted clip's label comes from one decode of the whole recording
with the weak-signal report's matching (a track within 50 Hz):
`decoded` when a track read the call as a whole word, `misread` when a
decoder read it within two edits, and `missed` otherwise. Each spotted
clip also brings one 30 s `quiet` clip from passband where manta saw no
track or rise within 600 Hz and RBN reported nothing within 1 kHz and
5 minutes. Quiet IQ clips retain a ±400 Hz passband and attenuate offsets
beyond the 600 Hz guard before conversion to audio.

The split is by UTC day, so one transmission never lands on both sides.
Until the dataset holds three days, no day has a side. Then each day goes
to test when a fixed hash of its date says so (about one day in five), at
least one day is forced to each side, and an assigned day never moves.
`--test-day 2026-12-19` pins a day to test, now or when its first
recording arrives; a day already on the train side cannot move to test.

Run the export on a host that mounts the recordings, not on the recorder,
one recording at a time; a recording already in the dataset is refused.
The output is derived from station recordings: keep it on station storage.
It is not published, and the export refuses an output folder inside a git
work tree.

## Headerless cf32 and ci16

```sh
manta decode external.cf32 --iq-format cf32 --sample-rate-hz 96000 \
  --center-freq-hz 14000000 --json >decoded.json
manta decode external.ci16 --iq-format ci16 --sample-rate-hz 96000 \
  --center-freq-hz 14000000 --json >decoded-int16.json
manta run --source external.cf32 --source-iq --iq-format cf32 \
  --sample-rate-hz 96000 --dial-freq-hz 14000000 --json >events.jsonl 2>replay.log
```

Both formats are little-endian, I then Q. `cf32` is two IEEE float32
values per sample; `ci16` is two signed 16-bit integers, each divided by
32768. The file extension does not matter and manta never guesses the
byte order. `--sample-rate-hz` is the stored rate (above 0, at most
10 MS/s); `--capture-rate-hz` still decimates after it. A file that ends
inside a sample is refused when it is opened. Without the rate or the
centre:

```text
error: headerless IQ requires --sample-rate-hz and --center-freq-hz
error: headerless IQ requires --sample-rate-hz and --dial-freq-hz
```

(the first from `decode`, the second from `run`).

A service describes a headerless file with config keys instead; the
centre is `center_freq_hz`:

```toml
[input]
type = "file"
path = "external.cf32"
iq = true
iq_format = "cf32"
sample_rate_hz = 96000
center_freq_hz = 14000000
```

`iq_format` and `sample_rate_hz` go together and need `iq = true`; the
command-line flags override them. `manta config check` shows
`iq_format=cf32 sample_rate_hz=96000` for such an input.

## The metadata format

`PATH.meta.jsonl` is UTF-8 JSON Lines: one header, any number of gaps,
one end record. A 96 kS/s recording with one two-second outage before
stored sample 192 000:

```jsonl
{"type":"header","schema":"manta-iq.v1","sample_format":"cf32_le","sample_rate_hz":96000.0,"center_freq_hz":14000000.0,"start_unix_seconds":1792407600,"start_nanoseconds":0,"rf_passband_hz":[-48000.0,48000.0],"trusted_band_hz":null,"analytic_guard_hz":0.0}
{"type":"gap","before_sample":192000,"missing_samples":192000}
{"type":"end","sample_count":11520000,"reason":"stopped"}
```

| Field | Meaning |
|---|---|
| `schema` | `manta-iq.v1`; any other value is refused. |
| `sample_format` | `cf32_le`: the payload's layout. |
| `sample_rate_hz` | Complex samples per second of the payload. |
| `center_freq_hz` | RF frequency at 0 Hz offset, Hz; `0.0` when unknown. |
| `start_unix_seconds`, `start_nanoseconds` | Wall-clock time of stored sample 0: integer seconds since 1970-01-01 UTC, then nanoseconds in [0, 10⁹). For a live input this is when the session started; for a file replay it is the replay's epoch. |
| `rf_passband_hz` | `[lo, hi]` Hz around the centre that the input really carried (one-sided for rig audio). |
| `trusted_band_hz` | `[lo, hi]` Hz the decimator kept flat, or `null`. |
| `analytic_guard_hz` | Spawn guard near DC and Nyquist, Hz; `600.0` for rig audio at 48 kHz, else `0.0`. |
| `before_sample` | Stored samples before the gap (missing ones not counted). A gap at `sample_count` is an outage at the end. |
| `missing_samples` | Samples lost, at `sample_rate_hz`. `0` is still a discontinuity. |
| `spliced` | `true` when the input spliced over the loss (a short loss, MAN-305); a replay advances its sample clock by `missing_samples` without closing tracks. Absent or `false`: a break; the replay closes its tracks there, as before. Written only when true, so a break record's line is unchanged and an older manta still parses a new file (unknown fields are ignored). |
| `sample_count` | Stored samples; the payload is exactly 8 × this many bytes. |
| `reason` | `eof` (the input ended), `stopped` (the session stopped) or `backpressure` (the writer fell behind; a prefix). |

Gap positions strictly increase. A reader refuses lines over 64 KiB,
missing or repeated header or end records, records after the end, unknown
record types, gaps out of order or past the end, a recording spanning more
than 2^53 samples (stored plus missing), and a payload whose length
disagrees with `sample_count`. It ignores unknown fields, so later
versions can add some. The metadata is read in a streaming pass, so a
recording with many gaps needs no more memory than one with none.

See [docs/DECISIONS/2026-10-19-man309-iq-recording-and-replay.md](../DECISIONS/2026-10-19-man309-iq-recording-and-replay.md)
for the design choices.
