//! MAN-316: reference lists that can change while manta runs, and the checks
//! a downloaded copy must pass before it may replace the one in use.
//!
//! [`Live`] is a multi-reader "current value + generation" cell: the decode
//! thread compares generations once per event and swaps its own `Arc`s only
//! when one moved, while the daemon's per-spot readers `load()` a snapshot.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use crate::{cty, pattern, scp};

/// One reference list that a scheduled refresh may replace while readers
/// hold snapshots of the old one.
pub struct Live<T> {
    generation: AtomicU64,
    value: RwLock<Arc<T>>,
}

impl<T> std::fmt::Debug for Live<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Live")
            .field("generation", &self.generation())
            .finish_non_exhaustive()
    }
}

impl<T> Live<T> {
    pub fn new(value: Arc<T>) -> Self {
        Self {
            generation: AtomicU64::new(0),
            value: RwLock::new(value),
        }
    }

    /// A snapshot; never blocks a writer for longer than an Arc clone.
    pub fn load(&self) -> Arc<T> {
        self.value.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replaces the value; the generation moves on after the write, so a
    /// reader that sees the new generation also sees the new value.
    pub fn store(&self, value: Arc<T>) {
        *self.value.write().unwrap_or_else(|e| e.into_inner()) = value;
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// How many times [`Live::store`] has run.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

/// The three reference lists a refresh can replace: AD1C's `cty.dat`,
/// `MASTER.SCP` and the callsign-pattern list (MAN-542). Shared as an `Arc`
/// between the refresher, the decode thread's validator and the daemon's
/// spot servers. The decode thread applies all three at start, so each
/// caller passes the pattern table it actually uses.
#[derive(Debug)]
pub struct ReferenceLists {
    pub cty: Live<cty::Table>,
    pub scp: Live<scp::Set>,
    pub patterns: Live<pattern::Table>,
}

impl ReferenceLists {
    pub fn new(cty: Arc<cty::Table>, scp: Arc<scp::Set>, patterns: Arc<pattern::Table>) -> Self {
        Self {
            cty: Live::new(cty),
            scp: Live::new(scp),
            patterns: Live::new(patterns),
        }
    }
}

/// One call per major entity, spread across the file, that every complete
/// AD1C `cty.dat` allocates: `(call, entity)`. A download cut short at an
/// entry boundary still ends with `;` and can keep 90% of the prefixes
/// (South Africa is the bundled file's second-to-last entry), so this check is
/// what notices the missing tail.
pub const CTY_CANARIES: &[(&str, &str)] = &[
    ("K1ABC", "United States"),
    ("VE3ABC", "Canada"),
    ("G4ABC", "England"),
    ("UA3ABC", "European Russia"),
    ("JA1ABC", "Japan"),
    ("VK2ABC", "Australia"),
    ("PY1ABC", "Brazil"),
    ("ZS6ABC", "South Africa"),
];

/// Strips one leading UTF-8 BOM (`\u{feff}`), common in Windows-authored
/// text files: `str::trim` does not remove it, so left in place it corrupts
/// the first line's parse.
pub fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// Maximum downloaded bytes and alias tokens relative to the built-in copy.
pub const CTY_SIZE_MULTIPLE: usize = 8;

/// Parses a downloaded `cty.dat`: strip BOM, check byte size, validate all
/// fields and aliases, then apply the existing completeness checks. `Err`
/// follows "download rejected: " in the operator log.
pub fn accept_cty(text: &str, bundled: &cty::Table) -> Result<cty::Table, String> {
    let text = strip_bom(text);
    if text.len() > CTY_SIZE_MULTIPLE * crate::CTY_DAT.len() {
        return Err(format!(
            "it is {} bytes, over {CTY_SIZE_MULTIPLE} times the built-in copy's {}",
            text.len(),
            crate::CTY_DAT.len()
        ));
    }
    let table = cty::Table::parse_checked(text, CTY_SIZE_MULTIPLE * bundled.len())
        .map_err(|why| implausible_reason(&why, bundled.len()))?;
    if table.is_empty() {
        return Err("it lists no prefixes".into());
    }
    if !text.trim_end().ends_with(';') {
        return Err("it does not end with ';', so it is truncated".into());
    }
    if let Some((call, entity)) = CTY_CANARIES
        .iter()
        .find(|(call, _)| !table.is_allocated(call))
    {
        return Err(format!(
            "it does not allocate {call} ({entity}), so it is truncated or not AD1C's cty.dat"
        ));
    }
    if table.len() * 10 < bundled.len() * 9 {
        return Err(format!(
            "it lists {} prefixes, under 90% of the built-in copy's {}",
            table.len(),
            bundled.len()
        ));
    }
    Ok(table)
}

fn implausible_reason(why: &cty::Implausible<'_>, bundled_prefixes: usize) -> String {
    use cty::Implausible;
    match why {
        Implausible::TooManyAliases { limit } => format!("it lists over {limit} aliases, {CTY_SIZE_MULTIPLE} times the built-in copy's {bundled_prefixes} prefixes"),
        Implausible::FieldTooLong { entity, field, bytes, limit } => format!("entity \"{}\" has a {bytes}-byte {field}, over {limit}", quoted_line(entity)),
        Implausible::Continent { entity, value } => format!("entity \"{}\" has continent \"{}\", not AF, AN, AS, EU, NA, OC or SA", quoted_line(entity), quoted_line(value)),
        Implausible::CqZone { entity, value } => format!("entity \"{}\" has CQ zone \"{}\", not 1 to 40", quoted_line(entity), quoted_line(value)),
        Implausible::Latitude { entity, value } => format!("entity \"{}\" has latitude \"{}\", not -90 to 90", quoted_line(entity), quoted_line(value)),
        Implausible::Longitude { entity, value } => format!("entity \"{}\" has longitude \"{}\", not -180 to 180", quoted_line(entity), quoted_line(value)),
        Implausible::AliasTooLong { entity, alias, bytes, limit } => format!("entity \"{}\" has a {bytes}-byte alias \"{}\", over {limit}", quoted_line(entity), quoted_line(alias)),
        Implausible::AliasZone { entity, alias, value } => format!("entity \"{}\" has alias \"{}\" with CQ zone \"{}\", not 1 to 40", quoted_line(entity), quoted_line(alias), quoted_line(value)),
    }
}

/// Longest line text a rejection quotes, in characters; a longer line (a
/// minified web page, say) is cut here and ends in `…`.
const QUOTED_LINE_CHARS: usize = 60;

/// MAN-316: parses a downloaded `MASTER.SCP` and returns it only if every
/// member line is a callsign and it lists at least half as many calls as
/// the built-in copy. Member lines are the ones `scp::Set::parse` keeps:
/// trimmed, not blank, not `#`/`!` comments or headers.
pub fn accept_scp(text: &str, bundled: &scp::Set) -> Result<scp::Set, String> {
    let text = strip_bom(text);
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        let is_call = line
            .to_uppercase()
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'/');
        if !is_call {
            return Err(format!(
                "line {} is \"{}\", not a callsign",
                index + 1,
                quoted_line(line)
            ));
        }
    }
    let set = scp::Set::parse(text);
    if set.len() * 2 < bundled.len() {
        return Err(format!(
            "it lists {} calls, under half the built-in copy's {}",
            set.len(),
            bundled.len()
        ));
    }
    Ok(set)
}

/// A download's line as a rejection quotes it: cut at
/// [`QUOTED_LINE_CHARS`] with `…`, and control characters (an escape
/// sequence's ESC, say) shown as `?`, because the reason reaches the log and
/// the download is untrusted.
fn quoted_line(line: &str) -> String {
    let mut quoted: String = line
        .chars()
        .take(QUOTED_LINE_CHARS)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if line.chars().count() > QUOTED_LINE_CHARS {
        quoted.push('…');
    }
    quoted
}

/// MAN-542 D6: parses a downloaded callsign-pattern list (manta's
/// `[+]PATTERN` format or RBN's Skimmer-format `Patt3Ch.lst`) and returns it
/// only if every line is pattern-shaped, it lists every [`CTY_CANARIES`]
/// call's pattern, and it lists at least half as many patterns as the
/// built-in copy `bundled`.
pub fn accept_patterns(
    text: &str,
    bundled: &pattern::Table,
) -> Result<pattern::Downloaded, String> {
    let text = strip_bom(text);
    let downloaded = match pattern::Table::parse_download(text) {
        Ok(downloaded) => downloaded,
        Err(pattern::ParseError::InvalidLine { line, text }) => {
            return Err(format!(
                "line {line} is \"{}\", not a pattern",
                quoted_line(&text)
            ));
        }
        Err(pattern::ParseError::Empty) => return Err("it lists no patterns".into()),
    };
    let table = &downloaded.table;
    if let Some((call, entity)) = CTY_CANARIES
        .iter()
        .find(|(call, _)| table.tier(call) == pattern::PatternTier::Unlisted)
    {
        return Err(format!(
            "it does not list {call}'s pattern {} ({entity}), so it is truncated or not a callsign-pattern list",
            pattern::pattern_of(call)
        ));
    }
    if table.len() * 2 < bundled.len() {
        return Err(format!(
            "it lists {} patterns, under half the built-in copy's {}",
            table.len(),
            bundled.len()
        ));
    }
    Ok(downloaded)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixture `main.rs` and `validator.rs` already use: an entity no
    /// real `cty.dat` has, so a table that allocates `QQ9ZZZ` is the new one.
    const QQ9_ENTITY: &str = "Test DXpedition: 14: 27: EU: 50.0: -5.0: 0.0: QQ9:\n QQ9;\n";

    /// An Apache 404 page, as a misconfigured mirror or captive portal
    /// serves it with a 200.
    const WEB_PAGE: &str = "\
<!DOCTYPE HTML PUBLIC \"-//IETF//DTD HTML 2.0//EN\">
<html><head>
<title>404 Not Found</title>
</head><body>
<h1>Not Found</h1>
<p>The requested URL was not found on this server.</p>
<hr>
<address>Apache/2.4.62 (Debian) Server at www.country-files.com Port 80</address>
</body></html>
";

    fn bad_geography(cq: &str, continent: &str, lat: &str, lon: &str, aliases: &str) -> String {
        format!(
            "{}Bad Geography: {cq}: 27: {continent}: {lat}: {lon}: 0.0: QQ9:\n {aliases};\n",
            crate::CTY_DAT
        )
    }

    #[test]
    fn accept_cty_rejects_each_implausible_field() {
        let bundled = cty::Table::bundled();
        for (value, field, expected) in [
            (
                "ZZ",
                "continent",
                "continent \"ZZ\", not AF, AN, AS, EU, NA, OC or SA",
            ),
            (
                "EUR",
                "continent",
                "continent \"EUR\", not AF, AN, AS, EU, NA, OC or SA",
            ),
            (
                "",
                "continent",
                "continent \"\", not AF, AN, AS, EU, NA, OC or SA",
            ),
            (
                "\u{1b}[",
                "continent",
                "continent \"?[\", not AF, AN, AS, EU, NA, OC or SA",
            ),
            ("0", "CQ zone", "CQ zone \"0\", not 1 to 40"),
            ("41", "CQ zone", "CQ zone \"41\", not 1 to 40"),
            ("9999", "CQ zone", "CQ zone \"9999\", not 1 to 40"),
            ("x", "CQ zone", "CQ zone \"x\", not 1 to 40"),
            ("-5", "CQ zone", "CQ zone \"-5\", not 1 to 40"),
            ("90.1", "latitude", "latitude \"90.1\", not -90 to 90"),
            ("-90.1", "latitude", "latitude \"-90.1\", not -90 to 90"),
            ("nan", "latitude", "latitude \"nan\", not -90 to 90"),
            ("inf", "latitude", "latitude \"inf\", not -90 to 90"),
            ("1e308", "latitude", "latitude \"1e308\", not -90 to 90"),
            ("180.1", "longitude", "longitude \"180.1\", not -180 to 180"),
            (
                "-180.1",
                "longitude",
                "longitude \"-180.1\", not -180 to 180",
            ),
            ("NaN", "longitude", "longitude \"NaN\", not -180 to 180"),
            ("-inf", "longitude", "longitude \"-inf\", not -180 to 180"),
        ] {
            let (cq, continent, lat, lon) = match field {
                "continent" => ("14", value, "50.0", "-5.0"),
                "CQ zone" => (value, "EU", "50.0", "-5.0"),
                "latitude" => ("14", "EU", value, "-5.0"),
                _ => ("14", "EU", "50.0", value),
            };
            let result =
                accept_cty(&bad_geography(cq, continent, lat, lon, "QQ9"), &bundled).unwrap_err();
            assert_eq!(result, format!("entity \"Bad Geography\" has {expected}"));
        }
        for zone in ["0", "41", "x"] {
            let alias = format!("QQ9({zone})");
            assert_eq!(accept_cty(&bad_geography("14", "EU", "50.0", "-5.0", &alias), &bundled).unwrap_err(),
                format!("entity \"Bad Geography\" has alias \"{alias}\" with CQ zone \"{zone}\", not 1 to 40"));
        }
        let alias = format!("QQ7{}", "A".repeat(30));
        assert_eq!(
            accept_cty(&bad_geography("14", "EU", "50.0", "-5.0", &alias), &bundled).unwrap_err(),
            format!("entity \"Bad Geography\" has a 33-byte alias \"{alias}\", over 32")
        );
        let long_name = "N".repeat(65);
        let body = format!(
            "{}{}: 14: 27: EU: 50.0: -5.0: 0.0: QQ9:\n QQ9;\n",
            crate::CTY_DAT,
            long_name
        );
        assert_eq!(
            accept_cty(&body, &bundled).unwrap_err(),
            format!("entity \"{}…\" has a 65-byte name, over 64", "N".repeat(60))
        );
        assert_eq!(
            accept_cty(
                &bad_geography("14", "EU", "40.00000000000000", "-5.0", "QQ9"),
                &bundled
            )
            .unwrap_err(),
            "entity \"Bad Geography\" has a 17-byte latitude, over 16"
        );
    }

    #[test]
    fn accept_cty_takes_every_boundary_value() {
        let body = format!("{}{}: 1: 27: AN: -90.0: 180.0: 0.0: QQ9:\n QQ9(40),QQ8(1),QQ7{};\nEdge North: 40: 27: na: 90: -180: 0.00000000000000: QQ6:\n QQ6;\n",
            crate::CTY_DAT, "N".repeat(64), "A".repeat(29));
        let table = accept_cty(&body, &cty::Table::bundled()).unwrap();
        let south = table.lookup("QQ9ZZZ").unwrap();
        assert_eq!(
            (
                south.continent.as_str(),
                south.cq_zone,
                south.lat,
                south.lon
            ),
            ("AN", 40, -90.0, -180.0)
        );
        assert_eq!(table.lookup("QQ8ZZZ").unwrap().cq_zone, 1);
        let north = table.lookup("QQ6ZZZ").unwrap();
        assert_eq!(
            (
                north.continent.as_str(),
                north.cq_zone,
                north.lat,
                north.lon
            ),
            ("NA", 40, 90.0, 180.0)
        );
    }

    #[test]
    fn live_store_bumps_generation_and_load_returns_the_new_value() {
        let a = Arc::new("a".to_string());
        let b = Arc::new("b".to_string());
        let live = Live::new(a.clone());
        assert_eq!(live.generation(), 0);
        let before = live.load();
        assert!(Arc::ptr_eq(&before, &a));
        live.store(b.clone());
        assert_eq!(live.generation(), 1);
        assert!(Arc::ptr_eq(&live.load(), &b));
        assert!(
            Arc::ptr_eq(&before, &a),
            "a snapshot taken before the store keeps the old value"
        );
        assert_eq!(*before, "a");
    }

    #[test]
    fn reference_lists_swap_each_list_independently() {
        let lists = ReferenceLists::new(
            Arc::new(cty::Table::parse(QQ9_ENTITY)),
            Arc::new(scp::Set::parse("K1ABC\n")),
            Arc::new(pattern::Table::bundled()),
        );
        let generations = |l: &ReferenceLists| {
            (
                l.cty.generation(),
                l.scp.generation(),
                l.patterns.generation(),
            )
        };
        lists.cty.store(Arc::new(cty::Table::parse(crate::CTY_DAT)));
        assert_eq!(generations(&lists), (1, 0, 0));
        assert!(lists.cty.load().is_allocated("K1ABC"));
        assert!(lists.scp.load().contains("K1ABC"));
        lists.scp.store(Arc::new(scp::Set::parse("W1AW\n")));
        assert_eq!(generations(&lists), (1, 1, 0));
        assert!(lists.scp.load().contains("W1AW"));
        lists
            .patterns
            .store(Arc::new(pattern::Table::parse("+QQ9@@@\n").unwrap()));
        assert_eq!(generations(&lists), (1, 1, 1));
        assert_eq!(
            lists.patterns.load().tier("QQ9ZZZ"),
            pattern::PatternTier::Common
        );
    }

    /// MAN-542: `text` (a `[+]PATTERN` list) as RBN's `Patt3Ch.lst` writes
    /// it: `+ PATTERN` or two spaces and `PATTERN`, CRLF, no comments.
    fn skimmer(text: &str) -> String {
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| match line.strip_prefix('+') {
                Some(pattern) => format!("+ {pattern}\r\n"),
                None => format!("  {line}\r\n"),
            })
            .collect()
    }

