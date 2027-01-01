//! MAN-608: per-sender word-gap regression fixtures, replayed without audio.
//!
//! Each `tests/data/man608/*.keys` fixture is one recorded track's raw key
//! decisions (`manta decode --json --key-transitions`, legacy engine),
//! exported from two 40 m captures; `tests/data/man608/README.md` has their
//! provenance and trimming. The replay feeds a two-level envelope holding
//! each recorded decision through `TrackDecoder::push_envelope`: the
//! production demod, debounce, speed tracking, gap classification and beam,
//! with one fresh decoder per recorded decoder segment, exactly as the
//! engine leases one per DORMANT wake. Every replay first proves it
//! reproduces the recorded decisions hop for hop.
//!
//! The expectations are what a human reads on air, per fixture. The NZ0T
//! fixtures hold the copies PR #696 (head 852be6ec) split as `NZ0 T` while
//! main decoded them whole; main passes them, 852be6ec fails them. Cases
//! main also gets wrong are `#[ignore]`d with the reason, as targets.

use manta_decode::decoder::{DecodeConfig, TrackDecoder};
use manta_decode::events::DecoderEvent;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Input samples per 375 Hz decoder hop at the captures' 96 kS/s.
const HOP_SAMPLES: u64 = 256;
/// Input sample rate of both captures.
const FS: f64 = 96_000.0;
/// Replay envelope levels: key down, key up. Any pair at least 6 dB apart
/// with no level in between yields the same decisions; the fidelity check
/// proves it per fixture.
const KEY_DOWN: f32 = 1.0;
const KEY_UP: f32 = 0.02;

/// One recorded decoder: its first decided hop's sample counter, how many
/// hops it was fed, and its decisions as (hop offset, key down).
struct Segment {
    start: u64,
    hops: u64,
    transitions: Vec<(u64, bool)>,
}

fn load(name: &str) -> Vec<Segment> {
    let path: PathBuf = [
        env!("CARGO_MANIFEST_DIR"),
        "tests",
        "data",
        "man608",
        &format!("{name}.keys"),
    ]
    .iter()
    .collect();
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let mut segs: Vec<Segment> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        let num = |s: &str| -> u64 {
            s.parse()
                .unwrap_or_else(|e| panic!("{name}: bad number {s:?}: {e}"))
        };
        match f.as_slice() {
            ["segment", start, hops] => segs.push(Segment {
                start: num(start),
                hops: num(hops),
                transitions: Vec::new(),
            }),
            [hop, key] => {
                let seg = segs
                    .last_mut()
                    .unwrap_or_else(|| panic!("{name}: transition before a segment"));
                seg.transitions.push((num(hop), num(key) == 1));
            }
            _ => panic!("{name}: bad line {line:?}"),
        }
    }
    assert!(!segs.is_empty(), "{name}: no segment");
    segs
}

/// One decoded character with the word boundary state before it.
#[derive(Debug, Clone)]
struct Glyph {
    /// `None` for a prosign (its own word, as `wordscore.py` treats it).
    ch: Option<char>,
    sample_ts: u64,
}

/// A replayed decoder segment's character stream: `chars[i]` and whether a
/// word boundary precedes it.
#[derive(Debug, Default)]
struct Stream {
    chars: Vec<Glyph>,
    /// Index `i`: a boundary sits before `chars[i]`.
    bounds: BTreeSet<usize>,
}

impl Stream {
    /// The text with a space at every boundary, prosigns as `|`.
    fn text(&self) -> String {
        let mut s = String::new();
        for (i, g) in self.chars.iter().enumerate() {
            if self.bounds.contains(&i) && !s.is_empty() {
                s.push(' ');
            }
            s.push(g.ch.unwrap_or('|'));
        }
        s
    }

    /// Characters with boundaries removed, prosigns as `|`.
    fn bare(&self) -> String {
        self.chars.iter().map(|g| g.ch.unwrap_or('|')).collect()
    }
}

