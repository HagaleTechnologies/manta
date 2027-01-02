# MAN-610: every spot carries a policy level; per-output policies land in MAN-624

Date: 2026-12-16, the day the design was agreed (written 2026-12-17).
Tickets: MAN-610, follow-up MAN-624.

**Status:** accepted, in two slices. This slice adds the policy level to
every spot and the dedupe promotion rule. Every spot is still `canonical`,
so no output changes what it sends. MAN-624 makes the validator publish
first copies at `permissive` and gives each output its policy.

**Update (MAN-681, 2027-01-02):** MAN-635 made W1AW `permissive` only and
shipped `[server] json_spot_policy` with a `canonical` default
(docs/DECISIONS/2026-12-18-man635-w1aw-permissive-only.md).
`[spot] misread_hold` (MAN-673) and `[ensemble]` (MAN-729) publish other
`permissive` spots. Where this record says every spot is `canonical`, it
describes the MAN-610 slice as it landed.

## Problem

One manta node serves two audiences. The RBN uplink and the clusters fed
through telnet need few miscopies. The station's own screen is better off
seeing every plausible call at its first clean copy. Today one gate,
`[spot] validation_level`, decides admission for every output at once.

## Decision

One decode. Each spot carries its evidence and an admission level, and each
output applies a named policy.

- **D1. Two levels.** `manta_spot::SpotPolicy` is `permissive` or
  `canonical`, ordered `permissive < canonical`. `canonical` is exactly the
  set the validator publishes today: repetition met, or the allowlist or
  beacon exemption, on top of the grammar, cty, no-evidence, rival and
  dedupe checks. `permissive` adds a call's first clean copy below its
  tier's repetition bar.
- **D2. The canonical set does not change.** Every spot published today is
  stamped `canonical`. That is the invariant that keeps RBN clean: an output
  that chooses `canonical` sees exactly today's spots.
- **D3. Promotion, once per level.** `Dedupe::assess_at` takes the
  candidate's level. A candidate at a strictly higher level than the stored
  in-window spot emits, across inputs too, and stores the new level. A
  same-level candidate follows the existing repeat and cross-input rules,
  SNR and spot-type overrides included. A lower-level candidate is always
  withheld inside the window, even with an SNR gain or a new spot type,
  because every output that takes the lower level takes the higher one
  too. So promotion adds one publication per call: a permissive output
  sees the first copy and then the promotion, and a canonical output sees
  only the promotion. There are no retraction events.
- **D4. Two vocabularies.** CLI `--json` keeps `emissionState`
  (`confirmed` or `tentative`, MAN-106) and adds `policyLevel` after it. An
  exempt single-copy spot is `canonical` but `tentative`; a spot that met
  its repetition bar is `canonical` and `confirmed`.

## What this slice ships

- `SpotPolicy`, exported from `manta-spot`, with serde labels `permissive`
  and `canonical`.
- `Dedupe::assess_at` with the D3 rule and its unit tests
  (`level_promotion_emits_over_a_repeat`,
  `level_promotion_emits_over_a_cross_input_duplicate`,
  `same_level_repeat_is_still_withheld`).
- `Spot.policy_level`, stamped `canonical` on the ordinary, refined, fused
  and beacon paths, and `policyLevel` in CLI JSON (docs/CLI-JSON.md and
  docs/SPOT-SCHEMA.md). The V52 test now asserts that an allowlisted
  single-copy spot is `canonical`.
- The new field in every `Spot` literal across the workspace, so MAN-624
  starts with no fixture churn.

## Follow-up scope (MAN-624)

The first implementation attempt changed 64 files, over the dispatcher's
40-file limit. A new `Spot` field alone touches 34 of them, as MAN-322 D11
found for `mode`. This slice takes that mechanical part and stays at 40
files, the limit. MAN-624 builds the rest of the plan with its named tests:

1. The validator publishes below-bar candidates at `permissive`, on the
   ordinary and refined paths, after the rival, stale-guard and dedupe
   gates. The own-text fused-winner short-circuit stays (MAN-200 D10).
2. Output policies. `[server] telnet_spot_policy` defaults to `canonical`,
   live and in `sh/dx`. `[server] json_spot_policy` already ships
   (MAN-635) and keeps its `canonical` default, applied live and on
   `?since=` resume, so a cqdx node with no key stays canonical-only.
   Changing that default needs its own decision record and a cqdx
   migration that sets the key on every node first. MAN-624 adds
   `policyLevel` to the `:7301` stream. `[[rbn_uplink]]` and
   `[pskreporter]` take `spot_policy = "canonical"` only, and `permissive`
   fails config load. `[[wsjtx_output]] spot_policy` defaults to
   `permissive`. Relayed spots keep MAN-320 D6 forwarding.
3. rbn_compare and `manta grade` grade each policy separately, with a
   `policy` label on the grade families.
4. Docs, README, the wiki gotcha and the final CHANGELOG wording.

Items 1 and 2 land in the same change. Once the validator publishes a
`permissive` spot, the uplink, telnet and PSKReporter need their canonical
gate in that change, or a first copy reaches RBN.

Until MAN-624 lands, no output sends a first-copy spot, and the four
MAN-610 scenarios are not met. The 97% precision bar for `canonical` is
watched from the `[rbn_compare]` counters and `score-against-rbn.py`, not
from CI, because the audio corpus is fetched rather than vendored.