    #[test]
    fn accept_patterns_takes_the_bundled_list() {
        let bundled = pattern::Table::bundled();
        let dl = accept_patterns(crate::PATTERNS_LST, &bundled).unwrap();
        assert_eq!((dl.table.len(), dl.skipped_lines), (6036, 0));
    }

    #[test]
    fn accept_patterns_takes_the_bundled_list_in_skimmer_style() {
        let bundled = pattern::Table::bundled();
        let text = format!("{}  3E5##@@@\r\n", skimmer(crate::PATTERNS_LST));
        let dl = accept_patterns(&text, &bundled).unwrap();
        assert_eq!((dl.table.len(), dl.skipped_lines), (6036, 1));
        assert_eq!(dl.table.common_len(), bundled.common_len());
    }

    #[test]
    fn accept_patterns_strips_a_bom() {
        let bundled = pattern::Table::bundled();
        let dl = accept_patterns(&format!("\u{feff}{}", crate::PATTERNS_LST), &bundled).unwrap();
        assert_eq!(dl.table.len(), bundled.len());
    }

    #[test]
    fn accept_patterns_rejects_a_web_page() {
        let bundled = pattern::Table::bundled();
        let err = accept_patterns(WEB_PAGE, &bundled).unwrap_err();
        assert_eq!(
            err,
            "line 1 is \"<!DOCTYPE HTML PUBLIC \"-//IETF//DTD HTML 2.0//EN\">\", not a pattern"
        );
        let long = format!("+K5@@@\n{}\n", "x-".repeat(100));
        let err = accept_patterns(&long, &bundled).unwrap_err();
        assert_eq!(
            err,
            format!("line 2 is \"{}…\", not a pattern", "x-".repeat(30))
        );
        let err = accept_patterns("+K5@@@\n\u{1b}[2J\n", &bundled).unwrap_err();
        assert_eq!(err, "line 2 is \"?[2J\", not a pattern");
    }

