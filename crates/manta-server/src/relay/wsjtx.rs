//! MAN-320: the WSJT-X relay worker. It listens on a pre-bound UDP socket
//! for WSJT-X's `NetworkMessage` datagrams ([`super::wsjtx_proto`]) and
//! forwards each new FT8/FT4 `CQ` decode to the RBN uplink as a digital
//! spot under the block's `callsign`.
//!
//! D7's gate chain, in order, each drop counted by its
//! `manta_relay_dropped_total` reason: `bad_datagram` (does not decode) ->
//! `replay` (`New` false) -> `off_air` (`.wav` playback) ->
//! `low_confidence` -> `no_dial` (no `Status` from that instance `Id` yet,
//! or dial 0) -> `mode` (the instance's latest `Status` mode is not `FT8`
//! or `FT4`; the mode name comes from `Status`, never from `Decode`'s mode
//! field) -> `not_cq` -> `no_call` (no caller, or a hashed `<...>` call) ->
//! `duplicate` (same call, mode and band within 600 s, the window manta's
//! own dedupe uses). State is per instance `Id`, bounded to
//! [`MAX_INSTANCES`] (the oldest-heard is evicted).
//!
//! MAN-142 D14: ahead of the chain, a datagram of any type whose `Id`
//! starts with [`crate::wsjtx_output::ID_PREFIX`] (`manta-`) comes from
//! manta's own `[[wsjtx_output]]`. It is counted as `own_output` and is not
//! "heard": it creates no instance and never marks the relay up, so an
//! output and a relay sharing one multicast group never loop.
//!
//! The spot's frequency is the instance's dial plus the decode's audio
//! offset; its SNR is WSJT-X's own 2500 Hz figure, forwarded verbatim
//! (D8); its time is arrival time from the injected clock (D9).
//! `manta_relay_up` is 1 while any WSJT-X datagram (heartbeats included,
//! manta's own output excluded) arrived within [`UP_WINDOW`]. See
//! `docs/DECISIONS/2026-10-27-man320-relay-local-skimmers-and-wsjtx.md`.
//!
//! MAN-801: an untracked instance's `Id` and mode are logged quoted and cut
//! to `relay::PEER_LOG_MAX_CHARS` (32 scalars), and a listener logs at most
//! [`NEW_INSTANCE_NOTICES`] such notices per rolling
//! [`NEW_INSTANCE_NOTICE_WINDOW`]; see
//! `docs/DECISIONS/2027-01-02-man801-relay-log-bounds.md`.

use super::wsjtx_proto::{self, Decode, Message, Status};
use super::{plausible_relayed_call, RelayMode, RelaySpot, PEER_LOG_MAX_CHARS};
use crate::band::band_for_freq_hz;
use crate::bus::SpotBus;
use crate::human::quoted_truncated;
use crate::metrics::{DropReason, RelayStats};
use crate::rbn_compare::Clock;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

/// D7: a call, mode and band forwarded within this many seconds is a
/// duplicate; manta-spot's `dedupe.rs` suppression window.
pub const DUPLICATE_WINDOW_SECS: i64 = 600;
/// D7: WSJT-X instances tracked per listener; the oldest-heard is evicted.
pub const MAX_INSTANCES: usize = 64;
/// The dedupe map's bound, as `bus.rs`'s occurrence map is bounded.
pub const MAX_DEDUPE_ENTRIES: usize = 20_000;
/// `manta_relay_up` drops to 0 after this long without a datagram.
pub const UP_WINDOW: Duration = Duration::from_secs(60);
/// MAN-801: new-instance notices one listener logs within any rolling
/// [`NEW_INSTANCE_NOTICE_WINDOW`]; the rest are counted, and the next one
/// logged reports the count.
pub const NEW_INSTANCE_NOTICES: usize = 8;
/// MAN-801: the rolling interval [`NEW_INSTANCE_NOTICES`] applies over.
pub const NEW_INSTANCE_NOTICE_WINDOW: Duration = Duration::from_secs(60);

