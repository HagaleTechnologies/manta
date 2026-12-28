//! cty.dat prefix allocation table. ARCHITECTURE §6.2.
//!
//! AD1C format: each entry is
//! `Name: cq-zone: itu-zone: continent: lat: lon: utc-offset: primary-prefix:`
//! followed by a comma-separated alias list terminated by `;` (the alias
//! list may span multiple lines). The alias list drives allocation and the
//! header supplies geography for resolved spots. Aliases may
//! carry a leading `=` (exact-call override, e.g. `=W3LPL`) or a trailing
//! `(zone)[itu]`-style annotation overriding that *specific alias*'s CQ/ITU
//! zone away from the entity header's default (e.g. China's `B0(23)` spots
//! as zone 23, not the header's zone 24) -- the zone override is parsed out
//! and applied per-alias; `[itu]`/`<coords>`/`{continent}` annotations are
//! still stripped, not modeled. An `=`-prefixed alias is an EXACT-call
//! override, not a prefix: it only matches a callsign identical to the
//! alias itself, never as a prefix of a longer call (e.g. `=K5AGC(3)`
//! must not make `K5AGCA` resolve through it instead of the generic `K`
//! prefix). A primary-prefix field itself starting with `*` (e.g.
//! Shetland Islands' `*GM/s`) marks a starred SUBENTITY -- a more specific
//! geographic subdivision of a parent entity that shares some of the same
//! exact-call aliases (e.g. `=GB1DAA` is listed under both Scotland and
//! Shetland Islands in the real vendored file); the starred subentity
//! wins that alias regardless of which one appears first in the file. One
//! entry embeds a non-callsign `=VERSION` marker (the file's own version
//! stamp) -- it's filtered out explicitly. `lon` is negated from the
//! file's raw value: AD1C stores longitude **west-positive** (e.g. the
//! United States entry reads `91.87`), while this module's `Entry::lon`
//! uses the ordinary east-positive convention (GeoJSON, most mapping
//! libraries) that `manta-server`'s JSON stream (`dxLon`/`deLon`) is
//! expected to emit. The primary-prefix field (field 8) doubles as the join
//! key into the vendored `dxcc.tsv` ADIF DXCC entity-number table (MAN-136,
//! `Table::parse_with_dxcc`) -- AD1C's `cty.dat` itself carries no ADIF
//! entity numbers.

/// Per-entity metadata carried alongside a prefix, from the `cty.dat`
/// header line's `cq-zone`/`continent`/`lat`/`lon` fields (see the module
/// doc comment for the header format). Used by `manta-server` to populate
/// the JSON spot stream's `dxContinent`/`dxCqZone` fields (real vendored
/// data, not fabricated) -- see ARCHITECTURE §7 / dispensa ADR-0011.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub continent: String,
    pub cq_zone: u16,
    pub lat: f64,
    pub lon: f64,
    /// ADIF DXCC entity number for this entity, joined from the vendored
    /// `dxcc.tsv` on the `cty.dat` header's primary-prefix field (MAN-136).
    /// `None` if an operator-supplied country table introduces an entity
    /// absent from the bundled DXCC table, or if the two vendored files
    /// have drifted. The latter is caught by
    /// `every_entity_in_the_vendored_cty_dat_resolves_an_adif_dxcc_number`. Callers must treat `None` as "unknown", never as a
    /// number: ADIF's code 0 means "confirmed NOT in any DXCC entity", a
    /// different and false claim.
    pub dxcc: Option<u16>,
}

/// One deduplicated prefix row holding an index into `Table::entries`.
/// `is_exact` (whether this alias had a
/// leading `=`) governs matching behavior (see `Table::prefix_entry`),
/// not entity metadata callers care about.
struct Row {
    prefix: String,
    entry: usize,
    is_exact: bool,
}

pub struct Table {
    /// Sorted, deduplicated by prefix, ascending. A prefix maps to the
    /// entity it was declared under; when the same alias text appears
    /// under more than one entity (a starred subentity sharing an exact
    /// call with its parent -- the only case a well-formed `cty.dat`
    /// produces this for), the starred subentity's row wins regardless of
    /// file order (see module doc comment).
    rows: Vec<Row>,
    /// One metadata value per entity and effective CQ zone.
    entries: Vec<Entry>,
}

