//! MAN-126 acceptance against the real `manta doctor` binary: a healthy
//! setup passes every check (scenario 1), and each real problem is named
//! with its fix (scenario 2). Every network check runs against a local fake
//! (TCP listener, SNTP responder, held or closed port), and every run
//! passes `--ntp-server 127.0.0.1:<fake>`, so no test reaches the internet.
//!
//! `manta()` comes from `common/launch.rs` (MAN-549); the port band below
//! is this file's own (MAN-333, MAN-410).
//!
//! MAN-654: every test here holds the `SERIAL` guard for its whole body,
//! one test at a time in this process. On macOS, std marks a socket
//! close-on-exec in a second call after `socket()`, and `Command` spawns
//! with `posix_spawn` without `POSIX_SPAWN_CLOEXEC_DEFAULT`, so a `manta`
//! child spawned by a sibling test thread while another is inside the
//! allocator's transient TCP bind can inherit that listener and keep the
//! port bound after the allocator drops it; the next doctor's port probe
//! then fails with `is already in use` (CI run 50333376728, macOS shard
//! 4). See docs/DECISIONS/2027-01-01-man654-doctor-test-serialization.md;
//! `every_test_takes_the_serial_guard_first` keeps later tests from
//! bypassing the guard.

#[path = "common/launch.rs"]
mod launch;
use launch::manta;

