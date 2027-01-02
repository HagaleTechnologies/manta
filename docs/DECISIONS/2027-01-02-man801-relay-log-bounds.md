# MAN-801: relay peers' text is quoted and bounded in the log, and an overflowing skimmer frequency is dropped

Date: 2027-01-02
Ticket: MAN-801 (security, from the 2026-12-25 Claude Security scan at
`86a263b7`, findings F7, F56 and F43)
Status: implemented on `4c44aaf`. The unit tests below pass; nothing here
was run against a live WSJT-X or skimmer.
Extends: [MAN-320](2026-10-27-man320-relay-local-skimmers-and-wsjtx.md).

## Context

Two relay log lines carried text a peer chose, raw and unbounded:

- `wsjtx.rs`'s new-instance notice interpolated a `Status`'s `Id` and mode,
  each up to the 64 KiB datagram. `tracing-subscriber` 0.3.24's text
  formatter does not escape `\n`, `\r` or NUL in the message, so a peer
  could forge whole log lines. The notice ran for every untracked `Id`, so
  1,000 rotating `Id`s logged 1,000 lines; the 64-entry instance map bounds
  memory, not log volume.
- `skimmer.rs`'s other-spotter warning interpolated the `DX de` spotter,
  which the parser only rejects when empty or containing whitespace. ESC,
  NUL, DEL and C1 controls passed, up to the 1,024-byte line limit. The
  warning was already once per session.

Separately, `skimmer_line::parse` checks the frequency is finite and
positive in kHz, and `relay_line` multiplied by 1000. Above about
`1.8e305` kHz the product is infinite, breaking `RelaySpot::freq_hz`'s
"finite and positive" invariant (MAN-320 D5) and printing `inf` in the
uplink's AK1A line.

## Decisions

- **D1. Quote, then bound, at 32 scalars.** `human::quoted_truncated` keeps
  the first `PEER_LOG_MAX_CHARS` (32) Unicode scalar values, passes them
  through the telnet listener's `human::quoted`, and appends a fixed
  ` [truncated]` outside the quotes when it cut. Cutting first bounds a field
  at 206 bytes (32 controls at six bytes each, two quotes, the marker)
  whatever the input's length, and never splits a scalar. A fixed marker,
  not a count, avoids scanning the rest of a large value. 32 covers the
  23-character station call with its SSID and typical WSJT-X rig names.
  Matching and instance state keep the full string.
- **D2. Keep the notice prefix.** The notice still reads
  `hearing WSJT-X instance "..."`, with the quotes now from the helper, so
  MAN-514's macOS pass rule still matches. The mode is quoted too:
  `("FT8", dial 14074000 Hz)`.
- **D3. Eight notices per listener per rolling minute.** Each WSJT-X
  listener keeps the monotonic `tokio::time::Instant` of each notice it
  logged in the last 60 s. An untracked `Id` (an evicted one included) asks
  this budget; with eight in the window the notice is skipped and counted,
  and the next admitted notice ends with
  ` [N new-instance notices suppressed]`. A rolling window avoids a double
  burst at a fixed boundary and ignores wall-clock corrections. The budget
  gates logging only: the map insert, eviction, `Status` result, relay-up
  clock and `Decode` handling are unchanged. The tests drive a paused tokio
  clock without a socket, so the MAN-478 paused-time UDP race does not
  apply. The skimmer warning keeps its once-per-session flag.
- **D4. An overflowing frequency is `malformed`.** `relay_line` converts to
  Hz right after the parser returns a CW spot; a nonfinite result counts
  the new skimmer-only `manta_relay_dropped_total{reason="malformed"}` and
  publishes nothing, ahead of the spotter and call checks. The parser's kHz
  contract and its `NotSpot` results (`NaN`, `inf`, `0`, negative, `1e400`)
  are unchanged and stay uncounted. A skimmer relay now renders four drop
  series, a WSJT-X relay still ten (`docs/METRICS.md`).
- **D5. Out of scope.** A plausibility ceiling for finite but absurd
  frequencies (`1e305` kHz still relays), the instance map's memory bound,
  and Unicode format characters `human::quoted` passes by policy.

## Tests

In `crates/manta-server/src/`:

- `human::tests::quoted_truncated_preserves_utf8_and_bounds_output`: the
  exact limit and one over, multibyte cuts, quotes, backslashes, controls,
  and the 206-byte worst case.
- `relay::wsjtx::tests::status_logs_a_quoted_bounded_instance_name`: a
  61 KiB `Id` with a newline logs one INFO record,
  `"Desk\nABCDEFGHIJKLMNOPQRSTUVWXYZ0" [truncated]`, with no raw control.
- `relay::wsjtx::tests::status_logs_a_quoted_bounded_mode`: a 4 KiB mode
  with CR, LF, ESC, DEL and a quote.
- `relay::wsjtx::tests::new_instance_notices_obey_the_rolling_listener_budget`:
  1,000 distinct `Id`s log eight notices; a second listener logs while the
  first is spent; no slot opens at 59.999 s; at 60 s the next notice
  reports 992, once; staggered batches expire only the older half.
- `relay::wsjtx::tests::instance_can_relay_when_its_notice_is_suppressed`.
- `relay::skimmer::tests::other_spotter_warning_quotes_and_bounds_the_name`:
  one warning for two mismatched lines, both counted.
- `relay::skimmer::tests::skimmer_frequency_overflow_is_counted_and_dropped`.
- `metrics::tests::relay_families_render_eagerly_per_kind`, and
  `tests/skimmer_relay.rs`'s `banners_prompts_and_talk_are_ignored_uncounted`
  with `Malformed` among the zero counters.

Each new relay test failed on `4c44aaf` before its fix and passes after it.
`cargo test -p manta-server --locked --lib` passed 750 tests, and the
`wsjtx_relay`, `skimmer_relay` and `uplink_startup_log` binaries passed 13,
15 and 3.
