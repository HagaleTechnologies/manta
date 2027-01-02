# Changelog

Notable changes to manta. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html) plus one rule for
decoder output.

**Decoder output rule.** Decoder output is the set of spots manta produces
from a given input file and configuration: which calls are spotted, when, and
at what frequency, SNR, speed, spot type and confidence. That is what
`manta decode --json` and the spot lines of `manta run --json` record. A
change that alters it is listed under `### Decoder output` in
`## [Unreleased]`, and the next release must then bump at least the MINOR
version. A PATCH release never changes decoder output. The JSON stream's
`decoderVersion` (`manta-<version>+<commit>`) is build identity, not decoder
output. See
[docs/DECISIONS/2026-10-10-man83-build-identity-and-decoder-versioning.md](docs/DECISIONS/2026-10-10-man83-build-identity-and-decoder-versioning.md).

`0.1.0` is the first tagged release; its GitHub Release notes list every
pull request merged before it. Changes before this file started are also in
the git history and `docs/DECISIONS/`.

## [Unreleased]

### Decoder output

- MAN-698: a call such as `NZ0T` keyed with a long gap before its digit now
  reads whole. It used to read `NZ 0 T`, because the long-gap
  rule for a call's prefix only applied once a digit had been decoded. Now
  two letters, a digit and a letter join when every word break
  after the letters is short enough that the prefix rule would have kept it
  inside a call. A cut-number report (`5NN`), a lone letter before the
  digit (`I 4UMU`), a word break between the two letters (`C N8OO`,
  `N Z 0T`) and a word break after `TU` or `CQ` (`TU 9A7A`) do not join, and a letter after a gap with no timing record
  does not start a call, so `CQ W1AW/1` keeps its word break. Track
  16534's `N Z 0T` is a known miss. Live text that
  may be a split call waits at most 6 s for the rest of it. In the replay
  fixtures this changes exactly two copies, on tracks 290 and 10828.
  `manta decode --without prefix-gap` turns this off too;
  `--without short-breaks` leaves it on. See
  [docs/DECISIONS/2026-12-29-man698-pre-digit-call-join.md](docs/DECISIONS/2026-12-29-man698-pre-digit-call-join.md).
- MAN-824: a special-event call that signs a call area plus a state, such
  as `W1AW/4FL`, is now spotted. The grammar's portable-suffix set gains
  one form: a call-area digit plus one of the 50 US state codes, `DC` or
  the 13 Canadian province/territory codes (`VE3ABC/3ON`, `W1AW/0NU`),
  where such calls were withheld as grammar and never spotted. The hour's
  busts keep their withholding: `W1AW/45`, `W1AW/4E`, `W1AW/4F`, `W1AW/4U`,
  `W1AW/I`, `W1AL/4FD` and lowercase `/4fl` are still rejected, as are the
  legacy Canadian codes (`/4PQ`) and US territories (`/4VI`). On a track
  that read the full suffix, a truncated `W1AW/4` on the same track loses
  the variant arbitration; where every copy read the truncated form first,
  the full call is not a candidate and nothing spots (known residual). See
  [docs/DECISIONS/2026-12-27-man824-call-area-region-suffix.md](docs/DECISIONS/2026-12-27-man824-call-area-region-suffix.md).
- MAN-820: a weak call whose copy lost the final dit of a character to the
  12 ms debounce, so that it read as a different valid call (`DL3ABK` for
  `DL3ABC`), is now re-read as the call another copy of it already read,
  and spotted. Whether such a dit survives the debounce depends on where
  the 2.67 ms hop grid falls on it, so the call used to be spotted or
  withheld by stream phase alone. The legacy decoder now offers the reading
  with the absorbed mark restored, internally and never in `--json`, and
  the restored reading only joins a call that already has a counted copy:
  it never spots on its own. A copy re-read this way gets a `refined`
  observation record with `final-element` as the last word of its trace
  context. On the research's two-copy synthetic scene the call is spotted
  at 4 of 4 hop phases instead of 1. See
  [docs/DECISIONS/2026-12-26-man820-final-element-reread.md](docs/DECISIONS/2026-12-26-man820-final-element-reread.md).

### Added

- MAN-618: `[spot] heard_call_copies` (`MANTA_SPOT_HEARD_CALL_COPIES`)
  spots a MASTER.SCP call that never self-identifies, such as `W3VD W3VD`
  answering a POTA station, once that many separate bare copies of it were
  heard on one track within 600 s. The spot has the new type `heard`
  (`"spotType": "heard"` in CLI JSON, `(HEARD)` on the `SPOT:` line) and is
  permissive only: CLI output, local WSJT-X and a `json_spot_policy =
  "permissive"` stream carry it, while telnet, the RBN uplink, PSKReporter
  and the default JSON stream never do. Its `candidateDecision` is
  `withheld`/`heard`, a new reason. `0` (off, the default) or `3` to `10`;
  `4` is recommended. Off by default, so decoder output is unchanged unless
  set. See
  [the decision record](docs/DECISIONS/2027-01-02-man618-heard-call-spots.md).