use std::net::{TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// `seconds` of 48 kHz mono silence: enough for doctor's 3 s minimum.
fn silent_48k_wav(dir: &Path, seconds: u32) -> PathBuf {
    let path = dir.join("silence.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&path, spec).unwrap();
    for _ in 0..(48_000 * seconds) {
        w.write_sample(0i16).unwrap();
    }
    w.finalize().unwrap();
    path
}

/// The private 20512-22559 band for "nothing is here" ports is below every
/// default ephemeral range and disjoint from `src/test_ports.rs`'s
/// 20256-20511 band (MAN-333). Other processes running this binary start
/// their own cursor at the first port, so each issued port is claimed on
/// its unused protocol until process exit (MAN-383). A full run uses 73
/// ports; 2048 ports leave headroom for about 28 concurrent processes.
const BAND_START: u16 = 20_512;
const BAND_LEN: u16 = 2_048;

/// The protocol a band port is issued to stay unbound on.
#[derive(Clone, Copy)]
enum Unbound {
    Tcp,
    Udp,
}

/// The socket that keeps an issued port from other processes.
enum Claim {
    Udp(UdpSocket),
    Tcp(TcpListener),
}

impl Claim {
    fn port(&self) -> u16 {
        match self {
            Claim::Udp(s) => s.local_addr().unwrap().port(),
            Claim::Tcp(l) => l.local_addr().unwrap().port(),
        }
    }
}

/// MAN-654: one test body at a time in this process. On macOS, std marks
/// a socket close-on-exec in a second call after `socket()`, and
/// `Command` spawns with `posix_spawn` without
/// `POSIX_SPAWN_CLOEXEC_DEFAULT`, so a `manta` child spawned by one test
/// thread while another is inside `next_band_port`'s transient TCP bind
/// inherits that listener; the allocator's later `drop` closes only its
/// own descriptor, the child keeps the port bound, and the next `manta
/// doctor` port probe reports `is already in use` (CI run 50333376728,
/// macOS shard 4). Holding this guard for a test's whole body removes
/// every spawn-during-draw interleaving, including ones beyond that named
/// mechanism, for about two seconds a run (the whole file was already
/// 8 s parallel, 10 s serial). Lock order: `SERIAL` first, then `BAND`;
/// never the reverse.
static SERIAL: Mutex<()> = Mutex::new(());

/// The `SERIAL` guard. A poisoned lock is recovered, as in
/// `band_sets_hpsdr.rs`: the test that panicked still reports its own
/// failure, and the tests after it can still run.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|p| p.into_inner())
}

/// Allocation state for the band: a monotonic cursor, so each band port
/// is issued at most once per process, behind a process-global mutex.
struct Band {
    next: u16,
    range_checked: bool,
    claims: Vec<Claim>,
}

static BAND: Mutex<Band> = Mutex::new(Band {
    next: 0,
    range_checked: false,
    claims: Vec::new(),
});

impl Band {
    /// Fail loudly, once, if this host's ephemeral port range reaches into
    /// the band: a widened range would hand `bind(…, 0)` ports inside the
    /// band and silently reintroduce the race the band exists to remove.
    /// Linux states its range in `/proc/sys/net/ipv4/ip_local_port_range`;
    /// macOS and Windows default to 49152-65535, far above the band, and
    /// are not checked.
    fn check_ephemeral_range_once(&mut self) {
        if self.range_checked {
            return;
        }
        self.range_checked = true;
        #[cfg(target_os = "linux")]
        {
            let text = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
                .expect("read /proc/sys/net/ipv4/ip_local_port_range");
            let ends: [u32; 2] = text
                .split_whitespace()
                .map(|t| t.parse().expect("ip_local_port_range endpoint"))
                .collect::<Vec<_>>()
                .try_into()
                .expect("ip_local_port_range holds two numbers");
            let [lo, hi] = ends;
            let band_lo = u32::from(BAND_START);
            let band_hi = band_lo + u32::from(BAND_LEN) - 1;
            assert!(
                hi < band_lo || lo > band_hi,
                "this host's ephemeral port range {lo}-{hi} overlaps the test port band \
                 {band_lo}-{band_hi}: move the band out from under it"
            );
        }
    }
}

/// Bind UDP first so another process cannot momentarily bind TCP on a port
/// already claimed for TCP use. Keep the socket for the other protocol;
/// skip candidates held by another process or excluded by Windows.
fn next_band_port(unbound: Unbound) -> u16 {
    let mut band = BAND.lock().unwrap();
    band.check_ephemeral_range_once();
    loop {
        if band.next >= BAND_LEN {
            panic!(
                "test port band {}-{} exhausted",
                BAND_START,
                BAND_START + BAND_LEN - 1
            );
        }
        let port = BAND_START + band.next;
        band.next += 1;
        let Ok(udp) = UdpSocket::bind(("127.0.0.1", port)) else {
            continue;
        };
        let Ok(tcp) = TcpListener::bind(("127.0.0.1", port)) else {
            continue;
        };
        band.claims.push(match unbound {
            Unbound::Tcp => Claim::Udp(udp),
            Unbound::Udp => Claim::Tcp(tcp),
        });
        return port;
    }
}

/// A TCP port nothing listens on for this test (see `free_ports`).
fn free_port() -> u16 {
    let [port] = free_ports();
    port
}

/// `N` distinct TCP ports nothing listens on. They come from the private
/// band above — distinct by construction (one cursor under one mutex
/// hands out each port at most once, where a released ephemeral port can
/// be handed straight to the next `bind(0)`, as Windows does), outside
/// the kernel's ephemeral pool and claimed against other processes.
/// Holding a socket instead cannot express "nothing here": a
/// listening-but-never-accepted socket still accepts connections, and a
/// held listener is exactly what doctor's own bind probe reports as
/// already in use.
fn free_ports<const N: usize>() -> [u16; N] {
    std::array::from_fn(|_| next_band_port(Unbound::Tcp))
}

/// A UDP port nothing answers on, for an NTP server that refuses — same
/// band contract as `free_ports`, so the port stays unanswered until the
/// check runs. No UDP socket is held: a bound-but-unread UDP socket
/// swallows the request and would cost doctor's clock check its full 3 s
/// budget where nothing bound gets the instant ICMP refusal this test
/// wants.
fn closed_port() -> u16 {
    next_band_port(Unbound::Udp)
}

const NTP_UNIX_OFFSET: f64 = 2_208_988_800.0;

fn ntp_bytes(unix: f64) -> [u8; 8] {
    let ntp = unix + NTP_UNIX_OFFSET;
    let secs = ntp.trunc() as u64 as u32;
    let frac = (ntp.fract() * 4_294_967_296.0) as u32;
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&secs.to_be_bytes());
    out[4..].copy_from_slice(&frac.to_be_bytes());
    out
}

