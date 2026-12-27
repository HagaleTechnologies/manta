//! Callsign structural grammar. ARCHITECTURE §6.2 -- a cheap pre-filter for
//! obviously-garbled decoder output before the cty.dat lookup (which is the
//! real allocation gate, see `cty.rs`). Deliberately permissive: 3-7
//! alphanumeric characters with at least one digit, at least one letter,
//! ending in a letter, plus an optional portable designator (`/P`, `/QRP`,
//! `/MM`, `/AM`, `/M`, `/<digit>`, or MAN-824's `/<digit><region>` -- a
//! call-area digit plus a US state, DC or Canadian province/territory code,
//! as in `W1AW/4FL`), or instead an optional DXCC prefix
//! before the home call (`9H/W5AU`, `KH6/W1ABC`, `F/G3XYZ`; MAN-644): 1-4
//! letters and digits with at least one letter, strictly shorter than the
//! home call, not itself call-shaped and not an exchange keyword, so two
//! whole calls joined by a slash (`W5AU/W5AV`, `W5AU/K1ABC`) and a keyword
//! before a call (`DE/K1ABC`) stay rejected. A call carries at most one
//! slash. A fixed list of non-callsign CW
//! conventions (`NON_CALLSIGN_TOKENS`) is rejected by exact match first,
//! whatever cty.dat would say about it (MAN-105).
//!
//! Scope: decoder output only. NOT operator-identity validation -- see
//! `manta_server::config::check_operator_callsign` (MAN-45/MAN-89) for why a
//! configured station callsign needs a wider, separately-designed rule
//! (real DXCC prefix overrides, and RBN's `CALL-N-#` per-band SSIDs).

/// Common CW conventions that are never a callsign, rejected by exact,
/// ASCII-case-insensitive match against the base call (the part before any
/// portable designator) (MAN-105). Some match an allocated cty.dat prefix --
/// `5NN` is Nigeria's `5N`, `3NN` falls inside China's `3H`-`3U` block -- so
/// without this list they passed both gates and spotted, and, once in
/// MAN-100's support ledger, out-supported a real call ending in the same
/// text (`HA5NN`). The rest already fail the shape rules below (no digit,
/// no letter, or under 3 characters) and are listed so they stay rejected
/// if those rules are ever loosened. `4NN` completes the cut-number RST
/// family for an operator `--cty` file that might allocate it.
///
/// Matching is exact on purpose: real `master.scp` calls contain these as
/// substrings (`DJ5NN`, `5NNHR`, `OM2AGN`, `VK4QRZ`, `KN4ABC`), and no line
/// of the vendored `master.scp` is one of them. Merged-word artifacts
/// (`TU5NN`) are callsign-shaped and left to word segmentation.
const NON_CALLSIGN_TOKENS: &[&str] = &[
    "5NN", "4NN", "3NN", "599", "TEST", "TU", "QRZ", "AGN", "K", "KN",
];

/// True if `word`'s base (the part before any `/`) is one of the
/// `NON_CALLSIGN_TOKENS` CW conventions, by the same exact,
/// ASCII-case-insensitive match `is_plausible` applies first. The exchange
/// grammar uses it so a convention is never a callsign occurrence (MAN-201).
pub(crate) fn is_convention(word: &str) -> bool {
    let base = word.split_once('/').map_or(word, |(b, _)| b);
    NON_CALLSIGN_TOKENS
        .iter()
        .any(|t| t.eq_ignore_ascii_case(base))
}

/// True if `call` has the rough shape of an amateur-radio callsign.
pub fn is_plausible(call: &str) -> bool {
    let (base, portable) = match call.split_once('/') {
        Some((b, p)) => (b, Some(p)),
        None => (call, None),
    };
    if is_convention(base) {
        return false;
    }
    if let Some(p) = portable {
        if !is_valid_portable(p) {
            return is_prefixed(call);
        }
    }
    is_valid_base(base)
}

/// MAN-644: true if `call` is a DXCC-prefixed call, `<prefix>/<home>`
/// (`9H/W5AU`): the part after the single `/` is not a portable designator
/// but a valid home call that is not a CW convention, and the part before
/// it is a valid prefix for that home call (see `is_valid_prefix`) that is
/// not a convention either (`TU/W5AU`, `K/G3XYZ` stay rejected).
pub fn is_prefixed(call: &str) -> bool {
    let Some((prefix, home)) = call.split_once('/') else {
        return false;
    };
    !is_valid_portable(home)
        && !is_convention(prefix)
        && !crate::exchange::is_keyword(prefix)
        && !is_convention(home)
        && is_valid_prefix(prefix, home)
        && is_valid_base(home)
}

/// MAN-644: a DXCC prefix in front of `home`: 1-4 ASCII letters and digits
/// with at least one letter, strictly shorter than `home`, and not itself
/// a whole call shape (`W5AU/K1ABC` is two calls, not a prefixed one).
fn is_valid_prefix(prefix: &str, home: &str) -> bool {
    (1..=4).contains(&prefix.len())
        && prefix.len() < home.len()
        && prefix.bytes().all(|b| b.is_ascii_alphanumeric())
        && prefix.bytes().any(|b| b.is_ascii_alphabetic())
        && !is_valid_base(prefix)
}

