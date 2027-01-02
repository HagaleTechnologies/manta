//! MAN-309 acceptance: `run --record-iq` records the IQ it decodes, and the
//! recording (or headerless cf32/ci16 IQ) replays through `decode` and
//! `run` to the same output on every run. Real binary, `manta gen`-shaped
//! V1 fixtures, no hardware.

mod common;
#[path = "man570/daemon.rs"]
mod daemon;
use common::manta;
use daemon::spawn_daemon_reporting_ports;

use manta_input::recording_format::MetadataRecord;
use manta_input::{metadata_path, EndReason, RecordingHeader};
use num_complex::Complex32;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

fn run_ok(args: &[&std::ffi::OsStr]) -> Output {
    let out = manta().args(args).output().unwrap();
    assert!(
        out.status.success(),
        "manta {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn stderr_of(args: &[&std::ffi::OsStr]) -> (i32, String) {
    let out = manta().args(args).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `dir/v1.wav` (+ sidecar, centre 14 MHz): V1 rendered for 30 s.
fn v1_fixture(dir: &Path) -> (PathBuf, manta_testkit::vectors::Manifest) {
    let spec = manta_testkit::vectors::VectorSpec {
        duration_s: 30.0,
        ..manta_testkit::vectors::v1()
    };
    let manifest = manta_testkit::vectors::write_fixture_set(&spec, dir).unwrap();
    (dir.join("v1.wav"), manifest)
}

fn wav_samples(path: &Path) -> Vec<Complex32> {
    let mut r = hound::WavReader::open(path).unwrap();
    let s: Vec<f32> = r.samples::<f32>().map(Result::unwrap).collect();
    s.as_chunks::<2>()
        .0
        .iter()
        .map(|&[re, im]| Complex32::new(re, im))
        .collect()
}

fn cf32_bytes(samples: &[Complex32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(samples.len() * 8);
    for s in samples {
        b.extend_from_slice(&s.re.to_le_bytes());
        b.extend_from_slice(&s.im.to_le_bytes());
    }
    b
}

/// The metadata records of a recording.
fn records(payload: &Path) -> Vec<MetadataRecord> {
    std::fs::read_to_string(metadata_path(payload))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// `p` as a quoted TOML basic string with backslashes and quotes escaped,
/// so a Windows temp path's `\U` is not read as a unicode escape.
fn toml_str(p: &Path) -> String {
    format!(
        "\"{}\"",
        p.display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    )
}

#[test]
fn a_run_records_its_input_and_decodes_exactly_as_without_recording() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, manifest) = v1_fixture(dir.path());
    let rec = dir.path().join("session.cf32");
    let wav = wav.as_os_str();
    let plain = run_ok(&[
        "run".as_ref(),
        "--source".as_ref(),
        wav,
        "--source-iq".as_ref(),
        "--json".as_ref(),
    ]);
    let recorded = run_ok(&[
        "run".as_ref(),
        "--source".as_ref(),
        wav,
        "--source-iq".as_ref(),
        "--json".as_ref(),
        "--record-iq".as_ref(),
        rec.as_os_str(),
    ]);
    // Decoding continues unaffected: the same stdout, byte for byte.
    assert!(!plain.stdout.is_empty());
    assert_eq!(plain.stdout, recorded.stdout);
    let stderr = String::from_utf8_lossy(&recorded.stderr);
    let n = (manifest.fs * manifest.duration_s) as u64;
    assert!(
        stderr.contains(&format!(
            "recording IQ to {}; metadata: {}",
            rec.display(),
            metadata_path(&rec).display()
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "recording finished: {}, {n} samples",
            rec.display()
        )),
        "{stderr}"
    );
    // Rate, centre and start time; the replay's epoch is the WAV's mtime.
    let mtime = std::fs::metadata(wav).unwrap().modified().unwrap();
    let start = mtime.duration_since(std::time::UNIX_EPOCH).unwrap();
    let recs = records(&rec);
    let MetadataRecord::Header(h) = &recs[0] else {
        panic!("{recs:?}")
    };
    assert_eq!(
        h,
        &RecordingHeader {
            schema: "manta-iq.v1".into(),
            sample_format: "cf32_le".into(),
            sample_rate_hz: manifest.fs,
            center_freq_hz: manifest.center_freq_hz,
            start_unix_seconds: start.as_secs() as i64,
            start_nanoseconds: start.subsec_nanos(),
            rf_passband_hz: [-manifest.fs / 2.0, manifest.fs / 2.0],
            trusted_band_hz: None,
            analytic_guard_hz: 0.0,
            iq_swapped: false,
            input: None,
            band: None,
            chunk: None,
        }
    );
    assert_eq!(
        recs.last().unwrap(),
        &MetadataRecord::End {
            sample_count: n,
            reason: EndReason::Eof
        }
    );
    // The payload is the decoded samples, bit for bit.
    assert_eq!(
        std::fs::read(&rec).unwrap(),
        cf32_bytes(&wav_samples(Path::new(wav)))
    );
}

#[test]
fn a_recording_replays_to_the_same_spots_on_every_run() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, _) = v1_fixture(dir.path());
    let rec = dir.path().join("session.cf32");
    run_ok(&[
        "run".as_ref(),
        "--source".as_ref(),
        wav.as_os_str(),
        "--source-iq".as_ref(),
        "--json".as_ref(),
        "--record-iq".as_ref(),
        rec.as_os_str(),
    ]);
    // decode: three runs, identical, with the known callsign; and the same
    // report as the WAV it was recorded from.
    let decode = |p: &Path| run_ok(&["decode".as_ref(), p.as_os_str(), "--json".as_ref()]).stdout;
    let first = decode(&rec);
    assert!(String::from_utf8_lossy(&first).contains("W1AW"));
    assert_eq!(decode(&rec), first);
    assert_eq!(decode(&rec), first);
    assert_eq!(decode(&wav), first);
    // run: three runs, identical, with a spot.
    let replay = |p: &Path| {
        run_ok(&[
            "run".as_ref(),
            "--source".as_ref(),
            p.as_os_str(),
            "--source-iq".as_ref(),
            "--json".as_ref(),
        ])
        .stdout
    };
    let first = replay(&rec);
    assert!(String::from_utf8_lossy(&first).contains("W1AW"));
    assert_eq!(replay(&rec), first);
    assert_eq!(replay(&rec), first);
    // A copied pair, its mtime moved, replays the same.
    let copy = dir.path().join("copy.cf32");
    std::fs::copy(&rec, &copy).unwrap();
    std::fs::copy(metadata_path(&rec), metadata_path(&copy)).unwrap();
    let touched = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    for p in [copy.clone(), metadata_path(&copy)] {
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(touched)
            .unwrap();
    }
    assert_eq!(replay(&copy), first);

    // With the spot servers up (the epoch and spot ids come from the
    // recording), the original and the copy replay identically, run after
    // run. MAN-570: port 0 on every listener; the daemon reports the
    // ports it really bound in its `listening:` banner.
    let served = |p: &Path| {
        let cfg = dir.path().join("server.toml");
        std::fs::write(
            &cfg,
            "[server]\nstation_callsign = \"W1AW\"\nbind_addr = \"127.0.0.1\"\n\
             telnet_port = 0\njson_port = 0\nmetrics_port = 0\n",
        )
        .unwrap();
        let mut cmd = manta();
        cmd.args(["run", "--config"])
            .arg(&cfg)
            .arg("--source")
            .arg(p)
            .args(["--source-iq", "--json"])
            .stdout(Stdio::piped());
        let mut daemon = spawn_daemon_reporting_ports(cmd, Duration::from_secs(60));
        let stdout = daemon.child().stdout.take().unwrap();
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut std::io::BufReader::new(stdout), &mut out).unwrap();
        let status = daemon.child().wait().unwrap();
        assert!(
            status.success(),
            "manta run --config {:?} failed: {}",
            cfg,
            daemon.stderr_so_far()
        );
        out
    };
    let first_served = served(&rec);
    assert!(String::from_utf8_lossy(&first_served).contains("W1AW"));
    assert_eq!(served(&rec), first_served);
    assert_eq!(served(&copy), first_served);

    // Recording onto the replayed file itself is refused, untouched.
    let before = std::fs::read(&rec).unwrap();
    let (code, stderr) = stderr_of(&[
        "run".as_ref(),
        "--source".as_ref(),
        rec.as_os_str(),
        "--source-iq".as_ref(),
        "--record-iq".as_ref(),
        rec.as_os_str(),
    ]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("error: IQ recording destination already exists:"),
        "{stderr}"
    );
    assert_eq!(std::fs::read(&rec).unwrap(), before);
}

