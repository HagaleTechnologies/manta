//! MAN-642: deterministic RBN bust detection and software grouping.
//! See `docs/DECISIONS/2026-12-18-man642-rbn-bust-rates-and-nearby-nodes.md`.
//! `scripts/score-against-rbn.py` ports `find_busts` for the hourly grade (MAN-643); change the two together.

use std::collections::{BTreeMap, BTreeSet};

use manta_spot::variant::levenshtein;

pub const DEFAULT_FEW_NODES: usize = 2;
pub const DEFAULT_MANY_NODES: usize = 6;
pub const DEFAULT_WITHIN_HZ: i64 = 500;
pub const DEFAULT_WITHIN_SECS: i64 = 300;
pub const BLANK_SOFTWARE: &str = "(blank sk_ver)";
pub const UNLISTED_SOFTWARE: &str = "(not on node list)";

#[derive(Debug, Clone, Copy)]
pub struct BustConfig {
    pub few_nodes: usize,
    pub many_nodes: usize,
    pub within_hz: i64,
    pub within_secs: i64,
}

impl Default for BustConfig {
    fn default() -> Self {
        Self {
            few_nodes: DEFAULT_FEW_NODES,
            many_nodes: DEFAULT_MANY_NODES,
            within_hz: DEFAULT_WITHIN_HZ,
            within_secs: DEFAULT_WITHIN_SECS,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveSpot {
    pub spotter: String,
    pub call: String,
    pub freq_hz: i64,
    pub time: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bust {
    pub spot: usize,
    pub rival: String,
    pub rival_nodes: usize,
}

/// Find likely copy errors in archive order. The candidate's distinct-node
/// count uses the entire file; corroboration of a rival uses the local window.
pub fn find_busts(spots: &[ArchiveSpot], cfg: &BustConfig) -> Vec<Bust> {
    let mut call_nodes: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for spot in spots {
        call_nodes
            .entry(&spot.call)
            .or_default()
            .insert(&spot.spotter);
    }

    let mut by_time: Vec<usize> = (0..spots.len()).collect();
    by_time.sort_by_key(|&index| spots[index].time);
    let mut busts = Vec::new();
    for (index, candidate) in spots.iter().enumerate() {
        if call_nodes[&candidate.call[..]].len() > cfg.few_nodes {
            continue;
        }
        let first = by_time.partition_point(|&i| spots[i].time < candidate.time - cfg.within_secs);
        let last = by_time.partition_point(|&i| spots[i].time <= candidate.time + cfg.within_secs);
        let mut nearby: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for &other_index in &by_time[first..last] {
            let other = &spots[other_index];
            if (other.freq_hz - candidate.freq_hz).abs() > cfg.within_hz
                || other.call == candidate.call
                || other.call.len().abs_diff(candidate.call.len()) > 1
            {
                continue;
            }
            nearby
                .entry(&other.call)
                .or_default()
                .insert(&other.spotter);
        }
        let mut best: Option<(&str, usize)> = None;
        for (rival, nodes) in nearby {
            let count = nodes.len();
            if count < cfg.many_nodes || levenshtein(&candidate.call, rival) != 1 {
                continue;
            }
            if best.is_none_or(|(prior, n)| count > n || (count == n && rival < prior)) {
                best = Some((rival, count));
            }
        }
        if let Some((rival, rival_nodes)) = best {
            busts.push(Bust {
                spot: index,
                rival: rival.to_owned(),
                rival_nodes,
            });
        }
    }
    busts
}

/// Collapse the spellings in RBN's current `sk_ver` field to program names.
pub fn software_name(sk_ver: &str) -> String {
    let trimmed = sk_ver.trim();
    if trimmed.is_empty() {
        return BLANK_SOFTWARE.to_owned();
    }
    let rest = trimmed
        .strip_prefix("v.")
        .or_else(|| trimmed.strip_prefix("V."))
        .unwrap_or(trimmed);
    let numeric = rest.chars().all(|c| c.is_ascii_digit() || c == '.');
    if rest.eq_ignore_ascii_case("Skimmer Server")
        || (numeric && rest.split('.').next() == Some("1"))
    {
        return "Skimmer Server".to_owned();
    }
    if numeric && rest.split('.').next() == Some("2") {
        return "CW Skimmer".to_owned();
    }
    if rest
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ubersdr"))
    {
        return "UberSDR Skimmer".to_owned();
    }
    for (offset, ch) in rest.char_indices() {
        if offset == 0 || !(ch == ' ' || ch == '-' || ch == '_') {
            continue;
        }
        let tail = rest[offset..].trim_start_matches([' ', '-', '_']);
        let tail = tail
            .strip_prefix('v')
            .or_else(|| tail.strip_prefix('V'))
            .unwrap_or(tail);
        let tail = tail.strip_prefix('.').unwrap_or(tail);
        if tail.starts_with(|c: char| c.is_ascii_digit()) {
            return rest[..offset].to_owned();
        }
    }
    rest.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spot(node: &str, call: &str, freq_hz: i64, time: i64) -> ArchiveSpot {
        ArchiveSpot {
            spotter: node.into(),
            call: call.into(),
            freq_hz,
            time,
        }
    }

    fn six_rivals() -> Vec<ArchiveSpot> {
        (0..6)
            .map(|i| spot(&format!("N{i}"), "W0EAS", 7_026_000, i * 10))
            .collect()
    }

    #[test]
    fn a_one_edit_call_beside_a_call_many_nodes_heard_is_a_bust() {
        let mut spots = six_rivals();
        spots.push(spot("K5TR", "W0EA", 7_026_100, 60));
        assert_eq!(
            find_busts(&spots, &BustConfig::default()),
            vec![Bust {
                spot: 6,
                rival: "W0EAS".into(),
                rival_nodes: 6
            }]
        );
    }

    #[test]
    fn bounds_are_inclusive() {
        let mut spots = six_rivals();
        spots.iter_mut().for_each(|s| s.time = 0);
        spots.push(spot("K5TR", "W0EA", 7_026_500, 300));
        assert_eq!(find_busts(&spots, &BustConfig::default()).len(), 1);
        spots[6].freq_hz += 1;
        assert!(find_busts(&spots, &BustConfig::default()).is_empty());
        spots[6].freq_hz -= 1;
        spots[6].time += 1;
        assert!(find_busts(&spots, &BustConfig::default()).is_empty());
    }

    #[test]
    fn a_rival_one_node_short_is_not_a_bust() {
        let mut spots = six_rivals();
        spots.pop();
        spots.push(spots[0].clone());
        spots.push(spot("K5TR", "W0EA", 7_026_100, 60));
        assert!(find_busts(&spots, &BustConfig::default()).is_empty());
        spots.push(spot("N5", "W0EAS", 7_026_000, 20));
        assert_eq!(find_busts(&spots, &BustConfig::default()).len(), 1);
    }

    #[test]
    fn a_call_more_than_few_nodes_heard_all_day_is_never_a_bust() {
        let mut spots = six_rivals();
        spots.extend([
            spot("A", "W0EA", 7_026_100, 60),
            spot("B", "W0EA", 7_026_100, 70),
            spot("C", "W0EA", 7_026_100, 36000),
        ]);
        assert!(find_busts(&spots, &BustConfig::default()).is_empty());
    }

    #[test]
    fn two_edits_is_not_a_rival_and_one_character_truncation_is() {
        let mut spots = six_rivals();
        spots.push(spot("A", "W0E", 7_026_100, 60));
        spots.push(spot("B", "W0EA", 7_026_100, 60));
        let busts = find_busts(&spots, &BustConfig::default());
        assert_eq!(busts.iter().map(|b| b.spot).collect::<Vec<_>>(), vec![7]);
        let mut two_edits = (0..6)
            .map(|i| spot(&format!("N{i}"), "W1XAB", 7_026_000, i * 10))
            .collect::<Vec<_>>();
        two_edits.push(spot("A", "W1XYZ", 7_026_100, 60));
        assert!(find_busts(&two_edits, &BustConfig::default()).is_empty());
    }

    #[test]
    fn the_rival_most_nodes_heard_wins_and_ties_go_to_the_smaller_call() {
        let mut spots = six_rivals();
        spots.extend((0..6).map(|i| spot(&format!("M{i}"), "W0EAT", 7_026_000, i * 10)));
        spots.push(spot("K5TR", "W0EA", 7_026_100, 60));
        assert_eq!(find_busts(&spots, &BustConfig::default())[0].rival, "W0EAS");
        spots.push(spot("M6", "W0EAT", 7_026_000, 30));
        assert_eq!(find_busts(&spots, &BustConfig::default())[0].rival, "W0EAT");
    }

    #[test]
    fn busts_come_back_in_spot_order() {
        let mut spots = six_rivals();
        spots.extend([
            spot("A", "W0EA", 7_026_100, 80),
            spot("B", "W0EA", 7_026_100, 60),
        ]);
        assert_eq!(
            find_busts(&spots, &BustConfig::default())
                .iter()
                .map(|b| b.spot)
                .collect::<Vec<_>>(),
            vec![6, 7]
        );
    }

    #[test]
    fn software_name_groups_every_published_sk_ver() {
        let groups: &[(&str, &[&str])] = &[
            (BLANK_SOFTWARE, &[""]),
            (
                "Skimmer Server",
                &[
                    "1.0",
                    "1.6",
                    "1.6.0.145",
                    "Skimmer Server",
                    "v.1.3.0.432",
                    "v.1.40.0.138",
                    "v.1.6.0.145",
                    "  v.1.6.0.145  ",
                ],
            ),
            ("CW Skimmer", &["2", "2.1"]),
            (
                "UberSDR Skimmer",
                &[
                    "UberSDR Skimmer v2026.11.12-2",
                    "UberSDR Skimmer v2026.11.30-3",
                    "UberSDR Skimmer v2026.12.04",
                    "UberSDR Skimmer v2026.12.10",
                    "UberSDR Skimmer v2026.12.14",
                    "UberSDR Skimmer v2026.12.17",
                    "UberSDR-v2026.12.14",
                ],
            ),
            (
                "SparkGap",
                &["SparkGap 1.2", "SparkGap 1.2 ft8_lib", "SparkGap-1.2"],
            ),
            (
                "VKVSkimmer_CW",
                &["v.VKVSkimmer_CW_1.5.27", "v.VKVSkimmer_CW_1.5.28"],
            ),
            ("0.2.1", &["0.2.1"]),
            ("6.4", &["6.4"]),
            ("CW-Xray", &["CW-Xray"]),
            ("Ditty", &["Ditty-v.1.0.0.65"]),
            ("Hammerhead", &["Hammerhead 0.1.0"]),
            ("OWRXRelay", &["OWRXRelay-1.0"]),
            ("saturn-wspr", &["saturn-wspr 0.1.0"]),
            ("SkyNet", &["SkyNet-1.0"]),
            ("Wave Owl", &["Wave Owl 1.19.0"]),
            ("0.1.0", &["v.0.1.0"]),
            ("dcskim", &["v.dcskim_0.9.0b5"]),
        ];
        for (name, versions) in groups {
            for version in *versions {
                assert_eq!(software_name(version), *name, "{version}");
            }
        }
    }
}
