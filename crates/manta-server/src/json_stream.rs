//! JSON Lines spot stream, over plain TCP and WebSocket, sharing one port.
//! ARCHITECTURE §7: "JSON Lines stream (TCP and WebSocket, :7301)... this
//! is the cqdx ingest surface." A WebSocket client is distinguished from a
//! raw JSON Lines client by peeking the connection's first bytes for an
//! HTTP `GET` upgrade request before either side has sent anything --
//! a raw JSON Lines client sends nothing at all (this protocol is pure
//! server push), so a peek timeout with no bytes is itself the "not a
//! WebSocket handshake" signal, not an error.

use crate::bus::{JsonItem, ResumeOutcome, SpotBus};
use crate::metrics::{Metrics, ResumeMetricOutcome};
use crate::rate_limit::IpRateLimiter;
use crate::spot_message::SpotMessage;
use crate::tasks::{ClientTasks, ConnectionLimiter, IpQuota};
use manta_spot::reference::ReferenceLists;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, ErrorKind};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;

/// The opening record on every spot-stream connection.
pub const HELLO_KIND: &str = "hello";
/// dispensa's `contracts/spots/stream.v1.md` framing contract.
pub const STREAM_SCHEMA: &str = "stream.v1";

/// Connection snapshot, sent before any replay or live record.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub kind: &'static str,
    pub schema: &'static str,
    pub session: String,
    pub seq: u64,
    pub history_from: u64,
    pub resumed: bool,
}
impl Hello {
    pub fn new(session: String, seq: u64, history_from: u64, resumed: bool) -> Self {
        Self {
            kind: HELLO_KIND,
            schema: STREAM_SCHEMA,
            session,
            seq,
            history_from,
            resumed,
        }
    }
}

/// Same budget as telnet commands: a full resume can render 10,000 records.
pub const MAX_RESUMES_PER_IP: u32 = 30;
/// Resume budget window, matching telnet's command budget.
pub const RESUME_RATE_WINDOW: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq)]
struct ResumeRequest {
    session: Option<String>,
    since: u64,
}

fn parse_resume_query(query: Option<&str>) -> Result<Option<ResumeRequest>, &'static str> {
    let mut session = None;
    let mut since = None;
    for part in query.unwrap_or("").split('&') {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        match key {
            "since" => {
                if since.is_some() || value.is_empty() || !value.bytes().all(|c| c.is_ascii_digit())
                {
                    return Err("since must be a whole number");
                }
                since = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| "since must be a whole number")?,
                );
            }
            "session" => {
                if session.is_some() {
                    return Err("session given more than once");
                }
                session = Some(value.to_string());
            }
            _ => {}
        }
    }
    Ok(since.map(|since| ResumeRequest { session, since }))
}

// Implement the dependency's callback trait directly: its required ErrorResponse
// is larger than Clippy permits for a free-standing closure's Result.
struct ResumeHandshake<'a> {
    stream: StreamKind,
    metrics: &'a Metrics,
    resume_limiter: &'a IpRateLimiter,
    peer_ip: IpAddr,
    request: &'a mut Option<ResumeRequest>,
}

impl tokio_tungstenite::tungstenite::handshake::server::Callback for ResumeHandshake<'_> {
    fn on_request(self, req: &Request, response: Response) -> Result<Response, ErrorResponse> {
        if self.stream == StreamKind::Live {
            return Ok(response);
        }
        let error = match parse_resume_query(req.uri().query()) {
            Err(msg) => {
                self.metrics
                    .record_json_stream_resume(ResumeMetricOutcome::Invalid);
                Some((StatusCode::BAD_REQUEST, msg))
            }
            Ok(Some(_)) if !self.resume_limiter.allow(self.peer_ip) => {
                self.metrics
                    .record_json_stream_resume(ResumeMetricOutcome::Refused);
                Some((
                    StatusCode::TOO_MANY_REQUESTS,
                    "too many resume requests from this address; retry later",
                ))
            }
            Ok(parsed) => {
                *self.request = parsed;
                None
            }
        };
        match error {
            Some((status, message)) => Err(Response::builder()
                .status(status)
                .body(Some(message.to_string()))
                .expect("valid HTTP error")),
            None => Ok(response),
        }
    }
}

/// How long a slow client is given to accept one write before it's treated
/// as stalled and disconnected -- otherwise a write blocked forever would
/// keep the handler from ever returning to `rx.recv()` to observe a
/// `Lagged` error, defeating the "slow clients are disconnected, never
/// back-pressured" policy (ARCHITECTURE §7).
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a WebSocket client has to complete its opening handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Caps inbound WebSocket message/frame size. This stream is pure server
/// push -- a client is only ever expected to send tiny control frames
/// (Ping/Close, see `handle_ws_client`) -- so tungstenite's 64 MiB/16 MiB
/// defaults are far larger than legitimate traffic ever needs and would
/// let a client force a per-connection buffer allocation up to that
/// default before the frame is even inspected (round-5 review finding: a
/// memory-exhaustion DoS multiplied across connections). 16 KiB is
/// generous headroom over any real control frame.
const MAX_INBOUND_WS_MESSAGE_BYTES: usize = 16 * 1024;
/// Ping rate budget: at most this many Ping frames per `PING_RATE_WINDOW`.
/// Unlike Pong/Text/Binary (never legitimate on this pure-server-push
/// stream, so rejected outright), Ping is genuine client behavior this
/// server must answer -- but replying to an UNLIMITED sequence of them
/// keeps the read arm perpetually ready, recreating the same
/// CPU/bandwidth-exhaustion shape (round-13 review finding). A per-window
/// RATE, not a lifetime total -- a lifetime cap disconnects a
/// well-behaved long-running client just for staying connected a long
/// time (one Ping/minute hits a 60-count lifetime cap after an hour
/// regardless of pacing; round-14 review finding). 10 pings per minute is
/// generous headroom over any real keepalive cadence.
pub const MAX_INBOUND_PINGS: u32 = 10;
pub const PING_RATE_WINDOW: Duration = Duration::from_secs(60);
/// How long `serve` waits for a connection's first bytes before assuming
/// it's a raw JSON Lines client (which may never send anything).
const PEEK_TIMEOUT: Duration = Duration::from_millis(500);
/// How long the accept loop backs off after a failed `accept()` before
/// retrying -- a persistent resource error (e.g. the process's
/// file-descriptor limit, `EMFILE`) makes `accept()` return immediately
/// with an error, and retrying with no delay turns this into a tight loop
/// that starves other tasks on the same runtime instead of giving the
/// system a chance to recover.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);
/// Upper bound on concurrently admitted JSON-Lines/WebSocket clients (this
/// listener serves both over one port). With no cap at all, an
/// unauthenticated client could open connections without bound, each one
/// costing a socket, a tracked task, and its own broadcast subscription
/// that every future publish must additionally fan out to (round-15 review
/// finding). Generous headroom over any realistic legitimate consumer
/// count (this is the cqdx ingest surface, not a public high-fanout feed).
pub const MAX_JSON_STREAM_CONNECTIONS: usize = 512;
/// Upper bound on concurrently admitted JSON/WS clients from a SINGLE
/// source IP (MAN-61, `docs/DECISIONS/2026-09-03-man61-per-ip-connection-
/// quota.md`): a raw JSON client is *designed* to be quiet forever after
/// connecting (that's the whole point of a push-only protocol), so
/// `MAX_JSON_STREAM_CONNECTIONS` alone lets one source open up to that
/// many connections, send nothing further, and permanently deny
/// admission to every other client. Same reasoning and value as
/// `telnet::MAX_TELNET_CONNECTIONS_PER_IP`.
pub const MAX_JSON_STREAM_CONNECTIONS_PER_IP: usize = 16;
/// MAN-324: the live-state listener's total client cap. Each live client
/// is served at roughly 290 times the spot rate, so the cap is far below
/// the spot stream's.
pub const MAX_LIVE_STREAM_CONNECTIONS: usize = 32;

