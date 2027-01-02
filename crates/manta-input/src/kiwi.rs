//! KiwiSDR network IQ source: connects to a public/private KiwiSDR receiver
//! over its WebSocket protocol, requests raw complex-IQ mode (`mod=iq`), and
//! rational-resamples the receiver's native (device-specific, non-round)
//! sample rate to a SPEC §1.1 table rate (12000 Hz by default, MAN-758; see
//! [`stream_rate_hz`]) before handing samples to the rest of the pipeline. ARCHITECTURE §3, docs/archive/plans/specs/2026-07-25-m2-kiwisdr-input-design.md.
//!
//! Protocol notes (real, live-verified against several public receivers
//! during implementation -- see docs/DECISIONS/2026-07-25-m2-kiwisdr-input-pins.md
//! for the full findings and the design spec for the original brainstorming):
//!
//! - Handshake: `ws://<host>:<port>/<timestamp>/SND`, then a sequence of
//!   `SET ...` **text** frames (`timestamp` is any process-unique value).
//!   Server responses (`MSG ...` parameter frames and `SND ...` IQ frames)
//!   both arrive as WebSocket **binary** frames with a 3-byte ASCII tag.
//! - `SET keepalive` must be sent roughly once a second for the life of the
//!   connection or the server stops sending `SND` frames.
//! - The real, per-device sample rate arrives as `MSG sample_rate=<float>`;
//!   it is not a round number and must never be hardcoded.
//! - **Critical, load-bearing finding beyond the original design spec**:
//!   the server also sends `MSG audio_rate=<int>` partway through its
//!   initial parameter batch, and the client **must** reply with
//!   `SET AR OK in=<audio_rate> out=<desired_rate>` or the server never
//!   starts streaming `SND` frames at all -- it silently closes the
//!   connection after a few seconds of otherwise-correct setup. This was
//!   not documented in the original design spec (whose brainstorming spike
//!   apparently got this "for free" some other way); it was found here by
//!   diffing wire traffic against the reference `jks-prv/kiwiclient` Python
//!   client's debug log against a real receiver. Without it, every `SET`
//!   command described in the design spec's handshake section is necessary
//!   but not sufficient.
//! - `SND` frame layout (confirmed against real captures *and* directly
//!   against `jks-prv/kiwiclient`'s `_process_aud` source, byte-for-byte):
//!   after the 3-byte `"SND"` tag: 1-byte flags, 4-byte little-endian seq,
//!   2-byte big-endian S-meter, then (IQ/stereo mode only) a 10-byte GPS
//!   block, then interleaved `I,Q,I,Q,...` 16-bit samples -- big-endian
//!   unless flags bit `0x80` is set (little-endian). Real captures were a
//!   constant 2068 bytes (20-byte header + 512 complex pairs) every frame.

use crate::deadline_stream::DeadlineStream;
use crate::loss_marks::LossMarks;
use crate::stall::{
    NoUsableSamples, StallEpisode, UsableSampleBudget, NO_USABLE_SAMPLES_AFTER, SOFT_STALL_AFTER,
};
use crate::{InputHealthCounters, IqSource};
use anyhow::{anyhow, bail, Context, Result};
use num_complex::Complex32;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use std::collections::{BTreeSet, VecDeque};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::{Message, WebSocket};

/// MAN-758: the rates a KiwiSDR stream can be resampled to: SPEC §1.1
/// table rates from the one nearest the receiver's ~12 kHz up to the
/// 96 kS/s every stream used before MAN-758.
pub const STREAM_RATES_HZ: [u32; 4] = [12_000, 24_000, 48_000, 96_000];

/// MAN-758: the stream rate when neither a capture rate nor a floor picks another.
pub const DEFAULT_STREAM_RATE_HZ: u32 = 12_000;

/// The `out=` of `SET AR OK`: the value live receivers were verified with
/// (docs/DECISIONS/2026-07-25-m2-kiwisdr-input-pins.md), kept when the
/// stream rate moved (MAN-758). Nothing in manta reads it back.
const AR_OK_OUT_RATE_HZ: u32 = 96_000;

/// MAN-758: the rate a KiwiSDR stream is resampled to: `capture_rate_hz`
/// when it is one of [`STREAM_RATES_HZ`], else the lowest of them at or
/// above `floor_hz` (96000 if none is). A capture rate outside the table
/// (6000, say) is then decimated from the returned rate by the caller.
pub fn stream_rate_hz(capture_rate_hz: Option<f64>, floor_hz: u32) -> u32 {
    if let Some(rate) =
        capture_rate_hz.and_then(|c| STREAM_RATES_HZ.iter().copied().find(|&r| f64::from(r) == c))
    {
        return rate;
    }
    STREAM_RATES_HZ
        .iter()
        .copied()
        .find(|&r| r >= floor_hz)
        .unwrap_or(96_000)
}

/// The IQ passband manta asks a KiwiSDR receiver for, as the `low_cut`/
/// `high_cut` (Hz, relative to the tuned centre) of the `SET mod=iq`
/// command. Named constants rather than literals in the format string
/// because `rf_passband_hz()` below derives the advertised RF coverage
/// from them -- MAN-86 review: the two drifting apart is exactly how
/// `SKIMMER/SETT` starts lying to Aggregator about what manta can hear.
const IQ_LOW_CUT_HZ: i32 = -5_000;
const IQ_HIGH_CUT_HZ: i32 = 5_000;

/// The same passband as Hz from the tuned centre: the width of one KiwiSDR
/// stream, which MAN-310's band planner splits bands into, and the passband
/// `rf_passband_hz` reports, so `manta calibrate` can plan its references on
/// a configured KiwiSDR before it connects (MAN-334). Derived from the
/// `SET mod=iq` cuts, never a separate literal.
pub const IQ_PASSBAND_HZ: (f64, f64) = (IQ_LOW_CUT_HZ as f64, IQ_HIGH_CUT_HZ as f64);

/// Resampler chunk size (in complex sample-pairs) fed to `rubato::Fft` per
/// `process_into_buffer` call.
///
/// **Real, empirically-verified finding** (not the naive guess of matching
/// KiwiSDR's native 512-sample SND frame size, and not simply "bigger is
/// better" -- see docs/DECISIONS/2026-07-25-m2-kiwisdr-input-pins.md for the
/// full derivation): with `FixedSync::Input`, `rubato::Fft`'s internal FFT block
/// size for the input side is (for the always-integer-Hz KiwiSDR rate,
/// gcd(rate_in, stream_rate) == 1 for essentially every real device, since a
/// crystal-derived rate near 12000 Hz shares no factors with any stream rate
/// (12000 = 2^5*3*5^3 up to 96000 = 2^8*3*5^3)) *equal to the rounded input
/// rate itself* (~12000).
/// `rubato::Fft::new`'s chosen `chunk_size` must be >= that internal block
/// size for the resampler to produce output starting from its very first
/// `process_into_buffer` call; smaller chunk sizes (512, 4096, 8192 were
/// all measured) don't *break* anything, but do delay first real output by
/// however many extra calls it takes to internally accumulate ~12000
/// samples (confirmed: chunk=512 took 23 empty calls before any output).
/// 16384 comfortably exceeds any real KiwiSDR's native rate (measured today
/// against 3 live receivers: 11998.860-11998.964 Hz) with headroom for
/// device-to-device variation, while still being small enough that the
/// per-call working set is trivial.
///
/// Separately, and NOT controlled by this constant: `rubato::Fft::new`
/// reports `output_delay()` of 0.5 s at the stream rate (48000 samples at
/// 96 kS/s, 6000 at the default 12 kS/s, MAN-758) regardless of the
/// chunk size chosen here -- confirmed by direct testing across
/// {512, 4096, 8192, 11999, 12000, 16384, 32768}. That delay is a fixed
/// property of resampling between two coprime rates with the exact
/// rational `Fft` resampler (the smallest valid FFT block pair for a
/// gcd-1 rate pair is `(rate_in, rate_out)` itself), not something any
/// chunk-size choice can reduce -- callers needing to account for KiwiSDR
/// startup latency (analogous to `CALIBRATION_SECONDS`) should budget for
/// this ~0.5 s regardless of `RESAMPLER_CHUNK`.
const RESAMPLER_CHUNK: usize = 16_384;

/// Bounds each resolved address's `TcpStream::connect_timeout` attempt
/// (MAN-73): a target that silently black-holes SYNs (e.g. a firewall drop,
/// not a refusal) would otherwise leave `connect()` pending for the OS's
/// own timeout (commonly minutes). Mirrors `uplink.rs`'s own per-address
/// `CONNECT_TIMEOUT` value.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounds DNS resolution plus every per-address connect attempt together
/// (MAN-73), and so how long one reconnect attempt can spend before the
/// WebSocket handshake. It no longer bounds shutdown: `manta-cli`'s
/// `ReconnectingSource` runs each reopen on its own thread and abandons an
/// attempt in flight at a stop request (MAN-252), so the shutdown drain
/// starts without waiting for it. 3x `CONNECT_TIMEOUT`, matching `uplink.rs`'s
/// `OVERALL_CONNECT_TIMEOUT` and for the same reason (PR #80 review, round
/// 2): a window equal to one address's `CONNECT_TIMEOUT` is used up by a
/// black-holed first address (e.g. a dropped AAAA record), and since every
/// reconnect re-resolves and starts from that same first address, a
/// reachable later address would never be tried at all.
const OVERALL_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Bound on a single WebSocket frame or message the client will buffer
/// from a receiver (MAN-275): real SND frames are a constant 2068 bytes
/// and MSG parameter frames are a few KiB, so 64 KiB is ~30x headroom
/// over anything real while capping a hostile/broken receiver at a
/// trivial allocation -- the client-side analogue of `manta-server`'s
/// 16 KiB inbound convention (`json_stream.rs`'s
/// MAX_INBOUND_WS_MESSAGE_BYTES). Without it, tungstenite's defaults
/// (64 MiB message / 16 MiB frame) apply. An over-bound frame surfaces as
/// a tungstenite `Capacity` error from `read()`, which the CLI's
/// `ReconnectingSource` turns into a logged reconnect (MAN-73). The WS
/// handshake itself is separately hard-bounded by tungstenite's
/// unconditional `AttackCheck` (MAX_BYTES = 65536 / MAX_PACKETS = 512).
const MAX_WS_FRAME_BYTES: usize = 64 * 1024;

/// Accepted range for the receiver-reported `MSG sample_rate=` (Hz, after
/// rounding), checked before the resampler is built (MAN-275, Codex review
/// round 1). `rubato::Fft` sizes its buffers from the rate ratio, so an
/// unchecked hostile value is a memory bomb: `sample_rate=1` asks for
/// ~1.57e9 output frames per `RESAMPLER_CHUNK` (~12.6 GB per stereo f32
/// buffer), and a huge rate coprime with the stream rate makes the FFT block itself
/// that large. An allocation that size can abort the process or get it
/// OOM-killed instead of returning a reconnectable `Err`. Inside this
/// range the largest buffer is ~1.63 M frames (~13 MB, at 1001 Hz). Real
/// receivers report ~12 kHz (measured 11998.860-11998.964 Hz, see
/// RESAMPLER_CHUNK), so 1 kHz up to 96 kHz leaves wide headroom either
/// side. The bound is on the receiver's rate and is independent of the
/// stream rate manta resamples to (MAN-758): a receiver whose clock rounds
/// to 12,001 Hz still connects on a 12 kS/s stream.
const MIN_PLAUSIBLE_SAMPLE_RATE_HZ: usize = 1_000;
const MAX_PLAUSIBLE_SAMPLE_RATE_HZ: usize = 96_000;

/// Resolves `host:port` and connects to the first address that accepts,
/// the whole operation bounded by `OVERALL_CONNECT_TIMEOUT` (MAN-73, code
/// review round 1): `(host, port).to_socket_addrs()` is a synchronous,
/// blocking `getaddrinfo(3)` call with no timeout of its own, so a stalled
/// system resolver would otherwise hang this uninterruptible thread
/// indefinitely before `TcpStream::connect_timeout` ever got a chance to
/// run -- `uplink.rs`'s `connect_any_resolved_address` bounds the
/// equivalent async call with `tokio::time::timeout`; there is no Tokio
/// runtime here, so resolution plus every per-address connect attempt
/// instead run on a detached thread (see `run_with_overall_timeout`).
pub(crate) fn resolve_and_connect(host: &str, port: u16, center_freq_hz: f64) -> Result<TcpStream> {
    let owned_host = host.to_string();
    run_with_overall_timeout(host, port, center_freq_hz.to_bits(), move || {
        (owned_host.as_str(), port)
            .to_socket_addrs()
            .map_err(|e| anyhow!("resolve {owned_host}:{port}: {e}"))
            .and_then(|addrs| {
                let mut last_err = None;
                for addr in addrs {
                    match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                        Ok(stream) => return Ok(stream),
                        Err(e) => last_err = Some(e),
                    }
                }
                Err(last_err
                    .map(anyhow::Error::from)
                    .unwrap_or_else(|| anyhow!("no addresses resolved for {owned_host}:{port}")))
            })
    })
}

/// `(host, port)` targets whose `run_with_overall_timeout` worker thread is
/// still running, including workers whose caller already timed out and
/// moved on (MAN-73, PR #207 review). `ReconnectingSource` retries a lost
/// Kiwi forever, so without this a resolver or connect that keeps
/// outliving `OVERALL_CONNECT_TIMEOUT` would leave one more abandoned
/// thread behind on every attempt. With it, at most one worker per target
/// is ever outstanding -- the same bound `uplink.rs`'s `resolver_slot`
/// gives its lookups, and keyed per target for the same reason (PR #80
/// review round 11): one stuck target must not block another. MAN-310: the
/// key includes the tuned frequency (`f64::to_bits`), so the streams of one
/// band plan, each a session on the same KiwiSDR at its own centre, open
/// side by side while each stream's own retries stay bounded.
static OUTSTANDING_CONNECTS: Mutex<BTreeSet<ConnectKey>> = Mutex::new(BTreeSet::new());

/// `(host, port, channel)`: the channel is the session's tuned frequency.
type ConnectKey = (String, u16, u64);

fn outstanding_connects() -> MutexGuard<'static, BTreeSet<ConnectKey>> {
    // The set stays consistent even if a holder panicked: every critical
    // section is a single insert or remove.
    OUTSTANDING_CONNECTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Holds one target's `OUTSTANDING_CONNECTS` entry; removes it on drop.
struct OutstandingConnect(ConnectKey);

impl Drop for OutstandingConnect {
    fn drop(&mut self) {
        outstanding_connects().remove(&self.0);
    }
}

/// Runs `attempt` on a detached thread, raced against this function's own
/// `recv_timeout(OVERALL_CONNECT_TIMEOUT)`. A stall past that window
/// returns an `Err` to the
/// caller immediately; the detached thread is abandoned (matching the
/// accepted tradeoff `uplink.rs` documents for its own blocking
/// `getaddrinfo` call) rather than left to block a reconnect attempt
/// forever. While an earlier worker for the same `host:port` is still
/// running, this returns an `Err` at once without spawning another (see
/// `OUTSTANDING_CONNECTS`).
fn run_with_overall_timeout<T: Send + 'static>(
    host: &str,
    port: u16,
    channel: u64,
    attempt: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let target = (host.to_string(), port, channel);
    if !outstanding_connects().insert(target.clone()) {
        bail!(
            "TCP connect to {host}:{port} skipped: a previous attempt's DNS resolution or \
             connect is still running; not starting another thread"
        );
    }
    let slot = OutstandingConnect(target);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome = attempt();
        // Released before the send, so a caller that has received this
        // outcome can always start its next attempt straight away.
        drop(slot);
        let _ = tx.send(outcome);
    });
    match rx.recv_timeout(OVERALL_CONNECT_TIMEOUT) {
        Ok(outcome) => outcome.with_context(|| format!("TCP connect to {host}:{port}")),
        Err(_) => Err(connect_timeout(host, port)),
    }
}

fn connect_timeout(host: &str, port: u16) -> anyhow::Error {
    anyhow!(
        "TCP connect to {host}:{port} timed out (DNS resolution or connect exceeded {}s)",
        OVERALL_CONNECT_TIMEOUT.as_secs_f64()
    )
}

/// MAN-804: the named error for a handshake that outlived
/// [`HANDSHAKE_TIMEOUT`] (or the test's shortened deadline).
fn handshake_timed_out(host: &str, port: u16, timeout: Duration) -> String {
    format!(
        "KiwiSDR handshake timed out: {host}:{port} sent no sample_rate within {} s",
        timeout.as_secs()
    )
}

/// MAN-739 D3: the most redirects the WebSocket upgrade follows. The next
/// redirect answer ends `connect` with the named error, so a host that
/// redirects in a loop is sent 6 requests (1 initial + 5 followed).
const MAX_UPGRADE_REDIRECTS: usize = 5;

/// MAN-739: what one redirect chain shares across its hops.
struct UpgradeChain<'a> {
    /// The configured host and port. Every error names these, never a
    /// redirect's target, which is peer text (D8).
    host: &'a str,
    port: u16,
    center_freq_hz: f64,
    /// manta's own `/<ts>/SND` path, requested on every hop (D5).
    path: &'a str,
    /// MAN-804's one handshake deadline, shared by every hop (D7).
    deadline: Instant,
}

/// MAN-739: a redirect answer to the upgrade request, for the chain to
/// follow.
type RedirectAnswer = Box<tungstenite::handshake::client::Response>;

