# MAN-732 rtl_tcp input

Status: Implemented against the rtl-sdr documentation and a simulated server. Untested on hardware.

## Context

RTL-SDR dongles are the cheapest way into skimming, and `rtl_tcp` is how they are shared over a network. manta reached them only through SoapySDR and its driver modules. This record adds `[input] type = "rtl_tcp"`, which connects to an rtl_tcp server, configures the dongle and decodes its unsigned 8-bit I/Q through the existing pipeline. The operator guide is [GUIDES/rtl_tcp.md](../GUIDES/rtl_tcp.md). rtl_tcp is GPL; no rtl_tcp code was read or copied. The implementation follows the facts below.

## Inputs used

Each source was fetched on 2026-12-31 and hashed over the bytes read.

| ID | Source | SHA-256 |
|---|---|---|
| S1 | The MAN-732 ticket: 12-byte header (`RTL0`, tuner type, gain count), 5-byte commands (one command byte and a big-endian 32-bit value), unsigned 8-bit I/Q pairs, default port 1234, dongle rates of roughly 225 to 300 kHz and 900 kHz to 3.2 MHz, no command confirmed, no login, a slow reader makes the server drop samples | not a fetched file |
| S2 | librtlsdr's public API header, https://raw.githubusercontent.com/osmocom/rtl-sdr/master/include/rtl-sdr.h (API comments only) | `e97437079f7de47414b565b75ccf48a59f51e2d61709ee21980f93a35ea630c6` |
| S3 | The RTL-SDR Blog fork's API header, https://raw.githubusercontent.com/rtlsdrblog/rtl-sdr-blog/master/include/rtl-sdr.h | `c1ee56ae1732dede519daa28168dbdb12e29ca806a2a3630464242c54b0dbe25` |
| S4 | The Go package documentation for `github.com/bemasher/rtltcp`, https://pkg.go.dev/github.com/bemasher/rtltcp | `e02ec51423e7f5d43a9fda545cc872bff3fc71c286b602db7ae6926a10c8401b` |
| S5 | Arch Linux `rtl_tcp(1)`, https://man.archlinux.org/man/rtl_tcp.1.en | `2a64a601b37d7798b2743b04fe5604b9a3454c2b81846fdbee106f7e064fc906` |

S2 and S3 hash to the values the MAN-732 plan recorded on 2026-12-30, so neither changed. S4 and S5 are rendered HTML pages, which the plan did not hash; their hashes can change with the page template while the content stays the same.

## Protocol facts

| ID | Fact | From |
|---|---|---|
| F1 | On accept the server sends a 12-byte header: the magic `RTL0`, the tuner type as a u32 and the tuner's gain count as a u32. | S1, S4 |
| F2 | A command is 5 bytes: one command byte, then a 32-bit parameter. The commands manta uses are 0x01 centre frequency (Hz), 0x02 sample rate (Hz), 0x03 gain mode (1 manual), 0x04 tuner gain (tenths of a dB) and 0x09 direct sampling. | S1, S4 |
| F3 | No command is acknowledged. | S1, S4 |
| F4 | After the header the server streams unsigned 8-bit I/Q pairs, I first. | S1 |
| F5 | The dongle takes 225001 to 300000 Hz and 900001 to 3200000 Hz; sample loss is to be expected above 2400000 Hz. | S1, S2 |
| F6 | Direct sampling 0 is off, 1 the I-ADC input, 2 the Q-ADC input. With it on, the centre frequency sets the DDC's IF and tunes 0 to 28.8 MHz. | S2, S3 |
| F7 | Gain is in tenths of a dB (115 means 11.5 dB), and manual gain mode must be on for the gain setter to work. | S2 |
| F8 | Tuner types are 0 unknown, 1 E4000, 2 FC0012, 3 FC0013, 4 FC2580, 5 R820T, 6 R828D. | S2, S3 (identical enums) |
| F9 | The default port is 1234 and the default rate 2048000 S/s. | S1, S5 |

## Assumptions

No source states these facts. manta assumes them, guards each one where it can, and the hardware run below settles them.

| ID | Assumption | How manta guards it |
|---|---|---|
| A1 | The header's u32 fields and the command parameter are big-endian. | Taken from S1. A wrong order would show as an absurd tuner number in the startup line. |
| A2 | 200 ms after the last command, the stream carries the new settings, and the server inserts nothing between the header and the samples. | manta reads and discards 200 ms of samples after the commands (D6). |
| A3 | Samples arrive at `rate_hz` within the dongle's rounding, a ppm-level error that `freq_correction_ppm` and `calibrate` absorb. | The slow-IQ warning (D10) catches a large shortfall. |
| A4 | Direct-sampling output may be mirrored. | The existing `iq_swap` key fixes a mirror. |
| A5 | A slow reader shows as a lower arrival rate, because the server drops what it cannot send. | The slow-IQ warning (D10). |
| A6 | rtl_tcp serves one client at a time; a second client connects but receives no header until the first leaves. | The silent-header error names the one-client rule. |

