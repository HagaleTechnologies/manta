//! MAN-12 acceptance scenario 1:
//!   Given manta has decoded and validated a CW spot
//!   When a telnet DX-cluster client connects to manta's cluster port and logs in
//!   Then it receives the spot in standard "DX de" RBN format

use manta_server::bus::SpotBus;
use manta_server::metrics::Metrics;
use manta_server::rbn;
use manta_spot::{Spot, SpotMode, SpotType};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const SAMPLE_RATE_HZ: f64 = 96_000.0;
const STATION_CALL: &str = "W3XYZ";

/// The session epoch every server in this file uses unless a test needs
/// real wall-clock time (MAN-92's `sh/dx XXm` window).
fn fixed_epoch() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

async fn spawn_server() -> (
    std::net::SocketAddr,
    Arc<SpotBus>,
    Arc<Metrics>,
    tokio::sync::watch::Sender<bool>,
    manta_server::tasks::ClientTasks,
) {
    spawn_server_with_drain_deadline(manta_server::tasks::CLIENT_DRAIN_DEADLINE).await
}

/// MAN-88: lets a test pick the wire layout (`rbn` vs `skimmer`) while
/// keeping the production drain deadline.
async fn spawn_server_with_format(
    line_format: rbn::LineFormat,
) -> (
    std::net::SocketAddr,
    Arc<SpotBus>,
    Arc<Metrics>,
    tokio::sync::watch::Sender<bool>,
    manta_server::tasks::ClientTasks,
) {
    spawn_server_with(
        manta_server::tasks::CLIENT_DRAIN_DEADLINE,
        line_format,
        fixed_epoch(),
        None,
        SpotMode::Cw,
    )
    .await
}

/// MAN-92: a server whose session started at `epoch`, so a test can place
/// spots inside and outside a real-time `sh/dx XXm` window.
async fn spawn_server_with_epoch(
    epoch: SystemTime,
) -> (
    std::net::SocketAddr,
    Arc<SpotBus>,
    Arc<Metrics>,
    tokio::sync::watch::Sender<bool>,
    manta_server::tasks::ClientTasks,
) {
    spawn_server_with(
        manta_server::tasks::CLIENT_DRAIN_DEADLINE,
        rbn::LineFormat::Rbn,
        epoch,
        None,
        SpotMode::Cw,
    )
    .await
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
    manta_server::tasks::ClientTasks,
) {
    spawn_server_with(
        drain_deadline,
        rbn::LineFormat::Rbn,
        fixed_epoch(),
        None,
        SpotMode::Cw,
    )
    .await
}

/// The single spawn body the helpers above delegate to -- MAN-45's drain
/// deadline, MAN-88's line format, MAN-92's session epoch and MAN-322's
/// listener mode are independent knobs on the same server.
async fn spawn_server_with(
    drain_deadline: Duration,
    line_format: rbn::LineFormat,
    epoch: SystemTime,
    history_minutes: Option<u32>,
    mode: SpotMode,
) -> (
    std::net::SocketAddr,
    Arc<SpotBus>,
    Arc<Metrics>,
    tokio::sync::watch::Sender<bool>,
    manta_server::tasks::ClientTasks,
) {
    let mut bus = SpotBus::new(SAMPLE_RATE_HZ, epoch, 0);
    if let Some(minutes) = history_minutes {
        bus = bus.with_history_minutes(minutes);
    }
    let bus = Arc::new(bus);
    let metrics = Arc::new(Metrics::new());
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let tasks = manta_server::tasks::new_client_tasks();
    // Kept alongside the clone moved into `serve()` (PR #75 review, round
    // 3) so a caller can directly inspect a client task's own join result
    // afterward -- a panicking task also drops its socket, so observing
    // the socket close alone can't distinguish a clean disconnect from a
    // handler panic.
    let tasks_handle = tasks.clone();
    let addr = spawn_listener_on(
        bus.clone(),
        metrics.clone(),
        shutdown_rx,
        tasks,
        drain_deadline,
        line_format,
        mode,
    )
    .await;

    (addr, bus, metrics, shutdown_tx, tasks_handle)
}

/// One telnet listener serving `mode` on an existing bus (MAN-322: the CW
/// and RTTY listeners of one daemon share its bus).
async fn spawn_listener_on(
    bus: Arc<SpotBus>,
    metrics: Arc<Metrics>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
    tasks: manta_server::tasks::ClientTasks,
    drain_deadline: Duration,
    line_format: rbn::LineFormat,
    mode: SpotMode,
) -> std::net::SocketAddr {
    spawn_listener_with_policy(
        bus,
        metrics,
        shutdown_rx,
        tasks,
        drain_deadline,
        line_format,
        mode,
        manta_spot::SpotPolicy::Canonical,
    )
    .await
}

/// `spawn_listener_on` with an explicit `[server].telnet_spot_policy`
/// (MAN-610); `spawn_listener_on` serves the canonical default.
#[allow(clippy::too_many_arguments)]
async fn spawn_listener_with_policy(
    bus: Arc<SpotBus>,
    metrics: Arc<Metrics>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
    tasks: manta_server::tasks::ClientTasks,
    drain_deadline: Duration,
    line_format: rbn::LineFormat,
    mode: SpotMode,
    spot_policy: manta_spot::SpotPolicy,
) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let limiter =
        manta_server::tasks::new_connection_limiter(manta_server::telnet::MAX_TELNET_CONNECTIONS);
    // MAN-86: 96 kS/s centred on 14.040 MHz -> a live passband of
    // 13992.0-14088.0 kHz, clipped to the 20m allocation at its lower edge
    // -> 14000.0-14088.0. Fixed so `skimmer_sett_gets_a_real_reply_in_the_documented_format`
    // has a stable expected value.
    let profile = std::sync::Arc::new(manta_server::telnet::StationProfile {
        call: STATION_CALL.to_string(),
        operator_name: None,
        operator_qth: None,
        operator_grid: None,
        sett: manta_server::sett::SettSettings {
            validation_level: manta_server::sett::ValidationLevel::Normal,
            cq_only: false,
            segments: manta_server::sett::segments_for_passband(
                14_040_000.0,
                (-SAMPLE_RATE_HZ / 2.0, SAMPLE_RATE_HZ / 2.0),
                1.0,
            ),
        },
    });
    tokio::spawn(async move {
        manta_server::telnet::serve(
            listener,
            bus,
            metrics,
            profile,
            shutdown_rx,
            tasks,
            limiter,
            manta_server::tasks::IpQuota::new(manta_server::telnet::MAX_TELNET_CONNECTIONS_PER_IP),
            manta_server::rate_limit::IpRateLimiter::new(
                manta_server::telnet::MAX_TELNET_COMMANDS,
                manta_server::telnet::COMMAND_RATE_WINDOW,
            ),
            drain_deadline,
            line_format,
            mode,
            spot_policy,
        )
        .await;
    });
    addr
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

/// Read lines until `stop` matches one, returning every line read.
///
/// MAN-86 review: once the peer has closed, `read_line` returns `Ok(0)`
/// forever, so a loop that only inspects the line's CONTENT spins until the
/// harness kills it. `connect_and_login` below is shared by most tests in
/// this file and has no surrounding timeout, so an early-close regression
/// would hang the whole suite instead of naming the line it never saw.
/// Zero bytes is EOF and fails immediately; the whole read is also bounded,
/// so a server that stops writing without closing fails the same way.
async fn read_lines_until(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    expecting: &str,
    stop: impl Fn(&str) -> bool,
) -> Vec<String> {
    let collect = async {
        let mut lines: Vec<String> = Vec::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            assert!(
                n > 0,
                "connection closed before {expecting}; lines seen: {lines:?}"
            );
            let done = stop(&line);
            lines.push(line);
            if done {
                return lines;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), collect)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {expecting}"))
}

async fn connect_and_login(
    addr: std::net::SocketAddr,
) -> (
    BufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (rd, mut wr) = stream.into_split();
    let mut reader = BufReader::new(rd);

    // MAN-86: the greeting is now a multi-line CW-Skimmer-shaped banner,
    // not a single `login: ` line -- read until the callsign prompt rather
    // than assuming the first line is it.
    let banner = read_lines_until(&mut reader, "the callsign prompt", |line| {
        line.to_lowercase().contains("enter your callsign")
    })
    .await;
    assert!(
        banner.iter().any(|line| line.contains("Welcome to")),
        "expected a greeting banner before the callsign prompt, got: {banner:?}"
    );

    wr.write_all(b"N0CALL\r\n").await.unwrap();

    // Consume the post-login greeting line(s) up through the station's
    // own prompt (`de W3XYZ-# >`) before the spot stream starts.
    read_lines_until(&mut reader, "the post-login station prompt", |line| {
        line.contains(STATION_CALL)
    })
    .await;

    (reader, wr)
}

#[tokio::test]
async fn standard_client_receives_spot_in_rbn_format_after_login() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, _wr) = connect_and_login(addr).await;

    let spot = sample_spot();
    let expected = rbn::format_line(
        &spot,
        STATION_CALL,
        bus.unix_ts_for(spot.sample_ts),
        rbn::LineFormat::Rbn,
    );
    bus.publish(spot);

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for spot line")
        .unwrap();

    assert_eq!(line.trim_end(), expected);
}

#[tokio::test]
async fn sh_dx_command_does_not_disconnect_the_client() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;

    wr.write_all(b"sh/dx\r\n").await.unwrap();

    // The connection must survive an unrecognized/read-only command --
    // a spot published afterward must still arrive.
    let spot = sample_spot();
    bus.publish(spot);

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("connection did not survive sh/dx")
        .unwrap();
    assert!(line.contains("DX de"), "line was: {line:?}");
}

#[tokio::test]
async fn sh_dx_replays_recent_spot_history_in_rbn_format() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;

    // History predates the client's connection entirely -- `sh/dx` reads
    // the bus's retained history, not the live broadcast subscription.
    let mut first = sample_spot();
    first.callsign = "K5ARH".to_string();
    let mut second = sample_spot();
    second.callsign = "N0CALL".to_string();
    let expected_first = rbn::format_line(
        &first,
        STATION_CALL,
        bus.unix_ts_for(first.sample_ts),
        rbn::LineFormat::Rbn,
    );
    let expected_second = rbn::format_line(
        &second,
        STATION_CALL,
        bus.unix_ts_for(second.sample_ts),
        rbn::LineFormat::Rbn,
    );
    bus.publish(first);
    bus.publish(second);

    let (mut reader, mut wr) = connect_and_login(addr).await;
    wr.write_all(b"sh/dx\r\n").await.unwrap();

    let mut line1 = String::new();
    let mut line2 = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line1))
        .await
        .expect("timed out waiting for first history line")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line2))
        .await
        .expect("timed out waiting for second history line")
        .unwrap();

    assert_eq!(line1.trim_end(), expected_first);
    assert_eq!(line2.trim_end(), expected_second);
}

#[tokio::test]
async fn sh_dx_history_replay_honors_the_unique_filter() {
    // Regression test (round-11 review): a spot suppressed on the live
    // stream by `set dx filter unique > n` must stay suppressed when the
    // same client replays it via `sh/dx` -- the filter must apply
    // consistently to both paths, not just the live one.
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;

    // Published BEFORE the client connects, so this is pure history --
    // sh/dx's replay path, not the live broadcast path.
    let mut first = sample_spot();
    first.callsign = "K5ARH".to_string();
    let mut second = sample_spot();
    second.callsign = "K5ARH".to_string();
    bus.publish(first); // occurrence 1: must be filtered out of history
    bus.publish(second); // occurrence 2: must survive the filter

    let (mut reader, mut wr) = connect_and_login(addr).await;
    wr.write_all(b"set dx filter unique > 1\r\n").await.unwrap();
    let mut ack = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut ack))
        .await
        .expect("timed out waiting for filter ack")
        .unwrap();

    wr.write_all(b"sh/dx\r\n").await.unwrap();

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for the surviving history line")
        .unwrap();
    assert!(
        line.contains("K5ARH"),
        "the second (unfiltered) occurrence must still appear: {line:?}"
    );

    // Only one history line should have arrived -- the first (filtered)
    // occurrence must not also show up.
    let mut extra = String::new();
    let extra_result =
        tokio::time::timeout(Duration::from_millis(300), reader.read_line(&mut extra)).await;
    assert!(
        extra_result.is_err(),
        "the filtered-out first occurrence must not appear in sh/dx history: {extra:?}"
    );
}

