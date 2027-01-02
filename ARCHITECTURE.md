# manta — Architecture

Headless wideband CW skimmer: SDR IQ in, RBN-compatible spots out.

This document records the core design decisions. It is deliberately opinionated:
where a choice had to be made, it is made here, with the rationale. Sections
marked **(research-dependent)** are the only intentionally open questions.

## 1. System overview

```
                ┌─────────────────────────────────────────────────────────────┐
                │                         manta daemon                         │
                │                                                              │
 RTL-SDR ──┐    │  ┌──────────┐   ┌─────────────┐   ┌───────────────────────┐  │
 Airspy  ──┼─▶  │  │  input   │──▶│ channelizer │──▶│  detector             │  │
 SDRplay ──┘    │  │ (IQ src) │   │ (PFB, 1024  │   │  (noise floor, SNR    │  │
 (SoapySDR)     │  └──────────┘   │  channels)  │   │   gate, track mgmt)   │  │
 KiwiSDR ──────▶│       ▲         └─────────────┘   └──────────┬────────────┘  │
 (network)      │       │                                      │ active tracks │
 IQ/WAV file ──▶│       │ config                    ┌──────────▼────────────┐  │
 rig audio ────▶│       │                           │  decoder pool         │  │
 (cpal)         │       │                           │  (per-signal CW       │  │
                │       │                           │   decoders, N ≤ 1200) │  │
                │       │                           └──────────┬────────────┘  │
                │       │                                      │ decoded text  │
                │  ┌────┴─────┐   ┌─────────────┐   ┌──────────▼────────────┐  │
                │  │ metrics/ │◀──│ spot server │◀──│  validator            │  │
                │  │ tracing  │   │ telnet+JSON │   │  (callsign, CQ/DE,    │  │
                │  └──────────┘   └──────┬──────┘   │   dedupe, confidence) │  │
                │                        │          └───────────────────────┘  │
                └────────────────────────┼─────────────────────────────────────┘
                                         │
                        telnet :7300 (DX cluster protocol, RBN format)
                        tcp/ws :7301 (JSON Lines spot stream → cqdx)
```

Data flows one direction. As built, every stage from the source read to the
validator runs synchronously on one decode thread (live audio's capture
callback fills coppa-audio's ring on cpal's own thread before that read;
§10). The decoder pool runs on that same thread after each batch's per-hop
work (MAN-754), tokio serves sockets only, and the
two meet through a non-blocking broadcast send and shared atomics or
short-held locks, never an await, so IQ never touches the async runtime.
§10 has the detail, and marks the ring-and-thread design as a target, not
built.

With several `[[input]]` entries (MAN-13) the left half of the diagram
repeats once per input: each input has its own source, channelizer,
detector and decoder pool on its own thread, and every input's events
converge on the one validator, spot server and metrics registry:

```
 input "40m" ─▶ channelizer ─▶ detector ─▶ decoder pool ─┐
 input "20m" ─▶ channelizer ─▶ detector ─▶ decoder pool ─┼─▶ validator ─▶ spot server
 input "15m" ─▶ channelizer ─▶ detector ─▶ decoder pool ─┘   (one gate,     (one telnet,
                                                              one dedupe)    JSON, uplink)
```

## 2. Workspace layout

Multi-crate workspace following coppa's conventions (edition 2021, MIT/Apache-2.0,
workspace-level dependency table, `criterion` benches, `proptest` where invariants
allow).

```
manta/
├── Cargo.toml                 # workspace
├── crates/
│   ├── manta-input          # IQ sources: SoapySDR, HPSDR/Hermes, KiwiSDR client, ka9q-radio multicast, file, audio
│   ├── manta-dsp            # PFB channelizer, noise-floor estimation, envelope
│   ├── manta-decode         # CW keying state machine, timing, Morse decode
│   ├── manta-spot           # callsign validation, CQ/DE parse, dedupe, scoring
│   ├── manta-server         # telnet cluster server + JSON/WebSocket stream
│   ├── manta-engine         # orchestration: track lifecycle, decoder pool
│   ├── manta-testkit        # synthetic CW generator, golden-IQ harness
│   ├── manta-cli            # `manta` binary: daemon + subcommands
│   └── manta-soak-harness   # 24h soak measurement harness (ROADMAP M2 gate),
│                             # not shipped in the manta binary
```

Dependency graph (arrows = depends on):

```
manta-cli ──▶ manta-engine ──▶ manta-input ──▶ manta-dsp, coppa-audio
        │            │        ├──▶ manta-dsp ──────▶ coppa-dsp
        │            │        ├──▶ manta-decode
        │            │        └──▶ manta-spot ──────▶ manta-decode
        ├──────────────────▶ manta-server ──▶ manta-spot
        └──────────────────▶ manta-decode, manta-dsp, manta-input,
                             manta-spot, manta-testkit, coppa-audio
manta-testkit ──▶ manta-dsp, manta-decode, manta-input, coppa-channel
manta-soak-harness ──▶ manta-dsp, manta-input, manta-engine, manta-testkit
```

