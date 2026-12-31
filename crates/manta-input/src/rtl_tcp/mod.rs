//! rtl_tcp IQ input: an RTL-SDR dongle shared over TCP (MAN-732).
//!
//! The source connects, checks the server's 12-byte `RTL0` header, sends
//! direct sampling, sample rate, frequency and (when set) gain, discards
//! [`SETTLE`] of samples while the dongle takes the settings, and then
//! decodes the unsigned 8-bit I/Q stream. A dongle rate the channelizer
//! cannot take is resampled to the largest `375 × 2^k` below it
//! ([`crate::resample`]). rtl_tcp acknowledges nothing, so no setting can
//! be confirmed; the source reports the true RF frequency (`freq_hz`) and
//! tunes the dongle to `freq_hz + freq_offset_hz`.
pub mod wire;

pub use wire::DirectSampling;

use crate::resample::{channelizer_rate, ToChannelizerRate, TRUSTED_FRACTION};
use crate::stall::{
    NoUsableSamples, StallEpisode, UsableSampleBudget, NO_USABLE_SAMPLES_AFTER, SOFT_STALL_AFTER,
};
use crate::IqSource;
use anyhow::{anyhow, bail, Context, Result};
use num_complex::Complex32;
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};
use wire::{Command, Cu8Decoder, HEADER_LEN, MAGIC};

/// rtl_tcp's default port.
pub const DEFAULT_PORT: u16 = 1234;
/// The largest `gain_db` manta sends: the R820T and R828D top out at
/// 49.6 dB.
pub const MAX_GAIN_DB: f64 = 50.0;
/// The rates librtlsdr's `rtlsdr_set_sample_rate` takes, inclusive.
pub const RATE_RANGES: [(u32, u32); 2] = [(225_001, 300_000), (900_001, 3_200_000)];
/// How long after the last command the stream is discarded (D6, A2).
pub const SETTLE: Duration = Duration::from_millis(200);
const READ_TIMEOUT: Duration = Duration::from_millis(250);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const READ_CHUNK: usize = 128 * 1024;
/// The slow-IQ notice judges each window of this length (D10).
const RATE_WINDOW: Duration = Duration::from_secs(10);
/// Below this fraction of `rate_hz`, IQ arrives too slowly.
const SLOW_FRACTION: f64 = 0.75;
/// Consecutive empty read timeouts before the stream counts as stalled.
const MAX_TIMEOUTS: u32 = 40;

/// Checks an `[input]` `rate_hz` for `type = "rtl_tcp"`: a whole number in
/// one of [`RATE_RANGES`] with a small ratio to its channelizer rate.
/// Returns the rate manta decodes it at; the error is the operator-facing
/// config message.
pub fn check_rate(rate_hz: f64) -> Result<u32, String> {
    let in_range = rate_hz.fract() == 0.0
        && RATE_RANGES
            .iter()
            .any(|&(lo, hi)| rate_hz >= f64::from(lo) && rate_hz <= f64::from(hi));
    if !in_range {
        return Err(format!(
            "input.rate_hz must be a whole number from 225001 to 300000 or from 900001 to 3200000 when input.type = \"rtl_tcp\" (the rates an RTL2832U takes), got {rate_hz}"
        ));
    }
    let rate = rate_hz as u32;
    channelizer_rate(rate as usize)
        .map(|out| out as u32)
        .map_err(|e| {
            format!(
                "input.rate_hz {rate} has no small ratio to the {} S/s manta decodes it at; choose a round rate such as 240000, 1024000 or 2048000",
                e.out
            )
        })
}

/// How to reach and set up one rtl_tcp server.
#[derive(Debug, Clone)]
pub struct RtlTcpConfig {
    pub host: String,
    pub port: u16,
    /// The true RF centre frequency, Hz: what the source reports.
    pub freq_hz: u64,
    /// An upconverter's shift, Hz: the tuner is set to
    /// `freq_hz + freq_offset_hz`.
    pub freq_offset_hz: i64,
    /// The dongle's sample rate, S/s.
    pub rate_hz: u32,
    /// The tuner gain in tenths of a dB; `None` sends no gain command.
    pub gain_tenths_db: Option<u32>,
    pub direct_sampling: DirectSampling,
    /// How long the server has to send its header (a test knob).
    pub(crate) handshake_timeout: Duration,
    /// How long the stream is discarded after the commands (a test knob).
    pub(crate) settle: Duration,
}