/// A loopback SNTP server whose clock runs `offset_s` ahead of this one,
/// echoing each request's transmit time as the originate time.
fn fake_sntp(offset_s: f64) -> (u16, std::thread::JoinHandle<()>) {
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = sock.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        while let Ok((n, from)) = sock.recv_from(&mut buf) {
            if n < 48 {
                continue;
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs_f64()
                + offset_s;
            let mut reply = [0u8; 48];
            reply[0] = 0x24; // LI 0, VN 4, mode 4 (server)
            reply[1] = 1; // stratum 1
            reply[24..32].copy_from_slice(&buf[40..48]);
            reply[32..40].copy_from_slice(&ntp_bytes(now));
            reply[40..48].copy_from_slice(&ntp_bytes(now));
            let _ = sock.send_to(&reply, from);
        }
    });
    (port, handle)
}

/// The host kernel's own NTP-sync state, read the way doctor reads it, so
/// no expectation depends on the CI runner's time daemon. `None` off Linux.
fn host_synced() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: all-zero is a valid `timex`; `modes = 0` only reads.
        let mut tx: libc::timex = unsafe { std::mem::zeroed() };
        let state = unsafe { libc::adjtimex(&mut tx) };
        if state < 0 {
            return None;
        }
        Some(state != libc::TIME_ERROR && tx.status & libc::STA_UNSYNC == 0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Everything a healthy setup has: three free loopback ports, one enabled
/// uplink at a live local listener, and a WAV receiver with a dial
/// frequency.
struct Setup {
    dir: tempfile::TempDir,
    ports: [u16; 3],
    uplink: TcpListener,
    wav: PathBuf,
    station: &'static str,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let wav = silent_48k_wav(dir.path(), 4);
        Self {
            dir,
            ports: free_ports(),
            uplink: TcpListener::bind("127.0.0.1:0").unwrap(),
            wav,
            station: "W1AW",
        }
    }

    fn uplink_port(&self) -> u16 {
        self.uplink.local_addr().unwrap().port()
    }

    fn config(&self, uplink_port: u16) -> PathBuf {
        let [telnet, json, metrics] = self.ports;
        let body = format!(
            "[server]\nstation_callsign = \"{}\"\nbind_addr = \"127.0.0.1\"\n\
             metrics_bind_addr = \"127.0.0.1\"\ntelnet_port = {telnet}\njson_port = {json}\n\
             metrics_port = {metrics}\n\n[[rbn_uplink]]\nenabled = true\n\
             target_host = \"127.0.0.1\"\ntarget_port = {uplink_port}\n\n[input]\n\
             type = \"file\"\npath = \"{}\"\ncenter_freq_hz = 14030000.0\n",
            self.station,
            self.wav.display().to_string().replace('\\', "\\\\")
        );
        let path = self.dir.path().join("manta.toml");
        std::fs::write(&path, body).unwrap();
        path
    }

    fn doctor(&self, cfg: &Path, ntp_port: u16, extra: &[&str]) -> Output {
        manta()
            .args(["doctor", "--duration", "3", "--ntp-server"])
            .arg(format!("127.0.0.1:{ntp_port}"))
            .arg("--config")
            .arg(cfg)
            .args(extra)
            .output()
            .unwrap()
    }
}

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The clock line a fake server at offset 0 earns on this host.
fn assert_clock_line_for_a_good_server(stdout: &str) {
    if host_synced() == Some(false) {
        assert!(
            stdout.contains("WARN  clock: within")
                && stdout.contains("nothing is keeping it in sync"),
            "{stdout}"
        );
    } else {
        assert!(stdout.contains("PASS  clock: within"), "{stdout}");
    }
}

