//! MAN-320: the skimmer relay worker (D3, D5, D9, D10). Logs in to another
//! local CW skimmer's telnet port (CW Skimmer, SkimSrv or a second manta)
//! and publishes the CW spots that skimmer made under `callsign` on the
//! bus's relay channel, which only the RBN uplink reads (D4).
//!
//! Connection handling is `rbn_compare/feed.rs`'s: the bounded connect with
//! a resolver slot, the tolerant login read that answers a newline-less
//! `Please enter your callsign: ` prompt, and the `backoff.rs` 1 s -> 60 s
//! ladder (a session must stay logged in `STABLE_UPTIME` to restart it,
//! MAN-770). Unlike the RBN feed there is no idle timeout -- a skimmer on a
//! dead band can be silent for hours -- so a blank CRLF line goes out every
//! [`KEEPALIVE_INTERVAL`] to notice a vanished peer; a failed or timed-out
//! keepalive write ends the session. No `SKIMMER/SETT`, no password.

use crate::backoff::{sleep_then_climb, AttemptOutcome, INITIAL_BACKOFF};
use crate::bounded_io::{read_line_bounded, Utf8Tail, MAX_LINE_BYTES};
use crate::bus::SpotBus;
use crate::human::quoted_truncated;
use crate::metrics::{DropReason, RelayStats};
use crate::rbn_compare::feed::{connect, ends_like_a_prompt, shutdown_signalled};
use crate::rbn_compare::Clock;
use crate::relay::skimmer_line::{self, RelayLine};
use crate::relay::{plausible_relayed_call, RelayMode, RelaySpot, PEER_LOG_MAX_CHARS};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{watch, Semaphore};
use tokio::time::Instant;

/// One `[[skimmer_relay]]` block, as the worker needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct SkimmerRelay {
    pub host: String,
    pub port: u16,
    /// The login, and the only `DX de` spotter forwarded (D3).
    pub callsign: String,
}

/// D10: how often a blank CRLF keepalive goes to the skimmer.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(300);
/// How long the session may stay silent after connecting before the login
/// goes out anyway (a server that prompts with nothing at all).
pub const LOGIN_PROMPT_WAIT: Duration = Duration::from_secs(10);
/// Bounds the login and every keepalive write (D10).
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

enum SessionEnd {
    Shutdown,
    /// Lost; `up_since` is when the login went out, `None` before it. Only
    /// a session that stayed up `STABLE_UPTIME` retries on the reset 1 s
    /// rung (MAN-770).
    Lost {
        up_since: Option<Instant>,
        why: String,
    },
}

/// Runs one skimmer relay until shutdown (or its sender is dropped).
/// Reconnects forever otherwise. Keepalives go out every
/// [`KEEPALIVE_INTERVAL`].
pub async fn run(
    cfg: SkimmerRelay,
    clock: Clock,
    bus: Arc<SpotBus>,
    stats: Arc<RelayStats>,
    shutdown: watch::Receiver<bool>,
) {
    run_with_keepalive(cfg, KEEPALIVE_INTERVAL, clock, bus, stats, shutdown).await;
}