/// `record_iq` follows `run`'s precedence, `--record-iq` over
/// `MANTA_INPUT_RECORD_IQ` over the config file, and a CLI or environment
/// path resolves against the working directory, not the config's.
#[test]
fn record_iq_precedence_is_cli_then_environment_then_file() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, _) = v1_fixture(dir.path());
    let cfg_dir = dir.path().join("cfg");
    let work = dir.path().join("work");
    std::fs::create_dir(&cfg_dir).unwrap();
    std::fs::create_dir(&work).unwrap();
    let cfg = cfg_dir.join("manta.toml");
    std::fs::write(
        &cfg,
        format!(
            "[input]\ntype = \"file\"\npath = {}\niq = true\nrecord_iq = \"file.cf32\"\n",
            toml_str(&wav)
        ),
    )
    .unwrap();
    let run = |env: Option<&str>, cli: Option<&str>| {
        let mut cmd = manta();
        cmd.current_dir(&work)
            .args(["run", "--json", "--config"])
            .arg(&cfg);
        if let Some(env) = env {
            cmd.env("MANTA_INPUT_RECORD_IQ", env);
        }
        if let Some(cli) = cli {
            cmd.args(["--record-iq", cli]);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(Some("env-only.cf32"), None);
    assert!(work.join("env-only.cf32").exists());
    assert!(metadata_path(&work.join("env-only.cf32")).exists());
    assert!(!cfg_dir.join("file.cf32").exists());
    assert!(!cfg_dir.join("env-only.cf32").exists());

    run(Some("env-ignored.cf32"), Some("cli.cf32"));
    assert!(work.join("cli.cf32").exists());
    assert!(!work.join("env-ignored.cf32").exists());
    assert!(!cfg_dir.join("file.cf32").exists());

    run(None, None);
    assert!(cfg_dir.join("file.cf32").exists());
    assert!(!work.join("file.cf32").exists());
}

/// A source flag that replaces the configured input(s) drops their
/// `record_iq` (file or environment) with their other keys: the new
/// source is not recorded to the replaced receiver's capture path.
#[test]
fn a_source_flag_drops_the_replaced_inputs_record_iq() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, _) = v1_fixture(dir.path());
    let typed = dir.path().join("typed.toml");
    std::fs::write(
        &typed,
        format!(
            "[input]\ntype = \"file\"\npath = {}\niq = true\nrecord_iq = \"typed.cf32\"\n",
            toml_str(&wav)
        ),
    )
    .unwrap();
    let entry = |name: &str, rec: &str| {
        format!(
            "[[input]]\nname = \"{name}\"\ntype = \"file\"\npath = {}\niq = true\n\
             record_iq = \"{rec}\"\n\n",
            toml_str(&wav)
        )
    };
    let several = dir.path().join("several.toml");
    std::fs::write(&several, entry("a", "a.cf32") + &entry("b", "b.cf32")).unwrap();
    for (cfg, env) in [(&typed, None), (&typed, Some("env.cf32")), (&several, None)] {
        let mut cmd = manta();
        cmd.current_dir(dir.path())
            .args(["run", "--json", "--source"])
            .arg(&wav)
            .args(["--source-iq", "--config"])
            .arg(cfg);
        if let Some(env) = env {
            cmd.env("MANTA_INPUT_RECORD_IQ", env);
        }
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert!(!stderr.contains("recording IQ to"), "{stderr}");
        for rec in ["typed.cf32", "env.cf32", "a.cf32", "b.cf32"] {
            let rec = dir.path().join(rec);
            assert!(!rec.exists(), "{}: {stderr}", rec.display());
            assert!(!metadata_path(&rec).exists(), "{}", rec.display());
        }
    }
}

#[test]
fn recorded_gaps_replay_through_run_and_decode_without_splicing() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, manifest) = v1_fixture(dir.path());
    let samples = wav_samples(&wav);
    let header = RecordingHeader {
        schema: "manta-iq.v1".into(),
        sample_format: "cf32_le".into(),
        sample_rate_hz: manifest.fs,
        center_freq_hz: manifest.center_freq_hz,
        start_unix_seconds: 1_792_407_600,
        start_nanoseconds: 0,
        rf_passband_hz: [-manifest.fs / 2.0, manifest.fs / 2.0],
        trusted_band_hz: None,
        analytic_guard_hz: 0.0,
        iq_swapped: false,
        input: None,
        band: None,
        chunk: None,
    };
    let write = |name: &str, gap: Option<(u64, u64)>| {
        let p = dir.path().join(name);
        std::fs::write(&p, cf32_bytes(&samples)).unwrap();
        let mut meta = MetadataRecord::Header(header.clone()).to_line();
        if let Some((before_sample, missing_samples)) = gap {
            meta += &MetadataRecord::Gap {
                before_sample,
                missing_samples,
                spliced: false,
            }
            .to_line();
        }
        meta += &MetadataRecord::End {
            sample_count: samples.len() as u64,
            reason: EndReason::Stopped,
        }
        .to_line();
        std::fs::write(metadata_path(&p), meta).unwrap();
        p
    };
    let fs = manifest.fs as u64;
    let gapped = write("gapped.cf32", Some((15 * fs, 10 * fs)));
    let smooth = write("smooth.cf32", None);
    let replay = |p: &Path| {
        run_ok(&[
            "run".as_ref(),
            "--source".as_ref(),
            p.as_os_str(),
            "--source-iq".as_ref(),
            "--json".as_ref(),
        ])
        .stdout
    };
    let first = replay(&gapped);
    assert!(!first.is_empty());
    assert_eq!(replay(&gapped), first);
    assert_eq!(replay(&gapped), first);
    // The outage is not spliced away: the events differ from the gap-free
    // recording of the same samples.
    assert_ne!(replay(&smooth), first);

    // `decode` segments at the gap too: the same bytes on every run, a
    // spot in them, and not the gap-free recording's report.
    let decode = |p: &Path| run_ok(&["decode".as_ref(), p.as_os_str(), "--json".as_ref()]).stdout;
    let report = decode(&gapped);
    assert!(String::from_utf8_lossy(&report).contains("W1AW"));
    assert_eq!(decode(&gapped), report);
    assert_eq!(decode(&gapped), report);
    assert_ne!(decode(&smooth), report);

    // `oracle` reads a gap-free recording as it reads the WAV, and refuses
    // to splice a gapped one.
    let csv = dir.path().join("rbn.csv");
    std::fs::write(
        &csv,
        "callsign,de_pfx,de_cont,freq,band,dx,dx_pfx,dx_cont,mode,db,date,speed,tx_mode\n",
    )
    .unwrap();
    let oracle = |p: &Path| {
        manta()
            .args([
                "oracle".as_ref(),
                p.as_os_str(),
                csv.as_os_str(),
                // MAN-249: `oracle --spotter` has no default.
                "--spotter".as_ref(),
                "N0ABC".as_ref(),
                "--capture-start".as_ref(),
                "2026-10-19T00:00:00Z".as_ref(),
            ])
            .output()
            .unwrap()
    };
    let from_wav = oracle(&wav);
    assert!(from_wav.status.success());
    assert_eq!(oracle(&smooth).stdout, from_wav.stdout);
    let out = oracle(&gapped);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("has input gaps"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (code, stderr) = stderr_of(&[
        "run".as_ref(),
        "--source".as_ref(),
        gapped.as_os_str(),
        "--source-iq".as_ref(),
        "--capture-rate-hz".as_ref(),
        "48000".as_ref(),
    ]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains(
            "cannot decimate an IQ recording with gaps; replay at its recorded sample rate"
        ),
        "{stderr}"
    );
    // Asking for the recorded rate is no rate change; a gap-free recording
    // still decimates.
    let rate = format!("{}", manifest.fs);
    let same_rate = run_ok(&[
        "run".as_ref(),
        "--source".as_ref(),
        gapped.as_os_str(),
        "--source-iq".as_ref(),
        "--json".as_ref(),
        "--capture-rate-hz".as_ref(),
        rate.as_ref(),
    ])
    .stdout;
    assert_eq!(same_rate, first);
    let decimated = run_ok(&[
        "run".as_ref(),
        "--source".as_ref(),
        smooth.as_os_str(),
        "--source-iq".as_ref(),
        "--json".as_ref(),
        "--capture-rate-hz".as_ref(),
        "48000".as_ref(),
    ])
    .stdout;
    assert!(String::from_utf8_lossy(&decimated).contains("W1AW"));

    // A centre override moves only the RF origin: the recording's gap
    // still segments `decode`, and still refuses decimation under `run`.
    let moved = format!("{}", manifest.center_freq_hz + 1_000.0);
    let decode_at = |p: &Path| {
        run_ok(&[
            "decode".as_ref(),
            p.as_os_str(),
            "--json".as_ref(),
            "--center-freq-hz".as_ref(),
            moved.as_ref(),
        ])
        .stdout
    };
    let moved_report = decode_at(&gapped);
    assert!(String::from_utf8_lossy(&moved_report).contains("W1AW"));
    assert_ne!(moved_report, report);
    assert_ne!(decode_at(&smooth), moved_report);
    let (code, stderr) = stderr_of(&[
        "run".as_ref(),
        "--source".as_ref(),
        gapped.as_os_str(),
        "--source-iq".as_ref(),
        "--dial-freq-hz".as_ref(),
        moved.as_ref(),
        "--capture-rate-hz".as_ref(),
        "48000".as_ref(),
    ]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("cannot decimate an IQ recording with gaps"),
        "{stderr}"
    );

    // Headerless cf32 (the same samples without metadata) decimates too.
    let raw = dir.path().join("raw.cf32");
    std::fs::write(&raw, cf32_bytes(&samples)).unwrap();
    let centre = format!("{}", manifest.center_freq_hz);
    let raw_decimated = run_ok(&[
        "run".as_ref(),
        "--source".as_ref(),
        raw.as_os_str(),
        "--source-iq".as_ref(),
        "--iq-format".as_ref(),
        "cf32".as_ref(),
        "--sample-rate-hz".as_ref(),
        rate.as_ref(),
        "--dial-freq-hz".as_ref(),
        centre.as_ref(),
        "--json".as_ref(),
        "--capture-rate-hz".as_ref(),
        "48000".as_ref(),
    ])
    .stdout;
    assert!(String::from_utf8_lossy(&raw_decimated).contains("W1AW"));
}

#[test]
fn an_existing_destination_fails_startup_and_is_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, _) = v1_fixture(dir.path());
    let rec = dir.path().join("session.cf32");
    std::fs::write(&rec, b"keep").unwrap();
    let (code, stderr) = stderr_of(&[
        "run".as_ref(),
        "--source".as_ref(),
        wav.as_os_str(),
        "--source-iq".as_ref(),
        "--record-iq".as_ref(),
        rec.as_os_str(),
    ]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains(&format!(
            "error: IQ recording destination already exists: {}",
            rec.display()
        )),
        "{stderr}"
    );
    assert_eq!(std::fs::read(&rec).unwrap(), b"keep");
    assert!(!metadata_path(&rec).exists());
}

