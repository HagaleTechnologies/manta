# MAN-689: supported receivers carry a verification level and a dated, fresh hardware run

Status: Implemented in README's Supported receivers table and the docs consistency suite. No radio was connected in this change; every hardware row cites a recorded run.

## Context

Users choosing a receiver need to see which inputs manta supports and how each was verified. The table said "Proven on hardware" or "Untested on hardware" with no run dates, so a claim could outlive its evidence: MAN-648's Red Pitaya proof was a replay of captured samples, the Soapy row mixed a real decode with recurring stream failures, and nothing said when a passing run last happened.

## Decision

The README's [Supported receivers](../../README.md#supported-receivers) table now has four columns: Input, Verification level, Latest passing hardware run (UTC), and Evidence.

1. **Three verification levels, each defined in the section's own prose.**
   - "verified on hardware" means a dated run passed using the hardware or recording named in the row. The evidence says whether the run checked replay, sample delivery or off-air decoding: the level applies to the named input and the result in Evidence, never to the whole input family.
   - "emulator only" means tests passed with a simulated receiver, server or test signal.
   - "untested" means there is no qualifying pass on record. A partial result may be listed in Evidence.
2. **IQ WAV, audio WAV and raw IQ replay are separate rows.** The raw IQ row's hardware claim is the MAN-760 paired replay of the recorded Red Pitaya bands. The IQ WAV row's hardware claim is the MAN-698 owner replay of the B2 corpus file, an off-air stereo IQ WAV read by `decode`. Mono audio WAV through `listen --source` has generated fixtures only, so it is its own emulator-only row. A shared "file replay" row would blur those scopes, which is why the table has 14 rows rather than the plan's 13.
3. **A hardware row carries exactly one date and one named citation.** The run cell is a `YYYY-MM-DD` UTC date followed by one Markdown link, `[run name](target)`, to the record of the latest documented passing run for that scope. A blank run cell means the row makes no hardware claim; non-hardware rows must leave it blank. `readme_supported_receivers_cover_each_input` checks that each input appears once with one of the three levels, not which level it holds: the README's level is the current claim, so a documented upgrade or a downgrade with a cleared run cell passes it.
4. **The 90-day refresh rule.** `readme_supported_receivers_hardware_runs_are_current` in `crates/manta-cli/tests/docs_consistency.rs` derives today from the system clock and fails when a "verified on hardware" row's date is more than 90 UTC calendar days old (a row at exactly 90 days passes; 91 fails), or dated in the future. When it fails, the maintainer either cites a newer qualifying run or downgrades the row; the one run cell per input is the current claim to update. `hardware_run_freshness_uses_utc_calendar_days` and `hardware_run_metadata_rejects_invalid_evidence` pin the boundary and the rejected shapes (blank cell, missing date, malformed date, impossible calendar date, future date, missing run link, two dates, two citations, a link with no opening bracket, a link back to the table or README itself) with fixed reference days. `receiver_table_accepts_a_documented_upgrade_or_downgrade` pins the downgrade path.
5. **Citations are checkable offline.** A run link is either an https GitHub commit link to this repository pinned to a full 40-hex commit, or a link to a decision record under `docs/DECISIONS/` that the checkout has, written repo-relative or as an https blob link pinned to a full 40-hex commit. A ticket's outcome goes in its decision record, so any other file fails, including README.md and an anchor on its own page. The tests check the link's shape and target only; they never fetch it or read the record, so a reviewer still confirms that the record supports the date and result.

## The runs cited