/// [`run`] with the keepalive cadence as a parameter. Production uses
/// [`run`]; the tests use a sub-second cadence so they can check it in
/// real time over real loopback TCP (MAN-478: paused tokio time and real
/// sockets race on macOS). `keepalive_every` must be non-zero.
pub async fn run_with_keepalive(
    cfg: SkimmerRelay,
    keepalive_every: Duration,
    clock: Clock,
    bus: Arc<SpotBus>,
    stats: Arc<RelayStats>,
    mut shutdown: watch::Receiver<bool>,
) {
    let label = format!("{}:{}", cfg.host, cfg.port);
    tracing::info!(
        "skimmer_relay {label}: connecting; spots this skimmer makes as {} go out through \
         [[rbn_uplink]]",
        cfg.callsign
    );
    let resolver_slot = Arc::new(Semaphore::new(1));
    let mut backoff = INITIAL_BACKOFF;
    loop {
        if *shutdown.borrow() {
            return;
        }
        let end = session(
            &cfg,
            keepalive_every,
            &label,
            &clock,
            &bus,
            &stats,
            &mut shutdown,
            &resolver_slot,
        )
        .await;
        stats.set_up(false);
        let (up_since, why) = match end {
            SessionEnd::Shutdown => return,
            SessionEnd::Lost { up_since, why } => (up_since, why),
        };
        // A skimmer that takes the login and hangs up climbs the ladder like
        // one that refuses the connection (MAN-770).
        let outcome = AttemptOutcome::from_uptime(up_since.map(|t| t.elapsed()));
        let sleep_for = sleep_then_climb(&mut backoff, &outcome);
        if up_since.is_some() {
            tracing::warn!(
                "skimmer_relay {label}: connection lost ({why}); reconnecting in {} s",
                sleep_for.as_secs()
            );
        } else {
            tracing::warn!(
                "skimmer_relay {label}: cannot connect ({why}); retrying in {} s",
                sleep_for.as_secs()
            );
        }
        tokio::select! {
            _ = tokio::time::sleep(sleep_for) => {}
            _ = shutdown_signalled(&mut shutdown) => return,
        }
    }
}

fn lost(up_since: Option<Instant>, why: impl Into<String>) -> SessionEnd {
    SessionEnd::Lost {
        up_since,
        why: why.into(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn session(
    cfg: &SkimmerRelay,
    keepalive_every: Duration,
    label: &str,
    clock: &Clock,
    bus: &SpotBus,
    stats: &RelayStats,
    shutdown: &mut watch::Receiver<bool>,
    resolver_slot: &Arc<Semaphore>,
) -> SessionEnd {
    let stream = tokio::select! {
        r = connect(&cfg.host, cfg.port, resolver_slot) => match r {
            Ok(s) => s,
            Err(e) => return lost(None, format!("connect failed: {e}")),
        },
        _ = shutdown_signalled(shutdown) => return SessionEnd::Shutdown,
    };
    let (mut rd, mut wr) = stream.into_split();

    // `feed.rs`'s tolerant login read: raw bytes, so a prompt with no
    // newline is seen. Pre-login bytes are banner/prompt text, discarded.
    let mut unterminated: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = tokio::select! {
            r = tokio::time::timeout(LOGIN_PROMPT_WAIT, rd.read(&mut chunk)) => r,
            _ = shutdown_signalled(shutdown) => return SessionEnd::Shutdown,
        };
        match read {
            Err(_silence) => break,
            Ok(Ok(0)) => return lost(None, "closed before the login prompt"),
            Ok(Ok(n)) => {
                let bytes = &chunk[..n];
                if bytes.contains(&b'\n') {
                    break;
                }
                unterminated.extend_from_slice(bytes);
                if ends_like_a_prompt(&unterminated) {
                    break;
                }
                if unterminated.len() > MAX_LINE_BYTES {
                    return lost(
                        None,
                        format!("login prompt longer than {MAX_LINE_BYTES} bytes with no line end"),
                    );
                }
            }
            Ok(Err(e)) => return lost(None, format!("read error: {e}")),
        }
    }

    let login = format!("{}\r\n", cfg.callsign);
    tokio::select! {
        r = tokio::time::timeout(WRITE_TIMEOUT, wr.write_all(login.as_bytes())) => match r {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return lost(None, format!("login write failed: {e}")),
            Err(_) => return lost(None, "login write failed: timed out"),
        },
        _ = shutdown_signalled(shutdown) => return SessionEnd::Shutdown,
    }
    // Stamped with no `.await` before `set_up(true)`, so a caller that sees
    // the relay up knows the uptime is being measured (MAN-770).
    let up_since = Some(Instant::now());
    stats.set_up(true);
    tracing::info!("skimmer_relay {label}: logged in as {}", cfg.callsign);

    let mut reader = BufReader::new(rd);
    let mut line = String::new();
    let mut tail = Utf8Tail::default();
    let mut warned_other_spotter = false;
    let mut keepalive = tokio::time::interval_at(
        tokio::time::Instant::now() + keepalive_every,
        keepalive_every,
    );
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // `read_line_bounded` is resumable: `line` is not cleared until a
        // whole line is in, so losing a race never drops consumed bytes.
        // No idle timeout (D10).
        let read = tokio::select! {
            r = read_line_bounded(&mut reader, &mut line, &mut tail) => r,
            _ = keepalive.tick() => {
                match tokio::time::timeout(WRITE_TIMEOUT, wr.write_all(b"\r\n")).await {
                    Ok(Ok(())) => continue,
                    Ok(Err(e)) => return lost(up_since, format!("keepalive write failed: {e}")),
                    Err(_) => return lost(up_since, "keepalive write failed: timed out"),
                }
            }
            _ = shutdown_signalled(shutdown) => return SessionEnd::Shutdown,
        };
        match read {
            Ok(0) => return lost(up_since, "connection closed by the skimmer"),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                return lost(up_since, format!("bad line from the skimmer: {e}"))
            }
            Err(e) => return lost(up_since, format!("read error: {e}")),
        }
        relay_line(
            &line,
            cfg,
            label,
            clock,
            bus,
            stats,
            &mut warned_other_spotter,
        );
        line.clear();
    }
}

