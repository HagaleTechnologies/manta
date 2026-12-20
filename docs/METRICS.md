# manta metrics reference

The daemon (`manta run` with a `[server]` table) serves three read-only
HTTP endpoints on its metrics listener:

- `GET /metrics`: Prometheus text exposition format, version 0.0.4.
- `GET /healthz`: a plain-text liveness verdict.
- `GET /status`: a versioned JSON document. `manta status` reads it.

`/status` may include `input_levels`, sorted by source name. Each row carries
`available`, a `clipping` object, `bands`, and `settings`. The clipping
fraction counts complex decoder-input samples with either component at least
0.9999 in magnitude over the last complete 60-second stream window; more
than 0.1% gives `clipping` advice to add attenuation or lower gain. Each
band reports its latest median channel floor in dBFS per channel and up to
360 completed minute medians. A range below 1 dB over 360 minutes gives a
`receiver_noise_limited` warning. Replay, active AGC and digital silence
do not qualify. Radio values include their `reported`, `set`, or
`configured` provenance when known. These warnings are advisory and do not
alter `/healthz` or the process exit code.

For a protocol-1 HPSDR input, a source row may also contain
`"falling_behind": true` or `false`. It is true when retained IQ is more
than one second old, or that age was observed while draining IQ in the last
two seconds. `manta status` prints `Falling behind` beneath that source.
The field is absent while no current measurement exists, including during a
reconnect and for other input types. It does not change the source's
connection health or the uplink exit code. A quiet radio and a sequence gap
alone do not establish a receive backlog.

This page lists every metric family `/metrics` renders and describes both
other endpoints. The source of truth is `crates/manta-server/src/metrics.rs`
(families), `health.rs` (`/healthz`) and `status_doc.rs` (`/status`) in the
same crate. The bodies and sample lines below come from a local
`manta run --config` replay of the V1 test vector (`manta gen --out DIR v1`,
`[input]` `type = "file"`, `iq = true`).

## Scraping

The listener binds `[server].metrics_bind_addr` on `[server].metrics_port`.
The defaults are `127.0.0.1` and `7302`. The telnet and JSON listeners bind
`[server].bind_addr` (`0.0.0.0` by default), but the metrics listener does
not follow it: to scrape from another host, set `metrics_bind_addr`
explicitly. See
[MAN-132](DECISIONS/2026-10-08-man132-metrics-loopback-bind.md) for why.

The endpoint has no password and no TLS. Anyone who can reach the port can
read every value on this page. Restrict the port with a firewall or network
policy before you widen the bind address; see
[RUNBOOKS/network-exposure.md](RUNBOOKS/network-exposure.md).

Two per-source-IP limits apply to all three paths together:

- `metrics_max_connections_per_ip` caps concurrent connections from one
  address. The default is 8; `0` removes the per-IP cap, leaving only the
  listener's total of 64.
- `metrics_max_requests_per_ip` is a budget of 60 charges per address
  per fixed 60 s window by default. Each admitted connection is charged
  once. A connection that closes without sending a byte, times out
  reading its headers, or hits a read error (a reset, or a line that is
  over-long or not valid UTF-8) is charged but never refused. Every
  other connection counts as a request, valid HTTP or not, and is
  refused once over budget: it gets `429 Too Many Requests` with an
  empty body, whatever the path. So a TCP liveness probe or a broken
  client can spend the budget and earn the next request from that
  address a 429. A liveness probe polling `/healthz` from a scraper's
  address shares that scraper's budget. `0` disables this limit.