M1 added `manta-input → manta-dsp` (the shared Hilbert transformer, used
by both `AudioIqSource` and `manta-testkit`'s Watterson vector rendering)
and `manta-testkit → coppa-channel` (Watterson fading, see the M1
pinned-decisions doc).

The graph shows `[dependencies]` only; dev-only edges (for example
`manta-cli → coppa-channel` and `manta-engine → manta-testkit`) are test
fixtures and left out.

Inside `manta-cli`, `src/main.rs` holds the clap tree (`Cli`, `enum Command`)
and the dispatch in `run_command`. MAN-548 moved each piece of the daemon's
wiring into its own module
([decision record](docs/DECISIONS/2026-11-08-man548-main-rs-split.md)):

- `run_cmd.rs`: `RunArgs` (the `run`/`listen` flags) and `run`, the daemon.
- `source_spec.rs`: `LiveSourceSpec`, source opening and the source warnings.
- `recording.rs`: `--record-iq` and `--record-required` checks, start, finish and report.
- `cli_parse.rs`: the clap `value_parser` functions and their ranges.
- `session_epoch.rs`: the session epoch and spot-id nonce for replays.
- `resolve.rs`: `CliOverrides`, `Resolved`, `resolve` and `spec_from_file`.
- `daemon_client.rs`: `manta status`'s client and the `http_get` that
  `manta health` shares.
- `spot_server.rs`: `start_spot_server` and its `SpotServerParams`.

Unit tests do not sit inline in these files. Each module's tests are in
`src/<module>/tests.rs`, the tests of what stays in `main.rs` are in
`src/tests.rs`, and fixtures that two or more of them share are in
`src/test_support.rs`. `crates/manta-cli/tests/module_layout.rs` checks this
layout.

### Reused from coppa vs. new

| Capability | Source |
|---|---|
| FFT (`FftProcessor`) | **reuse** `coppa-dsp::fft`'s forward plan, run in place with the channelizer's own scratch (MAN-117) |
| FIR design (PFB prototype) | **new** (`manta-dsp::proto`) — `coppa-dsp::filter` ships only `RrcFilter` (SPEC §10.1) |
| Envelope normalization | **new** — per-track fixed reference scale; `coppa-dsp::agc` not used in the decode path (SPEC §10.2) |
| Channel impairments for tests (AWGN, freq offset, fading, **Watterson HF**) | **reuse** `coppa-channel` |
| Audio-device input (single-channel mode) | **reuse** `coppa-audio` (cpal) — no automatic resampling; source must run natively at exactly 48000 Hz (M1 pinned decisions doc) |
| Real-to-analytic Hilbert conversion | **new** (`manta-dsp::hilbert`) — used by both live audio input and offline Watterson vector rendering |
| Polyphase filterbank channelizer | **new** (`manta-dsp`) — coppa has no channelizer |
| Order-statistic noise-floor estimator | **new** (`manta-dsp`) |
| CW keying/timing/Morse decode | **new** (`manta-decode`) — dit's algorithms, ported & headless |
| Callsign/spot validation | **new** (`manta-spot`) |
| DX cluster telnet protocol | **new** (`manta-server`) |

coppa crates are consumed as git dependencies (path deps during co-development in
this workspace-of-workspaces). If coppa publishes to crates.io first, switch to
versioned deps.

## 3. Input layer (`manta-input`)

One trait, six implementations:

```
trait IqSource: sample_rate(), center_freq_hz(), rf_passband_hz(), read(&mut [Complex32]) -> …,
               take_discontinuity(), take_missing_samples(), take_unknown_gap(),
               acquisition_start_offset(), health_counters(), …
```

- **SoapySDR** (`soapysdr` crate, feature-gated `soapy`): RTL-SDR (2.4 MS/s max,
  8-bit), Airspy HF+ (768 kS/s, the reference device), SDRplay. Runtime device
  selection by driver string. Feature-gating keeps the core buildable without the
  native SoapySDR library (CI, contributors without hardware). In `manta-cli`,
  `soapy_opts` is the one module that names the feature: its `SoapyArgs` flags
  exist only in a `soapy` build, and the `SoapyOpts` settings exist in every
  build (MAN-550).
- **OpenHPSDR** (UDP, both protocols, in every build): protocol 1 ("Metis":
  Hermes-Lite 2 and Pavel Demin's Red Pitaya and QMTech images) and protocol 2
  (ANAN-class: Hermes, Angelia, Orion, Orion II, Saturn/G2), behind one
  `hpsdr` source type. Under `--hpsdr-protocol auto` the open sends a directed
  discovery probe to the configured host and picks the protocol from the
  answer. Protocol 2 streams on one unconnected socket that demultiplexes by
  the radio's source port: DDC0 IQ arrives from `port + 11`, a port manta never
  sent to. Its datagrams are numbered, so a short loss is reported through
  `IqSource::take_missing_samples()`: `listen` advances its sample clock
  without closing tracks, and a loss of 0.5 s or more, or a radio restart,
  goes through `take_discontinuity()`. Pure UDP/std plus `socket2`, with no
  native-library dependency. The wire facts are pinned against reference
  sources (`docs/DECISIONS/2026-09-02-hpsdr-hermes-protocol-spike.md`,
  `docs/DECISIONS/2026-10-19-man305-hpsdr-protocol-2-input.md`), not yet
  confirmed against live hardware. With `[input].auto_attenuation`, the
  protocol-2 source also reads the radio's high-priority status datagram and
  drives ADC0's step attenuator on overload
  (`docs/DECISIONS/2026-10-27-man308-hpsdr-auto-attenuation.md`).
- **ka9q-radio (radiod) channel** (RTP over UDP multicast, no feature gate):
  joins the multicast data group of one existing radiod IQ channel and reads
  its sample rate, encoding, frequency and filter edges from the per-channel
  status packets radiod sends to that group, so the operator sets none of
  them. Pure std plus `socket2`, in every build. The wire facts are pinned
  against ka9q-radio's documentation and headers, not yet a live radiod
  ([docs/DECISIONS/2026-10-13-man140-ka9q-radio-input.md](docs/DECISIONS/2026-10-13-man140-ka9q-radio-input.md)).
  Its RTP packets are numbered, so a short loss is counted from the RTP
  timestamp and reported through `IqSource::take_missing_samples()`, and a
  loss of 0.5 s or more goes through `take_discontinuity()`; a read ends at
  the loss
  ([docs/DECISIONS/2026-11-10-man529-kiwi-ka9q-lost-packet-clock.md](docs/DECISIONS/2026-11-10-man529-kiwi-ka9q-lost-packet-clock.md)).
- **KiwiSDR client**: the kiwisdr websocket IQ protocol (12 kHz IQ per channel,
  resampled to 12 kS/s, or 24 kS/s for FT8/FT4) —
  narrow, but gives instant worldwide receiver access for development and lets
  low-budget nodes contribute spots. Its SND frames are numbered, so a short
  loss is converted to output samples at the negotiated rate and reported
  through `IqSource::take_missing_samples()`, and a loss of 0.5 s or more goes
  through `take_discontinuity()` (MAN-529).
- **File playback**: WAV (via `hound`, matching coppa): Float32 or
  16/24/32-bit integer PCM, streamed from disk, so memory does not grow with
  the recording
  ([docs/DECISIONS/2026-10-14-man119-streaming-wav-and-real-audio-corpus.md](docs/DECISIONS/2026-10-14-man119-streaming-wav-and-real-audio-corpus.md)),
  and raw interleaved
  `f32`/`i16` IQ with a small JSON sidecar for rate/center-freq. Drives the entire
  test strategy; the daemon must run identically from file and live SDR.
- **Audio passband** (via `coppa-audio`): 48 kHz real audio from a rig's RX audio,
  Hilbert-transformed to analytic. Degenerate ~3 kHz "wideband" mode; exists
  because it makes manta useful to people with zero SDR hardware, and it is the
  M1 bring-up path. The front end is a 511-tap analytic FIR, and the source
  declares a 600 Hz DC/Nyquist spawn guard (`IqSource::analytic_guard_hz`)
  where its image rejection is not guaranteed; tones that close to DC or
  Nyquist start no track (MAN-273, see
  docs/DECISIONS/2026-10-16-man273-hilbert-image-guard.md).

**Sample-rate assumptions.** Design center: 96–192 kS/s complex (covers any HF CW
band segment; CW allocations are ≤ 100 kHz wide). Supported ceiling: 768 kS/s
(Airspy HF+ full span). The channelizer parameterizes N to hold channel spacing
near 100 Hz regardless of input rate (§4). Several bands, or several segments
of one band, run as several inputs of one daemon (MAN-13): each `[[input]]`
entry -- an SDR, a ka9q-radio channel, a KiwiSDR channel -- gets its own
thread with its own channelizer, track manager and decoder pool, and every
input feeds one shared validator, so the repetition gate and the 10-minute
dedupe see every input's reports and a station two inputs hear is spotted
once. Inputs share one clock at the highest input rate and interleave their
track ids; see `manta-engine::multi` and
`docs/DECISIONS/2026-10-15-man13-multi-input-daemon.md`. MAN-307 groups
HPSDR entries by configured host and port. `manta-cli::hpsdr_group` owns one
startup/reconnect generation per radio, probes shared HL2 capacity before
control I/O, and supplies one source per DDC to those existing front ends.
Endpoint aliases are rejected before control I/O. Retirement joins the old
receive worker, which also sends the keepalives, before a replacement starts;
stale readers cannot retire or publish into a newer generation. Each DDC queue
retains at most two seconds
of native IQ. Eviction reports an exact per-receiver discontinuity and queue
counter. Decimation resets filter history and converts gaps with carried
remainders. Acquisition timing is captured at the radio's start command;
buffered samples and discarded old-generation samples are accounted for once.
See `docs/DECISIONS/2026-10-19-man307-hpsdr-multiple-receivers.md`.

**Input conditioning** (MAN-203): `manta-dsp::condition` is an optional chain
the channelizer runs on each new sample right after the MAN-234 sample guard
(SPEC §1.3 step 0a), set by `PipelineConfig::conditioning`. Each stage is off
(the default, bit-identical to no chain), observe or apply, records the
samples it touched as spans with counters, and has an exact inverse. The
stages are impulse suppression (isolated runs of up to 4 samples repaired by
interpolation, with a 21-sample lookahead the channelizer's window watermark
honours), DC removal (a 5 Hz blocker), then fixed calibrated IQ correction
(MAN-494). The tone meter reads final post-DC samples before correction; the
mirror monitor reads each hop and never supplies coefficients. Each input
carries its own calibration. `check` never conditions, so
it reports the raw receiver. See
`docs/DECISIONS/2026-11-03-man203-reversible-input-conditioning.md`.

**Variable-width capture** (issue #169): an optional decimation stage
(`manta-dsp::decimate::Decimator`, wrapped as
`manta-input::DecimatingSource`) sits between a live `IqSource` and the
channelizer.
Operators select a narrower effective capture rate via
`--capture-rate-hz`; the SDR still opens at its best native rate, and a
cascade of Kaiser-windowed halfband FIR decimate-by-2 stages narrows it
down before the channelizer ever sees it. Only exact power-of-two
factors are supported (no general resampling), and the resulting rate
must itself satisfy the channelizer's `fs/93.75` table constraint.
Motivated by live-hardware field evidence (2026-09-09) that a narrower
capture bandwidth can improve real-signal detection on some hardware.

All sources normalize to `Complex32` at the native rate. The decode loop
pulls them with a blocking `IqSource::read()` (§10); no manta crate puts a
ring or an input thread between source and channelizer, so a slow batch
delays the next read, and samples a device cannot buffer meanwhile are lost
before manta sees them. The one ring on the input path is live audio's
8192-frame (~170 ms) capture ring: since MAN-530 manta owns the cpal stream
on a dedicated owner thread and its callback pushes index-tagged frames into
a private `rtrb` ring (coppa stays pinned at `f8a4d16d`; its `CpalSource` is
no longer on the live path). Every frame the full ring rejects is counted in
`InputHealthCounters` (`manta_input_queue_dropped_samples_total`, and one
`manta_input_gaps_detected_total` per contiguous loss), and the read that
starts after the hole reports it to the engine at that exact sample (see
"Unknown-length gap" below and
`docs/DECISIONS/2026-11-09-man530-audio-ring-overrun-visibility.md`).
Distinct and shipped earlier (MAN-56): HPSDR's wire-level UDP packet
loss/malformed-datagram counters (`manta_input::InputHealthCounters`, §8) —
a different layer (lost/rejected datagrams before demux, not ring
backpressure after it).

**Reconnect (MAN-73).** A live source's `IqSource::read()` can fail -- a
stalled Kiwi socket, an HPSDR stall-escalation, a dropped audio device.
`manta-cli` wraps every such source (not file replay) in
`ReconnectingSource`, which reopens it with `manta-server::backoff`'s
1s-60s policy instead of letting the error reach `listen()` and end the
process. Samples lost to the outage are reported once via the trait's
`take_discontinuity()` method; `manta_engine::listen` responds by closing
the current track segment and starting a fresh one with the sample clock
advanced by the gap, so spot timestamps stay wall-clock-true with no
audio spliced across the gap and no zero-fill (see
`docs/DECISIONS/2026-10-05-man73-source-reconnect.md` for why zero-fill
was rejected). The gap ends where the reopened device started streaming,
which each driver reports as `IqSource::acquisition_start_offset()`, not
where its open call returned: samples it buffered while still opening are
returned as data and must not also count as outage, or every later spot
is stamped late by the reopen time (MAN-259,
`docs/DECISIONS/2026-10-16-man259-acquisition-anchored-outage.md`). A stop
while the source is down (MAN-258) ends the stream with the outage still
pending, so the open tracks close with the same outage teardown and no new
segment starts. File replay is exempt: its errors and EOF must reach
`listen()` unchanged for byte-identical replay. Each reopen runs on its own
short-lived `reopen-<kind>` thread, so a stop request during an outage
abandons it and `read()` returns EOF within ~100 ms; the client drain,
which starts only after `listen()` returns, therefore no longer waits for a
stalled DNS lookup, connect or driver open (MAN-252).

**Unknown-length gap (MAN-202).** A loss with no sample count (a SoapySDR
driver overflow) is reported by `IqSource::take_unknown_gap()`, never as
`take_discontinuity(Some(0))`. The engine loops take all three gap hooks
through `manta_input::ReadContinuity::take`. An unknown gap neither moves
the sample clock nor rebuilds the segment: `TrackManager::note_input_gap`
invalidates each track's run-level decode state at the first hop holding
a post-gap sample, so the character the gap cut is dropped rather than
misread. See `docs/DECISIONS/2026-11-01-man202-unknown-length-input-gaps.md`.
Live audio (MAN-530) reports a capture-ring hole of `k` frames on the first
read that starts after it, never earlier, so buffered pre-hole audio is
decoded first: `k` below 24000 (0.5 s) is `take_missing_samples(Some(k))`
plus `take_unknown_gap()`, and 24000 or more is `take_discontinuity(Some(k))`
alone. No returned buffer straddles a hole.

**Paced and looping replay (MAN-269).** File replay normally runs as fast
as the machine decodes. `run --realtime` (`input.realtime`) wraps the file
source in `manta_input::PacedSource`, which sleeps after each read until the
recording's own clock (cumulative samples / `sample_rate()`, started at the
first read) has caught up, so a 120 s file keeps the servers up for 120 s
and a spot reaches the wire when it would have live. `run --loop`
(`input.loop`) adds `manta_input::LoopingSource`, which reopens the file
through the same `LiveSourceSpec::open` at each end and fails if a later
pass changes sample rate or centre frequency; `--loop` implies `--realtime`.
The loop sits inside the pacing, so one clock spans every pass, and the wrap
reports no discontinuity (that would restart `listen()`'s calibration fill
forever on a file shorter than 2 s). Both decide only when samples arrive,
never which, so paced output is byte-identical to unpaced output. Both
flags are refused for a live source, and `soak`/`doctor` ignore the keys.
Separately, `WavIqSource::open` rejects an IQ WAV declaring 0 Hz or more
than 10 MS/s (`MAX_IQ_WAV_RATE_HZ`) before reading samples, so a shape-valid
but absurd header rate cannot reach the rate-sized allocations downstream.
See `docs/DECISIONS/2026-10-10-man269-paced-looping-replay.md`.

IQ files and recordings (MAN-309): `open_iq_file` picks a manta recording
(`RecordedIqSource`, found by its `PATH.meta.jsonl`), headerless cf32/ci16
(`RawIqSource`, rate and centre from the command line or `[input]
iq_format`/`sample_rate_hz`) or an IQ WAV. A recording restores the
recorded source's rate, centre, passband, trusted band and analytic guard,
and replays each recorded gap once through `take_discontinuity`, which
both `listen` and the offline `decode_source` turn into a new segment
(fresh channelizer and track manager, clock advanced past the outage). `RecordingSource` wraps the final source `run` hands
to `listen` (`--record-iq`): reads pass through unchanged while a bounded,
non-blocking queue feeds one writer thread per recording, which stops the
recording rather than make the decoder wait. A required recording
(`--record-required`, MAN-617) instead sets the run's stop flag and closes
its prefix at the last complete frame. Format and failure handling:
`docs/GUIDES/iq-recording.md` and
`docs/DECISIONS/2026-10-19-man309-iq-recording-and-replay.md`.

## 4. Channelizer (`manta-dsp`)

**Implemented** as of M2 sub-project 1 (`manta-dsp::channelizer`) -- the
design below is now built, not just decided.

**Decision: 4×-oversampled polyphase filterbank (PFB), ~100 Hz channel spacing,
detection on channel powers, decoders attached only to active channels.**

- N = input_rate / ~93.75 Hz, rounded to a power of two: N=1024 at 96 kS/s,
  N=2048 at 192 kS/s, N=8192 at 768 kS/s. Channel spacing = rate/N ≈ 94 Hz.
- Prototype lowpass: Kaiser-designed FIR (new code, `manta-dsp::proto` — see
  SPEC §1.2), 8 taps/branch,
  passband ~140 Hz — each channel fully contains a CW signal up to ~45 WPM
  (occupied BW ≈ 4·WPM Hz ≈ 180 Hz at 45 WPM spans ≤ 2 channels; the decoder reads
  the peak channel, and the 50%+ spectral overlap between adjacent channels means
  no signal is lost straddling an edge).
- **4× oversampled outputs** (hop = N/4): per-channel output rate ≈ 375 Hz. At
  40 WPM a dit is 30 ms ≈ 11 samples — comfortably enough for envelope timing.
  2× (187 Hz, 5.6 samples/dit) was rejected as too marginal for QSB'd fast CW.
- Implementation: polyphase FIR commutator + one N-point FFT per hop
  (the forward plan `coppa-dsp::fft::FftProcessor` builds, run in place with
  a scratch the channelizer owns, MAN-117; folded slab by slab with the
  rotation as the write index, and `process_into` recycles the hop buffers,
  MAN-527). Frequency-domain output magnitude² feeds the
  detector directly — the PFB *is* the spectrum analyzer; no separate FFT path.

**Detector / track manager.** Per-channel noise floor by order statistics
(median of channel power over a sliding ~10 s window — median, not mean, so CW
keying doesn't inflate its own floor). A channel goes *active* when smoothed power
exceeds floor + threshold (default 6 dB) with hysteresis (3 dB drop + 5 s hang to
survive QSB and inter-word gaps). Active channel ⇒ a **track** (center channel ±1
neighbor, combined by max-power selection) ⇒ a decoder is leased from the pool.
Track cap (default 1200, MAN-166: raised from 500, which was never
stress-tested against real contest-band signal density and was pinned at
its ceiling for the entire duration of a real 15-minute recording,
`docs/DECISIONS/2026-09-09-man166-confirm-hops-and-track-cap.md`) with
lowest-SNR eviction; evictions are counted and reported (no silent
coverage loss).

RTTY (MAN-314): a two-tone FSK detector (`manta-dsp::fsk`) reads the same
per-hop power and floor. A tone pair with anti-correlated per-hop SNR, a
constant envelope and a standard shift (170/200/425/450/850 Hz) that lasts
`detector.rtty_dwell_ms` (20 s) is marked as RTTY. No CW track starts on
its tones (± 1 channel) or on splatter-level candidates nearby, and open
tracks on its tones close. The marked set is reported in `decode --json`,
the `run` log and the `manta_rtty_signals{band}` gauge. SPEC-decode-core.md
§2.6 is normative.

**Guarded cancellation (MAN-204, offline experiment).** `manta-dsp::cancel`
estimates a strong keyed station's received waveform from raw IQ and checks
whether subtracting it would uncover a neighbour; `manta-engine::cancel`
runs it around an unchanged `decode_samples` and decodes the residual with a
separate validator. It sits outside the data flow above: nothing in `decode`,
`run` or `listen` calls it, and no recovered identity reaches any output. See
[the decision record](docs/DECISIONS/2026-11-03-man204-guarded-two-stage-cancellation.md).

**CPU budget** (the reason this whole design is viable):

| Stage | Cost at 192 kS/s | Notes |
|---|---|---|
| PFB FIR (8 taps/branch, complex) | ~12 MFLOP/s | 192k samples × 8 CMACs |
| FFT (2048-pt, 375/s) | ~42 MFLOP/s | 5·N·log₂N per FFT |
| Detection (power, medians) | ~5 MFLOP/s | incremental order statistics |
| 300 active decoders @ 375 Hz | ~10 MFLOP/s | envelope + state machine is cheap |
| **Total** | **< 100 MFLOP/s** | **≪ 1 core**; a Pi 4 core does ~5 GFLOP/s |

Even at 768 kS/s the pipeline stays under half a core; the machine's job is I/O,
not math. This budget is enforced by `criterion` benches in CI (M2 acceptance).

## 5. Per-channel decoder (`manta-decode`)

The wideband, headless port of dit's proven single-channel chain. Classical
first; ML is a fusion stage later (M4), exactly as dit evolved.

Per track, operating on the ~375 Hz complex channel stream:

1. **Envelope**: |x| → per-track fixed reference scale (SPEC §3.1; coppa's
   block AGC is not used) → smoothed magnitude.
   (A separate tone-finder stage is unnecessary here — the PFB already did the
   frequency selection.)
2. **Keying detection**: dual-rail noise/signal EMA estimators → key-down/
   key-up decisions from an additive band about the rails' linear-amplitude
   midpoint (SPEC §3.2/§3.3; superseding the geometric mean this section
   originally described — a geometric-mean threshold sits closer to the
   noise rail as apparent keying depth grows, biasing every measured mark
   long, worse at higher SNR and near a channel edge; see
   `docs/DECISIONS/2026-09-07-man103-keying-edge-placement.md`) → debounce.
3. **Speed tracking**: online 2-means clustering of mark durations into
   {dit, dah}; WPM = 1200/dit_estimate_ms (a symmetric mark/gap period
   estimate, SPEC §4.1a — not dit_ms directly, which stays uncorrected for
   the classification/likelihood consumers that want it), tracked with EMA.
   Handles 10–40+ WPM and drift; Farnsworth spacing tolerated by decoupling
   inter-element and inter-word gap
   thresholds (dit's speed-detector lesson). An optional bank of up to three
   speed hypotheses (MAN-544, `timing::bank`, off by default) can replace
   the tracker after a speed step or a mis-locked opening (legacy and
   edge-legacy engines).
4. **Element→character decode**: marks/spaces classified against the tracked
   timing model with per-element likelihoods, then a **beam search (width 4) over
   the Morse code tree** — small-Viterbi rather than hard thresholding, so a
   marginal dit/dah keeps both hypotheses alive until character boundary. Emits
   characters with confidence.
5. **(M4, research-dependent) ML decoder**: small CTC model on the channel
   envelope, fused with the classical decoder by adaptive confidence weighting —
   a direct port of dit's fusion-engine design (sliding-window accuracy
   tracking, EMA-smoothed weights, weight floor). Training corpus comes from
   `manta-testkit` synthesis + RBN-validated on-air recordings. The classical
   decoder must ship first and defines the accuracy baseline the ML stage has to
   beat under QRM/QSB (measured, not assumed).

Decoder output: timestamped character stream + WPM + SNR + confidence per track.

## 6. Spot validation (`manta-spot`)

Decoded text is noisy; validation is what makes spots trustworthy. Pipeline per
track, over a rolling text window:

No spot is ever emitted before a track's first `TrackMeta` event (SPEC §5, 1 Hz
cadence) — until then `freq_hz`/`snr_db` hold bogus `0.0` defaults, and a spot
carrying them would poison both the emitted record and dedupe's frequency
bucket. The old ≥2-repetition gate hid this by construction (reaching two
repetitions takes long enough that real telemetry always arrived first); the
BEACON/allowlist exemptions below removed that incidental protection, so it is
now an explicit invariant checked before any candidate is evaluated (MAN-28).
A candidate held back by this gate is retried the moment `TrackMeta` arrives
(not left waiting on a `WordBoundary` that a short, already-finished
transmission may never produce again).

1. **Exchange grammar** (`manta_spot::exchange`, MAN-201): a finite-state
   read of the decoded window gives every callsign occurrence one role:
   `self_id` (the sending station), `addressee`, `relayed_mention` or
   `uncertain`. It recognizes `CQ`, `TEST` and contest fillers (an enumerated
   set, e.g. `CQ WPX`, MAN-104), `DE`, `UP`, sign-offs, RST and serials,
   queries, corrections and `V V V`. A `CQ` or `TEST` types a call only when
   it leads straight into it; a bare `TEST` after a sign-off such as `TU`, or
   between two different callsigns, is ambiguous. Only a `self_id` occurrence
   with a spot form is a candidate, so `DE W1AW DE K1ABC K` spots K1ABC.
   With `[spot] contest_names` (MAN-712, default off), prefix-shaped names
   continue the CQ frame, fused CQ is split from a call, and unframed
   `CQ9A TEST` is not CQ9A's CQ
   ([decision](docs/DECISIONS/2026-12-21-man712-prefix-contest-names.md)).

   A turn ends at `K`, `KN`, `BK`, `AR` or `SK`, and after 5 s with no decoded
   character; frames and mentions never cross a turn end. One exception
   (MAN-490): an `AR`/`SK` glyph decoded *inside* a word, between two
   characters, in a word that is call-shaped but not a plausible call with the
   glyph stripped (`N<SK>NXI`), is a garbled character, not a turn end. The validator keeps
   its position, and a clean repeat right after it (`N3NXI`) takes the damaged
   copy's `CQ`/`DE` frame when dropping the repeat's character at that
   position spells the damaged copy exactly. Nothing else is skipped: one
   damaged word, one glyph, one character, no correction, turn end or other
   word crossed, and a following `DE`, report or query, or another station's
   self-ID earlier in the turn, keeps its rule. A call is decided
   once it is settled: another word follows its run, its turn ends, or the
   track ends. An input that stalls or fails closes its tracks, so it settles
   their last calls too. A settled role is latched on its word, and a spot
   keeps the call's own timestamp. Silence is measured from the decoder's
   newest character, held or released, so a word the MAN-317 prior still
   holds is not silence.

   `<call> T` is the decoded shape of an NCDXF-style power-step beacon the
   decoder can't resolve past a single trailing dash (MAN-37). A lone `T` is
   the most common noise decode in CW, so the shape alone is not beacon
   evidence: it is a `BEACON` candidate only for an allowlisted call, and any
   other plausible call records `beaconNoEvidence` (MAN-201). It is also
   suppressed whenever a bare `CQ`/`TEST`/`DE` token appears anywhere in the
   window (a complete decoded word, not a substring glued to punctuation
   inside one), a deliberately coarse guard. Each occurrence that guard costs
   is counted once, as `SuppressionCounts::power_step_guard` (§8); an
   occurrence already evaluated as a Beacon before the guard appeared is not
   a loss and is not counted. Role and context determine spot type (CQ / DE /
   BEACON) — RBN spots carry this flag. The allowlist skips plausibility and
   repetition, not role: a listed call heard only as the station called or
   mentioned is not spotted. See
   `docs/DECISIONS/2026-11-02-man201-callsign-roles.md`.

   **Spot annotations (MAN-272).** Each completed word is also scanned for
   an RST (the cut number `N` read as `9`, so `5NN` is `599`) and for
   `QRL?` (`manta_spot::message`). A spot carries its track's latest report
   and a sticky QRL? flag, read from the emitting track when the spot is
   built. **Neither gates any validation step, and neither crosses a track
   merge**: a merge loser's annotations end with its state, like its words.
   See `docs/DECISIONS/2026-10-16-man272-rst-and-qrl-on-spots.md`.

   **1x1 trailers (MAN-638).** A sender who keys the go-ahead `K`, or a dit
   `E`, a character gap after a US 1x1 call gets one decoded word (`W2TK`).
   Whatever the `[spot] resegment` setting, the validator splits such a
   completed word (`resegment::split_trailer`) before the ledger or a role
   sees it, so the call spots and the `K` ends the turn. Only a 4-character
   word whose first three are an accepted `K`/`N`/`W` digit-letter call is
   split, unless MASTER.SCP or the operator allowlist holds the whole word.
   An unlisted US 1x1 call (`K`, `N` or `W`, a digit, a letter) needs the
   listed tier's 3 repetitions, not 5
   (`pattern::Table::admission_tier`, step 4). See
   `docs/DECISIONS/2026-12-18-man638-one-by-one-trailer-split.md`.
2. **Callsign plausibility**: structural grammar (prefix-digit-suffix, portable
   designators `/P /QRP /3` or a call area plus a state or province such as
   `W1AW/4FL` (MAN-824), or a DXCC prefix before the home call such as
   `9H/W5AU`, MAN-644), which also rejects, by exact match, a fixed
   list of non-callsign CW conventions (`5NN`, `599`, `TEST`, `TU`, `QRZ`,
   `AGN`, `K`, `KN`, …; MAN-105), regardless of cty.dat, then prefix
   lookup against **cty.dat**.
   A call with an unallocated prefix is rejected. Operators can replace the
   bundled table with `--cty` / `[spot] cty_path`. Live commands warn when
   the built-in copy is more than 180 days old (MAN-79). `cty.dat` is
   also joined, on that same primary-prefix field, against a small vendored
   ADIF DXCC entity-number table (`data/dxcc.tsv`, MAN-136) — refreshed
   together, see `crates/manta-spot/data/SOURCES.md` — which is what lets
   `manta-server`'s JSON stream populate `dxDxcc`/`deDxcc` (§7).
3. **SCP cross-check** (optional, default on if file present): membership in
   `master.scp` (contest super-check-partial list) *raises* confidence; absence
   only lowers it (new/rare calls must still spot, not just well-known ones).
   `--scp` / `[spot] scp_path` supplies a replacement known-callsign list.
4. **Repetition requirement** (MAN-95): within 90 s a call needs 2 distinct
   messages for a common pattern, 3 for a listed pattern and 5 for an
   unlisted pattern. An unlisted US 1x1 call (`K`, `N` or `W`, a digit, a
   letter) counts as listed (MAN-638): MASTER.SCP does not carry these
   special-event calls. `[spot].validation_level = "minimal"` restores flat 2;
   the default is `"normal"`. Patterns keep the first 3 characters literal
   (2 for letter-digit-letter, 4 for digit-letter-letter), then replace
   later letters with `@` and digits with `#`. Portable suffixes are ignored.
   The independent `data/patterns.lst` is derived from vendored MASTER.SCP:
   `+` means at least two calls share that pattern; a plain entry means one.
   `--patterns` / `[spot].pattern_path` replaces it. Changing `--scp` alone
   does not change the pattern table. With `[spot].pattern_url` set and
   `refresh_lists` on, `run` from a live receiver downloads a replacement
   (manta's format or RBN's `Patt3Ch.lst`) every 7 days and swaps it in
   through the third `ReferenceLists` cell (MAN-542,
   `docs/DECISIONS/2026-11-09-man542-pattern-list-refresh.md`). CW operators repeat their calls;
   single decodes are overwhelmingly garble. **Deviates from "the same track" (MAN-166,
   `docs/DECISIONS/2026-09-09-man166-confirm-hops-and-track-cap.md`)**: a
   real signal's `track_id` changes across a close+reopen, so repetition is
   tracked per frequency instead, with a minimum-gap check across
   *different* track_ids to still reject two tracks concurrently decoding
   one real transmission as a false second confirmation — see
   `crates/manta-spot/src/gate.rs`. Confidence = f(decoder confidence,
   repetitions, SNR, SCP/cty hits). **Exemption**: messages already
   type-tagged `BEACON` by step 1's context parse skip this gate entirely
   — NCDXF-style beacons ID once per power-step cycle and legitimately
   won't repeat within the window (MAN-28). **"Distinct" requires separate
   messages** (MAN-100): two decodes of the same text count as one
   repetition, not two, unless they clear `MIN_MESSAGE_WORD_GAP` (3)
   decoded words apart **or** `MIN_MESSAGE_TIME_GAP_SECONDS` (60 s) of
   `sample_ts` apart (MAN-100 remediation C2) — SPEC's own default payload
   template repeats the callsign back-to-back within a single transmission
   (`CQ CQ DE <CALL> <CALL> K`), and without the word-gap half of this rule
   that one message's fading-corrupted double utterance alone could
   satisfy the gate; without the time-gap half, a short ID (e.g.
   "DE `<CALL>`") puts even two genuinely separate transmissions only 2
   words apart, which a word-gap-only rule cannot tell apart from one
   message's double utterance. A decode whose sample span overlaps one the gate already
   counted for that call (a replay, a second track on one signal) adds no
   repetition (MAN-200). With `[spot] repetition_fusion` on (default off),
   damaged copies of one station's CQ/DE/UP self-ID are aligned character
   by character and can together confirm the call a clear per-position
   majority reads, from as many separate messages as its tier needs
   (`crates/manta-spot/src/lattice.rs`,
   `docs/DECISIONS/2026-11-03-man200-repetition-evidence-fusion.md`).
   With `[spot] known_call_copies` set (default off), a CQ/DE self-ID of a
   MASTER.SCP call copied at 6 dB SNR or more is confirmed once that many
   separate transmissions of it, counted by the gate's own message rule,
   were copied exactly within 100 Hz and the last hour, whatever its tier
   (MAN-684, `docs/DECISIONS/2026-12-20-man684-known-call-copies.md`).
   With `[spot] misread_hold` on (default off), a call on no known-call list
   (MASTER.SCP, the `[spot] active_calls_path` snapshot, this node's
   canonical spots in the last hour) that is one edit from a call active
   within 100 Hz in the last hour of sample time, copied in fewer than three
   separate transmissions with the differing character below 0.80
   confidence, is admitted at `permissive` only and decided
   `withheld`/`misread` with the active call as `rival`; canonical outputs
   omit it, permissive outputs keep it (MAN-673,
   `docs/DECISIONS/2026-12-22-man673-probable-misreads.md`).
4b. **Cross-candidate variant arbitration** (MAN-100): before a candidate
   spots, it's checked against every other decoded, spottable-shaped word
   (one that itself passes steps 1's grammar/cty check) observed on the same
   track within the same 90 s window. It's withheld if a confusable,
   better-supported rival exists — confusable meaning a substring/superstring
   relationship or a shared ≥ 3-character prefix at edit distance ≤ 2;
   better-supported meaning strictly more message-distinct repetitions (ties
   broken by summed per-occurrence confidence), or the candidate being a
   strict prefix of a rival that has been observed at all (≥ 1 repetition
   of its own — shape decides once a rival exists, regardless of how
   little support it has; MAN-100 remediation round 3 reverted an earlier
   attempt to also require the rival to clear the same ≥ 2-rep floor a
   spottable candidate must, since that excluded the ticket's own
   measured "W6JQ"/"W6JQA" case) — and, symmetrically, a rival that is itself
   a strict prefix of the candidate never wins this comparison regardless of
   its own repetition count (MAN-100 remediation C1: shape decides a
   prefix-containment pair in both directions, not just when arbitrating
   the shorter form). This closes the gap that let a track spot both a
   real callsign and a fading-truncated fragment of it as if they were two
   different stations — measured on a 50-signal CCIR-poor pileup at an 18%
   busted-spot rate among distinct spotted calls, none of which `c_call`
   alone could distinguish (bogus and genuine confidence ranges overlapped
   completely). Purely subtractive: this step can only withhold a spot the
   rest of the pipeline would have emitted, never produce one, so it can
   never itself cause a false spot. Never fires against an
   operator-allowlisted callsign, one present in the bundled `master.scp`,
   or a `SpotType::Beacon` candidate (MAN-100 remediation C3) — the beacon
   exemption mirrors step 4's own repetition-gate exemption immediately
   above: a once-per-cycle beacon's rep count is structurally low, so a
   confusable rival's fading-corrupted repeat could otherwise outrank and
   permanently suppress the genuine beacon on rep count alone. All three
   exemptions trade toward recall on exactly the population RBN cares
   about, at the cost (measured as zero on the available multi-signal
   test scenes, for the allowlist/SCP pair) of occasionally letting a
   truncation or confusable variant of an exempt call through unarbitrated.
5. **Dedupe/aggregation**: key = (callsign, freq bucket ±0.3 kHz); suppress
   re-spots for 10 min unless SNR improves ≥ 6 dB or type changes. Emitted spot
   carries freq (from PFB bin + track centroid, ~10 Hz absolute accuracy), SNR,
   WPM, type, confidence. A sample-time sweep forgets dedupe entries once no
   candidate can fall inside their window (MAN-534).
6. **Callsign lookup (MAN-318, opt-in, live only)**: with `[callsign_lookup]`
   on, a spot that passed every step above is checked against QRZ.com
   through `manta_spot::CallsignLookup`. A call QRZ.com does not list is
   withheld (`lookupNotFound`); one without an answer yet is held
   (`lookupPending`) for at most 10 s, then published, unverified if QRZ.com
   never answered. Answers are cached 24 h; `[spot].allowlist` calls skip
   the step. A file replay never runs it. See
   `docs/DECISIONS/2026-10-27-man318-callsign-lookup.md`.

**Operator allowlist (Watch List)**: a callsign the operator explicitly lists
bypasses step 1's context-parse requirement too — not just steps 2
(grammar/cty) and 4 (repetition) — since a listed callsign with no
recognized CQ/DE/UP/beacon framing (tagged type `Unknown`) is exactly the
primary real-world case: an NCDXF beacon transmits its callsign followed
by power-step dashes, no framing words at all. Evaluated independently of
context parsing, not as a lower-priority fallback: a stale, already-
processed context match elsewhere in the rolling word window never blocks
discovery of a different, freshly-allowlisted word (`Validator::candidates`
gathers both per event). An immediate `Unknown`-typed spot is not final: if
a trailing word later completes a real context pattern for the same word
(e.g. `<call> UP` -> `De`), that reclassification is emitted as a second
spot via dedupe's existing type-changed override (step 5) -- an
already-processed word is not permanently locked to its first type.
Reclassification requires a genuinely younger word: `manta-spot::context`
returns not just a candidate/type but the byte span of every word that
determined it, which the validator maps back to word identities and their
insertion order; a later classification is only accepted when it involves
a word strictly newer than any that produced the previous one. This is
what makes reclassification promotion-only in practice -- a word is never
downgraded (to `Unknown`, or between two real context types) just because
an older framing word ages out of the rolling window, since aging out
never introduces a *newer* word, only removes an old one. Legacy
precedent: CW Skimmer's Watch List (Aggregator manual Appendix A2), which
exists specifically for calls that wouldn't otherwise pass automatic
validation (MAN-28). Dedupe (step 5) still applies.

**Noise-track gate (MAN-639).** An allowlisted single copy, the one
admission that publishes `tentative`, is withheld as `noiseTrack` when the
track's retained 16-word window, excluding the candidate's own word, is
dominated by E/T noise words: at least three words made only of `E` and
`T`, and a strict majority of the window's words. The window is read when
the candidate is decided, on the ordinary and the refinement paths alike,
and each withhold is counted (`SuppressionCounts::noise_track`).
Repetition, station memory, signoff, fusion and beacons carry their own
evidence and do not consult it. See
[MAN-639](docs/DECISIONS/2026-12-18-man639-noise-dominated-single-copy-suppression.md).

**Observation record (MAN-207).** Every decision passes one boundary,
`Validator::decide`, which counts it by reason in the validator's
`ObservationLog` (`manta_spot::observation`); a settled call occurrence its
MAN-201 role kept from ever becoming a candidate (an addressee, say) is
counted by role. By default the log keeps those counters only;
`Validator::with_observations` can make it keep records (call, reason,
role, turn, scores, sample and frequency spans, and links to the
occurrences the repetition gate counted, plus a `notCandidate` record per
role-skipped occurrence) or records plus each word's text trace. A later decision about the same occurrence (reclassification, a
settled beacon or lookup, a refinement) appends a record that supersedes
the earlier one and never rewrites it. Records are capped and expire by
sample time. See
[MAN-207](docs/DECISIONS/2026-11-03-man207-observation-record.md).

## 7. Output layer (`manta-server`)

- **Telnet DX cluster server** (default :7300): on connect, sends a CW-Skimmer-
  shaped greeting banner (software name/version, operator name/callsign/QTH/
  grid, then `Please enter your callsign: `), validates the login as a
  plausible callsign shape (not authentication — see Exposure policy below),
  then emits spots in RBN's fixed-column AK1A layout —
  `DX de W3XYZ-#:  14027.10  JA1ABC         CW    30 dB  28 WPM  CQ      0312Z`
  (frequency to 0.01 kHz ending at column 24, a 15-wide callsign column,
  time at column 71 — MAN-88, measured against a live
  `telnet.reversebeacon.net:7000` capture). `[server].line_format =
  "skimmer"` selects the CW-Skimmer-native variant (no mode column) for
  operators running manta behind W3OA's Aggregator, which expects CW
  Skimmer's own layout rather than the RBN relay's.
  Read-mostly protocol; enough command grammar (`sh/dx`, filters, `SKIMMER/
  SETT`, `BYE`, `sh/version`) for common clients — and RBN's own Aggregator —
  not to choke. An unrecognised or malformed command gets a fixed
  `Unknown command` reply, and `sh/version` gets `manta <version>`.
  Valid `sh/dx` queries with no results send no reply (no error, header or
  trailer).
  `sh/dx` follows Aggregator's documented forms: `sh/dx N` is a count and
  `sh/dx Nm` a minutes window, never a band. Either can take a ` CW`/` RTTY`
  suffix, and the manta extension `BAND <band>` selects a band. History
  retains a heard-time window (`[server].history_minutes`, default 30),
  with a floor of the newest 50 spots and a ceiling of 10,000. Bare `sh/dx`
  returns ten rows; loggers can request `sh/dx 30m`. Window changes need a
  restart. See [MAN-93](docs/DECISIONS/2026-10-11-man93-sh-dx-history-window.md)
  for retention and `docs/DECISIONS/2026-10-10-man92-telnet-commands.md`
  for query semantics.
  `set/dx/filter cq`, `band <list>` and `snr <n>` (combinable, e.g.
  `set/dx/filter cq band 40m,20m snr 10`) set a per-connection filter that
  governs the live stream, the shutdown drain and `sh/dx`, where it selects
  before the count is applied. A new `set/dx/filter` replaces the previous
  one; `set/dx/filter off` or a bare `set/dx/filter` clears every filter on
  the connection, `unique` included. `snr` compares the 500 Hz whole-dB
  figure the row prints, and a connection with `cq` set gets
  `SETT: vlNormal CQ ...`. Other connections are unaffected. See
  [MAN-546](docs/DECISIONS/2026-11-10-man546-telnet-client-filters.md).
  `SKIMMER/SETT` replies with validation level and the live decodable
  passband (`SETT: vlNormal 14000.0-14070.0`); Aggregator will not forward
  spots from a source that never answers it (Aggregator manual v6.0 §9.2).
  This is the RBN/aggregator compatibility surface — see
  `docs/DECISIONS/2026-09-07-man86-aggregator-sett-handshake.md` for the
  exact wire format and its primary sources. The
  SNR field is quoted in the 500 Hz reference bandwidth RBN/CW Skimmer use
  (MAN-102 / decision D3), converted from the decoder's native 2500 Hz
  measurement at render time — see `docs/SPEC-decode-core.md` §2.3.
  Telnet option negotiation (RFC 854 IAC) is stripped from the client's byte
  stream and refused — every option, always — so that clients which negotiate
  on connect can log in; manta implements no telnet options. See
  `docs/DECISIONS/2026-09-07-man87-telnet-iac-policy.md`.
- **JSON Lines stream** (TCP and WebSocket, :7301): full-fidelity spot objects
  (adds confidence, track id, decoder text context). This is the cqdx ingest
  surface; schema published in `dispensa` as a JSON Schema contract alongside the
  existing ecosystem contracts. Each spot also carries `rst` (its track's most
  recent RST, or `null`) and `qrlQuery` (the track sent `QRL?`), MAN-272's §6
  annotations, ahead of dispensa; the telnet line and the RBN uplink do not
  carry them. Every spot carries a non-null, real `dxDxcc`/
  `deDxcc` (an ADIF DXCC entity number, MAN-136) whenever the callsign
  resolves against `cty.dat`; when it doesn't, `dxDxcc`/`dxContinent`/
  `dxCqZone` (and their `de*` counterparts) carry named, out-of-domain
  `UNKNOWN_*` sentinels rather than `null` or a fabricated-looking value —
  see `docs/DECISIONS/2026-09-07-man136-dxcc-and-unknown-geography-sentinels.md`.
  `deGrid`/`deLat`/`deLon` are the operator's configured station position
  (`[server].operator_grid`/`operator_lat`/`operator_lon`), `null` when none
  is configured, never a `cty.dat` centroid (MAN-138; see
  `docs/DECISIONS/2026-10-11-man138-station-location.md`).
  Its `snr` field keeps the native 2500 Hz measurement (no 500 Hz conversion)
  alongside an explicit `snrRefHz` field naming that bandwidth, so a consumer
  of either surface never has to guess which convention it's reading
  (MAN-102 / decision D3). Every spot's `decoderVersion` is
  `manta-<version>+<commit>` (MAN-83): the commit is SemVer build metadata
  naming the exact binary, and the part before `+` is the release the
  decoder-output rule in `CHANGELOG.md` governs. See
  `docs/DECISIONS/2026-10-10-man83-build-identity-and-decoder-versioning.md`.
  Every connection opens with a `hello`, and spots and grades share a per-session
  `seq`; WebSocket clients resume with `?session=&since=` from their shared bounded
  history. See [SPOT-SCHEMA Transport](docs/SPOT-SCHEMA.md#transport) and
  [MAN-137](docs/DECISIONS/2026-10-14-man137-json-stream-resume.md).
- **Spot grades on the JSON stream (MAN-301)**: with `[rbn_compare]` enabled,
  the :7301 stream (raw TCP and WebSocket) also carries one `spotGrade`
  record per spot, published after the spot's comparison window closes
  (`window_secs`, default 180 s). It references the spot's `id` as `spotId`
  and grades it `match`, `disagree`, `elsewhere`, `none` or `unknown`
  against what RBN's skimmers reported. Spot lines are unchanged and have
  no `kind` key; a grade line always has `"kind":"spotGrade"` and
  deliberately no `dxCall`/`frequency`/`timestamp`, so a consumer that
  wants spots only skips lines with a `kind` key, and MAN-96's field-node
  scripts can never count a grade as a spot. Without the table the stream
  is byte-identical to before. Telnet and the RBN uplink never see grades.
  The grading engine (`manta_server::rbn_compare::grade`) is pure and
  deterministic; `manta grade` runs it offline over a node's `spots-*.jsonl`
  archive and RBN's daily CSV. See
  `docs/DECISIONS/2026-10-11-man301-live-rbn-comparison.md` and
  `docs/RUNBOOKS/rbn-comparison.md`.
- **Live-state stream (MAN-324, opt-in)**: with `[server].live_port` set,
  a fourth listener pushes what the node hears between spots, for
  dashboards: `bandState` (per-band noise floor, occupancy and decoding
  tracks, once per second of stream time), `trackState` (each track's
  frequency, speed, SNR, newest 128 characters of text and up to 8
  candidate calls with their support), `candidateDecision` (every
  validation decision with its reason, e.g. `withheld`/`repetition`, and
  for a spot the `:7301` `id` as `spotId`) and `trackClosed`. It has its
  own port and its own broadcast channel on `SpotBus` (4096 records deep),
  and runs the same `json_stream::serve` fan-out code as :7301 (raw TCP and
  WebSocket, 10 s write timeout, lag-means-disconnect), capped at 32
  clients. It binds `[server].live_bind_addr`, default `127.0.0.1`, because
  it has no password and carries every track's decoded text. Unset, no
  socket opens and the decode loop does no live work; set, records are
  serialized on the decode thread only while a client is connected, never
  block it, and never change spot output. The why-not-spotted record is the
  validator's opt-in decision log (`manta_spot::Decision`). Field
  reference: `docs/LIVE-STATE.md`; design and measured rates:
  `docs/DECISIONS/2026-10-12-man324-live-state-stream.md`.
- **Inbound RBN feed client (MAN-301)**: the comparator's
  `rbn_compare::feed` connects out to `[rbn_compare].feed_host:feed_port`
  (`telnet.reversebeacon.net:7000`), reconnecting on `backoff.rs`'s
  ladder, and turns `DX de` CW lines into reports. It is **read-only toward
  RBN (normative)**: it writes exactly one line, `login_callsign` plus CRLF,
  and never a command, filter or spot (`sends_nothing_but_the_login`).
  It sends that login when the server's text ends a line, ends in `:`, or
  falls silent for 10 s, so a prompt without a trailing newline cannot
  hang it (MAN-90 finding C7). Live reports are timed by arrival, because
  the feed's `HHMMZ` field has no date.
- **Outbound RBN uplink (experimental)** (`uplink.rs`): one client task per
  enabled `[[rbn_uplink]]`. It connects to `target_host:target_port`, reads
  one line and ignores it, and sends the login callsign plus CRLF. Each spot
  `spot_types` lets through (CQ and beacon by default, MAN-91) is then written
  as a `DX de` line, always in `LineFormat::Rbn` whatever `[server].line_format`
  says, unless `dry_run` (default `true`, MAN-159) holds it back. Failed
  connections are retried with 1 s→60 s backoff. That handshake and layout are
  manta's assumption. RBN publishes nothing about what its ingest accepts. The
  AK1A layout was measured on RBN's *outbound* relay
  (`telnet.reversebeacon.net:7000`, MAN-88), not on any ingest. The uplink has
  only run against in-process mock collectors. The supported route into RBN is
  the telnet server above behind an RBN Aggregator (broad-review D1, MAN-86).
  The open claims and the capture that would settle them are in
  `docs/DECISIONS/2026-10-11-man90-uplink-protocol-verification.md` and
  `docs/RUNBOOKS/aggregator-rbn-capture.md`. The uplink also forwards relayed
  spots (MAN-320): each one passes the same `spot_types` → `dry_run` →
  `max_spots_per_minute` gates as manta's own spots, shares the target's one
  ceiling, and is rendered by `rbn::format_relay_line` with its own spotter
  call (`DX de W3XYZ-2-#:`), never the target's login call. An FT8/FT4 line
  carries `FT8`/`FT4` in the mode column, WSJT-X's own SNR and a blank speed
  field (MAN-90 claims C12 and C13, both open).
- **Relays (MAN-320)** (`relay/`): two optional workers put another local
  decoder's finished spots on a fourth `SpotBus` channel (`publish_relay`/
  `subscribe_relay`, capacity 1024, no history), which only the uplink reads;
  telnet, the JSON/WebSocket stream, stdout, the live-state stream and
  `[rbn_compare]` never see a relayed spot, and the decode pipeline never
  feeds it, so file-input determinism is untouched. `relay::skimmer` is a
  telnet client per `[[skimmer_relay]]`: it logs in with the relay's
  `callsign` (the tolerant login read shared with `rbn_compare::feed`,
  `telnet_client.rs`), reads `DX de` lines in either the RBN or the
  `skimmer` layout, forwards only CW lines whose spotter equals `callsign`,
  writes a blank keepalive line every 300 s and reconnects with 1 s→60 s
  backoff. `relay::wsjtx` listens per `[[wsjtx_relay]]` on a UDP socket
  `manta-cli` binds (unicast, or an IPv4 multicast group), decodes WSJT-X's
  `Status` and `Decode` messages, keeps each instance's dial frequency and
  mode, and forwards new FT8/FT4 `CQ` decodes, dropping replays, off-air and
  low-confidence decodes and the same call, mode and band within 600 s.
  Relayed spots skip manta's validator, keep the source's SNR verbatim and
  are timed by arrival. `docs/DECISIONS/2026-10-27-man320-relay-local-skimmers-and-wsjtx.md`
  records the design.
- **Spot outputs to PSKReporter and LAN loggers (MAN-142).** Two opt-in
  `SpotBus::subscribe()` readers, each one tokio task in the tracked
  `ClientTasks` set, so the shutdown drain awaits its final send.
  `pskreporter::run` (`[pskreporter]`) batches validated spots into IPFIX
  datagrams for `report.pskreporter.info:4739` (`pskreporter::ipfix` writes
  the bytes, `pskreporter::batch` applies PSKReporter's pacing rules: one
  report per call per band per 300 s, one datagram per 300 s unless it
  fills). `wsjtx_output::run` (`[[wsjtx_output]]`) sends each spot to a LAN
  address as WSJT-X `Heartbeat`/`Status`/`Decode`/`Close` datagrams, one
  instance per band (`manta-<band>`); `relay::wsjtx` drops datagrams with
  that `Id` prefix as `own_output`. Neither blocks `publish`: a reader that
  falls behind counts the spots it lost as `lagged` and carries on, and
  every other loss is counted by reason too. `manta-cli` binds both sockets
  before anything is spawned (`spot_outputs.rs`), and a file replay reports
  to PSKReporter only at a loopback host.
  `docs/DECISIONS/2026-11-03-man142-pskreporter-and-wsjtx-udp-outputs.md`
  records the design.
- Both servers are thin fan-out consumers of the spot bus; slow clients
  are disconnected, never back-pressure the pipeline. At shutdown each
  client's queued backlog is drained on a best-effort basis bounded by a
  per-client deadline (`tasks::CLIENT_DRAIN_DEADLINE`) that starts once the
  handler's shutdown branch actually runs; anything the deadline abandons is
  counted in `manta_spots_dropped_write_failed_total`, never silently
  truncated (§8). A handler already mid-write when shutdown fires still has
  to finish that one write first — bounded by its own `WRITE_TIMEOUT` — before
  it can even reach the drain branch; telnet's `sh/dx` history replay
  re-checks the shutdown signal before every history entry and, the moment
  it's observed, defers to the loop's own drain branch to deliver the live
  backlog with that branch's full unused budget rather than abandoning it,
  so its worst case matches the live-write arm's rather than scaling with
  replay depth (MAN-45 remediate, round-16 P1; round 17, CR-2/CR-3). The
  registry-wide `SHUTDOWN_DRAIN_DEADLINE` (`manta-cli`) is sized to outlive
  that combined true worst case — `2 * telnet::WRITE_TIMEOUT +
  CLIENT_DRAIN_DEADLINE`, not `CLIENT_DRAIN_DEADLINE` alone — see that
  constant's own doc comment for the full accounting. Telnet's pre-login
  handshake (prompt/read/banner, before a client ever reaches that loop) is
  excluded from this worst case because it is itself shutdown-aware: each
  step races `shutdown.changed()` and bails out, counting its backlog,
  rather than running its own (up to 50s combined) timeouts to completion
  first (round 17, CR-1).
- **Exposure policy (normative, not just observed behavior):** both servers are
  designed to be internet-reachable with no client authentication, matching the
  DX cluster/RBN ecosystem's own long-standing convention (CW Skimmer, SkimSrv,
  and Aggregator have the identical property) — this is a deliberate compatibility
  choice, not an oversight, and manta-specific client auth would make it
  incompatible with the clients it exists to interoperate with. See
  `docs/DECISIONS/2026-09-02-man23-threat-model.md` findings 10/20 for the full
  threat-model rationale. The metrics HTTP endpoint (§8) is NOT part of this
  compatibility contract — it's operational tooling, not an RBN-facing surface —
  so it binds loopback by default: `[server].metrics_bind_addr`, `127.0.0.1`,
  independent of the telnet/JSON `bind_addr` (MAN-132,
  `docs/DECISIONS/2026-09-06-broad-review-decisions.md` D14). Widen it only
  deliberately, per `docs/RUNBOOKS/network-exposure.md`.

## 8. Configuration & observability

- **Single TOML config** (MAN-261,
  `docs/DECISIONS/2026-10-06-man261-config-surface.md`): one file with fifteen
  tables — `[server]` (station callsign, which may carry an RBN `-N`
  per-band SSID per
  `docs/DECISIONS/2026-09-07-man-89-station-callsign-ssid-grammar.md`;
  bind address; ports),
  `[[rbn_uplink]]`, `[rbn_compare]` (MAN-301: live grading against RBN's
  feed; needs `[server]`), `[[skimmer_relay]]` and `[[wsjtx_relay]]`
  (MAN-320: relay a local skimmer's or WSJT-X's spots through an enabled
  `[[rbn_uplink]]`), `[pskreporter]` and `[[wsjtx_output]]` (MAN-142:
  spots to PSKReporter and to WSJT-X-aware LAN loggers), `[callsign_lookup]`
  (MAN-318: withhold calls QRZ.com does not list), `[input]` (source type and its keys, dial frequency,
  capture rate, ppm correction), `[spot]` (watch list, blocklist and notch
  files, and `cty.dat`/`master.scp` overrides), `[detector]` (thresholds, timers, track cap), `[decode]`,
  `[[band_set]]`, `[recording]` and `[ensemble]` (MAN-729: member profiles
  whose spots an agreement stage combines; applied by `decode` and `config
  check`, refused by `run` until the live path builds it) —
  read by `run`, `soak`, `doctor`, `check` and `calibrate` (`--config`, else
  `MANTA_CONFIG`) and by `decode`/`oracle`, and by `bench sensitivity`
  (which reads only `[decode]`/`[detector]`, never the environment).
  Precedence is flag, then `MANTA_<TABLE>_<KEY>` environment variable, then
  file, then default; `decode` and `oracle` never read the environment.
  Unknown tables, keys and `MANTA_*` variables
  are errors. `docs/CONFIG.md` is the per-key reference (default, and
  which commands and engines each key affects); `docs/SPEC-decode-core.md`
  §9 stays normative for the decode-core defaults. A band plan:
  `[input].bands` expands to streams over
  `manta_server::band_plan::CW_SEGMENTS` (MAN-310); the segment limits
  themselves are not configurable, nor are the
  compile-time constants SPEC §9 marks `not configurable yet`.
  `manta config check` runs `run`'s config pipeline up to its first source
  I/O (load, environment overlay, source resolution, blocklist/notch
  and cty/scp reads), then prints a per-table summary of the resolved settings without
  opening the receiver or binding a port; `manta config init` writes a
  scaffold with every key commented out at its default, pinned to the code
  defaults and the loader's key list by tests (MAN-76,
  `docs/DECISIONS/2026-10-07-man76-config-check-init.md`).
  With `[server]`, SIGHUP re-runs that same pipeline and swaps the `[spot]`
  lists into the live validator and `dry_run` into each uplink task; other
  keys need a restart, and an invalid reload is logged and changes nothing
  (MAN-78, `docs/DECISIONS/2026-10-10-man78-live-reload.md`).
  `manta calibrate` resolves `[input]` the way `doctor` does, measures the
  receiver's frequency error against a known carrier
  (`manta-dsp::carrier` estimates it, `manta-engine::calibrate` picks the
  reference and gates the result), and after confirmation edits only
  `input.freq_correction_ppm` in place in the file it read, keeping every
  other byte, the file's mode and owner (MAN-127,
  `docs/DECISIONS/2026-10-11-man127-calibrate-command.md`).