/// Replays every segment of `name` through a fresh production decoder each
/// and returns one stream per segment. Panics unless the replay reproduces
/// the recorded key decisions exactly.
fn replay(name: &str) -> Vec<Stream> {
    load(name)
        .iter()
        .enumerate()
        .map(|(k, seg)| {
            let cfg = DecodeConfig {
                emit_key_transitions: true,
                ..DecodeConfig::default()
            };
            let mut dec = TrackDecoder::new(1, cfg);
            let mut events = Vec::new();
            let mut next = 0;
            let mut down = false;
            for hop in 0..seg.hops {
                while next < seg.transitions.len() && seg.transitions[next].0 <= hop {
                    down = seg.transitions[next].1;
                    next += 1;
                }
                let a = if down { KEY_DOWN } else { KEY_UP };
                events.extend(dec.push_envelope(a, seg.start + hop * HOP_SAMPLES));
            }
            events.extend(dec.finish());
            let mut replayed = Vec::new();
            let mut stream = Stream::default();
            for e in &events {
                match e {
                    DecoderEvent::KeyTransition {
                        sample_ts,
                        key_down,
                        ..
                    } => replayed.push(((sample_ts - seg.start) / HOP_SAMPLES, *key_down)),
                    DecoderEvent::CharDecoded {
                        glyph, sample_ts, ..
                    } => {
                        let ch = glyph.text_char();
                        if ch.is_none() {
                            stream.bounds.insert(stream.chars.len());
                        }
                        stream.chars.push(Glyph {
                            ch,
                            sample_ts: *sample_ts,
                        });
                        if ch.is_none() {
                            stream.bounds.insert(stream.chars.len());
                        }
                    }
                    DecoderEvent::WordBoundary { .. } => {
                        stream.bounds.insert(stream.chars.len());
                    }
                    _ => {}
                }
            }
            assert_eq!(
                replayed, seg.transitions,
                "{name} segment {k}: the replay must reproduce the recorded key decisions"
            );
            stream
        })
        .collect()
}

/// How one occurrence of a word sits among the boundaries.
#[derive(Debug, Clone, PartialEq)]
struct Copy {
    /// Sample counter of the copy's first character.
    sample_ts: u64,
    /// Offsets inside the word where a boundary falls (a false split).
    inside: Vec<usize>,
    /// A boundary (or the stream edge) on both sides.
    bounded: bool,
    /// Ten characters either side, with boundaries.
    context: String,
}

impl Copy {
    fn unsplit(&self) -> bool {
        self.inside.is_empty()
    }
    fn correct(&self) -> bool {
        self.unsplit() && self.bounded
    }
}

/// Every occurrence of `word` in the de-spaced streams, as `wordscore.py`
/// finds them.
fn copies(streams: &[Stream], word: &str) -> Vec<Copy> {
    let mut out = Vec::new();
    for st in streams {
        let bare: Vec<char> = st.bare().chars().collect();
        let w: Vec<char> = word.chars().collect();
        if bare.len() < w.len() {
            continue;
        }
        for i in 0..=bare.len() - w.len() {
            if bare[i..i + w.len()] != w[..] {
                continue;
            }
            let j = i + w.len();
            let inside = (i + 1..j)
                .filter(|k| st.bounds.contains(k))
                .map(|k| k - i)
                .collect();
            let bounded =
                (i == 0 || st.bounds.contains(&i)) && (j == bare.len() || st.bounds.contains(&j));
            let (lo, hi) = (i.saturating_sub(10), (j + 10).min(bare.len()));
            let context: String = (lo..hi)
                .flat_map(|k| {
                    let sp = (st.bounds.contains(&k) && k > lo).then_some(' ');
                    sp.into_iter().chain(std::iter::once(bare[k]))
                })
                .collect();
            out.push(Copy {
                sample_ts: st.chars[i].sample_ts,
                inside,
                bounded,
                context,
            });
        }
    }
    out
}

/// The copy of `word` whose first character is within 0.5 s of `at_s`
/// (seconds into the capture).
fn copy_at<'a>(all: &'a [Copy], word: &str, at_s: f64) -> &'a Copy {
    let at = (at_s * FS) as i64;
    all.iter()
        .find(|c| (c.sample_ts as i64 - at).abs() <= (FS / 2.0) as i64)
        .unwrap_or_else(|| panic!("no {word} copy near {at_s} s; copies: {all:#?}"))
}