#[tokio::test]
async fn set_dx_filter_unique_suppresses_below_threshold_occurrences() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;

    wr.write_all(b"set dx filter unique > 1\r\n").await.unwrap();
    let mut ack = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut ack))
        .await
        .expect("timed out waiting for filter ack")
        .unwrap();
    assert!(ack.to_lowercase().contains("filter"), "ack was: {ack:?}");

    let mut spot = sample_spot();
    spot.callsign = "K5ARH".to_string();

    // First occurrence: occurrence_count becomes 1, filter requires > 1,
    // so this must NOT be forwarded.
    bus.publish(spot.clone());
    let mut suppressed = String::new();
    let first_result = tokio::time::timeout(
        Duration::from_millis(300),
        reader.read_line(&mut suppressed),
    )
    .await;
    assert!(
        first_result.is_err(),
        "first occurrence should have been filtered out, got: {suppressed:?}"
    );

    // Second occurrence: occurrence_count becomes 2, which clears the
    // > 1 threshold, so this one must arrive.
    bus.publish(spot);
    let mut forwarded = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut forwarded))
        .await
        .expect("second occurrence should have been forwarded")
        .unwrap();
    assert!(forwarded.contains("K5ARH"), "line was: {forwarded:?}");
}

#[tokio::test]
async fn filter_evaluates_each_spot_at_its_own_publication_time_not_drain_time() {
    // Regression test: two occurrences published back-to-back BEFORE the
    // client's task drains either one. `occurrence_count` must reflect
    // what each spot had at ITS OWN publish, not the running total by the
    // time the client gets around to checking it -- otherwise both the
    // first (which should be suppressed) and second occurrence would pass
    // a `unique > 1` filter once the count had already reached 2.
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;

    wr.write_all(b"set dx filter unique > 1\r\n").await.unwrap();
    let mut ack = String::new();
    reader.read_line(&mut ack).await.unwrap();

    let mut spot = sample_spot();
    spot.callsign = "K5ARH".to_string();
    bus.publish(spot.clone()); // occurrence 1: must be suppressed
    bus.publish(spot); // occurrence 2: must be forwarded

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for the second occurrence")
        .unwrap();
    assert!(line.contains("K5ARH"), "line was: {line:?}");

    // Exactly one line should have arrived -- the first occurrence must
    // not also show up as a second forwarded line.
    let mut extra = String::new();
    let extra_result =
        tokio::time::timeout(Duration::from_millis(300), reader.read_line(&mut extra)).await;
    assert!(
        extra_result.is_err(),
        "the suppressed first occurrence must not also arrive: {extra:?}"
    );
}

#[tokio::test]
async fn a_command_split_across_writes_survives_a_spot_arriving_mid_command() {
    // Regression test: the command line ("sh/dx") arrives in two TCP
    // writes with a live spot published in between -- forcing the
    // server's `tokio::select!` to cancel the in-progress read for the
    // spot branch, then resume reading the command's remainder. The full
    // command must still be recognized, not corrupted into "x" (parsed as
    // Command::Unknown, silently producing no history replay at all).
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;

    let mut history_spot = sample_spot();
    history_spot.callsign = "N0CALL".to_string();
    bus.publish(history_spot);

    wr.write_all(b"sh/d").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await; // let the server start awaiting more

    let live_spot = sample_spot();
    bus.publish(live_spot); // races the in-progress command read

    tokio::time::sleep(Duration::from_millis(50)).await;
    wr.write_all(b"x\r\n").await.unwrap(); // completes "sh/dx"

    // Collect whatever arrives over a bounded window -- the live spot's
    // broadcast delivery and the sh/dx history reply can interleave in
    // either order; what matters is that N0CALL (only ever reachable via
    // a correctly-reassembled "sh/dx", never via "x" parsed as
    // Command::Unknown) shows up at all.
    let mut lines = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            lines.push(line);
        }
    })
    .await;

    assert!(
        lines.iter().any(|l| l.contains("N0CALL")),
        "sh/dx must have been recognized, not corrupted into an unknown command; got: {lines:?}"
    );
}

#[tokio::test]
async fn shutdown_drains_an_already_queued_spot_before_disconnecting() {
    // Regression test: a spot published right as the daemon shuts down
    // (e.g. from TrackManager::finish() just before exit) must still
    // reach the client, not be dropped when the runtime tears the
    // connection's task down.
    let (addr, bus, _metrics, shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, _wr) = connect_and_login(addr).await;

    bus.publish(sample_spot());
    let _ = shutdown_tx.send(true);

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("a spot published right at shutdown must not be lost")
        .unwrap();
    assert!(line.contains("DX de"), "line was: {line:?}");

    let mut trailing = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut trailing))
        .await
        .expect("connection never closed after the shutdown drain")
        .unwrap();
    assert_eq!(n, 0, "expected EOF after shutdown drain, got: {trailing:?}");
}

