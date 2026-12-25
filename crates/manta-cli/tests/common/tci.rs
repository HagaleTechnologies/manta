//! MAN-733: a fake TCI server for the CLI acceptance tests. Included by
//! `#[path]` from `tci_input.rs` only, so no other test target binds it.
use num_complex::Complex32;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tungstenite::Message;

/// Complex samples per IQ frame: 4,096 floats, 16,448 bytes.
pub const FRAME: usize = 2048;
pub const CENTRE: u64 = 14_050_000;
pub const RATE: u32 = 96_000;

#[derive(Default)]
pub struct Script {
    pub samples: Vec<Complex32>,
    /// Times real time.
    pub speed: f64,
    pub looped: bool,
    /// Send `dds:0,<Hz>;` once this many complex samples have been sent.
    pub turn: Option<(usize, u64)>,
    /// Send one frame declaring 4,098 floats with 4,096 as this frame index.
    pub bad_frame_at: Option<usize>,
}

pub struct FakeTci {
    pub port: u16,
    /// Every text message received, in order.
    pub texts: Arc<Mutex<Vec<String>>>,
    pub binary_seen: Arc<AtomicBool>,
    /// The complex samples sent before the dial turn, once it was sent.
    pub turn_sent_at: Arc<Mutex<Option<u64>>>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

pub fn iq_frame(rate: u32, samples: &[Complex32]) -> Vec<u8> {
    let mut fields = [0u32; 16];
    fields[1] = rate;
    fields[2] = 3;
    fields[5] = (samples.len() * 2) as u32;
    fields[7] = 2;
    let mut bytes: Vec<u8> = fields.iter().flat_map(|f| f.to_le_bytes()).collect();
    for s in samples {
        bytes.extend(s.re.to_le_bytes());
        bytes.extend(s.im.to_le_bytes());
    }
    bytes
}

fn sleep_until(due: Instant) {
    let now = Instant::now();
    if due > now {
        std::thread::sleep(due - now);
    }
}

impl FakeTci {
    pub fn start(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let texts = Arc::new(Mutex::new(Vec::new()));
        let binary_seen = Arc::new(AtomicBool::new(false));
        let turn_sent_at = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (t, b, turn_at, done) = (
            texts.clone(),
            binary_seen.clone(),
            turn_sent_at.clone(),
            stop.clone(),
        );
        let join = std::thread::spawn(move || {
            let tcp = loop {
                match listener.accept() {
                    Ok((tcp, _)) => break tcp,
                    Err(_) if done.load(Ordering::Relaxed) => return,
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            };
            tcp.set_nonblocking(false).unwrap();
            tcp.set_write_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let Ok(mut ws) = tungstenite::accept(tcp) else {
                return;
            };
            // Returns false once the client is gone. The read never waits:
            // a socket read timeout lasts at least a timer tick on Windows
            // (about 15.6 ms even when 1 ms is asked), and one per frame held
            // the stream below real time there (MAN-762). Writes stay
            // blocking, so every send completes before the next poll.
            let poll = |ws: &mut tungstenite::WebSocket<std::net::TcpStream>| -> bool {
                let _ = ws.get_ref().set_nonblocking(true);
                let read = ws.read();
                let _ = ws.get_ref().set_nonblocking(false);
                match read {
                    Ok(Message::Text(text)) => {
                        t.lock().unwrap().push(text.to_string());
                        true
                    }
                    Ok(Message::Binary(_)) => {
                        b.store(true, Ordering::SeqCst);
                        true
                    }
                    Ok(Message::Close(_)) => false,
                    Ok(_) => true,
                    Err(tungstenite::Error::Io(e))
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        true
                    }
                    Err(_) => false,
                }
            };
            for text in [
                "protocol:ExpertSDR3,1.6;".to_string(),
                "device:SunSDR2PRO;".to_string(),
                format!("iq_samplerate:{RATE};"),
                format!("dds:0,{CENTRE};"),
                "ready;".to_string(),
            ] {
                if ws.send(Message::Text(text.into())).is_err() {
                    return;
                }
            }
            let give_up = Instant::now() + Duration::from_secs(20);
            while !t.lock().unwrap().iter().any(|m| m == "iq_start:0;") {
                if !poll(&mut ws) || Instant::now() > give_up || done.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let started = Instant::now();
            let mut sent = 0usize;
            let mut frame = 0usize;
            let mut turned = false;
            let total = script.samples.len();
            let mut alive = true;
            while alive && !done.load(Ordering::Relaxed) && (script.looped || sent < total) {
                if let Some((at, hz)) = script.turn {
                    if !turned && sent >= at {
                        turned = true;
                        *turn_at.lock().unwrap() = Some(sent as u64);
                        if ws
                            .send(Message::Text(format!("dds:0,{hz};").into()))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                let msg = if script.bad_frame_at == Some(frame) {
                    let mut bad = iq_frame(RATE, &vec![Complex32::default(); FRAME]);
                    bad[20..24].copy_from_slice(&4098u32.to_le_bytes());
                    bad
                } else {
                    let start = sent % total;
                    let n = FRAME.min(total - start);
                    let bytes = iq_frame(RATE, &script.samples[start..start + n]);
                    sent += n;
                    bytes
                };
                frame += 1;
                if ws.send(Message::Binary(msg.into())).is_err() {
                    break;
                }
                alive = poll(&mut ws);
                sleep_until(
                    started
                        + Duration::from_secs_f64(sent as f64 / (f64::from(RATE) * script.speed)),
                );
            }
            // Drain what the client sent before it went away.
            let end = Instant::now() + Duration::from_secs(30);
            while Instant::now() < end && !done.load(Ordering::Relaxed) {
                if !poll(&mut ws) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        FakeTci {
            port,
            texts,
            binary_seen,
            turn_sent_at,
            stop,
            join: Some(join),
        }
    }

    /// Stop streaming and wait for the server thread.
    pub fn finish(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }

    /// Wait up to `timeout` for the client to close, then stop.
    pub fn finish_after_close(&mut self, timeout: Duration) {
        let end = Instant::now() + timeout;
        while Instant::now() < end && self.join.as_ref().is_some_and(|j| !j.is_finished()) {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.finish();
    }
}

impl Drop for FakeTci {
    fn drop(&mut self) {
        self.finish();
    }
}
