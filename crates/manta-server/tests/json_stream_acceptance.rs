//! MAN-12 acceptance scenario 2:
//!   Given manta has decoded and validated a CW spot
//!   When a client connects to manta's JSON/WebSocket stream
//!   Then it receives the same spot as a JSON Lines message matching the
//!   agreed cqdx contract (spots.v1.schema.json)

use futures_util::StreamExt;
use manta_server::bus::SpotBus;
use manta_server::config::StationLocation;
use manta_server::metrics::Metrics;
use manta_spot::cty::Table;
use manta_spot::reference::ReferenceLists;
use manta_spot::scp;
use manta_spot::{Spot, SpotType};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const SAMPLE_RATE_HZ: f64 = 96_000.0;
const STATION_CALL: &str = "W3XYZ";
const CTY_FIXTURE: &str = "\
United States:    5:  8: NA:  40.0:  75.0:  5.0:  K:
    K,W,N,AA,AB,AC;
Japan:            25: 45: AS:  36.0: 138.0:  9.0:  JA:
    JA,JD,JE,JF,JG,JH,JI,JJ,JK,JL,JM,JN,JO,JP,JQ,JR,JS;
";

/// MAN-316: the stream reads `cty.dat` through the run's live
/// `ReferenceLists`; these tests never swap it.
fn fixture_lists() -> Arc<ReferenceLists> {
    Arc::new(ReferenceLists::new(
        Arc::new(Table::parse(CTY_FIXTURE)),
        Arc::new(scp::Set::bundled()),
        std::sync::Arc::new(manta_spot::pattern::Table::bundled()),
    ))
}

async fn spawn_server() -> (
    std::net::SocketAddr,
    Arc<SpotBus>,
    Arc<Metrics>,
    tokio::sync::watch::Sender<bool>,
) {
    spawn_server_with_drain_deadline(manta_server::tasks::CLIENT_DRAIN_DEADLINE).await
}

/// MAN-45 (PR #63 round-16 finding): lets a test drive the per-client
/// shutdown-drain deadline directly (e.g. `Duration::ZERO`, to make an
/// expiry exact rather than timing-dependent) instead of always waiting on
/// the production `CLIENT_DRAIN_DEADLINE`.
async fn spawn_server_with_drain_deadline(
    drain_deadline: Duration,
) -> (
    std::net::SocketAddr,
    Arc<SpotBus>,
    Arc<Metrics>,
    tokio::sync::watch::Sender<bool>,
) {
    spawn_server_with(drain_deadline, None).await
}

/// MAN-138: a server whose station has a configured position, the value
/// `ServerConfig::station_location` hands the daemon's JSON listener.
async fn spawn_server_with_location(
    station_location: Option<StationLocation>,
) -> (
    std::net::SocketAddr,
    Arc<SpotBus>,
    Arc<Metrics>,
    tokio::sync::watch::Sender<bool>,
) {
    spawn_server_with(manta_server::tasks::CLIENT_DRAIN_DEADLINE, station_location).await
}

async fn spawn_server_with(
    drain_deadline: Duration,
    station_location: Option<StationLocation>,
) -> (
    std::net::SocketAddr,
    Arc<SpotBus>,
    Arc<Metrics>,
    tokio::sync::watch::Sender<bool>,
) {
    spawn_server_with_bus(
        drain_deadline,
        station_location,
        Arc::new(SpotBus::new(SAMPLE_RATE_HZ, SystemTime::now(), 0)),
    )
    .await
}

async fn spawn_server_with_bus(
    drain_deadline: Duration,
    station_location: Option<StationLocation>,
    bus: Arc<SpotBus>,
) -> (
    std::net::SocketAddr,
    Arc<SpotBus>,
    Arc<Metrics>,
    tokio::sync::watch::Sender<bool>,
) {
    spawn_server_with_policy(
        drain_deadline,
        station_location,
        bus,
        manta_spot::SpotPolicy::Permissive,
    )
    .await
}

/// MAN-610: a server whose `[server].json_spot_policy` is `spot_policy`
/// (the other helpers serve the permissive default).
async fn spawn_server_with_policy(
    drain_deadline: Duration,
    station_location: Option<StationLocation>,
    bus: Arc<SpotBus>,
    spot_policy: manta_spot::SpotPolicy,
) -> (
    std::net::SocketAddr,
    Arc<SpotBus>,
    Arc<Metrics>,
    tokio::sync::watch::Sender<bool>,
) {
    let metrics = Arc::new(Metrics::new());
    let lists = fixture_lists();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    let bus2 = bus.clone();
    let metrics2 = metrics.clone();
    let tasks = manta_server::tasks::new_client_tasks();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS,
    );
    tokio::spawn(async move {
        manta_server::json_stream::serve(
            listener,
            manta_server::json_stream::JsonStreamConfig {
                bus: bus2,
                metrics: metrics2,
                lists,
                station_call: STATION_CALL.to_string(),
                station_location,
                decoder_version: "manta-test".to_string(),
                shutdown: shutdown_rx,
                drain_deadline,
                stream: manta_server::json_stream::StreamKind::Spots,
                spot_policy,
            },
            tasks,
            limiter,
            manta_server::tasks::IpQuota::new(
                manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS_PER_IP,
            ),
            manta_server::rate_limit::IpRateLimiter::new(
                manta_server::json_stream::MAX_INBOUND_PINGS,
                manta_server::json_stream::PING_RATE_WINDOW,
            ),
        )
        .await;
    });

    (addr, bus, metrics, shutdown_tx)
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn next_ws(ws: &mut Ws) -> serde_json::Value {
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("frame timeout")
        .expect("stream closed")
        .expect("WebSocket error");
    serde_json::from_str(frame.to_text().expect("text frame")).unwrap()
}

async fn next_tcp(tcp: &mut BufReader<TcpStream>) -> serde_json::Value {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), tcp.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(n > 0, "stream closed");
    serde_json::from_str(&line).unwrap()
}

fn assert_hello(v: &serde_json::Value) {
    assert_eq!(v["kind"], "hello");
    assert_eq!(v["schema"], "stream.v1");
    assert!(v["session"].is_string());
    assert!(v["seq"].is_u64());
    assert!(v["historyFrom"].is_u64());
    assert!(v["resumed"].is_boolean());
}

async fn connect_tcp(addr: std::net::SocketAddr) -> (BufReader<TcpStream>, serde_json::Value) {
    let mut tcp = BufReader::new(TcpStream::connect(addr).await.unwrap());
    let hello = next_tcp(&mut tcp).await;
    assert_hello(&hello);
    assert_eq!(hello["resumed"], false);
    (tcp, hello)
}

async fn connect_ws(
    url: impl AsRef<str>,
) -> Result<(Ws, serde_json::Value), tokio_tungstenite::tungstenite::Error> {
    let (mut ws, _) = tokio_tungstenite::connect_async(url.as_ref()).await?;
    let hello = next_ws(&mut ws).await;
    assert_hello(&hello);
    Ok((ws, hello))
}

fn sample_spot() -> Spot {
    Spot {
        callsign: "JA1ABC".to_string(),
        freq_hz: 14_027_100.0,
        snr_db: 23.0,
        wpm: 28.0,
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
    }
}

#[tokio::test]
async fn tcp_client_receives_spot_as_json_lines_message() {
    let (addr, bus, _metrics, _shutdown_tx) = spawn_server().await;
    let (mut reader, _) = connect_tcp(addr).await;

    // Give the server task a moment to accept + subscribe before the
    // spot is published (see the telnet server's subscribe-before-login
    // ordering fix for why this matters with a broadcast channel).
    tokio::time::sleep(Duration::from_millis(50)).await;
    bus.publish(sample_spot());

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for JSON line")
        .unwrap();

    let value: serde_json::Value = serde_json::from_str(&line).expect("valid JSON line");
    assert_eq!(value["source"], "skimmer");
    assert_eq!(value["mode"], "CW");
    assert_eq!(value["dxCall"], "JA1ABC");
    assert_eq!(value["deCall"], "W3XYZ");
    assert_eq!(value["band"], "20m");
    assert_eq!(value["frequency"], 14_027_100);
    assert_eq!(value["dxContinent"], "AS");
    assert_eq!(value["dxCqZone"], 25);
    assert_eq!(value["dxDxcc"], 339);
    // MAN-102/D3: the JSON stream keeps the native 2500 Hz measurement
    // (no telnet/uplink +7 dB conversion) plus an explicit reference field.
    assert_eq!(value["snr"], 23);
    assert_eq!(value["snrRefHz"], 2500);
    // MAN-138: no configured station position, so none on the wire -- not
    // the cty.dat centroid of STATION_CALL's country.
    assert!(
        value["deGrid"].is_null() && value["deLat"].is_null() && value["deLon"].is_null(),
        "{value}"
    );
}