/// One `[[wsjtx_relay]]` block, as the worker needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct WsjtxRelay {
    /// The `relay` label and log prefix: the bound address.
    pub label: String,
    /// The spotter call every forwarded spot goes out under.
    pub callsign: String,
}

/// The caller a decode's text names, if it is a `CQ` (D7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CqCaller {
    /// Not a `CQ` message.
    NotCq,
    /// A `CQ` with no usable caller: none, or a hashed `<...>` call.
    NoCall,
    /// The caller, uppercase, passing [`plausible_relayed_call`].
    Call(String),
}

/// Reads the caller from an FT8/FT4 message: `CQ [modifier] CALL [GRID]`.
/// The modifier (`DX`, `POTA`, `NA`, `290` ...) is one token of 1-4
/// letters or 1-3 digits that is not itself a plausible call; the next
/// token, with `<>` stripped, must pass [`plausible_relayed_call`].
pub fn cq_caller(message: &str) -> CqCaller {
    let mut tokens = message.split_ascii_whitespace();
    if !tokens.next().is_some_and(|t| t.eq_ignore_ascii_case("CQ")) {
        return CqCaller::NotCq;
    }
    let Some(mut token) = tokens.next() else {
        return CqCaller::NoCall;
    };
    if is_modifier(token) {
        let Some(next) = tokens.next() else {
            return CqCaller::NoCall;
        };
        token = next;
    }
    let call = token
        .strip_prefix('<')
        .and_then(|t| t.strip_suffix('>'))
        .unwrap_or(token)
        .to_ascii_uppercase();
    if plausible_relayed_call(&call) {
        CqCaller::Call(call)
    } else {
        CqCaller::NoCall
    }
}

fn is_modifier(token: &str) -> bool {
    let letters = (1..=4).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_alphabetic());
    let digits = (1..=3).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_digit());
    (letters || digits) && !plausible_relayed_call(&token.to_ascii_uppercase())
}

/// D7's 600 s dedupe over (call, mode, band), bounded: a full map prunes
/// expired entries first, then evicts the oldest.
#[derive(Debug)]
pub struct Dedupe {
    last: HashMap<(String, RelayMode, &'static str), i64>,
    capacity: usize,
}

impl Default for Dedupe {
    fn default() -> Self {
        Self::with_capacity(MAX_DEDUPE_ENTRIES)
    }
}

impl Dedupe {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            last: HashMap::new(),
            capacity: capacity.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.last.len()
    }

    pub fn is_empty(&self) -> bool {
        self.last.is_empty()
    }

    /// True when the spot is fresh, and records it as forwarded at `now`;
    /// false for a duplicate of one forwarded within the window (which
    /// does not restart the window).
    pub fn admit(&mut self, call: &str, mode: RelayMode, band: &'static str, now: i64) -> bool {
        let key = (call.to_string(), mode, band);
        if let Some(&at) = self.last.get(&key) {
            if now - at < DUPLICATE_WINDOW_SECS {
                return false;
            }
        } else if self.last.len() >= self.capacity {
            self.last.retain(|_, at| now - *at < DUPLICATE_WINDOW_SECS);
            if self.last.len() >= self.capacity {
                if let Some(oldest) = self
                    .last
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(k, _)| k.clone())
                {
                    self.last.remove(&oldest);
                }
            }
        }
        self.last.insert(key, now);
        true
    }

    /// Withdraws an admission whose spot reached no uplink (none was
    /// connected), so the next CQ from that call is not a duplicate of a
    /// spot that was never sent.
    pub fn forget(&mut self, call: &str, mode: RelayMode, band: &'static str) {
        self.last.remove(&(call.to_string(), mode, band));
    }
}

#[derive(Debug)]
struct Instance {
    dial_freq_hz: u64,
    mode: String,
    /// Arrival order of this instance's latest datagram.
    heard: u64,
}