/// MAN-739: the WebSocket upgrade, following up to
/// [`MAX_UPGRADE_REDIRECTS`] 301/302/307/308 answers (D1, D2). Public
/// KiwiSDR list entries of the form `<NNNNN>.proxy.kiwisdr.com` are
/// receivers behind NAT; their proxy answers the upgrade on port 80 with
/// a 307 to the receiver's real port. `tcp` is the first hop's
/// connection, already open to the configured target; each later hop
/// opens its own. A redirect's connection is dropped (closed) before the
/// next one opens, so manta never holds two connections to a proxy at
/// once (D10). The returned flag permits sending the configured password
/// only to the configured host at the first hop's peer IP.
fn follow_upgrade_redirects(
    chain: UpgradeChain<'_>,
    tcp: TcpStream,
) -> Result<(WebSocket<DeadlineStream>, bool)> {
    let UpgradeChain {
        host,
        port,
        center_freq_hz,
        path,
        deadline,
    } = chain;
    let mut hop_host = host.to_string();
    let mut hop_port = port;
    let first_ip = tcp.peer_addr().ok().map(|addr| addr.ip());
    let mut first = Some(tcp);
    let mut redirects = 0;
    loop {
        let tcp = match first.take() {
            Some(tcp) => tcp,
            None => {
                // `connect`'s `timed_out` names the deadline for it.
                if Instant::now() >= deadline {
                    bail!("redirect not followed: the handshake deadline has passed");
                }
                resolve_and_connect(&hop_host, hop_port, center_freq_hz)
                    .map_err(|e| redirect_unreachable(host, port, &e))?
            }
        };
        let answer = match open_upgraded_socket(tcp, &hop_host, hop_port, path, deadline)? {
            Ok(socket) => {
                let may_send_password = redirects == 0
                    || (hop_host.eq_ignore_ascii_case(host)
                        && first_ip.is_some_and(|ip| {
                            socket
                                .get_ref()
                                .peer_addr()
                                .is_ok_and(|addr| addr.ip() == ip)
                        }));
                return Ok((socket, may_send_password));
            }
            Err(answer) => answer,
        };
        if redirects == MAX_UPGRADE_REDIRECTS {
            bail!(
                "KiwiSDR {host}:{port} redirected too many times \
                 (more than {MAX_UPGRADE_REDIRECTS} redirects)"
            );
        }
        let location = answer
            .headers()
            .get(tungstenite::http::header::LOCATION)
            .and_then(|value| value.to_str().ok());
        match redirect_target(location, &hop_host, hop_port) {
            RedirectTarget::Follow(next_host, next_port) => {
                hop_host = next_host;
                hop_port = next_port;
            }
            RedirectTarget::Tls => bail!(
                "KiwiSDR {host}:{port} redirected to an https:// address, \
                 which manta cannot follow (no TLS support)"
            ),
            RedirectTarget::Unsupported => {
                bail!("KiwiSDR {host}:{port} redirected to an unsupported address")
            }
            RedirectTarget::Unusable => bail!(
                "KiwiSDR {host}:{port} redirected ({}) without a usable Location",
                answer.status().as_u16()
            ),
        }
        redirects += 1;
    }
}

/// MAN-739: one WebSocket upgrade request over `tcp` to `host:port` at
/// `path`, bounded by MAN-804's write timeout, MAN-600's per-read upgrade
/// timeout and the handshake `deadline`. `Ok(Err(answer))` is a
/// 301/302/307/308 answer for the caller to follow; any other failure
/// keeps the pre-MAN-739 `KiwiSDR WebSocket handshake` text (D2).
fn open_upgraded_socket(
    tcp: TcpStream,
    host: &str,
    port: u16,
    path: &str,
    deadline: Instant,
) -> Result<std::result::Result<WebSocket<DeadlineStream>, RedirectAnswer>> {
    tcp.set_write_timeout(Some(WRITE_TIMEOUT))
        .context("set TCP write timeout")?;
    // MAN-600: each upgrade read waits up to 10 s; the streaming poll
    // timeout is set once the upgrade has completed.
    let mut tcp = DeadlineStream::new(tcp, UPGRADE_READ_TIMEOUT).context("set TCP read timeout")?;
    tcp.set_deadline(Some(deadline));
    // A redirect can name an IPv6 literal, which a URL must bracket.
    let url = if host.contains(':') {
        format!("ws://[{host}]:{port}{path}")
    } else {
        format!("ws://{host}:{port}{path}")
    };
    let ws_config = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_FRAME_BYTES))
        .max_frame_size(Some(MAX_WS_FRAME_BYTES));
    match tungstenite::client::client_with_config(url, tcp, Some(ws_config)) {
        Ok((socket, _resp)) => Ok(Ok(socket)),
        Err(tungstenite::handshake::HandshakeError::Failure(tungstenite::Error::Http(answer)))
            if is_followed_redirect(answer.status().as_u16()) =>
        {
            Ok(Err(answer))
        }
        Err(e) => Err(anyhow::Error::new(e).context("KiwiSDR WebSocket handshake")),
    }
}

/// MAN-739 D2: the redirect statuses the upgrade follows.
fn is_followed_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 307 | 308)
}

/// MAN-739: where a redirect's `Location` sends the next hop.
#[derive(Debug, PartialEq, Eq)]
enum RedirectTarget {
    /// Open the next hop to this host and port, at manta's own path (D5).
    Follow(String, u16),
    /// An `https`/`wss` target: refused, manta has no TLS (D4).
    Tls,
    /// Any other scheme (D4).
    Unsupported,
    /// No `Location`, or one that does not parse (D8).
    Unusable,
}

/// MAN-739 D5: only the host and port of `location` are used; the path
/// stays manta's own. A path-relative `Location` keeps the current hop's host
/// and port, a missing port means 80, and an IPv6 literal loses its
/// brackets so it resolves.
fn redirect_target(location: Option<&str>, host: &str, port: u16) -> RedirectTarget {
    let Some(location) = location.filter(|location| !location.is_empty()) else {
        return RedirectTarget::Unusable;
    };
    // http::Uri expects an HTTP request target. A bare relative path can
    // parse as an authority or fail outright, so validate it as a path.
    let first_segment = location.split(['/', '?', '#']).next().unwrap_or_default();
    if !first_segment.contains(':') {
        let path = format!("/{location}");
        if path.parse::<tungstenite::http::uri::PathAndQuery>().is_ok() {
            return RedirectTarget::Follow(host.to_string(), port);
        }
        return RedirectTarget::Unusable;
    }

    let Ok(uri) = location.parse::<tungstenite::http::Uri>() else {
        return RedirectTarget::Unusable;
    };
    let (scheme, authority) = match (uri.scheme_str(), uri.authority()) {
        (Some(scheme), Some(authority)) => (scheme.to_ascii_lowercase(), authority),
        _ => return RedirectTarget::Unusable,
    };
    match scheme.as_str() {
        "http" | "ws" => {}
        "https" | "wss" => return RedirectTarget::Tls,
        _ => return RedirectTarget::Unsupported,
    }
    let raw_host = authority.host();
    // `Authority::port_u16` reads an out-of-range port as no port; only an
    // absent (or empty) port means 80.
    let host_port = authority.as_str().rsplit('@').next().unwrap_or_default();
    let next_port = match host_port.get(raw_host.len()..) {
        Some("" | ":") => 80,
        Some(rest) => match rest.strip_prefix(':').map(str::parse::<u16>) {
            Some(Ok(p)) if p != 0 => p,
            _ => return RedirectTarget::Unusable,
        },
        None => return RedirectTarget::Unusable,
    };
    let next_host = raw_host.trim_start_matches('[').trim_end_matches(']');
    if next_host.is_empty() {
        return RedirectTarget::Unusable;
    }
    RedirectTarget::Follow(next_host.to_string(), next_port)
}

/// MAN-739 D8: a redirect hop that could not be opened, named for the
/// configured host. The hop's own address came from the redirect, so it is
/// not echoed; the operating system's connect error is kept when there is
/// one.
fn redirect_unreachable(host: &str, port: u16, e: &anyhow::Error) -> anyhow::Error {
    let what = format!("KiwiSDR {host}:{port} redirected to an address manta could not connect to");
    match e.root_cause().downcast_ref::<std::io::Error>() {
        Some(io) => anyhow!("{what}: {io}"),
        None => anyhow!(what),
    }
}

/// TCP read timeout: bounds how long a single `socket.read()` call blocks,
/// keeping `read()` responsive to repeated calls (and, at the engine layer,
/// to Ctrl-C) rather than blocking indefinitely on a stalled network.
/// MAN-804: this is one slice per call even mid-frame. `read()` arms the
/// [`DeadlineStream`] deadline at `now + READ_TIMEOUT` before each
/// `socket.read()`, so a frame trickled one byte at a time ends the call
/// at the slice like silence does, instead of holding it inside
/// tungstenite's frame loop until the whole frame arrives.
const READ_TIMEOUT: Duration = Duration::from_millis(250);

/// Bound on consecutive read slices that end without a complete frame
/// (a whole WebSocket message: Kiwi's `SND`/`MSG` frame, or a ping)
/// before `read()` gives up and returns a real `Err`. At 250 ms per
/// slice, 40 gives a ~10 s bound: long enough to ride out a single slow
/// frame or a burst of keepalive-only traffic, short enough that a truly
/// dead connection surfaces an error instead of hanging the caller forever.
/// MAN-489: this is also the hard bound (as 40 x 250 ms of elapsed time)
/// the soft stall report must precede; see `max_consecutive_timeouts`.
/// MAN-804: silence, a trickled frame and a fragmented message count the
/// same way, because the slice holds even mid-frame (see [`READ_TIMEOUT`]).
const MAX_CONSECUTIVE_TIMEOUTS: u32 = 40;

/// MAN-600: the read timeout while the WebSocket upgrade is in flight. A
/// timed-out read during the upgrade is fatal (`Interrupted handshake
/// (WouldBlock)` on Unix, a `TimedOut` failure on Windows), so the upgrade
/// cannot use [`READ_TIMEOUT`]: a receiver more than 250 ms from its reply
/// would stop `manta run` at startup. Each upgrade read instead waits up to
/// the same 40 x 250 ms = 10 s the `sample_rate` loop after it allows. It
/// bounds each read; MAN-804's [`HANDSHAKE_TIMEOUT`] caps the upgrade and
/// the `sample_rate` wait as a whole.
const UPGRADE_READ_TIMEOUT: Duration = READ_TIMEOUT.saturating_mul(MAX_CONSECUTIVE_TIMEOUTS);

/// MAN-804: the overall bound from TCP connect to `MSG sample_rate=`,
/// covering the WebSocket upgrade and the `sample_rate` wait together.
/// Before it, any received frame reset the handshake's timeout count, so a
/// receiver that pinged every few seconds and never sent `sample_rate`
/// held `connect` (and, at startup, every input and the listeners) for
/// ever. It starts once `resolve_and_connect` returns, which has its own
/// [`OVERALL_CONNECT_TIMEOUT`], so one attempt is bounded at 30 s + 20 s.
/// MAN-739 D7: a redirect chain shares this deadline, which is checked
/// before each later hop opens, but each hop's TCP connect keeps its own
/// 30 s bound, so a slow or hostile chain can take about 30 + 20 + 30 s.
/// 20 s is today's two per-phase bounds added together (10 s per upgrade
/// read, then 10 s of silence), so a receiver that connected before with
/// one slow phase still connects. The 40-timeout silence check stays and
/// still ends a silent handshake at 10 s.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);

/// MAN-804: the socket write timeout (`SO_SNDTIMEO`), set before the
/// upgrade. The client sends about 40 bytes a second, so a send blocks
/// only when the peer has stopped reading for minutes or is flooding the
/// client with `audio_rate` messages or pings whose acks and pongs fill
/// the send buffer. Before it, such a write blocked for ever, and the
/// stall report, the reconnect and the stop flag waited with it. 2 s is
/// shorter than the 10 s hard read bound, so the reconnect layer hears of
/// it sooner. A timed-out write can leave a partial frame on the wire, so
/// it ends the connection; every send's `?` already does that. On Windows
/// a timed-out write is `TimedOut`, which tungstenite does not swallow
/// from the pong flush inside `read` (it swallows only `WouldBlock`), so
/// there it counts as one read slice and the next keepalive send ends the
/// connection (not run on Windows).
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// How often `SET keepalive` must be resent or the server stops streaming
/// `SND` frames (confirmed live: an initial send is not enough).
const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(1000);

/// Bound on a forward `seq` jump (MAN-128, generalizing MAN-56's gap-stat
/// wiring beyond HPSDR) before it's treated as a counter reset rather than a
/// genuine loss event. Upstream `jks-prv/kiwiclient`'s `kiwirecorder.py:312`
/// treats SND `seq` as a simple per-block counter (`Block: %08x`) with no
/// documented wrap tolerance narrower than this; a jump bigger than this is
/// far more likely to be a server-side reconnect/reset than real loss, so it
/// re-baselines silently instead of reporting a nonsensical gap count.
const MAX_PLAUSIBLE_SEQ_JUMP: u32 = 65_536;

/// A KiwiSDR receiver (network SDR) as an `IqSource`. ARCHITECTURE §3.
pub struct KiwiIqSource {
    socket: WebSocket<DeadlineStream>,
    fs: f64,
    /// MAN-758: the rate the resampler outputs (one of `STREAM_RATES_HZ`),
    /// `fs` as an integer for the loss-clock arithmetic.
    stream_rate_hz: u64,
    center_freq_hz: f64,
    resampler: Fft<f32>,
    /// Un-resampled input accumulator: interleaved `[I0, Q0, I1, Q1, ...]`.
    raw: Vec<f32>,
    /// Resampled-output chunk assembler; `read()` drains from here.
    pending: VecDeque<Complex32>,
    last_keepalive: Instant,
    /// MAN-128: shared packet-loss/malformed counters, fed from each SND
    /// frame's `seq` field by `account_snd_frame`. Surfaced via
    /// `health_counters()`, same as HPSDR's device-level health handle
    /// (MAN-634). MAN-529: a `seq` gap also reaches the sample clock,
    /// through `losses`.
    health: Arc<InputHealthCounters>,
    seq: SndSeqTracker,
    /// MAN-529: the negotiated input rate, as rounded for the resampler.
    rate_in_hz: u64,
    /// MAN-529: `resampler.output_delay()`, in output samples.
    output_delay: u64,
    /// MAN-529: raw pairs pushed into the resampler since connect.
    raw_pairs: u64,
    /// MAN-529: the last valid non-empty SND frame's pair count.
    last_frame_pairs: u64,
    /// MAN-529: remainder of the lost-span rate conversion, carried so a
    /// run of small gaps at a fractional ratio sums exactly.
    lost_carry: u64,
    /// MAN-529: lost SND frames, marked at their resampled output position.
    losses: LossMarks,
    /// MAN-259: `connect`'s runtime up to the post-handshake `SET` loop
    /// that turns streaming on; surfaced by `acquisition_start_offset()`.
    acquisition_start_offset: Duration,
    /// MAN-489: time usable samples last reached the source's output --
    /// resampler output reaching `pending` (MAN-533 D2), a wall clock
    /// ping/MSG/unknown frames and a one-sample trickle cannot move, unlike
    /// the consecutive timeout counter below, which any WebSocket frame
    /// resets. A peer that keeps the transport alive while sending no IQ
    /// must still report its stopped stream inside the 5 s bound.
    last_usable_iq: Instant,
    /// MAN-489: the one-shot soft-stall episode behind `take_stalled`.
    stall: StallEpisode,
    /// MAN-489 review: consecutive no-frame read timeouts, persisted on
    /// the source so the soft stall's `Ok(0)` return cannot restart the
    /// hard budget mid-outage (a permanently silent connection must
    /// still fail after the original 40 x 250 ms, not 4.5 s + another
    /// 10 s). Any complete WebSocket frame resets it, as before. MAN-804:
    /// one count is one [`READ_TIMEOUT`] slice that ended without a
    /// complete frame; the slice holds even mid-frame, so a trickled frame
    /// counts like silence.
    consecutive_timeouts: u32,
    /// The consecutive-timeout bound: `MAX_CONSECUTIVE_TIMEOUTS` in
    /// production, a private knob so a test can shorten the hard budget.
    max_consecutive_timeouts: u32,
    /// MAN-533: active read time with no resampler output, any frame
    /// traffic included. Spent ends the connection with
    /// [`NoUsableSamples`] so the reconnect layer reopens it.
    /// `NO_USABLE_SAMPLES_AFTER` in production; a private test knob.
    usable: UsableSampleBudget,
}

impl KiwiIqSource {
    /// Connect to a KiwiSDR receiver, complete the SND-channel handshake in
    /// `mod=iq` (raw complex IQ), and construct the rational resampler to
    /// `stream_rate_hz`, one of [`STREAM_RATES_HZ`] (MAN-758; pick it with
    /// [`stream_rate_hz`]). `password` is `""` for anonymous/no-password
    /// receivers (most public ones).
    pub fn connect(
        host: &str,
        port: u16,
        center_freq_hz: f64,
        password: &str,
        stream_rate_hz: u32,
    ) -> Result<Self> {
        Self::connect_within(
            host,
            port,
            center_freq_hz,
            password,
            stream_rate_hz,
            HANDSHAKE_TIMEOUT,
        )
    }