/// MAN-644: the licensee's own call inside `call`: the part after `/` for a
/// DXCC-prefixed call (`9H/W5AU` -> `W5AU`), otherwise the part before any
/// `/` (`W5AU/P` -> `W5AU`; an unslashed call is itself).
pub fn home_call(call: &str) -> &str {
    if is_prefixed(call) {
        call.split_once('/').map_or(call, |(_, home)| home)
    } else {
        call.split('/').next().unwrap_or(call)
    }
}

pub(crate) fn is_valid_portable(p: &str) -> bool {
    matches!(p, "P" | "QRP" | "MM" | "AM" | "M")
        || (p.len() == 1 && p.chars().next().unwrap().is_ascii_digit())
        || is_area_region(p)
}

/// MAN-824: the two-letter region codes a special-event call may sign after
/// its call-area digit (`W1AW/4FL`): the 50 US states and DC, and the 13
/// Canadian provinces and territories. US territories are excluded (they
/// have their own prefixes, so they do not sign `/<digit><region>`), as are
/// the legacy Canadian codes (`PQ`, `NF`, `LB`, `YK`), lowercase, and any
/// other length, so RBN's hour of `W1AW/4E`, `/4F`, `/4U` and `/I` busts
/// stays rejected.
const REGIONS: [&str; 64] = [
    "AL", "AK", "AZ", "AR", "CA", "CO", "CT", "DE", "FL", "GA", "HI", "ID", "IL", "IN", "IA", "KS",
    "KY", "LA", "ME", "MD", "MA", "MI", "MN", "MS", "MO", "MT", "NE", "NV", "NH", "NJ", "NM", "NY",
    "NC", "ND", "OH", "OK", "OR", "PA", "RI", "SC", "SD", "TN", "TX", "UT", "VT", "VA", "WA", "WV",
    "WI", "WY", "DC", //
    "AB", "BC", "MB", "NB", "NL", "NS", "NT", "NU", "ON", "PE", "QC", "SK", "YT",
];

/// MAN-824: a call-area digit plus a `REGIONS` code (`4FL`, `3ON`), the
/// special-event form `W1AW/4FL`. The digit need not agree with the region:
/// no ticket mapping exists and Canadian areas do not map one-to-one to a
/// call area.
fn is_area_region(p: &str) -> bool {
    match p.as_bytes() {
        [d, a, b] => d.is_ascii_digit() && REGIONS.iter().any(|r| r.as_bytes() == [*a, *b]),
        _ => false,
    }
}

