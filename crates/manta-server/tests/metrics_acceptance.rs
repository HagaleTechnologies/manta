//! MAN-12 acceptance scenario 3:
//!   Given manta is running as a daemon
//!   When an operator queries its metrics endpoint
//!   Then current spot rate, active track count, and per-source health are visible
//!
//! Also covers MAN-64 (PR #76 review round 7): the per-source-IP budget on
//! COMPLETED requests, distinct from MAN-61's per-IP CONNECTION quota above
//! -- see `completed_requests_from_one_ip_are_rate_limited`.

use manta_server::metrics::{InputHealth, Metrics};
use manta_server::rate_limit::IpRateLimiter;
use manta_spot::{Spot, SpotType};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// MAN-64: the built-in per-IP request budget, for tests that only need a
/// working listener and never approach it.
fn default_request_limiter() -> IpRateLimiter {
    IpRateLimiter::new(
        manta_server::metrics_http::MAX_METRICS_REQUESTS_PER_IP,
        manta_server::metrics_http::METRICS_REQUEST_RATE_WINDOW,
    )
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

/// Connects, sends a well-formed `GET /metrics` request, and returns the
/// response's status line. Shared by every test below that only cares
/// whether a request was admitted or refused, not the body content.
async fn get_metrics_status(addr: std::net::SocketAddr) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut status_line))
        .await
        .unwrap()
        .unwrap();
    status_line.trim_end().to_string()
}

#[tokio::test]
async fn operator_get_request_sees_spot_count_active_tracks_and_source_health() {
    let metrics = Arc::new(Metrics::new());
    metrics.record_spot(&sample_spot());
    metrics.record_spot(&sample_spot());
    metrics.record_spot(&sample_spot());
    metrics.set_active_tracks(7);
    metrics.set_source_health("soapy0", true);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let metrics2 = metrics.clone();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::metrics_http::MAX_METRICS_CONNECTIONS,
    );
    tokio::spawn(async move {
        manta_server::metrics_http::serve(
            listener,
            metrics2,
            limiter,
            manta_server::tasks::IpQuota::new(
                manta_server::metrics_http::MAX_METRICS_CONNECTIONS_PER_IP,
            ),
            IpRateLimiter::new(
                manta_server::metrics_http::MAX_METRICS_REQUESTS_PER_IP,
                manta_server::metrics_http::METRICS_REQUEST_RATE_WINDOW,
            ),
        )
        .await;
    });

    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut status_line))
        .await
        .unwrap()
        .unwrap();
    assert!(
        status_line.starts_with("HTTP/1.1 200"),
        "status: {status_line:?}"
    );

    // Skip headers.
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        if line == "\r\n" {
            break;
        }
    }

    let mut body = String::new();
    reader.read_to_string(&mut body).await.unwrap();

    assert!(body.contains("manta_spots_total 3"), "body: {body}");
    assert!(body.contains("manta_active_tracks 7"), "body: {body}");
    // MAN-312: present from the first scrape, before any crash is injected.
    assert!(
        body.contains("\nmanta_static_crashes_total 0\n"),
        "body: {body}"
    );
    assert!(
        body.contains(r#"manta_source_health{source="soapy0"} 1"#),
        "body: {body}"
    );
}

