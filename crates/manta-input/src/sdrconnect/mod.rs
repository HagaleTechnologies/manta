//! SDRconnect headless WebSocket IQ input (API 1.0.4).
pub mod wire;

use crate::stall::{
    NoUsableSamples, StallEpisode, UsableSampleBudget, NO_USABLE_SAMPLES_AFTER, SOFT_STALL_AFTER,
};
use crate::{InputHealthCounters, IqSource};
use anyhow::{anyhow, bail, Context, Result};
use num_complex::Complex32;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use std::collections::{HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc::{SyncSender, TrySendError},
    Arc,
};
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

pub const DEFAULT_PORT: u16 = 5454;
const MAX_MESSAGE: usize = 8 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_millis(250);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct SdrconnectConfig {
    pub host: String,
    pub port: u16,
    pub center_freq_hz: u64,
    pub lna_state: Option<u32>,
    pub settings_tx: Option<SyncSender<(u64, ReportedSettings)>>,
    pub settings_generation: Arc<AtomicU64>,
}
impl SdrconnectConfig {
    pub fn new(host: impl Into<String>, center_freq_hz: u64) -> Self {
        Self {
            host: host.into(),
            port: DEFAULT_PORT,
            center_freq_hz,
            lna_state: None,
            settings_tx: None,
            settings_generation: Arc::new(AtomicU64::new(0)),
        }
    }
}
#[derive(Debug, Clone)]
pub struct ReportedSettings {
    pub lna_state: Option<u32>,
}
#[derive(Debug, Clone)]
pub enum SdrconnectNotice {
    SlowIq {
        measured_sps: f64,
        declared_sps: f64,
    },
    LnaStateChanged {
        reported: u32,
        configured: Option<u32>,
    },
}

pub struct SdrconnectIqSource {
    socket: WebSocket<std::net::TcpStream>,
    cfg: SdrconnectConfig,
    generation: u64,
    rate_in: usize,
    rate_out: usize,
    resampler: Option<Fft<f32>>,
    raw: Vec<f32>,
    pending: VecDeque<Complex32>,
    trim: usize,
    api_version: Option<String>,
    lna_state: Option<u32>,
    lna_range: Option<(u32, u32)>,
    /// The latest report the full settings queue had no room for; sent
    /// again on the next read, so the last reported value is never lost.
    unsent: Option<ReportedSettings>,
    acquisition_offset: Duration,
    last_iq: Instant,
    first_iq: Option<Instant>,
    received_pairs: u64,
    rate_warned: bool,
    consecutive_timeouts: u32,
    stall: StallEpisode,
    budget: UsableSampleBudget,
    health: Arc<InputHealthCounters>,
    notice: Option<Box<dyn Fn(SdrconnectNotice) + Send>>,
}

