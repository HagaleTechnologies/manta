//! Exchange grammar: who is sending, who is called, who is mentioned
//! (MAN-201). ARCHITECTURE §6.1.
//!
//! A callsign can be copied perfectly as the station *called* and still be
//! wrong to report as the station *sending*. `interpret` reads a window of
//! decoded words and gives every callsign occurrence exactly one `Role`:
//! `self_id` (the sending station identifying itself), `addressee` (the
//! station called), `relayed_mention` (another station named inside a
//! station's own turn) or `uncertain`.
//!
//! The recognizer is a single left-to-right pass over the window's tokens,
//! with bounded lookback inside the current turn and one token of lookahead.
//! It holds no state between calls: `Validator` re-runs it over the bounded
//! word window at each boundary, as it ran `context::parse` before.
//!
//! Token classes (whole word, uppercased, first match wins): turn ends (`K`,
//! `KN`, `(` -- the decoder's `KN` --, `BK`, `AR`, `SK`), `CQ`, `TEST`, the
//! contest fillers of `context::CQ_FILLER`, `DE`, `UP`, the sign-offs of
//! `context::TEST_SIGN_OFF`, a whole-word RST (`message::is_rst_word`), a
//! serial (1 to 4 of `[0-9TN]` with a digit), a query (`?`, `AGN`, `AGN?`,
//! `RPT`), a Q-code (`Q` plus two letters, optional `?`: no callsign starts
//! with `Q`), a correction (five or more `E`, or `HH`), `V`, `T`, then a
//! call-shaped word (`[A-Z0-9/]{3,15}`, not a `grammar` convention). A run is
//! a maximal sequence of identical call words in one turn.
//!
//! Contest names (MAN-712): an opt-in exchange option treats nine
//! prefix-shaped names as fillers only inside this window; unframed
//! `CQ9A TEST` cannot identify CQ9A by itself.
//!
//! Turns. A turn ends after a turn-end word, and after a word whose
//! `ExchangeWord::ends_turn` is set (an `AR`/`SK` prosign, or a silence the
//! caller measured). No frame or mention is read across a turn end, so a
//! stale `CQ` cannot type a later, unrelated turn's call.
//!
//! Roles, first match wins, for a run `[a..=b]` (`back` is the frame reached
//! by scanning back from `a`, `fwd` the token after `b` in the same turn):
//!
//! 1. `fwd` is a correction, or `b` is `corrected`: `uncertain`.
//! 2. `fwd` is `DE`: `b` is the `addressee`; earlier members are `self_id`
//!    when `back` frames them, else `addressee` (`W1AW W1AW DE K1ABC`).
//! 3. `back` is `DE` (typed `CQ` when a `CQ`, or a non-sign-off `TEST`,
//!    leads straight into the `DE`, or `fwd` is `CQ`), a `CQ` reached through
//!    contest fillers, a non-sign-off `TEST`, or `V V V`: `self_id`. A
//!    `CQ` frames nothing for the next caller (MAN-644): when the framing run
//!    starts with `CQ` and the word before it, in the same turn, is another
//!    plausible station's `self_id` (`TU W5AU CQ K1ABC`), the run is `uncertain`
//!    (basis `NextCaller`). Rule 3b: `fwd` is `TEST` (`TU K1ABC TEST`):
//!    `self_id`, spot type `Cq` (MAN-607). Rule 3c: `back` is a sign-off
//!    and `fwd` is `CQ` (`TU <call> CQ`): `self_id`, spot type `Cq`, the
//!    running station's ID before its next CQ (MAN-644).
//! 4. `back` is a sign-off `TEST` (`TU TEST <call>`): `uncertain`, the next
//!    caller or a CQer (MAN-104).
//! 5. `fwd` is `UP`: `self_id`, spot type `De`.
//! 6. `fwd` is a report, serial or query: `addressee` (`<call> 5NN`).
//! 7. `back` is a sign-off (`TU <call>`): `self_id` with no spot type.
//! 8. Otherwise `relayed_mention` when an earlier occurrence in the same turn
//!    is the `self_id` of a different, plausible call, else `uncertain`.
//!    8b (MAN-644), a pile-up caller's `<A> <B>`: the run of `B` is
//!    `self_id`, spot type `De`, when it ends the turn (or is the window's
//!    unsettled tail), the word before it in the same turn is an
//!    uncorrected, plausible call `A` at least two edits from `B`, and the
//!    run of `A` starts right after a real turn end inside the window (the
//!    window's first word never counts: nothing before it is known).
//!    MAN-490's one exception, read only by `interpret_with_damage`: a
//!    plausible, undamaged run directly after one damaged copy of itself
//!    takes that copy's `CQ`/`DE` frame as a `self_id`, when no other
//!    station's self-ID makes it a mention (see "Damaged copies" below).
//!
//! Damaged copies (MAN-490). The caller may say that a word carried one
//! `AR`/`SK` glyph *inside* it, between two characters, and that the word
//! with the glyph stripped is call-shaped but not a plausible call
//! (`N<SK>NXI` read as `NNXI`): the decoder garbled one character, so the
//! glyph neither ends the turn nor is part of the call. The run right after it inherits its frame
//! only when removing the run's one character at the glyph's position gives
//! the damaged spelling exactly, that character is a letter or digit, the
//! damaged word is not `corrected`, and the damaged word's own back-scan
//! reaches a `DE` or a `CQ` (through fillers) with no correction skipped and
//! no turn end crossed. One damaged word, one glyph, one character: edit
//! distance, dictionaries and every other damage shape stay rule 8 losses.
//!
//! A run is settled once a word follows it, its last word ends a turn, or
//! the caller says the window is complete. Every rule reads only the words
//! before the run, the run and the one token after it, so a settled role
//! never changes as words are appended (MAN-201).

use crate::context::{SpotType, CQ_FILLER, TEST_SIGN_OFF};
use crate::{grammar, message};
use std::ops::Range;

/// What a callsign occurrence is to the transmission it was heard in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The sending station identifying itself (`DE <call>`, `CQ <call>`).
    SelfId,
    /// The station being called (`<call> DE <other>`, `<call> 5NN`).
    Addressee,
    /// Another station named inside a station's own turn (`DE K1ABC OP
    /// <call>`).
    RelayedMention,
    /// No rule decides it (`<call> T`, a bare call, a corrected call).
    Uncertain,
}

impl Role {
    /// The snake-case label the ticket and decision record use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SelfId => "self_id",
            Self::Addressee => "addressee",
            Self::RelayedMention => "relayed_mention",
            Self::Uncertain => "uncertain",
        }
    }
}

/// The exchange form a `self_id` occurrence was heard in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame {
    Cq,
    De,
    Up,
    Beacon,
    /// `TU <call>`: a self-ID with no spot form.
    SignOff,
}

impl Frame {
    /// The spot type this frame spots as, if any.
    pub fn spot_type(self) -> Option<SpotType> {
        match self {
            Self::Cq => Some(SpotType::Cq),
            Self::De | Self::Up => Some(SpotType::De),
            Self::Beacon => Some(SpotType::Beacon),
            Self::SignOff => None,
        }
    }
}

/// Which rule decided an occurrence's role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    AfterDe,
    AfterCq,
    AfterTest,
    /// MAN-607 (experimental): `<call> TEST`, a running station's ID.
    BeforeTest,
    BeaconPreamble,
    BeforeUp,
    AfterSignOff,
    BeforeDe,
    BeforeReport,
    BeforeQuery,
    TestSignOff,
    Corrected,
    MentionInTurn,
    NoFrame,
    /// MAN-644: `TU <call> CQ`, a running station's ID before its CQ.
    BeforeCq,
    /// MAN-644: a pile-up caller's `<A> <B>`, B identifying itself to A.
    AfterAddressee,
    /// MAN-644: a call after another station's trailing `CQ`, the next
    /// caller rather than a CQer.
    NextCaller,
}

/// One decoded word as the grammar sees it.
#[derive(Debug, Clone, Copy)]
pub struct ExchangeWord<'a> {
    pub text: &'a str,
    /// A turn ends after this word (an `AR`/`SK` prosign glyph, or a silence
    /// the caller measured).
    pub ends_turn: bool,
    /// An `<ERR>` prosign arrived right after this word.
    pub corrected: bool,
}

/// One callsign occurrence and its role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    /// Index into the input slice.
    pub index: usize,
    /// The word, uppercased.
    pub call: String,
    pub role: Role,
    /// `Some` only for `Role::SelfId`.
    pub frame: Option<Frame>,
    pub basis: Basis,
    /// False while a later word could still change the role.
    pub settled: bool,
    /// Word indices that decided the role and frame: the framing words, the
    /// call run, and the token after it when that token decided.
    pub span: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    TurnEnd,
    Cq,
    Test,
    Filler,
    De,
    Up,
    SignOff,
    Report,
    Serial,
    Query,
    QCode,
    Correction,
    V,
    T,
    Call,
    Other,
}

