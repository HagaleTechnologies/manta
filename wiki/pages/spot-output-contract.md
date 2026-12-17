---
id: spot-output-contract
title: What spot-output contracts does manta expose (telnet RBN + JSON)?
kind: interface
status: current
maintainer: agent
sources:
  - ARCHITECTURE.md
  - README.md
  - AGENTS.md
  - docs/DECISIONS/2026-09-07-man86-aggregator-sett-handshake.md
  - docs/DECISIONS/2026-10-10-man92-telnet-commands.md
  - docs/DECISIONS/2026-10-11-man301-live-rbn-comparison.md
  - docs/RUNBOOKS/rbn-comparison.md
  - docs/SPOT-SCHEMA.md
  - docs/DECISIONS/2026-10-14-man137-json-stream-resume.md
  - docs/DECISIONS/2026-10-16-man272-rst-and-qrl-on-spots.md
  - docs/DECISIONS/2026-11-10-man546-telnet-client-filters.md
  - docs/DECISIONS/2026-11-19-man17-aggregator-swap-runbook.md
  - docs/RUNBOOKS/aggregator-swap.md
verified:
  commit: d555c72
  date: 2026-11-19
links:
  - spot-validation
---
manta produces spots on two surfaces: a **telnet DX cluster server** (default :7300) emitting standard RBN-format `DX de` lines and a **JSON Lines stream** (TCP + WebSocket, default :7301) carrying full-fidelity spot objects for modern consumers like cqdx. This repo *produces* both. Both are thin fan-out consumers of the spot bus (telnet on `SpotBus::subscribe()`, JSON on `subscribe_json()`, which also carries MAN-301 grade records) — slow clients are dropped, never back-pressured, and at shutdown each client's queued backlog is drained best-effort under its own bounded deadline (ARCHITECTURE §7/§8). The formats and ports are described in ARCHITECTURE §7. manta also reads RBN's spots, to grade its own (MAN-301, below): with `[rbn_compare]` enabled, a `[server]` daemon parses RBN's public CW telnet feed (AK1A `DX de` lines, `crates/manta-server/src/rbn_compare/ak1a.rs`), and `manta grade` reads RBN's daily CSV offline.

The telnet format is built to the Aggregator compatibility contract (MAN-86 through MAN-89) and pinned by a composed session test. No real Aggregator has connected to manta yet. The pending swap validation is the [Aggregator swap runbook](../../docs/RUNBOOKS/aggregator-swap.md).

## Pointers

