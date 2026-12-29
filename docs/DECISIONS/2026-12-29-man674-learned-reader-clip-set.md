# MAN-674: cut labelled clips and a day-based train/test split from graded recordings

Date: 2026-12-29. Ticket [MAN-674](https://linear.app/hagale/issue/MAN-674).
The learned second reader (MAN-645, designed in
[MAN-620](2026-12-20-man620-learned-cw-decoder-design.md)) needs labelled
examples. The station already holds hours of IQ recordings graded against
RBN, call by call. This record defines how `manta dataset export` turns one
recording and the RBN reports for its time into labelled clips, and how
whole days go to train or test. The dataset stays on station storage and is
never published; the open-dataset question is a separate decision.

## What was built

`manta dataset export RECORDING --rbn CSV --out DIR` reads a manta IQ
recording, groups the RBN reports into transmissions, decodes the
recording once with the weak-signal report's trace, labels each
transmission's clip, adds quiet negative clips, cuts every clip in one
pass over the recording, writes a JSON Lines manifest and updates
`split.json`. The rules live in `manta_engine::dataset`; the files, flags
and text in `crates/manta-cli/src/dataset_cmd.rs`. Every key it writes is
in [CLI-JSON.md](../CLI-JSON.md).

## Decisions

- D1. One Rust command in a `dataset` group. Cutting needs the
  `Downconverter` and the gap-aware reader, labelling needs the weak-report
  pass; both are Rust. The export also updates the split, so the ticket's
  "when the export splits train and test" holds literally.
- D2. A native recording only. A WAV or headerless file has no time per
  sample, and the RBN match needs one. A `.partial` recording is refused.
- D3. RBN rows are read by header name (`callsign, freq, dx, date, mode,
  tx_mode`; `db` and `speed` optional) and counted once, in order: not CW
  `CQ`/`DX`, excluded spotter, bad call (not 1 to 12 of `A-Z0-9/`),
  outside the recording (its span ±900 s or its passband ±1 kHz), used. A
  row whose `freq` or `date` does not parse is an error naming the line.
- D4. "Heard within 50 Hz" means reports that agree within 50 Hz and a
  track match within 50 Hz. One call's reports cluster within 500 Hz of the
  running median and 900 s of the previous report; reports more than 50 Hz
  from the cluster median are dropped and counted; frequency, `rbnSnrDb`
  and `rbnWpm` are medians of the rest. RBN reports sit on a 0.1 kHz grid,
  and in the research's full-day measurement 91.3% lay within 50 Hz of
  their transmission's median.
- D5. A 40 to 60 s window: `[first - 20 s, min(last + 20 s, first + 40 s,
  stretch end - 1 s)]` on whole UTC seconds. Skips are charged once each,
  in order: across midnight, not starting in this recording, outside the
  usable passband, cut short by a gap (`[first - 21 s, first + 21 s]` not
  inside one gap-free stretch). A window belongs only to the recording its
  start lies in, and no transmission crosses 00:00 UTC, so none reaches two
  days or two files.
- D6. The usable band is the trusted band (else the RF passband) less 5%
  of its width at each end, calibrated with `--freq-correction-ppm`.
- D7. Clips are 1500 Hz IQ plus 3000 Hz WAV. A 400 Hz `Downconverter`
  lands on 1500 Hz for 48000, 96000 and 192000 Hz; other rates are refused,
  because a clip `manta decode` cannot read would break the re-decode
  check. The WAV interpolates by 2 with the halfband taps, shifts by a
  quarter of the new rate and keeps the real part, so the clip frequency
  sits at 750 Hz; it is scaled to half of full scale and the factor is
  `wavGain`. Measured on a replayed recording: 60 s at 96 kS/s cut in
  1.04 s; the WAV's tone read 63.9 dB over noise at 750 Hz, and a carrier
  200 Hz up read at 950 Hz with its 550 Hz image at the noise level.
- D8. Labels describe the reading, not spot policy: `decoded` when a
  matching leased track has the call as a whole word in its window text
  (0.5 s before the window to 3 s after it), `misread` when a decoder read
  it within 2 edits (a glued or split call is `misread` with 0 edits),
  `missed` otherwise. The weak report's `matching_tracks`, `window_text`
  and `attribute_station` give the match, so the dataset and
  `manta decode --weak-report` share one rule. No `spotted` field: a spot
  can precede the window.
- D9. `rbnSnrDb` (RBN's own figure, 500 Hz) and `rbnWpm` are the agreeing
  reports' medians. `trackSnrDb` is manta's 2500 Hz `TrackMeta` SNR median
  inside the window, `null` when nothing matched. No new SNR estimator.
- D10. One 30 s quiet clip per positive, from the same recording: cells on
  a 1 kHz grid at least 1 kHz from the centre (away from an SDR's DC
  spike), 30 s windows tiling each gap-free stretch, with no track or
  refused rise within 600 Hz during the window ±10 s and no RBN row of any
  kind within 1 kHz and 300 s. Cells are picked in `stable_hash` order, no
  random number generator. A low-pass filter gives quiet IQ clips a
  ±400 Hz passband and attenuates offsets beyond the 600 Hz guard.
  Their WAV files use that filtered IQ. Hard negatives stay with MAN-645.
- D11. The split is by UTC day and frozen in `split.json`: a day is test
  when `stable_hash("manta-dataset-split-v1:" + day) % 5 == 0`; once three
  days exist each side has a day (the lowest-hash new day is forced to
  test, or the highest-hash hash-test day to train); `--test-day` days are
  test and remembered until they arrive; an assigned day never moves.
  `stable_hash` is FNV-1a 64 then the splitmix64 finalizer: plain FNV-1a
  gave consecutive dates consecutive residues, a five-day cycle; with the
  finalizer, 13 of 62 days over December 2026 and January 2027 were test.
- D12. Files are written once. The lock (`export.lock`) is taken first and
  removed last; the manifest is created before decoding, so a repeat fails
  fast; every clip file is created new; `split.json` is replaced by a
  rename and only gains entries. A failed run deletes what it created. The
  output folder is refused inside a git work tree.
- D13. `--config` applies `[decode]`, `[detector]` and `[spot]`, as
  `manta oracle` does; the header records the config's SHA-256, the engine,
  the build and the frequency correction.
- D14. Deterministic: output depends only on the recording, the CSV, the
  flags, the config and the build; no wall clock and no `MANTA_*`
  variable. The header names the recording by its metadata SHA-256, its
  payload size and its start, not a hash of the whole payload.
- D15. The manifest is camelCase JSON Lines with every key always present.
- D16. Docs name roles, not machines: the export runs on a host that
  mounts the recordings, not on the recorder, and its output stays on
  station storage.
- D17. Changed from the research: a 60 s window cap (halves the cutting
  cost), no `spotted`, `train_eligible` or call-family fields (MAN-645 owns
  its filters), station SNR only from tracks, clips centred on the RBN
  median, negatives without a tone threshold (the rise census covers what
  manta could see), and `--test-day` instead of an hours file.

## Throughput

Estimated, not measured on a real hour: a 96 kS/s hour with 200 positive
and 200 negative clips spends about 5 minutes cutting plus one traced
decode pass, roughly 6 minutes for a quiet band; twice that at 192 kS/s.
Dozens of hours are an overnight batch.
