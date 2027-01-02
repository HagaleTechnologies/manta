//! Minimal HTTP server exposing `Metrics::render_prometheus_text` on
//! `GET /metrics` and `Metrics::health_at` on `GET /healthz` (MAN-128).
//! ARCHITECTURE §8: "Prometheus text endpoint (feature `metrics`)."
//! Hand-rolled rather than pulling in a full HTTP framework -- two static
//! text responses to two paths is the entire surface.

use crate::bounded_io::{read_line_bounded, Utf8Tail};
use crate::metrics::Metrics;
use crate::rate_limit::IpRateLimiter;
use crate::status_doc::StatusDoc;
use crate::tasks::{ConnectionLimiter, IpQuota};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// Publicly reachable whenever an operator widens `metrics_bind_addr`
/// (MAN-132; loopback by default), so both bounds below matter: an
/// unauthenticated client must not be able to hold this connection's task
/// open by trickling headers, one every few seconds, forever.
const MAX_HEADER_LINES: usize = 100;
/// One absolute deadline for reading the ENTIRE header block (request line
/// through the blank line that ends it) -- not restarted per line. A
/// per-line timeout (the prior behavior) let a client send one short
/// header roughly every (timeout - epsilon) seconds and hold the
/// connection's socket/task open for up to `MAX_HEADER_LINES *
/// HEADER_READ_TIMEOUT`, nearly 50 minutes at the old 30s-per-line/100-line
/// bound -- many such connections could exhaust file descriptors (round-7
/// review finding).
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the accept loop backs off after a failed `accept()` before
/// retrying -- a persistent resource error (e.g. `EMFILE`) makes
/// `accept()` return immediately, and retrying with no delay turns this
/// into a tight loop that starves other tasks on the same runtime.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);
/// Upper bound on concurrently in-flight `/metrics` requests. Each is
/// short-lived (one request, one response, connection closed), but with no
/// cap at all an unauthenticated client could still open connections
/// without bound, each holding a socket and a tracked task open for up to
/// `HEADER_READ_TIMEOUT` (round-15 review finding). A much smaller budget
/// than the spot-stream listeners -- legitimate traffic here is a
/// low-cardinality set of Prometheus scrapers, not end-user clients.
pub const MAX_METRICS_CONNECTIONS: usize = 64;
/// Upper bound on concurrently admitted `/metrics` connections from a
/// SINGLE source IP (MAN-61, `docs/DECISIONS/2026-09-03-man61-per-ip-
/// connection-quota.md`, scope-expanded from the telnet/JSON finding in
/// PR #76 review round 2): each permit is held for up to
/// `HEADER_READ_TIMEOUT` even for a client sending an incomplete request,
/// so one unauthenticated peer continuously opening and holding
/// connections just under that deadline could occupy all
/// `MAX_METRICS_CONNECTIONS` permits, denying every legitimate Prometheus
/// scrape. A smaller value than the spot-stream listeners' per-IP cap --
/// legitimate traffic here is a low-cardinality set of scrapers, not
/// end-user clients (matching `MAX_METRICS_CONNECTIONS`'s own,
/// proportionally smaller, total ceiling).
pub const MAX_METRICS_CONNECTIONS_PER_IP: usize = 8;