- MAN-647: the release workflow can sign the macOS arm64 binary with a
  Developer ID certificate under the hardened runtime and notarize it with
  Apple before `SHA256SUMS` and the build-provenance attestation are
  written. It is off until the owner switches it on
  (`MACOS_SIGNING_QUALIFIED` in `release-publish.yml`; see "Signing and
  notarizing the macOS binary (MAN-647)" in `docs/RUNBOOKS/release.md`), and
  macOS releases stay unsigned until then. The Raspberry Pi download remains
  `manta-linux-arm64.tar.gz` or `manta-linux-arm64.deb`. See
  [docs/DECISIONS/2027-01-01-man647-macos-signing-and-notarization.md](docs/DECISIONS/2027-01-01-man647-macos-signing-and-notarization.md).
- MAN-732: `[input] type = "rtl_tcp"` reads an RTL-SDR dongle from an
  rtl_tcp server on another machine, with no SoapySDR. Set `host`,
  `freq_hz` and `rate_hz` (`port` defaults to 1234); `gain_db` sets a
  manual tuner gain, `direct_sampling = "i"` or `"q"` samples HF on a V3
  dongle, and `freq_offset_hz` tunes behind an upconverter while spots keep
  the true RF frequency. A dongle rate the channelizer cannot take, such as
  240000 S/s, is resampled to the next channelizer rate below it. manta
  checks the server's `RTL0` header before it sends anything, reconnects
  and configures the dongle again when the server restarts, and warns when
  IQ arrives slower than `rate_hz`. rtl_tcp confirms no setting and has no
  login. Untested on hardware. See
  [docs/GUIDES/rtl_tcp.md](docs/GUIDES/rtl_tcp.md) and
  [docs/DECISIONS/2026-12-31-man732-rtl-tcp-input.md](docs/DECISIONS/2026-12-31-man732-rtl-tcp-input.md).
- MAN-674: `manta dataset export RECORDING --rbn CSV --out DIR` cuts
  labelled clips for a learned reader from one station recording and the
  RBN reports for its time: one clip per RBN-spotted call whose reports
  agree within 50 Hz, labelled `decoded`, `misread` or `missed` from
  manta's own reading of it, plus one 30 s `quiet` clip from empty
  passband per spotted clip. Each clip is a 1500 Hz manta IQ recording
  (`manta decode` reads it) and a 3000 Hz mono WAV, listed in a JSON Lines
  manifest. Once the dataset holds three UTC days, whole days go to train
  or test in `split.json`; an assigned day never moves, and `--test-day`
  pins a day to test. The output folder is refused inside a git work tree.
- `scripts/analysis-host.py check` and `audit` keep grading, the nightly gate and A/B runs off the recording host and prove it (MAN-678). See `docs/RUNBOOKS/analysis-host.md`.

- MAN-771: scheduled recording now pauses below `[recording] min_free_gb` (default 25 GB), narrowing the old free-disk-space cap; `0` restores it.
- MAN-825: `manta decode --without` takes eight more values, one per
  default-on decoder output change since the live build: `trailer-split`
  (MAN-638), `prefix-gap` and `short-breaks` (MAN-653), `exact-pairs`
  (MAN-640), `contest-splits` (MAN-644), `adjacent-cap` (MAN-627),
  `turn-gap-check` (MAN-764) and `final-element` (MAN-820). Each decodes as
  if that change were absent, so one main build can find which change costs
  the night 40 m matches; ensemble members follow the switches. Default
  decodes are unchanged. See
  [the decision record](docs/DECISIONS/2026-12-26-man825-night-40m-recall-ladder.md).
- MAN-765: `manta decode --without distinct-tracks` decodes as if MAN-621
  were absent: with `[spot] station_memory_unlisted_copies` set, an
  unlisted call's earlier self-IDs on other tracks count once per separate
  transmission instead of once per track. It measures the 0.1.0 known
  issue on one main build; ensemble members follow it. Default decodes are
  unchanged. See
  [the decision record](docs/DECISIONS/2026-12-27-man765-distinct-track-verdict.md).

- MAN-645: an experimental learned second reader can re-read weak, fading
  and hand-keyed words, off by default (`[decode.refine] learned = "off"`).
  `observe` reports what it read without changing spots; `apply` lets a
  reading replace a word only when another copy of the same call already
  supports it, and a `learned` object joins the `decode --json` report.
  Default output is byte-identical. See
  [docs/DECISIONS/](docs/DECISIONS/) once the record lands.

### Changed

- MAN-735: `scripts/score-against-rbn.py` now scores canonical spots by
  default, the spots an RBN-style output sends. A `permissive` spot, such
  as a W1AW bulletin or code-practice copy (MAN-635), no longer counts as a
  false RBN spot, and recall counts only what a scored spot matched.
  `--policy all` scores every spot, as before. Every grade
  now prints `policy:` after `min_spotters:`. `score_report()` still
  defaults to all, so `scripts/corpus.py` and `scripts/progress-trend.py`
  keep their numbers. Decoder output is unchanged. See
  [the decision record](docs/DECISIONS/2027-01-02-man735-rbn-grade-scores-canonical-spots.md).

### Fixed

- MAN-770: a server that accepts manta's login and then hangs up is no longer retried once a second forever. Every reconnect loop reset its wait to 1 s as soon as a session reached login, its first spot line, its first sample or its first valid packet, so such a server got up to 86,400 logins and WARN lines a day. Now only a session that stayed up for at least 60 s restarts the wait at 1 s; a shorter one grows it like a failed connect (1, 2, 4 ... 60 s). The rule is shared by the `[[rbn_uplink]]` uplink, the `[rbn_compare]` feed, the skimmer relay, live input reconnects and the HPSDR group. A connection that had been healthy for a minute is still retried after 1 s. See [the decision record](docs/DECISIONS/2026-12-28-man770-reconnect-stable-uptime.md).
- MAN-794: a long gap in an input's stream no longer costs work in proportion to its length. With `digital_modes` on, the FT8/FT4 tap built one record per slot a gap spanned, so a claimed gap of ten million slots meant ten million records; it now reports the run as one record and adds all of its slots to `manta_ftx_cycles_total{outcome="incomplete"}` at once. With the live-state stream on, the band tick stepped one stream second at a time across a gap, so a recording's 2^53-sample gap held the decode thread for about half a minute at 96 kS/s, and a stream clock near 2^64 never returned; it now finds the next tick by division with checked arithmetic. For a stream that ran to completion before, spots, metric values and live-state records are unchanged. See [the decision record](docs/DECISIONS/2026-12-28-man794-long-gaps-cost-constant-work.md).
- MAN-797: with `[spot].refresh_lists` on, a downloaded `cty.dat` can no longer exhaust memory or put arbitrary text into every JSON spot. A download is now rejected, and the list in use stays, if it is over 8 times the built-in copy's size, has over 8 times its prefix count in aliases, or has a header field that is too long or out of range. Out of range means a continent other than `AF`, `AN`, `AS`, `EU`, `NA`, `OC` or `SA`, a CQ zone outside 1 to 40, a latitude outside -90 to 90 or a longitude outside -180 to 180. The `warning: list refresh: cty download rejected:` line names the field. The parser also stores each entity's details once instead of once per alias, so an explicit `--cty` file no longer costs memory per alias either. Spots from a valid file are unchanged. See [the decision record](docs/DECISIONS/2026-12-28-man797-cty-download-plausibility.md).
- MAN-805: an IQ recording or headerless IQ file that declares a sample rate below 375 Hz is now refused at open with a file error that names 375 Hz as the lowest rate. Before, a 93.75 or 187.5 Hz file built a channelizer with a hop of 0: `decode` and `run` panicked dividing by it, and `oracle` never returned while its memory grew without limit. The channelizer now refuses fewer than 4 channels too, so no other path can build one. See [the decision record](docs/DECISIONS/2027-01-02-man805-iq-file-rate-floor.md).

## [0.2.0] - 2026-12-25

### Decoder output

- MAN-758: a KiwiSDR input now streams at 12000 S/s instead of 96000
  (24000 when it sets `digital_modes`), so its detector runs 128 channels
  instead of 1,024. A noise-only KiwiSDR band used 79% less CPU and a
  13-station band 62% less in a side-by-side x86 run; a Raspberry Pi 4
  used 12.1 CPU-s per 300 s instead of 62.0. Synthetic 13- and 24-station
  streams spot the same callsigns at 96, 24 and 12 kS/s, and so does a
  32-minute 20 m recording when each rate is decoded at four hop phases
  (MAN-818); SNR, frequency and time of a spot can move slightly.
  `capture_rate_hz` on a KiwiSDR input now picks the stream rate when it
  is 12000, 24000, 48000 or 96000, with no decimator;
  `capture_rate_hz = 96000` keeps the old path exactly. `manta check`
  and `run --record-iq` report the new rate. File decoding is unchanged. See
  docs/DECISIONS/2026-12-24-man758-kiwi-stream-rate.md.

- MAN-764: after a pause of 1.2 s or more, a fresh speed estimate replaces
  the learned one only when the resumed turn's own gaps corroborate it: the
  fresh dit must find at least one element gap (1/√3 to √3 dits) among the
  buffered inter-mark gaps, and at least as many as the learned dit finds.
  On busy bands a noise blip in the fresh estimate's first five marks used
  to become its dit cluster, so the decoder adopted a third of the sender's
  real dit and read the turn as a run of `T`s. With the v10dw profile on
  the busy 20 m slices `h21_rp20m_d17` and `h23_rp20m_d20`, matched RBN
  spots rise from 98 to 108 with false spots unchanged at 3. On the
  held-out v2 corpus (`ab_gate.sh`) v10dw goes from 244 matched / 43 false
  to 259 / 45, v11dw from 283 / 62 to 298 / 63 and the default profile
  from 169 / 19 to 168 / 20. An answerer at a different speed is still adopted
  when no blip precedes it. See
  [the MAN-764 decision record](docs/DECISIONS/2026-12-25-man764-turn-recheck-gap-corroboration.md).

### Changed

- MAN-760: live inputs (HPSDR, ka9q-radio, SDRconnect, TCI, SoapySDR,
  audio) are now decoded in full 2048-sample blocks, as files are. A live
  band costs about what the same band replayed from a file costs, live
  decoding no longer depends on the radio's packet size, and each
  `manta_decode_latency_seconds` observation for such an input now covers a
  full block.

### Fixed

- MAN-822: an HPSDR protocol 1 radio with several receivers no longer
  loses samples on its busy bands while the host has CPU to spare (seen
  on Linux). Since MAN-760 each receiver reads until its block is full,
  so the receiver that pumped the shared socket took its lock straight
  back after every packet, and the other receivers waited with full
  queues until they fell 2 s behind and dropped samples (counted in
  `manta_input_lost_samples_total`). A receiver that pumped a packet now
  lets a waiting receiver take the lock first. File decoding is unchanged.

- MAN-767: the container image builds again. Since MAN-604 (2026-12-15)
  cargo panicked reading the Dockerfile's `--config /vendor.toml`, so
  `v0.1.0` published no image to `ghcr.io/hagaletechnologies/manta`; the
  next release is the first with one. CI now builds the image for
  `linux/amd64` and `linux/arm64` on every change, and a failed image
  build on main blocks the release tag. See
  [docs/DECISIONS/2026-12-25-man767-image-build-in-ci.md](docs/DECISIONS/2026-12-25-man767-image-build-in-ci.md).

## [0.1.0] - 2026-12-24

Pre-stability alpha, expect breakage: manta has not cleared its own M2/M3
acceptance gates.

### Known issues

- Busy-band spot yield is below the 2026-12-16 build. On the held-out v2
  corpus with the v10dw profile, manta matches 244 RBN spots with 43
  false, against 259 with 38 for that build. Two changes account for the
  recall loss on busy 20 m hours: the speed re-estimate after a pause
  (MAN-612, tracked in MAN-764) and the distinct-track rule for unlisted
  calls (MAN-621, tracked in MAN-765). See
  [the MAN-755 decision record](docs/DECISIONS/2026-12-23-man755-busy-band-recall-ladder.md).

### Decoder output

- MAN-627: a key-up track no longer decodes the keying of a strong
  neighbour one channel (93.75 Hz) away. On the legacy engine's default
  raw-channel feed, when another track 0.55 to 1.35 channels from both the
  track's promotion centre and its live centre holds a recent peak 20 dB
  above the floor, and the track's own channel sits below 0.04 of that
  peak, the decoder input is capped at the channel floor. In the MAN-619
  scene the target's unkeyed window drops from 90 characters to 0 (163 to 0
  with `tau_hi_decay_ms = 10000`), its lead-in copies cleanly, and the
  neighbour keeps copying on its own track. The +150 Hz scene and the
  close-pair goldens are unchanged. See
  docs/DECISIONS/2026-12-22-man627-adjacent-track-selectivity.md.

