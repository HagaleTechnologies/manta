# MAN-686 SDRconnect input

Status: Implemented against the published API and a simulated server. Untested on hardware.

## Context

MAN-632's RSP1B bench run used a Python FIFO bridge. Operators need a native source.

## Inputs used

S1: https://sdrplay.com/wp-content/uploads/2026/04/SDRconnect_WebSocket_API.pdf SHA-256 e6ca8a926f8495cd964a7795500fe5f10caa155b5d0c279b71c01167800e98fe
S2: https://api.sdrplay.com/docs/SDRconnect_WebSocket_API.pdf SHA-256 0a9b5ed8d052b8253bae6e3439ead7e63cd2b7281d84841b24aac1b47352baf0
S3: https://sdrplay.com/wp-content/uploads/2026/11/SDRconnect_WebSocket_API_nRSP-ST.pdf SHA-256 10b2a5d315bb8be77d9fe442952a2a48e57f45c009d5c6ae7b64bfb07a1
S4: https://sdrplay.com/wp-content/uploads/2026/04/SDRconnect_Release_Notes-1.pdf SHA-256 a652aa571eab36d7dd463b5846ab4bf138f95a0598b5e9f484a776fa484d568c
S5: https://sdrplay.com/download/websocket-api-c-examples/ SHA-256 7482d7617f4d395bd10d939a2aa3042ce18322d1e99844349d9f3ceac0725235

## Protocol facts

F1: One WebSocket on port 5454. F2: Text envelopes have `event_type`, `property`, and string `value`. F3: Server pushes property changes and get responses. F4: Set/get and stream-enable events are client commands. F5: Centre frequency and LNA state are writable; rate is read from the server. F6: Binary type 2 carries little-endian signed 16-bit interleaved I/Q. F7: Authentication and TLS are separate server features. F8: API 1.0.4 follows 1.0.3.

## Assumptions

A1: IQ arrives at `device_sample_rate`; manta warns on a sustained low arrival rate. A2: IQ is centred on `device_center_frequency`; `iq_swap` handles a mirrored spectrum. A3: Messages fit within 8 MiB; larger ones fail. A4: A set is confirmed by a later property report.

## Decisions

D1: Implement API 1.0.4. D2: Config-only `sdrconnect` input. D3: Tune and confirm before enabling IQ. D4: Preserve supported rates and resample other round rates. D5: Trim resampler delay and advertise the trusted passband; when resampling, `rf_passband_hz` is clipped to the trusted band (±0.4526 × the output rate), as the `IqSource` contract asks of a source whose trusted band is narrower than its Nyquist span, so `manta check` and the startup notice show the band the decoder trusts. D6: A foreign retune causes reconnect. A changed `device_sample_rate` ends the run, even when it resamples to the same output rate: the source reports the server's rate as `device_sample_rate_hz`, and the reopen check compares it. D7: The reported LNA state goes to status. D8: Reconnect backoff caps at five seconds, and a failed attempt's own connect time counts against the next wait, so attempts start at most 5 s apart. Bound: while SDRconnect is down its port refuses connections at once, so manta's next attempt starts within 5 s of the server serving again; a restart that serves again within 20 s of the loss and completes the handshake within 5 s is reconnected within 30 s. A longer restart or a slower handshake takes correspondingly longer. D9: Bound reads and messages. D10: Plain primary-device WebSocket only. D11: Warn when IQ arrives slowly. D12: Source notices flow to CLI logging. D13: Status labels `lna_state` as LNA state. D14: Fake tests bind ephemeral ports. The CLI fake paces its IQ against one absolute schedule: a sleep after each frame let every overshoot add up, and on a loaded `macos-latest` runner its 125 kS/s stream arrived at about 43 kS/s, too slow for W1AW to arrive in the 25 s wait. D15: Hardware remains untested.

## Hardware status

Untested on hardware. Follow-up: 77cea401-0863-4fa4-84e2-c5669a2ee776, a live RSP1B verification.

## Consequences

SDRconnect can feed manta without the bench Python bridge. The published API does not establish the actual stream rate or IQ orientation on every RSP; a live station run must confirm them.

## Verification

- D1 and D10: `sdrconnect::wire::tests::parses_a_property_changed_push`, `an_auth_request_is_refused_naming_tls_and_authentication`.
- D2: `config_check_summarises_an_sdrconnect_input`, `spec_from_file_maps_an_sdrconnect_input`, `an_input_array_entry_maps_an_sdrconnect_input`.
- D3: `connect_tunes_then_enables_iq_last`, `a_stopped_device_is_started_before_iq_is_enabled`, `a_centre_the_server_does_not_confirm_fails_within_the_handshake_budget`, `an_unanswered_sample_rate_request_fails_within_the_handshake_budget`, `sdrconnect_check_tunes_the_radio_and_reads_the_servers_rate`.
- D3 (a rate pushed during the handshake): `a_rate_pushed_during_the_handshake_replaces_the_rate_read_before_it`.
- D4 and D5: `resamples_a_rate_the_channelizer_cannot_take`, `an_unround_rate_with_no_small_ratio_is_refused`, `a_resampled_source_reports_its_trusted_band_as_its_passband`, `sdrconnect_tunes_the_radio_and_spots_w1aw_at_the_servers_rate`.
- D6: `a_retune_by_another_client_ends_the_read_with_an_error`, `a_sample_rate_change_ends_the_read_with_an_error`, `reopened_source_with_a_different_device_rate_is_a_fatal_error`.
- D7, D12 and D13: `lna_state_is_set_and_reported_on_the_settings_channel`, `an_lna_state_change_by_another_client_is_reported_and_noticed`, `an_lna_report_the_full_queue_refused_is_sent_on_a_later_read`, `sdrconnect_reported_lna_reaches_status_page`, `renders_lna_state_with_its_label`.
- D8: `a_capped_source_retries_every_5_s_once_the_ladder_reaches_the_cap`, `a_capped_source_counts_a_slow_attempt_against_its_next_wait`, `sdrconnect_restart_reconnects_within_30_s_and_records_the_gap` (a 3 s outage; exactly one gap record, because the signal that stops the run is not read as a loss).
- D9 and D11: `a_message_larger_than_the_bound_is_rejected_not_buffered`, `a_silent_server_reports_a_stall_then_no_usable_samples`, `slow_iq_raises_one_rate_notice`, `iq_at_the_declared_rate_raises_no_notice`.
- D14: The fake servers bind `127.0.0.1:0` in `crates/manta-input/src/sdrconnect/tests.rs` and `crates/manta-cli/tests/common/sdrconnect.rs`. With 80 ms added to every sleep in the CLI fake, `sdrconnect_tunes_the_radio_and_spots_w1aw_at_the_servers_rate` fails on per-frame sleeps, with IQ at about 43 kS/s as on macOS CI, and all four `sdrconnect_input` tests pass on the absolute schedule (measured on Linux only; macOS confirmation waits on the hosted `test (macos-latest)` check).
- D15: The hardware follow-up is recorded above; no live RSP was available for this implementation.