/// MAN-644: true if `word` is a word the exchange grammar reads as a
/// framing or exchange keyword (`CQ`, `DE`, `UP`, a contest filler, a
/// sign-off, a turn end, a report, a query, a Q-code), never as part of a
/// call, so `grammar::is_prefixed` refuses it as a DXCC prefix
/// (`DE/K1ABC`). An unclassified word or a cut-number serial is not a
/// keyword: `9H`, `MD` and `5N` are DXCC prefixes.
pub(crate) fn is_keyword(word: &str) -> bool {
    !matches!(classify(word), Tok::Call | Tok::Other | Tok::Serial)
}

fn classify(word: &str) -> Tok {
    let w = word.to_ascii_uppercase();
    let w = w.as_str();
    if matches!(w, "K" | "KN" | "(" | "BK" | "AR" | "SK") {
        return Tok::TurnEnd;
    }
    match w {
        "CQ" => return Tok::Cq,
        "TEST" => return Tok::Test,
        "DE" => return Tok::De,
        "UP" => return Tok::Up,
        "V" => return Tok::V,
        "T" => return Tok::T,
        "?" | "AGN" | "AGN?" | "RPT" => return Tok::Query,
        "HH" => return Tok::Correction,
        _ => {}
    }
    if CQ_FILLER.split('|').any(|f| f == w) {
        return Tok::Filler;
    }
    if TEST_SIGN_OFF.contains(&w) {
        return Tok::SignOff;
    }
    if message::is_rst_word(w) {
        return Tok::Report;
    }
    // A cut-number serial (`T` = 0, `N` = 9), unless it reads as a call:
    // `N6NT`, `N5TT` and `N4NT` are made only of digits, `T` and `N`, and
    // were never candidates while this test came first (2026-12-16 20 m:
    // CWT runner N6NT, RBN's most-spotted call in the hour, never spotted).
    if (1..=4).contains(&w.len())
        && w.bytes()
            .all(|b| b.is_ascii_digit() || b == b'T' || b == b'N')
        && w.bytes().any(|b| b.is_ascii_digit())
        && !grammar::is_plausible(w)
    {
        return Tok::Serial;
    }
    if is_q_code(w) {
        return Tok::QCode;
    }
    if w.len() >= 5 && w.bytes().all(|b| b == b'E') {
        return Tok::Correction;
    }
    if (3..=15).contains(&w.len())
        && w.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'/')
        && !grammar::is_convention(w)
    {
        return Tok::Call;
    }
    Tok::Other
}

/// MAN-607: the coarse class of one word, for re-segmentation. `Keyword`
/// covers every class the exchange grammar gives meaning to (turn ends,
/// `CQ`, `DE`, reports, Q-codes, corrections and the rest).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokClass {
    /// A call-shaped word.
    Call,
    /// A word no rule classifies.
    Other,
    /// 1 to 4 of `[0-9TN]` with a digit.
    Serial,
    /// A lone `T`.
    T,
    /// Any other class.
    Keyword,
}

/// MAN-607: `word`'s coarse class (see [`TokClass`]).
pub fn tok_class(word: &str) -> TokClass {
    match classify(word) {
        Tok::Call => TokClass::Call,
        Tok::Other => TokClass::Other,
        Tok::Serial => TokClass::Serial,
        Tok::T => TokClass::T,
        _ => TokClass::Keyword,
    }
}

/// MAN-490: whether `word` reads as a call-shaped word and no keyword,
/// report, serial, Q-code or correction: the only kind of word whose
/// embedded `AR`/`SK` glyph the `Validator` may keep as damage. A stripped
/// `DE`, `CQ` or `5NN` keeps its glyph's turn end.
pub(crate) fn is_call_shaped(word: &str) -> bool {
    classify(word) == Tok::Call
}

/// `QRZ`, `QRZ?`, `QRL?`, `QSY`: ITU reserves the Q-series for codes, so no
/// callsign starts with `Q`.
fn is_q_code(w: &str) -> bool {
    let body = w.strip_suffix('?').unwrap_or(w);
    body.len() == 3 && body.bytes().all(|b| b.is_ascii_uppercase()) && body.starts_with('Q')
}

/// The frame found by scanning back from a run's first word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Back {
    /// `DE` directly before; `true` when a `CQ` or non-sign-off `TEST` leads
    /// straight into that `DE`.
    De(bool),
    Cq,
    Test,
    TestSignOff,
    Beacon,
    SignOff,
    /// MAN-644: a `CQ` closing another station's self-ID in this turn
    /// (`TU W5AU CQ <call>`): the call is the next caller.
    NextCaller,
    None,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Options {
    pub(crate) contest_names: bool,
}

fn is_cq_name(call: &str) -> bool {
    call.strip_prefix("CQ")
        .is_some_and(|name| crate::context::CONTEST_NAMES.contains(&name))
}

fn heads_split_call(name: &str, words: &[ExchangeWord<'_>], i: usize) -> bool {
    if words[i].ends_turn {
        return false;
    }
    let Some(next) = words.get(i + 1) else {
        return false;
    };
    let next = next.text.to_ascii_uppercase();
    next.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && !next.starts_with(name)
        && grammar::is_plausible(&format!("{name}{next}"))
}

struct Window<'w, 'a> {
    opts: Options,
    words: &'w [ExchangeWord<'a>],
    toks: Vec<Tok>,
    /// MAN-490: per word, the position of its one embedded `AR`/`SK` glyph
    /// (characters before it) when the caller kept that evidence. Shorter
    /// than `words` means `None` for the rest.
    damage: &'w [Option<usize>],
}

/// The frame and basis a `back` result gives a run, `fwd` being the token
/// after it (rule 3's mapping; MAN-490 reuses it for an inherited frame).
fn frame_of(back: Back, fwd: Option<Tok>) -> Option<(Frame, Basis)> {
    match back {
        Back::De(true) => Some((Frame::Cq, Basis::AfterDe)),
        Back::De(false) if fwd == Some(Tok::Cq) => Some((Frame::Cq, Basis::AfterDe)),
        Back::De(false) => Some((Frame::De, Basis::AfterDe)),
        Back::Cq => Some((Frame::Cq, Basis::AfterCq)),
        Back::Test => Some((Frame::Cq, Basis::AfterTest)),
        Back::Beacon => Some((Frame::Beacon, Basis::BeaconPreamble)),
        _ => None,
    }
}

impl Window<'_, '_> {
    fn damage_at(&self, i: usize) -> Option<usize> {
        self.damage.get(i).copied().flatten()
    }

    /// MAN-490: the `DE`/`CQ` frame, and its first word, that the clean run
    /// starting at `a` inherits across one damaged copy of itself directly
    /// before it. `None` unless every condition of the module doc's
    /// "Damaged copies" holds.
    fn inherited_back(&self, a: usize, call: &str) -> Option<(Back, usize)> {
        if self.damage_at(a).is_some() || !grammar::is_plausible(call) {
            return None;
        }
        if !self.joined_to_previous(a) {
            return None;
        }
        let d = a - 1;
        let pos = self.damage_at(d)?;
        if self.toks[d] != Tok::Call || self.words[d].corrected {
            return None;
        }
        let damaged = self.upper(d);
        if pos == 0 || pos >= damaged.len() || grammar::is_plausible(&damaged) {
            return None;
        }
        let (clean, damaged) = (call.as_bytes(), damaged.as_bytes());
        if clean.len() != damaged.len() + 1
            || !clean[pos].is_ascii_alphanumeric()
            || clean[..pos] != damaged[..pos]
            || clean[pos + 1..] != damaged[pos..]
        {
            return None;
        }
        // The damaged word's own frame, read directly: no correction or
        // second damaged word skipped on the way.
        if !self.joined_to_previous(d)
            || !matches!(self.toks[d - 1], Tok::De | Tok::Cq | Tok::Filler)
        {
            return None;
        }
        match self.back(d, call) {
            (back @ (Back::De(_) | Back::Cq), start) => Some((back, start)),
            _ => None,
        }
    }

    /// Whether word `i - 1` is in the same turn as word `i`.
    fn joined_to_previous(&self, i: usize) -> bool {
        i > 0 && !self.words[i - 1].ends_turn && self.toks[i - 1] != Tok::TurnEnd
    }