Both keys are under `[server]`; see [CONFIG.md](CONFIG.md#server).

A minimal Prometheus scrape config for a scraper on the same host:

```yaml
scrape_configs:
  - job_name: manta
    scrape_interval: 15s
    static_configs:
      - targets: ["127.0.0.1:7302"]
```

The default `metrics_path` (`/metrics`) is correct. Each request is served
on its own connection (`Connection: close`); a query string on the path is
ignored. Any other path or any method other than `GET` gets
`404 Not Found` with an empty body.

A Grafana dashboard and Prometheus alert rules built on these families ship
in `RUNBOOKS/monitoring/`; see
[RUNBOOKS/monitoring.md](RUNBOOKS/monitoring.md).

## Metric families

All 94 families, in the order `/metrics` renders them. Every family's
`# HELP` and `# TYPE` lines are always rendered, except these groups, each
rendered only when it is configured: the two spectrum families (MAN-141),
only for an input with `spectrum_udp`; the three PSKReporter families
(MAN-142), only with a `[pskreporter]` table; the three WSJT-X output
families (MAN-142), only with a `[[wsjtx_output]]` block; and, at the end of
the table, the ten RBN comparison families (MAN-301), only when
`[rbn_compare]` is enabled, and the three live-state families (MAN-324),
only when `[server].live_port` is set. "Present when" says when
the family also carries samples. Where it says a family has no samples, the
value is absent, not zero: the node does not measure it, so do not read the
missing series as "no loss" or "no traffic".

| Metric | Type | Labels | What it measures | Present when |
|---|---|---|---|---|
| `manta_spots_total` | counter | — | Total spots published to the broadcast bus. | Always; starts at 0. |
| `manta_spots_by_band_total` | counter | `band`, `type` | Spots published to the broadcast bus, by amateur band and spot type; sums to `manta_spots_total`. `band` is a band name such as `20m`, or `unknown` outside every band. `type` is `cq`, `de`, `beacon` or `unknown`. | One series per (band, type) pair after its first spot. No samples before the first spot. |
| `manta_spots_dropped_lagged_total` | counter | — | Spots dropped because a slow client fell behind and was disconnected. | Always; starts at 0. |
| `manta_spots_suppressed_by_filter_total` | counter | — | Spots suppressed by a client's own filter (for example `set dx filter unique`), not by a lag disconnect. | Always; starts at 0. |
| `manta_spots_dropped_write_failed_total` | counter | — | Spots dropped because a client's socket write timed out or failed before a lag or close error was observed. | Always; starts at 0. |
| `manta_spots_dropped_shutdown_total` | counter | — | Spots abandoned because the daemon shut down while a client was still in its pre-login or handshake phase, before any socket write timed out or failed. | Always; starts at 0. |
| `manta_spots_replay_abandoned_total` | counter | — | `sh/dx` history entries abandoned without being replayed, because the replay write failed or the daemon shut down mid-replay. These are re-sends of spots already counted in `manta_spots_total`, so they are counted apart from live-delivery loss. | Always; starts at 0. |
| `manta_json_stream_resumes_total` | counter | `outcome`: `resumed`, `gap`, `reset`, `refused`, `invalid` | WebSocket resume requests on the spot stream. `refused` is HTTP 429; `invalid` is HTTP 400. | Always; every outcome starts at 0. |
| `manta_json_stream_replay_abandoned_total` | counter | — | Resume records not replayed because of a failed write or shutdown. Counted separately from live delivery loss. | Always; starts at 0. |
| `manta_json_stream_history_truncated_total` | counter | — | Spots and grades evicted at the shared 10,000-record resume ceiling while inside `[server].history_minutes`. Normal ageing does not count. | Always; starts at 0. |
| `manta_spots_history_truncated_total` | counter | — | Spots evicted from `sh/dx` history at its 10,000-spot ceiling while still inside `[server].history_minutes`. Normal ageing does not increment it; a nonzero value means the ceiling has shortened the retained window. See [MAN-93](DECISIONS/2026-10-11-man93-sh-dx-history-window.md). | Always; starts at 0. |
| `manta_spots_unresolved_geography_total` | counter | — | Spots emitted with an `UNKNOWN_DXCC`, `UNKNOWN_CONTINENT` or `UNKNOWN_CQ_ZONE` sentinel on the dx or de side. The callsign did not resolve against `cty.dat`, or its entity has no row in the vendored `dxcc.tsv`, or it carries a `/MM` or `/AM` designator that places it outside any DXCC entity. | Always; starts at 0. |
| `manta_telnet_clients_connected` | gauge | — | Currently connected telnet clients. | Always. |
| `manta_json_clients_connected` | gauge | — | Currently connected JSON Lines clients. | Always. |
| `manta_ws_clients_connected` | gauge | — | Currently connected WebSocket clients. | Always. |
| `manta_active_tracks` | gauge | — | Currently decoding CW tracks: open tracks that have shown CW keying and hold a decoder ([MAN-313](DECISIONS/2026-10-13-man313-non-cw-rejection.md); with `[detector] non_cw_filter = true` a newly confirmed signal is not counted until it qualifies, typically 0.5–1.5 s, and speech, data or swept carriers are never counted). Copied from the decode loop every 250 ms; set to 0 while the source is in an outage. With several inputs, the sum over inputs after each batch (MAN-13). | Always. |
| `manta_static_crashes_total` | counter | — | Static crashes detected: times at least three quarters of the passband's channels rose 3 dB or more together for 8 ms or more, counted once per crash. A sudden band-wide level step (a gain change, or the input returning from digital silence) also counts once. Counted with any `[detector].crash_filter` value, including `"off"`. Stays 0 when the passband holds fewer than 96 channels. With several inputs, the sum over inputs (MAN-13). See [SPEC §2.7](SPEC-decode-core.md#27-band-wide-static-crash-detection-man-312) and [MAN-312](DECISIONS/2026-10-13-man312-static-crash-filter.md). | Always; starts at 0. Summed across source reconnects. |
| `manta_track_closes_total` | counter | `reason` | Tracks the detector closed since start, by `reason`: `restricted`, `unconfirmed`, `hang_expired`, `silent`, `merged`, `evicted`, `rtty`, `not_cw`, `unkeyed`, `source_end`, `reconnect`. Eleven series, zeros included. Every track the detector opens, unconfirmed candidates included, closes exactly once, so after the source ends the series sum to the tracks opened ([MAN-535](DECISIONS/2026-11-11-man535-close-all-close-counts.md)). `source_end` counts tracks still open at a plain end of stream or stop. `reconnect` counts tracks still open at an outage teardown: a reconnect, a stall, a read error or a stop during an outage. With several inputs, the sum over inputs. | Always; starts at 0. Summed across source reconnects. |
| `manta_rtty_signals` | gauge | `band` | RTTY (two-tone FSK) signals the detector currently marks, by amateur band. CW tracks are not started on a marked signal ([MAN-314](DECISIONS/2026-10-11-man314-rtty-recognition.md)). `band` is a band name such as `20m`, or `unknown` outside every band. Copied from the decode loop on every change; set to 0 while the source is in an outage and at shutdown. With several inputs, every input's marks together; an input in an outage drops only its own (MAN-13). | One series per band after the first RTTY mark in that band; the series stays (at 0) after its signals clear. No samples before the first mark. |
| `manta_source_health` | gauge | `source` | Health of each input source: 1 healthy, 0 unhealthy. `source` is the input type: `file`, `audio`, `kiwi`, `soapy`, `hpsdr` or `ka9q`; with several `[[input]]` entries it is each entry's `name` (MAN-13), and an input that has ended while the daemon runs on reads 0 from then on (a clean end at shutdown is left as it was). | One series per registered source, from the first health report. A file replay reports 1 at startup. Reconnecting sources report on each connect and disconnect; HPSDR reads 0 until the radio is confirmed live, and ka9q-radio until the first RTP packet of its channel arrives. |
| `manta_source_outages_total` | counter | `source` | Times each input source went from healthy to unhealthy (a lost connection or failed read). A source that starts unhealthy has not had an outage. | Same `source` set as `manta_source_health`; starts at 0. |
| `manta_source_down_seconds_total` | counter | `source` | Seconds each input source spent in outages that have ended. An outage still in progress is added when it ends; until then it shows only as `manta_source_health` 0. | Same `source` set as `manta_source_health`; starts at 0. |
| `manta_input_dropped_packets_total` | counter | `source` | Input packets estimated lost in transit before reaching the decoder. With several `[[input]]` entries, one series per entry's `name` (MAN-13). | HPSDR, KiwiSDR, ka9q-radio, SoapySDR and live audio sources: from startup at 0, sampled every second, summed across reconnects. SoapySDR stays at 0 (a driver overflow carries no lost-sample estimate; see [MAN-233](DECISIONS/2026-10-15-man233-soapy-overflow-visibility.md)). Live audio stays at 0: its loss is a capture-ring overrun, not packets, and is counted by `manta_input_queue_dropped_samples_total` ([MAN-530](DECISIONS/2026-11-09-man530-audio-ring-overrun-visibility.md)). File sources show the `# TYPE` line but no samples: absent, not zero. |
| `manta_input_gaps_detected_total` | counter | `source` | Distinct input-stream gap events detected. One gap may account for several dropped packets. | HPSDR, KiwiSDR, ka9q-radio, SoapySDR and live audio sources, as for `manta_input_dropped_packets_total`. SoapySDR counts driver stream-overflow events, one per overflow the driver returns as a read error, each also warned rate-limited on the log; an overflow a driver flags only with `SOAPY_SDR_END_ABRUPT` on a successful read is not counted (MAN-233). Live audio counts contiguous runs of frames its 8192-frame capture ring rejected: adjacent dropping callbacks with no accepted frame between them are one gap, and the first loss warns on the log, then at most once per 60 s (MAN-530). `source="audio"` with one input; with `[[input]]`, the configured name. File sources: absent, not zero. |
| `manta_input_malformed_packets_total` | counter | `source` | Input datagrams or frames discarded as malformed: wrong length, or correct length but failed framing or sync validation (MAN-22). For KiwiSDR also every binary frame whose tag is not `SND` or `MSG`, and every WebSocket text frame, since a receiver never sends either on its sound channel ([MAN-533](DECISIONS/2026-11-09-man533-no-usable-samples-reconnect.md)). | HPSDR, KiwiSDR, ka9q-radio, SoapySDR and live audio sources, as for `manta_input_dropped_packets_total`. SoapySDR and live audio stay at 0 (no malformed-packet concept; MAN-233, MAN-530). File sources: absent, not zero. |
| `manta_input_queue_dropped_samples_total` | counter | `source` | Complex IQ samples evicted from this input's bounded queue because its consumer fell behind, at the hardware rate before decimation. Exact sample count, not packets, network loss or outage duration. Cumulative across reconnects; resets on process restart. Reduce load or configured rate if it grows. For live audio (MAN-530) it is the exact number of frames rejected from the full 8192-frame (~170 ms) capture ring when the decode thread falls behind; one mono frame is one input sample. A 500 ms stall with an empty ring at 48 kHz drops 24000 − 8192 = 15808. | Inputs with `InputHealthCounters`, live audio included; zero if no queue samples have been lost, including other packet sources. Counters can grow before the engine reaches the buffered loss boundary, and a loss with no later captured frame is still counted. Sources without counters (files) omit the series. |
| `manta_input_lost_samples_total` | counter | `source` | Input samples the source lost before the decoder: wire or kernel-buffer loss counted by the input, plus samples evicted from its bounded queue. Per source, summed across reconnects. HPSDR protocol 1 counts wire loss exactly from the Metis packet counter (MAN-634); HPSDR protocol 2, KiwiSDR and ka9q-radio count the losses they already report, and live audio counts the frames its capture ring rejects. Wire loss and eviction are disjoint, so the total never double counts. A stretch of lost samples a recorded input reports also lands as a `gap` record in its recording metadata. | Inputs with `InputHealthCounters`, live audio included; zero when none lost. Counters can grow before the engine reaches the buffered loss boundary, and a loss with no later sample (the tail of a stream) is still counted. Sources without counters (files) omit the series. |
| `manta_input_falling_behind` | gauge | `source` | 1 when a protocol-1 source's oldest retained IQ is strictly more than one second old, or it drained IQ of that age within the last two seconds; 0 after catchup and the reporting window. An input may be late with no proven loss, or lose samples without currently being late. The log names the source and its cumulative lost-sample count on entry. Socket arrival time is measured at host ingress where supported and at socket read otherwise. | One series per protocol-1 input while the current radio generation has an observation. It disappears during reconnect, after detachment and before first valid IQ. |
| `manta_input_bad_samples_total` | counter | `source` | Input samples replaced with silence (`0+0j`) because a component was NaN, infinite, or larger than 1e17 in magnitude, counted where they enter the channelizer. Decoding continues. A filter that runs before the channelizer can turn one bad source sample into several replaced ones: up to about 64 per halfband stage with `--capture-rate-hz`, or about 257 through a sound card's Hilbert filter (511 taps, 256 of them nonzero: that many outputs' imaginary parts, plus one delay-matched real part; MAN-273). See [SPEC §1.3](SPEC-decode-core.md#13-structure-and-per-hop-processing-wola-form) step 0 and [MAN-234](DECISIONS/2026-10-15-man234-bad-input-samples.md). | Every source; 0 from startup with a `[server]` table; summed across reconnects. |
| `manta_input_conditioned_samples_total` | counter | `source`, `stage`, `mark` | Input samples an `[input]` conditioning stage changed, flagged or marked uncertain. Stages are `impulse` and `dc`; marks are `repaired`, `flagged`, `corrected`, `uncertain`. Counts come from the channelizer's exact log totals, summed across reconnects. | `run` with `[server]`; starts at 0 for marks a configured mode can produce: DC apply has `corrected`, impulse observe has `flagged`/`uncertain`, impulse apply also has `repaired`. Off stages and DC observe have no series. |
| `manta_input_attenuation_db` | gauge | `source` | The step attenuation, in dB, that automatic attenuation has set on the radio's ADC0 (0 to 30, in 6 dB steps). This is the value manta writes to high-priority byte 1443, not a readback from the radio. See [Automatic attenuation](CONFIG.md#automatic-attenuation) and [MAN-308](DECISIONS/2026-10-27-man308-hpsdr-auto-attenuation.md). | Only for a `type = "hpsdr"` input with `auto_attenuation = true`, once it has opened as protocol 2; sampled every second. Other inputs get the `# TYPE` line and no samples. |
| `manta_input_attenuation_changes_total` | counter | `source` | How many times automatic attenuation changed the step attenuator, raises and lowers together, since the daemon started. Counts across reconnects. | As `manta_input_attenuation_db`; starts at 0. |
| `manta_input_spots_total` | counter | `source` | Spots this input decoded and published, attributed by the emitting track's id (MAN-13's interleaved ids). With several `[[input]]` entries the series sum to `manta_spots_total`; with one entry there is no series, and `manta_spots_total` is that input's count. See [MAN-14](DECISIONS/2026-10-19-man14-per-receiver-hearing-visibility.md). | Only with two or more `[[input]]` entries: one series per entry's `name`, 0 from startup. With one input, the `# TYPE` line but no samples. |
| `manta_input_distinct_calls_total` | counter | `source` | Distinct callsigns this input decoded spots for since the daemon started. Kept as a set of 64-bit FNV-1a hashes, at most 20,000 per input: past that, new calls are not counted (a one-time warning says so), so the value is then a floor. | As `manta_input_spots_total`. |
| `manta_input_cross_input_dupes_total` | counter | `source` | Candidate spots this input had withheld because another input had already spotted the same signal (MAN-13's cross-input dedupe: within 600 s, in the same 300 Hz bucket or within one channel across a bucket edge). `source` is the withheld input, the one that lost: each count shows that it heard the station too. | As `manta_input_spots_total`. |
| `manta_input_silent` | gauge | `source` | 1 when a healthy input published no spots and lost no cross-input dedupes over the last `[server].silent_input_warning_secs` window while another input published at least one spot, else 0. Evaluated once per window; an input whose sample delivery was unhealthy during the window is not flagged, nor is any input when every input was quiet. Back to 0 promptly when the input publishes a spot, loses a cross-input dedupe, or becomes unhealthy. Not part of `/healthz`: a silent input that still delivers samples reads `manta_source_health` 1. | As `manta_input_spots_total`. Stays 0 with `silent_input_warning_secs = 0`. |
| `manta_list_info` | gauge | `list`, `sha256`, `origin` | Always 1. Names the reference list each consumer uses now: `list` is `cty`, `scp` or `patterns` (the callsign-pattern list, MAN-542); `sha256` is the SHA-256 of its bytes; `origin` is `bundled`, `file`, `cache` or `download`. A swap replaces the series. | Always with `[server]`; one series per list, so every daemon has a `patterns` series. |
| `manta_list_refresh_total` | counter | `list`, `outcome` | Download attempts by outcome: `updated` (a new version passed the checks and is in use), `unchanged` (304, or the same bytes), `failed` (network or HTTP error, or rejected by the checks). | With `refresh_lists` on, for each list the refresher manages; all three outcomes start at 0. No samples otherwise. `list="patterns"` series exist only with `[spot] pattern_url` set and `pattern_path` unset. |
| `manta_list_last_success_timestamp_seconds` | gauge | `list` | Unix time manta last confirmed the list in use is current with its URL (an `updated` or `unchanged` attempt, or the cache's `checked_at` at startup). Alert on `time() - manta_list_last_success_timestamp_seconds{list="cty"} > 8*86400` (likewise `{list="patterns"}`, also checked every 7 days). | With `refresh_lists` on, once the list has been confirmed at least once. Absent means never confirmed. For `list="patterns"`, only with `[spot] pattern_url` set and `pattern_path` unset. |
| `manta_uplink_sent_total` | counter | — | Spots forwarded to RBN uplink targets; the sum over every configured target. Includes relayed spots (MAN-320). | Always, one series. Stays 0 with no `[[rbn_uplink]]` configured. |
| `manta_callsign_lookups_total` | counter | `outcome` | Callsign lookups (MAN-318), one per callsign request the `manta-lookup` thread takes off its queue (concurrent spots of one call share one request): `found` and `not_found` are QRZ.com's answers; `failed` is no answer (none within 10 s, a network or HTTP error, a refused login, or skipped while lookups pause after one of those). | With `[callsign_lookup]` enabled on a live `run` with `[server]`; all series start at 0. No samples otherwise. |
| `manta_callsign_lookup_withheld_total` | counter | — | Spots not published because QRZ.com does not list the callsign, from a fresh or a cached answer. Counts spots, not requests. | With `[callsign_lookup]` enabled on a live `run` with `[server]`; all series start at 0. No samples otherwise. |
| `manta_callsign_lookup_unverified_total` | counter | — | Spots published without a QRZ.com answer: the lookup failed, was unanswered 10 s after the spot was held, or the lookup queue was full. Counts spots, not requests. A spot published after a `found` answer appears only in `manta_spots_total`. | With `[callsign_lookup]` enabled on a live `run` with `[server]`; all series start at 0. No samples otherwise. |
| `manta_uplink_suppressed_total` | counter | — | Spots not sent to an RBN uplink target because of `dry_run` or its `spot_types` setting; the sum over every configured target. | Always, one series. Stays 0 with no `[[rbn_uplink]]` configured. |
| `manta_uplink_ceiling_suppressed_total` | counter | — | Spots not sent to an RBN uplink target because its `max_spots_per_minute` ceiling was reached; the sum over every configured target. | Always, one series. Stays 0 with no `[[rbn_uplink]]` configured. |
| `manta_uplink_dropped_lagged_total` | counter | — | Spots the uplink fell behind on and lost before its next reconnect; the sum over every configured target. | Always, one series. Stays 0 with no `[[rbn_uplink]]` configured. |
| `manta_uplink_dropped_write_failed_total` | counter | — | Spots dropped because a write to an RBN uplink target's socket timed out or failed; the sum over every configured target. | Always, one series. Stays 0 with no `[[rbn_uplink]]` configured. |
| `manta_uplink_dropped_disconnected_total` | counter | — | Spots dropped when an RBN uplink connection was torn down for a reason other than a failed write (rate limit, protocol violation, stalled login, shutdown); the sum over every configured target. | Always, one series. Stays 0 with no `[[rbn_uplink]]` configured. |
| `manta_uplink_reconnects_total` | counter | — | Reconnect attempts by the RBN uplink: one per failed or dropped connection, including attempts that never connected (an unreachable target counts on every retry); the sum over every configured target. | Always, one series. Stays 0 with no `[[rbn_uplink]]` configured. |
| `manta_uplink_connected` | gauge | — | Count of configured RBN uplink targets currently connected. A raw instantaneous count: a flapping target can read as connected here. | Always, one series. 0 with no `[[rbn_uplink]]` configured. |
| `manta_uplink_target_enabled` | gauge | `target` | Whether this configured RBN uplink target is enabled (1) or configured but disabled (0). | One series per `[[rbn_uplink]]` entry, disabled entries included. `target` is `host:port`; the second and later exact duplicates get `#N` appended. No `[[rbn_uplink]]`: no samples. |
| `manta_uplink_target_connected` | gauge | `target` | Whether this RBN uplink target is currently connected (1) or not (0). | One series per `[[rbn_uplink]]` entry, as for `manta_uplink_target_enabled`. |
| `manta_uplink_target_sent_total` | counter | `target` | Spots forwarded to this RBN uplink target. | One series per `[[rbn_uplink]]` entry, starting at 0. |
| `manta_uplink_target_suppressed_total` | counter | `target` | Spots not sent to this RBN uplink target because of `dry_run` or its `spot_types` setting. | One series per `[[rbn_uplink]]` entry, starting at 0. |
| `manta_uplink_target_ceiling_suppressed_total` | counter | `target` | Spots not sent to this RBN uplink target because its `max_spots_per_minute` ceiling was reached. | One series per `[[rbn_uplink]]` entry, starting at 0. |
| `manta_uplink_target_dropped_lagged_total` | counter | `target` | Spots this target fell behind on and lost before its next reconnect. | One series per `[[rbn_uplink]]` entry, starting at 0. |
| `manta_uplink_target_dropped_write_failed_total` | counter | `target` | Spots dropped because a write to this target's socket timed out or failed. | One series per `[[rbn_uplink]]` entry, starting at 0. |
| `manta_uplink_target_dropped_disconnected_total` | counter | `target` | Spots dropped when this target's connection was torn down for a reason other than a failed write. | One series per `[[rbn_uplink]]` entry, starting at 0. |
| `manta_uplink_target_reconnects_total` | counter | `target` | Reconnect attempts for this RBN uplink target: one per failed or dropped connection, including attempts that never connected. The `# HELP` text says "reestablished", but a never-reachable target counts on every retry. | One series per `[[rbn_uplink]]` entry, starting at 0. |
| `manta_uplink_target_recent_reconnects` | gauge | `target` | Reconnect attempts (failed or dropped connections, as counted by `manta_uplink_target_reconnects_total`) for this RBN uplink target within the last 300 s (the MAN-44 flapping window). 3 or more makes `/status` report the target `flapping`, so an unreachable target reads `flapping` rather than `down` once it has retried 3 times. | One series per `[[rbn_uplink]]` entry, starting at 0. |
| `manta_relay_up` | gauge | `relay`, `kind` | 1 while a skimmer relay is logged in, or while a WSJT-X relay has received a WSJT-X datagram (any type, heartbeats included) within the last 60 s; else 0. Datagrams from manta's own `[[wsjtx_output]]` (an `Id` starting `manta-`) do not count (MAN-142). Always 0 for a disabled block. | One series per configured `[[skimmer_relay]]`/`[[wsjtx_relay]]` block, disabled blocks included, 0 from startup; no series without one. `relay` is `host:port` for a skimmer relay and the `listen` address for a WSJT-X relay; `kind` is `skimmer` or `wsjtx`. |
| `manta_relay_spots_total` | counter | `relay`, `kind` | Spots this relay handed to the RBN uplink. Each enabled `[[rbn_uplink]]` target then counts it in its own `sent`/`suppressed`/`ceiling_suppressed`/`dropped_*` series, as it counts manta's own spots. | One series per configured `[[skimmer_relay]]`/`[[wsjtx_relay]]` block, 0 from startup; no series without one. |
| `manta_relay_dropped_total` | counter | `relay`, `kind`, `reason` | Spot lines or decodes this relay received and did not forward, by reason. Skimmer reasons: `other_spotter` (the line's `DX de` call is not `callsign`), `not_cw` (a well-formed spot line in another mode, e.g. RTTY), `bad_call` (the spotted call fails the relay's call check). WSJT-X reasons: `bad_datagram`, `replay` (`New` = false), `off_air` (`.wav` playback), `low_confidence`, `no_dial` (no `Status` from that instance yet, or dial 0), `mode` (not FT8 or FT4), `not_cq`, `no_call` (no caller, or a hashed `<...>` call), `duplicate` (same call, mode and band within 600 s), `own_output` (datagrams from manta's own `[[wsjtx_output]]`, an `Id` starting `manta-`; not counted as heard, MAN-142). Banners, prompts and talk lines are not counted. | One series per configured block and reason, 0 from startup; only the reasons for the block's `kind` are rendered (3 for `skimmer`, 10 for `wsjtx`). No series without a relay block. |
| `manta_spectrum_datagrams_total` | counter | `input` | Spectrum datagrams this input handed to the OS for N1MM+'s Spectrum Display (MAN-141). UDP gives no delivery signal, so a datagram a firewall drops on the N1MM+ PC still counts here. | One series per input with `spectrum_udp`, 0 from startup; no series without one. `input` is the input's name. |
| `manta_spectrum_dropped_total` | counter | `input`, `reason` | Spectrum frames this input did not send, by reason: `queue_full` (the decode thread found the sender's 4-frame queue full), `rate_limit` (the frame came less than 100 ms of wall time after this feed's last datagram: the 2 s startup calibration burst, or an unpaced file replay), `send_error` (the OS refused the send; the first one per feed is also logged as a warning). | One series per input with `spectrum_udp` and reason, all three at 0 from startup; no series without one. |
| `manta_pskreporter_reports_total` | counter | none | Spot reports in datagrams handed to the OS for PSKReporter (MAN-142). UDP gives no delivery signal, so "handed to the OS" is the strongest claim; a PSKReporter outage shows nothing here. | With a `[pskreporter]` table (enabled or not, and also when a file replay turned it off), 0 from startup; no series without the table. |
| `manta_pskreporter_datagrams_total` | counter | none | IPFIX datagrams handed to the OS for PSKReporter. At most one every 300 s, unless a datagram fills its 1400 bytes or manta is shutting down. | As `manta_pskreporter_reports_total`. |
| `manta_pskreporter_dropped_total` | counter | `reason` | Validated spots not reported to PSKReporter, by reason: `spot_type` (held back by `spot_types`), `rate_gate` (the same call on the same band was reported less than 300 s earlier; much larger than `reports_total` is normal for a station that CQs), `lagged` (the worker fell behind the spot bus), `resolve_error` (the host did not resolve when a datagram was due), `send_error` (the datagram's `send_to` failed). | As `manta_pskreporter_reports_total`, all five reasons at 0 from startup. |
| `manta_wsjtx_output_spots_total` | counter | `destination` | Spots sent to this destination as a WSJT-X `Decode` (MAN-142). | One series per configured `[[wsjtx_output]]` block, disabled blocks included, 0 from startup; no series without one. `destination` is the block's `destination`. |
| `manta_wsjtx_output_datagrams_total` | counter | `destination` | WSJT-X datagrams of every type (`Heartbeat`, `Status`, `Decode`, `Close`) handed to the OS for this destination. A firewall that drops them on the logger's PC still counts here. | As `manta_wsjtx_output_spots_total`. |
| `manta_wsjtx_output_dropped_total` | counter | `destination`, `reason` | Spots not sent to this destination, by reason: `lagged` (the worker fell behind the spot bus), `send_error` (the spot's `Status` or `Decode` failed to send). | As `manta_wsjtx_output_spots_total`, both reasons at 0 from startup. |
| `manta_ftx_cycles_total` | counter | `input`, `mode`, `outcome` | FT8/FT4 slots this input's windows of `mode` reached (MAN-323); an input that covers two windows of one mode counts both in one series. `decoded`: handed to the decoder. `dropped`: a complete slot replaced by the next one before the decoder reached it (live only: the decoder is behind). `incomplete`: a slot the stream did not deliver whole (the slot in progress at startup or shutdown, or one broken by a gap). `mode` is `FT8` or `FT4`. | One series per input, attempted mode and outcome, 0 from startup; none while no input decodes FT8/FT4, which today is always: the input key that turns the decoder on is still to land under MAN-323. |
| `manta_ftx_decodes_total` | counter | `mode` | Messages the FT8/FT4 decoder returned, any text (MAN-323). | One series per mode with an attempted window, 0 from startup; none while no input decodes FT8/FT4, which today is always: the input key that turns the decoder on is still to land under MAN-323. |
| `manta_ftx_spots_total` | counter | `mode` | FT8/FT4 spots published on the JSON stream (MAN-323). | One series per mode with an attempted window, 0 from startup; none while no input decodes FT8/FT4, which today is always: the input key that turns the decoder on is still to land under MAN-323. |
| `manta_ftx_decode_seconds` | gauge | `input`, `mode` | Wall time of the most recent FT8/FT4 decode of this input's windows of `mode` (MAN-323). With two windows of one mode it holds whichever decoded last. A value near the slot length (15 s FT8, 7.5 s FT4) means the host cannot keep up. | One series per input and attempted mode, 0 from startup; none while no input decodes FT8/FT4, which today is always: the input key that turns the decoder on is still to land under MAN-323. |
| `manta_start_time_seconds` | gauge | — | Unix time at which this daemon's spot server and metrics endpoint started. A change means the daemon restarted. | Always. |
| `manta_uptime_seconds` | gauge | — | Seconds since this daemon's spot server and metrics endpoint started, from a monotonic clock. | Always. |
| `manta_build_info` | gauge | `version`, `git_sha`, `features` | Build metadata; the value is always 1. Labels carry the crate version, the git commit (`unknown` for a build with no `.git` and no `MANTA_GIT_SHA`, such as a local `docker build` without the build-arg; the published image passes its release commit; a build-time `MANTA_GIT_SHA` override that is a full 40- or 64-hex commit is cut to its first 12 lower-case characters, and any other override is used verbatim if it is SemVer build metadata, so it need not be a hex SHA — see `decoderVersion` in [SPOT-SCHEMA.md](SPOT-SCHEMA.md)) and the compiled-in optional features (`none` if there are none). | Always in the daemon, one series. |
| `manta_decode_latency_seconds` | histogram | `le` | Wall-clock time the decode thread spent processing one input chunk (channelize, track, decode, validate), excluding the wait for source data. To keep up with real time each observation must stay below that chunk's own duration, n samples / sample rate. A full chunk is 2048 samples, but KiwiSDR, HPSDR, ka9q-radio and the last read of a file can return shorter ones, so 2048 / sample rate is only the full-chunk upper bound, not a threshold every observation can be compared with. Buckets: 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5 s and `+Inf`, plus `_sum` and `_count`. | From startup: the daemon publishes an all-zero histogram just before the decode loop starts, then refreshes it every 250 ms. A scrape in the instant before that sees the `# TYPE` line only. |
| `manta_decode_chars_total` | counter | — | Characters decoded across every track (`CharDecoded` events). The denominator for the garble rate below. | From startup at 0: the daemon publishes it just before the decode loop starts, then refreshes it every 250 ms with `manta_decode_latency_seconds`. |
| `manta_decode_garbles_total` | counter | — | Characters the decoder could not match to any Morse character (every beam branch rejected the marks), across every track. Engines `legacy` and `edge-legacy` produce garbles; `hsmm` never does. Rare on a healthy node: the beam usually commits a wrong character instead (V8w: 3 garbles in 9,690 characters), so read a sudden rise as a fault. See [MAN-118](DECISIONS/2026-10-12-man118-decode-quality-metrics.md). | As `manta_decode_chars_total`. |
| `manta_track_rail_ratio` | histogram | `le` | Keying-rail ratio (mark rail / space rail amplitude) of each decoding track, sampled once per second per track at the same hop `TrackMeta` reports on. Deep, clean keying reads high (V1: median 22); fading or QRM eating the keying depth pulls it toward 2, the floor the rails collapse to (V5's CCIR-poor fading: median 3.3). `le="2"` counts samples at that floor. Buckets: 2, 2.5, 3, 4, 6, 10, 16, 25, 40, 63 and `+Inf`, plus `_sum` and `_count`. `legacy` engine only. No `track_id` label: each observation is one track's value. | As `manta_decode_chars_total`. Buckets stay at 0 until a track's rails initialise, and always under `[decode] engine = "edge-legacy"` or `"hsmm"`, which have no keying rails. |
| `manta_candidate_repetitions` | histogram | `le` | One observation per callsign candidate the repetition gate scored: how many message-distinct decodes of that call near that frequency it had seen within the trailing 90 s, this one included. A candidate needs 2, 3 or 5 to spot by its callsign-pattern tier (2 for every call at validation_level minimal), so the `le="1"` share is the share of candidates nobody repeated (a busted-call proxy). Buckets: 1, 2, 3, 4, 5, 6, 8, 10, 15, 20 and `+Inf`, plus `_sum` and `_count`. | As `manta_decode_chars_total`. |
| `manta_candidate_decisions_total` | counter | `decision`, `reason` | Validation decisions about callsign candidates since start, by `decision` (`spotted`, `withheld`, `deferred`) and `reason` (the `candidateDecision` reasons in docs/LIVE-STATE.md, or `none` on `spotted`). Twenty series, zeros included: `spotted`/`none`, seventeen `withheld` reasons, `deferred`/`beaconPending` and `deferred`/`lookupPending`. `spotted` counts canonical admissions; `withheld`/`w1aw` counts admissions of W1AW that canonical outputs omit while permissive outputs keep the spot (MAN-635), so `manta_spots_total` can exceed `spotted`. A candidate withheld for repetition and spotted later counts once in each series, so `rate(...{reason="repetition"}[1h])` against `rate(...{decision="spotted"}[1h])` says whether misses are mostly single-copy calls (MAN-207). | As `manta_decode_chars_total`. |
| `manta_call_occurrences_not_candidate_total` | counter | `role` | Decoded callsign occurrences since start that never became a spot candidate because of their MAN-201 role, by `role`: `addressee` (the station being called), `relayed_mention`, `uncertain`, and `self_id` for a sign-off self-ID such as `TU <call>` that has no spot form. Only words with a plausible callsign structure count. Four series, zeros included. Each occurrence counts once, when its role settles; one that an allowlist reload later makes a candidate stays counted (MAN-207). | As `manta_decode_chars_total`. |
| `manta_healthy` | gauge | — | Whether `/healthz` currently reports this node healthy (1) or not (0). Same evaluation as `/healthz`. | Always. |
| `manta_listener_up` | gauge | `listener` | Whether each listener is currently up (1) or down (0). `listener` is `telnet`, `json`, `metrics`, or `live` for the live-state stream. | One series per listener once the listeners have started; a listener whose task ends reads 0. The `live` series is registered only when `[server].live_port` is set. |
| `manta_rbn_compare_grades_total` | counter | `band`, `grade` | Spots graded against the RBN feed since start, by the spot's band and grade (`match`, `disagree`, `elsewhere`, `none`, `unknown`). | Only with `[rbn_compare]` enabled: the family's `# HELP`/`# TYPE` lines are absent otherwise. One series per (band, grade) pair after its first grade. |
| `manta_rbn_compare_grades_last_hour` | gauge | `band`, `grade` | Spots graded in the last hour, by band and grade. | Only with `[rbn_compare]` enabled, as for `manta_rbn_compare_grades_total`. |
| `manta_rbn_compare_disagreements_last_hour` | gauge | `band`, `kind` | Spots graded `disagree` in the last hour, by band and the tolerance that failed (`frequency` or `speed`); a spot failing both counts under each. | Only with `[rbn_compare]` enabled. |
| `manta_rbn_compare_freq_offset_median_hz` | gauge | `band` | Median of manta's frequency minus RBN's modal frequency, in Hz, over spots graded `match` or `disagree` in the last hour. | Only with `[rbn_compare]` enabled, per band with at least one such spot. |
| `manta_rbn_compare_freq_offset_samples` | gauge | `band` | Spots the median frequency offset is computed over. | As for `manta_rbn_compare_freq_offset_median_hz`. |
| `manta_rbn_compare_freq_offset_median_ppm` | gauge | `band` | MAN-541: median of each of those spots' offset divided by RBN's modal frequency, in parts per million (the band's skew), rounded to 0.001. Positive: manta reads high. | Only with `[rbn_compare]` enabled, as for `manta_rbn_compare_freq_offset_median_hz`. |
| `manta_rbn_compare_skew_warning` | gauge | `band` | MAN-541: 1 while the band's skew has been beyond `[rbn_compare].skew_warn_ppm` for 30 minutes, on a reading of at least 20 spots whose error is at most a third of that limit; else 0. The same state adds a `WARN rbn skew` line to `/healthz` and fires the shipped `MantaRbnSkew` alert. | Only with `[rbn_compare]` enabled, as for `manta_rbn_compare_freq_offset_median_hz`. |
| `manta_rbn_compare_feed_connected` | gauge | — | Whether the RBN feed is logged in and delivering lines (1) or not (0). | Only with `[rbn_compare]` enabled. |
| `manta_rbn_compare_feed_reports_total` | counter | — | CW reports accepted from the RBN feed. | Only with `[rbn_compare]` enabled; starts at 0. |
| `manta_rbn_compare_feed_reconnects_total` | counter | — | RBN feed connections lost or failed. | Only with `[rbn_compare]` enabled; starts at 0. |
| `manta_rbn_compare_pending` | gauge | — | Spots not yet graded: waiting for their comparison window to close, or held past the close while the feed is silent. | Only with `[rbn_compare]` enabled. |
| `manta_rbn_compare_ungraded_total` | counter | — | Spots never graded: the pending queue was full, or the comparator lagged the spot bus. | Only with `[rbn_compare]` enabled; starts at 0. |
| `manta_live_clients_connected` | gauge | — | Live-state stream clients connected now, raw TCP and WebSocket together. Live clients are not counted in `manta_json_clients_connected` or `manta_ws_clients_connected`. See [LIVE-STATE.md](LIVE-STATE.md). | Only with `[server].live_port` set: the family's `# HELP`/`# TYPE` lines are absent otherwise. |
| `manta_live_records_total` | counter | `kind` | Live-state records published to at least one connected client, by `kind`: `bandState`, `trackState`, `candidateDecision` or `trackClosed`. Records are built only while a live client is connected, so nothing is counted while none is. | Only with `[server].live_port` set, as for `manta_live_clients_connected`. |
| `manta_live_records_dropped_total` | counter | `reason` | Live-state records a disconnected client never received, by `reason`: `lagged` (the client fell more than 4096 records behind), `write_failed` (a write, or the client's WebSocket handshake, timed out or failed) or `shutdown` (unsent when the daemon stopped). The spot-loss counters (`manta_spots_dropped_lagged_total`, `manta_spots_dropped_write_failed_total`, `manta_spots_dropped_shutdown_total`) never count live records, so they still mean spots. | Only with `[server].live_port` set, as for `manta_live_clients_connected`. |

### HPSDR input counters by protocol

MAN-305: the names, labels and 1 Hz sampling are the same for both openHPSDR
protocols; the meaning differs. For a protocol-1 radio (Hermes-Lite 2, and
the Red Pitaya `sdr_receiver_hpsdr` images) the packet counters are
sequence-proven since MAN-634: the driver tracks the Metis header's
per-packet counter (bytes 4-7), which the upstream Red Pitaya server
increments per IQ datagram, so a jump of *k* counts exactly *k* datagrams
lost (each `USB_FRAMES_PER_PACKET x samples_per_usb_frame(n)` samples in
every DDC of the device, reported through the 0.5 s splice split). A radio
whose counter never advances stays inert (nothing is reported), a small
backward jump is delivered, and a jump no wall clock can explain is a
restart: one gap event, no sample count. The pre-MAN-634 arrival-cadence
estimator, which reported reader scheduling rather than loss, is retired.
For a protocol-2 radio (ANAN):

| Metric | Definition for a protocol-2 radio | Source |
|---|---|---|
| `manta_input_dropped_packets_total{source="hpsdr"}` | IQ datagrams proven lost by DDC0's 32-bit sequence number: a jump from *n* to *n + k + 1* adds *k*. Each datagram is 238 samples (1.24 ms at 192 kHz). Radio restarts add nothing, because the count is unknown, and neither does a jump larger than the time since the last datagram allows (one full socket buffer beyond it), which counts as a restart. After manta pauses reading for 100 ms or more (for example while a multi-input run waits for another receiver to open), that time runs from the start of the pause, less the samples read since, until one socket buffer of datagrams has been read. A datagram drained from the backlog may have waited the whole pause, so a buffer overflow during the pause counts as dropped datagrams, not as a restart (MAN-423). | `Protocol2IqSource` sequence tracker → `InputHealthCounters::record_dropped` |
| `manta_input_gaps_detected_total{source="hpsdr"}` | Loss events: one per sequence jump, plus one per radio restart (sequence back to 0). | `record_gap` |
| `manta_input_malformed_packets_total{source="hpsdr"}` | Datagrams discarded unread: a wrong length or header on the IQ port, an unknown source port from the radio, or any datagram from another address. | `record_malformed` |
| `manta_source_health{source="hpsdr"}` | Unchanged: 1 once a valid IQ datagram has arrived since the last open, else 0. | `confirmed_live_handle` |
| `manta_input_attenuation_db{source="hpsdr"}` | With `auto_attenuation = true`: the dB manta last wrote to ADC0's step attenuator (high-priority byte 1443). ADC overload reported for 2 s adds 6 dB, up to 30; 10 minutes with none removes 6 dB. A reconnect keeps the level. | `Protocol2IqSource` controller → `AutoAttenuation` → 1 Hz poller |
| `manta_input_attenuation_changes_total{source="hpsdr"}` | With `auto_attenuation = true`: raises and lowers made since the daemon started, across reconnects. | `AutoAttenuation::record` → 1 Hz poller |

Protocol 1 has no automatic attenuation: an input whose radio answers as
protocol 1 publishes neither attenuation family. See
[MAN-308](DECISIONS/2026-10-27-man308-hpsdr-auto-attenuation.md).

On the decoder side, a gap shorter than 0.5 s is spliced and the spot clock
jumps by the lost samples, so spot timestamps stay true and tracks stay open;
a gap of 0.5 s or more, or a restart, also closes every track in progress, as
a reconnect does. See
[MAN-305](DECISIONS/2026-10-19-man305-hpsdr-protocol-2-input.md).

### Sample

Lines from `/metrics` during the V1 replay. `# HELP` lines, most families
and eight of the histogram's bucket lines are omitted:

```text
# TYPE manta_spots_by_band_total counter
manta_spots_by_band_total{band="20m",type="cq"} 1
# TYPE manta_source_health gauge
manta_source_health{source="file"} 1
# TYPE manta_input_dropped_packets_total counter
# TYPE manta_uplink_target_connected gauge
# TYPE manta_build_info gauge
manta_build_info{version="0.1.0",git_sha="d3bfa7c0c47a",features="none"} 1
# TYPE manta_decode_latency_seconds histogram
manta_decode_latency_seconds_bucket{le="0.0005"} 1476
manta_decode_latency_seconds_bucket{le="0.001"} 4245
manta_decode_latency_seconds_bucket{le="0.0025"} 5066
manta_decode_latency_seconds_bucket{le="0.005"} 5071
manta_decode_latency_seconds_bucket{le="+Inf"} 5071
manta_decode_latency_seconds_sum 3.670230484
manta_decode_latency_seconds_count 5071
# TYPE manta_listener_up gauge
manta_listener_up{listener="json"} 1
manta_listener_up{listener="metrics"} 1
manta_listener_up{listener="telnet"} 1
```

The file source has no packet-loss model and the config has no
`[[rbn_uplink]]`, so the input and per-target families show only their
`# TYPE` lines.

For shared HPSDR radios, packet-drop, transport-gap and malformed-packet
series are per-input views of the same radio-wide transport counters. Do not
sum those series across receivers for a radio total. Queue-drop counters are
independent per receiver. For example:

```text
# HELP manta_input_queue_dropped_samples_total Complex IQ samples discarded from an input queue because its consumer fell behind.
# TYPE manta_input_queue_dropped_samples_total counter
manta_input_queue_dropped_samples_total{source="80m"} 1200
manta_input_queue_dropped_samples_total{source="40m"} 0
manta_input_queue_dropped_samples_total{source="20m"} 0
manta_input_queue_dropped_samples_total{source="15m"} 0
```

## /healthz

`GET /healthz` returns `Content-Type: text/plain; charset=utf-8`:

- `200 OK` when the node is healthy. The first body line is `ok`.
- `503 Service Unavailable` otherwise. The first body line is `unhealthy`.

One line per check follows, in this order:

1. Sources, by name: `source <name>: healthy` or `source <name>: unhealthy`.
   If no source has reported yet, the single line is
   `source: none registered`, which fails the check.
2. Listeners, by name (`json`, `metrics`, `telnet`, and `live` when
   `[server].live_port` is set):
   `listener <name>: up` or `listener <name>: down`. If none has started,
   the line is `listener: none registered`, which fails the check.
3. The decode loop, one of:
   - `decode: ok`: the loop has processed a chunk within the last 10 s.
   - `decode: stalled <N>s`: no chunk for more than 10 s.
   - `decode: stopped`: the loop has exited and the daemon is draining for
     shutdown.
   - `decode: not monitored`: the watchdog was never armed. The daemon
     always arms it, so a running node does not show this line.
4. Warnings (MAN-541), after the checks: one
   `WARN rbn skew <band>: <±x.x> ppm for <N> min (median <±N> Hz, <n> spots; limit <L> ppm)`
   line per band whose RBN skew has been beyond `[rbn_compare].skew_warn_ppm`
   for 30 minutes (see `RUNBOOKS/rbn-comparison.md`). A warning line does not
   change the verdict: the first line, the status code and `manta_healthy`
   stay as the checks set them.

The node is healthy only when every check line passes, with one exception
(MAN-13): with two or more inputs, the source lines need only one input
healthy, so one dead receiver does not make a health check restart the
daemon and interrupt the inputs still spotting. Each input keeps its own
line and its own `manta_source_health` series. An input that delivers
samples but decodes nothing stays `healthy` here; `manta_input_silent`
reports it (MAN-14). RBN uplink state is not part of the verdict; use the
uplink families or `/status` for that.
`manta_healthy` and `manta_listener_up` come from the same evaluation.

Captured during the V1 replay:

```text
HTTP/1.1 200 OK
Content-Type: text/plain; charset=utf-8
Content-Length: 94
Connection: close

ok
source file: healthy
listener json: up
listener metrics: up
listener telnet: up
decode: ok
```

For probe setup (Kubernetes, systemd) and what to do about each failing
line, see [RUNBOOKS/node-health.md](RUNBOOKS/node-health.md).

## /status

`GET /status` returns `200 OK`, `Content-Type: application/json`, a
pretty-printed JSON object. `manta status` fetches and renders the same
document.

| Field | Meaning |
|---|---|
| `schema_version` | Document version, currently `1`. |
| `version` | Daemon crate version. |
| `uptime_seconds` | Whole seconds since the spot server and metrics endpoint started. |
| `spots_total` | Same value as `manta_spots_total`. |
| `telnet_clients`, `json_clients`, `ws_clients` | Same values as the three `*_clients_connected` gauges. |
| `active_tracks` | Same value as `manta_active_tracks`: keyed CW tracks being decoded, not every detected signal (MAN-313). |
| `uplink.health` | `ok` when every enabled target is `connected`, `degraded` when some are, `down` when none are, `disabled` when no target is enabled (including no `[[rbn_uplink]]` at all). |
| `uplink.connected_targets` | Targets whose `health` is `connected`. A flapping target is not counted. |
| `uplink.enabled_targets` | Enabled targets. |
| `uplink.sent_total`, `uplink.suppressed_total`, `uplink.reconnects_total` | Sums over all targets, matching the aggregate uplink counters. |
| `uplink.reconnect_window_seconds` | The flapping window, 300. |
| `uplink.flapping_threshold` | Recent reconnect attempts that mark a target flapping, 3. |
| `uplink.targets` | One object per `[[rbn_uplink]]` entry in config order, disabled entries included. |
| `inputs` | One object per `[[input]]` entry in config order. Present only with two or more entries (MAN-14); a one-input document has no `inputs` key. |
| `sources` | One object per source registered through the health sink (the `manta_source_health` label set), sorted by name. Absent until a source has reported health (MAN-533). |

Each `uplink.targets` object has `target` (the same `host:port` label as
the per-target metrics), `enabled`, `connected`, `sent`, `suppressed`,
`lagged`, `write_failed`, `disconnected`, `reconnects`, `recent_reconnects`
and `health`. `reconnects` and `recent_reconnects` count reconnect
attempts, failed ones included, not successful reconnections. A target's `health` is `disabled` if it is not enabled,
otherwise `flapping` if `recent_reconnects` is 3 or more, otherwise
`connected` or `down`. `flapping` takes precedence over `connected`, so
`/status` can report a target as flapping while
`manta_uplink_target_connected` reads 1.

Each `inputs` object has `name`, `spots_total`, `distinct_calls` and
`cross_input_dupes_total` (that input's `manta_input_spots_total`,
`manta_input_distinct_calls_total` and
`manta_input_cross_input_dupes_total`), `silent` (`manta_input_silent` as
a boolean) and `last_spot_age_seconds` (seconds since the input's last
spot, `null` before its first). `manta status` prints them as an Inputs
table: NAME, SPOTS, CALLS, XDUPES, LAST SPOT, SILENT.

Each `sources` object ([MAN-533](DECISIONS/2026-11-09-man533-no-usable-samples-reconnect.md))
has `name` (the same label as `manta_source_health{source}`), `healthy`
(`manta_source_health` as a boolean), `losses_total` (connections the
reconnecting source dropped: one per `source <name> lost:` log line, or for
a grouped HPSDR input one per failed radio generation; a failed reopen
attempt is not a loss), `last_loss_reason` and `last_loss_age_seconds`
(whole seconds since the last loss). `last_loss_reason` is
`no usable samples` when the source kept reading without a usable sample
for its bound (30 s, or a source's own shorter bound), `read failed` for
any other lost connection, and `null` before the first loss, as is the age.
The reason is a string, so a newer daemon's label still parses in an older
`manta status`. `manta status` prints the rows as a Sources table: NAME,
STATE (`up` or `down`), LOST, LAST LOSS (`never`, or `3s ago, no usable
samples`).

Captured during the V1 replay (no `[[rbn_uplink]]` configured):

```text
HTTP/1.1 200 OK
Content-Type: application/json
Content-Length: 604
Connection: close

{
  "schema_version": 1,
  "version": "0.1.0",
  "uptime_seconds": 26,
  "spots_total": 1,
  "telnet_clients": 0,
  "json_clients": 0,
  "ws_clients": 0,
  "active_tracks": 1,
  "uplink": {
    "health": "disabled",
    "connected_targets": 0,
    "enabled_targets": 0,
    "sent_total": 0,
    "suppressed_total": 0,
    "reconnects_total": 0,
    "reconnect_window_seconds": 300,
    "flapping_threshold": 3,
    "targets": []
  },
  "sources": [
    {
      "name": "file",
      "healthy": true,
      "losses_total": 0,
      "last_loss_reason": null,
      "last_loss_age_seconds": null
    }
  ]
}
```

With two inputs, `live` and `deaf`, the document also carries `inputs`
(shown alone here; the other fields are as above):

```json
{
  "inputs": [
    {
      "name": "live",
      "spots_total": 1,
      "distinct_calls": 1,
      "cross_input_dupes_total": 0,
      "silent": false,
      "last_spot_age_seconds": 12.0
    },
    {
      "name": "deaf",
      "spots_total": 0,
      "distinct_calls": 0,
      "cross_input_dupes_total": 0,
      "silent": true,
      "last_spot_age_seconds": null
    }
  ]
}
```

A KiwiSDR that kept its connection open but sent no usable samples for
30 s, then reconnected, carries this `sources` row (shown alone here; the
other fields are as above):

```json
{
  "sources": [
    {
      "name": "kiwi",
      "healthy": false,
      "losses_total": 1,
      "last_loss_reason": "no usable samples",
      "last_loss_age_seconds": 3.0
    }
  ]
}
```

For what each uplink state means and what to do about it, see
[RUNBOOKS/uplink-health.md](RUNBOOKS/uplink-health.md).

## Design records

- [MAN-128](DECISIONS/2026-10-05-man128-node-health-metrics.md): `/healthz`,
  build info, uptime, decode latency, per-target uplink families.
- [MAN-44](DECISIONS/2026-09-04-man44-uplink-status-surface.md): `/status`
  and the flapping classification.
- [MAN-56](DECISIONS/2026-09-04-man56-input-health-metrics.md): the input
  packet counters and why they are absent rather than zero.
- [MAN-308](DECISIONS/2026-10-27-man308-hpsdr-auto-attenuation.md): the
  automatic attenuation families.
- [MAN-96](DECISIONS/2026-10-07-man96-secondary-skimmer-field-node.md): the
  source outage counters.
- [MAN-132](DECISIONS/2026-10-08-man132-metrics-loopback-bind.md): the
  loopback default for `metrics_bind_addr`.
- [MAN-316](DECISIONS/2026-10-12-man316-reference-list-refresh.md): the
  reference-list families.
- [MAN-301](DECISIONS/2026-10-11-man301-live-rbn-comparison.md): the
  RBN comparison families.
- [MAN-324](DECISIONS/2026-10-12-man324-live-state-stream.md): the
  live-state families and the `live` listener.
- [MAN-129](DECISIONS/2026-10-12-man129-dashboard-and-alerts.md): the shipped
  Grafana dashboard and Prometheus alert rules.
- [MAN-14](DECISIONS/2026-10-19-man14-per-receiver-hearing-visibility.md): the
  per-input hearing families, `/status` `inputs` and the silent-input
  warning.
- [MAN-318](DECISIONS/2026-10-27-man318-callsign-lookup.md): the callsign
  lookup families.
- [MAN-533](DECISIONS/2026-11-09-man533-no-usable-samples-reconnect.md): the
  `/status` `sources` rows and the widened KiwiSDR malformed counter.

### Delayed refinement

The decode-quality observer exports eight counters without labels:

| Metric | Type | Meaning |
| --- | --- | --- |
| `manta_refine_admitted_total` | counter | Queued refinement attempts. |
| `manta_refine_replayed_hops_total` | counter | Preserved hops actually replayed. |
| `manta_refine_rescues_total` | counter | Spots emitted by refinement. |
| `manta_refine_budget_exhausted_total` | counter | Batches that paused an unfinished replay. |
| `manta_refine_orphaned_revisions_total` | counter | Revisions whose observation expired. |
| `manta_refine_replays_total` | counter | Replays that ran to the end of their preserved inputs, with or without a reading. |
| `manta_refine_changed_total` | counter | Replays whose reading replaced the word's decoded text. `changed / replays` is the share of replays that change a word. |
| `manta_refine_rejected_total` | counter | Replays whose reading would have turned a spottable callsign into a string that can never be spotted; the decoded word was kept. |

Counters accumulate deltas across input segments, including reconnects. The
scheduler also counts backlog overflow, buffer misses and replays without a
reading internally. A rescue counter is an emission count, not a truth score.
The share of replays that change a word is
`rate(manta_refine_changed_total[1h]) / rate(manta_refine_replays_total[1h])`
([MAN-515](DECISIONS/2026-11-09-man515-refine-replay-gate.md)).