impl std::fmt::Debug for Table {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Table")
            .field("prefixes", &self.len())
            .finish()
    }
}

impl Table {
    /// The table built into manta.
    pub fn bundled() -> Self {
        Self::parse(crate::CTY_DAT)
    }
    /// Number of distinct prefixes in the table.
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    /// Whether the table has no prefixes.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Parses a `cty.dat` file's full contents, joining each entity against
    /// the vendored ADIF DXCC number table.
    pub fn parse(cty_dat: &str) -> Self {
        Self::parse_with_dxcc(cty_dat, crate::DXCC_TSV)
    }

    /// `parse` with an explicit DXCC table -- for tests that need to exercise
    /// a drifted or malformed table without touching the vendored file.
    pub fn parse_with_dxcc(cty_dat: &str, dxcc_tsv: &str) -> Self {
        let dxcc_table = parse_dxcc_table(dxcc_tsv);
        let mut entries = Vec::new();
        let mut by_prefix = std::collections::BTreeMap::<String, (usize, bool)>::new();
        let mut zones = std::collections::BTreeMap::<u16, usize>::new();
        for raw_entry in cty_dat.split(';') {
            let raw_entry = raw_entry.trim();
            if raw_entry.is_empty() {
                continue;
            }
            let Some(alias_start) = raw_entry.rfind(':') else {
                continue;
            };
            let Some(fields) = header_fields(&raw_entry[..alias_start]) else {
                continue;
            };
            let Some((mut base, is_starred)) = parse_header(&fields) else {
                continue;
            };
            let primary = fields[7].trim_start_matches('*').to_uppercase();
            base.dxcc = dxcc_table
                .binary_search_by(|row| row.0.as_str().cmp(primary.as_str()))
                .ok()
                .map(|i| dxcc_table[i].1);
            zones.clear();
            for alias in raw_entry[alias_start + 1..].split(',') {
                let Some((prefix, is_exact, zone_override)) = clean_alias(alias) else {
                    continue;
                };
                let zone = zone_override.unwrap_or(base.cq_zone);
                let id = *zones.entry(zone).or_insert_with(|| {
                    entries.push(Entry {
                        cq_zone: zone,
                        ..base.clone()
                    });
                    entries.len() - 1
                });
                match by_prefix.get_mut(prefix.as_str()) {
                    Some(slot) => {
                        if is_starred {
                            *slot = (id, is_exact)
                        }
                    }
                    None => {
                        by_prefix.insert(prefix, (id, is_exact));
                    }
                }
            }
        }
        let rows = by_prefix
            .into_iter()
            .map(|(prefix, (entry, is_exact))| Row {
                prefix,
                entry,
                is_exact,
            })
            .collect();
        Self { rows, entries }
    }

    /// Parses a download only after its fields and alias count pass the bounds.
    pub fn parse_checked(cty_dat: &str, max_aliases: usize) -> Result<Self, Implausible<'_>> {
        check(cty_dat, max_aliases)?;
        Ok(Self::parse(cty_dat))
    }

    /// True if any prefix-length slice of `callsign` (from 1 character up
    /// to the whole string) is an allocated prefix or exact-call override.
    /// This is a boolean allocation gate, not a country lookup, so it
    /// doesn't matter *which* length matches, only that one does.
    pub fn is_allocated(&self, callsign: &str) -> bool {
        let call = callsign.to_uppercase();
        (1..=call.len()).any(|len| self.prefix_entry(&call, len).is_some())
    }

    /// Country-entity metadata for `callsign`'s longest matching allocated
    /// prefix (most specific entity wins, e.g. `KL7...` resolves to Alaska,
    /// not the generic `K` United States entry). `None` if unallocated.
    pub fn lookup(&self, callsign: &str) -> Option<&Entry> {
        let call = callsign.to_uppercase();
        (1..=call.len())
            .rev()
            .find_map(|len| self.prefix_entry(&call, len))
    }

    /// Looks up `call[..len]`, but an exact-call alias (`is_exact`) only
    /// counts as a match when EITHER: `len == call.len()` -- a literal
    /// full match, covering both a plain exact alias (`=K5AGC` matching
    /// bare `K5AGC`) and an alias that already carries its own portable
    /// suffix (`=EA5IYX/P`, a distinct real DXCC entity from its base
    /// call -- matching literal `EA5IYX/P`, not stripped) -- OR `len`
    /// reaches the callsign's BASE length, i.e. `call` is that alias plus
    /// a valid portable designator the alias itself doesn't carry
    /// (`=4U1UN` must still resolve `4U1UN/P`). Neither condition is met
    /// by a callsign merely PREFIXED by the alias (`=K5AGC` must not make
    /// `K5AGCA` resolve through it instead of the generic `K` prefix).
    fn prefix_entry(&self, call: &str, len: usize) -> Option<&Entry> {
        let slice = &call[..len];
        let idx = self
            .rows
            .binary_search_by(|row| row.prefix.as_str().cmp(slice))
            .ok()?;
        let row = &self.rows[idx];
        if row.is_exact && len != call.len() && len != exact_match_base_len(call) {
            return None;
        }
        Some(&self.entries[row.entry])
    }
}