/// The line right after the first line starting with `prefix`.
fn line_after<'a>(stdout: &'a str, prefix: &str) -> &'a str {
    let mut lines = stdout.lines();
    lines
        .find(|l| l.starts_with(prefix))
        .unwrap_or_else(|| panic!("no {prefix:?} line in {stdout}"));
    lines.next().unwrap_or_default()
}

#[test]
fn healthy_setup_passes_every_check() {
    let _serial = serial();
    let setup = Setup::new();
    let cfg = setup.config(setup.uplink_port());
    let (ntp, _h) = fake_sntp(0.0);
    let out = setup.doctor(&cfg, ntp, &[]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    let [telnet, json, metrics] = setup.ports;
    for needle in [
        "PASS  config:".to_string(),
        "PASS  audio:".to_string(),
        format!("PASS  telnet port: 127.0.0.1:{telnet} is free"),
        format!("PASS  json port: 127.0.0.1:{json} is free"),
        format!("PASS  metrics port: 127.0.0.1:{metrics} is free"),
        format!(
            "PASS  rbn uplink 127.0.0.1:{}: accepted a connection",
            setup.uplink_port()
        ),
        "PASS  receiver: opened the WAV file".to_string(),
        "verdict: ".to_string(),
    ] {
        assert!(stdout.contains(&needle), "no {needle:?} in {stdout}");
    }
    assert_clock_line_for_a_good_server(&stdout);
    if host_synced() == Some(false) {
        assert!(stdout.contains("doctor: 1 warning: clock"), "{stdout}");
    } else {
        assert!(stdout.contains("doctor: all checks passed"), "{stdout}");
    }
    assert!(!stderr.contains("ignoring [server]"), "{stderr}");
}

fn assert_held_port_is_named(slot: usize, name: &str, key: &str) {
    let mut setup = Setup::new();
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    setup.ports[slot] = held.local_addr().unwrap().port();
    let cfg = setup.config(setup.uplink_port());
    let (ntp, _h) = fake_sntp(0.0);
    let out = setup.doctor(&cfg, ntp, &[]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout={stdout}\nstderr={stderr}"
    );
    let line = format!(
        "FAIL  {name}: 127.0.0.1:{} is already in use",
        setup.ports[slot]
    );
    assert!(stdout.contains(&line), "{stdout}");
    let fix = line_after(&stdout, &line);
    assert!(fix.starts_with("      fix: ") && fix.contains(key), "{fix}");
    let summary = stdout
        .lines()
        .find(|line| line.starts_with("doctor: ") && line.contains("failed: "))
        .expect("doctor failed-check summary");
    let failed = summary
        .split_once("failed: ")
        .unwrap()
        .1
        .split(" (")
        .next()
        .unwrap();
    assert!(failed.split(", ").any(|check| check == name), "{stdout}");
    assert!(stdout.contains("verdict: "), "{stdout}");
    assert!(!stderr.contains("Error:"), "{stderr}");
    drop(held);
}

#[test]
fn a_held_port_is_named_with_its_fix() {
    let _serial = serial();
    assert_held_port_is_named(0, "telnet port", "telnet_port");
}

/// MAN-383 scenario 2: the json port held for the whole run still fails.
#[test]
fn a_held_json_port_is_named_with_its_fix() {
    let _serial = serial();
    assert_held_port_is_named(1, "json port", "json_port");
}

#[test]
fn an_unreachable_uplink_is_named_with_its_fix() {
    let _serial = serial();
    let setup = Setup::new();
    let closed = free_port();
    let cfg = setup.config(closed);
    let (ntp, _h) = fake_sntp(0.0);
    let out = setup.doctor(&cfg, ntp, &[]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout={stdout}\nstderr={stderr}"
    );
    let prefix = format!("FAIL  rbn uplink 127.0.0.1:{closed}: refused the connection");
    assert!(stdout.contains(&prefix), "{stdout}");
    assert!(
        line_after(&stdout, &prefix).contains("target_port"),
        "{stdout}"
    );
}

#[test]
fn a_clock_two_minutes_off_fails() {
    let _serial = serial();
    let setup = Setup::new();
    let cfg = setup.config(setup.uplink_port());
    let (ntp, _h) = fake_sntp(120.0);
    let out = setup.doctor(&cfg, ntp, &[]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout={stdout}\nstderr={stderr}"
    );
    let line = stdout
        .lines()
        .find(|l| l.starts_with("FAIL  clock: this clock is "))
        .unwrap_or_else(|| panic!("no clock FAIL in {stdout}"));
    assert!(
        line.contains(&format!(
            " s behind 127.0.0.1:{ntp}, so every spot's time is wrong"
        )),
        "{line}"
    );
    let secs: f64 = line["FAIL  clock: this clock is ".len()..]
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!((119.0..121.0).contains(&secs), "{line}");
}

#[test]
fn an_unreachable_ntp_server_is_a_warning_not_a_failure() {
    let _serial = serial();
    let setup = Setup::new();
    let cfg = setup.config(setup.uplink_port());
    let out = setup.doctor(&cfg, closed_port(), &[]);
    let (stdout, stderr) = text(&out);
    if host_synced() == Some(true) {
        assert!(
            stdout.contains("PASS  clock: ")
                && stdout.contains("NTP is keeping this clock in sync"),
            "{stdout}"
        );
    } else {
        assert!(
            stdout.contains("WARN  clock: could not measure the clock: 127.0.0.1:"),
            "{stdout}"
        );
    }
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
}

#[test]
fn a_receiver_that_cannot_open_is_a_named_check() {
    let _serial = serial();
    let (ntp, _h) = fake_sntp(0.0);
    let out = manta()
        .args(["doctor", "--duration", "3", "--source", "/nonexistent.wav"])
        .arg("--ntp-server")
        .arg(format!("127.0.0.1:{ntp}"))
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout={stdout}\nstderr={stderr}"
    );
    let prefix = "FAIL  receiver: could not open the WAV file /nonexistent.wav:";
    assert!(stdout.contains(prefix), "{stdout}");
    assert!(line_after(&stdout, prefix).contains("--source"), "{stdout}");
    assert!(!stdout.contains("verdict:"), "{stdout}");
    assert!(!stderr.contains("Error:"), "{stderr}");
}

