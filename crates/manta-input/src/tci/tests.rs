use super::*;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// One scripted action of the fake server after `iq_start:0;`.
enum Step {
    Text(String),
    /// `count` complex samples of value `(i, running index)` at `rate`
    /// in frames of `per_frame`, paced at `speed` times real time.
    Iq {
        i: f32,
        count: usize,
        rate: u32,
        per_frame: usize,
        speed: f64,
    },
    Raw(Vec<u8>),
    Close,
    Sleep(Duration),
    /// Send `text` every 100 ms for `for_`.
    Chatter {
        text: String,
        for_: Duration,
    },
}

struct Fake {
    port: u16,
    log: Arc<Mutex<Vec<(String, Instant)>>>,
    binary_seen: Arc<AtomicBool>,
    close_seen: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Fake {
    fn texts(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|(t, _)| t.clone())
            .collect()
    }
    fn received_at(&self, text: &str) -> Option<Instant> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .find(|(t, _)| t == text)
            .map(|(_, at)| *at)
    }
    fn join(&mut self) {
        if let Some(h) = self.handle.take() {
            h.join().unwrap();
        }
    }
}

fn opening() -> Vec<String> {
    [
        "protocol:ExpertSDR3,1.6;",
        "device:SunSDR2PRO;",
        "iq_samplerate:96000;",
        "dds:0,14050000;",
        "ready;",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn iq_frame(rate: u32, samples: &[Complex32]) -> Vec<u8> {
    let length = (samples.len() * 2) as u32;
    let mut fields = [0u32; 16];
    fields[1] = rate;
    fields[2] = 3;
    fields[5] = length;
    fields[7] = 2;
    let mut bytes: Vec<u8> = fields.iter().flat_map(|f| f.to_le_bytes()).collect();
    for s in samples {
        bytes.extend(s.re.to_le_bytes());
        bytes.extend(s.im.to_le_bytes());
    }
    bytes
}

fn fake(opening: Vec<String>, steps: Vec<Step>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let binary_seen = Arc::new(AtomicBool::new(false));
    let close_seen = Arc::new(AtomicBool::new(false));
    let (l, b, c) = (log.clone(), binary_seen.clone(), close_seen.clone());
    let handle = std::thread::spawn(move || {
        let Ok((tcp, _)) = listener.accept() else {
            return;
        };
        tcp.set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let Ok(mut ws) = tungstenite::accept(tcp) else {
            return;
        };
        let record = |ws: &mut WebSocket<TcpStream>| -> Option<bool> {
            match ws.read() {
                Ok(Message::Text(t)) => {
                    l.lock().unwrap().push((t.to_string(), Instant::now()));
                    Some(t.as_str() == "iq_start:0;")
                }
                Ok(Message::Binary(_)) => {
                    b.store(true, Ordering::SeqCst);
                    Some(false)
                }
                Ok(Message::Close(_)) => {
                    c.store(true, Ordering::SeqCst);
                    None
                }
                Ok(_) => Some(false),
                Err(e) if is_timeout(&e) => Some(false),
                Err(_) => None,
            }
        };
        for text in opening {
            if ws.send(Message::Text(text.into())).is_err() {
                return;
            }
        }
        let give_up = Instant::now() + Duration::from_secs(15);
        loop {
            match record(&mut ws) {
                Some(true) => break,
                Some(false) if Instant::now() < give_up => {}
                _ => return,
            }
        }
        let mut index = 0u64;
        for step in steps {
            let ok = match step {
                Step::Text(t) => ws.send(Message::Text(t.into())).is_ok(),
                Step::Raw(bytes) => ws.send(Message::Binary(bytes.into())).is_ok(),
                Step::Close => {
                    let _ = ws.close(None);
                    let _ = ws.flush();
                    std::thread::sleep(Duration::from_millis(300));
                    return;
                }
                Step::Sleep(d) => {
                    std::thread::sleep(d);
                    true
                }
                Step::Chatter { text, for_ } => {
                    let end = Instant::now() + for_;
                    let mut ok = true;
                    while ok && Instant::now() < end {
                        ok = ws.send(Message::Text(text.clone().into())).is_ok();
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    ok
                }
                Step::Iq {
                    i,
                    count,
                    rate,
                    per_frame,
                    speed,
                } => {
                    let start = Instant::now();
                    let mut sent = 0usize;
                    let mut ok = true;
                    while ok && sent < count {
                        let n = per_frame.min(count - sent);
                        let samples: Vec<Complex32> = (0..n)
                            .map(|k| Complex32::new(i, (index + k as u64) as f32))
                            .collect();
                        index += n as u64;
                        sent += n;
                        ok = ws
                            .send(Message::Binary(iq_frame(rate, &samples).into()))
                            .is_ok();
                        let due = start
                            + Duration::from_secs_f64(sent as f64 / (f64::from(rate) * speed));
                        if let Some(wait) = due.checked_duration_since(Instant::now()) {
                            std::thread::sleep(wait);
                        }
                    }
                    ok
                }
            };
            if !ok {
                return;
            }
        }
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if record(&mut ws).is_none() {
                return;
            }
        }
    });
    Fake {
        port,
        log,
        binary_seen,
        close_seen,
        handle: Some(handle),
    }
}

fn config(port: u16) -> TciConfig {
    let mut cfg = TciConfig::new("127.0.0.1");
    cfg.port = port;
    cfg
}

fn iq(i: f32, count: usize) -> Step {
    Step::Iq {
        i,
        count,
        rate: 96_000,
        per_frame: 2048,
        speed: 8.0,
    }
}

fn read_some(src: &mut TciIqSource) -> Result<usize> {
    let mut buf = vec![Complex32::default(); 4096];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let n = src.read(&mut buf)?;
        if n > 0 || Instant::now() > deadline {
            return Ok(n);
        }
    }
}

#[test]
fn websocket_url_brackets_an_ipv6_address() {
    assert_eq!(websocket_url("::1", 40001), "ws://[::1]:40001/");
    assert_eq!(websocket_url("localhost", 40001), "ws://localhost:40001/");
}

#[test]
fn connect_reads_the_opening_state_and_starts_iq_without_a_rate_command() {
    let mut f = fake(opening(), vec![iq(1.0, 4096)]);
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    assert_eq!(src.sample_rate(), 96_000.0);
    assert_eq!(src.center_freq_hz(), 14_050_000.0);
    assert_eq!(src.protocol(), Some("ExpertSDR3,1.6"));
    assert_eq!(src.device(), Some("SunSDR2PRO"));
    assert!(!src.rate_from_config());
    assert!(read_some(&mut src).unwrap() > 0);
    drop(src);
    f.join();
    assert_eq!(f.texts(), vec!["iq_start:0;", "iq_stop:0;"]);
}

#[test]
fn rate_hz_is_sent_before_iq_start() {
    let mut f = fake(opening(), vec![iq(1.0, 2048)]);
    let mut cfg = config(f.port);
    cfg.rate_hz = Some(96_000);
    let mut src = TciIqSource::connect(cfg).unwrap();
    assert!(src.rate_from_config());
    assert!(read_some(&mut src).unwrap() > 0);
    drop(src);
    f.join();
    assert_eq!(
        f.texts(),
        vec!["iq_samplerate:96000;", "iq_start:0;", "iq_stop:0;"]
    );
}

#[test]
fn without_an_announced_rate_the_first_frame_sets_it() {
    let open = vec!["dds:0,7030000;".to_string(), "ready;".to_string()];
    let f = fake(
        open,
        vec![Step::Iq {
            i: 1.0,
            count: 2048,
            rate: 48_000,
            per_frame: 1024,
            speed: 8.0,
        }],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    assert_eq!(src.sample_rate(), 48_000.0);
    assert_eq!(src.center_freq_hz(), 7_030_000.0);
    // The first frame, queued during connect, is the first read.
    assert_eq!(read_some(&mut src).unwrap(), 1024);
}

#[test]
fn no_announced_rate_and_no_iq_fails_connect_within_the_handshake_budget() {
    let open = vec!["dds:0,7030000;".to_string(), "ready;".to_string()];
    let mut f = fake(open, vec![Step::Sleep(Duration::from_secs(13))]);
    let started = Instant::now();
    let err = TciIqSource::connect(config(f.port)).err().unwrap();
    assert!(started.elapsed() < HANDSHAKE_TIMEOUT + Duration::from_secs(2));
    assert!(
        err.to_string().contains("announced no IQ sample rate"),
        "{err:#}"
    );
    f.join();
    assert_eq!(f.texts(), vec!["iq_start:0;", "iq_stop:0;"]);
}

#[test]
fn ready_without_a_receiver_0_centre_is_refused() {
    let open = vec![
        "iq_samplerate:96000;".to_string(),
        "dds:1,7030000;".to_string(),
        "ready;".to_string(),
    ];
    let mut f = fake(open, vec![]);
    let err = TciIqSource::connect(config(f.port)).err().unwrap();
    assert!(
        err.to_string().contains("without the receiver 0 centre"),
        "{err:#}"
    );
    f.join();
    assert!(f.texts().is_empty());
}

#[test]
fn no_ready_within_the_handshake_budget_fails() {
    let open = vec!["dds:0,7030000;".to_string()];
    let f = fake(open, vec![]);
    let started = Instant::now();
    let err = TciIqSource::connect(config(f.port)).err().unwrap();
    assert!(started.elapsed() < HANDSHAKE_TIMEOUT + Duration::from_secs(2));
    assert!(err.to_string().contains("did not send ready;"), "{err:#}");
}

#[test]
fn an_announced_rate_manta_cannot_decode_is_refused() {
    let mut open = opening();
    open[2] = "iq_samplerate:125000;".into();
    let mut f = fake(open, vec![]);
    let err = TciIqSource::connect(config(f.port)).err().unwrap();
    assert!(
        err.to_string()
            .contains("streams IQ at 125000 S/s, which manta cannot decode"),
        "{err:#}"
    );
    f.join();
    assert_eq!(f.texts(), vec!["iq_start:0;", "iq_stop:0;"]);
}

#[test]
fn a_connect_that_fails_after_iq_start_sends_iq_stop() {
    let open = vec!["dds:0,7030000;".to_string(), "ready;".to_string()];
    // No announced rate; the first frame's rate is one manta cannot decode.
    let mut f = fake(
        open,
        vec![Step::Iq {
            i: 1.0,
            count: 1000,
            rate: 125_000,
            per_frame: 1000,
            speed: 8.0,
        }],
    );
    let err = TciIqSource::connect(config(f.port)).err().unwrap();
    assert!(err.to_string().contains("125000 S/s"), "{err:#}");
    f.join();
    assert_eq!(f.texts(), vec!["iq_start:0;", "iq_stop:0;"]);
}

#[test]
fn binary_frames_before_ready_are_ignored() {
    // The opening burst cannot carry binary; inject one through a frame
    // sent ahead of `ready;` by reusing a raw text-free script: the fake
    // sends the frame first, then the opening state.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let h = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        let samples = vec![Complex32::new(9.0, 9.0); 64];
        ws.send(Message::Binary(iq_frame(96_000, &samples).into()))
            .unwrap();
        for t in opening() {
            ws.send(Message::Text(t.into())).unwrap();
        }
        while let Ok(m) = ws.read() {
            if matches!(m, Message::Text(ref t) if t.as_str() == "iq_start:0;") {
                let s = vec![Complex32::new(1.0, 0.0); 32];
                ws.send(Message::Binary(iq_frame(96_000, &s).into()))
                    .unwrap();
            }
        }
    });
    let mut src = TciIqSource::connect(config(port)).unwrap();
    let mut buf = vec![Complex32::default(); 4096];
    let n = src.read(&mut buf).unwrap();
    assert_eq!(n, 32);
    assert!(buf[..n].iter().all(|s| s.re == 1.0));
    assert_eq!(src.health.malformed_packets(), 0);
    drop(src);
    h.join().unwrap();
}