/// MAN-138: the configured station position reaches a real TCP client as
/// `deGrid`/`deLat`/`deLon`.
#[tokio::test]
async fn tcp_client_receives_the_configured_station_position() {
    let (lat, lon) = manta_server::maidenhead::square("FN31pr").unwrap().center();
    let (addr, bus, _metrics, _shutdown_tx) = spawn_server_with_location(Some(StationLocation {
        grid: "FN31pr".to_string(),
        lat,
        lon,
    }))
    .await;
    let (mut reader, _) = connect_tcp(addr).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    bus.publish(sample_spot());

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for JSON line")
        .unwrap();

    let value: serde_json::Value = serde_json::from_str(&line).expect("valid JSON line");
    assert_eq!(value["deGrid"], "FN31pr");
    let de_lat = value["deLat"].as_f64().expect("deLat is a number");
    let de_lon = value["deLon"].as_f64().expect("deLon is a number");
    assert!((de_lat - 41.729_166_666_666_67).abs() < 1e-9, "{de_lat}");
    assert!((de_lon - -72.708_333_333_333_33).abs() < 1e-9, "{de_lon}");
    // The dx side still comes from cty.dat.
    assert_eq!(value["dxDxcc"], 339);
}

#[tokio::test]
async fn shutdown_drains_an_already_queued_spot_before_disconnecting() {
    // Regression test: a spot published right as the daemon shuts down
    // must still reach the client, not be dropped when the runtime tears
    // the connection's task down.
    let (addr, bus, _metrics, shutdown_tx) = spawn_server().await;
    let (mut reader, _) = connect_tcp(addr).await;
    tokio::time::sleep(Duration::from_millis(600)).await; // past the WS-detection peek window

    bus.publish(sample_spot());
    let _ = shutdown_tx.send(true);

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("a spot published right at shutdown must not be lost")
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(&line).expect("valid JSON line");
    assert_eq!(value["dxCall"], "JA1ABC");
}

/// MAN-45 (PR #63 round-16 finding): a drain that cannot finish inside its
/// own deadline must COUNT everything it abandons, never truncate silently
/// (ARCHITECTURE §8). Driven with a zero deadline so the expiry is exact
/// rather than timing-dependent -- the property under test is the
/// accounting, not the duration.
///
/// The assertion is the invariant, not a fixed split: `select!` may still
/// deliver some spots through the LIVE arm before the shutdown arm wins, so
/// what must hold is that every published spot is either delivered or
/// counted, never neither.
#[tokio::test]
async fn tcp_shutdown_drain_deadline_counts_the_backlog_it_could_not_write() {
    let (addr, bus, metrics, shutdown_tx) = spawn_server_with_drain_deadline(Duration::ZERO).await;
    let (mut reader, _) = connect_tcp(addr).await;
    tokio::time::sleep(Duration::from_millis(600)).await; // past the WS-detection peek window

    for _ in 0..3 {
        bus.publish(sample_spot());
    }
    let _ = shutdown_tx.send(true);

    let mut delivered = 0usize;
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => return,
                Ok(_) => delivered += 1,
            }
        }
    })
    .await;

    assert_eq!(
        delivered + metrics.spots_dropped_write_failed_total() as usize,
        3,
        "every published spot must be delivered or counted, never neither",
    );
}

/// MAN-45 remediate (code-review round 18, finding 3): before this fix,
/// `looks_like_websocket_handshake`'s classifying peek never observed
/// `shutdown` at all -- the same gap telnet's pre-login handshake had
/// before round 17's CR-1 fix. Sending fewer than 3 bytes keeps the peek
/// loop's "seen some bytes" branch extending its own patience to the full
/// `HANDSHAKE_TIMEOUT` (10s) rather than classifying quickly, so without
/// the fix this task would sit unresponsive to `shutdown` for up to that
/// budget -- the read below would time out well before the connection
/// closed. Also asserts the abandoned backlog lands on the distinct
/// shutdown counter, not the write-failure one (no write was ever
/// attempted here).
#[tokio::test]
async fn shutdown_during_handshake_peek_disconnects_promptly_instead_of_waiting_out_the_full_budget(
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (addr, bus, metrics, shutdown_tx) = spawn_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    stream.write_all(b"GE").await.unwrap(); // fewer than 3 bytes: keeps the peek loop pinned
    tokio::time::sleep(Duration::from_millis(100)).await; // let the peek see "GE" and extend its deadline

    bus.publish(sample_spot());
    let _ = shutdown_tx.send(true);

    let mut trailing = [0u8; 1];
    let read_result = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut trailing))
        .await
        .expect(
            "a client stalled mid-handshake-classification must disconnect promptly once \
             shutdown is signalled, not wait out the full handshake budget",
        );
    // The peek used to classify never CONSUMES bytes from the kernel
    // receive queue -- the "GE" sent above is still logically unread when
    // the server closes its side, so Linux sends an abortive RST instead
    // of an orderly FIN (EOF). Either is a valid "disconnected promptly"
    // signal; only a hang (the `expect` above) would indicate the fix
    // didn't work.
    match read_result {
        Ok(0) => {}
        Ok(n) => panic!("expected disconnect, got {n} bytes"),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(e) => panic!("expected EOF or a connection reset, got: {e}"),
    }

    assert_eq!(
        metrics.spots_dropped_shutdown_total(),
        1,
        "the queued spot must be charged to the shutdown counter"
    );
    assert_eq!(
        metrics.spots_dropped_write_failed_total(),
        0,
        "no write ever failed on this path -- it must not inflate the write-failure counter"
    );
}

/// MAN-45 remediate (code-review round 18, finding 3): the same gap one
/// step later in a WS client's lifecycle -- `handle_ws_client`'s own
/// `accept_async_with_config` step never observed `shutdown` either. A
/// `GET` request whose headers never terminate (no blank CRLFCRLF) is
/// classified as a WS candidate by the peek (starts with "GET") and then
/// held inside the handshake accept future indefinitely, up to
/// `HANDSHAKE_TIMEOUT` (10s) without this fix.
#[tokio::test]
async fn shutdown_during_ws_accept_handshake_disconnects_promptly_instead_of_waiting_out_the_full_timeout(
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (addr, bus, metrics, shutdown_tx) = spawn_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    bus.publish(sample_spot());
    let _ = shutdown_tx.send(true);

    let mut trailing = [0u8; 1];
    let read_result = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut trailing))
        .await
        .expect(
            "a client stalled mid-WS-handshake must disconnect promptly once shutdown is \
             signalled, not wait out the full handshake timeout",
        );
    assert_eq!(
        read_result.unwrap(),
        0,
        "expected EOF after shutdown during the WS accept handshake"
    );

    assert_eq!(
        metrics.spots_dropped_shutdown_total(),
        1,
        "the queued spot must be charged to the shutdown counter"
    );
    assert_eq!(
        metrics.spots_dropped_write_failed_total(),
        0,
        "no write ever failed on this path -- it must not inflate the write-failure counter"
    );
}

#[tokio::test]
async fn tcp_client_close_during_a_quiet_period_is_detected() {
    // Regression test: a raw JSON-lines client that disconnects while no
    // spots are being published must not leave its task/socket/gauge
    // alive until some later spot's write happens to fail.
    let (addr, _bus, metrics, _shutdown_tx) = spawn_server().await;

    let stream = TcpStream::connect(addr).await.unwrap();
    // The WS-detection peek can wait up to PEEK_TIMEOUT (500ms) before
    // classifying a client that sends nothing as plain TCP and
    // incrementing the gauge -- poll instead of a fixed short sleep.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if metrics
                .render_prometheus_text()
                .contains("manta_json_clients_connected 1")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("client was never classified/counted as a JSON client");

    drop(stream); // client closes the connection, no spot involved at all

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if metrics
                .render_prometheus_text()
                .contains("manta_json_clients_connected 0")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("client close was never detected during the quiet period");
}

