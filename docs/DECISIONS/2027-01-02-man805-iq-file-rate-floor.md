# MAN-805: an IQ file that declares a rate below 375 Hz is refused at open

Date: 2027-01-02. Ticket: MAN-805. Baseline: main `27d31ee12a50ee44f35d1641dff104a7e44b898e`. Status: accepted.

## Problem

The 2026-12-25 security scan's findings F10, F59 and F76 found that an IQ file declaring 93.75 or 187.5 Hz passed every rate check. `Channelizer::new` accepted both rates because `fs / 93.75` is 1 or 2, and both are powers of two. Its hop is `n / 4`, so both rates gave a hop of 0. `SourceBands::segment_in` (`crates/manta-engine/src/lib.rs`) and `new_segment` (`crates/manta-engine/src/listen.rs`) divide by the hop, so `decode` and `run` panicked. `Channelizer::process` never advanced with a hop of 0, so `oracle` never returned. At 187.5 Hz its memory reached 8 GB in 10 s. SECURITY.md lists panics from malformed IQ files as in scope.

## Decision

1. D1. `check_iq_file_rate` (`crates/manta-input/src/raw.rs`) refuses any rate below `MIN_IQ_FILE_RATE_HZ`, which is 4 channels of 93.75 Hz, or 375 Hz. A manta IQ recording's metadata and a headerless cf32 or ci16 file both pass through this check at open, so the error appears before any sample is read. 375 Hz is the exact safe floor, because 4 channels give a hop of 1. The check also refuses NaN and infinities.
2. D2. The file error keeps its sentence and replaces only the bounds clause: `IQ file <path> has a sample rate of <rate> Hz; IQ replay needs a rate of at least 375 Hz and at most 10000000 Hz`. A zero rate gets the same new wording.
3. D3. `Channelizer::with_conditioning` refuses fewer than 4 channels as a backstop for every other caller: `unsupported sample rate <fs>: fs/93.75 must be a power of two of at least 4 (a channelizer with fewer than 4 channels has hop=0)`. The existing off-table message stays byte-identical, because `README.md` and `crates/manta-cli/tests/source_check.rs` quote it. The new message starts with the same text.
4. D4. The WAV reader keeps its own inline ceiling check. hound reads the WAV rate as a `u32`, so a WAV cannot declare 93.75 or 187.5 Hz, and any integer rate below 375 Hz is off-table and already gets the channelizer error.

For rates below 375 Hz, this supersedes MAN-776's "File input keeps its channelizer diagnostic" (docs/DECISIONS/2026-12-28-man776-soapy-rate-validation.md). File input above the floor keeps it. `manta check` keeps its own four-channel guard and message.

## Residual

A recording's error names its `.meta.jsonl` file, not its payload, as the zero-rate refusal already did. `--sample-rate-hz 93.75` still passes argument parsing and is refused when the file opens, with exit 1 rather than 2. `manta beacons` on such a recording used to exit 0 with a table of uncovered slots; it now exits 1 with the same file error.

## Tests

`rejects_fewer_than_four_channels` covers the channelizer backstop and the unchanged off-table message. `invalid_rate_and_centre_are_rejected_before_reading` and `malformed_metadata_is_rejected` cover the 375 Hz floor for headerless files and recording metadata. `decode_refuses_iq_declaring_a_rate_below_375_hz`, `oracle_refuses_a_recording_below_375_hz_instead_of_hanging` and `run_refuses_a_recording_below_375_hz_at_open` run the real binary on crafted recordings. The oracle and run tests fail by name after 20 s instead of hanging the suite. `off_table_iq_wav_keeps_channelizer_error` and `iq_wav_declaring_a_rate_above_the_replay_ceiling_is_rejected` guard the messages that stay.
