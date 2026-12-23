//! MAN-607 (experimental): recover callsigns from words the decoder split or
//! fused at the wrong gaps.
//!
//! Hand-sent and bug-keyed CW spaces irregularly: on the 2026-12-16 40 m
//! recording NZ0T's character gaps were 3.95 +- 1.02 dits and his word gaps
//! 8.61 +- 2.03, so one fixed word-gap rule both split (`NZ 0 T`) and fused
//! (`CQDENZ0T`) his call. These pure functions decide, from the text alone,
//! how a completed word or a short run of words should be re-segmented. The
//! `Validator` applies them as words complete, before any role latches.
//! MAN-638: `split_trailer` also splits a `K` or `E` fused onto a US 1x1
//! special-event call (`W2TK`), and runs whatever the `resegment` profile.
//! MAN-644: `split_signoff` splits a sign-off run fused into one word
//! (`ES73DE` -> `ES` `73` `DE`) and `split_cq_trailer` a `CQ` fused onto a
//! call (`K5XXCQ` -> `K5XX` `CQ`), both under `resegment` only.
//! MAN-712: `split_contest_name` splits CQ off a call and a name off TEST
//! or CQ under `[spot] contest_names` in every profile.
//!
//! Both directions only ever produce a call the caller's `ok_call` accepts
//! (plausible, allocated, not blocklisted), and never consume an exchange
//! keyword (`K`, `DE`, `5NN`, `TU`, ...), so plain text such as
//! `QTH IS SHELL KNOB MO` yields nothing.

use std::ops::Range;

use crate::context::{CONTEST_NAMES, FUSED_FILLER};
use crate::exchange::{self, TokClass};

/// Find two identical calls directly after a DE token. The midpoint can be
/// inside a completed word, but the second copy must end at a word boundary.
pub(crate) fn exact_pair_len(words: &[&str], ok_call: impl Fn(&str) -> bool) -> Option<usize> {
    if words.is_empty() || words.len() > 12 || words.iter().any(|w| !joinable(w)) {
        return None;
    }
    let payload: String = words.concat();
    let n = payload.len();
    if !(8..=12).contains(&n) || !n.is_multiple_of(2) {
        return None;
    }
    let half = n / 2;
    if payload[..half] != payload[half..] || !ok_call(&payload[..half]) {
        return None;
    }
    let mut boundary = 0;
    let changed = words.iter().take(words.len() - 1).any(|w| {
        boundary += w.len();
        boundary != half
    });
    changed.then_some(half)
}

#[cfg(test)]
mod exact_pair_tests {
    use super::exact_pair_len;

    #[test]
    fn exact_pair_requires_unique_framed_match() {
        let plausible = |c: &str| c == "WA0GTR" || c == "N1BBR";
        assert_eq!(
            exact_pair_len(
                &["W", "A", "0", "G", "T", "R", "W", "A", "0", "GT", "R"],
                plausible
            ),
            Some(6)
        );
        assert_eq!(exact_pair_len(&["N1BB", "RN1BB", "R"], plausible), Some(5));
        assert_eq!(exact_pair_len(&["WA0GTR", "WA0GTR"], plausible), None);
        assert_eq!(exact_pair_len(&["WA0GTR", "WA0GTS"], plausible), None);
        assert_eq!(exact_pair_len(&["KX2", "P"], plausible), None);
    }
}

/// The most fragments `join_len` will glue into one call.
pub const MAX_JOIN: usize = 5;

/// Whether `w` may be one piece of a split call: a call-shaped or
/// unclassified word, a bare digit run, or a lone `T`; never a keyword,
/// report, Q-code or correction, and at most 6 characters.
fn joinable(w: &str) -> bool {
    !w.is_empty()
        && w.len() <= 6
        && w.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && matches!(
            exchange::tok_class(w),
            TokClass::Call | TokClass::Other | TokClass::Serial | TokClass::T
        )
}

