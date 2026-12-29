# MAN-687: live protocol-1 band sets and scheduled recording

## Context

Bench shell scripts currently change receiver frequencies and recording choices by rewriting config and restarting manta. That interrupts all receivers on a radio. This decision moves daily UTC band sets and recording selection into manta's own config and keeps protocol-1 radio sessions open while retuning individual receivers.

## Decisions

- **D1. Which inputs retune live.**
  - An input can be retuned live when all of these hold:
    - it is `type = "hpsdr"`;
    - the config has two or more inputs (the multi-input path);
    - its radio opens through `HpsdrDevice::open`, meaning a shared radio, or a lone input with `protocol = "1"`;
    - it sets none of the fixed-centre keys in D7.
  - Call this "live-retunable". Only protocol 1 has a per-receiver frequency word that can change inside a running session. Protocol 2 fixes its phase word at open. KiwiSDR, SoapySDR and ka9q would need reconnects, and the ticket names protocol 1.
- **D2. The retune is a C&C table edit, never a start.**
  - `HpsdrSession::retune` replaces `cc_frames[1 + ddc]` and immediately sends `INITIAL_BURST_REPEATS` C&C packets. Each packet carries the general frame and the new receiver frame.
  - It never sends a start or stop command. The radio already receives C&C packets every second from the keepalive, so a retune changes only their payload. MAN-682's sample loss came from start commands.
- **D3. Old-frequency samples are discarded, not mislabelled.** On retune, the retuned receiver's queued samples are dropped. So are the next `RETUNE_SETTLE` (100 ms) worth of samples demuxed for it. The total is reported once as a discontinuity on its next read, and the new centre takes effect at that read. The other receivers' queues, marks and sequence tracking are untouched. We cannot see on the wire which packet first carries the new NCO frequency. 100 ms covers the radio's buffering and a healthy host's socket backlog. A host more than 100 ms behind could label a few old-band samples with the new centre. The decision record states this limit, and the bench check under Verification measures it.
- **D4. The group follows the retune.** `Opened` and `Generation` gain a `retune` callback. The opener reads frequencies from an `Arc<Mutex<Vec<f64>>>` that a retune updates. A retune also updates `State.expected[index].center`, so a reopen after an outage uses and accepts the new frequency. While a reopen is in flight, a retune changes neither and returns `Deferred`, because the open may already hold the old table; `converge` retries it on a later tick. `GroupSource` refreshes its cached centre from the adopted inner source after every read. Per the module rule, a retune never holds the coordinator lock across the network send.
- **D5. The engine rebuilds at the new centre.** The calibration-discard branches in both front ends rebuild the segment when `src.center_freq_hz()` differs from the centre the current segment was built with. Sources whose centre never changes take the old path, so replay output stays byte-identical.
- **D6. Band sets are a top-level array.** Each `[[band_set]]` has `name`, `at_utc` (`HH:MM`) and `receivers` (input name to whole Hz).
  - The set in effect follows `cw_schedule`'s rule: the latest `at_utc` at or before now, else the day's last set.
  - An input no set names keeps its `freq_hz`. An input named by some sets but not the active one also uses its `freq_hz`.
  - At startup, inputs open at the active set's frequencies. A top-level table puts one switch time in one place, instead of eight per-input schedules to keep in step.