/// MAN-324: which broadcast channel a `serve` listener fans out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    /// The JSON spot stream (`:7301`): spots plus `spotGrade` records.
    Spots,
    /// The live-state stream (`[server].live_port`).
    Live,
}

/// MAN-68 (PR #85 review round 6): `handle_ws_client`'s WS handshake
/// rejection/timeout branches already log a specific warning before
/// returning `Err` -- `serve`'s task-boundary catch-all then logged a
/// SECOND, generic warning for the same `Err`. Same fix and reasoning as
/// `telnet::ClientError`: `Logged` for an error a specific branch already
/// reported (the catch-all skips it), `Unlogged` for anything else, so a
/// future fallible site that doesn't opt into `Logged` still reaches the
/// catch-all rather than silently going unrecorded.
enum WsClientError {
    Logged,
    Unlogged(anyhow::Error),
}

impl From<anyhow::Error> for WsClientError {
    fn from(e: anyhow::Error) -> Self {
        WsClientError::Unlogged(e)
    }
}

// MAN-57: `ping_limiter` inside `handle_ws_client` is per-CONNECTION, so a
// source opening several connections (up to
// `MAX_JSON_STREAM_CONNECTIONS_PER_IP`) gets that many independent full
// Ping budgets. `serve`'s `ip_ping_limiter` parameter below is a shared
// sibling checked in addition to each connection's own budget, using the
// same `MAX_INBOUND_PINGS`/`PING_RATE_WINDOW` values -- the intent was
// always "this many Pings per source", not "per connection". Same fix and
// reasoning as `telnet::serve`'s `ip_command_limiter`.

/// Everything a per-connection handler needs besides the socket and its
/// broadcast subscription -- grouped so `handle_tcp_client`/
/// `handle_ws_client` stay at a sane arity as this crate's shared-context
/// list grows.
#[derive(Clone)]
struct ClientCtx {
    bus: Arc<SpotBus>,
    metrics: Arc<Metrics>,
    lists: Arc<ReferenceLists>,
    station_call: String,
    station_location: Option<crate::config::StationLocation>,
    decoder_version: String,
    shutdown: watch::Receiver<bool>,
    drain_deadline: Duration,
    stream: StreamKind,
    spot_policy: manta_spot::SpotPolicy,
    start_seq: Option<u64>,
    resume_limiter: IpRateLimiter,
}

impl ClientCtx {
    /// MAN-610: whether this client is sent `item` under the stream's spot
    /// policy. Only a CW/RTTY spot the policy excludes is withheld (and
    /// counted); FT8/FT4 spots, grades and live-state records always pass.
    fn admits(&self, item: &JsonItem) -> bool {
        let JsonItem::Spot { spot, .. } = item else {
            return true;
        };
        if self.stream == StreamKind::Live || self.spot_policy.admits(spot.spot.policy_level) {
            return true;
        }
        self.metrics.record_json_policy_suppressed(1);
        false
    }

    // MAN-324: client gauges and loss counters go to the spot families
    // for `:7301` and to the live families for the live-state listener,
    // so `manta_spots_dropped_*` still counts only spots.
    fn record_lagged(&self, n: u64) {
        match self.stream {
            StreamKind::Spots => self.metrics.record_lagged(n),
            StreamKind::Live => self.metrics.record_live_lagged(n),
        }
    }

    fn record_write_failed(&self, n: u64) {
        match self.stream {
            StreamKind::Spots => self.metrics.record_write_failed(n),
            StreamKind::Live => self.metrics.record_live_write_failed(n),
        }
    }

    fn record_dropped_shutdown(&self, n: u64) {
        match self.stream {
            StreamKind::Spots => self.metrics.record_dropped_shutdown(n),
            StreamKind::Live => self.metrics.record_live_dropped_shutdown(n),
        }
    }

    /// MAN-324: the live stream subscribes on accept, so records are built
    /// and queued for a peer whose WebSocket handshake then fails or times
    /// out; charge them to `write_failed` so the live loss counter stays
    /// complete. The spot stream's counters keep their existing meaning.
    fn record_failed_handshake(&self, still_queued: usize) {
        if self.stream == StreamKind::Live {
            self.metrics
                .record_live_write_failed(crate::metrics::abandoned_spot_count(
                    false,
                    still_queued,
                ));
        }
    }

    fn inc_clients(&self, ws: bool) {
        match (self.stream, ws) {
            (StreamKind::Spots, true) => self.metrics.inc_ws_clients(),
            (StreamKind::Spots, false) => self.metrics.inc_json_clients(),
            (StreamKind::Live, _) => self.metrics.inc_live_clients(),
        }
    }

    fn dec_clients(&self, ws: bool) {
        match (self.stream, ws) {
            (StreamKind::Spots, true) => self.metrics.dec_ws_clients(),
            (StreamKind::Spots, false) => self.metrics.dec_json_clients(),
            (StreamKind::Live, _) => self.metrics.dec_live_clients(),
        }
    }

    /// One stream line: a spot rendered as today, an FT8/FT4 spot (MAN-323)
    /// in the same shape, or a MAN-301 `spotGrade` record, already
    /// serialised, passed through verbatim. The shapes, and the `kind` key
    /// that tells them apart, are in `docs/SPOT-SCHEMA.md`.
    fn render(&self, item: &JsonItem) -> String {
        let (seq, bus_spot, rendered) = match item {
            JsonItem::Spot {
                seq,
                spot,
                rendered,
            } => (seq, spot, rendered),
            JsonItem::Ftx {
                seq,
                spot,
                rendered,
            } => {
                return rendered
                    .get_or_init(|| self.render_ftx(*seq, spot).into())
                    .to_string()
            }
            JsonItem::Grade { line, .. } | JsonItem::Live(line) => return line.to_string(),
        };
        // MAN-137: replay must repeat a record's contents, so the first
        // rendering is kept with the item and every later delivery (live or
        // resumed) reuses it.
        rendered
            .get_or_init(|| self.render_spot(*seq, bus_spot).into())
            .to_string()
    }

    fn render_spot(&self, seq: u64, bus_spot: &crate::bus::BusSpot) -> String {
        let unix_ts = self.bus.unix_ts_for(bus_spot.spot.sample_ts);
        // MAN-316: one snapshot per spot, so a refresh that swaps the table
        // mid-render can never mix two tables' geography in one message.
        let cty = self.lists.cty.load();
        let msg = SpotMessage::from_spot(
            &bus_spot.spot,
            &self.station_call,
            self.station_location.as_ref(),
            &cty,
            &self.decoder_version,
            unix_ts,
            self.bus.session_nonce(),
            seq,
        );
        serde_json::to_string(&msg).expect("SpotMessage always serializes")
    }

    /// MAN-323: an FT8/FT4 spot against the client's current `cty.dat`.
    fn render_ftx(&self, seq: u64, spot: &crate::spot_message::FtxSpot) -> String {
        let cty = self.lists.cty.load();
        let msg = SpotMessage::from_ftx(
            spot,
            &self.station_call,
            self.station_location.as_ref(),
            &cty,
            &self.decoder_version,
            self.bus.session_nonce(),
            seq,
        );
        serde_json::to_string(&msg).expect("SpotMessage always serializes")
    }
}

