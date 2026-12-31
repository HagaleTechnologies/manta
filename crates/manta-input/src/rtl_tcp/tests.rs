use super::*;
use std::net::{Shutdown, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

const HEADER: &[u8; 12] = b"RTL0\x00\x00\x00\x05\x00\x00\x00\x1d";
const BEFORE: [u8; 2] = [200, 55];
const AFTER: [u8; 2] = [10, 245];

/// What the fake does once it has streamed for `stream_for`.
#[derive(Clone, Copy)]
enum Then {
    Close,
    Silent(Duration),
}

#[derive(Clone)]
struct Script {
    pairs_per_s: f64,
    /// Command bytes after which the fake switches from BEFORE to AFTER.
    cmd_len: usize,
    stream_for: Duration,
    then: Then,
}

struct Fake {
    port: u16,
    commands: Arc<Mutex<Vec<u8>>>,
    join: JoinHandle<()>,
}

impl Fake {
    fn commands(&self) -> Vec<u8> {
        self.commands.lock().unwrap().clone()
    }
}

/// A one-connection fake rtl_tcp server: header, BEFORE pairs until it
/// has read `cmd_len` command bytes, then AFTER pairs, paced against
/// absolute deadlines.
fn fake(script: Script) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let log = commands.clone();
    let join = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut reader = conn.try_clone().unwrap();
        let reader_log = log.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 256];
            while let Ok(n) = reader.read(&mut b) {
                if n == 0 {
                    break;
                }
                reader_log.lock().unwrap().extend_from_slice(&b[..n]);
            }
        });
        if conn.write_all(HEADER).is_err() {
            return;
        }
        let tick = Duration::from_millis(10);
        let pairs = ((script.pairs_per_s * tick.as_secs_f64()) as usize).max(1);
        let start = Instant::now();
        let mut next = start;
        while start.elapsed() < script.stream_for {
            let pattern = if log.lock().unwrap().len() >= script.cmd_len {
                AFTER
            } else {
                BEFORE
            };
            let chunk: Vec<u8> = pattern.iter().copied().cycle().take(pairs * 2).collect();
            if conn.write_all(&chunk).is_err() {
                return;
            }
            next += tick;
            if let Some(wait) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
        match script.then {
            Then::Close => {
                let _ = conn.shutdown(Shutdown::Both);
            }
            Then::Silent(d) => std::thread::sleep(d),
        }
    });
    Fake {
        port,
        commands,
        join,
    }
}

fn streaming(pairs_per_s: f64, cmd_len: usize) -> Script {
    Script {
        pairs_per_s,
        cmd_len,
        stream_for: Duration::from_secs(3),
        then: Then::Close,
    }
}

fn cfg(port: u16, rate_hz: u32) -> RtlTcpConfig {
    let mut c = RtlTcpConfig::new("127.0.0.1", 14_050_000, rate_hz);
    c.port = port;
    c
}

/// A fake that sends `bytes`, then holds the connection for `hold` (or
/// closes it when `hold` is `None`) and records every byte it receives.
fn foreign(bytes: &'static [u8], hold: Option<Duration>) -> (u16, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let log = received.clone();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        conn.write_all(bytes).unwrap();
        if hold.is_none() {
            let _ = conn.shutdown(Shutdown::Write);
        }
        conn.set_read_timeout(hold.or(Some(Duration::from_secs(5))))
            .unwrap();
        let mut b = [0u8; 256];
        while let Ok(n) = conn.read(&mut b) {
            if n == 0 {
                break;
            }
            log.lock().unwrap().extend_from_slice(&b[..n]);
        }
    });
    (port, received)
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn connect_sends_direct_sampling_rate_frequency_and_gain_in_order() {
    let f = fake(streaming(240_000.0, 25));
    let mut c = cfg(f.port, 240_000);
    c.gain_tenths_db = Some(300);
    let _src = RtlTcpIqSource::connect(c).unwrap();
    assert_eq!(
        hex(&f.commands()),
        "09 00 00 00 00 02 00 03 a9 80 01 00 d6 62 d0 03 00 00 00 01 04 00 00 01 2c"
    );
}

#[test]
fn no_gain_db_sends_no_gain_commands() {
    let f = fake(streaming(240_000.0, 15));
    let _src = RtlTcpIqSource::connect(cfg(f.port, 240_000)).unwrap();
    assert_eq!(
        hex(&f.commands()),
        "09 00 00 00 00 02 00 03 a9 80 01 00 d6 62 d0"
    );
}