/// The per-listener state the gate chain runs over.
struct Relay {
    cfg: WsjtxRelay,
    spotter: Arc<str>,
    clock: Clock,
    bus: Arc<SpotBus>,
    stats: Arc<RelayStats>,
    instances: HashMap<String, Instance>,
    seq: u64,
    dedupe: Dedupe,
    /// When each new-instance notice logged within the last
    /// [`NEW_INSTANCE_NOTICE_WINDOW`] went out, oldest first (MAN-801).
    notice_times: VecDeque<Instant>,
    /// New-instance notices skipped since the last one logged.
    notices_suppressed: u64,
}

impl Relay {
    /// Runs one datagram through the gate chain; true if it decoded.
    fn handle(&mut self, datagram: &[u8]) -> bool {
        let msg = match wsjtx_proto::parse(datagram) {
            Ok(msg) => msg,
            Err(e) => {
                tracing::debug!("wsjtx_relay {}: dropping a datagram: {e}", self.cfg.label);
                self.stats.record_dropped(DropReason::BadDatagram);
                return false;
            }
        };
        if msg.id().starts_with(crate::wsjtx_output::ID_PREFIX) {
            self.stats.record_dropped(DropReason::OwnOutput);
            return false;
        }
        self.seq += 1;
        match msg {
            Message::Status(s) => self.status(s),
            Message::Decode(d) => self.decode(d),
            Message::Other { .. } => {}
        }
        true
    }

    fn status(&mut self, s: Status) {
        if let Some(inst) = self.instances.get_mut(&s.id) {
            inst.dial_freq_hz = s.dial_freq_hz;
            inst.mode = s.mode;
            inst.heard = self.seq;
            return;
        }
        if self.instances.len() >= MAX_INSTANCES {
            if let Some(oldest) = self
                .instances
                .iter()
                .min_by_key(|(_, i)| i.heard)
                .map(|(id, _)| id.clone())
            {
                self.instances.remove(&oldest);
            }
        }
        // MAN-801: every untracked Id (an evicted one too) asks the
        // listener's budget; only an admitted notice is formatted. The Id
        // and mode are the peer's text, so they are quoted and cut.
        if let Some(skipped) = self.admit_notice() {
            let skipped = if skipped > 0 {
                format!(" [{skipped} new-instance notices suppressed]")
            } else {
                String::new()
            };
            tracing::info!(
                "wsjtx_relay {}: hearing WSJT-X instance {} ({}, dial {} Hz){}",
                self.cfg.label,
                quoted_truncated(&s.id, PEER_LOG_MAX_CHARS),
                quoted_truncated(&s.mode, PEER_LOG_MAX_CHARS),
                s.dial_freq_hz,
                skipped
            );
        }
        self.instances.insert(
            s.id,
            Instance {
                dial_freq_hz: s.dial_freq_hz,
                mode: s.mode,
                heard: self.seq,
            },
        );
    }

    /// MAN-801: takes a slot in the rolling new-instance notice budget.
    /// `Some(n)` admits the notice, with the `n` notices skipped since the
    /// last one logged (the count restarts); `None` counts this one as
    /// skipped. It gates logging only, never the instance map.
    fn admit_notice(&mut self) -> Option<u64> {
        let now = Instant::now();
        while self
            .notice_times
            .front()
            .is_some_and(|&at| now.saturating_duration_since(at) >= NEW_INSTANCE_NOTICE_WINDOW)
        {
            self.notice_times.pop_front();
        }
        if self.notice_times.len() >= NEW_INSTANCE_NOTICES {
            self.notices_suppressed = self.notices_suppressed.saturating_add(1);
            return None;
        }
        self.notice_times.push_back(now);
        Some(std::mem::take(&mut self.notices_suppressed))
    }

