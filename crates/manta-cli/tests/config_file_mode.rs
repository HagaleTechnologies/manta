//! MAN-774: a config file that holds a password and that every local user
//! can read gets one `note:` from `manta config check` and one startup
//! warning from `manta run`. Only the other-read bit counts: a 0640 file
//! (the Docker and macOS setups) and a password set only through `MANTA_*`
//! stay silent. Every test sets the file's mode itself, so the result does
//! not depend on the runner's umask. Nothing here binds a socket.
#![cfg(unix)]

#[path = "common/launch.rs"]
mod launch;

use launch::manta;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

/// The part of the note every form of it shares.
const NOTE: &str = "that other users on this machine can read";

const QRZ: &str = "[callsign_lookup]\nqrz_password = \"hunter2\"\n";

const KIWI: &str = "[input]\ntype = \"kiwi\"\nhost = \"127.0.0.1\"\nport = 9\n\
                    freq_hz = 14025000.0\npassword = \"s3cret\"\n";

const KIWI_NO_PASSWORD: &str =
    "[input]\ntype = \"kiwi\"\nhost = \"127.0.0.1\"\nport = 9\nfreq_hz = 14025000.0\n";

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// `dir/manta.toml` holding `body`, at `mode`.
fn write_mode(dir: &Path, body: &str, mode: u32) -> PathBuf {
    let path = dir.join("manta.toml");
    std::fs::write(&path, body).unwrap();
    chmod(&path, mode);
    path
}

/// `manta config check --config manta.toml`, run in `dir`.
fn check(dir: &Path) -> Output {
    check_with_env(dir, &[])
}

fn check_with_env(dir: &Path, env: &[(&str, &str)]) -> Output {
    let mut cmd = manta();
    cmd.args(["config", "check", "--config", "manta.toml"])
        .current_dir(dir);
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.output().unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The stderr lines that carry the note.
fn note_lines(out: &Output) -> Vec<String> {
    stderr(out)
        .lines()
        .filter(|l| l.contains(NOTE))
        .map(str::to_string)
        .collect()
}

/// Scenario: a world-readable config with a QRZ.com password gets a note.
#[test]
fn world_readable_qrz_password_gets_a_note() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_mode(dir.path(), QRZ, 0o644);
    let out = check(dir.path());
    assert_eq!(
        note_lines(&out),
        [
            "note: manta.toml holds a password ([callsign_lookup] qrz_password) that other users \
          on this machine can read -- run chmod 600 manta.toml"
        ],
        "stderr: {}",
        stderr(&out)
    );
    assert!(!stdout(&out).contains(NOTE), "{}", stdout(&out));
    assert!(!stdout(&out).contains("hunter2"), "{}", stdout(&out));
    assert!(!stderr(&out).contains("hunter2"), "{}", stderr(&out));
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));

    chmod(&path, 0o600);
    let private = check(dir.path());
    assert_eq!(out.status.code(), private.status.code());
}

/// Scenario: a private config gets no note.
#[test]
fn private_config_gets_no_note() {
    let dir = tempfile::tempdir().unwrap();
    write_mode(dir.path(), QRZ, 0o600);
    let out = check(dir.path());
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(note_lines(&out).is_empty(), "stderr: {}", stderr(&out));
}

/// Scenario: a config without a password gets no note, the `config init`
/// scaffold (its password keys are commented out) included.
#[test]
fn config_without_a_password_gets_no_note() {
    let dir = tempfile::tempdir().unwrap();
    write_mode(
        dir.path(),
        "[server]\nstation_callsign = \"W3XYZ\"\n",
        0o644,
    );
    let out = check(dir.path());
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(note_lines(&out).is_empty(), "stderr: {}", stderr(&out));

    let scaffold_dir = tempfile::tempdir().unwrap();
    let init = manta()
        .args(["config", "init", "--out", "manta.toml"])
        .current_dir(scaffold_dir.path())
        .output()
        .unwrap();
    assert!(init.status.success(), "stderr: {}", stderr(&init));
    chmod(&scaffold_dir.path().join("manta.toml"), 0o644);
    let out = check(scaffold_dir.path());
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(note_lines(&out).is_empty(), "stderr: {}", stderr(&out));
}

