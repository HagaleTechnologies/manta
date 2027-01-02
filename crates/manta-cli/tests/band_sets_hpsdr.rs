//! MAN-687 live band-set, reload and scheduled recording acceptance on a loopback radio.
#![cfg(unix)]
#[path = "common/launch.rs"]
mod launch;
#[path = "../src/test_ports.rs"]
mod test_ports;
use launch::manta;
use manta_input::{metadata_path, partial_metadata_path, read_recording_summary};
use num_complex::Complex32;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RATE: f64 = 48_000.0;
const FREQ: [u32; 8] = [
    3_525_000, 7_025_000, 10_115_000, 14_025_000, 18_075_000, 21_025_000, 24_895_000, 28_025_000,
];

#[derive(Default, Clone, Debug)]
struct Trace {
    peer: Option<SocketAddr>,
    peers: usize,
    starts: usize,
    stops: usize,
    words: BTreeMap<u8, Vec<u32>>,
    receivers: usize,
}
struct Radio {
    port: u16,
    trace: Arc<Mutex<Trace>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
fn fixture() -> Arc<Vec<Vec<Complex32>>> {
    static SAMPLES: OnceLock<Arc<Vec<Vec<Complex32>>>> = OnceLock::new();
    SAMPLES
        .get_or_init(|| {
            Arc::new(
                (0..8)
                    .map(|i| {
                        if i >= 4 {
                            return vec![Complex32::new(0.0, 0.0); 48_000];
                        }
                        let mut spec = manta_testkit::vectors::VectorSpec {
                            fs: RATE,
                            duration_s: 24.0,
                            noise_seed: 687 + i as u64,
                            ..manta_testkit::vectors::v1()
                        };
                        spec.signals[0].text = format!(
                            "CQ CQ DE {} {} K",
                            ["K1AW", "JA1ABC", "DL1ABC", "VK2ABC"][i],
                            ["K1AW", "JA1ABC", "DL1ABC", "VK2ABC"][i]
                        );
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
                    let signed = (value.clamp(-0.99999, 0.99999) * 8_388_608.0).round() as i32;
                    packet[offset + component * 3..offset + component * 3 + 3]
                        .copy_from_slice(&signed.to_be_bytes()[1..]);
                }
            }
        }
    }
    packet
}
impl Radio {
    fn start() -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let port = socket.local_addr().unwrap().port();
        let trace = Arc::new(Mutex::new(Trace::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let records = trace.clone();
        let stopped = stop.clone();
        let samples = fixture();
        let worker = thread::spawn(move || {
            let mut buf = [0; 1032];
            let mut current = None;
            let mut cursor = 0usize;
            let mut seq = 0u32;
            let mut due = Instant::now();
            while !stopped.load(Ordering::Relaxed) {
                while let Ok((n, peer)) = socket.recv_from(&mut buf) {
                    if n == 60 && buf[..3] == [0xef, 0xfe, 2] {
                        let mut reply = [0; 60];
                        reply[..3].copy_from_slice(&[0xef, 0xfe, 2]);
                        reply[10] = 6;
                        reply[19] = 8;
                        let _ = socket.send_to(&reply, peer);
                    } else if n == 1032 && buf[..4] == [0xef, 0xfe, 1, 2] {
                        let mut rec = records.lock().unwrap();
                        for offset in [8, 520] {
                            let addr = buf[offset + 3] >> 1;
                            if addr == 0 {
                                rec.receivers = (((buf[offset + 7] >> 3) & 7) + 1) as usize;
                            }
                            if let Some(rx) = (2..=8)
                                .contains(&addr)
                                .then(|| addr - 2)
                                .or_else(|| (0x12..=0x16).contains(&addr).then(|| addr - 0x12 + 7))
                            {
                                let hz = u32::from_be_bytes(
                                    buf[offset + 4..offset + 8].try_into().unwrap(),
                                );
                                let history = rec.words.entry(rx).or_default();
                                if history.last() != Some(&hz) {
                                    history.push(hz);
                                }
                            }
                        }
                    } else if n == 60 && buf[..3] == [0xef, 0xfe, 4] {
                        let mut rec = records.lock().unwrap();
                        if rec.peer != Some(peer) {
                            rec.peers += 1;
                            rec.peer = Some(peer);
                        }
                        if buf[3] == 1 {
                            rec.starts += 1;
                            current = Some(peer);
                            cursor = 0;
                            seq = 0;
                            due = Instant::now();
                        } else {
                            rec.stops += 1;
                            current = None;
                        }
                    }
                }
                if let Some(peer) = current {
                    let receivers = records.lock().unwrap().receivers;
                    if receivers > 0 {
                        due = due.max(Instant::now() - Duration::from_millis(10));
                        for _ in 0..64 {
                            if Instant::now() < due {
                                break;
                            }
                            let packet = iq_packet(receivers, seq, cursor, &samples);
                            let _ = socket.send_to(&packet, peer);
                            seq = seq.wrapping_add(1);
                            let count = 2 * (504 / (6 * receivers + 2));
                            cursor += count;
                            due += Duration::from_secs_f64(count as f64 / RATE);
                        }
                    }
                }
                thread::sleep(Duration::from_micros(200));
            }
        });
        Self {
            port,
            trace,
            stop,
            worker: Some(worker),
        }
    }
    fn trace(&self) -> Trace {
        self.trace.lock().unwrap().clone()
    }
}
impl Drop for Radio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
struct Daemon {
    child: Child,
    stderr: Arc<Mutex<String>>,
    spots: Arc<Mutex<Vec<serde_json::Value>>>,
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
        let stderr = Arc::new(Mutex::new(String::new()));
        let spots = Arc::new(Mutex::new(Vec::new()));
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let s = stderr.clone();
        let p = spots.clone();
        let readers = vec![
            thread::spawn(move || {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                        if let Some(spot) = v.get("spot") {
                            p.lock().unwrap().push(spot.clone());
                        }
                    }
                }
            }),
            thread::spawn(move || {
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    s.lock().unwrap().push_str(&(line + "\n"));
                }
            }),
        ];
        Self {
            child,
            stderr,
            spots,
            readers,
        }
    }
    fn ready(&self) {
        wait(
            Duration::from_secs(20),
            || self.stderr.lock().unwrap().contains("manta: listening"),
            || self.stderr.lock().unwrap().clone(),
        );
    }
    fn signal(&self, signal: libc::c_int) {
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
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
fn wait(timeout: Duration, mut predicate: impl FnMut() -> bool, why: impl Fn() -> String) {
    let end = Instant::now() + timeout;
    while !predicate() {
        assert!(Instant::now() < end, "deadline: {}", why());
        thread::sleep(Duration::from_millis(50));
    }
}
fn utc_hhmm(when: SystemTime) -> String {
    let minute = when.duration_since(UNIX_EPOCH).unwrap().as_secs() / 60 % (24 * 60);
    format!("{:02}:{:02}", minute / 60, minute % 60)
}
fn utc_date(when: SystemTime) -> String {
    let z = (when.duration_since(UNIX_EPOCH).unwrap().as_secs() / 86_400) as i64 + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}{month:02}{day:02}")
}
fn seed_history(dir: &Path, band: &str, hz: u32, hours: u64) {
    let yesterday = SystemTime::now() - Duration::from_secs(86_400);
    let folder = dir.join(utc_date(yesterday));
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join(format!("old{band}_1200.cf32.meta.jsonl"));
    let start = yesterday.duration_since(UNIX_EPOCH).unwrap().as_secs();
    let header = serde_json::json!({
        "type":"header", "schema":"manta-iq.v1", "sample_format":"cf32_le",
        "sample_rate_hz":RATE, "center_freq_hz":hz as f64,
        "start_unix_seconds":start, "start_nanoseconds":0,
        "rf_passband_hz":[-RATE/2.0,RATE/2.0], "trusted_band_hz":null,
        "analytic_guard_hz":0.0, "band":band
    });
    let end =
        serde_json::json!({"type":"end","sample_count":hours*3600*RATE as u64,"reason":"stopped"});
    std::fs::write(path, format!("{header}\n{end}\n")).unwrap();
}
fn config(
    path: &Path,
    radio: &Radio,
    count: usize,
    recording: Option<&str>,
    band_sets: Option<&str>,
    record_others: bool,
) -> u16 {
    let ports: [u16; 3] = std::array::from_fn(|_| test_ports::free_port());
    let mut text = format!(
        "[server]\nstation_callsign = \"W1AW\"\nbind_addr = \"127.0.0.1\"\nmetrics_bind_addr = \"127.0.0.1\"\ntelnet_port = {}\njson_port = {}\nmetrics_port = {}\nstatus_interval_secs = 1\n",
        ports[0], ports[1], ports[2]
    );
    for (i, freq) in FREQ.iter().enumerate().take(count) {
        text.push_str(&format!("\n[[input]]\nname = \"rx{}\"\ntype = \"hpsdr\"\nhost = \"127.0.0.1\"\nport = {}\nfreq_hz = {}.0\nrate_hz = {RATE}\n",i+1,radio.port,freq));
        if record_others && i != 2 {
            text.push_str(&format!(
                "record_iq = \"{}\"\n",
                path.parent()
                    .unwrap()
                    .join(format!("rx{}.cf32", i + 1))
                    .display()
            ));
        }
    }
    if let Some(sets) = band_sets {
        text.push_str(sets);
    }
    if let Some(rec) = recording {
        text.push_str(rec);
    }
    std::fs::write(path, text).unwrap();
    ports[2]
}
fn http(port: u16, route: &str) -> String {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return String::new();
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let _ = write!(
        stream,
        "GET {route} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    );
    let mut text = String::new();
    let _ = stream.read_to_string(&mut text);
    text
}
fn selection_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(days) = std::fs::read_dir(dir) {
        for day in days.flatten() {
            if let Ok(entries) = std::fs::read_dir(day.path()) {
                files.extend(entries.flatten().map(|e| e.path()).filter(|p| {
                    p.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .starts_with("selection_")
                        && p.extension().is_some_and(|e| e == "json")
                }));
            }
        }
    }
    files.sort();
    files
}