#[test]
fn acquisition_start_offset_is_measured_before_iq_start() {
    let f = fake(opening(), vec![iq(1.0, 2048)]);
    let entered = Instant::now();
    let src = TciIqSource::connect(config(f.port)).unwrap();
    let offset = src.acquisition_start_offset();
    drop(src);
    let mut f = f;
    f.join();
    let started = f.received_at("iq_start:0;").unwrap();
    assert!(entered + offset <= started);
}

#[test]
fn a_dial_turn_drops_queued_and_settling_samples_and_reports_one_discontinuity() {
    let before = 20_480usize;
    let after = 30_720usize;
    let f = fake(
        opening(),
        vec![
            iq(1.0, before),
            Step::Text("dds:0,7030000;".into()),
            iq(-1.0, after),
        ],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let n2 = notices.clone();
    src = src.with_notice(Box::new(move |n| n2.lock().unwrap().push(n)));
    let mut buf = vec![Complex32::default(); 1000];
    let (mut returned_before, mut returned_after) = (0usize, 0usize);
    let mut discontinuities = Vec::new();
    loop {
        let n = match src.read(&mut buf) {
            Ok(n) => n,
            Err(_) => break,
        };
        if let Some(d) = src.take_discontinuity() {
            discontinuities.push((d, returned_before));
        }
        let centre = src.center_freq_hz();
        for s in &buf[..n] {
            let expected = if s.re > 0.0 {
                14_050_000.0
            } else {
                7_030_000.0
            };
            assert_eq!(centre, expected, "a sample from the other centre");
        }
        if centre == 14_050_000.0 {
            returned_before += n;
        } else {
            returned_after += n;
        }
        if returned_after >= after - 9_600 {
            break;
        }
    }
    assert_eq!(discontinuities.len(), 1, "{discontinuities:?}");
    let (d, seen_before) = discontinuities[0];
    assert_eq!(d as usize, (before - seen_before) + 9_600);
    assert_eq!(
        returned_before + returned_after + d as usize,
        before + after
    );
    assert_eq!(
        *notices.lock().unwrap(),
        vec![TciNotice::CentreMoved {
            from_hz: 14_050_000,
            to_hz: 7_030_000
        }]
    );
}

#[test]
fn a_second_dial_turn_during_the_settle_restarts_it_and_reports_the_last_centre() {
    let f = fake(
        opening(),
        vec![
            iq(1.0, 4096),
            Step::Sleep(Duration::from_millis(200)),
            Step::Text("dds:0,7030000;".into()),
            iq(-1.0, 4096),
            Step::Text("dds:0,3530000;".into()),
            iq(-1.0, 20_480),
        ],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    let mut buf = vec![Complex32::default(); 8192];
    let mut gaps = Vec::new();
    loop {
        let n = src.read(&mut buf).unwrap();
        if let Some(d) = src.take_discontinuity() {
            gaps.push(d);
        }
        let centre = src.center_freq_hz();
        assert_ne!(centre, 7_030_000.0, "the superseded centre was reported");
        for s in &buf[..n] {
            let expected = if s.re > 0.0 {
                14_050_000.0
            } else {
                3_530_000.0
            };
            assert_eq!(centre, expected);
        }
        if n > 0 && centre == 3_530_000.0 {
            break;
        }
    }
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    // The 4096 samples at 7.03 MHz and 9600 settling samples at 3.53 MHz.
    assert!(gaps[0] >= 4096 + 9_600, "{gaps:?}");
}

#[test]
fn a_dds_for_another_receiver_is_ignored() {
    let f = fake(
        opening(),
        vec![
            iq(1.0, 2048),
            Step::Sleep(Duration::from_millis(100)),
            Step::Text("dds:1,7030000;".into()),
            iq(1.0, 4096),
        ],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    let mut buf = vec![Complex32::default(); 8192];
    let mut total = 0;
    while total < 6144 {
        total += src.read(&mut buf).unwrap();
        assert!(src.take_discontinuity().is_none());
        assert_eq!(src.center_freq_hz(), 14_050_000.0);
    }
}

#[test]
fn drop_sends_iq_stop_and_closes() {
    let mut f = fake(opening(), vec![iq(1.0, 2048)]);
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    read_some(&mut src).unwrap();
    drop(src);
    f.join();
    assert_eq!(f.texts(), vec!["iq_start:0;", "iq_stop:0;"]);
    assert!(f.close_seen.load(Ordering::SeqCst));
    assert!(!f.binary_seen.load(Ordering::SeqCst));
}

#[test]
fn a_malformed_frame_is_dropped_counted_and_reading_continues() {
    let mut bad = iq_frame(96_000, &vec![Complex32::new(5.0, 5.0); 2048]);
    bad[20..24].copy_from_slice(&4098u32.to_le_bytes());
    let f = fake(
        opening(),
        vec![Step::Raw(bad.clone()), Step::Raw(bad), iq(1.0, 2048)],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let n2 = notices.clone();
    src = src.with_notice(Box::new(move |n| n2.lock().unwrap().push(n)));
    let mut buf = vec![Complex32::default(); 4096];
    let n = src.read(&mut buf).unwrap();
    assert!(n > 0);
    assert!(buf[..n].iter().all(|s| s.re == 1.0));
    assert_eq!(src.health_counters().unwrap().malformed_packets(), 2);
    assert_eq!(
        *notices.lock().unwrap(),
        vec![TciNotice::MalformedFrame {
            reason: "header declares 4098 float values, 16456 bytes, but the frame has 16448 bytes"
                .into()
        }]
    );
}

/// PR #765 review: a dropped frame is a loss of unknown length, reported
/// once with the first samples after it, so the engine does not decode
/// across the hole as contiguous Morse timing.
#[test]
fn a_malformed_frame_between_valid_frames_is_reported_as_an_unknown_gap() {
    let mut bad = iq_frame(96_000, &vec![Complex32::new(5.0, 5.0); 2048]);
    bad[20..24].copy_from_slice(&4098u32.to_le_bytes());
    let f = fake(
        opening(),
        vec![iq(1.0, 2048), Step::Raw(bad), iq(2.0, 2048)],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    let mut buf = vec![Complex32::default(); 4096];
    let n = src.read(&mut buf).unwrap();
    assert_eq!(n, 2048);
    assert!(buf[..n].iter().all(|s| s.re == 1.0));
    assert!(!src.take_unknown_gap(), "nothing was lost before frame 1");
    let n = src.read(&mut buf).unwrap();
    assert_eq!(n, 2048);
    assert!(buf[..n].iter().all(|s| s.re == 2.0));
    assert!(src.take_unknown_gap(), "the dropped frame is a loss");
    assert!(!src.take_unknown_gap(), "reported once");
    assert_eq!(src.health_counters().unwrap().malformed_packets(), 1);
}

/// A message shorter than the header cannot be shown to be receiver-0 IQ
/// (D3), so it is counted but reports no loss.
#[test]
fn a_frame_shorter_than_the_header_is_counted_but_reports_no_gap() {
    let f = fake(
        opening(),
        vec![iq(1.0, 2048), Step::Raw(vec![0u8; 40]), iq(2.0, 2048)],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    let mut buf = vec![Complex32::default(); 4096];
    assert_eq!(src.read(&mut buf).unwrap(), 2048);
    assert!(!src.take_unknown_gap());
    let n = src.read(&mut buf).unwrap();
    assert_eq!(n, 2048);
    assert!(buf[..n].iter().all(|s| s.re == 2.0));
    assert!(!src.take_unknown_gap(), "nothing shows the message was IQ");
    assert_eq!(src.health_counters().unwrap().malformed_packets(), 1);
}

#[test]
fn a_connection_with_text_but_no_iq_ends_with_no_usable_samples() {
    let f = fake(
        opening(),
        vec![Step::Chatter {
            text: "rx_smeter:0,0,-73;".into(),
            for_: Duration::from_secs(4),
        }],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    src.budget = UsableSampleBudget::new(Duration::from_millis(750));
    let started = Instant::now();
    let mut buf = vec![Complex32::default(); 64];
    let err = loop {
        match src.read(&mut buf) {
            Ok(_) => assert!(started.elapsed() < Duration::from_secs(3)),
            Err(e) => break e,
        }
    };
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(crate::is_no_usable_samples(&err), "{err:#}");
    assert!(err.to_string().contains("no IQ samples"), "{err:#}");
}

#[test]
fn a_rate_change_announced_mid_stream_ends_the_read() {
    let f = fake(
        opening(),
        vec![iq(1.0, 2048), Step::Text("iq_samplerate:48000;".into())],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    let mut buf = vec![Complex32::default(); 4096];
    let err = loop {
        if let Err(e) = src.read(&mut buf) {
            break e;
        }
    };
    assert!(
        err.to_string()
            .contains("changed its IQ rate to 48000 S/s; this run decodes 96000 S/s"),
        "{err:#}"
    );
}

#[test]
fn a_frame_at_another_rate_ends_the_read() {
    let f = fake(
        opening(),
        vec![Step::Iq {
            i: 1.0,
            count: 2048,
            rate: 48_000,
            per_frame: 2048,
            speed: 8.0,
        }],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    let mut buf = vec![Complex32::default(); 4096];
    let err = src.read(&mut buf).err().unwrap();
    assert!(err.to_string().contains("48000 S/s"), "{err:#}");
}

#[test]
fn a_rate_reply_that_differs_from_rate_hz_ends_the_read_naming_both_rates() {
    let f = fake(
        opening(),
        vec![Step::Text("iq_samplerate:48000;".into()), iq(1.0, 2048)],
    );
    let mut cfg = config(f.port);
    cfg.rate_hz = Some(96_000);
    let mut src = TciIqSource::connect(cfg).unwrap();
    let mut buf = vec![Complex32::default(); 4096];
    let err = src.read(&mut buf).err().unwrap();
    assert!(
        err.to_string()
            .contains("sends IQ at 48000 S/s, not the 96000 S/s set by rate_hz"),
        "{err:#}"
    );
}

#[test]
fn a_close_frame_from_the_server_is_a_read_error() {
    let f = fake(opening(), vec![iq(1.0, 2048), Step::Close]);
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    let mut buf = vec![Complex32::default(); 4096];
    let err = loop {
        if let Err(e) = src.read(&mut buf) {
            break e;
        }
    };
    assert!(err.to_string().contains("closed the connection"), "{err:#}");
}

#[test]
fn a_message_larger_than_the_bound_is_rejected_not_buffered() {
    let mut huge = iq_frame(96_000, &[]);
    huge.resize(1024 * 1024 + 64, 0);
    let f = fake(opening(), vec![Step::Raw(huge)]);
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    let mut buf = vec![Complex32::default(); 4096];
    let err = src.read(&mut buf).err().unwrap();
    assert!(
        err.chain().any(|c| matches!(
            c.downcast_ref::<tungstenite::Error>(),
            Some(tungstenite::Error::Capacity(_))
        )),
        "{err:#}"
    );
}

#[test]
fn a_silent_stream_reports_a_stall_after_delivering() {
    let f = fake(
        opening(),
        vec![iq(1.0, 2048), Step::Sleep(Duration::from_secs(6))],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    assert!(read_some(&mut src).unwrap() > 0);
    let mut buf = vec![Complex32::default(); 4096];
    let started = Instant::now();
    let mut stalled = false;
    while started.elapsed() < Duration::from_secs(6) {
        let n = src.read(&mut buf).unwrap();
        if n == 0 && src.take_stalled() {
            stalled = true;
            break;
        }
    }
    assert!(stalled);
}

fn rate_notices(speed: f64) -> Vec<TciNotice> {
    let f = fake(
        opening(),
        vec![Step::Iq {
            i: 1.0,
            count: (96_000.0 * speed * 11.0) as usize,
            rate: 96_000,
            per_frame: 2048,
            speed,
        }],
    );
    let notices = Arc::new(Mutex::new(Vec::new()));
    let n2 = notices.clone();
    let mut src = TciIqSource::connect(config(f.port))
        .unwrap()
        .with_notice(Box::new(move |n| n2.lock().unwrap().push(n)));
    let mut buf = vec![Complex32::default(); 8192];
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(10_800) {
        if src.read(&mut buf).is_err() {
            break;
        }
    }
    let got = notices.lock().unwrap().clone();
    got
}

#[test]
fn slow_iq_raises_one_rate_notice() {
    let notices = rate_notices(0.5);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(matches!(
        notices[0],
        TciNotice::SlowIq { declared_sps, .. } if declared_sps == 96_000.0
    ));
}

#[test]
fn iq_at_the_announced_rate_raises_no_notice() {
    assert!(rate_notices(1.0).is_empty());
}

#[test]
fn a_dial_turn_before_the_first_frame_is_still_a_discontinuity() {
    // connect has returned and its caller has read 14.05 MHz, so a move
    // before any IQ must reach the engine as a discontinuity too.
    let f = fake(
        opening(),
        vec![Step::Text("dds:0,7030000;".into()), iq(-1.0, 20_480)],
    );
    let mut src = TciIqSource::connect(config(f.port)).unwrap();
    assert_eq!(src.center_freq_hz(), 14_050_000.0);
    let n = read_some(&mut src).unwrap();
    assert!(n > 0);
    assert_eq!(src.center_freq_hz(), 7_030_000.0);
    assert_eq!(src.take_discontinuity(), Some(9_600));
}
