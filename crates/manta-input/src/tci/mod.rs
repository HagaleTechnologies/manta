//! TCI WebSocket IQ input (MAN-733): reads the float32 IQ stream of a radio
//! program's TCI server (ExpertSDR, AetherSDR and others).
//!
//! manta only listens. The only commands it can send are the closed
//! [`wire::Command`] set: `iq_samplerate` (only when `rate_hz` is set),
//! `iq_start` and `iq_stop`. The radio program owns the dial: a new
//! receiver-0 `dds` drops the queued samples and [`RETUNE_SETTLE`] of
//! samples after it, then reports them as one discontinuity at the read
//! that returns the first sample at the new centre (MAN-733 D8). A dropped
//! malformed receiver-0 IQ frame is a loss of unknown length, reported
//! through `take_unknown_gap` with the next samples delivered.
pub mod wire;

use crate::overflow::UnknownGapLatch;
use crate::stall::{
    NoUsableSamples, StallEpisode, UsableSampleBudget, NO_USABLE_SAMPLES_AFTER, SOFT_STALL_AFTER,
};
use crate::{InputHealthCounters, IqSource};
use anyhow::{bail, Context, Result};
use num_complex::Complex32;
use std::collections::VecDeque;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};
use wire::{Command, Frame, Notice};

/// The TCI server port ExpertSDR-era clients use (MAN-733, reviewer
/// question 3); AetherSDR documents 50001.
pub const DEFAULT_PORT: u16 = 40001;
/// The IQ rates manta can decode from a TCI server.
pub const TCI_IQ_RATES: [u32; 5] = [24_000, 48_000, 96_000, 192_000, 384_000];
/// Real frames are about 16 KiB; anything over this is a tungstenite
/// `Capacity` error, never a buffer.
const MAX_MESSAGE: usize = 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_millis(250);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a dropped source waits for the server to answer its close.
const CLOSE_DRAIN: Duration = Duration::from_secs(1);
/// How long after a dial turn samples are dropped, so none from the old
/// centre is labelled with the new one (MAN-733 A4).
pub const RETUNE_SETTLE: Duration = Duration::from_millis(100);
const MAX_CONSECUTIVE_TIMEOUTS: u32 = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TciConfig {
    pub host: String,
    pub port: u16,
    /// Ask the program for this IQ rate; `None` keeps the program's rate.
    pub rate_hz: Option<u32>,
}

impl TciConfig {
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port: DEFAULT_PORT,
            rate_hz: None,
        }
    }
}

/// What the source tells its owner while it runs.
#[derive(Debug, Clone, PartialEq)]
pub enum TciNotice {
    /// IQ arrives below 75% of the announced rate (once per connection).
    SlowIq {
        measured_sps: f64,
        declared_sps: f64,
    },
    /// The radio program moved its centre; spots follow it.
    CentreMoved { from_hz: u64, to_hz: u64 },
    /// The first frame of this connection manta could not read.
    MalformedFrame { reason: String },
}

struct Retune {
    target: u64,
    drop_left: usize,
}

pub struct TciIqSource {
    socket: WebSocket<TcpStream>,
    host: String,
    port: u16,
    rate: u32,
    rate_from_config: bool,
    centre: u64,
    protocol: Option<String>,
    device: Option<String>,
    pending: VecDeque<Complex32>,
    /// Inside `connect`: nobody has read the centre yet, so a `dds` there
    /// just sets it. After `connect` returns every move is a retune.
    connecting: bool,
    retune: Option<Retune>,
    dropped: u64,
    discontinuity: Option<u64>,
    /// Set by every dropped receiver-0 IQ frame. The socket is read only when
    /// `pending` is empty, so the next samples delivered follow the hole.
    unknown_gap: UnknownGapLatch,
    acquisition_offset: Duration,
    last_iq: Instant,
    first_iq: Option<Instant>,
    received_pairs: u64,
    rate_warned: bool,
    malformed_warned: bool,
    consecutive_timeouts: u32,
    stall: StallEpisode,
    budget: UsableSampleBudget,
    health: Arc<InputHealthCounters>,
    notice: Option<Box<dyn Fn(TciNotice) + Send>>,
}

/// The source's only writer: it takes a [`Command`], never free text.
fn send(socket: &mut WebSocket<TcpStream>, command: Command) -> Result<()> {
    socket
        .send(Message::Text(command.encode().into()))
        .context("send TCI command")
}