/// Everything `serve` needs to start accepting JSON/WebSocket clients,
/// besides the listener itself and the shared `ClientTasks` registry --
/// grouped to keep `serve`'s arity sane as this crate's shared-context
/// list grows (the same reasoning that produced the internal `ClientCtx`
/// this gets unpacked into).
pub struct JsonStreamConfig {
    pub bus: Arc<SpotBus>,
    pub metrics: Arc<Metrics>,
    /// MAN-316: the run's reference lists; each client renders every spot
    /// against the `cty.dat` in use at that moment, so a scheduled refresh
    /// reaches connected clients without a reconnect.
    pub lists: Arc<ReferenceLists>,
    pub station_call: String,
    /// This station's `deGrid`/`deLat`/`deLon` (MAN-138), resolved once at
    /// start-up by `ServerConfig::station_location`; `None` sends null
    /// position fields.
    pub station_location: Option<crate::config::StationLocation>,
    pub decoder_version: String,
    pub shutdown: watch::Receiver<bool>,
    /// MAN-45 (round-16 finding): the per-client shutdown-drain deadline --
    /// see `tasks::CLIENT_DRAIN_DEADLINE`'s doc comment for why this must
    /// live on each handler's own loop rather than only the outer
    /// registry-wide `await_all` deadline.
    pub drain_deadline: Duration,
    /// MAN-324: the spot stream or the live-state stream.
    pub stream: StreamKind,
    /// MAN-610: `[server].json_spot_policy`, the spots the stream sends,
    /// live and on resume. `StreamKind::Live` ignores it.
    pub spot_policy: manta_spot::SpotPolicy,
}

/// MAN-59 review round 2: same rationale as `telnet::QUOTA_REJECT_LOG_MAX_PER_WINDOW`
/// -- this warning runs on every rejected socket, before any request rate
/// limiter, so a source completing repeated handshakes despite holding
/// its allotment could otherwise flood the log sink unbounded.
const QUOTA_REJECT_LOG_MAX_PER_WINDOW: u32 = 1;
const QUOTA_REJECT_LOG_WINDOW: Duration = Duration::from_secs(60);

/// MAN-59 review round 4: see `telnet::CONNECTION_LOG_MAX_PER_WINDOW`'s
/// doc comment for the full rationale -- rounds 2-3 each found one more
/// individually un-gated log call site in this file too, the same
/// recurring shape the policy's "reconsider the fix strategy" signal
/// covers. ONE budget decided once per admitted connection (`serve`
/// below), threaded through as `log_enabled`, gates every tracing call
/// for that connection's lifetime in both `handle_tcp_client` and
/// `handle_ws_client`.
const CONNECTION_LOG_MAX_PER_WINDOW: u32 = 30;
const CONNECTION_LOG_WINDOW: Duration = Duration::from_secs(60);

/// MAN-68 (PR #85 review round 7): see `telnet::REJECTION_LOG_MAX_PER_WINDOW`'s
/// doc comment for the full rationale -- a separate, per-IP budget for
/// genuinely security-relevant rejections (WS Ping-rate-budget-exceeded,
/// a malformed WS frame), checked independently of `log_enabled` so
/// ordinary connection churn exhausting the shared lifecycle log budget
/// can never suppress one of these.
const REJECTION_LOG_MAX_PER_WINDOW: u32 = 30;
const REJECTION_LOG_WINDOW: Duration = Duration::from_secs(60);

/// Accepts connections on `listener`, dispatching each to the plain-TCP or
/// WebSocket handler based on a non-destructive peek of its first bytes.
pub async fn serve(
    listener: TcpListener,
    config: JsonStreamConfig,
    tasks: ClientTasks,
    limiter: ConnectionLimiter,
    ip_quota: IpQuota,
    ip_ping_limiter: IpRateLimiter,
) {
    let ctx = ClientCtx {
        bus: config.bus,
        metrics: config.metrics,
        lists: config.lists,
        station_call: config.station_call,
        station_location: config.station_location,
        decoder_version: config.decoder_version,
        shutdown: config.shutdown,
        drain_deadline: config.drain_deadline,
        stream: config.stream,
        spot_policy: config.spot_policy,
        start_seq: None,
        resume_limiter: IpRateLimiter::new(MAX_RESUMES_PER_IP, RESUME_RATE_WINDOW),
    };
    crate::rate_limit::spawn_stale_entry_reaper(ctx.resume_limiter.clone());
    let quota_reject_log_limiter =
        IpRateLimiter::new(QUOTA_REJECT_LOG_MAX_PER_WINDOW, QUOTA_REJECT_LOG_WINDOW);
    crate::rate_limit::spawn_stale_entry_reaper(quota_reject_log_limiter.clone());
    let connection_log_limiter =
        IpRateLimiter::new(CONNECTION_LOG_MAX_PER_WINDOW, CONNECTION_LOG_WINDOW);
    crate::rate_limit::spawn_stale_entry_reaper(connection_log_limiter.clone());
    let rejection_log_limiter =
        IpRateLimiter::new(REJECTION_LOG_MAX_PER_WINDOW, REJECTION_LOG_WINDOW);
    crate::rate_limit::spawn_stale_entry_reaper(rejection_log_limiter.clone());
    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(_) => {
                tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                continue;
            }
        };
        // Checked BEFORE the shared limiter, not after (MAN-61): a source
        // already at its own per-IP cap is declined without consuming a
        // `ConnectionLimiter` permit at all -- the socket is simply
        // dropped here, closing the connection, leaving that shared
        // capacity for other sources.
        let Some(ip_guard) = ip_quota.try_acquire(peer.ip()) else {
            if quota_reject_log_limiter.allow(peer.ip()) {
                tracing::warn!(ip = %peer.ip(), "json_stream: per-IP connection quota exceeded, declining");
            }
            continue;
        };
        // Blocks the accept loop itself (not just the client) until
        // capacity is available -- a flood beyond
        // `MAX_JSON_STREAM_CONNECTIONS` is left waiting in the OS's own
        // connection backlog rather than ever being admitted, tracked, or
        // given a broadcast subscription at all (round-15 review finding).
        let Ok(permit) = limiter.clone().acquire_owned().await else {
            continue; // limiter closed: unreachable in practice, never panics
        };
        // Subscribe immediately on accept, before `tokio::spawn` -- not
        // just before the WS-detection peek inside the spawned task, which
        // still leaves a real gap: `tokio::spawn` only schedules the task,
        // it doesn't guarantee the task is polled before this loop moves
        // on. A spot published after `accept()` succeeds but before the
        // spawned task is first polled would otherwise be lost to the
        // broadcast channel's no-history-for-late-subscribers semantics on
        // a busy runtime or a high-rate stream (round-7 review finding;
        // same fix applied to the telnet accept path below).
        let (rx, start_seq) = match ctx.stream {
            StreamKind::Spots => {
                let (rx, seq) = ctx.bus.subscribe_json_with_seq();
                (rx, Some(seq))
            }
            StreamKind::Live => (ctx.bus.subscribe_live(), None),
        };
        let mut ctx = ctx.clone();
        ctx.start_seq = start_seq;
        let peer_ip = peer.ip();
        let ip_ping_limiter = ip_ping_limiter.clone();
        let rejection_log_limiter = rejection_log_limiter.clone();
        // Decided ONCE per admitted connection -- see
        // CONNECTION_LOG_MAX_PER_WINDOW's doc comment above.
        let log_enabled = connection_log_limiter.allow(peer_ip);
        // Tracked in the shared `ClientTasks` registry (not a bare
        // `tokio::spawn`) so a shutdown sequence can genuinely AWAIT this
        // task's completion instead of guessing a fixed grace period
        // (round-10 review finding).
        tasks.lock().await.spawn(async move {
            let _permit = permit; // held for the connection's lifetime
            let _ip_guard = ip_guard; // held for the connection's lifetime
            // MAN-59 review: a socket error mid-session (a WS Pong write
            // failing, a raw TCP read resetting) returns Err, but every
            // OTHER disconnect path already logs its own specific reason
            // inline -- this is the one catch-all left uncovered without
            // it, and the only place that needs the raw error itself.
            //
            // A separate clone (not `ctx.shutdown` directly) purely so this
            // classifying peek doesn't need `ctx` itself to be mutable --
            // `handle_ws_client`/`handle_tcp_client` below still get their
            // own independent clone via `ctx.clone()`, each tracking
            // `shutdown` correctly for their own `select!` loop regardless
            // of whether this peek ever observed a change.
            let mut peek_shutdown = ctx.shutdown.clone();
            match looks_like_websocket_handshake(&socket, &mut peek_shutdown).await {
                None => {
                    // MAN-45 remediate (code-review round 18, finding 3):
                    // shutdown fired before classification completed --
                    // this connection was never dispatched to either
                    // handler and is not counted in either client gauge,
                    // so nothing to decrement. Its subscribed `rx` backlog
                    // is abandoned the same as telnet's pre-login CR-1
                    // branches. At THIS site specifically no write has run
                    // yet (classification only peeks at buffered input);
                    // elsewhere the counter means only that no write
                    // failed or timed out and no queued spot was offered
                    // for delivery -- not that nothing was written.
                    if log_enabled {
                        tracing::info!(
                            "json_stream: shutdown signalled during handshake classification, disconnecting"
                        );
                    }
                    ctx.record_dropped_shutdown(crate::metrics::abandoned_spot_count(
                            false,
                            rx.len(),
                        ));
                }
                Some(true) => {
                    ctx.inc_clients(true);
                    let result = handle_ws_client(
                        socket,
                        rx,
                        ctx.clone(),
                        peer,
                        peer_ip,
                        ip_ping_limiter,
                        log_enabled,
                        rejection_log_limiter,
                    )
                    .await;
                    // MAN-68 (round 6): only the Unlogged variant reaches here
                    // -- Logged means the handshake reject/timeout branch
                    // already reported this exact error.
                    if log_enabled {
                        if let Err(WsClientError::Unlogged(e)) = &result {
                            tracing::warn!(peer = %peer, error = %e, "json_stream: WS client task ended with an error");
                        }
                    }
                    ctx.dec_clients(true);
                }
                Some(false) => {
                    ctx.inc_clients(false);
                    let result =
                        handle_tcp_client(socket, rx, ctx.clone(), peer, log_enabled).await;
                    if log_enabled {
                        if let Err(e) = &result {
                            tracing::warn!(peer = %peer, error = %e, "json_stream: raw TCP client task ended with an error");
                        }
                    }
                    ctx.dec_clients(false);
                }
            }
        });
    }
}