    #[test]
    fn accept_patterns_rejects_an_scp_or_cty_file() {
        let bundled = pattern::Table::bundled();
        for text in [crate::MASTER_SCP, crate::CTY_DAT] {
            let err = accept_patterns(text, &bundled).unwrap_err();
            assert!(
                err.starts_with("line ") && err.ends_with("\", not a pattern"),
                "{err}"
            );
        }
    }

    #[test]
    fn accept_patterns_rejects_a_list_cut_before_its_tail() {
        let bundled = pattern::Table::bundled();
        let zs = crate::PATTERNS_LST.find("\n+ZS6@@@\n").unwrap() + 1;
        let cut = &crate::PATTERNS_LST[..zs];
        assert!(
            pattern::Table::parse(cut).unwrap().len() * 2 >= bundled.len(),
            "the cut keeps over half the patterns, so only a canary notices"
        );
        let err = accept_patterns(cut, &bundled).unwrap_err();
        assert_eq!(
            err,
            "it does not list ZS6ABC's pattern ZS6@@@ (South Africa), so it is truncated or not a callsign-pattern list"
        );
    }

    #[test]
    fn accept_patterns_rejects_under_half_the_bundled_size() {
        let bundled = pattern::Table::bundled();
        let canaries: Vec<String> = CTY_CANARIES
            .iter()
            .map(|(call, _)| pattern::pattern_of(call))
            .collect();
        let mut lines: Vec<String> = canaries.iter().map(|p| format!("+{p}")).collect();
        for line in crate::PATTERNS_LST.lines().map(str::trim) {
            if lines.len() == 2999 {
                break;
            }
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let pattern = line.trim_start_matches('+');
            if !canaries.iter().any(|c| c == pattern) {
                lines.push(line.to_owned());
            }
        }
        let text = lines.join("\n");
        assert_eq!(pattern::Table::parse(&text).unwrap().len(), 2999);
        let err = accept_patterns(&text, &bundled).unwrap_err();
        assert_eq!(
            err,
            "it lists 2999 patterns, under half the built-in copy's 6036"
        );
    }