/// Validation round 17 (CR-1): before this fix, `handle_client`'s pre-loop
/// login handshake (prompt write, login-line read, banner write) never
/// observed `shutdown` at all -- a client that received the prompt and then
/// simply stalled without sending a login line held its task inside
/// `read_line_bounded_with_timeout` for up to `bounded_io::IDLE_READ_TIMEOUT`
/// (30s), invisible to shutdown the whole time. The fix races every step of
/// the handshake against `shutdown.changed()`. This is fully deterministic
/// (no timing race): the "client" here never sends anything after reading
/// the prompt, so the ONLY way the connection can close is via the new
/// shutdown-aware branch -- without the fix this test would hang until the
/// assertion's own timeout fires.
///
/// MAN-45 remediate (code-review round 18, finding 2): also asserts the
/// abandoned backlog lands on `spots_dropped_shutdown_total`, NOT
/// `spots_dropped_write_failed_total` -- no write ever failed on this path,
/// the daemon shut down cleanly, and conflating the two would mislead an
/// operator reading `spots_dropped_write_failed_total`'s own "socket write
/// timed out or failed" HELP text.
#[tokio::test]
async fn shutdown_during_login_handshake_disconnects_promptly_instead_of_idling_out() {
    let (addr, bus, metrics, shutdown_tx, _tasks) = spawn_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    // Read (and discard) the whole greeting banner through its callsign
    // prompt (MAN-86: several lines, not one `login: ` line), then go
    // silent -- exactly a client that connects and never logs in.
    let mut got: Vec<u8> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&got).contains("Please enter your callsign: \r\n") {
        let mut buf = [0u8; 256];
        let n = tokio::time::timeout_at(deadline, stream.read(&mut buf))
            .await
            .expect("expected the greeting banner")
            .unwrap();
        assert!(
            n > 0,
            "connection closed before the callsign prompt: {got:?}"
        );
        got.extend_from_slice(&buf[..n]);
    }

    // Queued on this client's subscribed `rx` while it's stalled at the
    // login prompt, so the abandoned-backlog count below is provably
    // nonzero rather than a vacuous 0 == 0.
    bus.publish(sample_spot());
    bus.publish(sample_spot());

    let _ = shutdown_tx.send(true);

    let mut trailing = [0u8; 1];
    let read_result = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut trailing))
        .await
        .expect(
            "a client stalled in the pre-login handshake must disconnect promptly once \
             shutdown is signalled, not wait out the idle-read timeout",
        );
    assert_eq!(
        read_result.unwrap(),
        0,
        "expected EOF after shutdown during the login handshake"
    );

    assert_eq!(
        metrics.spots_dropped_shutdown_total(),
        2,
        "the two queued spots must be charged to the shutdown counter"
    );
    assert_eq!(
        metrics.spots_dropped_write_failed_total(),
        0,
        "no write ever failed on this path -- it must not inflate the write-failure counter"
    );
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
async fn shutdown_drain_deadline_counts_the_backlog_it_could_not_write() {
    let (addr, bus, metrics, shutdown_tx, _tasks) =
        spawn_server_with_drain_deadline(Duration::ZERO).await;
    let (mut reader, _wr) = connect_and_login(addr).await;

    // Published and signalled without an intervening await, so the client
    // task first wakes with all three already queued AND shutdown set.
    for _ in 0..3 {
        bus.publish(sample_spot());
    }
    let _ = shutdown_tx.send(true);

    // Read to EOF: the connection must close, not hang.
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

/// MAN-45 (PR #63 round-19 P1 review finding, re-raised against an earlier
/// head): once shutdown is pending, a backlogged client must not keep
/// winning the live-spot arm. `tokio::select!` picks a RANDOM ready arm, so
/// before the `if !shutdown.has_changed()` preconditions landed on every
/// write-capable arm (`telnet::handle_client`'s live-spot and command-read
/// arms, `json_stream`'s TCP and WS equivalents) a client with a backlog
/// could perform an UNBOUNDED number of two-`WRITE_TIMEOUT` live writes
/// after shutdown was signalled and before its own `CLIENT_DRAIN_DEADLINE`
/// clock ever started -- which `SHUTDOWN_DRAIN_DEADLINE`'s
/// `2 * WRITE_TIMEOUT + CLIENT_DRAIN_DEADLINE` model (manta-cli's `main.rs`)
/// cannot cover at any constant value.
///
/// The invariant is AT MOST ONE live write after shutdown, not zero: the
/// preconditions are evaluated when `select!` is entered, so a handler
/// already parked in `select!` when shutdown fires can still take the
/// live-spot arm once (both arms are ready and the pick is random) before
/// the next trip through the loop disables it for good. One is exactly what
/// the outer deadline budgets for.
///
/// Repeated independent trials because `select!` picks a random ready arm,
/// so one trial only samples one coin flip. Measured honesty note, from
/// running this test against a build with both of `handle_client`'s
/// preconditions deleted: that build ALSO stays within the bound here
/// (`delivered` came out 0 or 1 in every trial, the same distribution the
/// fixed build produces). Reaching two or more post-shutdown live writes
/// needs writes slow enough to matter -- a client that has stopped reading,
/// so each write runs against `WRITE_TIMEOUT` -- which is a tens-of-seconds
/// test this suite deliberately does not carry. So this locks the observable
/// invariant the outer `SHUTDOWN_DRAIN_DEADLINE` model depends on (at most
/// one live write precedes the drain, and every published spot is either
/// delivered or counted); it is a guard against that invariant regressing,
/// not a demonstration that the preconditions are load-bearing in this
/// fast-write scenario.
#[tokio::test]
async fn shutdown_bounds_live_writes_to_at_most_one_before_the_drain() {
    const TRIALS: usize = 16;
    const QUEUED: usize = 4;

    for trial in 0..TRIALS {
        // Zero drain deadline so the trial resolves immediately: whatever
        // the live arm did NOT write is abandoned and counted rather than
        // slowly written out, which is what makes `delivered` the exact
        // count of post-shutdown LIVE writes.
        let (addr, bus, metrics, shutdown_tx, _tasks) =
            spawn_server_with_drain_deadline(Duration::ZERO).await;
        let (mut reader, _wr) = connect_and_login(addr).await;

        // Published and signalled without an intervening await (this test
        // runs on the current-thread runtime), so the client task first
        // wakes with the whole backlog queued AND shutdown already set --
        // the exact interleaving the finding describes.
        for _ in 0..QUEUED {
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

        assert!(
            delivered <= 1,
            "trial {trial}: at most one live spot write may precede the shutdown drain \
             (the outer SHUTDOWN_DRAIN_DEADLINE budgets for exactly one), got {delivered}",
        );
        assert_eq!(
            delivered
                + metrics.spots_dropped_write_failed_total() as usize
                + metrics.spots_dropped_shutdown_total() as usize,
            QUEUED,
            "trial {trial}: every published spot must be delivered or counted, never neither",
        );
    }
}

#[tokio::test]
async fn connecting_client_is_counted_in_metrics() {
    let (addr, _bus, metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (_reader, _wr) = connect_and_login(addr).await;

    // Give the accept/login task a moment to run and increment the gauge.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(metrics
        .render_prometheus_text()
        .contains("manta_telnet_clients_connected 1"));
}

/// MAN-61: `ConnectionLimiter` alone bounds only the total connection
/// ceiling, not what one source can hold of it -- a source that opens
/// `MAX_TELNET_CONNECTIONS_PER_IP` connections and stays logged in with
/// nothing further to say (real, legitimate telnet client behavior --
/// module docs) must have its NEXT connection attempt declined, without
/// disturbing the ones it already holds.
#[tokio::test]
async fn a_source_past_its_per_ip_connection_cap_is_declined_without_disturbing_its_existing_connections(
) {
    let (addr, bus, metrics, _shutdown_tx, _tasks) = spawn_server().await;

    let mut clients = Vec::new();
    for _ in 0..manta_server::telnet::MAX_TELNET_CONNECTIONS_PER_IP {
        clients.push(connect_and_login(addr).await);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        metrics.render_prometheus_text().contains(&format!(
            "manta_telnet_clients_connected {}",
            manta_server::telnet::MAX_TELNET_CONNECTIONS_PER_IP
        )),
        "all {} connections from this source must have been admitted",
        manta_server::telnet::MAX_TELNET_CONNECTIONS_PER_IP
    );

    // One more from the SAME source (127.0.0.1, like every connection in
    // this test) must be declined outright: the socket closes with no
    // login prompt at all, rather than being admitted and then later
    // disconnected.
    let mut extra = TcpStream::connect(addr).await.unwrap();
    let mut buf = [0u8; 1];
    let read_result = tokio::time::timeout(Duration::from_secs(2), extra.read(&mut buf))
        .await
        .expect("a declined connection must close promptly, not hang");
    assert_eq!(
        read_result.unwrap(),
        0,
        "a source past its per-IP cap must get EOF (no login prompt), not be admitted"
    );

    // The existing, already-admitted connections must be completely
    // unaffected by the decline -- still logged in and still receiving
    // spots normally.
    let spot = sample_spot();
    let expected = rbn::format_line(
        &spot,
        STATION_CALL,
        bus.unix_ts_for(spot.sample_ts),
        rbn::LineFormat::Rbn,
    );
    bus.publish(spot);
    for (reader, _wr) in clients.iter_mut() {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("an already-admitted client must be unaffected by a later decline")
            .unwrap();
        assert_eq!(line.trim_end(), expected);
    }
}

#[tokio::test]
async fn a_logged_in_client_that_sends_no_commands_survives_past_the_login_idle_timeout() {
    // Regression test (round-5 review, telnet.rs:117): a real telnet
    // client is read-mostly -- it may sit logged in for minutes with
    // nothing to say while just watching spots. The idle-read timeout must
    // guard login (a client that never sends a callsign) and an
    // in-progress partial command, NOT the steady-state "waiting for the
    // next command" state -- disconnecting a quiet-but-healthy client
    // after `bounded_io::IDLE_READ_TIMEOUT` was the bug.
    //
    // This needs a genuine wall-clock wait past that deadline: mixing
    // `tokio::time::pause`/`advance` with this test's real TCP sockets
    // (tried first) made the server reset every connection outright --
    // paused-time auto-advance doesn't coexist safely with real socket
    // I/O on this runtime, so a real (if slow) wait is the trustworthy
    // option here.
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, _wr) = connect_and_login(addr).await;

    tokio::time::sleep(manta_server::bounded_io::IDLE_READ_TIMEOUT + Duration::from_secs(1)).await;

    // The connection must still be alive: a spot published after crossing
    // the old timeout threshold must still be delivered, not met with a
    // connection the server already closed out from under the client.
    let spot = sample_spot();
    bus.publish(spot);

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("client must still be connected past the old login-only idle timeout")
        .unwrap();
    assert!(line.contains("DX de"), "line was: {line:?}");
}

#[tokio::test]
async fn a_line_with_no_newline_past_the_max_length_is_disconnected_not_crashed() {
    // MAN-22 acceptance: an unterminated line past `bounded_io::MAX_LINE_BYTES`
    // is rejected as a protocol violation (bounded_io.rs is unit-tested for
    // this directly), but that alone doesn't prove the real telnet server
    // wires the bound through end-to-end -- an oversized line could in
    // principle still grow an internal buffer, wedge the connection, or
    // take the whole listener down before the accept loop's own error
    // handling ever sees it. Send one over a real socket and confirm: the
    // offending connection is cleanly closed, and the server (and other
    // clients) keep working afterward.
    let (addr, bus, _metrics, _shutdown_tx, tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;

    let oversized = vec![b'A'; manta_server::bounded_io::MAX_LINE_BYTES + 1];
    wr.write_all(&oversized).await.unwrap();
    // Deliberately never send a newline -- this is the "no terminator at
    // all" shape bounded_io.rs's unit test also covers.

    let mut trailing = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut trailing))
        .await
        .expect("server must actively close an oversized-line connection, not hang")
        .unwrap_or(0);
    assert_eq!(
        n, 0,
        "expected the offending connection to be closed, got: {trailing:?}"
    );

    // The socket closing is consistent with EITHER a clean protocol-error
    // disconnect OR a panic in the client-handler task (dropping the task
    // also drops the socket) -- so it alone doesn't distinguish them
    // (PR #75 review, round 3). Directly inspect the tracked task's own
    // join result, before spawning the second client below so there's no
    // ambiguity about which task's result this is.
    let join_result = tokio::time::timeout(Duration::from_secs(5), async {
        tasks.lock().await.join_next().await
    })
    .await
    .expect("oversized-line client handler task did not complete in time")
    .expect("client handler task set was unexpectedly empty");
    if let Err(join_err) = join_result {
        assert!(
            !join_err.is_panic(),
            "client handler task panicked on an oversized line: {join_err}"
        );
    }

    // The server itself must still be healthy: a fresh client can connect,
    // log in, and receive a spot.
    let (mut reader2, _wr2) = connect_and_login(addr).await;
    let spot = sample_spot();
    bus.publish(spot);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader2.read_line(&mut line))
        .await
        .expect("server must still serve other clients after an oversized line")
        .unwrap();
    assert!(line.contains("DX de"), "line was: {line:?}");
}

#[tokio::test]
async fn client_flooding_commands_past_the_rate_budget_is_disconnected() {
    // Regression test (round-14 review): an established (logged-in)
    // client could previously send an unlimited sequence of complete
    // commands with no rate or lifetime budget -- each `set dx filter`
    // (or worse, repeated `sh/dx/50`) is real CPU/bandwidth work. A
    // client must be disconnected once it exceeds a small per-window
    // command budget.
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;

    for i in 0..manta_server::telnet::MAX_TELNET_COMMANDS {
        wr.write_all(b"set dx filter unique > 1\r\n").await.unwrap();
        let mut ack = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut ack))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for ack #{i} within the budget"))
            .unwrap_or_else(|_| panic!("read error waiting for ack #{i} within the budget"));
        assert!(
            ack.to_lowercase().contains("filter"),
            "expected a filter ack within budget, got: {ack:?}"
        );
    }

    // One more command, past the budget, must end the connection instead
    // of getting another ack.
    wr.write_all(b"set dx filter unique > 1\r\n").await.unwrap();
    let mut extra = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut extra))
        .await
        .expect("server never responded after the command budget was exceeded")
        .unwrap_or(0);
    assert_eq!(
        n, 0,
        "expected the connection to close after exceeding the command budget, got: {extra:?}"
    );
}

#[tokio::test]
async fn a_second_connection_from_the_same_ip_cannot_multiply_the_command_rate_budget() {
    // MAN-57: the per-connection RateLimiter alone let a source multiply
    // its effective command rate by opening more connections -- each one
    // got its own full independent budget. A second connection from the
    // SAME source IP must draw against the same shared aggregate budget
    // as the first, not get a fresh one of its own.
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader_a, mut wr_a) = connect_and_login(addr).await;
    let (mut reader_b, mut wr_b) = connect_and_login(addr).await;

    // Connection A alone consumes the ENTIRE shared per-source budget --
    // each ack proves the command was accepted, well within what a lone
    // connection's own per-connection budget would also allow.
    for i in 0..manta_server::telnet::MAX_TELNET_COMMANDS {
        wr_a.write_all(b"set dx filter unique > 1\r\n")
            .await
            .unwrap();
        let mut ack = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader_a.read_line(&mut ack))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for ack #{i} on connection A"))
            .unwrap_or_else(|_| panic!("read error waiting for ack #{i} on connection A"));
        assert!(
            ack.to_lowercase().contains("filter"),
            "expected a filter ack within budget on connection A, got: {ack:?}"
        );
    }

    // Connection B is a FRESH connection with its own untouched
    // per-connection RateLimiter, so under the old (per-connection-only)
    // behavior this command would succeed. It must instead be rejected,
    // because the shared per-IP budget A already exhausted is checked
    // too.
    wr_b.write_all(b"set dx filter unique > 1\r\n")
        .await
        .unwrap();
    let mut extra = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader_b.read_line(&mut extra))
        .await
        .expect("server never responded on connection B after the shared budget was exhausted")
        .unwrap_or(0);
    assert_eq!(
        n, 0,
        "expected connection B to be disconnected once the SHARED per-IP budget \
         (already exhausted by connection A) was exceeded, got: {extra:?}"
    );
}

/// MAN-87 scenario 1: Windows `telnet.exe`, PuTTY's telnet mode and most
/// DX-cluster client software send IAC option negotiation the instant the
/// connection opens. Before the fix, the `0xFF` bytes failed the login
/// read's UTF-8 validation and the connection was dropped with
/// "login read rejected ... error=line contains invalid UTF-8" before the
/// callsign was ever read.
#[tokio::test]
async fn a_client_that_negotiates_telnet_options_still_logs_in() {
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let mut reader = BufReader::new(rd);

    // MAN-86: the greeting is a multi-line banner; read through the
    // callsign prompt, not just its first line.
    read_lines_until(&mut reader, "the callsign prompt", |line| {
        line.to_lowercase().contains("enter your callsign")
    })
    .await;

    // IAC WILL TERMINAL-TYPE(24), IAC DO SUPPRESS-GO-AHEAD(3), callsign.
    wr.write_all(b"\xff\xfb\x18\xff\xfd\x03W5AU\r\n")
        .await
        .unwrap();

    // The refusals and the greeting are separate writes -- read until both
    // have arrived rather than assuming one TCP segment carries them.
    let mut got: Vec<u8> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&got).contains(STATION_CALL) {
        let mut chunk = [0u8; 256];
        let n = tokio::time::timeout_at(deadline, reader.read(&mut chunk))
            .await
            .expect("server must answer the negotiation, not stall")
            .unwrap();
        assert!(n > 0, "connection closed before login completed: {got:?}");
        got.extend_from_slice(&chunk[..n]);
    }
    // Every option is refused: IAC DONT TERMINAL-TYPE, IAC WONT SGA.
    assert_eq!(
        &got[..6],
        &[0xff, 0xfe, 0x18, 0xff, 0xfc, 0x03],
        "expected the negotiation to be refused, got {got:?}"
    );
}