/// How long to wait between re-peeks while fewer than 3 bytes have arrived
/// so far -- a single peek only ever returns what's *currently* in the
/// kernel receive buffer, so a `GET` split across TCP segments (e.g. `G`
/// then `ET ...`) must not be misclassified as "not a WebSocket client"
/// just because the first peek alone came up short.
const PEEK_RETRY_INTERVAL: Duration = Duration::from_millis(10);

/// `None` means `shutdown` fired before classification completed -- the
/// caller must disconnect without dispatching to either handler. `Some(_)`
/// is the ordinary classification result (`true` = WebSocket, `false` =
/// raw JSON Lines), exactly as before this became shutdown-aware.
///
/// MAN-45 remediate (code-review round 18, finding 3): before this fix,
/// this peek loop (up to `PEEK_TIMEOUT`, or `HANDSHAKE_TIMEOUT` once any
/// byte had arrived) never observed `shutdown` at all -- the exact gap
/// `telnet::handle_client`'s pre-login handshake had before round 17's
/// CR-1 fix, just on this file's side of the port split. A client that
/// connected and then stalled before completing (or ever starting) a WS
/// handshake held this task outside any `select!` loop for up to that full
/// budget, invisible to shutdown the whole time, with its already-
/// subscribed `rx` backlog abandoned uncounted if `Runtime::shutdown_timeout`
/// aborted it first. Racing each peek against `shutdown.changed()` keeps
/// this phase's contribution to shutdown latency close to zero, matching
/// telnet's fix and `SHUTDOWN_DRAIN_DEADLINE`'s (`manta-cli`) doc comment,
/// which now covers this file's pre-loop phase too.
async fn looks_like_websocket_handshake(
    socket: &TcpStream,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<bool> {
    let mut deadline = tokio::time::Instant::now() + PEEK_TIMEOUT;
    let mut peek_buf = [0u8; 3];
    let mut seen_any_bytes = false;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Some(false); // budget exhausted with < 3 bytes ever seen
        }
        let peek_result = tokio::select! {
            result = tokio::time::timeout(remaining, socket.peek(&mut peek_buf)) => result,
            _ = shutdown.changed() => return None,
        };
        match peek_result {
            Ok(Ok(n)) if n >= 3 => return Some(&peek_buf[..3] == b"GET"),
            Ok(Ok(0)) => return Some(false), // peer closed without sending anything
            Ok(Ok(_)) => {
                if !seen_any_bytes {
                    // Some evidence of an in-progress handshake (e.g. "G"
                    // arrived but "ET" hasn't yet) -- extend patience to
                    // the FULL handshake budget, not just the short
                    // no-bytes-yet PEEK_TIMEOUT, so a slow-arriving but
                    // genuine WS client isn't misclassified as raw JSON
                    // and handed to the raw-TCP handler, which then closes
                    // it once the rest of the HTTP request arrives as
                    // "unexpected client data" (round-14 review finding).
                    // A client that has sent NOTHING yet still only gets
                    // the original short PEEK_TIMEOUT, so a genuine raw
                    // JSON client (expected to send nothing at all) is
                    // still classified quickly, not delayed to the full
                    // handshake budget for no reason.
                    seen_any_bytes = true;
                    deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
                }
                tokio::time::sleep(PEEK_RETRY_INTERVAL).await;
            }
            Ok(Err(_)) | Err(_) => return Some(false),
        }
    }
}