/// MAN-64 (PR #76 review round 7): `ConnectionLimiter`/`IpQuota` bound
/// SIMULTANEOUS connections and `HEADER_READ_TIMEOUT` bounds INCOMPLETE
/// ones -- neither bounds how many complete requests one source can drive
/// through this listener over time, since the permit is released the
/// instant each response closes. Three sequential, individually
/// well-formed, individually fast requests from one IP against a
/// two-per-window budget: the first two are served, the third is refused.
#[tokio::test]
async fn completed_requests_from_one_ip_are_rate_limited() {
    let metrics = Arc::new(Metrics::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let metrics2 = metrics.clone();
    tokio::spawn(async move {
        manta_server::metrics_http::serve(
            listener,
            metrics2,
            manta_server::tasks::new_connection_limiter(
                manta_server::metrics_http::MAX_METRICS_CONNECTIONS,
            ),
            manta_server::tasks::IpQuota::new(
                manta_server::metrics_http::MAX_METRICS_CONNECTIONS_PER_IP,
            ),
            IpRateLimiter::new(2, Duration::from_secs(60)),
        )
        .await;
    });

    for expected in ["HTTP/1.1 200", "HTTP/1.1 200", "HTTP/1.1 429"] {
        let status = get_metrics_status(addr).await;
        assert!(
            status.starts_with(expected),
            "expected {expected}, got {status:?}"
        );
    }
}

/// The refusal must be a complete, closable HTTP response an operator's
/// scraper can act on -- not a bare socket close, which reads as a network
/// fault rather than "you are over budget." A budget of 0-per-window (via
/// `IpRateLimiter::new(0, ..)`) refuses every request from the very first
/// one, keeping this test independent of the prior test's request count.
#[tokio::test]
async fn rate_limited_response_is_well_formed_with_retry_after() {
    let metrics = Arc::new(Metrics::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let metrics2 = metrics.clone();
    tokio::spawn(async move {
        manta_server::metrics_http::serve(
            listener,
            metrics2,
            manta_server::tasks::new_connection_limiter(
                manta_server::metrics_http::MAX_METRICS_CONNECTIONS,
            ),
            manta_server::tasks::IpQuota::new(
                manta_server::metrics_http::MAX_METRICS_CONNECTIONS_PER_IP,
            ),
            IpRateLimiter::new(0, Duration::from_secs(60)),
        )
        .await;
    });

    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();

    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();

    assert!(
        response.starts_with("HTTP/1.1 429 Too Many Requests\r\n"),
        "response: {response:?}"
    );
    assert!(
        response.contains("Retry-After: 60\r\n"),
        "response: {response:?}"
    );
    assert!(
        response.contains("Content-Length: 0\r\n"),
        "response: {response:?}"
    );
    assert!(
        response.contains("Connection: close\r\n"),
        "response: {response:?}"
    );
}

/// MAN-56 Gherkin: "those counts are visible on the Prometheus /metrics
/// endpoint without needing to attach a debugger or read gap_stats()".
#[tokio::test]
async fn operator_get_request_sees_input_packet_loss_counters() {
    let metrics = Arc::new(Metrics::new());
    metrics.set_input_health(
        "hpsdr",
        InputHealth {
            queue_dropped_samples: 1200,
            dropped_packets: 9,
            gaps_detected: 2,
            malformed_packets: 4,
        },
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let metrics2 = metrics.clone();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::metrics_http::MAX_METRICS_CONNECTIONS,
    );
    tokio::spawn(async move {
        manta_server::metrics_http::serve(
            listener,
            metrics2,
            limiter,
            manta_server::tasks::IpQuota::new(
                manta_server::metrics_http::MAX_METRICS_CONNECTIONS_PER_IP,
            ),
            default_request_limiter(),
        )
        .await;
    });

    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut status_line))
        .await
        .unwrap()
        .unwrap();
    assert!(
        status_line.starts_with("HTTP/1.1 200"),
        "status: {status_line:?}"
    );

    // Skip headers.
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        if line == "\r\n" {
            break;
        }
    }

    let mut body = String::new();
    reader.read_to_string(&mut body).await.unwrap();

    assert!(
        body.contains(r#"manta_input_queue_dropped_samples_total{source="hpsdr"} 1200"#),
        "{body}"
    );
    assert!(
        body.contains(r#"manta_input_dropped_packets_total{source="hpsdr"} 9"#),
        "body: {body}"
    );
    assert!(
        body.contains(r#"manta_input_gaps_detected_total{source="hpsdr"} 2"#),
        "body: {body}"
    );
    assert!(
        body.contains(r#"manta_input_malformed_packets_total{source="hpsdr"} 4"#),
        "body: {body}"
    );
}

async fn get(addr: std::net::SocketAddr, path: &str) -> (String, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut status_line))
        .await
        .unwrap()
        .unwrap();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        if line == "\r\n" {
            break;
        }
    }
    let mut body = String::new();
    reader.read_to_string(&mut body).await.unwrap();
    (status_line, body)
}