#[test]
fn headerless_cf32_and_ci16_decode_like_the_equivalent_wavs() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, manifest) = v1_fixture(dir.path());
    let samples = wav_samples(&wav);
    let rate = format!("{}", manifest.fs);
    let centre = format!("{}", manifest.center_freq_hz);

    let raw = dir.path().join("external.cf32");
    std::fs::write(&raw, cf32_bytes(&samples)).unwrap();
    let decode_raw = |p: &Path, format: &str| {
        run_ok(&[
            "decode".as_ref(),
            p.as_os_str(),
            "--iq-format".as_ref(),
            format.as_ref(),
            "--sample-rate-hz".as_ref(),
            rate.as_ref(),
            "--center-freq-hz".as_ref(),
            centre.as_ref(),
            "--json".as_ref(),
        ])
        .stdout
    };
    let wav_report = run_ok(&[
        "decode".as_ref(),
        wav.as_os_str(),
        "--center-freq-hz".as_ref(),
        centre.as_ref(),
        "--json".as_ref(),
    ])
    .stdout;
    assert!(String::from_utf8_lossy(&wav_report).contains("W1AW"));
    assert_eq!(decode_raw(&raw, "cf32"), wav_report);

    // ci16 against the same samples quantized into a PCM16 WAV.
    let q = |v: f32| (v * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
    let pcm = dir.path().join("pcm16.wav");
    let mut w = hound::WavWriter::create(
        &pcm,
        hound::WavSpec {
            channels: 2,
            sample_rate: manifest.fs as u32,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .unwrap();
    let mut ci16 = Vec::new();
    for s in &samples {
        for v in [q(s.re), q(s.im)] {
            w.write_sample(v).unwrap();
            ci16.extend_from_slice(&v.to_le_bytes());
        }
    }
    w.finalize().unwrap();
    let raw16 = dir.path().join("external.ci16");
    std::fs::write(&raw16, ci16).unwrap();
    let pcm_report = run_ok(&[
        "decode".as_ref(),
        pcm.as_os_str(),
        "--center-freq-hz".as_ref(),
        centre.as_ref(),
        "--json".as_ref(),
    ])
    .stdout;
    assert_eq!(decode_raw(&raw16, "ci16"), pcm_report);

    // run takes the same file with --dial-freq-hz as its centre.
    let run_raw = |extra: &[&std::ffi::OsStr]| {
        let mut args: Vec<&std::ffi::OsStr> = vec![
            "run".as_ref(),
            "--source".as_ref(),
            raw.as_os_str(),
            "--source-iq".as_ref(),
            "--iq-format".as_ref(),
            "cf32".as_ref(),
            "--sample-rate-hz".as_ref(),
            rate.as_ref(),
            "--json".as_ref(),
        ];
        args.extend_from_slice(extra);
        args.iter().map(|a| a.to_os_string()).collect::<Vec<_>>()
    };
    let with_dial = run_raw(&["--dial-freq-hz".as_ref(), centre.as_ref()]);
    let out = manta().args(&with_dial).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("W1AW"));
    // ci16 through run: the same as the equivalent PCM16 WAV through run.
    let run16 = |p: &Path, extra: &[&std::ffi::OsStr]| {
        let mut args: Vec<&std::ffi::OsStr> = vec![
            "run".as_ref(),
            "--source".as_ref(),
            p.as_os_str(),
            "--source-iq".as_ref(),
            "--dial-freq-hz".as_ref(),
            centre.as_ref(),
            "--json".as_ref(),
        ];
        args.extend_from_slice(extra);
        run_ok(&args).stdout
    };
    let ci16_run = run16(
        &raw16,
        &[
            "--iq-format".as_ref(),
            "ci16".as_ref(),
            "--sample-rate-hz".as_ref(),
            rate.as_ref(),
        ],
    );
    assert!(String::from_utf8_lossy(&ci16_run).contains("W1AW"));
    assert_eq!(ci16_run, run16(&pcm, &[]));

    // The same file described by `[input]` keys (relative to the config)
    // runs exactly as the flags describe it; `config check` reports them.
    let cfg = dir.path().join("manta.toml");
    std::fs::write(
        &cfg,
        format!(
            "[input]\ntype = \"file\"\npath = \"external.cf32\"\niq = true\n\
             iq_format = \"cf32\"\nsample_rate_hz = {rate}\ncenter_freq_hz = {centre}\n"
        ),
    )
    .unwrap();
    let from_config = run_ok(&[
        "run".as_ref(),
        "--config".as_ref(),
        cfg.as_os_str(),
        "--json".as_ref(),
    ]);
    assert_eq!(from_config.stdout, out.stdout);
    let check = run_ok(&[
        "config".as_ref(),
        "check".as_ref(),
        "--config".as_ref(),
        cfg.as_os_str(),
    ]);
    let check = String::from_utf8_lossy(&check.stdout).into_owned()
        + &String::from_utf8_lossy(&check.stderr);
    assert!(
        check.contains(&format!("iq_format=cf32 sample_rate_hz={rate}")),
        "{check}"
    );

    // Missing metadata: the command-specific message.
    let (code, stderr) = stderr_of(&[
        "decode".as_ref(),
        raw.as_os_str(),
        "--iq-format".as_ref(),
        "cf32".as_ref(),
    ]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("error: headerless IQ requires --sample-rate-hz and --center-freq-hz"),
        "{stderr}"
    );
    let out = manta().args(run_raw(&[])).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error: headerless IQ requires --sample-rate-hz and --dial-freq-hz"),
        "{stderr}"
    );
}

#[test]
fn a_service_config_records_relative_to_its_file_and_config_check_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let svc = dir.path().join("svc");
    std::fs::create_dir(&svc).unwrap();
    let (wav, manifest) = v1_fixture(&svc);
    let toml = svc.join("manta.toml");
    std::fs::write(
        &toml,
        "[input]\ntype = \"file\"\npath = \"v1.wav\"\niq = true\nrecord_iq = \"cap.cf32\"\n",
    )
    .unwrap();
    let rec = svc.join("cap.cf32");

    let check = run_ok(&[
        "config".as_ref(),
        "check".as_ref(),
        "--config".as_ref(),
        toml.as_os_str(),
    ]);
    let summary = String::from_utf8_lossy(&check.stdout).into_owned()
        + &String::from_utf8_lossy(&check.stderr);
    assert!(
        summary.contains(&format!("record_iq={}", rec.display())),
        "{summary}"
    );
    assert!(!rec.exists());
    assert!(!manta_input::partial_metadata_path(&rec).exists());

    // `check` reads the input but only `run` records: it says so and
    // creates nothing.
    let check = run_ok(&[
        "check".as_ref(),
        "--duration".as_ref(),
        "1".as_ref(),
        "--config".as_ref(),
        toml.as_os_str(),
    ]);
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(
        stderr.contains("check does not record IQ; ignoring input.record_iq"),
        "{stderr}"
    );
    assert!(!rec.exists());
    assert!(!manta_input::partial_metadata_path(&rec).exists());

    // Run from another directory: the path is the config file's, not the
    // working directory's.
    let out = manta()
        .current_dir(dir.path())
        .args(["run", "--json", "--config"])
        .arg(&toml)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recs = records(&rec);
    assert_eq!(
        recs.last().unwrap(),
        &MetadataRecord::End {
            sample_count: (manifest.fs * manifest.duration_s) as u64,
            reason: EndReason::Eof
        }
    );
    assert_eq!(std::fs::read(&rec).unwrap(), cf32_bytes(&wav_samples(&wav)));
    // A restart with the same destination fails and touches neither file.
    let before = std::fs::read(metadata_path(&rec)).unwrap();
    let payload_before = std::fs::read(&rec).unwrap();
    let out = manta()
        .args(["run", "--json", "--config"])
        .arg(&toml)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(std::fs::read(metadata_path(&rec)).unwrap(), before);
    assert_eq!(std::fs::read(&rec).unwrap(), payload_before);
}

#[test]
fn recording_destinations_reject_generated_path_collisions_before_opening() {
    let dir = tempfile::tempdir().unwrap();
    v1_fixture(dir.path());
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    for other in [
        "capture.meta.jsonl",
        "capture.meta.jsonl.partial",
        "sub/../CAPTURE.META.JSONL",
        "sub/../CAPTURE.META.JSONL.PARTIAL",
    ] {
        for paths in [["capture", other], [other, "capture"]] {
            let config = dir.path().join("collision.toml");
            let entries: String = paths.iter().enumerate().map(|(i, path)| {
                format!(
                    "[[input]]\nname = \"rx{i}\"\ntype = \"file\"\npath = \"v1.wav\"\niq = true\nrecord_iq = \"{path}\"\n"
                )
            }).collect();
            std::fs::write(&config, entries).unwrap();
            let out = manta()
                .args(["run", "--config"])
                .arg(&config)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{paths:?}: {stderr}");
            assert!(
                stderr.contains("give each its own record_iq"),
                "{paths:?}: {stderr}"
            );
            for path in paths {
                let path = dir.path().join(path);
                assert!(!path.exists());
                assert!(!metadata_path(&path).exists());
                assert!(!manta_input::partial_metadata_path(&path).exists());
            }
        }
    }
}

