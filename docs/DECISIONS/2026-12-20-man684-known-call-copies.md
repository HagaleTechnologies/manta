# MAN-684: a strong known call heard in a few separate CQs spread across the hour is confirmed (`[spot] known_call_copies`)

Date: 2026-12-20. Ticket: MAN-684. Related: MAN-671 (the injected-CW
bench), MAN-673 (known-call prior), MAN-680 (profile agreement).

**Status:** accepted. `[spot] known_call_copies` is off by default (`0`);
the value under grading is `2`. The 12-17 to 12-19 grading against RBN is
outstanding, and the default flips, in a follow-up, only when it passes.

## Problem

On known CW injected into real noise (MAN-671,
`bench/inject/set-s1/dec/manta-live@63fb4ace.40m.*.score.json`), manta
copied 96-100% of the calls at +6 to +15 dB but spotted only 30-36% of
them under the default policy, 45-55% under `v10dw` and 60-81% under
`v11dw`: 193 stations, 83 copied, 23 / 37 / 48 spotted. Most injected
stations call CQ only 1 to 4 times in the hour. The repetition gate counts
separate messages inside a 90 s window and asks for 2, 3 or 5 by pattern
tier, so a clean call whose CQs are minutes apart never meets it.

Reproduced on synthetic IQ (20 WPM, +9 dB, `CQ CQ DE <call> <call> K`;
MASTER.SCP is the bundled list plus W5ABC; seed 1, seed 2 agreed where
run; "-" is no spot):

| Scene | default | every_copy | minimal | station memory 600 s | fusion + resegment | known 2 | known 2 + every_copy |
|---|---|---|---|---|---|---|---|
| W5ABC, 1 CQ | - | spot | - | - | - | - | spot |
| W5ABC, 2 CQs 3 s apart | spot | spot | spot | spot | spot | spot | spot |
| W5ABC, 2 CQs 120 s apart | - | spot | - | spot | - | spot | spot |
| W5ABC, 2 CQs 300 s apart | - | spot | - | spot | - | spot | spot |
| W5ABC, 2 CQs 1200 s apart | - | spot | - | - | - | spot | spot |
| MW5EPA (listed), 1 CQ | - | - | - | - | - | - | spot |
| MW5EPA, 2 CQs 3 s apart | - | spot | spot | - | - | spot | spot |
| MW5EPA, 2 CQs 120 / 300 / 1200 s apart | - | - / - / - | - | spot / spot / - | - | spot | spot |
| W5ZZQ (not on SCP), 2 CQs 120 / 300 / 1200 s apart | - | spot | - | - | - | - | spot |

The ticket's literal two CQs back to back already spot a common-tier call.
The loss is two CQs more than 90 s apart, a listed-tier call heard twice,
and any single CQ. `every_copy` and `minimal` relax every call, not only
known ones.

## Decision

1. **A confirmation route, not a lower tier bar.** Beside station memory
   and sign-off: when it holds, the candidate is `Confirmed` with
   `Confirmation::KnownCall` (`"knownCall"` on the live-state
   `confirmation` field). Every later gate still runs: variant arbitration
   (which MASTER.SCP calls already skip), bust suppression, the stale
   guard, dedupe and the W1AW ceiling. The 90 s gate and its `reps` /
   `requiredReps` are unchanged.
2. **Who qualifies.** A non-allowlisted `Cq` or `De` candidate whose exact
   call is on the validator's MASTER.SCP (bundled, `[spot] scp_path`,
   `--scp` or a refreshed list), on a track at `KNOWN_CALL_MIN_SNR_DB`
   (6.0 dB, 2500 Hz reference) or more, after blocklist, notch, grammar,
   `cty.dat` and the zero-evidence gate. CQ/DE because the station-memory
   record measured copies outside those frames at 54-88% precision; SCP
   because the same record measured the unlisted arm without it at +10
   true, +12 false; 6 dB because the ticket's band is +6 to +15 dB and the
   MAN-607 record puts garbled calls at a median 2.8 dB. Character
   confidence is not used: MAN-639 found it does not separate false spots.
