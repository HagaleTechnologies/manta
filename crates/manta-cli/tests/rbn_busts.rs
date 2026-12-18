//! MAN-642 offline bust-rate command against synthetic and real public rows.
#[path = "common/json_keys.rs"]
mod json_keys;
#[path = "common/launch.rs"]
mod launch;
use std::path::PathBuf;
use std::process::Output;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rbn_busts")
        .join(name)
}
fn run(extra: &[&str]) -> Output {
    launch::manta()
        .args(["bench", "rbn-busts", "--rbn"])
        .arg(fixture("rbn-20261217.csv"))
        .arg("--nodes")
        .arg(fixture("nodes-2026-12-18.json"))
        .args(extra)
        .output()
        .unwrap()
}
fn stdout(out: &Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout.clone()).unwrap()
}
fn total(extra: &[&str]) -> u64 {
    let mut args = extra.to_vec();
    args.push("--json");
    let v: serde_json::Value = serde_json::from_str(&stdout(&run(&args))).unwrap();
    v["total"]["busts"].as_u64().unwrap()
}
#[test]
fn synthetic_day_text_matches_expected() {
    assert_eq!(
        stdout(&run(&[])),
        std::fs::read_to_string(fixture("expected-synthetic.txt")).unwrap()
    );
}
#[test]
fn synthetic_day_json_matches_expected() {
    assert_eq!(
        stdout(&run(&["--json"])),
        std::fs::read_to_string(fixture("expected-synthetic.json")).unwrap()
    );
}
#[test]
fn thresholds_move_the_bust_count_as_the_rule_says() {
    assert_eq!(total(&[]), 2);
    for (flags, expected) in [
        (vec!["--few-nodes", "3"], 5),
        (vec!["--many-nodes", "7"], 0),
        (vec!["--within-secs", "360"], 3),
        (vec!["--within-hz", "499"], 1),
        (vec!["--within-secs", "299"], 1),
    ] {
        assert_eq!(total(&flags), expected, "{flags:?}");
    }
}
#[test]
fn rbn_busts_refuses_a_zip_with_the_unzip_hint() {
    let out = launch::manta()
        .args([
            "bench",
            "rbn-busts",
            "--rbn",
            "day.zip",
            "--nodes",
            "nodes.json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unzip day.zip first"));
}
#[test]
fn rbn_busts_names_missing_columns() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("old.csv");
    std::fs::write(&file, "callsign,freq,dx,date,tx_mode\n").unwrap();
    let out = launch::manta()
        .args(["bench", "rbn-busts", "--rbn"])
        .arg(&file)
        .arg("--nodes")
        .arg(fixture("nodes-2026-12-18.json"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("lacks column(s) mode"));
}
#[test]
fn rbn_busts_names_the_file_and_line_of_a_bad_row() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bad.csv");
    for (field, val) in [("freq", "bad"), ("date", "bad"), ("dx", "")] {
        let text = std::fs::read_to_string(fixture("rbn-20261217.csv")).unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        let index = match field {
            "freq" => 3,
            "dx" => 5,
            _ => 10,
        };
        let mut cols: Vec<String> = lines[1].split(',').map(str::to_string).collect();
        cols[index] = val.to_string();
        lines[1] = cols.join(",");
        std::fs::write(&file, lines.join("\n")).unwrap();
        let out = launch::manta()
            .args(["bench", "rbn-busts", "--rbn"])
            .arg(&file)
            .arg("--nodes")
            .arg(fixture("nodes-2026-12-18.json"))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("bad.csv line 2"),
            "{field}"
        );
    }
}
#[test]
fn rbn_busts_refuses_a_node_list_that_is_not_an_array() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("nodes.json");
    for text in ["{}", "[{}]"] {
        std::fs::write(&file, text).unwrap();
        let out = launch::manta()
            .args(["bench", "rbn-busts", "--rbn"])
            .arg(fixture("rbn-20261217.csv"))
            .arg("--nodes")
            .arg(&file)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("nodes.json"));
    }
}
#[test]
fn rbn_busts_refuses_out_of_range_thresholds() {
    for flags in [
        vec!["--few-nodes", "0"],
        vec!["--few-nodes", "6"],
        vec!["--within-hz", "5001"],
        vec!["--within-secs", "29"],
    ] {
        let out = run(&flags);
        assert_eq!(out.status.code(), Some(1), "{flags:?}");
        assert!(out.stdout.is_empty());
    }
}
#[test]
fn bench_rbn_busts_is_byte_identical_and_ignores_manta_env() {
    let a = stdout(&run(&[]));
    assert_eq!(a, stdout(&run(&[])));
    let b = launch::manta()
        .args(["bench", "rbn-busts", "--rbn"])
        .arg(fixture("rbn-20261217.csv"))
        .arg("--nodes")
        .arg(fixture("nodes-2026-12-18.json"))
        .env("MANTA_CONFIG", "/does/not/exist")
        .output()
        .unwrap();
    assert_eq!(a, stdout(&b));
}
#[test]
fn bench_help_lists_rbn_busts() {
    let out = launch::manta().args(["bench", "--help"]).output().unwrap();
    let s = stdout(&out);
    assert!(s.contains("rbn-busts") && s.contains("sensitivity"));
}
#[test]
fn rbn_busts_json_keys_are_documented_in_the_runbook() {
    let s = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/RUNBOOKS/rbn-comparison.md"),
    )
    .unwrap();
    let section = s.split("### The bust report's JSON").nth(1).unwrap();
    assert!(section.contains("all 33 keys"));
    let keys: Vec<&str> = section
        .lines()
        .filter_map(|l| l.strip_prefix("- `"))
        .filter_map(|l| l.split_once("` (").map(|x| x.0))
        .collect();
    let wire = json_keys::wire_key_paths(&stdout(&run(&["--json"])));
    assert_eq!(keys, wire, "runbook key paths must match the wire order");
    assert_eq!(keys.len(), 33);
}
#[test]
fn real_excerpt_reproduces_the_full_days_busts_in_its_window() {
    let text_out = launch::manta()
        .args(["bench", "rbn-busts", "--rbn"])
        .arg(fixture("rbn-20261217-excerpt.csv"))
        .arg("--nodes")
        .arg(fixture("nodes-2026-12-18-excerpt.json"))
        .output()
        .unwrap();
    assert_eq!(
        stdout(&text_out),
        std::fs::read_to_string(fixture("expected-excerpt.txt")).unwrap()
    );
    let out = launch::manta()
        .args(["bench", "rbn-busts", "--rbn"])
        .arg(fixture("rbn-20261217-excerpt.csv"))
        .arg("--nodes")
        .arg(fixture("nodes-2026-12-18-excerpt.json"))
        .arg("--json")
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["spots"], 253);
    assert_eq!(v["spotters"], 139);
    assert_eq!(v["total"]["busts"], 4);
    let calls: Vec<&str> = v["busts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["call"].as_str().unwrap())
        .collect();
    assert_eq!(calls, vec!["BA8AT", "N4RLT", "W0EA", "W0AS"]);
    let rivals: Vec<(&str, u64)> = v["busts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| {
            (
                x["rival"].as_str().unwrap(),
                x["rivalNodes"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        rivals,
        vec![("BA8AK", 6), ("N4RLD", 50), ("W0EAS", 120), ("W0EAS", 120)]
    );
}
