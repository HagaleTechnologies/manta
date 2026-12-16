//! MAN-607 (experimental): recover callsigns from words the decoder split or
//! fused at the wrong gaps.
//!
//! Hand-sent and bug-keyed CW spaces irregularly: on the 2026-12-16 40 m
//! recording NZ0T's character gaps were 3.95 +- 1.02 dits and his word gaps
//! 8.61 +- 2.03, so one fixed word-gap rule both split (`NZ 0 T`) and fused
//! (`CQDENZ0T`) his call. These pure functions decide, from the text alone,
//! how a completed word or a short run of words should be re-segmented. The
//! `Validator` applies them as words complete, before any role latches.
//!
//! Both directions only ever produce a call the caller's `ok_call` accepts
//! (plausible, allocated, not blocklisted), and never consume an exchange
//! keyword (`K`, `DE`, `5NN`, `TU`, ...), so plain text such as
//! `QTH IS SHELL KNOB MO` yields nothing.

use std::ops::Range;

use crate::exchange::{self, TokClass};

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
/// byte ranges of `word`: leading `CQ`s and an optional `DE`, then the rest.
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
}
