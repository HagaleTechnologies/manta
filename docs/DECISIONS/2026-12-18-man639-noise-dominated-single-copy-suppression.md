# MAN-639: a single-copy call inside a noise-dominated track is withheld as noiseTrack

Date: 2026-12-18. Ticket
[MAN-639](https://linear.app/hagale/issue/MAN-639): the 2026-12-17 audit
found about nine canonical false spots that were one `DE <call>` copy
inside a track whose decoded text was otherwise E/T noise. Examples:
K8UDH on 20 m at 14037.88 kHz inside `UTTTT TTT TTTT TTT TET`, and N6NT
inside `TTTTTTTT TT T TTT`.

**Status:** accepted. The live-RBN grading of the nine audit spots is
outstanding (see Calibration).

## Problem

A tentative single copy publishes canonically. Every published spot is
stamped `canonical` (MAN-610 slice 1; permissive publication is MAN-624
and has not landed). In the validator, the only single-copy admission
that stays `tentative` is an exemption from the repetition gate: today,
the operator allowlist (`[spot].allowlist`, the Watch List). Station
memory and the signoff self-ID confirm, and every other below-bar
candidate is withheld as `repetition`.

The audit's spots had confidence from 0.20 to 0.72. Good spots span the
same range, so confidence cannot separate them. The quoted K8UDH and
N6NT examples have a majority of E/T noise words around the call.

## Decision

Both of the validator's tentative admission paths, the ordinary path and
the refinement path, gain one gate after the repetition gate. A candidate
is withheld with the new reason `noiseTrack` when all of these hold:

- it would publish as `tentative` under the allowlist exemption;
- it has at most one message-distinct copy counted by the repetition
  gate. A refinement can have zero counted copies when its causal word
  has yet to enter that gate;
- it has a non-beacon spot type;
- the track's retained word window is noise-dominated.

The withhold is counted in `SuppressionCounts::noise_track` and recorded
as a `withheld`/`noiseTrack` decision with the candidate's reps. A
later copy can pass this gate with repetition support or a window
below the noise threshold.

### The counting definition

- A **noise word** is a decoded word whose every character is `E` or `T`.
  This is MAN-619's definition
  ([docs/DECISIONS/2026-12-18-man619-noise-run-attribution.md](2026-12-18-man619-noise-run-attribution.md)).
  No callsign is a noise word, since every callsign carries a digit, and
  prosigns never form word text in the validator, so real copy (`TEST`,
  `CQ`, `R`) never counts.
- The **window** is the track's retained word window (the last 16
  completed words, `WORD_WINDOW`) minus the candidate's own word. Empty
  words are not scored.
- The window is read **when the candidate is decided**: at its own word
  boundary, or when its role settles (the next word, the turn's end or
  the track's close). Words decoded between the copy and that moment
  count, so the window covers the context around the copy, not only
  before it. Noise decoded after the decision cannot retract a published
  spot, and a later copy decides on its own, fresher window.

### The thresholds

The window is noise-dominated when it holds at least three noise words
(`MIN_NOISE_WORDS`) and noise words are a strict majority of the scored
words.

- The floor of three keeps one or two stray noise words from suppressing
  a first copy: a dit read as `E`, or a cut-number `TTT` serial in an
  exchange.
- The strict majority keeps a half-noise track with real framing (`CQ`,
  `DE`, `K`) spotting.

Both are internal constants, like `MAX_PLAUSIBLE_WPM`. No config key
changes.

### Measured on the audit shapes and controls

Validator probe at 920ea9c; `noise/scored` over the window minus the
candidate's word.

| Case | Window words minus candidate | Verdict |
|---|---|---|
| K8UDH audit | `UTTTT TTT TTTT TTT TET DE` | 4/6, suppressed |
| N6NT audit | `TTTTTTTT TT T TTT DE` | 4/5, suppressed |
| Clean CQ (V52) | `CQ CQ DE W1AW K` | 0/5, kept |
| Clean DE (V19) | `DE K` | 0/2, kept |
| Bare call (V20) | none | 0/0, kept |
| Beacon shape | `V V V K5ARH` | 0/4, kept |
| Cut-number serial in exchange | `5NN TTT DE` | 1/3, kept |
| Roger acknowledgments | `R R DE` | 0/3, kept |
| Three E/T words then call | `TTT TTT TTT DE` | 3/4, suppressed |
| Two stray E/T words | `TT E DE` | 2/3, kept |
| Half noise with CQ framing | `CQ TTT TTT TTT DE K` | 3/6, kept (strict majority) |
| KY4GS quoted track | `S5 END8M SB K O KMAR` | 0/6, kept (known limit, below) |

`crates/manta-spot/tests/golden_man639_noise_track.rs` pins the K8UDH
and N6NT shapes, the clean control, the repeated copy in the same noise
track, the two stray noise words, the beacon exemption and the refined
reading.

### What does not consult the gate

- Repetition: two message-distinct copies pass this gate even when an
  allowlisted call still falls below its pattern tier's confirmation bar.
- Station memory and the signoff self-ID: they confirm, so they are never
  `tentative`.
- Fusion (`[spot] repetition_fusion`): a fused spot is always
  `confirmed`, backed by repetition-level support.
- Beacons (ARCHITECTURE §6.4, MAN-28): an NCDXF-style beacon IDs once per
  cycle, and its deferred and allowlisted paths are unchanged.
- The callsign lookup hold (MAN-318) gates spots that already passed
  admission, so it sits downstream.

## Calibration

The 2026-12-16 and 2026-12-17 recordings behind the audit are not in this
container (the corpus is not vendored and `MANTA_CORPUS_BASE_URL` is
unset, as MAN-619's record found). The thresholds are therefore pinned on
synthetic validator probes and the two audit tracks the ticket quotes
verbatim. The probe used allowlisted calls; which admission each audited
spot took is not confirmed from the recordings. A spot admitted by
station memory or the signoff self-ID is `confirmed` and is not affected
by this gate.

The on-air leg, when the recordings are available: replay each audited
recording with `manta decode --json`, grade it with `manta grade` against
the live RBN capture, and compare the nine audit spots and the total
canonical spot count before and after this change. The change keeps
byte-identical output on any replay with no `noiseTrack` withhold, since
the observations summary prints only nonzero reasons.

## Known limit: non-E/T garbage

The KY4GS track (`S5 END8M SB K O KMAR`) holds no E/T noise words, so
this gate keeps it. The quoted excerpt may itself be truncated (the
funnel caps `trackText`), and the recording is unavailable. A broader
garbage classifier would misread the long tail of real CW abbreviations
(`R`, `FB`, `TNX`, `GE`) as noise. Broaden the definition only with the
recordings in hand, and only when a candidate rule suppresses the
garbage tracks there without suppressing any RBN-confirmed first copy on
the same recordings.

## Consequences

- This refines MAN-610 D1's canonical admission by withholding tentative
  non-beacon candidates that meet the copy-count and noise bounds above.
  With MAN-624 unlanded, the validator retains the withheld copy as a
  decision record (reason, reps, evidence) for future permissive output.
- `Reason` gains its eighteenth variant, `noiseTrack`, on the live-state
  wire ([docs/LIVE-STATE.md](../LIVE-STATE.md)). The loss funnel charges
  it to the "lacks evidence" stage: the call passed self-ID and lacked
  sufficient evidence.
- MAN-627 (neighbour leakage) is a different mechanism and is unaffected.
