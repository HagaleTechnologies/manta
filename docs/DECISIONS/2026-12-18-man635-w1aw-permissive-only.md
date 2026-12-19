# MAN-635: W1AW is admissible at permissive only

Date: 2026-12-18. Ticket
[MAN-635](https://linear.app/hagale/issue/MAN-635): W1AW's scheduled
code-practice and bulletin broadcasts (1.8025, 3.5815, 7.0475, 14.0475,
18.0975, 21.0675 and 28.0675 MHz) decode cleanly, but RBN does not spot
them. The 2026-12-17 17 m audit (20:10–21:10Z) counted every one as a
canonical false spot.

**Status:** accepted. Tony's decision of 2026-12-17: omit W1AW from
canonical output entirely and leave permissive output unchanged.

## Decision

- **The rule.** A CW spot whose final callsign is exactly `W1AW` (ASCII
  case-insensitive) is admitted at `permissive`, never `canonical`
  (`cw_policy_ceiling` in `crates/manta-spot/src/validator.rs`). It applies
  at every frequency and time, not only to the broadcast schedule: the
  schedule moves, and a frequency window would miss a broadcast off its
  nominal channel. A portable form such as `W1AW/4` is a different call
  and keeps the ordinary treatment.
- **Gates still run.** W1AW stays in the support ledger, so a garbled
  reading of the same broadcast still loses variant arbitration to it.
  Grammar, cty, repetition, evidence, dedupe, the operator blocklist and
  notch, bust suppression and the callsign lookup all run first and keep
  their own reasons. Dedupe stores the spot at `permissive`, so a later
  copy is a duplicate, never a promotion to canonical.
- **The counter.** The admission is decided once as `withheld`/`w1aw`
  (`Reason::W1aw`), at the point a spot would otherwise be `spotted`: on
  immediate admission, or when a held lookup settles. It appears as
  `manta_candidate_decisions_total{decision="withheld",reason="w1aw"}`, as
  a live-state `candidateDecision` with reason `w1aw`, and in the
  observation record. The loss funnel maps it to `Withholds`: the
  candidate passed self-ID and evidence.
- **Routing.** `SpotBus::publish` sends canonical spots to the canonical
  subscription (telnet live and `sh/dx` history, the RBN uplink, live RBN
  comparison, PSKReporter) and every admitted spot to a permissive
  subscription (local WSJT-X). CLI `decode`/`run` output still prints the
  spot with `"policyLevel":"permissive"`.
- **The JSON stream.** `[server] json_spot_policy` (`"canonical"` or
  `"permissive"`, restart-only) sets the lowest level the local JSON Lines
  and WebSocket stream carries. It defaults to `"canonical"` because
  existing cqdx nodes consume that port with no policy key and expect the
  canonical-only contract. The filter runs before sequence assignment, so
  an excluded spot takes no `seq` and no resume-history slot, and raw TCP,
  WebSocket and resume agree.

## Not in scope

MAN-624 keeps the general per-output policies and first-copy permissive
publication. FT8/FT4 spots and relayed WSJT-X or skimmer spots keep their
own routes and are not affected.