    fn decode(&mut self, d: Decode) {
        if let Some(inst) = self.instances.get_mut(&d.id) {
            inst.heard = self.seq;
        }
        match self.gate(&d) {
            Ok(spot) => {
                let key = (
                    spot.callsign.clone(),
                    spot.mode,
                    band_for_freq_hz(spot.freq_hz),
                );
                // `manta_relay_spots_total` counts spots an uplink
                // connection received; with none connected (reconnect
                // backoff) the spot is lost, as manta's own are (D6).
                if self.bus.publish_relay(spot) {
                    self.stats.record_spot();
                } else {
                    self.dedupe.forget(&key.0, key.1, key.2);
                }
            }
            Err(reason) => self.stats.record_dropped(reason),
        }
    }

    fn gate(&mut self, d: &Decode) -> Result<RelaySpot, DropReason> {
        if !d.new {
            return Err(DropReason::Replay);
        }
        if d.off_air {
            return Err(DropReason::OffAir);
        }
        if d.low_confidence {
            return Err(DropReason::LowConfidence);
        }
        let inst = self
            .instances
            .get(&d.id)
            .filter(|i| i.dial_freq_hz != 0)
            .ok_or(DropReason::NoDial)?;
        let mode = match inst.mode.as_str() {
            "FT8" => RelayMode::Ft8,
            "FT4" => RelayMode::Ft4,
            _ => return Err(DropReason::Mode),
        };
        let callsign = match cq_caller(&d.message) {
            CqCaller::NotCq => return Err(DropReason::NotCq),
            CqCaller::NoCall => return Err(DropReason::NoCall),
            CqCaller::Call(call) => call,
        };
        let freq_hz = inst.dial_freq_hz as f64 + f64::from(d.delta_freq_hz);
        let now = (self.clock)();
        if !self
            .dedupe
            .admit(&callsign, mode, band_for_freq_hz(freq_hz), now)
        {
            return Err(DropReason::Duplicate);
        }
        Ok(RelaySpot {
            spotter: self.spotter.clone(),
            callsign,
            freq_hz,
            mode,
            snr_db: d.snr,
            spot_type: manta_spot::SpotType::Cq,
            unix_ts: now,
        })
    }
}

