# MAN-804: a KiwiSDR that stalls mid-handshake, mid-frame or mid-write is dropped on a deadline

Date: 2027-01-02
Ticket: MAN-804 (the 2026-12-25 security scan at `86a263b7`, findings F8, F27 and F28)
Status: decided and built; proved with fake receivers on Linux, no live receiver, macOS or Windows run.
Follow-up: MAN-855 (`open_inputs` honouring a stop while an opener is still running).

This record extends, without rewriting, three earlier ones: MAN-275 finding 7
in [the KiwiSDR threat model](2026-10-17-man275-kiwi-threat-model.md) (the
handshake had a byte and packet bound but no time bound), MAN-489's hard read
bound (now counted per 250 ms slice) and MAN-600's upgrade read timeout (now
capped by the overall handshake deadline).

## Context

Three waits in `crates/manta-input/src/kiwi.rs` had no overall bound:

- **Handshake.** The loop that waits for `MSG sample_rate=` ended only on the
  sample rate, an error, or 40 consecutive read timeouts, and any received
  frame reset the count. A receiver that pinged every few seconds and never
  sent `sample_rate` held `connect` for ever. At startup every input and the
  listeners wait on it (`manta-engine`'s `open_inputs`).
- **A trickled frame.** tungstenite's `WebSocket::read` loops inside one call
  until a whole message has arrived. The 250 ms socket timeout bounded each
  `recv`, not the call, so one 64 KiB frame sent a byte every 200 ms held one
  `socket.read()` for hours, with no stall report and no reconnect.
- **A blocked write.** No write timeout was set. A receiver that stopped
  reading and sent `MSG audio_rate=` messages (each acknowledged with
  `SET AR OK`) or pings (each answered with a pong) filled the client's send
  buffer, and the next write blocked for ever.

While the driver waited, the soft stall report, the reconnect and the stop
flag all waited with it. The receiver can already withhold samples; the gain
here is that those three keep working.

Reproduced on `27d31ee` (plan phase), through the public API with production
constants:

- Pings every 3 s, no `sample_rate`: `connect` had not returned after 25 s.
  The real `manta listen` was still running, with no stderr, at 40 s.
- A 64 KiB frame trickled one byte per 200 ms after 2 s of real `SND`: no
  `read()` return of any kind in 20 s. The daemon logged no
  `source kiwi lost` within 60 s.
- A receiver that stopped reading and flooded `MSG audio_rate=12000`: no
  `read()` return in 20 s. The daemon logged no loss within 60 s, and one
  SIGTERM 1 s into the flood left it running 30 s after the signal.

## Decisions

- **D1. Bound the call with a wrapper stream, not a new I/O model.**
  tungstenite 0.30.0 accepts any `Read + Write` stream. Its `read_frame`
  keeps a partial header and payload in its input buffer across a stream
  error, so a read that fails mid-frame resumes on the next call
  (`protocol/frame/mod.rs:161-209`, `read_in` at `:234-241`). A
  `DeadlineStream` that returns `TimedOut` instead of starting a `recv` past
  its deadline therefore ends `WebSocket::read` without losing data.
  Non-blocking sockets or a second thread were rejected as larger changes for
  the same effect.
- **D2. Each streaming `socket.read()` gets one 250 ms slice.** Before each
  call, `read()` arms the deadline at `now + READ_TIMEOUT`, and the wrapper
  clamps `SO_RCVTIMEO` to the time left. A call therefore returns within about
  250 ms even mid-frame, and the loop top (soft stall, keepalive, usable-sample
  budget, hard bound) runs at least every 250 ms plus any write time.
- **D3. "The stall bound" is the existing hard bound, 40 slices of 250 ms
  (10 s).** `consecutive_timeouts` now counts consecutive slices that ended
  without a complete frame (a whole WebSocket message). Silence, a trickled
  frame and a fragmented message count the same way. The type stays
  `NoUsableSamples`, so `/status` keeps the reason `no_usable_samples`. The
  text becomes `KiwiSDR connection stalled: no complete frame for {n}
  consecutive read timeouts`, because "no data" is false while bytes trickle.
  MAN-533 D4 kept the old text for that ticket only.
- **D4. The handshake deadline is 20 s from TCP connect to `sample_rate`**
  (`HANDSHAKE_TIMEOUT`). It covers the WebSocket upgrade and the wait for
  `sample_rate`, and starts when `resolve_and_connect` returns, which has its
  own 30 s bound, so a whole attempt is bounded at 30 s + 20 s. 20 s is the
  two earlier per-phase bounds added together (10 s per upgrade read, then
  10 s of silence), so a receiver that connected before with one slow phase
  still connects. The named error is `KiwiSDR handshake timed out:
  {host}:{port} sent no sample_rate within {n} s`; it wraps any handshake
  failure at or after the deadline as the outer context, so the cause stays in
  the chain. The 40-timeout silence check stays and still ends a silent
  handshake at 10 s.
- **D5. The write timeout is 2 s (`SO_SNDTIMEO`, `WRITE_TIMEOUT`), set before
  the upgrade.** The client sends about 40 bytes a second, so a send blocks
  only when the peer has stopped reading for minutes or is flooding. 2 s is
  shorter than the 10 s hard bound, so a stop reaches the reconnect layer
  sooner. A timed-out write can leave a partial frame on the wire, so the
  error ends the connection; the existing `?` on every send already does that.
- **D6. Keep acknowledging every `audio_rate`.** The ping flood blocks the
  pong write inside tungstenite with no ack at all, so deduplicating acks
  would not fix the defect, and the module docs record the ack as
  live-verified and required. No live receiver was available to prove that a
  repeated `audio_rate` needs no repeated ack. The write timeout bounds both
  paths.
- **D7. `DeadlineStream` lives in its own module and derefs to `TcpStream`.**
  `crates/manta-input/src/deadline_stream.rs`, `pub(crate)`, so TCI or
  SDRconnect can reuse it. `Deref<Target = TcpStream>` keeps the existing
  tests' `src.socket.get_ref().shutdown(..)` calls compiling unchanged, with no
  `#[cfg(test)]` helper that would make MAN-523's socket-test repeat rerun
  every `kiwi::` test. The wrapper owns `SO_RCVTIMEO`: production code sets the
  poll through `set_poll`, never through the deref. A receive clamped to the
  deadline that times out goes round once more, and a sub-millisecond
  remainder is slept out, so an error the deadline causes never arrives before
  it.
- **D8. `open_inputs` is not changed.** With `connect` bounded, a multi-input
  open ends within about 50 s instead of never. Making it honour a stop while
  an opener is still running needs an exit-status decision in
  `multi_run.rs`, so it is MAN-855.
- **D9. Scope is KiwiSDR.** TCI and SDRconnect drive tungstenite the same
  way. They were only grepped, and nothing was reproduced there. If they are
  found to stall, `DeadlineStream` is the fix to reuse.
- **D10. Test placement follows MAN-523's repeat rule.** The new `kiwi.rs`
  unit tests are self-contained `#[test]` functions, each with its own fake
  receiver, and the shared helpers (`scripted_kiwi`, `FakeOp`, `feed`) are not
  edited, so only the new tests repeat. Daemon tests are a new target,
  `crates/manta-cli/tests/kiwi_stall_deadlines.rs`, which uses `mod common;`
  without editing `tests/common/`. The operator guide
  (`docs/GUIDES/kiwisdr.md`) is unchanged, because its statements remain true.

**Windows (not run).** A timed-out write is `TimedOut` there. tungstenite
swallows only `WouldBlock` from the pong flush inside `read`
(`protocol/mod.rs:457-466`), so on Windows that error reaches `read()`'s
timeout arm and counts as one slice; the next keepalive send then fails and
ends the connection. `DeadlineStream` treats Windows' `TimedOut` like Unix's
`WouldBlock`.

## Before and after (implement phase, Linux)

Before: the new tests run against a stub of the change (the deadline ignored
by `DeadlineStream::read`, no write timeout). All eight failed:
`a_read_never_waits_past_its_deadline` and
`a_read_after_the_deadline_fails_at_once_and_keeps_the_data` on their
assertions; the trickled-frame, fragment and trickled-upgrade tests with
`read() did not end within 15 s` or `connect did not return within 10 s`; and
both flood tests with `read() did not fail within 20 s of the flood start`.

After, with the change:

- `cargo test -p manta-input --locked --lib -- kiwi deadline_stream`: 57
  passed, 1 ignored (the live public receiver), including the seven new
  `kiwi.rs` tests and the two `deadline_stream.rs` tests.
- `cargo test -p manta-cli --locked --test kiwi_stall_deadlines`: 4 passed.
  The handshake that only pings ends `manta listen` with a non-zero status
  and `KiwiSDR handshake timed out` inside 35 s; the trickled frame is logged
  as `source kiwi lost: KiwiSDR connection stalled: no complete frame for 40
  consecutive read timeouts` 9 to 20 s after the trickle began and then
  reconnected; the `audio_rate` flood is logged as lost with a `send SET`
  error and reconnected; and one SIGTERM 1 s into the flood exits 0 within
  15 s.
- The existing suites `kiwi_ws_size_bound`, `kiwi_adversarial`,
  `kiwi_stall_acceptance`, `kiwi_no_usable_samples`,
  `kiwi_lost_frames_acceptance`, `kiwi_stream_rate` and `signal_shutdown`
  pass unchanged.

The prototype the plan phase ran on `27d31ee` measured, at production
constants: the ping-only handshake failed at 20.005 s; the trickled frame
gave the soft `Ok(0)` at 6.04 s and the stall error at 12.13 s after connect
(the trickle began at about 2 s); the `audio_rate` flood failed a write at
4.53 s and the 125-byte ping flood at 6.46 s; a steady 12 s `SND` stream
delivered 132,096 samples with no error. At daemon level one SIGTERM 1 s into
the flood ended the run with status 0 2.03 s after the signal.

## Consequences

- A receiver that withholds `sample_rate` fails `connect` with a named error
  20 s after TCP connect, at startup or on a reopen.
- A trickled frame or fragmented message ends the connection at the same
  10 s bound as silence, after the usual 4.5 s soft stall report.
- A receiver that stops reading ends the connection within seconds, through
  a `send SET` write error, and a stop request is no longer held by the
  blocked write.
- Each streaming `recv` may set `SO_RCVTIMEO` once (about 50 calls a second
  at 12 kS/s; not measured on a Pi 4). `DeadlineStream` skips the call when
  the value is unchanged.