impl RtlTcpConfig {
    pub fn new(host: impl Into<String>, freq_hz: u64, rate_hz: u32) -> Self {
        Self {
            host: host.into(),
            port: DEFAULT_PORT,
            freq_hz,
            freq_offset_hz: 0,
            rate_hz,
            gain_tenths_db: None,
            direct_sampling: DirectSampling::Off,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            settle: SETTLE,
        }
    }

    /// The frequency the tuner is set to, Hz.
    pub fn tuner_hz(&self) -> i64 {
        (self.freq_hz as i64).saturating_add(self.freq_offset_hz)
    }

    /// `host:port` for messages, bracketing an IPv6 literal and escaping
    /// any control character in the host, so a config value cannot drive
    /// the terminal.
    fn server(&self) -> String {
        let host: String = self
            .host
            .chars()
            .map(|c| {
                if c.is_control() {
                    c.escape_default().to_string()
                } else {
                    c.to_string()
                }
            })
            .collect();
        if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{}", self.port)
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// The commands every connection sends, in order (D5): direct
    /// sampling first, since the frequency acts on the DDC in that mode.
    fn commands(&self, tuner_hz: u32) -> Vec<Command> {
        let mut commands = vec![
            Command::DirectSampling(self.direct_sampling),
            Command::SampleRate(self.rate_hz),
            Command::Frequency(tuner_hz),
        ];
        if let Some(gain) = self.gain_tenths_db {
            commands.extend([Command::ManualGainMode, Command::TunerGain(gain)]);
        }
        commands
    }
}

/// What the source reports while it runs.
#[derive(Debug, Clone)]
pub enum RtlTcpNotice {
    /// IQ arrived below 75% of `rate_hz` over a 10 s window: the server is
    /// dropping samples, or the dongle did not take the rate.
    SlowIq {
        measured_sps: f64,
        declared_sps: f64,
    },
}

pub struct RtlTcpIqSource {
    tcp: TcpStream,
    cfg: RtlTcpConfig,
    server: String,
    tuner_type: u32,
    gain_count: u32,
    rate_out: usize,
    resampler: Option<ToChannelizerRate>,
    decoder: Cu8Decoder,
    buf: Vec<u8>,
    decoded: Vec<Complex32>,
    pending: VecDeque<Complex32>,
    acquisition_offset: Duration,
    last_iq: Instant,
    window_start: Option<Instant>,
    window_pairs: u64,
    rate_warned: bool,
    consecutive_timeouts: u32,
    stall: StallEpisode,
    budget: UsableSampleBudget,
    notice: Option<Box<dyn Fn(RtlTcpNotice) + Send>>,
}

/// Writes commands; the source's only writer, so nothing outside the
/// closed [`Command`] set reaches the server.
fn send(tcp: &mut TcpStream, commands: &[Command]) -> std::io::Result<()> {
    let bytes: Vec<u8> = commands.iter().flat_map(|c| c.encode()).collect();
    tcp.write_all(&bytes)?;
    tcp.flush()
}

fn is_timeout(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::TimedOut | ErrorKind::WouldBlock)
}

/// Reads the 12-byte header within `budget`, refusing a foreign service as
/// soon as its first four bytes arrive.
fn read_header(tcp: &mut TcpStream, server: &str, budget: Duration) -> Result<wire::Header> {
    let deadline = Instant::now() + budget;
    let mut header = [0u8; HEADER_LEN];
    let mut got = 0;
    let silent = |got: usize| {
        anyhow!(
            "rtl_tcp server {server} sent {got} of the {HEADER_LEN} header bytes within {} s; rtl_tcp serves one client at a time, so another client may be connected, or the service on this port is not rtl_tcp",
            budget.as_secs_f64()
        )
    };
    while got < HEADER_LEN {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(silent(got));
        }
        tcp.set_read_timeout(Some(left))?;
        match tcp.read(&mut header[got..]) {
            Ok(0) => bail!(
                "rtl_tcp server {server} closed the connection after {got} of the {HEADER_LEN} header bytes"
            ),
            Ok(n) => got += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if is_timeout(e.kind()) => return Err(silent(got)),
            Err(e) => {
                return Err(e).with_context(|| format!("rtl_tcp server {server}: read header"))
            }
        }
        if got >= MAGIC.len() && header[..MAGIC.len()] != MAGIC {
            break;
        }
    }
    let mut first = [0u8; MAGIC.len()];
    first.copy_from_slice(&header[..MAGIC.len()]);
    if first != MAGIC {
        let e = wire::NotRtlTcp { first };
        bail!("rtl_tcp server {server} is not an rtl_tcp server: {e}; check host and port");
    }
    Ok(wire::parse_header(&header).expect("magic checked above"))
}