/// How many trailing words of `frags` (oldest first) should be joined into
/// one call, if any: the longest run of 2..=`MAX_JOIN` joinable fragments
/// whose concatenation `ok_call` accepts, none of which after the first is
/// an accepted call on its own. When the fragments before the
/// last already make an accepted call on their own, the last must be one
/// unclassified letter and `known` (the reference list) must hold the
/// joined call but not the head: `K4EW G` becomes `K4EWG`, while `K5ARH T`
/// (a power-step beacon), `W1AW 5` and `HD2A EE` stay apart.
pub fn join_len(
    frags: &[&str],
    ok_call: impl Fn(&str) -> bool,
    known: impl Fn(&str) -> bool,
) -> Option<usize> {
    let n = frags.len();
    for k in (2..=MAX_JOIN.min(n)).rev() {
        let tail = &frags[n - k..];
        if !tail.iter().all(|f| joinable(f)) {
            continue;
        }
        // `E`, `I` and `T` are the decoder's commonest noise, and runs of
        // them assemble into plausible junk (`E T EE 5 EQ` reads as an
        // Ethiopian call). Only a single trailing one may join (`NZ0 T`).
        let noise = |f: &str| f.bytes().all(|b| matches!(b, b'E' | b'I' | b'T'));
        if tail[..k - 1].iter().any(|f| noise(f)) || (noise(tail[k - 1]) && tail[k - 1].len() > 1) {
            continue;
        }
        // A split call opens with a prefix fragment that has a letter
        // (`NZ`, `W`, `K4EW`), never a bare digit run, and spells at
        // least 4 characters.
        if !tail[0].bytes().any(|b| b.is_ascii_uppercase())
            || tail.iter().map(|f| f.len()).sum::<usize>() < 4
        {
            continue;
        }
        // A fragment after the first that is already a call on its own is
        // that call, not part of a longer one (`WAW W1AW`).
        if tail[1..].iter().any(|f| ok_call(f)) {
            continue;
        }
        let joined: String = tail.concat();
        if !ok_call(&joined) {
            continue;
        }
        // Extending a complete call is the riskiest join (`HD2A EE`,
        // `WQ5L W`): only by one unclassified letter, and only when the
        // reference list knows the result and not the head (`K4EW G`).
        let head: String = tail[..k - 1].concat();
        if ok_call(&head) {
            let last = tail[k - 1];
            if last.len() != 1
                || exchange::tok_class(last) != TokClass::Other
                || !known(&joined)
                || known(&head)
            {
                continue;
            }
        }
        return Some(k);
    }
    None
}

/// Split a word the decoder fused across a word gap into its pieces, as
/// MAN-712: split CQ fused onto a call, or a prefix contest name fused
/// onto TEST/CQ. Known whole calls are preserved (including CQ9A).
pub fn split_contest_name(
    word: &str,
    ok_call: impl Fn(&str) -> bool,
    keep_whole: impl Fn(&str) -> bool,
) -> Option<Vec<Range<usize>>> {
    if !word.is_ascii() || keep_whole(word) {
        return None;
    }
    let mut at = 0;
    let mut pieces = Vec::new();
    while word[at..].starts_with("CQ") && word.len() > at + 2 {
        pieces.push(at..at + 2);
        at += 2;
    }
    let rest = &word[at..];
    // A `DE` before a non-digit, or a `FUSED_FILLER` before a letter, is a
    // fused prefix (`CQDENZ0T`), not the start of a call: `split_fused`
    // strips it, so leave the word for it rather than read `DENZ0T`.
    let fused_de =
        rest.starts_with("DE") && rest.as_bytes().get(2).is_none_or(|b| !b.is_ascii_digit());
    let fused_filler = FUSED_FILLER.iter().any(|f| {
        rest.starts_with(*f)
            && rest
                .as_bytes()
                .get(f.len())
                .is_none_or(u8::is_ascii_uppercase)
    });
    if !pieces.is_empty() && !fused_de && !fused_filler && ok_call(rest) {
        let bytes = rest.as_bytes();
        if bytes[0].is_ascii_uppercase()
            || (bytes[0].is_ascii_digit() && bytes[1..].iter().any(u8::is_ascii_digit))
        {
            pieces.push(at..word.len());
            return Some(pieces);
        }
    }
    if let Some(name) = CONTEST_NAMES.iter().find(|name| rest.starts_with(**name)) {
        let suffix = &rest[name.len()..];
        if suffix == "TEST" || suffix == "CQ" {
            pieces.push(at..at + name.len());
            pieces.push(at + name.len()..word.len());
            return Some(pieces);
        }
    }
    None
}

