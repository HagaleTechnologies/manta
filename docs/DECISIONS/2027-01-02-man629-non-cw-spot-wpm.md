# MAN-629: RTTY, FT8 and FT4 spots on the JSON stream omit `wpm`

Date: 2027-01-02. Ticket: MAN-629. Baseline: main `31e9e058762341fe79427e1e701f2688935d51f5`. Status: accepted.

## Problem

Every RTTY, FT8 and FT4 spot on the `:7301` stream carried `"wpm":null`.
MAN-322 D3 (docs/DECISIONS/2026-11-01-man322-rtty-spot-outputs.md) made
`wpm` null on a non-CW spot, and `docs/SPOT-SCHEMA.md` said keys are never
omitted. The key stayed because cqdx rejected a spot without it.

cqdx shipped the fix in CQD-985 (cqdx `37af3a45`, PR #1825): a non-CW spot
may omit `wpm`, and cqdx stores it as `null`. A CW spot with no `wpm` is
still dropped, and a CW spot with `"wpm":null` is accepted. dispensa's
`spots.v1` schema matches: `wpm` is required, and nullable, when `mode` is
`"CW"`, and optional on every other mode. dispensa Q-0093 and ADR-0018 say
manta stops sending the key on non-CW spots once cqdx has shipped.

Measured on the baseline, RTTY, FT8 and FT4 spots each had 30 keys with
`"wpm":null`, and a CW spot had 30 keys with an integer `wpm`.

## Decision

1. D1. `SpotMessage.wpm` keeps its type, `Option<i32>`, and gains
   `#[serde(skip_serializing_if = "Option::is_none")]`. `None` already
   meant "not CW": `wire_wpm` returns `None` only for a non-CW spot, and
   `SpotMessage::from_ftx` sets `None`. So RTTY, FT8 and FT4 spots carry 29
   keys and a CW spot carries 30. The other keys keep their order, so on a
   non-CW spot `baud` follows `snrRefHz`. The raw TCP line, the WebSocket
   frame and a `?since=` replay all serialize the same struct, so all three
   change together. Rejected: `Option<Option<i32>>`, which could send
   `"wpm":null` on a CW spot. manta never has a CW spot without a speed, and
   the nested type would change `wire_wpm`, its grading caller
   (`rbn_compare/grade.rs`) and the tests that compare it.
2. D2. Every CW spot keeps the key. cqdx drops a CW spot without `wpm`, so
   D1 is safe only while `wire_wpm` is `Some` for every CW spot. It is:
   `f32::round` and the saturating `as i32` cast turn `0.0` into `0`, NaN
   into `0` and a speed past `i32::MAX` into `i32::MAX`. The test
   `cw_wpm_is_present_for_edge_case_speeds` pins that, so a later change to
   `wire_wpm` that returns `None` for a CW spot fails a test instead of
   losing CW spots at cqdx. The contract allows `"wpm":null` on CW; manta
   does not send it.
3. D3. This supersedes MAN-322 D3 for `wpm` only. `baud` is unchanged: the
   RTTY rate on RTTY spots, `null` on CW, FT8 and FT4 spots, as agreed in
   dispensa Q-0085. MAN-322 D2 rejected a speed enum partly because it would
   omit `baud` on CW and break "keys are never omitted". That rule now has
   one exception, `wpm` on a non-CW spot; `baud` is still never omitted.
4. D4. `docs/SPOT-SCHEMA.md` states the rule by mode: CW spots carry 30
   keys, RTTY, FT8 and FT4 spots carry 29 and omit `wpm`, and no other key
   is omitted. Its FT8 example is the 29-key line `from_ftx` renders, pinned
   byte for byte by `the_spot_schema_ft8_example_is_what_from_ftx_renders`.
5. D5. Listed under `### Changed`, not `### Decoder output`. The
   decoder-output rule covers which spots a decode produces and their
   measured values. No call, time, frequency, SNR, speed, type or confidence
   changes; only the shape of a non-CW line does.

## Not in scope

- CLI JSON (`manta decode --json`, `manta run --json`, `manta listen`) is a
  debugging format, not `spots.v1` (docs/CLI-JSON.md). It keeps
  `"wpm":null` on an RTTY spot (MAN-322 D4).
- The `hello`, `spotGrade` and live-state records, telnet, the RBN uplink,
  PSKReporter and WSJT-X output do not use `SpotMessage`. `spotGrade.mantaWpm`
  stays integer or null; RTTY spots are never graded (MAN-322 D8) and FT8
  and FT4 spots never reach the comparator.
- In-repo readers already accept an absent `wpm`. Offline `manta grade`
  reads it through `#[serde(default)]` (`SpotWire`, `rbn_compare/grade.rs`),
  `scripts/shadow-compare.py` uses `d.get("wpm")`, and
  `scripts/field-node.py` requires only `dxCall`, `frequency`, `timestamp`
  and `deCall`.

## After this ships

dispensa is not part of this change, so these steps need a dispensa ticket
blocked by MAN-629:

1. The manta owner records the release that carries this change and sets
   dispensa Q-0093 to Resolved.
2. The dispensa owner then moves ADR-0018 and
   `contracts/manta/live-state.v1.md` to Accepted, and drops "PROPOSED" from
   the `wpm` note in `contracts/spots/spots.v1.schema.json`.

## Tests

- `an_rtty_spot_serializes_baud_and_omits_wpm`,
  `an_ft8_spot_renders_as_devex_3`,
  `an_ft4_slot_at_half_a_second_floors_the_timestamp` and
  `cw_wpm_is_present_for_edge_case_speeds`
  (`crates/manta-server/src/spot_message.rs`): RTTY, FT8 and FT4 spots have
  29 keys and no `wpm` key; a CW spot has 30 keys and an integer `wpm` for
  zero, NaN, a speed past `i32::MAX` and 28 WPM.
- `an_rtty_spot_carries_mode_rtty_and_baud_not_wpm` and
  `an_ft8_spot_reaches_the_json_stream_labelled_ft8`
  (`crates/manta-server/tests/json_stream_acceptance.rs`): the same over the
  real listener, on raw TCP and WebSocket. The CW spot keeps `"wpm":28` and
  30 keys.
- `ft8_cq_on_20m_is_spotted_on_the_json_stream`
  (`crates/manta-cli/tests/ftx_acceptance.rs`, `--features ftx`): an FT8 CQ
  decoded from IQ reaches the stream with no `wpm` key and 29 keys.

Each test checks `value.get("wpm").is_none()`. serde_json's `value["wpm"]`
reads a missing key as `null`, so the old `is_null()` checks could not tell
an absent key from a null one.
