//! MAN-307 acceptance against real child processes and a loopback Protocol 1 radio.
#[path = "man570/daemon.rs"]
mod daemon;
#[path = "common/launch.rs"]
mod launch;
use launch::manta;
// MAN-523: the child daemons bind these ports. `launch::free_ports` drops
// its ephemeral listeners first, and MAN-542 saw a sibling take one
// ("Address already in use", port 38257). The claimed band issues each
// number once per process and keeps cooperating test processes off it.
#[path = "../src/test_ports.rs"]
mod test_ports;

// Only the Unix-gated eight-band recording tests read sidecars.
#[cfg(unix)]
use manta_input::{metadata_path, recording_format::MetadataRecord};
use num_complex::Complex32;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::{Child, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

type IqSamples = Arc<Vec<Vec<Complex32>>>;

const RATE: f64 = 192000.0;
const NAMES: [&str; 4] = ["80m", "40m", "20m", "15m"];
const FREQUENCIES: [u32; 4] = [3525000, 7025000, 14025000, 21025000];
/// K1AW, not W1AW: the shared JSON listener is canonical and never carries
/// W1AW (MAN-635).
const CALLS: [&str; 4] = ["K1AW", "JA1ABC", "DL1ABC", "VK2ABC"];

const RECORD_RATE: f64 = 96_000.0;
const RECORD_RECEIVERS: usize = 8;
const SAMPLES_PER_RECORD_PACKET: usize = 2 * (504 / (6 * RECORD_RECEIVERS + 2));

#[derive(Default)]
struct RecordingScript {
    skip_requested: AtomicBool,
    skip_done: AtomicBool,
    cursor: AtomicUsize,
}

// Encode the absolute sample index in I, without a fixture wrap. The
// sidecar's gap offset can then be checked against the data on both sides.
fn indexed_packet(seq: u32, start: usize) -> [u8; 1032] {
    let mut packet = [0; 1032];
    packet[..4].copy_from_slice(&[0xef, 0xfe, 1, 6]);
    packet[4..8].copy_from_slice(&seq.to_be_bytes());
    let per_frame = SAMPLES_PER_RECORD_PACKET / 2;
    for frame in 0..2 {
        let base = 8 + frame * 512;
        packet[base..base + 3].fill(0x7f);
        for n in 0..per_frame {
            let index = (start + frame * per_frame + n) as i32;
            for rx in 0..RECORD_RECEIVERS {
                let offset = base + 8 + n * (6 * RECORD_RECEIVERS + 2) + rx * 6;
                packet[offset..offset + 3].copy_from_slice(&index.to_be_bytes()[1..]);
            }
        }
    }
    packet
}

fn config(
    path: &Path,
    port: u16,
    count: usize,
    declaration: Option<usize>,
    transforms: bool,
) -> [u16; 3] {
    let ports: [u16; 3] = std::array::from_fn(|_| test_ports::free_port());
    let mut text = format!("[server]\nstation_callsign = \"W1AW\"\nbind_addr = \"127.0.0.1\"\nmetrics_bind_addr = \"127.0.0.1\"\ntelnet_port = {}\njson_port = {}\nmetrics_port = {}\nstatus_interval_secs = 1\n", ports[0], ports[1], ports[2]);
    for i in 0..count {
        let name = NAMES
            .get(i)
            .map_or_else(|| format!("extra{i}"), |s| (*s).to_string());
        let freq = FREQUENCIES[i % 4];
        text += &format!("\n[[input]]\nname = \"{name}\"\ntype = \"hpsdr\"\nhost = \"127.0.0.1\"\nport = {port}\nfreq_hz = {freq}.0\nrate_hz = {RATE}.0\n");
        if i == 0 {
            if let Some(n) = declaration {
                text += &format!("receivers = {n}\n");
            }
        }
        if transforms && i == 1 {
            text += "capture_rate_hz = 48000.0\ncenter_freq_hz = 7100000.0\nfreq_correction_ppm = 100.0\n";
        }
    }
    std::fs::write(path, text).unwrap();
    ports
}

#[derive(Default, Clone, Debug)]
struct Session {
    starts: usize,
    stops: usize,
    count: Option<u8>,
    frequencies: BTreeMap<u8, u32>,
}
struct Radio {
    port: u16,
    samples: Arc<Mutex<Option<IqSamples>>>,
    mode: Arc<AtomicU8>, // 0 malformed, 1 IQ, 2 silent
    stop: Arc<AtomicBool>,
    sessions: Arc<Mutex<BTreeMap<SocketAddr, Session>>>,
    queries: Arc<Mutex<usize>>,
    worker: Option<JoinHandle<()>>,
}
fn fixture() -> IqSamples {
    static SAMPLES: OnceLock<IqSamples> = OnceLock::new();
    SAMPLES
        .get_or_init(|| {
            Arc::new(
                CALLS
                    .iter()
                    .enumerate()
                    .map(|(i, call)| {
                        let mut spec = manta_testkit::vectors::VectorSpec {
                            fs: RATE,
                            duration_s: 24.0,
                            noise_seed: 701 + i as u64,
                            ..manta_testkit::vectors::v1()
                        };
                        spec.signals[0].text = format!("CQ CQ DE {call} {call} K");
                        manta_testkit::vectors::render(&spec).unwrap().samples
                    })
                    .collect(),
            )
        })
        .clone()
}
fn iq_packet(receivers: usize, seq: u32, start: usize, samples: &[Vec<Complex32>]) -> [u8; 1032] {
    let mut packet = [0; 1032];
    packet[..4].copy_from_slice(&[0xef, 0xfe, 1, 6]);
    packet[4..8].copy_from_slice(&seq.to_be_bytes());
    let per_frame = 504 / (6 * receivers + 2);
    for frame in 0..2 {
        let base = 8 + frame * 512;
        packet[base..base + 3].fill(0x7f);
        for n in 0..per_frame {
            for rx in 0..receivers {
                let sample = samples[rx % samples.len()]
                    [(start + frame * per_frame + n) % samples[rx % samples.len()].len()];
                let offset = base + 8 + n * (6 * receivers + 2) + rx * 6;
                for (component, value) in [sample.re, sample.im].into_iter().enumerate() {
                    let signed = (value.clamp(-0.99999, 0.99999) * 8388608.0).round() as i32;
                    packet[offset + component * 3..offset + component * 3 + 3]
                        .copy_from_slice(&signed.to_be_bytes()[1..]);
                }
            }
        }
    }
    packet
}
/// A scheduling delay must stretch delivery, not become a burst: owing more
/// than `max_debt` of samples would machine-gun up to 64 packets per loop
/// iteration and can overflow the receive path, losing samples for good.
/// Falling behind wall time is harmless — the decoder consumes by sample
/// count — so the debt is dropped, never repaid.
fn clamp_due(due: Instant, now: Instant, max_debt: Duration) -> Instant {
    match now.checked_sub(max_debt) {
        Some(floor) if due < floor => floor,
        _ => due,
    }
}
impl Radio {
    fn start(capacity: Option<u8>, samples: Option<IqSamples>) -> Self {
        Self::start_with_script(capacity, samples, None)
    }

    fn start_with_script(
        capacity: Option<u8>,
        samples: Option<IqSamples>,
        recording_script: Option<Arc<RecordingScript>>,
    ) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let port = socket.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let mode = Arc::new(AtomicU8::new(0));
        let sessions = Arc::new(Mutex::new(BTreeMap::<SocketAddr, Session>::new()));
        let queries = Arc::new(Mutex::new(0));
        let (sp, mode_thread, records, query_count) = (
            stop.clone(),
            mode.clone(),
            sessions.clone(),
            queries.clone(),
        );
        let samples = Arc::new(Mutex::new(samples));
        let current_samples = samples.clone();
        let script_thread = recording_script.clone();
        let worker = thread::spawn(move || {
            let mut buf = [0; 65536];
            let mut current = None;
            let mut cursor = 0;
            let mut seq = 0u32;
            let mut due = Instant::now();
            while !sp.load(Ordering::Relaxed) {
                while let Ok((n, peer)) = socket.recv_from(&mut buf) {
                    if n == 60 && buf[..3] == [0xef, 0xfe, 2] {
                        *query_count.lock().unwrap() += 1;
                        let mut reply = [0; 60];
                        reply[..3].copy_from_slice(&[0xef, 0xfe, 2]);
                        reply[10] = if capacity.is_some() { 6 } else { 1 };
                        reply[19] = capacity.unwrap_or(0);
                        let _ = socket.send_to(&reply, peer);
                    } else if n == 1032 && buf[..4] == [0xef, 0xfe, 1, 2] {
                        let mut records = records.lock().unwrap();
                        let record = records.entry(peer).or_default();
                        for offset in [8, 520] {
                            assert_eq!(&buf[offset..offset + 3], &[0x7f; 3]);
                            let address = buf[offset + 3] >> 1;
                            if address == 0 {
                                record.count = Some(((buf[offset + 7] >> 3) & 7) + 1);
                            }
                            if (2..=8).contains(&address) {
                                record.frequencies.insert(
                                    address - 2,
                                    u32::from_be_bytes(
                                        buf[offset + 4..offset + 8].try_into().unwrap(),
                                    ),
                                );
                            }
                        }
                    } else if n == 60 && buf[..3] == [0xef, 0xfe, 4] {
                        if buf[3] == 1 {
                            records.lock().unwrap().entry(peer).or_default().starts += 1;
                            if current != Some(peer) {
                                cursor = 0;
                                seq = 0;
                                due = Instant::now();
                            }
                            current = Some(peer);
                        } else {
                            records.lock().unwrap().entry(peer).or_default().stops += 1;
                            if current == Some(peer) {
                                current = None;
                            }
                        }
                    }
                }
                if let Some(peer) = current {
                    let mode = mode_thread.load(Ordering::Relaxed);
                    if mode == 0 && Instant::now() >= due {
                        let _ = socket.send_to(&[0xff; 1032], peer);
                        due = Instant::now() + Duration::from_millis(20);
                    } else if mode == 1 {
                        let samples = current_samples.lock().unwrap().clone();
                        if samples.is_some() || script_thread.is_some() {
                            let receivers = records.lock().unwrap()[&peer].count.unwrap() as usize;
                            let per_packet = 2 * (504 / (6 * receivers + 2));
                            const MAX_SEND_DEBT: Duration = Duration::from_millis(10);
                            due = clamp_due(due, Instant::now(), MAX_SEND_DEBT);
                            // Beyond the debt clamp above, each burst stays
                            // bounded so control/stop traffic is serviced
                            // even when the runner falls behind wall time.
                            for _ in 0..64 {
                                if Instant::now() < due {
                                    break;
                                }
                                if let Some(script) = &script_thread {
                                    if script.skip_requested.swap(false, Ordering::SeqCst) {
                                        seq = seq.wrapping_add(100);
                                        cursor += 100 * SAMPLES_PER_RECORD_PACKET;
                                        script.skip_done.store(true, Ordering::SeqCst);
                                        due += Duration::from_secs_f64(
                                            100.0 * SAMPLES_PER_RECORD_PACKET as f64 / RECORD_RATE,
                                        );
                                        break;
                                    }
                                }
                                let packet = if script_thread.is_some() {
                                    indexed_packet(seq, cursor)
                                } else {
                                    iq_packet(receivers, seq, cursor, samples.as_ref().unwrap())
                                };
                                let _ = socket.send_to(&packet, peer);
                                seq = seq.wrapping_add(1);
                                cursor += per_packet;
                                if let Some(script) = &script_thread {
                                    script.cursor.store(cursor, Ordering::SeqCst);
                                }
                                let rate = if script_thread.is_some() {
                                    RECORD_RATE
                                } else {
                                    RATE
                                };
                                due += Duration::from_secs_f64(per_packet as f64 / rate);
                            }
                        }
                    } else if mode == 2 {
                        due = Instant::now();
                    }
                }
                thread::sleep(Duration::from_micros(200));
            }
        });
        Self {
            port,
            samples,
            mode,
            stop,
            sessions,
            queries,
            worker: Some(worker),
        }
    }
    fn started_session(&self) -> Session {
        // The daemon's listening log does not acknowledge UDP delivery.
        // Wait for this fixture to observe START before inspecting it.
        wait_until(
            Duration::from_secs(15),
            || !self.generations().is_empty(),
            || {
                format!(
                    "radio has not received START: {:?}",
                    self.sessions.lock().unwrap()
                )
            },
        );
        self.generations()[0].clone()
    }

    fn generations(&self) -> Vec<Session> {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.starts > 0)
            .cloned()
            .collect()
    }
}
impl Drop for Radio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

