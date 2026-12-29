use super::rbn::{is_good_call, parse_rbn_time, read_rbn, Reach};
use super::*;

const HEADER: &str =
    "callsign,de_pfx,de_cont,freq,band,dx,dx_pfx,dx_cont,mode,db,date,speed,tx_mode";

fn csv(dir: &Path, rows: &[&str]) -> PathBuf {
    let p = dir.join("rbn.csv");
    let mut body = String::from(HEADER);
    body.push('\n');
    for r in rows {
        body.push_str(r);
        body.push('\n');
    }
    body.push_str(&format!("({} rows)\n", rows.len()));
    std::fs::write(&p, body).expect("write csv");
    p
}

#[test]
fn rows_are_counted_once_in_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = csv(
        dir.path(),
        &[
            "K5TR-#,K,NA,14005.0,20m,W1AW,K,NA,CQ,18,2026-12-17 13:00:30,20,CW",
            "K5TR-#,K,NA,14015.0,20m,K6FO/B,K,NA,BEACON,20,2026-12-17 13:00:10,22,CW",
            "K5TR-#,K,NA,14018.0,20m,K1RTY,K,NA,CQ,15,2026-12-17 13:01:30,45,RTTY",
            "N0DE-#,K,NA,14005.0,20m,W1AW,K,NA,CQ,30,2026-12-17 13:00:40,20,CW",
            "K5TR-#,K,NA,13999.0,20m,ABCDEFGHIJKLM,K,NA,CQ,5,2026-12-17 13:00:20,20,CW",
            "K5TR-#,K,NA,14030.0,20m,K5FAR,K,NA,CQ,10,2026-12-17 13:01:00,20,CW",
            "K5TR-#,K,NA,14012.0,20m,W9LATE,K,NA,CQ,10,2026-12-17 13:20:00,20,CW",
            "W3LPL-#,K,NA,13990.0,20m,N1GAP,K,NA,DX,,2026-12-17 13:02:08,,CW",
        ],
    );
    let reach = Reach {
        span_s: (1_797_512_400, 1_797_512_560),
        passband_hz: (13_976_000.0, 14_024_000.0),
    };
    let read = read_rbn(&p, &["n0de".into()], &reach, &Rules::default()).expect("read");
    let c = read.counts;
    assert_eq!(
        (
            c.used,
            c.not_cw,
            c.excluded,
            c.bad_call,
            c.outside_recording,
            c.spotters
        ),
        (2, 2, 1, 1, 2, 2)
    );
    assert_eq!(read.all.len(), 8);
    let gap = &read.used[1];
    assert_eq!(
        (gap.call.as_str(), gap.spotter.as_str()),
        ("N1GAP", "W3LPL")
    );
    assert_eq!((gap.snr_db, gap.wpm), (None, None));
    assert_eq!(gap.freq_hz, 13_990_000.0);
}

#[test]
fn a_row_with_a_bad_time_names_its_line() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = csv(
        dir.path(),
        &["K5TR,K,NA,14005.0,20m,W1AW,K,NA,CQ,18,yesterday,20,CW"],
    );
    let reach = Reach {
        span_s: (0, 1),
        passband_hz: (0.0, 1.0),
    };
    let e = read_rbn(&p, &[], &reach, &Rules::default())
        .err()
        .expect("refused")
        .to_string();
    assert!(e.contains("line 2: bad date"), "{e}");
}

#[test]
fn calls_times_and_days_parse_strictly() {
    assert!(is_good_call("W1AW"));
    assert!(is_good_call("K6FO/B"));
    assert!(!is_good_call("ABCDEFGHIJKLM"));
    assert!(!is_good_call(""));
    assert!(!is_good_call("W1-AW"));
    assert_eq!(parse_rbn_time("2026-12-17 13:00:00"), Some(1_797_512_400));
    assert_eq!(parse_rbn_time("2026-12-17T13:00:00Z"), Some(1_797_512_400));
    assert_eq!(parse_rbn_time("2026-02-30 13:00:00"), None);
    assert_eq!(parse_day("2026-12-19").as_deref(), Ok("2026-12-19"));
    assert!(parse_day("2026-13-01").is_err());
    assert!(parse_day("2026-2-1").is_err());
    assert!(parse_day("2026-02-29").is_err());
    assert_eq!(parse_day("2028-02-29").as_deref(), Ok("2028-02-29"));
}

#[test]
fn the_git_guard_finds_a_work_tree_above_a_missing_folder() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).expect("mkdir");
    let found = files::git_work_tree(&repo.join("ds").join("more")).expect("guard");
    let real_repo = std::fs::canonicalize(&repo).expect("canonicalize");
    assert_eq!(found, Some(real_repo.join(".git")));
    // A worktree's `.git` is a file.
    let wt = dir.path().join("wt");
    std::fs::create_dir_all(&wt).expect("mkdir");
    std::fs::write(wt.join(".git"), "gitdir: elsewhere\n").expect("write");
    assert_eq!(
        files::git_work_tree(&wt.join("ds")).expect("guard"),
        Some(
            std::fs::canonicalize(&wt)
                .expect("canonicalize")
                .join(".git")
        )
    );
    // Outside any work tree, even spelled through a repository with `..`.
    let free = dir.path().join("free");
    std::fs::create_dir_all(&free).expect("mkdir");
    assert_eq!(
        files::git_work_tree(&repo.join("..").join("free").join("ds")).expect("guard"),
        None
    );
}

#[cfg(unix)]
#[test]
fn the_git_guard_follows_a_symlink_into_a_work_tree() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).expect("mkdir");
    std::fs::create_dir_all(repo.join("data")).expect("mkdir");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(repo.join("data"), &link).expect("symlink");
    let real_repo = std::fs::canonicalize(&repo).expect("canonicalize");
    assert_eq!(
        files::git_work_tree(&link.join("ds")).expect("guard"),
        Some(real_repo.join(".git"))
    );
}

#[test]
fn recording_ids_use_the_start_time_and_a_safe_stem() {
    assert_eq!(
        recording_id(1_797_512_400, Path::new("/x/20261217/rx1_1300.cf32")),
        "20261217T130000Z-rx1_1300"
    );
    assert_eq!(
        recording_id(1_797_512_400, Path::new("rx 1.hour.cf32")),
        "20261217T130000Z-rx_1_hour"
    );
}