#[test]
fn each_input_of_a_multi_input_daemon_records_its_own_file() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, manifest) = v1_fixture(dir.path());
    let entry = |name: &str, rec: &str| {
        format!(
            "[[input]]\nname = \"{name}\"\ntype = \"file\"\npath = {}\niq = true\n\
             record_iq = \"{rec}\"\n\n",
            toml_str(&wav)
        )
    };
    let toml = dir.path().join("multi.toml");
    std::fs::write(&toml, entry("a", "a.cf32") + &entry("b", "b.cf32")).unwrap();
    let out = manta()
        .args(["run", "--json", "--config"])
        .arg(&toml)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let n = (manifest.fs * manifest.duration_s) as u64;
    for rec in ["a.cf32", "b.cf32"] {
        let rec = dir.path().join(rec);
        assert!(
            stderr.contains(&format!(
                "recording finished: {}, {n} samples",
                rec.display()
            )),
            "{stderr}"
        );
        assert_eq!(std::fs::read(&rec).unwrap(), cf32_bytes(&wav_samples(&wav)));
    }

    // The two recordings replay as a two-input daemon (MAN-13's zero-offset
    // file policy) to the same bytes on every run.
    let replay_toml = dir.path().join("replay.toml");
    let replay_entry = |name: &str, rec: &str| {
        format!("[[input]]\nname = \"{name}\"\ntype = \"file\"\npath = \"{rec}\"\niq = true\n\n")
    };
    std::fs::write(
        &replay_toml,
        replay_entry("a", "a.cf32") + &replay_entry("b", "b.cf32"),
    )
    .unwrap();
    let replay = || {
        run_ok(&[
            "run".as_ref(),
            "--json".as_ref(),
            "--config".as_ref(),
            replay_toml.as_os_str(),
        ])
        .stdout
    };
    let first = replay();
    assert!(String::from_utf8_lossy(&first).contains("W1AW"));
    assert_eq!(replay(), first);
    assert_eq!(replay(), first);

    // Two inputs on one destination, or --record-iq with several inputs,
    // fail before anything opens.
    let dup = dir.path().join("dup.toml");
    std::fs::write(&dup, entry("a", "same.cf32") + &entry("b", "same.cf32")).unwrap();
    let out = manta()
        .args(["run", "--config"])
        .arg(&dup)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("give each its own record_iq"));
    assert!(!dir.path().join("same.cf32").exists());
    // Two spellings of one destination are the same destination, case
    // included (a case-insensitive filesystem would open one file).
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    for other in ["sub/../same.cf32", "SAME.cf32"] {
        let alias = dir.path().join("alias.toml");
        std::fs::write(&alias, entry("a", "same.cf32") + &entry("b", other)).unwrap();
        let out = manta()
            .args(["run", "--config"])
            .arg(&alias)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{other}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("give each its own record_iq"),
            "{other}"
        );
        assert!(!dir.path().join("same.cf32").exists());
        assert!(!dir.path().join("SAME.cf32").exists());
    }
    let out = manta()
        .args(["run", "--record-iq", "x.cf32", "--config"])
        .arg(&toml)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--record-iq records one input"));
}

/// A multi-input startup that fails after its inputs opened (here, an
/// occupied telnet port) removes the empty recordings its openers created,
/// so the next start is not refused by them.
#[test]
fn a_failed_multi_input_startup_leaves_no_recording_behind() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, _) = v1_fixture(dir.path());
    let entry = |name: &str, rec: &str| {
        format!(
            "[[input]]\nname = \"{name}\"\ntype = \"file\"\npath = {}\niq = true\n\
             record_iq = \"{rec}\"\n\n",
            toml_str(&wav)
        )
    };
    let inputs = entry("a", "a.cf32") + &entry("b", "b.cf32");
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let toml = dir.path().join("busy.toml");
    std::fs::write(
        &toml,
        format!(
            "[server]\nstation_callsign = \"W1AW\"\nbind_addr = \"127.0.0.1\"\n\
             telnet_port = {}\njson_port = 0\nmetrics_port = 0\n\n{inputs}",
            busy.local_addr().unwrap().port()
        ),
    )
    .unwrap();
    let out = manta()
        .args(["run", "--json", "--config"])
        .arg(&toml)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    for rec in ["a.cf32", "b.cf32"] {
        let rec = dir.path().join(rec);
        assert!(
            stderr.contains(&format!("recording IQ to {}", rec.display())),
            "{stderr}"
        );
        assert!(!rec.exists(), "{}: {stderr}", rec.display());
        assert!(!metadata_path(&rec).exists(), "{}", rec.display());
        assert!(!manta_input::partial_metadata_path(&rec).exists());
    }
    drop(busy);

    let restart = dir.path().join("restart.toml");
    std::fs::write(&restart, inputs).unwrap();
    run_ok(&[
        "run".as_ref(),
        "--json".as_ref(),
        "--config".as_ref(),
        restart.as_os_str(),
    ]);
    for rec in ["a.cf32", "b.cf32"] {
        assert!(metadata_path(&dir.path().join(rec)).exists());
    }
}

/// `dir/v1.wav` rendered for `seconds`.
#[cfg(unix)]
fn v1_fixture_secs(dir: &Path, seconds: f64) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let spec = manta_testkit::vectors::VectorSpec {
        duration_s: seconds,
        ..manta_testkit::vectors::v1()
    };
    manta_testkit::vectors::write_fixture_set(&spec, dir).unwrap();
    dir.join("v1.wav")
}

/// `manta` limited to writing files of at most `bytes` (a write past it
/// fails with EFBIG instead of raising SIGXFSZ): a storage failure for the
/// recorder only, since stdout and stderr are pipes.
#[cfg(unix)]
fn manta_with_file_size_limit(bytes: u64) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = manta();
    // SAFETY: async-signal-safe libc calls only, between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            let limit = libc::rlimit {
                rlim_cur: bytes as libc::rlim_t,
                rlim_max: bytes as libc::rlim_t,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd
}

/// A recording that cannot be written warns once, leaves decoding exactly
/// as without it, publishes no complete pair and makes `run` exit 1.
#[cfg(unix)]
#[test]
fn a_recording_write_failure_keeps_decoding_and_fails_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let wav = v1_fixture_secs(&dir.path().join("long"), 30.0);
    let args = |extra: &[&std::ffi::OsStr]| {
        let mut a: Vec<std::ffi::OsString> = vec![
            "run".into(),
            "--source".into(),
            wav.as_os_str().into(),
            "--source-iq".into(),
            "--json".into(),
        ];
        a.extend(extra.iter().map(|s| s.to_os_string()));
        a
    };
    let plain = run_ok(&args(&[]).iter().map(|a| a.as_os_str()).collect::<Vec<_>>());
    assert!(String::from_utf8_lossy(&plain.stdout).contains("W1AW"));

    let rec = dir.path().join("session.cf32");
    let out = manta_with_file_size_limit(1 << 20)
        .args(args(&["--record-iq".as_ref(), rec.as_os_str()]))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert_eq!(out.stdout, plain.stdout, "decoding changed: {stderr}");
    let warning = format!("IQ recording stopped: write failed for {}", rec.display());
    assert_eq!(stderr.matches(&warning).count(), 1, "{stderr}");
    assert!(stderr.contains("decoding continues"), "{stderr}");
    assert!(!stderr.contains("recording finished:"), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "error: IQ recording {} is incomplete: it stopped early",
            rec.display()
        )),
        "{stderr}"
    );
    assert!(!metadata_path(&rec).exists());
    assert!(manta_input::partial_metadata_path(&rec).exists());
}

/// In a two-input daemon one recording failing leaves the other input's
/// recording to finish, and the run still exits 1.
#[cfg(unix)]
#[test]
fn one_failing_recording_of_a_multi_input_daemon_leaves_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let short = v1_fixture_secs(&dir.path().join("short"), 2.0);
    let long = v1_fixture_secs(&dir.path().join("long"), 30.0);
    let entry = |name: &str, wav: &Path, rec: &str| {
        format!(
            "[[input]]\nname = \"{name}\"\ntype = \"file\"\npath = {}\niq = true\n\
             record_iq = \"{rec}\"\n\n",
            toml_str(wav)
        )
    };
    let toml = dir.path().join("multi.toml");
    std::fs::write(
        &toml,
        entry("a", &short, "a.cf32") + &entry("b", &long, "b.cf32"),
    )
    .unwrap();
    // 2 s at 96 kS/s is 1.5 MB of cf32; 30 s is 23 MB.
    let out = manta_with_file_size_limit(4 << 20)
        .args(["run", "--json", "--config"])
        .arg(&toml)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let (a, b) = (dir.path().join("a.cf32"), dir.path().join("b.cf32"));
    assert!(
        stderr.contains(&format!(
            "recording finished: {}, 192000 samples",
            a.display()
        )),
        "{stderr}"
    );
    assert_eq!(std::fs::read(&a).unwrap(), cf32_bytes(&wav_samples(&short)));
    assert!(
        stderr.contains(&format!(
            "IQ recording stopped: write failed for {}",
            b.display()
        )),
        "{stderr}"
    );
    assert!(!metadata_path(&b).exists());
}