fn send(socket: &mut WebSocket<std::net::TcpStream>, text: String) -> Result<()> {
    socket
        .send(Message::Text(text.into()))
        .context("send SDRconnect command")
}
fn websocket_url(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("ws://[{host}]:{port}/")
    } else {
        format!("ws://{host}:{port}/")
    }
}
/// Whether a primary-device event updates the property cache. While a
/// response for `fresh` is awaited, pushes for that property are ignored,
/// so a queued pre-tune notification cannot stand in for the response.
fn caches(e: &wire::Envelope, fresh: Option<&str>) -> bool {
    match e.event_type.as_str() {
        "get_property_response" => true,
        "property_changed" => fresh != Some(e.property.as_str()),
        _ => false,
    }
}
fn receive_property(
    socket: &mut WebSocket<std::net::TcpStream>,
    properties: &mut HashMap<String, String>,
    name: &str,
    deadline: Instant,
) -> Result<String> {
    receive_property_from(socket, properties, name, deadline, None)
}
/// Like `receive_property`, but the cached value and every `property_changed`
/// push for `name` are ignored: only a primary `get_property_response` for
/// `name` answers it. Call it only when no earlier request for `name` is
/// outstanding on this socket, so the response answers this request.
fn receive_fresh_property(
    socket: &mut WebSocket<std::net::TcpStream>,
    properties: &mut HashMap<String, String>,
    name: &str,
    deadline: Instant,
) -> Result<String> {
    properties.remove(name);
    receive_property_from(socket, properties, name, deadline, Some(name))
}
fn receive_property_from(
    socket: &mut WebSocket<std::net::TcpStream>,
    properties: &mut HashMap<String, String>,
    name: &str,
    deadline: Instant,
    fresh: Option<&str>,
) -> Result<String> {
    send(socket, wire::get_property(name))?;
    let mut next_query = Instant::now() + Duration::from_secs(1);
    loop {
        if let Some(value) = properties.get(name) {
            return Ok(value.clone());
        }
        if Instant::now() >= deadline {
            bail!("SDRconnect did not answer get_property {name} within 10 s")
        }
        match socket.read() {
            Ok(Message::Text(t)) => {
                let e = wire::parse_text(&t)?;
                if e.event_type == "auth_request" {
                    bail!("SDRconnect asks for authentication; manta's sdrconnect input supports only a plain ws:// server without TLS or a password")
                }
                if wire::is_primary(&e) && caches(&e, fresh) {
                    properties.insert(e.property, e.value);
                }
            }
            Ok(Message::Close(_)) => bail!("SDRconnect closed during handshake"),
            Ok(_) => {}
            // A signal (manta's own SIGINT or SIGHUP) interrupts the timed
            // read with EINTR; nothing was read, so it is not a failure.
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e).context("SDRconnect handshake read"),
        }
        if Instant::now() >= next_query {
            send(socket, wire::get_property(name))?;
            next_query = Instant::now() + Duration::from_secs(1);
        }
    }
}
fn optional_property(
    socket: &mut WebSocket<std::net::TcpStream>,
    properties: &mut HashMap<String, String>,
    name: &str,
    deadline: Instant,
) -> Result<Option<String>> {
    optional_property_from(socket, properties, name, deadline, None)
}
/// Like `optional_property`, with the answer rules of
/// `receive_fresh_property`.
fn optional_fresh_property(
    socket: &mut WebSocket<std::net::TcpStream>,
    properties: &mut HashMap<String, String>,
    name: &str,
    deadline: Instant,
) -> Result<Option<String>> {
    properties.remove(name);
    optional_property_from(socket, properties, name, deadline, Some(name))
}
fn optional_property_from(
    socket: &mut WebSocket<std::net::TcpStream>,
    properties: &mut HashMap<String, String>,
    name: &str,
    deadline: Instant,
    fresh: Option<&str>,
) -> Result<Option<String>> {
    send(socket, wire::get_property(name))?;
    let until = (Instant::now() + Duration::from_millis(500)).min(deadline);
    while Instant::now() < until {
        if let Some(value) = properties.get(name) {
            return Ok(Some(value.clone()));
        }
        match socket.read() {
            Ok(Message::Text(t)) => {
                let e = wire::parse_text(&t)?;
                if e.event_type == "auth_request" {
                    bail!("SDRconnect asks for authentication; plain ws:// only")
                }
                if wire::is_primary(&e) && caches(&e, fresh) {
                    properties.insert(e.property, e.value);
                }
            }
            Ok(Message::Close(_)) => bail!("SDRconnect closed during handshake"),
            Ok(_) => {}
            // A signal (manta's own SIGINT or SIGHUP) interrupts the timed
            // read with EINTR; nothing was read, so it is not a failure.
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e).context("SDRconnect handshake read"),
        }
    }
    Ok(properties.get(name).cloned())
}
fn set_and_confirm(
    socket: &mut WebSocket<std::net::TcpStream>,
    properties: &mut HashMap<String, String>,
    name: &str,
    wanted: &str,
    deadline: Instant,
) -> Result<()> {
    properties.remove(name);
    send(socket, wire::set_property(name, wanted))?;
    let mut last_reported = None;
    loop {
        let got = match receive_property(socket, properties, name, deadline) {
            Ok(got) => got,
            Err(e) if Instant::now() >= deadline && last_reported.is_some() => {
                bail!(
                    "SDRconnect still reports {name} {} 10 s after manta set {wanted}: {e}",
                    last_reported.unwrap()
                )
            }
            Err(e) => return Err(e),
        };
        if got == wanted {
            return Ok(());
        }
        last_reported = Some(got.clone());
        properties.remove(name);
        if Instant::now() >= deadline {
            bail!("SDRconnect still reports {name} {got} 10 s after manta set {wanted}")
        }
        std::thread::sleep(
            Duration::from_secs(1).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}
fn parse_rate(text: &str) -> Result<usize> {
    let rate: f64 = text.parse().context("SDRconnect device_sample_rate")?;
    if !rate.is_finite() || rate < 0.0 {
        bail!("invalid SDRconnect device_sample_rate {text}")
    }
    Ok(rate.round() as usize)
}
fn output_rate(rate: usize) -> Result<usize> {
    if !(8_000..=20_000_000).contains(&rate) {
        bail!("SDRconnect reports an implausible sample rate of {rate} Hz")
    }
    let mut out = 375usize;
    while out.saturating_mul(2) <= rate {
        out *= 2;
    }
    let gcd = |mut a: usize, mut b: usize| {
        while b != 0 {
            (a, b) = (b, a % b)
        }
        a
    };
    if rate / gcd(rate, out) > 16_384 {
        bail!("SDRconnect reports a sample rate of {rate} Hz, which has no small ratio to {out} Hz; set a round sample rate in SDRconnect")
    }
    Ok(out)
}
impl SdrconnectIqSource {
    pub fn connect(cfg: SdrconnectConfig) -> Result<Self> {
        let entered = Instant::now();
        let tcp = crate::kiwi::resolve_and_connect(&cfg.host, cfg.port, cfg.center_freq_hz as f64)?;
        tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let url = websocket_url(&cfg.host, cfg.port);
        let ws_cfg = tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (mut socket, _) = tungstenite::client::client_with_config(url, tcp, Some(ws_cfg))
            .context("SDRconnect WebSocket handshake")?;
        socket.get_ref().set_read_timeout(Some(READ_TIMEOUT))?;
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        let mut props = HashMap::new();
        // The version is informative and may be missing on older servers.
        send(&mut socket, wire::get_property("api_version"))?;
        let control = receive_property(&mut socket, &mut props, "can_control", deadline)?;
        if control == "false" {
            bail!("SDRconnect {}:{} reports can_control = false: another client controls the radio, so manta cannot tune it",cfg.host,cfg.port)
        }
        let started = receive_property(&mut socket, &mut props, "started", deadline)?;
        let rate_text = receive_property(&mut socket, &mut props, "device_sample_rate", deadline)?;
        // The first reported rate is checked here, before manta tunes the
        // radio; a rate pushed later in the handshake is checked below,
        // after the tune, when the resampler is built from it.
        output_rate(parse_rate(&rate_text)?)?;
        set_and_confirm(
            &mut socket,
            &mut props,
            "device_center_frequency",
            &cfg.center_freq_hz.to_string(),
            deadline,
        )
        .with_context(|| {
            format!(
                "SDRconnect {}:{} still reports device_center_frequency after manta set {} Hz",
                cfg.host, cfg.port, cfg.center_freq_hz
            )
        })?;
        // LNA bounds depend on the destination band. Only the replies to
        // requests sent after the tune count; queued pushes are ignored.
        let lna_range = if cfg.lna_state.is_some() {
            let lo = receive_fresh_property(&mut socket, &mut props, "lna_state_min", deadline)?
                .parse()?;
            let hi = receive_fresh_property(&mut socket, &mut props, "lna_state_max", deadline)?
                .parse()?;
            Some((lo, hi))
        } else {
            let lo = optional_fresh_property(&mut socket, &mut props, "lna_state_min", deadline)?
                .and_then(|s| s.parse().ok());
            let hi = optional_fresh_property(&mut socket, &mut props, "lna_state_max", deadline)?
                .and_then(|s| s.parse().ok());
            lo.zip(hi)
        };
        let lna_state = if let Some(wanted) = cfg.lna_state {
            let (lo, hi) = lna_range.unwrap();
            if wanted < lo || wanted > hi {
                bail!("lna_state {wanted} is outside the range SDRconnect reports for this radio ({lo} to {hi})")
            }
            set_and_confirm(
                &mut socket,
                &mut props,
                "lna_state",
                &wanted.to_string(),
                deadline,
            )?;
            Some(wanted)
        } else {
            optional_property(&mut socket, &mut props, "lna_state", deadline)?
                .and_then(|s| s.parse().ok())
        };
        if started == "false" {
            props.remove("started");
            send(
                &mut socket,
                wire::stream_enable("device_stream_enable", true),
            )?;
            loop {
                if receive_property(&mut socket, &mut props, "started", deadline)? == "true" {
                    break;
                }
                props.remove("started");
            }
        }
        // D3: a device_sample_rate push during the handshake replaces the
        // value read above, so the resampler is built from the last one.
        let rate_in = parse_rate(props.get("device_sample_rate").unwrap_or(&rate_text))?;
        let rate_out = output_rate(rate_in)?;
        let resampler = if rate_in == rate_out {
            None
        } else {
            Some(
                Fft::<f32>::new(rate_in, rate_out, 16_384, 2, FixedSync::Input)
                    .map_err(|e| anyhow!("SDRconnect resampler: {e}"))?,
            )
        };
        let trim = resampler.as_ref().map_or(0, |r| r.output_delay());
        let acquisition_offset = entered.elapsed();
        send(&mut socket, wire::stream_enable("iq_stream_enable", true))?;
        let generation = cfg.settings_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let mut source = Self {
            socket,
            cfg,
            generation,
            rate_in,
            rate_out,
            resampler,
            raw: vec![],
            pending: VecDeque::new(),
            trim,
            api_version: props.get("api_version").cloned(),
            lna_state,
            lna_range,
            unsent: None,
            acquisition_offset,
            last_iq: Instant::now(),
            first_iq: None,
            received_pairs: 0,
            rate_warned: false,
            consecutive_timeouts: 0,
            stall: StallEpisode::new(SOFT_STALL_AFTER),
            budget: UsableSampleBudget::new(NO_USABLE_SAMPLES_AFTER),
            health: Arc::new(InputHealthCounters::new()),
            notice: None,
        };
        source.report(ReportedSettings { lna_state });
        Ok(source)
    }
    /// Publishes `settings` for this connection's generation. When the
    /// queue is full the report is kept and sent again on the next read,
    /// replacing any older report still waiting, so the latest value
    /// reaches the status page.
    fn report(&mut self, settings: ReportedSettings) {
        let Some(tx) = &self.cfg.settings_tx else {
            return;
        };
        self.unsent = match tx.try_send((self.generation, settings)) {
            Err(TrySendError::Full((_, settings))) => Some(settings),
            Ok(()) | Err(TrySendError::Disconnected(_)) => None,
        };
    }
    fn flush_settings(&mut self) {
        if let Some(settings) = self.unsent.take() {
            self.report(settings);
        }
    }
    pub fn api_version(&self) -> Option<&str> {
        self.api_version.as_deref()
    }
    pub fn server_rate_hz(&self) -> usize {
        self.rate_in
    }
    pub fn lna_state(&self) -> Option<u32> {
        self.lna_state
    }
    pub fn lna_range(&self) -> Option<(u32, u32)> {
        self.lna_range
    }
    pub fn with_notice(mut self, notice: Box<dyn Fn(SdrconnectNotice) + Send>) -> Self {
        self.notice = Some(notice);
        self
    }
    fn handle(&mut self, msg: Message) -> Result<()> {
        match msg {
            Message::Binary(bytes) => match wire::parse_binary(&bytes) {
                wire::Binary::PrimaryIq(payload) => {
                    let mut decoded = Vec::with_capacity(payload.len() / 4);
                    wire::decode_iq(payload, &mut decoded);
                    self.first_iq.get_or_insert_with(Instant::now);
                    self.received_pairs += decoded.len() as u64;
                    self.last_iq = Instant::now();
                    self.stall.note_delivery();
                    if self.resampler.is_some() {
                        for sample in decoded {
                            self.raw.extend([sample.re, sample.im]);
                        }
                        self.drain_resampler()?;
                    } else {
                        self.pending.extend(decoded);
                    }
                    if !self.rate_warned {
                        if let Some(first) = self.first_iq {
                            let elapsed = first.elapsed();
                            if elapsed >= Duration::from_secs(10) {
                                let measured = self.received_pairs as f64 / elapsed.as_secs_f64();
                                if measured < self.rate_in as f64 * 0.75 {
                                    if let Some(cb) = &self.notice {
                                        cb(SdrconnectNotice::SlowIq {
                                            measured_sps: measured,
                                            declared_sps: self.rate_in as f64,
                                        });
                                    }
                                }
                                self.rate_warned = true;
                            }
                        }
                    }
                }
                wire::Binary::Malformed => self.health.record_malformed(),
                wire::Binary::Ignored(_) => {}
            },
            Message::Text(text) => {
                let e = wire::parse_text(&text)?;
                if e.event_type == "auth_request" {
                    bail!("SDRconnect asks for authentication; plain ws:// only")
                }
                if !wire::is_primary(&e)
                    || !matches!(
                        e.event_type.as_str(),
                        "property_changed" | "get_property_response"
                    )
                {
                    return Ok(());
                }
                match e.property.as_str() {
                    "device_center_frequency" if e.value != self.cfg.center_freq_hz.to_string() => {
                        bail!("SDRconnect retuned to {} Hz", e.value)
                    }
                    "device_sample_rate"
                        if e.value.parse::<f64>().ok().map(|x| x.round() as usize)
                            != Some(self.rate_in) =>
                    {
                        bail!("SDRconnect sample rate changed to {} Hz", e.value)
                    }
                    "lna_state" => {
                        if let Ok(n) = e.value.parse::<u32>() {
                            if self.lna_state != Some(n) {
                                self.lna_state = Some(n);
                                self.report(ReportedSettings { lna_state: Some(n) });
                                if let Some(cb) = &self.notice {
                                    cb(SdrconnectNotice::LnaStateChanged {
                                        reported: n,
                                        configured: self.cfg.lna_state,
                                    });
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Message::Close(_) => bail!("SDRconnect closed the connection"),
            _ => {}
        }
        Ok(())
    }
    fn drain_resampler(&mut self) -> Result<()> {
        let Some(r) = &mut self.resampler else {
            return Ok(());
        };
        loop {
            let need = r.input_frames_next();
            if self.raw.len() < need * 2 {
                break;
            }
            let frames = r.output_frames_next();
            let mut output = vec![0f32; frames * 2];
            let input = InterleavedSlice::new(&self.raw[..need * 2], 2, need)
                .map_err(|e| anyhow!("resampler input: {e}"))?;
            let mut target = InterleavedSlice::new_mut(&mut output, 2, frames)
                .map_err(|e| anyhow!("resampler output: {e}"))?;
            let (used, produced) = r
                .process_into_buffer(&input, &mut target, None)
                .map_err(|e| anyhow!("resampler: {e}"))?;
            self.raw.drain(..used * 2);
            for i in 0..produced {
                if self.trim > 0 {
                    self.trim -= 1;
                } else {
                    self.pending
                        .push_back(Complex32::new(output[2 * i], output[2 * i + 1]));
                }
            }
        }
        Ok(())
    }
}
impl IqSource for SdrconnectIqSource {
    fn sample_rate(&self) -> f64 {
        self.rate_out as f64
    }
    fn center_freq_hz(&self) -> f64 {
        self.cfg.center_freq_hz as f64
    }
    /// The server's own rate, so a reopen at another server rate that
    /// resamples to the same output rate still ends the run (D6).
    fn device_sample_rate_hz(&self) -> Option<f64> {
        Some(self.rate_in as f64)
    }
    /// Clipped to the trusted band when resampling, as the trait asks of a
    /// source whose trusted band is narrower than its Nyquist span.
    fn rf_passband_hz(&self) -> (f64, f64) {
        self.trusted_band_hz().unwrap_or_else(|| {
            let half = self.rate_out as f64 / 2.0;
            (-half, half)
        })
    }
    fn trusted_band_hz(&self) -> Option<(f64, f64)> {
        if self.rate_in == self.rate_out {
            None
        } else {
            let edge = 0.4526 * self.rate_out as f64;
            Some((-edge, edge))
        }
    }
    fn acquisition_start_offset(&self) -> Duration {
        self.acquisition_offset
    }
    fn health_counters(&self) -> Option<Arc<InputHealthCounters>> {
        Some(self.health.clone())
    }
    fn take_stalled(&mut self) -> bool {
        self.stall.take()
    }
    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.pending.len().min(buf.len());
            if n > 0 {
                for slot in buf.iter_mut().take(n) {
                    *slot = self.pending.pop_front().unwrap();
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
            self.flush_settings();
            let before = Instant::now();
            match self.socket.read() {
                Ok(msg) => {
                    self.consecutive_timeouts = 0;
                    self.handle(msg)?;
                }
                // EINTR from a signal (the stop request's SIGINT among them)
                // read nothing: not a lost connection, and not a timeout.
                Err(tungstenite::Error::Io(e)) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    self.consecutive_timeouts += 1;
                    if self.consecutive_timeouts >= 40 {
                        return Err(NoUsableSamples::new(
                                "SDRconnect connection stalled: no data for 40 consecutive read timeouts",
                            ).into());
                    }
                }
                Err(e) => return Err(e).context("SDRconnect WebSocket read"),
            }
            if self.budget.spend(before.elapsed()) {
                return Err(NoUsableSamples::new("SDRconnect: no usable IQ samples").into());
            }
        }
    }
}

#[cfg(test)]
mod tests;
