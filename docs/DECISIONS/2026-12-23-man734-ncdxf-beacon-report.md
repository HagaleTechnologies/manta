# MAN-734: report which NCDXF beacons a recording heard and at what power

Date: 2026-12-23. Ticket
[MAN-734](https://linear.app/hagale/issue/MAN-734): operators should see
which NCDXF beacons were heard and at what power, so that they can judge
band openings and antenna health.

`manta beacons PATH` reads a manta IQ recording and its `PATH.meta.jsonl`,
places the 18 NCDXF/IARU beacons' 10-second slots on the recording's clock,
and reports for each beacon and each of the five beacon bands whether the
beacon was heard, the 100 W dash's SNR and the lowest of the 100, 10, 1 and
0.1 W dashes that was heard. `--json` prints the same report as one
`manta-beacons.v1` object ([CLI-JSON.md](../CLI-JSON.md)). Spots, labels,
the RBN uplink and every wire format are unchanged.

## The published layout

The schedule is <https://www.ncdxf.org/beacon/beaconschedule.html>: a
3-minute cycle of 10-second slots, 4U1UN first on 14.100 MHz at each
3-minute mark, and each higher band (18.110, 21.150, 24.930, 28.200 MHz)
one slot later. The in-slot layout is the beacon controller page's,
<https://www.ncdxf.org/beacon/beaconcontroller.html>:

> The rig is nominally keyed at the start of the appropriate ten second
> period.

> The callsign is sent, followed by a word space, followed by four
> one-second dashes separated by letter spaces.

> Each code element or dot time is 54 milliseconds long.

> letter spaces are three elements and word spaces are seven elements.

So the first dash starts at slot + keyed call + 0.378 s, and the dash pitch
is 1.162 s. The longest train (JA2IGY, 73 dots) ends 8.806 s into the slot.

## Decisions

- **P1 One shared table, `manta_spot::ncdxf`.** The roster, the five bands
  and their frequencies, the 180 s cycle, the 10 s slot and the keying
  constants live there. manta-spot is the one crate the server, the engine
  and the CLI all depend on, and the testkit can add it without a cycle. The
  server's `NCDXF B` label, `band_plan::CW_SEGMENTS`' beacon frequencies and
  `calibrate::REFERENCES`' beacon rows read it; `rbn.rs`' literal
  `NCDXF_ROSTER` test pin stays as the independent check, and a docs test
  holds the config scaffold's roster comment equal to it.
- **P2 Keying constants.** `DOT_S = 0.054`, `WORD_SPACE_DOTS = 7`,
  `LETTER_SPACE_DOTS = 3`, `DASH_S = 1.0`,
  `DASH_WATTS = [100, 10, 1, 0.1]`. Call lengths use
  `manta_decode::tree::pattern_for`, the testkit keyer's table.
- **P3 Layout.** Rows are the 18 beacons in roster order; columns are 20m,
  17m, 15m, 12m and 10m. JSON has one object per cell, 90 in all.
- **P4 Repeated slots.** A recording covering a cell more than once
  aggregates: the cell is heard if any slot was, and shows the heard slot
  with the highest SNR plus `n of m slots`. JSON keeps every slot.
- **P5 Inputs.** Native recordings only. A centre frequency of 0 is refused.
  There is no start-time override. Gap records are accepted; a slot touching
  a gap is not covered.
- **P6 Coverage.** The usable band is `trusted_band_hz` when present, else
  `rf_passband_hz`. A band is covered when calibrate's geometric half-width
  (5 % edge trim, 25 Hz DC guard) is at least the ppm search half-width plus
  600 Hz, so the search and the noise bins stay inside the trimmed passband
  and off the IQ centre's spur. A slot is covered when its whole 10 s lies
  inside one gap-free stretch.
- **P7 Decode pass and call matching.** One observed decode pass, with
  track spawning confined to each covered beacon frequency ± (search
  half-width + 93.75 Hz). A `NoSignal` from that pass means no decoded
  calls, not a failure. A word matches a roster call when it equals the call
  or is the call followed only by `T`, `M` or `O`: at +8 dB the decoder
  often fuses the first dash into the word (`ZL6BT`, `4S7BTT`). Leading
  noise characters (`EZS6DNT`) and other trailing letters (`RR9OTA`) do not
  match; those cells fall back to the schedule rule. The word's frequency
  must be within the band's search half-width of the beacon.
- **P8 Clock.** Each matched word is timed from the end of its first
  character, so a fused trailing dash cannot move it: offset = word time −
  (slot start + first character's keyed length), wrapped to ±90 s. The clock
  offset is the median over decoded beacon calls. `|median| <= 2.0 s` is
  `matches`, and every slot shifts by the median; more is `mismatch`, and no
  power is measured; no decoded call is `unverified`, with offset 0. 2.0 s
  covers input latency folded into a live recording's start time and is
  about 50 times the measured 40 ms decoder bias, while the ticket's 5 s case
  fails it.
- **P9 Measurement.** On a stream downconverted to the beacon frequency and
  halfband-decimated (6 kS/s at 20 m): locate the 100 W dash by sliding a
  1.0 s window over its expected start ± 2.0 s in 20 ms steps, then read
  each dash in a 0.8 s Hann window over its middle (dash 0 with the ±ppm
  search, dashes 1 to 3 with ±2 Hz around the located frequency), and the
  call window before it with the ±ppm search. A position within 0.05 s of
  either end of the search is not located. So is a position whose window
  one dash pitch earlier reads below 12 dB at ±2 Hz and more than 15 dB
  below the located window: a real 100 W dash has the call's end there
  (about 6 dB under the dash), while the 10 W dash after a lost 100 W dash
  has silence, and the search spans more than a pitch (Codex on PR #760).
  No dash is then read. A 100 W dash that faded below the 10 W dash but
  stayed above the noise still passes this check, and a lost one may pass
  when the 10 W dash reads under 27 dB (12 + 15). Neither neighbouring slot can
  enter these windows. The CW text decoder never reads dash power.
- **P10 Thresholds.** A dash is heard at 15 dB of peak bin over the mean
  noise bin beside it (150 to 600 Hz away, median / ln 2), which is −16.25 dB
  SNR in 2500 Hz. Consecutive heard steps must be 5 to 15 dB apart.
- **P11 SNR** is the 100 W dash reading − 31.25 dB
  (10·log10(2500 × 0.8 × 2/3), the 0.8 s Hann window's gain over 2500 Hz).
  It is 2500 Hz-referenced, like the pipeline and the JSON convention;
  `snrRefHz` is always 2500.
- **P12 Steps.** The lowest clear step is the lowest dash such that it and
  every higher dash were heard, each step consistent, and no lower dash
  heard. Anything else is `unclear`: a lower step is never reported when a
  higher one was missed. Under a clock mismatch the steps are `withheld`.
- **P13 Output.** `--json` is camelCase, `schema: "manta-beacons.v1"`, every
  key always present. Warnings and notes go to stderr. Exit 0 whenever a
  report is produced, 1 on a refused input, 2 on a usage error. The command
  reads no config file and no `MANTA_*` variable.
- **P14 Placement.** The analysis is `manta_engine::beacons`, the
  narrowband meter `manta_dsp::tone`, the command
  `crates/manta-cli/src/beacons_cmd.rs`. `CarrierEstimator` and
  `manta calibrate` are unchanged.
- **P15 Memory.** The measurement pass streams the file once and keeps at
  most 30 s of downconverted samples per covered band; it never reads the
  whole file.
- **P16 Testkit.** A new additive module, `manta_testkit::beacon`, renders
  the published layout and writes native recordings. No existing
  generator's bytes and no `GENERATOR_REVISION` change.
- **P17 No follow-up ticket.** The outstanding over-the-air check below is a
  manual step, as the W1AW live-copy run is.

"Heard" needs the decoded call or a strong schedule match, and the report
says which. Beacons can be off the air, so "not heard" is not proof of a
closed band.

## Measured

All on a build of `main` 6aeed9d with a scratch probe (the planning run):

```text
dash readings, 0.8 s windows aligned on the dashes, +8 dB, 10 seeds:
  100 W 39.00-39.52   10 W 28.73-29.69   1 W 17.62-19.95   0.1 W 7.53-11.52
  noise-only max: +/-705 Hz search 9.44-10.99 dB; +/-2 Hz search 3.25-7.86 dB
  theory 8 + 10log10(2500*0.8*2/3) = 39.25 dB for the 100 W dash

184 s cycle (all but W6WX, +8 dB, published layout), manta decode --json --observations:
  spots 0; 2.8 s wall; call words 4U1UN VE8AT KH6RS ZL6BT VK6RBPT JA2IGYT RR9OTA VR2BT 4S7BTT
  EZS6DNT 5Z4BTT 4X6TU OH2B CS3BT LU4AAT OA4BT YV5B
  exact matches 6 of 17; with trailing T/M/O allowed 15 of 17
  clock offset from word start (end of first character): -0.038 to -0.043 s for all 15
  same 15 matches with spawning confined to 14.0992-14.1008 MHz

cell prototype (locate +/-2 s with 1 s window, dashes at 1.162 s pitch, 0.8 s windows), all 17 beacons:
  located -0.12 to +0.18 s from nominal; 100 W 38.96-39.89; 10 W 28.56-29.48; 1 W 18.11-20.36; 0.1 W 5.14-13.35
  call window at the dash frequency in every case
  W6WX silent slot: dash-1 10.19 dB at -389 Hz, call window 9.41 dB at -286 Hz (not heard)
  header 5 s off: locate hits the search edge (+2.000 s), readings 35.95 32.87 39.36 28.86 (non-monotonic)
  +3 dB: 4U1UN decodes as VU1UN; cell 34.02 23.89 13.42 9.53 -> schedule, 10 W, SNR 2.8 dB
  -10 dB: manta decode exits 1 "no signal found"; cell 20.80 9.91 0.60 6.02 -> schedule, 100 W, SNR -10.45 dB
  +300 Hz carrier error: locked at +300.29 Hz, readings 39.43 29.44 19.99 12.12 -> 1 W
```

So 15 dB reads "1 W" for every beacon at +8 dB, and noise does not reach it.
The steps measured 9.4 to 10.3 dB apart, inside 5 to 15. The 0.1 W margin
is the thinnest (KH6RS 13.35 dB, 1.65 dB below the threshold), so the test
fixtures use a fixed noise seed.

## Limitations and outstanding checks

- **Manual, outstanding:** run `manta beacons --json` on a real
  over-the-air 20 m recording made with `manta run --record-iq`, and compare
  the located dash positions and readings with the published layout and the
  thresholds above. Every figure here is from synthetic recordings.
- **Rig-audio SSB filter:** a recording made from rig audio through an SSB
  filter narrower than the recorded passband has noise bins outside the
  filter that read low, which raises the reported SNR and can lift a weak
  dash over the threshold. The report does not correct for it.
- Live reporting, metrics, history, retuning a receiver to follow the
  beacons, and propagation forecasts are out of scope.