/// A stop signal ends a never-ending (looping, paced) input through `run`'s
/// shutdown path, which finalizes the recording as `stopped`.
#[cfg(unix)]
#[test]
fn a_stop_signal_finalizes_the_recording() {
    use std::io::BufRead;
    let dir = tempfile::tempdir().unwrap();
    let wav = v1_fixture_secs(&dir.path().join("fixture"), 30.0);
    let rec = dir.path().join("live.cf32");
    let mut child = manta()
        .args([
            "run".as_ref(),
            "--source".as_ref(),
            wav.as_os_str(),
            "--source-iq".as_ref(),
            "--loop".as_ref(),
            "--json".as_ref(),
            "--record-iq".as_ref(),
            rec.as_os_str(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let stderr = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut all = String::new();
        for line in std::io::BufReader::new(stderr).lines() {
            let line = line.unwrap();
            let _ = tx.send(line.clone());
            all.push_str(&line);
            all.push('\n');
        }
        all
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let line = rx
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .expect("run never started recording");
        if line.contains("recording IQ to") {
            break;
        }
    }
    // Some paced samples, then a stop.
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    let status = child.wait().unwrap();
    let stderr = reader.join().unwrap();
    assert!(status.success(), "{status:?}: {stderr}");
    assert!(
        stderr.contains(&format!("recording finished: {}", rec.display())),
        "{stderr}"
    );
    let records = records(&rec);
    let Some(MetadataRecord::End {
        sample_count,
        reason,
    }) = records.last()
    else {
        panic!("no end record: {records:?}");
    };
    assert_eq!(*reason, EndReason::Stopped);
    assert!(*sample_count > 0);
    assert_eq!(std::fs::metadata(&rec).unwrap().len(), sample_count * 8);
}

#[cfg(unix)]
fn timeout_style_stop_keeps_the_recording_replayable(sig: libc::c_int) {
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let rec = dir.path().join("capture.cf32");
    let mut child = manta()
        .args(["run", "--source"])
        .arg(common::fixture_wav())
        .arg("--record-iq")
        .arg(&rec)
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let stderr = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut all = String::new();
        for line in std::io::BufReader::new(stderr).lines() {
            let line = line.unwrap();
            if line.contains("recording IQ to") {
                let _ = tx.send(());
            }
            all.push_str(&line);
            all.push('\n');
        }
        all
    });
    rx.recv_timeout(Duration::from_secs(60))
        .expect("recording did not start");
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        child.try_wait().unwrap().is_none(),
        "fixture ended before signal"
    );
    let pid = child.id() as i32;
    unsafe {
        assert_eq!(libc::kill(pid, sig), 0);
        assert_eq!(libc::kill(-pid, sig), 0);
    }
    let status =
        common::wait_bounded(&mut child, Duration::from_secs(60)).expect("recording did not stop");
    let stderr = reader.join().unwrap();
    assert_eq!(status.code(), Some(0), "{status:?}: {stderr}");
    assert!(
        stderr.contains(&format!("recording finished: {}", rec.display())),
        "{stderr}"
    );
    assert!(metadata_path(&rec).exists());
    assert!(!manta_input::partial_metadata_path(&rec).exists());
    let recs = records(&rec);
    let Some(MetadataRecord::End {
        sample_count,
        reason,
    }) = recs.last()
    else {
        panic!("no end record: {recs:?}");
    };
    assert_eq!(*reason, EndReason::Stopped);
    assert!(*sample_count > 0);
    assert_eq!(sample_count * 8, std::fs::metadata(&rec).unwrap().len());
    run_ok(&[
        "run".as_ref(),
        "--source".as_ref(),
        rec.as_os_str(),
        "--source-iq".as_ref(),
    ]);
}

#[cfg(unix)]
#[test]
fn a_timeout_style_sigint_keeps_the_recording_replayable() {
    timeout_style_stop_keeps_the_recording_replayable(libc::SIGINT);
}

#[cfg(unix)]
#[test]
fn a_timeout_style_sigterm_keeps_the_recording_replayable() {
    timeout_style_stop_keeps_the_recording_replayable(libc::SIGTERM);
}

/// MAN-453, scenario 3: a stop during a long recorded outage in a
/// real-time replay ends the run within 2 s, and the recording it was
/// making is finalized. The replayed recording holds 3 s of samples, a
/// 600 s gap, then 2 s more; SIGTERM lands about 2 s into the gap. Single
/// input and a two-input daemon, as both hand the stop flag to the pacing.
#[cfg(unix)]
#[test]
fn a_stop_signal_during_a_recorded_gap_ends_a_realtime_replay_promptly() {
    use std::io::BufRead;
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    let spec = manta_testkit::vectors::VectorSpec {
        duration_s: 5.0,
        ..manta_testkit::vectors::v1()
    };
    let manifest = manta_testkit::vectors::write_fixture_set(&spec, &fixture).unwrap();
    let samples = wav_samples(&fixture.join("v1.wav"));
    let fs = manifest.fs as u64;
    let gap = MetadataRecord::Gap {
        before_sample: 3 * fs,
        missing_samples: 600 * fs,
        spliced: false,
    };
    let header = RecordingHeader {
        schema: "manta-iq.v1".into(),
        sample_format: "cf32_le".into(),
        sample_rate_hz: manifest.fs,
        center_freq_hz: manifest.center_freq_hz,
        start_unix_seconds: 1_792_407_600,
        start_nanoseconds: 0,
        rf_passband_hz: [-manifest.fs / 2.0, manifest.fs / 2.0],
        trusted_band_hz: None,
        analytic_guard_hz: 0.0,
        iq_swapped: false,
        input: None,
        band: None,
        chunk: None,
    };
    let gapped = dir.path().join("gapped.cf32");
    std::fs::write(&gapped, cf32_bytes(&samples)).unwrap();
    let meta = MetadataRecord::Header(header).to_line()
        + &gap.to_line()
        + &MetadataRecord::End {
            sample_count: samples.len() as u64,
            reason: EndReason::Stopped,
        }
        .to_line();
    std::fs::write(metadata_path(&gapped), meta).unwrap();

    let single_rec = dir.path().join("rec.cf32");
    let single: Vec<std::ffi::OsString> = vec![
        "run".into(),
        "--source".into(),
        gapped.clone().into(),
        "--source-iq".into(),
        "--realtime".into(),
        "--json".into(),
        "--record-iq".into(),
        single_rec.clone().into(),
    ];
    let entry = |name: &str, rec: &str| {
        format!(
            "[[input]]\nname = \"{name}\"\ntype = \"file\"\npath = {}\niq = true\n\
             realtime = true\nrecord_iq = \"{rec}\"\n\n",
            toml_str(&gapped)
        )
    };
    let toml = dir.path().join("multi.toml");
    std::fs::write(&toml, entry("a", "a.cf32") + &entry("b", "b.cf32")).unwrap();
    let multi: Vec<std::ffi::OsString> = vec![
        "run".into(),
        "--json".into(),
        "--config".into(),
        toml.clone().into(),
    ];
    let cases = [
        (single, vec![single_rec]),
        (
            multi,
            vec![dir.path().join("a.cf32"), dir.path().join("b.cf32")],
        ),
    ];
    for (args, recordings) in cases {
        let mut child = manta()
            .args(&args)
            .current_dir(dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let stderr = child.stderr.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut all = String::new();
            for line in std::io::BufReader::new(stderr).lines() {
                let line = line.unwrap();
                let _ = tx.send(line.clone());
                all.push_str(&line);
                all.push('\n');
            }
            all
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let Ok(line) =
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            else {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "{args:?} never started listening: {}",
                    reader.join().unwrap()
                );
            };
            if line.contains("manta: listening") {
                break;
            }
        }
        // The pacing clock starts at the first read: 3 s of samples, then
        // the gap runs until 603 s.
        std::thread::sleep(std::time::Duration::from_secs(5));
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        let signalled = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if signalled.elapsed() > std::time::Duration::from_secs(2) {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "{args:?} did not stop within 2 s of SIGTERM: {}",
                    reader.join().unwrap()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let stderr = reader.join().unwrap();
        assert!(status.success(), "{args:?}: {status:?}: {stderr}");
        for rec in &recordings {
            assert!(
                stderr.contains(&format!("recording finished: {}", rec.display())),
                "{args:?}: {stderr}"
            );
            let records = records(rec);
            assert!(records.contains(&gap), "{records:?}");
            let Some(MetadataRecord::End {
                sample_count,
                reason,
            }) = records.last()
            else {
                panic!("no end record: {records:?}");
            };
            assert_eq!(*reason, EndReason::Stopped);
            assert!(*sample_count > 3 * fs, "{records:?}");
            assert_eq!(std::fs::metadata(rec).unwrap().len(), sample_count * 8);
        }
    }
}