- **Source diagnostics (MAN-125)**: `manta devices` enumerates audio inputs
  and, when compiled, SoapySDR selectors without opening capture streams.
  `manta check [SOURCE]` shares typed config/source resolution and source wrappers
  with `run`, then calls `manta_engine::check::check_source`. It drives only
  `Channelizer` and `FloorBank`, with no detector, decoder, validator or services.
  Input power uses real delivered IQ; noise floor summarizes raw channel
  quartiles inside the source passband, clipped to delivered Nyquist. The
  effective neighborhood floor used by decoding is unchanged. See
  `docs/DECISIONS/2026-10-10-man125-source-diagnostics.md` for units, stop reasons
  and the cooperative deadline's blocking-call limitation.
- **`tracing` + `tracing-subscriber` with `EnvFilter`, implemented for
  `manta-server`'s three listeners (telnet, JSON/WS, metrics)** — landed
  2026-09-03 (MAN-59, `docs/DECISIONS/2026-09-03-man59-connection-audit-logging.md`):
  connect/login/disconnect events, per-IP quota and rate-limit rejections,
  `bounded_io` read rejections, malformed-WS-frame disconnects, and
  rejected metrics-endpoint requests are all logged (text, coloured only
  when stderr is a terminal, or JSON Lines with `--log-format json`; level
  from `-v`/`-q`/`--log-level`, else `RUST_LOG`, default `info`; installed
  by `manta-cli/src/logging.rs` at the top of `run`, MAN-124,
  `docs/DECISIONS/2026-10-10-man124-log-output.md`) to give an operator a durable
  record to reconstruct an abuse incident after the fact. **The daemon
  also logs its own liveness** — landed 2026-09-07 (MAN-122,
  `docs/DECISIONS/2026-09-07-man122-operator-liveness-logging.md`): one
  startup banner (version, source, sample rate, dial frequency, station
  callsign, real bound telnet/JSON/metrics addresses) logged once every
  bind succeeds and before any listener task is spawned, plus a
  rate-limited periodic status line (`manta_server::status`,
  `status_interval_secs` in `[server]`, default 60 s, `0` disables) naming
  pipeline state, active track count, spots/min, connected client count,
  and uplink connection state. The banner says `listening:`, not `ready:`
  (review round 2): bound sockets are not evidence anything will decode,
  since a replay shorter than the two-second calibration window or a live
  source that fails its first reads exits with the pipeline never having
  started. Readiness is a second, strictly later line
  (`manta <ver> ready: decoding source=...`) emitted from the decode
  loop's first processed batch. The status line's `pipeline=` field
  (`starting`/`decoding`/`stalled`) is derived from a per-batch progress
  counter, so a wedged decode loop — a blocked `IqSource::read`, say —
  reads as `stalled` instead of republishing a frozen `tracks=N`
  indefinitely. Still aspirational: `manta-input`'s and
  `manta-engine`'s own internals carry no logging of their own yet
  (decode-pipeline internals, not the network-facing surface MAN-59
  scoped to, nor the daemon-lifecycle surface MAN-122 scoped to).
  **`manta status` implemented** (MAN-44,
  `docs/DECISIONS/2026-09-04-man44-uplink-status-surface.md`): reads a
  JSON `StatusDoc` (`crates/manta-server/src/status_doc.rs`) served on
  `GET /status` by the same metrics listener that serves `GET /metrics`
  and `GET /healthz` — deliberately NOT the local-control-socket design
  this section previously sketched; the ADR records why a Unix-only
  control socket was evaluated and not taken. Reports daemon uptime,
  spot/client counts, and — the ticket's actual scope — **per-target RBN
  uplink health**: each configured `[[rbn_uplink]]` target's own
  connected/sent/suppressed/reconnect counts (MAN-128's per-target
  registry) plus a derived `connected`/`flapping`/`down`/`disabled`
  verdict from a windowed reconnect rate
  (`RECONNECT_WINDOW`/`FLAPPING_RECONNECTS` in `metrics.rs`), so a stuck
  reconnect loop reads as unhealthy even while technically connected at
  the instant it's checked. Exit code doubles as a cron/Nagios check.
  Unlike `/healthz`, which deliberately ignores the uplink (MAN-128 D10),
  `/status` is about the uplink. Inherits `/metrics`'s unauthenticated
  listener and its `[server].metrics_bind_addr`, `127.0.0.1` by default
  (MAN-132, §7): reachable from another host only once an operator widens
  it, per `docs/RUNBOOKS/network-exposure.md`. `docs/METRICS.md` lists every
  rendered family with its type, labels and when it has samples. Prometheus text
  endpoint (compiled in unconditionally, no feature flag — the "(feature
  `metrics`)" phrasing in older revisions of this doc was stale, no Cargo
  `metrics` feature has ever existed; the endpoint is served whenever
  the resolved config has a `[server]` table — `--server-config` is
  MAN-77's deprecated alias of `--config`): input overruns, active tracks, decode rate,
  spots/min, per-stage queue depths, spot confidence histogram — still
  aspirational for several of these fields; the currently-implemented
  subset is `manta_track_closes_total` (including evictions and merges), `manta_spots_total`, `manta_spots_dropped_lagged_total`,
  `manta_spots_suppressed_by_filter_total`,
  `manta_spots_dropped_write_failed_total`,
  `manta_spots_dropped_shutdown_total` (backlog abandoned because the
  daemon shut down while a client was still in its PRE-LOGIN/handshake
  phase — telnet's login prompt/read/banner and the JSON stream's
  WS-detection peek and WS-accept, the only sites that charge it — with no
  socket write having failed or timed out, exactly as the Prometheus HELP
  text says. It does NOT mean no write was attempted: the telnet
  login-read and banner branches are reached only after the `login: `
  prompt was already written successfully (`telnet.rs`), and the WS-accept
  branch can fire after `accept_async_with_config` has already put part of
  the 101 response on the wire. What it does mean is that the client never
  got past its handshake, so none of its backlog had been offered to a
  write yet. It is NOT the
  graceful-drain series: a per-client drain loop that exhausts
  `tasks::CLIENT_DRAIN_DEADLINE` records whatever it abandons on
  `manta_spots_dropped_write_failed_total` (§7), so that is the counter
  to watch for drain-deadline loss),
  `manta_spots_replay_abandoned_total` (`sh/dx` history entries never
  replayed because the replay write failed or shutdown intervened — kept
  out of the write-failure counter because a replay entry was already
  counted once in `manta_spots_total`),
  `manta_spots_history_truncated_total` (in-window history entries evicted
  at the ceiling; normal ageing is not counted, see
  [MAN-93](docs/DECISIONS/2026-10-11-man93-sh-dx-history-window.md)),
  `manta_spots_unresolved_geography_total` (MAN-136/MAN-45 — a spot that
  went out carrying an `UNKNOWN_*` sentinel on either side, i.e. its dx or
  de callsign didn't resolve against `cty.dat`, *or* it resolved but its
  entity has no row in the vendored `dxcc.tsv`, *or* it carries a `/MM`
  or `/AM` designator that places it outside any DXCC entity),
  `manta_active_tracks` (MAN-45/MAN-122, below), per-protocol
  client-connected gauges, `manta_source_health`, the uplink counters,
  (MAN-44) `manta_uplink_target_recent_reconnects{target}`, and
  (MAN-56, landed 2026-09-04) `manta_input_dropped_packets_total`/
  `manta_input_gaps_detected_total`/`manta_input_malformed_packets_total`
  (`crates/manta-server/src/metrics.rs`). **MAN-128 (landed 2026-10-05)
  added**: `manta_spots_by_band_total{band,type}` (a new family alongside
  the unchanged `manta_spots_total` rollup — the two are incremented
  together and the labeled family sums to the aggregate);
  `manta_decode_latency_seconds` (a real Prometheus histogram: wall-clock
  time per steady-state input chunk, excluding the source-read wait and
  calibration — its `_count` rate is spots-pipeline throughput, closing
  the "decode rate" gap noted below); `manta_start_time_seconds`/
  `manta_uptime_seconds`/`manta_build_info{version,git_sha,features}`
  (process uptime and build metadata — `git_sha` is `"unknown"` for a
  build with no `.git` and no `MANTA_GIT_SHA`, such as a local Docker
  build without the build-arg, since `.dockerignore` excludes `.git`; the
  release image passes its commit, MAN-537);
  `manta_uplink_target_*{target="host:port"}` (per-target labels for every
  uplink counter, derived-sum aggregates preserved under their old
  unlabeled names); and `manta_healthy`/`manta_listener_up{listener}`
  (the same verdict `/healthz`, below, reports). **MAN-118 added**
  decode-quality families with no `track_id` label:
  `manta_decode_chars_total`/`manta_decode_garbles_total` (counters),
  `manta_track_rail_ratio` (each `legacy` track's keying-rail ratio, once
  per second) and `manta_candidate_repetitions` (the repetition gate's
  count per candidate), fed by `manta_engine::DecodeQualityObserver` — see
  [MAN-118](docs/DECISIONS/2026-10-12-man118-decode-quality-metrics.md).
  **MAN-207** adds `manta_candidate_decisions_total{decision,reason}` and
  `manta_call_occurrences_not_candidate_total{role}`, the validator's
  decision and role-skip counts, on the same path.
  **MAN-13** (several `[[input]]` entries) adds no family: the `{source}`
  label of `manta_source_health` and the other per-source families is each
  input's `name`; `manta_active_tracks` and `manta_static_crashes_total`
  are sums over inputs; and `manta_healthy`/`/healthz` pass while every
  listener is up, the decode watchdog passes and at least one input is
  healthy (with one input: that input), with the `MantaInputDown` alert
  reporting a dead input — see
  [MAN-13](docs/DECISIONS/2026-10-15-man13-multi-input-daemon.md).
  What's still genuinely missing: per-stage queue depths, spots/min and a
  spot-confidence histogram.
  The `manta_input_*` loss series are published only for sources that
  actually count input loss (HPSDR, KiwiSDR (MAN-128's SND `seq`
  tracking), ka9q-radio (MAN-140), SoapySDR, whose driver overflow read
  errors each count one gap event — MAN-233; an overflow flagged
  `SOAPY_SDR_END_ABRUPT` on a successful read is not seen, and SoapySDR's
  `dropped_packets` stays 0 because an overflow carries no lost-sample
  count — and live audio, whose capture-ring overruns count exact
  rejected frames and one gap per contiguous loss, with packet families
  at 0 — MAN-530) and are **absent**, not a frozen zero, for file
  sources — "absent means not measured", so an operator never
  reads a placeholder as live data; the same distinction that motivated
  the `manta_active_tracks` caveat before it was populated.