| Row | Run | Date | What it demonstrated |
|---|---|---|---|
| IQ WAV file replay | [MAN-698, D11](https://github.com/HagaleTechnologies/manta/blob/5d482f122b56bb2a89833d970da8d16573821865/docs/DECISIONS/2026-12-29-man698-pre-digit-call-join.md) | 2026-12-30 | The second owner replay passed all three checks, including the B2 false-call check. B2 is genuine off-air stereo IQ (40 m, CQ WW CW 2025, captured by CWSL) that `manta decode` reads natively ([audio corpus](../../crates/manta-testkit/audio-corpus/README.md)). The replay ran the PR's earlier head; the record's pending section asks for another replay at the merged head, which changes decoder text, not the WAV input path. Mono audio WAV is not covered by this run. |
| Raw IQ file replay | [MAN-760, Results](https://github.com/HagaleTechnologies/manta/blob/5d482f122b56bb2a89833d970da8d16573821865/docs/DECISIONS/2026-12-24-man760-live-reads-fill-full-blocks.md) | 2026-12-24 | The B1 paired replay of the two recorded Red Pitaya bands on a Raspberry Pi 4. |
| Named-pipe IQ | [MAN-632, Evidence](https://github.com/HagaleTechnologies/manta/commit/c42b9699dead5f65648991829cbd46befa21ed40) | 2026-12-17 | Live SDRplay RSP1B IQ via SDRconnect reached `ready: decoding` within two seconds: verified delivery to the decoder, not off-air spots. |
| HPSDR protocol 1, Red Pitaya SDRlab 122-16 | [MAN-760, Results](https://github.com/HagaleTechnologies/manta/blob/5d482f122b56bb2a89833d970da8d16573821865/docs/DECISIONS/2026-12-24-man760-live-reads-fill-full-blocks.md) | 2026-12-24 | The B1 repeat: two 96 kS/s live inputs on a Raspberry Pi 4 with zero recorded input loss. MAN-648's live proof decoded off-air spots but replayed captured samples, so MAN-760's live run supplies the date; it still needs the rebuilt receiver server and `iq_swap = true`. |
| KiwiSDR over the network | [MAN-758, Raspberry Pi 4 measured](https://github.com/HagaleTechnologies/manta/blob/5d482f122b56bb2a89833d970da8d16573821865/docs/DECISIONS/2026-12-24-man758-kiwi-stream-rate.md) | 2026-12-25 | A public KiwiSDR streamed at 12 kS/s during the five-minute CPU measurement on the station's Pi 4. The run reported no spots, so it verifies the live input path, not decoding. |

MAN-817's later protocol-1 owner rounds were inconclusive, so they do not refresh the Red Pitaya row. MAN-758's separate 96 kS/s live capture and replay parity check are outside the scope of the 12 kS/s claim. The MAN-632 FIFO test leaves the native SDRconnect input at emulator only. The ticket names Red Pitaya for protocols 1 and 2, so the protocol 2 row lists ANAN-class radios and Red Pitaya. Its evidence is the simulated protocol 2 radio: no protocol 2 hardware run is recorded, and whether Red Pitaya's receiver image speaks protocol 2 is unconfirmed ([HPSDR protocol spike](2026-09-02-hpsdr-hermes-protocol-spike.md), open questions). The SoapySDR row stays untested: an SDRplay RSP1B decoded four callsigns within 6 to 40 Hz of simultaneous RBN spots, but recurring stream failures at 192 kS/s leave stability unproven, so there is no qualifying pass on record.

## Reader routing

The release notes' receiver paragraph, the Raspberry Pi guide and the RBN node guide no longer restate receiver status; each points at the Supported receivers table. The release notes link README at the released tag. The historical "Proven on hardware" / "Untested on hardware" wording stays as written in the [MAN-662 record](2026-12-19-man662-readme-install-paths.md), which `man662_record_keeps_its_historical_hardware_status_wording` pins.

## Consequences

- The freshness test fails about 91 days after a hardware row's run date, on purpose: it is the ticket's second scenario, not a flake. Fixing it means a newer qualifying run or a downgrade, not a date edit.
- `test_release_notes_summarise_receivers_and_unsigned_macos` became `test_release_notes_link_receiver_verification_and_unsigned_macos` in `scripts/tests/test_release_checksums.py`.
- New hardware runs: cite them in the run cell with their date and update the row's Evidence; a row may be upgraded when a qualifying pass is documented.