/// Aggregate per-source-IP budget on COMPLETED requests (MAN-64, PR #76
/// review round 7). `ConnectionLimiter`/`IpQuota` above bound how many
/// connections one source holds AT ONCE, and `HEADER_READ_TIMEOUT` bounds
/// how long an INCOMPLETE request may hold one -- neither bounds how many
/// complete requests a fast, COOPERATIVE client drives through this
/// listener over time: `handle_request` releases its permit the instant
/// the response closes, so a peer that reopens, scrapes, and closes as
/// fast as the network allows never occupies a permit long enough to be
/// declined by either of those, while still costing one full
/// `render_prometheus_text()` plus response write per round trip. The
/// opposite failure mode to MAN-61's quiet, permit-holding client on this
/// same listener.
///
/// Unlike telnet/JSON (MAN-57) there is deliberately NO per-connection
/// `RateLimiter` tier here: this endpoint answers exactly one request per
/// connection (`Connection: close`, see `handle_request`), so a
/// per-connection budget would be a budget of one and bound nothing
/// `IpQuota` doesn't already bound. The shared, IP-keyed tier below is the
/// entire mechanism. It is charged before routing, so `GET /healthz`
/// (MAN-128) draws on the same per-IP budget as `GET /metrics`: a load
/// balancer polling `/healthz` from a scraper's address shares its 60.
/// EOF and header-read failures also consume budget, but are not refused
/// based on it. The check bounds normal response rendering and body writes;
/// acceptance, task creation, header reads and 429 writes still run for
/// over-budget peers.
///
/// 60 per 60s is roughly 5x the tightest realistic scrape load (a 5s-
/// interval Prometheus scraper is 12/min), leaving room for several
/// independent scrapers or a federation setup behind one IP while limiting
/// full responses. A 60s window rather than telnet's 10s
/// because scrape traffic is periodic at minute granularity -- a short
/// window with a small count would false-positive whenever two scrapers'
/// intervals happen to align.
pub const MAX_METRICS_REQUESTS_PER_IP: u32 = 60;
pub const METRICS_REQUEST_RATE_WINDOW: Duration = Duration::from_secs(60);

/// MAN-59 review round 2: same rationale as `telnet::QUOTA_REJECT_LOG_MAX_PER_WINDOW`
/// -- this warning runs on every rejected socket, before any request rate
/// limiter, so a source completing repeated handshakes despite holding
/// its allotment could otherwise flood the log sink unbounded.
const QUOTA_REJECT_LOG_MAX_PER_WINDOW: u32 = 1;
const QUOTA_REJECT_LOG_WINDOW: Duration = Duration::from_secs(60);

/// MAN-59 review round 4: rounds 2-3 each found one more individually
/// un-gated audit-log call site in this file (the quota-reject warning,
/// then the 404-reject warning, and round 4 found the header-rejection
/// warning STILL wasn't wired to the round-3 limiter, plus this file's
/// own task-boundary catch-all was never covered either) -- see
/// `telnet::CONNECTION_LOG_MAX_PER_WINDOW`'s doc comment for the full
/// "reconsider the fix strategy" rationale. Replaces the narrower,
/// round-3-only `REJECTED_REQUEST_LOG_*`/`rejected_request_log_limiter`:
/// ONE budget covers header rejections, the 404 rejection, and the
/// task-boundary catch-all alike, so there's no longer a second limiter
/// to remember to wire a future call site into.
///
/// Round 5 correction: UNLIKE `telnet`/`json_stream` (where an admitted
/// connection always logs at least a connect event, so deciding the
/// budget once per connection never wastes it), most connections here
/// are successful scrapes that log NOTHING at all -- deciding this once
/// at admission time (the original round-4 shape) would silently spend a
/// budget slot on connections that were never going to produce a log
/// line, letting a source burn through its window on harmless scrapes
/// and then flood rejections for free for the rest of it. Consulted
/// LAZILY at each actual warning site in `handle_request` instead of
/// once per connection.
const CONNECTION_LOG_MAX_PER_WINDOW: u32 = 30;
const CONNECTION_LOG_WINDOW: Duration = Duration::from_secs(60);