/// MAN-128 Scenario 2: `/healthz` flips from 200 to 503 the moment a
/// registered listener goes down, served over a real TCP connection (not
/// just the pure `route()` unit).
#[tokio::test]
async fn healthz_over_tcp_flips_from_200_to_503_when_a_listener_goes_down() {
    let metrics = Arc::new(Metrics::new());
    metrics.set_source_health("file", true);
    metrics.set_listener_up("telnet", true);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let metrics2 = metrics.clone();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::metrics_http::MAX_METRICS_CONNECTIONS,
    );
    let ip_quota = manta_server::tasks::IpQuota::new(
        manta_server::metrics_http::MAX_METRICS_CONNECTIONS_PER_IP,
    );
    tokio::spawn(async move {
        manta_server::metrics_http::serve(
            listener,
            metrics2,
            limiter,
            ip_quota,
            default_request_limiter(),
        )
        .await;
    });

    let (status, body) = get(addr, "/healthz").await;
    assert!(status.starts_with("HTTP/1.1 200"), "status: {status:?}");
    assert!(body.starts_with("ok\n"), "body: {body}");

    metrics.set_listener_up("telnet", false);
    let (status, body) = get(addr, "/healthz").await;
    assert!(status.starts_with("HTTP/1.1 503"), "status: {status:?}");
    assert!(body.contains("listener telnet: down"), "body: {body}");
}

/// MAN-128 Scenario 2: the decode-stopped signal makes `/healthz` 503 even
/// though no source/listener check changed -- this is the window after
/// `listen_with_observers` returns and before the shutdown drain finishes,
/// where `source_health` alone would still read healthy.
#[tokio::test]
async fn healthz_reports_decode_stopped_over_tcp() {
    let metrics = Arc::new(Metrics::new());
    metrics.set_source_health("file", true);
    metrics.set_listener_up("telnet", true);
    metrics.arm_decode_watchdog();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let metrics2 = metrics.clone();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::metrics_http::MAX_METRICS_CONNECTIONS,
    );
    let ip_quota = manta_server::tasks::IpQuota::new(
        manta_server::metrics_http::MAX_METRICS_CONNECTIONS_PER_IP,
    );
    tokio::spawn(async move {
        manta_server::metrics_http::serve(
            listener,
            metrics2,
            limiter,
            ip_quota,
            default_request_limiter(),
        )
        .await;
    });

    let (status, _body) = get(addr, "/healthz").await;
    assert!(status.starts_with("HTTP/1.1 200"), "status: {status:?}");

    metrics.mark_decode_stopped();
    let (status, body) = get(addr, "/healthz").await;
    assert!(status.starts_with("HTTP/1.1 503"), "status: {status:?}");
    assert!(body.contains("decode: stopped"), "body: {body}");
}

/// MAN-44 scenario 1+2 over the real wire: an operator hitting `/status`
/// sees per-target connection state and sent/suppressed/reconnect counts,
/// without reading logs.
#[tokio::test]
async fn operator_get_status_sees_uplink_connection_state_and_counts() {
    let metrics = Arc::new(Metrics::new());
    let target = metrics.register_uplink_target("rbn.example:7000".to_string(), true);
    target.mark_connected();
    target.record_sent();
    target.record_sent();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let metrics2 = metrics.clone();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::metrics_http::MAX_METRICS_CONNECTIONS,
    );
    let ip_quota = manta_server::tasks::IpQuota::new(
        manta_server::metrics_http::MAX_METRICS_CONNECTIONS_PER_IP,
    );
    tokio::spawn(async move {
        manta_server::metrics_http::serve(
            listener,
            metrics2,
            limiter,
            ip_quota,
            default_request_limiter(),
        )
        .await;
    });

    let (status, body) = get(addr, "/status").await;
    assert!(status.starts_with("HTTP/1.1 200"), "status: {status:?}");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(doc["uplink"]["targets"][0]["target"], "rbn.example:7000");
    assert_eq!(doc["uplink"]["targets"][0]["connected"], true);
    assert_eq!(doc["uplink"]["targets"][0]["health"], "connected");
    assert_eq!(doc["uplink"]["sent_total"], 2);
    assert_eq!(doc["uplink"]["health"], "ok");
}