/// MAN-87 scenario 2: RFC 854's NVT encodes Enter as CR NUL, and macOS
/// `telnet(1)` with piped stdin sends the callsign that way with no
/// trailing newline at all, closing its write half afterwards.
#[tokio::test]
async fn a_login_terminated_with_cr_nul_and_no_newline_is_accepted() {
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let mut reader = BufReader::new(rd);

    // MAN-86: the greeting is a multi-line banner; read through the
    // callsign prompt, not just its first line.
    read_lines_until(&mut reader, "the callsign prompt", |line| {
        line.to_lowercase().contains("enter your callsign")
    })
    .await;

    wr.write_all("W5AU\r\u{0}".as_bytes()).await.unwrap();
    drop(wr); // EOF, exactly as piped-stdin telnet does

    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_to_end(&mut rest))
        .await
        .expect("server must not stall")
        .unwrap();
    assert!(
        String::from_utf8_lossy(&rest).contains(STATION_CALL),
        "expected the post-login prompt, got {:?}",
        String::from_utf8_lossy(&rest)
    );
}

/// MAN-87 review round 2 (C1): the interactive case, not just piped
/// stdin -- BSD/macOS `telnet(1)`'s `crlf` toggle defaults to FALSE, so
/// Enter is sent as CR NUL while the client stays interactive (its write
/// half is never closed). The test above only proves the EOF-after-CR-NUL
/// case; without this fix the server never finds a line to trim and the
/// client is dropped by the idle timeout instead of logging in.
#[tokio::test]
async fn a_login_terminated_with_cr_nul_is_accepted_with_the_connection_kept_open() {
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let mut reader = BufReader::new(rd);

    // MAN-86: the greeting is a multi-line banner; read through the
    // callsign prompt, not just its first line.
    read_lines_until(&mut reader, "the callsign prompt", |line| {
        line.to_lowercase().contains("enter your callsign")
    })
    .await;

    wr.write_all("W5AU\r\u{0}".as_bytes()).await.unwrap();
    // Deliberately NOT dropping `wr` here -- an interactive client keeps
    // its write half open, waiting on the post-login greeting.

    let mut got: Vec<u8> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&got).contains(STATION_CALL) {
        let mut chunk = [0u8; 256];
        let n = tokio::time::timeout_at(deadline, reader.read(&mut chunk))
            .await
            .expect("server must not stall waiting for an EOF that never comes")
            .unwrap();
        assert!(n > 0, "connection closed before login completed: {got:?}");
        got.extend_from_slice(&chunk[..n]);
    }
}

/// Round-3 validation, code-review finding 1: `read_line_bounded_telnet`
/// recognizes CR NUL as a line terminator (C1, above) but leaves both
/// bytes in the assembled line. `trim_login` stripped them on the LOGIN
/// path only -- the command path passed `cmd_line` straight to
/// `command::parse`, whose `str::trim` does not strip NUL, so `"sh/dx\r\0"`
/// tokenized to `["SH", "DX", "\0"]` and matched no command arm: an
/// interactive BSD/macOS `telnet(1)` client (or Windows `telnet.exe`, or
/// PuTTY telnet mode -- the exact clients this ticket exists to support)
/// could log in but every command it issued silently did nothing. Proves
/// the command line is now trimmed with the same predicate before parsing.
#[tokio::test]
async fn a_command_terminated_with_cr_nul_from_an_interactive_client_is_recognized() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;

    // Published BEFORE login: pure history, reachable ONLY via a
    // correctly-parsed `sh/dx` replay -- unlike a live-published spot,
    // this proves the command was actually recognized as `ShowDx` rather
    // than silently accepted-but-ignored as `Command::Unknown` (which
    // would leave the connection alive with nothing to distinguish it).
    let spot = sample_spot();
    let expected = rbn::format_line(
        &spot,
        STATION_CALL,
        bus.unix_ts_for(spot.sample_ts),
        rbn::LineFormat::Rbn,
    );
    bus.publish(spot);

    let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let mut reader = BufReader::new(rd);

    // MAN-86: the greeting is a multi-line banner; read through the
    // callsign prompt, not just its first line.
    read_lines_until(&mut reader, "the callsign prompt", |line| {
        line.to_lowercase().contains("enter your callsign")
    })
    .await;

    wr.write_all("W5AU\r\u{0}".as_bytes()).await.unwrap();
    // Deliberately NOT dropping `wr` -- an interactive client keeps its
    // write half open, exactly as `crlf`-off BSD/macOS telnet(1) does.

    let mut got: Vec<u8> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&got).contains(STATION_CALL) {
        let mut chunk = [0u8; 256];
        let n = tokio::time::timeout_at(deadline, reader.read(&mut chunk))
            .await
            .expect("server must not stall waiting for an EOF that never comes")
            .unwrap();
        assert!(n > 0, "connection closed before login completed: {got:?}");
        got.extend_from_slice(&chunk[..n]);
    }

    // Issue "sh/dx" the same way this client's Enter key sends it: CR NUL,
    // connection kept open.
    wr.write_all("sh/dx\r\u{0}".as_bytes()).await.unwrap();

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect(
            "sh/dx over a CR-NUL-terminated command line must replay history, \
             not be silently parsed as Unknown",
        )
        .unwrap();
    assert_eq!(line.trim_end(), expected);
}

/// MAN-538: a valid multi-byte character whose bytes arrive in two TCP
/// writes is read as one line (here an unknown command), not rejected as
/// invalid UTF-8 with the connection dropped.
#[tokio::test]
async fn a_command_with_a_character_split_across_tcp_writes_is_read_whole() {
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let mut reader = BufReader::new(rd);
    read_lines_until(&mut reader, "the callsign prompt", |line| {
        line.to_lowercase().contains("enter your callsign")
    })
    .await;

    wr.write_all(b"W5AU\r\n").await.unwrap();
    let mut got: Vec<u8> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&got).contains(STATION_CALL) {
        let mut chunk = [0u8; 256];
        let n = tokio::time::timeout_at(deadline, reader.read(&mut chunk))
            .await
            .expect("login must complete")
            .unwrap();
        assert!(n > 0, "connection closed before login completed: {got:?}");
        got.extend_from_slice(&chunk[..n]);
    }

    // `€` is E2 82 AC: the first two bytes in one segment, the last in the
    // next.
    wr.write_all(b"caf\xE2\x82").await.unwrap();
    wr.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    wr.write_all(b"\xAC\r\n").await.unwrap();

    let lines = read_lines_until(&mut reader, "the unknown-command reply", |line| {
        line.contains("Unknown command")
    })
    .await;
    assert!(!lines.is_empty());
}

#[tokio::test]
async fn a_connecting_client_gets_the_cw_skimmer_shaped_banner_and_callsign_prompt() {
    // MAN-86 scenario 2. Byte-level, because the exact wording is the
    // compatibility contract -- see
    // docs/DECISIONS/2026-09-07-man86-aggregator-sett-handshake.md.
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (rd, _wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let mut reader = BufReader::new(rd);

    let mut l1 = String::new();
    reader.read_line(&mut l1).await.unwrap();
    assert_eq!(l1, "Welcome to the manta Telnet cluster port!\r\n");

    let mut l2 = String::new();
    reader.read_line(&mut l2).await.unwrap();
    assert!(l2.starts_with("manta "), "operator line was: {l2:?}");
    assert!(l2.contains("is operated by"), "operator line was: {l2:?}");
    assert!(l2.contains(STATION_CALL), "operator line was: {l2:?}");

    let mut l3 = String::new();
    reader.read_line(&mut l3).await.unwrap();
    assert_eq!(l3, "Please enter your callsign: \r\n");
}

#[tokio::test]
async fn skimmer_sett_gets_a_real_reply_in_the_documented_format() {
    // MAN-86 scenario 1. Aggregator manual v6.0 §9.2: a source that never
    // answers SETT has its spots dropped.
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;

    wr.write_all(b"SKIMMER/SETT\r\n").await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("SETT must be answered, not silently ignored")
        .unwrap();
    // spawn_server() uses 96 kS/s centred on 14.040 MHz -> 13992.0-14088.0,
    // clipped to the 20m allocation at its lower edge.
    assert_eq!(line, "SETT: vlNormal 14000.0-14088.0\r\n");
}

#[tokio::test]
async fn a_bare_sett_is_answered_too() {
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;
    wr.write_all(b"SETT\r\n").await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(line.starts_with("SETT: vlNormal"), "line was: {line:?}");
}

#[tokio::test]
async fn sett_does_not_disturb_the_spot_stream() {
    // The handshake must be transparent to normal operation: a spot
    // published after SETT still arrives, unmangled.
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;
    wr.write_all(b"SKIMMER/SETT\r\n").await.unwrap();
    let mut sett = String::new();
    reader.read_line(&mut sett).await.unwrap();

    let spot = sample_spot();
    let expected = rbn::format_line(
        &spot,
        STATION_CALL,
        bus.unix_ts_for(spot.sample_ts),
        rbn::LineFormat::Rbn,
    );
    bus.publish(spot);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(line.trim_end(), expected);
}

/// MAN-87 remediation (PR #129 Codex review): the refusals answering a
/// login-time negotiation are written before the greeting, outside the
/// command loop. When that write failed, `?` ended the task through the
/// logging-only catch-all, and the spots queued on this client's `rx`
/// during the login read were abandoned without reaching
/// `spots_dropped_write_failed_total` (ARCHITECTURE §8). The client here
/// negotiates, sends its callsign and resets the connection, so the server
/// reads a complete login line and then writes its refusal into a reset
/// socket.
///
/// Linux only: the test relies on data that arrived before the reset
/// staying readable, which Linux's TCP stack does and other platforms'
/// may not (Windows can discard it, failing the login read before the
/// write under test is reached).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_failed_negotiation_reply_write_at_login_counts_the_abandoned_backlog() {
    let (addr, bus, metrics, _shutdown_tx, tasks) = spawn_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    // MAN-86: the greeting is a multi-line banner -- read through its
    // callsign prompt rather than assuming one short read holds it.
    let mut got: Vec<u8> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&got).contains("Please enter your callsign: \r\n") {
        let mut buf = [0u8; 256];
        let n = tokio::time::timeout_at(deadline, stream.read(&mut buf))
            .await
            .expect("expected the greeting banner")
            .unwrap();
        assert!(
            n > 0,
            "connection closed before the callsign prompt: {got:?}"
        );
        got.extend_from_slice(&buf[..n]);
    }

    // Queued on this client's `rx` while it is still at the login prompt,
    // so the count asserted below is provably nonzero.
    bus.publish(sample_spot());
    bus.publish(sample_spot());

    // IAC WILL TERMINAL-TYPE, then the callsign, then an RST. `try_write`
    // and the blocking sleep keep this current-thread runtime from polling
    // the server task until the kernel has processed both the data and the
    // reset, so the login read succeeds and the refusal write fails.
    let login = b"\xff\xfb\x18W5AU\r\n";
    assert_eq!(stream.try_write(login).unwrap(), login.len());
    stream.set_zero_linger().unwrap();
    drop(stream);
    std::thread::sleep(Duration::from_millis(100));

    manta_server::tasks::await_all(&tasks, Duration::from_secs(5)).await;

    assert_eq!(
        metrics.spots_dropped_write_failed_total(),
        2,
        "both spots queued during the login read must be counted when the refusal write fails"
    );
}