#[tokio::test]
async fn tcp_client_sending_data_is_disconnected_not_looped_on() {
    // Regression test (round-5 review): this protocol is pure server push
    // -- a raw TCP client is never expected to send anything. The old
    // behavior discarded any client data and looped back to read again,
    // which under a client that keeps streaming data makes the read
    // branch of `handle_tcp_client`'s select! perpetually ready, burning
    // CPU in a tight loop instead of ever disconnecting. Any non-EOF data
    // must now close the connection outright.
    use tokio::io::AsyncWriteExt;

    let (addr, _bus, metrics, _shutdown_tx) = spawn_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    // Past PEEK_TIMEOUT (500ms) so this is classified as plain TCP, not
    // still mid-WS-detection when the disconnect happens.
    tokio::time::sleep(Duration::from_millis(600)).await;
    stream
        .write_all(b"unexpected client data\r\n")
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if metrics
                .render_prometheus_text()
                .contains("manta_json_clients_connected 0")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("client that sent data was never disconnected");
}

#[tokio::test]
async fn a_websocket_handshake_split_across_tcp_writes_is_still_detected() {
    // Regression test: the classifying peek must not misjudge a genuine
    // WebSocket client as plain TCP just because its "GET" arrived in
    // pieces smaller than 3 bytes on the first look.
    use tokio::io::AsyncWriteExt;

    let (addr, _bus, metrics, _shutdown_tx) = spawn_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    stream.write_all(b"GE").await.unwrap(); // fewer than 3 bytes
    tokio::time::sleep(Duration::from_millis(50)).await; // let the first peek see only "GE"
    stream
        .write_all(
            b"T / HTTP/1.1\r\n\
              Host: localhost\r\n\
              Upgrade: websocket\r\n\
              Connection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
              Sec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if metrics
                .render_prometheus_text()
                .contains("manta_ws_clients_connected 1")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("split GET was never classified as a WebSocket client");
}

#[tokio::test]
async fn a_websocket_handshake_arriving_slower_than_the_old_peek_timeout_is_still_detected() {
    // Regression test (round-14 review): the classifying peek's own
    // budget (PEEK_TIMEOUT, 500ms) used to be the ONLY patience a
    // slow-arriving handshake got, even though the separately declared
    // HANDSHAKE_TIMEOUT is 10s. A genuine WS client whose remaining bytes
    // arrive after 500ms but well within 10s must still be classified as
    // WebSocket, not misclassified as raw TCP (which then closes it once
    // the rest of the HTTP request shows up as "unexpected client data").
    use tokio::io::AsyncWriteExt;

    let (addr, _bus, metrics, _shutdown_tx) = spawn_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    stream.write_all(b"GE").await.unwrap(); // fewer than 3 bytes
                                            // Past the OLD 500ms PEEK_TIMEOUT, comfortably under the 10s
                                            // HANDSHAKE_TIMEOUT.
    tokio::time::sleep(Duration::from_millis(800)).await;
    stream
        .write_all(
            b"T / HTTP/1.1\r\n\
              Host: localhost\r\n\
              Upgrade: websocket\r\n\
              Connection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
              Sec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if metrics
                .render_prometheus_text()
                .contains("manta_ws_clients_connected 1")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("slow-arriving GET was never classified as a WebSocket client");
}

#[tokio::test]
async fn a_websocket_handshake_flooded_past_65536_bytes_is_rejected_not_buffered_forever() {
    // MAN-63: verified against tungstenite 0.26.2's actual handshake
    // internals (handshake::machine::AttackCheck) that every server
    // handshake -- including ours via accept_async_with_config, which has
    // no size-bound knob of its own in WebSocketConfig -- is already
    // capped at 65536 cumulative bytes before the request line/headers
    // complete, independent of our own HANDSHAKE_TIMEOUT. A client that
    // never sends the terminating blank line must be disconnected once
    // that cap is crossed, not held open buffering forever up to the 10s
    // timeout.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (addr, _bus, metrics, _shutdown_tx) = spawn_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .unwrap();
    // Header lines that never terminate the request (no blank CRLFCRLF),
    // comfortably past tungstenite's hardcoded 65536-byte handshake cap.
    let padding_line = format!("X-Pad: {}\r\n", "a".repeat(2000));
    let mut sent = 0usize;
    while sent < 80_000 {
        if stream.write_all(padding_line.as_bytes()).await.is_err() {
            break; // server may have already closed its read side
        }
        sent += padding_line.len();
    }
    let _ = stream.flush().await;

    // The server must reject/close well before its own 10s
    // HANDSHAKE_TIMEOUT -- tungstenite's internal cap fires as soon as the
    // cumulative byte count is checked, not at a time boundary.
    let mut buf = [0u8; 16];
    tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .expect("server never closed the flooded handshake connection")
        .ok();

    assert!(
        !metrics
            .render_prometheus_text()
            .contains("manta_ws_clients_connected 1"),
        "a flooded, never-completed handshake must not be counted as a connected client"
    );
}

/// MAN-322 scenario "JSON consumers see the mode": an RTTY spot is
/// emitted with `mode` "RTTY", `wpm` null and `baud` 45.45 on raw TCP and
/// WebSocket alike; a CW spot published next keeps `mode` "CW", an integer
/// `wpm` and `baud` null. Both carry all 30 keys.
#[tokio::test]
async fn an_rtty_spot_carries_mode_rtty_and_baud_not_wpm() {
    let (addr, bus, _metrics, _shutdown_tx) = spawn_server().await;
    let (mut tcp, _) = connect_tcp(addr).await;
    let (mut ws, _) = connect_ws(format!("ws://{addr}"))
        .await
        .expect("ws connect failed");

    tokio::time::sleep(Duration::from_millis(50)).await;
    bus.publish(Spot {
        callsign: "W1AW".to_string(),
        freq_hz: 14_080_170.0,
        snr_db: 20.0,
        wpm: 0.0,
        track_id: 12,
        mode: manta_spot::SpotMode::Rtty,
        baud: Some(45.45),
        ..sample_spot()
    });
    bus.publish(sample_spot());

    for (rtty, cw) in [
        (next_tcp(&mut tcp).await, next_tcp(&mut tcp).await),
        (next_ws(&mut ws).await, next_ws(&mut ws).await),
    ] {
        assert_eq!(rtty["dxCall"], "W1AW", "{rtty}");
        assert_eq!(rtty["mode"], "RTTY", "{rtty}");
        assert!(rtty.get("wpm").is_some_and(|w| w.is_null()), "{rtty}");
        assert_eq!(rtty["baud"], 45.45, "{rtty}");
        assert_eq!(rtty.as_object().unwrap().len(), 31, "{rtty}");

        assert_eq!(cw["dxCall"], "JA1ABC", "{cw}");
        assert_eq!(cw["mode"], "CW", "{cw}");
        assert_eq!(cw["wpm"], 28, "{cw}");
        assert!(cw.get("baud").is_some_and(|b| b.is_null()), "{cw}");
        assert_eq!(cw.as_object().unwrap().len(), 31, "{cw}");
    }

    let _ = ws.close(None).await;
}

#[tokio::test]
async fn tcp_and_websocket_clients_share_the_same_port() {
    // ARCHITECTURE §7 documents one shared "tcp/ws :7301" port -- prove a
    // raw TCP client and a WebSocket client can both connect to the exact
    // same listener and each get correctly classified.
    let (addr, bus, _metrics, _shutdown_tx) = spawn_server().await;

    let (mut tcp_reader, _) = connect_tcp(addr).await;

    let url = format!("ws://{addr}");
    let (mut ws, _resp) = connect_ws(url).await.expect("ws connect failed");

    tokio::time::sleep(Duration::from_millis(50)).await;
    bus.publish(sample_spot());

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), tcp_reader.read_line(&mut line))
        .await
        .expect("timed out waiting for TCP JSON line")
        .unwrap();
    let tcp_value: serde_json::Value = serde_json::from_str(&line).expect("valid JSON line");
    assert_eq!(tcp_value["dxCall"], "JA1ABC");

    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for ws message")
        .expect("stream ended")
        .expect("ws error");
    let ws_value: serde_json::Value =
        serde_json::from_str(&msg.into_text().unwrap()).expect("valid JSON message");
    assert_eq!(ws_value["dxCall"], "JA1ABC");

    let _ = ws.close(None).await;
}