#[test]
fn the_example_callsign_fails_the_config_check() {
    let _serial = serial();
    let mut setup = Setup::new();
    setup.station = "N0CALL";
    let cfg = setup.config(setup.uplink_port());
    let (ntp, _h) = fake_sntp(0.0);
    let out = setup.doctor(&cfg, ntp, &[]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("FAIL  config: server.station_callsign is still the example \"N0CALL\""),
        "{stdout}"
    );
}

/// The keys `manta doctor --json` printed before MAN-126, plus MAN-313's
/// `detectorConfirmations` and MAN-495's `inputConditioning`, under
/// MAN-139's camelCase names, sorted.
const REPORT_KEYS: &[&str] = &[
    "centerFreqHz",
    "charsDecoded",
    "detectorConfirmations",
    "distinctChars",
    "durationS",
    "inputConditioning",
    "sampleRateHz",
    "snrMax",
    "snrMedian",
    "snrMin",
    "spotsConfirmed",
    "trackMetaCount",
    "tracksClosed",
    "tracksPromoted",
    "verdict",
];

/// MAN-530: the doctor members present only when this run's source
/// counted capture-queue drops or input gaps.
const LOSS_KEYS: &[&str] = &["queueDroppedSamples", "inputGapsDetected"];

fn json_object(stdout: &str) -> serde_json::Map<String, serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("doctor --json not one JSON object ({e}): {stdout}"));
    value.as_object().unwrap().clone()
}