impl RtlTcpIqSource {
    pub fn connect(cfg: RtlTcpConfig) -> Result<Self> {
        let entered = Instant::now();
        let server = cfg.server();
        let tuner_hz = u32::try_from(cfg.tuner_hz())
            .ok()
            .filter(|&hz| hz > 0)
            .ok_or_else(|| {
                anyhow!(
                    "rtl_tcp tuner frequency {} Hz (freq_hz {} + freq_offset_hz {}) is outside 1 to {} Hz",
                    cfg.tuner_hz(),
                    cfg.freq_hz,
                    cfg.freq_offset_hz,
                    u32::MAX
                )
            })?;
        let rate_in = cfg.rate_hz as usize;
        let rate_out = channelizer_rate(rate_in).map_err(|e| anyhow!("rtl_tcp rate_hz: {e}"))?;
        let resampler = ToChannelizerRate::new(rate_in, rate_out).context("rtl_tcp resampler")?;
        let mut tcp = crate::kiwi::resolve_and_connect(&cfg.host, cfg.port, cfg.freq_hz as f64)?;
        // The 5-byte commands go out at once, not held for coalescing.
        tcp.set_nodelay(true).ok();
        let header = read_header(&mut tcp, &server, cfg.handshake_timeout)?;
        send(&mut tcp, &cfg.commands(tuner_hz))
            .with_context(|| format!("rtl_tcp server {server}: send commands"))?;
        // D6: everything the server streams until SETTLE after the last
        // command is discarded, I/Q pairing kept; the acquisition starts
        // after the last discarding read.
        let mut decoder = Cu8Decoder::default();
        let mut buf = vec![0u8; READ_CHUNK];
        let settle_end = Instant::now() + cfg.settle;
        loop {
            let left = settle_end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            tcp.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
            match tcp.read(&mut buf) {
                Ok(0) => bail!("rtl_tcp {server} closed the connection"),
                Ok(n) => decoder.discard(n),
                Err(e) if e.kind() == ErrorKind::Interrupted || is_timeout(e.kind()) => {}
                Err(e) => return Err(e).with_context(|| format!("rtl_tcp {server} read")),
            }
        }
        let acquisition_offset = entered.elapsed();
        tcp.set_read_timeout(Some(READ_TIMEOUT))?;
        Ok(Self {
            tcp,
            cfg,
            server,
            tuner_type: header.tuner_type,
            gain_count: header.gain_count,
            rate_out,
            resampler,
            decoder,
            buf,
            decoded: Vec::new(),
            pending: VecDeque::new(),
            acquisition_offset,
            last_iq: Instant::now(),
            window_start: None,
            window_pairs: 0,
            rate_warned: false,
            consecutive_timeouts: 0,
            stall: StallEpisode::new(SOFT_STALL_AFTER),
            budget: UsableSampleBudget::new(NO_USABLE_SAMPLES_AFTER),
            notice: None,
        })
    }