struct Daemon {
    child: Child,
    output: Arc<Mutex<Vec<serde_json::Value>>>,
    errors: Arc<Mutex<String>>,
    readers: Vec<JoinHandle<()>>,
}
impl Daemon {
    fn start(path: &Path) -> Self {
        let mut child = manta()
            .args(["run", "--json", "--config"])
            .arg(path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = Arc::new(Mutex::new(Vec::new()));
        let errors = Arc::new(Mutex::new(String::new()));
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let out = output.clone();
        let err = errors.clone();
        let readers = vec![
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                        if let Some(spot) = value.get("spot") {
                            out.lock().unwrap().push(spot.clone());
                        }
                    }
                }
            }),
            thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    *err.lock().unwrap() += &(line + "\n");
                }
            }),
        ];
        Self {
            child,
            output,
            errors,
            readers,
        }
    }
    fn ready(&self) {
        wait_until(
            Duration::from_secs(15),
            || self.errors.lock().unwrap().contains("manta: listening on"),
            || self.errors.lock().unwrap().clone(),
        );
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
    }
}
fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool, why: impl Fn() -> String) {
    let deadline = Instant::now() + timeout;
    while !condition() {
        assert!(Instant::now() < deadline, "deadline: {}", why());
        thread::sleep(Duration::from_millis(30));
    }
}
/// Waits for `condition`, tolerating slowness: the clock that can fail the
/// wait is reset whenever `progress()` returns a new value, and a hard
/// `ceiling` bounds the total. A total stall fails after `idle` — exactly
/// as fast as today's fixed budget — so real breakage still fails.
fn wait_until_progress<P: PartialEq + Clone + std::fmt::Debug>(
    idle: Duration,
    ceiling: Duration,
    mut progress: impl FnMut() -> P,
    mut condition: impl FnMut() -> bool,
    why: impl Fn() -> String,
) {
    let start = Instant::now();
    let hard_deadline = start + ceiling;
    let mut last = progress();
    let mut last_progress_at = start;
    while !condition() {
        let now = Instant::now();
        let current = progress();
        if current != last {
            last = current;
            last_progress_at = now;
        }
        assert!(
            now - last_progress_at < idle,
            "no progress for {:?} (last: {:?}, elapsed {:?}): {}",
            idle,
            last,
            now - start,
            why()
        );
        assert!(
            now < hard_deadline,
            "progressed but goal unmet within {:?} ceiling (last: {:?}): {}",
            ceiling,
            last,
            why()
        );
        thread::sleep(Duration::from_millis(30));
    }
}
/// The two multi-receiver decode tests each run a 4x192 kHz daemon; on a
/// 3-4 vCPU CI runner they saturate the box when run concurrently and the
/// spot waits starve (MAN-454). Heavy tests take this for their whole body.
static HEAVY: Mutex<()> = Mutex::new(());
/// Every input-loss series the wait diagnostics print: queue drops, kernel
/// datagram drops, and gap events. Under the macOS starvation flake the
/// queue series stays at zero while the kernel drops the datagrams, so a
/// failure that prints only the queue series cannot say what happened
/// (MAN-558, MAN-572).
fn input_loss_lines(metrics: &str) -> Vec<String> {
    const PREFIXES: [&str; 3] = [
        "manta_input_queue_dropped_samples_total",
        "manta_input_dropped_packets_total",
        "manta_input_gaps_detected_total",
    ];
    metrics
        .lines()
        .filter(|line| PREFIXES.iter().any(|prefix| line.starts_with(prefix)))
        .map(|line| line.to_string())
        .collect()
}