/// MAN-323: an FT8 spot published with `publish_ftx` reaches a TCP client
/// and a WebSocket client on the same port as a 30-key spot line labelled
/// FT8. The telnet server and the uplink read `SpotBus::subscribe`, which
/// receives nothing.
#[tokio::test]
async fn an_ft8_spot_reaches_the_json_stream_labelled_ft8() {
    let (addr, bus, _metrics, _shutdown_tx) = spawn_server().await;
    let mut telnet_channel = bus.subscribe();
    let (mut tcp, _) = connect_tcp(addr).await;
    let (mut ws, _) = connect_ws(format!("ws://{addr}"))
        .await
        .expect("ws connect");
    tokio::time::sleep(Duration::from_millis(50)).await;

    bus.publish_ftx(manta_server::spot_message::FtxSpot {
        mode: manta_server::spot_message::FtxMode::Ft8,
        callsign: "W1AW".to_string(),
        grid: Some("FN31".to_string()),
        freq_hz: 14_075_234.4,
        snr_db: -10,
        slot_start_ms: 1_730_462_415_000,
    });

    for value in [next_tcp(&mut tcp).await, next_ws(&mut ws).await] {
        assert_eq!(value["mode"], "FT8", "{value}");
        assert_eq!(value["dxCall"], "W1AW");
        assert_eq!(value["dxGrid"], "FN31");
        assert_eq!(value["frequency"], 14_075_234);
        assert_eq!(value["snr"], -10);
        assert_eq!(value["snrRefHz"], 2500);
        assert_eq!(value["timestamp"], 1_730_462_415);
        assert_eq!(value["seq"], 1);
        assert!(value["wpm"].is_null(), "{value}");
        assert!(value["baud"].is_null(), "{value}");
        assert!(value["decodeConfidence"].is_null(), "{value}");
        assert!(value["policyLevel"].is_null(), "{value}");
        assert_eq!(value.as_object().unwrap().len(), 31, "{value}");
    }
    assert!(matches!(
        telnet_channel.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    let _ = ws.close(None).await;
}

#[tokio::test]
async fn websocket_client_receives_spot_as_json_message() {
    let bus = Arc::new(SpotBus::new(SAMPLE_RATE_HZ, SystemTime::now(), 0));
    let metrics = Arc::new(Metrics::new());
    let lists = fixture_lists();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let bus2 = bus.clone();
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let tasks = manta_server::tasks::new_client_tasks();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS,
    );
    tokio::spawn(async move {
        manta_server::json_stream::serve(
            listener,
            manta_server::json_stream::JsonStreamConfig {
                bus: bus2,
                metrics,
                lists,
                station_call: STATION_CALL.to_string(),
                station_location: None,
                decoder_version: "manta-test".to_string(),
                shutdown: shutdown_rx,
                drain_deadline: manta_server::tasks::CLIENT_DRAIN_DEADLINE,
                stream: manta_server::json_stream::StreamKind::Spots,
                spot_policy: manta_spot::SpotPolicy::Permissive,
            },
            tasks,
            limiter,
            manta_server::tasks::IpQuota::new(
                manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS_PER_IP,
            ),
            manta_server::rate_limit::IpRateLimiter::new(
                manta_server::json_stream::MAX_INBOUND_PINGS,
                manta_server::json_stream::PING_RATE_WINDOW,
            ),
        )
        .await;
    });

    let url = format!("ws://{addr}");
    let (mut ws, _resp) = connect_ws(url).await.expect("ws connect failed");

    tokio::time::sleep(Duration::from_millis(50)).await;
    bus.publish(sample_spot());

    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for ws message")
        .expect("stream ended")
        .expect("ws error");

    let text = msg.into_text().expect("expected a text frame");
    let value: serde_json::Value = serde_json::from_str(&text).expect("valid JSON message");
    assert_eq!(value["source"], "skimmer");
    assert_eq!(value["dxCall"], "JA1ABC");

    let _ = ws.close(None).await;
}

/// MAN-45 (PR #63 round-16 finding): the WS drain loop's own deadline, same
/// invariant as `tcp_shutdown_drain_deadline_counts_the_backlog_it_could_not_write`.
#[tokio::test]
async fn ws_shutdown_drain_deadline_counts_the_backlog_it_could_not_write() {
    let (addr, bus, metrics, shutdown_tx) = spawn_server_with_drain_deadline(Duration::ZERO).await;
    let url = format!("ws://{addr}");
    let (mut ws, _resp) = connect_ws(url).await.expect("ws connect failed");
    tokio::time::sleep(Duration::from_millis(50)).await;

    for _ in 0..3 {
        bus.publish(sample_spot());
    }
    let _ = shutdown_tx.send(true);

    let mut delivered = 0usize;
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(msg)) if msg.is_text() => delivered += 1,
                _ => return, // Close/None/error: the connection ended
            }
        }
    })
    .await;

    assert_eq!(
        delivered + metrics.spots_dropped_write_failed_total() as usize,
        3,
        "every published spot must be delivered or counted, never neither",
    );
}

#[tokio::test]
async fn websocket_client_sending_an_oversized_message_is_disconnected() {
    // Regression test (round-5 review): the WS handshake used to accept
    // tungstenite's default 64 MiB max-message-size, letting a client
    // force a large per-connection buffer allocation before a frame is
    // even inspected -- a memory-exhaustion DoS multiplied across
    // connections. `handle_ws_client` now configures a small explicit
    // limit; a client that exceeds it must be disconnected, not served.
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let bus = Arc::new(SpotBus::new(SAMPLE_RATE_HZ, SystemTime::now(), 0));
    let metrics = Arc::new(Metrics::new());
    let lists = fixture_lists();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let tasks = manta_server::tasks::new_client_tasks();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS,
    );
    tokio::spawn(async move {
        manta_server::json_stream::serve(
            listener,
            manta_server::json_stream::JsonStreamConfig {
                bus,
                metrics,
                lists,
                station_call: STATION_CALL.to_string(),
                station_location: None,
                decoder_version: "manta-test".to_string(),
                shutdown: shutdown_rx,
                drain_deadline: manta_server::tasks::CLIENT_DRAIN_DEADLINE,
                stream: manta_server::json_stream::StreamKind::Spots,
                spot_policy: manta_spot::SpotPolicy::Permissive,
            },
            tasks,
            limiter,
            manta_server::tasks::IpQuota::new(
                manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS_PER_IP,
            ),
            manta_server::rate_limit::IpRateLimiter::new(
                manta_server::json_stream::MAX_INBOUND_PINGS,
                manta_server::json_stream::PING_RATE_WINDOW,
            ),
        )
        .await;
    });

    let url = format!("ws://{addr}");
    let (mut ws, _resp) = connect_ws(url).await.expect("ws connect failed");

    // Comfortably past MAX_INBOUND_WS_MESSAGE_BYTES (16 KiB).
    let oversized = "a".repeat(64 * 1024);
    let _ = ws.send(Message::Text(oversized.into())).await;

    let outcome = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("server never responded to the oversized message");
    match outcome {
        None => {}                        // connection closed
        Some(Err(_)) => {}                // protocol error surfaced to the client
        Some(Ok(Message::Close(_))) => {} // clean close frame
        other => panic!("expected the oversized message to end the connection, got {other:?}"),
    }
}