fn chunk_pair_exists(chunk: &Path) -> bool {
    chunk.exists() && (partial_metadata_path(chunk).exists() || metadata_path(chunk).exists())
}

/// Each daemon test here decodes four or eight loopback receivers. Run
/// together on a 3-4 vCPU CI runner they saturate it: receivers lose
/// samples (a spliced gap near SIGHUP) and the spot waits starve, as in
/// multi_input_hpsdr.rs (MAN-454). Each daemon test holds this for its
/// whole body.
static HEAVY: Mutex<()> = Mutex::new(());

#[test]
fn single_hpsdr_switches_to_night_without_restarting() {
    let _heavy = HEAVY.lock().unwrap_or_else(|p| p.into_inner());
    let radio = Radio::start();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("manta.toml");
    let soonest = SystemTime::now() + Duration::from_secs(25);
    let next = UNIX_EPOCH
        + Duration::from_secs(
            soonest
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                .div_ceil(60)
                * 60,
        );
    let day = utc_hhmm(next + Duration::from_secs(30 * 60));
    let night = utc_hhmm(next);
    std::fs::write(&path, format!("[input]\nname='rx1'\ntype='hpsdr'\nhost='127.0.0.1'\nport={}\nprotocol='1'\nfreq_hz=14050000.0\nrate_hz=48000.0\n[[band_set]]\nname='day'\nat_utc='{day}'\nreceivers={{rx1=14050000}}\n[[band_set]]\nname='night'\nat_utc='{night}'\nreceivers={{rx1=7050000}}\n", radio.port)).unwrap();
    let daemon = Daemon::start(&path);
    daemon.ready();
    wait(
        Duration::from_secs(10),
        || {
            daemon
                .stderr
                .lock()
                .unwrap()
                .contains("ready: decoding source=rx1")
        },
        || daemon.stderr.lock().unwrap().clone(),
    );
    assert!(
        SystemTime::now() < next,
        "daemon was not ready before switch"
    );
    wait(
        next.duration_since(SystemTime::now()).unwrap_or_default(),
        || {
            radio
                .trace()
                .words
                .get(&0)
                .is_some_and(|w| w == &[14_050_000])
        },
        || format!("{:?}", radio.trace()),
    );
    wait(
        Duration::from_secs(10) + next.duration_since(SystemTime::now()).unwrap_or_default(),
        || {
            radio
                .trace()
                .words
                .get(&0)
                .is_some_and(|w| w.contains(&7_050_000))
        },
        || format!("{:?}; {}", radio.trace(), daemon.stderr.lock().unwrap()),
    );
    let trace = radio.trace();
    assert_eq!((trace.peers, trace.starts, trace.stops), (1, 1, 0));
    assert_eq!(trace.words.get(&0).unwrap(), &vec![14_050_000, 7_050_000]);
    wait(
        Duration::from_secs(10),
        || {
            daemon
                .stderr
                .lock()
                .unwrap()
                .contains(&format!("band set \"night\" takes effect at {night} UTC"))
        },
        || daemon.stderr.lock().unwrap().clone(),
    );
}