pub async fn serve(
    listener: TcpListener,
    metrics: Arc<Metrics>,
    limiter: ConnectionLimiter,
    ip_quota: IpQuota,
    ip_request_limiter: IpRateLimiter,
) {
    let quota_reject_log_limiter =
        IpRateLimiter::new(QUOTA_REJECT_LOG_MAX_PER_WINDOW, QUOTA_REJECT_LOG_WINDOW);
    crate::rate_limit::spawn_stale_entry_reaper(quota_reject_log_limiter.clone());
    let connection_log_limiter =
        IpRateLimiter::new(CONNECTION_LOG_MAX_PER_WINDOW, CONNECTION_LOG_WINDOW);
    crate::rate_limit::spawn_stale_entry_reaper(connection_log_limiter.clone());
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
                tracing::warn!(ip = %peer.ip(), "metrics_http: per-IP connection quota exceeded, declining");
            }
            continue;
        };
        // Blocks the accept loop itself until capacity is available -- a
        // flood beyond `MAX_METRICS_CONNECTIONS` is left waiting in the
        // OS's own connection backlog rather than ever being admitted or
        // tracked at all (round-15 review finding).
        let Ok(permit) = limiter.clone().acquire_owned().await else {
            continue; // limiter closed: unreachable in practice, never panics
        };
        let metrics = metrics.clone();
        // MAN-59 review round 5: unlike telnet/json_stream (where an
        // admitted connection ALWAYS logs at least a connect event), most
        // admitted connections here are successful scrapes that
        // deliberately emit NOTHING -- deciding this once per connection
        // (the round-4 pattern) would silently spend budget on connections
        // that were never going to log anything, letting a source use up
        // its whole window on harmless scrapes and then flood rejections
        // for free. `connection_log_limiter` is consulted LAZILY at each
        // actual warn site below instead, right when there's a real event
        // to charge for.
        let connection_log_limiter = connection_log_limiter.clone();
        let ip_request_limiter = ip_request_limiter.clone();
        tokio::spawn(async move {
            let _permit = permit; // held for the connection's lifetime
            let _ip_guard = ip_guard; // held for the connection's lifetime
            let result = handle_request(
                socket,
                metrics,
                peer,
                connection_log_limiter.clone(),
                ip_request_limiter,
            )
            .await;
            // MAN-59 review round 3: successful requests are deliberately
            // not logged (Prometheus scrapes this every 10-30s -- pure
            // noise), so a connection that resets mid-response or times
            // out on write would otherwise produce no audit event at
            // all, unlike telnet/json_stream's equivalent catch-all.
            if let Err(e) = &result {
                if connection_log_limiter.allow(peer.ip()) {
                    tracing::warn!(peer = %peer, error = %e, "metrics_http: request task ended with an error");
                }
            }
        });
    }
}

/// Reads the request line plus up to `MAX_HEADER_LINES` header lines (we
/// don't need the headers themselves, just to consume them off the wire).
/// Returns `true` if the connection hit EOF before a request line arrived.
/// Deliberately takes no timeout itself -- the caller wraps the whole call
/// in ONE `tokio::time::timeout`, so this reads with no per-line deadline
/// and the outer timeout is what actually bounds total time spent here.
async fn read_headers<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    request_line: &mut String,
) -> std::io::Result<bool> {
    let mut tail = Utf8Tail::default();
    if read_line_bounded(reader, request_line, &mut tail).await? == 0 {
        return Ok(true);
    }
    for _ in 0..MAX_HEADER_LINES {
        let mut line = String::new();
        let n = read_line_bounded(reader, &mut line, &mut tail).await?;
        if n == 0 || line == "\r\n" {
            break;
        }
    }
    Ok(false)
}

pub(crate) struct Response {
    pub status: &'static str,
    pub content_type: &'static str,
    pub body: String,
}

/// The path of a `GET` request line, minus any query string (MAN-44):
/// `"GET /status?x=1 HTTP/1.1\r\n"` -> `Some("/status")`. Any other
/// method yields `None`. Tolerating a query string matters because some
/// scrapers append one, and `starts_with("GET /metrics ")` rejected it.
fn parse_get_path(request_line: &str) -> Option<&str> {
    let rest = request_line.strip_prefix("GET ")?;
    let raw_path = rest.split(' ').next()?;
    Some(raw_path.split('?').next().unwrap_or(raw_path))
}

/// Pure request routing (MAN-128, MAN-44): `GET /metrics` renders the
/// Prometheus text body. `GET /healthz` evaluates `Metrics::health_at(now)`
/// and returns `200`/`ok` or `503`/`unhealthy` plus the per-check reasons.
/// `GET /status` returns the versioned JSON `status_doc::StatusDoc` that
/// `manta status` renders. Everything else 404s. Pure and synchronous (no
/// socket I/O) so it's directly unit-testable.
pub(crate) fn route(request_line: &str, metrics: &Metrics, now: std::time::Instant) -> Response {
    match parse_get_path(request_line) {
        Some("/metrics") => Response {
            status: "200 OK",
            content_type: "text/plain; version=0.0.4",
            body: metrics.render_prometheus_text(),
        },
        Some("/healthz") => {
            let report = metrics.health_at(now);
            Response {
                status: if report.healthy {
                    "200 OK"
                } else {
                    "503 Service Unavailable"
                },
                content_type: "text/plain; charset=utf-8",
                body: report.render_text(),
            }
        }
        Some("/status") => Response {
            status: "200 OK",
            content_type: "application/json",
            body: StatusDoc::from_metrics(metrics).to_json(),
        },
        _ => Response {
            status: "404 Not Found",
            content_type: "text/plain; version=0.0.4",
            body: String::new(),
        },
    }
}

