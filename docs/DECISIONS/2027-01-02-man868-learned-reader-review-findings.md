# MAN-868: the learned reader's weights are checked where a reader starts, and oracle loads them only for --funnel

Date: 2027-01-02. Ticket: MAN-868. Baseline: main `04e73985074139ac1e7a1d89b6a0d621fd686298`. Status: accepted.

## Problem

MAN-645's repair recheck left four code-review findings open when PR #849 merged as `04e7398`. The reviewer cited lines from PR head `1f95b02`.

1. Finding 1 (`crates/manta-cli/src/main.rs:3396`): a long-running learned pass might keep its read-once keys, per-track budget charges and attempt records forever on a live stream.
2. Finding 2 (`crates/manta-decode/src/decoder.rs:272`): `RefineConfig::validate` refused a non-off `learned` without `learned_weights`, and config load called it. `decode` applies `--learned` and `--learned-weights` only after load, so `--learned-weights <file>` could not complete such a config and `--learned off` could not turn it off. Both failed with `[decode.refine] learned = "observe" needs learned_weights, the path of a .mlw weights file in <config>`.
3. Finding 3 (`crates/manta-cli/src/main.rs:3911`): `manta oracle` loaded the weights file for any learned mode, and failed on a missing one. Its per-spot scoring (`manta_testkit::oracle::run_oracle`) feeds `TrackDecoder` directly and never builds the refinement scheduler, where the learned pass runs, so the load was never used. Only `--funnel` runs the production pipeline with the reader.
4. Finding 4 (`crates/manta-cli/tests/man645_learned_cli.rs:454`): the test file wrote `learned_weights = "{}"` with `Path::display()`. On a Windows temp directory the `\U` in `C:\Users\...` is a bad unicode escape, so the config did not parse. Six sites had the defect; the reviewer cited two.

## Decision

1. D1, finding 1: fixed in PR #849 before it merged, so this ticket changes no code for it. `LearnedPass::run` drops read-once keys older than the lookback and per-track charges older than the budget window on every pass, and live paths record no attempts (only the file-decode paths turn collection on). `bookkeeping_expires_behind_the_lookback_and_budget_windows` and `live_paths_collect_no_attempts` (`crates/manta-engine/tests/man645_learned_pass.rs`) prove it and pass unchanged.
2. D2, finding 2: `RefineConfig` gains `validate_table`, every check of `validate` but the weights one, in the same order. Config load (`validate_decode_config`) calls `validate_table`. The final settings still get `validate`: `decode` through `merge_cli_learned`, and every path that starts a reader through `attach_learned_reader`, which has its own weights check with the same text. So `--learned-weights` and `--learned off` reach the table, and a config with no flag to complete it fails on `decode`, `run` and `config check` with the text it had before. An `[[ensemble.member]]` profile keeps the full `validate` at profile load, because no command-line flag reaches a member's `[decode.refine]`; its error text is unchanged. The check that a learned mode needs `enabled = true` and a lookback of at least 4 s stays at load: no flag can change `enabled` or `lookback_secs`, and the finding names only the weights requirement.
3. D3, finding 3: `manta oracle` loads the weights only with `--funnel`, still before any decoding. Without `--funnel` a non-off learned mode is ignored, and stderr says so: `note: oracle ignores [decode.refine] learned from <config>; only --funnel runs the learned reader`. Refusing the mode instead would turn a config that works for `decode` into an error for `oracle`, and the oracle already notes the tables it ignores the same way. The summary and `--jsonl` output do not depend on the mode.
4. D4, finding 4: the test file gains a `toml_str` helper, a copy of the one in `crates/manta-cli/tests/iq_recording.rs`, that escapes `\` and `"`. All six sites write their path through it, and the new oracle tests do too. A round-trip test proves the escaping on Linux, with no Windows runner.

`docs/CONFIG.md` (the `refine` row) and `CHANGELOG.md` describe the new behaviour.

## Residual

No sustained-traffic memory measurement or live soak was run for finding 1; the two engine tests are the evidence. This ticket did not observe a Windows run of `man645_learned_cli.rs`. `test (windows-latest)` is not a required check.

## Tests

- `crates/manta-cli/tests/man645_learned_cli.rs`: `learned_weights_flag_completes_a_profile_without_weights`, `learned_off_flag_disables_a_profile_without_weights`, `a_profile_without_weights_still_fails_with_no_flags`, `oracle_without_funnel_ignores_the_learned_weights`, `oracle_funnel_still_loads_the_learned_weights` and `toml_str_round_trips_windows_and_quoted_paths`.
- `crates/manta-decode/src/decoder.rs`: `refine_validate_table_leaves_the_weights_to_the_final_settings`.
- `crates/manta-cli/src/ensemble.rs`: `a_profile_with_a_learned_mode_and_no_weights_is_refused`.
- Unchanged and passing: `refine_validate_checks_the_learned_keys`, `learned_without_weights_is_a_config_error`, `learned_with_refinement_disabled_is_a_config_error`, `admit_below_out_of_range_is_rejected`, and the two engine tests named in D1.