#[test]
fn single_hpsdr_records_across_a_chunk_boundary() {
    let _heavy = HEAVY.lock().unwrap_or_else(|p| p.into_inner());
    let radio = Radio::start();
    let dir = tempfile::tempdir().unwrap();
    let captures = dir.path().join("captures");
    std::fs::create_dir(&captures).unwrap();
    let path = dir.path().join("manta.toml");
    std::fs::write(&path, format!("[[input]]\nname='rx1'\ntype='hpsdr'\nhost='127.0.0.1'\nport={}\nprotocol='1'\nfreq_hz=14050000.0\nrate_hz=48000.0\n[recording]\ndir='captures'\nmax_bands=1\nchunk_minutes=1\nmin_free_gb=0\n", radio.port)).unwrap();
    let start = SystemTime::now() + Duration::from_secs(25);
    let next = UNIX_EPOCH
        + Duration::from_secs(
            start
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                .div_ceil(60)
                * 60,
        );
    let mut daemon = Daemon::start(&path);
    daemon.ready();
    wait(
        Duration::from_secs(10),
        || {
            daemon
                .stderr
                .lock()
                .unwrap()
                .contains("ready: decoding source=rx1")
        },
        || daemon.stderr.lock().unwrap().clone(),
    );
    wait(
        Duration::from_secs(10),
        || daemon.stderr.lock().unwrap().contains("input rx1:"),
        || daemon.stderr.lock().unwrap().clone(),
    );
    wait(
        Duration::from_secs(15) + next.duration_since(SystemTime::now()).unwrap_or_default(),
        || selection_files(&captures).len() >= 2,
        || daemon.stderr.lock().unwrap().clone(),
    );
    thread::sleep(Duration::from_secs(2));
    daemon.signal(libc::SIGINT);
    wait(
        Duration::from_secs(15),
        || daemon.child.try_wait().unwrap().is_some(),
        || daemon.stderr.lock().unwrap().clone(),
    );
    let mut pairs = Vec::new();
    for day in std::fs::read_dir(&captures).unwrap().flatten() {
        for file in std::fs::read_dir(day.path()).unwrap().flatten() {
            if file.path().extension().is_some_and(|e| e == "cf32") {
                pairs.push(file.path());
            }
        }
    }
    assert!(pairs.len() >= 2, "{pairs:?}");
    for pair in pairs {
        let summary = read_recording_summary(&pair).unwrap();
        assert!(summary.sample_count > 0);
        assert_eq!(
            std::fs::metadata(&pair).unwrap().len(),
            summary.sample_count * 8
        );
    }
}

