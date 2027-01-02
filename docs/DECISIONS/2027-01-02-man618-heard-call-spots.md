# MAN-618: a call heard bare and repeatedly on one track spots as a permissive `heard` spot (`[spot] heard_call_copies`)

Date: 2027-01-02. Ticket: MAN-618. Related: MAN-610 (policy levels),
MAN-635 (W1AW at permissive), MAN-673 (misread hold), MAN-684
(`known_call_copies`), the 2026-12-16 station-memory record.

**Status:** accepted. `[spot] heard_call_copies` is off by default (`0`).
`4` is the recommended value. A heard spot is permissive only: no canonical
output carries it.

## Problem

RBN publishes `DX`-type spots for stations heard in a QSO, not only for
stations calling CQ. manta spots only calls that identify themselves in a
CQ or DE frame. A call sent repeatedly but never framed, such as `W3VD
W3VD` answering a POTA station (five copies on one track, 2026-12-16,
20 m), is recorded as a `notCandidate` with role `uncertain` and is never
spotted.

The ticket measured the cost offline on the B2 recording
(`tools/simmem.py --rule B`, not in this repository). Spotting MASTER.SCP
calls heard 3 or more times on one track within 5 minutes adds about 33
RBN-matched spots and about 100 unmatched ones (precision 98% to 79%).
Four copies within 10 minutes adds 16 matched and 46 unmatched (88%). Many
unmatched spots are probably real callers RBN never spotted, but RBN cannot
confirm them. The 2026-12-16 station-memory record measured 54 to 88%
precision for spotting unframed calls and concluded that "a
permissive-only option is a follow-up at most"
([2026-12-16-station-memory-and-bust-suppression.md](2026-12-16-station-memory-and-bust-suppression.md)).
That precision is why the spot is permissive only.

## Reproduction

At `58f43eb`, with `W3VD` on the SCP, four bare `W3VD` copies 120 s apart
on one track gave no spot and no decision under both `strict` and
`every_copy`. The not-candidate counts were four `uncertain`. The control,
`DE W3VD K` twice, gave a canonical `de` spot. End to end, synthesized IQ
(22 WPM, offset 5 kHz, 96 kS/s, `W3VD` added to the bundled SCP) through
`decode_samples` put four bare sends 8 s apart on one track and decoded
them exactly, with no spot.

## Decisions

**D1. The key.** `[spot] heard_call_copies`: an integer, 0 = off (the
default), otherwise 3 to 10. Values 1, 2 and 11 and up fail config load
with "heard_call_copies must be 0 (off) or 3 to 10, got N". It is
restart-only (`run`, `soak`, `doctor`, `decode`) and
`MANTA_SPOT_HEARD_CALL_COPIES` overrides the file. The docs recommend 4,
the ticket's higher-precision rule (88% on B2). The floor is 3 because 3
copies measured 79%, and 2 copies would admit every doubled call (`W3VD
W3VD`) from a single transmission under `every_copy`. The window is the
constant `HEARD_WINDOW_SECONDS = 600` in `crates/manta-spot/src/memory.rs`,
with inclusive bounds: copies spanning exactly 600 s spot, and copies
spanning 603 s do not. The key is unrelated to `calls_heard_path`.

**D2. What counts as a copy.** A settled word on one track whose latched
role is `uncertain` with no frame, whose text is on the current MASTER.SCP,
and which is not allowlisted. These never count: an addressee, a relayed
mention, the `TU <call>` sign-off self-ID, corrected occurrences, a word the
power-step guard suppressed, and a slash-blocked word. Each word is
recorded once. Copies are counted with the repetition gate's message rule
(`gate::message_distinct_indices`), using the configured `repetition_count`
word gap (3 for `strict`, 1 for `every_copy`) and the 60 s gap, as
`known_call_copies` counts (MAN-684). Copies live per track: they end when
the track closes, are not carried across a track merge, and are pruned to
the window at each new copy. Copies on two tracks never combine, following
the ticket's "on one track". SCP membership is read at each copy, so a list
refresh applies to later copies. Allowlisted calls are excluded because
they already spot as `unknown`.