- **D7. Fixed-centre keys exclude an input from live retuning.** These keys are `record_iq`, `record_required`, `center_freq_hz` (dial override), `iq_calibrated_center_hz`, `bands`, `digital_modes` and `spectrum_udp`. Each one holds one centre for the run: a single-centre recording header, a pinned label, a calibration for one centre, a band plan, FTx dial offsets built at wrap time, and a spectrum span computed at open. A band set naming such an input fails to load. A reload changing its `freq_hz` stays restart-only.
- **D8. One applier.** `band_sets::Retuner` holds the band sets, each input's base `freq_hz`, the current frequencies and the tuners behind one `Mutex`. Both the scheduler and the reload thread call `converge(now)`, which computes each input's desired frequency (the active set's entry, else `freq_hz`) and retunes only the differences. `converge` is idempotent, so a clock jump or a missed tick lands on the set in effect at `now`. The scheduler thread runs when band sets or `[recording]` are configured at startup, or when SIGHUP is enabled and an input is live-retunable, so band sets added by a reload still switch and a deferred retune is retried.
- **D9. Reload rules.** These keys become live:
  - the whole `band_set` array;
  - `input[N].freq_hz` for a live-retunable input, while the `[[input]]` list keeps the same names in the same order;
  - `recording.max_bands` and `recording.contest_bands`, from the next chunk, when `[recording]` was present at startup.

  Every other key keeps today's restart-only warning. The banner suffix gains "and receiver frequencies" only when an input is live-retunable.
- **D10. Two or more inputs.** `[[band_set]]` and `[recording]` need the multi-input path. The single-input execution path is unchanged; `run_cmd.rs` passes the scheduled multi-input configuration to `multi_run`.
- **D11. Recording layout.**
  - Chunks start on UTC multiples of `chunk_minutes` (default 60). The startup chunk starts at once and is named for the startup minute.
  - Files are `<dir>/<YYYYMMDD>/<input>_<HHMM>.cf32`. A name collision appends `-2`, `-3` and so on, up to `-99`, then fails that chunk.
  - `dir` must exist. manta creates the date folder. Writing never overwrites.
- **D12. Policy order.** The order is contest band, then activity (descending), then recorded seconds in the window (ascending), then config order. `max_bands` is a hard cap, and contest bands count against it, because the scenario says exactly 4 are recorded. Contest bands beyond the cap fall back to activity order among themselves. `reason` is the first key on which a chosen input beats the best input left out, or `all` when every input fits.
- **D13. Activity.** Activity is the number of spots whose frequency falls in the input's band (`band_for_freq_hz` of its current centre) since the previous chunk started. A `BandActivity` counter fed from the `|spot|` closure counts them, with or without `[server]`. The startup chunk sees zero for every band. Two inputs on one band share that band's count.
- **D14. Least recorded.**
  - The window is the trailing `history_days` × 24 h before the chunk start.
  - The ledger is built from three sources: a startup scan of `<dir>/<YYYYMMDD>/*.meta.jsonl` for the window's dates, the chunks this process closed, and the samples so far in its open chunks.
  - The scan reads only the header and end records, never the payload, so a missing or short payload does not hide history. The band comes from the header's `band`, else from `band_for_freq_hz(center_freq_hz)`.
  - A chunk counts in full if it started inside the window.
- **D15. Metadata is additive.**
  - `RecordingHeader` gains optional `input`, `band` and `chunk`, skipped when `None`. Every value inside `chunk` is a string or a number, never a closed enum, so later reason values never break a reader.
  - The end record keeps `stopped` for a rolled chunk, because a new `EndReason` value would make older manta builds reject the file.
  - Each planned chunk writes `selection_HHMM.json`, written to `.partial` and then renamed.
- **D16. Retune and recording.** A recorded input that is retuned rolls to a new chunk at the read where its centre changes. That chunk has `started_by` `retune` and the same selection. At a chunk boundary that is also a band-set switch, the controller posts each input's chunk command first, with the target centre and a 2 s deadline. Then the retuner sends the retunes. No file mixes two centres, and no short old-band file appears at the switch.
- **D17. Recording failures do not stop decoding.** `[recording]` and per-input `record_iq` or `record_required` are exclusive. File inputs are refused. A chunk that hits backpressure or cannot be created ends with a WARN, and that input records nothing until the next chunk. Shutdown does not turn a chunk's backpressure into a run error, unlike `record_iq`.
- **D18. Platforms.** The scheduler and recording run on every OS. SIGHUP reload stays Unix-only, as today.
- **D19. MAN-685 overlap.** Whichever of MAN-685 and MAN-687 merges second rebases. The retune state stays in `Inner`, and the settle discard stays in `Inner::enqueue`, in both versions.
- **D20. SETT coverage is out of scope.** `SKIMMER/SETT` keeps the coverage computed at startup. Follow-up ticket MAN-704 makes it follow a retune.

## Verification and limits

The implementation is exercised by loopback protocol-1 radio fixtures, config tests, recorder tests and the repository gate. No physical radio was available in this container. The 100 ms settling period is therefore a design bound, not a measured hardware guarantee. On the operator's eight-receiver Red Pitaya, check the other seven recordings for gaps around SIGHUP, inspect the retuned chunk's first second for old-band energy, and confirm their lost-sample counters did not increase.

## Overlap

MAN-685 changes protocol-1 receive threading. The receiver's retune state stays in `Inner` and the settle discard stays in `Inner::enqueue`, so the branch merged second must rebase and verify both behaviors together.

## MAN-781 addendum (2026-12-28)

The input-count requirement in D1 and D10 is lifted. A one-input run with a
band set or scheduled recording now uses the scheduled runner. One input with
neither table keeps its existing execution path. A lone HPSDR receiver must
explicitly use protocol 1 for live retuning. Scheduled single-input runs use
the named-input log shape from MAN-13 D13.

## MAN-771 addendum (2026-12-28)

D17's full-disk case now pauses scheduled recording below `[recording] min_free_gb`
(default 25 GB) instead of failing each chunk. D9 gains `recording.min_free_gb`
as a live reload key. See [MAN-771](2026-12-28-man771-recording-free-space-floor.md).
