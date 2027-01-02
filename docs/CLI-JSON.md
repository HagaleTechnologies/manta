# manta command-line JSON

This page lists every field of the JSON that `manta decode --json`,
`manta run --json` (alias `listen`), `manta doctor --json`,
`manta beacons --json` and `manta dataset export --json` print on stdout,
and of the files `manta dataset export` writes: its manifest (JSON Lines)
and the dataset's `split.json`. It is a debugging and scripting format:

- It is not the `:7301` spot stream ([SPOT-SCHEMA.md](SPOT-SCHEMA.md)) and
  not a dispensa contract. A spot here has no `id`, `timestamp`, station
  identity or geography.
- A field change is listed in [CHANGELOG.md](../CHANGELOG.md).
- Every `snr` on this page is in dB in a 2500 Hz reference bandwidth, like
  the stream's `snr` with `snrRefHz: 2500`. Telnet and the RBN uplink quote
  500 Hz, about 7 dB higher. The one exception is `dataset export`'s
  `rbnSnrDb`, which is RBN's own figure in 500 Hz; its `trackSnrDb` is
  manta's figure in 2500 Hz.
- Values are not rounded. `frequency` is in Hz with a fraction, and `snr`
  and `wpm` keep their decimals; the stream rounds all three to integers.
- Key order follows the tables below, but a script should look keys up by
  name.

Other commands' `--json` (`bench`, `check`, `calibrate`, `devices`,
`status`) are not described here.

With a running daemon, configuration-only `doctor --json` emits `checks`
and `checksStatus` without a signal report. Each band has a `noise floor`
check. A flat 360-minute window is `WARN` with advice to check the antenna,
filters and preamp. Incomplete or ineligible history is `SKIP`; a moving
complete window is `PASS`.

## Naming

- Every key is camelCase.
- A concept that the JSON spot stream or the live-state stream
  ([LIVE-STATE.md](LIVE-STATE.md)) also carries uses the stream's name:
  `frequency`, `snr`, `wpm`, `dxCall`, `decodeConfidence`, `trackId`,
  `spotType`, `closure`, `survivorTrackId`, `rst`, `qrlQuery`, `mode` and
  `baud`.
- Any other quantity ends in a short unit suffix, as the streams' `loHz`
  and `windowS` do: `centerFreqHz`, `sampleRateHz`, `markHz`, `ditMs`,
  `durationS`.