#[test]
fn a_night_band_set_takes_over_at_its_minute_without_a_restart() {
    let _heavy = HEAVY.lock().unwrap_or_else(|p| p.into_inner());
    let radio = Radio::start();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("manta.toml");
    // The first minute boundary at least 25 s away, so the daemon is ready
    // (and on the day set) before the night set takes over.
    let soonest = SystemTime::now() + Duration::from_secs(25);
    let next = UNIX_EPOCH
        + Duration::from_secs(
            soonest
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                .div_ceil(60)
                * 60,
        );
    // Day starts 30 minutes after night (mod 24 h), so day is in effect now.
    let day = utc_hhmm(next + Duration::from_secs(30 * 60));
    let night = utc_hhmm(next);
    let sets = format!(
        "\n[[band_set]]\nname = \"day\"\nat_utc = \"{day}\"\nreceivers = {{ rx1 = 3525000, rx2 = 7025000, rx3 = 10115000 }}\n[[band_set]]\nname = \"night\"\nat_utc = \"{night}\"\nreceivers = {{ rx1 = 3600000, rx2 = 7100000, rx3 = 10115000 }}\n"
    );
    let metrics = config(&path, &radio, 4, None, Some(&sets), false);
    let mut daemon = Daemon::start(&path);
    daemon.ready();
    assert!(
        SystemTime::now() < next,
        "the daemon became ready after the switch minute; nothing proves a live switch"
    );
    let day_words = [3_525_000, 7_025_000, 10_115_000, 14_025_000];
    wait(
        next.duration_since(SystemTime::now()).unwrap_or_default(),
        || {
            let trace = radio.trace();
            (0u8..)
                .zip(day_words)
                .all(|(rx, hz)| trace.words.get(&rx).is_some_and(|words| words == &[hz]))
        },
        || format!("{:?}", radio.trace()),
    );
    assert!(
        SystemTime::now() < next,
        "day words were not observed before the switch"
    );
    wait(
        (next + Duration::from_secs(5))
            .duration_since(SystemTime::now())
            .unwrap_or_default(),
        || {
            let trace = radio.trace();
            trace.words.get(&0).is_some_and(|v| v.contains(&3_600_000))
                && trace.words.get(&1).is_some_and(|v| v.contains(&7_100_000))
        },
        || format!("{:?}; {}", radio.trace(), daemon.stderr.lock().unwrap()),
    );
    let trace = radio.trace();
    assert_eq!(
        (trace.peers, trace.starts, trace.stops),
        (1, 1, 0),
        "{trace:?}"
    );
    // Day first, then night, on the one session: a live switch.
    assert_eq!(trace.words.get(&0).unwrap(), &vec![3_525_000, 3_600_000]);
    assert_eq!(trace.words.get(&1).unwrap(), &vec![7_025_000, 7_100_000]);
    assert_eq!(trace.words.get(&2).unwrap(), &vec![10_115_000]);
    assert_eq!(trace.words.get(&3).unwrap(), &vec![14_025_000]);
    wait(
        Duration::from_secs(10),
        || {
            daemon
                .stderr
                .lock()
                .unwrap()
                .contains(&format!("band set \"night\" takes effect at {night} UTC"))
        },
        || daemon.stderr.lock().unwrap().clone(),
    );
    wait(
        Duration::from_secs(20),
        || {
            thread::sleep(Duration::from_millis(1200));
            let health = http(metrics, "/healthz");
            (1..=4).all(|i| health.contains(&format!("source rx{i}: healthy")))
        },
        || http(metrics, "/healthz"),
    );
    // The retune starts a new segment, so the call must repeat at the new
    // centre before it spots. An idle 4-core host spots about 21 s after
    // the switch. This 90 s wait, 3.75 loops of the 24 s fixture, starts
    // after the health check, and a decoder that stopped still fails it.
    wait(
        Duration::from_secs(90),
        || {
            daemon.spots.lock().unwrap().iter().any(|spot| {
                spot["frequency"]
                    .as_f64()
                    .is_some_and(|hz| (hz - (3_600_000.0 + 12_340.0)).abs() < 100.0)
            })
        },
        || {
            format!(
                "spots {:?}; {}",
                daemon.spots.lock().unwrap(),
                daemon.stderr.lock().unwrap()
            )
        },
    );
    assert!(daemon.child.try_wait().unwrap().is_none());
    daemon.signal(libc::SIGINT);
}