fn websocket_url(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("ws://[{host}]:{port}/")
    } else {
        format!("ws://{host}:{port}/")
    }
}

fn is_timeout(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Io(io) if matches!(
        io.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
    ))
}

fn settle_samples(rate: u32) -> usize {
    (u128::from(rate) * RETUNE_SETTLE.as_millis() / 1000) as usize
}

impl TciIqSource {
    /// Connect, read the opening state up to `ready;`, and start IQ
    /// (MAN-733 D5).
    pub fn connect(cfg: TciConfig) -> Result<Self> {
        let entered = Instant::now();
        let tcp = crate::kiwi::resolve_and_connect(&cfg.host, cfg.port, 0.0)?;
        tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let ws_cfg = tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let url = websocket_url(&cfg.host, cfg.port);
        let (mut socket, _) = tungstenite::client::client_with_config(url, tcp, Some(ws_cfg))
            .context("TCI WebSocket handshake")?;
        socket.get_ref().set_read_timeout(Some(READ_TIMEOUT))?;
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        let (host, port) = (cfg.host.clone(), cfg.port);
        let mut centre = None;
        let mut announced = None;
        let mut protocol = None;
        let mut device = None;
        'opening: loop {
            if Instant::now() >= deadline {
                bail!(
                    "TCI server {host}:{port} did not send ready; within {} s",
                    HANDSHAKE_TIMEOUT.as_secs()
                )
            }
            match socket.read() {
                Ok(Message::Text(text)) => {
                    for notice in wire::parse_text(&text) {
                        match notice {
                            Notice::Ready => break 'opening,
                            Notice::Dds {
                                receiver: wire::RECEIVER,
                                hz,
                            } => centre = Some(hz),
                            Notice::IqSampleRate(n) => announced = Some(n),
                            Notice::Protocol(p) => protocol = Some(p),
                            Notice::Device(d) => device = Some(d),
                            _ => {}
                        }
                    }
                }
                // Binary messages before ready; are not this connection's IQ.
                Ok(Message::Close(_)) => {
                    bail!("TCI server {host}:{port} closed the connection before ready;")
                }
                Ok(_) => {}
                Err(e) if is_timeout(&e) => {}
                Err(e) => return Err(e).context(format!("TCI server {host}:{port} read")),
            }
        }
        let Some(centre) = centre else {
            bail!(
                "TCI server {host}:{port} sent ready; without the receiver 0 centre (dds:0,<Hz>;)"
            )
        };
        let rate = match cfg.rate_hz {
            Some(r) => {
                send(&mut socket, Command::IqSampleRate(r))?;
                Some(r)
            }
            None => announced,
        };
        let acquisition_offset = entered.elapsed();
        send(&mut socket, Command::IqStart)?;
        // From here every error drops the source, and Drop sends iq_stop.
        let mut source = Self {
            socket,
            host,
            port,
            rate: rate.unwrap_or(0),
            rate_from_config: cfg.rate_hz.is_some(),
            centre,
            protocol,
            device,
            pending: VecDeque::new(),
            connecting: true,
            retune: None,
            dropped: 0,
            discontinuity: None,
            unknown_gap: UnknownGapLatch::default(),
            acquisition_offset,
            last_iq: Instant::now(),
            first_iq: None,
            received_pairs: 0,
            rate_warned: false,
            malformed_warned: false,
            consecutive_timeouts: 0,
            stall: StallEpisode::new(SOFT_STALL_AFTER),
            budget: UsableSampleBudget::new(NO_USABLE_SAMPLES_AFTER),
            health: Arc::new(InputHealthCounters::new()),
            notice: None,
        };
        while source.rate == 0 {
            if Instant::now() >= deadline {
                bail!(
                    "TCI server {}:{} announced no IQ sample rate and sent no IQ within {} s of iq_start; set rate_hz in [input]",
                    source.host,
                    source.port,
                    HANDSHAKE_TIMEOUT.as_secs()
                )
            }
            match source.socket.read() {
                Ok(msg) => source.handle(msg)?,
                Err(e) if is_timeout(&e) => {}
                Err(e) => return Err(e).context("TCI WebSocket read"),
            }
        }
        if !TCI_IQ_RATES.contains(&source.rate) {
            bail!(
                "TCI server {}:{} streams IQ at {} S/s, which manta cannot decode; choose 24000, 48000, 96000, 192000 or 384000 S/s in the radio program, or set rate_hz",
                source.host,
                source.port,
                source.rate
            )
        }
        source.connecting = false;
        Ok(source)
    }

    /// The server's `protocol:` announcement, as sent.
    pub fn protocol(&self) -> Option<&str> {
        self.protocol.as_deref()
    }
    /// The server's `device:` announcement, as sent.
    pub fn device(&self) -> Option<&str> {
        self.device.as_deref()
    }
    /// Whether this connection's rate came from `rate_hz`.
    pub fn rate_from_config(&self) -> bool {
        self.rate_from_config
    }
    pub fn with_notice(mut self, notice: Box<dyn Fn(TciNotice) + Send>) -> Self {
        self.notice = Some(notice);
        self
    }

    fn notify(&self, notice: TciNotice) {
        if let Some(cb) = &self.notice {
            cb(notice);
        }
    }

    fn rate_error(&self, other: u32) -> anyhow::Error {
        if self.rate_from_config {
            anyhow::anyhow!(
                "TCI {}:{} sends IQ at {other} S/s, not the {} S/s set by rate_hz",
                self.host,
                self.port,
                self.rate
            )
        } else {
            anyhow::anyhow!(
                "TCI {}:{} changed its IQ rate to {other} S/s; this run decodes {} S/s",
                self.host,
                self.port,
                self.rate
            )
        }
    }

    fn on_dds(&mut self, hz: u64) {
        let target = self.retune.as_ref().map_or(self.centre, |r| r.target);
        if hz == target {
            return;
        }
        if self.connecting && self.pending.is_empty() && self.retune.is_none() {
            // Inside connect: no caller has read the old centre yet.
            self.centre = hz;
            return;
        }
        self.dropped += self.pending.len() as u64;
        self.pending.clear();
        self.retune = Some(Retune {
            target: hz,
            drop_left: settle_samples(self.rate),
        });
    }

    fn accept_iq(&mut self, mut decoded: Vec<Complex32>) {
        self.first_iq.get_or_insert_with(Instant::now);
        self.received_pairs += decoded.len() as u64;
        self.last_iq = Instant::now();
        self.stall.note_delivery();
        if let Some(retune) = &mut self.retune {
            let take = retune.drop_left.min(decoded.len());
            decoded.drain(..take);
            retune.drop_left -= take;
            self.dropped += take as u64;
            if retune.drop_left == 0 {
                let target = retune.target;
                self.retune = None;
                let from = self.centre;
                self.centre = target;
                self.discontinuity = Some(self.discontinuity.unwrap_or(0) + self.dropped);
                self.dropped = 0;
                if from != target {
                    self.notify(TciNotice::CentreMoved {
                        from_hz: from,
                        to_hz: target,
                    });
                }
            }
        }
        if self.retune.is_none() {
            self.pending.extend(decoded);
        }
        if !self.rate_warned {
            if let Some(first) = self.first_iq {
                let elapsed = first.elapsed();
                if elapsed >= Duration::from_secs(10) {
                    let measured = self.received_pairs as f64 / elapsed.as_secs_f64();
                    if measured < f64::from(self.rate) * 0.75 {
                        self.notify(TciNotice::SlowIq {
                            measured_sps: measured,
                            declared_sps: f64::from(self.rate),
                        });
                    }
                    self.rate_warned = true;
                }
            }
        }
    }

    fn handle(&mut self, msg: Message) -> Result<()> {
        match msg {
            Message::Binary(bytes) => match wire::parse_binary(&bytes) {
                Frame::Iq {
                    sample_rate,
                    values,
                } => {
                    if sample_rate != 0 {
                        if self.rate == 0 {
                            self.rate = sample_rate;
                        } else if sample_rate != self.rate {
                            return Err(self.rate_error(sample_rate));
                        }
                    }
                    if self.rate == 0 {
                        // No rate known yet: this frame cannot be placed.
                        return Ok(());
                    }
                    let mut decoded = Vec::with_capacity(values.len() / 8);
                    wire::decode_iq(values, &mut decoded);
                    self.accept_iq(decoded);
                }
                Frame::Malformed(reason) => {
                    self.health.record_malformed();
                    // Every other reason is a receiver-0 IQ frame, whose
                    // samples are lost; a message shorter than the header
                    // cannot be shown to be IQ (D3).
                    if !matches!(reason, wire::MalformedReason::Short { .. }) {
                        self.unknown_gap.mark();
                    }
                    if !self.malformed_warned {
                        self.malformed_warned = true;
                        self.notify(TciNotice::MalformedFrame {
                            reason: reason.to_string(),
                        });
                    }
                }
                Frame::Ignored { .. } => {}
            },
            Message::Text(text) => {
                for notice in wire::parse_text(&text) {
                    match notice {
                        Notice::Dds {
                            receiver: wire::RECEIVER,
                            hz,
                        } => self.on_dds(hz),
                        Notice::IqSampleRate(n) => {
                            if self.rate == 0 {
                                self.rate = n;
                            } else if n != self.rate {
                                return Err(self.rate_error(n));
                            }
                        }
                        _ => {}
                    }
                }
            }
            Message::Close(_) => {
                bail!("TCI {}:{} closed the connection", self.host, self.port)
            }
            _ => {}
        }
        Ok(())
    }
}