3. **What counts.** Each qualifying copy is recorded in
   `memory::KnownCallMemory` with its track, word number, span and
   frequency; the same copy recorded twice counts once. The count takes
   copies within 100 Hz whose span ended at or before the current copy's
   end and no more than `KNOWN_CALL_WINDOW_SECONDS` (3600 s) before it, and
   counts separate transmissions with the gate's own message rule
   (`gate::message_distinct_indices`, 60 s time gap, the configured
   `repetition_count` word gap, every track treated as active). So a
   doubled call is one transmission under `strict` and two under
   `every_copy`, and a second track on one transmission never counts.
4. **Values.** `0` (off) or `2` to `5`; anything else fails config load
   with `known_call_copies must be 0 (off) or 2 to 5, got N`. One
   transmission is the single decode ARCHITECTURE §6 step 4 calls mostly
   garble; 5 is the highest tier bar.
5. **Default off**, as MAN-607, station memory and sign-off shipped: the
   canonical set feeds the RBN uplink, and the ticket's own acceptance
   asks for the real-hour grading first.
6. **Noise guard.** A copy whose track window is noise-dominated (MAN-639's
   definition) does not confirm through this route and is not recorded,
   so it does not count toward a later copy either. A word re-evaluated
   so that it no longer qualifies (reclassified away from CQ/DE) is
   forgotten.
7. **Refinement.** A reading refined away from a known call is forgotten by
   the memory; a refined reading is judged by the same route. Fused
   winners keep their own requirement.
8. **Labels.** Precedence is `ExactRepeat`, `StationMemory`, `SignOff`,
   then `KnownCall`, so turning the key on relabels no spot another route
   already confirms. Spots from the route are canonical.

The window and the floor are internal constants
(`crates/manta-spot/src/memory.rs`); the grading may change them in code.

## Measurements (synthetic)

V8 (AWGN) and V8w (Watterson poor) 50-signal pileups, validated / bogus.
With the bundled list the route never fires (no scene call is on it):
default 48/0 and 29/0, known 2 48/0 and 29/0. With the 50 scene calls added
to MASTER.SCP: default 48/0 and 29/0, known 2 49/0 and 29/0, every_copy
50/0 and 30/0, station memory 48/0 and 29/0. No policy added a bogus call.
This is synthetic and says nothing about the 5% bound on real hours.
`crates/manta-engine/tests/known_call_e2e.rs` keeps the V8 half as a test.

## Calibration outstanding: the owner's grading (ticket scenario 2)

For each graded hour from 2026-12-17 to 2026-12-19 (recordings and RBN
daily dumps on the bench host), with `BASE` each profile under test
(`bench/cfg/v10dw.toml`, `bench/cfg/v11dw.toml`, and an empty config for
the default) and `CAND` the same file plus `[spot] known_call_copies = 2`:

```sh
cargo build --release --locked -p manta-cli
manta decode <hour>.cf32 --json --config BASE --observations base-<hour>.obs.jsonl > base-<hour>.json
manta decode <hour>.cf32 --json --config CAND --observations cand-<hour>.obs.jsonl > cand-<hour>.json
python3 scripts/score-against-rbn.py base-<hour>.json <rbn-day>.csv --capture-start <hour start> --sample-rate-hz <rate>
python3 scripts/score-against-rbn.py cand-<hour>.json <rbn-day>.csv --capture-start <hour start> --sample-rate-hz <rate>
```

Sum matched and false spots (after MAN-636's RBN-near and corroborated
exclusions) over the hours per profile. **Pass** when
`cand_false <= floor(1.05 × base_false)` and `cand_matched > base_matched`;
also report the percentage-point change in precision. For the real copy
counts the ticket asks about, list each call `CAND` spots and `BASE` does
not, with its `reps` and `requiredReps` from `base-<hour>.obs.jsonl`'s
`repetition` withholds. Re-run the injected set (`bench/inject/set-s1`)
under the same pairs and report spotted out of the 83 copied stations.
The table goes in a follow-up record.

## Consequences

- With the key unset, canonical output and the RBN uplink are
  byte-identical to before.
- `2` is the value to grade. The default flips in a follow-up, with a
  CHANGELOG `### Decoder output` entry, only if the default pair passes.
- MAN-673 and MAN-680 stay separate: this route uses MASTER.SCP membership
  only as a gate on an exact acoustic copy and never creates or corrects a
  reading.
