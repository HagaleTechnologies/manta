# MAN-644: Spot contest sign-offs, TU-then-CQ, pile-up callers and portable calls as the call actually sent

Four sending patterns common in contests and portable operation were spotted
wrongly or not at all. A sign-off run together into one word (`ES73DE`) could
spot as a call. `TU K5XX CQ` was not read as K5XX's CQ. A pile-up caller after
`TU <call> CQ` was labelled as calling CQ. A prefixed call (`9H/W5AU`) was
rejected, and a portable call split by a pause (`W5AU /P`) spotted the home
call. The fixes are four bounded changes in `manta-spot`. No spot format,
field or command changes.

The ticket's kind `DX` is manta's existing non-CQ spot type `de`. Telnet
prints it as `DE`, JSON as `"spotType":"de"`, and RBN's archive calls the same
spot mode `DX`, which `crates/manta-cli/src/bench_rbn.rs` already accepts.

## Baseline on `eb11866`

Planning probes on `eb11866` keyed each row 8 times at 25 WPM, 20 dB SNR
(2500 Hz), with the canonical profile (`[spot] resegment = true`,
`repetition_fusion = true`, `[detector] neighbour_mask = true`). The decoder
copied every scene's text exactly, so every failure was in `manta-spot`.

| Sent (2 s pauses) | Before |
| --- | --- |
| `TU ES 73 DE K5XX` | `K5XX` De (already correct) |
| `TU K5XX CQ` | no spot |
| `K5XX W1ABC` (6 s pauses) | no spot |
| `CQ DE W5AU/P W5AU/P K` | `W5AU/P` Cq (already correct) |
| `CQ DE 9H/W5AU 9H/W5AU K` | no spot |

No row reproduced its literal bust as written. The busts reproduced in these
validator-event variants (8 copies):

| Sent | Sign-off copies 0 | Sign-off copies 3 |
| --- | --- | --- |
| `TU ES73DE K5XX` | no spot | `ES73DE` Cq |
| `TUES73DE K5XX` | no spot | `ES73DE` Cq |
| `TU K5XXCQ`, 6 s gaps | no spot | `K5XXCQ` Cq |
| `TU K5XX CQ W1ABC` | `W1ABC` Cq | `W1ABC` Cq, `K5XX` Cq |
| `CQ DE W5AU /P W5AU /P K` | `W5AU` Cq | `W5AU` Cq |
| `CQ DE W5AU/ P ...`, `9H/ W5AU ...`, `9H /W5AU ...` | no spot | no spot |

## Rules

1. **DXCC prefix form** (`grammar.rs`, every profile). `is_plausible`
   accepts `<prefix>/<home>` when the part after the single `/` is not a
   portable designator, the home call passes the base-call shape and is not a
   CW convention, and the prefix is 1 to 4 letters and digits with at least
   one letter, strictly shorter than the home call, not a convention, not
   itself a whole call shape and not a word the exchange grammar reads as a
   keyword (`CQ`, `DE`, `UP`, a filler or a sign-off). `W5AU/W5AV`,
   `W5AU/K1ABC`, `VP2E/K5XX`, `DE/K1ABC`, `TU/W5AU`, `K/G3XYZ` and
   `9H/W5AU/P` stay rejected; `ES/W5AU` and `5N/W5AU` are accepted. `grammar::home_call` gives the licensee's call (`9H/W5AU` and
   `W5AU/P` both give `W5AU`). `pattern_of`, the US 1x1 check and the
   validator's lookup key read the home call, so the vendored pattern list
   still equals `derive_list(MASTER_SCP)` with MASTER.SCP's `I/DL3NC`,
   `MD/DL1QQ` and `MD/K3LR` now plausible. `cty.dat` resolves the prefix by
   longest match: `9H/W5AU` is Malta (DXCC 257).