impl IqSource for TciIqSource {
    fn sample_rate(&self) -> f64 {
        f64::from(self.rate)
    }
    fn center_freq_hz(&self) -> f64 {
        self.centre as f64
    }
    fn take_discontinuity(&mut self) -> Option<u64> {
        self.discontinuity.take()
    }
    fn take_unknown_gap(&mut self) -> bool {
        self.unknown_gap.take()
    }
    fn take_stalled(&mut self) -> bool {
        self.stall.take()
    }
    fn acquisition_start_offset(&self) -> Duration {
        self.acquisition_offset
    }
    fn health_counters(&self) -> Option<Arc<InputHealthCounters>> {
        Some(self.health.clone())
    }
    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.pending.len().min(buf.len());
            if n > 0 {
                for (slot, sample) in buf.iter_mut().zip(self.pending.drain(..n)) {
                    *slot = sample;
                }
                self.budget.note_delivery();
                return Ok(n);
            }
            if self
                .stall
                .due(self.last_iq, Instant::now(), Duration::from_secs(10))
            {
                self.stall.report();
                return Ok(0);
            }
            let before = Instant::now();
            match self.socket.read() {
                Ok(msg) => {
                    self.consecutive_timeouts = 0;
                    self.handle(msg)?;
                }
                // EINTR from a signal read nothing: not a lost connection.
                Err(tungstenite::Error::Io(e)) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    self.consecutive_timeouts += 1;
                    if self.consecutive_timeouts >= MAX_CONSECUTIVE_TIMEOUTS {
                        return Err(NoUsableSamples::new(format!(
                            "TCI {}:{} connection stalled: no data for {MAX_CONSECUTIVE_TIMEOUTS} consecutive read timeouts",
                            self.host, self.port
                        ))
                        .into());
                    }
                }
                Err(e) => {
                    return Err(e)
                        .context(format!("TCI {}:{} WebSocket read", self.host, self.port))
                }
            }
            if self.budget.spend(before.elapsed()) {
                return Err(NoUsableSamples::new(format!(
                    "TCI {}:{}: no IQ samples for {} s on an open connection; check that the radio program streams IQ over TCI",
                    self.host,
                    self.port,
                    self.budget.limit().as_secs()
                ))
                .into());
            }
        }
    }
}

impl Drop for TciIqSource {
    /// Stop the IQ stream and close, best effort (MAN-733 D12).
    ///
    /// After the close frame, discard what the server still sends until it
    /// hangs up (at most [`CLOSE_DRAIN`]). Closing a socket that still holds
    /// unread IQ resets the connection, and a Windows server then discards
    /// what it had received but not yet read, `iq_stop:0;` included
    /// (MAN-762). The drain reads the TCP stream, not the WebSocket, which
    /// may already have failed.
    fn drop(&mut self) {
        let _ = self
            .socket
            .get_ref()
            .set_write_timeout(Some(Duration::from_secs(1)));
        let _ = send(&mut self.socket, Command::IqStop);
        let _ = self.socket.close(None);
        let _ = self.socket.flush();
        let tcp = self.socket.get_mut();
        let _ = tcp.set_read_timeout(Some(Duration::from_millis(100)));
        let mut scratch = vec![0u8; 64 * 1024];
        let end = Instant::now() + CLOSE_DRAIN;
        while Instant::now() < end {
            match std::io::Read::read(tcp, &mut scratch) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests;
