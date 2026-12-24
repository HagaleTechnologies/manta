//! MAN-729: `manta run` with an `[ensemble]` table. The multi-input runner
//! does not build the ensemble yet, so `run` refuses the table before any
//! source or listener opens rather than run without it (plan P5 for the
//! single-input case).

#[path = "common/launch.rs"]
mod launch;

use launch::manta;

const TABLE: &str = "[ensemble]\nmember = [{ name = \"v10dw\", profile = \"v10dw.toml\" }]\n";

const HPSDR: &str = "type='hpsdr'\nhost='127.0.0.1'\nrate_hz=96000.0\n";

fn run_in(dir: &std::path::Path, body: &str, extra: &[&str]) -> String {
    std::fs::write(dir.join("manta.toml"), body).unwrap();
    std::fs::write(dir.join("v10dw.toml"), "").unwrap();
    let o = manta()
        .current_dir(dir)
        .args(["run", "--config", "manta.toml"])
        .args(extra)
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// AC7 (P5): an `[input]` table, a one-entry `[[input]]` array, and a
/// source flag over two `[[input]]` entries all resolve to one input.
#[test]
fn run_refuses_ensemble_with_a_single_input() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("x.wav"), b"").unwrap();
    let two = format!(
        "[[input]]\nname='rx1'\n{HPSDR}freq_hz=14025000.0\n\
         [[input]]\nname='rx2'\n{HPSDR}freq_hz=7025000.0\n{TABLE}"
    );
    for (body, extra) in [
        (
            format!("[input]\n{HPSDR}freq_hz=14025000.0\n{TABLE}"),
            &[][..],
        ),
        (
            format!("[[input]]\nname='rx1'\n{HPSDR}freq_hz=14025000.0\n{TABLE}"),
            &[][..],
        ),
        (two, &["--source", "x.wav"][..]),
    ] {
        let err = run_in(dir.path(), &body, extra);
        assert!(
            err.contains(
                "error: [ensemble] runs only with two or more inputs; a single input runs \
                 without it"
            ),
            "{body}\n{err}"
        );
    }
}

#[test]
fn run_refuses_ensemble_until_the_live_path_builds_it() {
    let dir = tempfile::tempdir().unwrap();
    let err = run_in(
        dir.path(),
        &format!(
            "[[input]]\nname='rx1'\n{HPSDR}freq_hz=14025000.0\n\
             [[input]]\nname='rx2'\n{HPSDR}freq_hz=7025000.0\n{TABLE}"
        ),
        &[],
    );
    assert!(
        err.contains("manta run does not build the ensemble yet, so remove [ensemble] to run"),
        "{err}"
    );
}
