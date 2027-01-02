# MAN-739: a KiwiSDR listed under KiwiSDR's proxy connects through its redirect

Date: 2027-01-02
Ticket: MAN-739
Status: decided and built; proved with fake proxies and receivers on Linux. The live run through a real proxy host is still outstanding (see "Live check").

This record extends, without rewriting,
[the KiwiSDR threat model](2026-10-17-man275-kiwi-threat-model.md) (MAN-275,
which recorded "no TLS" as a non-outcome) and
[MAN-804's handshake deadline](2027-01-02-man804-kiwi-stall-deadlines.md).

## Context

Many receivers on the public KiwiSDR list are published as
`http://<NNNNN>.proxy.kiwisdr.com`: receivers behind NAT, reached through
KiwiSDR's own reverse proxy. The research phase probed one such host: port 80
answers the WebSocket upgrade with `307 Temporary Redirect` and
`Location: http://<NNNNN>.proxy.kiwisdr.com:8073/<same path>`, and port 8073
answers `101`. Same host, another port, plain `http`, the same path; each
hop's `Host` is its own `host:port`, so no `Host` needs preserving.

`KiwiIqSource::connect` made exactly one upgrade attempt, so the 307 ended
startup with `error: KiwiSDR WebSocket handshake: HTTP error: 307 Temporary
Redirect`. A new operator without radio hardware is likely to pick such an
entry first.

## Decisions

- **D1. Follow redirects in `kiwi.rs`, in a loop around
  `client_with_config`.** tungstenite's own `connect_with_config` redirect
  follower opens its own unbounded `TcpStream`, cannot follow a relative
  `Location`, has no named error and needs TLS for `wss`. The loop
  (`follow_upgrade_redirects`, one upgrade per hop in `open_upgraded_socket`,
  the `Location` read by `redirect_target`) reuses `resolve_and_connect`,
  the write timeout and `DeadlineStream` on every hop.
- **D2. Follow 301, 302, 307 and 308 only.** Any other status keeps the
  existing `KiwiSDR WebSocket handshake: HTTP error: <status>` text.
- **D3. At most 5 followed redirects.** The 6th redirect answer ends
  `connect` with `KiwiSDR <host>:<port> redirected too many times (more than
  5 redirects)`: a loop is sent 6 requests. Exactly 5 redirects and then a
  receiver still connects.
- **D4. Follow `http` and `ws` targets; refuse `https` and `wss`; add no
  TLS.** The only observed proxy redirect is plain `http`, and TLS would need
  a new tungstenite feature, a crypto-provider dependency and a Supply Chain
  review for a case with no evidence. This departs from the ticket's agent
  note ("switch to wss:// if the target is https"); neither acceptance
  scenario needs it. The error is `KiwiSDR <host>:<port> redirected to an
  https:// address, which manta cannot follow (no TLS support)`, and no
  connection is opened to the target. Other schemes get `redirected to an
  unsupported address`. A live receiver that redirects to `https` would be a
  separate ticket.
- **D5. Keep manta's own `/<ts>/SND` path on every hop; take only host and
  port from `Location`.** The real proxy echoes the path, so this equals
  following `Location` for the known case, and a hostile `Location` cannot
  choose what manta requests. A relative `Location` keeps the current hop's
  host and port; a missing port means 80; an out-of-range port is unusable;
  an IPv6 literal loses its brackets to resolve and gets them back in the
  request URL.
- **D6. Follow to any host, not only the same host.** The ticket says to
  follow `Location`, and a same-host rule would fail closed on a layout this
  work cannot rule out. The risk is the STRIDE row below.
- **D7. One handshake deadline for all hops.** MAN-804's 20 s
  `HANDSHAKE_TIMEOUT` starts after the first TCP connect and covers every hop
  and the `sample_rate` wait; it is checked before each later hop opens.
  Write timeout and `DeadlineStream` are set per hop. Each later hop's TCP
  connect keeps its own 30 s `OVERALL_CONNECT_TIMEOUT` (D9 leaves
  `resolve_and_connect` alone), so a slow or hostile chain can hold one
  attempt for about 30 + 20 + 30 = 80 s instead of MAN-804's 50 s; a
  direct receiver keeps the 50 s bound. A hop refused because the deadline
  has passed is reported as MAN-804's `KiwiSDR handshake timed out` error.
- **D6 note (self-review).** Limiting redirect targets to public addresses
  or to `*.proxy.kiwisdr.com` was considered and not built: D6 follows the
  ticket, the target gets one blind GET, and a hostile listed host gains no
  password it could not already read by accepting the upgrade itself.
- **D8. Errors name the configured host and port, never peer text.** No
  error echoes a `Location` value. A later hop that cannot be opened reports
  `KiwiSDR <host>:<port> redirected to an address manta could not connect
  to`, with the operating system's connect error when there is one, not the
  redirect's address. A redirect with no `Location`, or one that does not
  parse, reports `KiwiSDR <host>:<port> redirected (<status>) without a
  usable Location`. At startup these print as `error: <text>` from `manta
  run` and `error: cannot open source: <text>` from `manta check`.
- **D9. No caching of the redirect target across reconnects; no change to
  `resolve_and_connect` or `OUTSTANDING_CONNECTS`.** Each reconnect repeats
  both hops. TCI, SDRconnect and rtl_tcp are unchanged.
- **D10. MAN-665's one-connection-per-public-IP note needs no code.** The
  redirect's connection is dropped inside `client_with_config` before the
  next hop opens, so manta never holds two connections to a proxy at once.

## Threat model (extends MAN-275)

| # | Category | Finding | Disposition |
|---|---|---|---|
| 11 | Spoofing / Tampering | A hostile listed receiver can redirect manta's upgrade to any host and port it names (D6). | **Accepted risk (bounded)**: at most 5 hops (D3); the path is fixed to `/<ts>/SND` (D5), so each hop sees one blind GET with upgrade headers and its answer reaches only the operator's log; `https`/`wss` targets are refused before any connection (D4); errors never echo the target (D8). No new password exposure: the listed host could already accept the upgrade and read `SET auth` itself. |

## Live check

The `#[ignore]` test
`connects_through_a_real_kiwisdr_proxy_host_and_streams_iq` in
`crates/manta-input/src/kiwi.rs` connects through a real proxy host named by
`MANTA_KIWI_PROXY_HOST` (port 80 unless `MANTA_KIWI_PROXY_PORT` says
otherwise), so no receiver number is committed (MAN-249). Run on 2027-01-02
from the implement container, the proxy host refused the first TCP connect on
port 80 (`Connection refused`), before any redirect; the research container
had been cut off the same way after three probes. The redirect itself rests on
research's probes (307 to the same host on 8073, then 101) and on the fakes
below. Run the test by hand when a proxy receiver is reachable.

## Before and after (implement phase, Linux)

- `cargo test -p manta-input --locked --lib kiwi`: 63 passed, 1 ignored
  before the live test was added (55 existing plus 8 new: AC1
  `a_proxy_host_that_redirects_the_upgrade_still_connects`, AC3
  `a_redirect_chain_past_five_hops_fails_naming_the_host`, AC4
  `a_redirect_chain_of_exactly_five_hops_still_connects`, AC5
  `an_https_redirect_target_is_refused_without_a_second_connection` and
  `a_redirect_without_a_usable_location_fails_with_a_named_error`, AC6
  `a_non_redirect_status_keeps_the_handshake_error_text` and
  `redirects_301_302_and_308_are_followed_like_307`, and
  `redirect_target_reads_only_the_host_and_port`).
- `cargo test -p manta-cli --test kiwi_proxy_redirect`: `manta listen`
  against a fake proxy that 307s to `common::fake_kiwi_streaming` gets past
  the fatal first open to `manta: listening;`, and the fake receiver serves
  the Kiwi session; a proxy that redirects to itself ends startup non-zero
  with `127.0.0.1:<port> redirected too many times (more than 5 redirects)`
  after 6 requests. The daemon test waits for `manta: listening;`, not
  `ready: decoding`: the ready line follows the live calibration window,
  which the real-time fake did not fill within the test's 60 s bound.

## Consequences

- An operator can set `host = "<NNNNN>.proxy.kiwisdr.com"` and `port = 80`;
  [the KiwiSDR guide](../GUIDES/kiwisdr.md) says so.
- A redirect loop, an `https` redirect and a redirect with no usable
  `Location` each stop startup with a named error instead of the bare status.
- A reconnect repeats the proxy hop; the proxy answers it in one round trip.
