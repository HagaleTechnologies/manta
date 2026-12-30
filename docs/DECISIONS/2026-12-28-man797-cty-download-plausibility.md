# MAN-797: bound downloaded country files before parsing

Date: 2026-12-28. Ticket: MAN-797. Baseline: main `63e2777b12914a5e6c8ac2344a53d52c8503ec48`. Status: accepted.

## Problem

Security scan findings F3 and F50 identified alias-count memory amplification and unchecked geography. List refresh is off by default. An attacker must control an operator's `http://` mirror response or the list host. The parser cloned an entity, including its continent text, for each alias before deduplicating. `accept_cty` parsed before checking completeness. The server then copied the continent into every JSON spot.

## Baseline

At `c2a938c`, the planning probe measured the following peak heap during `accept_cty` in a release build:

| Body | Bytes | Peak heap | Result |
| --- | ---: | ---: | --- |
| Bundled `cty.dat` | 102,327 | 1,412,130 | Accepted |
| Bundled plus 1 MiB continent, 50 aliases | 1,151,234 | 55,307,893 | Accepted |
| Bundled plus 1 MiB continent, 300 aliases | 1,152,934 | 317,453,343 | Accepted |
| Bundled plus 2.3 million duplicate aliases | 7,002,405 | 562,932,843 | Accepted |

An 8,388,609-byte body with a 1 MiB continent and repeated aliases aborted under a 4 GiB address-space cap. Seven MiB of colons used about 126 MiB just to collect malformed header fields. The 3.5 million two-byte aliases in the ticket cannot fit in 8 MiB because commas add a byte; the test uses 2.44 million. The prototype's unchecked parser reduced the bundled file's peak to 730,474 bytes, the 300-alias case to 2,617,418 bytes, and the ticket-shaped case to 2,115,053 bytes.

## Decision

1. A downloaded `cty.dat` uses `Table::parse_checked`. Explicit `--cty` files and SHA-256 pins retain MAN-316 D5's unchecked semantics.
2. Validation scans borrowed text before building a table. It refuses the first implausible value. Malformed headers with other than eight fields are still skipped, preserving the web-page rejection reason.
3. The parser stores one `Entry` per entity and effective CQ zone. Rows hold indices. A `BTreeMap` deduplicates on insertion: first plain alias wins; a starred subentity replaces it, and the last starred one wins. Header splitting is bounded to nine pieces.
4. Downloads are limited to 8 times the built-in copy's bytes and 8 times its distinct-prefix count in alias tokens. Duplicate aliases and `=VERSION` count toward the latter.
5. Header name length is at most 64 bytes. Other header fields are at most 16 bytes. Alias prefix length is at most 32 bytes. Continents are `AF`, `AN`, `AS`, `EU`, `NA`, `OC`, `SA`; CQ zones and overrides are 1 to 40; latitude is -90 to 90; raw longitude is -180 to 180. Bounds are inclusive. ITU zone and UTC offset have a length bound only.
6. The BOM is removed, then byte count checked, then all fields and aliases checked, then the four existing completeness checks run in their previous order. The existing UTF-8 check in the refresh path still precedes this.
7. Refusal values borrow the input; log text goes through `quoted_line`, which limits quoted values to 60 characters and masks control characters.
8. The server's spot schema is unchanged. Valid downloaded continents are two bytes, so the per-spot copy is bounded.
9. The unchecked operator path can still use memory proportional to distinct `(entity, zone)` pairs, at most 65,536 zones per entity. Operator files are trusted under MAN-316 D5. Accepted cache files pass the new gate.

The nine new rejection reasons, including their operator-facing wording, are:

- `it is 8368620 bytes, over 8 times the built-in copy's 102327`
- `it lists over 57144 aliases, 8 times the built-in copy's 7143 prefixes`
- `entity "Evil" has a 524288-byte continent, over 16`
- `entity "Bad Geography" has continent "ZZ", not AF, AN, AS, EU, NA, OC or SA`
- `entity "Bad Geography" has CQ zone "41", not 1 to 40`
- `entity "Bad Geography" has latitude "nan", not -90 to 90`
- `entity "Bad Geography" has longitude "180.1", not -180 to 180`
- `entity "Bad Geography" has a 33-byte alias "QQ9AAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", over 32`
- `entity "Bad Geography" has alias "QQ9(41)" with CQ zone "41", not 1 to 40`

Each quoted value passes through `quoted_line`, so the text is cut at 60 characters and control characters show as `?`.

## Upstream check

On 2026-12-28, `curl -sS -o /tmp/man797-up/cty.dat -D /tmp/man797-up/headers https://www.country-files.com/cty/cty.dat` fetched 108,306 bytes. `Last-Modified` was Thu, 24 Dec 2026 22:07:22 GMT. `sha256sum /tmp/man797-up/cty.dat` printed `eb160e20f22bff3e94e77ee89efe77d1d912c92d925eec285c8fbef15c9294a1`. `cargo run -p manta-spot --locked --example zz_man797_upstream -- /tmp/man797-up/cty.dat` (temporary example removed afterward) printed `ACCEPTED 7632 prefixes, 108306 bytes`.

## Residual

Explicit files and pins remain outside the plausibility gate, by operator choice. Their parser no longer clones the full entity for each alias. Refresh failure persists only in process; a rejected download is tried again after one hour.

## Tests

- Memory and download limits: `the_tickets_8_mib_body_is_rejected_within_twice_its_size`, `the_unchecked_parser_keeps_one_copy_of_an_entity_whatever_its_alias_count`, `the_unchecked_parser_does_not_copy_an_entity_per_alias`, `a_body_of_colons_allocates_no_field_list`, `an_oversized_field_under_the_size_cap_is_rejected_before_any_copy`, `an_alias_flood_under_the_size_cap_is_rejected_before_any_copy`.
- Parser semantics: `parse_checked_counts_every_alias_against_the_cap`, `parse_checked_takes_the_bundled_file_with_room_to_spare`, `operator_files_stay_unchecked`, `a_later_starred_subentity_wins_a_shared_alias`, `a_duplicate_plain_alias_keeps_the_first_entity`.
- Geography and boundaries: `accept_cty_rejects_each_implausible_field`, `accept_cty_takes_every_boundary_value`, `accept_cty_takes_the_bundled_file`.
- Refresh path and daemon: `refresh_once_keeps_the_table_when_a_cty_download_is_implausible`, `man797_scenario_2_a_cty_download_with_an_unknown_continent_is_refused_and_the_built_in_copy_stays`, `man797_scenario_1_an_8_mib_cty_body_is_refused_and_the_daemon_keeps_running`.
- Documentation: `cargo test -p manta-cli --locked --test docs_consistency` passed 135 tests.