#[cfg(unix)]
fn recorded_eight_band_loss() -> (Vec<Vec<MetadataRecord>>, Vec<Vec<u8>>, String) {
    let _heavy = HEAVY.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let script = Arc::new(RecordingScript::default());
    let radio = Radio::start_with_script(Some(8), None, Some(script.clone()));
    radio.mode.store(1, Ordering::SeqCst);
    let names = ["80m", "40m", "30m", "20m", "17m", "15m", "12m", "10m"];
    let frequencies = [
        3_525_000, 7_025_000, 10_125_000, 14_025_000, 18_100_000, 21_025_000, 24_900_000,
        28_025_000,
    ];
    let mut config = String::from(
        "[server]\nstation_callsign = \"W1AW\"\n\
        bind_addr = \"127.0.0.1\"\nmetrics_bind_addr = \"127.0.0.1\"\n\
        telnet_port = 0\njson_port = 0\nmetrics_port = 0\nstatus_interval_secs = 1\n",
    );
    let paths: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let path = dir.path().join(format!("{name}.cf32"));
            config.push_str(&format!(
                "\n[[input]]\nname = \"{name}\"\ntype = \"hpsdr\"\n\
                 host = \"127.0.0.1\"\nport = {}\nprotocol = \"1\"\n\
                 freq_hz = {}.0\nrate_hz = {RECORD_RATE:.1}\n\
                 record_iq = \"{}\"\n",
                radio.port,
                frequencies[i],
                path.display()
            ));
            if i == 0 {
                config.push_str("receivers = 8\n");
            }
            path
        })
        .collect();
    let config_path = dir.path().join("manta.toml");
    std::fs::write(&config_path, config).unwrap();
    let mut command = manta();
    command.args(["run", "--config"]).arg(&config_path);
    let mut daemon = daemon::spawn_daemon_reporting_ports(command, Duration::from_secs(30));
    radio.started_session();
    wait_until(
        Duration::from_secs(15),
        || script.cursor.load(Ordering::SeqCst) > 2 * RECORD_RATE as usize,
        || {
            format!(
                "radio cursor {}; {}",
                script.cursor.load(Ordering::SeqCst),
                daemon.stderr_so_far()
            )
        },
    );
    script.skip_requested.store(true, Ordering::SeqCst);
    wait_until(
        Duration::from_secs(5),
        || script.skip_done.load(Ordering::SeqCst),
        || {
            format!(
                "radio did not inject the wire gap: {}",
                daemon.stderr_so_far()
            )
        },
    );
    let metric_name = "manta_input_lost_samples_total";
    // The production HTTP listener permits 60 requests/minute per IP, so
    // poll inside that quota and keep the scrape that proved the counts.
    let deadline = Instant::now() + Duration::from_secs(15);
    let metrics = loop {
        let body = request(daemon.ports.metrics, "/metrics");
        if names.iter().all(|name| {
            body.lines()
                .any(|line| line == format!("{metric_name}{{source=\"{name}\"}} 2000"))
        }) {
            break body;
        }
        assert!(
            Instant::now() < deadline,
            "loss metrics missing: {body}; {}",
            daemon.stderr_so_far()
        );
        thread::sleep(Duration::from_millis(1200));
    };
    // The ordinary signal drain must finalize each sidecar before inspection.
    assert_eq!(
        unsafe { libc::kill(daemon.child().id() as i32, libc::SIGTERM) },
        0
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = daemon.child().try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "daemon failed to stop: {}",
            daemon.stderr_so_far()
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "{status:?}: {}",
        daemon.stderr_after_eof(Duration::from_secs(5))
    );
    let records = paths
        .iter()
        .map(|path| {
            std::fs::read_to_string(metadata_path(path))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        })
        .collect();
    let bytes = paths
        .iter()
        .map(|path| std::fs::read(path).unwrap())
        .collect();
    (records, bytes, metrics)
}

