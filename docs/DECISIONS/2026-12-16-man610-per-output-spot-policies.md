# MAN-610: each output applies a canonical or permissive spot policy, so a local screen sees a call at first copy without sending it to RBN

Date: 2026-12-16. Ticket: MAN-610.

**Status:** accepted. The JSON stream defaults to `permissive`; telnet
defaults to `canonical`; the RBN uplink and PSKReporter are fixed to
`canonical`. Per-policy grading in RBN comparison is not built yet: the
comparator grades canonical spots only (see Consequences).

## Problem

One manta node serves two audiences. The wider spotting network (the RBN
uplink, clusters fed through telnet, PSKReporter) needs few miscopies. The
station's own screen benefits from seeing every plausible call at its first
copy. Before this change one gate, `[spot].validation_level`, decided for
every output: a call below its pattern tier's repetition requirement was
withheld everywhere.

## Decision

1. **One decode, two admission levels.** Every published spot carries
   `policy_level` (`manta_spot::SpotPolicy`). `canonical` is exactly the set
   manta published before MAN-610: the repetition requirement met, or waived
   for an allowlisted call or a beacon, on top of the grammar, cty,
   no-evidence, rival and dedupe checks. `permissive` is a first clean copy
   below the repetition requirement that passed every other check. The
   canonical set does not change, so nothing new reaches RBN.
2. **Promotion, once per level.** The repetition gate re-decides on every
   copy, so the copy that meets the requirement publishes the call again at
   `canonical`. `Dedupe::assess_at` treats a candidate at a strictly higher
   level than every in-window spot stored for its identity as a promotion
   (`Emit`), before the cross-input and repeat rules; same-level and
   lower-level candidates follow those rules unchanged. Each output receives
   a call once at its own level. There are no retraction events.
3. **Per-output defaults.**

   | Output | Policy | Key |
   |---|---|---|
   | JSON/WebSocket stream (`:7301`) | `permissive` | `[server].json_spot_policy` |
   | Telnet, CW and RTTY | `canonical` | `[server].telnet_spot_policy` |
   | RBN uplink | `canonical`, fixed | `[[rbn_uplink]].spot_policy`; `permissive` fails config load |
   | PSKReporter | `canonical`, fixed | none; a permissive spot is dropped with reason `policy` |
   | WSJT-X output | every spot, as before | none; a permissive spot is `tentative`, so it arrives `Low confidence` |
   | RBN comparison | `canonical` | none; see Consequences |

4. **The decoder publishes permissive spots only when an output takes
   them.** `Validator::with_permissive` is on in `manta run` when `[server]`
   has `telnet_spot_policy` or `json_spot_policy` set to `permissive`
   (`spot_server::wants_permissive`). `manta decode`, and `run` without
   `[server]`, publish the canonical set as before, so their output and the
   golden vectors are unchanged apart from the new `policyLevel` field.
5. **Wire.** The JSON stream's `SpotMessage` and CLI JSON both carry
   `policyLevel`; FT8/FT4 spots carry `null` (no repetition evidence).
   CLI JSON keeps `emissionState` for compatibility: every permissive spot
   is `tentative`; a canonical spot is `confirmed`, or `tentative` when its
   requirement was waived.
6. **Occurrence counting.** A permissive publication reads the
   `set dx filter unique` count without adding to it; its canonical
   promotion adds to it.
7. **Relays.** Spots relayed from `[[skimmer_re]]` and `[[wsjtx_relay]]`
   carry no local evidence and are not policy-gated on the uplink
   (MAN-320 D6 unchanged).
8. **Fusion.** When repetition fusion is on and a fused winner exists in the
   same event, a below-bar candidate keeps the pre-MAN-610 order (withheld
   as `repetition`, the fused winner decided after it), so one event never
   publishes a call twice.

## The 97% canonical bar

The canonical bar (precision at or above 97% against RBN) is operational,
not a CI gate: the audio corpus is fetched, not vendored. The MAN-607
record measured canonical at 98.2% on the B2 corpus. Because the canonical
set is unchanged by this decision, that measurement still applies; the live
comparator and `score-against-rbn.py` keep grading the canonical set.

## Consequences

- An operator's own screen (the JSON stream) now shows a call at its first
  clean copy, marked `permissive`, and again when it is confirmed.
- Telnet clients, the RBN uplink and PSKReporter see the same spots as
  before.
- Grading permissive spots separately (a `policy` field on `spotGrade`, a
  `policy` label on the grade families, per-policy lines in `manta grade`)
  is a follow-up. Until then the comparator skips permissive spots, so its
  precision stays the canonical measure.
- `manta_spots_total`, its per-band and per-type families, and `run`'s
  stdout `SPOT:`/`{"spot":…}` lines count every published spot, so with a
  permissive output a call counts once per level. Each line carries its
  level (`policyLevel` in JSON). Per-policy labels on those families follow
  with the grading follow-up.
- Permissive spots share the bus's history ring, the JSON resume history and
  the broadcast channels with canonical ones, so on a busy band those
  bounded buffers fill sooner. A canonical client's `sh/dx N` still means N
  canonical rows (the policy is a selector), but the oldest canonical rows
  age out of the count-bounded ring earlier.
- With `json_spot_policy = "canonical"`, a client's `seq` skips the numbers
  of the permissive spots it is not sent.
- WSJT-X output's canonical option follows the same follow-up.