/// byte ranges of `word`: leading `CQ`s, an optional activity or contest
/// filler of `context::FUSED_FILLER` (`CWT`, `POTA`, `TEST`, ...) followed
/// by a letter or the end, and an optional `DE`, then the rest.
/// `None` leaves the word as it is. The word must not be a keyword; a word
/// that is already an accepted call splits only into one; at least one
/// prefix must be stripped; and
/// the rest must be empty (`CQDE`), an accepted call (`CQDEWB5NHH`), a
/// short fragment with a digit (`CQDENZ0`, finished later by a join), or a
/// single unclassified letter (`DEW` before `B 5 NH`).
pub fn split_fused(word: &str, ok_call: impl Fn(&str) -> bool) -> Option<Vec<Range<usize>>> {
    if !word.is_ascii() {
        return None;
    }
    if !matches!(exchange::tok_class(word), TokClass::Call | TokClass::Other) {
        return None;
    }
    // A prefix strips only before a letter or the end: `CQ` plus a digit is
    // a Portuguese call and `DE` plus a digit a German one, but no call
    // starts with `CQ` or `DE` followed by a letter.
    let strips = |at: usize, p: &str| {
        word[at..].starts_with(p)
            && word[at + 2..]
                .bytes()
                .next()
                .is_none_or(|b| !b.is_ascii_digit())
    };
    let mut pieces = Vec::new();
    let mut at = 0;
    while strips(at, "CQ") {
        pieces.push(at..at + 2);
        at += 2;
    }
    // A filler of three or more letters strips only before a letter or the
    // end: no call has four letters before its digit (`CWTN3QE`).
    if let Some(f) = FUSED_FILLER.iter().find(|f| {
        word[at..].starts_with(**f)
            && word[at + f.len()..]
                .bytes()
                .next()
                .is_none_or(|b| b.is_ascii_uppercase())
    }) {
        pieces.push(at..at + f.len());
        at += f.len();
    }
    if strips(at, "DE") {
        pieces.push(at..at + 2);
        at += 2;
    }
    if pieces.is_empty() {
        return None;
    }
    let rest = &word[at..];
    // A word that already reads as a call (`DEN8OO`) is split only into a
    // call (`N8OO`).
    if ok_call(word) && !ok_call(rest) {
        return None;
    }
    let keep = rest.is_empty()
        || ok_call(rest)
        || (rest.len() <= 4 && rest.bytes().any(|b| b.is_ascii_digit()) && joinable(rest))
        || (rest.len() == 1 && exchange::tok_class(rest) == TokClass::Other);
    if !keep {
        return None;
    }
    if !rest.is_empty() {
        pieces.push(at..word.len());
    }
    Some(pieces)
}

/// MAN-638: trailers a sender keys right after a 1x1 special-event call
/// that a tight gap fuses onto it: the go-ahead `K`, and a dit `E`.
const ONE_BY_ONE_TRAILERS: [&str; 2] = ["K", "E"];

/// MAN-638: split a `K` or `E` the decoder fused onto a US 1x1 call
/// (`W2TK` -> `W2T` `K`). Only a 4-character word whose first three are a
/// US 1x1 shape (`K`, `N` or `W`, a digit, a letter) that `ok_call`
/// accepts, and only when `known` does not hold the whole word: MASTER.SCP
/// lists 121 `<1x1>K` and 103 `<1x1>E` calls (`K0IK`), which stay whole.
/// `<1x1>EE` is not split: it is a 1x3 call shape (`K5AEE`).
pub fn split_trailer(
    word: &str,
    ok_call: impl Fn(&str) -> bool,
    known: impl Fn(&str) -> bool,
) -> Option<Vec<Range<usize>>> {
    let b = word.as_bytes();
    if b.len() != 4
        || !word.is_ascii()
        || !matches!(b[0], b'K' | b'N' | b'W')
        || !b[1].is_ascii_digit()
        || !b[2].is_ascii_uppercase()
        || !ONE_BY_ONE_TRAILERS.contains(&&word[3..])
        || known(word)
        || !ok_call(&word[..3])
    {
        return None;
    }
    Some(vec![0..3, 3..4])
}

/// MAN-644: the pieces a sign-off run is made of. No piece is a prefix of
/// another, so a left-to-right parse is unique.
const SIGN_OFF_PIECES: [&str; 7] = ["TU", "TNX", "ES", "73", "72", "GL", "DE"];