#[cfg(unix)]
#[test]
fn eight_protocol_1_recordings_preserve_the_position_and_size_of_wire_loss() {
    let (records, bytes, _) = recorded_eight_band_loss();
    for (band, (records, bytes)) in records.iter().zip(&bytes).enumerate() {
        let gaps: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                MetadataRecord::Gap {
                    before_sample,
                    missing_samples,
                    ..
                } => Some((*before_sample, *missing_samples)),
                _ => None,
            })
            .collect();
        assert_eq!(gaps.len(), 1, "band {band}: {records:?}");
        let (before, missing) = gaps[0];
        assert_eq!(missing, 2_000, "band {band}");
        let Some(MetadataRecord::End { sample_count, .. }) = records.last() else {
            panic!("band {band}: no finalized end record: {records:?}");
        };
        assert_eq!(bytes.len() as u64, sample_count * 8, "band {band}");
        assert!(
            before > 0 && before < *sample_count,
            "band {band}: {records:?}"
        );
        let index_at = |sample: usize| {
            let base = sample * 8;
            let value = f32::from_le_bytes(bytes[base..base + 4].try_into().unwrap());
            (value * 8_388_607.0).round() as i64
        };
        let first_index = index_at(0);
        let after_index = index_at(before as usize);
        assert_eq!(
            after_index - first_index - 2_000,
            before as i64,
            "band {band}"
        );
        assert_eq!(
            after_index - index_at(before as usize - 1),
            2_001,
            "band {band}"
        );
    }
}