- An enumerated value has the spelling it already has elsewhere. A glyph is
  its character or [SPEC §4.4](SPEC-decode-core.md#44-beam-search-over-the-morse-tree-width-4)'s
  prosign token. `spotType` and `closure` use the live-state labels. The
  doctor verdict and check status use the text report's words
  (`WEAK_NO_DECODE`, `PASS`). Event names are SPEC §5's.

For example, one `TrackMeta` event:

```json
{"event":"TrackMeta","trackId":1,"sampleTs":102656,"snr":22.639294,"frequency":14012341.459738266,"lastCharTs":101376}
```

`sampleTs` is the input-stream sample counter (SPEC §5): divide it by the
input's sample rate for seconds from the start of the input.

## `decode --json`

One JSON object, printed when the decode ends. The primary track is the
lowest-numbered track that sent any event besides `TrackPromoted` and
`TrackClosed`.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `frequency` | number | never | The primary track's last `TrackMeta` frequency, in Hz, after `--freq-correction-ppm`. The input's centre frequency when that track sent no `TrackMeta`. |
| `wpm` | number or null | when unmeasured | The primary track's last `SpeedUpdate` speed. `null` when it sent none. |
| `text` | string | never | The primary track's decoded text, words separated by single spaces. Prosigns are left out. |
| `events` | array | never | Every track's events in emission order. See [Events](#events). |
| `spots` | array | never | Every validated spot, in emission order; empty when there is none. See [Spots](#spots). |
| `timing` | object or null | until learned | The primary track's last `TimingUpdate`, without `event`, `trackId` and `sampleTs`. See [`timing`](#timing). `null` when the track sent none. |
| `rtty` | array | never | Every RTTY signal the detector marked (SPEC §2.6); empty when there is none. See [`rtty` entries](#rtty-entries). |
| `badSamples` | integer | never | Input samples replaced with silence because they were NaN, infinite or too large (SPEC §1.3 step 0). Omitted when 0. |
| `inputConditioning` | object | when a conditioning stage is on | What the input-conditioning chain did (MAN-496): `impulse` and `dc` stage objects (always both, their `mode` saying `off`), `spans` and `spansDropped` from the bounded span log. Counts are exact. Omitted when every `[input]` stage is `off`, so a clean run's JSON keeps its pre-MAN-496 shape. |
| `ensemble` | object | without `[ensemble]` | Present only when the config has an `[ensemble]` table (MAN-729). Then `spots` is the agreement stage's output: a call `agree` distinct members spotted is published once at `canonical`, and a call fewer members spotted is published at `permissive`. `events`, `text`, `timing` and `rtty` stay the `primary` member's. See [`ensemble`](#ensemble). Omitted otherwise, so a single-config decode keeps its shape. |
| `without` | array of strings | never | The `--without` values this decode ran with (MAN-755, MAN-825, MAN-765), each once, in the order `turn-recheck`, `split-copies`, `trailer-split`, `prefix-gap`, `short-breaks`, `exact-pairs`, `contest-splits`, `adjacent-cap`, `turn-gap-check`, `final-element`, `distinct-tracks`. Spots can differ from a default decode. Omitted when the flag was not given, so a default report keeps its shape. |
| `learned` | object | when the second reader is off | What the experimental learned second reader did (MAN-645): present only when `[decode.refine] learned` is `observe` or `apply` and a weights file loaded, so a default report keeps its shape. An `[ensemble]` decode omits it: its members' passes run but are not reported yet. See [`learned`](#learned). |

## `ensemble`

What an `[ensemble]` decode adds (MAN-729). Members are `primary` (the main
config's own settings) and then the `[[ensemble.member]]` entries in config
order.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `agree` | integer | never | Distinct members that must spot a call before it is canonical. |
| `freqHz` | number | never | Furthest a report may sit from its cluster's first report, Hz. |
| `windowS` | integer | never | Longest gap from the cluster's latest report, seconds. |
| `members` | array | never | One object per member. See [`ensemble` members](#ensemble-members). |

## `ensemble` members

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `name` | string | never | `primary`, or the member's `name`. |
| `decoderGroup` | integer | never | The member's decoder group: members whose `[detector]` and `[decode]` settings match share one track manager, so their spots share track ids. `primary` is group 0. |
| `spots` | array | never | The member's own validated spots before agreement, in emission order. Equal to a decode with that member's profile alone, except that `trackId` carries the decoder group's offset (`group × 500000000`). See [Spots](#spots). |

## `learned`

What the learned second reader did in one `manta decode --json` (MAN-645,
`learned = "observe"` or `"apply"`). Attempts are collected by the offline
decode only; `run` and `listen` never collect them. An `[ensemble]`
decode runs each member's pass but reports no `learned` object yet. Two
decodes of one input report byte-identical objects.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `mode` | string | never | `observe` or `apply`. |
| `weightsSha256` | string | when the engine alone ran the pass | The weights file's SHA-256, naming the trained model that read. |
| `admitBelow` | number | never | The admission threshold in force. |
| `totals` | object | never | The per-outcome counts of `attempts`, plus `read` and `windowSeconds`. `attempts` is the sum of `read`, `budget` and `bufferMiss`. |
| `attempts` | array | never | One record per attempt, in emission order. |

Each `attempts` entry carries `trackId`, `span` (the occurrence's sample
span), `window` (what the reader was handed), `hops`, `admittedBy`
(`ambiguous` or `lowConfidence`), `classical` and `classicalConfidence`
(the word's decoded reading), `reading` and `readingConfidence` (what the
reader read), `outcome`, and `applied` (true only in apply mode when the
outcome is `changed`). An `outcome` is one of the guard's verdicts
(`changed`, `unchanged`, `uncorroborated`, `rejected`, `orphaned`) or why
there was no reading (`budget`, `bufferMiss`, `noReading`).

## `run --json` and `listen --json`

One JSON object per line, as JSON Lines:

- An event line is one [event](#events) object, with `event` first.
- A spot line is `{"spot": {…}}`, where the inner object is one
  [spot](#spots), with the same keys, order and digits as the same spot in
  `decode --json`.

With several `[[input]]` entries the records are the same.

```json
{"event":"TrackClosed","trackId":1,"closure":"signalEnded","survivorTrackId":null}
{"spot":{"dxCall":"W1AW","frequency":14012341.017764632,"snr":20.995895,"wpm":19.565216,"spotType":"cq","decodeConfidence":0.55182433,"emissionState":"confirmed","policyLevel":"canonical","trackId":1,"sampleTs":2006272,"rst":null,"qrlQuery":false,"mode":"CW","baud":null}}
```

## Events

[SPEC §5](SPEC-decode-core.md#5-decoder-output) says when each event is
emitted. Every event has `event` and `trackId`.

### `CharDecoded`

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `event` | string | never | `"CharDecoded"`. |
| `trackId` | integer | never | The track that decoded the character. |
| `sampleTs` | integer | never | Input sample counter at the character. |
| `glyph` | string | never | The decoded character (`"A"`), or a prosign token: `"<AR>"`, `"<SK>"`, `"<AS>"`, `"<SN>"` or `"<ERR>"`. |
| `confidence` | number | never | Per-character confidence from 0 to 1 (SPEC §4.5). |
| `alternatives` | array | never | Up to two competing glyphs at this position, as `[glyph, probability]` pairs, for example `[["D",0.41]]`. Empty with the default `legacy` engine. |

### `WordBoundary`

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `event` | string | never | `"WordBoundary"`. |
| `trackId` | integer | never | The track. |
| `sampleTs` | integer | never | Input sample counter at the gap. |
| `confidence` | number | never | Probability that this gap is a word gap. Always `1.0` with the `legacy` engine. |

### `SpeedUpdate`

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `event` | string | never | `"SpeedUpdate"`. |
| `trackId` | integer | never | The track. |
| `wpm` | number | never | The track's keying speed in words per minute. Sent when it changes by 1 WPM or more. |

### `TrackMeta`

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `event` | string | never | `"TrackMeta"`. |
| `trackId` | integer | never | The track. |
| `sampleTs` | integer | never | Input sample counter at the hop this measurement is from. |
| `snr` | number | never | The track's SNR in dB, 2500 Hz reference (SPEC §2.3). |
| `frequency` | number | never | The track's frequency at that hop, in Hz. Absolute only when the source has an RF reference. |
| `lastCharTs` | integer | never | Sample counter of the newest character decoded, including one `[decode] prior = "on"` still holds; `0` with none (MAN-201). Older reports without it read as `0`. |

### `ReadingsHeld`

Emitted only with `[decode] prior = "on"`, while at least two word readings remain acoustically viable. A character emits a snapshot, and word settlement emits a final snapshot when still ambiguous. Readings contain only glyphs supported by the timing beam.

| Key | Type | Meaning |
| --- | --- | --- |
| `event` | string | `"ReadingsHeld"`. |
| `trackId` | integer | Decoder track identity. |
| `sampleTs` | integer | Input sample timestamp. |
| `readings` | array | `[reading, gap]` pairs ranked by acoustic score plus bounded language bonus; gap is in nats relative to the leader, whose gap is zero. |
| `settled` | boolean | True at word settlement; the leading reading is committed. |

Example: `{"event":"ReadingsHeld","trackId":17,"sampleTs":7123400,"readings":[["W1AW",0.0],["R1AW",1.24]],"settled":false}`.

### `TimingUpdate`

The track's learned sender timing. The [`timing`](#timing) keys are part of
the event object itself.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `event` | string | never | `"TimingUpdate"`. |
| `trackId` | integer | never | The track. |
| `sampleTs` | integer | never | Input sample counter at the update. |
| `ditMs` | number | never | As in [`timing`](#timing). |
| `dot` | object or null | until observed | As in [`timing`](#timing). |
| `dash` | object or null | until observed | As in [`timing`](#timing). |
| `elementGap` | object or null | until observed | As in [`timing`](#timing). |
| `charGap` | object or null | until observed | As in [`timing`](#timing). |
| `wordGap` | object or null | until observed | As in [`timing`](#timing). |

### `KeyTransition`

Only with `decode --key-transitions`; never in a default report. The legacy
engine's raw key decision (SPEC §3.3, before debounce) at one hop: the
track's first decided hop, then every change (MAN-608). Timing numbers only,
so a track's keying can be replayed in a test without the recording.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `event` | string | never | `"KeyTransition"`. |
| `trackId` | integer | never | The track. |
| `sampleTs` | integer | never | Input sample counter of the hop. |
| `keyDown` | boolean | never | The decision from this hop on: `true` key down, `false` key up. |
| `first` | boolean | never | `true` on a decoder's first decided hop. A track that wakes from DORMANT gets a fresh decoder, so one track can have several. |

### `TrackPromoted`

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `event` | string | never | `"TrackPromoted"`. |
| `trackId` | integer | never | The new track. |
| `sampleTs` | integer | never | Input sample counter at the hop the detector promoted it. |
| `frequency` | number | never | The track's frequency at promotion, in Hz. |

### `TrackClosed`

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `event` | string | never | `"TrackClosed"`. |
| `trackId` | integer | never | The track. It sends no further event. |
| `closure` | string | never | `signalEnded` or `bookkeeping`, the labels of LIVE-STATE's `trackClosed`. `signalEnded`: the signal ended, or the input did. `bookkeeping`: tracking stopped with no evidence that the signal ended, for example a merge or an eviction. SPEC §5 lists which closes are which. |
| `survivorTrackId` | integer or null | unless merged | For a `bookkeeping` closure that merged into another track, that track's `trackId`. `null` otherwise. |

## Spots

A validated spot: an element of `decode --json`'s `spots`, or the inner
object of a `run --json` spot line.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `dxCall` | string | never | The decoded callsign, as validated. |
| `frequency` | number | never | Spot frequency in Hz. Absolute only when the source has an RF reference. |
| `snr` | number | never | SNR in dB, 2500 Hz reference. |
| `wpm` | number or null | on an RTTY spot | CW keying speed in words per minute. `null` on an RTTY spot, which carries `baud` instead. |
| `spotType` | string | never | `cq`, `de`, `beacon`, `unknown` or `heard`: the context the call was decoded in, with the same labels as LIVE-STATE's `candidateDecision`. `heard` (MAN-618, `[spot] heard_call_copies`) is a MASTER.SCP call copied bare, never framed by CQ or DE, in that many separate copies on one track within 600 s; it is always `permissive`. |
| `decodeConfidence` | number | never | Callsign confidence from 0 to 1 (SPEC §4.6), as the stream's `decodeConfidence`. |
| `emissionState` | string | never | `confirmed` or `tentative` (MAN-106): whether the pattern tier's repetition requirement was met. A spot that would be `abstained` (no acoustic evidence) is never emitted. CLI JSON only; the `:7301` stream does not send it. |
| `policyLevel` | string | never | `canonical` or `permissive` (MAN-610): the admission level the spot was published at. A spot is `canonical`, including an exempt single-copy spot that is `tentative`, except W1AW, which is always `permissive` (MAN-635); with `[spot] misread_hold` on, a probable misread of a known active call (MAN-673); with `[spot] heard_call_copies` on, a `heard` spot of a call never framed by CQ or DE (MAN-618); and a call fewer than `agree` members of an `[ensemble]` spotted, which is `permissive` (MAN-729): CLI output, local WSJT-X and a `json_spot_policy = "permissive"` stream carry it; telnet, the RBN uplink and the default stream omit it. First-copy spots below the repetition bar are not published yet (MAN-624). CLI JSON only; the `:7301` stream does not send the field. |
| `trackId` | integer | never | The track that decoded the call. |
| `sampleTs` | integer | never | Input sample counter at the decode that produced the spot. |
| `rst` | string or null | when none decoded | The track's latest RST report as three digits (`5NN` reads as `"599"`). `null` when the track decoded none. |
| `qrlQuery` | boolean | never | `true` when the track decoded `QRL?` before the spot. |
| `mode` | string | never | `"CW"` or `"RTTY"`: the mode the spot was decoded in (MAN-322). Every spot is `"CW"` until the RTTY decode path emits spots. |
| `baud` | number or null | unless RTTY | RTTY symbol rate in baud, for example `45.45`. `null` on a CW spot. |

## `timing`

A track's learned sender timing (SPEC §4.1b), as `decode --json`'s `timing`
and inside each `TimingUpdate` event.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `ditMs` | number | never | The dit length in milliseconds that the classes below are measured in. |
| `dot` | object or null | until observed | The dot class. See [Timing classes](#timing-classes). |
| `dash` | object or null | until observed | The dash class. |
| `elementGap` | object or null | until observed | The gap between elements of one character. |
| `charGap` | object or null | until observed | The gap between characters. |
| `wordGap` | object or null | until observed | The gap between words. |

## Timing classes

Each class in `timing` that has at least one observation.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `meanDits` | number | never | Mean duration, in dits of `ditMs`. |
| `varDits2` | number | never | Variance, in dits squared. |
| `n` | integer | never | Number of observations. |

## `rtty` entries

One RTTY signal the detector marked in `decode --json`'s `rtty`.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `decodedText` | string | never | Latest diagnostic ITA2 text after recognition, limited to 256 ASCII characters. Only the first 100 recognised signals per input decode. No preroll or RTTY spots yet. |
| `markHz` | number | never | Upper tone frequency in Hz, on the same scale as `frequency`. |
| `spaceHz` | number | never | Lower tone frequency in Hz. |
| `shiftHz` | number | never | The nearest standard shift: 170, 200, 425, 450 or 850 Hz. |
| `measuredShiftHz` | number | never | The measured `markHz - spaceHz`, without frequency correction. |
| `markedSampleTs` | integer | never | Input sample counter when the detector marked the signal. |
| `clearedSampleTs` | integer or null | while marked | Input sample counter when the mark cleared. `null` when the signal was still marked at the end of the input. |

## `doctor --json`

One JSON object, printed after the checks. Its keys hold the same numbers as
the text report.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `sampleRateHz` | number | never | The receiver's sample rate in Hz, as negotiated. |
| `centerFreqHz` | number | never | The receiver's centre frequency in Hz. For an audio source without `--dial-freq-hz` it is 0, and every frequency is an audio offset. |
| `durationS` | number | never | Seconds of input analysed, the text report's `observed for 10.0s`. |
| `tracksPromoted` | integer | never | `TrackPromoted` events: tracks the detector confirmed as keyed CW. |
| `detectorConfirmations` | integer | never | Every signal the detector confirmed, keyed CW or not. Nonzero with `tracksPromoted` 0 gives `NOT_CW`. |
| `trackMetaCount` | integer | never | `TrackMeta` events seen. |
| `tracksClosed` | integer | never | `TrackClosed` events seen. |
| `snrMin` | number or null | when no `TrackMeta` | The lowest `TrackMeta` `snr`, in dB, 2500 Hz reference. |
| `snrMedian` | number or null | when no `TrackMeta` | The median `TrackMeta` `snr`. |
| `snrMax` | number or null | when no `TrackMeta` | The highest `TrackMeta` `snr`. |
| `charsDecoded` | integer | never | `CharDecoded` events seen. |
| `distinctChars` | integer | never | Distinct decoded characters, prosigns left out. |
| `spotsConfirmed` | integer | never | Validated spots. |
| `badSamples` | integer | never | Input samples replaced with silence. Omitted when 0. |
| `queueDroppedSamples` | integer | never | Samples this doctor run's input dropped from its capture queue, startup calibration included: for live audio, frames the capture ring rejected because reading fell behind (MAN-530). Measured over this invocation's own capture, never a running daemon's totals. The text report's `input:` line. Omitted when 0, and for a source with no health counters (a file). |
| `inputGapsDetected` | integer | never | Input gaps this doctor run's source detected, startup calibration included: for live audio, contiguous runs of rejected frames; for other live sources, their own gap events (packet-sequence gaps, SoapySDR overflows). Measured over this invocation only. Omitted when 0, and for a source with no health counters. |
| `inputConditioning` | object | never | What the input-conditioning chain observed (MAN-495): doctor runs every stage that is not `apply` as `observe`, so the object is always present when a receiver ran. The `impulse` and `dc` stage objects, `spans` and `spansDropped` are the decode `inputConditioning` shape; `dc.overChannelNoiseDb` is doctor-only (the offset's level over the median channel noise floor). Omitted in checks-only output, where no receiver ran. |
| `verdict` | string | never | `NO_SIGNAL`, `NOT_CW`, `ACTIVITY_NO_SNR`, `NOISY_NO_DECODE`, `WEAK_NO_DECODE` or `DECODING`, as the text report's `verdict:` line. |
| `checks` | array | never | One object per check line, in the text report's order. See [`checks` entries](#checks-entries). |
| `checksStatus` | string | never | The worst check status: `FAIL` if any check failed, else `WARN` if any warned, else `PASS`. |

When the receiver does not open, the object holds only `checks` and
`checksStatus`.

## `checks` entries

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `name` | string | never | The check's name, as on its text line (`config`, `clock`, `receiver`, …). |
| `status` | string | never | `PASS`, `WARN`, `FAIL` or `SKIP`, the word the text line starts with. |
| `detail` | string | never | What the check found. |
| `fix` | string or null | for `PASS` and `SKIP` | What to do about a `WARN` or `FAIL`. |

[RUNBOOKS/setup-checks.md](RUNBOOKS/setup-checks.md) describes every check.

## `beacons --json`

One JSON object on one line, printed when `manta beacons` has read the
whole recording (MAN-734). It reports, for each of the 18 NCDXF/IARU
beacons on each of the five beacon bands, whether the recording heard it
and the lowest of its 100, 10, 1 and 0.1 W dashes that was heard. Every
key is always present, with `null` where it does not apply. Values are
rounded: dB to 0.1, seconds to 0.01, Hz to 0.1.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `schema` | string | never | Always `manta-beacons.v1`. |
| `path` | string | never | The recording's path, as given on the command line. |
| `startUnixSeconds` | integer | never | The recording's start time from its metadata header, whole seconds since the Unix epoch, UTC. |
| `startNanoseconds` | integer | never | The fraction of a second of the start time, in nanoseconds. |
| `durationSeconds` | number | never | Seconds the recording covers, gaps included. |
| `sampleRateHz` | number | never | The recording's sample rate in Hz. |
| `centerFreqHz` | number | never | The recording's centre frequency in Hz. |
| `coveredHz` | array of two numbers | never | The lowest and highest RF frequency the recording delivers, in Hz: the trusted band when the header has one, else the passband. |
| `searchPpm` | number | never | How far from each beacon frequency the measurement looked, in parts per million (`--search-ppm`). |
| `clock` | object | never | Whether the recording's start time matches the beacon schedule. See [`clock`](#clock). |
| `warnings` | array of strings | never | The warnings printed on stderr, such as a clock that does not match the schedule. Empty when there are none. |
| `bands` | array | never | The five beacon bands in schedule order (20m, 17m, 15m, 12m, 10m). See [`bands` entries](#bands-entries). |
| `cells` | array | never | One object per beacon and band: roster order, then band order, so always 90 entries. See [`cells` entries](#cells-entries). |

## `clock`

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `state` | string | never | `matches`: decoded beacon calls fall within 2 s of their slots, and slots are placed by that offset. `mismatch`: they are more than 2 s off, so no power is measured. `unverified`: no beacon call was decoded, and slots are placed by the recording's start time. |
| `offsetSeconds` | number | never | The median time by which decoded beacon calls were late (positive) or early (negative) against the schedule. 0 when `unverified`. |
| `decodedCalls` | integer | never | How many decoded beacon calls the offset was taken from. |

## `bands` entries

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `band` | string | never | `20m`, `17m`, `15m`, `12m` or `10m`. |
| `freqHz` | number | never | The beacon frequency in Hz. |
| `covered` | boolean | never | Whether the recording's usable passband holds the beacon frequency with room for the search and the noise measurement beside it. |

## `cells` entries

A beacon that is `notHeard` was not heard in this recording. A beacon can
be off the air, so `notHeard` is not proof that the band was closed.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `call` | string | never | The beacon's call. |
| `band` | string | never | The band, as in [`bands` entries](#bands-entries). |
| `freqHz` | number | never | The beacon frequency in Hz. |
| `state` | string | never | `heard`, `notHeard`, `notCovered` (the recording holds no whole, gap-free slot for this beacon on this band, or the band is outside it) or `notChecked` (the clock does not match the schedule and no call was decoded for this cell). |
| `evidence` | string or null | unless `heard` | `call`: the beacon's call was decoded in its slot. `schedule`: the call and the 100 W dash were measured in the slot, but the call was not decoded. |
| `snrDb` | number or null | when the 100 W dash was not heard, or under a clock mismatch | The 100 W dash's SNR in dB. |
| `snrRefHz` | integer | never | Always 2500: `snrDb` is in a 2500 Hz reference bandwidth, like every `snr` on this page. |
| `lowestStepWatts` | number or null | unless `steps` is `clear` | The lowest dash heard with every higher dash heard: 100, 10, 1 or 0.1. |
| `steps` | string or null | unless `heard` | `clear`: `lowestStepWatts` holds the step. `unclear`: a higher dash was missed while a lower one was heard, or a step was not 5 to 15 dB below the one above. `withheld`: the clock does not match the schedule, so nothing was measured. |
| `slotsCovered` | integer | never | How many of this beacon's slots on this band the recording covers. |
| `slotsHeard` | integer | never | How many of them were heard. The cell's `snrDb`, `lowestStepWatts` and `steps` are those of the heard slot with the highest SNR. |
| `slots` | array | never | One object per covered slot, in time order. See [`slots` entries](#slots-entries). |

## `slots` entries

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `startUnixSeconds` | integer | never | The slot's scheduled start, seconds since the Unix epoch, UTC. |
| `state` | string | never | `heard`, `notHeard` or `notChecked`, as for the cell. |
| `evidence` | string or null | unless `heard` | `call` or `schedule`, as for the cell. |
| `callClockOffsetSeconds` | number or null | unless the call was decoded | How late (positive) the decoded call was against the slot. |
| `freqHz` | number or null | unless `heard` and measured | The measured frequency of the 100 W dash in Hz. |
| `dashOverNoiseDb` | array of four numbers or nulls | never | Each dash's peak over the mean noise beside it, in dB, in sending order (100, 10, 1, 0.1 W). An entry is `null` when its window falls outside the recording; all four are `null` when nothing was measured. |
| `dashHeard` | array of four booleans | never | Whether each dash reached 15 dB over the noise. |
| `snrDb` | number or null | when the 100 W dash was not heard, or under a clock mismatch | The 100 W dash's SNR in dB, 2500 Hz reference. |
| `lowestStepWatts` | number or null | unless `steps` is `clear` | As for the cell. |
| `steps` | string or null | unless `heard` | `clear`, `unclear` or `withheld`, as for the cell. |

## `dataset export` manifest header

`manta dataset export` writes one manifest per recording,
`manifest/<recordingId>.jsonl` under the dataset folder: one header line,
then one line per clip (positives first, then negatives), then the summary
line. Every key is always present, with `null` where it does not apply.
Paths are relative to the dataset folder and use `/`. The dataset stays on
station storage and is never published.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `type` | string | never | Always `header`. |
| `schema` | string | never | Always `manta-dataset.v1`. |
| `recordingId` | string | never | The header start time in UTC, whole seconds (`20261217T130000Z`), then `-` and the file stem with any character outside `A-Za-z0-9_-` replaced by `_`. |
| `recording` | string | never | The recording's file name. |
| `recordingMetaSha256` | string | never | SHA-256, as 64 hex digits, of the sidecar bytes seen when opening the export's timeline. For an unfinished recording this includes any torn tail of its `.meta.jsonl.partial` (MAN-625). For a stable recording, the digest, `payloadBytes` and `startUtc` identify the input. |
| `payloadBytes` | integer | never | The payload file's size in bytes. |
| `startUtc` | string | never | The header start time, ISO-8601 UTC with nanoseconds. |
| `durationS` | number | never | Seconds the recording covers, gaps included. For an unfinished recording, the complete frames present at open and the gaps inside them. |
| `gaps` | integer | never | How many gap records the recording holds; for an unfinished recording, those inside its prefix. |
| `missingS` | number | never | Seconds of samples the gaps lost. |
| `sampleRateHz` | number | never | The recording's sample rate in Hz. |
| `centerFreqHz` | number | never | The recording's centre frequency in Hz, as stored. |
| `passbandHz` | array of two numbers | never | The RF passband in Hz, absolute, with `freqCorrectionPpm` applied. |
| `usableHz` | array of two numbers | never | The band clips may use: the trusted band when the header has one, else the passband, less `rules.edgeFraction` of its width at each end, calibrated. A clip's ±400 Hz lies inside it. |
| `rbnFile` | string | never | The RBN CSV's file name. |
| `rbnSha256` | string | never | SHA-256 of the RBN CSV. |
| `excludedSpotters` | array of strings | never | The `--exclude-spotter` values, as given. |
| `testDays` | array of strings | never | The `--test-day` values, as given. |
| `configSha256` | string or null | without `--config` | SHA-256 of the config file. |
| `build` | string | never | The manta build that cut the clips, `manta-<version>+<12 hex>`. |
| `engine` | string | never | The decode engine the labelling pass ran, such as `legacy`. |
| `freqCorrectionPpm` | number | never | `--freq-correction-ppm`. |
| `rules` | object | never | Every constant the export used. See [`dataset export` manifest `rules`](#dataset-export-manifest-rules). |

## `dataset export` manifest `rules`

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `trackTolHz` | number | never | A manta track matches a clip when its birth or decoder frequency is within this many Hz (inclusive) of the clip frequency. 50. |
| `agreeHz` | number | never | A report is kept when it is within this many Hz (inclusive) of its transmission's median frequency; the rest count as `offFrequency`. 50. |
| `clusterHz` | number | never | One call's reports join a transmission within this many Hz of its running median frequency. 500. |
| `transmissionGapS` | integer | never | ... and within this many seconds of its previous report. 900. |
| `leadS` | integer | never | A positive window opens this many seconds before the first report. 20. |
| `tailS` | integer | never | It closes this many seconds after the last report, capped by `maxS` and its stretch. 20. |
| `maxS` | integer | never | The longest positive window, seconds. 60. |
| `coreS` | integer | never | The first report ± `coreS` + `marginS` seconds must lie in one gap-free stretch, else the transmission is `cutShort`. 20. |
| `marginS` | integer | never | Windows stay this many seconds inside their stretch. 1. |
| `edgeFraction` | number | never | The share of the band's width left out at each end of `usableHz`. 0.05. |
| `clipHalfWidthHz` | number | never | Minimum half-width for decimation and passband half-width of a quiet clip. 400 Hz. |
| `clipRateHz` | number | never | The IQ clip's sample rate in Hz. 1500. |
| `wavRateHz` | number | never | The WAV clip's sample rate in Hz. 3000. |
| `wavToneHz` | number | never | The audio frequency the clip frequency sits on in the WAV. 750. |
| `misreadEdits` | integer | never | A clip that is not `decoded` is `misread` when manta's text is at most this many edits from the call. 2. |
| `negativeS` | integer | never | A negative clip's length in seconds. 30. |
| `negativeGridHz` | number | never | Negative clips sit on this grid of offsets from the recording centre, Hz. 1000. |
| `negativeMinOffsetHz` | number | never | ... at least this many Hz from the centre, away from an SDR's DC spike. 1000. |
| `negativeGuardHz` | number | never | No track and no refused rise within this many Hz (inclusive) of a negative clip ... 600. |
| `negativeGuardS` | integer | never | ... during its window widened by this many seconds either side. 10. |
| `negativeReportHz` | number | never | No RBN row of any kind within this many Hz of a negative clip ... 1000. |
| `negativeReportS` | integer | never | ... and this many seconds of its window. 300. |
| `negativesPerPositive` | integer | never | Negative clips cut per positive clip. 1. |
| `rangePadS` | integer | never | An RBN row counts as inside the recording within this many seconds of its span ... 900. |
| `rangePadHz` | number | never | ... and this many Hz of its passband. 1000. |

## `dataset export` manifest clip lines

One line per clip. A positive clip holds one RBN-spotted transmission; a
negative clip holds quiet passband. Each clip is a 1500 Hz complex IQ
recording `manta decode` reads (`iq`, with its `.meta.jsonl` next to it)
and a mono 16-bit WAV at 3000 Hz with the clip frequency at 750 Hz (`wav`).

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `type` | string | never | Always `clip`. |
| `clipId` | string | never | `<recordingId>-p0001` upward for positives in (start, frequency, call) order, `<recordingId>-n0001` upward for negatives in (start, frequency) order. |
| `kind` | string | never | `positive` or `negative`. |
| `day` | string | never | The UTC day the window starts in, `YYYY-MM-DD`. Its side is in `split.json`. |
| `startUtc` | string | never | The window's start, ISO-8601 UTC, whole seconds. |
| `endUtc` | string | never | The window's end. |
| `freqHz` | number | never | The clip frequency in Hz: the median of the kept RBN reports for a positive, the cell's frequency for a negative. |
| `label` | string | never | `decoded`: a manta track within 50 Hz, alive in the window, has the call as a whole space-separated word in its text from 0.5 s before the window to 3 s after it. `misread`: not decoded, a decoder ran on a matching track, and the fewest edits turning some part of its text (spaces dropped) into the call is 2 or less; a call glued to another word or split by a space is `misread` with 0 edits. `missed`: no matching track, no decoder on it, or more edits. `quiet`: a negative clip. |
| `call` | string or null | for a negative | The spotted call, upper case. |
| `rbnWpm` | number or null | for a negative, or when no kept report had a speed | The median speed of the kept reports, RBN's figure. |
| `rbnSnrDb` | number or null | for a negative, or when no kept report had an SNR | The median SNR of the kept reports in dB, RBN's own 500 Hz figure. |
| `spotters` | integer or null | for a negative | Distinct spotters among the kept reports. |
| `reports` | integer or null | for a negative | Kept reports. |
| `firstReportUtc` | string or null | for a negative | The first kept report's time. |
| `lastReportUtc` | string or null | for a negative | The last kept report's time. |
| `edits` | integer or null | for a negative, or when no decoder ran on a matching track | The fewest edits that turn some part of a matching track's text, spaces dropped, into the call; 0 for `decoded`. |
| `callLen` | integer or null | for a negative | The call's length in characters. |
| `trackFound` | string | never | `born`: a matching track was born inside the window. `pre-existing`: one born earlier was still alive when it opened. `no`: neither; always `no` for a negative. |
| `decoder` | boolean | never | A decoder ran on a matching track; always false for a negative. |
| `lostAt` | string or null | for a negative, and for a full copy | The first step that lost the call: `track-start` (no matching track), `decoder` (a track but no decoder) or `copy` (a decoder that did not copy the whole call). |
| `mantaText` | string or null | when no decoder ran on a matching track | The window text of the matching track with the fewest edits (ties to the lowest track id), word spaces kept. |
| `trackFreqHz` | number or null | when `mantaText` is null | That track's decoder frequency in Hz. |
| `trackSnrDb` | number or null | when no matching track reported an SNR inside the window | The median of the matching tracks' SNR inside the window, manta's own figure in 2500 Hz. |
| `nearestActivityHz` | number or null | for a positive, and when nothing was near | For a negative: the distance in Hz to the nearest track or refused rise in the window widened by 10 s, or RBN row within 300 s of it. |
| `sourceStartSample` | integer | never | The first stored sample of the recording the window covers. |
| `sourceEndSample` | integer | never | The stored sample after the last one it covers. |
| `iq` | string | never | The IQ clip's path. |
| `wav` | string | never | The WAV clip's path. |
| `clipSamples` | integer | never | Samples in the IQ clip. |
| `wavGain` | number | never | The factor the audio was scaled by so its largest sample is half of full scale. |

## `dataset export --json` summary

The manifest's last line. `--json` prints the same object on stdout
instead of the seven text lines.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `type` | string | never | Always `summary`. |
| `recordingId` | string | never | As in the header. |
| `reports` | object | never | How each RBN row was counted. See [summary `reports`](#summary-reports). |
| `transmissions` | object | never | How each transmission was used. See [summary `transmissions`](#summary-transmissions). |
| `labels` | object | never | Positive clips per label. See [summary `labels`](#summary-labels). |
| `negatives` | integer | never | Negative clips written. |
| `clips` | integer | never | Clips written, positive and negative. |
| `days` | array of strings | never | The UTC days this recording's clips fall on. |
| `manifest` | string | never | This manifest's path. |
| `split` | object | never | The split after the export. See [summary `split`](#summary-split). |

## summary `reports`

Each row of the CSV is counted once, in this order.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `used` | integer | never | Rows that became transmission input. |
| `notCw` | integer | never | Rows whose `tx_mode` is not `CW` or whose `mode` is not `CQ` or `DX`, beacons included. |
| `excluded` | integer | never | Rows from an `--exclude-spotter` spotter. |
| `outsideRecording` | integer | never | Rows more than 900 s outside the recording's span or 1 kHz outside its passband. |
| `badCall` | integer | never | Rows whose `dx` is not 1 to 12 characters from `A-Z`, `0-9` and `/`. |
| `offFrequency` | integer | never | Used rows more than 50 Hz from their transmission's median, dropped. |
| `spotters` | integer | never | Distinct spotters among the used rows. |

## summary `transmissions`

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `total` | integer | never | Transmissions built from the used rows. |
| `clipped` | integer | never | Transmissions that got a positive clip. |
| `outsidePassband` | integer | never | Skipped: the clip's ±400 Hz leaves `usableHz`. |
| `notInRecording` | integer | never | Skipped: the window would start outside this recording. |
| `cutShort` | integer | never | Skipped: the first report ± 21 s is not inside one gap-free stretch. |
| `acrossMidnight` | integer | never | Skipped: the reports ± 20 s cross 00:00 UTC, so the transmission could reach two days. |

## summary `labels`

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `decoded` | integer | never | Positive clips labelled `decoded`. |
| `misread` | integer | never | Positive clips labelled `misread`. |
| `missed` | integer | never | Positive clips labelled `missed`. |

## summary `split`

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `status` | string | never | `needsThreeDays` until the dataset holds clips from three UTC days, then `assigned`. |
| `days` | integer | never | Days in `split.json`. |
| `train` | integer | never | Days on the train side. |
| `test` | integer | never | Days on the test side. |
| `thisRecording` | array | never | This recording's days and their sides. See [summary `split.thisRecording` entries](#summary-splitthisrecording-entries). |

## summary `split.thisRecording` entries

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `day` | string | never | A UTC day this recording's clips fall on. |
| `side` | string or null | while `status` is `needsThreeDays` | `train` or `test`. |

## `split.json` file

One JSON object at the dataset root, rewritten after every export through
a temporary file and a rename. It only ever adds days: an assigned day
never moves, so a test day is never used for training.

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `schema` | string | never | Always `manta-dataset-split.v1`. |
| `rule` | string | never | The split rule in words: a UTC day is test when `stable_hash("manta-dataset-split-v1:" + day) % 5 == 0` (FNV-1a 64, then the splitmix64 finalizer); once three days exist each side has at least one day; days named by `--test-day` are test; an assigned day never moves. |
| `status` | string | never | `needsThreeDays` or `assigned`, as in the summary. |
| `namedTestDays` | array of strings | never | Every day ever named by `--test-day`, sorted, including days that have not arrived yet. |
| `days` | array | never | One entry per day that holds clips, sorted. See [`split.json` `days` entries](#splitjson-days-entries). |

## `split.json` `days` entries

| Field | JSON type | Null? | Meaning |
|---|---|---|---|
| `day` | string | never | A UTC day, `YYYY-MM-DD`. |
| `side` | string or null | while `status` is `needsThreeDays` | `train` or `test`. |
| `why` | string or null | while `side` is null | `hash`: the rule's hash chose the side. `forced`: a side had no day, so the lowest-hash new day was forced to test (or the highest-hash hash-test day to train). `named`: a `--test-day`. |

## Names before MAN-139

Before MAN-139 these outputs printed the Rust field names. A
`decode --json` report saved before then does not load in
`examples/replay_spots.rs`; run `manta decode --json` again to regenerate it.

| Before | Now |
|---|---|
| `freq_hz` (report, `TrackMeta`, `TrackPromoted`, spot) | `frequency` |
| `bad_samples` | `badSamples` |
| `track_id`, `sample_ts` | `trackId`, `sampleTs` |
| `"glyph":{"Char":"F"}`, `{"Prosign":"Ar"}` | `"glyph":"F"`, `"<AR>"` |
| `snr_2500_db` (`TrackMeta`), `snr_db` (spot) | `snr` |
| `"closure":"SignalEnded"` | `"closure":"signalEnded","survivorTrackId":null` |
| `"closure":{"Bookkeeping":{"survivor_track_id":N}}` | `"closure":"bookkeeping","survivorTrackId":N` |
| `dit_ms`, `element_gap`, `char_gap`, `word_gap` | `ditMs`, `elementGap`, `charGap`, `wordGap` |
| `mean_dits`, `var_dits2` | `meanDits`, `varDits2` |
| `callsign` (spot) | `dxCall` |
| `confidence` (spot) | `decodeConfidence` |
| `spot_type` (`"Cq"`) | `spotType` (`"cq"`) |
| `qrl_query` | `qrlQuery` |
| `mark_hz`, `space_hz`, `shift_hz`, `measured_shift_hz`, `marked_sample_ts`, `cleared_sample_ts` | `markHz`, `spaceHz`, `shiftHz`, `measuredShiftHz`, `markedSampleTs`, `clearedSampleTs` |
| `sample_rate_hz`, `center_freq_hz` | `sampleRateHz`, `centerFreqHz` |
| `duration` (`{"secs":10,"nanos":0}`) | `durationS` (`10.0`) |
| `tracks_promoted`, `detector_confirmations`, `track_meta_count`, `tracks_closed` | `tracksPromoted`, `detectorConfirmations`, `trackMetaCount`, `tracksClosed` |
| `snr_db_min`, `snr_db_median`, `snr_db_max` | `snrMin`, `snrMedian`, `snrMax` |
| `chars_decoded`, `distinct_chars`, `spots_confirmed` | `charsDecoded`, `distinctChars`, `spotsConfirmed` |
| `verdict` (`"WeakNoDecode"`) | `verdict` (`"WEAK_NO_DECODE"`) |
| `checks[].status` (`"pass"`) | `checks[].status` (`"PASS"`) |
| `checks_status` (`"pass"`) | `checksStatus` (`"PASS"`) |

`event` names, `wpm`, `text`, `events`, `spots`, `timing`, `rtty`, `dot`,
`dash`, `n`, `confidence` on events, `alternatives`, `rst`, `checks`, and a
check's `name`, `detail` and `fix` kept their names.
