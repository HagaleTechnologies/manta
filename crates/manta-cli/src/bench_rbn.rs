//! MAN-642: offline bust rates from RBN's public daily CSV and node list.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use manta_server::rbn_compare::bust::{self, ArchiveSpot, BustConfig};
use manta_server::rbn_compare::grade::normalize_spotter;
use serde::Serialize;

use crate::grade_cmd::{split_csv, utc_date_time};
use crate::grade_transcript::day_from_file_name;
use crate::stdio::out;

#[derive(clap::Args, Debug)]
pub(crate) struct RbnBustsArgs {
    /// One day of RBN's archive: the CSV inside rbn_history/YYYYMMDD.zip. Unzip it first
    #[arg(long, value_name = "PATH")]
    rbn: PathBuf,
    /// RBN's node list as JSON (nodes/detail_json.php). A YYYY-MM-DD in the file name is printed as the list's date
    #[arg(long, value_name = "PATH")]
    nodes: PathBuf,
    /// A call at most this many nodes heard all day can be a bust (1 to 10)
    #[arg(long, default_value_t = bust::DEFAULT_FEW_NODES)]
    few_nodes: usize,
    /// A nearby call one edit away needs at least this many nodes (2 to 100)
    #[arg(long, default_value_t = bust::DEFAULT_MANY_NODES)]
    many_nodes: usize,
    /// Nearby frequency, either side in Hz (10 to 5000)
    #[arg(long, default_value_t = bust::DEFAULT_WITHIN_HZ)]
    within_hz: i64,
    /// Nearby time, either side in seconds (30 to 3600)
    #[arg(long, default_value_t = bust::DEFAULT_WITHIN_SECS)]
    within_secs: i64,
    /// Print the report as one JSON object, listing every bust
    #[arg(long)]
    json: bool,
}

#[derive(Default)]
struct Archive {
    spots: Vec<ArchiveSpot>,
    beacons: usize,
    non_cw: usize,
}