async fn handle_request(
    socket: tokio::net::TcpStream,
    metrics: Arc<Metrics>,
    peer: std::net::SocketAddr,
    connection_log_limiter: IpRateLimiter,
    ip_request_limiter: IpRateLimiter,
) -> std::io::Result<()> {
    let (rd, mut wr) = socket.into_split();
    let mut reader = BufReader::new(rd);

    let mut request_line = String::new();
    let headers_result = tokio::time::timeout(
        HEADER_READ_TIMEOUT,
        read_headers(&mut reader, &mut request_line),
    )
    .await;
    let eof = match headers_result {
        Ok(Ok(eof)) => eof,
        Ok(Err(e)) => {
            // MAN-59 review round 4: was previously ungated, unlike the
            // sibling 404-rejection warning below -- both now share the
            // one connection-level budget. Round 5: charged lazily, right
            // here, not pre-decided at connection-admission time -- see
            // `serve`'s own comment for why.
            if connection_log_limiter.allow(peer.ip()) {
                tracing::warn!(peer = %peer, error = %e, "metrics_http: header read rejected (oversized/malformed line), disconnecting");
            }
            // MAN-64: malformed attempts consume the same budget as
            // complete requests. The result is ignored because this
            // connection is already ending. This can deny later complete
            // requests their normal responses; it does not throttle
            // repeated connect/oversized-line/close attempts or their
            // accept, task and header-read costs.
            ip_request_limiter.allow(peer.ip());
            // MAN-64 remediation (round 9, PR #76 review): `Ok(())`, not
            // `Err(e)` -- this rejection is already logged above, and
            // `serve`'s task-boundary catch-all logs every `Err` too,
            // which was double-logging this event and burning two of the
            // 30-per-60s `connection_log_limiter` slots per rejection
            // instead of one. Matches the 429 path's log-once shape below.
            return Ok(());
        }
        Err(_) => {
            if connection_log_limiter.allow(peer.ip()) {
                tracing::warn!(peer = %peer, "metrics_http: header read timed out, disconnecting");
            }
            // MAN-64: charge the timeout against the budget for later
            // complete requests. As above, the ignored result does not
            // limit acceptance or task creation for subsequent connections.
            ip_request_limiter.allow(peer.ip());
            // MAN-64 remediation (round 9): `Ok(())`, not `Err` -- see the
            // sibling header-read-error branch above for why.
            return Ok(());
        }
    };
    if eof {
        // MAN-64: EOF consumes budget just like the header failures above.
        // The return value is unused: this connection is already ending.
        // Empty attempts can exhaust the budget for later complete requests,
        // but their own acceptance and per-connection work are not throttled.
        ip_request_limiter.allow(peer.ip());
        return Ok(());
    }

    // MAN-64: every complete request is charged, including unmatched paths,
    // as telnet charges a command whether or not it parses. Over-budget
    // requests skip routing and normal body rendering/writes, but still
    // cost acceptance, a task, header reads and an empty 429 response.
    // The three non-request exits above charge once and return before this
    // check; they consume budget without enforcing it on those attempts.
    if !ip_request_limiter.allow(peer.ip()) {
        // Lazily, at the warn site, on the single connection-level log
        // budget -- MAN-59 rounds 4/5: one budget for every warn site in
        // this file, spent only when there is a real event to charge for.
        if connection_log_limiter.allow(peer.ip()) {
            tracing::warn!(peer = %peer, "metrics_http: per-IP request rate exceeded, returning 429");
        }
        write_response(
            &mut wr,
            "429 Too Many Requests",
            "text/plain; version=0.0.4",
            &format!("Retry-After: {}\r\n", METRICS_REQUEST_RATE_WINDOW.as_secs()),
            "",
        )
        .await?;
        // `Ok(())`, not `Err`: this rejection has already been logged
        // above, and `serve`'s task-boundary catch-all logs every `Err` --
        // returning `Err` here would print two lines per rejection, the
        // exact double-logging pattern 5b9e747 removed from telnet/WS. A
        // failed WRITE below still propagates as `Err`, which is a
        // genuinely different (and still-unlogged-elsewhere) event.
        return Ok(());
    }

    let Response {
        status,
        content_type,
        body,
    } = route(&request_line, &metrics, std::time::Instant::now());
    if status == "404 Not Found" {
        // MAN-59 review: ordinary probing of this unauthenticated,
        // internet-facing endpoint (a wrong method, an unknown path) was
        // otherwise absent from the audit trail entirely -- only header
        // read failures were logged, never a request that completed but
        // didn't match. Quote explicitly to escape client-supplied controls.
        if connection_log_limiter.allow(peer.ip()) {
            tracing::warn!(peer = %peer, request_line = %crate::human::quoted(request_line.trim_end()), "metrics_http: rejected request, returning 404");
        }
    }

    write_response(&mut wr, status, content_type, "", &body).await
}