    /// [`KiwiIqSource::connect`] with the overall handshake deadline
    /// (MAN-804, [`HANDSHAKE_TIMEOUT`] in production) as a parameter, so a
    /// test can shorten it.
    fn connect_within(
        host: &str,
        port: u16,
        center_freq_hz: f64,
        password: &str,
        stream_rate_hz: u32,
        handshake_timeout: Duration,
    ) -> Result<Self> {
        if !STREAM_RATES_HZ.contains(&stream_rate_hz) {
            bail!(
                "unsupported KiwiSDR stream rate {stream_rate_hz} Hz; \
                 expected one of 12000, 24000, 48000, 96000"
            );
        }
        let entered = Instant::now();
        let tcp = resolve_and_connect(host, port, center_freq_hz)?;
        // MAN-804: from here to `sample_rate`, one overall deadline; every
        // send, the upgrade request included, is bounded by the write
        // timeout. MAN-739 D7: the same deadline covers every redirect hop.
        let handshake_deadline = Instant::now() + handshake_timeout;
        // MAN-804: a handshake failure at or after the deadline is named
        // for it, with the failure it caused kept in the chain.
        let timed_out = |e: anyhow::Error| {
            if Instant::now() >= handshake_deadline {
                e.context(handshake_timed_out(host, port, handshake_timeout))
            } else {
                e
            }
        };

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        // MAN-739 D5: every hop requests manta's own path.
        let path = format!("/{timestamp}/SND");
        let (mut socket, may_send_password) = follow_upgrade_redirects(
            UpgradeChain {
                host,
                port,
                center_freq_hz,
                path: &path,
                deadline: handshake_deadline,
            },
            tcp,
        )
        .map_err(timed_out)?;
        socket.get_mut().set_poll(READ_TIMEOUT);

        // Keep the public Kiwi handshake on redirects to a different host
        // or IP while limiting where the configured password goes.
        let password = if may_send_password { password } else { "" };
        socket
            .send(Message::Text(
                format!("SET auth t=kiwi p={password}").into(),
            ))
            .context("send SET auth")?;

        // Read frames until the server reports the real, device-specific
        // sample rate. Everything else in the initial parameter batch
        // (rx_chans, chan_no_pwd, load_cfg, ...) is handled by read()'s
        // ongoing MSG dispatch once streaming begins -- EXCEPT audio_rate,
        // which routinely arrives in this same initial batch (order across
        // real nodes is not guaranteed relative to sample_rate) and, per the
        // module docs, MUST be ack'd via `SET AR OK` or the server silently
        // stops streaming a few seconds later. So every MSG frame seen here
        // is routed through the same `handle_msg` dispatch `read()` uses
        // later, not just inspected for `sample_rate=`; only that key
        // additionally ends the loop, once handle_msg has already had a
        // chance to react to it.
        //
        // This loop mirrors read()'s bounded-timeout retry (see
        // MAX_CONSECUTIVE_TIMEOUTS) rather than propagating a single read
        // timeout as a hard error: ordinary network jitter during the
        // handshake shouldn't be fatal on a real node with higher latency
        // than the ones this was tested against.
        //
        // MAN-804: the handshake also has an overall deadline,
        // [`HANDSHAKE_TIMEOUT`] from TCP connect, still armed on the
        // stream. Frames reset the silence count below but no longer
        // extend the handshake: a receiver that pings and never sends
        // `sample_rate`, or trickles a frame one byte at a time, fails
        // with the named error once the deadline passes.
        let mut consecutive_timeouts = 0u32;
        let rate_in_hz = loop {
            if Instant::now() >= handshake_deadline {
                bail!(handshake_timed_out(host, port, handshake_timeout));
            }
            let msg = match socket.read() {
                Ok(m) => {
                    consecutive_timeouts = 0;
                    m
                }
                Err(tungstenite::Error::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if Instant::now() >= handshake_deadline {
                        return Err(anyhow::Error::new(e)
                            .context("read during KiwiSDR handshake")
                            .context(handshake_timed_out(host, port, handshake_timeout)));
                    }
                    consecutive_timeouts += 1;
                    if consecutive_timeouts >= MAX_CONSECUTIVE_TIMEOUTS {
                        bail!(
                            "KiwiSDR handshake stalled: no data for {} consecutive read timeouts",
                            MAX_CONSECUTIVE_TIMEOUTS
                        );
                    }
                    continue;
                }
                Err(e) => {
                    return Err(e)
                        .context("read during KiwiSDR handshake")
                        .map_err(timed_out)
                }
            };
            let Message::Binary(b) = msg else {
                continue;
            };
            if b.len() < 3 || &b[0..3] != b"MSG" {
                continue;
            }
            let text = String::from_utf8_lossy(&b[3..]).into_owned();
            // `self` doesn't exist yet at this point in connect() (the
            // resampler/rate aren't known until this loop finds
            // sample_rate=), so this can't call `self.handle_msg` directly;
            // both this loop and handle_msg instead delegate to the shared
            // free function below so the audio_rate-ack logic lives in
            // exactly one place.
            ack_audio_rate_if_present(&mut socket, &text)?;
            if let Some(rate) = parse_kv_f64(&text, "sample_rate") {
                break rate.round() as usize;
            }
        };
        // MAN-804: streaming reads arm their own slices.
        socket.get_mut().set_deadline(None);

        // NOTE: order deliberately differs from the design spec (which has
        // all four SET commands sent up front, before waiting on
        // sample_rate=). Live testing against real receivers required
        // sending `SET auth` alone first and waiting for sample_rate= to
        // come back before sending the rest -- sending everything up front
        // was not what was verified working end-to-end, so this order is
        // kept as-is rather than "corrected" back to the spec's sequence.
        //
        // ident_user/squelch/genattn/gen are undocumented in the design
        // spec; they were copied from the reference `jks-prv/kiwiclient`
        // client's handshake during live debugging of the audio_rate/SET AR
        // OK issue (see module docs) to maximize fidelity with a known-
        // working client while chasing that bug, and left in since removing
        // them was never verified safe against real nodes.
        //
        // MAN-259: `SET mod=iq` -- the first command in the loop below
        // -- starts the SND stream, so everything before it is outage:
        // the handshake above and the `SET ident_user` send just made,
        // which on a slow or backpressured connection can block even
        // though IQ acquisition has not started until the mode command
        // goes out. Everything after it (the rest of the loop, the
        // resampler build below) is already live acquisition.
        socket
            .send(Message::Text("SET ident_user=manta".to_string().into()))
            .context("send SET ident_user")?;
        let acquisition_start_offset = entered.elapsed();
        for cmd in [
            iq_mode_command(center_freq_hz),
            "SET agc=1 hang=0 thresh=-100 slope=6 decay=1000 manGain=50".to_string(),
            "SET squelch=0 max=0".to_string(),
            "SET genattn=0".to_string(),
            "SET gen=0 mix=-1".to_string(),
            "SET compression=0".to_string(),
            "SET keepalive".to_string(),
        ] {
            socket
                .send(Message::Text(cmd.into()))
                .context("send post-handshake SET command")?;
        }

        // `as usize` saturates: NaN and negatives land on 0, +inf on
        // usize::MAX, so this one range check rejects all of them.
        if !(MIN_PLAUSIBLE_SAMPLE_RATE_HZ..=MAX_PLAUSIBLE_SAMPLE_RATE_HZ).contains(&rate_in_hz) {
            bail!(
                "KiwiSDR reported an implausible sample_rate ({rate_in_hz} Hz after rounding); \
                 expected {MIN_PLAUSIBLE_SAMPLE_RATE_HZ}..={MAX_PLAUSIBLE_SAMPLE_RATE_HZ} Hz"
            );
        }
        let resampler = Fft::<f32>::new(
            rate_in_hz,
            stream_rate_hz as usize,
            RESAMPLER_CHUNK,
            2,
            FixedSync::Input,
        )
        .map_err(|e| {
            anyhow!("construct KiwiSDR resampler ({rate_in_hz} -> {stream_rate_hz} Hz): {e}")
        })?;

        let output_delay = resampler.output_delay() as u64;
        Ok(KiwiIqSource {
            socket,
            fs: f64::from(stream_rate_hz),
            stream_rate_hz: u64::from(stream_rate_hz),
            center_freq_hz,
            resampler,
            raw: Vec::new(),
            pending: VecDeque::new(),
            last_keepalive: Instant::now(),
            health: Arc::new(InputHealthCounters::new()),
            seq: SndSeqTracker::default(),
            rate_in_hz: rate_in_hz as u64,
            output_delay,
            raw_pairs: 0,
            last_frame_pairs: 0,
            lost_carry: 0,
            losses: LossMarks::new(f64::from(stream_rate_hz)),
            acquisition_start_offset,
            last_usable_iq: Instant::now(),
            stall: StallEpisode::new(SOFT_STALL_AFTER),
            consecutive_timeouts: 0,
            max_consecutive_timeouts: MAX_CONSECUTIVE_TIMEOUTS,
            usable: UsableSampleBudget::new(NO_USABLE_SAMPLES_AFTER),
        })
    }

    /// MAN-533 D1/D2: account one receive iteration. `pending` is empty
    /// when an iteration starts (the drain above returns first), so a
    /// non-empty `pending` means this iteration's frame produced output:
    /// that, and only that, is progress for the soft stall and the
    /// usable-sample budget. Otherwise the iteration's active time is
    /// spent, and a spent budget ends the connection.
    fn note_iteration(&mut self, started: Instant) -> Result<()> {
        if !self.pending.is_empty() {
            self.last_usable_iq = Instant::now();
            self.stall.note_delivery();
            self.usable.note_delivery();
        } else if self.usable.spend(started.elapsed()) {
            return Err(NoUsableSamples::new(format!(
                "KiwiSDR delivered no usable samples for {} s",
                self.usable.limit().as_secs()
            ))
            .into());
        }
        Ok(())
    }

    /// Dispatch one received WebSocket frame.
    fn handle_frame(&mut self, msg: Message) -> Result<()> {
        match msg {
            Message::Binary(b) if b.len() >= 3 && &b[0..3] == b"SND" => {
                if let Some((samples, skipped)) =
                    account_snd_frame(&self.health, &mut self.seq, &b[3..])
                {
                    let pairs = samples.len() as u64;
                    // MAN-529: mark the lost frames at the output position
                    // of this frame's first pair, before it is pushed.
                    if skipped > 0 {
                        self.mark_lost_frames(skipped, pairs);
                    }
                    // MAN-533 D2: a parsed payload is not progress on
                    // its own; `note_iteration` stamps it once the
                    // resampler hands samples to `pending`.
                    for s in samples {
                        self.raw.push(s.re);
                        self.raw.push(s.im);
                    }
                    self.raw_pairs = self.raw_pairs.saturating_add(pairs);
                    if pairs > 0 {
                        self.last_frame_pairs = pairs;
                    }
                    self.drain_resampler()?;
                }
            }
            Message::Binary(b) if b.len() >= 3 && &b[0..3] == b"MSG" => {
                let text = String::from_utf8_lossy(&b[3..]);
                self.handle_msg(&text)?;
            }
            Message::Binary(_) => {
                // MAN-533 D7: an unknown binary tag (or a frame too
                // short to carry one) is discarded and counted. Not a
                // SND frame, so the sequence tracker is untouched.
                self.health.record_malformed();
            }
            Message::Text(_) => {
                // MAN-533 D7: a receiver never sends text on its sound
                // channel; discarded and counted.
                self.health.record_malformed();
            }
            Message::Ping(_) | Message::Pong(_) => {
                // tungstenite auto-replies to Ping internally; nothing to do.
            }
            Message::Close(_) => {
                bail!("KiwiSDR closed the connection");
            }
            Message::Frame(_) => {}
        }
        Ok(())
    }

    /// MAN-529: mark `skipped` lost SND frames before the raw pair
    /// `raw_pairs`. A lost frame is assumed to hold the last valid non-empty
    /// frame's pair count, else the arriving frame's (`arriving_pairs`);
    /// with neither, no mark. Raw coordinates convert to output ones with
    /// `floor(raw x stream_rate / rate_in) + output_delay` (measured exact at
    /// 12000 Hz, within 5 samples at 11999 Hz); the lost span carries its
    /// remainder so small gaps sum exactly.
    fn mark_lost_frames(&mut self, skipped: u32, arriving_pairs: u64) {
        let pairs = if self.last_frame_pairs > 0 {
            self.last_frame_pairs
        } else {
            arriving_pairs
        };
        if pairs == 0 || self.rate_in_hz == 0 {
            return;
        }
        let (at, lost, carry) = lost_frame_mark(
            self.raw_pairs,
            u64::from(skipped).saturating_mul(pairs),
            self.rate_in_hz,
            self.stream_rate_hz,
            self.output_delay,
            self.lost_carry,
        );
        self.lost_carry = carry;
        self.losses.mark(at, lost);
        // MAN-634: the same count in `lost_samples`, so the series means
        // the same thing for every loss-reporting source.
        self.health.record_lost(lost);
    }

    /// MAN-804: a send that hits [`WRITE_TIMEOUT`] ends the connection,
    /// because a partial frame may be on the wire.
    fn send_keepalive_if_due(&mut self) -> Result<()> {
        if self.last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            self.socket
                .send(Message::Text("SET keepalive".to_string().into()))
                .context("send SET keepalive")?;
            self.last_keepalive = Instant::now();
        }
        Ok(())
    }

    /// Handle one `MSG` frame's text: acknowledge the audio rate (required
    /// for the server to ever start streaming `SND`, see module docs) and
    /// otherwise ignore. Real, unknown MSG keys are common and harmless.
    fn handle_msg(&mut self, text: &str) -> Result<()> {
        ack_audio_rate_if_present(&mut self.socket, text)
    }

    /// Feed newly-parsed raw (un-resampled) samples through the resampler,
    /// draining consumed input from `self.raw` and pushing resampled
    /// output onto `self.pending`, per RESAMPLER_CHUNK's doc comment.
    fn drain_resampler(&mut self) -> Result<()> {
        loop {
            let need = self.resampler.input_frames_next();
            if self.raw.len() < need * 2 {
                return Ok(());
            }
            let out_frames = self.resampler.output_frames_next();
            let mut out_buf = vec![0f32; out_frames * 2];
            let in_adapter = InterleavedSlice::new(&self.raw[..need * 2], 2, need)
                .map_err(|e| anyhow!("resampler input adapter: {e}"))?;
            let mut out_adapter = InterleavedSlice::new_mut(&mut out_buf, 2, out_frames)
                .map_err(|e| anyhow!("resampler output adapter: {e}"))?;
            let (used_in, produced_out) = self
                .resampler
                .process_into_buffer(&in_adapter, &mut out_adapter, None)
                .map_err(|e| anyhow!("resampler process_into_buffer: {e}"))?;
            self.raw.drain(0..used_in * 2);
            for i in 0..produced_out {
                self.pending
                    .push_back(Complex32::new(out_buf[2 * i], out_buf[2 * i + 1]));
            }
        }
    }
}

/// MAN-529: converts a Kiwi loss in raw (input-rate) pairs to output
/// coordinates at `stream_rate_hz` (MAN-758): returns (output position of
/// raw pair `raw_pos`, output samples for `lost_raw` lost raw pairs, the new
/// carried remainder).
fn lost_frame_mark(
    raw_pos: u64,
    lost_raw: u64,
    rate_in_hz: u64,
    stream_rate_hz: u64,
    output_delay: u64,
    carry: u64,
) -> (u64, u64, u64) {
    let out = u128::from(stream_rate_hz);
    let rate = u128::from(rate_in_hz.max(1));
    let at = u128::from(raw_pos) * out / rate + u128::from(output_delay);
    let t = u128::from(lost_raw) * out + u128::from(carry);
    let sat = |v: u128| u64::try_from(v).unwrap_or(u64::MAX);
    (sat(at), sat(t / rate), sat(t % rate))
}

/// Shared by `connect()`'s handshake loop (before a `KiwiIqSource` exists)
/// and `handle_msg` (after): if `text` carries `audio_rate=`, reply with the
/// `SET AR OK` ack the server requires before it will ever start streaming
/// `SND` frames (see module docs). No-op if `audio_rate=` isn't present.
/// MAN-804: every `audio_rate` is still acknowledged; a receiver that
/// stops reading and floods them makes this send hit [`WRITE_TIMEOUT`],
/// and that error ends the connection, because a partial frame may be on
/// the wire.
fn ack_audio_rate_if_present(socket: &mut WebSocket<DeadlineStream>, text: &str) -> Result<()> {
    if let Some(rate) = parse_kv_f64(text, "audio_rate") {
        let cmd = format!("SET AR OK in={} out={AR_OK_OUT_RATE_HZ}", rate as i64);
        socket
            .send(Message::Text(cmd.into()))
            .context("send SET AR OK")?;
    }
    Ok(())
}

/// The `SET mod=iq` command manta sends to tune the receiver and pin its
/// IQ passband. Split out of `connect`'s command list so the passband it
/// requests can be asserted against `rf_passband_hz()` in a unit test
/// (MAN-86 review) -- a live receiver is otherwise the only way to observe
/// this string.
fn iq_mode_command(center_freq_hz: f64) -> String {
    format!(
        "SET mod=iq low_cut={IQ_LOW_CUT_HZ} high_cut={IQ_HIGH_CUT_HZ} freq={:.3}",
        center_freq_hz / 1000.0
    )
}

/// Parse `key=value` (whitespace-separated `MSG` parameter text) for `key`,
/// returning its value as `f64`. Used for both `sample_rate` (float) and
/// `audio_rate` (integer, but read as float for a single code path).
fn parse_kv_f64(text: &str, key: &str) -> Option<f64> {
    let prefix = format!("{key}=");
    text.split_whitespace()
        .find_map(|kv| kv.strip_prefix(prefix.as_str()))
        .and_then(|v| v.parse().ok())
}

/// One parsed `SND` frame: its sequence number (MAN-128 gap tracking) and
/// raw, un-resampled complex samples.
struct SndFrame {
    seq: u32,
    samples: Vec<Complex32>,
}

/// Parse an SND frame's bytes (after the 3-byte `"SND"` tag). Returns `None`
/// when the frame is shorter than the fixed header (malformed -- MAN-128,
/// mirroring MAN-22's HPSDR malformed-packet counting); a frame exactly as
/// long as the header is valid, with zero samples. Sample values are
/// normalized to roughly [-1, 1] (matching `WavIqSource`'s i16 convention).
/// See module docs for the byte layout.
fn parse_snd_frame(body: &[u8]) -> Option<SndFrame> {
    const HEADER_LEN: usize = 1 + 4 + 2 + 10; // flags + seq + smeter + gps
    if body.len() < HEADER_LEN {
        return None;
    }
    let flags = body[0];
    let seq = u32::from_le_bytes([body[1], body[2], body[3], body[4]]);
    let little_endian = flags & 0x80 != 0;
    let payload = &body[HEADER_LEN..];
    let n_pairs = payload.len() / 4;
    let mut out = Vec::with_capacity(n_pairs);
    for i in 0..n_pairs {
        let off = i * 4;
        let ib = [payload[off], payload[off + 1]];
        let qb = [payload[off + 2], payload[off + 3]];
        let (i_raw, q_raw) = if little_endian {
            (i16::from_le_bytes(ib), i16::from_le_bytes(qb))
        } else {
            (i16::from_be_bytes(ib), i16::from_be_bytes(qb))
        };
        out.push(Complex32::new(
            i_raw as f32 / 32768.0,
            q_raw as f32 / 32768.0,
        ));
    }
    Some(SndFrame { seq, samples: out })
}

/// Tracks the `seq` field across consecutive `SND` frames (MAN-128,
/// generalizing MAN-56's HPSDR gap-stat wiring to KiwiSDR) to detect lost
/// frames. MAN-529: a gap reaches the sample clock too, counted from
/// `skipped` (malformed frames included, as they carry no samples). KiwiSDR's SND `seq` advances by exactly 1 per frame in normal
/// operation (confirmed against kiwirecorder.py's own `Block: %08x` log,
/// `jks-prv/kiwiclient`).
#[derive(Default)]
struct SndSeqTracker {
    last: Option<u32>,
    /// Malformed frames received since the last valid one: they arrived, so
    /// the next `seq` delta must not count them as lost.
    malformed_since_last: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum SeqObservation {
    /// The very first frame seen: nothing to compare against yet.
    Baseline,
    /// `seq` advanced by exactly 1: no loss.
    InOrder,
    /// `seq` advanced by more than 1 (bounded by `MAX_PLAUSIBLE_SEQ_JUMP`):
    /// `skipped` frames are absent from the stream, of which `missing` were
    /// dropped in transit (the rest arrived malformed, so they count as
    /// received but carry no samples). MAN-529: counters use `missing`, the
    /// sample clock uses `skipped`.
    Gap { missing: u32, skipped: u32 },
    /// A duplicate, backward, or implausibly large jump: most likely a
    /// server-side counter reset, not a real loss event. Re-baselines
    /// silently rather than reporting a nonsensical gap.
    Resync,
}

impl SndSeqTracker {
    fn observe(&mut self, seq: u32) -> SeqObservation {
        let observation = match self.last {
            None => SeqObservation::Baseline,
            Some(last) => match seq.wrapping_sub(last) {
                0 => SeqObservation::Resync,
                1 => SeqObservation::InOrder,
                delta if delta <= MAX_PLAUSIBLE_SEQ_JUMP => {
                    let skipped = delta - 1;
                    SeqObservation::Gap {
                        missing: skipped.saturating_sub(self.malformed_since_last),
                        skipped,
                    }
                }
                _ => SeqObservation::Resync,
            },
        };
        self.last = Some(seq);
        self.malformed_since_last = 0;
        observation
    }