/// The callsign length an exact-call alias must match against: the whole
/// call, or -- if `call` carries a valid portable designator (`/P`,
/// `/QRP`, `/MM`, `/AM`, `/M`, `/<digit>`, or MAN-824's `/<digit><region>`,
/// as in `W1AW/4FL`; see `grammar::is_valid_portable`
/// for the exact set) -- just the base, so `4U1UN/P` still matches an
/// `=4U1UN`-only alias. An invalid/unrecognized suffix after `/` (garbage,
/// or a second callsign glued on) is NOT stripped -- the full string must
/// match, same as before.
fn exact_match_base_len(call: &str) -> usize {
    match call.split_once('/') {
        Some((base, portable)) if crate::grammar::is_valid_portable(portable) => base.len(),
        _ => call.len(),
    }
}

/// Splits exactly eight header fields without allocating a field list.
fn header_fields(header: &str) -> Option<[&str; 8]> {
    let mut fields = [""; 8];
    let mut it = header.splitn(9, ':');
    for slot in &mut fields {
        *slot = it.next()?.trim();
    }
    if it.next().is_some() {
        return None;
    }
    Some(fields)
}

/// Parses metadata and the starred-subentity marker from header fields.
fn parse_header(fields: &[&str; 8]) -> Option<(Entry, bool)> {
    let raw_lon: f64 = fields[5].parse().ok()?;
    let is_starred = fields[7].starts_with('*');
    Some((
        Entry {
            cq_zone: fields[1].parse().ok()?,
            continent: fields[3].to_uppercase(),
            lat: fields[4].parse().ok()?,
            lon: -raw_lon,
            dxcc: None,
        },
        is_starred,
    ))
}

/// Parses `dxcc.tsv` into a prefix-sorted lookup table. Comment (`#`) and
/// blank lines are skipped; a row missing either field, or whose second
/// field isn't a number, is skipped rather than shifting the table.
fn parse_dxcc_table(tsv: &str) -> Vec<(String, u16)> {
    let mut v: Vec<(String, u16)> = tsv
        .lines()
        .filter(|l| !l.trim_start().starts_with('#') && !l.trim().is_empty())
        .filter_map(|l| {
            let mut f = l.split('\t');
            let pfx = f.next()?.trim().to_uppercase();
            let num: u16 = f.next()?.trim().parse().ok()?;
            Some((pfx, num))
        })
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v.dedup_by(|a, b| a.0 == b.0);
    v
}

/// Borrowed alias parts shared by the checked and unchecked parsers.
struct Alias<'a> {
    prefix: &'a str,
    is_exact: bool,
    zone: Option<&'a str>,
}

fn split_alias(raw: &str) -> Option<Alias<'_>> {
    let raw = raw.trim();
    let is_exact = raw.starts_with('=');
    let raw = raw.trim_start_matches('=');
    let end = raw.find(['(', '[', '<', '{']).unwrap_or(raw.len());
    let prefix = raw[..end].trim();
    if prefix.is_empty() {
        return None;
    }
    let zone = raw[end..]
        .strip_prefix('(')
        .and_then(|rest| rest.split(')').next());
    Some(Alias {
        prefix,
        is_exact,
        zone,
    })
}