/// MAN-88 Scenario 1, end to end: the bytes on the wire, not just the
/// renderer's return value. Asserts against literal column numbers, so a
/// regression in any layer between `format_line` and the socket is caught --
/// the other tests in this file build their expectation by calling
/// `format_line` themselves and would not.
#[tokio::test]
async fn a_live_spot_arrives_in_the_fixed_column_ak1a_layout() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, _wr) = connect_and_login(addr).await;

    let spot = sample_spot();
    let unix_ts = bus.unix_ts_for(spot.sample_ts);
    bus.publish(spot);

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for spot line")
        .unwrap();
    let line = line.trim_end();

    let secs_of_day = unix_ts.rem_euclid(86_400);
    let zulu = format!("{:02}{:02}Z", secs_of_day / 3600, (secs_of_day % 3600) / 60);
    assert_eq!(line.find(&zulu).unwrap() + 1, 71, "line was: {line:?}");
    assert_eq!(line.find("CW").unwrap() + 1, 42, "line was: {line:?}");
    assert!(line.contains("14027.10"), "line was: {line:?}");
}

/// MAN-88 Scenario 2, end to end.
#[tokio::test]
async fn a_skimmer_mode_server_emits_the_no_mode_column_layout() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) =
        spawn_server_with_format(rbn::LineFormat::Skimmer).await;
    let (mut reader, _wr) = connect_and_login(addr).await;

    let spot = sample_spot();
    let unix_ts = bus.unix_ts_for(spot.sample_ts);
    bus.publish(spot);

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for spot line")
        .unwrap();
    let line = line.trim_end();

    assert!(
        !line.contains(" CW "),
        "mode column still present: {line:?}"
    );
    let secs_of_day = unix_ts.rem_euclid(86_400);
    let zulu = format!("{:02}{:02}Z", secs_of_day / 3600, (secs_of_day % 3600) / 60);
    assert_eq!(line.find(&zulu).unwrap() + 1, 67, "line was: {line:?}");
}

/// The `sh/dx` replay path renders through the same function -- confirm it
/// honours the configured format rather than defaulting.
#[tokio::test]
async fn sh_dx_history_also_honours_the_configured_line_format() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) =
        spawn_server_with_format(rbn::LineFormat::Skimmer).await;
    let spot = sample_spot();
    let unix_ts = bus.unix_ts_for(spot.sample_ts);
    bus.publish(spot);

    let (mut reader, mut wr) = connect_and_login(addr).await;
    wr.write_all(b"sh/dx\r\n").await.unwrap();

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for history line")
        .unwrap();
    let line = line.trim_end();

    assert!(!line.contains(" CW "), "line was: {line:?}");
    // Assert the positive property too, not just the absence of the mode
    // column: a banner, a blank line or an error string would satisfy the
    // negative on its own.
    let secs_of_day = unix_ts.rem_euclid(86_400);
    let zulu = format!("{:02}{:02}Z", secs_of_day / 3600, (secs_of_day % 3600) / 60);
    assert_eq!(
        line.find(&zulu).map(|i| i + 1),
        Some(67),
        "line was: {line:?}"
    );
}

#[tokio::test]
async fn bye_replies_cu_agn_and_closes_the_connection() {
    // MAN-86 scenario 3. Reproduced on current main as: zero reply bytes,
    // socket stays open.
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;

    wr.write_all(b"BYE\r\n").await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("BYE must be answered")
        .unwrap();
    assert_eq!(line, "CU AGN!\r\n");

    let mut rest = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut rest))
        .await
        .expect("the connection must close after BYE, not hang")
        .unwrap();
    assert_eq!(n, 0, "expected EOF after BYE, got: {rest:?}");
}

#[tokio::test]
async fn an_implausible_login_is_rejected_and_the_connection_closed() {
    // Reproduced on current main as: `NOT A CALLSIGN AT ALL` accepted, the
    // normal `de W3XYZ-# >` prompt returned.
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let mut reader = BufReader::new(rd);
    read_lines_until(&mut reader, "the callsign prompt", |line| {
        line.to_lowercase().contains("enter your callsign")
    })
    .await;
    wr.write_all(b"NOT A CALLSIGN AT ALL\r\n").await.unwrap();

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(
        !line.contains(STATION_CALL),
        "a rejected login must not reach the post-login prompt, got: {line:?}"
    );

    let mut rest = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut rest))
        .await
        .expect("a rejected login must close the connection, not hang")
        .unwrap();
    assert_eq!(n, 0, "expected EOF after a rejected login, got: {rest:?}");
}

#[tokio::test]
async fn a_login_with_trailing_cr_nul_from_a_real_telnet_client_is_accepted() {
    // RFC 854's NVT Enter encoding must NOT be treated as garbage -- the
    // bytes are stripped, the callsign underneath is accepted.
    //
    // PR #128 review: `CR NUL` is sent with NO trailing `LF` (that IS the
    // whole terminator on an NVT -- macOS `telnet` sends exactly these
    // bytes). An earlier version of this test appended a `\n`, which made
    // it pass against a read path that only ever completed on `\n` and
    // hid a 30-second login timeout for every such client.
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let mut reader = BufReader::new(rd);
    read_lines_until(&mut reader, "the callsign prompt", |line| {
        line.to_lowercase().contains("enter your callsign")
    })
    .await;
    wr.write_all(b"N0CALL\r\x00").await.unwrap();

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(
        line.contains(STATION_CALL),
        "expected the post-login prompt, got: {line:?}"
    );
}

#[tokio::test]
async fn sett_and_bye_terminated_with_cr_nul_only_are_answered() {
    // PR #128 review: post-login commands from an NVT client arrive
    // `SETT\r\0` / `BYE\r\0` with no `LF` at all. Before the Telnet read
    // path recognized `CR NUL`, they stayed buffered indefinitely --
    // Aggregator's SETT probe would never be answered, which is the exact
    // failure (manual v6.0 §9.2) this ticket exists to remove.
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let mut reader = BufReader::new(rd);
    read_lines_until(&mut reader, "the callsign prompt", |line| {
        line.to_lowercase().contains("enter your callsign")
    })
    .await;
    wr.write_all(b"N0CALL\r\x00").await.unwrap();
    read_lines_until(&mut reader, "the post-login station prompt", |line| {
        line.contains(STATION_CALL)
    })
    .await;

    wr.write_all(b"SKIMMER/SETT\r\x00").await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("SETT terminated with CR NUL must be answered")
        .unwrap();
    assert_eq!(line, "SETT: vlNormal 14000.0-14088.0\r\n");

    wr.write_all(b"BYE\r\x00").await.unwrap();
    let mut bye = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut bye))
        .await
        .expect("BYE terminated with CR NUL must be answered")
        .unwrap();
    assert_eq!(bye, "CU AGN!\r\n");
}

// ---------------------------------------------------------------------------
// MAN-92: replies for unknown commands and `sh/version`, scoped `sh/dx`.
// ---------------------------------------------------------------------------

fn version_line() -> String {
    format!("manta {}\r\n", env!("CARGO_PKG_VERSION"))
}

fn spot_on(callsign: &str, freq_hz: f64) -> Spot {
    let mut spot = sample_spot();
    spot.callsign = callsign.to_string();
    spot.freq_hz = freq_hz;
    spot
}

fn rbn_row(bus: &SpotBus, spot: &Spot) -> String {
    rbn::format_line(
        spot,
        STATION_CALL,
        bus.unix_ts_for(spot.sample_ts),
        rbn::LineFormat::Rbn,
    )
}

/// Sends `command`, then `sh/version` as an ordered barrier, and returns
/// every line that arrived before the version reply. Reading through the
/// barrier proves the query finished AND that nothing else came back for
/// it, without leaning on a short silence timeout.
async fn rows_for(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    wr: &mut tokio::net::tcp::OwnedWriteHalf,
    command: &str,
) -> Vec<String> {
    wr.write_all(format!("{command}\r\nsh/version\r\n").as_bytes())
        .await
        .unwrap();
    let version = version_line();
    let mut lines = read_lines_until(reader, "the sh/version barrier", |l| l == version).await;
    lines.pop();
    lines
        .into_iter()
        .map(|l| l.trim_end().to_string())
        .collect()
}

fn metric(metrics: &Metrics, name: &str) -> u64 {
    metrics
        .render_prometheus_text()
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .unwrap_or_else(|| panic!("metric {name} not rendered"))
        .trim()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn unknown_commands_get_an_explicit_reply_and_the_connection_stays_usable() {
    // MAN-92 scenario 1. Before: zero reply bytes for every one of these.
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;

    for command in [
        "help",
        "set/skimmer",
        "xyzzy",
        "sh/dx banana",
        "sh/dx BAND banana",
        "sh/dx 20 SSB",
        "sh/version now",
        "   ",
    ] {
        wr.write_all(format!("{command}\r\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .unwrap_or_else(|_| panic!("{command:?} must be answered, not met with silence"))
            .unwrap();
        // Exact bytes: a fixed line, never an echo of the client's text.
        assert_eq!(line, "Unknown command\r\n", "reply to {command:?}");
    }

    // Still a working session: SETT is answered and live spots flow.
    wr.write_all(b"SKIMMER/SETT\r\n").await.unwrap();
    let mut sett = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut sett))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sett, "SETT: vlNormal 14000.0-14088.0\r\n");

    let spot = sample_spot();
    let expected = rbn_row(&bus, &spot);
    bus.publish(spot);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("a live spot must still arrive after Unknown command replies")
        .unwrap();
    assert_eq!(line.trim_end(), expected);
}

#[tokio::test]
async fn sh_version_identifies_the_server_and_the_session_continues() {
    // MAN-92 scenario 2.
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;

    for command in ["sh/version", "SHOW VERSION", "Show/Version"] {
        wr.write_all(format!("{command}\r\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .unwrap_or_else(|_| panic!("{command:?} must be answered"))
            .unwrap();
        assert_eq!(line, version_line(), "reply to {command:?}");
    }

    wr.write_all(b"SKIMMER/SETT\r\n").await.unwrap();
    let mut sett = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut sett))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sett, "SETT: vlNormal 14000.0-14088.0\r\n");

    let spot = sample_spot();
    let expected = rbn_row(&bus, &spot);
    bus.publish(spot);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("a live spot must still arrive after sh/version")
        .unwrap();
    assert_eq!(line.trim_end(), expected);
}

#[tokio::test]
async fn sh_version_terminated_with_cr_nul_only_is_answered() {
    let (addr, _bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let mut reader = BufReader::new(rd);
    read_lines_until(&mut reader, "the callsign prompt", |line| {
        line.to_lowercase().contains("enter your callsign")
    })
    .await;
    wr.write_all(b"N0CALL\r\x00").await.unwrap();
    read_lines_until(&mut reader, "the post-login station prompt", |line| {
        line.contains(STATION_CALL)
    })
    .await;

    wr.write_all(b"sh/version\r\x00").await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("sh/version terminated with CR NUL must be answered")
        .unwrap();
    assert_eq!(line, version_line());
}

#[tokio::test]
async fn sh_dx_count_with_a_mode_suffix_keeps_aggregators_count_meaning() {
    // The ticket's literal `sh/dx 20 CW`: Aggregator manual v6.0 §10.5
    // reads it as "the last 20 spots, CW only" -- a count, not the 20m
    // band -- so the 40m row is part of the answer.
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let twenty = spot_on("K1AAA", 14_027_100.0);
    let forty = spot_on("W2BBB", 7_027_000.0);
    let expected = vec![rbn_row(&bus, &twenty), rbn_row(&bus, &forty)];
    bus.publish(twenty);
    bus.publish(forty);

    let (mut reader, mut wr) = connect_and_login(addr).await;
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx 20 CW").await,
        expected
    );
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx 1 CW").await,
        expected[1..]
    );
    assert!(rows_for(&mut reader, &mut wr, "sh/dx RTTY")
        .await
        .is_empty());
    assert!(rows_for(&mut reader, &mut wr, "sh/dx 20 RTTY")
        .await
        .is_empty());
}