#[test]
fn json_adds_checks_and_keeps_every_existing_key() {
    let _serial = serial();
    let setup = Setup::new();
    let cfg = setup.config(setup.uplink_port());
    let (ntp, _h) = fake_sntp(0.0);
    let out = setup.doctor(&cfg, ntp, &["--json"]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    let map = json_object(&stdout);
    for key in REPORT_KEYS {
        assert!(map.contains_key(*key), "no {key} in {stdout}");
    }
    // MAN-495: a receiver ran, so the report carries `inputConditioning`
    // on top of the pre-MAN-495 keys; `verdict` is in REPORT_KEYS, so the
    // only additions beyond it remain `checks` and `checksStatus`.
    assert_eq!(map.len(), REPORT_KEYS.len() + 2, "{stdout}");
    // MAN-530: a clean file run lost nothing, so the input-loss members
    // are omitted and the report keeps its pre-MAN-530 shape.
    for key in LOSS_KEYS {
        assert!(!map.contains_key(*key), "{key} on a clean run: {stdout}");
    }
    let checks = map["checks"].as_array().unwrap();
    assert!(!checks.is_empty());
    for check in checks {
        let mut keys: Vec<&str> = check
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["detail", "fix", "name", "status"], "{check}");
        let status = check["status"].as_str().unwrap();
        assert!(
            ["PASS", "WARN", "FAIL", "SKIP"].contains(&status),
            "{check}"
        );
    }
    // MAN-654: the three configured ports are exactly what doctor probed:
    // one PASS row each, with the address and port it checked.
    let [telnet, json, metrics] = setup.ports;
    for (name, port) in [
        ("telnet port", telnet),
        ("json port", json),
        ("metrics port", metrics),
    ] {
        let row = checks
            .iter()
            .find(|check| check["name"] == name)
            .unwrap_or_else(|| panic!("no {name} row in {stdout}"));
        assert_eq!(row["status"], "PASS", "{name} row: {stdout}");
        assert_eq!(
            row["detail"],
            format!("127.0.0.1:{port} is free"),
            "{name} row: {stdout}"
        );
    }
    let expected = if host_synced() == Some(false) {
        "WARN"
    } else {
        "PASS"
    };
    assert_eq!(map["checksStatus"], expected, "{stdout}");
    assert!(!stdout.lines().any(|l| l.starts_with("PASS")), "{stdout}");
}

#[test]
fn json_without_a_receiver_has_only_checks() {
    let _serial = serial();
    let (ntp, _h) = fake_sntp(0.0);
    let out = manta()
        .args([
            "doctor",
            "--duration",
            "3",
            "--json",
            "--source",
            "/nonexistent.wav",
        ])
        .arg("--ntp-server")
        .arg(format!("127.0.0.1:{ntp}"))
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout={stdout}\nstderr={stderr}"
    );
    let map = json_object(&stdout);
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["checks", "checksStatus"], "{stdout}");
    assert_eq!(map["checksStatus"], "FAIL");
    // MAN-530: no receiver ran, so there is no input-loss measurement.
    for key in LOSS_KEYS {
        assert!(!map.contains_key(*key), "{key} in checks-only: {stdout}");
    }
}

#[test]
fn no_server_and_no_uplink_are_single_skip_rows() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let wav = silent_48k_wav(dir.path(), 4);
    let cfg = dir.path().join("manta.toml");
    std::fs::write(
        &cfg,
        format!(
            "[input]\ntype = \"file\"\npath = \"{}\"\n",
            wav.display().to_string().replace('\\', "\\\\")
        ),
    )
    .unwrap();
    let (ntp, _h) = fake_sntp(0.0);
    let out = manta()
        .args(["doctor", "--duration", "3", "--config"])
        .arg(&cfg)
        .arg("--ntp-server")
        .arg(format!("127.0.0.1:{ntp}"))
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("SKIP  ports: no [server] table, so manta run starts no servers\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("SKIP  rbn uplink: no [[rbn_uplink]] block to check\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("telnet port"), "{stdout}");
}