/// The ticket's correction: 0640 is the documented Docker setup, and 0400
/// is the shape of a systemd credentials copy. Neither gets a note.
#[test]
fn group_readable_or_owner_only_config_gets_no_note() {
    for mode in [0o640, 0o400] {
        let dir = tempfile::tempdir().unwrap();
        write_mode(dir.path(), KIWI, mode);
        let out = check(dir.path());
        assert!(out.status.success(), "{mode:o} stderr: {}", stderr(&out));
        assert!(
            note_lines(&out).is_empty(),
            "{mode:o} stderr: {}",
            stderr(&out)
        );
    }
}

/// A password set only through `MANTA_*` is not in the file.
#[test]
fn a_password_only_in_the_environment_gets_no_note() {
    let dir = tempfile::tempdir().unwrap();
    write_mode(dir.path(), KIWI_NO_PASSWORD, 0o644);
    let out = check_with_env(dir.path(), &[("MANTA_INPUT_PASSWORD", "envpw")]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(note_lines(&out).is_empty(), "stderr: {}", stderr(&out));

    let lookup = tempfile::tempdir().unwrap();
    write_mode(
        lookup.path(),
        "[callsign_lookup]\nenabled = true\nqrz_username = \"N1TEST\"\n",
        0o644,
    );
    let out = check_with_env(
        lookup.path(),
        &[("MANTA_CALLSIGN_LOOKUP_QRZ_PASSWORD", "envpw")],
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(note_lines(&out).is_empty(), "stderr: {}", stderr(&out));
    assert!(!stderr(&out).contains("envpw"), "{}", stderr(&out));
}

/// The file still holds a secret every local user can read, even when the
/// environment's value is the one manta uses.
#[test]
fn a_file_password_the_environment_overrides_still_gets_a_note() {
    let dir = tempfile::tempdir().unwrap();
    write_mode(dir.path(), KIWI, 0o644);
    let out = check_with_env(dir.path(), &[("MANTA_INPUT_PASSWORD", "envpw")]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(
        note_lines(&out),
        [
            "note: manta.toml holds a password ([input] password) that other users on this \
          machine can read -- run chmod 600 manta.toml"
        ],
        "stderr: {}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains("s3cret"), "{}", stderr(&out));
    assert!(!stderr(&out).contains("envpw"), "{}", stderr(&out));
}

/// Both secrets in one file: still one line, naming both keys.
#[test]
fn both_passwords_share_one_note() {
    let dir = tempfile::tempdir().unwrap();
    write_mode(dir.path(), &format!("{KIWI}{QRZ}"), 0o644);
    let out = check(dir.path());
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(
        note_lines(&out),
        [
            "note: manta.toml holds passwords ([input] password, [callsign_lookup] qrz_password) \
          that other users on this machine can read -- run chmod 600 manta.toml"
        ],
        "stderr: {}",
        stderr(&out)
    );
}

/// Under `--log-format json`, `run` logs the warning as one WARN record,
/// before the WAV-open error stops it.
#[test]
fn run_logs_the_warning_as_a_warn_record_under_json() {
    let dir = tempfile::tempdir().unwrap();
    write_mode(
        dir.path(),
        &format!("[input]\ntype = \"file\"\npath = \"missing.wav\"\n\n{QRZ}"),
        0o644,
    );
    let out = manta()
        .args(["run", "--config", "manta.toml", "--log-format", "json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let err = stderr(&out);
    assert!(!out.status.success(), "stderr: {err}");
    assert!(!err.contains("hunter2"), "{err}");
    let records: Vec<serde_json::Value> = err
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let expected = "warning: manta.toml holds a password ([callsign_lookup] qrz_password) that \
                    other users on this machine can read -- run chmod 600 manta.toml";
    let warnings: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, r)| r["level"] == "WARN" && r["message"] == expected)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(warnings.len(), 1, "stderr: {err}");
    let first_error = records
        .iter()
        .position(|r| r["level"] == "ERROR")
        .unwrap_or_else(|| panic!("no ERROR record in {err}"));
    assert!(warnings[0] < first_error, "stderr: {err}");
}