    pub fn with_notice(mut self, notice: Box<dyn Fn(RtlTcpNotice) + Send>) -> Self {
        self.notice = Some(notice);
        self
    }
    /// librtlsdr's tuner number from the header.
    pub fn tuner_type(&self) -> u32 {
        self.tuner_type
    }
    /// The tuner's name, `None` for a number outside 1 to 6.
    pub fn tuner_name(&self) -> Option<&'static str> {
        wire::tuner_name(self.tuner_type)
    }
    /// The tuner's gain-step count from the header.
    pub fn gain_count(&self) -> u32 {
        self.gain_count
    }
    /// The dongle's rate, before any resampling.
    pub fn device_rate_hz(&self) -> u32 {
        self.cfg.rate_hz
    }
    pub fn config(&self) -> &RtlTcpConfig {
        &self.cfg
    }

    /// Decodes `n` received bytes and queues the samples.
    fn accept(&mut self, n: usize) -> Result<()> {
        self.decoded.clear();
        self.decoder.decode(&self.buf[..n], &mut self.decoded);
        if self.decoded.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        self.window_start.get_or_insert(now);
        self.window_pairs += self.decoded.len() as u64;
        self.last_iq = now;
        self.stall.note_delivery();
        match &mut self.resampler {
            Some(r) => r.push(&self.decoded, &mut self.pending)?,
            None => self.pending.extend(self.decoded.drain(..)),
        }
        self.check_rate(now);
        Ok(())
    }

    /// D10: at the end of each 10 s window, device-rate pairs below 75% of
    /// `rate_hz` raise the notice, at most once per connection.
    fn check_rate(&mut self, now: Instant) {
        if self.rate_warned {
            return;
        }
        let Some(start) = self.window_start else {
            return;
        };
        let elapsed = now.duration_since(start);
        if elapsed < RATE_WINDOW {
            return;
        }
        let measured = self.window_pairs as f64 / elapsed.as_secs_f64();
        let declared = f64::from(self.cfg.rate_hz);
        if measured < declared * SLOW_FRACTION {
            self.rate_warned = true;
            if let Some(cb) = &self.notice {
                cb(RtlTcpNotice::SlowIq {
                    measured_sps: measured,
                    declared_sps: declared,
                });
            }
        }
        self.window_start = Some(now);
        self.window_pairs = 0;
    }
}

impl IqSource for RtlTcpIqSource {
    fn sample_rate(&self) -> f64 {
        self.rate_out as f64
    }
    /// The true RF frequency, not the tuner's.
    fn center_freq_hz(&self) -> f64 {
        self.cfg.freq_hz as f64
    }
    /// The dongle's own rate, so a reopen at another rate ends the run.
    fn device_sample_rate_hz(&self) -> Option<f64> {
        Some(f64::from(self.cfg.rate_hz))
    }
    /// Clipped to the trusted band when resampling.
    fn rf_passband_hz(&self) -> (f64, f64) {
        self.trusted_band_hz().unwrap_or_else(|| {
            let half = self.rate_out as f64 / 2.0;
            (-half, half)
        })
    }
    fn trusted_band_hz(&self) -> Option<(f64, f64)> {
        self.resampler.as_ref().map(|_| {
            let edge = TRUSTED_FRACTION * self.rate_out as f64;
            (-edge, edge)
        })
    }
    fn acquisition_start_offset(&self) -> Duration {
        self.acquisition_offset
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
                for (slot, sample) in buf.iter_mut().zip(self.pending.drain(..n)) {
                    *slot = sample;
                }
                self.budget.note_delivery();
                return Ok(n);
            }
            let hard = READ_TIMEOUT * MAX_TIMEOUTS;
            if self.stall.due(self.last_iq, Instant::now(), hard) {
                self.stall.report();
                return Ok(0);
            }
            let before = Instant::now();
            match self.tcp.read(&mut self.buf) {
                Ok(0) => bail!("rtl_tcp {} closed the connection", self.server),
                Ok(n) => {
                    self.consecutive_timeouts = 0;
                    self.accept(n)?;
                }
                // EINTR from a signal read nothing: not a lost connection.
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if is_timeout(e.kind()) => {
                    self.consecutive_timeouts += 1;
                    if self.consecutive_timeouts >= MAX_TIMEOUTS {
                        return Err(NoUsableSamples::new(format!(
                            "rtl_tcp {} connection stalled: no data for {MAX_TIMEOUTS} consecutive read timeouts",
                            self.server
                        ))
                        .into());
                    }
                }
                Err(e) => return Err(e).with_context(|| format!("rtl_tcp {} read", self.server)),
            }
            if self.budget.spend(before.elapsed()) {
                return Err(NoUsableSamples::new(format!(
                    "rtl_tcp {}: no usable IQ samples",
                    self.server
                ))
                .into());
            }
        }
    }
}

#[cfg(test)]
mod tests;