/// One line from the skimmer: classify, apply D3/D5, publish.
fn relay_line(
    line: &str,
    cfg: &SkimmerRelay,
    label: &str,
    clock: &Clock,
    bus: &SpotBus,
    stats: &RelayStats,
    warned_other_spotter: &mut bool,
) {
    let spot = match skimmer_line::parse(line) {
        RelayLine::NotSpot => return,
        RelayLine::NotCw => {
            stats.record_dropped(DropReason::NotCw);
            return;
        }
        RelayLine::Cw(spot) => spot,
    };
    // MAN-801: the parser checks kHz; above `f64::MAX / 1000` kHz the Hz
    // value the bus carries is infinite, breaking `RelaySpot::freq_hz`'s
    // invariant. Counted before the spotter and call checks.
    let freq_hz = spot.freq_khz * 1000.0;
    if !freq_hz.is_finite() {
        stats.record_dropped(DropReason::Malformed);
        return;
    }
    if spot.spotter != cfg.callsign {
        stats.record_dropped(DropReason::OtherSpotter);
        if !*warned_other_spotter {
            *warned_other_spotter = true;
            // The spotter is the peer's text: quoted and cut (MAN-801).
            tracing::warn!(
                "skimmer_relay {label}: skipping spots made by {} -- this relay forwards only \
                 {}'s own spots; set callsign to the call the skimmer spots under",
                quoted_truncated(&spot.spotter, PEER_LOG_MAX_CHARS),
                cfg.callsign
            );
        }
        return;
    }
    if !plausible_relayed_call(&spot.call) {
        stats.record_dropped(DropReason::BadCall);
        return;
    }
    // Counted only when an uplink connection received it (see wsjtx.rs).
    if bus.publish_relay(RelaySpot {
        spotter: Arc::from(cfg.callsign.as_str()),
        callsign: spot.call,
        freq_hz,
        mode: RelayMode::Cw { wpm: spot.wpm },
        snr_db: spot.snr_db,
        spot_type: spot.spot_type,
        unix_ts: clock(),
    }) {
        stats.record_spot();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::{Metrics, RelayKind};
    use crate::relay::test_log::{assert_one_clean_record, capture, lines_with};

    const LABEL: &str = "192.168.1.20:7300";

    fn cfg() -> SkimmerRelay {
        SkimmerRelay {
            host: "192.168.1.20".to_string(),
            port: 7300,
            callsign: "W3XYZ-2".to_string(),
        }
    }

    fn clock() -> Clock {
        Arc::new(|| 1_793_650_021)
    }

    fn bus() -> SpotBus {
        SpotBus::new(48_000.0, std::time::SystemTime::UNIX_EPOCH, 1)
    }

    fn stats() -> Arc<RelayStats> {
        Metrics::new().register_relay(LABEL.to_string(), RelayKind::Skimmer)
    }

    #[test]
    fn other_spotter_warning_quotes_and_bounds_the_name() {
        let (cfg, clock, bus, stats) = (cfg(), clock(), bus(), stats());
        let mut relay_rx = bus.subscribe_relay();
        let spotter = format!("K1ABC\u{1b}ABCDEFGHIJKLMNOPQRSTUVWXYZ0{}", "Z".repeat(900));
        let line = format!("DX de {spotter}-#: 14027.10 JA1ABC CW 21 dB 25 WPM CQ 0312Z\r\n");
        assert!(line.len() <= MAX_LINE_BYTES, "fits the TCP line limit");
        let mut warned = false;
        let ((), log) = capture(|| {
            relay_line(&line, &cfg, LABEL, &clock, &bus, &stats, &mut warned);
            relay_line(&line, &cfg, LABEL, &clock, &bus, &stats, &mut warned);
        });
        assert_one_clean_record(&log);
        assert_eq!(lines_with(&log, "skipping spots made by").len(), 1);
        assert!(
            log.contains(" WARN manta_server::relay::skimmer: "),
            "{log:?}"
        );
        assert!(
            log.ends_with(concat!(
                r#"skimmer_relay 192.168.1.20:7300: skipping spots made by "K1ABC\u001bABCDEFGHIJKLMNOPQRSTUVWXYZ" [truncated] -- this relay forwards only W3XYZ-2's own spots; set callsign to the call the skimmer spots under"#,
                "\n"
            )),
            "{log:?}"
        );
        assert!(warned);
        assert_eq!(stats.dropped_total(DropReason::OtherSpotter), 2);
        assert_eq!(stats.spots_total(), 0);
        assert!(relay_rx.try_recv().is_err(), "nothing reached the uplink");
    }

    fn own_spot(freq_khz: &str) -> String {
        format!("DX de W3XYZ-2-#: {freq_khz} JA1ABC CW 21 dB 25 WPM CQ 0312Z\r\n")
    }

    #[test]
    fn skimmer_frequency_overflow_is_counted_and_dropped() {
        use tokio::sync::broadcast::error::TryRecvError;
        let (cfg, clock, bus, stats) = (cfg(), clock(), bus(), stats());
        let mut relay_rx = bus.subscribe_relay();
        let mut warned = false;
        let mut feed =
            |line: &str| relay_line(line, &cfg, LABEL, &clock, &bus, &stats, &mut warned);
        let others = [
            DropReason::OtherSpotter,
            DropReason::NotCw,
            DropReason::BadCall,
        ];

        // Finite and positive in kHz, infinite in Hz.
        feed(&own_spot("1e306"));
        assert!(matches!(relay_rx.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(stats.spots_total(), 0);
        assert_eq!(stats.dropped_total(DropReason::Malformed), 1);
        for reason in others {
            assert_eq!(stats.dropped_total(reason), 0, "{reason:?}");
        }

        // An ordinary spot and a large but finite one still go out.
        feed(&own_spot("14027.10"));
        let spot = relay_rx.try_recv().expect("14 MHz spot");
        assert_eq!(spot.callsign, "JA1ABC");
        assert!(
            (spot.freq_hz - 14_027_100.0).abs() < 1e-3,
            "{}",
            spot.freq_hz
        );
        feed(&own_spot("1e305"));
        let spot = relay_rx.try_recv().expect("1e305 kHz spot");
        assert!(
            spot.freq_hz.is_finite() && spot.freq_hz > 0.0,
            "{}",
            spot.freq_hz
        );
        assert_eq!(stats.spots_total(), 2);

        // Lines the parser already rejects stay uncounted.
        feed("Hello W3XYZ-2, this is CW Skimmer\r\n");
        feed(&own_spot("1e400"));
        assert!(matches!(relay_rx.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(stats.dropped_total(DropReason::Malformed), 1);
        for reason in others {
            assert_eq!(stats.dropped_total(reason), 0, "{reason:?}");
        }
    }
}