#[cfg(unix)]
#[test]
fn reload_retunes_one_receiver_and_the_other_seven_record_without_a_gap() {
    let _heavy = HEAVY.lock().unwrap_or_else(|p| p.into_inner());
    let radio = Radio::start();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("manta.toml");
    config(&path, &radio, 8, None, None, true);
    let initial = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        initial.replacen("freq_hz = 10115000.0", "freq_hz = 14025000.0", 1),
    )
    .unwrap();
    let mut daemon = Daemon::start(&path);
    daemon.ready();
    thread::sleep(Duration::from_secs(5));
    let old = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        old.replacen("freq_hz = 14025000.0", "freq_hz = 14040000.0", 1),
    )
    .unwrap();
    let sent_at = SystemTime::now();
    daemon.signal(libc::SIGHUP);
    wait(
        Duration::from_secs(15),
        || daemon.stderr.lock().unwrap().contains("retuned input rx3"),
        || daemon.stderr.lock().unwrap().clone(),
    );
    thread::sleep(Duration::from_secs(5));
    let trace = radio.trace();
    assert_eq!(
        (trace.peers, trace.starts, trace.stops),
        (1, 1, 0),
        "{trace:?}"
    );
    assert_eq!(trace.words.get(&2).unwrap(), &vec![14_025_000, 14_040_000]);
    for i in [0, 1, 3, 4, 5, 6, 7] {
        assert_eq!(trace.words.get(&i).unwrap().len(), 1);
    }
    assert!(daemon
        .stderr
        .lock()
        .unwrap()
        .contains("receiver frequencies"));
    let logs = daemon.stderr.lock().unwrap().clone();
    assert_eq!(logs.matches("reload: retuned input ").count(), 1, "{logs}");
    assert!(
        logs.contains("reload: retuned input rx3 14025000 -> 14040000 Hz"),
        "{logs}"
    );
    assert!(!logs.contains("input[2].freq_hz"), "{logs}");
    daemon.signal(libc::SIGINT);
    wait(
        Duration::from_secs(20),
        || daemon.child.try_wait().unwrap().is_some(),
        || daemon.stderr.lock().unwrap().clone(),
    );
    for i in [1, 2, 4, 5, 6, 7, 8] {
        let payload = dir.path().join(format!("rx{i}.cf32"));
        let summary = read_recording_summary(&payload).unwrap();
        assert!(summary.sample_count > 0);
        assert_eq!(
            std::fs::metadata(&payload).unwrap().len(),
            summary.sample_count * 8
        );
        assert!(metadata_path(&payload).exists());
        assert_eq!(summary.reason, Some(manta_input::EndReason::Stopped));
        let meta = std::fs::read_to_string(metadata_path(&payload)).unwrap();
        let start = summary.header.start_time().unwrap();
        for line in meta.lines() {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            if value["type"] == "gap" {
                let before = value["before_sample"].as_u64().unwrap();
                let at = start + Duration::from_secs_f64(before as f64 / RATE);
                assert!(
                    at + Duration::from_secs(2) < sent_at || at > sent_at + Duration::from_secs(5),
                    "{payload:?}: gap near SIGHUP: {line}"
                );
            }
        }
    }
}