2. **Contest turn roles** (`exchange.rs`, every profile).
   - Rule 3c: `TU`, `TNX` or `QSL`, then a call run, then `CQ` makes every
     copy of the call a self-ID with frame `Cq` (basis `beforeCq`).
   - Next caller: a call after a `CQ` whose preceding word is another
     plausible station's self-ID in the same turn is not framed by that
     `CQ`. It stays uncertain (basis `nextCaller`), so a pile-up caller after
     `TU K5XX CQ` no longer spots as CQ. A garbled word that fails
     plausibility (`CQ NOISE CQ W1ABC`) leaves the `CQ` framing the call.
   - Rule 8b: in `<A> <B>`, B is a self-ID with frame `De` (basis
     `afterAddressee`) when B's run ends the turn (5 s of silence, or `K`,
     `KN`, `AR`, `SK`), A's run starts right after a real turn end inside the
     window, A is a clean plausible call, A and B are at least 2 edits
     apart, and they are not one station's call with and without a suffix
     or prefix (`W5AU/P W5AU`). A's run keeps the role the existing rules
     give it.
3. **Run-together repairs** (`resegment.rs`, canonical only, under
   `[spot] resegment = true`). `split_signoff` splits a word made only of
   `TU`, `TNX`, `ES`, `73`, `72`, `GL` and `DE` pieces and ending in `DE`
   (`ES73DE`, `TNXES73DE`). `split_cq_trailer` splits `CQ` off a call whose
   letters after its last digit number four or more (`K5XXCQ` becomes `K5XX`
   `CQ`; `K5ACQ` and `OH2BCQ` stay whole). Neither splits a word MASTER.SCP or
   the operator allowlist holds.
4. **Slash join** (`validator.rs`, every profile). Two adjacent words where
   the newer starts with `/` or the older ends with `/` join when the older
   does not end a turn, neither is corrected or damaged, the older has not
   been attempted, and the joined text has one `/`, is plausible, is
   allocated in `cty.dat` and is not blocklisted. The absorbed word's
   support-ledger observation is withdrawn so it does not stay as a rival of
   the joined call. When the blocklist is the only reason the join is
   refused, both words stay split, neither is a candidate, neither keeps a
   ledger observation and neither joins a later word, so a blocklisted
   `W5AU/P` sent cleanly as `W5AU /P` does not spot `W5AU`. A split the
   join refuses for another reason (a corrected or damaged half, or a lone
   `/` word) is not covered.

## Profile scope

The grammar, the exchange rules and the slash join run in every profile, as
MAN-638's trailer split does. The sign-off and `CQ` splits run only with
`[spot] resegment = true`, like the rest of MAN-607's re-segmentation.
`signoff_self_id_copies` is unchanged and stays out of the canonical profile.

## Tests

- `crates/manta-spot/tests/golden_man644_contest_portable.rs`: event replays
  of the five rows and their run-together and split variants, the controls
  that keep their `eb11866` results, the operator blocklist, and replay
  determinism.
- `crates/manta-engine/tests/man644_contest_portable.rs`: keyed-audio scenes
  for the five rows, including a one-frequency pile-up and a two-station
  scene.
- Unit tests in `grammar.rs`, `pattern.rs`, `exchange.rs` (role corpus rows
  and four named tests), `resegment.rs` and `validator.rs`.

## Real-audio status

The B2 real-audio corpus and its RBN truth are not in git
(docs/RUNBOOKS/real-audio-corpus.md), and the implementing container had
neither. The off-air precision and recall effect is not measured yet; it is
pending a B2 replay of `main` against this change with the runbook's
canonical config.

## Out of scope

- A pile-up caller who repeats `<A> <B>` within 5 s on one track. The turn
  never ends after B, so rule 8b stays silent. Reading alternating pairs
  inside one turn needs a turn anchor that survives the 16-word window.
- A zero-beat caller who sends `K5XX W1ABC` right after the runner's `CQ` on
  the same track. `W1ABC` stays a relayed mention and is not spotted.
- `CQ TEST W1ABC` where the runner's own call was lost. The text is identical
  to a real CQ by `W1ABC`, and it keeps spotting as one.
- Suffix-form DXCC (`W5AU/9H`), two slashes (`9H/W5AU/P`), a prefix that
  is itself call-shaped (`VP2E/K5XX`, `CE0Y/K5ABC`, `VK9X/K5ABC`, rejected so
  two calls joined by a slash never spot as one), and the prefix `K`
  (`K/G3XYZ`, rejected because `K` is a convention token).
- Changing the decoder's word boundaries, adding the sign-off or `CQ` splits
  to the default profile, and adding `signoff_self_id_copies` to the
  canonical profile.