#[tokio::test]
async fn websocket_client_sending_an_unsolicited_pong_is_disconnected() {
    // Regression test (round-7 review): this server never sends Ping, so
    // any inbound Pong is unsolicited. The round-6 fix disconnected on
    // Text/Binary application data but still silently ignored Pong
    // frames -- a client flooding valid small Pong frames kept the read
    // arm perpetually ready, recreating the exact CPU-exhaustion loop the
    // Text/Binary rejection was meant to close off.
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let bus = Arc::new(SpotBus::new(SAMPLE_RATE_HZ, SystemTime::now(), 0));
    let metrics = Arc::new(Metrics::new());
    let lists = fixture_lists();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let tasks = manta_server::tasks::new_client_tasks();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS,
    );
    tokio::spawn(async move {
        manta_server::json_stream::serve(
            listener,
            manta_server::json_stream::JsonStreamConfig {
                bus,
                metrics,
                lists,
                station_call: STATION_CALL.to_string(),
                station_location: None,
                decoder_version: "manta-test".to_string(),
                shutdown: shutdown_rx,
                drain_deadline: manta_server::tasks::CLIENT_DRAIN_DEADLINE,
                stream: manta_server::json_stream::StreamKind::Spots,
                spot_policy: manta_spot::SpotPolicy::Permissive,
            },
            tasks,
            limiter,
            manta_server::tasks::IpQuota::new(
                manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS_PER_IP,
            ),
            manta_server::rate_limit::IpRateLimiter::new(
                manta_server::json_stream::MAX_INBOUND_PINGS,
                manta_server::json_stream::PING_RATE_WINDOW,
            ),
        )
        .await;
    });

    let url = format!("ws://{addr}");
    let (mut ws, _resp) = connect_ws(url).await.expect("ws connect failed");

    let _ = ws.send(Message::Pong(vec![].into())).await;

    let outcome = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("server never responded to the unsolicited pong");
    match outcome {
        None => {}                        // connection closed
        Some(Err(_)) => {}                // protocol error surfaced to the client
        Some(Ok(Message::Close(_))) => {} // clean close frame
        other => panic!("expected the unsolicited pong to end the connection, got {other:?}"),
    }
}

#[tokio::test]
async fn websocket_client_sending_a_structurally_malformed_frame_is_disconnected_not_crashed() {
    // MAN-22: existing WS hardening tests exercise well-formed-but-hostile
    // messages (oversized, unsolicited Pong, ping flood) built through
    // tungstenite's own client API, which can only ever emit valid frames.
    // None of them prove the server survives a frame that isn't valid
    // WebSocket framing at all -- e.g. a corrupted opcode/length byte. Do
    // the handshake over a raw socket, then write hand-crafted garbage
    // bytes tungstenite's server-side parser must reject as a protocol
    // error rather than panicking or wedging the connection.
    use tokio::io::AsyncWriteExt;

    let bus = Arc::new(SpotBus::new(SAMPLE_RATE_HZ, SystemTime::now(), 0));
    let metrics = Arc::new(Metrics::new());
    let lists = fixture_lists();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let tasks = manta_server::tasks::new_client_tasks();
    // Kept alongside the clone moved into `serve()` (PR #75 review, round
    // 1, finding 3) so this test can directly inspect the malformed-frame
    // client's own task result afterward, rather than only observing that
    // the socket closed -- a panicking task also drops its socket, so
    // `read_to_end` resolving the same way proves nothing about whether a
    // panic occurred.
    let tasks_handle = tasks.clone();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS,
    );
    tokio::spawn(async move {
        manta_server::json_stream::serve(
            listener,
            manta_server::json_stream::JsonStreamConfig {
                bus,
                metrics,
                lists,
                station_call: STATION_CALL.to_string(),
                station_location: None,
                decoder_version: "manta-test".to_string(),
                shutdown: shutdown_rx,
                drain_deadline: manta_server::tasks::CLIENT_DRAIN_DEADLINE,
                stream: manta_server::json_stream::StreamKind::Spots,
                spot_policy: manta_spot::SpotPolicy::Permissive,
            },
            tasks,
            limiter,
            manta_server::tasks::IpQuota::new(
                manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS_PER_IP,
            ),
            manta_server::rate_limit::IpRateLimiter::new(
                manta_server::json_stream::MAX_INBOUND_PINGS,
                manta_server::json_stream::PING_RATE_WINDOW,
            ),
        )
        .await;
    });

    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            b"GET / HTTP/1.1\r\n\
              Host: localhost\r\n\
              Upgrade: websocket\r\n\
              Connection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
              Sec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();

    // Drain the HTTP 101 upgrade response before sending frame bytes.
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("timed out reading the WS upgrade response")
            .unwrap();
        assert!(n > 0, "connection closed before completing the upgrade");
        if line == "\r\n" {
            break; // end of HTTP headers
        }
    }
    let mut stream = reader.into_inner();

    // A client-to-server frame MUST be masked (RFC 6455 §5.1); this one
    // additionally declares opcode 0xF (reserved/invalid) with the FIN bit
    // set, a masked bit set, and a payload length that doesn't match what
    // follows -- structurally invalid on more than one axis at once.
    let garbage: [u8; 6] = [0x8F, 0x82, 0xDE, 0xAD, 0xBE, 0xEF];
    stream.write_all(&garbage).await.unwrap();

    // The connection must end (close/error), never hang or take the
    // process down.
    let mut trailing = Vec::new();
    let read_result = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut trailing),
    )
    .await;
    assert!(
        read_result.is_ok(),
        "server must close a malformed-frame connection, not hang indefinitely"
    );

    // The socket closing is consistent with EITHER a clean protocol-error
    // disconnect OR a panic in the client-handler task (dropping the task
    // also drops the socket) -- so it alone doesn't distinguish them
    // (PR #75 review, round 1, finding 3). Directly inspect the tracked
    // task's own join result: a real panic must fail this assertion, not
    // be silently indistinguishable from the intended clean-disconnect
    // path.
    let join_result = tokio::time::timeout(Duration::from_secs(5), async {
        tasks_handle.lock().await.join_next().await
    })
    .await
    .expect("client handler task did not complete in time")
    .expect("client handler task set was unexpectedly empty");
    if let Err(join_err) = join_result {
        assert!(
            !join_err.is_panic(),
            "client handler task panicked on a malformed WS frame: {join_err}"
        );
    }

    // The listener itself must still be healthy after a malformed-frame
    // client -- a fresh connection must still be accepted, not left
    // wedged or the accept loop taken down.
    let reconnect = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr)).await;
    assert!(
        reconnect.is_ok() && reconnect.unwrap().is_ok(),
        "listener must still accept new connections after a malformed-frame client"
    );
}

#[tokio::test]
async fn websocket_client_flooding_pings_past_the_budget_is_disconnected() {
    // Regression test (round-13 review): unlike Pong/Text/Binary, a Ping
    // frame is legitimate client behavior -- so it can't just be rejected
    // outright the way those are. But replying to an UNLIMITED sequence of
    // them still keeps the read arm perpetually ready, recreating the
    // same CPU/bandwidth-exhaustion shape. A client must be disconnected
    // once it exceeds a small lifetime Ping budget, generous enough for
    // any real keepalive cadence.
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let bus = Arc::new(SpotBus::new(SAMPLE_RATE_HZ, SystemTime::now(), 0));
    let metrics = Arc::new(Metrics::new());
    let lists = fixture_lists();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let tasks = manta_server::tasks::new_client_tasks();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS,
    );
    tokio::spawn(async move {
        manta_server::json_stream::serve(
            listener,
            manta_server::json_stream::JsonStreamConfig {
                bus,
                metrics,
                lists,
                station_call: STATION_CALL.to_string(),
                station_location: None,
                decoder_version: "manta-test".to_string(),
                shutdown: shutdown_rx,
                drain_deadline: manta_server::tasks::CLIENT_DRAIN_DEADLINE,
                stream: manta_server::json_stream::StreamKind::Spots,
                spot_policy: manta_spot::SpotPolicy::Permissive,
            },
            tasks,
            limiter,
            manta_server::tasks::IpQuota::new(
                manta_server::json_stream::MAX_JSON_STREAM_CONNECTIONS_PER_IP,
            ),
            manta_server::rate_limit::IpRateLimiter::new(
                manta_server::json_stream::MAX_INBOUND_PINGS,
                manta_server::json_stream::PING_RATE_WINDOW,
            ),
        )
        .await;
    });

    let url = format!("ws://{addr}");
    let (mut ws, _resp) = connect_ws(url).await.expect("ws connect failed");

    for _ in 0..manta_server::json_stream::MAX_INBOUND_PINGS {
        ws.send(Message::Ping(vec![].into())).await.unwrap();
        let pong = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for a Pong within the budget")
            .expect("stream ended before the budget was exhausted")
            .expect("ws error before the budget was exhausted");
        assert!(
            matches!(pong, Message::Pong(_)),
            "expected a Pong reply within budget, got {pong:?}"
        );
    }

    // One more Ping, past the budget, must end the connection instead of
    // getting another Pong.
    let _ = ws.send(Message::Ping(vec![].into())).await;
    let outcome = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("server never responded after the ping budget was exceeded");
    match outcome {
        None => {}                        // connection closed
        Some(Err(_)) => {}                // protocol error surfaced to the client
        Some(Ok(Message::Close(_))) => {} // clean close frame
        other => panic!("expected exceeding the ping budget to end the connection, got {other:?}"),
    }
}