- MAN-638: a `K` or `E` the decoder fused onto a US 1x1 special-event call
  (`W2TK`, `W2TE`) is split off, so the call spots as sent (`W2T`) and the
  `K` ends the turn. The split applies under every `[spot] resegment`
  setting, only to a 4-character word whose first three characters are an
  accepted `K`/`N`/`W` digit-letter call. Whole calls on MASTER.SCP or the
  operator allowlist stay intact. A real 1x2 call ending in `K` or `E` can
  spot as its 1x1 head if absent from both lists. `<1x1>EE` (`W2TEE`) is not
  split. A US 1x1 call that `patterns.lst` does not list (`W2T`'s `W2@`) now needs 3
  repetitions within 90 s at `validation_level = "normal"`, the listed
  tier, instead of 5. Its decisions still report `patternTier` `unlisted`,
  with `requiredReps` 3. Other unlisted shapes still need 5. Not yet graded for false spots on the
  live-RBN recordings. See
  [docs/DECISIONS/2026-12-18-man638-one-by-one-trailer-split.md](docs/DECISIONS/2026-12-18-man638-one-by-one-trailer-split.md).
- MAN-639: a single-copy `tentative` spot (the `[spot].allowlist`
  exemption) is now withheld as `noiseTrack` when the track's recent word
  window, the call's own word excluded, holds at least three E/T noise words
  forming a strict majority. The audit's K8UDH copy inside
  `UTTTT TTT TTTT TTT TET DE K8UDH` no longer spots. Repeated, station
  memory, signoff, fused and beacon admissions do not change, and a first
  copy in a clean track still spots. Not yet graded on the live-RBN
  recordings. See
  [docs/DECISIONS/2026-12-18-man639-noise-dominated-single-copy-suppression.md](docs/DECISIONS/2026-12-18-man639-noise-dominated-single-copy-suppression.md).
- MAN-621: with `[spot] station_memory_unlisted_copies` set, an unlisted call
  now needs that many distinct tracks, the current one included. Each counted
  track supplies one non-overlapping transmission, so repeats on one track
  cannot fill in for missing tracks. MASTER.SCP calls and output with the
  option at its default `0` do not change. Not yet graded on the live-RBN 20 m
  recording.
- MAN-614: when `[spot] resegment` splits one fused word, each piece now
  gets its own sample span, ending one sample before the next piece starts,
  and the rival ledger records each piece at its own end. A call doubled
  inside one fused word (`IO0AIO0ATEST`) therefore counts as two copies
  under `[spot] repetition_count = "every_copy"` and spots on its second
  copy. Strict counting still folds both copies into one repetition,
  replays still count once, and output with `resegment` off does not
  change. With `[spot] repetition_fusion` on, the fusion lattice keeps the
  second copy as one more vote instead of a duplicate. B2 is not yet
  measured. See
  [docs/DECISIONS/2026-12-17-man614-split-pieces-count-separately.md](docs/DECISIONS/2026-12-17-man614-split-pieces-count-separately.md).
- MAN-612: after a qualifying pause on the same frequency, the decoder
  rechecks timing from the next turn's marks. It replaces the learned timing
  when the new dit estimate is confirmed and its ratio to the learned dit
  falls outside 0.8–1.25. A 16 WPM reply after a 25 WPM call keeps
  `TO1P` together. See
  [docs/DECISIONS/2026-12-16-man612-turn-boundary-timing-recheck.md](docs/DECISIONS/2026-12-16-man612-turn-boundary-timing-recheck.md).
- MAN-208: bounded replay revisits ambiguous observations on the single-input
  and multi-input listen paths and in offline `manta decode`. Support moves
  between callsigns (in the repetition gate and the rival ledger) without adding
  repetitions, and spots retain the later supporting RF timestamp. A speed
  change triggers a replay only once it has held across two words.
  `[decode.refine]` controls the budget; eight `manta_refine_*` counters report
  activity. RF recall remains unmeasured.
- MAN-515: Refinement no longer flips a legacy or edge-legacy base to HSMM,
  replays a seeded timing hypothesis once per speed, and never moves a
  callsign's support to a reading that cannot be spotted.
  `manta_refine_replays_total`, `manta_refine_changed_total` and
  `manta_refine_rejected_total` report how many replays changed a word.
- MAN-494: optional per-input IQ correction uses a controlled-tone calibration
  to remove receiver images. It defaults to off. Observe and a centre mismatch
  preserve samples; mirror evidence never enables correction by itself.

- MAN-200: a decode whose samples overlap a decode the repetition gate
  already counted, such as a replay or a second track on the same signal,
  no longer counts as another repetition, even when it arrives a whole
  message later on the same track.
- MAN-112: frequency-anchored association keeps independently keyed close
  pairs on separate tracks. V7 returns to its specified 150 Hz spacing.
  Close-pair track identities, decoded text and spot frequencies change.
  See docs/DECISIONS/2026-11-01-man112-close-pair-resolution.md for the
  measured separation limits and the experimental frontend verdict.
  With the non-CW filter on, key-down evidence ignores a channel that a
  louder carrier within two channels dominates or that sits 30 dB under
  the track's own key-down, so swept carriers still start no CW track.

- MAN-201: manta now reads each decoded callsign as the sending station,
  the station called, a station mentioned, or uncertain, and spots only a
  sending station. `DE W1AW DE K1ABC K` spots K1ABC, not W1AW. A `CQ` types
  a `DE <call>` as CQ only when it leads straight into it (`CQ CQ DE`,
  `CQ TEST DE`), not from anywhere in the window. Every CQ/DE call in the
  window is considered, not only the first. A call is decided when its next
  word, a turn end (`K`, `KN`, `BK`, `AR`, `SK`, 5 s with no character) or
  the track's end shows its role, so a spot can arrive one word later; it
  keeps the call's own timestamp. A run of one bare call waits for a
  different word. An input that stalls or fails closes its tracks, which
  settles their last calls. A call followed by a lone `T` spots as `BEACON`
  only when it is on `[spot].allowlist`; other such decodes are withheld as
  `beaconNoEvidence`. An allowlisted call heard only as the station called
  or mentioned is no longer spotted. `decode --json` `TrackMeta` events gain
  `lastCharTs`. See
  [docs/DECISIONS/2026-11-02-man201-callsign-roles.md](docs/DECISIONS/2026-11-02-man201-callsign-roles.md).
- MAN-322: CLI JSON spots gain `mode` and `baud`; the `:7301` stream
  gains `baud` (30 keys) and sends `wpm` as `null` on an RTTY spot. Every
  spot is still CW, so `mode` is `"CW"` and `baud` is `null` on every spot
  today. RTTY spots, once the engine produces them, reach telnet only
  through the new opt-in `[server].rtty_telnet_port` (`telnet_port` stays
  CW-only), and carry `RTTY` and `<baud> BPS` on the telnet and uplink
  line. With that port set, `/metrics` adds
  `manta_listener_up{listener="rtty_telnet"}`. See
  docs/DECISIONS/2026-11-01-man322-rtty-spot-outputs.md.
- MAN-109: add rise from two disjoint power windows alongside the 12 dB EMA rise; keep the 19-hop confirmation and the EMA for drop and SNR.
- MAN-106 first slice: candidates with no finite positive character
  confidence are withheld as `noEvidence`. CLI JSON spots gain
  `emissionState`, based on whether the pattern tier's repetition
  requirement is met. The character confidence multiplier `q` now uses
  the engine-supplied floor-based SNR, with the rail estimate as standalone
  fallback. Confidence remains an uncalibrated score; bench reporting and
  fitted calibration are deferred to the next slice. See
  docs/DECISIONS/2026-10-30-man106-q-snr-input.md.
- MAN-402: looped dah-heavy text keyed at 25-40 WPM (`MO`, `OO`, `0000`,
  `T0M`) now decodes as its own words. The speed tracker read five equal
  dahs of 90-150 ms as dits, so `MO` at 33 WPM printed `H5555...` and `0000`
  at 37.5 WPM printed nothing. When the gaps between those five marks are a
  third of a mark long, the tracker now takes them as dahs. Text made only
  of single-dah characters (`TT`) is unchanged.
- MAN-108: a fading signal keeps one `track_id` through fades of up to
  15 s instead of respawning a new track each time the 5 s hang ran out.
  A track that has decoded goes DORMANT for `reacquire_ms` (10 s) after
  the hang and wakes under the same id with a fresh decoder; the text it
  decodes is unchanged, its spots carry one id, and the validator's
  per-track state (RST, `QRL?`) survives the fade. A track whose signal
  really ends now closes 15 s after the drop instead of 5 s.
- MAN-307: live HPSDR queue losses reset only the affected decode segment.
  Decimation resets its filter and forwards converted gaps, and reconnect
  wrappers preserve inner gaps, including an EOF with a pending gap. Clean
  file replay remains unchanged.
- MAN-265: a transmission that ends at the speed tracker's warm-up
  boundary (e.g. a beacon ID or a single exchange) now reports its
  gap-corrected WPM. The readiness mark's seed was computed before the
  buffered inter-element gaps were replayed, so short transmissions kept
  the mark-only estimate; the seed is replaced after the replay, and
  later live marks keep the same EMA smoothing.
- MAN-234: an input sample that is NaN, infinite or larger than 1e17 in
  magnitude is replaced with silence and counted instead of ending the run
  (exit 101) or silencing it; clean input decodes byte-identically.
- MAN-174: a deferred Beacon candidate on a track that merged into another
  track which closed in the same batch now resolves at the final survivor's
  close instead of being lost; one whose timestamp equals an existing
  spot's goes through normal dedupe; a merge keeps the newest eight pending
  candidates by time.
- MAN-192: the opt-in `hsmm` engine now reseeds its speed hypotheses
  after a committed `Silence` segment even when the keying-present gate
  never re-opens (interference holding it high through the gap), as
  SPEC v2 §4.7 always required, so a transmission resuming at a
  different speed competes with fresh hypotheses instead of decoding
  from the surviving speed alone. `decode.engine` remains `legacy` by
  default; output changes only for `hsmm` runs with such gate-stuck
  gaps.
- MAN-95: default spot validation requires 2, 3 or 5 distinct-message
  repetitions by callsign-pattern rarity. `[spot].validation_level = "minimal"`
  restores flat 2; `--patterns` overrides the independent reference list.
- MAN-190: the opt-in `hsmm` engine's evidence front end now confirms
  mark/space anchors from two actually computed hops instead of a
  forward-looking prediction, closing a missed-anchor race with the
  per-hop speed feedback. Evidence hops are released one hop later
  (`h+1` at constant speed, shared with `edge-legacy`); adaptive input
  can decode differently. The default `legacy` engine is unchanged.

- A band-wide static crash (lightning) no longer starts tracks across the
  band, and running tracks no longer decode it as extra dits; new
  `[detector].crash_filter`, default `"full"` (MAN-312).
- MAN-314: RTTY (two-tone FSK, 170/200/425/450/850 Hz shift) is recognised
  after 20 s and no CW track starts on it or its keying sidebands; open
  tracks on it close (`rtty` close count). `[detector] rtty_filter = false`
  restores the previous behaviour.
- MAN-315: the `legacy` decoder learns each track's own dot, dash and gap
  lengths. Gaps are measured against the sender's dit, and the word
  boundary is the sender's own, so letter gaps up to about 4.5 dits no
  longer split words. Dashes up to 6 dots long are accepted (was 4.5).
- MAN-313: noise-like wideband data and swept carriers start no CW track,
  SSB voice starts far fewer (7 in band against 81 at +30 dB with the
  testkit voice, none spotted), and a track that stops keying closes 10 s after its last
  key-down edge unless a callsign was read. A new track is decoded only
  once it shows CW keying, so its `TrackPromoted` arrives 0.5–1.5 s of
  stream later, with the same `sample_ts`; decoded text and spots are
  unchanged on the golden vectors. `manta decode` on a non-empty input with
  no keyed CW now fails with `no signal found (no keyed CW signal in the
  input)`. `manta_active_tracks` counts only keyed CW tracks.
  `[detector] non_cw_filter = false` restores the previous behaviour.

- Strong signals (about +24 dB SNR or more in 2500 Hz) no longer spawn
  duplicate tracks on adjacent channels that take over their decoder every
  fraction of a second. They retain one continuous track and recover their
  text and frequency (MAN-172). HSMM's VR1/VR2 reported-speed gates remain
  open.

### Added

- MAN-755: `manta decode --without turn-recheck|split-copies` decodes as if
  MAN-612's speed re-estimate after a pause, or MAN-614's disjoint spans for
  split pieces, were absent, to measure them on a recording; the JSON report
  lists the values under `without`. Default decodes are unchanged. See
  [the decision record](docs/DECISIONS/2026-12-23-man755-busy-band-recall-ladder.md).
- MAN-742: `manta decode --weak-report KEY` prints a per-station
  weak-signal report to stderr. For each station in a JSON Lines answer
  key (`call`, `freq_hz`, `start_s`, `wpm`, `snr_db`, optional `end_s` or
  `duration_s`) it says whether a track started within 50 Hz in the
  station's window, whether a decoder ran on it and how many characters
  of the call it copied, then totals each step per 3 dB SNR band. The
  file is decoded a second time with the write-only track trace; stdout
  and the spots are unchanged, so this is not a decoder-output change.
  See
  [docs/DECISIONS/2026-12-23-man742-weak-signal-report.md](docs/DECISIONS/2026-12-23-man742-weak-signal-report.md).
- MAN-673: `[spot] misread_hold` (`MANTA_SPOT_MISREAD_HOLD`) holds back a
  probable misread of a known active call: a call on no known-call list
  (MASTER.SCP, the optional `[spot] active_calls_path` snapshot of calls
  heard in the hour before the run, this node's own canonical spots in the
  last hour), one character from a call active within 100 Hz in the last
  hour, copied in fewer than three separate transmissions with the
  differing character unclear, spots only at `permissive`. Canonical
  outputs omit it; permissive outputs keep it, and its `candidateDecision`
  is `withheld`/`misread` with the active call as `rival`. With the key on,
  `run` and `decode` log a `known calls:` line naming the MASTER.SCP copy
  in use and the active-calls file, with their ages. `scripts/ensemble.py
  paired` grades a base and a candidate setting on the same hours. Off by
  default, so decoder output is unchanged unless set. See
  [the decision record](docs/DECISIONS/2026-12-22-man673-probable-misreads.md).

- MAN-712 adds opt-in `[spot] contest_names` (`MANTA_SPOT_CONTEST_NAMES`) to read prefix-shaped contest names after CQ and split fused CQ from a call. It is off by default; grading against the 9A contest hours is outstanding.
- MAN-734: `manta beacons PATH` reports which NCDXF/IARU beacons an IQ
  recording heard on each beacon band, with the 100 W dash's SNR (2500 Hz)
  and the lowest of the 100, 10, 1 and 0.1 W dashes heard, measured
  narrowband against the noise beside it. It says whether each beacon was
  heard by its decoded call or by a schedule match, calls a band the
  recording does not hold `not covered`, and withholds power steps when the
  recording's clock does not match the beacon schedule. `--json` prints a
  `manta-beacons.v1` object (docs/CLI-JSON.md). Spots, labels and wire
  formats are unchanged; the beacon roster and frequencies now live in one
  table, `manta_spot::ncdxf`.
- MAN-680 (first slice): the agreement stage for an ensemble of decoder
  settings, `manta_spot::Agreement`. It publishes a call one setting spots
  at `permissive`, and at `canonical` when a second setting spots it
  within 150 Hz and 120 s. The dedupe judges every later report of that
  cluster at the frequency its first `canonical` report was judged at,
  while a canonical spot judged there is inside the 600 s window, so the
  cluster publishes `canonical` again only when the dedupe's own rules
  re-spot a report (at least 6 dB louder, a changed spot type, or past
  600 s). Any other report is judged where one of the call's canonical
  spots of the 600 s before it, within 300 Hz of it, was judged, when there
  is one: a spot judged in the report's own 300 Hz dedupe bucket first,
  else the most recent. A spot counts at its own frequency and at the one
  it was judged at, and from the time the dedupe stored for it, so a
  report up to 120 s late still meets every spot live at its own time.
  `scripts/score-against-rbn.py --policy canonical` scores only canonical
  spots. `scripts/ensemble.py gate` judges ensemble reports against RBN
  (every hour must carry the same members), and `scripts/ensemble.py
  run-check` judges a live run from two `/metrics` scrapes (a changed
  start time, a missing drop counter or a missing per-setting CPU series
  fails it). Decoder output is unchanged: the `[ensemble]` table that runs
  the settings in one process is a follow-up.

- MAN-733: `[input] type = "tci"` reads IQ from a radio program's TCI server (ExpertSDR, AetherSDR and others). manta only listens: it sends `iq_samplerate` when `rate_hz` is set, `iq_start` and `iq_stop`, and its spots follow the program's dial.
- MAN-729 (first slice): the engine's offline decode runs an agreement
  ensemble in one process when `PipelineConfig.ensemble` is set: one
  channelizer, one track manager per decoder group, one validator per
  setting, and the agreement stage over their spots. `DecodeReport.ensemble`
  holds each setting's own spots and decoder group. Settings in one group
  refine on one shared retention, each through its own scheduler.
  `scripts/ensemble.py run-check` gains `--baseline`, `--pid` and
  `--json-out`, and `scripts/ensemble.py station-compare` judges the
  station hour under the host's normal load
  (`docs/DECISIONS/2026-12-22-man729-agreement-ensemble.md`).
  The `[ensemble]` table names member profiles (`[decode]`, `[detector]`
  and the `[spot]` tuning keys of another config file). `manta decode
  --config` applies it: a call `agree` settings spotted is `canonical`
  once, a call fewer settings spotted is `permissive`, and the JSON report
  gains an `ensemble` key. `manta config check` prints an `ensemble:`
  line. `manta run` refuses the table until the live path builds the
  ensemble. Without the table every output is unchanged.

- MAN-686: `[input] type = "sdrconnect"` reads IQ from SDRconnect's WebSocket server, tunes the radio and sets the LNA state. After a server restart it waits 1, 2 and 4 s between attempts and then 5 s, less each failed attempt's own connect time, so it reconnects within 30 s when SDRconnect is serving again within 20 s of the loss and completes its handshake within 5 s.
- MAN-684: `[spot] known_call_copies` (`MANTA_SPOT_KNOWN_CALL_COPIES`)
  confirms a strong CQ/DE self-ID of a MASTER.SCP call once that many
  separate transmissions of it (6 dB SNR or more, within 100 Hz and the
  last hour) were copied exactly, whatever its pattern tier; its
  `candidateDecision` carries `"confirmation": "knownCall"`. Off by
  default, so decoder output is unchanged unless set. Not yet graded
  against RBN on live recordings. See
  [the decision record](docs/DECISIONS/2026-12-20-man684-known-call-copies.md).
- MAN-688: Status shows decoder-input clipping, per-band floor history and reported radiod gain settings. Configuration-only doctor reads the running daemon's floor warnings.

- MAN-608: `manta decode --json --key-transitions` adds each track's raw key
  decisions as `KeyTransition` events, timing numbers only, so a track's
  keying can be replayed in a test without the recording. Off by default;
  decoder output is unchanged.
- MAN-642: `manta bench rbn-busts` groups public RBN archive spots by
  skimmer program and reports bust rates. `manta grade --paired --per-node`
  compares manta with each nearby node using the same independent RBN jury.
  See [the RBN comparison runbook](docs/RUNBOOKS/rbn-comparison.md).
- MAN-619: `[decode] tau_hi_decay_ms` (default unset, live: legacy only):
  `E_hi` rail's downward time constant. Unset keeps the symmetric rail and
  a bit-identical decode; setting it makes the keying threshold fall
  slowly after strong keying so adjacent-keying leakage into a key-up
  track stays below the key-down bound (92 -> 0 unkeyed noise characters
  at +150 Hz spacing in the MAN-619 scenes, no measured cost on faded
  copy). The one-channel (93.75 Hz) leak is not cleared and is filed as
  MAN-627. Also adds `scripts/noise-runs.py`, the per-track noise-run
  character counter over `manta decode --json` reports. The shipped
  default stays unset: neither candidate is promoted. See
  [docs/DECISIONS/2026-12-18-man619-noise-run-attribution.md](docs/DECISIONS/2026-12-18-man619-noise-run-attribution.md).
- MAN-610: CLI `--json` spots carry `policyLevel` after `emissionState`,
  `canonical` or `permissive`: the admission level the spot was published
  at. A spot is `canonical`, an exempt single-copy `tentative` spot
  included, unless a rule caps it at `permissive`: W1AW (MAN-635, below),
  a probable misread under `[spot] misread_hold` (MAN-673) or a call fewer
  than `agree` `[ensemble]` settings spotted (MAN-729). The decoded spot
  set is unchanged. First-copy `permissive` spots and the remaining
  per-output policies follow in MAN-624.
- MAN-635: W1AW is admitted at `permissive` only, at every frequency; a
  portable form such as `W1AW/4` is an ordinary call. Canonical outputs
  (telnet live and `sh/dx`, the RBN uplink, live RBN comparison and
  PSKReporter) omit it; CLI output and local WSJT-X keep it, and its
  `candidateDecision` is `withheld`/`w1aw`. `[server].json_spot_policy`
  (`"canonical"` or `"permissive"`, restart-only) sets the lowest level
  the JSON Lines and WebSocket stream carries, live and on resume. It
  defaults to `"canonical"`, so a cqdx node with no key still receives
  canonical spots only. See
  [docs/DECISIONS/2026-12-18-man635-w1aw-permissive-only.md](docs/DECISIONS/2026-12-18-man635-w1aw-permissive-only.md).
- MAN-540: Debian packages for x86-64 and arm64 (`manta-linux-x86_64.deb`,
  `manta-linux-arm64.deb`). `sudo apt install ./<file>` installs
  `/usr/bin/manta`, the systemd service (enabled, not started) and
  `/etc/manta/manta.toml`, which upgrades never replace.
- MAN-546: a telnet client can send `set/dx/filter cq`, `band <list>` and
  `snr <n>` (combinable) to receive only matching spots on its own
  connection, live and from `sh/dx`; `set/dx/filter off` clears it, and
  `SKIMMER/SETT` reports `CQ` for a connection with the CQ filter. The SNR
  is the 500 Hz figure the row prints. See
  [docs/DECISIONS/2026-11-10-man546-telnet-client-filters.md](docs/DECISIONS/2026-11-10-man546-telnet-client-filters.md).
- MAN-533: `GET /status` carries a `sources` array, one row per input
  source with `healthy`, `losses_total`, `last_loss_reason`
  (`no usable samples` or `read failed`) and `last_loss_age_seconds`, and
  `manta status` prints it as a Sources table. `schema_version` stays 1.
  `manta_input_malformed_packets_total{source="kiwi"}` now also counts
  unknown-tag binary frames and text frames from the receiver. See
  [docs/DECISIONS/2026-11-09-man533-no-usable-samples-reconnect.md](docs/DECISIONS/2026-11-09-man533-no-usable-samples-reconnect.md).
- MAN-541: a node running `[rbn_compare]` reads its frequency skew from the
  RBN in ppm. `manta status` (and `GET /status`'s new `rbn_compare` object)
  shows each band's median offset in Hz and skew in ppm with its precision,
  and the `freq_correction_ppm` each config entry should set, which replaces
  the applied value rather than adding to it. A band whose skew stays beyond
  the new `[rbn_compare].skew_warn_ppm` (default 2 ppm, on by default; 0
  turns it off) for 30 minutes adds a `WARN rbn skew` line to `/healthz`;
  the verdict, status code and `manta_healthy` are unchanged. New metrics
  `manta_rbn_compare_freq_offset_median_ppm` and
  `manta_rbn_compare_skew_warning`, and a shipped `MantaRbnSkew` alert. See
  [docs/DECISIONS/2026-11-09-man541-rbn-skew.md](docs/DECISIONS/2026-11-09-man541-rbn-skew.md).
- MAN-543: `[input] bands` accepts `"6m"`, the 50000 to 50100 kHz CW
  segment (one stream at 50050 kHz at 192 kS/s). Set `tuning_range_hz` to
  reach it; the default range stops at 30 MHz. `"all"` adds 6m only when
  `tuning_range_hz` overlaps its segment, so plans on the default range are
  unchanged. An `"all"` entry whose range already reached 50 MHz now also
  plans 6m, and refuses a bare centre inside 6m such as `"50050"` as a
  repeat. See
  [docs/DECISIONS/2026-11-08-man543-6m-band.md](docs/DECISIONS/2026-11-08-man543-6m-band.md).
- MAN-539: a SoapySDR release archive for 64-bit Raspberry Pi OS
  (`manta-linux-arm64-soapy.tar.gz`, built and verified on Debian bookworm),
  and SoapySDR with the RTL-SDR, Airspy and HackRF modules in the Docker
  image on every platform. `manta devices` on a build without SoapySDR names
  both archives.
- MAN-493: the three remaining oracle-bypass experiments for
  `manta oracle --funnel`. `--funnel-bypass known-timing` seeds the bypass
  decoder at the truth speed, forcing the `usableTiming` stage (unavailable
  `noRbnWpm`/`hsmmEngine` without a truth speed or on the hsmm engine);
  `known-transitions` and `known-transcript` take synthetic keying truth
  through the engine API (`run_synthetic_bypass`, the
  `loss_funnel_synthetic` example) and stay off the CLI. No production
  decode path changes.


- MAN-485: `[input].digital_modes = ["FT8", "FT4"]` enables FT8/FT4 CQ
  skimming from covered IQ windows in builds with `--features ftx`.
  Spots publish on the JSON stream as `mode` `"FT8"`/`"FT4"`, with
  `dxGrid` from the CQ and the UTC slot timestamp. Startup lines report
  attempted and skipped windows; the four `manta_ftx_` metric families
  appear only for attempted windows. CW decoder output is unchanged.

- MAN-495: `manta doctor` now observes the input-conditioning chain. Every
  stage not set to `apply` runs as `observe` in doctor's own run (an `off`
  stage included, so diagnostics exist on a default config; an `apply`
  stage stays applied), `doctor --json` gains an `inputConditioning`
  object (always present when a receiver ran, absent in checks-only
  output) in decode's shape plus the doctor-only
  `dc.overChannelNoiseDb`, measured against the median channel noise
  floor over the first second of input, and the text report prints one
  canonical `input:` line per finding before `verdict:` -- a DC offset
  from +6 dB over the channel noise upward, a short impulse, or a paused
  impulse stage. A clean receiver prints no new line. The IQ-imbalance
  surface (`iq` object, mirror line, `--iq-tone-hz`) lands with MAN-494's
  IQ stage. See
  docs/DECISIONS/2026-11-03-man203-reversible-input-conditioning.md.
- MAN-496: the `[input]` conditioning keys `dc_block` and
  `impulse_suppress` (each `off`, `observe` or `apply`, default `off`,
  restart-only), turning MAN-203's input-conditioning stages on for
  `decode`, `run` and `soak`, with per-input settings for multiple receivers.
  `run` publishes `manta_input_conditioned_samples_total` by source, stage
  and mark, starting at zero for configured modes and summed across reconnects.
  `decode --json` gains an `inputConditioning` object (omitted
  when every stage is `off`) with exact per-stage counts and the bounded
  span log; `manta config` prints a set stage in the input summary. See
  docs/DECISIONS/2026-11-03-man203-reversible-input-conditioning.md.
- MAN-142: two opt-in spot outputs. `[pskreporter]` (`enabled = true`, off
  by default) reports validated CQ and beacon spots (`spot_types = "all"`
  for every type) to PSKReporter's public map at
  `report.pskreporter.info:4739` as IPFIX over UDP, each call at most once
  per band every 5 minutes, in at most one datagram every 5 minutes. It
  needs `[server]` with a grid, and a file replay reports only to a loopback
  host. `[[wsjtx_output]]` sends every validated spot to a LAN address
  (unicast, broadcast or multicast) as WSJT-X `Heartbeat`, `Status`,
  `Decode` and `Close` messages, one instance per band (`manta-20m`), with
  `Off air` set on a file replay. `[[wsjtx_relay]]` now ignores datagrams
  from manta's own output (`manta_relay_dropped_total{reason="own_output"}`).
  With `[server]`, `/metrics` gains `manta_pskreporter_reports_total`,
  `manta_pskreporter_datagrams_total`, `manta_pskreporter_dropped_total`,
  `manta_wsjtx_output_spots_total`, `manta_wsjtx_output_datagrams_total`
  and `manta_wsjtx_output_dropped_total`. Spots are unchanged. Tested
  against fake local listeners; a live PSKReporter report and a real
  logger are still to be checked. See
  [docs/GUIDES/pskreporter-and-lan-loggers.md](docs/GUIDES/pskreporter-and-lan-loggers.md).
- MAN-200: `[spot] repetition_fusion` (default `false`). When on, damaged
  copies of one station's CQ/DE/UP self-ID, such as `W1AV`, `W1EW` and
  `M1AW`, can together confirm `W1AW`. Live-state `candidateDecision`
  records gain `confirmation` (`exactRepeat`, `fused` or `null`). With the
  key off, decoder output is unchanged.
- MAN-207: each validator keeps a bounded, local observation record of why
  each callsign candidate was or was not spotted (`manta_spot::observation`):
  counters by default, opt-in records with evidence links and append-only
  revisions. `manta decode FILE --observations PATH` writes it as JSON Lines
  (`manta-observations.v1`, docs/OBSERVATIONS.md), and `--observation-text`
  adds each word's characters. Each record carries the call's MAN-201 role
  and turn, and a call heard only as the station being called is recorded
  as `notCandidate`. `/metrics` gains
  `manta_candidate_decisions_total{decision,reason}` and
  `manta_call_occurrences_not_candidate_total{role}`. Spots, `decode`'s
  stdout and every wire format are unchanged. See
  [docs/DECISIONS/2026-11-03-man207-observation-record.md](docs/DECISIONS/2026-11-03-man207-observation-record.md).
- MAN-198 first slice: `manta oracle --funnel PATH` runs the recording
  once more through the production pipeline and writes a stage-attributed
  loss funnel (JSON Lines): a header, one `lossFunnel` record per RBN
  episode charged to exactly one earliest failed stage (or none when
  delivered), and a `lossFunnelSummary` with candidate, confirmed and
  leased track births kept apart. Diagnostic only: the oracle's stdout and
  `--jsonl` are unchanged. `--funnel-bypass known-frequency` adds the
  known-frequency oracle-bypass experiment after the production summary,
  flagged `oracleAssisted`: an upper bound, never a score. See
  docs/DECISIONS/2026-11-03-man198-loss-funnel.md.
- MAN-141: `spectrum_udp` in an `[input]`/`[[input]]` sends that receiver's
  power spectrum to N1MM+'s Spectrum Display (UDP 13064), as CW Skimmer's
  "Send Spectrum via UDP" does: an XML `<Spectrum>` datagram about 3 times
  a second, each the mean of 125 channelizer hops over the passband in
  93.75 Hz bins. `spectrum_name` sets the source name N1MM+ lists (default
  `manta <input name>`). `manta run` only; with `[server]`, `/metrics` gains
  `manta_spectrum_datagrams_total` and `manta_spectrum_dropped_total`. Spots
  are unchanged. Tested against a fake N1MM+ listener; a real N1MM+ render
  is still to be checked. See
  [docs/GUIDES/n1mm-spectrum.md](docs/GUIDES/n1mm-spectrum.md).
- MAN-97: `manta grade --paired` compares one node's spots with a
  co-located reference skimmer both ways and prints recall, the reports
  manta missed and its candidate false spots, as text or one JSON object
  (`--json`), over `--passband-khz` and an optional `--start`/`--end`. The
  reference is a skimmer's saved `DX de` telnet output (`--reference`, for
  example CW Skimmer Server's) or RBN CSVs with `--spotter`. `--reference`
  also works for the one-way table. See
  `docs/RUNBOOKS/rbn-comparison.md`.
- MAN-202: Rust API: `IqSource::take_unknown_gap()` and
  `manta_input::ReadContinuity`; wrappers must forward the new hook. See
  docs/DECISIONS/2026-11-01-man202-unknown-length-input-gaps.md.
- MAN-308: `[input].auto_attenuation` (default `false`) lets manta set a
  protocol-2 openHPSDR radio's ADC0 step attenuator: 2 s of reported ADC
  overload adds 6 dB (up to 30 dB) and 10 minutes without removes 6 dB.
  Each change is logged, and `/metrics` gains `manta_input_attenuation_db`
  and `manta_input_attenuation_changes_total`.
- MAN-309: `manta run --record-iq PATH` (or `record_iq` in each `[input]`/
  `[[input]]`) records the IQ it decodes, from any input, to a little-endian cf32 file plus `PATH.meta.jsonl` (rate,
  centre, start time, source passband and guards, input gaps). `decode`
  and `run --source PATH --source-iq` replay it to the same output on every
  run, and both reproduce its input gaps: `decode` now closes its tracks
  at each gap and continues on a fresh segment timed after the missing
  samples. Both commands also read headerless cf32/ci16 files with
  `--iq-format` and `--sample-rate-hz` (or `[input] iq_format`/
  `sample_rate_hz`). Decoder output for existing gap-free WAV inputs is
  unchanged; only sources that report gaps gain the segmented behaviour,
  and a recording of rig audio keeps its analytic guard under `decode`. See
  [docs/GUIDES/iq-recording.md](docs/GUIDES/iq-recording.md).
- MAN-307: several HPSDR inputs can share one radio, with one independently
  tuned receiver per band, capacity probing for HL2, and an optional
  `receivers` declaration for other gateware. Each radio reconnects as a
  group. Bounded per-receiver queues report exact discarded samples through
  `manta_input_queue_dropped_samples_total`. A shared radio speaks protocol 1
  (its entries' `protocol` must match, and `"2"` is refused); a radio with
  one entry keeps MAN-305's protocol choice.
- Rust API: `manta_input::hpsdr::probe_receiver_capacity`, radio session
  retirement/timing handles, and `InputHealthCounters::queue_dropped_samples`.
  Exhaustive `manta_server::metrics::InputHealth` literals must initialize the
  new `queue_dropped_samples` field or use `Default`.
- MAN-305: protocol-2 openHPSDR radios (ANAN-class: Hermes, Angelia,
  Orion, Orion II, Saturn/G2) as inputs, alongside protocol 1 (Hermes-Lite
  2). `--hpsdr-protocol auto|1|2`, `[input] protocol` (`"auto"`, `"1"`,
  `"2"` or the integers 1 and 2) and `MANTA_INPUT_PROTOCOL` choose it; the
  default `auto` sends one directed discovery probe to the configured host
  (never a broadcast), uses protocol 2 when the radio answers as protocol 2
  and protocol 1 otherwise, and prints which on every open. `manta config
  check` prints `protocol=`. A protocol-2 radio sends IQ from port + 11
  (1035 by default), so the host firewall must allow inbound UDP from it;
  see docs/CONFIG.md. Its `manta_input_dropped_packets_total{source="hpsdr"}`
  counts datagrams proven lost by sequence number.
- MAN-305: `IqSource::take_missing_samples()`, a defaulted hook through
  which a source reports samples lost before a read and spliced over.
  `listen` advances its sample clock by that many samples without closing
  tracks, so spot timestamps stay true across a short loss. Wrappers must
  forward it, as they forward `take_discontinuity()`.
- MAN-310: `[input].bands` (`"all"`, band names or centre frequencies in
  kHz) plans a receiver's streams from the standard CW segments, 160
  through 10 m with 60 m and the NCDXF beacons. `tuning_range_hz` drops
  bands the receiver cannot tune, and a band wider than one stream is
  split, each stream starting tracks only on its own side of the split.
  Several KiwiSDR sessions to one receiver now open side by side. See
  [docs/DECISIONS/2026-10-17-man310-band-plan.md](docs/DECISIONS/2026-10-17-man310-band-plan.md).

- MAN-108: `[detector] reacquire_ms` (default `10000`), how long after
  `hang_ms` a decoded track keeps its identity waiting for its signal to
  return. `0` restores the previous close at `hang_ms`.
- MAN-13: one `manta run` decodes several receivers into one spot output.
  Write `[[input]]` once per receiver (each with a `name`); every input
  decodes on its own thread into one shared validator, so a station two
  receivers hear is spotted once. `calibrate`, `doctor`, `soak` and `check`
  take `--input NAME`; `decode` needs `--freq-correction-ppm` when the
  entries' corrections differ. With several inputs `/healthz` stays `ok`
  while one input is healthy. Single-input runs are unchanged.
- MAN-272: each spot carries its track's latest RST (`5NN` read as `599`)
  and whether it sent `QRL?`, as CW Skimmer's band map shows. JSON spots
  gain `rst` (string or `null`) and `qrlQuery` (boolean), `run --json` and
  `decode --json` spot objects gain `rst`/`qrlQuery`, and the `SPOT:` line
  ends with ` rst=599` and ` QRL?` when present. Telnet and the RBN uplink
  are unchanged. A track merge does not carry the losing track's values.
- `manta-linux-x86_64-soapy.tar.gz`, a release archive whose binary has
  SoapySDR input (`--soapy-driver`, for RTL-SDR, Airspy, SDRplay and
  HackRF) for Ubuntu 24.04 x86_64, so those receivers no longer need a
  build from source. It needs `libsoapysdr0.8` and the receiver's SoapySDR
  module installed; see README's "SoapySDR on Linux x86_64". `manta
  devices` on a binary without Soapy now names this archive (MAN-82).
- JSON/WebSocket spot clients now receive a `hello` first, with schema and session
  identity. Spots and grades carry `seq`; WebSocket `?session=&since=` resumes
  from their shared history bounded by `history_minutes`. New
  `manta_json_stream_resumes_total`, `manta_json_stream_replay_abandoned_total`
  and `manta_json_stream_history_truncated_total` metrics report replay outcomes
  and loss. Consumers must skip hello records (MAN-137).

- MAN-235: `manta doctor --strict` exits 3 when no check failed but the
  verdict is not `DECODING`; without it every verdict still exits 0.
- MAN-234: a `badSamples` field in `decode --json` and `doctor --json` and
  a `bad_samples` field in `calibrate --json` (omitted when 0); a
  `warning: … bad sample(s) …` stderr line from `decode`, `calibrate` and
  `run`/`listen` (at the first bad sample, plus a total at the end if more
  followed); an `input: N bad sample(s) … replaced with silence` line in
  the `doctor` and `soak` reports; and the
  `manta_input_bad_samples_total{source}` counter, at 0 from startup with
  a `[server]` table.
- MAN-315: a `TimingUpdate` event per track (each class's mean, variance
  and count, in dits), a top-level `timing` object in `decode --json`, and
  `manta decode --timing` for a `timing (dits, mean ± sd): …` stderr line.

- `manta completions <shell>` prints a tab-completion script for bash, zsh,
  fish, PowerShell or elvish; `manta man-pages --out <dir>` writes `manta.1`
  and one page per command, and every release archive carries them in
  `man/man1` (MAN-133).
- `manta_static_crashes_total` metric; `[detector].crash_filter`
  (`full`/`starts-only`/`off`) (MAN-312).
- `[detector] rtty_filter`/`rtty_dwell_ms`; `manta_rtty_signals{band}`
  gauge; `rtty` array in `decode --json` and, when RTTY was marked, an
  `rtty:` line in plain `decode`; `RTTY marked`/`RTTY cleared` log lines in
  `run` (MAN-314).
- A live-state stream for dashboards, off unless `[server].live_port` is
  set (`live_bind_addr` defaults to `127.0.0.1`): `bandState` (per-band
  noise floor, occupancy and decoding tracks, every second), `trackState`
  (each track's frequency, speed, SNR, decoded text and candidate calls),
  `candidateDecision` (every validation decision with its reason, and the
  spot's `id` when spotted) and `trackClosed` records, as JSON Lines or
  WebSocket frames on their own port. `/metrics` gains
  `manta_live_clients_connected`, `manta_live_records_total{kind}`,
  `manta_live_records_dropped_total{reason}` and
  `manta_listener_up{listener="live"}` when it is on. Spot output is
  unchanged. See `docs/LIVE-STATE.md` (MAN-324).
- `[detector] non_cw_filter` (default `true`) and `unkeyed_close_ms`
  (default 10000, at least 1000), also as `MANTA_DETECTOR_NON_CW_FILTER`/
  `MANTA_DETECTOR_UNKEYED_CLOSE_MS`; a `NOT_CW` verdict and a
  `detectorConfirmations` count in `manta doctor --json` for a band with
  signals but no keyed CW (MAN-313).
- A Grafana dashboard (spot rate, active tracks, source health, per-target
  uplink status) and Prometheus alert rules (node down, node unhealthy, no
  spots for 30 minutes, uplink target down or flapping) for a node's
  `/metrics`, with promtool tests. See `docs/RUNBOOKS/monitoring.md`
  (MAN-129).
- MAN-140: `--ka9q-group` / `[input] type = "ka9q"` reads one ka9q-radio
  (radiod) IQ channel over RTP multicast; see docs/GUIDES/ka9q-radio.md
- `manta decode`, `manta oracle` and `run`/`check --source-iq` read 24- and
  32-bit integer IQ WAVs (plain PCM, WAVE_FORMAT_EXTENSIBLE, and 24-bit
  samples in 4-byte containers), alongside 32-bit float and 16-bit integer
  (MAN-119).

- Prebuilt archives for Linux (x86-64, arm64), macOS (x86-64, arm64) and
  Windows (x86-64) on each GitHub Release, with `SHA256SUMS` and a
  build-provenance attestation (MAN-298).
- `manta health` asks a running daemon's `/healthz` and exits 0 when it
  reports healthy, 1 otherwise, reading the metrics port from the same config
  and `MANTA_*` overrides as `run` (MAN-81).
- The Docker image runs the daemon from a config mounted at
  `/etc/manta/manta.toml` (or `MANTA_CONFIG`) when started with no arguments,
  instead of printing `--help`, and carries a `HEALTHCHECK` that runs
  `manta health`. Arguments still run `manta <arguments>` unchanged (MAN-81).
- A `linux/arm/v7` Docker image for 32-bit Raspberry Pi OS, alongside
  `linux/amd64` and `linux/arm64` (MAN-81).
- `manta calibrate` measures the receiver's frequency error against a WWV,
  WWVH, BPM, RWM or NCDXF beacon carrier and, after confirmation, saves
  `freq_correction_ppm` to `[input]` in the config file (MAN-127).
- `manta doctor` checks the whole setup before its signal check: the config
  (`manta run`'s example-callsign and dial-frequency refusals), the audio
  library and sound-card inputs, that each `[server]` port is free, the
  clock against an NTP server (and, on Linux, the kernel's NTP sync), and
  that each enabled `[[rbn_uplink]]` target accepts a connection. Each
  check prints `PASS`, `WARN`, `FAIL` or `SKIP`, every problem with a
  `fix:` line, followed by a summary naming each failed and warned check
  (MAN-126). See `docs/RUNBOOKS/setup-checks.md`.
- `manta doctor --ntp-server HOST[:PORT]` names the clock check's server
  (default `pool.ntp.org`).
- `manta doctor --json` adds `checks` and `checks_status`; every existing
  key is unchanged.
- `manta doctor` exits 1 when any check fails. Scripts may now see exit 1
  for a held port, an unreachable uplink, a clock 60 s or more off, the
  example callsign, or a missing dial frequency with `[server]`. The signal
  verdict still does not change the exit code.
- Operator guides for [running an RBN node](docs/GUIDES/rbn-node.md),
  [KiwiSDR etiquette](docs/GUIDES/kiwisdr.md), and
  [Raspberry Pi installation and service setup](docs/GUIDES/raspberry-pi.md) (MAN-148).
- `manta run` takes `-v`/`-vv` and `-q`/`-qq`/`-qqq` and
  `--log-level <LEVEL>`, each shorthand for `RUST_LOG=<level>` that
  overrides it, and `--log-format json`, which writes every stderr log line
  as one JSON object for a log aggregator (MAN-124).
- Contributor setup and review guidance, bug and hardware report templates,
  feature requests, and a MAN-linked pull request template (MAN-151).
- `manta decode --center-freq-hz HZ` sets the recording's RF centre
  frequency, overriding its `<name>.json` sidecar. Without the flag, a
  recording with no sidecar (or a sidecar whose `center_freq_hz` is not
  positive) gets a warning that its frequencies are baseband offsets,
  and is decoded at a 0.0 centre (MAN-131).
- Live comparison with the Reverse Beacon Network (MAN-301). With a new
  `[rbn_compare]` table enabled, a `[server]` daemon reads RBN's public CW
  telnet feed and grades each spot, once a window around its time closes
  (`window_secs`, default 180 s), as `match`, `disagree`, `elsewhere`,
  `none` or `unknown`. Each grade is a `spotGrade` record on the `:7301`
  JSON stream, referencing the spot's `id`, and is counted in new
  `manta_rbn_compare_*` metric families: per-band grade counts over the
  last hour and the per-band median frequency offset from RBN. manta only
  reads the feed: it sends its login callsign and nothing else. The table
  is off by default; without it the JSON stream and `/metrics` are
  unchanged and no connection is made. Spots themselves do not change.
  See `docs/RUNBOOKS/rbn-comparison.md`.
- `manta run --rbn-compare` turns comparison on for one run, and
  `--rbn-spotter CALL` (repeatable) grades against only that RBN skimmer,
  for example a co-located one.
- `manta grade` grades a recorded node's spot log (`field-node.py
  record-spots`'s `spots-*.jsonl`) against RBN daily-archive CSVs with the
  daemon's grading code, printing a per-band summary or, with `--json`,
  the same `spotGrade` records the live stream carries.
- `scripts/score-against-rbn.py --node-log` replays a node's spot log
  through `manta grade`, unzipping RBN's archive first; `--spotter K5TR`
  restricts it to one skimmer as before.
- `manta doctor` checks that `[rbn_compare]`'s feed accepts a TCP
  connection (`rbn compare feed`), sending nothing on it.
- `field-node.py record-spots` writes grade lines to
  `grades-<UTC day>.jsonl`, and `shadow-compare.py` skips grade lines
  instead of counting them as spots.

### Changed

- MAN-662: README adds a one-line source install, Raspberry Pi and unsigned
  macOS download instructions, and a supported-receivers hardware status
  table. 32-bit Raspberry Pi OS is not supported, though the `linux/arm/v7`
  image is still built.

- MAN-528: release binaries are built with `lto = "fat"` and
  `codegen-units = 1`, about 32% smaller (25,486,488 to 17,229,944 bytes on
  x86_64 Linux), with byte-identical decode output and no measurable speed
  change on x86_64. A Pi 4 has not been measured. `panic` stays `unwind`.
  A clean release build uses about 23% more CPU and its final link needs
  about 1.5 GB. See
  [docs/DECISIONS/2026-11-10-man528-release-profile.md](docs/DECISIONS/2026-11-10-man528-release-profile.md).

- MAN-536: `[spot].refresh_lists` downloads cty.dat and MASTER.SCP over
  HTTPS by default. `cty_url` and `scp_url` default to `https://` URLs,
  verified against the CA roots built into manta. `http://` stays accepted
  for local mirrors. Allow outbound TCP port 443 instead of 80. See
  [docs/DECISIONS/2026-11-09-man536-https-list-downloads.md](docs/DECISIONS/2026-11-09-man536-https-list-downloads.md).
- MAN-539: the Docker image is built with `--features soapy`, so its
  `--version` lists `features: soapy` and it installs `libsoapysdr0.8` and
  three device modules.
- MAN-139: **breaking for scripts that parse `--json`.**
  `manta decode --json`, `manta run --json`/`listen --json` and
  `manta doctor --json` name fields as the JSON spot stream does:
  camelCase, with the stream's names for shared concepts. `freq_hz` is
  `frequency`. The SNR is `snr` on events and spots (it was `snr_2500_db`
  and `snr_db`) and `snrMin`/`snrMedian`/`snrMax` in doctor, still
  2500 Hz-referenced. A spot's `callsign` is
  `dxCall` and its `confidence` is `decodeConfidence`. `track_id`,
  `sample_ts`, `spot_type` and the other snake_case keys are camelCase. A
  glyph is its character or prosign token (`"A"`, `"<AR>"`) instead of
  `{"Char":"A"}`; `closure` is `signalEnded` or `bookkeeping` beside
  `survivorTrackId`; `spotType` is `cq`, `de`, `beacon` or `unknown`.
  doctor's `duration` is `durationS`, a number of seconds; its verdict and
  check statuses use the text report's spelling (`WEAK_NO_DECODE`, `PASS`);
  `checks_status` is `checksStatus`. Event names and the `{"spot": …}`
  wrapper are unchanged. Every field, and the old names, are in
  `docs/CLI-JSON.md`; the scripts under `scripts/` read the new names, and
  `examples/replay_spots.rs` needs a report regenerated with this build.
  The JSON spot stream (`source` is still `"skimmer"`), the live-state
  stream, telnet and the RBN uplink are unchanged.
- MAN-249: `manta oracle --spotter` has no default and must name the
  reference skimmer's callsign; without it `oracle` exits 2 with a usage
  error.
- MAN-319: a live `[[rbn_uplink]]` (`dry_run = false`) also needs
  `[server].operator_grid` set to a 6-character Maidenhead locator (e.g.
  `"FN03ab"`). `config check`, `run`, `doctor` and a SIGHUP reload refuse a
  live uplink without one, naming the target and the key to set; dry-run
  uplinks (the default) are unchanged. A 4-character grid is refused too.
  `[server]` needs a restart, so a SIGHUP reload goes live only if the
  daemon started with the grid. The registration/settings exchange itself
  stays blocked on MAN-90's Aggregator→RBN capture (claims C8–C11).
- IQ WAV input streams from disk: `manta decode`'s memory no longer grows
  with the recording's length (a 1 GB recording decodes in under 20 MiB), and
  `run --loop` re-opens a recording without re-reading it. A WAV whose data
  chunk is shorter than its header declares fails when the read reaches the
  gap, naming the file (MAN-119).


- MAN-180: the `--soapy-gain` help, the `manta config init` scaffold,
  `docs/CONFIG.md` and the README warn that on an SDRplay a higher value
  means more attenuation, not more gain, and that `0` is the most sensitive
  setting. How manta applies the gain is unchanged.
- HPSDR network-radio input and its hardware-free tests are included in
  every build. The `hpsdr` Cargo feature remains an accepted no-op for
  compatibility; SoapySDR still needs `--features soapy` (MAN-239).
- MAN-254: `manta soak --help` says the run lasts the full `--duration`
  even when a `--source` recording ends sooner, instead of repeating
  `run`'s promise that a replay finishes early. Soak's behaviour is unchanged.
- MAN-235: a `manta doctor` run shorter than 60 s that reads
  `WEAK_NO_DECODE` adds a `hint:` line suggesting `--duration 60`.
- The in-repo `wiki/` is the project's canonical wiki. GitHub's Wiki tab
  is not used; disabling it remains an owner step. The wiki's stale
  `verified` stamps and `manifest.json` are refreshed and CI-pinned (MAN-152).

- `sh/dx` history now retains every spot heard in the last
  `[server].history_minutes` minutes (default 30; at least the 50 newest,
  at most 10,000). `manta_spots_history_truncated_total` counts spots the
  ceiling drops early (MAN-93). Bare `sh/dx` still shows the last 10;
  loggers can request `sh/dx 30m`.
- Command output reads as finished text rather than debug prints (MAN-270).
  Human reports use shared units: frequencies as `14012.3 kHz`, SNR as
  integer `dB`, speed as integer `WPM`, confidence to two decimals, and spot
  types as `CQ`/`DE`/`BEACON`/`unknown`; for example
  `SPOT: W1AW (CQ) 14000.8 kHz 29 dB 20 WPM conf=0.79`. An application error
  is one escaped `error: ...` line on stderr instead of Rust's `Error:` chain
  (still exit 1). `decode` prints its summary on stderr, `soak` and `doctor`
  print plain reports, and `run`'s startup banner shows
  `dial_frequency=14060.0 kHz`. JSON output, the RBN wire format and decoder
  output are unchanged. See
  [docs/DECISIONS/2026-10-10-man270-cli-output-style.md](docs/DECISIONS/2026-10-10-man270-cli-output-style.md).
- `manta doctor` no longer prints `note: doctor does not start the spot
  servers; ignoring [server]`: it checks `[server]`'s ports instead, still
  starting no server.
- A receiver that `manta doctor` cannot open is a named `FAIL  receiver:`
  line with a fix rather than an `Error:` chain (still exit 1). With
  `--json`, doctor then prints an object holding only `checks` and
  `checks_status` instead of nothing.
- JSON spots' `deGrid`/`deLat`/`deLon` are the operator's configured
  station position (`[server].operator_grid`, or the new `operator_lat`/
  `operator_lon`), and `null` when none is configured, instead of the
  station's country centroid from `cty.dat` (MAN-138). Decoder output is
  unchanged.
- `manta --version` (and `-V`) names the exact build: crate version, git
  commit and compiled-in features, for example
  `manta 0.1.0 (git 1a2b3c4d5e6f; features: hpsdr)` (MAN-83).
- The JSON spot stream's `decoderVersion` carries the git commit as SemVer
  build metadata, for example `manta-0.1.0+1a2b3c4d5e6f`, instead of
  `manta-0.1.0` for every build (MAN-83). Decoder output is unchanged.
- `manta run` prints decoded text on stderr, one labelled line per track,
  instead of interleaving every track's characters on stdout. `SPOT:` lines
  move from stderr to stdout. With a `[server]` table decoded text is off
  unless `--decoded-text` is given (MAN-123). Decoder output is unchanged.

### Fixed

- MAN-604: the `linux/arm/v7` Docker image builds again. Its build failed
  with `revspec 'f8a4d16d...' not found` for coppa-dsp, because cargo's
  32-bit libgit2 could not list a git dependency's pack directory under
  QEMU. The coppa pin is unchanged and is on coppa main. A new `sources`
  stage vendors the dependencies on the build host's own platform, and each
  platform's builder builds offline from them. A local `docker build` now
  needs BuildKit: the default since Docker Engine 23.0, or
  `DOCKER_BUILDKIT=1` on an older engine. See
  [docs/DECISIONS/2026-12-15-man604-armv7-image-vendored-sources.md](docs/DECISIONS/2026-12-15-man604-armv7-image-vendored-sources.md).
- MAN-600: a KiwiSDR slower than 250 ms to answer the WebSocket upgrade no
  longer stops `manta run` with `Interrupted handshake (WouldBlock)`. Each
  read during the upgrade now waits up to 10 s, as the rest of the
  handshake does.
- MAN-538: a telnet client, RBN uplink target, skimmer relay or RBN feed
  that sends a valid multi-byte UTF-8 character split across two reads is
  no longer disconnected with `line contains invalid UTF-8`; invalid bytes
  still are. List-cache writes under `[spot].list_cache_dir` go through a
  fresh, randomly named temporary created exclusively, so a file or symlink
  planted at a guessed temporary name is never followed or overwritten.
  `Debug` output of a parsed `[input]` reads `password: <redacted>`. See
  docs/DECISIONS/2026-11-10-man538-cache-temp-debug-redaction-utf8-carry.md.
- MAN-530: a live audio input whose decode thread falls behind no longer
  loses samples silently. Every frame the 8192-frame (~170 ms) capture ring
  rejects is counted in `manta_input_queue_dropped_samples_total`, and each
  contiguous run of rejected frames in `manta_input_gaps_detected_total`
  (`source="audio"`, or the `[[input]]` name; the packet and malformed
  families read 0). A warning names the device, at most once per 60 s.
  `manta doctor` prints an `input:` line, and its JSON gains
  `queueDroppedSamples` and `inputGapsDetected`, when its own run lost
  input. The engine receives the hole at the exact sample where it falls:
  a hole shorter than 0.5 s advances the sample clock and invalidates
  continuity-dependent decode state, and a longer one starts a new
  segment, so audio is never spliced across it. coppa stays pinned at
  `f8a4d16d`. File input is unchanged. See
  docs/DECISIONS/2026-11-09-man530-audio-ring-overrun-visibility.md.
- MAN-537: the published Docker image names its release commit. Its
  `manta --version`, the JSON stream's `decoderVersion` and `/metrics`
  `manta_build_info` used to read `unknown`, because the build context has
  no `.git`; the release workflow now passes the commit as the
  `MANTA_GIT_SHA` build-arg and checks the arm64 image reports it before
  the push. Both base images are pinned by tag and digest, and Dependabot
  opens a PR when either moves. A local `docker build` still reports
  `unknown` unless given `--build-arg MANTA_GIT_SHA=...`.
- MAN-533: a live input that keeps its connection open but sends nothing
  usable (a KiwiSDR sending only unknown-tag frames, pings or one-sample
  `SND` frames, an HPSDR radio sending only malformed datagrams) no longer
  holds the decode forever while the source reads healthy. After 30 s of
  reading with no usable sample manta logs
  `source <name> lost: ... no usable samples ...`, reconnects on the usual
  backoff, and `manta_source_health` drops to 0, so `MantaInputDown` fires.
  See [docs/DECISIONS/2026-11-09-man533-no-usable-samples-reconnect.md](docs/DECISIONS/2026-11-09-man533-no-usable-samples-reconnect.md).
- MAN-489: every live input (Kiwi, both HPSDR protocols, grouped HPSDR,
  audio, SoapySDR; ka9q already did) now reports a stopped stream through
  `take_stalled` within 4.5 s of its last sample (SoapySDR within 1 s),
  before its own loss/reconnect bound, so a held call's spot is emitted
  without waiting out the stall bound or a reconnect and the same stream
  keeps reading and spots again after it resumes. A Kiwi peer that keeps
  pinging while sending no IQ can no longer hide the outage forever, two
  DDCs on one HPSDR radio each get the report, a grouped member's soft
  stall no longer retires its whole radio generation, and audio resumes
  on the same device instead of reopening. Hard failure bounds and
  reconnect policy are unchanged. See
  docs/DECISIONS/2026-11-04-man489-live-source-stall-settlement.md.
- MAN-497: dropping a lone protocol-1 HPSDR receiver sends the stop command
  twice, as protocol 2 does, so one lost UDP datagram no longer leaves the
  radio streaming and refused as in use on rediscovery. Decoder output is
  unchanged.

- MAN-407: after a ka9q-radio input reconnects, spot timestamps are no
  longer stamped late when the reopen thread stalls before it drains the
  data socket. The startup stash now stamps each packet with the last
  instant it saw the socket empty, not the instant it read the packet, so
  the outage ends no later than the first replayed packet's arrival. A
  400 ms stall had moved every later spot about 400 ms late. The stamp can
  now read early instead: by up to the stall when the stream starts inside
  it or the stash evicts its backlog. See
  docs/DECISIONS/2026-11-03-man407-ka9q-stash-stamps-a-lower-bound-on-arrival.md.
- MAN-202: with a SoapySDR input, a driver overflow no longer decodes the
  dropped span as Morse timing. A wrong character (for example `K` read as
  `T`) becomes a dropped character, and the word the overflow cut ends
  there. Spot timestamps after an overflow are still early by the lost
  time. File decodes cannot report such a gap, so this is not a
  `### Decoder output` change under the rule above. See
  docs/DECISIONS/2026-11-01-man202-unknown-length-input-gaps.md.
- MAN-413: configs now reject duplicate `[[input]]` entry names even when
  an earlier entry's `bands` expand into labelled streams such as
  `x-60m-1` and `x-60m-2`. The error names the duplicate base name, avoiding
  ambiguous `--input` selection and calibration saves to the wrong receiver.
- MAN-343: `manta grade` reads each `--spots`/`--rbn` file once, however it
  is named (directly and through its directory, with `./` or `..`, or
  through a symlink). Before, a file named twice was graded twice, and a
  partly duplicated RBN archive could move the modal frequency or median
  WPM and flip a grade. A hard link is still a different file.
- MAN-423: with a protocol-2 openHPSDR radio, decodes from just before a
  lost datagram run are no longer stamped late by the lost samples (up to
  ~11,900 samples, 62 ms, for 50 datagrams at 192 kS/s); only events at or
  after the loss carry it, on both single- and multi-input runs and during
  startup calibration. A protocol-2 receiver that sat unread while another
  input opened, long enough for its socket buffer to overflow, now counts
  the overflow as dropped datagrams and moves its clock by them, instead of
  reading it as a radio restart of zero length that left later spots early
  by the dropped span.
- MAN-285: `manta status --json` now prints every field the daemon served,
  including fields newer than this build, with object keys in alphabetical
  order. The human-readable `manta status` summary and exit codes are unchanged.
- `ReconnectingSource`, `DecimatingSource` and `manta doctor`'s
  `SampleBoundedSource` now forward the inner source's gap reports
  (`take_discontinuity()` and the new `take_missing_samples()`); they
  swallowed them, so no live source's gap reached the decoder (MAN-305).
- MAN-259: after a live source reconnects, `manta run`'s spot timestamps
  are no longer stamped late by the time the receiver spent reopening while
  already streaming. The reported outage now ends where the stream the
  device returns began, not where its open call returned; for ka9q-radio
  with no SSRC set that was the span its startup stash actually replayed
  (up to the 1.5 s settle window at 192 kS/s, and only ~0.32 s at
  1.536 MS/s, where the stash's 4 MiB cap evicts the opening -- that
  evicted span is outage, not data).
- `manta run` stopped while waiting to reconnect to a lost receiver no
  longer force-decodes the open tracks' last element or judges their
  pending beacons as if the signal had ended; they close as an outage
  (MAN-258).
- `manta calibrate --write` no longer fails on every run with
  `creating temp file …: File exists` after a save was killed before it
  finished, as when manta runs as PID 1 in a container (MAN-335). Each save
  now picks a random temp name and tries another if that one is taken. A
  killed save's `.<config>.calibrate-*.tmp` file is left in place and is
  safe to delete.

- `manta run`'s log lines carry no colour escape codes when stderr is not a
  terminal (a file, a pipe, the journal or a container log); `NO_COLOR` is
  still honoured on a terminal (MAN-124).
- `manta run`/`listen`/`soak`/`doctor --device` keep running when the
  sound card's capture buffer is momentarily empty, instead of stopping
  with exit 0 or `audio source ended during startup calibration`. A device
  that delivers nothing for 5 s is reported as an error (MAN-231).
- Audio device errors name the device and the 48000 Hz requirement and
  say what to check next, with a macOS microphone-permission hint, and a
  device delivering only digital silence gets a warning (MAN-131).
  Decoder output is unchanged.
