//! MAN-524 byte-identity check: one `FINGERPRINT` line (vector, engine, exit
//! code, stdout bytes, SHA-256 of stdout) per `manta decode --json` run over
//! V1-V10, V8w, V31, V34, V51 and VR1-VR8, for both engines. Run once on each
//! build and diff, like `crates/manta-engine/tests/man398_grid.rs`:
//! `cargo test --release -p manta-cli --test decode_fingerprints -- --ignored --nocapture | grep ^FINGERPRINT`
//! (MAN-528: on a memory-limited host, prefix `MANTA_FINGERPRINT_JOBS=4` to
//! render and decode four vectors at a time; unset, all run at once).
//!
//! MAN-761 paired mode: set both `MANTA_FINGERPRINT_BASE_BIN` and
//! `MANTA_FINGERPRINT_CANDIDATE_BIN` to absolute executable paths (a release
//! binary, or a wrapper that runs one under emulation) and each vector is
//! rendered once and decoded by both, asserting success, non-empty output and
//! byte-identical stdout per vector and engine. `scripts/build-arm64-pgo.sh`
//! runs it on the pinned and profile-guided arm64 binaries before packaging.
//! Setting only one of the two is an error.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use manta_dsp::decimate::Decimator;
use manta_testkit::vectors;
use num_complex::Complex32;
use sha2::{Digest, Sha256};

/// Writes one vector's WAV (and optional config) into `dir`; returns the
/// WAV path and any extra `decode` arguments.
fn render(name: &str, dir: &Path) -> (PathBuf, Vec<String>) {
    let plain = |spec: vectors::VectorSpec| {
        vectors::write_fixture_set(&spec, dir).unwrap();
        (dir.join(format!("{}.wav", spec.name)), Vec::new())
    };
    match name {
        "v1" => plain(vectors::v1()),
        "v2" => plain(vectors::v2()),
        "v3" => plain(vectors::v3()),
        "v4" => plain(vectors::v4()),
        "v5" => plain(vectors::v5()),
        "v6" => plain(vectors::v6()),
        "v7" => plain(vectors::v7()),
        "v8" => plain(vectors::v8()),
        "v8w" => plain(vectors::v8w()),
        "v10" => plain(vectors::v10()),
        "v34" => plain(vectors::v34()),
        "vr1" => plain(vectors::vr1()),
        "vr2" => plain(vectors::vr2()),
        "vr3" => plain(vectors::vr3()),
        "vr4" => plain(vectors::vr4()),
        "vr5" => plain(vectors::vr5()),
        "vr6a" => plain(vectors::vr6a()),
        "vr6b" => plain(vectors::vr6b()),
        "vr7" => plain(vectors::vr7()),
        "vr8" => plain(vectors::vr8()),
        "v9" | "v51" => {
            let spec = vectors::v9();
            vectors::write_v9_fixture_set(&spec, dir).unwrap();
            let mut args = Vec::new();
            if name == "v51" {
                let cfg = dir.join("v51.toml");
                std::fs::write(&cfg, "[decode]\nrefine_bw_hz = 30.0\n").unwrap();
                args = vec!["--config".to_string(), cfg.display().to_string()];
            }
            (dir.join("v9.wav"), args)
        }
        "v31" => {
            // As `golden_decimated_capture.rs`: V1 at 192 kHz, decimated by 4.
            let mut spec = vectors::v1();
            spec.fs = 192_000.0;
            let rendered = vectors::render(&spec).unwrap();
            let mut decimator = Decimator::new(192_000.0, 4).unwrap();
            let decimated: Vec<Complex32> = decimator.process(&rendered.samples);
            manta_testkit::wav::write_fixture(
                dir,
                "v31",
                &decimated,
                48_000.0,
                spec.center_freq_hz,
            )
            .unwrap();
            (dir.join("v31.wav"), Vec::new())
        }
        other => panic!("unknown vector {other}"),
    }
}