#[tokio::test]
async fn sh_dx_minutes_window_selects_recent_rows_on_every_band() {
    // The ticket's literal `sh/dx 20m`: the last 20 MINUTES on every band
    // (Aggregator manual v6.0 §10.5), not the 20m band. A real session
    // epoch an hour ago puts one spot well outside the window and two well
    // inside it; exact boundaries are the pure selector's unit tests.
    let epoch = SystemTime::now() - Duration::from_secs(3_600);
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server_with_epoch(epoch).await;
    let at = |secs_after_epoch: u64| (secs_after_epoch as f64 * SAMPLE_RATE_HZ) as u64;
    let mut old = spot_on("K1OLD", 14_027_100.0);
    old.sample_ts = at(0); // heard an hour ago
    let mut new_twenty = spot_on("K2NEW", 14_030_000.0);
    new_twenty.sample_ts = at(3_600 - 180); // three minutes ago
    let mut new_forty = spot_on("W3NEW", 7_025_000.0);
    new_forty.sample_ts = at(3_600 - 120); // two minutes ago
    let rows = [
        rbn_row(&bus, &old),
        rbn_row(&bus, &new_twenty),
        rbn_row(&bus, &new_forty),
    ];
    bus.publish(old);
    bus.publish(new_twenty);
    bus.publish(new_forty);

    let (mut reader, mut wr) = connect_and_login(addr).await;
    assert_eq!(rows_for(&mut reader, &mut wr, "sh/dx 20m").await, rows[1..]);
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx 20m BAND 20m CW").await,
        rows[1..2]
    );
    assert!(rows_for(&mut reader, &mut wr, "sh/dx 1m").await.is_empty());
    // Count queries ignore heard time entirely.
    assert_eq!(rows_for(&mut reader, &mut wr, "sh/dx").await, rows);
}

#[tokio::test]
async fn sh_dx_band_extension_selects_only_that_band_and_leaves_the_live_stream_alone() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let first = spot_on("K1AAA", 14_027_100.0);
    let forty = spot_on("W2BBB", 7_027_000.0);
    let second = spot_on("K3CCC", 14_040_000.0);
    let (r1, r40, r2) = (
        rbn_row(&bus, &first),
        rbn_row(&bus, &forty),
        rbn_row(&bus, &second),
    );
    bus.publish(first);
    bus.publish(forty);
    bus.publish(second);

    let (mut reader, mut wr) = connect_and_login(addr).await;
    let twenty = vec![r1.clone(), r2.clone()];
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx BAND 20m CW").await,
        twenty
    );
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx 5 BAND 20 CW").await,
        twenty
    );
    assert_eq!(
        rows_for(&mut reader, &mut wr, "SHOW/DX/1/BAND/20M").await,
        [r2]
    );
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx BAND 40m").await,
        [r40]
    );
    assert!(rows_for(&mut reader, &mut wr, "sh/dx BAND 15m")
        .await
        .is_empty());
    assert!(rows_for(&mut reader, &mut wr, "sh/dx 0").await.is_empty());

    // The band selector was request-local: a live 40m spot published after
    // a 20m query still reaches this client.
    rows_for(&mut reader, &mut wr, "sh/dx BAND 20m").await;
    let live = spot_on("W4DDD", 7_030_000.0);
    let expected = rbn_row(&bus, &live);
    bus.publish(live);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("a 20m sh/dx query must not filter the live stream")
        .unwrap();
    assert_eq!(line.trim_end(), expected);
}

#[tokio::test]
async fn scoped_sh_dx_replay_honours_the_skimmer_layout() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) =
        spawn_server_with_format(rbn::LineFormat::Skimmer).await;
    let twenty = sample_spot();
    let unix_ts = bus.unix_ts_for(twenty.sample_ts);
    bus.publish(twenty);
    bus.publish(spot_on("W2BBB", 7_027_000.0));

    let (mut reader, mut wr) = connect_and_login(addr).await;
    let rows = rows_for(&mut reader, &mut wr, "sh/dx BAND 20m CW").await;
    assert_eq!(rows.len(), 1, "rows were: {rows:?}");
    let row = &rows[0];
    assert!(row.contains("JA1ABC"), "row was: {row:?}");
    assert!(!row.contains(" CW "), "row was: {row:?}");
    let secs_of_day = unix_ts.rem_euclid(86_400);
    let zulu = format!("{:02}{:02}Z", secs_of_day / 3600, (secs_of_day % 3600) / 60);
    assert_eq!(row.find(&zulu).map(|i| i + 1), Some(67), "row was: {row:?}");
}

#[tokio::test]
async fn scoped_sh_dx_applies_the_unique_filter_after_count_selection_without_backfill() {
    let (addr, bus, metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let other = spot_on("K1AAA", 14_027_100.0);
    let repeat = spot_on("K5ARH", 14_030_000.0);
    let survivor = rbn_row(&bus, &repeat);
    bus.publish(other); // K1AAA occurrence 1
    bus.publish(repeat.clone()); // K5ARH occurrence 1
    bus.publish(repeat); // K5ARH occurrence 2

    let (mut reader, mut wr) = connect_and_login(addr).await;
    wr.write_all(b"set dx filter unique > 1\r\n").await.unwrap();
    let mut ack = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut ack))
        .await
        .unwrap()
        .unwrap();

    // The two newest 20m entries are both K5ARH; the filter rejects the
    // first of them and the older K1AAA is NOT pulled in to fill the gap.
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx 2 BAND 20m CW").await,
        [survivor]
    );
    assert_eq!(
        metric(&metrics, "manta_spots_suppressed_by_filter_total"),
        1
    );

    // Entries a query didn't ask for are not suppressions or losses.
    assert!(rows_for(&mut reader, &mut wr, "sh/dx BAND 40m")
        .await
        .is_empty());
    assert!(rows_for(&mut reader, &mut wr, "sh/dx RTTY")
        .await
        .is_empty());
    assert_eq!(
        metric(&metrics, "manta_spots_suppressed_by_filter_total"),
        1
    );
    assert_eq!(
        metric(&metrics, "manta_spots_dropped_write_failed_total"),
        0
    );
    assert_eq!(metric(&metrics, "manta_spots_dropped_lagged_total"), 0);
    assert_eq!(metric(&metrics, "manta_spots_replay_abandoned_total"), 0);
}

// MAN-93: both clusters are published before login, so only history can deliver them.
fn publish_hour_of_history(bus: &SpotBus) -> Vec<String> {
    (0..600)
        .map(|i| {
            let seconds = if i < 300 {
                300 + i * 1200 / 299
            } else {
                2100 + (i - 300) * 1440 / 299
            };
            let mut spot = spot_on(&format!("K{i}AA"), 14_027_000.0);
            spot.sample_ts = seconds * SAMPLE_RATE_HZ as u64;
            let row = rbn_row(bus, &spot);
            bus.publish(spot);
            row
        })
        .collect()
}

#[tokio::test]
async fn sh_dx_history_is_a_time_window_not_the_last_50_spots() {
    let epoch = SystemTime::now() - Duration::from_secs(3600);
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server_with_epoch(epoch).await;
    let expected = publish_hour_of_history(&bus);
    let (mut reader, mut wr) = connect_and_login(addr).await;
    let rows = rows_for(&mut reader, &mut wr, "sh/dx 30m").await;
    assert_eq!(rows.len(), 300);
    assert_eq!(rows, expected[300..]);
    for command in ["sh/dx 100000", "sh/dx 60m"] {
        assert_eq!(
            rows_for(&mut reader, &mut wr, command).await,
            expected[300..]
        );
    }
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx").await,
        expected[590..]
    );
}

async fn spawn_server_with_history(
    epoch: SystemTime,
    minutes: u32,
) -> (
    std::net::SocketAddr,
    Arc<SpotBus>,
    Arc<Metrics>,
    tokio::sync::watch::Sender<bool>,
    manta_server::tasks::ClientTasks,
) {
    spawn_server_with(
        manta_server::tasks::CLIENT_DRAIN_DEADLINE,
        rbn::LineFormat::Rbn,
        epoch,
        Some(minutes),
        SpotMode::Cw,
    )
    .await
}

#[tokio::test]
async fn sh_dx_history_window_is_configurable() {
    let epoch = SystemTime::now() - Duration::from_secs(3600);
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server_with_history(epoch, 90).await;
    let expected = publish_hour_of_history(&bus);
    let (mut reader, mut wr) = connect_and_login(addr).await;
    assert_eq!(rows_for(&mut reader, &mut wr, "sh/dx 60m").await, expected);
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx 30m").await,
        expected[300..]
    );
}

/// Sends one blank keepalive line, as CRLF, and asserts it is answered
/// rather than ending the session. These are not the bytes N1MM's manual
/// gives for its keep-alive; see the test below.
async fn send_blank_keepalive(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    wr: &mut tokio::net::tcp::OwnedWriteHalf,
    keepalive: u32,
) {
    wr.write_all(b"\r\n").await.unwrap();
    let mut reply = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut reply))
        .await
        .unwrap_or_else(|_| panic!("keepalive #{keepalive} must be answered"))
        .unwrap();
    assert!(n > 0, "connection closed at keepalive #{keepalive}");
    assert_eq!(
        reply, "Unknown command\r\n",
        "reply to keepalive #{keepalive}"
    );
}

/// MAN-99: N1MM Logger+ sends a cluster keep-alive every N whole minutes.
/// Over a real socket a blank keepalive line costs exactly one unit of the
/// command budget, so a full `MAX_TELNET_COMMANDS` of them is answered;
/// one window later the next keepalive draws on a fresh budget on both the
/// per-connection and per-IP limiters, and spots still flow. N1MM's 60 s
/// cadence over a day is pinned by `rate_limit.rs`'s paused-time tests.
/// Real sockets cannot use paused time (see the login-idle test above),
/// and a window plus one second is the same case, each keepalive starting
/// its own window, for a sixth of the wait. This covers a keepalive sent
/// as a CRLF blank line only. N1MM's manual (Telnet window, Clusters tab)
/// gives its bytes as `" "<cr>`, a space and a bare CR, which completes no
/// line: it never reaches this budget, but each keepalive adds 2 bytes to
/// the pending line, which only a completed line clears, and the client is
/// disconnected once that passes `MAX_LINE_BYTES`. A client that sends
/// nothing else goes at the 513th keepalive, about 8.5 h at one a minute.
/// No test here covers that shape.
#[tokio::test]
async fn blank_keepalive_lines_cost_one_command_each_and_a_window_later_the_budget_is_fresh() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;

    for keepalive in 0..manta_server::telnet::MAX_TELNET_COMMANDS {
        send_blank_keepalive(&mut reader, &mut wr, keepalive).await;
    }
    tokio::time::sleep(manta_server::telnet::COMMAND_RATE_WINDOW + Duration::from_secs(1)).await;
    send_blank_keepalive(
        &mut reader,
        &mut wr,
        manta_server::telnet::MAX_TELNET_COMMANDS,
    )
    .await;

    bus.publish(sample_spot());
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("spots must still flow after the keepalives")
        .unwrap();
    assert!(line.contains("DX de"), "line was: {line:?}");
}

// ---- MAN-322: each telnet listener serves one mode