- **RBN comparison (MAN-301)**: `[rbn_compare]` is opt-in and disabled by
  default; disabled, it opens no connection, adds no JSON line and renders
  no metric family. Enabled (a `[server]` table is required, and a file
  replay is refused), `rbn_compare::live` runs three tasks beside the
  uplink tasks: one reads the spot bus with `subscribe()` and queues each
  spot in a pure `Grader`, one runs the feed client (§7), and a 5 s tick
  grades every spot whose window has closed and publishes the record with
  `SpotBus::publish_grade`. The bus has a second broadcast channel for the
  JSON stream only: `subscribe_json()` carries each spot at or above
  `[server] json_spot_policy` (canonical by default, MAN-635) plus grade
  lines in publish order, and telnet and the uplink keep `subscribe()`,
  which carries canonical spots only. Every `[rbn_compare]` key needs a restart; a SIGHUP
  reload names a changed one in its restart warning. The comparator runs
  in the async server layer, not the decode loop, so decode determinism
  and the CPU-budget benches are untouched. Metrics, rendered only when
  enabled: `manta_rbn_compare_grades_total{band,grade}`,
  `manta_rbn_compare_grades_last_hour{band,grade}`,
  `manta_rbn_compare_disagreements_last_hour{band,kind}`,
  `manta_rbn_compare_freq_offset_median_hz{band}` and `_samples{band}`
  (the median is a receiver-calibration signal, MAN-127),
  `manta_rbn_compare_feed_connected`, `_feed_reports_total`,
  `_feed_reconnects_total`, `manta_rbn_compare_pending` and
  `manta_rbn_compare_ungraded_total`. The trailing-hour gauges keep a
  bounded ring per key, pruned at scrape, as
  `manta_uplink_target_recent_reconnects` does. `manta doctor` adds an
  `rbn compare feed` reachability row that sends nothing. See
  `docs/RUNBOOKS/rbn-comparison.md`.