#[tracing::instrument(
    name = "json_client",
    skip(socket, rx, ctx, log_enabled),
    fields(peer = %peer)
)]
async fn handle_tcp_client(
    mut socket: TcpStream,
    mut rx: broadcast::Receiver<JsonItem>,
    mut ctx: ClientCtx,
    peer: std::net::SocketAddr,
    log_enabled: bool,
) -> std::io::Result<()> {
    if log_enabled {
        tracing::info!("json_stream: raw TCP client connected");
    }
    if let Some(seq) = ctx.start_seq {
        let resume = ctx.bus.json_resume(None, None, seq);
        let hello = Hello::new(ctx.bus.session_id(), seq, resume.history_from, false);
        let line = serde_json::to_string(&hello).expect("Hello always serializes") + "\n";
        let written = tokio::select! {
            result = tokio::time::timeout(WRITE_TIMEOUT, socket.write_all(line.as_bytes())) => matches!(result, Ok(Ok(()))),
            _ = ctx.shutdown.changed() => {
                ctx.record_dropped_shutdown(crate::metrics::abandoned_spot_count(false, rx.len()));
                return Ok(());
            }
        };
        if !written {
            ctx.record_write_failed(crate::metrics::abandoned_spot_count(false, rx.len()));
            return Ok(());
        }
    }
    // This protocol is pure server push -- the client never needs to send
    // anything -- so this scratch buffer only exists to notice EOF/close;
    // any bytes a client does send are unexpected and simply discarded.
    let mut scratch = [0u8; 64];
    loop {
        tokio::select! {
            // MAN-45 remediate (round-19 P1 review finding): disabled once
            // `shutdown` is pending, so a backlogged client can't keep
            // winning this arm and performing further live writes before
            // the shutdown-drain arm below ever gets selected -- see
            // `telnet::handle_client`'s identical precondition for the full
            // rationale (`has_changed` only peeks; the drain arm still
            // fires normally).
            spot = rx.recv(), if !ctx.shutdown.has_changed().unwrap_or(true) => {
                match spot {
                    Ok(bus_spot) => {
                        if !ctx.admits(&bus_spot) {
                            continue;
                        }
                        let line = ctx.render(&bus_spot);
                        let write_result = tokio::time::timeout(WRITE_TIMEOUT, async {
                            socket.write_all(line.as_bytes()).await?;
                            socket.write_all(b"\n").await
                        })
                        .await
                        .unwrap_or_else(|_| Err(std::io::Error::new(ErrorKind::TimedOut, "write timed out")));
                        if write_result.is_err() {
                            // The write for THIS spot failed, plus
                            // whatever's still retained in `rx` is
                            // abandoned along with it -- a bare `?` here
                            // (the prior behavior) exited with neither
                            // counted anywhere (round-11 review finding).
                            // MAN-59 review round 2: returns Ok(()), not
                            // Err -- log it directly.
                            if log_enabled {
                                tracing::warn!("json_stream: spot write failed, disconnecting");
                            }
                            ctx.record_write_failed(
                                crate::metrics::abandoned_spot_count(true, rx.len()),
                            );
                            return Ok(());
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // `n` alone under-counts: this receiver is about
                        // to be disconnected (never drained further), so
                        // whatever it still has retained is lost too, not
                        // just what the channel already evicted (round-9
                        // review finding).
                        let lost = crate::bus::total_lag_loss(n, &rx);
                        if log_enabled {
                            tracing::warn!(lost, "json_stream: client lagged behind broadcast, disconnecting");
                        }
                        ctx.record_lagged(lost);
                        return Ok(());
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            // Detects the client closing the connection during a quiet
            // period -- without this, only `rx.recv()` is ever polled, so
            // a closed-but-idle client's task/socket/gauge would linger
            // until the next spot's write happened to fail.
            // Guarded for the same reason as the live-spot arm above --
            // once shutdown is pending, the drain arm is the only thing
            // this loop should still be able to select.
            read_result = socket.read(&mut scratch), if !ctx.shutdown.has_changed().unwrap_or(true) => {
                match read_result {
                    Ok(0) => {
                        if log_enabled {
                            tracing::info!("json_stream: raw TCP client disconnected");
                        }
                        return Ok(());
                    }
                    // Any non-EOF data is a protocol violation on this
                    // pure-server-push stream -- close instead of looping
                    // back to read again. Looping (the prior behavior)
                    // made this branch perpetually ready under a client
                    // that keeps sending data, starving the spot-write
                    // branch and burning CPU in a tight select! loop
                    // (round-5 review finding).
                    Ok(_) => {
                        if log_enabled {
                            tracing::warn!("json_stream: unexpected client data on pure-push stream, disconnecting");
                        }
                        return Ok(());
                    }
                    // MAN-59 review: a genuine socket read error (e.g. a
                    // connection reset) was previously swallowed into
                    // Ok(()) here with no log at all -- the task-boundary
                    // catch-all this handler's caller now applies can only
                    // report the disconnect reason when the error actually
                    // propagates.
                    Err(e) => return Err(e),
                }
            }
            // Explicit shutdown: drain whatever's already queued rather
            // than dropping it when the runtime forcibly tears down.
            _ = ctx.shutdown.changed() => {
                // MAN-45 (round-16 finding): this loop's OWN deadline --
                // see `telnet::handle_client`'s identical shutdown-drain
                // branch, and `tasks::CLIENT_DRAIN_DEADLINE`'s doc comment,
                // for the full rationale (a flat outer registry-wide
                // deadline can't scale with any one client's backlog
                // depth).
                //
                // A `Lagged(n)` mid-drain means this subscriber missed `n`
                // spots, not that the channel is empty -- there can still
                // be spots queued after the gap. Stopping on the first
                // `Err` (the prior behavior) silently dropped everything
                // from that point on without even recording the loss
                // (round-6 review finding).
                let drain_deadline = tokio::time::Instant::now() + ctx.drain_deadline;
                loop {
                    match rx.try_recv() {
                        Ok(bus_spot) => {
                            // MAN-610: the drain honours the spot policy,
                            // as the live arm does.
                            if !ctx.admits(&bus_spot) {
                                continue;
                            }
                            let line = ctx.render(&bus_spot);
                            // Checked BEFORE the write, not around it --
                            // see telnet's identical comment for why.
                            let remaining = drain_deadline
                                .saturating_duration_since(tokio::time::Instant::now());
                            let timed_out = remaining.is_zero()
                                || !matches!(
                                    tokio::time::timeout(WRITE_TIMEOUT.min(remaining), async {
                                        socket.write_all(line.as_bytes()).await?;
                                        socket.write_all(b"\n").await
                                    })
                                    .await,
                                    Ok(Ok(())),
                                );
                            if timed_out {
                                // The client's socket is presumably dead --
                                // further writes would just fail too, so
                                // stop draining and count what's abandoned
                                // (this failed spot plus anything still
                                // retained), rather than silently
                                // discarding the error and continuing to
                                // burn the write timeout on every remaining
                                // queued spot (round-12 review finding), or
                                // letting the outer registry-wide deadline
                                // abort this task mid-write once a
                                // multi-spot backlog exceeded it, also
                                // uncounted (round-16 review finding).
                                // MAN-59 review round 2: returns Ok(()),
                                // not Err -- log it directly.
                                if log_enabled {
                                    tracing::warn!(
                                        "json_stream: shutdown-drain write failed or ran out of budget, disconnecting"
                                    );
                                }
                                ctx.record_write_failed(
                                    crate::metrics::abandoned_spot_count(true, rx.len()),
                                );
                                return Ok(());
                            }
                        }
                        Err(broadcast::error::TryRecvError::Lagged(n)) => {
                            ctx.record_lagged(n);
                        }
                        Err(_) => break, // Empty or Closed: nothing left to drain
                    }
                }
                return Ok(());
            }
        }
    }
}

/// MAN-68 (PR #85 review round 8): classifies a `ws.next()` error as a
/// genuine protocol violation (a malformed frame, oversized message, bad
/// UTF-8, tungstenite's own attack detection -- worth charging to the
/// dedicated rejection budget) versus a routine transport-level
/// disconnect (`ConnectionClosed`/`AlreadyClosed`/`Io`/`Tls` -- an
/// ordinary reset, unclean close, or I/O error: mobile-network/NAT/proxy
/// churn, not a security-relevant rejection). Split out so this
/// classification is unit-testable without a real WebSocket handshake,
/// same as `uplink`'s own precedent for pulling policy logic out of an
/// I/O-bound function.
fn is_ws_protocol_violation(e: &tokio_tungstenite::tungstenite::Error) -> bool {
    use tokio_tungstenite::tungstenite::{error::ProtocolError, Error as WsError};
    match e {
        // MAN-68 (round 8): a peer that drops the raw TCP connection
        // without sending a WS close frame surfaces as THIS specific
        // `Protocol` sub-variant, not as `Io`/`ConnectionClosed` --
        // tungstenite classifies it as a protocol-layer error even though
        // it's exactly the same routine mobile/NAT/proxy disconnect the
        // round-7/8 split already carves out for `Io`/`ConnectionClosed`.
        // A blanket `Protocol(_)` match would still charge every one of
        // these routine resets to the rejection budget, defeating the
        // fix's own purpose.
        WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => false,
        WsError::Protocol(_) | WsError::Capacity(_) | WsError::Utf8(_) | WsError::AttackAttempt => {
            true
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
#[tracing::instrument(
    name = "ws_client",
    skip(
        socket,
        rx,
        ctx,
        peer_ip,
        ip_ping_limiter,
        log_enabled,
        rejection_log_limiter
    ),
    fields(peer = %peer)
)]
async fn handle_ws_client(
    socket: TcpStream,
    mut rx: broadcast::Receiver<JsonItem>,
    mut ctx: ClientCtx,
    peer: std::net::SocketAddr,
    peer_ip: IpAddr,
    ip_ping_limiter: IpRateLimiter,
    log_enabled: bool,
    rejection_log_limiter: IpRateLimiter,
) -> Result<(), WsClientError> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};

    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_INBOUND_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_INBOUND_WS_MESSAGE_BYTES));
    // MAN-45 remediate (code-review round 18, finding 3): races the
    // handshake against `shutdown.changed()` too -- the same gap as
    // `looks_like_websocket_handshake`'s, just the next step in a WS
    // client's connection lifecycle. Uses `ctx.shutdown` itself (not a
    // separate clone, unlike the classifying peek in `serve`): this is the
    // SAME receiver the loop below's own `_ = ctx.shutdown.changed() =>`
    // branch uses, and `select!` only marks a `watch::Receiver` as having
    // seen a change on whichever branch actually wins -- a shutdown
    // observed here consumes it and returns immediately, so there's
    // nothing left for the loop to double-observe; one that DOESN'T fire
    // here leaves the receiver exactly as unseen as before, so the loop's
    // branch still fires normally afterward.
    let mut request = None;
    let callback = ResumeHandshake {
        stream: ctx.stream,
        metrics: &ctx.metrics,
        resume_limiter: &ctx.resume_limiter,
        peer_ip,
        request: &mut request,
    };
    let ws_result = tokio::select! {
        result = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            tokio_tungstenite::accept_hdr_async_with_config(socket, callback, Some(ws_config)),
        ) => result,
        _ = ctx.shutdown.changed() => {
            if log_enabled {
                tracing::info!("json_stream: shutdown signalled during WS handshake, disconnecting");
            }
            ctx.record_dropped_shutdown(crate::metrics::abandoned_spot_count(false, rx.len()));
            return Ok(());
        }
    };
    let mut ws = match ws_result {
        Ok(Ok(ws)) => ws,
        Ok(Err(e)) => {
            if log_enabled {
                tracing::warn!(error = %e, "json_stream: WS handshake rejected");
            }
            ctx.record_failed_handshake(rx.len());
            return Err(WsClientError::Logged);
        }
        Err(_) => {
            if log_enabled {
                tracing::warn!("json_stream: WS handshake timed out");
            }
            ctx.record_failed_handshake(rx.len());
            return Err(WsClientError::Logged);
        }
    };
    if log_enabled {
        tracing::info!("json_stream: WS client connected");
    }
    if let Some(seq) = ctx.start_seq {
        let since = request.as_ref().map(|r| r.since);
        let resume = ctx.bus.json_resume(
            request.as_ref().and_then(|r| r.session.as_deref()),
            since,
            seq,
        );
        let metric = match resume.outcome {
            ResumeOutcome::NoRequest => None,
            ResumeOutcome::Resumed => Some(ResumeMetricOutcome::Resumed),
            ResumeOutcome::Gap => Some(ResumeMetricOutcome::Gap),
            ResumeOutcome::Reset => Some(ResumeMetricOutcome::Reset),
        };
        if let Some(outcome) = metric {
            ctx.metrics.record_json_stream_resume(outcome);
            if log_enabled {
                tracing::info!(
                    outcome = outcome.label(),
                    since,
                    replayed = resume.records.len(),
                    "json_stream: resume"
                );
            }
        }
        let hello = Hello::new(
            ctx.bus.session_id(),
            seq,
            resume.history_from,
            resume.outcome == ResumeOutcome::Resumed,
        );
        let text = serde_json::to_string(&hello).expect("Hello always serializes");
        let written = tokio::select! {
            result = tokio::time::timeout(WRITE_TIMEOUT, ws.send(Message::Text(text.into()))) => matches!(result, Ok(Ok(()))),
            _ = ctx.shutdown.changed() => {
                ctx.metrics.record_json_stream_replay_abandoned(resume.records.len() as u64);
                ctx.record_dropped_shutdown(crate::metrics::abandoned_spot_count(false, rx.len()));
                return Ok(());
            }
        };
        if !written {
            ctx.metrics
                .record_json_stream_replay_abandoned(resume.records.len() as u64);
            ctx.record_write_failed(crate::metrics::abandoned_spot_count(false, rx.len()));
            return Ok(());
        }
        for (index, item) in resume.records.iter().enumerate() {
            let remaining = (resume.records.len() - index) as u64;
            if ctx.shutdown.has_changed().unwrap_or(true) {
                ctx.metrics.record_json_stream_replay_abandoned(remaining);
                break; // Leave the watch change unseen so the live backlog drains below.
            }
            if !ctx.admits(item) {
                continue;
            }
            let text = ctx.render(item);
            if !matches!(
                tokio::time::timeout(WRITE_TIMEOUT, ws.send(Message::Text(text.into()))).await,
                Ok(Ok(()))
            ) {
                ctx.metrics.record_json_stream_replay_abandoned(remaining);
                ctx.record_write_failed(crate::metrics::abandoned_spot_count(false, rx.len()));
                return Ok(());
            }
        }
    }
    let mut ping_limiter = crate::rate_limit::RateLimiter::new(MAX_INBOUND_PINGS, PING_RATE_WINDOW);
    loop {
        tokio::select! {
            // MAN-45 remediate (round-19 P1 review finding): disabled once
            // `shutdown` is pending -- see `telnet::handle_client`'s
            // identical precondition for the full rationale.
            spot = rx.recv(), if !ctx.shutdown.has_changed().unwrap_or(true) => {
                match spot {
                    Ok(bus_spot) => {
                        if !ctx.admits(&bus_spot) {
                            continue;
                        }
                        let text = ctx.render(&bus_spot);
                        let write_result =
                            tokio::time::timeout(WRITE_TIMEOUT, ws.send(Message::Text(text.into())))
                                .await;
                        let write_failed = !matches!(write_result, Ok(Ok(())));
                        if write_failed {
                            // The write for THIS spot failed, plus
                            // whatever's still retained in `rx` is
                            // abandoned along with it -- a bare `?` here
                            // (the prior behavior) exited with neither
                            // counted anywhere (round-11 review finding).
                            // MAN-59 review round 2: returns Ok(()), not
                            // Err -- log it directly.
                            if log_enabled {
                                tracing::warn!("json_stream: WS spot write failed, disconnecting");
                            }
                            ctx.record_write_failed(
                                crate::metrics::abandoned_spot_count(true, rx.len()),
                            );
                            return Ok(());
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // See the TCP handler's identical Lagged branch
                        // above for why `n` alone under-counts.
                        let lost = crate::bus::total_lag_loss(n, &rx);
                        if log_enabled {
                            tracing::warn!(lost, "json_stream: WS client lagged behind broadcast, disconnecting");
                        }
                        ctx.record_lagged(lost);
                        return Ok(());
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            // Guarded like the live-spot arm above: this arm's Ping branch
            // writes a Pong (its own `WRITE_TIMEOUT`), so a client pinging
            // in a tight loop could otherwise keep deferring the drain arm
            // indefinitely after shutdown was signalled.
            frame = ws.next(), if !ctx.shutdown.has_changed().unwrap_or(true) => {
                match frame {
                    Some(Ok(Message::Close(_))) | None => {
                        if log_enabled {
                            tracing::info!("json_stream: WS client disconnected");
                        }
                        return Ok(());
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        // A Ping IS legitimate client behavior, unlike
                        // Pong/Text/Binary below -- but replying to an
                        // UNLIMITED sequence of them keeps this arm
                        // perpetually ready the same way those did
                        // (round-13 review finding). A RATE budget, not a
                        // lifetime total -- a lifetime cap would disconnect
                        // a well-behaved long-running client just for
                        // staying connected a long time (round-14 review
                        // finding).
                        // Checked in addition to (never instead of) the
                        // per-connection budget above -- MAN-57: without
                        // this, a source opening several connections gets
                        // an independent full Ping budget on each one,
                        // multiplying the intended per-source rate by
                        // however many connections it holds.
                        if !ping_limiter.allow() || !ip_ping_limiter.allow(peer_ip) {
                            // MAN-68 (round 7): the dedicated rejection
                            // budget, not `log_enabled` -- see
                            // REJECTION_LOG_MAX_PER_WINDOW's doc comment.
                            if rejection_log_limiter.allow(peer_ip) {
                                tracing::warn!("json_stream: client exceeded Ping rate budget, disconnecting");
                            }
                            return Ok(());
                        }
                        let write_result =
                            tokio::time::timeout(WRITE_TIMEOUT, ws.send(Message::Pong(payload)))
                                .await;
                        if !matches!(write_result, Ok(Ok(()))) {
                            // MAN-45 (round-16 review finding): a bare `?`
                            // here (the prior behavior) returned Err
                            // straight out of the handler, abandoning
                            // everything still retained in `rx` without
                            // counting any of it -- the last write site in
                            // this file that used to do that after
                            // rounds 11-15 converted the rest. No spot was
                            // in flight (this is a control frame), so only
                            // the retained backlog is charged -- same shape
                            // as telnet's filter-ack site.
                            //
                            // Validation round 17 (CR-4): `telnet.rs`'s
                            // pre-login prompt and banner writes are now
                            // shutdown-aware and charge their own retained
                            // `rx` backlog on that path (CR-1), but still
                            // propagate a genuine (non-shutdown) write I/O
                            // error via bare `?`, uncounted -- a real,
                            // still-open gap, just no longer the ONLY one
                            // this comment's original "last write site"
                            // claim implied. Left as-is: narrower in scope
                            // than CR-1/CR-2/CR-3, and it fires only on an
                            // already-failing socket during a phase before
                            // the client has ever received a spot.
                            if log_enabled {
                                tracing::warn!("json_stream: WS Pong write failed, disconnecting");
                            }
                            ctx.record_write_failed(
                                crate::metrics::abandoned_spot_count(false, rx.len()),
                            );
                            return Ok(());
                        }
                    }
                    // This server never sends Ping, so ANY inbound Pong is
                    // unsolicited -- treat it the same as Text/Binary
                    // below, not as harmless. Silently ignoring it (the
                    // prior behavior) let a client flood valid small Pong
                    // frames and kept this arm perpetually ready, recreating
                    // the exact CPU-exhaustion loop the Text/Binary
                    // rejection was meant to close off (round-7 review
                    // finding).
                    Some(Ok(Message::Pong(_))) => {
                        if log_enabled {
                            tracing::warn!("json_stream: unsolicited Pong on pure-push stream, disconnecting");
                        }
                        return Ok(());
                    }
                    // Text/Binary/raw Frame: this stream is pure server
                    // push, so any application-data frame is a protocol
                    // violation -- disconnect rather than ignore. Bounding
                    // each message's SIZE (MAX_INBOUND_WS_MESSAGE_BYTES)
                    // isn't enough on its own: a client sending an
                    // unbounded SEQUENCE of small messages kept this arm
                    // perpetually ready, burning CPU indefinitely (round-6
                    // review finding).
                    Some(Ok(_)) => {
                        if log_enabled {
                            tracing::warn!("json_stream: unexpected data frame on pure-push stream, disconnecting");
                        }
                        return Ok(());
                    }
                    Some(Err(e)) => {
                        // MAN-68 (round 8): `ws.next()` returning `Err`
                        // covers BOTH a genuine protocol violation (a
                        // malformed frame, oversized message, bad UTF-8)
                        // AND an ordinary transport-level disconnect (a
                        // reset, an unclean close, an I/O error) -- the
                        // latter is routine mobile-network/NAT/proxy
                        // churn, not a security-relevant rejection, and
                        // charging it to the dedicated rejection budget
                        // would let 30 routine disconnects from one IP
                        // exhaust the very budget this change exists to
                        // protect (the same class of gap round 7 already
                        // fixed for the Ping-budget/malformed-frame
                        // sites). Only a genuine protocol-shaped error
                        // consumes the rejection budget; a transport error
                        // is a routine lifecycle event.
                        let is_protocol_violation = is_ws_protocol_violation(&e);
                        let should_log = if is_protocol_violation {
                            rejection_log_limiter.allow(peer_ip)
                        } else {
                            log_enabled
                        };
                        if should_log {
                            if is_protocol_violation {
                                tracing::warn!(error = %e, "json_stream: malformed WS frame, disconnecting");
                            } else {
                                tracing::info!(error = %e, "json_stream: WS client disconnected (transport error)");
                            }
                        }
                        return Ok(());
                    }
                }
            }
            // Explicit shutdown: drain whatever's already queued rather
            // than dropping it when the runtime forcibly tears down.
            _ = ctx.shutdown.changed() => {
                // MAN-45 (round-16 finding): this loop's OWN deadline --
                // see the TCP handler's identical shutdown-drain branch
                // above, `telnet::handle_client`'s, and
                // `tasks::CLIENT_DRAIN_DEADLINE`'s doc comment, for the
                // full rationale. See the TCP handler's identical
                // shutdown-drain branch above for why `Lagged` must not
                // stop the drain.
                let drain_deadline = tokio::time::Instant::now() + ctx.drain_deadline;
                loop {
                    match rx.try_recv() {
                        Ok(bus_spot) => {
                            // MAN-610: the drain honours the spot policy,
                            // as the live arm does.
                            if !ctx.admits(&bus_spot) {
                                continue;
                            }
                            let text = ctx.render(&bus_spot);
                            // Checked BEFORE the write, not around it --
                            // see telnet's identical comment for why.
                            let remaining = drain_deadline
                                .saturating_duration_since(tokio::time::Instant::now());
                            let timed_out = remaining.is_zero()
                                || !matches!(
                                    tokio::time::timeout(
                                        WRITE_TIMEOUT.min(remaining),
                                        ws.send(Message::Text(text.into())),
                                    )
                                    .await,
                                    Ok(Ok(())),
                                );
                            if timed_out {
                                // See the TCP handler's identical
                                // shutdown-drain branch for why a failed or
                                // budget-exhausted write stops the drain
                                // instead of silently continuing (round-12
                                // review finding), and does so with its own
                                // deadline rather than only the outer
                                // registry-wide one (round-16 review
                                // finding).
                                // MAN-59 review round 2: returns Ok(()),
                                // not Err -- log it directly.
                                if log_enabled {
                                    tracing::warn!(
                                        "json_stream: WS shutdown-drain write failed or ran out of budget, disconnecting"
                                    );
                                }
                                ctx.record_write_failed(
                                    crate::metrics::abandoned_spot_count(true, rx.len()),
                                );
                                return Ok(());
                            }
                        }
                        Err(broadcast::error::TryRecvError::Lagged(n)) => {
                            ctx.record_lagged(n);
                        }
                        Err(_) => break,
                    }
                }
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::{
        error::{CapacityError, ProtocolError},
        Error as WsError,
    };

    #[test]
    fn parse_resume_query_table() {
        for q in [None, Some(""), Some("foo=1"), Some("session=12")] {
            assert_eq!(parse_resume_query(q), Ok(None));
        }
        for (q, session, since) in [
            ("since=0", None, 0),
            ("session=12&since=007", Some("12"), 7),
            ("since=12&session=9&x=y", Some("9"), 12),
        ] {
            assert_eq!(
                parse_resume_query(Some(q)),
                Ok(Some(ResumeRequest {
                    session: session.map(String::from),
                    since
                }))
            );
        }
        for q in [
            "since=abc",
            "since=",
            "since",
            "since=-1",
            "since=+1",
            "since=18446744073709551616",
            "since=1&since=2",
        ] {
            assert_eq!(
                parse_resume_query(Some(q)),
                Err("since must be a whole number")
            );
        }
        assert_eq!(
            parse_resume_query(Some("session=1&session=2&since=1")),
            Err("session given more than once")
        );
    }

    #[test]
    fn hello_serialises_in_contract_order() {
        let h = Hello::new("1791719990000000000".into(), 41, 1, false);
        assert_eq!(
            serde_json::to_string(&h).unwrap(),
            r#"{"kind":"hello","schema":"stream.v1","session":"1791719990000000000","seq":41,"historyFrom":1,"resumed":false}"#
        );
    }

    #[test]
    fn every_hello_field_is_documented_in_spot_schema() {
        let h = Hello::new("0".into(), 0, 1, false);
        let line = serde_json::to_string(&h).unwrap();
        let v = serde_json::to_value(&h).unwrap();
        let mut keys: Vec<_> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_by_key(|k| line.find(&format!("\"{k}\":")).unwrap());
        let schema = include_str!("../../../docs/SPOT-SCHEMA.md").replace("\r\n", "\n");
        let section = schema
            .split_once("\n## `hello` record\n")
            .unwrap()
            .1
            .split("\n## ")
            .next()
            .unwrap();
        let rows: Vec<_> = section
            .lines()
            .filter_map(|l| l.strip_prefix("- `"))
            .filter_map(|l| l.split_once("` ("))
            .map(|(k, _)| k)
            .collect();
        assert_eq!(rows, keys);
        assert!(section.contains("all 6 keys"));
    }

    /// MAN-68, PR #85 review round 8: a genuine protocol-shaped error
    /// must be classified as a rejection worth its own audit budget.
    #[test]
    fn protocol_shaped_errors_are_classified_as_violations() {
        assert!(is_ws_protocol_violation(&WsError::Protocol(
            ProtocolError::WrongHttpMethod
        )));
        assert!(is_ws_protocol_violation(&WsError::Capacity(
            CapacityError::MessageTooLong {
                size: 100,
                max_size: 10,
            }
        )));
        assert!(is_ws_protocol_violation(&WsError::Utf8(String::new())));
        assert!(is_ws_protocol_violation(&WsError::AttackAttempt));
    }

    /// A transport-level disconnect must NOT be classified as a
    /// violation -- these are routine mobile-network/NAT/proxy churn, and
    /// charging them to the dedicated rejection budget would defeat the
    /// whole point of round 7's fix (see `is_ws_protocol_violation`'s doc
    /// comment).
    #[test]
    fn transport_level_errors_are_not_classified_as_violations() {
        assert!(!is_ws_protocol_violation(&WsError::ConnectionClosed));
        assert!(!is_ws_protocol_violation(&WsError::AlreadyClosed));
        assert!(!is_ws_protocol_violation(&WsError::Io(
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset by peer")
        )));
    }

    /// MAN-68, PR #85 review round 8: a peer that drops the raw TCP
    /// connection without a WS close frame surfaces as this SPECIFIC
    /// `Protocol` sub-variant, not `Io`/`ConnectionClosed` -- a blanket
    /// `Protocol(_)` match (this function's first version) would still
    /// misclassify it as a rejection, letting routine disconnects exhaust
    /// the budget the round-7/8 split exists to protect.
    #[test]
    fn reset_without_closing_handshake_is_not_classified_as_a_violation() {
        assert!(!is_ws_protocol_violation(&WsError::Protocol(
            ProtocolError::ResetWithoutClosingHandshake
        )));
    }

    /// MAN-316: a `cty.dat` refresh reaches a client that is already
    /// connected. The same `ClientCtx` renders an unallocated `QQ9ZZZ` with
    /// the unknown-geography sentinels, then, once the refresher stores a
    /// table that allocates QQ9, with that entity's continent and CQ zone
    /// for the next publication. A spot already delivered replays unchanged.
    #[test]
    fn render_uses_the_current_cty_table() {
        use crate::spot_message::{UNKNOWN_CONTINENT, UNKNOWN_CQ_ZONE, UNKNOWN_DXCC};
        use manta_spot::{cty, scp, Spot, SpotType};

        const QQ9: &str = "Test DXpedition: 14: 27: EU: 50.0: -5.0: 0.0: QQ9:\n QQ9;\n";
        let lists = Arc::new(ReferenceLists::new(
            Arc::new(cty::Table::bundled()),
            Arc::new(scp::Set::bundled()),
            std::sync::Arc::new(manta_spot::pattern::Table::bundled()),
        ));
        let (_shutdown_tx, shutdown) = watch::channel(false);
        let ctx = ClientCtx {
            bus: Arc::new(SpotBus::new(48_000.0, std::time::SystemTime::UNIX_EPOCH, 1)),
            metrics: Arc::new(Metrics::new()),
            lists: lists.clone(),
            station_call: "W3XYZ".to_string(),
            station_location: None,
            decoder_version: "manta-test".to_string(),
            shutdown,
            drain_deadline: Duration::from_secs(1),
            stream: StreamKind::Spots,
            spot_policy: manta_spot::SpotPolicy::Permissive,
            start_seq: None,
            resume_limiter: IpRateLimiter::new(MAX_RESUMES_PER_IP, RESUME_RATE_WINDOW),
        };
        let publication = |seq: u64| JsonItem::Spot {
            seq,
            spot: crate::bus::BusSpot {
                spot: Spot {
                    callsign: "QQ9ZZZ".to_string(),
                    freq_hz: 14_025_000.0,
                    snr_db: 20.0,
                    wpm: 25.0,
                    spot_type: SpotType::Cq,
                    confidence: 0.9,
                    emission_state: manta_spot::EmissionState::Confirmed,
                    policy_level: manta_spot::SpotPolicy::Canonical,
                    track_id: 1,
                    sample_ts: 0,
                    rst: None,
                    qrl_query: false,
                    mode: manta_spot::SpotMode::Cw,
                    baud: None,
                },
                occurrence_count: 1,
            },
            rendered: Arc::default(),
        };
        let parse = |line: &str| -> serde_json::Value {
            serde_json::from_str(line).expect("render emits JSON")
        };

        let delivered = publication(1);
        // The history keeps a clone of the item the broadcast carried.
        let replayed = delivered.clone();
        let first_line = ctx.render(&delivered);
        let before = parse(&first_line);
        assert_eq!(before["dxDxcc"], UNKNOWN_DXCC);
        assert_eq!(before["dxContinent"], UNKNOWN_CONTINENT);
        assert_eq!(before["dxCqZone"], UNKNOWN_CQ_ZONE);
        assert!(before["dxLat"].is_null(), "{before}");

        lists.cty.store(Arc::new(cty::Table::parse(&format!(
            "{}{QQ9}",
            manta_spot::CTY_DAT
        ))));
        let after = parse(&ctx.render(&publication(2)));
        assert_eq!(after["dxContinent"], "EU", "{after}");
        assert_eq!(after["dxCqZone"], 14, "{after}");
        assert!(!after["dxLat"].is_null(), "{after}");

        // MAN-137: a resumed client gets the record it would have got live,
        // byte for byte, not a re-rendering against the swapped table.
        assert_eq!(ctx.render(&replayed), first_line);
    }
}