/// An RTTY spot at 45.45 baud in the 20m RTTY segment.
fn rtty_spot(callsign: &str, freq_hz: f64) -> Spot {
    Spot {
        callsign: callsign.to_string(),
        freq_hz,
        snr_db: 20.0,
        wpm: 0.0,
        mode: SpotMode::Rtty,
        baud: Some(45.45),
        ..sample_spot()
    }
}

/// MAN-322 D5 on the shutdown path: the drain that flushes a client's
/// queued spots at shutdown serves the listener's own mode only, as the
/// live arm does. Spots published right before shutdown are drained, not
/// read live, so a CW listener must still never write the RTTY one.
#[tokio::test]
async fn the_shutdown_drain_serves_only_the_listeners_mode() {
    let (addr, bus, _metrics, shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, _wr) = connect_and_login(addr).await;

    let cw = sample_spot();
    bus.publish(rtty_spot("W1AW", 14_080_170.0));
    bus.publish(cw.clone());
    bus.publish(rtty_spot("W2BBB", 14_085_000.0));
    let _ = shutdown_tx.send(true);

    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("connection never closed after the shutdown drain")
            .unwrap();
        if n == 0 {
            break;
        }
        lines.push(line.trim_end().to_string());
    }
    assert_eq!(lines, [rbn_row(&bus, &cw)], "got {lines:?}");
}

/// Reads the next line, bounded so a missing spot fails instead of hanging.
async fn next_line(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    expecting: &str,
) -> String {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {expecting}"))
        .unwrap();
    line.trim_end().to_string()
}

/// Ticket scenario 1: Given manta is spotting both CW and RTTY, When a
/// logger connects to the RTTY spot port, Then it receives only RTTY spots
/// with speed shown in baud. The CW port, on the same bus, receives only
/// the CW ones. Spots go out in publish order, so a leaked other-mode spot
/// would arrive between the two own-mode ones.
#[tokio::test]
async fn rtty_port_receives_only_rtty_spots_with_speed_in_baud() {
    let (cw_addr, bus, metrics, shutdown_tx, tasks) = spawn_server().await;
    let rtty_addr = spawn_listener_on(
        bus.clone(),
        metrics.clone(),
        shutdown_tx.subscribe(),
        tasks.clone(),
        manta_server::tasks::CLIENT_DRAIN_DEADLINE,
        rbn::LineFormat::Rbn,
        SpotMode::Rtty,
    )
    .await;
    let (mut rtty_reader, _rtty_wr) = connect_and_login(rtty_addr).await;
    let (mut cw_reader, _cw_wr) = connect_and_login(cw_addr).await;

    let cw_first = sample_spot();
    let rtty_first = rtty_spot("W1AW", 14_080_170.0);
    let cw_second = spot_on("K1AAA", 14_025_000.0);
    let rtty_second = rtty_spot("W2BBB", 14_085_000.0);
    for spot in [&cw_first, &rtty_first, &cw_second, &rtty_second] {
        bus.publish(spot.clone());
    }

    let rtty_line = next_line(&mut rtty_reader, "the first RTTY spot").await;
    assert_eq!(
        rtty_line,
        "DX de W3XYZ-#:  14080.17  W1AW           RTTY  27 dB  45 BPS  CQ      2213Z"
    );
    assert_eq!(rtty_line, rbn_row(&bus, &rtty_first));
    assert_eq!(
        next_line(&mut rtty_reader, "the second RTTY spot").await,
        rbn_row(&bus, &rtty_second)
    );
    assert_eq!(
        next_line(&mut cw_reader, "the first CW spot").await,
        rbn_row(&bus, &cw_first)
    );
    assert_eq!(
        next_line(&mut cw_reader, "the second CW spot").await,
        rbn_row(&bus, &cw_second)
    );
    assert!(rbn_row(&bus, &cw_first).contains(" CW    "));
    assert!(rbn_row(&bus, &cw_first).contains(" WPM "));
    // A spot of the other mode is not this listener's to serve; no
    // client filter withheld it.
    assert_eq!(
        metric(&metrics, "manta_spots_suppressed_by_filter_total"),
        0
    );
}

/// MAN-322 D5: `sh/dx` replays only the listener's own mode, and a mode
/// word naming the other mode selects nothing.
#[tokio::test]
async fn sh_dx_on_each_port_returns_only_its_own_mode() {
    let (cw_addr, bus, metrics, shutdown_tx, tasks) = spawn_server().await;
    let rtty_addr = spawn_listener_on(
        bus.clone(),
        metrics,
        shutdown_tx.subscribe(),
        tasks.clone(),
        manta_server::tasks::CLIENT_DRAIN_DEADLINE,
        rbn::LineFormat::Rbn,
        SpotMode::Rtty,
    )
    .await;
    let cw = sample_spot();
    let rtty = rtty_spot("W1AW", 14_080_170.0);
    let cw_row = rbn_row(&bus, &cw);
    let rtty_row = rbn_row(&bus, &rtty);
    bus.publish(cw);
    bus.publish(rtty);

    let (mut reader, mut wr) = connect_and_login(rtty_addr).await;
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx").await,
        std::slice::from_ref(&rtty_row)
    );
    assert!(rows_for(&mut reader, &mut wr, "sh/dx CW").await.is_empty());
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx RTTY").await,
        [rtty_row]
    );

    let (mut reader, mut wr) = connect_and_login(cw_addr).await;
    assert!(rows_for(&mut reader, &mut wr, "sh/dx RTTY")
        .await
        .is_empty());
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx CW").await,
        std::slice::from_ref(&cw_row)
    );
    assert_eq!(rows_for(&mut reader, &mut wr, "sh/dx").await, [cw_row]);
}

/// MAN-322 D9: occurrence counts are per mode. W1AW spotted twice on CW
/// does not lift its first RTTY spot over `unique > 1` on the RTTY port.
#[tokio::test]
async fn the_unique_filter_counts_each_mode_separately() {
    let (addr, bus, metrics, _shutdown_tx, _tasks) = spawn_server_with(
        manta_server::tasks::CLIENT_DRAIN_DEADLINE,
        rbn::LineFormat::Rbn,
        fixed_epoch(),
        None,
        SpotMode::Rtty,
    )
    .await;
    let (mut reader, mut wr) = connect_and_login(addr).await;
    wr.write_all(b"set dx filter unique > 1\r\n").await.unwrap();
    let ack = next_line(&mut reader, "the filter ack").await;
    assert!(ack.to_lowercase().contains("filter"), "ack was: {ack:?}");

    let mut cw = sample_spot();
    cw.callsign = "W1AW".to_string();
    let first_rtty = rtty_spot("W1AW", 14_080_170.0);
    let second_rtty = rtty_spot("W1AW", 14_081_000.0);
    bus.publish(cw.clone());
    bus.publish(cw);
    bus.publish(first_rtty);
    bus.publish(second_rtty.clone());

    // RTTY occurrence 1 is withheld; occurrence 2 is the first line.
    assert_eq!(
        next_line(&mut reader, "the second RTTY spot").await,
        rbn_row(&bus, &second_rtty)
    );
    // Only the first RTTY spot counts as a filter suppression; the CW
    // spots were never this listener's.
    assert_eq!(
        metric(&metrics, "manta_spots_suppressed_by_filter_total"),
        1
    );
}

// ---------------------------------------------------------------------------
// MAN-546: per-connection `set/dx/filter cq`, `band <list>` and `snr <n>`.
// Withheld spots are published BEFORE a delivered one, so a leaked spot
// would arrive first; no silence timeouts.
// ---------------------------------------------------------------------------

const SUPPRESSED: &str = "manta_spots_suppressed_by_filter_total";
const SETT_NO_CQ: &str = "SETT: vlNormal 14000.0-14088.0";
const SETT_CQ: &str = "SETT: vlNormal CQ 14000.0-14088.0";

/// A spot of `spot_type` at `snr_db` (2500 Hz reference; the row shows the
/// 500 Hz figure, rounded: 2.5 reads `9 dB`, 2.9 reads `10 dB`).
fn typed_spot(callsign: &str, freq_hz: f64, spot_type: SpotType, snr_db: f32) -> Spot {
    let mut spot = spot_on(callsign, freq_hz);
    spot.spot_type = spot_type;
    spot.snr_db = snr_db;
    spot
}

/// Sends one command line and returns the next line the server writes.
async fn send_and_read(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    wr: &mut tokio::net::tcp::OwnedWriteHalf,
    command: &str,
) -> String {
    wr.write_all(format!("{command}\r\n").as_bytes())
        .await
        .unwrap();
    next_line(reader, &format!("the reply to {command:?}")).await
}

/// Ticket scenario 1: a CQ-only client receives only CQ spots, and its
/// SETT reply carries the `CQ` token.
#[tokio::test]
async fn set_dx_filter_cq_withholds_non_cq_spots_and_sett_reports_cq() {
    let (addr, bus, metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter cq").await,
        "Filter set: cq"
    );

    let de = typed_spot("K2DEE", 7_027_000.0, SpotType::De, 5.0);
    let cq = typed_spot("K1CQQ", 14_027_100.0, SpotType::Cq, 5.0);
    bus.publish(de);
    bus.publish(cq.clone());
    assert_eq!(
        next_line(&mut reader, "the CQ spot").await,
        rbn_row(&bus, &cq)
    );
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "SKIMMER/SETT").await,
        SETT_CQ
    );
    assert_eq!(metric(&metrics, SUPPRESSED), 1);
}

/// Ticket scenario 3: one client's filter does not reach another client.
#[tokio::test]
async fn filters_are_per_connection() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut a_reader, mut a_wr) = connect_and_login(addr).await;
    let (mut b_reader, mut b_wr) = connect_and_login(addr).await;
    assert_eq!(
        send_and_read(&mut a_reader, &mut a_wr, "set/dx/filter cq").await,
        "Filter set: cq"
    );

    let de = typed_spot("K2DEE", 7_027_000.0, SpotType::De, 5.0);
    let cq = typed_spot("K1CQQ", 14_027_100.0, SpotType::Cq, 5.0);
    bus.publish(de.clone());
    bus.publish(cq.clone());

    assert_eq!(
        next_line(&mut b_reader, "B's DE row").await,
        rbn_row(&bus, &de)
    );
    assert_eq!(
        next_line(&mut b_reader, "B's CQ row").await,
        rbn_row(&bus, &cq)
    );
    assert_eq!(
        next_line(&mut a_reader, "A's CQ row").await,
        rbn_row(&bus, &cq)
    );
    assert_eq!(
        send_and_read(&mut b_reader, &mut b_wr, "SKIMMER/SETT").await,
        SETT_NO_CQ
    );
    assert_eq!(
        send_and_read(&mut a_reader, &mut a_wr, "SKIMMER/SETT").await,
        SETT_CQ
    );
}

/// Ticket scenario 2, live half: only 40 m and 20 m spots whose row reads
/// 10 dB or more arrive. A second `set/dx/filter` replaces the first.
#[tokio::test]
async fn band_and_snr_filter_passes_only_matching_live_spots() {
    let (addr, bus, metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter band 40m,20m snr 10").await,
        "Filter set: band 40m,20m snr 10"
    );

    let wrong_band = typed_spot("K5HIG", 21_027_000.0, SpotType::Cq, 23.0);
    let too_weak = typed_spot("K3LOW", 7_027_000.0, SpotType::Cq, 2.5);
    let on_the_edge = typed_spot("K4EDG", 7_031_000.0, SpotType::Cq, 2.9);
    let twenty_de = typed_spot("K6DEE", 14_027_100.0, SpotType::De, 5.0);
    assert!(rbn_row(&bus, &too_weak).contains("  9 dB"));
    assert!(rbn_row(&bus, &on_the_edge).contains(" 10 dB"));
    bus.publish(wrong_band);
    bus.publish(too_weak);
    bus.publish(on_the_edge.clone());
    bus.publish(twenty_de.clone());
    assert_eq!(
        next_line(&mut reader, "the 10 dB 40 m row").await,
        rbn_row(&bus, &on_the_edge)
    );
    assert_eq!(
        next_line(&mut reader, "the 20 m DE row").await,
        rbn_row(&bus, &twenty_de)
    );
    assert_eq!(metric(&metrics, SUPPRESSED), 2);

    // Replace, not merge: the band clause is gone after `cq` alone.
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter cq").await,
        "Filter set: cq"
    );
    let fifteen = typed_spot("K7HIG", 21_027_000.0, SpotType::Cq, 23.0);
    bus.publish(fifteen.clone());
    assert_eq!(
        next_line(&mut reader, "the 15 m CQ row").await,
        rbn_row(&bus, &fifteen)
    );
}