/// MAN-235: `manta doctor` on `silent_48k_wav` (4 s, `--duration 3`) with
/// a fake SNTP server at offset 0, plus `extra`.
fn doctor_on_silence(extra: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let wav = silent_48k_wav(dir.path(), 4);
    let (ntp, _h) = fake_sntp(0.0);
    manta()
        .args(["doctor", "--duration", "3", "--source"])
        .arg(&wav)
        .arg("--ntp-server")
        .arg(format!("127.0.0.1:{ntp}"))
        .args(extra)
        .output()
        .unwrap()
}

/// MAN-235 scenario 1: the README's demo signal, at the default
/// `--duration`, reads DECODING, or WEAK_NO_DECODE followed by a line that
/// says to rerun longer; the suggested rerun reads DECODING.
#[test]
fn the_demo_signal_reads_decoding_or_hints_a_longer_run() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let gen = manta()
        .args(["gen", "v1", "--out"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(gen.status.success(), "{:?}", text(&gen));
    let wav = dir.path().join("v1.wav");
    let (ntp, _h) = fake_sntp(0.0);
    let doctor = |extra: &[&str]| {
        manta()
            .args(["doctor", "--source-iq", "--source"])
            .arg(&wav)
            .arg("--ntp-server")
            .arg(format!("127.0.0.1:{ntp}"))
            .args(extra)
            .output()
            .unwrap()
    };

    let out = doctor(&[]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    if !stdout.contains("verdict: DECODING") {
        let weak = "verdict: WEAK_NO_DECODE";
        assert!(stdout.contains(weak), "{stdout}");
        let hint = line_after(&stdout, weak);
        assert!(
            hint.starts_with("hint: ") && hint.contains("--duration 60"),
            "{stdout}"
        );
    }

    let out = doctor(&["--duration", "60", "--strict"]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(stdout.contains("verdict: DECODING"), "{stdout}");
    assert!(!stdout.lines().any(|l| l.starts_with("hint:")), "{stdout}");
}

/// MAN-235 scenario 2: without `--strict`, an all-zero file is NO_SIGNAL
/// and still exits 0.
#[test]
fn silence_is_no_signal_and_exits_0_without_strict() {
    let _serial = serial();
    let out = doctor_on_silence(&[]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(stdout.contains("verdict: NO_SIGNAL"), "{stdout}");
    assert!(!stdout.lines().any(|l| l.starts_with("hint:")), "{stdout}");
}

/// MAN-235 scenario 3: `--strict` turns the same NO_SIGNAL run into exit 3
/// and changes nothing else it prints, in text or JSON.
#[test]
fn strict_exits_3_on_silence_and_changes_nothing_else() {
    let _serial = serial();
    let out = doctor_on_silence(&["--strict"]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(stdout.contains("verdict: NO_SIGNAL"), "{stdout}");
    if host_synced() != Some(false) {
        assert!(stdout.contains("doctor: all checks passed"), "{stdout}");
    }
    assert!(!stdout.contains("failed:"), "{stdout}");
    assert!(
        !stderr.lines().any(|l| l.starts_with("error:")) && !stderr.contains("Error:"),
        "{stderr}"
    );

    let out = doctor_on_silence(&["--strict", "--json"]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout={stdout}\nstderr={stderr}"
    );
    let map = json_object(&stdout);
    assert_eq!(map["verdict"], "NO_SIGNAL", "{stdout}");
    assert_ne!(map["checksStatus"], "FAIL", "{stdout}");
}

/// MAN-235: a failed check exits 1 with `--strict` too, whatever the
/// verdict.
#[test]
fn strict_keeps_exit_1_for_a_failed_check() {
    let _serial = serial();
    let setup = Setup::new();
    let cfg = setup.config(setup.uplink_port());
    let (ntp, _h) = fake_sntp(120.0);
    let out = setup.doctor(&cfg, ntp, &["--strict"]);
    let (stdout, stderr) = text(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(stdout.contains("FAIL  clock: "), "{stdout}");
    assert!(stdout.contains("verdict: NO_SIGNAL"), "{stdout}");
}

/// MAN-333 scenario 2: tests drawing "nothing here" ports concurrently
/// never collide — every port comes from the band, is issued at most once
/// per process, and stays clear of the kernel's ephemeral pool.
#[test]
fn concurrent_port_handouts_are_distinct_and_inside_the_band() {
    let _serial = serial();
    const THREADS: usize = 8;
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            std::thread::spawn(|| {
                let trio = free_ports::<3>();
                let tcp = free_port();
                let udp = closed_port();
                [trio[0], trio[1], trio[2], tcp, udp]
            })
        })
        .collect();
    let mut ports = Vec::new();
    for handle in handles {
        ports.extend(handle.join().unwrap());
    }
    let band = BAND_START..BAND_START + BAND_LEN;
    for &port in &ports {
        assert!(band.contains(&port), "{port} outside the band");
    }
    let total = ports.len();
    ports.sort_unstable();
    ports.dedup();
    assert_eq!(ports.len(), total, "a port was handed out twice");
}

/// Set in the copy of this test binary spawned below.
const PORTS_CHILD: &str = "MANTA_DOCTOR_CHECKS_PORTS_CHILD";

/// MAN-383: another process running this binary must skip ports issued here.
#[test]
fn another_process_is_never_issued_a_port_this_one_holds() {
    let _serial = serial();
    const NAME: &str = "another_process_is_never_issued_a_port_this_one_holds";
    if std::env::var_os(PORTS_CHILD).is_some() {
        let [a, b, c] = free_ports::<3>();
        let closed = closed_port();
        println!("child ports={a},{b},{c},{closed}");
        return;
    }

    free_ports::<3>();
    closed_port();
    let held: Vec<u16> = BAND
        .lock()
        .unwrap()
        .claims
        .iter()
        .map(Claim::port)
        .collect();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", NAME, "--nocapture"])
        .env(PORTS_CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let child: Option<Vec<u16>> = stdout
        .split("child ports=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .map(|ports| ports.split(',').map(str::parse).collect::<Result<_, _>>())
        .and_then(Result::ok);
    let Some(child) = child.filter(|ports| out.status.success() && ports.len() == 4) else {
        panic!(
            "child: {:?}\nstdout:\n{stdout}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    for port in child {
        assert!(
            !held.contains(&port),
            "the child was issued {port}, which this process holds: {held:?}"
        );
    }
}

/// Whether `f`'s first statement is `let … = serial();`: a call to this
/// file's own guard helper, nothing wrapped around it.
fn starts_with_the_serial_guard(f: &syn::ItemFn) -> bool {
    let Some(syn::Stmt::Local(local)) = f.block.stmts.first() else {
        return false;
    };
    let Some(init) = &local.init else {
        return false;
    };
    let syn::Expr::Call(call) = init.expr.as_ref() else {
        return false;
    };
    let syn::Expr::Path(callee) = call.func.as_ref() else {
        return false;
    };
    callee.path.segments.len() == 1 && callee.path.segments[0].ident == "serial"
}

/// MAN-654: the serial guard only removes the spawn-during-draw
/// interleaving if every test takes it before any setup or spawn, so this
/// parses the file's own source (`syn::parse_file`, as in
/// `output_style_guard.rs`) and requires `let _serial = serial();` as the
/// first statement of every top-level `#[test]` function — this one
/// included, so a bypass cannot arrive with the guard that misses it.
#[test]
fn every_test_takes_the_serial_guard_first() {
    let _serial = serial();
    let source = include_str!("doctor_checks.rs");
    let parsed = syn::parse_file(source).expect("doctor_checks.rs parses");
    let mut unguarded: Vec<String> = Vec::new();
    for item in parsed.items {
        let syn::Item::Fn(f) = item else {
            continue;
        };
        if !f.attrs.iter().any(|attr| attr.path().is_ident("test")) {
            continue;
        }
        if !starts_with_the_serial_guard(&f) {
            unguarded.push(f.sig.ident.to_string());
        }
    }
    assert!(
        unguarded.is_empty(),
        "every #[test] in this file must start with `let _serial = serial();` \
         (MAN-654): {unguarded:?}"
    );
}
