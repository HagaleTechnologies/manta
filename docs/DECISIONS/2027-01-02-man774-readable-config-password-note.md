# MAN-774: a config file that holds a password and that every local user can read gets a note

Date: 2027-01-02. Ticket: MAN-774. Baseline: main `2f00534ade29ddea0725a8078a6ba3c371750268`. Status: accepted.

## Problem

Two config keys hold a secret: `[callsign_lookup]` `qrz_password`, and `password` in `[input]` or `[[input]]` (the KiwiSDR password). MAN-318 assumed "the password sits only in a `0600` config file or the environment" (docs/DECISIONS/2026-10-27-man318-callsign-lookup.md), and nothing checked it. `manta config init` writes its scaffold with the process umask, 0644 on a default system (MAN-76 D8), which is safe only until the operator adds a password. After that, every user on the machine can read it, and neither `config check` nor `run` said so.

## Decision

1. D1. Detect before the overlay. `config::load` records `Loaded.file_secrets` right after `check_top_level`, before the one-entry `[[input]]` collapse and the `MANTA_*` overlay. After the overlay a file value cannot be told from an environment value, and `MANTA_INPUT_TYPE` can drop the file's whole `[input]`.
2. D2. The rule. A key counts when the file sets it to a non-empty string (not trimmed: the Kiwi source sends the string verbatim, and `""` means no password). It counts whether or not `[callsign_lookup]` is enabled, when the environment overrides it, and when `MANTA_INPUT_TYPE` drops the file's `[input]`: the file still holds the secret. A password set only through `MANTA_INPUT_PASSWORD` or `MANTA_CALLSIGN_LOOKUP_QRZ_PASSWORD` does not count. Several `[[input]]` entries give one `[[input]] password` label.
3. D3. The other-read bit only. The note fires when `mode & 0o004 != 0`, as the ticket's correction requires. A group-readable 0640 file is the documented Docker and macOS setup (packaging/README.md) and stays silent. Group bits, write bits, ACLs and parent directories are not examined, so a 0644 file inside a 0700 directory still gets the note: a false positive in the safe direction.
4. D4. The mode comes from `std::fs::metadata`, which follows a symlink; a link's own mode is always 0777 and says nothing. If `metadata` fails there is no note. On non-Unix targets `file_mode` returns `None`, so Windows stays silent.
5. D5. The text is one line per file: `<path> holds a password (<labels>) that other users on this machine can read -- run chmod 600 <path>`, with `passwords` for two labels. The path is `path.display()`, as the loader's `origin` is. After `chmod 600` the path is single-quoted unless every character is ASCII alphanumeric or one of `/._-+,:@%=`, and a `'` inside it is written `'\''`. The text never holds a value or a length.
6. D6. Call sites. `config check` prints the text with `note: ` from `check()`, after the `notes()` loop: `notes()` has no path and returns early without `[server]`. `run` logs it with `warning: ` through `logging::warning` right after `prepare_live`, once per process and before any source opens. A SIGHUP reload goes through `prepare_config` and does not repeat it. The exit code never changes.
7. D7. The helpers (`file_secret_keys`, `readable_secrets_text`, `file_mode`, `readable_secrets`) live in `crates/manta-cli/src/config.rs` next to `Loaded`. No new module and no new dependency.
8. D8. MAN-76 D8 stays: `config init` keeps the umask. The scaffold's password keys are commented out, so a fresh scaffold gets no note; the check covers the moment an operator adds a password.

## Residual

ACLs, group membership and parent-directory permissions are not examined. A Docker setup that keeps a 0644 file after adding a password warns by design, since packaging/README.md tells that operator to switch to 0640. `manta soak`, `doctor`, `status` and `health` stay silent; `readable_secrets` is `pub(crate)`, so each is one call away. The systemd unit reads the config from its private credentials directory, which has no other-read bit; this was not run on a systemd host here.

## Tests

`file_secrets_name_each_password_the_file_sets`, `file_secrets_ignore_the_environment_overlay`, `readable_secrets_text_needs_the_other_read_bit`, `readable_secrets_text_names_the_file_and_keys`, `readable_secrets_reads_the_mode_and_follows_symlinks` and the extended `debug_of_loaded_hides_every_secret_in_raw` in `config.rs` cover the loader and the message. `crates/manta-cli/tests/config_file_mode.rs` runs the binary: `world_readable_qrz_password_gets_a_note`, `private_config_gets_no_note`, `config_without_a_password_gets_no_note`, `group_readable_or_owner_only_config_gets_no_note`, `a_password_only_in_the_environment_gets_no_note`, `a_file_password_the_environment_overrides_still_gets_a_note`, `both_passwords_share_one_note` and `run_logs_the_warning_as_a_warn_record_under_json`. `config_reload.rs` `a_world_readable_config_with_a_password_warns_once_at_startup` runs a daemon through two reloads. `docs_consistency.rs` `config_docs_quote_the_readable_password_note` keeps both operator docs quoting the printed line. `output_style.rs` `config_inspection_keeps_quotes_exact_values_and_redaction` now sets its password file to 0600.