#[tokio::test]
async fn set_dx_filter_off_and_the_bare_form_clear_every_filter_including_unique() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set dx filter unique > 1").await,
        "Filter set: unique > 1"
    );
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter cq").await,
        "Filter set: cq"
    );
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter off").await,
        "Filter set: off"
    );

    // A first-occurrence DE spot: both `unique > 1` and `cq` would have
    // withheld it.
    let de = typed_spot("K8DEE", 7_027_000.0, SpotType::De, 5.0);
    bus.publish(de.clone());
    assert_eq!(
        next_line(&mut reader, "the DE row").await,
        rbn_row(&bus, &de)
    );

    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter cq").await,
        "Filter set: cq"
    );
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter").await,
        "Filter set: off"
    );
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "SKIMMER/SETT").await,
        SETT_NO_CQ
    );
    let de_again = typed_spot("K9DEE", 7_027_000.0, SpotType::De, 5.0);
    bus.publish(de_again.clone());
    assert_eq!(
        next_line(&mut reader, "the second DE row").await,
        rbn_row(&bus, &de_again)
    );
}

#[tokio::test]
async fn a_malformed_filter_command_leaves_the_current_filter_in_place() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter cq").await,
        "Filter set: cq"
    );
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter band 40m, 20m").await,
        "Unknown command"
    );

    let de = typed_spot("K2DEE", 7_027_000.0, SpotType::De, 5.0);
    let cq = typed_spot("K1CQQ", 14_027_100.0, SpotType::Cq, 5.0);
    bus.publish(de);
    bus.publish(cq.clone());
    assert_eq!(
        next_line(&mut reader, "the CQ row").await,
        rbn_row(&bus, &cq)
    );
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "SKIMMER/SETT").await,
        SETT_CQ
    );
}

#[tokio::test]
async fn the_shutdown_drain_applies_the_client_filter() {
    let (addr, bus, _metrics, shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter cq").await,
        "Filter set: cq"
    );

    let cq = typed_spot("K1CQQ", 14_027_100.0, SpotType::Cq, 5.0);
    bus.publish(typed_spot("K2DEE", 7_027_000.0, SpotType::De, 5.0));
    bus.publish(cq.clone());
    bus.publish(typed_spot("K3DEE", 7_028_000.0, SpotType::De, 5.0));
    let _ = shutdown_tx.send(true);

    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("connection never closed after the shutdown drain")
            .unwrap();
        if n == 0 {
            break;
        }
        lines.push(line.trim_end().to_string());
    }
    assert_eq!(lines, [rbn_row(&bus, &cq)], "got {lines:?}");
}

#[tokio::test]
async fn unique_and_the_spot_filter_compose_and_each_withheld_spot_counts_once() {
    let (addr, bus, metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set dx filter unique > 1").await,
        "Filter set: unique > 1"
    );
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter cq").await,
        "Filter set: cq"
    );

    // Both filters withhold this one (DE, first occurrence): counted once.
    bus.publish(typed_spot("K9DEE", 7_027_000.0, SpotType::De, 5.0));
    // `cq` passes it, `unique > 1` withholds its first occurrence.
    let k5arh = typed_spot("K5ARH", 14_027_100.0, SpotType::Cq, 5.0);
    bus.publish(k5arh.clone());
    bus.publish(k5arh.clone());
    assert_eq!(
        next_line(&mut reader, "the second K5ARH row").await,
        rbn_row(&bus, &k5arh)
    );
    assert_eq!(metric(&metrics, SUPPRESSED), 2);
}

/// Ticket scenario 2, `sh/dx` half: replay honours the connection's
/// filter, selected before count truncation, and rows it keeps out of a
/// replay are not counted as suppressions.
#[tokio::test]
async fn sh_dx_honours_the_connection_filter() {
    let (addr, bus, metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let forty_de = typed_spot("K2DEE", 7_027_000.0, SpotType::De, 5.0);
    let twenty_cq = typed_spot("K1CQQ", 14_027_100.0, SpotType::Cq, 5.0);
    let too_weak = typed_spot("K3LOW", 7_029_000.0, SpotType::Cq, 2.5);
    let on_the_edge = typed_spot("K4EDG", 7_031_000.0, SpotType::Cq, 2.9);
    let fifteen = typed_spot("K5HIG", 21_027_000.0, SpotType::Cq, 23.0);
    let all = [&forty_de, &twenty_cq, &too_weak, &on_the_edge, &fifteen];
    let rows: Vec<String> = all.iter().map(|s| rbn_row(&bus, s)).collect();
    for spot in all {
        bus.publish(spot.clone());
    }

    let (mut reader, mut wr) = connect_and_login(addr).await;
    assert_eq!(
        send_and_read(&mut reader, &mut wr, "set/dx/filter band 40m,20m snr 10").await,
        "Filter set: band 40m,20m snr 10"
    );
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx").await,
        [rows[0].clone(), rows[1].clone(), rows[3].clone()]
    );
    // The 15 m entry is newer: a filter applied after truncation would
    // leave nothing here.
    assert_eq!(
        rows_for(&mut reader, &mut wr, "sh/dx 1").await,
        [rows[3].clone()]
    );
    assert!(rows_for(&mut reader, &mut wr, "sh/dx BAND 15m")
        .await
        .is_empty());
    assert_eq!(metric(&metrics, SUPPRESSED), 0);

    assert_eq!(
        rows_for(&mut reader, &mut wr, "set/dx/filter off").await,
        ["Filter set: off"]
    );
    assert_eq!(rows_for(&mut reader, &mut wr, "sh/dx").await, rows);
}

/// MAN-17: Aggregator manual v6.0 §9.2 (SETT and spot forwarding), RFC 854
/// (CR NUL), ARCHITECTURE §7 (DX lines), and legacy capability matrix row 99
/// (unique filter) describe one continuous client session.
#[tokio::test]
async fn aggregator_session_survives_banner_to_bye_on_one_connection() {
    let (addr, bus, _metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
    let mut reader = BufReader::new(rd);
    for expected in [
        "Welcome to the manta Telnet cluster port!\r\n",
        "",
        "Please enter your callsign: \r\n",
    ] {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        if expected.is_empty() {
            assert!(
                line.starts_with("manta ")
                    && line.contains("is operated by")
                    && line.contains(STATION_CALL)
            );
        } else {
            assert_eq!(line, expected);
        }
    }
    wr.write_all(b"N0CALL\r\x00").await.unwrap();
    read_lines_until(&mut reader, "post-login station prompt", |line| {
        line.contains(STATION_CALL)
    })
    .await;
    wr.write_all(b"SKIMMER/SETT\r\x00").await.unwrap();
    let mut sett = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut sett))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sett, "SETT: vlNormal 14000.0-14088.0\r\n");
    wr.write_all(b"set dx filter unique > 1\r\n").await.unwrap();
    let mut ack = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut ack))
        .await
        .unwrap()
        .unwrap();
    assert!(ack.to_lowercase().contains("filter"), "{ack:?}");
    let spot = sample_spot();
    let unix_ts = bus.unix_ts_for(spot.sample_ts);
    bus.publish(spot.clone());
    let mut first = String::new();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), reader.read_line(&mut first))
            .await
            .is_err(),
        "first occurrence leaked: {first:?}"
    );
    bus.publish(spot);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let line = line.trim_end();
    assert!(line.starts_with("DX de W3XYZ-#:"), "{line:?}");
    let secs = unix_ts.rem_euclid(86_400);
    let zulu = format!("{:02}{:02}Z", secs / 3600, (secs % 3600) / 60);
    assert_eq!(line.find("CW").unwrap() + 1, 42, "{line:?}");
    assert_eq!(line.find(&zulu).unwrap() + 1, 71, "{line:?}");
    assert!(line.contains("14027.10"), "{line:?}");
    wr.write_all(b"BYE\r\x00").await.unwrap();
    let mut bye = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut bye))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bye, "CU AGN!\r\n");
    let mut eof = String::new();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut eof))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

// ---------------------------------------------------------------------------
// MAN-610: telnet serves canonical spots by default.
// ---------------------------------------------------------------------------

fn permissive_spot_on(callsign: &str, freq_hz: f64) -> Spot {
    let mut spot = spot_on(callsign, freq_hz);
    spot.policy_level = manta_spot::SpotPolicy::Permissive;
    spot.emission_state = manta_spot::EmissionState::Tentative;
    spot
}

#[tokio::test]
async fn telnet_default_omits_permissive_spots_live_and_in_sh_dx() {
    // MAN-610 scenario "Telnet defaults to canonical": no policy settings,
    // so the listener serves `canonical`. A permissive first copy reaches
    // neither the live stream nor `sh/dx`; the canonical spot after it does.
    let (addr, bus, metrics, _shutdown_tx, _tasks) = spawn_server().await;
    let (mut reader, mut wr) = connect_and_login(addr).await;
    let permissive = permissive_spot_on("K1ABC", 14_025_100.0);
    let canonical = spot_on("JA1ABC", 14_027_100.0);
    bus.publish(permissive);
    bus.publish(canonical.clone());
    let live = read_lines_until(&mut reader, "the canonical JA1ABC spot", |l| {
        l.contains("JA1ABC")
    })
    .await;
    assert!(
        live.iter().all(|l| !l.contains("K1ABC")),
        "a permissive spot reached a canonical telnet listener: {live:?}"
    );
    assert_eq!(
        metric(&metrics, "manta_spots_suppressed_by_filter_total"),
        1
    );
    let rows = rows_for(&mut reader, &mut wr, "sh/dx").await;
    assert_eq!(rows, vec![rbn_row(&bus, &canonical)]);
}

#[tokio::test]
async fn permissive_telnet_serves_first_copy() {
    // MAN-610: `telnet_spot_policy = "permissive"` serves the first copy too,
    // live and in `sh/dx`.
    let bus = Arc::new(SpotBus::new(SAMPLE_RATE_HZ, fixed_epoch(), 0));
    let metrics = Arc::new(Metrics::new());
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let addr = spawn_listener_with_policy(
        bus.clone(),
        metrics,
        shutdown_rx,
        manta_server::tasks::new_client_tasks(),
        manta_server::tasks::CLIENT_DRAIN_DEADLINE,
        rbn::LineFormat::Rbn,
        SpotMode::Cw,
        manta_spot::SpotPolicy::Permissive,
    )
    .await;
    let (mut reader, mut wr) = connect_and_login(addr).await;
    let permissive = permissive_spot_on("K1ABC", 14_025_100.0);
    bus.publish(permissive.clone());
    read_lines_until(&mut reader, "the permissive K1ABC spot", |l| {
        l.contains("K1ABC")
    })
    .await;
    let rows = rows_for(&mut reader, &mut wr, "sh/dx").await;
    assert_eq!(rows, vec![rbn_row(&bus, &permissive)]);
}
