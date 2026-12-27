# MAN-824: a special-event call that signs a call area plus a state, such as W1AW/4FL, is spotted

Date: 2026-12-27. Ticket: MAN-824. Baseline: main `2bfb9a3`. Status:
accepted. The grammar's portable-suffix set gains one form: a call-area
digit plus a US state, DC or Canadian province/territory code. No spot
format, field or command changes.

## Problem

`grammar::is_valid_portable` accepted only `P`, `QRP`, `MM`, `AM`, `M` and a
single digit, so a special-event station signing `W1AW/4FL` failed the
grammar check at every admission gate and was never spotted, however clean
the copy. The ticket's evidence (2026-12-26 03:24-04:24Z, attended KiwiSDR
run on 40 m): RBN published `W1AW/4FL` 94 times and `W1AW/4` 52 times in
7025-7035 kHz that hour, manta's track at 7030.04 kHz copied
`CQ ... W1AW/4FL` several times, and the observation log shows `W1AW/4E`,
`W1AW/45` and `W1AL/4FD` withheld with reason `grammar`. Neither v0.2.0 nor
`cd0e8c27` spotted any of them.

## Baseline

The planning phase reproduced the loss twice, both times with the decoder
copying the text exactly, so the loss is entirely in `manta-spot`'s
grammar:

- **Event replay** (the `golden_man644_contest_portable.rs` harness, 25
  WPM, 3 copies, 6 s gaps): `CQ CQ DE W1AW/4FL W1AW/4FL K` gave no spot and
  six `Withheld Grammar` decisions under both canonical and default; the
  control `W1AW/4` spotted as a canonical CQ on the third copy. `is_plausible`
  returned false for `W1AW/4FL`, `/4TN`, `/45`, `/4E`, `/4F`, `/4U`, `/I`
  and `W1AL/4FD`.
- **Keyed audio** (25 WPM, 96 kS/s, 20 dB in 2500 Hz, noise seed 7,
  canonical + `neighbour_mask`): `W1AW/4FL` and `W1AW/4TN` gave no spot;
  the `W1AW/4` control gave a canonical, confirmed CQ.

## Rule

`is_plausible` additionally accepts `<base>/<digit><region>`, where
`<region>` is one of exactly 64 uppercase two-letter codes (`grammar.rs`'s
`REGIONS`): the 50 US state codes, `DC`, and the 13 Canadian
province/territory codes `AB BC MB NB NL NS NT NU ON PE QC SK YT`
(`W1AW/4FL`, `W1AW/4TN`, `VE3ABC/3ON`, `W1AW/0NU`). Excluded on purpose:
US territories such as `VI` and `PR` (they have their own prefixes and DXCC
entities, so they do not sign `/<digit><region>`), the legacy Canadian
codes `PQ`, `NF`, `LB` and `YK`, lowercase, and any other length. Every
observed bust fails on shape or table: `W1AW/45`, `/44` (two digits),
`/4E`, `/4F`, `/4U` (one letter), `/I` (no digit), `W1AL/4FD` (not a
region), `/4FLX` (three letters), `/4fl` (lowercase).

Decisions taken while fixing it:

1. **Extend `is_valid_portable`, not a new predicate.** `lookup_key`
   (`validator.rs`), `cty::exact_match_base_len` and `is_prefixed` all key
   off that one function, so `W1AW/4FL` is looked up by its base call
   `W1AW`, an `=W1AW`-style exact alias matches it by its base, and
   `home_call` keeps returning `W1AW`. A parallel predicate would have
   missed all three.
2. **No digit/region cross-check** (for example `4` with `FL`). The ticket
   gives no mapping, Canadian areas do not map one-to-one to a call area,
   and every observed bust fails on shape or table without one. The
   repetition gate already protects against single busts.
3. **Keep `AR`, `SK` and `DE` in the table** (Arkansas, Saskatchewan,
   Delaware). Dropping them would block real events. The prosign forms of
   those words never add text -- the decoder emits them as
   `Glyph::Prosign` and the validator records them as a turn end, not as
   letters -- so a collision needs the letters keyed separately and glued
   to the call (`W1AW/4SK` sent as one run). That is accepted: it is how
   the call was actually sent. See Residuals.
4. **Not restricted to `W1AW`.** The rule is a grammar rule, not a
   special-case list; `K5ARH/6CA` is as plausible as `W1AW/4FL`. The
   MAN-635 permissive-only cap on the exact call `W1AW` is an exact-match
   test and does not apply to the portable form, so `W1AW/4FL` spots at
   canonical.