- `:7301` opens with a `hello` and numbers records with `seq`; WebSocket clients resume with `?session=&since=`. Normative: [SPOT-SCHEMA Transport](../../docs/SPOT-SCHEMA.md#transport) and the [MAN-137 decision record](../../docs/DECISIONS/2026-10-14-man137-json-stream-resume.md).
- RBN telnet format and the command grammar manta supports (`sh/dx`, filters, `SKIMMER/SETT`, `BYE`, `sh/version`): ARCHITECTURE §7. Ports and station-callsign spotter ID are TOML config keys (ARCHITECTURE §8).
- **Aggregator compatibility is a gate, not a nicety** (MAN-86): RBN's Aggregator will not forward spots from a source that never answers `SKIMMER/SETT`, so the greeting banner, the `SETT` reply and the `BYE` close are an RBN *admission requirement* on this surface, not a convenience — that is the one thing worth knowing before you touch it. Every wire detail (what the banner lines contain, the `SETT` reply grammar, the close text) is normative in `docs/DECISIONS/2026-09-07-man86-aggregator-sett-handshake.md`, together with the four primary sources it was reconstructed from, and summarized in ARCHITECTURE §7 — read it there; this page deliberately does not restate it. The operator identity the banner reports comes from the `[server]` `operator_name`/`operator_qth`/`operator_grid` keys in the canonical config-key table (docs/SPEC-decode-core.md §9).
- Gotcha (MAN-92): in `sh/dx`, `20m` means the last twenty **minutes**, not the 20 m band. This follows Aggregator manual §10.5, and `sh/dx 20` is a count. Band selection is manta's own `BAND` keyword (`sh/dx BAND 20m`). Unknown or malformed commands now get `Unknown command` instead of silence. The grammar and selection order are normative in `docs/DECISIONS/2026-10-10-man92-telnet-commands.md`. Retention now follows [MAN-93](../../docs/DECISIONS/2026-10-11-man93-sh-dx-history-window.md). Bare `sh/dx` is 10 rows; loggers should send `sh/dx 30m`.
- Gotcha (MAN-546): `set/dx/filter snr N` compares the 500 Hz figure the row prints, not the 2500 Hz pipeline value, and a new `set/dx/filter` replaces the previous one. The filter is per connection and `:7301` has none. Normative: the [MAN-546 decision record](../../docs/DECISIONS/2026-11-10-man546-telnet-client-filters.md).
- Gotcha (MAN-87): IAC (telnet option negotiation) is `0xFF`, never valid UTF-8 — a strictly-UTF-8 line reader on the telnet listener rejects any real client that negotiates on connect (Windows `telnet.exe`, PuTTY telnet mode). manta strips and refuses negotiation before UTF-8 validation runs; see `docs/DECISIONS/2026-09-07-man87-telnet-iac-policy.md` for the normative design.
- What an operator may spell in `station_callsign`/`login_callsign` — including RBN's per-band `CALL-N` SSID, which the de-side identity on both surfaces carries verbatim while the `cty.dat` geography lookup behind `deDxcc`/`deContinent` sees it stripped: `docs/DECISIONS/2026-09-07-man-89-station-callsign-ssid-grammar.md`. That record, not this page, is authoritative for the grammar; the server still appends its own `-#`.
- Where a JSON spot's `deGrid`/`deLat`/`deLon` come from (MAN-138): the operator's `[server]` location keys, never `cty.dat` — `docs/DECISIONS/2026-10-11-man138-station-location.md` is authoritative.
- JSON spot schema: **the schema is an ecosystem contract that lives in the `dispensa` repo** (`contracts/spots/spots.v1.schema.json`, ADR-0011 — noted in AGENTS.md and ARCHITECTURE §7), not solely in this repo. dispensa is private, so the in-repo field reference is `docs/SPOT-SCHEMA.md` (MAN-149), pinned to `SpotMessage` by a unit test; it names the fields manta sends ahead of the contract (`snrRefHz`, `rst`, `qrlQuery`). Do not restate fields here.
- `rst`/`qrlQuery` (MAN-272): a JSON spot carries its track's latest RST and a `QRL?` flag, ahead of dispensa; the `SPOT:` line shows them, telnet and the uplink never do, and a track merge does not carry them. Normative, with the proposed dispensa fragment: [the MAN-272 decision record](../../docs/DECISIONS/2026-10-16-man272-rst-and-qrl-on-spots.md).
- **Unresolvable geography for an allowlisted call**: MAN-28's Watch List allowlist can make the validator emit a spot for a callsign `cty.lookup` can't resolve. `dxContinent`/`dxCqZone` emit out-of-domain sentinels rather than the contract-forbidden `null` (those two fields are required/non-nullable on the wire); `dxLat`/`dxLon` are already nullable and are the contract-legal "unknown" signal. See `docs/DECISIONS/2026-09-04-man45-unresolved-geography-sentinels.md` for the full rationale and the cross-repo question proposed to dispensa.
- `decoderVersion` is build identity, not decoder output: `manta-<crate version>+<commit>` (MAN-83), the commit as SemVer build metadata. A consumer comparing decoder behaviour across releases compares the part before `+`; the whole string names the exact binary. When decoder output may change between versions is normative in `docs/DECISIONS/2026-10-10-man83-build-identity-and-decoder-versioning.md` (summarised in `CHANGELOG.md`).
- How spots reach cqdx (its node program and the node-uplink spots extension) and the canonical-only rule: [docs/SPOT-SCHEMA.md "Delivery to cqdx"](../../docs/SPOT-SCHEMA.md#delivery-to-cqdx).

## Status caveat

A schema now exists in dispensa and rejects malformed batches — this is no longer design-phase. `dxDxcc`/`deDxcc`/`dxContinent`/`deContinent`/`dxCqZone` are required and non-nullable on it; every spot carries real or named-sentinel values for all five (never `null`), per `docs/DECISIONS/2026-09-07-man136-dxcc-and-unknown-geography-sentinels.md`, which is the authoritative record of what each field means when a callsign doesn't resolve — see that doc and ARCHITECTURE §7 rather than restating the field set here. `snrRefHz` (MAN-102 / decision D3) is not yet part of that frozen schema — see the SNR section below and `docs/DECISIONS/2026-09-07-man102-snr-reference-and-estimator.md` for the proposed fragment. Validated spots reaching these surfaces come from [[spot-validation]].

## SNR reference bandwidth differs by surface (MAN-102 / decision D3)

The telnet/RBN-uplink surface and the JSON surface quote SNR in two different reference bandwidths, on purpose — not restating the field set (see above), just flagging that the two numbers for the same spot are not directly comparable. Telnet/uplink render the 500 Hz bandwidth RBN and CW Skimmer use; JSON keeps the pipeline's native 2500 Hz measurement plus an explicit reference-bandwidth field. See `docs/DECISIONS/2026-09-07-man102-snr-reference-and-estimator.md` for the measurements and the dispensa schema-fragment proposal.

## Third surface: outbound RBN uplink

manta can also act as a telnet *client*, logging into an RBN spot-collection endpoint and forwarding its own spots there (`crates/manta-server/src/uplink.rs`, one task per `[[rbn_uplink]]` config entry) — the mirror direction of the telnet server above. It ships **dry-run by default** (MAN-159): an entry with no `dry_run` key connects and logs in but transmits nothing, and each target logs its mode at startup. Going live (`dry_run = false`) also needs `[server].operator_grid` set to a 6-character Maidenhead locator — `config check` refuses a live block without one (MAN-319). By default it forwards only CQ and beacon spots, RBN's own submission rule; DE and untyped spots still reach telnet/JSON, and `spot_types = "all"` sends every type (MAN-91, `docs/DECISIONS/2026-10-10-man91-uplink-spot-type-filter.md`). See README's "Outbound RBN uplink" section for the config shape. The uplink is experimental: its handshake and line layout are manta's assumption, unverified against RBN's real ingest. The open claims are in `docs/DECISIONS/2026-10-11-man90-uplink-protocol-verification.md`, and the capture that would settle them is in `docs/RUNBOOKS/aggregator-rbn-capture.md`.

## Spot grades: a second record kind on the JSON stream (MAN-301)

With `[rbn_compare]` enabled, :7301 also carries a `spotGrade` record per spot, after the spot's comparison window closes, grading it against RBN's live CW feed (`match`/`disagree`/`elsewhere`/`none`/`unknown`). Telnet and the uplink never see grades; without the table the stream carries only the hello and spots. The gotcha for any consumer or script reading :7301: **split the stream on the `kind` key** (spot lines have none). Grades deliberately carry no `dxCall`/`frequency`/`timestamp`, so old `field-node.py`/`shadow-compare.py` copies reject rather than double-count them. The record shape, field rules and the proposed dispensa `spotGrade` schema fragment are normative in `docs/DECISIONS/2026-10-11-man301-live-rbn-comparison.md`; the operator view is `docs/RUNBOOKS/rbn-comparison.md`. The feed client is a new outbound connection and is read-only toward RBN: it writes only its login callsign.

## Audio-sourced spot frequencies (MAN-34)

A spot's `freq_hz` on either surface is only absolute (real RF) when its source has an RF reference. The rig-audio input mode (`listen`/`listen --device`, `AudioIqSource`) has none of its own — pass `--dial-freq-hz` (or call `AudioIqSource::with_center_freq_hz` from library code) or its reported frequencies are bare baseband offsets, not RBN-compatible. `--dial-freq-hz` is added to the decoded audio-tone offset as-is, so it must be the suppressed-carrier/USB dial reading — on a CW-mode dial display, subtract your sidetone pitch first, or spots read high by the pitch amount. See `docs/DECISIONS/2026-09-05-man-34-audio-rf-reference.md`.