#[test]
fn direct_sampling_q_is_sent_before_the_frequency() {
    let f = fake(streaming(240_000.0, 15));
    let mut c = cfg(f.port, 240_000);
    c.direct_sampling = DirectSampling::Q;
    let _src = RtlTcpIqSource::connect(c).unwrap();
    let got = f.commands();
    assert_eq!(hex(&got[..5]), "09 00 00 00 02");
    assert_eq!(got[5], 0x02);
    assert_eq!(got[10], 0x01);
    assert_eq!(got.len(), 15);
}

#[test]
fn freq_offset_is_added_to_the_tuner_frequency_and_the_source_reports_the_rf_frequency() {
    let f = fake(streaming(240_000.0, 15));
    let mut c = cfg(f.port, 240_000);
    c.freq_offset_hz = 125_000_000;
    let src = RtlTcpIqSource::connect(c).unwrap();
    let got = f.commands();
    assert_eq!(got[10], 0x01);
    let tuner = u32::from_be_bytes([got[11], got[12], got[13], got[14]]);
    assert_eq!(tuner, 139_050_000);
    assert_eq!(src.center_freq_hz(), 14_050_000.0);
}

#[test]
fn no_sample_sent_before_the_commands_arrived_is_delivered() {
    // 1,536,000 S/s: no resampler blurs the two byte patterns.
    let f = fake(streaming(1_536_000.0, 15));
    let mut src = RtlTcpIqSource::connect(cfg(f.port, 1_536_000)).unwrap();
    let after = Complex32::new(
        (AFTER[0] as f32 - 127.5) / 127.5,
        (AFTER[1] as f32 - 127.5) / 127.5,
    );
    let mut buf = vec![Complex32::default(); 8_192];
    let mut seen = 0;
    while seen < 300_000 {
        let n = src.read(&mut buf).unwrap();
        assert!(
            buf[..n].iter().all(|&s| s == after),
            "a sample from before the commands was delivered"
        );
        seen += n;
    }
}