/// A blanket per-character repeat-count limit was tried here (2026-09-09)
/// to reject noise-decoded garble like `4AEEEEE`/`ER1EEAE`, but Codex
/// review on PR #154 found it also rejects real, allocated `master.scp`
/// callsigns that legitimately repeat a character 3+ times, non-
/// consecutively -- `9A5SSS`, `AA6AA`, `BG8GGG`, `DD5DD`, `DL0LOL` -- with
/// no way to allowlist around it since this runs before the SCP boost.
/// Structural repeat-counting can't distinguish those from garble; the
/// actual fix lives in `validator.rs`'s WPM-plausibility gate, scoped to
/// the `SpotType::Beacon` path those overnight false positives actually
/// came through.
fn is_valid_base(base: &str) -> bool {
    let chars: Vec<char> = base.chars().collect();
    if chars.len() < 3 || chars.len() > 7 {
        return false;
    }
    if !chars.iter().all(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    let has_digit = chars.iter().any(|c| c.is_ascii_digit());
    let has_letter = chars.iter().any(|c| c.is_ascii_alphabetic());
    has_digit && has_letter && chars.last().unwrap().is_ascii_alphabetic()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_real_shaped_callsigns() {
        for call in ["K5ARH", "W1AW", "4X1AA", "VE3ABC", "JA1ABC", "ZL2XYZ"] {
            assert!(is_plausible(call), "{call} should be plausible");
        }
    }

    /// Real, allocated `master.scp` callsigns that repeat a character
    /// 2-4 times, several non-consecutively -- Codex review on PR #154
    /// found the earlier repeat-count check rejected all of these.
    #[test]
    fn accepts_real_callsigns_with_repeated_characters() {
        for call in [
            "K2ZZ", "W3SS", "N5FPP", "9A5SSS", "AA6AA", "BG8GGG", "DD5DD", "DL0LOL",
        ] {
            assert!(is_plausible(call), "{call} should be plausible");
        }
    }

    #[test]
    fn accepts_portable_designators() {
        for call in [
            "K5ARH/P",
            "K5ARH/QRP",
            "K5ARH/MM",
            "K5ARH/AM",
            "K5ARH/M",
            "K5ARH/3",
        ] {
            assert!(is_plausible(call), "{call} should be plausible");
        }
    }

    /// MAN-824: a call-area digit plus a US state, DC or Canadian
    /// province/territory code is a valid portable suffix, so special-event
    /// calls such as `W1AW/4FL` are plausible. The base call stays the
    /// licensee's call and the call is not a DXCC-prefixed one.
    #[test]
    fn accepts_call_area_region_suffixes() {
        for call in [
            "W1AW/4FL",
            "W1AW/4TN",
            "K5ARH/6CA",
            "W1AW/3DC",
            "W1AW/5AR",
            "VE3ABC/3ON",
            "W1AW/7BC",
            "W1AW/0NU",
        ] {
            assert!(is_plausible(call), "{call} should be plausible");
            assert_eq!(home_call(call), call.split_once('/').unwrap().0, "{call}");
            assert!(!is_prefixed(call), "{call} should not be prefix-form");
        }
    }

    /// MAN-824: a busted region suffix is still no portable, so the call
    /// stays withheld as grammar: two digits (`/45`), one letter (`/4E`,
    /// `/4F`, `/4U`), no digit (`/I`), a code that is not in the table
    /// (`W1AL/4FD`, `/FL`), the wrong length (`/44`, `/4FLX`), lowercase
    /// (`/4fl`), a legacy Canadian code (`/4PQ`), a US territory (`/4VI`),
    /// and `W1/4FL`, which now takes the portable branch and fails
    /// `is_valid_base("W1")`.
    #[test]
    fn rejects_busted_region_suffixes() {
        for call in [
            "W1AW/45",
            "W1AW/4E",
            "W1AW/4F",
            "W1AW/4U",
            "W1AW/I",
            "W1AL/4FD",
            "W1AW/FL",
            "W1AW/44",
            "W1AW/4FLX",
            "W1AW/4fl",
            "W1AW/4PQ",
            "W1AW/4VI",
            "W1/4FL",
        ] {
            assert!(!is_plausible(call), "{call} should be rejected");
        }
    }

    #[test]
    fn accepts_prefixed_calls() {
        for call in [
            "9H/W5AU",
            "KH6/W1ABC",
            "F/G3XYZ",
            "EA8/DL1ABC",
            "MD/K3LR",
            "I/DL3NC",
            "ES/W5AU",
            "5N/W5AU",
        ] {
            assert!(is_plausible(call), "{call} should be plausible");
            assert!(is_prefixed(call), "{call} should be prefix-form");
        }
    }

    #[test]
    fn rejects_malformed_prefixed_calls() {
        for call in [
            "W5AU/W5AV",
            "VP2E/K5XX",
            "12/W5AU",
            "ABCDE/W5AU",
            "9H/W5",
            "TU/W5AU",
            "K/G3XYZ",
            "9H/W5AU/P",
            // Two whole calls, and an exchange keyword before a call.
            "W5AU/K1ABC",
            "K1A/W5AUX",
            "DE/K1ABC",
            "CQ/W5AU",
            "UP/W5AU",
            "TNX/W5AU",
        ] {
            assert!(!is_plausible(call), "{call} should be rejected");
        }
    }

    #[test]
    fn home_call_is_the_licensees_call() {
        for call in ["9H/W5AU", "W5AU/P", "W5AU"] {
            assert_eq!(home_call(call), "W5AU", "{call}");
        }
        assert_eq!(home_call("KH6/W1ABC"), "W1ABC");
        assert!(!is_prefixed("W5AU/P"));
        assert!(!is_prefixed("W5AU"));
    }

    #[test]
    fn rejects_garble() {
        for call in [
            "",
            "ZZ",
            "12345",
            "ABCDEFG",
            "K5ARH/BOGUS",
            "TOOLONGCALLSIGN123",
        ] {
            assert!(!is_plausible(call), "{call} should be rejected");
        }
    }

    #[test]
    fn rejects_non_callsign_conventions() {
        for token in NON_CALLSIGN_TOKENS {
            let lower = token.to_ascii_lowercase();
            let portable = format!("{token}/P");
            for call in [*token, lower.as_str(), portable.as_str()] {
                assert!(!is_plausible(call), "{call} should be rejected");
            }
        }
    }

    /// Real calls contain the listed conventions as substrings; only an
    /// exact match is rejected.
    #[test]
    fn non_callsign_check_is_exact_match_only() {
        for call in [
            "DJ5NN", "W5NN", "5NNHR", "UR5NN", "OM2AGN", "VK4QRZ", "KN4ABC",
        ] {
            assert!(is_plausible(call), "{call} should be plausible");
        }
    }

    #[test]
    fn no_listed_token_is_a_real_master_scp_call() {
        for line in crate::MASTER_SCP.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                continue;
            }
            let base = line.split_once('/').map_or(line, |(b, _)| b);
            assert!(
                !NON_CALLSIGN_TOKENS
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(base)),
                "master.scp lists {line}, whose base call is a listed convention"
            );
        }
    }
}