## Decisions

- **D1. Resample inside the source.** The decimator alone refuses 240000 S/s: in the dongle's ranges the channelizer takes only 1536000 and 3072000 S/s. `rate_hz` is the dongle's rate; the source resamples to the largest 375 × 2^k S/s not above it, and `device_sample_rate_hz()` reports `rate_hz`, so a reopen at another rate ends the run (MAN-686 D6). `capture_rate_hz` and the decimator apply on top. 1536000 and 3072000 pass through with no resampler.
- **D2. One shared resampler.** `crates/manta-input/src/resample.rs` holds the rate rule (refused when the ratio's denominator exceeds 16384), the 0.4526 trusted fraction and the trimmed `rubato` resampler. SDRconnect calls the same code, keeping its own bounds and messages.
- **D3. Refuse at config time what the dongle or the channelizer cannot take.** `rate_hz` must be a whole number in 225001 to 300000 or 900001 to 3200000 with a small ratio (D1). `capture_rate_hz`, from the file or the flag, must be the decoded rate divided by a power of two. The server confirms nothing, so manta is the only place a wrong rate is caught.
- **D4. Keys.** `host` (required), `port` (default 1234), `freq_hz` (required, the true RF centre), `rate_hz` (required), `gain_db` (optional, 0 to 50 dB), `direct_sampling` (`"off"` default, `"i"`, `"q"`) and `freq_offset_hz` (default 0, may be negative). `freq_hz + freq_offset_hz` must fit 1 to 4294967295. Direct sampling other than off refuses a non-zero `freq_offset_hz` and a `gain_db`. `bands` is refused. `MANTA_INPUT_DIRECT_SAMPLING` stays a string.
- **D5. Commands, closed set and order.** After a valid header and before any sample is used, manta writes direct sampling (always, 0 for off, so a previous client's mode cannot linger), sample rate, frequency (`freq_hz + freq_offset_hz`), then with `gain_db` set manual gain mode and the gain in tenths of a dB. Direct sampling comes before the frequency because the frequency acts on the DDC in that mode (F6). manta never sends the ppm correction, the RTL AGC, offset tuning or bias tee: `freq_correction_ppm` is applied in the engine, and a second correction at the server would double it. A closed `Command` enum is the only thing the writer accepts.
- **D6. Settle window.** After the commands, manta reads and discards everything for 200 ms of wall-clock time, keeping I and Q paired, then measures `acquisition_start_offset`. A wall-clock window also drains samples sent at the server's previous rate.
- **D7. Header handling.** manta reads exactly 12 bytes within a 10 s handshake budget and refuses wrong magic, a short header then silence, silence, or a close, sending nothing to a server whose header fails. Server bytes are escaped and shown with their hex.
- **D8. Decode.** Byte `b` decodes to `(b − 127.5) / 127.5`, so 0 and 255 are exactly full scale. An odd byte carries across reads.
- **D9. Read loop.** Reads of up to 128 KiB with a 250 ms timeout. A close is a read error naming the server; a read interrupted by a signal is not a loss; 40 consecutive timeouts, or 30 s with no usable samples, end with the existing "no usable samples" loss. Dropping the source closes the socket and sends nothing: rtl_tcp has no stop command.
- **D10. Slow-IQ notice, windowed.** IQ arriving below 75% of `rate_hz` over any 10 s window raises one warning per connection, counted on device-rate pairs before resampling, so a slowdown that starts after the first window is still caught. A server streaming faster than `rate_hz` raises nothing.
- **D11. Spec and CLI wiring.** The source is named `rtl_tcp` in logs, metrics and status. Reconnect backoff caps at 5 s, as MAN-686 D8. The centre does not move. `calibrate --tune-hz` sets `freq_hz`. `--dial-freq-hz`, `--record-iq` and `[[input]]` work as for SDRconnect. A `[[band_set]]` naming an rtl_tcp input is refused.
- **D12. Escaping.** The startup line escapes the host for the terminal, as the TCI input does.
- **D13. Tests bind `127.0.0.1:0` and pace against absolute deadlines** (MAN-686 D14). The fakes stream filler bytes from accept until they have read the expected commands, as a real server streams before it is configured.
- **D14. Hardware stays untested.** No dongle was available. The guide's gain sentence and assumptions A2 to A5 wait for the hardware run.

## Hardware status

Untested on hardware. The human step is to run manta against a real dongle on HF, confirm A2 to A5, and put the best measured gain in the guide.

## Consequences

An RTL-SDR dongle on another machine can feed manta without SoapySDR. A wrong setting cannot be detected, because rtl_tcp confirms nothing: a frequency the tuner cannot reach, a gain rounded to the tuner's nearest step, or a refused rate all look like a working setup. The protocol has no login, so the guide says to use it on a trusted network only. A dongle rate other than 1536000 or 3072000 S/s costs the resampler's CPU and loses the outer edges of the band to the trusted-band clip. One dongle is one band here; multiple bands from one dongle, direct USB access and automatic gain are left out.

## Verification

- D1, D2 and D3: `channelizer_rate_picks_the_largest_375_times_a_power_of_two`, `a_rate_with_no_small_ratio_is_refused`, `resampled_tone_keeps_its_frequency_and_level`, `resampler_delay_is_trimmed_so_sample_zero_is_input_sample_zero`, `pushing_in_odd_chunks_matches_one_push`, `a_rate_of_240000_is_resampled_to_192000_with_its_trusted_band`, `a_rate_of_1536000_passes_through_unresampled`, `rtl_tcp_rate_hz_must_be_a_dongle_rate_with_a_small_ratio`, `rtl_tcp_capture_rate_must_divide_the_decoded_rate`, and the unchanged SDRconnect suite.
- D4: `config_check_summarises_an_rtl_tcp_input`, `rtl_tcp_requires_host_freq_hz_and_rate_hz`, `bands_on_an_rtl_tcp_input_does_not_apply`, `rtl_tcp_gain_db_must_be_from_0_to_50`, `direct_sampling_must_be_off_i_or_q`, `direct_sampling_refuses_an_offset_and_a_gain`, `the_tuner_frequency_must_fit_32_bits`, `direct_sampling_and_freq_offset_apply_only_to_rtl_tcp`, `rtl_tcp_keys_load_from_the_environment`.
- D5 and D8 (wire): `header_fields_decode_big_endian`, `command_encodings_are_one_opcode_and_a_big_endian_u32`, `the_scenario_commands_encode_to_the_expected_25_bytes`, `bytes_0_and_255_decode_to_full_scale`, `a_read_that_ends_between_i_and_q_keeps_the_pair`, `discarding_an_odd_count_keeps_the_next_pair_aligned`, `tuner_numbers_name_the_rtl_sdr_tuners`.
- D5 and D6 (source): `connect_sends_direct_sampling_rate_frequency_and_gain_in_order`, `no_gain_db_sends_no_gain_commands`, `direct_sampling_q_is_sent_before_the_frequency`, `freq_offset_is_added_to_the_tuner_frequency_and_the_source_reports_the_rf_frequency`, `no_sample_sent_before_the_commands_arrived_is_delivered`, `acquisition_start_offset_is_measured_after_the_settle_window`.
- D7: `a_header_without_rtl0_is_refused_with_escaped_bytes`, `a_server_that_is_not_rtl_tcp_is_refused_and_sent_nothing`, `a_short_header_then_silence_fails_within_the_handshake_budget`, `a_silent_server_fails_naming_the_one_client_rule`, `a_server_that_closes_before_its_header_is_refused`, `control_bytes_in_a_foreign_banner_are_escaped`, `rtl_tcp_refuses_a_server_that_is_not_rtl_tcp`.
- D9 and D10: `a_closed_connection_is_a_read_error_naming_the_server`, `a_silent_stream_reports_a_stall_then_no_usable_samples`, `slow_iq_raises_one_rate_notice`, `iq_at_the_set_rate_raises_no_notice`, `a_slowdown_after_the_first_window_raises_the_notice`.
- D11: `rtl_tcp_caps_reconnect_backoff_at_5_s_and_keeps_its_centre`, `rtl_tcp_has_no_configured_passband_before_connecting`, `apply_tune_hz_retunes_an_rtl_tcp_input`, `a_band_set_naming_an_rtl_tcp_input_is_refused`, `receiver_desc_names_the_rtl_tcp_server`.
- End to end: `rtl_tcp_spots_w1aw_within_50_hz_of_14030000`, `rtl_tcp_check_reports_the_rf_frequency_behind_an_upconverter` and `rtl_tcp_restart_reconnects_within_30_s_configures_again_and_records_one_gap` in `crates/manta-cli/tests/rtl_tcp_input.rs`.