pub(crate) fn is_trailer(s: &str) -> bool {
    let s = s.trim();
    s.strip_prefix('(')
        .and_then(|x| x.strip_suffix(" rows)"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn read_archive(path: &PathBuf) -> Result<Archive> {
    let body =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut lines = body.lines().enumerate();
    let header = loop {
        match lines.next() {
            Some((_, s)) if s.trim().is_empty() => continue,
            Some((_, s)) => break split_csv(s.trim_start_matches('\u{feff}')),
            None => bail!("{}: empty RBN CSV (no header row)", path.display()),
        }
    };
    let required = ["callsign", "freq", "dx", "date", "mode", "tx_mode"];
    let missing: Vec<_> = required
        .iter()
        .filter(|n| !header.iter().any(|h| h == **n))
        .copied()
        .collect();
    if !missing.is_empty() {
        bail!(
            "{}: RBN CSV lacks column(s) {}",
            path.display(),
            missing.join(", ")
        );
    }
    let col = |name: &str| header.iter().position(|h| h == name).unwrap_or_default();
    let mut a = Archive::default();
    for (i, line) in lines {
        if line.trim().is_empty() || is_trailer(line) {
            continue;
        }
        let fields = split_csv(line);
        let field = |name: &str| fields.get(col(name)).map(String::as_str).unwrap_or("");
        if !field("tx_mode").eq_ignore_ascii_case("CW") {
            a.non_cw += 1;
            continue;
        }
        if !(field("mode").eq_ignore_ascii_case("CQ") || field("mode").eq_ignore_ascii_case("DX")) {
            a.beacons += 1;
            continue;
        }
        let at = || format!("{} line {}", path.display(), i + 1);
        let freq: f64 = field("freq")
            .parse()
            .ok()
            .filter(|f: &f64| f.is_finite())
            .with_context(|| format!("{}: bad freq {}", at(), crate::fmt::quoted(field("freq"))))?;
        let time = manta_testkit::oracle::parse_utc_timestamp(field("date"))
            .with_context(|| format!("{}: bad date {}", at(), crate::fmt::quoted(field("date"))))?;
        let call = field("dx").trim().to_ascii_uppercase();
        if call.is_empty() {
            bail!("{}: empty dx", at());
        }
        a.spots.push(ArchiveSpot {
            spotter: normalize_spotter(field("callsign")),
            call,
            freq_hz: (freq * 1000.0).round() as i64,
            time,
        });
    }
    Ok(a)
}

fn read_nodes(path: &PathBuf) -> Result<BTreeMap<String, String>> {
    let body =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&body).with_context(|| {
        format!("{}: the node list is not a JSON array (save https://www.reversebeacon.net/nodes/detail_json.php)", path.display())
    })?;
    let entries = value.as_array().with_context(|| format!("{}: the node list is not a JSON array (save https://www.reversebeacon.net/nodes/detail_json.php)", path.display()))?;
    let mut nodes = BTreeMap::new();
    for (i, entry) in entries.iter().enumerate() {
        let call = entry
            .get("call")
            .and_then(serde_json::Value::as_str)
            .with_context(|| format!("{}: node {} lacks string call", path.display(), i + 1))?;
        let name = bust::software_name(
            entry
                .get("sk_ver")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
        );
        nodes.entry(normalize_spotter(call)).or_insert(name);
    }
    Ok(nodes)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Program {
    software: String,
    nodes: usize,
    spots: usize,
    busts: usize,
    bust_rate: Option<f64>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Total {
    nodes: usize,
    spots: usize,
    busts: usize,
    bust_rate: Option<f64>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BustRow {
    time: i64,
    spotter: String,
    software: String,
    call: String,
    rival: String,
    rival_nodes: usize,
    freq_hz: i64,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    kind: &'static str,
    from: Option<i64>,
    to: Option<i64>,
    node_list_date: Option<String>,
    few_nodes: usize,
    many_nodes: usize,
    within_hz: i64,
    within_s: i64,
    spots: usize,
    beacon_rows: usize,
    non_cw_rows: usize,
    listed_nodes: usize,
    spotters: usize,
    unlisted_spotters: Vec<String>,
    programs: Vec<Program>,
    total: Total,
    busts: Vec<BustRow>,
}
fn rate(busts: usize, spots: usize) -> Option<f64> {
    (spots > 0).then(|| busts as f64 / spots as f64)
}
fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}
fn stamp(t: i64) -> String {
    let (d, h) = utc_date_time(t);
    format!("{d} {h}Z")
}

fn text_report(r: &Report) -> String {
    let mut s = String::new();
    let _ = write!(
        s,
        "rbn: {} CW CQ and DX spots ({} beacon rows, {} non-CW {} skipped)",
        r.spots,
        r.beacon_rows,
        r.non_cw_rows,
        if r.non_cw_rows == 1 { "row" } else { "rows" }
    );
    if let (Some(from), Some(to)) = (r.from, r.to) {
        let (from_day, _) = utc_date_time(from);
        let (to_day, to_time) = utc_date_time(to);
        let to_label = if from_day == to_day {
            format!("{to_time}Z")
        } else {
            stamp(to)
        };
        let _ = write!(s, ", {} to {}", stamp(from), to_label);
    }
    s.push('\n');
    let date = r
        .node_list_date
        .as_deref()
        .map(|d| format!("as of {d} (the file name's date)"))
        .unwrap_or_else(|| "file name has no date".to_string());
    let _ = writeln!(
        s,
        "nodes: {} listed, {}; {} of the day's {} spotters are on the list",
        r.listed_nodes,
        date,
        r.spotters - r.unlisted_spotters.len(),
        r.spotters
    );
    let _ = writeln!(s, "bust: a spot of a call at most {} heard all day, while at least {} heard a call one edit away within {} Hz and {} s of it", count(r.few_nodes, "node"), count(r.many_nodes, "node"), r.within_hz, r.within_s);
    s.push('\n');
    let w = r
        .programs
        .iter()
        .map(|p| p.software.len() + 2)
        .max()
        .unwrap_or(0)
        .max(20);
    let _ = writeln!(
        s,
        "{:<w$}{:>6}{:>8}{:>7}{:>11}",
        "software", "nodes", "spots", "busts", "bust rate"
    );
    for p in &r.programs {
        let rate = p
            .bust_rate
            .map(|v| format!("{:.2}%", v * 100.0))
            .unwrap_or_else(|| "n/a".to_string());
        let _ = writeln!(
            s,
            "{:<w$}{:>6}{:>8}{:>7}{:>11}",
            p.software, p.nodes, p.spots, p.busts, rate
        );
    }
    let rate = r
        .total
        .bust_rate
        .map(|v| format!("{:.2}%", v * 100.0))
        .unwrap_or_else(|| "n/a".to_string());
    let _ = writeln!(
        s,
        "{:<w$}{:>6}{:>8}{:>7}{:>11}",
        "total", r.total.nodes, r.total.spots, r.total.busts, rate
    );
    s.push_str("\nSoftware is what the node list names now: RBN publishes no history, so a node that changed software is counted under its present one.\n");
    s
}

pub(crate) fn run(args: RbnBustsArgs) -> Result<()> {
    if args
        .rbn
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        bail!(
            "manta bench rbn-busts reads RBN's CSV; unzip {} first",
            args.rbn.display()
        );
    }
    if !(1..=10).contains(&args.few_nodes) {
        bail!("--few-nodes must be from 1 to 10");
    }
    if !(2..=100).contains(&args.many_nodes) {
        bail!("--many-nodes must be from 2 to 100");
    }
    if args.many_nodes <= args.few_nodes {
        bail!(
            "--many-nodes ({}) must be more than --few-nodes ({})",
            args.many_nodes,
            args.few_nodes
        );
    }
    if !(10..=5000).contains(&args.within_hz) {
        bail!("--within-hz must be from 10 to 5000");
    }
    if !(30..=3600).contains(&args.within_secs) {
        bail!("--within-secs must be from 30 to 3600");
    }
    let a = read_archive(&args.rbn)?;
    let nodes = read_nodes(&args.nodes)?;
    let cfg = BustConfig {
        few_nodes: args.few_nodes,
        many_nodes: args.many_nodes,
        within_hz: args.within_hz,
        within_secs: args.within_secs,
    };
    let found = bust::find_busts(&a.spots, &cfg);
    let bust_indices: BTreeSet<usize> = found.iter().map(|b| b.spot).collect();
    let mut groups: BTreeMap<String, (BTreeSet<String>, usize, usize)> = BTreeMap::new();
    let mut spotters = BTreeSet::new();
    let mut unlisted = BTreeSet::new();
    for (i, spot) in a.spots.iter().enumerate() {
        spotters.insert(spot.spotter.clone());
        let software = nodes.get(&spot.spotter).cloned().unwrap_or_else(|| {
            unlisted.insert(spot.spotter.clone());
            bust::UNLISTED_SOFTWARE.to_string()
        });
        let entry = groups.entry(software).or_default();
        entry.0.insert(spot.spotter.clone());
        entry.1 += 1;
        entry.2 += usize::from(bust_indices.contains(&i));
    }
    let mut programs: Vec<Program> = groups
        .into_iter()
        .map(|(software, (nodes, spots, busts))| Program {
            software,
            nodes: nodes.len(),
            spots,
            busts,
            bust_rate: rate(busts, spots),
        })
        .collect();
    programs.sort_by(|a, b| b.spots.cmp(&a.spots).then(a.software.cmp(&b.software)));
    let mut busts: Vec<BustRow> = found
        .into_iter()
        .map(|b| {
            let s = &a.spots[b.spot];
            BustRow {
                time: s.time,
                spotter: s.spotter.clone(),
                software: nodes
                    .get(&s.spotter)
                    .cloned()
                    .unwrap_or_else(|| bust::UNLISTED_SOFTWARE.to_string()),
                call: s.call.clone(),
                rival: b.rival,
                rival_nodes: b.rival_nodes,
                freq_hz: s.freq_hz,
            }
        })
        .collect();
    busts.sort_by(|a, b| (a.time, &a.spotter, &a.call).cmp(&(b.time, &b.spotter, &b.call)));
    let date = args
        .nodes
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(day_from_file_name)
        .map(|t| utc_date_time(t).0);
    let report = Report {
        kind: "rbnBusts",
        from: a.spots.iter().map(|s| s.time).min(),
        to: a.spots.iter().map(|s| s.time).max(),
        node_list_date: date,
        few_nodes: args.few_nodes,
        many_nodes: args.many_nodes,
        within_hz: args.within_hz,
        within_s: args.within_secs,
        spots: a.spots.len(),
        beacon_rows: a.beacons,
        non_cw_rows: a.non_cw,
        listed_nodes: nodes.len(),
        spotters: spotters.len(),
        unlisted_spotters: unlisted.into_iter().collect(),
        total: Total {
            nodes: spotters.len(),
            spots: a.spots.len(),
            busts: busts.len(),
            bust_rate: rate(busts.len(), a.spots.len()),
        },
        programs,
        busts,
    };
    if args.json {
        out!("{}\n", serde_json::to_string(&report)?)?;
    } else {
        out!("{}", text_report(&report))?;
    }
    Ok(())
}