/// Returns the normalized prefix and optional parsed zone. Ignores `=VERSION`.
fn clean_alias(raw: &str) -> Option<(String, bool, Option<u16>)> {
    let alias = split_alias(raw)?;
    let prefix = alias.prefix.to_uppercase();
    if prefix.starts_with("VERSION") {
        return None;
    }
    Some((
        prefix,
        alias.is_exact,
        alias.zone.and_then(|z| z.parse().ok()),
    ))
}

/// The continent codes accepted for downloaded country files.
pub const CONTINENTS: [&str; 7] = ["AF", "AN", "AS", "EU", "NA", "OC", "SA"];
pub const MAX_NAME_BYTES: usize = 64;
pub const MAX_FIELD_BYTES: usize = 16;
pub const MAX_ALIAS_BYTES: usize = 32;
const FIELD_NAMES: [&str; 8] = [
    "name",
    "CQ zone",
    "ITU zone",
    "continent",
    "latitude",
    "longitude",
    "UTC offset",
    "primary prefix",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Implausible<'a> {
    TooManyAliases {
        limit: usize,
    },
    FieldTooLong {
        entity: &'a str,
        field: &'static str,
        bytes: usize,
        limit: usize,
    },
    Continent {
        entity: &'a str,
        value: &'a str,
    },
    CqZone {
        entity: &'a str,
        value: &'a str,
    },
    Latitude {
        entity: &'a str,
        value: &'a str,
    },
    Longitude {
        entity: &'a str,
        value: &'a str,
    },
    AliasTooLong {
        entity: &'a str,
        alias: &'a str,
        bytes: usize,
        limit: usize,
    },
    AliasZone {
        entity: &'a str,
        alias: &'a str,
        value: &'a str,
    },
}