/// The live path: a (fake) KiwiSDR drops its connection and comes back.
/// `run` keeps decoding through the reconnect, and its recording holds the
/// receiver's rate, centre and passband and the outage as a gap record at
/// the stored sample where the stream resumed.
#[cfg(target_os = "linux")]
#[test]
fn a_live_input_outage_is_recorded_as_a_gap() {
    use common::{
        accept_kiwi_session, expect_line, line_channel, send_snd_frames, wait_bounded, KillOnDrop,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(60);
    let dir = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let done = Arc::new(AtomicBool::new(false));
    let fake = std::thread::spawn({
        let done = done.clone();
        move || -> Result<(), String> {
            // Past the 2 s calibration, then a hang-up; the second session
            // streams until the test ends.
            for secs in [4, 120] {
                let mut ws = accept_kiwi_session(&listener, &done)?;
                let until = Instant::now() + Duration::from_secs(secs);
                send_snd_frames(&mut ws, || {
                    done.load(Ordering::Relaxed) || Instant::now() >= until
                });
            }
            Ok(())
        }
    });
    let rec = dir.path().join("kiwi.cf32");
    let launched = std::time::SystemTime::now();
    let mut child = KillOnDrop(
        manta()
            .args([
                "run".as_ref(),
                "--kiwi-host".as_ref(),
                "127.0.0.1".as_ref(),
                "--kiwi-port".as_ref(),
                port.as_ref(),
                "--kiwi-freq-hz".as_ref(),
                "14025000".as_ref(),
                "--json".as_ref(),
                "--record-iq".as_ref(),
                rec.as_os_str(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = line_channel(child.0.stderr.take().unwrap());
    expect_line(&stderr, &["recording IQ to"], WAIT);
    expect_line(&stderr, &["reconnected after"], WAIT);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(unsafe { libc::kill(child.0.id() as i32, libc::SIGINT) }, 0);
    let finished = expect_line(&stderr, &["recording finished:"], WAIT);
    assert!(finished.contains(&rec.display().to_string()), "{finished}");
    let status = wait_bounded(&mut child.0, WAIT).expect("run did not exit");
    assert!(status.success(), "{status:?}");
    done.store(true, Ordering::Relaxed);
    let _ = fake.join();

    let records = records(&rec);
    let Some(MetadataRecord::Header(header)) = records.first() else {
        panic!("no header: {records:?}");
    };
    assert_eq!(header.center_freq_hz, 14_025_000.0);
    assert!(header.sample_rate_hz > 0.0);
    // Sample zero was taken during this run.
    let start = header.start_time().expect("a start time");
    assert!(
        start >= launched - Duration::from_secs(1) && start <= std::time::SystemTime::now(),
        "{header:?}"
    );
    let (lo, hi) = (header.rf_passband_hz[0], header.rf_passband_hz[1]);
    assert!(
        hi - lo < header.sample_rate_hz,
        "a KiwiSDR carries less than its Nyquist span: {header:?}"
    );
    let gaps: Vec<_> = records
        .iter()
        .filter_map(|r| match r {
            MetadataRecord::Gap { before_sample, .. } => Some(*before_sample),
            _ => None,
        })
        .collect();
    let Some(MetadataRecord::End {
        sample_count,
        reason,
    }) = records.last()
    else {
        panic!("no end record: {records:?}");
    };
    assert_eq!(*reason, EndReason::Stopped);
    // The reconnect inside the stream; a stop can add an outage at the end
    // (MAN-258), recorded as a terminal gap at `sample_count`.
    let inside = gaps.iter().filter(|&&g| g > 0 && g < *sample_count).count();
    assert_eq!(inside, 1, "{records:?}");
    assert!(
        gaps.iter().all(|&g| g > 0 && g <= *sample_count),
        "{records:?}"
    );
    assert_eq!(std::fs::metadata(&rec).unwrap().len(), sample_count * 8);
}

/// The headerless-IQ flags refuse a bad format or rate, and a rate without
/// a format, at parse time (exit 2), before any file is read.
#[test]
fn headerless_iq_flags_refuse_bad_values() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("x.cf32");
    std::fs::write(&raw, [0u8; 80]).unwrap();
    let raw = raw.as_os_str();
    for (args, want) in [
        (
            vec![
                "decode".as_ref(),
                raw,
                "--iq-format".as_ref(),
                "cs8".as_ref(),
            ],
            "cs8",
        ),
        (
            vec![
                "decode".as_ref(),
                raw,
                "--iq-format".as_ref(),
                "cf32".as_ref(),
                "--sample-rate-hz".as_ref(),
                "0".as_ref(),
            ],
            "--sample-rate-hz must be above 0",
        ),
        (
            vec![
                "decode".as_ref(),
                raw,
                "--iq-format".as_ref(),
                "ci16".as_ref(),
                "--sample-rate-hz".as_ref(),
                "10000001".as_ref(),
            ],
            "--sample-rate-hz must be above 0",
        ),
        (
            vec![
                "decode".as_ref(),
                raw,
                "--sample-rate-hz".as_ref(),
                "96000".as_ref(),
            ],
            "--iq-format",
        ),
        (
            vec![
                "run".as_ref(),
                "--source".as_ref(),
                raw,
                "--iq-format".as_ref(),
                "cf32".as_ref(),
            ],
            "--source-iq",
        ),
    ] {
        let (code, stderr) = stderr_of(&args);
        assert_eq!(code, 2, "{args:?}: {stderr}");
        assert!(stderr.contains(want), "{args:?}: {stderr}");
    }
}

/// MAN-617: waits at most `secs` for `child`, killing and reaping it on
/// timeout, and returns its status with all of its stderr.
#[cfg(unix)]
fn wait_bounded(mut child: std::process::Child, secs: u64) -> (std::process::ExitStatus, String) {
    use std::io::Read;
    let mut stderr = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut all = String::new();
        let _ = stderr.read_to_string(&mut all);
        all
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("manta did not stop by itself: {}", reader.join().unwrap());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    (status, reader.join().unwrap())
}

/// MAN-617 (AC1, AC2): a paced, looping `listen --record-required` stops by
/// itself when its recording cannot be written, exits 1 naming the file
/// and the cause, and leaves a published pair holding the complete frames
/// that reached the file, which `decode` replays.
#[cfg(unix)]
#[test]
fn a_required_recording_write_failure_stops_listen_and_keeps_a_replayable_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let wav = v1_fixture_secs(&dir.path().join("long"), 30.0);
    let rec = dir.path().join("session.cf32");
    // 2 MiB plus 3 bytes: the payload's last frame is cut short.
    let child = manta_with_file_size_limit((2 << 20) + 3)
        .args([
            "listen".as_ref(),
            "--source".as_ref(),
            wav.as_os_str(),
            "--source-iq".as_ref(),
            "--json".as_ref(),
            "--realtime".as_ref(),
            "--loop".as_ref(),
            "--record-iq".as_ref(),
            rec.as_os_str(),
            "--record-required".as_ref(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (status, stderr) = wait_bounded(child, 90);
    assert_eq!(status.code(), Some(1), "{stderr}");
    let saved: u64 = (2 << 20) / 8;
    assert!(
        stderr.contains(&format!(
            "error: required IQ recording {} stopped: write failed: ",
            rec.display()
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("Saved {saved} samples.")),
        "{stderr}"
    );
    assert!(!stderr.contains("decoding continues"), "{stderr}");
    assert!(!manta_input::partial_metadata_path(&rec).exists());
    let records = records(&rec);
    assert!(matches!(records.first(), Some(MetadataRecord::Header(_))));
    assert_eq!(
        records.last(),
        Some(&MetadataRecord::End {
            sample_count: saved,
            reason: EndReason::Stopped,
        })
    );
    let payload = std::fs::read(&rec).unwrap();
    assert_eq!(payload.len() as u64, saved * 8);
    assert_eq!(payload, cf32_bytes(&wav_samples(&wav)[..saved as usize]));
    run_ok(&["decode".as_ref(), rec.as_os_str(), "--json".as_ref()]);
}

/// MAN-617 (AC10): a required recording with healthy storage finishes at
/// the end of its input and the run exits 0.
#[test]
fn a_required_recording_with_healthy_storage_finishes_at_eof() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, _) = v1_fixture(dir.path());
    let rec = dir.path().join("ok.cf32");
    let out = run_ok(&[
        "run".as_ref(),
        "--source".as_ref(),
        wav.as_os_str(),
        "--source-iq".as_ref(),
        "--json".as_ref(),
        "--record-iq".as_ref(),
        rec.as_os_str(),
        "--record-required".as_ref(),
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let samples = wav_samples(&wav).len() as u64;
    assert!(
        stderr.contains(&format!(
            "recording finished: {}, {samples} samples",
            rec.display()
        )),
        "{stderr}"
    );
    assert_eq!(
        records(&rec).last(),
        Some(&MetadataRecord::End {
            sample_count: samples,
            reason: EndReason::Eof,
        })
    );
}

/// MAN-617 (AC6): a required input's recording failure stops its daemon
/// peers through the shared stop flag; the healthy peer closes as
/// `stopped` and the run exits 1 naming the failed input's file.
#[cfg(unix)]
#[test]
fn a_required_recording_failure_stops_the_multi_input_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let fast = v1_fixture_secs(&dir.path().join("fast"), 30.0);
    let slow_dir = dir.path().join("slow");
    std::fs::create_dir_all(&slow_dir).unwrap();
    let spec = manta_testkit::vectors::VectorSpec {
        duration_s: 30.0,
        fs: 48_000.0,
        ..manta_testkit::vectors::v1()
    };
    manta_testkit::vectors::write_fixture_set(&spec, &slow_dir).unwrap();
    let slow = slow_dir.join("v1.wav");
    let entry = |name: &str, wav: &Path, rec: &str, required: bool| {
        format!(
            "[[input]]\nname = \"{name}\"\ntype = \"file\"\npath = {}\niq = true\n\
             record_iq = \"{rec}\"\nrecord_required = {required}\n\n",
            toml_str(wav)
        )
    };
    let toml = dir.path().join("multi.toml");
    std::fs::write(
        &toml,
        entry("fast", &fast, "fast.cf32", true) + &entry("slow", &slow, "slow.cf32", false),
    )
    .unwrap();
    // 4 MiB is 5.5 s of the 96 kS/s input; the 48 kS/s peer has written
    // about half of that when the fast one fails.
    let child = manta_with_file_size_limit(4 << 20)
        .args(["run", "--json", "--realtime", "--config"])
        .arg(&toml)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (status, stderr) = wait_bounded(child, 90);
    assert_eq!(status.code(), Some(1), "{stderr}");
    let (fast_rec, slow_rec) = (dir.path().join("fast.cf32"), dir.path().join("slow.cf32"));
    assert!(
        stderr.contains(&format!(
            "required IQ recording {} stopped: write failed: ",
            fast_rec.display()
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("recording finished: {}", slow_rec.display())),
        "{stderr}"
    );
    let Some(MetadataRecord::End {
        sample_count,
        reason,
    }) = records(&slow_rec).last().cloned()
    else {
        panic!("no end record");
    };
    assert_eq!(reason, EndReason::Stopped);
    assert!(
        sample_count > 0 && sample_count < 30 * 48_000,
        "{sample_count}"
    );
    assert_eq!(
        records(&fast_rec).last().map(|r| matches!(
            r,
            MetadataRecord::End {
                reason: EndReason::Stopped,
                ..
            }
        )),
        Some(true)
    );
}

/// MAN-617 (AC7): the policy defaults to off; the file can set it, the
/// environment overrides the file, the flag turns it on again, and a
/// source flag that replaces the configured input drops it with the
/// input's destination unless the recording flags are given again.
#[cfg(unix)]
#[test]
fn record_required_respects_config_env_and_source_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let wav = v1_fixture_secs(&dir.path().join("long"), 30.0);
    let cfg = |name: &str, required: Option<bool>| {
        let p = dir.path().join(name);
        let mut body = format!(
            "[input]\ntype = \"file\"\npath = {}\niq = true\nrecord_iq = \"{name}.cf32\"\n",
            toml_str(&wav)
        );
        if let Some(r) = required {
            body.push_str(&format!("record_required = {r}\n"));
        }
        std::fs::write(&p, body).unwrap();
        p
    };
    let check = |cfg: &Path, env: Option<&str>| {
        let mut cmd = manta();
        cmd.current_dir(dir.path())
            .args(["config", "check", "--config"])
            .arg(cfg);
        if let Some(env) = env {
            cmd.env("MANTA_INPUT_RECORD_REQUIRED", env);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let plain = cfg("plain.toml", None);
    let required = cfg("required.toml", Some(true));
    assert!(!check(&plain, None).contains("record_required"));
    let summary = check(&required, None);
    assert!(summary.contains(" record_required=true"), "{summary}");
    assert!(!check(&required, Some("false")).contains("record_required"));
    // config check creates nothing.
    assert!(!dir.path().join("required.toml.cf32").exists());

    // Under a 1 MiB file limit, which policy a run applied shows in how
    // its recording failure is reported.
    let limited = |args: &[&std::ffi::OsStr], env: Option<&str>| {
        let mut cmd = manta_with_file_size_limit(1 << 20);
        cmd.current_dir(dir.path()).args(args);
        if let Some(env) = env {
            cmd.env("MANTA_INPUT_RECORD_REQUIRED", env);
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let stderr = limited(
        &[
            "run".as_ref(),
            "--json".as_ref(),
            "--record-required".as_ref(),
            "--config".as_ref(),
            required.as_os_str(),
        ],
        Some("false"),
    );
    assert!(stderr.contains("error: required IQ recording"), "{stderr}");

    // A source flag drops the replaced input's destination and policy.
    let out = manta()
        .current_dir(dir.path())
        .args(["run", "--json", "--source"])
        .arg(&wav)
        .args(["--source-iq", "--config"])
        .arg(&required)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(!stderr.contains("recording IQ to"), "{stderr}");
    let replaced = dir.path().join("replaced.cf32");
    let stderr = limited(
        &[
            "run".as_ref(),
            "--json".as_ref(),
            "--source".as_ref(),
            wav.as_os_str(),
            "--source-iq".as_ref(),
            "--record-iq".as_ref(),
            replaced.as_os_str(),
            "--config".as_ref(),
            required.as_os_str(),
        ],
        None,
    );
    assert!(stderr.contains("decoding continues"), "{stderr}");
    assert!(!stderr.contains("required IQ recording"), "{stderr}");
}

/// MAN-617 (AC7): a required policy without a destination fails before any
/// input opens (the inputs here do not exist), in `run` and in
/// `config check`; the multi-input flag is refused.
#[test]
fn record_required_without_a_destination_is_rejected_before_io() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.wav");
    let (code, stderr) = stderr_of(&[
        "listen".as_ref(),
        "--source".as_ref(),
        missing.as_os_str(),
        "--source-iq".as_ref(),
        "--record-required".as_ref(),
    ]);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains(
            "error: --record-required needs an IQ recording destination (--record-iq or \
             input.record_iq)"
        ),
        "{stderr}"
    );

    let incomplete = dir.path().join("incomplete.toml");
    std::fs::write(
        &incomplete,
        format!(
            "[input]\ntype = \"file\"\npath = {}\niq = true\nrecord_required = true\n",
            toml_str(&missing)
        ),
    )
    .unwrap();
    let want = "error: input.record_required needs an IQ recording destination \
                (input.record_iq or --record-iq)";
    for cmd in [
        &["run", "--config"][..],
        &["config", "check", "--config"][..],
    ] {
        let mut args: Vec<&std::ffi::OsStr> = cmd.iter().map(|s| s.as_ref()).collect();
        args.push(incomplete.as_os_str());
        let (code, stderr) = stderr_of(&args);
        assert_eq!(code, 1, "{cmd:?}: {stderr}");
        assert!(stderr.contains(want), "{cmd:?}: {stderr}");
    }

    let entry = |name: &str, extra: &str| {
        format!(
            "[[input]]\nname = \"{name}\"\ntype = \"file\"\npath = {}\niq = true\n{extra}\n",
            toml_str(&missing)
        )
    };
    let multi = dir.path().join("multi.toml");
    std::fs::write(
        &multi,
        entry("west", "record_required = true\n") + &entry("east", ""),
    )
    .unwrap();
    let (code, stderr) = stderr_of(&["run".as_ref(), "--config".as_ref(), multi.as_os_str()]);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("error: input \"west\": record_required needs record_iq"),
        "{stderr}"
    );
    let (code, stderr) = stderr_of(&[
        "run".as_ref(),
        "--config".as_ref(),
        multi.as_os_str(),
        "--record-required".as_ref(),
    ]);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains(
            "error: --record-required applies to one input. Set record_required in each \
             [[input]] entry that requires a recording."
        ),
        "{stderr}"
    );
}

<<<<<<< HEAD
/// MAN-625: `dir/v1.wav` rendered for `seconds`, with its manifest.
fn v1_fixture_manifest(dir: &Path, seconds: f64) -> (PathBuf, manta_testkit::vectors::Manifest) {
    std::fs::create_dir_all(dir).unwrap();
    let spec = manta_testkit::vectors::VectorSpec {
        duration_s: seconds,
        ..manta_testkit::vectors::v1()
    };
    let manifest = manta_testkit::vectors::write_fixture_set(&spec, dir).unwrap();
    (dir.join("v1.wav"), manifest)
}

/// MAN-625 (AC1, AC8): a recorder killed with SIGKILL leaves a partial
/// sidecar whose header names the source's rate, centre and start, and
/// `manta decode --json` reads the pair in place, warning once, to the same
/// output as a finalized copy of the same complete frames.
#[cfg(unix)]
#[test]
fn a_killed_recording_decodes_like_its_finalized_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, manifest) = v1_fixture_manifest(&dir.path().join("fixture"), 10.0);
    let rec = dir.path().join("crash.cf32");
    let mut child = manta()
        .args([
            "run".as_ref(),
            "--source".as_ref(),
            wav.as_os_str(),
            "--source-iq".as_ref(),
            "--loop".as_ref(),
            "--json".as_ref(),
            "--record-iq".as_ref(),
            rec.as_os_str(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // One whole fixture's worth of payload, so the prefix decodes.
    let want = (manifest.fs * manifest.duration_s) as u64 * 8;
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    while std::fs::metadata(&rec).map_or(0, |m| m.len()) < want {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the recording never reached {want} bytes");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGKILL) }, 0);
    let status = child.wait().unwrap();
    assert!(!status.success(), "{status:?}");
    let partial = manta_input::partial_metadata_path(&rec);
    assert!(!metadata_path(&rec).exists());
    // The header was on disk before the kill.
    let text = std::fs::read_to_string(&partial).unwrap();
    let first = text.lines().next().expect("a header line");
    let MetadataRecord::Header(h) = serde_json::from_str(first).unwrap() else {
        panic!("{text}")
    };
    let mtime = std::fs::metadata(&wav).unwrap().modified().unwrap();
    let start = mtime.duration_since(std::time::UNIX_EPOCH).unwrap();
    assert_eq!(h.sample_rate_hz, manifest.fs);
    assert_eq!(h.center_freq_hz, manifest.center_freq_hz);
    assert_eq!(
        (h.start_unix_seconds, h.start_nanoseconds),
        (start.as_secs() as i64, start.subsec_nanos())
    );

    // A finalized control of the same complete frames and gaps.
    let payload = std::fs::read(&rec).unwrap();
    let count = payload.len() as u64 / 8;
    let control = dir.path().join("control.cf32");
    std::fs::write(&control, &payload[..(count * 8) as usize]).unwrap();
    let mut meta = String::new();
    for line in text.lines().filter(|l| l.ends_with('}')) {
        match serde_json::from_str::<MetadataRecord>(line) {
            Ok(MetadataRecord::Gap { before_sample, .. }) if before_sample > count => {}
            Ok(r) => meta += &r.to_line(),
            Err(_) => {}
        }
    }
    meta += &MetadataRecord::End {
        sample_count: count,
        reason: EndReason::Stopped,
    }
    .to_line();
    std::fs::write(metadata_path(&control), meta).unwrap();

    let decode = |p: &Path| {
        manta()
            .args(["decode".as_ref(), "--json".as_ref(), p.as_os_str()])
            .output()
            .unwrap()
    };
    let finalized = decode(&control);
    assert!(
        finalized.status.success(),
        "{}",
        String::from_utf8_lossy(&finalized.stderr)
    );
    let unfinished = decode(&rec);
    let stderr = String::from_utf8_lossy(&unfinished.stderr);
    assert!(unfinished.status.success(), "{stderr}");
    let out = String::from_utf8_lossy(&finalized.stdout);
    assert!(out.contains("W1AW"), "{out}");
    let strip =
        |o: &[u8], p: &Path| String::from_utf8_lossy(o).replace(&p.display().to_string(), "REC");
    assert_eq!(
        strip(&unfinished.stdout, &rec),
        strip(&finalized.stdout, &control)
    );
    let warning = format!(
        "warning: IQ recording {} has no end record. Reading {count} complete samples. The \
         recorder may still be running.",
        rec.display()
    );
    assert_eq!(stderr.matches(&warning).count(), 1, "{stderr}");
    assert!(!String::from_utf8_lossy(&finalized.stderr).contains("no end record"));
    // Read-only: both files keep their names and bytes.
    assert_eq!(std::fs::read(&rec).unwrap(), payload);
    assert_eq!(std::fs::read_to_string(&partial).unwrap(), text);
    assert!(!metadata_path(&rec).exists());
}

/// MAN-625 (AC12): an empty partial sidecar (a recording made before
/// MAN-625) points to headerless recovery, and a payload-only copy decodes
/// with the guide's flags.
#[test]
fn an_empty_partial_points_to_headerless_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, manifest) = v1_fixture_manifest(&dir.path().join("fixture"), 10.0);
    let legacy = dir.path().join("legacy.cf32");
    std::fs::write(&legacy, cf32_bytes(&wav_samples(&wav))).unwrap();
    std::fs::write(manta_input::partial_metadata_path(&legacy), "").unwrap();
    let (code, stderr) = stderr_of(&["decode".as_ref(), legacy.as_os_str()]);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains(&format!(
            "error: {} has no complete header record. See docs/GUIDES/iq-recording.md for \
             headerless IQ recovery.",
            manta_input::partial_metadata_path(&legacy).display()
        )),
        "{stderr}"
    );
    let detached = dir.path().join("detached.cf32");
    std::fs::copy(&legacy, &detached).unwrap();
    let rate = manifest.fs.to_string();
    let centre = manifest.center_freq_hz.to_string();
    let out = run_ok(&[
        "decode".as_ref(),
        detached.as_os_str(),
        "--iq-format".as_ref(),
        "cf32".as_ref(),
        "--sample-rate-hz".as_ref(),
        rate.as_ref(),
        "--center-freq-hz".as_ref(),
        centre.as_ref(),
    ]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("W1AW"), "{text}");
}

/// MAN-625 (AC9): with the spot servers up, an unfinished recording (a
/// partial sidecar with no end record, a ragged payload tail and a gap past
/// its payload) replays with the same spot ids and timestamps as the
/// finalized recording of the same prefix, and warns once.
#[test]
fn an_unfinished_recording_keeps_its_replay_identity() {
    let dir = tempfile::tempdir().unwrap();
    let (wav, _) = v1_fixture(dir.path());
    let rec = dir.path().join("session.cf32");
    run_ok(&[
        "run".as_ref(),
        "--source".as_ref(),
        wav.as_os_str(),
        "--source-iq".as_ref(),
        "--json".as_ref(),
        "--record-iq".as_ref(),
        rec.as_os_str(),
    ]);
    let text = std::fs::read_to_string(metadata_path(&rec)).unwrap();
    let count = match records(&rec).last() {
        Some(MetadataRecord::End { sample_count, .. }) => *sample_count,
        other => panic!("{other:?}"),
    };
    let body: String = text
        .lines()
        .filter(|l| !l.contains("\"type\":\"end\""))
        .map(|l| format!("{l}\n"))
        .collect();
    let ahead = MetadataRecord::Gap {
        before_sample: count + 1,
        missing_samples: 4_800,
        spliced: false,
    }
    .to_line();
    let crash = dir.path().join("crash.cf32");
    let mut payload = std::fs::read(&rec).unwrap();
    payload.extend_from_slice(&[7; 3]);
    std::fs::write(&crash, payload).unwrap();
    std::fs::write(
        manta_input::partial_metadata_path(&crash),
        format!("{body}{ahead}{{\"type\":\"ga"),
    )
    .unwrap();
    let served = |p: &Path| {
        let cfg = dir.path().join("server.toml");
        std::fs::write(
            &cfg,
            "[server]\nstation_callsign = \"W1AW\"\nbind_addr = \"127.0.0.1\"\n\
             telnet_port = 0\njson_port = 0\nmetrics_port = 0\n",
        )
        .unwrap();
        let mut cmd = manta();
        cmd.args(["run", "--config"])
            .arg(&cfg)
            .arg("--source")
            .arg(p)
            .args(["--source-iq", "--json"])
            .stdout(Stdio::piped());
        let mut daemon = spawn_daemon_reporting_ports(cmd, Duration::from_secs(60));
        let stdout = daemon.child().stdout.take().unwrap();
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut std::io::BufReader::new(stdout), &mut out).unwrap();
        let status = daemon.child().wait().unwrap();
        let stderr = daemon.stderr_so_far();
        assert!(status.success(), "manta run {p:?} failed: {stderr}");
        (out, stderr)
    };
    let (finalized, finalized_err) = served(&rec);
    let (unfinished, unfinished_err) = served(&crash);
    // The served run's events, stamped from the recording's epoch, with
    // its spot nonce (`an_unfinished_recording_hashes_only_its_replayable_prefix`).
    let events = String::from_utf8_lossy(&finalized);
    assert!(events.contains("W1AW"), "{events}");
    assert_eq!(String::from_utf8_lossy(&unfinished), events);
    let warning = format!(
        "warning: IQ recording {} has no end record. Reading {count} complete samples.",
        crash.display()
    );
    assert_eq!(
        unfinished_err.matches(&warning).count(),
        1,
        "{unfinished_err}"
    );
    assert!(!finalized_err.contains("no end record"), "{finalized_err}");
=======
/// MAN-805: `dir/<name>`, a 60 s signal-free manta IQ recording whose
/// metadata declares `sample_rate_hz`, centred on 14 MHz and starting at
/// 2026-10-19T00:00:00Z. `[-40, 40]` Hz lies inside +-fs/2 at 93.75 Hz.
fn low_rate_recording(dir: &Path, name: &str, sample_rate_hz: f64) -> PathBuf {
    let path = dir.join(name);
    let samples = vec![Complex32::new(0.01, 0.0); (sample_rate_hz * 60.0) as usize];
    manta_testkit::beacon::write_recording(
        &path,
        &samples,
        &manta_testkit::beacon::RecordingSpec {
            sample_rate_hz,
            center_freq_hz: 14_000_000.0,
            start_unix_seconds: 1_792_368_000,
            start_nanoseconds: 0,
            rf_passband_hz: [-40.0, 40.0],
            trusted_band_hz: None,
        },
        &[],
    )
    .unwrap();
    path
}

/// MAN-805: runs `manta args`, waiting at most 20 s; a command that does
/// not stop by then is killed and the test fails by name instead of
/// hanging the suite. Returns the exit code and all of stderr.
fn stderr_within_20s(args: &[&std::ffi::OsStr]) -> (i32, String) {
    use std::io::Read;
    let mut child = manta()
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut all = String::new();
        let _ = stderr.read_to_string(&mut all);
        all
    });
    let Some(status) = common::wait_bounded(&mut child, Duration::from_secs(20)) else {
        let _ = child.kill();
        let _ = child.wait();
        panic!(
            "manta {args:?} did not stop within 20 s: {}",
            reader.join().unwrap()
        );
    };
    (status.code().unwrap_or(-1), reader.join().unwrap())
}

/// MAN-805 (AC1): `decode` refuses a recording declaring 93.75 Hz, and
/// headerless cf32 given `--sample-rate-hz 93.75`, with the file error
/// naming the 375 Hz floor. Before, the channelizer was built with one
/// channel and a hop of 0 and the decode panicked dividing by it.
#[test]
fn decode_refuses_iq_declaring_a_rate_below_375_hz() {
    let dir = tempfile::tempdir().unwrap();
    let rec = low_rate_recording(dir.path(), "low.cf32", 93.75);
    let raw = dir.path().join("raw.cf32");
    std::fs::write(&raw, [0u8; 800]).unwrap();
    for args in [
        vec!["decode".as_ref(), rec.as_os_str()],
        vec![
            "decode".as_ref(),
            raw.as_os_str(),
            "--iq-format".as_ref(),
            "cf32".as_ref(),
            "--sample-rate-hz".as_ref(),
            "93.75".as_ref(),
            "--center-freq-hz".as_ref(),
            "14000000".as_ref(),
        ],
    ] {
        let (code, stderr) = stderr_of(&args);
        assert_eq!(code, 1, "{args:?}: {stderr}");
        assert!(
            stderr.contains("a sample rate of 93.75 Hz"),
            "{args:?}: {stderr}"
        );
        assert!(stderr.contains("at least 375 Hz"), "{args:?}: {stderr}");
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
    }
}

/// MAN-805 (AC2): `oracle` refuses a recording declaring 187.5 Hz at open.
/// Before, the channelizer's hop of 0 kept its loop from advancing, so the
/// command never returned and allocated without bound.
#[test]
fn oracle_refuses_a_recording_below_375_hz_instead_of_hanging() {
    let dir = tempfile::tempdir().unwrap();
    let rec = low_rate_recording(dir.path(), "low.cf32", 187.5);
    let csv = dir.path().join("rbn.csv");
    std::fs::write(
        &csv,
        "callsign,de_pfx,de_cont,freq,band,dx,dx_pfx,dx_cont,mode,db,date,speed,tx_mode\n\
         K5TR,K,NA,14000.0,20m,W1AW,K,NA,CW,25,2026-10-19 00:00:25,20,CQ\n",
    )
    .unwrap();
    let (code, stderr) = stderr_within_20s(&[
        "oracle".as_ref(),
        rec.as_os_str(),
        csv.as_os_str(),
        "--spotter".as_ref(),
        "K5TR".as_ref(),
        "--capture-start".as_ref(),
        "2026-10-19T00:00:00Z".as_ref(),
    ]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("a sample rate of 187.5 Hz"), "{stderr}");
    assert!(stderr.contains("at least 375 Hz"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

/// MAN-805 (AC3): `run` replaying a recording declaring 93.75 Hz refuses
/// it at open. Before, the listen path's segment sizing divided by the
/// channelizer's hop of 0 and panicked.
#[test]
fn run_refuses_a_recording_below_375_hz_at_open() {
    let dir = tempfile::tempdir().unwrap();
    let rec = low_rate_recording(dir.path(), "low.cf32", 93.75);
    let (code, stderr) = stderr_within_20s(&[
        "run".as_ref(),
        "--source".as_ref(),
        rec.as_os_str(),
        "--source-iq".as_ref(),
        "--dial-freq-hz".as_ref(),
        "14000000".as_ref(),
    ]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("a sample rate of 93.75 Hz"), "{stderr}");
    assert!(stderr.contains("at least 375 Hz"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
>>>>>>> 21888a007425e0f8be0d6107fd4b4028cfb36632
}
