//! MAN-637: the sender gap model over a long transmission. Drives the
//! production `GapClassifier` and `SenderTiming::learn_gap` in decoder order
//! (classify or flush, then learn, then refresh the sender boundary) over
//! synthetic gap streams, with a fixed 60 ms dit. Element gaps are not
//! generated: they never reach the long-gap pair or the char/word classes.
//! No text is generated, so the MAN-653 callsign scale is 1.0 throughout.
//!
//! The production rule must keep a 600-word NZ0T-like sender's word gaps
//! apart as well late in the send as early, keep its learned word class on
//! the true spacing, and follow a sender who tightens mid-send without a
//! reset. Two negative controls prove the guard can fail: a test-only
//! replica of the closed MAN-608 confidence gate (PR #696, head 852be6ec),
//! and a model that stops learning. Rationale and the measured table:
//! docs/DECISIONS/2026-12-22-man637-sender-gap-long-run.md.
//!
//! MAN-652: the refresh also hands the classifier the sender's
//! character-gap floor, as `TrackDecoder::observe_gap_in_context` does. The
//! word threshold must never fall below the learned character-gap mean plus
//! 2 standard deviations, a 5-dit gap after an NZ0T-like send must read as
//! a character gap, and narrow senders (WB5NHH-like, K4EWG-like, standard
//! 3/7) must classify every gap as they do without the floor. `NoFloor` is
//! the pre-MAN-652 rule and the negative control. Rationale and the
//! measured table: docs/DECISIONS/2027-01-01-man652-char-gap-floor.md.

use manta_decode::decoder::DecodeConfig;
use manta_decode::timing::{GapClass, GapClassifier, SenderTiming, TimingClass};

/// The fixed dit every gap is measured against.
const DIT_MS: f32 = 60.0;
/// Fixed seeds pooled per measurement.
const SEEDS: u64 = 100;
/// Allowed rise of a late merge rate over the words 0-60 rate, percentage
/// points: about 2.7 standard errors of the pooled difference (MAN-637
/// Decision 2).
const MERGE_TOLERANCE_PCT: f64 = 1.0;
/// Allowed distance of a learned word class from its target, dits.
const TRACK_TOLERANCE_DITS: f64 = 0.5;
/// Stream length, words.
const WORDS: usize = 600;
/// Word at which the tightening stream switches spacing.
const TIGHTEN_AT: usize = 300;
/// The word after which `FrozenAfterWord` stops learning.
const FREEZE_AT: usize = 200;
/// The ticket's single seed (MAN-608 synthetic gap stream).
const TICKET_SEED: u64 = 0x5EED_1234;