/// One place that knows this endpoint's response shape, shared by the
/// `route` responses (200/503/404) and the 429 path above so they don't
/// drift out of sync with each other (MAN-64). `extra_headers` must be
/// empty or a CRLF-terminated header block. Generic over `W` (rather than
/// the concrete write half) purely so tests can drive it over an in-memory
/// buffer the same way `read_headers` above is driven over
/// `tokio::io::duplex`.
async fn write_response<W: tokio::io::AsyncWrite + Unpin>(
    wr: &mut W,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n{body}",
        body.len()
    );
    tokio::time::timeout(WRITE_TIMEOUT, async {
        wr.write_all(response.as_bytes()).await?;
        wr.shutdown().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_serves_status_json_metrics_text_and_404s_everything_else() {
        let m = Metrics::new();
        let now = std::time::Instant::now();
        assert_eq!(
            route("GET /status HTTP/1.1", &m, now).content_type,
            "application/json"
        );
        assert_eq!(route("GET /metrics HTTP/1.1", &m, now).status, "200 OK");
        assert_eq!(
            route("GET /statuses HTTP/1.1", &m, now).status,
            "404 Not Found"
        );
        assert_eq!(
            route("POST /status HTTP/1.1", &m, now).status,
            "404 Not Found"
        );
        assert_eq!(route("GET /status?x=1 HTTP/1.1", &m, now).status, "200 OK");
        assert_eq!(route("GET /metrics?x=1 HTTP/1.1", &m, now).status, "200 OK");
    }

    #[test]
    fn status_route_body_parses_as_the_status_doc_json() {
        let m = Metrics::new();
        let response = route("GET /status HTTP/1.1", &m, std::time::Instant::now());
        let doc: StatusDoc = serde_json::from_str(&response.body).unwrap();
        assert_eq!(doc.schema_version, 1);
    }

    fn healthy_metrics() -> Metrics {
        let m = Metrics::new();
        m.set_source_health("file", true);
        m.set_listener_up("telnet", true);
        m
    }

    #[test]
    fn get_healthz_returns_200_with_ok_body_when_healthy() {
        let m = healthy_metrics();
        let resp = route("GET /healthz HTTP/1.1\r\n", &m, std::time::Instant::now());
        assert_eq!(resp.status, "200 OK");
        assert!(resp.body.starts_with("ok\n"));
    }

    #[test]
    fn input_level_warnings_do_not_affect_healthz() {
        let m = healthy_metrics();
        m.set_input_levels(crate::status_doc::InputLevelStatus {
            name: "file".into(),
            available: true,
            clipping: crate::status_doc::ClippingStatus::measured(Some(0.002)),
            bands: Vec::new(),
            settings: Vec::new(),
        });
        let now = std::time::Instant::now();
        assert_eq!(route("GET /healthz HTTP/1.1", &m, now).status, "200 OK");
        assert!(route("GET /status HTTP/1.1", &m, now)
            .body
            .contains("Add attenuation or lower gain."));
    }

    #[test]
    fn source_loss_clears_input_warnings_before_status_is_read() {
        let m = healthy_metrics();
        m.set_input_levels(crate::status_doc::InputLevelStatus {
            name: "file".into(),
            available: true,
            clipping: crate::status_doc::ClippingStatus::measured(Some(0.002)),
            bands: Vec::new(),
            settings: Vec::new(),
        });
        m.set_source_health("file", false);
        let doc: StatusDoc = serde_json::from_str(
            &route("GET /status HTTP/1.1", &m, std::time::Instant::now()).body,
        )
        .unwrap();
        assert!(!doc.input_levels[0].available);
        assert!(doc.input_levels[0].clipping.warning.is_none());
    }

    #[test]
    fn get_healthz_returns_503_with_reasons_when_unhealthy() {
        let m = healthy_metrics();
        m.set_listener_up("telnet", false);
        let resp = route("GET /healthz HTTP/1.1\r\n", &m, std::time::Instant::now());
        assert_eq!(resp.status, "503 Service Unavailable");
        assert!(resp.body.starts_with("unhealthy\n"));
        assert!(resp.body.contains("listener telnet: down"));
    }

    #[test]
    fn healthz_uses_plain_utf8_content_type() {
        let m = healthy_metrics();
        let resp = route("GET /healthz HTTP/1.1\r\n", &m, std::time::Instant::now());
        assert_eq!(resp.content_type, "text/plain; charset=utf-8");
    }

    #[test]
    fn metrics_keeps_prometheus_content_type() {
        let m = healthy_metrics();
        let resp = route("GET /metrics HTTP/1.1\r\n", &m, std::time::Instant::now());
        assert_eq!(resp.content_type, "text/plain; version=0.0.4");
    }

    #[test]
    fn unknown_path_still_404s() {
        let m = healthy_metrics();
        for line in [
            "GET / HTTP/1.1\r\n",
            "GET /healthzX HTTP/1.1\r\n",
            "POST /healthz HTTP/1.1\r\n",
        ] {
            let resp = route(line, &m, std::time::Instant::now());
            assert_eq!(resp.status, "404 Not Found", "line: {line}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn header_block_honors_one_absolute_deadline_not_a_per_line_reset() {
        // Regression (round-7 review): the old code re-armed a fresh 30s
        // timeout on every individual header-line read, so a client
        // trickling one short line every ~29s could hold the connection
        // open for MAX_HEADER_LINES * 30s (~50 minutes). Two lines, each
        // preceded by a 20s clock advance (comfortably under the OLD
        // per-line 30s budget, but summing to 40s -- past the NEW single
        // HEADER_READ_TIMEOUT) must now time out; the old per-line logic
        // would never have timed out on this exact sequence. An in-memory
        // duplex stream (not a real TCP socket) is used because paused
        // virtual time doesn't reliably coexist with real socket I/O on
        // this runtime (confirmed separately in telnet_acceptance.rs).
        let (mut write_half, read_half) = tokio::io::duplex(256);
        let mut reader = BufReader::new(read_half);

        // Runs concurrently with the read below, so the two 20s sleeps
        // actually race against the single outer deadline instead of
        // executing sequentially before it starts.
        tokio::spawn(async move {
            write_half
                .write_all(b"GET /metrics HTTP/1.1\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(20)).await;
            write_half.write_all(b"Host: localhost\r\n").await.unwrap();
            tokio::time::sleep(Duration::from_secs(20)).await;
            let _ = write_half.write_all(b"\r\n").await;
        });

        let mut request_line = String::new();
        let result = tokio::time::timeout(
            HEADER_READ_TIMEOUT,
            read_headers(&mut reader, &mut request_line),
        )
        .await;
        assert!(
            result.is_err(),
            "40s of cumulative header-read time (two 20s gaps) must exceed the single 30s deadline"
        );
    }

    /// MAN-64: the 429 path's `Retry-After` header must reach the client
    /// intact, and the response must still be a complete, well-formed HTTP
    /// response an operator's scraper can parse and act on -- not a bare
    /// socket close, which reads as a network fault rather than "you are
    /// over budget, retry later."
    #[tokio::test]
    async fn write_response_carries_extra_headers_and_closes_cleanly() {
        use tokio::io::AsyncReadExt;

        let (mut write_half, read_half) = tokio::io::duplex(4096);
        write_response(
            &mut write_half,
            "429 Too Many Requests",
            "text/plain; version=0.0.4",
            "Retry-After: 60\r\n",
            "",
        )
        .await
        .unwrap();

        let mut reader = BufReader::new(read_half);
        let mut out = String::new();
        reader.read_to_string(&mut out).await.unwrap();
        assert!(
            out.starts_with("HTTP/1.1 429 Too Many Requests\r\n"),
            "response: {out:?}"
        );
        assert!(out.contains("Retry-After: 60\r\n"), "response: {out:?}");
        assert!(out.contains("Content-Length: 0\r\n"), "response: {out:?}");
        assert!(out.contains("Connection: close\r\n"), "response: {out:?}");
    }

    /// Charging only `GET /metrics` would let a prober drive the same
    /// task, socket, and response-write cost for free; `telnet.rs`'s
    /// command budget charges a line whether or not it parses, and this
    /// matches it. Budget of 1/window: the first request (an unmatched
    /// path, itself a 404) consumes the single slot, so the SECOND
    /// request -- a well-formed `GET /metrics` -- must be refused too.
    #[tokio::test]
    async fn unmatched_paths_are_charged_against_the_request_budget() {
        use tokio::io::AsyncBufReadExt;

        let metrics = Arc::new(Metrics::new());
        let ip_request_limiter = IpRateLimiter::new(1, Duration::from_secs(60));
        let connection_log_limiter =
            IpRateLimiter::new(CONNECTION_LOG_MAX_PER_WINDOW, CONNECTION_LOG_WINDOW);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let (socket, peer) = listener.accept().await.unwrap();
                let metrics = metrics.clone();
                let ip_request_limiter = ip_request_limiter.clone();
                let connection_log_limiter = connection_log_limiter.clone();
                tokio::spawn(async move {
                    let _ = handle_request(
                        socket,
                        metrics,
                        peer,
                        connection_log_limiter,
                        ip_request_limiter,
                    )
                    .await;
                });
            }
        });

        for (path, expected) in [("/nope", "HTTP/1.1 404"), ("/metrics", "HTTP/1.1 429")] {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut status_line = String::new();
            reader.read_line(&mut status_line).await.unwrap();
            assert!(
                status_line.starts_with(expected),
                "expected {expected}, got {status_line:?}"
            );
        }
    }

    /// Round-8 remediation regression (round-7 code-review finding, PR #76):
    /// a peer that sends an oversized, unterminated line -- hitting the
    /// `Ok(Err(e))` header-read-error branch, not a successful request --
    /// must still be charged against `ip_request_limiter`. Budget of
    /// 1/window: the first connection (a malformed line, over
    /// `bounded_io::MAX_LINE_BYTES`) must consume the single slot, so the
    /// SECOND connection -- a well-formed `GET /metrics` -- must be
    /// refused too, even though the first connection never produced a
    /// parsed request line at all.
    #[tokio::test]
    async fn header_read_errors_are_charged_against_the_request_budget() {
        use tokio::io::AsyncBufReadExt;

        let metrics = Arc::new(Metrics::new());
        let ip_request_limiter = IpRateLimiter::new(1, Duration::from_secs(60));
        let connection_log_limiter =
            IpRateLimiter::new(CONNECTION_LOG_MAX_PER_WINDOW, CONNECTION_LOG_WINDOW);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let (socket, peer) = listener.accept().await.unwrap();
                let metrics = metrics.clone();
                let ip_request_limiter = ip_request_limiter.clone();
                let connection_log_limiter = connection_log_limiter.clone();
                tokio::spawn(async move {
                    let _ = handle_request(
                        socket,
                        metrics,
                        peer,
                        connection_log_limiter,
                        ip_request_limiter,
                    )
                    .await;
                });
            }
        });

        // First connection: an unterminated line one byte past
        // MAX_LINE_BYTES, no trailing "\r\n" -- triggers the header-read
        // error branch immediately, at full network speed, never reaching
        // a parsed request line.
        {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(&vec![b'a'; crate::bounded_io::MAX_LINE_BYTES + 1])
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut buf = String::new();
            // The malformed connection gets no HTTP response at all -- the
            // server closes the raw socket on this path.
            let _ = reader.read_line(&mut buf).await;
        }

        // Second connection: a well-formed request. It must be refused
        // with 429, proving the first (malformed) connection already
        // consumed the single available slot.
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.unwrap();
        assert!(
            status_line.starts_with("HTTP/1.1 429"),
            "expected 429 (budget already spent by the malformed connection), got {status_line:?}"
        );
    }

    /// Remediation regression (round-7 code-review finding, PR #76): a peer
    /// that connects and closes immediately -- hitting the `eof` branch,
    /// never sending a request line at all -- must still be charged
    /// against `ip_request_limiter`, the one path the round-8 remediation
    /// left uncharged when it fixed the two header-read-error branches.
    /// Budget of 1/window: the first (empty) connection must consume the
    /// single slot, so the SECOND connection -- a well-formed
    /// `GET /metrics` -- must be refused too.
    #[tokio::test]
    async fn eof_before_a_request_line_is_charged_against_the_request_budget() {
        use tokio::io::AsyncBufReadExt;

        let metrics = Arc::new(Metrics::new());
        let ip_request_limiter = IpRateLimiter::new(1, Duration::from_secs(60));
        let connection_log_limiter =
            IpRateLimiter::new(CONNECTION_LOG_MAX_PER_WINDOW, CONNECTION_LOG_WINDOW);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let (socket, peer) = listener.accept().await.unwrap();
                let metrics = metrics.clone();
                let ip_request_limiter = ip_request_limiter.clone();
                let connection_log_limiter = connection_log_limiter.clone();
                tokio::spawn(async move {
                    let _ = handle_request(
                        socket,
                        metrics,
                        peer,
                        connection_log_limiter,
                        ip_request_limiter,
                    )
                    .await;
                });
            }
        });

        // First connection: opens and closes without sending a single
        // byte, hitting the `eof` branch before any request line is read.
        {
            let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            drop(stream);
        }
        // Give the accepted connection's task a chance to run and observe
        // EOF before the second connection races it.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Second connection: a well-formed request. It must be refused
        // with 429, proving the first (empty) connection already consumed
        // the single available slot.
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.unwrap();
        assert!(
            status_line.starts_with("HTTP/1.1 429"),
            "expected 429 (budget already spent by the EOF connection), got {status_line:?}"
        );
    }
    #[test]
    fn route_never_panics_on_arbitrary_request_lines() {
        let mut state: u64 = 0x6d65_7431_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        let metrics = Metrics::new();
        let now = std::time::Instant::now();
        let pieces = [
            "GET ", "GET", "POST ", " ", "/metrics", "/healthz", "/status", "/", "//", "?", "&",
            "=", "x", "HTTP/1.1", "\r\n", "\u{0}", "\u{e9}",
        ];
        for i in 0..10_000 {
            // Half the lines start with `GET /`, so the path splitting runs.
            let mut line = if i % 2 == 0 {
                "GET /".to_string()
            } else {
                String::new()
            };
            for _ in 0..next() % 8 {
                line.push_str(pieces[next() as usize % pieces.len()]);
            }
            let _ = route(&line, &metrics, now);
        }
    }

    #[tokio::test]
    async fn read_headers_never_panics_on_arbitrary_bytes() {
        let mut state: u64 = 0x6d65_7432_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        let special = [
            b'G', b'E', b'T', b' ', b'/', b'\r', b'\n', 0xc3, 0xa9, 0xff, 0,
        ];
        for _ in 0..2_000 {
            let bytes: Vec<u8> = (0..next() % 300)
                .map(|_| {
                    if next() % 2 == 0 {
                        special[next() as usize % special.len()]
                    } else {
                        next() as u8
                    }
                })
                .collect();
            let mut reader =
                tokio::io::BufReader::with_capacity(1 + (next() % 32) as usize, &bytes[..]);
            let mut request_line = String::new();
            let _ = read_headers(&mut reader, &mut request_line).await;
        }
    }
}