/// MAN-541 Scenario 2: a held RBN skew warning adds a `WARN rbn skew` line
/// to `/healthz` over a real TCP connection, and the probe stays 200/`ok`;
/// `/status` carries the `rbn_compare` object.
#[tokio::test]
async fn healthz_returns_200_ok_with_a_warn_line() {
    use manta_server::rbn_compare::grade::{Grade, SpotGrade};
    use std::time::Instant;
    let metrics = Arc::new(Metrics::new());
    metrics.set_source_health("kiwi", true);
    metrics.set_listener_up("json", true);
    metrics.enable_rbn_compare();
    metrics.set_rbn_skew_warn_ppm(2.0);
    // The 30-minute hold runs on the comparator's tick: start it 31 min
    // in the past. A monotonic clock younger than that (a freshly booted
    // runner) cannot hold an instant that early, so the WARN-line check
    // below needs it; the hold itself is pinned by the synthetic-`Instant`
    // unit tests in `metrics.rs`.
    let started = Instant::now().checked_sub(Duration::from_secs(31 * 60));
    let t0 = started.unwrap_or_else(Instant::now);
    for _ in 0..40 {
        metrics.record_rbn_grade_at(
            &SpotGrade {
                kind: "spotGrade",
                seq: None,
                spot_id: "W3XYZ-1:1:1:1:W1AW".to_string(),
                call: "W1AW".to_string(),
                band: "20m",
                spot_time: 1_791_720_000,
                window_close: 1_791_720_180,
                window_s: 180,
                grade: Grade::Match,
                disagreements: Vec::new(),
                manta_freq_hz: 14_025_042,
                manta_wpm: Some(25),
                rbn_modal_freq_hz: Some(14_025_000),
                rbn_median_wpm: Some(24.0),
                rbn_skimmers: 3,
                rbn_reports: 3,
                freq_offset_hz: Some(42),
                rbn_bands: vec!["20m"],
                spotter_filter: Vec::new(),
                track_id: Some(1),
            },
            t0,
        );
    }
    metrics.evaluate_rbn_skew_at(t0);
    metrics.evaluate_rbn_skew();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let metrics2 = metrics.clone();
    let limiter = manta_server::tasks::new_connection_limiter(
        manta_server::metrics_http::MAX_METRICS_CONNECTIONS,
    );
    let ip_quota = manta_server::tasks::IpQuota::new(
        manta_server::metrics_http::MAX_METRICS_CONNECTIONS_PER_IP,
    );
    tokio::spawn(async move {
        manta_server::metrics_http::serve(
            listener,
            metrics2,
            limiter,
            ip_quota,
            default_request_limiter(),
        )
        .await;
    });

    let (status, body) = get(addr, "/healthz").await;
    assert!(status.starts_with("HTTP/1.1 200"), "status: {status:?}");
    assert!(body.starts_with("ok\n"), "body: {body}");
    if started.is_some() {
        let warn = body.lines().last().unwrap();
        assert!(
            warn.starts_with("WARN rbn skew 20m: +3.0 ppm for 31 min (median +42 Hz, 40 spots;"),
            "body: {body}"
        );
    }
    let (_, metrics_body) = get(addr, "/metrics").await;
    assert!(metrics_body.contains("manta_healthy 1\n"), "{metrics_body}");
    let (status, body) = get(addr, "/status").await;
    assert!(status.starts_with("HTTP/1.1 200"), "status: {status:?}");
    assert!(body.contains("\"rbn_compare\""), "body: {body}");
    assert!(body.contains("\"median_ppm\": 2.995"), "body: {body}");
}

/// MAN-610: the JSON stream's policy-suppression counter renders from
/// startup and counts what it is given.
#[test]
fn json_policy_suppression_counter_renders() {
    let metrics = Metrics::new();
    let text = metrics.render_prometheus_text();
    assert!(
        text.contains("# TYPE manta_json_stream_spots_suppressed_by_policy_total counter"),
        "{text}"
    );
    assert!(text.contains("manta_json_stream_spots_suppressed_by_policy_total 0\n"));
    metrics.record_json_policy_suppressed(2);
    assert!(metrics
        .render_prometheus_text()
        .contains("manta_json_stream_spots_suppressed_by_policy_total 2\n"));
}