/// xorshift64* with Box-Muller: the MAN-608 research generator (Appendix A).
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn uniform(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) / (1u64 << 53) as f64
    }

    fn normal(&mut self, mean: f64, sd: f64) -> f64 {
        let u1 = self.uniform().max(1e-12);
        let u2 = self.uniform();
        mean + sd * (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}

/// A sender's character and word gap distributions, in dits.
#[derive(Clone, Copy)]
struct Spacing {
    char_mean: f64,
    char_sd: f64,
    word_mean: f64,
    word_sd: f64,
}

/// NZ0T-like spacing (MAN-608 research): wide, overlapping classes.
const NZ0T_LIKE: Spacing = Spacing {
    char_mean: 3.95,
    char_sd: 1.02,
    word_mean: 8.61,
    word_sd: 2.03,
};

/// WB5NHH-like spacing (MAN-652): narrow character gaps, tight and wide
/// word gaps.
const WB5NHH_LIKE: Spacing = Spacing {
    char_mean: 3.12,
    char_sd: 0.34,
    word_mean: 6.13,
    word_sd: 2.32,
};

/// K4EWG-like spacing (MAN-652).
const K4EWG_LIKE: Spacing = Spacing {
    char_mean: 3.19,
    char_sd: 0.39,
    word_mean: 7.16,
    word_sd: 2.09,
};

/// Standard 3/7 spacing with no jitter (MAN-652).
const STANDARD_3_7: Spacing = Spacing {
    char_mean: 3.0,
    char_sd: 0.0,
    word_mean: 7.0,
    word_sd: 0.0,
};

/// MAN-652 AC2: the 5-dit gap after an NZ0T-like send reads as a character
/// gap in at least this many of the `SEEDS` seeds (main: 81).
const FIVE_DIT_CHAR_MIN: usize = 90;

/// The spacing a tightening sender switches to.
const TIGHTENED: Spacing = Spacing {
    char_mean: 2.8,
    char_sd: 0.4,
    word_mean: 5.0,
    word_sd: 0.8,
};

/// One generated gap: its length, whether it is truly a word gap, and the
/// word it closes or sits in.
struct Gap {
    dits: f32,
    is_word: bool,
    word: usize,
}

/// Per word: 2 + (next_u64 % 4) character gaps, then one word gap, each
/// normal and clamped to at least 1.0 dit; `after` from word `switch` on.
fn stream(seed: u64, words: usize, before: Spacing, after: Spacing, switch: usize) -> Vec<Gap> {
    let mut rng = Rng(seed);
    let mut gaps = Vec::new();
    for word in 0..words {
        let s = if word < switch { before } else { after };
        let chars = 2 + (rng.next_u64() % 4) as usize;
        for _ in 0..chars {
            gaps.push(Gap {
                dits: rng.normal(s.char_mean, s.char_sd).max(1.0) as f32,
                is_word: false,
                word,
            });
        }
        gaps.push(Gap {
            dits: rng.normal(s.word_mean, s.word_sd).max(1.0) as f32,
            is_word: true,
            word,
        });
    }
    gaps
}

/// 600 words of NZ0T-like spacing.
fn nz0t_stream(seed: u64) -> Vec<Gap> {
    stream(seed, WORDS, NZ0T_LIKE, NZ0T_LIKE, WORDS)
}

/// A stream maker: one seed's gaps.
type MakeStream = fn(u64) -> Vec<Gap>;

/// 600 words of WB5NHH-like spacing.
fn wb5nhh_stream(seed: u64) -> Vec<Gap> {
    stream(seed, WORDS, WB5NHH_LIKE, WB5NHH_LIKE, WORDS)
}

/// 600 words of K4EWG-like spacing.
fn k4ewg_stream(seed: u64) -> Vec<Gap> {
    stream(seed, WORDS, K4EWG_LIKE, K4EWG_LIKE, WORDS)
}

/// 600 words of standard 3/7 spacing.
fn standard_stream(seed: u64) -> Vec<Gap> {
    stream(seed, WORDS, STANDARD_3_7, STANDARD_3_7, WORDS)
}

/// 600 words, NZ0T-like until word 300, then `TIGHTENED`.
fn tightening_stream(seed: u64) -> Vec<Gap> {
    stream(seed, WORDS, NZ0T_LIKE, TIGHTENED, TIGHTEN_AT)
}

/// The fixed seeds every pooled measurement uses.
fn seeds() -> impl Iterator<Item = u64> {
    (0..SEEDS).map(|i| 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(i + 1) | 1)
}

#[derive(Clone, Copy, Debug)]
enum Rule {
    /// `SenderTiming::learn_gap`, as `TrackDecoder::observe_gap` calls it.
    Production,
    /// Test-only replica of PR #696 (head 852be6ec, closed unmerged): the
    /// posterior decides gaps of 2 dits or more once the model is ready,
    /// and trains a char label only at P(word) <= 0.30 and a word label
    /// only at P(word) >= 0.70 (MAN-608 AC5), flushed gaps included.
    Man608Gated,
    /// Production until this word, then nothing is learned.
    FrozenAfterWord(usize),
    /// Production without the MAN-652 character-gap floor refresh: the rule
    /// before MAN-652, and the negative control for its guards.
    NoFloor,
}

/// The MAN-608 word-gap posterior, rebuilt on the public
/// `SenderTiming::estimates`: log-normal char and word classes, prior
/// P(word) = 0.4, clamped between the two class means. `None` until the
/// model is ready (20 char gaps, 5 word gaps) and separates the classes.
fn man608_posterior(s: &SenderTiming, dits: f32) -> Option<f32> {
    let e = s.estimates(DIT_MS);
    let (c, w) = (e.char_gap?, e.word_gap?);
    if c.n < 20 || w.n < 5 {
        return None;
    }
    let log_class = |mean: f32, var: f32| {
        let m = mean.ln();
        let v = (1.0 + var.max(0.0) / (mean * mean)).ln().max(0.01);
        (m, v)
    };
    let (m_c, v_c) = log_class(c.mean_dits, c.var_dits2);
    let (m_w, v_w) = log_class(w.mean_dits, w.var_dits2);
    let log_odds = |x: f32| {
        0.5 * ((v_c / v_w).ln() + (x - m_c).powi(2) / v_c - (x - m_w).powi(2) / v_w)
            + (0.4f32 / 0.6).ln()
    };
    // `m_c < m_w` only keeps `clamp` from panicking.
    if !(m_c < m_w && log_odds(m_c) < 0.0 && log_odds(m_w) >= 0.0) {
        return None;
    }
    let l = log_odds(dits.ln().clamp(m_c, m_w));
    Some(1.0 / (1.0 + (-l).exp()))
}

/// One gap's result: the word it belongs to, whether it is truly a word
/// gap, whether it was classified `InterWord`, and whether it counts.
struct Record {
    word: usize,
    is_word: bool,
    as_word: bool,
    counted: bool,
}

/// Learned char and word means at one snapshot word.
#[derive(Clone, Copy)]
struct Snapshot {
    word: usize,
    char_dits: Option<f32>,
    word_dits: Option<f32>,
}

/// One rule over one stream.
struct Outcome {
    records: Vec<Record>,
    snapshots: Vec<Snapshot>,
    /// Gaps whose MAN-608 posterior fell inside (0.30, 0.70).
    ambiguous_seen: u32,
    /// Of those, how many trained their label.
    ambiguous_trained: u32,
    /// MAN-652: refreshes after which the learned character class held at
    /// least `CHAR_GAP_FLOOR_MIN_COUNT` gaps.
    floor_checks: u32,
    /// Of those, how many left the unscaled word threshold below the
    /// learned character-gap mean plus 2 standard deviations.
    floor_violations: u32,
    /// The classifier and the model after the last gap.
    classifier: GapClassifier,
    sender: SenderTiming,
}

/// The learned character-gap count the floor waits for (MAN-652,
/// `CHAR_GAP_FLOOR_MIN_COUNT` in `timing.rs`).
const FLOOR_MIN_COUNT: u32 = 20;

/// The learned character-gap mean plus 2 standard deviations, from the
/// public estimates, once `FLOOR_MIN_COUNT` character gaps are learned. No
/// gap in this harness is protected by the callsign raise, so the
/// character class is the floor's class.
fn learned_two_sd(sender: &SenderTiming) -> Option<f32> {
    let c = sender.estimates(DIT_MS).char_gap?;
    (c.n >= FLOOR_MIN_COUNT).then(|| c.mean_dits + 2.0 * c.var_dits2.max(0.0).sqrt())
}

/// Whether `cl`'s unscaled word threshold is at least `dits`, probed on a
/// clone so the pair does not move: a gap just below `dits` is not a word
/// gap.
fn threshold_at_least(cl: &GapClassifier, dits: f32) -> bool {
    let probe = dits - 1e-3;
    cl.clone().classify(probe * DIT_MS, DIT_MS) != GapClass::InterWord
}

/// The unscaled word threshold of `cl`, in dits, to 0.001 dit: the shortest
/// gap a clone classifies `InterWord`, by bisection.
fn threshold_dits(cl: &GapClassifier) -> f32 {
    let (mut lo, mut hi) = (2.0f32, 20.0f32);
    while hi - lo > 1e-3 {
        let mid = 0.5 * (lo + hi);
        if cl.clone().classify(mid * DIT_MS, DIT_MS) == GapClass::InterWord {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

/// Run `rule` over `gaps` in decoder order. `snapshot_words` lists the word
/// indices at whose first gap the learned means are recorded; the
/// end-of-stream means are recorded under the stream's word count.
fn run(rule: Rule, gaps: &[Gap], snapshot_words: &[usize]) -> Outcome {
    let flush_nominal = DecodeConfig::default().flush_gap_dits;
    let words = gaps.last().map_or(0, |g| g.word + 1);
    let mut cl = GapClassifier::new();
    let mut sender = SenderTiming::new();
    let mut out = Outcome {
        records: Vec::with_capacity(gaps.len()),
        snapshots: Vec::new(),
        ambiguous_seen: 0,
        ambiguous_trained: 0,
        floor_checks: 0,
        floor_violations: 0,
        classifier: GapClassifier::new(),
        sender: SenderTiming::new(),
    };
    let snap = |sender: &SenderTiming, word: usize| Snapshot {
        word,
        char_dits: sender.mean_dits(TimingClass::CharGap),
        word_dits: sender.mean_dits(TimingClass::WordGap),
    };
    let (mut true_chars, mut true_words) = (0u32, 0u32);
    let mut last_word = None;
    for g in gaps {
        // 1. Snapshot at the first gap of a listed word.
        if last_word != Some(g.word) {
            last_word = Some(g.word);
            if snapshot_words.contains(&g.word) {
                out.snapshots.push(snap(&sender, g.word));
            }
        }
        // 2. A gap counts once 30 true char gaps and 5 true word gaps
        //    precede it.
        let counted = true_chars >= 30 && true_words >= 5;
        // 3. Flush or classify, as the decoder does.
        let flush = cl.flush_threshold_dits(flush_nominal);
        let flushed = g.dits >= flush;
        let mut class = if flushed {
            cl.observe_flushed(flush * DIT_MS, DIT_MS);
            GapClass::InterWord
        } else {
            cl.classify(g.dits * DIT_MS, DIT_MS)
        };
        // 4. The MAN-608 posterior decides non-flushed gaps of 2+ dits.
        let p = match rule {
            Rule::Man608Gated if g.dits >= 2.0 => man608_posterior(&sender, g.dits),
            _ => None,
        };
        if let (Some(p), false) = (p, flushed) {
            class = if p >= 0.5 {
                GapClass::InterWord
            } else {
                GapClass::InterChar
            };
        }
        // 5. Record and advance the true counts.
        out.records.push(Record {
            word: g.word,
            is_word: g.is_word,
            as_word: class == GapClass::InterWord,
            counted,
        });
        if g.is_word {
            true_words += 1;
        } else {
            true_chars += 1;
        }
        // 6. Decide whether this gap trains.
        let learn = match (rule, p) {
            (Rule::Production | Rule::NoFloor, _) => true,
            (Rule::Man608Gated, Some(p)) => match class {
                GapClass::InterWord => p >= 0.70,
                GapClass::InterChar => p <= 0.30,
                GapClass::InterElement => true,
            },
            (Rule::Man608Gated, None) => true,
            (Rule::FrozenAfterWord(n), _) => g.word < n,
        };
        if let Some(p) = p {
            if p > 0.30 && p < 0.70 {
                out.ambiguous_seen += 1;
                if learn {
                    out.ambiguous_trained += 1;
                }
            }
        }
        // 7. Learn, then refresh the sender boundary unless it was a pause.
        //    MAN-652: and the character-gap floor, as
        //    `TrackDecoder::observe_gap_in_context` does (every gap here is
        //    unprotected, so `learn_gap` is the decoder's call).
        if learn && sender.learn_gap(class, g.dits * DIT_MS, DIT_MS) {
            cl.set_sender_word_dits(sender.sender_word_dits());
            if !matches!(rule, Rule::NoFloor) {
                cl.set_char_gap_floor(sender.char_gap_floor_dits());
            }
            // 8. MAN-652: the threshold stays above the learned two-sd tail.
            if let Some(two_sd) = learned_two_sd(&sender) {
                out.floor_checks += 1;
                out.floor_violations += u32::from(!threshold_at_least(&cl, two_sd));
            }
        }
    }
    out.snapshots.push(snap(&sender, words));
    out.classifier = cl;
    out.sender = sender;
    out
}

/// Errors and counted gaps of one kind over a word range.
#[derive(Clone, Copy, Default)]
struct Count {
    errors: u64,
    counted: u64,
}

impl Count {
    fn pct(self) -> f64 {
        if self.counted == 0 {
            0.0
        } else {
            100.0 * self.errors as f64 / self.counted as f64
        }
    }
}

/// Merges (true word gaps not classified `InterWord`) in words `[a, b)`.
fn merges(outcomes: &[Outcome], a: usize, b: usize) -> Count {
    let mut c = Count::default();
    for r in outcomes.iter().flat_map(|o| &o.records) {
        if r.counted && r.is_word && (a..b).contains(&r.word) {
            c.counted += 1;
            c.errors += u64::from(!r.as_word);
        }
    }
    c
}

/// Splits (true char gaps classified `InterWord`) in words `[a, b)`.
fn splits(outcomes: &[Outcome], a: usize, b: usize) -> Count {
    let mut c = Count::default();
    for r in outcomes.iter().flat_map(|o| &o.records) {
        if r.counted && !r.is_word && (a..b).contains(&r.word) {
            c.counted += 1;
            c.errors += u64::from(r.as_word);
        }
    }
    c
}

/// The learned mean at snapshot `word`, averaged over every outcome.
fn mean_at(outcomes: &[Outcome], word: usize, pick: fn(&Snapshot) -> Option<f32>) -> f64 {
    let vals: Vec<f64> = outcomes
        .iter()
        .map(|o| {
            let s = o
                .snapshots
                .iter()
                .find(|s| s.word == word)
                .unwrap_or_else(|| panic!("no snapshot at word {word}"));
            f64::from(pick(s).unwrap_or_else(|| panic!("class unlearned at word {word}")))
        })
        .collect();
    vals.iter().sum::<f64>() / vals.len() as f64
}

fn word_at(outcomes: &[Outcome], word: usize) -> f64 {
    mean_at(outcomes, word, |s| s.word_dits)
}

fn char_at(outcomes: &[Outcome], word: usize) -> f64 {
    mean_at(outcomes, word, |s| s.char_dits)
}

/// `rule` over every seed's stream from `make`.
fn pooled(rule: Rule, make: MakeStream, snapshot_words: &[usize]) -> Vec<Outcome> {
    seeds()
        .map(|seed| run(rule, &make(seed), snapshot_words))
        .collect()
}

/// AC1: the production rule's merge rate late in a 600-word NZ0T-like send
/// stays within the tolerance of its words 0-60 rate.
#[test]
fn long_nz0t_transmission_keeps_word_gaps_apart() {
    let o = pooled(Rule::Production, nz0t_stream, &[]);
    let early = merges(&o, 0, 60).pct();
    let bound = early + MERGE_TOLERANCE_PCT;
    let late = merges(&o, 60, WORDS).pct();
    let last = merges(&o, 540, WORDS).pct();
    assert!(
        late <= bound,
        "merges in words 60-600 {late:.2}% exceed words 0-60 {early:.2}% + {MERGE_TOLERANCE_PCT} = {bound:.2}%"
    );
    assert!(
        last <= bound,
        "merges in words 540-600 {last:.2}% exceed words 0-60 {early:.2}% + {MERGE_TOLERANCE_PCT} = {bound:.2}%"
    );
}

/// AC2: the learned word class stays on the true spacing over the send.
#[test]
fn long_nz0t_transmission_tracks_the_word_spacing() {
    let o = pooled(Rule::Production, nz0t_stream, &[60]);
    let w60 = word_at(&o, 60);
    let w600 = word_at(&o, WORDS);
    let truth = NZ0T_LIKE.word_mean;
    assert!(
        (w600 - truth).abs() <= TRACK_TOLERANCE_DITS,
        "word class after 600 words {w600:.2} is more than {TRACK_TOLERANCE_DITS} dits from the true {truth}"
    );
    assert!(
        (w600 - w60).abs() <= TRACK_TOLERANCE_DITS,
        "word class after 600 words {w600:.2} drifted more than {TRACK_TOLERANCE_DITS} dits from {w60:.2} after 60"
    );
}

/// AC3: a sender who tightens at word 300 is followed without a reset (the
/// harness has no reset path).
#[test]
fn sender_who_tightens_is_followed_without_a_reset() {
    let o = pooled(Rule::Production, tightening_stream, &[360]);
    let w360 = word_at(&o, 360);
    let target = TIGHTENED.word_mean;
    let early = merges(&o, 0, 60).pct();
    let bound = early + MERGE_TOLERANCE_PCT;
    let after = merges(&o, 360, WORDS).pct();
    assert!(
        (w360 - target).abs() <= TRACK_TOLERANCE_DITS,
        "word class after word 360 {w360:.2} is more than {TRACK_TOLERANCE_DITS} dits from the new {target}"
    );
    assert!(
        after <= bound,
        "merges in words 360-600 {after:.2}% exceed words 0-60 {early:.2}% + {MERGE_TOLERANCE_PCT} = {bound:.2}%"
    );
}

/// AC4: the MAN-608 confidence gate keeps ambiguous gaps from training
/// their own label, and the guard fails it: its merges drift up and its
/// word class settles further from the truth than production's.
#[test]
fn man608_far_side_training_fails_the_long_run_guard() {
    let gated = pooled(Rule::Man608Gated, nz0t_stream, &[]);
    let seen: u32 = gated.iter().map(|o| o.ambiguous_seen).sum();
    let trained: u32 = gated.iter().map(|o| o.ambiguous_trained).sum();
    assert!(seen > 0, "the replica saw no ambiguous gap");
    assert_eq!(trained, 0, "{trained} of {seen} ambiguous gaps trained");

    let early = merges(&gated, 0, 60).pct();
    let bound = early + MERGE_TOLERANCE_PCT;
    let late = merges(&gated, 60, WORDS).pct();
    assert!(
        late > bound,
        "the MAN-608 replica's merges in words 60-600 {late:.2}% stay within words 0-60 {early:.2}% + {MERGE_TOLERANCE_PCT} = {bound:.2}%; the guard cannot see the drift"
    );

    let production = pooled(Rule::Production, nz0t_stream, &[]);
    let truth = NZ0T_LIKE.word_mean;
    let gated_off = (word_at(&gated, WORDS) - truth).abs();
    let production_off = (word_at(&production, WORDS) - truth).abs();
    assert!(
        gated_off > production_off,
        "the MAN-608 replica's word class is {gated_off:.2} dits off the true {truth}, production's {production_off:.2}"
    );
}

/// AC4: a model that stops learning after word 200 fails both tightening
/// bounds, so AC3 cannot pass on a frozen model.
#[test]
fn a_model_that_stops_learning_fails_the_tightening_guard() {
    let o = pooled(Rule::FrozenAfterWord(FREEZE_AT), tightening_stream, &[360]);
    let w360 = word_at(&o, 360);
    let target = TIGHTENED.word_mean;
    let early = merges(&o, 0, 60).pct();
    let bound = early + MERGE_TOLERANCE_PCT;
    let after = merges(&o, 360, WORDS).pct();
    assert!(
        (w360 - target).abs() > TRACK_TOLERANCE_DITS,
        "a frozen model's word class after word 360 {w360:.2} is within {TRACK_TOLERANCE_DITS} dits of {target}"
    );
    assert!(
        after > bound,
        "a frozen model's merges in words 360-600 {after:.2}% stay within words 0-60 {early:.2}% + {MERGE_TOLERANCE_PCT} = {bound:.2}%"
    );
}

/// MAN-652 AC2a: over 100 NZ0T-like sends, once the floor is set, the
/// unscaled word threshold never falls below the learned character-gap
/// mean plus 2 standard deviations, at any gap. The pre-MAN-652 rule does.
#[test]
fn nz0t_boundary_never_cuts_into_learned_char_gaps() {
    let o = pooled(Rule::Production, nz0t_stream, &[]);
    let checks: u32 = o.iter().map(|o| o.floor_checks).sum();
    let violations: u32 = o.iter().map(|o| o.floor_violations).sum();
    assert!(checks > 0, "the floor was never checked");
    assert_eq!(
        violations, 0,
        "{violations} of {checks} refreshes left the word threshold below the learned char-gap mean + 2 sd"
    );
    let control = pooled(Rule::NoFloor, nz0t_stream, &[]);
    let control_violations: u32 = control.iter().map(|o| o.floor_violations).sum();
    assert!(
        control_violations > 0,
        "the pre-MAN-652 rule never cut into the learned char gaps; the guard cannot fail"
    );
}

/// How many outcomes' final classifier reads a fresh 5.0-dit gap as a
/// character gap.
fn five_dit_char_count(outcomes: &[Outcome]) -> usize {
    outcomes
        .iter()
        .filter(|o| o.classifier.clone().classify(5.0 * DIT_MS, DIT_MS) == GapClass::InterChar)
        .count()
}

/// MAN-652 AC2b (Scenario 1 in the production loop): after a 600-word
/// NZ0T-like send, a 5-dit gap from him is a character gap in at least 90
/// of 100 seeds. The pre-MAN-652 rule falls short.
#[test]
fn nz0t_five_dit_gap_reads_as_a_char_gap() {
    let o = pooled(Rule::Production, nz0t_stream, &[]);
    let chars = five_dit_char_count(&o);
    assert!(
        chars >= FIVE_DIT_CHAR_MIN,
        "a 5-dit gap is a char gap in {chars} of {SEEDS} seeds, want >= {FIVE_DIT_CHAR_MIN}"
    );
    let control = five_dit_char_count(&pooled(Rule::NoFloor, nz0t_stream, &[]));
    assert!(
        control < FIVE_DIT_CHAR_MIN,
        "the pre-MAN-652 rule already reads 5 dits as a char gap in {control} seeds; the guard cannot fail"
    );
}

/// MAN-652 AC3 (Scenario 3 at gap level): for narrow senders the floor
/// sits below the threshold already in force, so every gap of every seed
/// classifies exactly as without it.
#[test]
fn narrow_senders_are_unchanged_by_the_char_gap_floor() {
    let senders: [(&str, MakeStream); 3] = [
        ("WB5NHH-like", wb5nhh_stream),
        ("K4EWG-like", k4ewg_stream),
        ("standard 3/7", standard_stream),
    ];
    for (name, make) in senders {
        let mut compared = 0usize;
        for seed in seeds() {
            let gaps = make(seed);
            let with = run(Rule::Production, &gaps, &[]);
            let without = run(Rule::NoFloor, &gaps, &[]);
            assert_eq!(with.records.len(), without.records.len());
            for (i, (a, b)) in with.records.iter().zip(&without.records).enumerate() {
                assert_eq!(
                    a.as_word, b.as_word,
                    "{name} seed {seed:#X} gap {i} ({:.2} dits, word {}): the floor changed its class",
                    gaps[i].dits, gaps[i].word
                );
                compared += 1;
            }
            assert_eq!(with.floor_violations, 0, "{name} seed {seed:#X}");
        }
        assert!(compared > 0, "{name}: no gap compared");
    }
}

/// MAN-652: print the per-sender table the MAN-652 decision record
/// carries: the end-of-send word threshold (p10 / median / p90), the seeds
/// whose 5-dit gap reads as a character gap, the learned character class
/// and floor, and merge and split rates, with and without the floor.
/// `cargo test -p manta-decode --locked --test man637_sender_long_run
/// measure_char_gap_floor -- --ignored --nocapture`
#[test]
#[ignore = "measurement: prints the MAN-652 decision record's floor table"]
fn measure_char_gap_floor() {
    println!(
        "| Sender (600 words) | rule | threshold p10 / median / p90 (dits) | 5-dit gap is char | learned char | floor mean | merge % / split % |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- |");
    let senders: [(&str, MakeStream); 4] = [
        ("NZ0T", nz0t_stream),
        ("WB5NHH", wb5nhh_stream),
        ("K4EWG", k4ewg_stream),
        ("3/7", standard_stream),
    ];
    for (name, make) in senders {
        for (rule_name, rule) in [("floor", Rule::Production), ("no floor", Rule::NoFloor)] {
            let o = pooled(rule, make, &[]);
            let mut thr: Vec<f32> = o.iter().map(|o| threshold_dits(&o.classifier)).collect();
            thr.sort_by(f32::total_cmp);
            let pick = |q: f64| thr[((thr.len() - 1) as f64 * q).round() as usize];
            let n = o.len() as f64;
            let (mut cm, mut csd, mut floor) = (0.0f64, 0.0f64, 0.0f64);
            let mut floors = 0usize;
            for x in &o {
                let c = x
                    .sender
                    .estimates(DIT_MS)
                    .char_gap
                    .expect("char class learned");
                cm += f64::from(c.mean_dits);
                csd += f64::from(c.var_dits2.max(0.0).sqrt());
                if let Some(f) = x.sender.char_gap_floor_dits() {
                    floor += f64::from(f);
                    floors += 1;
                }
            }
            println!(
                "| {name} | {rule_name} | {:.2} / {:.2} / {:.2} | {} of {SEEDS} | {:.2} ± {:.2} | {:.2} | {:.2} / {:.2} |",
                pick(0.1),
                pick(0.5),
                pick(0.9),
                five_dit_char_count(&o),
                cm / n,
                csd / n,
                if floors == 0 { f64::NAN } else { floor / floors as f64 },
                merges(&o, 0, WORDS).pct(),
                splits(&o, 0, WORDS).pct(),
            );
        }
    }
}

/// AC6: print the table the MAN-637 decision record carries.
/// `cargo test -p manta-decode --locked --test man637_sender_long_run
/// measure_sender_gap_rules -- --ignored --nocapture`
#[test]
#[ignore = "measurement: prints the MAN-637 decision record's guard table"]
fn measure_sender_gap_rules() {
    println!(
        "| Rule | merge % 0-60 / 60-600 / 540-600 | split % 0-60 / 60-600 | word@60 / word@600, char@600 | tightening: word@360, merge % 300-360 / 360-600 |"
    );
    println!("| --- | --- | --- | --- | --- |");
    for (name, rule) in [
        ("Production", Rule::Production),
        ("NoFloor", Rule::NoFloor),
        ("Man608Gated", Rule::Man608Gated),
        ("FrozenAfterWord(200)", Rule::FrozenAfterWord(FREEZE_AT)),
    ] {
        let o = pooled(rule, nz0t_stream, &[60]);
        let t = pooled(rule, tightening_stream, &[360]);
        println!(
            "| {name} | {:.2} / {:.2} / {:.2} | {:.2} / {:.2} | {:.2} / {:.2}, {:.2} | {:.2}, {:.1} / {:.1} |",
            merges(&o, 0, 60).pct(),
            merges(&o, 60, WORDS).pct(),
            merges(&o, 540, WORDS).pct(),
            splits(&o, 0, 60).pct(),
            splits(&o, 60, WORDS).pct(),
            word_at(&o, 60),
            word_at(&o, WORDS),
            char_at(&o, WORDS),
            word_at(&t, 360),
            merges(&t, 300, 360).pct(),
            merges(&t, 360, WORDS).pct(),
        );
    }
    let single = [run(Rule::Production, &nz0t_stream(TICKET_SEED), &[])];
    let (m_early, m_late, m_all) = (
        merges(&single, 0, 60),
        merges(&single, 60, WORDS),
        merges(&single, 0, WORDS),
    );
    let s_all = splits(&single, 0, WORDS);
    println!(
        "Production on seed {TICKET_SEED:#X} alone: merges {}/{} in words 0-60, {}/{} in words 60-600 and {}/{} overall ({:.1}%); splits {}/{} ({:.1}%)",
        m_early.errors,
        m_early.counted,
        m_late.errors,
        m_late.counted,
        m_all.errors,
        m_all.counted,
        m_all.pct(),
        s_all.errors,
        s_all.counted,
        s_all.pct(),
    );
}