    #[test]
    fn accept_patterns_rejects_an_empty_list() {
        let err = accept_patterns("# only comments\n", &pattern::Table::bundled()).unwrap_err();
        assert_eq!(err, "it lists no patterns");
    }

    #[test]
    fn accept_cty_takes_the_bundled_file() {
        let bundled = cty::Table::bundled();
        let table = accept_cty(crate::CTY_DAT, &bundled).unwrap();
        assert_eq!(table.len(), bundled.len());
    }

    #[test]
    fn accept_cty_takes_a_superset() {
        let bundled = cty::Table::bundled();
        assert!(!bundled.is_allocated("QQ9ZZZ"));
        let table = accept_cty(&format!("{}{QQ9_ENTITY}", crate::CTY_DAT), &bundled).unwrap();
        assert!(table.is_allocated("QQ9ZZZ"));
        assert_eq!(table.len(), bundled.len() + 1);
    }

    #[test]
    fn accept_cty_rejects_a_web_page() {
        let err = accept_cty(WEB_PAGE, &cty::Table::bundled()).unwrap_err();
        assert_eq!(err, "it lists no prefixes");
    }

    #[test]
    fn accept_cty_rejects_a_file_cut_mid_entry() {
        // Just after the first alias comma past the halfway mark: inside an
        // entry's alias list.
        let mid = crate::CTY_DAT.len() / 2;
        let comma = crate::CTY_DAT.as_bytes()[mid..]
            .iter()
            .position(|&b| b == b',')
            .unwrap();
        let cut = &crate::CTY_DAT[..mid + comma + 1];
        let err = accept_cty(cut, &cty::Table::bundled()).unwrap_err();
        assert_eq!(err, "it does not end with ';', so it is truncated");
    }