    /// Note a malformed frame: its `seq` bytes may be missing or garbage, so
    /// it doesn't move the baseline, but it is excluded from the next delta.
    fn observe_malformed(&mut self) {
        self.malformed_since_last = self.malformed_since_last.saturating_add(1);
    }
}

/// Parse one SND frame's body and account it against `counters`/`tracker`:
/// a malformed (too-short) frame counts as one malformed packet, and a
/// forward `seq` jump counts as one gap event plus its missing-frame count,
/// net of malformed frames received since the previous valid one.
/// Returns the frame's samples and the frames skipped before it (MAN-529:
/// for the sample clock, malformed ones included), or `None` if the frame
/// was malformed.
fn account_snd_frame(
    counters: &InputHealthCounters,
    tracker: &mut SndSeqTracker,
    body: &[u8],
) -> Option<(Vec<Complex32>, u32)> {
    let frame = match parse_snd_frame(body) {
        Some(frame) => frame,
        None => {
            counters.record_malformed();
            tracker.observe_malformed();
            return None;
        }
    };
    let mut skipped_frames = 0;
    if let SeqObservation::Gap { missing, skipped } = tracker.observe(frame.seq) {
        if missing > 0 {
            counters.record_gap();
            counters.record_dropped(missing as u64);
        }
        skipped_frames = skipped;
    }
    Some((frame.samples, skipped_frames))
}

impl IqSource for KiwiIqSource {
    fn sample_rate(&self) -> f64 {
        self.fs
    }

    fn center_freq_hz(&self) -> f64 {
        self.center_freq_hz
    }

    fn health_counters(&self) -> Option<Arc<InputHealthCounters>> {
        Some(self.health.clone())
    }

    fn acquisition_start_offset(&self) -> Duration {
        self.acquisition_start_offset
    }

    /// The receiver's own IQ passband (`IQ_LOW_CUT_HZ`..`IQ_HIGH_CUT_HZ`),
    /// NOT `+/- self.fs / 2` -- `fs` is the stream rate this source
    /// resamples KiwiSDR's ~12 kS/s native stream to (12000 by default,
    /// up to 96000, MAN-758), and carries no signal beyond the 10 kHz the
    /// receiver was asked for.
    /// MAN-86 review: passing `fs` on to `segments_for_passband` had SETT
    /// claiming centre +/-48 kHz of coverage to Aggregator. The bounds are
    /// the requested cuts verbatim rather than a symmetric width, so an
    /// asymmetric `low_cut`/`high_cut` would stay honest here too.
    fn rf_passband_hz(&self) -> (f64, f64) {
        IQ_PASSBAND_HZ
    }

    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // MAN-489 review: the hard bound follows `max_consecutive_timeouts`
        // so a test can shorten it; the soft report must always precede it.
        let hard_after = Duration::from_millis(
            READ_TIMEOUT.as_millis() as u64 * u64::from(self.max_consecutive_timeouts),
        );
        loop {
            let n = self.pending.len().min(buf.len());
            if n > 0 {
                // MAN-529: a read ends at the next lost frame, so a loss
                // report always describes the first sample of its read.
                let n = self.losses.begin_read(n);
                // Safe: `n` is bounded above by `self.pending.len()`, so
                // every one of these `n` pops has an element to take.
                for slot in buf.iter_mut().take(n) {
                    if let Some(s) = self.pending.pop_front() {
                        *slot = s;
                    }
                }
                self.losses.delivered(n);
                return Ok(n);
            }

            // MAN-489: a delivering stream whose usable IQ stopped reports
            // the stop once, inside the 5 s bound, while the connection
            // stays open. Checked at the top of every receive iteration,
            // so ping/MSG/unknown traffic cannot hide the outage; the
            // engine settles each track's last call and reads again.
            if self
                .stall
                .due(self.last_usable_iq, Instant::now(), hard_after)
            {
                self.stall.report();
                return Ok(0);
            }

            // MAN-533: this iteration's active read time, spent from the
            // usable-sample budget unless it produced output.
            let iteration = Instant::now();
            self.send_keepalive_if_due()?;

            // MAN-804: one READ_TIMEOUT slice per call, even mid-frame.
            self.socket
                .get_mut()
                .set_deadline(Some(Instant::now() + READ_TIMEOUT));
            match self.socket.read() {
                Ok(msg) => {
                    self.consecutive_timeouts = 0;
                    self.handle_frame(msg)?;
                }
                Err(tungstenite::Error::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    self.consecutive_timeouts += 1;
                    if self.consecutive_timeouts >= self.max_consecutive_timeouts {
                        // MAN-533 D4: silence is "no usable samples" too.
                        // MAN-804: so is a trickled frame, which is not
                        // silence, hence "no complete frame".
                        return Err(NoUsableSamples::new(format!(
                            "KiwiSDR connection stalled: no complete frame for {} consecutive read timeouts",
                            self.max_consecutive_timeouts
                        ))
                        .into());
                    }
                }
                Err(e) => return Err(e).context("KiwiSDR WebSocket read"),
            }
            self.note_iteration(iteration)?;
        }
    }

    /// MAN-489: consumed once per sample outage; see the private
    /// `StallEpisode` episode state.
    fn take_stalled(&mut self) -> bool {
        self.stall.take()
    }

    /// MAN-529: lost SND frames under 0.5 s of output, after the read that
    /// follows them.
    fn take_missing_samples(&mut self) -> Option<u64> {
        self.losses.take_missing()
    }

    /// MAN-529: lost SND frames of 0.5 s or more of output, after the read
    /// that follows them.
    fn take_discontinuity(&mut self) -> Option<u64> {
        self.losses.take_discontinuity()
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn connect_timeout_text_uses_seconds() {
        assert_eq!(
            connect_timeout("localhost", 8073).to_string(),
            format!(
                "TCP connect to localhost:8073 timed out (DNS resolution or connect exceeded {}s)",
                OVERALL_CONNECT_TIMEOUT.as_secs_f64()
            )
        );
    }

    use super::*;

    #[test]
    fn connect_refused_is_a_clean_error() {
        // Nothing listens on port 1 -- a fast, reliable, always-available
        // "connection refused" path, no real network dependency.
        let result =
            KiwiIqSource::connect("127.0.0.1", 1, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ);
        assert!(result.is_err(), "expected a clean Err, not a panic");
    }

    #[test]
    fn connect_to_a_resolvable_but_refusing_address_fails_within_the_connect_timeout() {
        // MAN-73: exercises the new per-address `connect_timeout` loop. A
        // refused connection returns near-instantly regardless of
        // CONNECT_TIMEOUT, but this guards against a future regression
        // back to an unbounded `TcpStream::connect` -- a black-holed
        // address (not exercised here; needs network control) would hang
        // for the OS's own connect timeout instead of this crate's bound.
        let start = Instant::now();
        let result =
            KiwiIqSource::connect("127.0.0.1", 1, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ);
        assert!(result.is_err(), "expected a clean Err, not a panic");
        assert!(
            start.elapsed() < CONNECT_TIMEOUT,
            "connect must fail within CONNECT_TIMEOUT, took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn overall_connect_window_outlasts_a_black_holed_first_address() {
        // MAN-73 validate finding: a black-holed first address uses its
        // whole CONNECT_TIMEOUT (plus however long resolution took) before
        // the per-address loop moves on. The overall window must still be
        // open when the next, reachable address accepts -- a window of one
        // CONNECT_TIMEOUT expired first, so every reconnect failed forever.
        let outcome = run_with_overall_timeout("kiwi.example", 8073, 0, || {
            std::thread::sleep(CONNECT_TIMEOUT + Duration::from_millis(200));
            Ok("second address")
        });
        assert_eq!(outcome.unwrap(), "second address");
    }

    #[test]
    fn a_still_running_connect_worker_blocks_another_for_the_same_target() {
        // MAN-73, PR #207 review: ReconnectingSource retries forever, so a
        // connect worker that is still running (a hung resolver, here a
        // worker parked on a channel) must not be joined by a new one on
        // every retry. The slot is moved into the worker thread, so it is
        // held the same way after the caller's own window has expired.
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc};

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let first = std::thread::spawn(move || {
            run_with_overall_timeout("kiwi.example", 8074, 0, move || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok("first")
            })
        });
        started_rx.recv().unwrap();

        let ran = Arc::new(AtomicBool::new(false));
        let ran_in_attempt = ran.clone();
        let err = run_with_overall_timeout("kiwi.example", 8074, 0, move || {
            ran_in_attempt.store(true, Ordering::SeqCst);
            Ok("second")
        })
        .expect_err("a second worker for the same target must not start");
        assert!(err.to_string().contains("still running"), "{err:#}");
        assert!(
            !ran.load(Ordering::SeqCst),
            "the second attempt must never run"
        );

        assert_eq!(
            run_with_overall_timeout("kiwi.example", 8075, 0, || Ok("other target")).unwrap(),
            "other target",
            "a stuck target must not block a different one"
        );
        // MAN-310: another stream of a band plan, on the same receiver at
        // another frequency, is a different channel.
        assert_eq!(
            run_with_overall_timeout("kiwi.example", 8074, 1, || Ok("other channel")).unwrap(),
            "other channel",
            "a stuck channel must not block another channel of the same receiver"
        );

        release_tx.send(()).unwrap();
        assert_eq!(first.join().unwrap().unwrap(), "first");
        assert_eq!(
            run_with_overall_timeout("kiwi.example", 8074, 0, || Ok("third")).unwrap(),
            "third",
            "the slot is free again once the earlier worker has finished"
        );
    }

    #[test]
    fn the_advertised_rf_bandwidth_matches_the_passband_actually_requested() {
        // MAN-86 review: `sample_rate()` is the stream rate (12 kS/s by
        // default, up to 96 kS/s, MAN-758), the rate this source resamples
        // TO -- the receiver only ever sends
        // the 10 kHz between low_cut and high_cut, and SETT must advertise
        // that, not the processing rate. Parses the numbers back out of
        // the command string that actually goes on the wire so the two
        // cannot drift apart silently.
        let cmd = iq_mode_command(14_040_000.0);
        assert_eq!(
            cmd, "SET mod=iq low_cut=-5000 high_cut=5000 freq=14040.000",
            "the wire format of SET mod=iq changed"
        );
        let low = parse_kv_f64(&cmd, "low_cut").expect("low_cut in the command");
        let high = parse_kv_f64(&cmd, "high_cut").expect("high_cut in the command");
        assert_eq!(high - low, 10_000.0);
        // The same bounds the trait method reports, derived from the same
        // constants -- asserted through the wire string so a change to the
        // requested passband that forgets the advertised one fails here.
        assert_eq!(
            (f64::from(IQ_LOW_CUT_HZ), f64::from(IQ_HIGH_CUT_HZ)),
            (low, high)
        );
        // MAN-334: and the public const `manta calibrate` plans on.
        assert_eq!(IQ_PASSBAND_HZ, (low, high));
        for rate in STREAM_RATES_HZ {
            assert_ne!(
                high - low,
                f64::from(rate),
                "if these ever coincide this test proves nothing"
            );
        }
    }

    /// Plays a loopback fake receiver that reports `MSG sample_rate=<rate>`
    /// and returns what `connect()` made of it at the default stream rate.
    fn connect_to_a_receiver_reporting(rate: &'static str) -> Result<KiwiIqSource> {
        connect_to_a_receiver_reporting_at(rate, DEFAULT_STREAM_RATE_HZ)
    }