#[tokio::test]
async fn a_second_ws_connection_from_the_same_ip_cannot_multiply_the_ping_rate_budget() {
    // MAN-57: the per-connection ping_limiter alone let a source multiply
    // its effective Ping rate by opening more WebSocket connections --
    // each one got its own full independent budget. A second connection
    // from the SAME source IP must draw against the same shared aggregate
    // budget as the first, not get a fresh one of its own.
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let (addr, _bus, _metrics, _shutdown_tx) = spawn_server().await;

    let url = format!("ws://{addr}");
    let (mut ws_a, _resp) = connect_ws(&url).await.expect("ws connect A failed");
    let (mut ws_b, _resp) = connect_ws(&url).await.expect("ws connect B failed");

    // Connection A alone consumes the ENTIRE shared per-source budget --
    // each Pong proves the Ping was accepted, well within what a lone
    // connection's own per-connection budget would also allow.
    for _ in 0..manta_server::json_stream::MAX_INBOUND_PINGS {
        ws_a.send(Message::Ping(vec![].into())).await.unwrap();
        let pong = tokio::time::timeout(Duration::from_secs(5), ws_a.next())
            .await
            .expect("timed out waiting for a Pong on connection A")
            .expect("stream ended before the budget was exhausted on connection A")
            .expect("ws error before the budget was exhausted on connection A");
        assert!(
            matches!(pong, Message::Pong(_)),
            "expected a Pong reply within budget on connection A, got {pong:?}"
        );
    }

    // Connection B is a FRESH connection with its own untouched
    // per-connection ping_limiter, so under the old (per-connection-only)
    // behavior this Ping would succeed. It must instead be rejected,
    // because the shared per-IP budget A already exhausted is checked
    // too.
    let _ = ws_b.send(Message::Ping(vec![].into())).await;
    let outcome = tokio::time::timeout(Duration::from_secs(5), ws_b.next())
        .await
        .expect("connection B never responded after the shared budget was exhausted");
    match outcome {
        None => {}                        // connection closed
        Some(Err(_)) => {}                // protocol error surfaced to the client
        Some(Ok(Message::Close(_))) => {} // clean close frame
        other => panic!(
            "expected connection B to be disconnected once the SHARED per-IP Ping \
             budget (already exhausted by connection A) was exceeded, got {other:?}"
        ),
    }
}

// ---- MAN-301: `spotGrade` records share the JSON stream ----

const GRADE_LINE: &str = r#"{"kind":"spotGrade","spotId":"W3XYZ:0:1:0:JA1ABC","call":"JA1ABC","band":"20m","spotTime":1791720000,"windowClose":1791720180,"windowS":180,"grade":"match","disagreements":[],"mantaFreqHz":14027100,"mantaWpm":28,"rbnModalFreqHz":14027000,"rbnMedianWpm":28.0,"rbnSkimmers":1,"rbnReports":1,"freqOffsetHz":100,"rbnBands":["20m"],"spotterFilter":[]}"#;

fn scraped(metrics: &Metrics, series: &str) -> u64 {
    metrics
        .render_prometheus_text()
        .lines()
        .find_map(|l| l.strip_prefix(series)?.strip_prefix(' ')?.parse().ok())
        .unwrap_or_else(|| panic!("{series} not rendered"))
}

/// MAN-301: a published grade line reaches raw-TCP and WebSocket clients
/// verbatim, after the spot it grades.
#[tokio::test]
async fn grade_lines_reach_raw_tcp_and_websocket_clients() {
    let (addr, bus, _metrics, _shutdown_tx) = spawn_server().await;
    let (mut tcp, _) = connect_tcp(addr).await;
    let (mut ws, _resp) = connect_ws(format!("ws://{addr}"))
        .await
        .expect("ws connect failed");
    tokio::time::sleep(Duration::from_millis(50)).await;

    bus.publish(sample_spot());
    bus.publish_grade(|_| Arc::from(GRADE_LINE));

    let mut lines = Vec::new();
    for _ in 0..2 {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), tcp.read_line(&mut line))
            .await
            .expect("timed out waiting for a TCP line")
            .unwrap();
        lines.push(line);
    }
    let spot: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(spot["dxCall"], "JA1ABC");
    assert_eq!(
        lines[1],
        format!("{GRADE_LINE}\n"),
        "TCP grade line verbatim"
    );

    let mut texts = Vec::new();
    for _ in 0..2 {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for a ws message")
            .expect("stream ended")
            .expect("ws error");
        texts.push(msg.into_text().expect("text frame").to_string());
    }
    let spot: serde_json::Value = serde_json::from_str(&texts[0]).unwrap();
    assert_eq!(spot["dxCall"], "JA1ABC");
    assert_eq!(texts[1], GRADE_LINE, "WebSocket grade message verbatim");

    let _ = ws.close(None).await;
}

/// MAN-301: with no grade ever published, a client sees exactly the spot
/// lines it saw before the JSON channel learned to carry grades -- no
/// extra line, no `kind` key. (The 19 pre-MAN-301 tests in this file stay
/// unmodified for the same guarantee.)
#[tokio::test]
async fn stream_is_unchanged_when_no_grades_are_published() {
    let (addr, bus, _metrics, _shutdown_tx) = spawn_server().await;
    let (mut tcp, _) = connect_tcp(addr).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    for track_id in 1..=3u32 {
        let mut spot = sample_spot();
        spot.track_id = track_id;
        bus.publish(spot);
    }

    for _ in 0..3 {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), tcp.read_line(&mut line))
            .await
            .expect("timed out waiting for a spot line")
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["dxCall"], "JA1ABC");
        assert!(value.get("kind").is_none(), "{line}");
    }
    let mut extra = String::new();
    let more = tokio::time::timeout(Duration::from_millis(300), tcp.read_line(&mut extra)).await;
    assert!(
        more.is_err(),
        "no line beyond the three spots, got {extra:?}"
    );
}

/// MAN-301: grades count against a slow client's lag budget exactly as
/// spots do -- it is disconnected, and every grade it never received is
/// counted in `manta_spots_dropped_lagged_total`.
#[tokio::test]
async fn a_lagging_client_is_disconnected_and_lost_grades_are_counted() {
    // `bus::CHANNEL_CAPACITY` (1024) plus a margin, published without
    // yielding so the (current-thread) handler cannot drain in between.
    const BURST: u64 = 1024 + 10;

    let (addr, bus, metrics, _shutdown_tx) = spawn_server().await;
    let (mut tcp, _) = connect_tcp(addr).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Prove the client is in its stream loop before the burst.
    bus.publish(sample_spot());
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), tcp.read_line(&mut line))
        .await
        .expect("timed out waiting for the first spot")
        .unwrap();

    for _ in 0..BURST {
        bus.publish_grade(|_| Arc::from(GRADE_LINE));
    }

    let mut delivered = 0u64;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut line = String::new();
            match tcp.read_line(&mut line).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    assert_eq!(line, format!("{GRADE_LINE}\n"));
                    delivered += 1;
                }
            }
        }
    })
    .await
    .expect("a lagging client must be disconnected");

    let lost = scraped(&metrics, "manta_spots_dropped_lagged_total");
    assert!(lost > 0, "the burst must have lagged the client");
    assert_eq!(
        delivered + lost,
        BURST,
        "every grade is delivered or counted, never neither"
    );
}