/// The `decode` run for one vector and engine on `bin`.
fn decode(bin: &Path, engine: &str, extra: &[String], wav: &Path) -> Output {
    Command::new(bin)
        .args(["decode", "--json", "--engine", engine])
        .args(extra)
        .arg(wav)
        .output()
        .unwrap_or_else(|e| panic!("{}: {e}", bin.display()))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Checks one run succeeded with output; returns its `FINGERPRINT` line.
fn fingerprint(label: &str, out: &Output) -> Result<String, String> {
    let code = out.status.code().unwrap_or(-1);
    if !out.status.success() || out.stdout.is_empty() {
        return Err(format!(
            "{label}: exit {code}, {} stdout bytes, stderr: {}",
            out.stdout.len(),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(format!(
        "FINGERPRINT\t{label}\t{code}\t{}\t{}",
        out.stdout.len(),
        sha256_hex(&out.stdout)
    ))
}

/// MAN-761: both runs must succeed with output and identical stdout bytes.
/// Returns the shared `FINGERPRINT` line, or what differed.
fn compare_pair(label: &str, base: &Output, candidate: &Output) -> Result<String, String> {
    fingerprint(&format!("{label} (base)"), base)?;
    fingerprint(&format!("{label} (candidate)"), candidate)?;
    if base.stdout != candidate.stdout {
        let at = base
            .stdout
            .iter()
            .zip(&candidate.stdout)
            .position(|(a, b)| a != b)
            .unwrap_or(base.stdout.len().min(candidate.stdout.len()));
        return Err(format!(
            "{label}: stdout differs at byte {at} (base {} bytes, sha256 {}; candidate {} bytes, sha256 {})",
            base.stdout.len(),
            sha256_hex(&base.stdout),
            candidate.stdout.len(),
            sha256_hex(&candidate.stdout)
        ));
    }
    fingerprint(label, base)
}

/// The binaries to decode with: the test's own `manta`, or (MAN-761) the
/// paired `MANTA_FINGERPRINT_BASE_BIN` and `MANTA_FINGERPRINT_CANDIDATE_BIN`.
fn binaries(
    base: Option<String>,
    candidate: Option<String>,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let absolute = |name: &str, value: String| {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            Ok(path)
        } else {
            Err(format!(
                "{name} must be an absolute path, got {}",
                path.display()
            ))
        }
    };
    match (base, candidate) {
        (None, None) => Ok((PathBuf::from(env!("CARGO_BIN_EXE_manta")), None)),
        (Some(b), Some(c)) => Ok((
            absolute("MANTA_FINGERPRINT_BASE_BIN", b)?,
            Some(absolute("MANTA_FINGERPRINT_CANDIDATE_BIN", c)?),
        )),
        _ => Err(
            "set both MANTA_FINGERPRINT_BASE_BIN and MANTA_FINGERPRINT_CANDIDATE_BIN, or neither"
                .to_string(),
        ),
    }
}

#[test]
#[ignore]
fn decode_fingerprints() {
    let names = [
        "v1", "v2", "v3", "v4", "v5", "v6", "v7", "v8", "v8w", "v9", "v10", "v31", "v34", "v51",
        "vr1", "vr2", "vr3", "vr4", "vr5", "vr6a", "vr6b", "vr7", "vr8",
    ];
    let (base_bin, candidate_bin) = binaries(
        std::env::var("MANTA_FINGERPRINT_BASE_BIN").ok(),
        std::env::var("MANTA_FINGERPRINT_CANDIDATE_BIN").ok(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let (base_bin, candidate_bin) = (base_bin.as_path(), candidate_bin.as_deref());
    let root = tempfile::tempdir().unwrap();
    // MAN-528: MANTA_FINGERPRINT_JOBS=N renders and decodes N vectors at a
    // time (unset: all at once, as before). N=4 fits a 5 GiB memory limit.
    let jobs: usize = std::env::var("MANTA_FINGERPRINT_JOBS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(names.len());
    let mut lines: Vec<Vec<String>> = Vec::new();
    for batch in names.chunks(jobs) {
        let part: Vec<Vec<String>> = std::thread::scope(|s| {
            let handles: Vec<_> = batch
                .iter()
                .map(|&name| {
                    let dir = root.path().join(name);
                    s.spawn(move || {
                        std::fs::create_dir_all(&dir).unwrap();
                        let (wav, extra) = render(name, &dir);
                        ["legacy", "hsmm"]
                            .iter()
                            .map(|engine| {
                                let label = format!("{name}\t{engine}");
                                let base = decode(base_bin, engine, &extra, &wav);
                                let result = match candidate_bin {
                                    None => fingerprint(&label, &base),
                                    Some(candidate_bin) => {
                                        let candidate = decode(candidate_bin, engine, &extra, &wav);
                                        compare_pair(&label, &base, &candidate)
                                    }
                                };
                                result.unwrap_or_else(|e| panic!("{e}"))
                            })
                            .collect()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        lines.extend(part);
    }
    for line in lines.iter().flatten() {
        println!("{line}");
    }
    assert_eq!(lines.iter().flatten().count(), 2 * names.len());
}

/// MAN-761: an executable that prints `stdout` and exits with `code`.
#[cfg(unix)]
fn fake_binary(dir: &Path, name: &str, stdout: &str, code: i32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(
        &path,
        format!("#!/bin/sh\nprintf '%s' '{stdout}'\nexit {code}\n"),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn paired_binaries_must_print_identical_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("v1.wav");
    let run = |name: &str, stdout: &str, code: i32| {
        decode(
            &fake_binary(dir.path(), name, stdout, code),
            "legacy",
            &[],
            &wav,
        )
    };
    let base = run("base", "{\"spot\":1}\n", 0);

    let same = compare_pair("v1\tlegacy", &base, &run("same", "{\"spot\":1}\n", 0)).unwrap();
    assert_eq!(same, fingerprint("v1\tlegacy", &base).unwrap());
    assert!(
        same.starts_with("FINGERPRINT\tv1\tlegacy\t0\t11\t"),
        "{same}"
    );

    let differs = compare_pair("v1\tlegacy", &base, &run("other", "{\"spot\":2}\n", 0));
    let err = differs.unwrap_err();
    assert!(err.contains("stdout differs at byte 8"), "{err}");

    let shorter = compare_pair("v1\tlegacy", &base, &run("short", "{\"spot\":1}", 0));
    assert!(shorter.unwrap_err().contains("differs at byte 10"));

    let failed = compare_pair("v1\tlegacy", &base, &run("fail", "{\"spot\":1}\n", 3));
    assert!(failed.unwrap_err().contains("(candidate): exit 3"));

    let empty = compare_pair("v1\tlegacy", &run("empty_a", "", 0), &run("empty_b", "", 0));
    assert!(empty
        .unwrap_err()
        .contains("(base): exit 0, 0 stdout bytes"));
}

#[test]
fn paired_binaries_must_be_set_together_and_absolute() {
    // Absolute on every platform (a Windows path needs a drive letter).
    let dir = std::env::temp_dir();
    let (a, b) = (dir.join("a").join("manta"), dir.join("b").join("manta"));
    let abs = |p: &Path| Some(p.display().to_string());
    let (base, candidate) = binaries(None, None).unwrap();
    assert_eq!(base, PathBuf::from(env!("CARGO_BIN_EXE_manta")));
    assert!(candidate.is_none());

    let (base, candidate) = binaries(abs(&a), abs(&b)).unwrap();
    assert_eq!(base, a);
    assert_eq!(candidate, Some(b.clone()));

    for (base, candidate) in [(abs(&a), None), (None, abs(&b))] {
        let err = binaries(base, candidate).unwrap_err();
        assert!(err.contains("set both"), "{err}");
    }
    let err = binaries(Some("relative/manta".to_string()), abs(&b)).unwrap_err();
    assert!(
        err.contains("MANTA_FINGERPRINT_BASE_BIN must be an absolute path"),
        "{err}"
    );
}
