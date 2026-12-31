//! MAN-732: a fake rtl_tcp server for the CLI acceptance tests. Included by
//! `#[path]` from `rtl_tcp_input.rs` only, so no other test target binds it.
//!
//! It follows the protocol the ticket states (a 12-byte `RTL0` header, then
//! 5-byte commands from the client and unsigned 8-bit I/Q pairs from the
//! server); it shares no code with rtl_tcp.
#![allow(dead_code)]
use num_complex::Complex32;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Complex samples per write: 8,192 bytes.
const CHUNK: usize = 4096;
/// The filler a real server streams before it is configured.
const FILLER: [u8; 2] = [200, 55];

/// `RTL0`, then the tuner type and the gain count as big-endian u32.
pub fn header(tuner: u32, gain_count: u32) -> [u8; 12] {
    let mut h = [0u8; 12];
    h[..4].copy_from_slice(b"RTL0");
    h[4..8].copy_from_slice(&tuner.to_be_bytes());
    h[8..].copy_from_slice(&gain_count.to_be_bytes());
    h
}

/// One 5-byte command: the opcode, then a big-endian u32.
pub fn command(opcode: u8, value: u32) -> Vec<u8> {
    let mut c = vec![opcode];
    c.extend_from_slice(&value.to_be_bytes());
    c
}

/// Unsigned 8-bit I/Q: `round(x * scale + 127.5)` clamped to 0..=255, with
/// `scale` chosen so the largest component is 100 LSB from the middle.
pub fn to_u8(samples: &[Complex32]) -> Vec<u8> {
    let peak = samples
        .iter()
        .flat_map(|s| [s.re.abs(), s.im.abs()])
        .fold(0f32, f32::max);
    let scale = if peak > 0.0 { 100.0 / peak } else { 0.0 };
    samples
        .iter()
        .flat_map(|s| [s.re, s.im])
        .map(|x| (x * scale + 127.5).round().clamp(0.0, 255.0) as u8)
        .collect()
}