    fn upper(&self, i: usize) -> String {
        self.words[i].text.to_ascii_uppercase()
    }

    /// Start of the contiguous `CQ`/`TEST`/filler run ending at `end`
    /// (inclusive), within `end`'s turn.
    fn framing_run_start(&self, end: usize) -> usize {
        let mut start = end;
        while self.joined_to_previous(start)
            && matches!(self.toks[start - 1], Tok::Cq | Tok::Test | Tok::Filler)
        {
            start -= 1;
        }
        start
    }

    /// MAN-104: a `TEST` at `start` is a run station's trailing sign-off
    /// (`TU TEST`, `<mycall> TEST`) when the word before it, in its turn, is
    /// a sign-off word or a plausible call other than `call`.
    fn unframed_cq_name(&self, i: usize) -> bool {
        self.opts.contest_names
            && self.toks[i] == Tok::Call
            && is_cq_name(&self.upper(i))
            && self.back(self.call_run_start(i), &self.upper(i)).0 == Back::None
    }

    fn test_is_a_sign_off(&self, start: usize, call: &str) -> bool {
        if !self.joined_to_previous(start) || self.unframed_cq_name(start - 1) {
            return false;
        }
        let prev = self.upper(start - 1);
        (prev != call && grammar::is_plausible(&prev)) || TEST_SIGN_OFF.contains(&prev.as_str())
    }

    /// Start of the run of identical call words ending at `end`, within its
    /// turn.
    fn call_run_start(&self, end: usize) -> usize {
        let mut start = end;
        while self.joined_to_previous(start)
            && self.toks[start - 1] == Tok::Call
            && !self.words[start - 1].corrected
            && self.words[start - 1]
                .text
                .eq_ignore_ascii_case(self.words[end].text)
        {
            start -= 1;
        }
        start
    }

    /// MAN-644 rule 8b: the first word of the addressee run `<A>` when the
    /// run of `call` starting at `a` is a pile-up caller's `<A> <B>`. The
    /// caller checks that the run ends the turn; this checks the words
    /// before it: `A` directly before `a` in the same turn, an uncorrected,
    /// plausible call at least two edits from `call`, whose run starts
    /// right after a real turn end inside the window. Index 0 never counts:
    /// the window's first word has an unknown past.
    fn pile_up_addressee(&self, a: usize, call: &str) -> Option<usize> {
        if !grammar::is_plausible(call) || !self.joined_to_previous(a) {
            return None;
        }
        let prev = a - 1;
        if self.toks[prev] != Tok::Call || self.words[prev].corrected {
            return None;
        }
        let addressee = self.upper(prev);
        // A station repeating its own call with and without a portable
        // suffix or prefix (`W5AU/P W5AU`) is one station, not a pair.
        if addressee == call
            || grammar::home_call(&addressee) == grammar::home_call(call)
            || !grammar::is_plausible(&addressee)
            || crate::variant::levenshtein(&addressee, call) < 2
        {
            return None;
        }
        let start = self.call_run_start(prev);
        let turn_start =
            start > 0 && (self.words[start - 1].ends_turn || self.toks[start - 1] == Tok::TurnEnd);
        turn_start.then_some(start)
    }

    /// The frame for a run starting at `a`, and the first word of that
    /// frame. A correction (`EEEEE`, `HH`, or an `<ERR>`-flagged run)
    /// directly before is skipped once, with the run it corrects.
    fn back(&self, a: usize, call: &str) -> (Back, usize) {
        let mut p = a;
        let mut skipped = false;
        loop {
            if !self.joined_to_previous(p) {
                return (Back::None, a);
            }
            let j = p - 1;
            match self.toks[j] {
                Tok::De => {
                    let run = self.framing_run_start(j);
                    let promoted = run < j
                        && (self.toks[run..j].contains(&Tok::Cq)
                            || (self.toks[run] == Tok::Test
                                && !self.test_is_a_sign_off(run, call)));
                    let start = if promoted { run } else { j };
                    return (Back::De(promoted), start);
                }
                Tok::Cq | Tok::Test | Tok::Filler => {
                    let run = self.framing_run_start(j);
                    let back = if self.toks[run..=j].contains(&Tok::Cq) {
                        Back::Cq
                    } else if self.toks[run] == Tok::Test {
                        if self.test_is_a_sign_off(run, call) {
                            Back::TestSignOff
                        } else {
                            Back::Test
                        }
                    } else {
                        Back::None
                    };
                    return (back, run);
                }
                Tok::V => {
                    let preamble = j >= 2
                        && self.joined_to_previous(j)
                        && self.joined_to_previous(j - 1)
                        && self.toks[j - 1] == Tok::V
                        && self.toks[j - 2] == Tok::V;
                    return if preamble {
                        (Back::Beacon, j - 2)
                    } else {
                        (Back::None, a)
                    };
                }
                Tok::SignOff => return (Back::SignOff, j),
                Tok::Correction if !skipped => {
                    skipped = true;
                    p = j;
                    if self.joined_to_previous(p) && self.toks[p - 1] == Tok::Call {
                        p = self.call_run_start(p - 1);
                    }
                }
                Tok::Call if self.words[j].corrected && !skipped => {
                    skipped = true;
                    p = self.call_run_start(j);
                }
                _ => return (Back::None, a),
            }
        }
    }
}