    #[test]
    fn accept_cty_rejects_a_file_cut_at_an_entry_boundary_before_zs() {
        let bundled = cty::Table::bundled();
        let zs = crate::CTY_DAT.find("\nSouth Africa:").unwrap() + 1;
        let cut = &crate::CTY_DAT[..zs];
        assert!(cut.trim_end().ends_with(';'));
        assert!(
            cty::Table::parse(cut).len() * 10 >= bundled.len() * 9,
            "the cut keeps over 90% of the prefixes, so only a canary notices"
        );
        let err = accept_cty(cut, &bundled).unwrap_err();
        assert_eq!(
            err,
            "it does not allocate ZS6ABC (South Africa), so it is truncated or not AD1C's cty.dat"
        );
    }

    #[test]
    fn accept_cty_rejects_far_fewer_prefixes() {
        let bundled = cty::Table::bundled();
        let canary_entities: String = crate::CTY_DAT
            .split_inclusive(';')
            .filter(|entry| {
                let name = entry.trim_start().split(':').next().unwrap_or("");
                CTY_CANARIES.iter().any(|(_, entity)| *entity == name)
            })
            .collect();
        let err = accept_cty(&canary_entities, &bundled).unwrap_err();
        let n = cty::Table::parse(&canary_entities).len();
        assert_eq!(
            err,
            format!(
                "it lists {n} prefixes, under 90% of the built-in copy's {}",
                bundled.len()
            )
        );
    }