/// Runs one WSJT-X relay over a pre-bound (nonblocking) socket until
/// shutdown.
pub async fn run(
    cfg: WsjtxRelay,
    socket: std::net::UdpSocket,
    clock: Clock,
    bus: Arc<SpotBus>,
    stats: Arc<RelayStats>,
    mut shutdown: watch::Receiver<bool>,
) {
    let socket = match tokio::net::UdpSocket::from_std(socket) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("wsjtx_relay {}: cannot use the socket: {e}", cfg.label);
            return;
        }
    };
    tracing::info!(
        "wsjtx_relay {}: listening for WSJT-X; new FT8/FT4 CQ decodes go out as {} through [[rbn_uplink]]",
        cfg.label,
        cfg.callsign
    );
    let mut relay = Relay {
        spotter: Arc::from(cfg.callsign.as_str()),
        cfg,
        clock,
        bus,
        stats,
        instances: HashMap::new(),
        seq: 0,
        dedupe: Dedupe::default(),
        notice_times: VecDeque::new(),
        notices_suppressed: 0,
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut last_heard: Option<Instant> = None;
    loop {
        if *shutdown.borrow() {
            return;
        }
        let down_at = last_heard.map(|t| t + UP_WINDOW);
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = async { tokio::time::sleep_until(down_at.unwrap_or_else(Instant::now)).await },
                if down_at.is_some() =>
            {
                relay.stats.set_up(false);
                last_heard = None;
            }
            received = socket.recv_from(&mut buf) => match received {
                Ok((n, _from)) => {
                    // Any decodable datagram, heartbeats included, is
                    // "heard"; manta's own output is not (D14).
                    if relay.handle(&buf[..n]) {
                        relay.stats.set_up(true);
                        last_heard = Some(Instant::now());
                    }
                }
                Err(e) => {
                    tracing::debug!("wsjtx_relay {}: recv failed: {e}", relay.cfg.label);
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(c: &str) -> CqCaller {
        CqCaller::Call(c.to_string())
    }

    #[test]
    fn cq_caller_reads_the_plans_table() {
        let cases: &[(&str, CqCaller)] = &[
            ("CQ K1ABC FN42", call("K1ABC")),
            ("CQ DX K1ABC FN42", call("K1ABC")),
            ("CQ POTA K1ABC FN42", call("K1ABC")),
            ("CQ TEST K1ABC FN42", call("K1ABC")),
            ("CQ NA K1ABC FN42", call("K1ABC")),
            ("CQ 290 K1ABC FN42", call("K1ABC")),
            ("CQ K1ABC", call("K1ABC")),
            ("CQ <K1ABC/P> FN42", call("K1ABC/P")),
            ("CQ <...> FN42", CqCaller::NoCall),
            ("CQ PJ4/K1ABC", call("PJ4/K1ABC")),
            ("K1ABC W9XYZ EN37", CqCaller::NotCq),
            ("K1ABC W9XYZ -12", CqCaller::NotCq),
            ("W9XYZ K1ABC RR73", CqCaller::NotCq),
            ("TNX 73 GL", CqCaller::NotCq),
            ("CQ", CqCaller::NoCall),
        ];
        for (msg, want) in cases {
            assert_eq!(&cq_caller(msg), want, "{msg}");
        }
    }

    #[test]
    fn a_modifier_that_is_itself_a_call_is_the_caller() {
        // "K1A" is short, but has a digit, so it is the caller.
        assert_eq!(cq_caller("CQ K1A FN42"), call("K1A"));
        assert_eq!(cq_caller("CQ DX"), CqCaller::NoCall);
    }

    #[test]
    fn dedupe_drops_within_600_s_and_admits_after() {
        let mut d = Dedupe::default();
        assert!(d.admit("K1ABC", RelayMode::Ft8, "20m", 1_000));
        assert!(!d.admit("K1ABC", RelayMode::Ft8, "20m", 1_599));
        assert!(d.admit("K1ABC", RelayMode::Ft8, "20m", 1_600));
        assert!(d.admit("K1ABC", RelayMode::Ft4, "20m", 1_600));
        assert!(d.admit("K1ABC", RelayMode::Ft8, "40m", 1_600));
        assert!(!d.admit("K1ABC", RelayMode::Ft8, "40m", 1_601));
    }

    fn relay() -> Relay {
        let metrics = crate::metrics::Metrics::default();
        Relay {
            cfg: WsjtxRelay {
                label: "127.0.0.1:2237".to_string(),
                callsign: "W1AW".to_string(),
            },
            spotter: Arc::from("W1AW"),
            clock: Arc::new(|| 1_793_650_021),
            bus: Arc::new(SpotBus::new(48_000.0, std::time::SystemTime::UNIX_EPOCH, 1)),
            stats: metrics.register_relay(
                "127.0.0.1:2237".to_string(),
                crate::metrics::RelayKind::Wsjtx,
            ),
            instances: HashMap::new(),
            seq: 0,
            dedupe: Dedupe::default(),
            notice_times: VecDeque::new(),
            notices_suppressed: 0,
        }
    }

    /// A `Heartbeat`, `Status` and `Decode` from `[[wsjtx_output]]`'s own
    /// encoder, under instance `id`.
    fn output_sequence(id: &str) -> Vec<Vec<u8>> {
        use crate::wsjtx_output as out;
        vec![
            out::heartbeat(id, "0.1.0", "d1ddf99a36ce"),
            out::status(&out::StatusFields {
                id: id.to_string(),
                dial_freq_hz: 14_074_000,
                mode: "FT8".to_string(),
                de_call: "W5AU".to_string(),
                de_grid: "EM10dh".to_string(),
            }),
            out::decode(&out::DecodeFields {
                id: id.to_string(),
                new: true,
                time_ms: 72_421_000,
                snr: 21,
                delta_time_s: 0.0,
                delta_freq_hz: 1_520,
                mode: "~".to_string(),
                message: "CQ K1ABC FN42".to_string(),
                low_confidence: false,
                off_air: false,
            }),
        ]
    }

    #[test]
    fn mantas_own_output_is_counted_and_never_marks_the_relay_up() {
        let mut r = relay();
        let mut relay_rx = r.bus.subscribe_relay();
        for datagram in output_sequence("manta-20m") {
            assert!(!r.handle(&datagram), "own output is not heard");
        }
        assert_eq!(r.stats.dropped_total(DropReason::OwnOutput), 3);
        assert!(r.instances.is_empty(), "no instance for manta-20m");
        assert_eq!(r.seq, 0);
        assert_eq!(r.stats.spots_total(), 0);
        assert!(relay_rx.try_recv().is_err(), "nothing reached the uplink");
    }

    #[test]
    fn a_real_wsjtx_instance_still_marks_the_relay_up() {
        let mut r = relay();
        // Keep a relay receiver so the forwarded spot has somewhere to go.
        let mut relay_rx = r.bus.subscribe_relay();
        for datagram in output_sequence("WSJT-X") {
            assert!(r.handle(&datagram), "a WSJT-X datagram is heard");
        }
        assert_eq!(r.stats.dropped_total(DropReason::OwnOutput), 0);
        assert!(r.instances.contains_key("WSJT-X"));
        assert_eq!(r.stats.spots_total(), 1);
        assert_eq!(relay_rx.try_recv().unwrap().callsign, "K1ABC");
    }

    /// A `Status` from `[[wsjtx_output]]`'s encoder, which writes `mode`
    /// twice (Mode and Tx Mode).
    fn status_datagram(id: &str, mode: &str, dial_freq_hz: u64) -> Vec<u8> {
        crate::wsjtx_output::status(&crate::wsjtx_output::StatusFields {
            id: id.to_string(),
            dial_freq_hz,
            mode: mode.to_string(),
            de_call: "W5AU".to_string(),
            de_grid: "EM10dh".to_string(),
        })
    }

    #[test]
    fn status_logs_a_quoted_bounded_instance_name() {
        use crate::relay::test_log::{assert_one_clean_record, capture};
        let mut r = relay();
        let id = format!(
            "Desk\nABCDEFGHIJKLMNOPQRSTUVWXYZ012{}",
            "x".repeat(60 * 1024)
        );
        let datagram = status_datagram(&id, "FT8", 14_074_000);
        assert!(datagram.len() < 64 * 1024, "fits the receive buffer");
        let (heard, log) = capture(|| r.handle(&datagram));
        assert!(heard);
        assert_one_clean_record(&log);
        assert!(
            log.contains(" INFO manta_server::relay::wsjtx: "),
            "{log:?}"
        );
        assert!(
            log.ends_with(concat!(
                r#"wsjtx_relay 127.0.0.1:2237: hearing WSJT-X instance "Desk\nABCDEFGHIJKLMNOPQRSTUVWXYZ0" [truncated] ("FT8", dial 14074000 Hz)"#,
                "\n"
            )),
            "{log:?}"
        );
        assert!(log.len() < 300, "{} bytes", log.len());
        assert!(
            r.instances.contains_key(&id),
            "the full Id keys the instance"
        );
    }

    #[test]
    fn status_logs_a_quoted_bounded_mode() {
        use crate::relay::test_log::{assert_one_clean_record, capture};
        let mut r = relay();
        let mode = format!("FT8\r\n\u{1b}[2J\u{7f}\"{}", "M".repeat(4 * 1024));
        let datagram = status_datagram("WSJT-X", &mode, 14_074_000);
        assert!(datagram.len() < 64 * 1024, "fits the receive buffer");
        let (heard, log) = capture(|| r.handle(&datagram));
        assert!(heard);
        assert_one_clean_record(&log);
        assert!(
            log.ends_with(concat!(
                r#"wsjtx_relay 127.0.0.1:2237: hearing WSJT-X instance "WSJT-X" ("FT8\r\n\u001b[2J\u{7f}\"MMMMMMMMMMMMMMMMMMMMM" [truncated], dial 14074000 Hz)"#,
                "\n"
            )),
            "{log:?}"
        );
        assert_eq!(r.instances["WSJT-X"].mode, mode, "the full mode is kept");
    }

    /// Feeds one `Status` per id under a scoped log capture and returns
    /// the new-instance notices it logged. Time only moves between calls.
    fn hear<I: IntoIterator<Item = String>>(r: &mut Relay, ids: I) -> Vec<String> {
        use crate::relay::test_log::{capture, lines_with};
        let ((), log) = capture(|| {
            for id in ids {
                assert!(r.handle(&status_datagram(&id, "FT8", 14_074_000)));
            }
        });
        lines_with(&log, "hearing WSJT-X instance")
            .into_iter()
            .map(str::to_string)
            .collect()
    }

    fn ids(prefix: &str, range: std::ops::Range<usize>) -> Vec<String> {
        range.map(|i| format!("{prefix}-{i}")).collect()
    }

    fn notice(id: &str) -> String {
        format!(r#": hearing WSJT-X instance "{id}" ("FT8", dial 14074000 Hz)"#)
    }

    #[tokio::test(start_paused = true)]
    async fn new_instance_notices_obey_the_rolling_listener_budget() {
        let mut a = relay();
        // 1,000 distinct ids at one instant. `rot-0` repeats before the
        // budget fills: a known id spends no slot.
        let mut burst = vec!["rot-0".to_string(); 20];
        burst.extend(ids("rot", 1..1000));
        let notices = hear(&mut a, burst);
        assert_eq!(notices.len(), 8, "{notices:#?}");
        for (i, line) in notices.iter().enumerate() {
            assert!(line.ends_with(&notice(&format!("rot-{i}"))), "{line}");
        }
        assert_eq!(a.notices_suppressed, 992);
        assert_eq!(a.instances.len(), MAX_INSTANCES, "every id was tracked");

        // Each listener has its own budget: `b` logs while `a`'s is spent.
        let mut b = relay();
        let first = hear(&mut b, vec!["b-0".to_string()]);
        assert_eq!(first.len(), 1, "{first:#?}");
        assert!(first[0].ends_with(&notice("b-0")), "{}", first[0]);
        assert_eq!(hear(&mut b, ids("b", 1..20)).len(), 7);

        // One millisecond before the first notices are 60 s old, no slot
        // has opened (checked on `b`, so `a`'s count stays 992).
        tokio::time::advance(NEW_INSTANCE_NOTICE_WINDOW - Duration::from_millis(1)).await;
        assert!(hear(&mut b, vec!["b-late".to_string()]).is_empty());

        // At 60 s they expire: `a`'s next new id is logged with the
        // pending count, and the count is reported once.
        tokio::time::advance(Duration::from_millis(1)).await;
        let resumed = hear(&mut a, vec!["Studio".to_string(), "Shack".to_string()]);
        assert_eq!(resumed.len(), 2, "{resumed:#?}");
        assert!(
            resumed[0].ends_with(&format!(
                "{} [992 new-instance notices suppressed]",
                notice("Studio")
            )),
            "{}",
            resumed[0]
        );
        assert!(resumed[1].ends_with(&notice("Shack")), "{}", resumed[1]);
        assert_eq!(a.notices_suppressed, 0);

        // Staggered batches: at the first boundary only the older half of
        // the budget expires.
        let mut c = relay();
        assert_eq!(hear(&mut c, ids("early", 0..4)).len(), 4);
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(hear(&mut c, ids("late", 0..5)).len(), 4);
        assert_eq!(c.notices_suppressed, 1);
        tokio::time::advance(Duration::from_secs(30)).await;
        let next = hear(&mut c, ids("next", 0..5));
        assert_eq!(next.len(), 4, "{next:#?}");
        assert!(
            next[0].ends_with(&format!(
                "{} [1 new-instance notices suppressed]",
                notice("next-0")
            )),
            "{}",
            next[0]
        );
        assert!(
            next[1..].iter().all(|l| !l.contains("suppressed")),
            "{next:#?}"
        );
        assert_eq!(c.notices_suppressed, 1, "next-4 found the budget spent");
    }

    #[tokio::test(start_paused = true)]
    async fn instance_can_relay_when_its_notice_is_suppressed() {
        use crate::relay::test_log::{capture, lines_with};
        let mut r = relay();
        let mut relay_rx = r.bus.subscribe_relay();
        assert_eq!(hear(&mut r, ids("rig", 0..8)).len(), 8);
        let decode = crate::wsjtx_output::decode(&crate::wsjtx_output::DecodeFields {
            id: "Late".to_string(),
            new: true,
            time_ms: 72_421_000,
            snr: -7,
            delta_time_s: 0.1,
            delta_freq_hz: 1_520,
            mode: "+".to_string(),
            message: "CQ K1ABC FN42".to_string(),
            low_confidence: false,
            off_air: false,
        });
        let ((), log) = capture(|| {
            assert!(r.handle(&status_datagram("Late", "JT65", 7_076_000)));
            // The repeat updates the tracked instance's dial and mode.
            assert!(r.handle(&status_datagram("Late", "FT4", 14_080_000)));
            assert!(r.handle(&decode));
        });
        assert!(
            lines_with(&log, "hearing WSJT-X instance").is_empty(),
            "{log}"
        );
        assert_eq!(r.notices_suppressed, 1, "the repeat is not a new instance");
        let spot = relay_rx.try_recv().expect("the decode was relayed");
        assert_eq!(spot.callsign, "K1ABC");
        assert_eq!(spot.mode, RelayMode::Ft4);
        assert_eq!(spot.freq_hz, 14_081_520.0);
        assert_eq!(spot.snr_db, -7);
        assert_eq!(r.stats.spots_total(), 1);
    }

    #[test]
    fn own_output_applies_to_wsjtx_relays_only() {
        use crate::metrics::RelayKind;
        assert!(!DropReason::OwnOutput.applies_to(RelayKind::Skimmer));
        assert!(DropReason::OwnOutput.applies_to(RelayKind::Wsjtx));
        assert_eq!(DropReason::OwnOutput.label(), "own_output");
    }

    #[test]
    fn a_full_dedupe_prunes_expired_entries_then_evicts_the_oldest() {
        let mut d = Dedupe::with_capacity(3);
        assert!(d.admit("K1AA", RelayMode::Ft8, "20m", 0));
        assert!(d.admit("K1AB", RelayMode::Ft8, "20m", 10));
        assert!(d.admit("K1AC", RelayMode::Ft8, "20m", 700));
        // Full at 705: K1AA (0) and K1AB (10) are expired and pruned.
        assert!(d.admit("K1AD", RelayMode::Ft8, "20m", 705));
        assert_eq!(d.len(), 2);
        assert!(d.admit("K1AE", RelayMode::Ft8, "20m", 706));
        // Full, nothing expired: the oldest (K1AC at 700) is evicted.
        assert!(d.admit("K1AF", RelayMode::Ft8, "20m", 707));
        assert_eq!(d.len(), 3);
        assert!(
            d.admit("K1AC", RelayMode::Ft8, "20m", 708),
            "K1AC was evicted"
        );
        assert!(!d.admit("K1AF", RelayMode::Ft8, "20m", 709));
    }
}
