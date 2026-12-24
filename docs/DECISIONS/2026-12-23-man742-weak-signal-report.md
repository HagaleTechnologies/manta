# MAN-742: a per-station weak-signal report on manta decode

Date: 2026-12-23. Ticket [MAN-742](https://linear.app/hagale/issue/MAN-742).
manta copies almost nothing below 0 dB SNR in 500 Hz on real station noise,
and nobody could say which step loses the call. MAN-683 tried a fix without
that answer (PR #747) and failed its bench replay. This record defines a
report that names, for each injected station, the step that lost it, so the
next weak-signal fix targets the right step. Every number below is a
synthetic measurement on generated IQ in this repository; the real-noise
injected set (`set-s1`) is only on the bench host.

## What was built

`manta decode FILE --weak-report KEY.jsonl` decodes exactly as before, then
decodes the file a second time with the existing write-only track trace
(MAN-198's `FunnelTrace`) attached. It prints to stderr:

1. A header: the key's file name and SHA-256 (never an absolute path or a
   clock time), the tolerances in force, and whether the report's own pass
   emitted the same spots as the decode.
2. One row per key station, in `(start_s, freq_hz, call)` order:
   `call freq_khz start_s end_s wpm snr_db births track confirmed decoder
   copied lost_at note`.
3. One band table: totals per step for each 3 dB SNR band, then `all`.

Stdout and the spots do not change, and no detection, admission or decoding
code changed. The engine side is `manta_engine::funnel::weak` (plain rows and
pure functions plus `run_weak_report`); the CLI side parses the key and
renders the text.

## The key file

One JSON object per line. Blank lines are skipped and unknown fields are
ignored.

| Field | Required | Meaning |
|---|---|---|
| `call` | yes | the injected call: 1 to 12 characters from `A-Z`, `a-z`, `0-9`, `/`, stored upper-case |
| `freq_hz` | yes | absolute RF frequency of the carrier, Hz, above 0 |
| `start_s` | yes | key-down, seconds from the first sample of the file, at or above 0 |
| `wpm` | yes | sending speed, above 0 |
| `snr_db` | yes | the station's SNR as the injector quotes it (the bench uses 500 Hz); only used for banding |
| `end_s` | no | end of the transmission, above `start_s`; not with `duration_s` |
| `duration_s` | no | length of the transmission, above 0; not with `end_s` |

Without `end_s` or `duration_s`, the end is `start_s` plus the keyed length
of `CQ CQ DE <call> <call> K` at `wpm` (standard 1:3:7 timing), and the row
is noted `end estimated`. A bad key fails before any decoding, with exit
status 1, nothing on stdout, and one error `<path>:<line>: <problem>` that
names the field.

## Step rules

All facts come from the report's own pass: the trace's `Spawned`,
`Confirmed` and `Closed` records and its refused-rise census, plus each
track's `TrackPromoted`, `CharDecoded` and `WordBoundary` events. Birth and
census frequencies are multiplied by the config's `freq_correction_ppm`
calibration factor; event frequencies arrive calibrated. Times are
`sample_ts / sample_rate`, seconds from the first sample.

A gap the recording reports (a manta IQ recording's recorded break) closes
every open track without a trace `Closed` record; the report learns of that
close from the event stream's `TrackClosed` (bookkeeping, no successor) and
terminates the track at the newest sample time it had seen, so a track
cannot satisfy a station whose window lies beyond its segment. An
end-of-stream close leaves the track open at the end, as before. The report's
pass runs the same `listen_with_observers` runner as the funnel's, whose
2 s startup calibration a live source must fill; a file shorter than that is
padded with silence to 2 s for the report's pass only (the decode itself
always processed short files), so a short recording still reports.

A station's window is `[start_s - 0.5 s, end_s]`. A track matches the
station when its birth channel centre, or its decoder frequency from
`TrackPromoted`, is within 50 Hz of `freq_hz` (both edges inclusive).

- `births`: matching tracks born in the window.
- `track`: `born` when a matching track was born in the window; otherwise
  `pre-existing` when a matching track was born before the window and had
  not closed when it opened (a dormant track has not closed; a track
  terminated at a recording gap has); otherwise
  `no`. The tracks behind `track` are every matching track born in the
  window plus every matching track alive when it opened, so a noise
  candidate born beside a live track that copied the call does not hide
  that track.
- `confirmed`: whether any track behind `track` was confirmed (CANDIDATE to
  ACTIVE); `-` when `track` is `no`.
- `decoder`: whether any track behind `track` received `TrackPromoted` (a
  decoder was leased); `-` when `track` is `no`.
- `copied`: `n/len`. For each leased track behind `track`, take its
  characters stamped in `[start_s - 0.5 s, end_s + 3.0 s]`, drop word
  spaces, and find the substring that needs the fewest edits (insert,
  delete, substitute) to become the call. `n` is the call's length minus
  that edit count, floored at 0; the best track wins. `-` when `decoder` is
  not `yes`.
- `lost_at`: the first failed step. `track-start` when `track` is `no`,
  else `decoder` when `decoder` is `no`, else `copy` when `n` is below the
  call length, else `-`. A station is charged to exactly one step, so a
  station with no track is never counted under decoder or copy losses.
- `note`: facts for the failed step, joined by `; `. For `track-start`:
  `outside passband`, or the signed nearest birth in the window within
  200 Hz (`nearest birth +62 Hz`) or `no birth within 200 Hz`, then the two
  largest refused-rise counts within 50 Hz in the window
  (`refused coolingDown:1885 ownedByTrack:3767`). For `decoder`:
  `closes <reason>:<count> ...` over the matched tracks and `open:<count>`
  for tracks still open at the end. For `copy`: `text "<first 32
  characters of the best track's windowed text>"`. On any row:
  `pre-existing track born at <s> s`, `matched on decoder frequency`,
  `end estimated`.

## Band rule

A station's band is `[3k, 3k+3)` dB with `k = floor(snr_db / 3)`, so 0 dB is
in `[0,3)` and -0.1 dB in `[-3,0)`. Only bands with stations are printed,
lowest first, then `all`. Each band counts `stations`, `track`, `decoder`,
`copied`, `lost_track_start`, `lost_decoder`, `lost_copy` and
`pre_existing` (a subset of `track`). These always hold:
`copied + lost_track_start + lost_decoder + lost_copy = stations`,
`track = stations - lost_track_start`, `decoder = track - lost_decoder` and
`copied = decoder - lost_copy`.

## Decisions

- **D1. A flag on `manta decode`, report on stderr.** It inherits the decode
  arm's full pipeline setup (config validation, `[decode]`, `[detector]`,
  `[spot]`, ppm, conditioning, CW policy, replay epoch) without copying it,
  and stdout stays byte-identical.
- **D2. One extra traced pass, not an observer inside `decode_source`.** The
  decode pass is untouched by construction; the report's pass is
  `listen_with_observers`, as MAN-198's funnel does. The report prints
  whether the two passes' spots are identical.
- **D3. The copy count is a best-substring edit match, not a subsequence
  count.** Measured on random noise-like strings (100 trials each) for the
  call `AB2KLK`: a longest-common-subsequence count reached the full 6/6 on
  45 of 100 strings of 200 characters and on all 100 strings of 1000
  characters, which a looped station or a garbage-decoding track would
  reach. A best-substring edit count never passed 3/6 at any length.
  Matching is per leased track, not on characters merged across tracks.
- **D4. Births may lead `start_s` by 0.5 s.** On the 45 s fixture births
  led key-down by 11 to 29 ms, and by 3 to 24 ms on a 70 s weak gradient.
  A shorter lead than the research's 1.0 s credits fewer noise births
  before key-down.
- **D5. A track alive when the window opens satisfies the track step as
  `pre-existing`.** The ticket charges track start only when there is no
  track within 50 Hz inside the window. A dormant track that wakes for a
  repeat call keeps its old birth (no trace record on wake), and on the
  fixture the second W1AW key line had no birth in its window but one track
  alive since 0.024 s that copied 4/4; not crediting it would charge a
  copied call to detection. The `pre-existing` label and the `pre_existing`
  band count keep the literal "started" fact visible.
- **D6. A track matches on its birth channel centre or its decoder
  frequency.** The funnel accepts either; a birth on the second-nearest
  channel can be up to 93.75 Hz off while its decoder sits on the carrier.
  The row notes when only the decoder frequency matched.
- **D7. The key schema is defined here and parsed in `manta-cli`.** The
  bench key's field names are not in the repository. If they differ, the
  owner renames fields first (runbook).
- **D8. The engine returns structured rows; the CLI renders text.** A later
  JSON writer can reuse the rows without changing the rules.
- **D9. Notes add two cheap diagnostics for track-start losses**: the
  nearest birth within 200 Hz and the refused-rise census within 50 Hz.
  They tell "no rise at all" from refused rises (for example `coolingDown`
  beside a carrier). A station outside the source's passband is noted
  `outside passband`, which catches a key in kHz or a wrong centre.
- **D10. No tolerance flags.** 50 Hz, 0.5 s and 3.0 s are fixed and printed
  in the report's second line.
- **D11. The CI fixture is generated at test time.** A 45 s float32 WAV is
  about 35 MB and cannot be committed. `crates/manta-cli/tests/decode_weak_report.rs`
  renders it into a temporary directory with testkit's public API and seed
  42: 96 kS/s, centre 14.000 MHz, 20 WPM. W1AW loops a CQ at +20 dB from
  0 s; AB2KLK keys once at +12 dB; a station keyed as `K1KBC` is listed in
  the key as `N0XYZ` (a copy loss); an unkeyed +12 dB carrier from 10 s to
  25 s (`K9CAR`) is confirmed and refused a decoder (`notCw`); AC3AGO keys
  at -12 dB and `K2NIL` names an empty frequency (both track-start losses);
  a second W1AW key line from 30 s to 40 s has only a pre-existing track.
  Each outcome is robust to small decoder changes. The weak gradient's
  middle outcomes are seed-sensitive, so CI does not assert them.
- **D12. The bench run is an owner step after merge**, not an acceptance
  criterion.

## Questions for review, and the defaults built

1. Should a track already alive when the window opened count as the
   station's track? Built: yes, shown as `pre-existing` and counted in
   `pre_existing` (D5).
2. Should the report also be written as JSON Lines for scripts? Built: no;
   text on stderr only, with structured rows in the engine so a file can be
   added later (D8).
3. Should the tolerances be flags? Built: no; fixed and printed (D10).

## What this does not tell you

The synthetic research behind MAN-683 found that below about -1 dB the
decode chain is the limit and that detection matters from about 0 to
+1.5 dB. That is not confirmed on real noise; this report is how to check
it. The report measures call text per step, not the spotted-station recall
`scripts/progress-trend.py` counts.

## Owner step after merge

On the bench host, run the command in
[the real-audio corpus runbook](../RUNBOOKS/real-audio-corpus.md#where-each-injected-station-is-lost-man-742)
on `set-s1`'s 40 m file and key, and attach the band table to the next
weak-signal ticket.