#[tokio::test]
async fn tcp_client_first_line_is_hello() {
    let (addr, _, _, _shutdown) = spawn_server().await;
    let (_, hello) = connect_tcp(addr).await;
    assert_eq!(
        hello,
        serde_json::json!({"kind":"hello","schema":"stream.v1","session":"0","seq":0,"historyFrom":1,"resumed":false})
    );
}

#[tokio::test]
async fn ws_client_first_frame_is_hello() {
    let (addr, _, _, _shutdown) = spawn_server().await;
    let (_, hello) = connect_ws(format!("ws://{addr}")).await.unwrap();
    assert_eq!(hello["seq"], 0);
    assert_eq!(hello["historyFrom"], 1);
    assert_eq!(hello["session"], "0");
    assert_eq!(hello["resumed"], false);
}

#[tokio::test]
async fn hello_reports_the_session_and_the_newest_seq() {
    let (addr, bus, _, _shutdown) = spawn_server().await;
    for _ in 0..3 {
        bus.publish(sample_spot());
    }
    let (mut tcp, hello) = connect_tcp(addr).await;
    assert_eq!(hello["seq"], 3);
    assert_eq!(hello["historyFrom"], 1);
    assert_eq!(hello["session"], "0");
    bus.publish(sample_spot());
    assert_eq!(next_tcp(&mut tcp).await["seq"], 4);
}

#[tokio::test]
async fn a_spot_published_before_the_hello_follows_it_exactly_once() {
    let (addr, bus, _, _shutdown) = spawn_server().await;
    let mut tcp = BufReader::new(TcpStream::connect(addr).await.unwrap());
    tokio::time::sleep(Duration::from_millis(50)).await;
    bus.publish(sample_spot());
    let hello = next_tcp(&mut tcp).await;
    assert_hello(&hello);
    assert_eq!(hello["seq"], 0);
    assert_eq!(next_tcp(&mut tcp).await["seq"], 1);
    let mut extra = String::new();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), tcp.read_line(&mut extra))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn spot_lines_carry_seq_counting_from_one() {
    let (addr, bus, _, _shutdown) = spawn_server().await;
    let (mut tcp, _) = connect_tcp(addr).await;
    let (mut ws, _) = connect_ws(format!("ws://{addr}")).await.unwrap();
    for _ in 0..3 {
        bus.publish(sample_spot());
    }
    for seq in 1..=3 {
        assert_eq!(next_tcp(&mut tcp).await["seq"], seq);
        assert_eq!(next_ws(&mut ws).await["seq"], seq);
    }
}

fn publish_grade(bus: &SpotBus) {
    use manta_server::rbn_compare::grade::{Grade, SpotGrade, SPOT_GRADE_KIND};
    bus.publish_grade(|seq| {
        serde_json::to_string(&SpotGrade {
            kind: SPOT_GRADE_KIND,
            seq: Some(seq),
            spot_id: "W3XYZ:0:1:0:JA1ABC".into(),
            call: "JA1ABC".into(),
            band: "20m",
            spot_time: 1791720000,
            window_close: 1791720180,
            window_s: 180,
            grade: Grade::Match,
            disagreements: vec![],
            manta_freq_hz: 14027100,
            manta_wpm: Some(28),
            rbn_modal_freq_hz: Some(14027000),
            rbn_median_wpm: Some(28.0),
            rbn_skimmers: 1,
            rbn_reports: 1,
            freq_offset_hz: Some(100),
            rbn_bands: vec!["20m"],
            spotter_filter: vec![],
            track_id: None,
        })
        .unwrap()
        .into()
    });
}

#[tokio::test]
async fn grade_lines_carry_seq_after_their_spot() {
    let (addr, bus, _, _shutdown) = spawn_server().await;
    let (mut tcp, _) = connect_tcp(addr).await;
    let (mut ws, _) = connect_ws(format!("ws://{addr}")).await.unwrap();
    bus.publish(sample_spot());
    publish_grade(&bus);
    bus.publish(sample_spot());
    for seq in 1..=3 {
        let a = next_tcp(&mut tcp).await;
        let b = next_ws(&mut ws).await;
        assert_eq!(a["seq"], seq);
        assert_eq!(b["seq"], seq);
        if seq == 2 {
            assert_eq!(a["kind"], "spotGrade");
            assert_eq!(b["kind"], "spotGrade");
        }
    }
}

#[tokio::test]
async fn hello_session_is_the_bus_session_nonce() {
    let bus = Arc::new(SpotBus::new(SAMPLE_RATE_HZ, SystemTime::now(), 0xDEAD_BEEF));
    let (addr, _, _, _shutdown) = spawn_server_with_bus(Duration::from_secs(5), None, bus).await;
    let (_, hello) = connect_tcp(addr).await;
    assert_eq!(hello["session"], "3735928559");
}

#[tokio::test]
async fn a_reconnecting_ws_client_receives_what_it_missed() {
    let (addr, bus, metrics, _shutdown) = spawn_server().await;
    let (mut ws, _) = connect_ws(format!("ws://{addr}")).await.unwrap();
    for _ in 0..3 {
        bus.publish(sample_spot());
    }
    for seq in 1..=3 {
        assert_eq!(next_ws(&mut ws).await["seq"], seq);
    }
    ws.close(None).await.unwrap();
    drop(ws);
    bus.publish(sample_spot());
    publish_grade(&bus);
    bus.publish(sample_spot());
    let (mut ws, hello) = connect_ws(format!("ws://{addr}/?session=0&since=3"))
        .await
        .unwrap();
    assert_eq!(hello["seq"], 6);
    assert_eq!(hello["historyFrom"], 1);
    assert_eq!(hello["resumed"], true);
    // Publish while replay is in progress, proving the history/live boundary.
    bus.publish(sample_spot());
    for seq in 4..=7 {
        let v = next_ws(&mut ws).await;
        assert_eq!(v["seq"], seq);
        if seq == 5 {
            assert_eq!(v["kind"], "spotGrade");
        }
    }
    assert!(tokio::time::timeout(Duration::from_millis(100), ws.next())
        .await
        .is_err());
    assert_eq!(
        scraped(
            &metrics,
            "manta_json_stream_resumes_total{outcome=\"resumed\"}"
        ),
        1
    );
}

#[tokio::test]
async fn a_resume_after_a_restart_is_not_resumed_and_replays_the_new_session() {
    let a = Arc::new(SpotBus::new(SAMPLE_RATE_HZ, SystemTime::now(), 1));
    for _ in 0..5 {
        a.publish(sample_spot());
    }
    let (addr_a, _, _, _a_shutdown) = spawn_server_with_bus(Duration::from_secs(5), None, a).await;
    let (_, old) = connect_ws(format!("ws://{addr_a}")).await.unwrap();
    let b = Arc::new(SpotBus::new(SAMPLE_RATE_HZ, SystemTime::now(), 2));
    for _ in 0..2 {
        b.publish(sample_spot());
    }
    let (addr, _, metrics, _shutdown) =
        spawn_server_with_bus(Duration::from_secs(5), None, b).await;
    let (mut ws, hello) = connect_ws(format!(
        "ws://{addr}/?session={}&since={}",
        old["session"].as_str().unwrap(),
        old["seq"]
    ))
    .await
    .unwrap();
    assert_eq!(hello["session"], "2");
    assert_eq!(hello["seq"], 2);
    assert_eq!(hello["historyFrom"], 1);
    assert_eq!(hello["resumed"], false);
    for seq in 1..=2 {
        assert_eq!(next_ws(&mut ws).await["seq"], seq);
    }
    assert_eq!(
        scraped(
            &metrics,
            "manta_json_stream_resumes_total{outcome=\"reset\"}"
        ),
        1
    );
}

#[tokio::test]
async fn a_resume_older_than_the_window_reports_a_gap() {
    let bus = Arc::new(SpotBus::new(SAMPLE_RATE_HZ, SystemTime::now(), 0).with_history_minutes(0));
    for _ in 0..63 {
        bus.publish(sample_spot());
    }
    let (addr, _, metrics, _shutdown) =
        spawn_server_with_bus(Duration::from_secs(5), None, bus).await;
    let (mut ws, hello) = connect_ws(format!("ws://{addr}/?session=0&since=3"))
        .await
        .unwrap();
    assert_eq!(hello["resumed"], false);
    assert_eq!(hello["historyFrom"], 14);
    for seq in 14..=63 {
        assert_eq!(next_ws(&mut ws).await["seq"], seq);
    }
    assert_eq!(
        scraped(&metrics, "manta_json_stream_resumes_total{outcome=\"gap\"}"),
        1
    );
}