- **Source-outage counters (MAN-96)**: `manta_source_outages_total{source}`
  (healthy → unhealthy edges) and `manta_source_down_seconds_total{source}`
  (seconds in outages that have ended), counted in
  `Metrics::set_source_health` and rendered at 0 for every registered
  source, so a source drop shorter than a scrape interval still shows. An
  outage in progress shows only as `manta_source_health == 0`. The 30-day
  field-node ledger reads both (`docs/RUNBOOKS/secondary-skimmer-field-node.md`).
- **`GET /healthz` (MAN-128)**: shares the metrics listener and its
  `metrics_bind_addr`.
  Returns `200 OK`/body `ok\n...` only while every registered source is
  healthy, every registered listener (telnet/JSON/metrics) is up, and the
  decode loop has made progress within the last 10 s (or was never armed —
  library use only; the daemon always arms it). Otherwise `503 Service
  Unavailable`/body `unhealthy\n...`, with one line per failing check so an
  operator can see why. The RBN uplink is deliberately **excluded** from
  this verdict — an uplink outage must not make an orchestrator restart a
  node that is decoding fine; uplink health is visible per target on
  `/metrics` only. `manta_healthy`/`manta_listener_up` on `/metrics` are
  computed by the exact same evaluation, so a Prometheus-only operator and
  a liveness probe can never disagree.
  **`manta_active_tracks` is now populated** (MAN-45, corrected
  2026-09-04; its *source* corrected again 2026-09-07 by MAN-122). It had
  been served-but-frozen at a constant `0` since 2026-09-03 because
  `manta_engine::listen()` exposed no hook for it. Two observers now carry
  the count out of the decode loop, both fed from the same number:
  `manta_engine::listen_with_observers` stores it into a shared handle
  (`ListenObservers`), which the daemon's server runtime polls into
  `Metrics` every `ACTIVE_TRACKS_POLL_INTERVAL` (250 ms); and the same
  function hands it synchronously to an `on_tracks` callback after every
  processed batch — repeats included, since that call is also the daemon's
  decode-progress heartbeat (MAN-122 review round 2), which a polled gauge
  value alone cannot express. Plain `listen()` (every other caller —
  `soak()`, the CPU-budget bench, both integration tests) registers
  neither and pays nothing for this.
  The number itself comes from `TrackManager`'s own lifecycle, not from
  the decode event stream: `TrackManager::decoding_track_count()` reports
  how many tracks are currently promoted and holding a leased decoder
  (`Active` or `Hang`). So `manta_active_tracks` and the status line's
  `tracks=` field both report a real, moving count instead of the previous
  permanent `0`. An event-derived count was tried first and rejected in
  review: a track `TrackManager` has promoted but whose demodulator has
  not latched emits no events at all — `TrackDecoder` withholds
  `TrackMeta` until `snr_2500_db()` is `Some` — and such a track can stay
  ACTIVE until the ~30 s `gc_hops` silent GC, so a weak or unmodulated
  signal that real decoders are working on would have reported `tracks=0`.
  The gauge is driven back to `0` at end of stream and on a mid-stream
  read failure, so it doesn't stay stuck at the last live value after EOF
  or a fatal source error. A reconnectable source's disconnect never
  reaches `listen()` as a read failure (MAN-73, below): its unhealthy
  transition zeroes the shared handle instead, which the poller publishes
  within one `ACTIVE_TRACKS_POLL_INTERVAL`, and since MAN-251 it also
  clears the exported `manta_active_tracks` gauge synchronously — the
  poller's gauge load and metric publish are separate steps, so a tick
  that loaded the pre-drop count could otherwise republish it just after
  the transition. Note this is deliberately *not*
  `TrackManager::active_track_count()` (what MAN-45 first published here),
  which also counts unconfirmed CANDIDATEs — noise-blip rise crossings
  that lease no decoder and would inflate an operator-facing "is it
  decoding?" reading — and which keeps its own meaning for `soak_metrics`.
  **`manta_source_health` tracks live reconnect state** (MAN-73, closing
  MAN-64's one-sided-gauge finding): every reconnectable source kind
  (Kiwi, HPSDR, Soapy, a plain audio device — everything but file replay)
  is wrapped at startup by `manta-cli::reconnect::ReconnectingSource`,
  which owns this gauge for that source's whole process lifetime. It
  reads `0` while the source is down and retrying with backoff (reusing
  `manta-server::backoff`'s 1s-60s policy) and `1` once samples are
  flowing again — including the very first connection, for a source kind
  (HPSDR) where opening a socket proves nothing about a device actually
  being present (see `IqSource::confirmed_live_handle`). File replay's
  health is set `1` once, immediately, and never read again: its errors
  and EOF are deterministic and must reach `listen()` unchanged, so it is
  never wrapped. A source that keeps failing to reopen now retries
  forever instead of ending the daemon — see
  `docs/DECISIONS/2026-10-05-man73-source-reconnect.md`. The
  `manta_input_*` series sum every connection a reconnectable source makes
  (MAN-228, `manta-cli::reconnect::InputHealthTotals`), so they keep
  counting across a reconnect and never reset mid-process.
  **MAN-64's terminal write** covers the one exit `ReconnectingSource`
  cannot report: when `manta_engine::listen` itself returns an error (file
  replay failed, a reopened source came back at a different sample rate
  or centre frequency, or the pipeline behind the source failed),
  `Command::Listen` writes a final `0` for the source before signalling the
  shutdown drain, through `Metrics::set_source_health_terminal` so no later
  regular write can flip it back. A clean end (EOF, Ctrl-C) leaves the
  gauge alone. **A scrape can see that `0` only while the metrics listener
  is still up**, and that window is not guaranteed: the listener runs
  outside `ClientTasks`, so it outlives the write only while a
  telnet/JSON/WS client is still draining under
  `shutdown_runtime_after_drain` (up to `SHUTDOWN_DRAIN_DEADLINE`); with
  no such client connected, the ordinary state for a scrape-only
  deployment, the runtime tears down microseconds later. See
  `docs/DECISIONS/2026-09-04-man64-metrics-request-rate-and-source-health.md`.
- Every dropped/evicted/suppressed item is counted. **No silent loss anywhere in
  the pipeline** — if coverage was bounded, the metrics say so. With several
  `[[input]]` entries, MAN-14's per-input hearing counters count each
  cross-input dedupe withhold against the input that lost
  (`manta_input_cross_input_dupes_total{source}`) and expose each input's
  spots, distinct calls and silence (`manta_input_spots_total`,
  `manta_input_distinct_calls_total`, `manta_input_silent`) on `/metrics`,
  the status line and `/status` — see
  [MAN-14](docs/DECISIONS/2026-10-19-man14-per-receiver-hearing-visibility.md).

## 9. Test strategy (`manta-testkit`)

The decisive advantage of building this in this ecosystem: **synthetic ground
truth with realistic HF impairment already exists.**

- **Synthetic CW generator**: text → keyed envelope (configurable WPM, weighting,
  rise-time/click shaping, human timing jitter model) → complex tone at arbitrary
  offset. Compose *many* generators into one wideband IQ scene ("50 signals,
  10–35 WPM, −5 to +30 dB SNR, 200 Hz–96 kHz spread").
- **Impairments from `coppa-channel`**: AWGN, frequency offset/drift, and the
  **Watterson HF model** (the standard ionospheric fading/multipath model) —
  reused, not rebuilt. manta accuracy is quoted *under Watterson CCIR-poor*,
  not just clean AWGN.
- **Golden IQ corpus**: recorded band segments (contest weekends = dense QRM;
  quiet weekdays = weak-signal) with RBN's own spots for the same time/frequency
  window as reference labels → recall/precision vs. the incumbent, the headline
  benchmark for M3.
- Unit level: proptest round-trips (text → CW → decode == text) across the
  WPM/SNR envelope; criterion benches gate the CPU budget (§4).
- End-to-end: daemon run from an IQ file must produce byte-identical spot logs
  across platforms (determinism requirement; no wall-clock in the decode path).
- Sensitivity curve: `manta bench sensitivity` sweeps condition × WPM × SNR
  over `manta_testkit::sensitivity` recordings (ten looped CQ stations per
  recording, AWGN or Watterson good/poor) and reports recall/CER vs SNR in
  500 Hz; same build and flags, same bytes
  (`docs/DECISIONS/2026-10-10-man116-sensitivity-benchmark.md`).
- Weak-signal report: `manta decode FILE --weak-report KEY` reads a JSON
  Lines answer key of injected stations and, from a second pass with the
  write-only track trace attached, says per station whether a track
  started within 50 Hz in its window, whether a decoder ran and how many
  characters of the call were copied, with totals per 3 dB SNR band
  (`manta_engine::funnel::weak`; spots unchanged;
  `docs/DECISIONS/2026-12-23-man742-weak-signal-report.md`).
- Independent generator gate (MAN-206): `manta_testkit::baseband` renders
  keyed CW straight to complex baseband with its own Morse table, timeline,
  carrier, fader and noise (no code shared with `keyer`/`scene`/`noise`,
  `manta-decode` or `manta-dsp`), and `crosscheck` compares it with the
  production routes through the independent `measure` estimators on envelope
  durations, spectra, total power, 2500 Hz SNR, noise whiteness and fading
  autocorrelation. Only `crosscheck::verified()` hands out the `Verified`
  token that `independent_scene` requires, so no decoded-text comparison
  can run on an unchecked generator
  (`docs/DECISIONS/2026-11-03-man206-independent-generator-and-scene-minimizer.md`).
- Failure minimizer (MAN-206): `manta_testkit::minimize` shrinks a failing
  `scenespec::SceneSpec` (synthetic only, exact-float JSON) by duration,
  signals, text and impairments while the probe's failure signature holds;
  `repro` stores the result. `crates/manta-engine/tests/repros/` holds the
  committed repros, replayed and linted by `synthetic_repros.rs`.

## 10. Concurrency model

**As built:** one decode thread per input, which also runs its tracks'
decoders; tokio for sockets, and a non-blocking send plus shared atomics and
short locks between them.

- **Decode thread.** Every command that decodes runs the pipeline on its
  calling thread; for `run` that is the process's main thread (`main` is not
  async). `manta-engine::listen` gathers `IqSource::read()` results into
  one 2048-sample block (MAN-760: a block ends early only before a read that
  reports a gap, at a stall, at the end of the stream, on a read error or on
  a stop; `docs/DECISIONS/2026-12-24-man760-live-reads-fill-full-blocks.md`),
  runs `Channelizer::process` and `TrackManager::process_hops` on it, feeds
  the batch's events to the validator, and reads again. Validation runs on
  this thread. With `[input] spectrum_udp` set, `Segment::channelize` also
  folds each hop's channel power into a 125-hop mean
  (`manta-engine::spectrum`, write-only, spots unchanged) that a
  `manta-spectrum-<input>` thread sends to N1MM+'s Spectrum Display as XML
  over UDP (MAN-141,
  `docs/DECISIONS/2026-11-01-man141-n1mm-spectrum-feed.md`).
- **Several inputs (MAN-13).** With several `[[input]]` entries
  (`manta-engine::multi`) each input's read, channelizer, track manager and
  decoder pool run on its own `manta-input-<name>` thread, that input's
  decode thread in everything below, which sends whole batches of events
  to one back end on `run`'s thread; the back end owns the only
  `Validator` and every callback. Replay merges batches in `(batch end
  time, input index)` order, so output stays byte-identical across runs;
  live inputs merge in arrival order, so no input waits on another. An
  input that fails or panics ends only its own thread.
- **Decoder pool.** Inside `process_hops` the per-hop work (detector,
  ownership, promotion, eviction) is sequential. Then, when at least one
  decoding track has queued input or lead-in (MAN-760: an empty batch runs
  no decode pass), `drain_pool` runs each such track's lead-in (MAN-199: the
  recorded hops before its promotion, replayed once) and then its `pending`
  buffer through its decoder, in `track_id` order, on the decode thread:
  tracks are work items, decoders are independent state machines with no
  shared state. Its events are sequenced by `(sample_ts, track_id)` (SPEC §6
  rule 6), so the order the decoders run in never reaches the output.
  `close_all` does the same at end of stream. Until MAN-754 this was a rayon
  pass on rayon's global pool; a batch's decoding takes about 20-100 µs,
  less than waking the pool and waiting for it cost, and the idle workers'
  spinning cost more CPU than the decoding
  ([MAN-754](docs/DECISIONS/2026-12-31-man754-decode-tracks-on-the-input-thread.md)). `pending` is a per-track buffer on the
  decode thread, not a cross-thread queue: a decoding track's buffer is
  emptied every batch, and one still awaiting non-CW qualification (MAN-313)
  keeps a bounded backlog until a decoder is leased, with hysteresis — once
  it exceeds `MAX_UNQUALIFIED_BACKLOG` + `MAX_UNQUALIFIED_BACKLOG`/4
  entries, the oldest are dropped back down to `MAX_UNQUALIFIED_BACKLOG`
  (SPEC §2.8; at the default cap of 7500, a 9375-entry high-water mark).
- **tokio.** `start_spot_server` builds its own multi-thread runtime for
  telnet, JSON/WebSocket, metrics, the live-state stream, the RBN uplink,
  the `[rbn_compare]` feed, the relays and the MAN-142 spot outputs
  (`[pskreporter]`, `[[wsjtx_output]]`). Only `manta-cli` and `manta-server` depend on
  tokio.
- **Bridge.** The decode thread never awaits. Spots and live-state records
  cross through `SpotBus` (§7): a short `std::sync::Mutex` section and a
  `tokio::sync::broadcast` send, which does not block, so no subscriber
  back-pressures the loop. A lagging telnet, JSON Lines or WebSocket client
  is disconnected; the internal subscribers (the RBN uplink's forward loop,
  `[rbn_compare]` and the MAN-142 spot outputs) count the missed records and carry on. Counters and
  gauges are atomics, plus short `Mutex` sections for RTTY marks and
  per-band maps, that the decode thread writes: server tasks poll
  `ListenObservers` every `ACTIVE_TRACKS_POLL_INTERVAL` (MAN-118 D6), and
  `run`'s per-batch progress callback stores into the server's `Metrics`
  directly.
- **Other threads.** With the `ftx` feature, the FT8/FT4 tap's `ftx-decode`
  thread and its one-thread `ftx-decode-pool` (`manta-engine::ftx::tap`);
  watchdogs in `soak`, `soak_metrics` and
  `doctor`; threads that put a timeout on one blocking call (doctor's checks,
  the KiwiSDR connect, the list refresher's DNS lookup); and two background
  threads that hand the validator new lists: `manta-reload` (SIGHUP, through
  `OperatorListsUpdate`) and `manta-lists` (`[spot].refresh_lists`, through
  `ReferenceLists`, whose three cells hold `cty.dat`, `MASTER.SCP` and the
  callsign-pattern list). The decode thread picks those up before it feeds the
  validator its next event. `manta-lookup` (`[callsign_lookup]`, MAN-318)
  does QRZ.com's HTTPS requests and hands answers back through a channel
  the decode thread polls once per batch, never waiting on it; only after
  decoding ends does the decode thread wait for answers still in flight,
  for at most 10 s. During a live source's outage,
  `ReconnectingSource` opens the replacement source on a short-lived
  `reopen-<kind>` thread (MAN-252) while `read()` waits for it in slices,
  checking the stop flag; a stop request mid-reopen returns EOF at once and
  abandons the attempt, which then finishes on its own detached thread or
  dies with the process. The reopen thread only opens the source; the
  decode thread reads it.
- **Live-audio capture callback.** The one exception to "only the decode
  thread carries samples": live audio input (`AudioIqSource::from_device`)
  builds its cpal stream on a dedicated owner thread, which only holds the
  stream's lifetime; the capture callback runs on cpal's audio thread and
  pushes index-tagged frames into a private `rtrb` SPSC ring, and the
  decode thread's `read()` pops them (§3). That is a real producer/consumer
  boundary, and when the decode thread falls behind the ring overruns:
  since MAN-530 the callback counts every rejected frame with atomics only
  and the reader reports the hole at its exact sample. Every other source
  is read on the decode thread itself, and no thread other than these
  carries samples, and none but the decode thread carries decoder events.

A batch that takes longer than its own audio delays the next `read()`, and
whatever the source cannot buffer meanwhile is lost before manta sees it —
for live audio, in its capture ring, counted since MAN-530. No manta
per-stage queue exists to measure.

**Target, not built:** `rtrb` SPSC rings and crossbeam channels between
dedicated threads: SDR/input thread → ring → **channelizer thread** (owns
PFB, detector) → per-track sample queues → **decoder pool** (fixed workers,
tracks as work items) → channel → **tokio runtime** (validator, servers,
metrics, control). Rationale: coppa's audio/engine split, with real-time DSP
on dedicated threads and lock-free handoff, so a slow batch never blocks
input and overruns are counted where they happen.

**Trigger for building it:** input lost because the decode loop fell
behind, during a run at 192 kS/s on a Raspberry Pi 4 (ROADMAP M2's
CPU-budget target). For SoapySDR the direct measure is the series MAN-233
adds, `manta_input_gaps_detected_total{source="soapy"}`, which counts driver
stream overflows: samples the host did not read in time. For live audio it
is `manta_input_queue_dropped_samples_total{source="audio"}` (MAN-530),
which counts capture-ring frames the decode thread did not read in time.
For HPSDR, KiwiSDR
and ka9q the same series (docs/METRICS.md) counts packet-sequence gaps, which
network or receiver loss causes as readily as a slow loop, so a gap there is
a candidate signal only: it counts toward the trigger when it is absent from
a run on the same receiver and network with a lighter decode load, or when
it coincides with batches that took longer than their own audio.
Until that series exists a SoapySDR run's observable signal is coarser:
each overflow is retried silently, and only the read error after 100
consecutive overflows surfaces, as a lost connection
(`manta_source_health{source="soapy"}` drops to 0, with a reconnect
warning). Until the trigger fires the synchronous loop stays: it is
deterministic by construction and has no thread boundary between pipeline
stages to get wrong.

### Delayed refinement (MAN-208)

Every decode path feeds a batch's decoder events to the validator, then runs
one refinement pass over retained ambiguous words. On a single input
(`listen`, and the offline `decode_source_observed` loop, which validates each
batch as it is produced) the pass is `TrackManager::refine_step`; the manager
records decoder inputs in per-track FIFOs before draining its decoder pool. In
a multi-input session each front end exports those inputs on the common clock
with its batch (`Batch::refine_feed`), and the shared back end retains them
beside the one validator (`SharedRefine`). The pass's clock is its owner's
stream position, never a batch event's timestamp. Input gaps clear retention
(only the gapped input's tracks on the multi-input path); closed tracks lose
their FIFO. An 8 MiB estimated entry ceiling bounds all tracks together.
The ceiling evicts the oldest ring front from an ordered index and keeps a
running count, so recording costs O(log tracks), not a scan of every ring
([MAN-525](docs/DECISIONS/2026-11-08-man525-refine-bookkeeping-cost.md)).

`validator → refinement candidates → retained hops → scratch TrackDecoder →
Validator::apply_refinement → spot sink` is a feedback path over preserved
observations. Revisions keep the original occurrence and span. Moving support
between callsigns never creates a repetition. The RF timestamp is the newest
supporting occurrence's timestamp; the observation's decision timestamp is when
the replay completes. The scheduler pauses its scratch decoder at the batch hop
budget and resumes it next batch. It expires episode bookkeeping with the
validator window. Metrics travel through the atomic decode-quality observer.
See the [decision record](docs/DECISIONS/2026-11-05-man208-delayed-refinement.md)
for the current scope and measurement limits.