#[cfg(unix)]
#[test]
fn eight_protocol_1_recordings_count_lost_samples_per_band() {
    let (_, _, metrics) = recorded_eight_band_loss();
    for name in ["80m", "40m", "30m", "20m", "17m", "15m", "12m", "10m"] {
        assert!(
            metrics.lines().any(|line| {
                line == format!("manta_input_lost_samples_total{{source=\"{name}\"}} 2000")
            }),
            "{name}: {metrics}"
        );
    }
}
fn request(port: u16, path: &str) -> String {
    let Ok(mut stream) = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(200),
    ) else {
        return String::new();
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let _ = write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    );
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}
fn wait_for_health(port: u16, expected: &[(&str, bool)], timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let health = request(port, "/healthz");
        if expected.iter().all(|(name, up)| {
            health.contains(&format!(
                "source {name}: {}",
                if *up { "healthy" } else { "unhealthy" }
            ))
        }) {
            return;
        }
        assert!(Instant::now() < deadline, "health deadline: {health}");
        // The production HTTP listener permits 60 requests/minute per IP.
        thread::sleep(Duration::from_millis(1200));
    }
}

fn run_output(path: &Path, verb: &[&str]) -> Output {
    // Reap even if the deadline assertion fails.
    let mut child = manta()
        .args(verb)
        .arg("--config")
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "startup did not finish: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
}
fn assert_allocation(session: &Session, frequencies: &[u32]) {
    assert_eq!(session.count, Some(frequencies.len() as u8), "{session:?}");
    assert_eq!(
        session.frequencies,
        frequencies
            .iter()
            .enumerate()
            .map(|(i, &f)| (i as u8, f))
            .collect()
    );
}

#[test]
fn four_bands_tune_four_receivers_and_share_stdout_json_and_health() {
    let _heavy = HEAVY.lock().unwrap_or_else(|p| p.into_inner());
    let radio = Radio::start(Some(4), Some(fixture()));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("manta.toml");
    let ports = config(&path, radio.port, 4, None, false);
    let daemon = Daemon::start(&path);
    daemon.ready();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let metrics = request(ports[2], "/metrics");
        let malformed = metrics
            .lines()
            .find_map(|line| {
                line.strip_prefix("manta_input_malformed_packets_total{source=\"80m\"} ")
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .unwrap_or(0);
        if malformed > 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "malformed packets must be counted before the health assertion"
        );
        thread::sleep(Duration::from_millis(1200));
    }
    let health = request(ports[2], "/healthz");
    for name in NAMES {
        assert!(
            health.contains(&format!("source {name}: unhealthy")),
            "{health}"
        );
    }
    let stream = TcpStream::connect(("127.0.0.1", ports[1])).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let json_stop = Arc::new(AtomicBool::new(false));
    let stop = json_stop.clone();
    let (tx, rx) = mpsc::channel();
    let json = thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        while !stop.load(Ordering::Relaxed) {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                        let _ = tx.send(value);
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
    });
    // A guard joins the listener reader even if an assertion below unwinds.
    struct ReaderGuard(Arc<AtomicBool>, Option<JoinHandle<()>>);
    impl Drop for ReaderGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
            if let Some(t) = self.1.take() {
                let _ = t.join();
            }
        }
    }
    let _reader = ReaderGuard(json_stop, Some(json));
    radio.mode.store(1, Ordering::Relaxed);
    wait_until_progress(
        Duration::from_secs(80),
        Duration::from_secs(300),
        || -> Vec<String> {
            let spots = daemon.output.lock().unwrap();
            let mut calls: Vec<String> = spots
                .iter()
                .filter_map(|s| s["dxCall"].as_str().map(str::to_string))
                .collect();
            calls.sort();
            calls.dedup();
            calls
        },
        || {
            let spots = daemon.output.lock().unwrap();
            CALLS
                .iter()
                .all(|call| spots.iter().any(|s| s["dxCall"] == *call))
        },
        || {
            format!(
                "spots {:?}; input loss {}; {}",
                daemon.output.lock().unwrap(),
                input_loss_lines(&request(ports[2], "/metrics")).join("; "),
                daemon.errors.lock().unwrap()
            )
        },
    );
    for (i, call) in CALLS.iter().enumerate() {
        let spots = daemon.output.lock().unwrap();
        let spot = spots.iter().find(|s| s["dxCall"] == *call).unwrap();
        assert!(
            (spot["frequency"].as_f64().unwrap() - (f64::from(FREQUENCIES[i]) + 12340.0)).abs()
                < 100.0,
            "{spot}"
        );
    }
    let mut shared = BTreeSet::new();
    wait_until(
        Duration::from_secs(10),
        || {
            while let Ok(value) = rx.try_recv() {
                if let Some(call) = value["dxCall"].as_str() {
                    shared.insert(call.to_string());
                }
            }
            CALLS.iter().all(|call| shared.contains(*call))
        },
        || "shared JSON listener missed a band".into(),
    );
    let body = request(ports[2], "/metrics");
    for name in NAMES {
        assert!(
            body.contains(&format!("manta_source_health{{source=\"{name}\"}} 1")),
            "{body}"
        );
        assert!(
            body.contains(&format!(
                "manta_input_queue_dropped_samples_total{{source=\"{name}\"}} "
            )),
            "{body}"
        );
    }
    let health = request(ports[2], "/healthz");
    for name in NAMES {
        assert!(
            health.contains(&format!("source {name}: healthy")),
            "{health}"
        );
    }
    let sessions = radio.generations();
    assert_eq!(sessions.len(), 1);
    assert_allocation(&sessions[0], &FREQUENCIES);
    assert_eq!(*radio.queries.lock().unwrap(), 1);
}