5. **The Python port `scripts/score-against-rbn.py` gets the same
   64-code rule**, so offline RBN scoring stops excluding `W1AW/4FL` rows
   from the recall denominator. Its separate MAN-644 prefix drift
   (`9H/W5AU` still rejected there) is a pre-existing issue and is left
   alone.

## Admission behaviour

Once plausible, `W1AW/4FL` is an ordinary call: `pattern_of` reads the home
call `W1AW`, the repetition gate admits it on the third copy, `cty.dat`
resolves the base prefix (United States, DXCC 291), and the spot keeps the
full call on the wire (`dxCall` `W1AW/4FL`, which fits the RBN renderer's
15-column field). `lookup_key("W1AW/4FL")` is `W1AW`, so the callsign
lookup service is asked about `W1AW` and the released spot keeps
`W1AW/4FL`. The MAN-100 variant arbiter prefers the full call over a
truncated `W1AW/4` read on the same track: with `CQ CQ DE W1AW/4FL W1AW/4 K`
in every copy, only `W1AW/4FL` spots and `W1AW/4` is withheld `Variant`.

## Tests

- `grammar.rs`: `accepts_call_area_region_suffixes` and
  `rejects_busted_region_suffixes` (the tables above), plus the module doc's
  new suffix set.
- `validator.rs`: `a_call_area_region_call_is_looked_up_by_its_base_call`
  (the lookup service is asked about `W1AW`, the released spot keeps
  `W1AW/4FL`).
- `crates/manta-spot/tests/golden_man824_area_region.rs`: ticket Scenario 1
  (whole, `/4TN`, and the split forms `W1AW/ 4FL` and `W1AW /4FL`, under
  canonical with sign-off copies 0 and 3 and under default; bare `W1AW`
  never spotted), ticket Scenario 2 (`CQ DE W1AW/45` once and three times
  publishes nothing, decisions `Withheld Grammar`), the mixed track, and
  replay determinism.
- `crates/manta-engine/tests/man824_area_region.rs`: the same Scenario 1
  scene keyed at 25 WPM spots a canonical, confirmed CQ at 14 052 000 Hz
  under canonical and canonical + sign-off; `CQ DE W1AW/45` keyed once
  spots nothing.
- `spot_message.rs`: `K5ARH/4FL` keeps its home entity in
  `the_other_portable_designators_keep_their_home_entity` (only `/MM` and
  `/AM` leave every entity).
- `scripts/tests/test_corpus.py`: the Python port accepts `W1AW/4FL` and
  still rejects `W1AW/45`, `W1AW/4F` and `W1AW/I`.

## Residuals

- **The truncated-first scene.** `CQ CQ DE W1AW/4 W1AW/4FL K` in every
  copy -- where the first self-ID is read truncated every time -- spotted
  `W1AW/4` before the change and spots nothing after it: `W1AW/4` is
  withheld `Variant` against the now-plausible `W1AW/4FL`, and the full
  call is not a candidate because it is not the identical repeat of the
  first read. Making the second, non-identical call of a pair a candidate
  is exchange-role work outside the grammar and would change behaviour for
  unrelated calls, so it is not done here. With the order reversed
  (`W1AW/4FL` first), `W1AW/4FL` spots, as AC5's test pins.
- **A split inside the suffix is not joined.** `W1AW/4 FL` stays two words;
  `W1AW/4` spots as before. Joining it would need a second join pass after
  the first word.
- **`AR`, `SK`, `DE` keyed as separate letters** can read as a region after
  a portable call (`W1AW/4SK` sent as one run). A prosign (`AR`, `SK`) or a
  `DE` between words is never text and cannot collide; only separately
  keyed letters glued to the call can, and then the call was sent that way.
- **The real recording is unmeasured.** `kiwi-rbn-20261226/kiwi-7030.cf32`
  is on the bench host only. The synthetic scenes show the grammar was the
  only blocker for a clean copy; whether the real hour's copies reach the
  repetition gate is not shown here.
- **Grading numbers shift.** `grade_paired.rs` counts RBN reference rows
  whose call the grammar cannot accept as `implausible_call` and leaves
  them out of recall; after this change `W1AW/4FL` rows enter the
  denominator, so a before/after grade of the same window shifts for that
  reason alone.
- **`manta grade`/`[rbn_compare]` behaviour for the pair** (`W1AW/4` from
  the same-site RBN skimmer against manta's `W1AW/4FL`) depends on their
  bust and one-edit rules and was not exercised here.