#[test]
fn a_server_that_is_not_rtl_tcp_is_refused_and_sent_nothing() {
    let (port, received) = foreign(b"SSH-2.0-OpenSSH_9.6\r\n", Some(Duration::from_secs(2)));
    let err = RtlTcpIqSource::connect(cfg(port, 240_000))
        .err()
        .expect("refused");
    assert_eq!(
        err.to_string(),
        format!(
            "rtl_tcp server 127.0.0.1:{port} is not an rtl_tcp server: it sent \"SSH-\" (53 53 48 2d) where rtl_tcp sends \"RTL0\"; check host and port"
        )
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(received.lock().unwrap().is_empty());
}

#[test]
fn control_bytes_in_a_foreign_banner_are_escaped() {
    let (port, received) = foreign(b"\x1b[2J\x1b[H hello", Some(Duration::from_secs(2)));
    let err = RtlTcpIqSource::connect(cfg(port, 240_000))
        .err()
        .expect("refused");
    let text = err.to_string();
    assert!(
        text.contains("it sent \"\\x1b[2J\" (1b 5b 32 4a)"),
        "{text}"
    );
    assert!(!text.contains('\x1b'));
    assert!(received.lock().unwrap().is_empty());
}

#[test]
fn a_short_header_then_silence_fails_within_the_handshake_budget() {
    let (port, received) = foreign(b"RTL0\x00\x00", Some(Duration::from_secs(4)));
    let mut c = cfg(port, 240_000);
    c.handshake_timeout = Duration::from_secs(1);
    let started = Instant::now();
    let err = RtlTcpIqSource::connect(c).err().expect("refused");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(
        err.to_string().contains(&format!(
            "rtl_tcp server 127.0.0.1:{port} sent 6 of the 12 header bytes within 1 s"
        )),
        "{err}"
    );
    assert!(received.lock().unwrap().is_empty());
}

#[test]
fn a_silent_server_fails_naming_the_one_client_rule() {
    let (port, _) = foreign(b"", Some(Duration::from_secs(4)));
    let mut c = cfg(port, 240_000);
    c.handshake_timeout = Duration::from_secs(1);
    let started = Instant::now();
    let err = RtlTcpIqSource::connect(c).err().expect("refused");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(
        err.to_string(),
        format!("rtl_tcp server 127.0.0.1:{port} sent 0 of the 12 header bytes within 1 s; rtl_tcp serves one client at a time, so another client may be connected, or the service on this port is not rtl_tcp")
    );
}

#[test]
fn a_server_that_closes_before_its_header_is_refused() {
    let (port, _) = foreign(b"RTL", None);
    let err = RtlTcpIqSource::connect(cfg(port, 240_000))
        .err()
        .expect("refused");
    assert_eq!(
        err.to_string(),
        format!(
            "rtl_tcp server 127.0.0.1:{port} closed the connection after 3 of the 12 header bytes"
        )
    );
}

#[test]
fn a_rate_of_240000_is_resampled_to_192000_with_its_trusted_band() {
    let f = fake(streaming(240_000.0, 15));
    let src = RtlTcpIqSource::connect(cfg(f.port, 240_000)).unwrap();
    assert_eq!(src.sample_rate(), 192_000.0);
    assert_eq!(src.device_sample_rate_hz(), Some(240_000.0));
    assert_eq!(src.device_rate_hz(), 240_000);
    let band = src
        .trusted_band_hz()
        .expect("resampling has a trusted band");
    assert!((band.0 + 86_899.2).abs() < 1e-6 && (band.1 - 86_899.2).abs() < 1e-6);
    assert_eq!(src.rf_passband_hz(), band);
    assert_eq!(src.tuner_name(), Some("R820T"));
    assert_eq!(src.gain_count(), 29);
}

#[test]
fn a_rate_of_1536000_passes_through_unresampled() {
    let f = fake(streaming(1_536_000.0, 15));
    let src = RtlTcpIqSource::connect(cfg(f.port, 1_536_000)).unwrap();
    assert!(src.resampler.is_none());
    assert_eq!(src.sample_rate(), 1_536_000.0);
    assert_eq!(src.device_sample_rate_hz(), Some(1_536_000.0));
    assert_eq!(src.trusted_band_hz(), None);
    assert_eq!(src.rf_passband_hz(), (-768_000.0, 768_000.0));
}

fn counting(src: RtlTcpIqSource) -> (RtlTcpIqSource, Arc<AtomicUsize>, Arc<Mutex<Option<f64>>>) {
    let count = Arc::new(AtomicUsize::new(0));
    let last = Arc::new(Mutex::new(None));
    let (c, l) = (count.clone(), last.clone());
    let src = src.with_notice(Box::new(move |n| match n {
        RtlTcpNotice::SlowIq {
            measured_sps,
            declared_sps,
        } => {
            assert_eq!(declared_sps, 240_000.0);
            c.fetch_add(1, Ordering::SeqCst);
            *l.lock().unwrap() = Some(measured_sps);
        }
    }));
    (src, count, last)
}

/// Reads until the source has accepted at least one more socket read.
fn read_some(src: &mut RtlTcpIqSource) {
    let mut buf = vec![Complex32::default(); 4_096];
    let before = src.last_iq;
    while src.last_iq == before {
        src.read(&mut buf).unwrap();
    }
}

#[test]
fn slow_iq_raises_one_rate_notice() {
    let f = fake(streaming(240_000.0, 15));
    let (mut src, count, last) = counting(RtlTcpIqSource::connect(cfg(f.port, 240_000)).unwrap());
    read_some(&mut src);
    // Back-date the window: 10 s that delivered only 1,000,000 pairs.
    src.window_start = Some(Instant::now() - RATE_WINDOW);
    src.window_pairs = 1_000_000;
    read_some(&mut src);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let measured = last.lock().unwrap().unwrap();
    assert!(measured < 0.75 * 240_000.0, "{measured}");
    // A second slow window on the same connection raises nothing more.
    src.window_start = Some(Instant::now() - RATE_WINDOW);
    src.window_pairs = 0;
    read_some(&mut src);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn iq_at_the_set_rate_raises_no_notice() {
    let f = fake(streaming(240_000.0, 15));
    let (mut src, count, _) = counting(RtlTcpIqSource::connect(cfg(f.port, 240_000)).unwrap());
    read_some(&mut src);
    src.window_start = Some(Instant::now() - RATE_WINDOW);
    src.window_pairs = 2_400_000;
    read_some(&mut src);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    // The window closed and a new one started.
    assert!(src.window_pairs < 240_000);
}

#[test]
fn a_slowdown_after_the_first_window_raises_the_notice() {
    let f = fake(streaming(240_000.0, 15));
    let (mut src, count, _) = counting(RtlTcpIqSource::connect(cfg(f.port, 240_000)).unwrap());
    read_some(&mut src);
    src.window_start = Some(Instant::now() - RATE_WINDOW);
    src.window_pairs = 2_400_000;
    read_some(&mut src);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    // The second window delivers half the rate.
    src.window_start = Some(Instant::now() - RATE_WINDOW);
    src.window_pairs = 1_200_000;
    read_some(&mut src);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn a_closed_connection_is_a_read_error_naming_the_server() {
    let f = fake(Script {
        stream_for: Duration::from_millis(600),
        ..streaming(240_000.0, 15)
    });
    let port = f.port;
    let mut src = RtlTcpIqSource::connect(cfg(port, 240_000)).unwrap();
    let mut buf = vec![Complex32::default(); 4_096];
    let err = loop {
        match src.read(&mut buf) {
            Ok(_) => {}
            Err(e) => break e,
        }
    };
    assert_eq!(
        err.to_string(),
        format!("rtl_tcp 127.0.0.1:{port} closed the connection")
    );
    assert!(!crate::is_no_usable_samples(&err));
    f.join.join().unwrap();
}

#[test]
fn a_silent_stream_reports_a_stall_then_no_usable_samples() {
    let f = fake(Script {
        stream_for: Duration::from_millis(600),
        then: Then::Silent(Duration::from_secs(20)),
        ..streaming(240_000.0, 15)
    });
    let mut src = RtlTcpIqSource::connect(cfg(f.port, 240_000)).unwrap();
    let mut buf = vec![Complex32::default(); 4_096];
    let mut stalled = false;
    let err = loop {
        match src.read(&mut buf) {
            Ok(0) => {
                if src.take_stalled() {
                    stalled = true;
                }
            }
            Ok(_) => assert!(!stalled, "samples after the stall"),
            Err(e) => break e,
        }
    };
    assert!(stalled, "no soft stall before the hard error");
    assert!(crate::is_no_usable_samples(&err), "{err}");
    assert!(err.to_string().contains("connection stalled"), "{err}");
}

#[test]
fn acquisition_start_offset_is_measured_after_the_settle_window() {
    let f = fake(streaming(240_000.0, 15));
    let entered = Instant::now();
    let src = RtlTcpIqSource::connect(cfg(f.port, 240_000)).unwrap();
    let took = entered.elapsed();
    let offset = src.acquisition_start_offset();
    assert!(offset >= SETTLE, "{offset:?}");
    assert!(offset <= took, "{offset:?} > {took:?}");
}

#[test]
fn check_rate_accepts_dongle_rates_with_a_small_ratio() {
    assert_eq!(check_rate(240_000.0), Ok(192_000));
    assert_eq!(check_rate(1_024_000.0), Ok(768_000));
    assert_eq!(check_rate(1_536_000.0), Ok(1_536_000));
    assert_eq!(check_rate(2_048_000.0), Ok(1_536_000));
    assert_eq!(check_rate(3_200_000.0), Ok(3_072_000));
    assert_eq!(
        check_rate(500_000.0).unwrap_err(),
        "input.rate_hz must be a whole number from 225001 to 300000 or from 900001 to 3200000 when input.type = \"rtl_tcp\" (the rates an RTL2832U takes), got 500000"
    );
    assert!(check_rate(240_000.5).is_err());
    assert!(check_rate(225_000.0).is_err());
    assert!(check_rate(3_200_001.0).is_err());
    assert_eq!(
        check_rate(225_001.0).unwrap_err(),
        "input.rate_hz 225001 has no small ratio to the 192000 S/s manta decodes it at; choose a round rate such as 240000, 1024000 or 2048000"
    );
}

#[test]
fn a_tuner_frequency_outside_32_bits_is_refused_before_connecting() {
    let mut c = cfg(1, 240_000);
    c.freq_hz = 4_300_000_000;
    let err = RtlTcpIqSource::connect(c).err().expect("refused");
    assert!(
        err.to_string().contains("outside 1 to 4294967295 Hz"),
        "{err}"
    );
}

#[test]
fn control_characters_in_the_host_are_escaped_in_messages() {
    let mut c = RtlTcpConfig::new("bad\x1b[2Jhost", 14_050_000, 240_000);
    c.port = 1234;
    assert_eq!(c.server(), "bad\\u{1b}[2Jhost:1234");
    let c = RtlTcpConfig::new("::1", 14_050_000, 240_000);
    assert_eq!(c.server(), "[::1]:1234");
}