#[test]
fn a_started_session_waits_for_the_radio_to_receive_start() {
    let radio = Radio::start(None, None);
    let port = radio.port;
    let sender = thread::spawn(move || {
        // Listening readiness in the daemon can precede the fixture's
        // receipt of START. Delay that receipt independently of readiness.
        thread::sleep(Duration::from_millis(100));
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut start = [0; 60];
        start[..4].copy_from_slice(&[0xef, 0xfe, 4, 1]);
        socket.send_to(&start, ("127.0.0.1", port)).unwrap();
    });
    let session = radio.started_session();
    sender.join().unwrap();
    assert_eq!(session.starts, 1);
}

#[test]
fn six_bands_on_four_hardware_receivers_refuse_before_control_or_listeners() {
    for declaration in [None, Some(6)] {
        let radio = Radio::start(Some(4), None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("six.toml");
        let ports = config(&path, radio.port, 6, declaration, false);
        let output = run_output(&path, &["run"]);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.lines().any(|l| l == format!("error: input \"80m\" failed to open: HPSDR radio at 127.0.0.1:{} has 4 receivers; 6 bands are configured", radio.port)), "{error}");
        assert!(radio.sessions.lock().unwrap().is_empty());
        for port in ports {
            assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
        }
    }
}

#[test]
fn declared_capacity_refuses_offline_and_unknown_capacity_requires_fallback() {
    let radio = Radio::start(None, None);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("six.toml");
    config(&path, radio.port, 6, Some(4), false);
    let output = run_output(&path, &["config", "check"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("declares 4 receivers; 6 bands are configured"));
    assert_eq!(*radio.queries.lock().unwrap(), 0);
    config(&path, radio.port, 4, None, false);
    let output = run_output(&path, &["run"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains(&format!("cannot determine receiver capacity for HPSDR radio at 127.0.0.1:{}; set receivers on input \"80m\" to the count supported by its gateware", radio.port)));
    assert!(radio.sessions.lock().unwrap().is_empty());
    config(&path, radio.port, 4, Some(4), false);
    let daemon = Daemon::start(&path);
    daemon.ready();
    assert_allocation(&radio.started_session(), &FREQUENCIES);
}

#[test]
fn aliases_are_rejected_before_any_radio_control() {
    let radio = Radio::start(Some(4), None);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aliases.toml");
    config(&path, radio.port, 2, None, false);
    let text = std::fs::read_to_string(&path).unwrap();
    let (first, second) = text.split_once("name = \"40m\"").unwrap();
    std::fs::write(
        &path,
        format!(
            "{first}name = \"40m\"{}",
            second.replace("127.0.0.1", "localhost")
        ),
    )
    .unwrap();
    let output = run_output(&path, &["run"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("HPSDR inputs \"80m\" and \"40m\" resolve to the same radio; use the same host and port for all its bands"));
    assert!(radio.sessions.lock().unwrap().is_empty());
}

#[test]
fn selected_check_uses_receiver_zero_and_does_not_probe() {
    let radio = Radio::start(Some(4), Some(fixture()));
    radio.mode.store(1, Ordering::Relaxed);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("four.toml");
    config(&path, radio.port, 4, Some(4), false);
    let output = run_output(&path, &["check", "--input", "20m", "--duration", "1"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(*radio.queries.lock().unwrap(), 0);
    assert_allocation(&radio.generations()[0], &[FREQUENCIES[2]]);
}

#[test]
fn a_radio_outage_preserves_other_radio_output_and_restores_transformed_receivers() {
    let _heavy = HEAVY.lock().unwrap_or_else(|p| p.into_inner());
    let radio = Radio::start(Some(4), Some(fixture()));
    // The independent radio uses a distinct call. It starts with malformed
    // data, then supplies real IQ during the first radio's outage.
    let independent = Radio::start(Some(4), Some(Arc::new(vec![fixture()[3].clone()])));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("recovery.toml");
    let ports = config(&path, radio.port, 2, None, true);
    let text = std::fs::read_to_string(&path).unwrap() + &format!("\n[[input]]\nname = \"independent\"\ntype = \"hpsdr\"\nhost = \"127.0.0.1\"\nport = {}\nfreq_hz = 28025000.0\nrate_hz = 192000.0\n", independent.port);
    std::fs::write(&path, text).unwrap();
    let daemon = Daemon::start(&path);
    daemon.ready();
    radio.mode.store(1, Ordering::Relaxed);
    wait_until_progress(
        Duration::from_secs(70),
        Duration::from_secs(300),
        || daemon.output.lock().unwrap().len(),
        || {
            daemon
                .output
                .lock()
                .unwrap()
                .iter()
                .any(|s| s["dxCall"] == "JA1ABC")
        },
        || {
            format!(
                "spots {:?}; input loss {}; {}",
                daemon.output.lock().unwrap(),
                input_loss_lines(&request(ports[2], "/metrics")).join("; "),
                daemon.errors.lock().unwrap()
            )
        },
    );
    let spot = daemon
        .output
        .lock()
        .unwrap()
        .iter()
        .find(|s| s["dxCall"] == "JA1ABC")
        .unwrap()
        .clone();
    assert!(
        (spot["frequency"].as_f64().unwrap() - 7112340.0 * 1.0001).abs() < 100.0,
        "{spot}"
    );
    assert_eq!(radio.generations().len(), 1);
    radio.mode.store(2, Ordering::Relaxed);
    wait_for_health(
        ports[2],
        &[("80m", false), ("40m", false)],
        Duration::from_secs(20),
    );
    // MAN-533: until this point the independent radio sends only malformed
    // datagrams, longer than the 30 s no-usable-samples window, so it may
    // already have been reopened; count only reopens after it delivers.
    let independent_generations = independent.generations().len();
    independent.mode.store(1, Ordering::Relaxed);
    wait_until_progress(
        Duration::from_secs(70),
        Duration::from_secs(300),
        || daemon.output.lock().unwrap().len(),
        || {
            daemon
                .output
                .lock()
                .unwrap()
                .iter()
                .any(|s| s["dxCall"] == "VK2ABC")
        },
        || {
            format!(
                "spots {:?}; input loss {}; {}",
                daemon.output.lock().unwrap(),
                input_loss_lines(&request(ports[2], "/metrics")).join("; "),
                daemon.errors.lock().unwrap()
            )
        },
    );
    let health = request(ports[2], "/healthz");
    assert!(health.contains("source independent: healthy"), "{health}");
    assert!(health.contains("source 80m: unhealthy"), "{health}");
    *radio.samples.lock().unwrap() =
        Some(Arc::new(vec![fixture()[0].clone(), fixture()[2].clone()]));
    radio.mode.store(1, Ordering::Relaxed);
    wait_for_health(
        ports[2],
        &[("80m", true), ("40m", true)],
        Duration::from_secs(30),
    );
    wait_until_progress(
        Duration::from_secs(70),
        Duration::from_secs(300),
        || daemon.output.lock().unwrap().len(),
        || {
            daemon
                .output
                .lock()
                .unwrap()
                .iter()
                .any(|s| s["dxCall"] == "DL1ABC")
        },
        || {
            format!(
                "spots {:?}; input loss {}; {}",
                daemon.output.lock().unwrap(),
                input_loss_lines(&request(ports[2], "/metrics")).join("; "),
                daemon.errors.lock().unwrap()
            )
        },
    );
    let spot = daemon
        .output
        .lock()
        .unwrap()
        .iter()
        .find(|s| s["dxCall"] == "DL1ABC")
        .unwrap()
        .clone();
    assert!(
        (spot["frequency"].as_f64().unwrap() - 7112340.0 * 1.0001).abs() < 100.0,
        "{spot}"
    );
    let sessions = radio.generations();
    assert!(sessions.len() >= 2);
    for session in &sessions {
        assert_allocation(session, &FREQUENCIES[..2]);
    }
    assert_eq!(
        *radio.queries.lock().unwrap(),
        1,
        "capacity is only queried initially"
    );
    assert_eq!(independent.generations().len(), independent_generations);
    assert!(daemon.errors.lock().unwrap().contains("input 40m: back"));
}

#[test]
fn timed_out_capacity_without_a_declaration_refuses_without_starting() {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("silent.toml");
    config(&path, socket.local_addr().unwrap().port(), 4, None, false);
    let output = run_output(&path, &["run"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot determine receiver capacity"));
    let mut datagram = [0; 65536];
    let (n, _) = socket.recv_from(&mut datagram).unwrap();
    assert_eq!(n, 60);
    assert_eq!(&datagram[..3], &[0xef, 0xfe, 2]);
    assert!(socket.recv_from(&mut datagram).is_err());
}

#[test]
fn failed_startup_retires_another_groups_completed_radio() {
    let opened = Radio::start(Some(4), None);
    let unknown = Radio::start(None, None);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("partial.toml");
    config(&path, opened.port, 2, None, false);
    let mut text = std::fs::read_to_string(&path).unwrap();
    for name in ["other1", "other2"] {
        text += &format!("\n[[input]]\nname = \"{name}\"\ntype = \"hpsdr\"\nhost = \"127.0.0.1\"\nport = {}\nfreq_hz = 21025000.0\nrate_hz = 192000.0\n", unknown.port);
    }
    std::fs::write(&path, text).unwrap();
    let output = run_output(&path, &["run"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("input \"other1\" failed to open"));
    assert!(unknown.sessions.lock().unwrap().is_empty());
    wait_until(
        Duration::from_secs(2),
        // MAN-474 keeps the immediate pair and adds timed stop retries.
        // Exact retry counts depend on scheduling; stale retirement is
        // checked separately by manta-input's replacement-session test.
        || opened.generations().iter().any(|s| s.stops >= 2),
        || format!("{:?}", opened.generations()),
    );
    assert_eq!(opened.generations().len(), 1);
}

fn panic_message(result: &Result<(), Box<dyn std::any::Any + Send>>) -> String {
    let payload = match result {
        Ok(()) => panic!("expected the wait to fail"),
        Err(payload) => payload,
    };
    if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else {
        panic!("panic payload was not a string")
    }
}

#[test]
fn wait_until_progress_returns_when_condition_holds() {
    let mut snapshots = 0;
    wait_until_progress(
        Duration::from_millis(60),
        Duration::from_secs(5),
        || {
            snapshots += 1;
            snapshots
        },
        || true,
        || "condition already holds".into(),
    );
    assert_eq!(snapshots, 1, "an already-met goal must not poll progress");
}

#[test]
fn wait_until_progress_fails_after_idle_with_no_progress() {
    let result = catch_unwind(AssertUnwindSafe(|| {
        wait_until_progress(
            Duration::from_millis(120),
            Duration::from_secs(30),
            || 0usize,
            || false,
            || "spots never arrive".into(),
        );
    }));
    let message = panic_message(&result);
    assert!(message.contains("no progress"), "{message}");
    assert!(message.contains("0"), "last progress snapshot: {message}");
}

#[test]
fn wait_until_progress_outlives_a_fixed_deadline_while_progressing() {
    let idle = Duration::from_millis(200);
    let steps = Arc::new(AtomicUsize::new(0));
    let stepper = steps.clone();
    let start = Instant::now();
    wait_until_progress(
        idle,
        Duration::from_secs(30),
        || stepper.fetch_add(1, Ordering::Relaxed) + 1,
        || steps.load(Ordering::Relaxed) >= 16,
        || "condition holds only after the fixed budget would have failed".into(),
    );
    // 16 polls at ~30 ms is well past `idle`; the old fixed budget would
    // have failed this wait at 200 ms.
    assert!(start.elapsed() >= idle + idle, "{:?}", start.elapsed());
}

#[test]
fn wait_until_progress_fails_at_ceiling_despite_progress() {
    let start = Instant::now();
    let result = catch_unwind(AssertUnwindSafe(|| {
        wait_until_progress(
            Duration::from_millis(100),
            Duration::from_millis(300),
            Instant::now,
            || false,
            || "goal never met".into(),
        );
    }));
    let elapsed = start.elapsed();
    let message = panic_message(&result);
    assert!(message.contains("ceiling"), "{message}");
    assert!(elapsed >= Duration::from_millis(300), "{elapsed:?}");
}

#[test]
fn wait_until_fixed_budget_still_panics() {
    let result = catch_unwind(AssertUnwindSafe(|| {
        wait_until(Duration::from_millis(60), || false, || "never true".into());
    }));
    assert!(panic_message(&result).contains("deadline"));
}

#[test]
fn input_loss_lines_extracts_the_three_loss_series() {
    let body = concat!(
        "# HELP manta_input_queue_dropped_samples_total Samples dropped from a bounded queue.\n",
        "# TYPE manta_input_queue_dropped_samples_total counter\n",
        "manta_input_malformed_packets_total{source=\"80m\"} 3\n",
        "not a metric line at all\n",
        "manta_input_queue_dropped_samples_total{source=\"80m\"} 12\n",
        "manta_input_queue_dropped_samples_total{source=\"40m\"} 0\n",
        "manta_input_dropped_packets_total{source=\"80m\"} 169511\n",
        "manta_input_gaps_detected_total{source=\"40m\"} 10825\n",
    );
    assert_eq!(
        input_loss_lines(body),
        vec![
            "manta_input_queue_dropped_samples_total{source=\"80m\"} 12".to_string(),
            "manta_input_queue_dropped_samples_total{source=\"40m\"} 0".to_string(),
            "manta_input_dropped_packets_total{source=\"80m\"} 169511".to_string(),
            "manta_input_gaps_detected_total{source=\"40m\"} 10825".to_string(),
        ]
    );
    assert!(input_loss_lines("").is_empty());
}

#[test]
fn heavy_guard_admits_one_holder_at_a_time() {
    let holder = HEAVY.lock().unwrap_or_else(|p| p.into_inner());
    let observed = Arc::new(Mutex::new(Vec::<bool>::new()));
    let seen = observed.clone();
    let contender = thread::spawn(move || {
        seen.lock().unwrap().push(HEAVY.try_lock().is_err());
        let held = HEAVY.lock().unwrap_or_else(|p| p.into_inner());
        seen.lock().unwrap().push(true);
        drop(held);
    });
    wait_until(
        Duration::from_secs(5),
        || {
            let seen = observed.lock().unwrap();
            seen.len() == 1 && seen[0]
        },
        || "contender must observe contention while the guard is held".into(),
    );
    drop(holder);
    contender.join().unwrap();
    assert_eq!(*observed.lock().unwrap(), vec![true, true]);
}

#[test]
fn clamp_due_never_owes_more_than_the_debt_cap() {
    let now = Instant::now();
    let cap = Duration::from_millis(10);
    let far_behind = now - Duration::from_secs(5);
    assert_eq!(clamp_due(far_behind, now, cap), now - cap);
    let within_debt = now - cap / 2;
    assert_eq!(clamp_due(within_debt, now, cap), within_debt);
    let ahead = now + Duration::from_secs(1);
    assert_eq!(clamp_due(ahead, now, cap), ahead);
}