/// MAN-644: split a word that fuses a sign-off run ending in `DE`
/// (`ES73DE`, `73DE`, `TNXES73DE`) into its pieces. `ES73DE` is a
/// plausible, allocated Estonian call, so `decompose` keeps it whole; a
/// sign-off run that ends in `DE` is a sign-off, not a call. `None` unless
/// the whole word parses into two or more `SIGN_OFF_PIECES`, the last is
/// `DE`, and `keep_whole` (MASTER.SCP or the allowlist) does not hold the
/// word.
pub fn split_signoff(word: &str, keep_whole: impl Fn(&str) -> bool) -> Option<Vec<Range<usize>>> {
    if !word.is_ascii() || !word.ends_with("DE") {
        return None;
    }
    let mut pieces = Vec::new();
    let mut at = 0;
    while at < word.len() {
        let p = SIGN_OFF_PIECES
            .iter()
            .find(|p| word[at..].starts_with(**p))?;
        pieces.push(at..at + p.len());
        at += p.len();
    }
    if pieces.len() < 2 || keep_whole(word) {
        return None;
    }
    Some(pieces)
}

/// MAN-644: split a `CQ` fused onto the end of a call (`K5XXCQ` ->
/// `K5XX` `CQ`, from `TU K5XX CQ` sent tight). Only an ASCII word of 5 or
/// more characters ending in `CQ` whose letters after its last digit
/// number four or more (the call's suffix plus `CQ`: US and most other
/// calls have at most three suffix letters, so `K5ACQ`, `W2TCQ` and
/// `OH2BCQ` stay whole), when `ok_call` accepts the head and `keep_whole`
/// does not hold the word.
pub fn split_cq_trailer(
    word: &str,
    ok_call: impl Fn(&str) -> bool,
    keep_whole: impl Fn(&str) -> bool,
) -> Option<Vec<Range<usize>>> {
    let n = word.len();
    if !word.is_ascii() || n < 5 || !word.ends_with("CQ") {
        return None;
    }
    let last_digit = word.bytes().rposition(|b| b.is_ascii_digit())?;
    let tail = &word.as_bytes()[last_digit + 1..];
    if tail.len() < 4 || !tail.iter().all(u8::is_ascii_alphabetic) {
        return None;
    }
    if keep_whole(word) || !ok_call(&word[..n - 2]) {
        return None;
    }
    Some(vec![0..n - 2, n - 2..n])
}

/// Words a fused contest or QSO exchange is made of (`decompose`).
const KEYWORDS: [&str; 15] = [
    "CQ", "DE", "TU", "TEST", "CONTEST", "WPX", "WW", "DX", "QRZ", "5NN", "TNX", "UP", "K", "R",
    "73",
];

/// Keywords that are also the start of a call when a digit follows them
/// (`CQ7`, `DE1`, `TU2`): they split only before a letter or the end.
const DIGIT_PREFIXED: [&str; 3] = ["CQ", "DE", "TU"];