    #[test]
    fn accept_cty_strips_a_bom() {
        assert_eq!(strip_bom("\u{feff}K1ABC"), "K1ABC");
        assert_eq!(strip_bom("\u{feff}\u{feff}K1ABC"), "\u{feff}K1ABC");
        assert_eq!(strip_bom("K1ABC"), "K1ABC");
        let bundled = cty::Table::bundled();
        let table = accept_cty(&format!("\u{feff}{}", crate::CTY_DAT), &bundled).unwrap();
        assert_eq!(table.len(), bundled.len());
    }

    #[test]
    fn accept_scp_takes_the_bundled_file() {
        let bundled = scp::Set::bundled();
        let set = accept_scp(crate::MASTER_SCP, &bundled).unwrap();
        assert_eq!(set.len(), bundled.len());
    }

    #[test]
    fn accept_scp_strips_a_bom() {
        // Unstripped, the BOM hides the `!!Order` header's `!`, making it a
        // member line that is not a callsign.
        let bundled = scp::Set::bundled();
        let set = accept_scp(&format!("\u{feff}{}", crate::MASTER_SCP), &bundled).unwrap();
        assert_eq!(set.len(), bundled.len());
    }

    #[test]
    fn accept_scp_rejects_a_web_page() {
        let bundled = scp::Set::bundled();
        let err = accept_scp(WEB_PAGE, &bundled).unwrap_err();
        assert_eq!(
            err,
            "line 1 is \"<!DOCTYPE HTML PUBLIC \"-//IETF//DTD HTML 2.0//EN\">\", not a callsign"
        );
        // Line numbers count every line from 1, headers and blanks included.
        let err = accept_scp("!!Order,1,1\n# c\nk1abc\n\nnot a call\n", &bundled).unwrap_err();
        assert_eq!(err, "line 5 is \"not a call\", not a callsign");
        // '-' is never in a callsign, so this 200-character line is quoted
        // cut at 60 characters.
        let long = format!("K1ABC\n{}\n", "x-".repeat(100));
        let err = accept_scp(&long, &bundled).unwrap_err();
        assert_eq!(
            err,
            format!("line 2 is \"{}…\", not a callsign", "x-".repeat(30))
        );
        // An escape sequence in the download never reaches the log intact.
        let err = accept_scp("K1ABC\n\u{1b}[2J\n", &bundled).unwrap_err();
        assert_eq!(err, "line 2 is \"?[2J\", not a callsign");
    }

    #[test]
    fn accept_scp_rejects_under_half_the_bundled_size() {
        let bundled = scp::Set::bundled();
        let mut members = 0;
        let first_20k: String = crate::MASTER_SCP
            .lines()
            .take_while(|line| {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                    return true;
                }
                members += 1;
                members <= 20_000
            })
            .map(|line| format!("{line}\n"))
            .collect();
        let n = scp::Set::parse(&first_20k).len();
        assert_eq!(n, 20_000);
        let err = accept_scp(&first_20k, &bundled).unwrap_err();
        assert_eq!(
            err,
            format!(
                "it lists 20000 calls, under half the built-in copy's {}",
                bundled.len()
            )
        );
    }
}