#[test]
fn recording_pauses_below_min_free_gb_while_decoding_and_spots_continue() {
    let _heavy = HEAVY.lock().unwrap_or_else(|p| p.into_inner());
    let radio = Radio::start();
    let dir = tempfile::tempdir().unwrap();
    let rec_dir = dir.path().join("rec");
    std::fs::create_dir(&rec_dir).unwrap();
    let path = dir.path().join("manta.toml");
    let rec = format!(
        "\n[recording]\ndir='{}'\nmax_bands=4\nchunk_minutes=1\nmin_free_gb=1000000\n",
        rec_dir.display()
    );
    let metrics = config(&path, &radio, 4, Some(&rec), None, false);
    let mut daemon = Daemon::start(&path);
    daemon.ready();
    wait(
        Duration::from_secs(15),
        || daemon.stderr.lock().unwrap().contains("recording paused:"),
        || daemon.stderr.lock().unwrap().clone(),
    );
    wait(
        Duration::from_secs(75),
        || selection_files(&rec_dir).len() >= 2,
        || daemon.stderr.lock().unwrap().clone(),
    );
    let logs = daemon.stderr.lock().unwrap().clone();
    assert_eq!(logs.matches("recording paused:").count(), 1);
    assert!(
        logs.contains(&rec_dir.display().to_string())
            && logs.contains("1000000 GB min_free_gb floor")
    );
    for file in selection_files(&rec_dir) {
        let selected: serde_json::Value =
            serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        assert_eq!(selected["paused"]["reason"], "low_disk_space");
        assert!(selected["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["chosen"] == false));
    }
    assert!(!std::fs::read_dir(&rec_dir)
        .unwrap()
        .flatten()
        .any(|day| std::fs::read_dir(day.path())
            .unwrap()
            .flatten()
            .any(|f| f.path().extension().is_some_and(|e| e == "cf32"))));
    wait(
        Duration::from_secs(20),
        || {
            let health = http(metrics, "/healthz");
            (1..=4).all(|i| health.contains(&format!("source rx{i}: healthy")))
        },
        || http(metrics, "/healthz"),
    );
    wait(
        Duration::from_secs(90),
        || {
            daemon.spots.lock().unwrap().iter().any(|spot| {
                (0..4).any(|i| {
                    spot["frequency"]
                        .as_f64()
                        .is_some_and(|hz| (hz - (FREQ[i] as f64 + 12_340.0)).abs() < 100.0)
                })
            })
        },
        || {
            format!(
                "spots {:?}; {}",
                daemon.spots.lock().unwrap(),
                daemon.stderr.lock().unwrap()
            )
        },
    );
    assert!(daemon.child.try_wait().unwrap().is_none());
    daemon.signal(libc::SIGINT);
}

#[test]
fn recording_keeps_four_of_eight_bands_chosen_by_policy() {
    let _heavy = HEAVY.lock().unwrap_or_else(|p| p.into_inner());
    let radio = Radio::start();
    let dir = tempfile::tempdir().unwrap();
    let rec_dir = dir.path().join("rec");
    std::fs::create_dir(&rec_dir).unwrap();
    seed_history(&rec_dir, "80m", FREQ[0], 10);
    seed_history(&rec_dir, "17m", FREQ[4], 1);
    seed_history(&rec_dir, "15m", FREQ[5], 1);
    seed_history(&rec_dir, "12m", FREQ[6], 1);
    let path = dir.path().join("manta.toml");
    let rec = format!(
        "\n[recording]\ndir = \"{}\"\nmax_bands = 4\nchunk_minutes = 1\nmin_free_gb = 0\ncontest_bands = [\"10m\"]\n",
        rec_dir.display()
    );
    config(&path, &radio, 8, Some(&rec), None, false);
    let mut daemon = Daemon::start(&path);
    daemon.ready();
    wait(
        Duration::from_secs(15),
        || !selection_files(&rec_dir).is_empty(),
        || daemon.stderr.lock().unwrap().clone(),
    );
    let first = selection_files(&rec_dir).remove(0);
    let selected: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&first).unwrap()).unwrap();
    let candidates = selected["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 8);
    assert_eq!(candidates.iter().filter(|c| c["chosen"] == true).count(), 4);
    assert!(candidates
        .iter()
        .any(|c| c["input"] == "rx8" && c["chosen"] == true && c["reason"] == "contest"));
    let chosen: Vec<_> = candidates
        .iter()
        .filter(|c| c["chosen"] == true)
        .map(|c| c["input"].as_str().unwrap())
        .collect();
    assert_eq!(chosen, ["rx8", "rx2", "rx3", "rx4"]);
    // rx2 to rx4 have no history against rx5's 1 h, the best input left out.
    for input in ["rx2", "rx3", "rx4"] {
        let c = candidates.iter().find(|c| c["input"] == input).unwrap();
        assert_eq!(c["reason"], "least_recorded", "{c}");
    }
    // Exactly the four chosen inputs have a chunk pair for the startup minute.
    let hhmm = first
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .trim_start_matches("selection_")
        .to_string();
    let startup_chunks = || {
        let mut inputs = std::fs::read_dir(first.parent().unwrap())
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let stem = name.strip_suffix(".cf32")?;
                let (input, minute) = stem.split_once('_')?;
                (minute.split('-').next() == Some(hhmm.as_str())).then(|| input.to_string())
            })
            .collect::<Vec<_>>();
        inputs.sort();
        inputs
    };
    let expected_startup = ["rx2", "rx3", "rx4", "rx8"];
    wait(
        Duration::from_secs(15),
        || {
            expected_startup.iter().all(|input| {
                chunk_pair_exists(&first.with_file_name(format!("{input}_{hhmm}.cf32")))
            })
        },
        || format!("{:?}", startup_chunks()),
    );
    assert_eq!(startup_chunks(), expected_startup);
    wait(
        Duration::from_secs(180),
        || {
            selection_files(&rec_dir).iter().skip(1).any(|path| {
                std::fs::read(path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                    .and_then(|value| value["candidates"].as_array().cloned())
                    .is_some_and(|candidates| {
                        candidates
                            .iter()
                            .any(|c| c["spots_previous_period"].as_u64().unwrap_or(0) > 0)
                    })
            })
        },
        || {
            format!(
                "files {:?}; {}",
                selection_files(&rec_dir),
                daemon.stderr.lock().unwrap()
            )
        },
    );
    let boundary = selection_files(&rec_dir)
        .into_iter()
        .skip(1)
        .find(|path| {
            std::fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|value| value["candidates"].as_array().cloned())
                .is_some_and(|candidates| {
                    candidates
                        .iter()
                        .any(|c| c["spots_previous_period"].as_u64().unwrap_or(0) > 0)
                })
        })
        .unwrap();
    let selection: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&boundary).unwrap()).unwrap();
    let ranked = selection["candidates"].as_array().unwrap();
    let mut expected = ranked.clone();
    expected.sort_by(|a, b| {
        let contest = |c: &serde_json::Value| c["band"] == "10m";
        contest(b)
            .cmp(&contest(a))
            .then_with(|| {
                b["spots_previous_period"]
                    .as_u64()
                    .unwrap()
                    .cmp(&a["spots_previous_period"].as_u64().unwrap())
            })
            .then_with(|| {
                a["recorded_seconds_window"]
                    .as_f64()
                    .unwrap()
                    .total_cmp(&b["recorded_seconds_window"].as_f64().unwrap())
            })
            .then_with(|| {
                a["input"]
                    .as_str()
                    .unwrap()
                    .cmp(b["input"].as_str().unwrap())
            })
    });
    let chosen: Vec<_> = ranked
        .iter()
        .filter(|c| c["chosen"] == true)
        .map(|c| c["input"].as_str().unwrap())
        .collect();
    let policy: Vec<_> = expected
        .iter()
        .take(4)
        .map(|c| c["input"].as_str().unwrap())
        .collect();
    assert_eq!(chosen, policy);
    assert!(chosen.contains(&"rx8"));
    let active_fixture = ranked
        .iter()
        .filter(|c| {
            ["rx1", "rx2", "rx3", "rx4"].contains(&c["input"].as_str().unwrap_or(""))
                && c["spots_previous_period"].as_u64().unwrap_or(0) > 0
        })
        .count();
    if active_fixture >= 3 {
        assert!(!chosen
            .iter()
            .any(|name| ["rx5", "rx6", "rx7"].contains(name)));
    }
    let hhmm = boundary
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .trim_start_matches("selection_")
        .to_string();
    // Publishing the selection precedes opening the chunk pairs on the
    // input threads. Let those reads happen before stopping the daemon.
    wait(
        Duration::from_secs(15),
        || {
            chosen.iter().all(|input| {
                chunk_pair_exists(&boundary.with_file_name(format!("{input}_{hhmm}.cf32")))
            })
        },
        || daemon.stderr.lock().unwrap().clone(),
    );
    daemon.signal(libc::SIGINT);
    wait(
        Duration::from_secs(20),
        || daemon.child.try_wait().unwrap().is_some(),
        || daemon.stderr.lock().unwrap().clone(),
    );
    for candidate in ranked {
        let input = candidate["input"].as_str().unwrap();
        let chunk = boundary.with_file_name(format!("{input}_{hhmm}.cf32"));
        if candidate["chosen"] == true {
            let summary = read_recording_summary(&chunk).unwrap();
            let info = summary.header.chunk.unwrap();
            assert_eq!(summary.header.input.as_deref(), Some(input));
            assert_eq!(summary.header.band.as_deref(), candidate["band"].as_str());
            assert_eq!(info.started_by, "boundary");
            assert_eq!(info.reason, candidate["reason"].as_str().unwrap());
            assert_eq!(info.rank, candidate["rank"].as_u64().unwrap() as usize);
        } else {
            assert!(!chunk.exists(), "unexpected {chunk:?}");
        }
    }
    for day in std::fs::read_dir(&rec_dir).unwrap().flatten() {
        for file in std::fs::read_dir(day.path()).unwrap().flatten() {
            let p = file.path();
            assert!(!p.to_string_lossy().ends_with(".partial"));
            if p.extension().is_some_and(|e| e == "cf32") {
                let summary = read_recording_summary(&p).unwrap();
                assert!(summary.header.chunk.is_some());
                assert_eq!(summary.reason, Some(manta_input::EndReason::Stopped));
            }
        }
    }
}