/// MAN-607: split a word that fuses a whole exchange (`IO0AIO0ATEST`,
/// `TUEI7M`, `S59LS59LTEST`, `5NN14TUEF6T`) into keywords, accepted calls
/// and, right after `5NN`, a 1-4 digit serial: the decomposition with the
/// most calls `known` holds, then the fewest pieces. `None` when there is
/// none, it has no call, or two different decompositions tie. Two
/// different calls may sit side by side only when both are `known`; a word
/// that is already an accepted call splits only into a call `known` holds
/// and it does not.
pub fn decompose(
    word: &str,
    ok_call: impl Fn(&str) -> bool,
    known: impl Fn(&str) -> bool,
) -> Option<Vec<Range<usize>>> {
    let n = word.len();
    if n < 5
        || !word
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'/')
    {
        return None;
    }
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum Kind {
        Key,
        Serial,
        Call,
    }
    // A state is the last piece: (its start, its end, its kind). Whether a
    // call may follow depends on that piece, so it is part of the state.
    type State = (usize, usize, Kind);
    #[derive(Clone)]
    struct Cell {
        cost: (i32, usize), // (-known calls, pieces)
        ways: u32,
        prev: Option<State>,
    }
    let mut cells: std::collections::HashMap<State, Cell> = std::collections::HashMap::new();
    let mut frontier: Vec<Vec<State>> = vec![Vec::new(); n + 1];
    let relax = |cells: &mut std::collections::HashMap<State, Cell>,
                 frontier: &mut Vec<Vec<State>>,
                 from: Option<&State>,
                 to: State| {
        let (base, ways) = match from {
            None => ((0, 0), 1),
            Some(f) => {
                let c = &cells[f];
                (c.cost, c.ways)
            }
        };
        let k = i32::from(to.2 == Kind::Call && known(&word[to.0..to.1]));
        let cost = (base.0 - k, base.1 + 1);
        match cells.get_mut(&to) {
            Some(c) if c.cost < cost => {}
            Some(c) if c.cost == cost => c.ways += ways,
            Some(c) => {
                *c = Cell {
                    cost,
                    ways,
                    prev: from.copied(),
                }
            }
            None => {
                cells.insert(
                    to,
                    Cell {
                        cost,
                        ways,
                        prev: from.copied(),
                    },
                );
                frontier[to.1].push(to);
            }
        }
    };
    for i in 0..n {
        let froms: Vec<Option<State>> = if i == 0 {
            vec![None]
        } else {
            frontier[i].iter().copied().map(Some).collect()
        };
        for from in froms {
            let (last_kind, last_text) = match from {
                None => (None, None),
                Some((p, q, k)) => (Some(k), Some(&word[p..q])),
            };
            for kw in KEYWORDS {
                if word[i..].starts_with(kw) {
                    let j = i + kw.len();
                    let digit_next = word[j..].bytes().next().is_some_and(|b| b.is_ascii_digit());
                    if !(DIGIT_PREFIXED.contains(&kw) && digit_next) {
                        relax(&mut cells, &mut frontier, from.as_ref(), (i, j, Kind::Key));
                    }
                }
            }
            if last_text == Some("5NN") {
                for len in 1..=4 {
                    let j = i + len;
                    if j <= n && word[i..j].bytes().all(|b| b.is_ascii_digit()) {
                        relax(
                            &mut cells,
                            &mut frontier,
                            from.as_ref(),
                            (i, j, Kind::Serial),
                        );
                    }
                }
            }
            for len in 3..=10 {
                let j = i + len;
                if j > n {
                    break;
                }
                let text = &word[i..j];
                // Leaving the word whole is not a decomposition; the rule for a
                // word that is already a call decides that case below.
                if (i == 0 && j == n) || !ok_call(text) {
                    continue;
                }
                // No call starts with `CQ`, `DE` or `TU` and then a letter.
                if DIGIT_PREFIXED.iter().any(|p| {
                    text.starts_with(p)
                        && text.as_bytes().get(2).is_some_and(|b| !b.is_ascii_digit())
                }) {
                    continue;
                }
                if last_kind == Some(Kind::Call) {
                    let prev = last_text.unwrap_or("");
                    if prev != text && !(known(prev) && known(text)) {
                        continue;
                    }
                }
                relax(&mut cells, &mut frontier, from.as_ref(), (i, j, Kind::Call));
            }
        }
    }
    // The best end state; a tie between different end states is ambiguous.
    let ends: Vec<&State> = frontier[n].iter().collect();
    let best_cost = ends.iter().map(|s| cells[*s].cost).min()?;
    let winners: Vec<&State> = ends
        .into_iter()
        .filter(|s| cells[*s].cost == best_cost)
        .collect();
    if winners.len() != 1 || cells[winners[0]].ways != 1 || best_cost.1 < 2 {
        return None;
    }
    let mut pieces = Vec::new();
    let mut kinds = Vec::new();
    let mut at = Some(*winners[0]);
    while let Some(st) = at {
        pieces.push(st.0..st.1);
        kinds.push(st.2);
        at = cells[&st].prev;
    }
    pieces.reverse();
    kinds.reverse();
    // Keywords alone (`CQTEST`) are a decomposition too; otherwise it needs
    // a call.
    let calls: Vec<&str> = pieces
        .iter()
        .zip(&kinds)
        .filter(|(_, k)| **k == Kind::Call)
        .map(|(r, _)| &word[r.clone()])
        .collect();
    if calls.is_empty() && kinds.iter().any(|k| *k != Kind::Key) {
        return None;
    }
    // One call sent twice (`OT2AOT2A`) is its own evidence.
    let doubled = calls.len() >= 2 && calls.iter().all(|c| *c == calls[0]);
    if ok_call(word) && !doubled {
        let strong = pieces
            .iter()
            .zip(&kinds)
            .any(|(r, k)| *k == Kind::Call && known(&word[r.clone()]));
        if !strong || known(word) {
            return None;
        }
    }
    Some(pieces)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grammar;

    fn ok(c: &str) -> bool {
        grammar::is_plausible(c)
    }

    /// A stand-in reference list.
    fn known(c: &str) -> bool {
        matches!(c, "K4EWG" | "VE3KF" | "WQ5L" | "NZ0T")
    }

    fn join(frags: &[&str]) -> Option<usize> {
        join_len(frags, ok, known)
    }

    fn split(w: &str) -> Option<Vec<&str>> {
        split_fused(w, ok).map(|v| v.into_iter().map(|r| &w[r]).collect())
    }

    fn trailer(w: &str) -> Option<Vec<&str>> {
        split_trailer(w, ok, |c: &str| c == "K0IK").map(|v| v.into_iter().map(|r| &w[r]).collect())
    }

    fn signoff(w: &str) -> Option<Vec<&str>> {
        split_signoff(w, |c: &str| c == "TU73DE").map(|v| v.into_iter().map(|r| &w[r]).collect())
    }

    fn cq_trailer(w: &str) -> Option<Vec<&str>> {
        split_cq_trailer(w, ok, |c: &str| c == "K5ABCQ")
            .map(|v| v.into_iter().map(|r| &w[r]).collect())
    }

    #[test]
    fn split_signoff_splits_only_whole_signoff_runs_ending_in_de() {
        assert_eq!(signoff("ES73DE"), Some(vec!["ES", "73", "DE"]));
        assert_eq!(signoff("73DE"), Some(vec!["73", "DE"]));
        assert_eq!(signoff("TNXES73DE"), Some(vec!["TNX", "ES", "73", "DE"]));
        assert_eq!(signoff("GL72DE"), Some(vec!["GL", "72", "DE"]));
        // `1` is no sign-off piece.
        assert_eq!(signoff("ES1DE"), None);
        // One piece is no run.
        assert_eq!(signoff("DE"), None);
        // A call before `DE` is `split_fused`'s and `decompose`'s.
        assert_eq!(signoff("K5XXDE"), None);
        // The run must end in `DE`.
        assert_eq!(signoff("ES73"), None);
        assert_eq!(signoff("TU73"), None);
        // A word `keep_whole` holds stays whole.
        assert_eq!(signoff("TU73DE"), None);
        assert_eq!(signoff(""), None);
    }

    #[test]
    fn split_cq_trailer_needs_a_four_letter_suffix_and_an_unlisted_word() {
        assert_eq!(cq_trailer("K5XXCQ"), Some(vec!["K5XX", "CQ"]));
        assert_eq!(cq_trailer("W1ABCCQ"), Some(vec!["W1ABC", "CQ"]));
        // Three letters or fewer after the digit: a call's own suffix.
        assert_eq!(cq_trailer("K5ACQ"), None);
        assert_eq!(cq_trailer("W2TCQ"), None);
        assert_eq!(cq_trailer("OH2BCQ"), None);
        assert_eq!(cq_trailer("DL1CQ"), None);
        assert_eq!(cq_trailer("W1CQ"), None);
        // A word `keep_whole` holds stays whole.
        assert_eq!(cq_trailer("K5ABCQ"), None);
        // The head must be an accepted call.
        assert_eq!(cq_trailer("TESTCQ"), None);
        assert_eq!(cq_trailer("K5XX"), None);
    }

    #[test]
    fn split_trailer_splits_only_unlisted_one_by_one_plus_k_or_e() {
        assert_eq!(trailer("W2TK"), Some(vec!["W2T", "K"]));
        assert_eq!(trailer("W2TE"), Some(vec!["W2T", "E"]));
        assert_eq!(trailer("N5AK"), Some(vec!["N5A", "K"]));
        // D4 (accepted risk): an unlisted real 1x2 call ending in `E` or `K`
        // (the RBN skimmer node N1AE) splits to its 1x1 head.
        assert_eq!(trailer("N1AE"), Some(vec!["N1A", "E"]));
        // A listed `<1x1>K` call stays whole.
        assert_eq!(trailer("K0IK"), None);
        // `<1x1>EE` is a 1x3 call shape; longer calls and non-US shapes
        // are not 1x1s.
        assert_eq!(trailer("K5AEE"), None);
        assert_eq!(trailer("W2TEE"), None);
        assert_eq!(trailer("W1AWK"), None);
        assert_eq!(trailer("G3XK"), None);
        assert_eq!(trailer("W2T"), None);
        assert_eq!(trailer("W2TR"), None);
        // The head must be a call `ok_call` accepts.
        assert_eq!(
            split_trailer("W2TK", |c: &str| c != "W2T", |_: &str| false),
            None
        );
        // Non-ASCII text never splits.
        assert_eq!(trailer("W2É"), None);
    }

    #[test]
    fn fused_frames_split_off_an_accepted_call() {
        assert_eq!(
            split("CQCQDEWB5NHH"),
            Some(vec!["CQ", "CQ", "DE", "WB5NHH"])
        );
        assert_eq!(split("CQDEWB5NHH"), Some(vec!["CQ", "DE", "WB5NHH"]));
        assert_eq!(split("DEN8OO"), Some(vec!["DE", "N8OO"]));
        assert_eq!(split("CQDE"), Some(vec!["CQ", "DE"]));
    }

    #[test]
    fn fused_activity_fillers_split_off_an_accepted_call() {
        assert_eq!(split("CWTN3QE"), Some(vec!["CWT", "N3QE"]));
        assert_eq!(split("CQCWTK3JT"), Some(vec!["CQ", "CWT", "K3JT"]));
        assert_eq!(
            split("CQPOTADEW1AW"),
            Some(vec!["CQ", "POTA", "DE", "W1AW"])
        );
        assert_eq!(split("POTAW1AW"), Some(vec!["POTA", "W1AW"]));
        assert_eq!(split("TESTW1AW"), Some(vec!["TEST", "W1AW"]));
        assert_eq!(split("CQSKCC"), Some(vec!["CQ", "SKCC"]));
    }

    #[test]
    fn a_filler_before_a_digit_or_inside_a_word_does_not_split() {
        // `SST` then a digit would cut the word mid-call; `POTATO` has no
        // accepted remainder. A lone trailing letter splits off for a later
        // join, as `DEW` does.
        assert_eq!(split("SST1A"), None);
        assert_eq!(split("CWT"), None);
        assert_eq!(split("POTATO"), None);
        assert_eq!(split("CWTS"), Some(vec!["CWT", "S"]));
    }

    #[test]
    fn fused_frames_split_off_a_fragment_a_later_join_finishes() {
        assert_eq!(split("CQDENZ0"), Some(vec!["CQ", "DE", "NZ0"]));
        assert_eq!(split("DEW"), Some(vec!["DE", "W"]));
    }

    #[test]
    fn ordinary_words_are_not_split() {
        assert_eq!(split("DEMO"), None);
        assert_eq!(split("DEAR"), None);
        assert_eq!(split("QTH"), None);
        assert_eq!(split("N8OO"), None);
        assert_eq!(split("CQ"), None);
        assert_eq!(split("DE"), None);
    }

    #[test]
    fn split_calls_are_joined() {
        assert_eq!(join(&["DE", "NZ", "0", "T"]), Some(3));
        assert_eq!(join(&["DE", "NZ0", "T"]), Some(2));
        assert_eq!(join(&["DE", "W", "B", "5", "NH"]), Some(4));
        assert_eq!(join(&["DE", "K4EW", "G"]), Some(2));
    }

    #[test]
    fn keywords_and_complete_calls_with_markers_are_not_joined() {
        assert_eq!(join(&["K5ARH", "T"]), None);
        assert_eq!(join(&["W1AW", "5"]), None);
        assert_eq!(join(&["W1AW", "K"]), None);
        assert_eq!(join(&["DE", "W1AW"]), None);
        assert_eq!(join(&["5NN", "TU"]), None);
        assert_eq!(join(&["WAW", "W1AW"]), None);
        assert_eq!(join(&["N3", "N3NXI"]), None);
        // WPX corpus: noise after a complete call.
        assert_eq!(join(&["TEST", "HD2A", "EE"]), None);
        assert_eq!(join(&["TEST", "VE3KF", "IT"]), None);
        assert_eq!(join(&["TEST", "WQ5L", "W"]), None);
        // B2 corpus: dit noise.
        assert_eq!(join(&["E", "T", "EE", "5", "EQ"]), None);
        assert_eq!(join(&["T", "EE", "5", "EQ"]), None);
    }

    #[test]
    fn plain_text_yields_no_call() {
        for words in [
            &["QTH", "IS", "S", "H", "ELL"][..],
            &["KNOB", "MO"][..],
            &["NAME", "BILL"][..],
        ] {
            assert_eq!(join(words), None, "{words:?}");
        }
    }

    fn dec(w: &str) -> Option<Vec<&str>> {
        decompose(w, ok, |c| {
            matches!(c, "IO0A" | "EI7M" | "S59L" | "EF6T" | "K1BX")
        })
        .map(|v| v.into_iter().map(|r| &w[r]).collect())
    }

    #[test]
    fn contest_exchanges_decompose() {
        assert_eq!(dec("IO0AIO0ATEST"), Some(vec!["IO0A", "IO0A", "TEST"]));
        assert_eq!(dec("S59LS59LTEST"), Some(vec!["S59L", "S59L", "TEST"]));
        assert_eq!(dec("EI7MTEST"), Some(vec!["EI7M", "TEST"]));
        assert_eq!(dec("TUEI7M"), Some(vec!["TU", "EI7M"]));
        assert_eq!(dec("5NN14TUEF6T"), Some(vec!["5NN", "14", "TU", "EF6T"]));
        assert_eq!(
            dec("CQWWDXDEKL7NL"),
            Some(vec!["CQ", "WW", "DX", "DE", "KL7NL"])
        );
        assert_eq!(dec("CQTEST"), Some(vec!["CQ", "TEST"]));
        assert_eq!(dec("OT2AOT2A"), Some(vec!["OT2A", "OT2A"]));
    }

    #[test]
    fn ordinary_words_do_not_decompose() {
        assert_eq!(dec("TESTE"), None);
        assert_eq!(dec("SHELL"), None);
        assert_eq!(dec("KNOB"), None);
        assert_eq!(dec("EI7M"), None);
        assert_eq!(dec("CQ7ABC"), None);
    }
    #[test]
    fn split_contest_name_splits_cq_and_name_fusions() {
        let cty = crate::cty::Table::bundled();
        let scp = crate::scp::Set::bundled();
        let split = |word: &str| {
            split_contest_name(
                word,
                |c| crate::grammar::is_plausible(c) && cty.is_allocated(c),
                |c| scp.contains(c),
            )
        };
        assert_eq!(split("CQ9A3J"), Some(vec![0..2, 2..6]));
        assert_eq!(split("CQCQ9A3J"), Some(vec![0..2, 2..4, 4..8]));
        assert_eq!(split("CQ9ATEST"), Some(vec![0..2, 2..4, 4..8]));
        for (word, ranges) in [
            ("CQK1ABC", vec![0..2, 2..7]),
            ("9ATEST", vec![0..2, 2..6]),
            ("9ACQ", vec![0..2, 2..4]),
            ("OMTEST", vec![0..2, 2..6]),
        ] {
            assert_eq!(split(word), Some(ranges), "{word}");
        }
    }
    #[test]
    fn split_contest_name_keeps_real_calls_whole() {
        let cty = crate::cty::Table::bundled();
        let scp = crate::scp::Set::bundled();
        let split = |word: &str| {
            split_contest_name(
                word,
                |c| crate::grammar::is_plausible(c) && cty.is_allocated(c),
                |c| scp.contains(c),
            )
        };
        for word in [
            "CQ9A", "CQ7WWA", "CQ7A", "CQ3A", "CQ5NN", "F5CQ", "9A3SMS", "9A", "CQ", "TEST",
        ] {
            assert_eq!(split(word), None, "{word}");
        }
        assert_eq!(split_contest_name("CQ9A3J", |_| true, |_| true), None);
    }
    #[test]
    fn split_contest_name_leaves_a_fused_de_or_filler_to_split_fused() {
        let cty = crate::cty::Table::bundled();
        let scp = crate::scp::Set::bundled();
        let split = |word: &str| {
            split_contest_name(
                word,
                |c| crate::grammar::is_plausible(c) && cty.is_allocated(c),
                |c| scp.contains(c),
            )
        };
        for word in ["CQDENZ0T", "CQCQDENZ0T", "CQDEK1ABC"] {
            assert_eq!(split(word), None, "{word}");
        }
        assert_eq!(split_contest_name("CQPOTAW1AW", |_| true, |_| false), None);
        assert_eq!(
            split_contest_name("CQDE1ABC", |_| true, |_| false),
            Some(vec![0..2, 2..8])
        );
    }
}
