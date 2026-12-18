# MAN-646: greeting line 2 names manta so RBN's node list shows `manta-<version>`

Date: 2026-12-18. Ticket
[MAN-646](https://linear.app/hagale/issue/MAN-646): RBN's public node list
tracks each node's skimmer software by name. A manta node should show as
manta with its version, both behind RBN Aggregator and when it uploads
directly with its own RBN uplink.

## What manta reported before

- Telnet greeting line 2 (MAN-86 decision 2): `manta 0.1.0 is operated by
  [<name>, ]<call>[ in <qth>][ (<grid>)]`.
- `SKIMMER/SETT` reply: `SETT: vlNormal <lo>-<hi>[,...]`. It carries no
  software name or version, and feeds only the node list's `sk_opt` and
  `sk_cq` columns.
- Direct uplink (MAN-319): the login callsign, then `DX de` lines. No
  identity bytes.

## Evidence and its limits

RBN publishes no document on how its node list is filled. The evidence is a
static reading of the RBN Aggregator 6.7 binary (`Aggregator v6.7.exe`,
sha256 `798ebeb7a8e4d45307543f5c40c6bc271fdd386311b1fcb7186cb5d3e7a9caa6`,
a .NET assembly): string literals plus an IL disassembly of
`backgroundWorkerStartSkimmerConnection_RunWorkerCompleted`. It was never
executed, and no live Aggregator has connected to manta for this ticket.

As read, after connecting to a skimmer's telnet port Aggregator 6.7:

1. reads three login lines;
2. tests line 2 with `StartsWith`: `Skimmer Server`, `CW Skimmer`,
   `RCKskimmer Server`, `RTTY Skimmer Server`;
3. for `CW Skimmer`, splits the line on spaces, takes token index 2 as the
   skimmer version, the last token (parentheses stripped) as the grid, and
   reads the rest by position as `NAME, CALL in QTH (GRID)`;
4. only on a prefix match builds an ID message for RBN (form fields `t=id`,
   `av` Aggregator version, `sv` skimmer version, `c`, `g`, `q`, `n`, `i` the
   whole line 2, and a hash `k`), posted to
   `http://x.reversebeacon.net:80/rx/6/id.php`.

The reading reproduces the two dominant `skimmer` values in the live node
list (`2.1` for CW Skimmer, `v.1.6.0.145` for Skimmer Server) and explains
third-party entries such as `SparkGap-1.2`. Today's line 2 matches no
prefix, so a manta node behind Aggregator 6.7 would not be registered at
all.

## Decisions

1. **Line 2 starts `CW Skimmer manta-<version> is operated by`.** With all
   operator keys set the line is `CW Skimmer manta-0.1.0 is operated by Art,
   W5AU in Austin, TX (EM10ab)`, from which the transcribed parse yields
   software `manta-0.1.0`, name `Art`, call `W5AU`, QTH `Austin, TX` and grid
   `EM10ab`. Lines 1 and 3 are unchanged. This amends MAN-86 decision 2.
   Rejected: a `Skimmer Server v.manta_<version>` line, because that branch
   reads the grid from line 3 and would displace the callsign prompt.
   Rejected: leaving the line as it was, because Aggregator would not
   register the node.
   This applies to the CW listener (`[server].telnet_port`) only. The same
   prefix match sets Aggregator's mode to CW, so the opt-in RTTY listener
   (`rtty_telnet_port`, MAN-322) keeps the old `manta <version> is operated
   by ...` line until Aggregator's `RTTY Skimmer Server` branch is read. A
   CW-shaped line there would register an RTTY feed as a CW skimmer.
2. **The software string is one token, `manta-<version>`.** Aggregator
   forwards exactly one space-free token. The version is the workspace
   `CARGO_PKG_VERSION`; the git SHA stays in `manta --version` and the JSON
   `decoderVersion`.
3. **One helper builds the identity string.** `manta_server::software`
   gives `manta-<version>` for the banner and `manta <version>` for
   `sh/version` and PSK Reporter, so the three call sites cannot drift.
   `sh/version` still answers `manta 0.1.0`.
4. **The operator keys stay optional, and manta warns.** Aggregator's
   `CW Skimmer` branch needs name, call, QTH and grid in place. manta now
   warns at startup when any of `operator_name`, `operator_qth` or
   `operator_grid` is unset. The degrade path stays for non-Aggregator
   clients (MAN-86's tested behaviour).
5. **The direct-uplink half is blocked on a capture.** No capture of RBN's
   ingest exists, and MAN-90 D-2 and MAN-319 D-2/D-4 forbid inventing wire
   bytes. As read, Aggregator 6.7 does not log in at all: it posts its ID
   message and spots over HTTP. The uplink's wire bytes are unchanged, and
   the gap is recorded as claim C15 in
   [the MAN-90 claims table](2026-10-11-man90-uplink-protocol-verification.md),
   next to the HTTP evidence added to C1 to C3. Until a capture settles it,
   a direct-uplink node cannot show its software on RBN.

## Verification

- `crates/manta-server/src/telnet.rs`:
  `banner_line_parses_under_aggregator_6_7_cw_skimmer_branch` applies a
  transcription of the 6.7 `CW Skimmer` parse to the real banner. It is a
  transcription of the reading above, not Aggregator output: it locates the
  fields by their separators, so it does not prove how a multi-word name
  splits. `only_the_cw_listener_claims_the_cw_skimmer_prefix` keeps the RTTY
  listener's line unrecognised.
- `crates/manta-server/tests/telnet_acceptance.rs` pins the `CW Skimmer
  manta-` prefix and token index 2 on a real connection.
- The live check is the
  [Aggregator swap runbook](../RUNBOOKS/aggregator-swap.md) Stage C step:
  after cutover, record the node's `skimmer` and `agg` cells in RBN's
  detailed node list. That runs with MAN-17's live run, not in CI.