**D3. Evaluation.** The copy that reaches the threshold, and each later
copy, becomes a `heard` candidate, evaluated in this order: blocklist,
notch, grammar, `cty.dat`, acoustic evidence (`noEvidence`), bust (a
read-only check), a read-only check of the main dedupe (a call already
spotted within 600 s and 300 Hz gives `dedupe`), then a separate heard
dedupe (600 s, 300 Hz). The spot is `heard`, `permissive`, `confirmed`,
with the call's confidence plus the SCP boost and the track's RST and
`QRL?` annotations, and it goes through the callsign lookup when that is
on. The decision is `withheld`/`heard`, as W1AW's permissive-only admission
is `withheld`/`w1aw`, with `reps` the copy count and `requiredReps`
`heard_call_copies`. A heard spot enters neither the bust ledger nor the
misread activity ledger. Heard evaluation never writes the repetition
gate, the fusion lattice, station memory, known-call memory, sign-off
memory or the main dedupe. The invariant: turning the key on changes no
non-heard spot.

**D4. Labels.** `SpotType::Heard`: JSON `"heard"`, human `HEARD` (`SPOT:
W3VD (HEARD) ...`), metric and funnel label `heard`. The RBN line label is
`DX`, RBN's own type for a station heard in a QSO; no canonical path
reaches it. `Reason::Heard` has label `heard` and is the 21st reason, so
`manta_candidate_decisions_total` has 22 series; the loss funnel reads it
as a withhold.

**D5. Bus guard.** `SpotBus::publish` treats a `heard` spot as permissive
whatever its `policy_level`, for both canonical and JSON routing. This is
defence in depth for the ticket's "never sent to the canonical uplink"; the
validator already caps the level.

**D6. Ensemble.** An `[ensemble]` member's heard spot passes at permissive
without joining an agreement cluster, so a heard spot never counts toward
`agree`. As in the validator, a call the stage already published nearby
withholds the heard report (a read-only check of the stage's dedupe), and
heard reports have their own dedupe, so a heard report never changes how a
framed report is judged. `heard_call_copies` is a `[spot]` tuning key a
member profile may set.

**D7. WSJT-X.** No change: local WSJT-X prints a heard spot as `DE <call>`,
like every other non-CQ type.

**D8. CHANGELOG.** Under `Unreleased` / `Added`, as MAN-684's opt-in key was.

**D9. This record** holds D1 to D8 and the evidence.

## Where a heard spot goes

| Output | Heard spot? |
|---|---|
| CLI `--json` (`"spotType":"heard"`, `"policyLevel":"permissive"`) and the human `SPOT:` line | yes |
| local WSJT-X (permissive subscription), as `DE <call>` | yes |
| `:7301` with `json_spot_policy = "permissive"` (the stream has no type field) | yes |
| `:7301` default (`"canonical"`) | no |
| telnet, `sh/dx`, the RBN uplink (even with `spot_types = "all"`), RBN compare, PSKReporter | no |

## Prototype results

A throwaway prototype of D2 and D3 (`every_copy`, threshold 4 unless
stated):

- 4 bare copies 120 s apart: one heard spot at the fourth copy, decision
  `withheld`/`heard`, `reps` 4, `requiredReps` 4.
- 3 copies: nothing. Copies spanning exactly 600 s: spotted; 603 s: nothing.
  An unlisted call: nothing.
- `W3VD W3VD` twice plus `W3VD`, 60 s apart: heard; a fifth copy `dedupe`.
  The same 20 s apart under `strict`: nothing (count 2).
- `strict`, 4 bare then 2 `DE W3VD K`: the same canonical `de` spot with the
  key on and off, and no heard spot. `every_copy`: heard at the fourth
  copy, then the canonical `de` spot at the same time as with the key off.
- 2 `DE` then 4 bare: the canonical spot, and the heard copy `dedupe`.
- `W3VD DE K4XYZ` four times: no heard spot; `K4XYZ` spots canonically.
- End to end: the synthesized IQ above gave the heard spot at the fourth
  copy (t = 36.2 s).
- V8 50-signal pileup with its calls on the SCP: the non-heard spots with
  the key at 3 and 4 equal those with the key off; no heard spot appeared.

## Not done

- No run against B2 or the 2026-12-16 recording; the precision figures are
  the ticket's and are not regraded here.
- No spot type field on spots.v1 / `:7301` (a dispensa ADR-0011 change), no
  `heard_window_s` key, and no combining of copies across tracks or with
  station memory.