#[tokio::test]
async fn a_resume_with_a_since_ahead_of_the_session_resets() {
    let (addr, bus, metrics, _shutdown) = spawn_server().await;
    bus.publish(sample_spot());
    let (mut ws, hello) = connect_ws(format!("ws://{addr}/?session=0&since=11"))
        .await
        .unwrap();
    assert_eq!(hello["resumed"], false);
    assert_eq!(next_ws(&mut ws).await["seq"], 1);
    assert_eq!(
        scraped(
            &metrics,
            "manta_json_stream_resumes_total{outcome=\"reset\"}"
        ),
        1
    );
}

#[tokio::test]
async fn a_resume_at_the_newest_seq_replays_nothing() {
    let (addr, bus, _, _shutdown) = spawn_server().await;
    bus.publish(sample_spot());
    let (mut ws, hello) = connect_ws(format!("ws://{addr}/?session=0&since=1"))
        .await
        .unwrap();
    assert_eq!(hello["resumed"], true);
    bus.publish(sample_spot());
    assert_eq!(next_ws(&mut ws).await["seq"], 2);
}

#[tokio::test]
async fn a_malformed_since_is_rejected_with_400() {
    let (addr, _, metrics, _shutdown) = spawn_server().await;
    match tokio_tungstenite::connect_async(format!("ws://{addr}/?since=abc")).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => {
            assert_eq!(r.status(), 400);
            assert_eq!(
                r.body().as_deref(),
                Some(b"since must be a whole number".as_slice())
            );
        }
        other => panic!("expected HTTP 400, got {other:?}"),
    }
    assert_eq!(
        scraped(
            &metrics,
            "manta_json_stream_resumes_total{outcome=\"invalid\"}"
        ),
        1
    );
}

#[tokio::test]
async fn resume_requests_over_the_per_ip_budget_get_429() {
    let (addr, _, metrics, _shutdown) = spawn_server().await;
    for _ in 0..30 {
        let (mut ws, _) = connect_ws(format!("ws://{addr}/?session=0&since=0"))
            .await
            .unwrap();
        ws.close(None).await.unwrap();
    }
    match tokio_tungstenite::connect_async(format!("ws://{addr}/?session=0&since=0")).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => assert_eq!(r.status(), 429),
        other => panic!("expected HTTP 429, got {other:?}"),
    }
    assert_eq!(
        scraped(
            &metrics,
            "manta_json_stream_resumes_total{outcome=\"refused\"}"
        ),
        1
    );
    connect_ws(format!("ws://{addr}")).await.unwrap();
}

#[tokio::test]
async fn a_shutdown_mid_replay_accounts_for_every_replay_record() {
    let (addr, bus, metrics, shutdown) = spawn_server().await;
    for _ in 0..5000 {
        bus.publish(sample_spot());
    }
    let (mut ws, hello) = connect_ws(format!("ws://{addr}/?session=0&since=0"))
        .await
        .unwrap();
    assert_eq!(hello["seq"], 5000);
    shutdown.send(true).unwrap();
    let mut received = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let Ok(text) = frame.to_text() {
                let v: serde_json::Value = serde_json::from_str(text).unwrap();
                assert_eq!(v["seq"], received + 1);
                received += 1;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        received + scraped(&metrics, "manta_json_stream_replay_abandoned_total"),
        5000
    );
}

#[tokio::test]
async fn raw_tcp_connections_never_replay() {
    let (addr, bus, _, _shutdown) = spawn_server().await;
    for _ in 0..3 {
        bus.publish(sample_spot());
    }
    let (mut tcp, hello) = connect_tcp(addr).await;
    assert_eq!(hello["seq"], 3);
    assert_eq!(hello["resumed"], false);
    bus.publish(sample_spot());
    assert_eq!(next_tcp(&mut tcp).await["seq"], 4);
}

// ---------------------------------------------------------------------------
// MAN-610: per-output spot policies on the JSON stream.
// ---------------------------------------------------------------------------

fn policy_spot(call: &str, policy: manta_spot::SpotPolicy, confidence: f32) -> Spot {
    Spot {
        callsign: call.to_string(),
        confidence,
        emission_state: match policy {
            manta_spot::SpotPolicy::Canonical => manta_spot::EmissionState::Confirmed,
            manta_spot::SpotPolicy::Permissive => manta_spot::EmissionState::Tentative,
        },
        policy_level: policy,
        ..sample_spot()
    }
}

/// MAN-610 scenarios "The JSON stream shows a call at first clean copy,
/// marked permissive" and "A permissive spot is promoted": the default
/// (permissive) stream sends the first copy with its level and confidence,
/// then the promotion once more, marked canonical.
#[tokio::test]
async fn permissive_default_publishes_first_copy_with_policy_level() {
    let (addr, bus, metrics, _shutdown) = spawn_server().await;
    let (mut tcp, _hello) = connect_tcp(addr).await;
    bus.publish(policy_spot(
        "K1ABC",
        manta_spot::SpotPolicy::Permissive,
        0.9,
    ));
    bus.publish(policy_spot(
        "K1ABC",
        manta_spot::SpotPolicy::Canonical,
        0.95,
    ));
    let first = next_tcp(&mut tcp).await;
    assert_eq!(first["dxCall"], "K1ABC");
    assert_eq!(first["policyLevel"], "permissive");
    assert!((first["decodeConfidence"].as_f64().unwrap() - 0.9).abs() < 1e-6);
    let second = next_tcp(&mut tcp).await;
    assert_eq!(second["dxCall"], "K1ABC");
    assert_eq!(second["policyLevel"], "canonical");
    assert!(second["decodeConfidence"].is_number());
    assert_eq!(
        scraped(
            &metrics,
            "manta_json_stream_spots_suppressed_by_policy_total"
        ),
        0
    );
}

/// MAN-610: `json_spot_policy = "canonical"` sends canonical spots only,
/// on `?since=` resume and live, over WebSocket and raw TCP alike, and
/// counts each withheld spot.
#[tokio::test]
async fn canonical_json_policy_skips_permissive_live_and_on_resume() {
    let bus = Arc::new(SpotBus::new(SAMPLE_RATE_HZ, SystemTime::now(), 7));
    bus.publish(policy_spot(
        "K1ABC",
        manta_spot::SpotPolicy::Permissive,
        0.9,
    ));
    bus.publish(policy_spot(
        "JA1ABC",
        manta_spot::SpotPolicy::Canonical,
        0.9,
    ));
    let (addr, bus, metrics, _shutdown) = spawn_server_with_policy(
        Duration::from_secs(5),
        None,
        bus,
        manta_spot::SpotPolicy::Canonical,
    )
    .await;
    let (mut ws, hello) = connect_ws(format!("ws://{addr}/?session=7&since=0"))
        .await
        .unwrap();
    assert_eq!(hello["seq"], 2);
    let replayed = next_ws(&mut ws).await;
    assert_eq!(
        replayed["dxCall"], "JA1ABC",
        "resume skips the permissive spot"
    );
    assert_eq!(replayed["policyLevel"], "canonical");
    assert_eq!(replayed["seq"], 2);

    let (mut tcp, _hello) = connect_tcp(addr).await;
    bus.publish(policy_spot(
        "W2XYZ",
        manta_spot::SpotPolicy::Permissive,
        0.9,
    ));
    bus.publish(policy_spot("W2XYZ", manta_spot::SpotPolicy::Canonical, 0.9));
    let live_ws = next_ws(&mut ws).await;
    assert_eq!(live_ws["dxCall"], "W2XYZ");
    assert_eq!(live_ws["policyLevel"], "canonical");
    let live_tcp = next_tcp(&mut tcp).await;
    assert_eq!(live_tcp["dxCall"], "W2XYZ");
    assert_eq!(live_tcp["policyLevel"], "canonical");
    assert_eq!(
        scraped(
            &metrics,
            "manta_json_stream_spots_suppressed_by_policy_total"
        ),
        3,
        "one on resume, one live per client"
    );
}