    /// `connect_to_a_receiver_reporting` at an explicit stream rate (MAN-758).
    fn connect_to_a_receiver_reporting_at(
        rate: &'static str,
        stream_rate_hz: u32,
    ) -> Result<KiwiIqSource> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let _ = ws.read(); // SET auth
            let _ = ws.send(Message::binary(
                format!("MSG sample_rate={rate}").into_bytes(),
            ));
            // Swallow the post-handshake SETs until the client hangs up
            // (bounded by the read timeout above).
            while ws.read().is_ok() {}
        });
        let result = KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", stream_rate_hz);
        if let Ok(src) = &result {
            // Drop the socket, so the fake receiver sees EOF and exits.
            let _ = src.socket.get_ref().shutdown(std::net::Shutdown::Both);
        }
        server.join().unwrap();
        result
    }

    /// MAN-600: a receiver that answers the WebSocket upgrade three
    /// streaming read timeouts late (750 ms) still connects. CI run
    /// 49458461907 stopped `manta run` with `Interrupted handshake
    /// (WouldBlock)` when the upgrade reply took longer than 250 ms.
    #[test]
    fn a_receiver_slow_to_answer_the_upgrade_still_connects() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            std::thread::sleep(READ_TIMEOUT * 3);
            let mut ws = tungstenite::accept(stream).unwrap();
            let _ = ws.read(); // SET auth
            let _ = ws.send(Message::binary(b"MSG sample_rate=12000".to_vec()));
            while ws.read().is_ok() {}
        });
        // Mapped to text before the join: an `Err` would otherwise keep
        // the socket open and the fake would wait out its 30 s timeout.
        let result =
            KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ)
                .map(|src| {
                    let _ = src.socket.get_ref().shutdown(std::net::Shutdown::Both);
                })
                .map_err(|e| format!("{e:#}"));
        server.join().unwrap();
        result.unwrap();
    }

    /// MAN-600: the upgrade's longer read timeout is still bounded. A
    /// receiver that accepts the connection and never answers the upgrade
    /// fails `connect` inside the handshake's 10 s budget.
    #[test]
    fn a_receiver_that_never_answers_the_upgrade_fails_within_the_handshake_budget() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            // Read the upgrade request and never answer it, until the
            // client hangs up (or the read timeout above passes).
            let mut buf = [0u8; 1024];
            while matches!(std::io::Read::read(&mut stream, &mut buf), Ok(n) if n > 0) {}
        });
        let started = Instant::now();
        let result =
            KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ)
                .map(|src| {
                    let _ = src.socket.get_ref().shutdown(std::net::Shutdown::Both);
                })
                .map_err(|e| format!("{e:#}"));
        let elapsed = started.elapsed();
        server.join().unwrap();
        let err = match result {
            Ok(()) => panic!("a receiver that never answers the upgrade must not connect"),
            Err(e) => e,
        };
        assert!(err.contains("KiwiSDR WebSocket handshake"), "{err}");
        assert!(
            elapsed < Duration::from_secs(15),
            "connect failed after {elapsed:?}: {err}"
        );
    }

    /// MAN-739: reads an HTTP request head and returns its request path.
    fn read_request_path(stream: &mut std::net::TcpStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match std::io::Read::read(stream, &mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => break,
            }
        }
        let head = String::from_utf8_lossy(&head);
        head.split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string()
    }

    /// MAN-739: a fake that answers every upgrade request with the raw
    /// HTTP response `answer(request_index, own_port, path)` returns, and
    /// records each request's path.
    struct FakeRedirector {
        port: u16,
        paths: Arc<Mutex<Vec<String>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeRedirector {
        fn spawn(answer: impl Fn(usize, u16, &str) -> String + Send + 'static) -> Self {
            use std::io::Write as _;
            use std::sync::atomic::{AtomicBool, Ordering};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let paths = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let thread = {
                let (paths, stop) = (Arc::clone(&paths), Arc::clone(&stop));
                std::thread::spawn(move || {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        let Ok(mut stream) = stream else { continue };
                        stream
                            .set_read_timeout(Some(Duration::from_secs(10)))
                            .unwrap();
                        let path = read_request_path(&mut stream);
                        let index = {
                            let mut seen = paths.lock().unwrap();
                            seen.push(path.clone());
                            seen.len() - 1
                        };
                        let _ = stream.write_all(answer(index, port, &path).as_bytes());
                        // Dropped here: the redirect's connection closes.
                    }
                })
            };
            Self {
                port,
                paths,
                stop,
                thread: Some(thread),
            }
        }

        /// The requests this fake answered, in order.
        fn paths(&self) -> Vec<String> {
            self.paths.lock().unwrap().clone()
        }
    }

    impl Drop for FakeRedirector {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            // Wakes the accept loop so it sees the stop flag.
            let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// MAN-739: `status` with `Location: location`.
    fn redirect_answer(status: &str, location: &str) -> String {
        format!("HTTP/1.1 {status}\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n")
    }

    fn accept_redirected_receiver(
        listener: &std::net::TcpListener,
        timeout: Duration,
    ) -> std::io::Result<TcpStream> {
        use std::io::{Error, ErrorKind};
        listener.set_nonblocking(true)?;
        let deadline = Instant::now() + timeout;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    // BSD/macOS sockets inherit the listener's mode.
                    stream.set_nonblocking(false)?;
                    return Ok(stream);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(Error::new(ErrorKind::TimedOut, "no redirected connection"));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e),
            }
        }
    }

    #[test]
    fn the_fake_redirect_receiver_times_out_without_a_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let err = accept_redirected_receiver(&listener, Duration::ZERO).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    struct RedirectedSession {
        path: String,
        host: String,
        auth: tungstenite::Utf8Bytes,
    }

    /// MAN-739: a fake receiver behind a redirect. It records the upgrade
    /// path, `Host` header and authentication command, and reports
    /// `sample_rate=12000`.
    fn spawn_redirected_receiver() -> (u16, std::thread::JoinHandle<RedirectedSession>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let stream = accept_redirected_receiver(&listener, CONNECT_TIMEOUT).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut seen = (String::new(), String::new());
            let mut ws = tungstenite::accept_hdr(stream, CapturePathAndHost(&mut seen)).unwrap();
            let auth = ws.read().unwrap().into_text().unwrap();
            ws.send(Message::binary(b"MSG sample_rate=12000".to_vec()))
                .unwrap();
            while ws.read().is_ok() {}
            let (path, host) = seen;
            RedirectedSession { path, host, auth }
        });
        (port, server)
    }

    /// MAN-739: records the accepted upgrade's path and `Host` header.
    struct CapturePathAndHost<'a>(&'a mut (String, String));

    impl tungstenite::handshake::server::Callback for CapturePathAndHost<'_> {
        fn on_request(
            self,
            request: &tungstenite::handshake::server::Request,
            response: tungstenite::handshake::server::Response,
        ) -> std::result::Result<
            tungstenite::handshake::server::Response,
            tungstenite::handshake::server::ErrorResponse,
        > {
            let host = request
                .headers()
                .get("Host")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            *self.0 = (request.uri().path().to_owned(), host.to_owned());
            Ok(response)
        }
    }

    /// MAN-739: `connect` to the fake at `port`, mapped to text; a
    /// connected source's socket is shut down so a fake receiver exits.
    fn connect_through(port: u16) -> std::result::Result<(), String> {
        KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ)
            .map(|src| {
                let _ = src.socket.get_ref().shutdown(std::net::Shutdown::Both);
            })
            .map_err(|e| format!("{e:#}"))
    }

    /// MAN-739 AC1: a KiwiSDR proxy host answers the upgrade with a 307 to
    /// the receiver's real port. manta follows it with its own path, the
    /// receiver sees its own `host:port` as `Host`, and the Kiwi
    /// handshake completes.
    #[test]
    fn a_proxy_host_that_redirects_the_upgrade_still_connects() {
        let (receiver_port, receiver) = spawn_redirected_receiver();
        let proxy = FakeRedirector::spawn(move |_, _, path| {
            redirect_answer(
                "307 Temporary Redirect",
                &format!("http://127.0.0.1:{receiver_port}{path}"),
            )
        });
        connect_through(proxy.port).unwrap();
        let RedirectedSession { path, host, .. } = receiver.join().unwrap();
        let proxy_paths = proxy.paths();
        assert_eq!(proxy_paths.len(), 1, "one request to the proxy");
        assert!(proxy_paths[0].ends_with("/SND"), "{proxy_paths:?}");
        assert_eq!(path, proxy_paths[0], "the receiver sees manta's own path");
        assert_eq!(host, format!("127.0.0.1:{receiver_port}"));
    }

    #[test]
    fn path_relative_locations_keep_the_current_hop_and_request_path() {
        let proxy = FakeRedirector::spawn(|index, _, _| {
            let location = ["next/SND", "next", "../next/SND", "?next", "#next", "/next"][index];
            redirect_answer("307 Temporary Redirect", location)
        });
        let err = connect_through(proxy.port).expect_err("the relative redirects form a loop");
        assert!(err.contains("redirected too many times"), "{err}");
        let paths = proxy.paths();
        assert_eq!(paths.len(), 1 + MAX_UPGRADE_REDIRECTS);
        assert!(paths.iter().all(|path| path == &paths[0]), "{paths:?}");
    }

    #[test]
    fn redirects_only_send_the_password_to_the_configured_host() {
        for (target_host, expected_auth) in [
            ("127.0.0.1", "SET auth t=kiwi p=test-password"),
            ("localhost", "SET auth t=kiwi p="),
        ] {
            let (receiver_port, receiver) = spawn_redirected_receiver();
            let proxy = FakeRedirector::spawn(move |_, _, path| {
                redirect_answer(
                    "307 Temporary Redirect",
                    &format!("http://{target_host}:{receiver_port}{path}"),
                )
            });
            let src = KiwiIqSource::connect(
                "127.0.0.1",
                proxy.port,
                14_025_000.0,
                "test-password",
                DEFAULT_STREAM_RATE_HZ,
            )
            .unwrap();
            drop(src);
            assert_eq!(receiver.join().unwrap().auth.as_str(), expected_auth);
        }
    }

    /// MAN-739 AC6: 301, 302 and 308 are followed the same way as 307.
    #[test]
    fn redirects_301_302_and_308_are_followed_like_307() {
        for status in [
            "301 Moved Permanently",
            "302 Found",
            "308 Permanent Redirect",
        ] {
            let (receiver_port, receiver) = spawn_redirected_receiver();
            let proxy = FakeRedirector::spawn(move |_, _, path| {
                redirect_answer(status, &format!("http://127.0.0.1:{receiver_port}{path}"))
            });
            connect_through(proxy.port)
                .unwrap_or_else(|e| panic!("{status} was not followed: {e}"));
            receiver.join().unwrap();
        }
    }

    /// MAN-739 AC3: a host that keeps redirecting stops `connect` after 6
    /// requests (1 initial + 5 followed), naming the configured host and
    /// port.
    #[test]
    fn a_redirect_chain_past_five_hops_fails_naming_the_host() {
        let looping = FakeRedirector::spawn(|_, own_port, path| {
            redirect_answer(
                "307 Temporary Redirect",
                &format!("http://127.0.0.1:{own_port}{path}"),
            )
        });
        let err = connect_through(looping.port).expect_err("a redirect loop must not connect");
        assert!(
            err.contains(&format!("127.0.0.1:{}", looping.port)),
            "{err}"
        );
        assert!(err.contains("redirected too many times"), "{err}");
        assert_eq!(looping.paths().len(), 1 + MAX_UPGRADE_REDIRECTS, "{err}");
    }

    /// MAN-739 AC4: exactly 5 followed redirects, then a real receiver,
    /// still connects: the boundary just below AC3's.
    #[test]
    fn a_redirect_chain_of_exactly_five_hops_still_connects() {
        let (receiver_port, receiver) = spawn_redirected_receiver();
        let chain = FakeRedirector::spawn(move |index, own_port, path| {
            // Requests 0..=3 redirect back to this fake, request 4 (the
            // 5th redirect) to the receiver.
            let next = if index + 1 < MAX_UPGRADE_REDIRECTS {
                own_port
            } else {
                receiver_port
            };
            redirect_answer(
                "307 Temporary Redirect",
                &format!("http://127.0.0.1:{next}{path}"),
            )
        });
        connect_through(chain.port).unwrap();
        receiver.join().unwrap();
        assert_eq!(chain.paths().len(), MAX_UPGRADE_REDIRECTS);
    }

    /// MAN-739 AC5: an `https`/`wss` redirect target is refused with a
    /// named error, and no connection is opened to it.
    #[test]
    fn an_https_redirect_target_is_refused_without_a_second_connection() {
        for scheme in ["https", "wss"] {
            let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            target.set_nonblocking(true).unwrap();
            let target_port = target.local_addr().unwrap().port();
            let proxy = FakeRedirector::spawn(move |_, _, path| {
                redirect_answer(
                    "307 Temporary Redirect",
                    &format!("{scheme}://127.0.0.1:{target_port}{path}"),
                )
            });
            let err = connect_through(proxy.port).expect_err("an https target must not connect");
            assert!(
                err.contains(&format!(
                    "KiwiSDR 127.0.0.1:{} redirected to an https:// address, \
                     which manta cannot follow (no TLS support)",
                    proxy.port
                )),
                "{err}"
            );
            assert!(
                matches!(target.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
                "{scheme}: the redirect target must not be connected to"
            );
        }
    }

    /// MAN-739 AC5: a redirect with no `Location`, or one that does not
    /// parse, fails with a named error instead of a guess.
    #[test]
    fn a_redirect_without_a_usable_location_fails_with_a_named_error() {
        for answer in [
            "HTTP/1.1 307 Temporary Redirect\r\nContent-Length: 0\r\n\r\n".to_string(),
            redirect_answer("307 Temporary Redirect", "http://bad host/SND"),
        ] {
            let proxy = FakeRedirector::spawn(move |_, _, _| answer.clone());
            let err = connect_through(proxy.port).expect_err("no usable Location");
            assert!(
                err.contains(&format!(
                    "KiwiSDR 127.0.0.1:{} redirected (307) without a usable Location",
                    proxy.port
                )),
                "{err}"
            );
            assert_eq!(proxy.paths().len(), 1);
        }
    }

    /// MAN-739 AC6 (D2): a non-redirect failure keeps today's text.
    #[test]
    fn a_non_redirect_status_keeps_the_handshake_error_text() {
        let fake = FakeRedirector::spawn(|_, _, _| {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
        });
        let err = connect_through(fake.port).expect_err("a 404 must not connect");
        assert!(
            err.contains("KiwiSDR WebSocket handshake: HTTP error: 404 Not Found"),
            "{err}"
        );
        assert_eq!(fake.paths().len(), 1, "a 404 is not retried");
    }

    /// MAN-739 D5: only a `Location`'s host and port are used.
    #[test]
    fn redirect_target_reads_only_the_host_and_port() {
        use RedirectTarget::*;
        let here = |loc| redirect_target(Some(loc), "proxy.example", 80);
        assert_eq!(
            here("http://rx.example:8073/1/SND"),
            Follow("rx.example".into(), 8073)
        );
        assert_eq!(here("WS://rx.example/x"), Follow("rx.example".into(), 80));
        assert_eq!(here("http://[::1]:8073/"), Follow("::1".into(), 8073));
        assert_eq!(here("/elsewhere"), Follow("proxy.example".into(), 80));
        assert_eq!(here("HTTPS://rx.example/"), Tls);
        assert_eq!(here("ftp://rx.example/"), Unsupported);
        assert_eq!(here("http://rx.example:99999/"), Unusable);
        assert_eq!(here(""), Unusable);
        assert_eq!(redirect_target(None, "proxy.example", 80), Unusable);
    }

    /// MAN-334/MAN-758: `manta calibrate` plans on the passband before it
    /// connects, and the caller picks the stream rate, so a connected source
    /// must report exactly them, whatever rate the receiver sends.
    #[test]
    fn a_connected_source_reports_its_stream_rate() {
        for stream_rate in STREAM_RATES_HZ {
            for rate in ["12000.000", "20250"] {
                let src = connect_to_a_receiver_reporting_at(rate, stream_rate).unwrap();
                let at = format!("sample_rate={rate} stream_rate={stream_rate}");
                assert_eq!(src.sample_rate(), f64::from(stream_rate), "{at}");
                assert_eq!(src.rf_passband_hz(), IQ_PASSBAND_HZ, "{at}");
                assert_eq!(src.center_freq_hz(), 14_025_000.0, "{at}");
            }
        }
    }

    /// MAN-758: the stream rate is `capture_rate_hz` when the table holds
    /// it, else the lowest table rate at or above the floor.
    #[test]
    fn stream_rate_hz_picks_the_default_capture_rate_or_floor() {
        assert_eq!(stream_rate_hz(None, 0), 12_000);
        assert_eq!(stream_rate_hz(None, 0), DEFAULT_STREAM_RATE_HZ);
        assert_eq!(stream_rate_hz(None, 24_000), 24_000);
        for rate in [12_000u32, 24_000, 48_000, 96_000] {
            assert_eq!(stream_rate_hz(Some(f64::from(rate)), 0), rate);
        }
        assert_eq!(stream_rate_hz(Some(96_000.0), 24_000), 96_000);
        assert_eq!(stream_rate_hz(Some(6_000.0), 0), 12_000);
        assert_eq!(stream_rate_hz(Some(6_000.0), 24_000), 24_000);
        assert_eq!(stream_rate_hz(Some(50_000.0), 0), 12_000);
        assert_eq!(stream_rate_hz(Some(192_000.0), 0), 12_000);
    }

    /// MAN-758: a stream rate outside the table fails before any socket
    /// I/O (port 1 refuses, so a connect attempt would fail differently).
    #[test]
    fn connect_refuses_a_stream_rate_outside_the_table() {
        for rate in [50_000u32, 192_000] {
            let err = match KiwiIqSource::connect("127.0.0.1", 1, 14_025_000.0, "", rate) {
                Ok(_) => panic!("stream rate {rate} must be refused"),
                Err(e) => format!("{e:#}"),
            };
            assert!(err.contains("unsupported KiwiSDR stream rate"), "{err}");
        }
    }

    /// MAN-758: the protocol does not move with the stream rate: the
    /// `SET AR OK` ack still says `out=96000`.
    #[test]
    fn the_audio_rate_ack_keeps_out_96000_at_every_stream_rate() {
        for stream_rate in [12_000u32, 96_000] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let (tx, rx) = std::sync::mpsc::channel::<String>();
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                let _ = ws.read(); // SET auth
                let _ = ws.send(Message::binary(b"MSG audio_rate=12000".to_vec()));
                let _ = ws.send(Message::binary(b"MSG sample_rate=11998.937786".to_vec()));
                while let Ok(msg) = ws.read() {
                    if let Message::Text(t) = msg {
                        let _ = tx.send(t.to_string());
                    }
                }
            });
            let result = KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", stream_rate);
            if let Ok(src) = &result {
                let _ = src.socket.get_ref().shutdown(std::net::Shutdown::Both);
            }
            let result = result.map(|_| ()).map_err(|e| format!("{e:#}"));
            server.join().unwrap();
            result.unwrap();
            let sent: Vec<String> = rx.try_iter().collect();
            assert!(
                sent.iter().any(|t| t == "SET AR OK in=12000 out=96000"),
                "stream_rate={stream_rate}: {sent:?}"
            );
        }
    }

    #[test]
    fn an_implausible_reported_sample_rate_fails_connect_before_the_resampler_is_built() {
        // MAN-758: runs at the default 12 kS/s stream; the receiver-rate
        // bound stays 96000 whatever the stream rate.
        // MAN-275, Codex review round 1: before the range check,
        // `sample_rate=1` sized rubato's buffers at ~12.6 GB and the huge
        // coprime value made the FFT block itself enormous; either one
        // aborted the process on allocation rather than returning an Err.
        for rate in [
            "1",
            "999.4",
            "96000.6",
            "1000000007",
            "1e300",
            "inf",
            "NaN",
            "-12000",
            "0",
        ] {
            let err = match connect_to_a_receiver_reporting(rate) {
                Ok(_) => panic!("sample_rate={rate} must be rejected"),
                Err(e) => e,
            };
            assert!(
                err.to_string().contains("implausible sample_rate"),
                "sample_rate={rate}: {err:#}"
            );
        }
        // Both ends of the range are inclusive.
        for rate in ["1000", "96000"] {
            connect_to_a_receiver_reporting(rate)
                .unwrap_or_else(|e| panic!("sample_rate={rate} must be accepted: {e:#}"));
        }
    }

    #[test]
    fn parses_kv_from_msg_text() {
        assert_eq!(
            parse_kv_f64(" sample_rate=11998.937786", "sample_rate"),
            Some(11998.937786)
        );
        assert_eq!(
            parse_kv_f64(" audio_init=0 audio_rate=12000", "audio_rate"),
            Some(12000.0)
        );
        assert_eq!(parse_kv_f64(" badp=0", "sample_rate"), None);
    }

    #[test]
    fn parses_snd_frame_be_and_le() {
        // 1 byte flags + 4 byte seq (LE) + 2 byte smeter (BE) + 10 byte gps
        // + 2 complex pairs (BE by default).
        let mut body = vec![0u8; 17];
        body[0] = 0x08; // stereo, big-endian
        body[1..5].copy_from_slice(&42u32.to_le_bytes()); // seq
        body.extend_from_slice(&1000i16.to_be_bytes()); // I0
        body.extend_from_slice(&(-2000i16).to_be_bytes()); // Q0
        body.extend_from_slice(&32767i16.to_be_bytes()); // I1
        body.extend_from_slice(&(-32768i16).to_be_bytes()); // Q1
        let frame = parse_snd_frame(&body).expect("valid frame");
        assert_eq!(frame.seq, 42);
        let samples = frame.samples;
        assert_eq!(samples.len(), 2);
        assert!((samples[0].re - 1000.0 / 32768.0).abs() < 1e-6);
        assert!((samples[0].im - (-2000.0 / 32768.0)).abs() < 1e-6);
        assert!((samples[1].re - 1.0).abs() < 1e-3);
        assert!((samples[1].im - (-1.0)).abs() < 1e-6);

        // Same payload bytes, little-endian flag set: values decode differently.
        let mut le_body = body.clone();
        le_body[0] = 0x08 | 0x80;
        let le_samples = parse_snd_frame(&le_body).expect("valid frame").samples;
        assert_eq!(le_samples.len(), 2);
        assert_ne!(le_samples[0].re, samples[0].re);
    }

    #[test]
    fn frame_shorter_than_header_is_malformed() {
        assert!(parse_snd_frame(&[0u8; 10]).is_none());
    }

    /// One usable SND frame: `"SND"` + flags + 4-byte LE seq + 2-byte BE
    /// S-meter + 10-byte GPS + `n` interleaved BE I/Q pairs (the layout
    /// `parses_snd_frame_be_and_le` pins).
    fn snd_frame(seq: u32, n: u16) -> Message {
        let mut body = vec![0u8; 17];
        body[0] = 0x08; // stereo, big-endian
        body[1..5].copy_from_slice(&seq.to_le_bytes());
        for _ in 0..n {
            body.extend_from_slice(&1000i16.to_be_bytes());
            body.extend_from_slice(&(-1000i16).to_be_bytes());
        }
        let mut frame = b"SND".to_vec();
        frame.extend_from_slice(&body);
        Message::binary(frame)
    }

    /// What the fake receiver should put on the wire next.
    #[derive(Clone, Copy)]
    enum FakeOp {
        Samples(u32),
        Ping,
        /// MAN-533: a binary frame with an unknown tag.
        Unknown,
        /// MAN-533: a WebSocket text frame.
        Text,
        /// MAN-533: an `MSG` frame with a key manta ignores.
        UnknownMsg,
        /// MAN-533: an `SND` frame carrying a single I/Q pair.
        Trickle(u32),
        /// MAN-529: a 512-pair `SND` frame, zero but for an optional unit
        /// pulse at pair 256.
        Frame {
            seq: u32,
            pulse: bool,
        },
        /// MAN-529: a malformed (shorter than its header) `SND` frame.
        Malformed,
    }

    fn fake_frame(op: FakeOp) -> Message {
        match op {
            FakeOp::Samples(seq) => snd_frame(seq, 512),
            FakeOp::Ping => Message::Ping(Vec::new().into()),
            FakeOp::Unknown => Message::binary(b"XYZ\x00\x01\x02\x03".to_vec()),
            FakeOp::Text => Message::Text("hello".to_string().into()),
            FakeOp::UnknownMsg => Message::binary(b"MSG load_cfg=0".to_vec()),
            FakeOp::Trickle(seq) => snd_frame(seq, 1),
            FakeOp::Frame { seq, pulse } => pulse_frame(seq, pulse),
            FakeOp::Malformed => Message::binary(b"SND\x08\x00\x00\x00".to_vec()),
        }
    }

    /// MAN-529: a 512-pair SND frame, zero but for an optional pulse of
    /// amplitude 0.5 at pair 256 (I only).
    fn pulse_frame(seq: u32, pulse: bool) -> Message {
        let mut body = vec![0u8; 17];
        body[0] = 0x08; // stereo, big-endian
        body[1..5].copy_from_slice(&seq.to_le_bytes());
        for i in 0..512 {
            let re: i16 = if pulse && i == 256 { 16_384 } else { 0 };
            body.extend_from_slice(&re.to_be_bytes());
            body.extend_from_slice(&0i16.to_be_bytes());
        }
        let mut frame = b"SND".to_vec();
        frame.extend_from_slice(&body);
        Message::binary(frame)
    }

    /// MAN-533: a fake Kiwi that serves `FakeOp`s from a channel after the
    /// handshake; a closed channel or a failed send ends the session.
    fn scripted_kiwi() -> (
        KiwiIqSource,
        std::sync::mpsc::Sender<FakeOp>,
        std::thread::JoinHandle<()>,
    ) {
        scripted_kiwi_at("12000", DEFAULT_STREAM_RATE_HZ)
    }

    /// `scripted_kiwi` with the receiver reporting `sample_rate=<rate>`,
    /// resampled to `stream_rate_hz` (MAN-758).
    fn scripted_kiwi_at(
        rate: &'static str,
        stream_rate_hz: u32,
    ) -> (
        KiwiIqSource,
        std::sync::mpsc::Sender<FakeOp>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<FakeOp>();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let _ = ws.read(); // SET auth
            let _ = ws.send(Message::binary(
                format!("MSG sample_rate={rate}").into_bytes(),
            ));
            for op in rx {
                if ws.send(fake_frame(op)).is_err() {
                    break;
                }
            }
        });
        let src =
            KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", stream_rate_hz).unwrap();
        (src, tx, server)
    }

    /// MAN-533: feed `op(i)` every `every` until the session ends or
    /// `stop` is set.
    fn feed(
        tx: std::sync::mpsc::Sender<FakeOp>,
        every: Duration,
        stop: Arc<std::sync::atomic::AtomicBool>,
        op: impl Fn(u32) -> FakeOp + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let mut i = 0u32;
            let mut next = Instant::now();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if tx.send(op(i)).is_err() {
                    break;
                }
                i += 1;
                // Keep the simulated sample rate independent of time spent
                // sending and scheduler oversleep. A delayed wake catches up
                // instead of adding its delay to every subsequent frame.
                next += every;
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        })
    }

    /// MAN-533 scenario 1 at unit level: a stream of `op` frames every
    /// 200 ms, none of which yields a usable sample, ends `read` with
    /// `NoUsableSamples` once the (shortened, 2 s) budget is spent.
    fn assert_useless_stream_ends_in_no_usable_samples(
        op: impl Fn(u32) -> FakeOp + Send + 'static,
    ) {
        let (mut src, tx, server) = scripted_kiwi();
        src.usable = UsableSampleBudget::new(Duration::from_secs(2));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let feeder = feed(tx, Duration::from_millis(200), stop.clone(), op);
        let mut buf = vec![Complex32::default(); 1024];
        let started = Instant::now();
        let err = src.read(&mut buf).unwrap_err();
        let took = started.elapsed();
        assert!(crate::is_no_usable_samples(&err), "{err:#}");
        assert!(err.to_string().contains("no usable samples"), "{err:#}");
        assert!(
            took >= Duration::from_secs(2) && took < Duration::from_secs(3),
            "took {took:?}"
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(src);
        feeder.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn unknown_tag_frames_end_in_no_usable_samples_within_the_window() {
        assert_useless_stream_ends_in_no_usable_samples(|_| FakeOp::Unknown);
    }

    #[test]
    fn unknown_msg_keys_end_in_no_usable_samples_within_the_window() {
        assert_useless_stream_ends_in_no_usable_samples(|_| FakeOp::UnknownMsg);
    }

    #[test]
    fn pings_alone_end_in_no_usable_samples_within_the_window() {
        assert_useless_stream_ends_in_no_usable_samples(|_| FakeOp::Ping);
    }

    #[test]
    fn a_one_sample_snd_trickle_ends_in_no_usable_samples_within_the_window() {
        assert_useless_stream_ends_in_no_usable_samples(FakeOp::Trickle);
    }

    /// MAN-533 D2: a one-sample trickle after real delivery no longer
    /// re-arms the soft stall forever: the outage reports once, then the
    /// budget ends the connection.
    #[test]
    fn a_trickle_after_delivery_reports_the_soft_stall_then_fails() {
        let (mut src, tx, server) = scripted_kiwi();
        src.stall = StallEpisode::new(Duration::from_millis(250));
        src.usable = UsableSampleBudget::new(Duration::from_secs(2));
        for seq in 0..40 {
            tx.send(FakeOp::Samples(seq)).unwrap();
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let feeder = feed(tx, Duration::from_millis(200), stop.clone(), |i| {
            FakeOp::Trickle(40 + i)
        });
        let mut buf = vec![Complex32::default(); 1024];
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "the soft stall never reported");
            if src.read(&mut buf).unwrap() == 0 {
                break;
            }
        }
        assert!(src.take_stalled());
        let err = src.read(&mut buf).unwrap_err();
        assert!(crate::is_no_usable_samples(&err), "{err:#}");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(src);
        feeder.join().unwrap();
        server.join().unwrap();
    }

    /// MAN-533 scenario 3 / D7: each unknown-tag binary frame and each
    /// text frame counts one malformed packet; unknown `MSG` keys and
    /// pings do not, and none touches the SND sequence accounting.
    #[test]
    fn each_unknown_tag_and_text_frame_counts_one_malformed_packet() {
        let (mut src, tx, server) = scripted_kiwi();
        src.max_consecutive_timeouts = 8;
        let script = [FakeOp::Unknown; 5]
            .into_iter()
            .chain([FakeOp::Text; 3])
            .chain([FakeOp::UnknownMsg; 2])
            .chain([FakeOp::Ping; 2]);
        for op in script {
            tx.send(op).unwrap();
        }
        let mut buf = vec![Complex32::default(); 1024];
        let err = src.read(&mut buf).unwrap_err();
        assert!(crate::is_no_usable_samples(&err), "{err:#}");
        let health = src.health_counters().unwrap();
        assert_eq!(health.malformed_packets(), 8);
        assert_eq!(health.gaps_detected(), 0);
        assert_eq!(health.dropped_packets(), 0);
        drop(tx);
        drop(src);
        server.join().unwrap();
    }

    /// MAN-533 D7: an unknown frame between two SND frames does not hide
    /// a real sequence gap.
    #[test]
    fn an_unknown_tag_frame_does_not_hide_a_seq_gap() {
        // MAN-758: pinned at the 96 kS/s stream its numbers were taken at.
        let (mut src, tx, server) = scripted_kiwi_at("12000", 96_000);
        tx.send(FakeOp::Samples(0)).unwrap();
        tx.send(FakeOp::Unknown).unwrap();
        for seq in 2..42 {
            tx.send(FakeOp::Samples(seq)).unwrap();
        }
        let mut buf = vec![Complex32::default(); 1024];
        assert!(src.read(&mut buf).unwrap() > 0);
        let health = src.health_counters().unwrap();
        assert_eq!(health.gaps_detected(), 1);
        assert_eq!(health.dropped_packets(), 1);
        assert_eq!(health.malformed_packets(), 1);
        // MAN-529: the lost frame (512 pairs at 12000 Hz) also reaches the
        // sample clock, once, after the read that starts past it.
        let mut reports = Vec::new();
        let mut delivered = 0usize;
        while delivered < 20_000 {
            let n = src.read(&mut buf).unwrap();
            if let Some(k) = src.take_missing_samples() {
                reports.push(k);
            }
            assert_eq!(src.take_discontinuity(), None);
            delivered += n;
        }
        assert_eq!(reports, vec![4_096]);
        // MAN-634: the same count in lost_samples.
        assert_eq!(health.lost_samples(), 4_096);
        drop(tx);
        drop(src);
        server.join().unwrap();
    }

    /// MAN-529: what one scripted gapped stream delivered.
    struct LossRun {
        /// Every read: (index of its first output sample, length).
        reads: Vec<(u64, usize)>,
        /// Every loss report: (first index of the read that carried it,
        /// `take_missing_samples`, `take_discontinuity`).
        reports: Vec<(u64, Option<u64>, Option<u64>)>,
        /// Power-weighted centroid of the output inside each requested
        /// window, in this stream's output coordinates.
        centroids: Vec<f64>,
        output_delay: u64,
    }

    impl LossRun {
        /// The output position `p` has on the gap-free clock: `p` plus
        /// every loss reported at or before it.
        fn clock(&self, p: f64) -> f64 {
            let lost: u64 = self
                .reports
                .iter()
                .filter(|(at, _, _)| (*at as f64) <= p)
                .map(|(_, m, d)| m.unwrap_or(0) + d.unwrap_or(0))
                .sum();
            p + lost as f64
        }

        fn assert_no_read_straddles(&self, at: u64) {
            for &(start, len) in &self.reads {
                assert!(
                    !(start < at && start + len as u64 > at),
                    "read [{start}, {}) straddles the loss at {at}",
                    start + len as u64
                );
            }
        }

        fn report_values(&self) -> Vec<(Option<u64>, Option<u64>)> {
            self.reports.iter().map(|r| (r.1, r.2)).collect()
        }
    }

    /// MAN-529: streams SND frames `0..frames` at `rate`, omitting the `seq`
    /// values in `skip` (and sending `Malformed` in place of those in
    /// `malformed`), with a pulse in each frame of `pulses`. Reads until the
    /// (shortened, 1.5 s) soft stall's first `Ok(0)`, measuring the centroid
    /// inside each `windows` entry (centre, half-width) of output indices.
    fn run_lossy_kiwi(
        rate: &'static str,
        stream_rate_hz: u32,
        frames: u32,
        skip: &[u32],
        malformed: &[u32],
        pulses: &[u32],
        windows: &[(u64, u64)],
    ) -> LossRun {
        let (mut src, tx, server) = scripted_kiwi_at(rate, stream_rate_hz);
        // Every frame is queued up front, so the first soft stall is the
        // end of the stream. 1.5 s leaves room for a loaded CI scheduler
        // (the hard bound is 10 s).
        src.stall = StallEpisode::new(Duration::from_millis(1_500));
        for seq in 0..frames {
            if malformed.contains(&seq) {
                tx.send(FakeOp::Malformed).unwrap();
            } else if !skip.contains(&seq) {
                let pulse = pulses.contains(&seq);
                tx.send(FakeOp::Frame { seq, pulse }).unwrap();
            }
        }
        let mut run = LossRun {
            reads: Vec::new(),
            reports: Vec::new(),
            centroids: Vec::new(),
            output_delay: src.output_delay,
        };
        let mut sums = vec![(0f64, 0f64); windows.len()];
        let mut buf = vec![Complex32::default(); 4096];
        let mut delivered = 0u64;
        loop {
            let n = src.read(&mut buf).expect("read");
            if n == 0 {
                break;
            }
            let (m, d) = (src.take_missing_samples(), src.take_discontinuity());
            if m.is_some() || d.is_some() {
                run.reports.push((delivered, m, d));
            }
            run.reads.push((delivered, n));
            for (w, &(centre, half)) in windows.iter().enumerate() {
                let (lo, hi) = (centre.saturating_sub(half), centre + half);
                if delivered + n as u64 <= lo || delivered > hi {
                    continue;
                }
                for (i, x) in buf[..n].iter().enumerate() {
                    let pos = delivered + i as u64;
                    if (lo..=hi).contains(&pos) {
                        let p = f64::from(x.norm_sqr());
                        sums[w].0 += pos as f64 * p;
                        sums[w].1 += p;
                    }
                }
            }
            delivered += n as u64;
        }
        run.centroids = sums
            .iter()
            .map(|&(m, p)| if p > 0.0 { m / p } else { f64::NAN })
            .collect();
        drop(tx);
        drop(src);
        server.join().unwrap();
        run
    }

    /// Output index of raw pair `g` at `rate` Hz with `delay`, per D5, on
    /// the 96 kS/s stream these MAN-529 tests were written for.
    fn out_pos(g: u64, rate: u64, delay: u64) -> f64 {
        out_pos_at(g, rate, delay, 96_000)
    }

    /// `out_pos` on a `stream` S/s stream (MAN-758).
    fn out_pos_at(g: u64, rate: u64, delay: u64, stream: u64) -> f64 {
        (g * stream / rate + delay) as f64
    }

    /// The raw index of frame `f`'s pulse after `lost` frames before it.
    fn pulse_raw(f: u64, lost: u64) -> u64 {
        (f - lost) * 512 + 256
    }

    /// MAN-529 scenario 1 at driver level, at 12000 Hz (ratio exactly 8).
    #[test]
    fn three_lost_frames_at_12000_hz_report_12288_samples_at_the_gap() {
        let delay = 1_024;
        let gapped = out_pos(pulse_raw(60, 3), 12_000, delay) as u64;
        let run = run_lossy_kiwi(
            "12000",
            96_000,
            130,
            &[40, 41, 42],
            &[],
            &[20, 60],
            &[(gapped, 2_048)],
        );
        assert_eq!(run.output_delay, delay);
        assert_eq!(run.reports.len(), 1, "{:?}", run.reports);
        let (at, m, d) = run.reports[0];
        assert_eq!((m, d), (Some(12_288), None));
        assert!(at.abs_diff(40 * 512 * 8 + 1_024) <= 8, "carried at {at}");
        run.assert_no_read_straddles(at);
        let clean = out_pos(pulse_raw(60, 0), 12_000, delay);
        assert_eq!(clean, 248_832.0);
        let clocked = run.clock(run.centroids[0]);
        assert!((clocked - clean).abs() <= 4.0, "{clocked} vs {clean}");
    }

    /// The same at a fractional ratio (11999 Hz): 1,536 raw pairs are
    /// 12,289.02 output samples.
    #[test]
    fn three_lost_frames_at_11999_hz_report_12289_samples() {
        let delay = 48_000;
        let gapped = out_pos(pulse_raw(60, 3), 11_999, delay) as u64;
        let run = run_lossy_kiwi(
            "11999",
            96_000,
            130,
            &[40, 41, 42],
            &[],
            &[20, 60],
            &[(gapped, 2_048)],
        );
        assert_eq!(run.output_delay, delay);
        assert_eq!(run.reports.len(), 1, "{:?}", run.reports);
        let (at, m, d) = run.reports[0];
        assert_eq!((m, d), (Some(12_289), None));
        assert!(at.abs_diff(211_849) <= 9, "carried at {at}");
        run.assert_no_read_straddles(at);
        let clean = out_pos(pulse_raw(60, 0), 11_999, delay);
        let clocked = run.clock(run.centroids[0]);
        assert!((clocked - clean).abs() <= 9.0, "{clocked} vs {clean}");
    }

    /// Ticket scenario 1 at sample level: a pulse 60 s after a three-frame
    /// gap sits on the gap-free clock.
    #[test]
    fn a_spot_60_s_after_a_gap_keeps_the_gap_free_clock() {
        let delay = 1_024;
        // Frame 1450's pulse is 722,176 raw pairs (60.2 s) after the gap.
        let gapped = out_pos(pulse_raw(1_450, 3), 12_000, delay) as u64;
        let run = run_lossy_kiwi(
            "12000",
            96_000,
            1_490,
            &[40, 41, 42],
            &[],
            &[1_450],
            &[(gapped, 2_048)],
        );
        assert_eq!(run.report_values(), vec![(Some(12_288), None)]);
        let clean = out_pos(pulse_raw(1_450, 0), 12_000, delay);
        assert!(clean - (40.0 * 512.0 * 8.0 + 1_024.0) >= 60.0 * 96_000.0);
        let clocked = run.clock(run.centroids[0]);
        assert!((clocked - clean).abs() <= 4.0, "{clocked} vs {clean}");
    }

    /// MAN-305 D10's split at 0.5 s (48,000 output samples): 11 frames
    /// (45,056) splice, 12 (49,152) start a new segment.
    #[test]
    fn eleven_lost_frames_splice_and_twelve_start_a_new_segment() {
        let eleven: Vec<u32> = (40..51).collect();
        let run = run_lossy_kiwi("12000", 96_000, 90, &eleven, &[], &[], &[]);
        assert_eq!(run.report_values(), vec![(Some(45_056), None)]);

        let twelve: Vec<u32> = (40..52).collect();
        let run = run_lossy_kiwi("12000", 96_000, 90, &twelve, &[], &[], &[]);
        assert_eq!(run.report_values(), vec![(None, Some(49_152))]);
    }

    /// MAN-758: the same split on the default 12 kS/s stream, where 0.5 s
    /// is 6,000 samples: 11 frames (5,632) splice, 12 (6,144) start a new
    /// segment.
    #[test]
    fn eleven_lost_frames_splice_and_twelve_start_a_new_segment_at_12000() {
        let eleven: Vec<u32> = (40..51).collect();
        let run = run_lossy_kiwi("12000", 12_000, 90, &eleven, &[], &[], &[]);
        assert_eq!(run.report_values(), vec![(Some(5_632), None)]);

        let twelve: Vec<u32> = (40..52).collect();
        let run = run_lossy_kiwi("12000", 12_000, 90, &twelve, &[], &[], &[]);
        assert_eq!(run.report_values(), vec![(None, Some(6_144))]);
    }

    /// MAN-758: the 11999 Hz scenario on the default 12 kS/s stream: the
    /// delay is 0.5 s (6,000 samples) and 1,536 raw pairs are 1,536.13
    /// output samples, reported at frame 40's output position.
    #[test]
    fn three_lost_frames_at_11999_hz_report_1536_samples_at_12000() {
        let delay = 6_000;
        let gapped = out_pos_at(pulse_raw(60, 3), 11_999, delay, 12_000) as u64;
        let run = run_lossy_kiwi(
            "11999",
            12_000,
            130,
            &[40, 41, 42],
            &[],
            &[20, 60],
            &[(gapped, 256)],
        );
        assert_eq!(run.output_delay, delay);
        assert_eq!(run.reports.len(), 1, "{:?}", run.reports);
        let (at, m, d) = run.reports[0];
        assert_eq!((m, d), (Some(1_536), None));
        let expected_at = out_pos_at(40 * 512, 11_999, delay, 12_000) as u64;
        assert!(
            at.abs_diff(expected_at) <= 2,
            "carried at {at}, expected {expected_at}"
        );
        run.assert_no_read_straddles(at);
        let clean = out_pos_at(pulse_raw(60, 0), 11_999, delay, 12_000);
        let clocked = run.clock(run.centroids[0]);
        assert!((clocked - clean).abs() <= 2.0, "{clocked} vs {clean}");
    }

    /// At 11999 Hz one frame is 4,096.34 output samples: the carried
    /// remainder makes three one-frame gaps sum to the three-frame span.
    #[test]
    fn small_gaps_sum_to_one_large_gap_at_a_fractional_rate() {
        let run = run_lossy_kiwi("11999", 96_000, 110, &[30, 50, 70], &[], &[], &[]);
        assert_eq!(
            run.report_values(),
            vec![
                (Some(4_096), None),
                (Some(4_096), None),
                (Some(4_097), None)
            ]
        );
        assert_eq!(3 * 512 * 96_000 / 11_999, 12_289);
    }

    /// D4 through the driver: a malformed frame in the gap carries no
    /// samples, so it moves the clock like a lost one.
    #[test]
    fn a_malformed_frame_in_a_gap_moves_the_clock_by_its_frame() {
        let run = run_lossy_kiwi("12000", 96_000, 80, &[41, 42], &[40], &[], &[]);
        assert_eq!(run.report_values(), vec![(Some(12_288), None)]);
    }

    /// MAN-533 D1: time a consumer spends away from `read` is not spent
    /// from the budget.
    #[test]
    fn a_parked_consumer_does_not_spend_the_usable_sample_budget() {
        let (mut src, tx, server) = scripted_kiwi();
        src.usable = UsableSampleBudget::new(Duration::from_secs(1));
        for seq in 0..40 {
            tx.send(FakeOp::Samples(seq)).unwrap();
        }
        std::thread::sleep(Duration::from_secs(2));
        let mut buf = vec![Complex32::default(); 1024];
        assert!(src.read(&mut buf).unwrap() > 0);
        drop(tx);
        drop(src);
        server.join().unwrap();
    }

    /// MAN-533: a real-time stream with interleaved chaff never spends the
    /// budget, and every chaff frame is counted.
    #[test]
    fn valid_frames_with_interleaved_chaff_never_spend_the_budget() {
        let (mut src, tx, server) = scripted_kiwi();
        src.usable = UsableSampleBudget::new(Duration::from_secs(2));
        // 512 samples at 12 kHz is ~43 ms; every 8th op of the first 96
        // (4 s) is chaff, then plain SND frames until stopped.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let feeder = feed(tx, Duration::from_millis(43), stop.clone(), |i| {
            if i < 96 && i % 8 == 7 {
                FakeOp::Unknown
            } else {
                FakeOp::Samples(i)
            }
        });
        let mut buf = vec![Complex32::default(); 1024];
        let health = src.health_counters().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while health.malformed_packets() < 12 {
            assert!(Instant::now() < deadline, "chaff not all read");
            src.read(&mut buf)
                .expect("a delivering stream must not fail");
        }
        assert_eq!(health.malformed_packets(), 12);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(src);
        feeder.join().unwrap();
        server.join().unwrap();
    }

    /// MAN-489: a delivering Kiwi stream that stops sending IQ while the
    /// WebSocket stays alive (pings keep arriving) reports the stop once
    /// inside the 5 s bound, resumes on the same socket, and reports a
    /// second stop the same way. Before this ticket, ping/MSG traffic
    /// reset the consecutive-timeout counter forever, so the stop never
    /// surfaced at any latency.
    #[test]
    fn a_ping_fed_iq_outage_reports_a_stall_once_and_resumes() {
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel::<FakeOp>();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let _ = ws.read(); // SET auth
            let _ = ws.send(Message::binary("MSG sample_rate=12000".as_bytes().to_vec()));
            // Serve the script; a closed channel ends the session.
            for op in rx {
                let frame = fake_frame(op);
                if ws.send(frame).is_err() {
                    break;
                }
            }
        });
        let mut src =
            KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ)
                .unwrap();
        // Shorten only the soft deadline (the production hard bound stays
        // at ~10 s of no frames at all, which the pings outrun).
        src.stall = StallEpisode::new(Duration::from_millis(250));
        let pinger = tx.clone();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = Arc::clone(&done);
        let pings = std::thread::spawn(move || {
            while !finished.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = pinger.send(FakeOp::Ping);
                std::thread::sleep(Duration::from_millis(25));
            }
        });
        let mut buf = vec![Complex32::default(); 1024];
        // Enough frames to fill one resampler chunk and deliver, then
        // drain every pending sample until the outage surfaces: the last
        // read blocks on pings only and returns the report.
        fn drain_until_report(src: &mut KiwiIqSource, buf: &mut [Complex32]) -> usize {
            let mut total = 0usize;
            loop {
                let n = src.read(buf).unwrap();
                if n == 0 {
                    return total;
                }
                total += n;
            }
        }
        for seq in 0..40 {
            tx.send(FakeOp::Samples(seq)).unwrap();
        }
        let started = Instant::now();
        let delivered = drain_until_report(&mut src, &mut buf);
        assert!(delivered > 0, "the frames must deliver samples");
        let reported = started.elapsed();
        assert!(
            reported >= Duration::from_millis(250) && reported < Duration::from_secs(5),
            "report due at the soft deadline, got {reported:?}"
        );
        assert!(src.take_stalled());
        assert!(!src.take_stalled());
        // Resume on the same socket: a fresh delivery outruns the pings.
        for seq in 40..80 {
            tx.send(FakeOp::Samples(seq)).unwrap();
        }
        assert!(src.read(&mut buf).unwrap() > 0);
        assert!(!src.take_stalled());
        // A second outage reports again (the resume burst leaves samples
        // queued; draining them ends in the second report).
        assert!(drain_until_report(&mut src, &mut buf) > 0);
        assert!(src.take_stalled());
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        pings.join().unwrap();
        drop(tx);
        server.join().unwrap();
    }

    /// MAN-489 review: a permanently silent connection keeps its original
    /// hard budget across the soft report -- the soft `Ok(0)` return must
    /// not restart the consecutive-timeout count, or a dead peer would
    /// wait the soft interval plus a whole fresh hard bound (about
    /// 4.5 s + 10 s in production) before `read()` errors.
    #[test]
    fn a_silent_connection_keeps_its_hard_budget_across_the_soft_report() {
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel::<FakeOp>();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let _ = ws.read(); // SET auth
            let _ = ws.send(Message::binary("MSG sample_rate=12000".as_bytes().to_vec()));
            // Serve the script; a closed channel ends the session.
            for op in rx {
                let frame = fake_frame(op);
                if ws.send(frame).is_err() {
                    break;
                }
            }
        });
        let mut src =
            KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ)
                .unwrap();
        // Shorten both bounds: the soft deadline to 1 s, the hard budget
        // to 8 x 250 ms = 2 s. A regression that restarts the count after
        // the soft return waits 1 s + a whole 2 s budget; the preserved
        // budget errors by about 2 s from the last delivery.
        src.stall = StallEpisode::new(Duration::from_secs(1));
        src.max_consecutive_timeouts = 8;
        let mut buf = vec![Complex32::default(); 1024];
        for seq in 0..40 {
            tx.send(FakeOp::Samples(seq)).unwrap();
        }
        // Deliver every queued sample until the outage surfaces: the last
        // read times out on a silent socket and returns the report.
        let started = Instant::now();
        loop {
            if src.read(&mut buf).unwrap() == 0 {
                break;
            }
        }
        assert!(src.take_stalled());
        // The outage is permanent: the hard error must arrive within the
        // ORIGINAL budget, not soft + a restarted budget.
        let err = src.read(&mut buf).unwrap_err();
        let total = started.elapsed();
        // MAN-533 D4: silence carries the shared type; MAN-804 reworded it.
        assert!(crate::is_no_usable_samples(&err), "{err:#}");
        let err = err.to_string();
        assert!(
            err.contains("no complete frame for 8 consecutive read timeouts"),
            "{err}"
        );
        assert!(
            total < Duration::from_millis(2_600),
            "hard budget must not restart after the soft report, took {total:?}"
        );
        drop(tx);
        server.join().unwrap();
    }

    /// MAN-489 phase 5: at production durations the report lands inside
    /// the ticket's 5 s bound. No shortened knob: the episode runs with
    /// the real `SOFT_STALL_AFTER` and the real poll cadence.
    #[test]
    fn a_stopped_stream_reports_within_the_production_five_second_bound() {
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel::<FakeOp>();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let _ = ws.read(); // SET auth
            let _ = ws.send(Message::binary("MSG sample_rate=12000".as_bytes().to_vec()));
            for op in rx {
                let frame = fake_frame(op);
                if ws.send(frame).is_err() {
                    break;
                }
            }
        });
        let mut src =
            KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ)
                .unwrap();
        let mut buf = vec![Complex32::default(); 1024];
        for seq in 0..40 {
            tx.send(FakeOp::Samples(seq)).unwrap();
        }
        let started = Instant::now();
        loop {
            if src.read(&mut buf).unwrap() == 0 {
                break;
            }
        }
        let reported = started.elapsed();
        assert!(reported < Duration::from_secs(5), "{reported:?}");
        assert!(src.take_stalled());
        drop(tx);
        server.join().unwrap();
    }

    #[test]
    fn header_only_frame_is_valid_with_zero_samples() {
        let mut body = vec![0u8; 17];
        body[1..5].copy_from_slice(&7u32.to_le_bytes());
        let frame = parse_snd_frame(&body).expect("header-only frame is valid");
        assert_eq!(frame.seq, 7);
        assert!(frame.samples.is_empty());
    }

    #[test]
    fn seq_tracker_first_frame_sets_baseline_without_loss() {
        let mut t = SndSeqTracker::default();
        assert_eq!(t.observe(7), SeqObservation::Baseline);
    }

    #[test]
    fn seq_tracker_consecutive_frames_report_no_gap() {
        let mut t = SndSeqTracker::default();
        t.observe(7);
        assert_eq!(t.observe(8), SeqObservation::InOrder);
        assert_eq!(t.observe(9), SeqObservation::InOrder);
    }

    #[test]
    fn seq_tracker_forward_jump_reports_one_gap_and_missing_frames() {
        let mut t = SndSeqTracker::default();
        t.observe(7);
        assert_eq!(
            t.observe(11),
            SeqObservation::Gap {
                missing: 3,
                skipped: 3
            }
        );
    }

    #[test]
    fn seq_tracker_wraps_at_u32_max() {
        let mut t = SndSeqTracker::default();
        t.observe(u32::MAX);
        assert_eq!(t.observe(0), SeqObservation::InOrder);

        let mut t2 = SndSeqTracker::default();
        t2.observe(u32::MAX);
        assert_eq!(
            t2.observe(2),
            SeqObservation::Gap {
                missing: 2,
                skipped: 2
            }
        );
    }

    #[test]
    fn seq_tracker_duplicate_or_backward_rebaselines_without_counting() {
        let mut t = SndSeqTracker::default();
        t.observe(100);
        assert_eq!(t.observe(100), SeqObservation::Resync);

        let mut t2 = SndSeqTracker::default();
        t2.observe(100);
        assert_eq!(t2.observe(50), SeqObservation::Resync);
        assert_eq!(t2.observe(51), SeqObservation::InOrder);
    }

    #[test]
    fn seq_tracker_implausibly_large_jump_rebaselines() {
        let mut t = SndSeqTracker::default();
        t.observe(0);
        assert_eq!(
            t.observe(MAX_PLAUSIBLE_SEQ_JUMP + 1),
            SeqObservation::Resync
        );
    }

    #[test]
    fn kiwi_health_counters_apply_tracker_results() {
        let counters = InputHealthCounters::new();
        let mut tracker = SndSeqTracker::default();

        let frame_with_seq = |seq: u32| {
            let mut body = vec![0u8; 17];
            body[1..5].copy_from_slice(&seq.to_le_bytes());
            body
        };

        assert!(account_snd_frame(&counters, &mut tracker, &frame_with_seq(1)).is_some());
        assert!(account_snd_frame(&counters, &mut tracker, &frame_with_seq(2)).is_some());
        assert!(account_snd_frame(&counters, &mut tracker, &frame_with_seq(5)).is_some());
        assert!(account_snd_frame(&counters, &mut tracker, &[0u8; 5]).is_none());

        assert_eq!(counters.gaps_detected(), 1);
        assert_eq!(counters.dropped_packets(), 2);
        assert_eq!(counters.malformed_packets(), 1);
    }

    /// A malformed frame was received, not lost: it must not also be counted
    /// as a gap/dropped frame by the next valid frame's `seq` delta.
    #[test]
    fn malformed_frame_between_valid_frames_is_not_counted_as_lost() {
        let counters = InputHealthCounters::new();
        let mut tracker = SndSeqTracker::default();

        let frame_with_seq = |seq: u32| {
            let mut body = vec![0u8; 17];
            body[1..5].copy_from_slice(&seq.to_le_bytes());
            body
        };

        assert!(account_snd_frame(&counters, &mut tracker, &frame_with_seq(1)).is_some());
        assert!(account_snd_frame(&counters, &mut tracker, &[0u8; 5]).is_none());
        assert!(account_snd_frame(&counters, &mut tracker, &frame_with_seq(3)).is_some());

        assert_eq!(counters.malformed_packets(), 1);
        assert_eq!(counters.gaps_detected(), 0);
        assert_eq!(counters.dropped_packets(), 0);

        // Real loss alongside a malformed arrival still counts, net of it:
        // of seq 4-6, one arrived malformed and two were lost.
        assert!(account_snd_frame(&counters, &mut tracker, &[0u8; 5]).is_none());
        assert!(account_snd_frame(&counters, &mut tracker, &frame_with_seq(7)).is_some());

        assert_eq!(counters.malformed_packets(), 2);
        assert_eq!(counters.gaps_detected(), 1);
        assert_eq!(counters.dropped_packets(), 2);
    }

    /// MAN-529 D4: a malformed frame inside a gap arrived (counters) but
    /// carries no samples (clock).
    #[test]
    fn a_malformed_frame_inside_a_gap_counts_for_the_clock_but_not_the_counters() {
        let counters = InputHealthCounters::new();
        let mut tracker = SndSeqTracker::default();
        let frame_with_seq = |seq: u32| {
            let mut body = vec![0u8; 17];
            body[1..5].copy_from_slice(&seq.to_le_bytes());
            body
        };
        assert_eq!(
            account_snd_frame(&counters, &mut tracker, &frame_with_seq(39)).map(|(_, k)| k),
            Some(0)
        );
        assert!(account_snd_frame(&counters, &mut tracker, &[0u8; 5]).is_none());
        let (_, skipped) =
            account_snd_frame(&counters, &mut tracker, &frame_with_seq(42)).expect("valid");
        assert_eq!(skipped, 2);
        assert_eq!(counters.dropped_packets(), 1);
        assert_eq!(counters.malformed_packets(), 1);
        assert_eq!(counters.gaps_detected(), 1);
    }

    /// MAN-529 D5: the lost span carries its remainder across gaps.
    #[test]
    fn lost_frame_mark_converts_raw_to_output_coordinates() {
        assert_eq!(
            lost_frame_mark(20_480, 1_536, 12_000, 96_000, 1_024, 0),
            (164_864, 12_288, 0)
        );
        let (at, lost, _) = lost_frame_mark(20_480, 1_536, 11_999, 96_000, 48_000, 0);
        assert_eq!((at, lost), (211_853, 12_289));
        let mut carry = 0;
        let mut total = 0;
        for _ in 0..3 {
            let (_, lost, c) = lost_frame_mark(0, 512, 11_999, 96_000, 0, carry);
            carry = c;
            total += lost;
        }
        assert_eq!(total, 12_289);
    }

    /// Resampling math alone, no network: construct the same `rubato::Fft`
    /// resampler this module uses, feed synthetic input at a real,
    /// live-measured KiwiSDR rate, and confirm the output/input ratio
    /// converges to the expected rate ratio once the resampler's internal
    /// accumulation (see RESAMPLER_CHUNK's doc comment) has run for enough
    /// calls to reach steady state.
    #[test]
    fn resampler_math_converges_to_expected_ratio() {
        // The pre-MAN-758 96 kS/s stream rate, still one of STREAM_RATES_HZ.
        const RATE_96K: usize = 96_000;
        let rate_in = 11_999usize; // real, live-measured (rounded) KiwiSDR rate
        let mut resampler =
            Fft::<f32>::new(rate_in, RATE_96K, RESAMPLER_CHUNK, 2, FixedSync::Input)
                .expect("construct resampler");
        assert_eq!(resampler.output_delay(), 48_000);

        let mut total_in = 0usize;
        let mut total_out = 0usize;
        for call in 0..20 {
            let n_in = resampler.input_frames_next();
            let mut in_buf = vec![0f32; n_in * 2];
            for i in 0..n_in {
                let t = (total_in + i) as f32 / rate_in as f32;
                let phase = 2.0 * std::f32::consts::PI * 1000.0 * t;
                in_buf[2 * i] = phase.cos();
                in_buf[2 * i + 1] = phase.sin();
            }
            total_in += n_in;
            let n_out = resampler.output_frames_next();
            let mut out_buf = vec![0f32; n_out * 2];
            let in_adapter = InterleavedSlice::new(&in_buf, 2, n_in).unwrap();
            let mut out_adapter = InterleavedSlice::new_mut(&mut out_buf, 2, n_out).unwrap();
            let (used_in, produced_out) = resampler
                .process_into_buffer(&in_adapter, &mut out_adapter, None)
                .unwrap();
            assert_eq!(used_in, n_in);
            total_out += produced_out;
            if call == 0 {
                // With RESAMPLER_CHUNK >= the internal FFT block size for
                // this rate pair, real output starts on the very first call.
                assert!(produced_out > 0, "expected immediate output, got 0");
            }
        }
        let ratio = total_out as f64 / total_in as f64;
        let expected = RATE_96K as f64 / rate_in as f64;
        assert!(
            (ratio - expected).abs() / expected < 0.02,
            "ratio={ratio} expected={expected}"
        );
    }

    /// Real, live integration test: connects to a real public KiwiSDR
    /// receiver over the internet, completes the mod=iq handshake, and
    /// reads real streamed IQ samples. #[ignore]'d: network-dependent,
    /// third-party infrastructure, not run in default `cargo test`/CI.
    #[test]
    #[ignore]
    fn connects_to_a_real_public_receiver_and_streams_iq() {
        let mut src = KiwiIqSource::connect(
            "kiwisdr.inf.dhbw-ravensburg.de",
            8073,
            14_025_000.0,
            "",
            DEFAULT_STREAM_RATE_HZ,
        )
        .expect("connect to a real public KiwiSDR receiver");
        assert!(
            (src.sample_rate() - f64::from(DEFAULT_STREAM_RATE_HZ)).abs() < 1.0,
            "expected resampled rate ~12000, got {}",
            src.sample_rate()
        );
        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let n = src.read(&mut buf).expect("read real IQ samples");
        assert!(n > 0, "expected real samples from a live receiver");
        let first_max_norm = buf[..n].iter().map(|s| s.norm()).fold(0.0f32, f32::max);

        // The resampler's overlap-add reconstruction is only "cold" for its
        // very first FFT block (no prior block to overlap with yet -- see
        // RESAMPLER_CHUNK's and output_delay's doc comments), which
        // attenuates roughly the first output_delay()-worth of output
        // samples. Keep reading (real wall-clock time: each RESAMPLER_CHUNK
        // of raw input takes a little over a second to arrive from a real
        // ~12 kHz receiver) until we're well past that, then check
        // amplitude on genuinely steady-state output.
        let mut total = n;
        let mut steady_max_norm = 0.0f32;
        let mut buf2 = vec![Complex32::new(0.0, 0.0); 8192];
        while total < 150_000 {
            let n2 = src.read(&mut buf2).expect("read more real IQ samples");
            assert!(n2 > 0, "expected more real samples from a live receiver");
            total += n2;
            if total > 100_000 {
                steady_max_norm =
                    steady_max_norm.max(buf2[..n2].iter().map(|s| s.norm()).fold(0.0f32, f32::max));
            }
        }
        eprintln!(
            "real KiwiSDR read: sample_rate={} first_n={n} first_max_norm={first_max_norm} total={total} steady_max_norm={steady_max_norm}",
            src.sample_rate(),
        );
        // Sanity: real RF noise/signal should not be all-zero once past
        // the resampler's cold-start transient.
        assert!(
            steady_max_norm > 1e-4,
            "expected non-trivial real RF amplitude past the startup transient, got {steady_max_norm}"
        );
    }

    /// MAN-739: live check through KiwiSDR's own reverse proxy. The host
    /// comes from `MANTA_KIWI_PROXY_HOST` (a public-list entry of the form
    /// `<NNNNN>.proxy.kiwisdr.com`, port 80 unless `MANTA_KIWI_PROXY_PORT`
    /// says otherwise) so no receiver number is committed (MAN-249).
    /// #[ignore]'d: network-dependent, third-party infrastructure.
    #[test]
    #[ignore]
    fn connects_through_a_real_kiwisdr_proxy_host_and_streams_iq() {
        let host = std::env::var("MANTA_KIWI_PROXY_HOST")
            .expect("set MANTA_KIWI_PROXY_HOST=<NNNNN>.proxy.kiwisdr.com to run this test");
        let port = std::env::var("MANTA_KIWI_PROXY_PORT")
            .ok()
            .map(|p| p.parse::<u16>().expect("MANTA_KIWI_PROXY_PORT is a port"))
            .unwrap_or(80);
        let mut src = KiwiIqSource::connect(&host, port, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ)
            .expect("connect through a KiwiSDR proxy host");
        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let n = src.read(&mut buf).expect("read real IQ samples");
        assert!(n > 0, "expected real samples through the proxy");
    }

    /// MAN-804 AC5: a streaming source whose receiver starts trickling a
    /// 64 KiB frame one byte every 200 ms reports the soft stall, then ends
    /// the read as a lost connection at the stall bound. Before MAN-804 the
    /// 250 ms timeout applied to each receive, so the one frame held
    /// `socket.read()` inside tungstenite's frame loop for hours.
    /// Self-contained (MAN-523): no shared helper is edited.
    #[test]
    fn a_frame_trickled_one_byte_at_a_time_ends_the_read_at_the_stall_bound() {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let (start_tx, start_rx) = mpsc::channel::<Instant>();
        let server = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                let _ = ws.read(); // SET auth
                ws.send(Message::binary(b"MSG sample_rate=12000".to_vec()))
                    .unwrap();
                for seq in 0..40 {
                    ws.send(snd_frame(seq, 512)).unwrap();
                }
                let tcp = ws.get_mut();
                tcp.set_nodelay(true).unwrap();
                // FIN, binary, 64-bit length 65,536, unmasked.
                tcp.write_all(&[0x82, 0x7F, 0, 0, 0, 0, 0, 1, 0, 0])
                    .unwrap();
                let _ = start_tx.send(Instant::now());
                while !done.load(Ordering::Relaxed) {
                    if tcp.write_all(&[0]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            })
        };
        let (ev_tx, ev_rx) = mpsc::channel::<(Instant, std::result::Result<bool, anyhow::Error>)>();
        let client = std::thread::spawn(move || {
            let mut src =
                KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ)
                    .unwrap();
            src.stall = StallEpisode::new(Duration::from_secs(1));
            src.max_consecutive_timeouts = 8;
            let mut buf = vec![Complex32::default(); 1024];
            loop {
                match src.read(&mut buf) {
                    Ok(0) => {
                        let _ = ev_tx.send((Instant::now(), Ok(src.take_stalled())));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let _ = ev_tx.send((Instant::now(), Err(e)));
                        return;
                    }
                }
            }
        });
        let trickle_started = start_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the fake receiver never started the trickle");
        let wait_until = Instant::now() + Duration::from_secs(15);
        let mut stalled_first = false;
        let (err_at, err) = loop {
            match ev_rx.recv_timeout(wait_until.saturating_duration_since(Instant::now())) {
                Ok((_, Ok(stalled))) => stalled_first |= stalled,
                Ok((at, Err(e))) => break (at, e),
                Err(_) => panic!("read() did not end within 15 s of a trickled frame"),
            }
        };
        done.store(true, Ordering::Relaxed);
        client.join().unwrap();
        server.join().unwrap();
        assert!(stalled_first, "the soft stall must come before the error");
        assert!(crate::is_no_usable_samples(&err), "{err:#}");
        let text = err.to_string();
        assert!(
            text.contains("no complete frame for 8 consecutive read timeouts"),
            "{text}"
        );
        let after = err_at.duration_since(trickle_started);
        assert!(
            after >= Duration::from_millis(1_900) && after <= Duration::from_millis(3_500),
            "the read ended {after:?} after the trickle began"
        );
    }

    /// MAN-804 AC6: AC5 with the trickle sent as one message of 1-byte
    /// continuation fragments, one every 200 ms. Each fragment is a whole
    /// frame but not a whole message, so it must not hold the read either.
    #[test]
    fn a_message_trickled_as_one_byte_fragments_ends_the_read_at_the_stall_bound() {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let (start_tx, start_rx) = mpsc::channel::<Instant>();
        let server = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                let _ = ws.read(); // SET auth
                ws.send(Message::binary(b"MSG sample_rate=12000".to_vec()))
                    .unwrap();
                for seq in 0..40 {
                    ws.send(snd_frame(seq, 512)).unwrap();
                }
                let tcp = ws.get_mut();
                tcp.set_nodelay(true).unwrap();
                // Binary start, FIN clear, 3-byte payload "SND".
                tcp.write_all(&[0x02, 0x03, b'S', b'N', b'D']).unwrap();
                let _ = start_tx.send(Instant::now());
                while !done.load(Ordering::Relaxed) {
                    // A 1-byte continuation fragment, FIN clear.
                    if tcp.write_all(&[0x00, 0x01, 0x00]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            })
        };
        let (ev_tx, ev_rx) = mpsc::channel::<(Instant, std::result::Result<bool, anyhow::Error>)>();
        let client = std::thread::spawn(move || {
            let mut src =
                KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ)
                    .unwrap();
            src.stall = StallEpisode::new(Duration::from_secs(1));
            src.max_consecutive_timeouts = 8;
            let mut buf = vec![Complex32::default(); 1024];
            loop {
                match src.read(&mut buf) {
                    Ok(0) => {
                        let _ = ev_tx.send((Instant::now(), Ok(src.take_stalled())));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let _ = ev_tx.send((Instant::now(), Err(e)));
                        return;
                    }
                }
            }
        });
        let trickle_started = start_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the fake receiver never started the trickle");
        let wait_until = Instant::now() + Duration::from_secs(15);
        let mut stalled_first = false;
        let (err_at, err) = loop {
            match ev_rx.recv_timeout(wait_until.saturating_duration_since(Instant::now())) {
                Ok((_, Ok(stalled))) => stalled_first |= stalled,
                Ok((at, Err(e))) => break (at, e),
                Err(_) => panic!("read() did not end within 15 s of a fragment trickle"),
            }
        };
        done.store(true, Ordering::Relaxed);
        client.join().unwrap();
        server.join().unwrap();
        assert!(stalled_first, "the soft stall must come before the error");
        assert!(crate::is_no_usable_samples(&err), "{err:#}");
        let text = err.to_string();
        assert!(
            text.contains("no complete frame for 8 consecutive read timeouts"),
            "{text}"
        );
        let after = err_at.duration_since(trickle_started);
        assert!(
            after >= Duration::from_millis(1_900) && after <= Duration::from_millis(3_500),
            "the read ended {after:?} after the trickle began"
        );
    }

    /// MAN-804 AC1: a receiver that upgrades, pings every 500 ms and never
    /// sends `sample_rate` fails `connect` on the overall handshake
    /// deadline (shortened to 2 s), with the named error. Before MAN-804
    /// every frame reset the timeout count, so `connect` never returned.
    #[test]
    fn a_handshake_that_only_pings_fails_on_the_overall_deadline() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let server = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                let _ = ws.read(); // SET auth
                while !done.load(Ordering::Relaxed) {
                    if ws.send(Message::Ping(Vec::new().into())).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            })
        };
        let (tx, rx) = mpsc::channel::<(Duration, std::result::Result<(), String>)>();
        let client = std::thread::spawn(move || {
            let started = Instant::now();
            let result = KiwiIqSource::connect_within(
                "127.0.0.1",
                port,
                14_025_000.0,
                "",
                DEFAULT_STREAM_RATE_HZ,
                Duration::from_secs(2),
            )
            .map(drop)
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send((started.elapsed(), result));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(10));
        done.store(true, Ordering::Relaxed);
        let (elapsed, result) = outcome.expect("connect did not return within 10 s");
        client.join().unwrap();
        server.join().unwrap();
        let err = match result {
            Ok(()) => panic!("a handshake with no sample_rate must not connect"),
            Err(e) => e,
        };
        assert!(err.contains("KiwiSDR handshake timed out"), "{err}");
        assert!(
            elapsed >= Duration::from_secs(2) && elapsed <= Duration::from_millis(3_500),
            "connect failed after {elapsed:?}: {err}"
        );
    }

    /// MAN-804 AC3: the overall handshake deadline also ends an upgrade
    /// whose reply is trickled one byte every 300 ms. Each upgrade read
    /// gets its byte well inside its own 10 s timeout, so only the overall
    /// deadline can end it.
    #[test]
    fn a_trickled_upgrade_reply_fails_on_the_overall_deadline() {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let server = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                stream.set_nodelay(true).unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf); // the upgrade request
                let reply = b"HTTP/1.1 101 Switching Protocols\r\n";
                // Never finish the headers: after the status line, keep
                // trickling one header name.
                let mut bytes = reply.iter().copied().chain(std::iter::repeat(b'x'));
                while !done.load(Ordering::Relaxed) {
                    let b = bytes.next().unwrap_or(b'x');
                    if stream.write_all(&[b]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            })
        };
        let (tx, rx) = mpsc::channel::<(Duration, std::result::Result<(), String>)>();
        let client = std::thread::spawn(move || {
            let started = Instant::now();
            let result = KiwiIqSource::connect_within(
                "127.0.0.1",
                port,
                14_025_000.0,
                "",
                DEFAULT_STREAM_RATE_HZ,
                Duration::from_secs(2),
            )
            .map(drop)
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send((started.elapsed(), result));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(10));
        done.store(true, Ordering::Relaxed);
        let (elapsed, result) = outcome.expect("connect did not return within 10 s");
        client.join().unwrap();
        server.join().unwrap();
        let err = match result {
            Ok(()) => panic!("a trickled upgrade reply must not connect"),
            Err(e) => e,
        };
        assert!(err.contains("KiwiSDR handshake timed out"), "{err}");
        assert!(err.contains("KiwiSDR WebSocket handshake"), "{err}");
        assert!(
            elapsed >= Duration::from_secs(2) && elapsed <= Duration::from_millis(3_500),
            "connect failed after {elapsed:?}: {err}"
        );
    }

    /// MAN-804 AC3: the overall handshake deadline also ends a connect
    /// whose first post-upgrade frame is trickled one byte every 200 ms
    /// before any `sample_rate`.
    #[test]
    fn a_frame_trickled_before_the_sample_rate_fails_on_the_overall_deadline() {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let server = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                let _ = ws.read(); // SET auth
                let tcp = ws.get_mut();
                tcp.set_nodelay(true).unwrap();
                // FIN, binary, 64-bit length 65,536, unmasked.
                let _ = tcp.write_all(&[0x82, 0x7F, 0, 0, 0, 0, 0, 1, 0, 0]);
                while !done.load(Ordering::Relaxed) {
                    if tcp.write_all(&[0]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            })
        };
        let (tx, rx) = mpsc::channel::<(Duration, std::result::Result<(), String>)>();
        let client = std::thread::spawn(move || {
            let started = Instant::now();
            let result = KiwiIqSource::connect_within(
                "127.0.0.1",
                port,
                14_025_000.0,
                "",
                DEFAULT_STREAM_RATE_HZ,
                Duration::from_secs(2),
            )
            .map(drop)
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send((started.elapsed(), result));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(10));
        done.store(true, Ordering::Relaxed);
        let (elapsed, result) = outcome.expect("connect did not return within 10 s");
        client.join().unwrap();
        server.join().unwrap();
        let err = match result {
            Ok(()) => panic!("a handshake with no sample_rate must not connect"),
            Err(e) => e,
        };
        assert!(err.contains("KiwiSDR handshake timed out"), "{err}");
        assert!(
            elapsed >= Duration::from_secs(2) && elapsed <= Duration::from_millis(3_500),
            "connect failed after {elapsed:?}: {err}"
        );
    }

    /// MAN-804 AC8: a receiver that stops reading after `sample_rate` and
    /// floods `MSG audio_rate=12000` fills the client's send buffer with
    /// `SET AR OK` acks. The ack's write times out and ends the read as a
    /// lost connection, not as `NoUsableSamples`. Before MAN-804 no write
    /// timeout was set, so the send blocked for ever.
    #[test]
    fn a_receiver_that_stops_reading_fails_the_audio_rate_ack() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        let sock =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        // Accepted streams inherit the small receive buffer. 4096 rather
        // than 1, so macOS accepts it.
        sock.set_recv_buffer_size(4096).unwrap();
        let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        sock.bind(&addr.into()).unwrap();
        sock.listen(1).unwrap();
        let listener: std::net::TcpListener = sock.into();
        let port = listener.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let (start_tx, start_rx) = mpsc::channel::<Instant>();
        let server = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                let _ = ws.read(); // SET auth
                ws.send(Message::binary(b"MSG sample_rate=12000".to_vec()))
                    .unwrap();
                // Never read again; flood until told to stop.
                let _ = start_tx.send(Instant::now());
                while !done.load(Ordering::Relaxed) {
                    match ws.send(Message::binary(b"MSG audio_rate=12000".to_vec())) {
                        Ok(()) => {}
                        Err(tungstenite::Error::Io(e))
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(_) => break,
                    }
                }
            })
        };
        let (tx, rx) = mpsc::channel::<(Instant, String, bool)>();
        let client = std::thread::spawn(move || {
            let mut src =
                KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ)
                    .unwrap();
            let mut buf = vec![Complex32::default(); 1024];
            loop {
                if let Err(e) = src.read(&mut buf) {
                    let _ = tx.send((
                        Instant::now(),
                        format!("{e:#}"),
                        crate::is_no_usable_samples(&e),
                    ));
                    return;
                }
            }
        });
        let flood_started = start_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the fake receiver never started the flood");
        let outcome = rx.recv_timeout(
            (flood_started + Duration::from_secs(20)).saturating_duration_since(Instant::now()),
        );
        done.store(true, Ordering::Relaxed);
        let (err_at, text, no_usable) =
            outcome.expect("read() did not fail within 20 s of the flood start");
        // Dropping the source resets the connection, which frees the
        // fake's blocked send.
        client.join().unwrap();
        server.join().unwrap();
        assert!(text.contains("send SET"), "{text}");
        assert!(!no_usable, "a blocked write is not NoUsableSamples: {text}");
        assert!(
            err_at.duration_since(flood_started) <= Duration::from_secs(20),
            "{text}"
        );
    }

    /// MAN-804 AC9: AC8 with a flood of 125-byte pings, so the blocked
    /// write is tungstenite's automatic pong and no ack is involved. The
    /// write timeout still ends the connection.
    #[test]
    fn a_receiver_that_stops_reading_and_pings_fails_a_write() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        let sock =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        // Accepted streams inherit the small receive buffer. 4096 rather
        // than 1, so macOS accepts it.
        sock.set_recv_buffer_size(4096).unwrap();
        let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        sock.bind(&addr.into()).unwrap();
        sock.listen(1).unwrap();
        let listener: std::net::TcpListener = sock.into();
        let port = listener.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let (start_tx, start_rx) = mpsc::channel::<Instant>();
        let server = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                let _ = ws.read(); // SET auth
                ws.send(Message::binary(b"MSG sample_rate=12000".to_vec()))
                    .unwrap();
                // Never read again; flood until told to stop.
                let _ = start_tx.send(Instant::now());
                while !done.load(Ordering::Relaxed) {
                    match ws.send(Message::Ping(vec![7u8; 125].into())) {
                        Ok(()) => {}
                        Err(tungstenite::Error::Io(e))
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(_) => break,
                    }
                }
            })
        };
        let (tx, rx) = mpsc::channel::<(Instant, String, bool)>();
        let client = std::thread::spawn(move || {
            let mut src =
                KiwiIqSource::connect("127.0.0.1", port, 14_025_000.0, "", DEFAULT_STREAM_RATE_HZ)
                    .unwrap();
            let mut buf = vec![Complex32::default(); 1024];
            loop {
                if let Err(e) = src.read(&mut buf) {
                    let _ = tx.send((
                        Instant::now(),
                        format!("{e:#}"),
                        crate::is_no_usable_samples(&e),
                    ));
                    return;
                }
            }
        });
        let flood_started = start_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the fake receiver never started the flood");
        let outcome = rx.recv_timeout(
            (flood_started + Duration::from_secs(20)).saturating_duration_since(Instant::now()),
        );
        done.store(true, Ordering::Relaxed);
        let (err_at, text, no_usable) =
            outcome.expect("read() did not fail within 20 s of the flood start");
        // Dropping the source resets the connection, which frees the
        // fake's blocked send.
        client.join().unwrap();
        server.join().unwrap();
        assert!(text.contains("send SET"), "{text}");
        assert!(!no_usable, "a blocked write is not NoUsableSamples: {text}");
        assert!(
            err_at.duration_since(flood_started) <= Duration::from_secs(20),
            "{text}"
        );
    }
    #[test]
    fn parse_snd_frame_never_panics_on_arbitrary_bytes() {
        let mut state: u64 = 0x6b69_7769_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        let counters = InputHealthCounters::new();
        let mut tracker = SndSeqTracker::default();
        for i in 0..10_000 {
            // Half the inputs reach the fixed 17-byte header, so the sample
            // reader runs.
            let len = if i % 2 == 0 {
                17 + (next() % 80) as usize
            } else {
                (next() % 96) as usize
            };
            let bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            assert_eq!(parse_snd_frame(&bytes).is_none(), len < 17);
            // One tracker across frames, so the sequence arithmetic sees
            // arbitrary jumps.
            let _ = account_snd_frame(&counters, &mut tracker, &bytes);
        }
    }

    #[test]
    fn parse_kv_f64_never_panics_on_arbitrary_text() {
        let mut state: u64 = 0x6b69_7770_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        let pieces = [
            "sample_rate",
            "audio_rate",
            "=",
            " ",
            "\t",
            "\u{0}",
            "12000",
            "-1",
            "1e999",
            "NaN",
            "inf",
            ".",
            "\u{e9}",
            "audio_init=0",
            "load_cfg",
        ];
        for i in 0..10_000 {
            let text: String = if i % 2 == 0 {
                (0..next() % 12)
                    .map(|_| pieces[next() as usize % pieces.len()])
                    .collect()
            } else {
                // As `handle_frame` builds it: lossy text from raw bytes.
                let bytes: Vec<u8> = (0..next() % 64).map(|_| next() as u8).collect();
                String::from_utf8_lossy(&bytes).into_owned()
            };
            for key in ["sample_rate", "audio_rate"] {
                let _ = parse_kv_f64(&text, key);
            }
        }
    }
}