/// Assigns every callsign occurrence in `words` one role. `complete` says
/// no further word will follow (the track is closing), which settles the
/// window's last run. Pure and deterministic: no clock, no hashing.
pub fn interpret(words: &[ExchangeWord<'_>], complete: bool) -> Vec<Occurrence> {
    interpret_with_damage(words, &[], complete)
}

/// `interpret`, with MAN-490's damage evidence: `damage[i]` is the position
/// of word `i`'s one embedded `AR`/`SK` glyph (characters before it), which
/// only the `Validator` retains. A missing entry is `None`.
pub(crate) fn interpret_with_damage(
    words: &[ExchangeWord<'_>],
    damage: &[Option<usize>],
    complete: bool,
) -> Vec<Occurrence> {
    interpret_with_options(words, damage, complete, Options::default())
}

/// MAN-712: exchange interpretation with optional prefix-shaped contest names.
pub(crate) fn interpret_with_options(
    words: &[ExchangeWord<'_>],
    damage: &[Option<usize>],
    complete: bool,
    opts: Options,
) -> Vec<Occurrence> {
    let w = Window {
        words,
        toks: words
            .iter()
            .enumerate()
            .map(|(i, word)| {
                let tok = classify(word.text);
                if opts.contest_names
                    && tok == Tok::Other
                    && crate::context::CONTEST_NAMES
                        .contains(&word.text.to_ascii_uppercase().as_str())
                    && !heads_split_call(&word.text.to_ascii_uppercase(), words, i)
                {
                    Tok::Filler
                } else {
                    tok
                }
            })
            .collect(),
        damage,
        opts,
    };
    let n = words.len();
    let mut out: Vec<Occurrence> = Vec::new();
    let mut a = 0;
    while a < n {
        if w.toks[a] != Tok::Call {
            a += 1;
            continue;
        }
        // Maximal run of identical calls in one turn; a corrected word ends it.
        let mut b = a;
        while b + 1 < n
            && w.toks[b + 1] == Tok::Call
            && !words[b].ends_turn
            && !words[b].corrected
            && words[b + 1].text.eq_ignore_ascii_case(words[a].text)
        {
            b += 1;
        }
        let call = w.upper(a);
        let (mut back, frame_start) = w.back(a, &call);
        // MAN-644: a `CQ` that closes another station's self-ID in this turn
        // (`TU W5AU CQ <call>`) frames nothing for the call after it: that
        // call is the next caller. The word before the `CQ` must itself be a
        // self-ID occurrence of a plausible call, so `W1ABC CQ TEST K5XX`
        // and `CQ NOISE CQ W1ABC` keep their CQ.
        if back == Back::Cq
            && w.toks[frame_start] == Tok::Cq
            && w.joined_to_previous(frame_start)
            && out.iter().any(|o| {
                o.index == frame_start - 1
                    && o.role == Role::SelfId
                    && o.call != call
                    && grammar::is_plausible(&o.call)
            })
        {
            back = Back::NextCaller;
        }
        let fwd = if words[b].ends_turn {
            Some(Tok::TurnEnd)
        } else {
            w.toks.get(b + 1).copied()
        };
        let settled = b + 1 < n || words[b].ends_turn || complete;
        let fwd_end = if b + 1 < n && !words[b].ends_turn {
            b + 2
        } else {
            b + 1
        };
        let back_frame = frame_of(back, fwd);
        // Rule 8's test, read before `push` borrows `out`: an earlier
        // occurrence in this turn is another plausible station's self-ID.
        let mention = out.iter().any(|o| {
            o.role == Role::SelfId
                && o.call != call
                && grammar::is_plausible(&o.call)
                && (o.index + 1..=a).all(|i| w.joined_to_previous(i))
        });
        let mut push = |i: usize, role: Role, frame: Option<Frame>, basis: Basis, end: usize| {
            out.push(Occurrence {
                index: i,
                call: call.clone(),
                role,
                frame,
                basis,
                settled,
                span: frame_start..end,
            })
        };
        // 1. A correction withdraws the run.
        if fwd == Some(Tok::Correction) || words[b].corrected {
            for i in a..=b {
                push(i, Role::Uncertain, None, Basis::Corrected, fwd_end);
            }
        // 2. A call directly before `DE` is the station called.
        } else if fwd == Some(Tok::De) {
            for i in a..b {
                match (back_frame, back) {
                    (Some((frame, basis)), _) => push(i, Role::SelfId, Some(frame), basis, b + 1),
                    (None, Back::SignOff) => push(
                        i,
                        Role::SelfId,
                        Some(Frame::SignOff),
                        Basis::AfterSignOff,
                        b + 1,
                    ),
                    _ => push(i, Role::Addressee, None, Basis::BeforeDe, fwd_end),
                }
            }
            push(b, Role::Addressee, None, Basis::BeforeDe, fwd_end);
        // 3. `DE`, `CQ`, `TEST` or `V V V` frames a self-ID.
        } else if let Some((frame, basis)) = back_frame {
            let end = if fwd == Some(Tok::Cq) { fwd_end } else { b + 1 };
            for i in a..=b {
                push(i, Role::SelfId, Some(frame), basis, end);
            }
        // 3b. MAN-607: `<call> TEST` (`TU K1ABC TEST`) is the
        // running station identifying before its next CQ.
        } else if fwd == Some(Tok::Test)
            && !(w.opts.contest_names && back == Back::None && is_cq_name(&call))
        {
            for i in a..=b {
                push(i, Role::SelfId, Some(Frame::Cq), Basis::BeforeTest, fwd_end);
            }
        // 3c. MAN-644: `TU <call> CQ` is the running station identifying
        // before its next CQ.
        } else if back == Back::SignOff && fwd == Some(Tok::Cq) {
            for i in a..=b {
                push(i, Role::SelfId, Some(Frame::Cq), Basis::BeforeCq, fwd_end);
            }
        // 4. `TU TEST <call>`: the next caller, or a CQer.
        } else if back == Back::TestSignOff {
            for i in a..=b {
                push(i, Role::Uncertain, None, Basis::TestSignOff, b + 1);
            }
        // 4, MAN-644: `TU W5AU CQ <call>`: the next caller.
        } else if back == Back::NextCaller {
            for i in a..=b {
                push(i, Role::Uncertain, None, Basis::NextCaller, b + 1);
            }
        // 5. `<call> UP`.
        } else if fwd == Some(Tok::Up) {
            for i in a..=b {
                push(i, Role::SelfId, Some(Frame::Up), Basis::BeforeUp, fwd_end);
            }
        // 6. `<call> 5NN`, `<call> 001`, `<call> ?`: sent to that station.
        } else if matches!(fwd, Some(Tok::Report | Tok::Serial)) {
            for i in a..=b {
                push(i, Role::Addressee, None, Basis::BeforeReport, fwd_end);
            }
        } else if fwd == Some(Tok::Query) {
            for i in a..=b {
                push(i, Role::Addressee, None, Basis::BeforeQuery, fwd_end);
            }
        // 7. `TU <call>`: the sender signing, with no spot form.
        } else if back == Back::SignOff {
            for i in a..=b {
                push(
                    i,
                    Role::SelfId,
                    Some(Frame::SignOff),
                    Basis::AfterSignOff,
                    b + 1,
                );
            }
        // 8. Named after another station's own self-ID in the same turn.
        } else if mention {
            for i in a..=b {
                push(i, Role::RelayedMention, None, Basis::MentionInTurn, b + 1);
            }
        // 8b. MAN-644: a pile-up caller's `<A> <B>` that ends the turn: B
        // identifying itself to A.
        } else if let Some(start) = matches!(fwd, Some(Tok::TurnEnd) | None)
            .then(|| w.pile_up_addressee(a, &call))
            .flatten()
        {
            for i in a..=b {
                out.push(Occurrence {
                    index: i,
                    call: call.clone(),
                    role: Role::SelfId,
                    frame: Some(Frame::De),
                    basis: Basis::AfterAddressee,
                    settled,
                    span: start..b + 1,
                });
            }
        // 8, MAN-490: a clean repeat of the damaged copy directly before it
        // takes that copy's frame.
        } else if let Some((frame, basis, start)) = w
            .inherited_back(a, &call)
            .and_then(|(back, start)| frame_of(back, fwd).map(|(f, bs)| (f, bs, start)))
        {
            let end = if fwd == Some(Tok::Cq) { fwd_end } else { b + 1 };
            for i in a..=b {
                out.push(Occurrence {
                    index: i,
                    call: call.clone(),
                    role: Role::SelfId,
                    frame: Some(frame),
                    basis,
                    settled,
                    span: start..end,
                });
            }
        } else {
            for i in a..=b {
                push(i, Role::Uncertain, None, Basis::NoFrame, b + 1);
            }
        }
        a = b + 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use Role::*;

    type Row = (String, Role, Option<SpotType>, bool);
    /// (call, role, spot type) of one occurrence.
    type Expected = (String, Role, Option<SpotType>);

    fn words(text: &str) -> Vec<ExchangeWord<'_>> {
        text.split_whitespace()
            .map(|text| ExchangeWord {
                text,
                ends_turn: false,
                corrected: false,
            })
            .collect()
    }

    fn rows(occ: &[Occurrence]) -> Vec<Row> {
        occ.iter()
            .map(|o| {
                (
                    o.call.clone(),
                    o.role,
                    o.frame.and_then(Frame::spot_type),
                    o.settled,
                )
            })
            .collect()
    }

    fn roles(text: &str, complete: bool) -> Vec<Row> {
        rows(&interpret(&words(text), complete))
    }

    /// (call, role, spot type) for a complete window.
    fn roles3(text: &str) -> Vec<Expected> {
        roles(text, true)
            .into_iter()
            .map(|(c, r, t, _)| (c, r, t))
            .collect()
    }

    fn r(call: &str, role: Role, ty: Option<SpotType>) -> Expected {
        (call.to_string(), role, ty)
    }

    const CQ: Option<SpotType> = Some(SpotType::Cq);
    const DE: Option<SpotType> = Some(SpotType::De);
    const BEACON: Option<SpotType> = Some(SpotType::Beacon);

    /// The controlled role corpus: every occurrence of every row, labelled
    /// independently. Its gate is zero role inversions.
    fn corpus() -> Vec<(&'static str, Vec<Expected>)> {
        vec![
            (
                "DE W1AW DE K1ABC",
                vec![r("W1AW", Addressee, None), r("K1ABC", SelfId, DE)],
            ),
            ("CQ DX W1AW", vec![r("W1AW", SelfId, CQ)]),
            (
                "CQ CQ W5XYZ W5XYZ K 5NN 05 TU 73 GL OM DE K1ABC K1ABC K",
                vec![
                    r("W5XYZ", SelfId, CQ),
                    r("W5XYZ", SelfId, CQ),
                    r("K1ABC", SelfId, DE),
                    r("K1ABC", SelfId, DE),
                ],
            ),
            (
                "W1AW W1AW DE K1ABC K1ABC K",
                vec![
                    r("W1AW", Addressee, None),
                    r("W1AW", Addressee, None),
                    r("K1ABC", SelfId, DE),
                    r("K1ABC", SelfId, DE),
                ],
            ),
            (
                "TEST W5AU W5AU W5AU DE K1ABC",
                vec![
                    r("W5AU", SelfId, CQ),
                    r("W5AU", SelfId, CQ),
                    r("W5AU", Addressee, None),
                    r("K1ABC", SelfId, DE),
                ],
            ),
            (
                "CQ W1AW DE K1ABC",
                vec![r("W1AW", Addressee, None), r("K1ABC", SelfId, DE)],
            ),
            (
                // MAN-607: the runner's `<call> TEST` is its CQ; the next
                // caller after TEST stays uncertain (MAN-104).
                "TU W5AU TEST K1ABC",
                vec![r("W5AU", SelfId, CQ), r("K1ABC", Uncertain, None)],
            ),
            (
                "DE W1AX EEEEE W1AW K",
                vec![r("W1AX", Uncertain, None), r("W1AW", SelfId, DE)],
            ),
            (
                "DE K1ABC K1ABC OP W1AW K",
                vec![
                    r("K1ABC", SelfId, DE),
                    r("K1ABC", SelfId, DE),
                    r("W1AW", RelayedMention, None),
                ],
            ),
            ("K1ABC 5NN 05", vec![r("K1ABC", Addressee, None)]),
            ("K5ARH T", vec![r("K5ARH", Uncertain, None)]),
            ("V V V K5ARH", vec![r("K5ARH", SelfId, BEACON)]),
            ("K1ABC UP", vec![r("K1ABC", SelfId, DE)]),
            ("DE K5ARH CQ", vec![r("K5ARH", SelfId, CQ)]),
            ("QRZ DE K1ABC", vec![r("K1ABC", SelfId, DE)]),
            // MAN-104 contest framing.
            ("CQ WPX CQ WPX W5AU", vec![r("W5AU", SelfId, CQ)]),
            ("TEST TEST W5AU", vec![r("W5AU", SelfId, CQ)]),
            ("5NN 04 TEST W5AU", vec![r("W5AU", SelfId, CQ)]),
            (
                "TU TEST K1ABC K1ABC 5NN 05",
                vec![r("K1ABC", Uncertain, None), r("K1ABC", Uncertain, None)],
            ),
            ("TU TEST DE K1ABC", vec![r("K1ABC", SelfId, DE)]),
            (
                "TU W5AU TEST DE K1ABC",
                vec![r("W5AU", SelfId, CQ), r("K1ABC", SelfId, DE)],
            ),
            ("TEST DE W5AU", vec![r("W5AU", SelfId, CQ)]),
            (
                "W5AU TEST DE W5AU",
                vec![r("W5AU", SelfId, CQ), r("W5AU", SelfId, CQ)],
            ),
            ("K1ABC ?", vec![r("K1ABC", Addressee, None)]),
            (
                "TU W1AW DE K1ABC",
                vec![r("W1AW", Addressee, None), r("K1ABC", SelfId, DE)],
            ),
            ("W1AW CQ", vec![r("W1AW", Uncertain, None)]),
            ("CQ POTA W1AW", vec![r("W1AW", SelfId, CQ)]),
            // MAN-48 glued forms: a framing word glued inside one decoded
            // word frames nothing.
            (
                "NOISE/DE W1AW T",
                vec![r("NOISE/DE", Uncertain, None), r("W1AW", Uncertain, None)],
            ),
            (
                "DE/NOISE W1AW T",
                vec![r("DE/NOISE", Uncertain, None), r("W1AW", Uncertain, None)],
            ),
            ("-CQ W1AW T", vec![r("W1AW", Uncertain, None)]),
            (
                "DE K5ARH NOISE/CQ",
                vec![r("K5ARH", SelfId, DE), r("NOISE/CQ", RelayedMention, None)],
            ),
            // MAN-644: `TU <call> CQ` is the runner's CQ.
            ("TU W5AU CQ", vec![r("W5AU", SelfId, CQ)]),
            (
                "TU W5AU W5AU CQ",
                vec![r("W5AU", SelfId, CQ), r("W5AU", SelfId, CQ)],
            ),
            // MAN-644: the call after the runner's trailing CQ is the next
            // caller, not a CQer.
            (
                "TU W5AU CQ K1ABC",
                vec![r("W5AU", SelfId, CQ), r("K1ABC", Uncertain, None)],
            ),
            // ...but only after a self-ID: an unframed call before the CQ
            // leaves the CQ's own call framed.
            (
                "W1ABC CQ TEST K5XX",
                vec![r("W1ABC", Uncertain, None), r("K5XX", SelfId, CQ)],
            ),
            // MAN-644: a pile-up caller's `<A> <B>` at a turn's start and
            // end: B identifying itself to A.
            (
                "K W5AU K1ABC K",
                vec![r("W5AU", Uncertain, None), r("K1ABC", SelfId, DE)],
            ),
            (
                "K W5AU K1ABC K1ABC K",
                vec![
                    r("W5AU", Uncertain, None),
                    r("K1ABC", SelfId, DE),
                    r("K1ABC", SelfId, DE),
                ],
            ),
            // Rule 6 still wins.
            (
                "K W5AU K1ABC 5NN",
                vec![r("W5AU", Uncertain, None), r("K1ABC", Addressee, None)],
            ),
            // One edit apart: a repeat with a bust, not two stations.
            (
                "K K1ABD K1ABC K",
                vec![r("K1ABD", Uncertain, None), r("K1ABC", Uncertain, None)],
            ),
            // The window's first word has no known turn start.
            (
                "W5AU K1ABC K",
                vec![r("W5AU", Uncertain, None), r("K1ABC", Uncertain, None)],
            ),
            // One station with and without its portable suffix is no pair.
            (
                "K W5AU/P W5AU K",
                vec![r("W5AU/P", Uncertain, None), r("W5AU", Uncertain, None)],
            ),
            // A pair repeated inside one turn: no copy of K1ABC both ends
            // the turn and follows an addressee run that starts it.
            (
                "K W5AU K1ABC W5AU K1ABC K",
                vec![
                    r("W5AU", Uncertain, None),
                    r("K1ABC", Uncertain, None),
                    r("W5AU", Uncertain, None),
                    r("K1ABC", Uncertain, None),
                ],
            ),
        ]
    }

    #[test]
    fn scenario_1_the_addressee_of_a_call_is_not_spotted_as_its_transmitter() {
        assert_eq!(
            roles("DE W1AW DE K1ABC", true),
            vec![
                ("W1AW".into(), Addressee, None, true),
                ("K1ABC".into(), SelfId, DE, true),
            ]
        );
        let open = roles("DE W1AW DE K1ABC", false);
        assert!(open[0].3, "W1AW is settled by the DE after it");
        assert!(!open[1].3, "K1ABC, the window's tail, is pending");
    }

    #[test]
    fn scenario_2_a_bare_cq_with_a_call_is_self_id_cq() {
        assert_eq!(
            roles("CQ DX W1AW", true),
            vec![("W1AW".into(), SelfId, CQ, true)]
        );
    }

    #[test]
    fn calls_made_only_of_digits_t_and_n_are_calls_not_serials() {
        assert_eq!(classify("N6NT"), Tok::Call);
        assert_eq!(classify("N5TT"), Tok::Call);
        assert_eq!(roles3("QRL? TEST N6NT"), vec![r("N6NT", SelfId, CQ)]);
        assert_eq!(
            roles3("CQ N4NT N4NT K"),
            vec![r("N4NT", SelfId, CQ), r("N4NT", SelfId, CQ)]
        );
        // Cut-number serials that are no call stay serials.
        for w in ["5NN", "TT1", "1T9", "NT5", "599", "9", "T"] {
            assert_ne!(classify(w), Tok::Call, "{w}");
        }
        assert_eq!(classify("TT1"), Tok::Serial);
    }

    #[test]
    fn role_corpus() {
        for (text, want) in corpus() {
            assert_eq!(roles3(text), want, "window {text:?}");
        }
        for filler in CQ_FILLER.split('|') {
            let text = format!("CQ {filler} W1AW");
            assert_eq!(roles3(&text), vec![r("W1AW", SelfId, CQ)], "{text:?}");
        }
    }

    #[test]
    fn a_cq_frames_only_the_call_it_reaches_through_filler() {
        assert_eq!(
            roles3("CQ CQ W5XYZ K DE K1ABC"),
            vec![r("W5XYZ", SelfId, CQ), r("K1ABC", SelfId, DE)]
        );
        assert_eq!(roles3("CQ 73 DE K1ABC"), vec![r("K1ABC", SelfId, DE)]);
        assert_eq!(roles3("CQ CQ DE K1ABC"), vec![r("K1ABC", SelfId, CQ)]);
    }

    #[test]
    fn a_turn_end_closes_frames_and_settles_the_call_before_it() {
        for end in ["K", "KN", "(", "BK", "AR", "SK"] {
            let text = format!("CQ {end} W1AW");
            assert_eq!(roles3(&text), vec![r("W1AW", Uncertain, None)], "{text:?}");
            let text = format!("DE W1AW {end}");
            assert_eq!(
                roles(&text, false),
                vec![("W1AW".into(), SelfId, DE, true)],
                "{text:?}"
            );
        }
        // An `ends_turn` flag on the call settles it, and a following `DE`
        // (the next turn) does not make it an addressee.
        let mut ws = words("DE W1AW");
        ws[1].ends_turn = true;
        assert_eq!(
            rows(&interpret(&ws, false)),
            vec![("W1AW".into(), SelfId, DE, true)]
        );
        let mut ws = words("DE W1AW DE K1ABC");
        ws[1].ends_turn = true;
        assert_eq!(
            rows(&interpret(&ws, true)),
            vec![
                ("W1AW".into(), SelfId, DE, true),
                ("K1ABC".into(), SelfId, DE, true),
            ]
        );
        // A flagged turn end also stops a CQ framing across it.
        let mut ws = words("CQ CQ DE K1ABC");
        ws[1].ends_turn = true;
        assert_eq!(
            rows(&interpret(&ws, true)),
            vec![("K1ABC".into(), SelfId, DE, true)]
        );
    }

    #[test]
    fn the_tail_is_pending_until_a_next_word_a_turn_end_or_completion() {
        assert_eq!(
            roles("DE K5ARH", false),
            vec![("K5ARH".into(), SelfId, DE, false)]
        );
        assert_eq!(
            roles("DE K5ARH K5ARH", false),
            vec![
                ("K5ARH".into(), SelfId, DE, false),
                ("K5ARH".into(), SelfId, DE, false),
            ]
        );
        assert!(roles("DE K5ARH 73", false)[0].3);
        assert!(roles("DE K5ARH K", false)[0].3);
        assert!(roles("DE K5ARH", true)[0].3);
    }

    #[test]
    fn a_correction_withdraws_the_previous_call_and_passes_its_frame_on() {
        for marker in ["EEEEE", "EEEEEEEE", "HH"] {
            let text = format!("DE W1AX {marker} W1AW K");
            assert_eq!(
                roles3(&text),
                vec![r("W1AX", Uncertain, None), r("W1AW", SelfId, DE)],
                "{text:?}"
            );
        }
        let mut ws = words("DE W1AX W1AW K");
        ws[1].corrected = true;
        assert_eq!(
            rows(&interpret(&ws, true))
                .into_iter()
                .map(|(c, r, t, _)| (c, r, t))
                .collect::<Vec<_>>(),
            vec![r("W1AX", Uncertain, None), r("W1AW", SelfId, DE)]
        );
    }

    #[test]
    fn relayed_mention_needs_a_plausible_self_id_in_the_same_turn() {
        assert_eq!(
            roles3("CQ DX FILLER1 FILLER2 K5ARH T"),
            vec![
                r("FILLER1", SelfId, CQ),
                r("FILLER2", Uncertain, None),
                r("K5ARH", Uncertain, None),
            ]
        );
        assert_eq!(
            roles3("W1AW TNX DE K1ABC"),
            vec![r("W1AW", Uncertain, None), r("K1ABC", SelfId, DE)]
        );
        // A turn end between the self-ID and the call: not a mention.
        assert_eq!(
            roles3("DE K1ABC K OP W1AW"),
            vec![r("K1ABC", SelfId, DE), r("W1AW", Uncertain, None)]
        );
    }

    #[test]
    fn a_settled_role_never_changes_as_words_are_appended() {
        for (text, _) in corpus() {
            let full = interpret(&words(text), true);
            let all = words(text);
            for len in 1..=all.len() {
                for o in interpret(&all[..len], false)
                    .into_iter()
                    .filter(|o| o.settled)
                {
                    let f = full.iter().find(|f| f.index == o.index).unwrap();
                    assert_eq!(
                        (o.role, o.frame, o.basis),
                        (f.role, f.frame, f.basis),
                        "{text:?} prefix {len}, word {}",
                        o.index
                    );
                }
            }
        }
    }

    #[test]
    fn every_call_shaped_non_keyword_word_gets_exactly_one_occurrence() {
        for (text, _) in corpus() {
            let ws = words(text);
            let calls = ws.iter().filter(|w| classify(w.text) == Tok::Call).count();
            let occ = interpret(&ws, true);
            assert_eq!(occ.len(), calls, "{text:?}");
            let mut idx: Vec<usize> = occ.iter().map(|o| o.index).collect();
            idx.dedup();
            assert_eq!(idx.len(), calls, "{text:?}");
        }
    }

    #[test]
    fn no_keyword_or_q_code_is_a_call_occurrence() {
        let mut keywords: Vec<&str> = CQ_FILLER.split('|').collect();
        keywords.extend([
            "TU", "TNX", "QSL", "5NN", "599", "AGN", "RPT", "QRZ", "QRZ?", "QRL?", "QSY", "K",
            "KN", "BK", "AR", "SK", "3NN", "4NN", "UP", "DE",
        ]);
        for k in keywords {
            assert!(interpret(&words(k), true).is_empty(), "{k:?}");
            assert_ne!(classify(k), Tok::Call, "{k:?}");
        }
    }

    #[test]
    fn interpret_is_deterministic() {
        for (text, _) in corpus() {
            assert_eq!(
                interpret(&words(text), true),
                interpret(&words(text), true),
                "{text:?}"
            );
        }
    }

    /// MAN-490: `text`'s occurrences with `damage` as (word index, glyph
    /// position) pairs and `ends` as word indices flagged `ends_turn`.
    fn damaged(
        text: &str,
        damage: &[(usize, usize)],
        ends: &[usize],
        complete: bool,
    ) -> Vec<Occurrence> {
        let mut ws = words(text);
        for &i in ends {
            ws[i].ends_turn = true;
        }
        let mut at = vec![None; ws.len()];
        for &(i, pos) in damage {
            at[i] = Some(pos);
        }
        interpret_with_damage(&ws, &at, complete)
    }

    fn damaged3(text: &str, damage: &[(usize, usize)], ends: &[usize]) -> Vec<Expected> {
        damaged(text, damage, ends, true)
            .iter()
            .map(|o| (o.call.clone(), o.role, o.frame.and_then(Frame::spot_type)))
            .collect()
    }

    #[test]
    fn man490_damage_match_requires_exact_surrounding_letters() {
        // The ticket's case and a second call: the clean repeat inherits.
        assert_eq!(
            damaged3("CQ CQ DE NNXI N3NXI K", &[(3, 1)], &[]),
            vec![r("NNXI", SelfId, CQ), r("N3NXI", SelfId, CQ)]
        );
        assert_eq!(
            damaged3("DE KABC K1ABC K", &[(1, 1)], &[]),
            vec![r("KABC", SelfId, DE), r("K1ABC", SelfId, DE)]
        );
        assert_eq!(
            damaged3("CQ WAW W1AW K", &[(1, 1)], &[]),
            vec![r("WAW", SelfId, CQ), r("W1AW", SelfId, CQ)]
        );
        let uncertain = |pre: &str| vec![r(pre, SelfId, CQ), r("N3NXI", Uncertain, None)];
        // Mismatching prefix, suffix, or position.
        assert_eq!(
            damaged3("CQ DE MNXI N3NXI K", &[(2, 1)], &[]),
            uncertain("MNXI")
        );
        assert_eq!(
            damaged3("CQ DE NNXE N3NXI K", &[(2, 1)], &[]),
            uncertain("NNXE")
        );
        assert_eq!(
            damaged3("CQ DE NNXI N3NXI K", &[(2, 2)], &[]),
            uncertain("NNXI")
        );
        // A damaged word that is not call-shaped passes nothing on.
        assert!(!is_call_shaped("5NN") && !is_call_shaped("DE"));
        assert!(is_call_shaped("NNXI"));
        assert!(grammar::is_plausible("W1W") && !is_call_shaped("WW"));
        assert_eq!(
            damaged3("CQ DE WW W1W K", &[(2, 1)], &[]),
            vec![r("W1W", Uncertain, None)]
        );
        // Missing glyph evidence: today's rule 8.
        assert_eq!(damaged3("CQ DE NNXI N3NXI K", &[], &[]), uncertain("NNXI"));
        // A leading or terminal position is not embedded.
        assert_eq!(
            damaged3("CQ DE NXI N3NXI K", &[(2, 0)], &[]),
            vec![r("NXI", SelfId, CQ), r("N3NXI", Uncertain, None)]
        );
        assert_eq!(
            damaged3("CQ DE AB1 AB1C K", &[(2, 3)], &[]),
            vec![r("AB1", SelfId, CQ), r("AB1C", Uncertain, None)]
        );
        // A plausible predecessor is a different call, not damage: mention.
        assert_eq!(
            damaged3("CQ DE N3N6I N3NXI K", &[(2, 3)], &[]),
            vec![r("N3N6I", SelfId, CQ), r("N3NXI", RelayedMention, None)]
        );
        // A damaged repeat of the damaged word: no second skip.
        assert_eq!(
            damaged3("CQ DE NNXI NNXI N3NXI K", &[(2, 1), (3, 1)], &[]),
            vec![
                r("NNXI", SelfId, CQ),
                r("NNXI", SelfId, CQ),
                r("N3NXI", Uncertain, None),
            ]
        );
        // The clean word must itself carry no damage, and be plausible.
        assert_eq!(
            damaged3("CQ DE NNXI N3NXI K", &[(2, 1), (3, 1)], &[]),
            uncertain("NNXI")
        );
        assert_eq!(
            damaged3("CQ DE ABCD ABXCD K", &[(2, 2)], &[]),
            vec![r("ABCD", SelfId, CQ), r("ABXCD", Uncertain, None)]
        );
    }

    #[test]
    fn man490_recovery_is_bounded() {
        let uncertain = vec![r("NNXI", SelfId, CQ), r("N3NXI", Uncertain, None)];
        // A turn end word or a flagged turn end between the copies.
        for end in ["K", "KN", "BK", "AR", "SK"] {
            let text = format!("CQ DE NNXI {end} N3NXI K");
            assert_eq!(damaged3(&text, &[(2, 1)], &[]), uncertain, "{text:?}");
        }
        assert_eq!(damaged3("CQ DE NNXI N3NXI K", &[(2, 1)], &[2]), uncertain);
        // A turn end or silence before the damaged word: no frame to pass.
        assert_eq!(
            damaged3("CQ DE NNXI N3NXI K", &[(2, 1)], &[1]),
            vec![r("NNXI", Uncertain, None), r("N3NXI", Uncertain, None)]
        );
        // An unrelated word between the copies, or before the damaged one.
        assert_eq!(damaged3("CQ DE NNXI OP N3NXI K", &[(2, 1)], &[]), uncertain);
        assert_eq!(
            damaged3("CQ DE OP NNXI N3NXI K", &[(3, 1)], &[]),
            vec![r("NNXI", Uncertain, None), r("N3NXI", Uncertain, None)]
        );
        // No correction is skipped with it, and a corrected copy is left to
        // the existing correction rule, damage or not.
        assert_eq!(
            damaged3("CQ DE W1AX EEEEE NNXI N3NXI K", &[(4, 1)], &[]),
            vec![
                r("W1AX", Uncertain, None),
                r("NNXI", SelfId, CQ),
                r("N3NXI", Uncertain, None),
            ]
        );
        let mut ws = words("CQ DE NNXI N3NXI K");
        ws[2].corrected = true;
        assert_eq!(
            interpret_with_damage(&ws, &[None, None, Some(1)], true),
            interpret(&ws, true)
        );
        // No sign-off, TEST or beacon frame is inherited.
        for pre in ["TU", "TEST", "V V V"] {
            let text = format!("{pre} NNXI N3NXI K");
            let i = text.split_whitespace().count() - 3;
            let got = damaged3(&text, &[(i, 1)], &[]);
            assert_ne!(got.last().unwrap().1, SelfId, "{text:?}: {got:?}");
        }
        // A following DE, report or query keeps its rule.
        assert_eq!(
            damaged3("CQ DE NNXI N3NXI DE W1AW K", &[(2, 1)], &[]),
            vec![
                r("NNXI", SelfId, CQ),
                r("N3NXI", Addressee, None),
                r("W1AW", SelfId, DE),
            ]
        );
        for next in ["5NN", "001", "?"] {
            let text = format!("CQ DE NNXI N3NXI {next}");
            let got = damaged3(&text, &[(2, 1)], &[]);
            assert_eq!(got[1].1, Addressee, "{text:?}");
        }
        // Another station's self-ID earlier in the turn keeps it a mention.
        assert_eq!(
            damaged3("DE W1AW CQ DE NNXI N3NXI K", &[(4, 1)], &[]),
            vec![
                r("W1AW", SelfId, CQ),
                r("NNXI", SelfId, CQ),
                r("N3NXI", RelayedMention, None),
            ]
        );
        // Without its evidence, the public entry point is unchanged.
        assert_eq!(
            roles3("CQ CQ DE NNXI N3NXI K"),
            vec![r("NNXI", SelfId, CQ), r("N3NXI", Uncertain, None)]
        );
    }

    #[test]
    fn man490_settled_recovery_is_stable() {
        let text = "CQ CQ DE NNXI N3NXI N3NXI K CQ CQ DE NNXI N3NXI K";
        let damage = [(3, 1), (10, 1)];
        let full = damaged(text, &damage, &[], true);
        let recovered: Vec<_> = full.iter().filter(|o| o.call == "N3NXI").collect();
        assert_eq!(recovered.len(), 3);
        for o in &recovered {
            assert_eq!(
                (o.role, o.frame, o.basis),
                (SelfId, Some(Frame::Cq), Basis::AfterDe)
            );
            // The deciding words start at the frame and include the
            // damaged copy.
            let (first, damaged_at) = if o.index < 7 { (0, 3) } else { (7, 10) };
            assert_eq!(o.span.start, first, "{o:?}");
            assert!(o.span.contains(&damaged_at), "{o:?}");
        }
        // Settled-prefix invariant on the damage path.
        let n = text.split_whitespace().count();
        for len in 1..=n {
            let prefix: Vec<&str> = text.split_whitespace().take(len).collect();
            let prefix = prefix.join(" ");
            let d: Vec<(usize, usize)> = damage.iter().copied().filter(|&(i, _)| i < len).collect();
            for o in damaged(&prefix, &d, &[], false)
                .into_iter()
                .filter(|o| o.settled)
            {
                let f = full.iter().find(|f| f.index == o.index).unwrap();
                assert_eq!(
                    (o.role, o.frame, o.basis, o.span.clone()),
                    (f.role, f.frame, f.basis, f.span.clone()),
                    "prefix {len}, word {}",
                    o.index
                );
            }
        }
        // The window's unsettled tail stays pending.
        let tail = damaged("CQ DE NNXI N3NXI", &[(2, 1)], &[], false);
        assert_eq!((tail[1].role, tail[1].settled), (SelfId, false));
    }

    fn basis_of(occ: &[Occurrence]) -> Vec<(String, Role, Basis, bool)> {
        occ.iter()
            .map(|o| (o.call.clone(), o.role, o.basis, o.settled))
            .collect()
    }

    #[test]
    fn tu_call_cq_is_the_runners_cq() {
        for signoff in TEST_SIGN_OFF {
            let text = format!("{signoff} W5AU CQ");
            let occ = interpret(&words(&text), false);
            assert_eq!(occ.len(), 1, "{text:?}");
            let o = &occ[0];
            assert_eq!(
                (o.role, o.frame, o.basis, o.settled),
                (SelfId, Some(Frame::Cq), Basis::BeforeCq, true),
                "{text:?}"
            );
            // The deciding words: the sign-off, the call and the CQ.
            assert_eq!(o.span, 0..3, "{text:?}");
        }
        assert_eq!(
            roles3("TU W5AU W5AU CQ"),
            vec![r("W5AU", SelfId, CQ), r("W5AU", SelfId, CQ)]
        );
        // `TU <call>` alone keeps its sign-off self-ID with no spot type,
        // and a bare `<call> CQ` stays uncertain.
        assert_eq!(roles3("TU W5AU"), vec![r("W5AU", SelfId, None)]);
        assert_eq!(roles3("W1AW CQ"), vec![r("W1AW", Uncertain, None)]);
        // A turn end between the call and the CQ: the CQ is not its.
        let mut ws = words("TU W5AU CQ");
        ws[1].ends_turn = true;
        assert_eq!(
            interpret(&ws, true)[0].basis,
            Basis::AfterSignOff,
            "a flagged turn end splits TU W5AU from the CQ"
        );
    }

    #[test]
    fn call_after_a_runners_trailing_cq_is_the_next_caller() {
        let occ = interpret(&words("TU W5AU CQ K1ABC"), true);
        assert_eq!(
            basis_of(&occ),
            vec![
                ("W5AU".into(), SelfId, Basis::BeforeCq, true),
                ("K1ABC".into(), Uncertain, Basis::NextCaller, true),
            ]
        );
        assert_eq!(occ[1].frame, None);
        // Any self-ID before the CQ: `DE <call> CQ <next>`.
        assert_eq!(
            roles3("DE K5ARH CQ W1ABC"),
            vec![r("K5ARH", SelfId, CQ), r("W1ABC", Uncertain, None)]
        );
        // The same call after its own CQ keeps the CQ.
        assert_eq!(
            roles3("TU W5AU CQ W5AU"),
            vec![r("W5AU", SelfId, CQ), r("W5AU", SelfId, CQ)]
        );
        // An unframed call before the CQ is no self-ID: the CQ frames.
        assert_eq!(
            roles3("W1ABC CQ TEST K5XX"),
            vec![r("W1ABC", Uncertain, None), r("K5XX", SelfId, CQ)]
        );
        assert_eq!(
            roles3("CQ TEST K5XX K5XX W1ABC"),
            vec![
                r("K5XX", SelfId, CQ),
                r("K5XX", SelfId, CQ),
                r("W1ABC", RelayedMention, None),
            ]
        );
        // A turn end before the CQ starts a new turn whose CQ frames.
        let mut ws = words("TU W5AU CQ K1ABC");
        ws[1].ends_turn = true;
        assert_eq!(
            rows(&interpret(&ws, true))
                .into_iter()
                .map(|(c, r, t, _)| (c, r, t))
                .collect::<Vec<_>>(),
            vec![r("W5AU", SelfId, None), r("K1ABC", SelfId, CQ)]
        );
    }

    #[test]
    fn an_implausible_word_before_a_cq_leaves_the_cq_framing_the_next_call() {
        // `NOISE` is call-shaped enough to take a provisional self-ID but
        // fails plausibility, so it is no station closing its turn.
        let rows = roles3("CQ NOISE CQ W1ABC K");
        assert!(
            rows.contains(&r("W1ABC", SelfId, CQ)),
            "W1ABC keeps its CQ: {rows:?}"
        );
    }

    #[test]
    fn pile_up_caller_after_the_called_station_is_a_de_self_id() {
        let occ = interpret(&words("K W5AU K1ABC K"), true);
        assert_eq!(
            basis_of(&occ),
            vec![
                ("W5AU".into(), Uncertain, Basis::NoFrame, true),
                ("K1ABC".into(), SelfId, Basis::AfterAddressee, true),
            ]
        );
        assert_eq!(occ[1].frame, Some(Frame::De));
        // The deciding words: the addressee run through the caller's run.
        assert_eq!(occ[1].span, 1..3);
        // A measured silence ends the turns: `K5XX W1ABC`, looped with
        // pauses. The first pair starts the window and stays uncertain.
        let mut ws = words("K5XX W1ABC K5XX W1ABC K5XX W1ABC W1ABC");
        for i in [1, 3, 6] {
            ws[i].ends_turn = true;
        }
        assert_eq!(
            rows(&interpret(&ws, false))
                .into_iter()
                .map(|(c, r, t, _)| (c, r, t))
                .collect::<Vec<_>>(),
            vec![
                r("K5XX", Uncertain, None),
                r("W1ABC", Uncertain, None),
                r("K5XX", Uncertain, None),
                r("W1ABC", SelfId, DE),
                r("K5XX", Uncertain, None),
                r("W1ABC", SelfId, DE),
                r("W1ABC", SelfId, DE),
            ]
        );
        // A repeated addressee run counts from its first copy.
        assert_eq!(
            roles3("K W5AU W5AU K1ABC K"),
            vec![
                r("W5AU", Uncertain, None),
                r("W5AU", Uncertain, None),
                r("K1ABC", SelfId, DE),
            ]
        );
    }

    #[test]
    fn pile_up_rule_needs_a_real_turn_start_and_a_turn_end() {
        // No turn start inside the window.
        assert_eq!(
            roles3("W5AU K1ABC K"),
            vec![r("W5AU", Uncertain, None), r("K1ABC", Uncertain, None)]
        );
        // The addressee run does not start the turn.
        assert_eq!(
            roles3("K 73 W5AU K1ABC K"),
            vec![r("W5AU", Uncertain, None), r("K1ABC", Uncertain, None)]
        );
        // Not followed by a turn end.
        assert_eq!(
            roles3("K W5AU K1ABC W5AU K1ABC K"),
            vec![
                r("W5AU", Uncertain, None),
                r("K1ABC", Uncertain, None),
                r("W5AU", Uncertain, None),
                r("K1ABC", Uncertain, None),
            ]
        );
        // One edit apart, implausible, or corrected: no pair.
        assert_eq!(roles3("K K1ABD K1ABC K")[1], r("K1ABC", Uncertain, None));
        assert_eq!(roles3("K NOISE K1ABC K")[1], r("K1ABC", Uncertain, None));
        let mut ws = words("K W5AU K1ABC K");
        ws[1].corrected = true;
        assert_eq!(interpret(&ws, true)[1].role, Uncertain);
        // The window's tail is pending until a turn end or completion.
        let tail = interpret(&words("K W5AU K1ABC"), false);
        assert_eq!(
            (tail[1].role, tail[1].basis, tail[1].settled),
            (SelfId, Basis::AfterAddressee, false)
        );
        let done = interpret(&words("K W5AU K1ABC"), true);
        assert_eq!(
            (done[1].role, done[1].basis, done[1].settled),
            (SelfId, Basis::AfterAddressee, true)
        );
        let mut ws = words("K W5AU K1ABC");
        ws[2].ends_turn = true;
        let ended = interpret(&ws, false);
        assert_eq!(
            (ended[1].role, ended[1].basis, ended[1].settled),
            (SelfId, Basis::AfterAddressee, true)
        );
        // A following word that is no turn end settles it uncertain.
        let next = interpret(&words("K W5AU K1ABC TU"), false);
        assert_eq!((next[1].role, next[1].settled), (Uncertain, true));
    }

    #[test]
    fn role_labels() {
        assert_eq!(SelfId.as_str(), "self_id");
        assert_eq!(Addressee.as_str(), "addressee");
        assert_eq!(RelayedMention.as_str(), "relayed_mention");
        assert_eq!(Uncertain.as_str(), "uncertain");
    }
    fn roles_opt(text: &str, on: bool) -> Vec<Row> {
        rows(&interpret_with_options(
            &words(text),
            &[],
            true,
            Options { contest_names: on },
        ))
    }
    #[test]
    fn contest_name_continues_a_cq_frame_only_with_the_option() {
        for text in [
            "CQ 9A K1ABC",
            "CQ OM K1ABC",
            "CQ 9A TEST K1ABC",
            "CQ 9A CQ 9A K1ABC",
        ] {
            assert!(
                roles_opt(text, true)
                    .iter()
                    .any(|(c, r, t, _)| c == "K1ABC" && *r == SelfId && *t == CQ),
                "{text}"
            );
            assert_eq!(roles_opt(text, false), roles(text, true));
        }
        assert!(roles_opt("CQ 9A K1ABC", false)
            .iter()
            .any(|(c, r, _, _)| c == "K1ABC" && *r == Uncertain));
        for text in ["GM OM K1ABC", "TNX OM DE K1ABC"] {
            assert_eq!(roles_opt(text, true), roles_opt(text, false));
        }
    }
    #[test]
    fn contest_name_before_a_split_call_fragment_is_not_a_filler() {
        for (text, call) in [("CQ 9A 3SMS", "3SMS"), ("CQ OM 3CW", "3CW")] {
            assert!(roles_opt(text, true)
                .iter()
                .all(|(c, r, _, _)| c != call || *r != SelfId));
        }
        for (text, call) in [("CQ 9A 9A1A", "9A1A"), ("CQ 9A 4X1ABC", "4X1ABC")] {
            assert!(roles_opt(text, true)
                .iter()
                .any(|(c, r, t, _)| c == call && *r == SelfId && *t == CQ));
        }
    }
    #[test]
    fn unframed_cq_name_is_not_a_test_self_id() {
        let rows = roles_opt("CQ9A TEST K1ABC", true);
        assert!(rows.iter().any(|(c, r, _, _)| c == "CQ9A" && *r != SelfId));
        assert!(rows
            .iter()
            .any(|(c, r, t, _)| c == "K1ABC" && *r == SelfId && *t == CQ));
        for text in ["TU CQ9A TEST", "CQ CQ9A", "CQ TEST CQ9A"] {
            assert!(roles_opt(text, true)
                .iter()
                .any(|(c, r, t, _)| c == "CQ9A" && *r == SelfId && *t == CQ));
        }
        assert!(roles_opt("CQ7WWA TEST", true)
            .iter()
            .any(|(c, r, t, _)| c == "CQ7WWA" && *r == SelfId && *t == CQ));
        let off = roles_opt("CQ9A TEST K1ABC", false);
        assert!(off
            .iter()
            .any(|(c, r, t, _)| c == "CQ9A" && *r == SelfId && *t == CQ));
    }
    #[test]
    fn contest_names_stay_dxcc_prefixes() {
        for name in crate::context::CONTEST_NAMES {
            assert!(!is_keyword(name));
            assert!(grammar::is_prefixed(&format!("{name}/DL1ABC")));
        }
    }
}