pub struct Script {
    /// Complex samples at `rate`; when empty, `silence_s` of silence.
    pub samples: Vec<Complex32>,
    pub silence_s: f64,
    pub rate: u32,
    /// Times real time.
    pub speed: f64,
    /// Command bytes to read before the samples start; filler until then.
    pub expected_commands: usize,
    pub header: [u8; 12],
    /// Session 0 streams 2 s after it is configured, then closes; the
    /// server accepts and drops connections for 3 s; session 1 serves.
    #[cfg(unix)]
    pub restart: bool,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            samples: Vec::new(),
            silence_s: 0.0,
            rate: 240_000,
            speed: 1.0,
            expected_commands: 25,
            header: header(5, 29),
            #[cfg(unix)]
            restart: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Session {
    pub accepted_at: Option<Instant>,
    /// Every byte the client sent, in order.
    pub commands: Vec<u8>,
    /// When the `expected_commands`th byte arrived.
    pub configured_at: Option<Instant>,
}

pub struct FakeRtlTcp {
    pub port: u16,
    pub sessions: Arc<Mutex<Vec<Session>>>,
    /// When session 0 closed, in restart mode.
    pub closed_at: Arc<Mutex<Option<Instant>>>,
    /// Every byte received in foreign mode.
    pub received: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

fn sleep_until(due: Instant) {
    let now = Instant::now();
    if due > now {
        std::thread::sleep(due - now);
    }
}

/// Accept one connection, or `None` once `stop` is set.
fn accept(listener: &TcpListener, stop: &AtomicBool) -> Option<TcpStream> {
    loop {
        match listener.accept() {
            Ok((tcp, _)) => {
                tcp.set_nonblocking(false).unwrap();
                return Some(tcp);
            }
            Err(_) if stop.load(Ordering::Relaxed) => return None,
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Records every byte the client sends into session `index`.
fn spawn_reader(
    tcp: &TcpStream,
    sessions: Arc<Mutex<Vec<Session>>>,
    index: usize,
    expected: usize,
    count: Arc<AtomicUsize>,
    done: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let mut tcp = tcp.try_clone().unwrap();
    tcp.set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        while !done.load(Ordering::Relaxed) {
            match tcp.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let now = Instant::now();
                    let mut all = sessions.lock().unwrap();
                    let session = &mut all[index];
                    session.commands.extend_from_slice(&buf[..n]);
                    if session.configured_at.is_none() && session.commands.len() >= expected {
                        session.configured_at = Some(now);
                    }
                    count.store(session.commands.len(), Ordering::Release);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => break,
            }
        }
    })
}

impl FakeRtlTcp {
    pub fn start(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let sessions = Arc::new(Mutex::new(Vec::new()));
        let closed_at = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, close_time, done) = (sessions.clone(), closed_at.clone(), stop.clone());
        #[cfg(unix)]
        let restart = script.restart;
        #[cfg(not(unix))]
        let restart = false;
        let join = std::thread::spawn(move || {
            let bytes = to_u8(&script.samples);
            let total_pairs = if script.samples.is_empty() {
                (script.silence_s * script.rate as f64) as usize
            } else {
                script.samples.len()
            };
            let pace = script.rate as f64 * script.speed;
            for index in 0..=usize::from(restart) {
                if index == 1 {
                    let until = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < until {
                        if let Ok((tcp, _)) = listener.accept() {
                            drop(tcp);
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                let Some(mut tcp) = accept(&listener, &done) else {
                    return;
                };
                seen.lock().unwrap().push(Session {
                    accepted_at: Some(Instant::now()),
                    ..Session::default()
                });
                // A safety net so a stuck client cannot hang the test's join.
                tcp.set_write_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                if tcp.write_all(&script.header).is_err() {
                    return;
                }
                let count = Arc::new(AtomicUsize::new(0));
                let session_done = Arc::new(AtomicBool::new(false));
                let reader = spawn_reader(
                    &tcp,
                    seen.clone(),
                    index,
                    script.expected_commands,
                    count.clone(),
                    session_done.clone(),
                );
                // Session 0 of a restart streams 2 s after it is configured.
                let mut close_after: Option<Instant> = None;
                let paced_from = Instant::now();
                let mut sent_pairs = 0usize;
                let mut sample_pairs = 0usize;
                let mut write_ok = true;
                loop {
                    if done.load(Ordering::Relaxed) {
                        break;
                    }
                    let configured = count.load(Ordering::Acquire) >= script.expected_commands;
                    let chunk: Vec<u8> = if !configured {
                        FILLER.repeat(CHUNK)
                    } else {
                        if restart && index == 0 {
                            let end = *close_after
                                .get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
                            if Instant::now() >= end {
                                break;
                            }
                        }
                        if sample_pairs >= total_pairs {
                            // Out of samples: hold the connection open and silent.
                            std::thread::sleep(Duration::from_millis(20));
                            continue;
                        }
                        let n = CHUNK.min(total_pairs - sample_pairs);
                        let chunk = if script.samples.is_empty() {
                            vec![128u8; n * 2]
                        } else {
                            bytes[sample_pairs * 2..(sample_pairs + n) * 2].to_vec()
                        };
                        sample_pairs += n;
                        chunk
                    };
                    if tcp.write_all(&chunk).is_err() {
                        write_ok = false;
                        break;
                    }
                    sent_pairs += chunk.len() / 2;
                    sleep_until(paced_from + Duration::from_secs_f64(sent_pairs as f64 / pace));
                }
                if restart && index == 0 {
                    *close_time.lock().unwrap() = Some(Instant::now());
                }
                session_done.store(true, Ordering::Relaxed);
                let _ = tcp.shutdown(Shutdown::Both);
                drop(tcp);
                let _ = reader.join();
                if !write_ok && !(restart && index == 0) {
                    return;
                }
            }
        });
        Self {
            port,
            sessions,
            closed_at,
            received: Arc::new(Mutex::new(Vec::new())),
            stop,
            join: Some(join),
        }
    }

    /// A service that is not rtl_tcp: on every accept it sends `bytes`,
    /// keeps the connection open and records every byte it receives.
    pub fn start_foreign(bytes: &[u8]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let received = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (got, done) = (received.clone(), stop.clone());
        let banner = bytes.to_vec();
        let join = std::thread::spawn(move || {
            let mut open = Vec::new();
            while let Some(mut tcp) = accept(&listener, &done) {
                let _ = tcp.write_all(&banner);
                tcp.set_read_timeout(Some(Duration::from_millis(50)))
                    .unwrap();
                let mut buf = [0u8; 256];
                // Read until the client closes or the test stops.
                loop {
                    if done.load(Ordering::Relaxed) {
                        return;
                    }
                    match tcp.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => got.lock().unwrap().extend_from_slice(&buf[..n]),
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::Interrupted
                            ) => {}
                        Err(_) => break,
                    }
                }
                open.push(tcp);
            }
        });
        Self {
            port,
            sessions: Arc::new(Mutex::new(Vec::new())),
            closed_at: Arc::new(Mutex::new(None)),
            received,
            stop,
            join: Some(join),
        }
    }

    pub fn finish(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for FakeRtlTcp {
    fn drop(&mut self) {
        self.finish();
    }
}