fn check(text: &str, max_aliases: usize) -> Result<(), Implausible<'_>> {
    let mut count = 0;
    for raw_entry in text.split(';') {
        let raw_entry = raw_entry.trim();
        if raw_entry.is_empty() {
            continue;
        }
        let Some(alias_start) = raw_entry.rfind(':') else {
            continue;
        };
        let Some(f) = header_fields(&raw_entry[..alias_start]) else {
            continue;
        };
        let entity = f[0];
        for (i, value) in f.iter().enumerate() {
            let limit = if i == 0 {
                MAX_NAME_BYTES
            } else {
                MAX_FIELD_BYTES
            };
            if value.len() > limit {
                return Err(Implausible::FieldTooLong {
                    entity,
                    field: FIELD_NAMES[i],
                    bytes: value.len(),
                    limit,
                });
            }
        }
        if !CONTINENTS.iter().any(|c| c.eq_ignore_ascii_case(f[3])) {
            return Err(Implausible::Continent {
                entity,
                value: f[3],
            });
        }
        if !matches!(f[1].parse::<u16>(), Ok(1..=40)) {
            return Err(Implausible::CqZone {
                entity,
                value: f[1],
            });
        }
        if !f[4]
            .parse::<f64>()
            .is_ok_and(|v| (-90.0..=90.0).contains(&v))
        {
            return Err(Implausible::Latitude {
                entity,
                value: f[4],
            });
        }
        if !f[5]
            .parse::<f64>()
            .is_ok_and(|v| (-180.0..=180.0).contains(&v))
        {
            return Err(Implausible::Longitude {
                entity,
                value: f[5],
            });
        }
        for token in raw_entry[alias_start + 1..].split(',') {
            let Some(a) = split_alias(token) else {
                continue;
            };
            if a.prefix.len() > MAX_ALIAS_BYTES {
                return Err(Implausible::AliasTooLong {
                    entity,
                    alias: a.prefix,
                    bytes: a.prefix.len(),
                    limit: MAX_ALIAS_BYTES,
                });
            }
            if let Some(value) = a.zone {
                if !matches!(value.parse::<u16>(), Ok(1..=40)) {
                    return Err(Implausible::AliasZone {
                        entity,
                        alias: token.trim(),
                        value,
                    });
                }
            }
            count += 1;
            if count > max_aliases {
                return Err(Implausible::TooManyAliases { limit: max_aliases });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_checked_counts_every_alias_against_the_cap() {
        assert_eq!(
            Table::parse_checked(FIXTURE, 14).unwrap().len(),
            Table::parse(FIXTURE).len()
        );
        assert_eq!(
            Table::parse_checked(FIXTURE, 13).unwrap_err(),
            Implausible::TooManyAliases { limit: 13 }
        );
    }

    #[test]
    fn parse_checked_takes_the_bundled_file_with_room_to_spare() {
        let bundled = Table::bundled();
        let checked = Table::parse_checked(crate::CTY_DAT, 2 * bundled.len()).unwrap();
        assert_eq!(checked.len(), bundled.len());
        for (call, _) in crate::reference::CTY_CANARIES {
            assert_eq!(checked.lookup(call), bundled.lookup(call));
        }
    }

    #[test]
    fn operator_files_stay_unchecked() {
        let file = "Nowhere: 99: 99: ZZ: 0.0: 0.0: 0.0: XQ9:\n XQ9;\n";
        let table = Table::parse(file);
        assert_eq!(table.lookup("XQ9AB").unwrap().continent, "ZZ");
        assert_eq!(table.lookup("XQ9AB").unwrap().cq_zone, 99);
        assert_eq!(
            Table::parse_checked(file, 100).unwrap_err(),
            Implausible::Continent {
                entity: "Nowhere",
                value: "ZZ"
            }
        );
    }

    #[test]
    fn a_later_starred_subentity_wins_a_shared_alias() {
        let file = "Scotland: 14: 27: EU: 1.0: 0.0: 0.0: GM:\n =GB1DAA;\nShetland: 14: 27: EU: 2.0: 0.0: 0.0: *GM/s:\n =GB1DAA;\nOrkney: 14: 27: EU: 3.0: 0.0: 0.0: *GM/o:\n =GB1DAA;\n";
        assert_eq!(Table::parse(file).lookup("GB1DAA").unwrap().lat, 3.0);
    }

    #[test]
    fn a_duplicate_plain_alias_keeps_the_first_entity() {
        let file = "First: 14: 27: EU: 1.0: 0.0: 0.0: QQ9:\n QQ9;\nSecond: 14: 27: EU: 2.0: 0.0: 0.0: QQ8:\n QQ9;\n";
        assert_eq!(Table::parse(file).lookup("QQ9AB").unwrap().lat, 1.0);
    }

    #[test]
    fn a_cty_csv_file_parses_to_an_empty_table() {
        // AD1C's other download, mistaken for cty.dat: no `;`-terminated
        // `name: zone: ...: prefix:` entries, so nothing is allocated.
        let t = Table::parse("1A,Sov Mil Order of Malta,246,EU,15,28,41.90,-12.43,-1.0,1A;\n");
        assert!(t.is_empty());
        assert_eq!(t.len(), 0);
        assert!(Table::parse("").is_empty());
        assert!(!Table::parse(FIXTURE).is_empty());
    }

    #[test]
    fn crlf_line_endings_parse_like_lf() {
        let crlf = Table::parse(&crate::CTY_DAT.replace('\n', "\r\n"));
        let lf = Table::parse(crate::CTY_DAT);
        assert_eq!(crlf.len(), lf.len());
        assert_eq!(crlf.lookup("W1AW"), lf.lookup("W1AW"));
    }

    #[test]
    fn debug_summarises_instead_of_dumping_the_table() {
        let text = format!("{:?}", Table::parse(crate::CTY_DAT));
        assert!(text.starts_with("Table { prefixes: "), "{text}");
        assert!(text.len() < 64, "{text}");
    }

    #[test]
    fn bundled_is_the_vendored_file() {
        assert_eq!(Table::bundled().len(), Table::parse(crate::CTY_DAT).len());
    }

    const FIXTURE: &str = "\
United States:    5:  8: NA:  40.0:  75.0:  5.0:  K:
    K,W,N,AA,AB,AC;
Alaska:           1:  1: NA:  65.0: 150.0:  9.0:  KL:
    KL,KL7(1)[65];
Canada:           4:  4: NA:  45.0:  75.0:  5.0:  VE:
    VE,VA,VO,VY;
Equatorial Guinea:36: 47: AF:   1.7:  10.3: -1.0: 3C:
    3C,=VERSION;
";

    #[test]
    fn allocated_prefix_matches() {
        let table = Table::parse(FIXTURE);
        assert!(table.is_allocated("K5ARH"));
        assert!(table.is_allocated("W1AW"));
        assert!(table.is_allocated("VE3ABC"));
        assert!(table.is_allocated("KL7AB"));
    }

    #[test]
    fn unallocated_prefix_rejected() {
        let table = Table::parse(FIXTURE);
        assert!(!table.is_allocated("ZZ9ZZZ"));
        assert!(!table.is_allocated("QQ1AAA"));
    }

    #[test]
    fn version_marker_is_not_a_callsign() {
        // Isolated fixture, deliberately without a "VE"/"V"-prefixed entry
        // like the main FIXTURE's Canada block -- otherwise "VERSION"
        // would (correctly) match Canada's real "VE" prefix, which isn't
        // what this test is checking. This checks that the literal
        // `=VERSION` alias itself never becomes a registered prefix.
        let fixture = "\
Equatorial Guinea:36: 47: AF:   1.7:  10.3: -1.0: 3C:
    3C,=VERSION;
";
        let table = Table::parse(fixture);
        assert!(!table.is_allocated("VERSION"));
    }

    #[test]
    fn zone_annotations_are_stripped() {
        let table = Table::parse(FIXTURE);
        // "KL7(1)[65]" must register as prefix "KL7", not "KL7(1)[65]".
        assert!(table.is_allocated("KL7XY"));
    }

    #[test]
    fn lookup_returns_the_matched_entitys_metadata() {
        let table = Table::parse(FIXTURE);
        let entry = table.lookup("K5ARH").expect("K5ARH should resolve");
        assert_eq!(entry.continent, "NA");
        assert_eq!(entry.cq_zone, 5);
        assert_eq!(entry.lat, 40.0);
        // cty.dat's raw 75.0 is west-positive (AD1C convention); the United
        // States sits west of Greenwich, so the east-positive `Entry::lon`
        // must come out negative.
        assert_eq!(entry.lon, -75.0);
    }

    #[test]
    fn lon_sign_is_flipped_for_an_eastern_hemisphere_entity_too() {
        // Japan is east of Greenwich; cty.dat's west-positive raw value is
        // negative (-138.38 in the real vendored file), so the corrected
        // east-positive `Entry::lon` must come out positive.
        let fixture = "\
Japan:            25: 45: AS:  36.0: -138.0:  9.0:  JA:
    JA;
";
        let table = Table::parse(fixture);
        let entry = table.lookup("JA1ABC").expect("JA1ABC should resolve");
        assert_eq!(entry.lon, 138.0);
    }

    #[test]
    fn starred_subentity_wins_a_shared_exact_call_over_its_parent_entity() {
        // Real vendored-data shape: Scotland and Shetland Islands both
        // list =GB1DAA; Shetland's primary-prefix is starred (*GM/s),
        // marking it the more specific subentity that should win,
        // regardless of which block appears first in the file.
        let fixture = "\
Scotland:                 14: 27: EU: 56.82:  4.18:  0.0:  GM:
    GM,=GB1DAA;
Shetland Islands:         14: 27: EU: 60.50:  1.50:  0.0:  *GM/s:
    =GB1DAA;
";
        let table = Table::parse(fixture);
        let entry = table.lookup("GB1DAA").expect("GB1DAA should resolve");
        assert_eq!(
            entry.lat, 60.50,
            "Shetland's starred subentity must win the shared exact call, not Scotland (parsed first)"
        );
    }

    #[test]
    fn exact_call_alias_does_not_match_as_a_prefix_of_a_longer_call() {
        // Real vendored-data shape: the US block lists =K5AGC(3) as an
        // exact-call zone override alongside the generic K prefix (zone
        // 5). K5AGC itself must resolve to zone 3, but a longer call that
        // merely starts with "K5AGC" must NOT match it as a prefix --
        // that's the generic K prefix's job.
        let fixture = "\
United States:    5:  8: NA:  40.0:  75.0:  5.0:  K:
    K,=K5AGC(3);
";
        let table = Table::parse(fixture);
        assert_eq!(
            table.lookup("K5AGC").expect("K5AGC should resolve").cq_zone,
            3,
            "the exact call itself must use its override"
        );
        assert_eq!(
            table.lookup("K5AGCA").expect("K5AGCA should resolve").cq_zone,
            5,
            "a longer call must fall through to the generic K prefix, not match =K5AGC as a substring prefix"
        );
    }

    #[test]
    fn exact_alias_that_already_carries_its_own_portable_suffix_still_matches_literally() {
        // Regression (round-6 review): real vendored cty.dat lists
        // `=EA5IYX/P` as its own exact alias under Balearic Islands,
        // distinct from mainland Spain's `EA` generic prefix -- the alias
        // ITSELF already has a portable suffix baked in (this specific
        // operator's portable designation is its own DXCC entity, not a
        // generic "any portable variant of this base call" rule). The
        // round-5 fix's `exact_match_base_len` unconditionally stripped
        // ANY portable-looking suffix off the INPUT before comparing,
        // which wrongly rejected a literal full match against an alias
        // that itself contains a slash -- falling through to the generic
        // `EA` prefix and emitting mainland Spain's lat/lon/zone instead
        // of the Balearic Islands'.
        let fixture = "\
Spain:                    14: 37: EU:  40.32:   -3.68: -1.0: EA:
    EA;
Balearic Islands:         14: 37: EU:  39.60:    2.95: -1.0: EA6:
    EA6,=EA5IYX/P;
";
        let table = Table::parse(fixture);
        let balearic = table
            .lookup("EA5IYX/P")
            .expect("EA5IYX/P should resolve via its exact alias");
        assert_eq!(
            balearic.lat, 39.60,
            "must resolve Balearic Islands, not mainland Spain"
        );
    }

    #[test]
    fn exact_call_alias_still_resolves_a_portable_variant_of_the_same_call() {
        // Regression (round-5 review): cty.dat never lists a separate
        // alias for a portable variant -- =K5AGC(3) covers K5AGC AND
        // K5AGC/P, K5AGC/QRP, etc. The round-4 fix above (exact aliases
        // don't match as a substring prefix of a LONGER call) initially
        // over-corrected by comparing against the whole input including
        // any portable suffix, which wrongly rejected K5AGC/P entirely
        // (falling through to the generic K prefix's zone 5 instead of
        // K5AGC's own zone-3 override).
        let fixture = "\
United States:    5:  8: NA:  40.0:  75.0:  5.0:  K:
    K,=K5AGC(3);
";
        let table = Table::parse(fixture);
        assert_eq!(
            table.lookup("K5AGC/P").expect("K5AGC/P should resolve").cq_zone,
            3,
            "a valid portable suffix on an exact-alias call must still resolve the alias's own zone"
        );
        assert_eq!(
            table
                .lookup("K5AGC/QRP")
                .expect("K5AGC/QRP should resolve")
                .cq_zone,
            3
        );
        // Still must not regress the original round-4 fix: a genuinely
        // longer call (not a portable suffix at all) must NOT match.
        assert_eq!(
            table
                .lookup("K5AGCA")
                .expect("K5AGCA should resolve")
                .cq_zone,
            5,
            "a longer call must still fall through to the generic K prefix"
        );
    }

    #[test]
    fn per_alias_zone_override_wins_over_the_entity_header_default() {
        let fixture = "\
China:            24: 44: AS:  35.0: -103.0: -8.0: BY:
    BY,B0(23);
";
        let table = Table::parse(fixture);
        assert_eq!(
            table.lookup("B0ABC").expect("B0ABC should resolve").cq_zone,
            23,
            "B0's (23) annotation must override the header's zone 24"
        );
        assert_eq!(
            table.lookup("BYABC").expect("BYABC should resolve").cq_zone,
            24,
            "BY has no override annotation, so the header's zone 24 stands"
        );
    }

    #[test]
    fn lookup_prefers_the_longest_matching_prefix() {
        let table = Table::parse(FIXTURE);
        // "KL7AB" matches both the generic "K" (United States, zone 5) and
        // the more specific "KL7" (Alaska, zone 1) -- Alaska must win.
        let entry = table.lookup("KL7AB").expect("KL7AB should resolve");
        assert_eq!(entry.cq_zone, 1);
        assert_eq!(entry.continent, "NA");
    }

    #[test]
    fn lookup_returns_none_for_unallocated_callsign() {
        let table = Table::parse(FIXTURE);
        assert!(table.lookup("ZZ9ZZZ").is_none());
    }

    /// MAN-136: the whole point of vendoring the table is that it covers the
    /// vendored cty.dat COMPLETELY. A `cty.dat` refresh that adds an entity the
    /// table doesn't know would otherwise silently downgrade that entity's spots
    /// to the UNKNOWN_DXCC sentinel forever. This test is the tripwire: it fails
    /// loudly at refresh time instead.
    #[test]
    fn every_entity_in_the_vendored_cty_dat_resolves_an_adif_dxcc_number() {
        let table = Table::parse(crate::CTY_DAT);
        let missing: Vec<&str> = table
            .rows
            .iter()
            .filter(|r| table.entries[r.entry].dxcc.is_none())
            .map(|r| r.prefix.as_str())
            .collect();
        assert!(
            missing.is_empty(),
            "prefixes with no ADIF DXCC number (refresh data/dxcc.tsv via \
             scripts/gen-dxcc-table.sh): {missing:?}"
        );
    }

    /// Spot-checks against the REAL vendored data, across the shapes that
    /// exercise different parts of the lookup: a generic prefix, a longest-match
    /// subdivision, a starred subentity (which must inherit its PARENT's number,
    /// not get one of its own), and an exact-call alias carrying a portable
    /// suffix.
    #[test]
    fn real_callsigns_resolve_their_documented_adif_entity_numbers() {
        let t = Table::parse(crate::CTY_DAT);
        for (call, want) in [
            ("W1AW", 291),     // United States, generic K/W/N prefix
            ("JA1ABC", 339),   // Japan
            ("KL7AB", 6),      // Alaska -- longest match beats the generic K
            ("KH6XX", 110),    // Hawaii -- ditto
            ("VE3ABC", 1),     // Canada
            ("G3ABC", 223),    // England
            ("GM4XYZ", 279),   // Scotland
            ("IT9ABC", 248),   // Sicily -- STARRED subentity, inherits Italy's 248
            ("JW/LB2PG", 259), // Svalbard -- via the JW/ prefix
        ] {
            assert_eq!(t.lookup(call).and_then(|e| e.dxcc), Some(want), "{call}");
        }
    }

    /// A genuinely unallocated call still resolves to nothing at all -- the DXCC
    /// work must not accidentally make the allocation gate more permissive.
    /// NOTE: "ZZ9ZZZ" is NOT usable here -- it resolves to Brazil (108) against
    /// the real vendored file via the ZZ prefix, and so does "NOCALL" (291, via
    /// N). ITU allocates no Q prefixes, so QQ1AAA is genuinely unallocated.
    #[test]
    fn an_unallocated_callsign_still_resolves_to_nothing() {
        let t = Table::parse(crate::CTY_DAT);
        assert!(t.lookup("QQ1AAA").is_none());
        assert!(!t.is_allocated("QQ1AAA"));
    }

    /// The table parser tolerates the file's own comment/blank lines and skips
    /// malformed rows rather than panicking or shifting the whole table.
    #[test]
    fn dxcc_table_parser_skips_comments_blanks_and_malformed_rows() {
        let cty = "\
United States:    5:  8: NA:  40.0:  75.0:  5.0:  K:
    K,W,N;
";
        let tsv = "# comment\n\nK\t291\tUnited States\nBOGUS-NO-NUMBER\nZZZ\tnotanumber\n";
        let t = Table::parse_with_dxcc(cty, tsv);
        assert_eq!(t.lookup("W1AW").and_then(|e| e.dxcc), Some(291));
    }

    /// An entity absent from the table resolves geography but not a DXCC number
    /// -- the UNKNOWN_DXCC path in `spot_message` depends on exactly this.
    #[test]
    fn an_entity_missing_from_the_dxcc_table_resolves_geography_but_no_number() {
        let cty = "\
Atlantis:        99: 99: EU:  0.0:  0.0:  0.0:  XQ9:
    XQ9;
";
        let t = Table::parse_with_dxcc(cty, "K\t291\tUnited States\n");
        let e = t.lookup("XQ9AA").expect("geography still resolves");
        assert_eq!(e.continent, "EU");
        assert_eq!(e.dxcc, None);
    }
}