fn report(name: &str, word: &str, all: &[Copy]) -> String {
    all.iter()
        .map(|c| {
            format!(
                "  {name} {word} @{:.2}s inside={:?} bounded={} `{}`",
                c.sample_ts as f64 / FS,
                c.inside,
                c.bounded,
                c.context
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The NZ0T copies main decodes whole on each fixture (seconds into
/// `rp40m_20261216_0045z_clean.cf32`, first character), from the README.
/// Each was split `NZ0 T` by 852be6ec.
const NZ0T_WHOLE: &[(&str, &[f64])] = &[
    ("nz0t_t290", &[157.60, 161.83, 166.76, 239.77]),
    ("nz0t_t10828", &[475.76]),
    ("nz0t_t26314", &[1310.65, 1314.94]),
];

/// MAN-608 AC: NZ0T's long intra-call 0->T gap is a character gap on his
/// own spacing. Every copy main decodes whole stays whole, and the fixtures
/// keep at least main's five cleanly bounded copies.
#[test]
fn nz0t_call_is_never_split_at_his_long_char_gap() {
    let mut failures = Vec::new();
    let mut correct = 0;
    let mut listing = Vec::new();
    for (name, whole) in NZ0T_WHOLE {
        let all = copies(&replay(name), "NZ0T");
        listing.push(report(name, "NZ0T", &all));
        correct += all.iter().filter(|c| c.correct()).count();
        for &at in *whole {
            let c = copy_at(&all, "NZ0T", at);
            if !c.unsplit() {
                failures.push(format!(
                    "{name}: NZ0T @{at:.2}s split at {:?}: `{}`",
                    c.inside, c.context
                ));
            }
        }
    }
    let listing = listing.join("\n");
    assert!(
        failures.is_empty(),
        "NZ0T copies split:\n{}\nall copies:\n{listing}",
        failures.join("\n")
    );
    assert!(
        correct >= 5,
        "{correct} cleanly bounded NZ0T copies, want >= 5:\n{listing}"
    );
}

/// The one NZ0T copy on track 25371 is split `NZ0 T` on main and whole
/// on 852be6ec: what a human reads is `NZ0T`.
#[test]
fn nz0t_t25371_copy_is_whole() {
    let all = copies(&replay("nz0t_t25371"), "NZ0T");
    let c = copy_at(&all, "NZ0T", 1241.72);
    assert!(c.correct(), "{}", report("nz0t_t25371", "NZ0T", &all));
}

/// Every NZ0T copy in the fixtures is whole. MAN-698: the two copies
/// that split before the digit (`NZ 0 T`, t290 @211.09 s and t10828
/// @446.40 s) are whole and bounded on both sides. The count guards
/// against a change that loses characters and so loses copies.
#[test]
fn nz0t_every_copy_is_whole() {
    let mut listing = Vec::new();
    let mut split = 0;
    let mut total = 0;
    let mut pre_digit = Vec::new();
    for name in ["nz0t_t290", "nz0t_t10828", "nz0t_t25371", "nz0t_t26314"] {
        let all = copies(&replay(name), "NZ0T");
        total += all.len();
        split += all.iter().filter(|c| !c.unsplit()).count();
        listing.push(report(name, "NZ0T", &all));
        for (fixture, at) in [("nz0t_t290", 211.09), ("nz0t_t10828", 446.40)] {
            if name == fixture {
                pre_digit.push((name, at, copy_at(&all, "NZ0T", at).correct()));
            }
        }
    }
    let listing = listing.join("\n");
    assert_eq!(total, 22, "NZ0T copies:\n{listing}");
    assert_eq!(split, 0, "split NZ0T copies:\n{listing}");
    for (name, at, correct) in pre_digit {
        assert!(correct, "{name} NZ0T @{at:.2}s not bounded:\n{listing}");
    }
}

/// MAN-698 AC3: across all seven fixtures the prefix join changes the
/// replayed text of exactly the two copies main split before the digit
/// (`NZ 0 T` became `NZ0T`). These are those two streams in full.
#[test]
fn replayed_text_changes_only_pre_digit_copies() {
    let text = |name: &str, k: usize| replay(name)[k].text();
    assert_eq!(
        text("nz0t_t290", 1),
        "CQ CQ CQ DE NZ0T CQ CQ CQDENZ0T CQ CQ CQDEN D0T NZ0T NZ0T K"
    );
    assert_eq!(
        text("nz0t_t10828", 0),
        "CQ CQ CQDE NZ0T CQ CQ CQ DE NZ0T CQ CQ CQDENZ0T NZ0T NZ0T K"
    );
}

/// WB5NHH spaces his words tightly (char gap ~3.1, word gap ~6.1 dits):
/// no worse than main -- never split, and main's two cleanly bounded
/// copies stay bounded.
#[test]
fn wb5nhh_call_stays_whole() {
    let all = copies(&replay("wb5nhh_t17211"), "WB5NHH");
    let listing = report("wb5nhh_t17211", "WB5NHH", &all);
    assert_eq!(all.len(), 4, "{listing}");
    assert!(all.iter().all(Copy::unsplit), "{listing}");
    assert!(all.iter().filter(|c| c.correct()).count() >= 2, "{listing}");
}

/// K4EWG (the ft8gaps capture): both copies whole and bounded, as on main.
#[test]
fn k4ewg_call_stays_whole() {
    let all = copies(&replay("k4ewg_t34629"), "K4EWG");
    let listing = report("k4ewg_t34629", "K4EWG", &all);
    assert_eq!(all.len(), 2, "{listing}");
    assert!(all.iter().all(Copy::correct), "{listing}");
}

/// Finds `phrase` (spaces ignored) in the de-spaced streams; returns, per
/// position inside it, whether the decoder put a boundary there, plus the
/// decoded rendering.
fn phrase_breaks(streams: &[Stream], phrase: &str) -> (Vec<(usize, bool)>, String) {
    let bare: String = phrase.split(' ').collect();
    for st in streams {
        let s = st.bare();
        if let Some(i) = s.find(&bare) {
            let breaks: Vec<(usize, bool)> = (1..bare.len())
                .map(|k| (k, st.bounds.contains(&(i + k))))
                .collect();
            let rendered: String = bare
                .chars()
                .enumerate()
                .flat_map(|(k, c)| {
                    let sp = (k > 0 && st.bounds.contains(&(i + k))).then_some(' ');
                    sp.into_iter().chain(std::iter::once(c))
                })
                .collect();
            return (breaks, rendered);
        }
    }
    panic!(
        "`{bare}` not decoded; streams: {:?}",
        streams.iter().map(Stream::text).collect::<Vec<_>>()
    );
}

/// Asserts the breaks named by `must` (as `phrase` positions: a space in
/// `phrase` marks a required break) are present and that no break falls
/// inside any word of `whole` (words of `phrase` that must not split).
fn assert_phrase(name: &str, decoded_as: &str, phrase: &str, must: &[&str], whole: &[&str]) {
    let streams = replay(name);
    let (breaks, rendered) = phrase_breaks(&streams, decoded_as);
    let at = |k: usize| breaks.iter().any(|&(p, b)| p == k && b);
    let bare: String = decoded_as.split(' ').collect();
    let mut problems = Vec::new();
    for m in must {
        // `m` is "LEFT|RIGHT": a break between those two words is required.
        let (l, r) = m.split_once('|').expect("LEFT|RIGHT");
        let pos = bare
            .find(&format!("{l}{r}"))
            .unwrap_or_else(|| panic!("{m} not in {bare}"))
            + l.len();
        if !at(pos) {
            problems.push(format!("missing break {l} | {r}"));
        }
    }
    for w in whole {
        let i = bare.find(w).unwrap_or_else(|| panic!("{w} not in {bare}"));
        for k in i + 1..i + w.len() {
            if at(k) {
                problems.push(format!("break inside {w}"));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "{name}: `{phrase}` decoded as `{rendered}`: {}",
        problems.join("; ")
    );
}

/// `THERE IS A STORM` (ragchew, track 2 @24.3 s). Main reads
/// `THEREIS A STORM`; 852be6ec ran it together as `THEREISASTORM`. Main's
/// correct breaks must stay.
#[test]
fn storm_keeps_mains_breaks() {
    assert_phrase(
        "ragchew_t2",
        "THEREIS A STORM",
        "THERE IS A STORM",
        &["THEREIS|A", "A|STORM"],
        &["STORM"],
    );
}

/// The break main misses in the same phrase.
#[test]
#[ignore = "MAN-608: main and 852be6ec both read `THEREIS` (missing THERE | IS); target for the fix"]
fn storm_there_is_breaks() {
    assert_phrase(
        "ragchew_t2",
        "THERE IS A STORM",
        "THERE IS A STORM",
        &["THERE|IS"],
        &["THERE"],
    );
}

/// `SAY HI TO` (track 2 @94.7 s). Main reads `SAY HITO`; 852be6ec read
/// `SAYHIT O`, losing SAY | HI and splitting inside TO. Main's correct
/// break must stay and no break may fall inside `HI` or `TO`.
#[test]
fn say_hi_to_keeps_mains_breaks() {
    assert_phrase(
        "ragchew_t2",
        "SAY HITO",
        "SAY HI TO",
        &["SAY|HITO"],
        &["SAY", "HI", "TO"],
    );
}

/// The break main misses.
#[test]
#[ignore = "MAN-608: main reads `HITO` and 852be6ec `HIT O` (missing HI | TO); target for the fix"]
fn say_hi_to_hi_to_break() {
    assert_phrase("ragchew_t2", "SAY HI TO", "SAY HI TO", &["HI|TO"], &[]);
}

/// `ANYWAY HAV A SKED` (track 2 @61.1 s). Main reads `ANYWAYHAV ASKEDO...`;
/// 852be6ec fixed it to `ANY WAY HAV A SKED O...`. The fix must keep the
/// breaks before `HAV`, before `A` and before `SKED` (`ANY WAY` vs `ANYWAY`
/// is the sender's own spacing and is not asserted).
#[test]
fn anyway_hav_a_sked_breaks() {
    assert_phrase(
        "ragchew_t2",
        "ANYWAYHAV ASKED",
        "ANYWAY HAV A SKED",
        &["ANYWAY|HAV", "HAV|ASKED", "A|SKED"],
        &["HAV", "SKED"],
    );
}

/// Main's replayed text (`print_replayed_text` on 6b661b0), per fixture
/// segment. MAN-652 keeps every line: on these fixtures the character-gap
/// floor raises the threshold on some gaps but changes the class of none.
const MAIN_TEXT: &[(&str, usize, &str)] = &[
    ("nz0t_t290", 0, "CQ CQ CQ DE NZ0T CQ CQ CQ DE NZ0T CQ CQ CQDE EZ0T NZ0T NZ0T K NI IKE V T EAKENM X CQ CQ CQ DENZGT 2Q CQ CQ DE NG | DENZ0T CQ CQDENZ0T NZ0T NZ0T K"),
    ("nz0t_t290", 1, "CQ CQ CQ DE NZ0T CQ CQ CQDENZ0T CQ CQ CQDEN D0T NZ0T NZ0T K"),
    ("nz0t_t10828", 0, "CQ CQ CQDE NZ0T CQ CQ CQ DE NZ0T CQ CQ CQDENZ0T NZ0T NZ0T K"),
    ("nz0t_t25371", 0, "R R TNX JIM FER TI ENICE QS HPE CUSO MC ES H EY 73 | WA4QKV DE NZ0T | E"),
    ("nz0t_t26314", 0, "CQ CQ CQ DE NZ0T CQ CQ CQ IENZ0T CQ CQ CQDENZ0T NZ0T NZG"),
    ("wb5nhh_t17211", 0, "G QRL? Q' ? QRL | IE S IE CQ CQ CQDEWB5NHH WB5NHH | NT"),
    ("wb5nhh_t17211", 1, "CQCQCQDEWB5NHH WB5NHH | NT"),
    ("k4ewg_t34629", 0, "SE K4EWG FB KANTI ES GREAT TO SEE U TOD"),
    ("k4ewg_t34629", 1, "ET ESUR RSN 5 5 9 5 5 9 BUT BAN"),
    ("k4ewg_t34629", 2, "TAM T AJ M O O M M M M O O T OF THE DAY ES 1I"),
    ("k4ewg_t34629", 3, "AHW CPY KANTI ?VU2GSM DE K4EWG K"),
    ("k4ewg_t34629", 4, "SI YI E"),
    ("ragchew_t2", 0, "EHEE ALL Y: GUYS T WHILE CW ENGHI= V B ANM THEREIS A STORM COMING= WIND P ECKS UG AR:N 8 PO OI PM HERE= ES TSESNOW T OW T OO = ANYWAY HAV A SKEDONTSECOMPUTER SONEED TO GET READY FOR M NIAT ESIAMSURE M: | E CWED EUM OAT H I= SAY HITO I DOI OB THT"),
];

/// MAN-652 AC5: the character-gap floor leaves the replayed text of all
/// seven fixtures byte-identical to main's, and no segment appears or
/// disappears.
#[test]
fn replayed_text_matches_main_on_every_fixture() {
    let mut problems = Vec::new();
    for name in [
        "nz0t_t290",
        "nz0t_t10828",
        "nz0t_t25371",
        "nz0t_t26314",
        "wb5nhh_t17211",
        "k4ewg_t34629",
        "ragchew_t2",
    ] {
        let got: Vec<String> = replay(name).iter().map(Stream::text).collect();
        let want: Vec<&str> = MAIN_TEXT
            .iter()
            .filter(|(n, _, _)| *n == name)
            .map(|&(_, _, t)| t)
            .collect();
        if got.len() != want.len() {
            problems.push(format!(
                "{name}: {} segments, main has {}",
                got.len(),
                want.len()
            ));
        }
        for (k, (g, w)) in got.iter().zip(&want).enumerate() {
            if g != w {
                problems.push(format!("{name}[{k}]:\n  main: {w}\n  got:  {g}"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Diagnostic: prints every fixture's replayed text. `cargo test -p
/// manta-decode --test man608_gap_replay -- --ignored --nocapture print`.
#[test]
#[ignore = "diagnostic printout, not a check"]
fn print_replayed_text() {
    for name in [
        "nz0t_t290",
        "nz0t_t10828",
        "nz0t_t25371",
        "nz0t_t26314",
        "wb5nhh_t17211",
        "k4ewg_t34629",
        "ragchew_t2",
    ] {
        for (k, st) in replay(name).iter().enumerate() {
            println!("{name}[{k}]: {}", st.text());
        }
    }
}
