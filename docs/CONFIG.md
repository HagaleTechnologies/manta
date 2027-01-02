# manta configuration reference

One TOML file configures `manta run`, `soak` and `doctor`. `manta config init`
writes a scaffold that lists every key, commented out at its default, and
`manta config check --config FILE` validates a file without opening a receiver
or binding a port. [`manta.example.toml`](../manta.example.toml) is that
scaffold with `[server]` and `station_callsign` already uncommented, ready to
copy to `manta.toml`. The design is recorded in
[DECISIONS/2026-10-06-man261-config-surface.md](DECISIONS/2026-10-06-man261-config-surface.md).

This page gives each key's default, which commands act on it, and the flag that
overrides it. For what a decode-core key means, follow the link in its Notes
cell to [SPEC §9](SPEC-decode-core.md#9-configuration-keys) or
[SPEC-v2 §7](SPEC-decode-core-v2.md#7-configuration-keys-v1-9-additive); this
page does not repeat them.

## Precedence

A value comes from the first of these that sets it:

1. a command-line flag;
2. a `MANTA_<TABLE>_<KEY>` environment variable, such as
   `MANTA_INPUT_FREQ_HZ` for `input.freq_hz`;
3. the config file;
4. the built-in default.

`--config FILE` names the file. Without it, `run`, `soak`, `doctor`, `check`,
`status`, `health` and `config check` read the path from `MANTA_CONFIG`. The
same seven commands apply the `MANTA_*` variables, though `status` and `health`
apply them only when `--config` or `MANTA_CONFIG` names a file. Given
`--addr`, `status` and `health` load no config file and apply no `MANTA_*`
variable: they dial that address even when `MANTA_CONFIG` names a missing or
invalid file, and check neither the file nor the variables. `decode`,
`oracle` and `bench sensitivity` read only the file `--config` names and never
the environment, so their output does not depend on it. `[[rbn_uplink]]`,
`[[skimmer_relay]]`, `[[wsjtx_relay]]`, `[pskreporter]` and `[[wsjtx_output]]`
cannot be set from the environment. `[callsign_lookup]` can, through
`MANTA_CALLSIGN_LOOKUP_*`, so the QRZ.com password can stay out of the file. An unknown table, key or `MANTA_*` variable is an
error that names it; `MANTA_GIT_SHA` and `MANTA_FEATURES` are build-time
variables and are skipped at run time.

A live session raises each input thread's scheduling priority, because that
thread reads the source (a network radio's UDP stream) as well as running
its front end: QoS user-interactive on macOS, nice `-10` on Linux when the
process may set it (`CAP_SYS_NICE` or an `RLIMIT_NICE` allowance; otherwise
unchanged). The log says
what was granted (`reader thread priority` in the run log). `MANTA_INPUT_PRIORITY=normal` turns the raise off; it is
not a config key (MAN-736).

A `MANTA_*` variable set to the empty string counts as unset: it does not
override or clear the file's value. `MANTA_INPUT_PASSWORD=""` therefore keeps
a password set in the file, even alongside a `MANTA_INPUT_HOST` that points at
a different receiver; to drop a file password, remove it from the file.
`MANTA_INPUT_TYPE` set to a type other than the file's `input.type` discards
the file's whole `[input]` table, shared keys such as `freq_correction_ppm`,
`center_freq_hz` and `capture_rate_hz` included, before the other
`MANTA_INPUT_*` variables apply. A relative path set in the file resolves against the
file's directory; one from a flag or a `MANTA_*` variable resolves against the
working directory. [SPEC §9](SPEC-decode-core.md#9-configuration-keys) gives
the full rules, including how variable values are typed.

## Which commands read which tables

Every command that takes `--config` validates the whole file. Only the tables
listed here change what the command does.

| Command | Tables it applies | Environment |
|---|---|---|
| `run` (alias `listen`) | all fifteen except `[ensemble]`, which it refuses until the live path builds the ensemble | yes |
| `soak` | `[input]` `[spot]` `[detector]` `[decode]`; `[server]` is ignored with a note | yes |
| `doctor` | `[input]` `[spot]` `[detector]` `[decode]`, plus `[server]`, `[[rbn_uplink]]` and `[rbn_compare]` to check them without starting a server or logging in (MAN-126; see [RUNBOOKS/setup-checks.md](RUNBOOKS/setup-checks.md)) | yes |
| `config check` | all fifteen, resolved exactly as `run` resolves them; it reads `[ensemble]`'s profiles and prints one `ensemble:` line | yes |
| `check` | `[input]`: the source, `capture_rate_hz` and `center_freq_hz` | yes |
| `status` | `[server]` `metrics_bind_addr` and `metrics_port`, to find the daemon | yes, but `MANTA_SERVER_*` only alongside a config file; `--addr` loads no config file and applies no `MANTA_*` variable |
| `health` | `[server]` `metrics_bind_addr` and `metrics_port`, to find the daemon's `/healthz`; a named config that resolves to no `[server]` table is an error | yes, but `MANTA_SERVER_*` only alongside a config file; `--addr` loads no config file and applies no `MANTA_*` variable |
| `decode` | `[decode]` `[detector]` `[spot]` `[ensemble]` and `input.freq_correction_ppm` plus `input.dc_block`, `input.impulse_suppress` and the IQ keys; entries that disagree on ppm need `--freq-correction-ppm`; conflicting conditioning settings require a config for the recording's receiver | no |
| `oracle` | `[decode]` | no |
| `bench sensitivity` | `[decode]` `[detector]` | no |
| `grade` | `[rbn_compare]` `window_secs`, the tolerances and the spotter lists, from the file `--config` names; its flags win | no |

`run` starts the telnet, JSON and metrics servers, the live-state stream
when `live_port` is set, and any uplink, only when the resolved config has a
`[server]` table. The table can come from the file
or a `MANTA_SERVER_*` environment variable.

## Checking a file

```console
$ manta config init --out manta.toml
$ manta config check --config manta.toml
manta.toml: valid (from --config)
environment: none
server: none (manta run starts no servers)
rbn_uplink: none
input: type=unset (the default sound card, unless a command-line flag picks the source)
spot: allowlist=none blocklist_path=none notch_path=none cty_path=bundled scp_path=bundled cty_sha256=none scp_sha256=none refresh_lists=off list_cache_dir=none cty_url=https://www.country-files.com/cty/cty.dat scp_url=https://www.supercheckpartial.com/MASTER.SCP
detector: defaults
decode: engine=legacy (other keys default)
```

`config check` runs `run`'s config stage, `MANTA_*` variables included, and
prints one line per table on stdout: the keys the file or environment set, plus
the values that matter for that table. Notes go to stderr, for example a
warning that the built-in `cty.dat` is more than 180 days old. It exits 0 when
the file is valid and 1, naming the key and the problem, when it is not. It
also rejects an uncommented `<...>` placeholder, the example callsign `N0CALL`
and two servers on one port. Without `--config` or `MANTA_CONFIG` it checks
`manta.toml` in the current directory, which `run` never reads on its own.
`manta config init --out -` prints the scaffold instead of writing it, and
`init` will not replace an existing file without `--force`. See
[DECISIONS/2026-10-07-man76-config-check-init.md](DECISIONS/2026-10-07-man76-config-check-init.md).

On Unix, when the file sets `[input]` `password` or `[callsign_lookup]`
`qrz_password` and any user on the machine can read it (the other-read bit, as
in mode 0644), `config check` prints a note and `run` logs the same text once as
a warning at startup. Neither changes the exit code, and neither prints the
password or its length. A group-readable file (0640, the Docker and macOS
setups in [packaging/README.md](../packaging/README.md)) and a password set only
through `MANTA_*` get no note. Only the file's own other-read bit is examined:
group bits, ACLs and the parent directory are not, so a 0644 file inside a 0700
directory still gets the note. See
[DECISIONS/2027-01-02-man774-readable-config-password-note.md](DECISIONS/2027-01-02-man774-readable-config-password-note.md).

```text
note: manta.toml holds a password ([input] password) that other users on this machine can read -- run chmod 600 manta.toml
```

**Reloading without a restart.** On Unix, `SIGHUP` to a `run` daemon (a config
with a `[server]` table) re-reads the file and applies `[spot]` `allowlist`,
`blocklist_path` and `notch_path`, and each `[[rbn_uplink]]` block's `dry_run`.
It also applies `[[band_set]]` edits and `freq_hz` edits for live-retunable
protocol-1 inputs. `[recording].max_bands` and `contest_bands` apply at the
next chunk, and `min_free_gb` at the next free-space check. Every other key,
`cty_path`, `scp_path` and the list-refresh keys included,
needs a restart; a reload logs the changed keys it did not apply. A
`refresh_lists` download replaces `cty.dat`, `MASTER.SCP` or, with
`pattern_url` set, the callsign-pattern list on its own schedule, not on
`SIGHUP`. A file that fails the checks above is
logged and ignored. See
[DECISIONS/2026-10-10-man78-live-reload.md](DECISIONS/2026-10-10-man78-live-reload.md).

## Columns

- **Default** is the built-in value. A key with no default reads
  `none; example ...`, with the scaffold's example value, followed by what
  leaving it unset means.
- **Wired** says when the key changes behaviour. `live` means every command
  that applies the table (see the matrix above) acts on it.
  `live: <condition>` means only under that condition. `; reloads on SIGHUP`
  marks the keys a reload applies.
- **Notes** gives units, range and the flag that overrides the key, if any.

## [server]

The telnet, JSON and metrics servers, the optional live-state stream
(`live_port`) and the optional RTTY telnet server (`rtty_telnet_port`). Only
`run` starts them. `doctor` reads
the table to check that each listener's address and port can bind right now
and that `station_callsign` is not the example `N0CALL`. `status` reads
`metrics_bind_addr` and `metrics_port` to find a running daemon, from the file
`--config` or `MANTA_CONFIG` names plus any `MANTA_SERVER_*` overrides; with
neither it dials `127.0.0.1:7302`. `health` reads the same two keys the same
way to probe `/healthz`, but exits 1 when the named file plus overrides resolve
to no `[server]` table, since `run` then serves no `/healthz`. `--addr` skips
the config for both. The table needs `station_callsign`.

| Key | Default | Wired | Notes |
|---|---|---|---|
| `station_callsign` | none; example `"N0CALL"`; required whenever `[server]` is present | live: `run` with `[server]` | Sent as the spotter of every spot. `run` and `config check` reject `N0CALL`; the accepted forms are in [SPEC §9](SPEC-decode-core.md#9-configuration-keys). |
| `operator_name` | none; example `"Art"`; unset leaves it out of the greeting | live: `run` with `[server]` | Your name in the telnet greeting that clients and RBN's Aggregator read. Free text, no control characters. |
| `operator_qth` | none; example `"Richmond Hill, ON"`; unset leaves it out of the greeting | live: `run` with `[server]` | Your location in the telnet greeting. Free text, no control characters. |
| `operator_grid` | none; example `"FN03GW"`; unset leaves it out of the greeting | live: `run` with `[server]` | Maidenhead locator for the greeting, 4 or 6 characters. Also every JSON spot's `deGrid`, and its square's centre is `deLat`/`deLon` unless `operator_lat`/`operator_lon` are set (MAN-138). |
| `operator_lat` | none; example `43.9375`; unset with no `operator_grid` sends `deLat` as `null` | live: `run` with `[server]` | Station latitude for JSON spots' `deLat`, decimal degrees, -90 to 90, south negative. Set with `operator_lon` or not at all; alongside `operator_grid` the point must lie inside that square, or config loading fails. See [DECISIONS/2026-10-11-man138-station-location.md](DECISIONS/2026-10-11-man138-station-location.md). |
| `operator_lon` | none; example `-79.4583`; unset with no `operator_grid` sends `deLon` as `null` | live: `run` with `[server]` | Station longitude for JSON spots' `deLon`, decimal degrees, -180 to 180, west negative. Same pair and inside-the-grid rules as `operator_lat`. |
| `bind_addr` | `"0.0.0.0"` | live: `run` with `[server]` | Address the telnet (both, with `rtty_telnet_port`) and JSON servers listen on; it does not move the metrics listener. See [RUNBOOKS/network-exposure.md](RUNBOOKS/network-exposure.md). |
| `metrics_bind_addr` | `"127.0.0.1"` | live: `run` with `[server]`, `status` and `health` | Address of `/metrics` and `/healthz`, which have no password. See [DECISIONS/2026-10-08-man132-metrics-loopback-bind.md](DECISIONS/2026-10-08-man132-metrics-loopback-bind.md). |
| `telnet_port` | `7300` | live: `run` with `[server]` | DX-cluster telnet port. Serves CW spots only (MAN-322). |
| `json_port` | `7301` | live: `run` with `[server]` | JSON Lines and WebSocket spot stream; both share this port. |
| `metrics_port` | `7302` | live: `run` with `[server]`, `status` and `health` | Prometheus metrics port; `manta status` and `manta health` dial it when given `--config` or `MANTA_CONFIG` and no `--addr`. |
| `live_port` | none; example `7303`; unset runs no live-state listener | live: `run` with `[server]`; restart required | Live-state stream port; see [LIVE-STATE.md](LIVE-STATE.md). |
| `live_bind_addr` | `"127.0.0.1"` | live: `run` with `[server]` and `live_port`; restart required | Address of the live-state listener, which has no password. The stream carries every track's decoded text; set `"0.0.0.0"` only for a dashboard on another machine, and firewall `live_port`. See [RUNBOOKS/network-exposure.md](RUNBOOKS/network-exposure.md). |
| `rtty_telnet_port` | none; example `7304`; unset runs no RTTY telnet listener | live: `run` with `[server]`; restart required | RTTY DX-cluster telnet port, on `bind_addr`. Same greeting, commands and `line_format` as `telnet_port`, but it serves RTTY spots only, with speed in baud (`45 BPS`); `sh/dx CW` returns no rows here, as `sh/dx RTTY` does on `telnet_port`. Must differ from the other ports. See [MAN-322](DECISIONS/2026-11-01-man322-rtty-spot-outputs.md). |
| `line_format` | `"rbn"` | live: `run` with `[server]` | Telnet spot-line layout, `"rbn"` or `"skimmer"`, on both telnet listeners. The uplink always sends the `"rbn"` layout. |
| `status_interval_secs` | `60` | live: `run` with `[server]` | Seconds between one-line status reports in the log; `0` turns them off. |
| `silent_input_warning_secs` | `600` | live: `run` with `[server]` and 2+ `[[input]]` | Seconds an input may decode no spots, while another input decodes some, before manta warns and sets `manta_input_silent{source}` to 1; `0` turns the check off; otherwise 60 to 86400. See [MAN-14](DECISIONS/2026-10-19-man14-per-receiver-hearing-visibility.md). |
| `history_minutes` | `30` | live: `run` with `[server]`; restart required | Telnet replay retention in whole minutes, 0–1440, measured from the newest published spot's sample timestamp. Keeps at least the newest 50 spots and at most 10,000; `0` keeps only the newest 50. Loggers request `sh/dx 30m`; bare `sh/dx` returns 10 rows. See [MAN-93](DECISIONS/2026-10-11-man93-sh-dx-history-window.md). Also bounds the separate JSON resume history, with spots and grades together under the same floor and ceiling, counted in records; see [MAN-137](DECISIONS/2026-10-14-man137-json-stream-resume.md). |
| `json_spot_policy` | `"canonical"` | restart required | Lowest admission level the local JSON Lines and WebSocket stream (`json_port`) carries: `"canonical"` or `"permissive"`. Any other value fails config load. Permissive adds spots canonical outputs omit, such as W1AW (MAN-635). Telnet, the RBN uplink, live RBN comparison and PSKReporter stay canonical; local WSJT-X output carries every spot. See [MAN-635](DECISIONS/2026-12-18-man635-w1aw-permissive-only.md). |
| `telnet_max_connections_per_ip` | `16` | live: `run` with `[server]` | Open telnet connections per client IP; `0` removes the limit. Each telnet listener counts separately. See [RUNBOOKS/network-exposure.md](RUNBOOKS/network-exposure.md). |
| `json_max_connections_per_ip` | `16` | live: `run` with `[server]` | Open JSON and WebSocket connections per client IP; `0` removes the limit. The live-state listener applies the same quota, counted separately. |
| `metrics_max_connections_per_ip` | `8` | live: `run` with `[server]` | Open metrics connections per client IP; `0` removes the limit. |
| `telnet_max_commands_per_ip` | `30` | live: `run` with `[server]` | Telnet commands per client IP per 10 seconds; `0` removes the limit. Each telnet listener counts separately. |
| `json_max_pings_per_ip` | `10` | live: `run` with `[server]` | WebSocket pings per client IP per 60 seconds; `0` removes the limit. The live-state listener applies the same budget, counted separately. |
| `metrics_max_requests_per_ip` | `60` | live: `run` with `[server]` | Metrics connections per client IP per 60 seconds; `0` removes the limit. |

## [[rbn_uplink]]

One block per upstream collector. A block needs a `[server]` table, and the
environment cannot set these keys. Going live (`dry_run = false`) also needs
`[server].operator_grid` set to a 6-character Maidenhead locator (e.g.
`"FN03ab"`); `config check` refuses a live block without one (MAN-319). Only
`run` logs in; `doctor` opens and
immediately closes one TCP connection to each enabled target, sending
nothing, and flags an example `login_callsign`.

| Key | Default | Wired | Notes |
|---|---|---|---|
| `enabled` | none; example `true`; required in every block | live: `run` with `[server]` | `false` keeps the block but does not connect. |
| `target_host` | none; example `"<collector-host>"`; required | live: `run` with `[server]` | The collector's host name. `config check` rejects the `<...>` placeholder. |
| `target_port` | none; example `7000`; required | live: `run` with `[server]` | The collector's port. |
| `login_callsign` | none; example `"N0CALL"`; unset logs in as `station_callsign` | live: `run` with `[server]` | Callsign sent at login. `run` and `config check` reject `N0CALL`. |
| `dry_run` | `true` | live: `run` with `[server]`; reloads on SIGHUP | `true` connects and logs in but sends no spots. `false` (going live) needs `[server].operator_grid` set to a 6-character Maidenhead locator (MAN-319); a SIGHUP reload goes live only if the daemon started with one, since `[server]` needs a restart. See [RUNBOOKS/uplink-health.md](RUNBOOKS/uplink-health.md). |
| `spot_types` | `"cq_beacon"` | live: `run` with `[server]` | `"cq_beacon"` sends CQ and beacon spots only, as RBN requires; `"all"` sends every spot. Telnet and JSON still carry every spot. |
| `max_spots_per_minute` | `600` | live: `run` with `[server]` | Max spots written to this target per 60 s window (the window resets at the first spot after it elapses); further spots are counted in `manta_uplink_ceiling_suppressed_total` and skipped, and the connection stays up. `0` disables the ceiling. Needs a restart; SIGHUP reloads only `dry_run`. |

## [rbn_compare]

Live comparison with the Reverse Beacon Network (MAN-301), off by default.
Enabling it needs a `[server]` table. `run` (and so `config check` and a
SIGHUP reload) refuses it on a replayed recording; `soak` never starts it. `doctor` opens and immediately closes
one TCP connection to `feed_host:feed_port`, sending nothing. See
[RUNBOOKS/rbn-comparison.md](RUNBOOKS/rbn-comparison.md).

| Key | Default | Wired | Notes |
|---|---|---|---|
| `enabled` | `false` | live: `run` with `[server]` | `--rbn-compare` turns it on for one run. |
| `feed_host` | `"telnet.reversebeacon.net"` | live: `run` with `[server]`; `doctor` | RBN's public telnet feed. manta logs in and sends nothing else. |
| `feed_port` | `7000` | live: `run` with `[server]`; `doctor` | RBN's CW and RTTY feed; manta keeps CW reports only. |
| `login_callsign` | none; example `"N0CALL"`; unset logs in as `station_callsign` | live: `run` with `[server]` | Callsign sent at login. |
| `window_secs` | `180` | live: `run` with `[server]`; `grade` | 30 to 3600. RBN reports within this many seconds of a spot count. |
| `freq_tol_hz` | `500.0` | live: `run` with `[server]`; `grade` | Further than this from RBN's modal frequency is a frequency disagreement. |
| `speed_tol_wpm` | `3.0` | live: `run` with `[server]`; `grade` | A speed disagreement needs more than this many WPM ... |
| `speed_tol_pct` | `20.0` | live: `run` with `[server]`; `grade` | ... and more than this percent of RBN's median speed. |
| `spotters` | `[]` | live: `run` with `[server]`; `grade` | Only these RBN skimmers count. `--rbn-spotter` replaces it. |
| `exclude_spotters` | `[]` | live: `run` with `[server]`; `grade` | Never count these skimmers. This station's own callsign is always excluded. |
| `skew_warn_ppm` | `2.0` | live: `run` with `[server]` | 0 to 1000; 0 turns the warning off. A band warns after 30 minutes past it (see RUNBOOKS/rbn-comparison.md). |

## [[skimmer_relay]]

Forwards the spots of another CW skimmer on your network (CW Skimmer, SkimSrv
or a second manta) through `[[rbn_uplink]]`, under that skimmer's own call
(MAN-320). One block per skimmer. manta connects to `host:port` by telnet,
sends `callsign` plus CRLF when the skimmer's prompt arrives (with or without
a trailing newline), and then only reads, writing a blank line every 300 s to
notice a vanished peer. It reads `DX de` lines in the RBN layout (with the
mode column) and in CW Skimmer's and manta's `skimmer` layout (without it),
and forwards a line only when it is a CW spot whose `DX de` spotter, with
`-#` stripped, equals `callsign`. It sends no `SKIMMER/SETT` and no password.
Failed or dropped connections are retried with 1 s→60 s backoff.

An enabled block needs an enabled `[[rbn_uplink]]` (which needs `[server]`),
and the environment cannot set these keys. Every key needs a restart; a
SIGHUP never applies them. The uplink's `dry_run`, `spot_types` and
`max_spots_per_minute` apply to relayed spots as to manta's own, and
relayed spots never appear on manta's telnet, JSON or stdout output. The
SNR is forwarded as the skimmer quoted it (500 Hz). `doctor` does not
check this table. See `manta_relay_*` in [METRICS.md](METRICS.md).

| Key | Default | Wired | Notes |
|---|---|---|---|
| `enabled` | `true` | live: `run` with `[server]` and an enabled `[[rbn_uplink]]` | `false` keeps the block but does not connect. |
| `host` | none; example `"<skimmer-host>"`; required | live: `run` with `[server]` and an enabled `[[rbn_uplink]]` | The skimmer's host name or address. `config check` rejects the `<...>` placeholder. |
| `port` | none; example `7300`; required | live: `run` with `[server]` and an enabled `[[rbn_uplink]]` | The skimmer's telnet port: CW Skimmer 7300 and SkimSrv 7310 by default; for a second manta, its `telnet_port`. |
| `callsign` | none; example `"N0CALL-2"`; required | live: `run` with `[server]` and an enabled `[[rbn_uplink]]` | `CALL` or `CALL-N` (`-1` through `-99`), uppercased. Sent as the login and used as the spotter on every forwarded line; only lines the skimmer spotted under this call are forwarded. It may not be `[server].station_callsign` or any `[[rbn_uplink]].login_callsign`, since manta already forwards its own spots. `N0CALL` is rejected. |

Load errors (`check`, `run`, `doctor`, `config check` and a SIGHUP reload all
raise them, exit 1):

```
manta.toml: [[skimmer_relay]] 192.168.1.20:7300 forwards spots only through [[rbn_uplink]] -- add an enabled [[rbn_uplink]] block, or set enabled = false on this relay
manta.toml: [[skimmer_relay]] 192.168.1.20:7300 has callsign = "W1ABC", this station's own call -- a skimmer relay forwards another skimmer's spots under that skimmer's own call (e.g. "W1ABC-2"); manta already forwards its own
manta.toml: [[skimmer_relay]] 192.168.1.20:7300 is listed twice
manta.toml: skimmer_relay must be written [[skimmer_relay]] (an array of tables)
manta.toml: [[skimmer_relay]]: callsign "W1ABC-100" is not a plausible callsign (an SSID must be -1 through -99)
manta.toml: [[skimmer_relay]]: host "<skimmer-host>" is the scaffold placeholder -- set the skimmer's host name or address
```

## [[wsjtx_relay]]

Listens for WSJT-X or JTDX decodes by UDP and forwards new FT8/FT4 `CQ`
decodes through `[[rbn_uplink]]` as digital spots (MAN-320). In WSJT-X, set
Settings > Reporting > UDP Server to the `listen` address. manta never sends a
datagram back. It learns each WSJT-X instance's dial frequency and mode from
its `Status` messages (several instances can share one listener), adds the
decode's audio offset to the dial frequency, and drops replays, `.wav`
playback, low-confidence decodes, decodes from an instance it has no dial
frequency for yet, modes other than FT8 and FT4, messages that are not a
`CQ`, hashed `<...>` calls, and the same call, mode and band within 600 s.
The SNR is WSJT-X's own figure (2500 Hz), not converted to 500 Hz. The spot
is timed by its arrival.

An enabled block needs an enabled `[[rbn_uplink]]` (which needs `[server]`),
and the environment cannot set these keys. Every key needs a restart; a
SIGHUP never applies them. The uplink's `dry_run`, `spot_types` and
`max_spots_per_minute` apply. `doctor` does not check this table.

**The listener is unauthenticated.** Anything that can send a UDP datagram to
`listen` can put spots on the uplink under `callsign`. Keep it on
`127.0.0.1` unless WSJT-X runs on another machine; see
[RUNBOOKS/network-exposure.md](RUNBOOKS/network-exposure.md).

**Multicast.** Only one program can own a unicast UDP port. If another program
(GridTracker, JTAlert, a logger) already listens on WSJT-X's port, set WSJT-X's
UDP Server to an IPv4 multicast group (e.g. `224.0.0.1`) and point every
listener, manta included, at it: `listen = "224.0.0.1:2237"` sets address
reuse, binds `0.0.0.0:2237` (on macOS the group address, `224.0.0.1:2237`,
so it can share the port with a program that sets only address reuse) and
joins the group. IPv6 multicast is rejected. A taken unicast port stops
`manta run` at startup:

```
error: [[wsjtx_relay]] cannot listen on 127.0.0.1:2237: Address already in use (os error 98) -- another program may own the port; set WSJT-X's UDP Server to a multicast group (e.g. 224.0.0.1) and listen there
```

| Key | Default | Wired | Notes |
|---|---|---|---|
| `enabled` | `true` | live: `run` with `[server]` and an enabled `[[rbn_uplink]]` | `false` keeps the block but does not listen. |
| `listen` | `"127.0.0.1:2237"` | live: `run` with `[server]` and an enabled `[[rbn_uplink]]` | `IP:port`; `127.0.0.1:2237` is WSJT-X's default UDP server. An IPv4 multicast group binds `0.0.0.0:port` (the group address on macOS) with address reuse and joins the group; IPv6 multicast is rejected. Port `0` picks a free port, which the startup log names. |
| `callsign` | none; example `"N0CALL"`; required | live: `run` with `[server]` and an enabled `[[rbn_uplink]]` | `CALL` or `CALL-N` (`-1` through `-99`), uppercased. The spotter on every forwarded FT8/FT4 line. The station's own call is allowed here, since FT8 spots are a different mode from manta's CW. `N0CALL` is rejected. |

Load errors (exit 1, from the same entry points as `[[skimmer_relay]]`'s):

```
manta.toml: [[wsjtx_relay]] 127.0.0.1:2237 forwards spots only through [[rbn_uplink]] -- add an enabled [[rbn_uplink]] block, or set enabled = false on this relay
manta.toml: [[wsjtx_relay]] 127.0.0.1:2237 is listed twice
manta.toml: [[wsjtx_relay]]: listen "[ff02::1]:2237" is an IPv6 multicast group -- use an IPv4 group such as "224.0.0.1:2237", or a unicast address
```

## [pskreporter]

Reports validated spots to PSKReporter (pskreporter.info) as IPFIX datagrams
over UDP, in the format PSKReporter's developer page describes (MAN-142).
Each report carries the spotted call, its RF frequency in whole Hz, the SNR
(manta's 2500 Hz figure, rounded), the mode (`CW`, or `RTTY`) and the spot's
time. The receiver is `[server].station_callsign` without its `-N` SSID, at
the `[server]` locator, with decoding software `manta <version>` and
`antenna`. PSKReporter's own rules set the pace: each call is reported at
most once per band every 300 s, and manta sends at most one datagram every
300 s (sooner only when a datagram would pass 1400 bytes), never when nothing
is pending. The first datagram goes out 300 to 329 s after startup. At
shutdown manta sends what is still pending.

An enabled table needs `[server]` with a location: `operator_grid`, or
`operator_lat` and `operator_lon`. The environment cannot set these keys.
Every key needs a restart; a SIGHUP never applies them. `doctor` does not
check this table.

**Reports are public.** Anyone can see them on PSKReporter's map and
statistics pages, under the station call at its locator. That is why
`enabled` defaults to `false`. Do not also report the same call from WSJT-X,
JTDX or CW Skimmer: PSKReporter would get every spot twice.

**File replay.** A file replay reports only to a loopback `host`
(`127.0.0.0/8` or `localhost`), so a recording's spots never reach the public
map. With any other host, `manta run` prints this note and starts no
reporter (the metric families still show, at 0):

```
note: [pskreporter] is off for file replay: report.pskreporter.info is not a loopback address, and a recording's spots must not reach PSKReporter's public map
```

| Key | Default | Wired | Notes |
|---|---|---|---|
| `enabled` | `false` | live: `run` with `[server]` | `true` reports spots publicly to PSKReporter. |
| `host` | `"report.pskreporter.info"` | live: `run` with `[server]` | PSKReporter's collector, or a local test listener's IPv4 address. Resolved when the first datagram is due and again hourly; never at startup. IPv6 addresses are rejected: PSKReporter has none. |
| `port` | `4739` | live: `run` with `[server]` | PSKReporter's IPFIX port. `14739` is PSKReporter's packet-analysis test listener. |
| `antenna` | `""` | live: `run` with `[server]` | Shown on PSKReporter's map, e.g. `"Inverted V at 12 m"`. At most 254 bytes, no control characters; empty sends an empty field. |
| `spot_types` | `"cq_beacon"` | live: `run` with `[server]` | `cq_beacon` (CQ and beacon spots) or `all`, as for `[[rbn_uplink]]`. |

Load errors (exit 1, from `config check`, `run`, `doctor` and a SIGHUP
reload alike):

```
manta.toml: [pskreporter] needs a [server] table (it reports the spots the servers publish)
manta.toml: [pskreporter] is enabled but [server] has no location -- set [server].operator_grid (e.g. "EM10dh") or operator_lat and operator_lon; PSKReporter places every report at the receiver's locator
manta.toml: [pskreporter]: host is empty -- set PSKReporter's host name ("report.pskreporter.info") or a test listener's IPv4 address
manta.toml: [pskreporter]: host "::1" is an IPv6 address -- PSKReporter has no IPv6 address; use a host name or an IPv4 address
manta.toml: [pskreporter]: port 0 is not a port -- PSKReporter listens on 4739 (14739 for its test listener)
manta.toml: [pskreporter]: antenna is 300 bytes; PSKReporter keeps at most 254
manta.toml: [[pskreporter]] is not supported -- use a single [pskreporter] table
MANTA_PSKREPORTER_ENABLED: [pskreporter] cannot be set from the environment; use the config file
```

## [[wsjtx_output]]

Sends every validated spot to `destination` as WSJT-X UDP `NetworkMessage`
datagrams (schema 3), for loggers that already listen for WSJT-X, such as
GridTracker or JTAlert (MAN-142). Each band is its own WSJT-X instance,
`manta-20m`, `manta-40m` and so on (`manta-unknown` outside the amateur
bands). manta sends a `Heartbeat` when an instance first appears and every
15 s after, a `Status` (dial frequency, mode `CW` or `RTTY`, the station call
and grid) before a spot on a new kHz or mode and after each heartbeat, one
`Decode` per spot (`CQ <call>` for a CQ spot, `DE <call>` for every other
type; the 2500 Hz SNR; `Low confidence` for a tentative spot), and a `Close`
per instance at shutdown. It never sends `QSO Logged` or `Logged ADIF`, and
never reads from the socket.

Every block may be repeated with another `destination`. An enabled block
needs `[server]`; the environment cannot set these keys. Every key needs a
restart; a SIGHUP never applies them. `doctor` does not check this table. A
file replay runs it, with WSJT-X's `Off air` flag set on every `Decode`.

**Anyone on the network can read it.** A unicast `destination` reaches one
host. A broadcast address (manta sets `SO_BROADCAST`) or a multicast group
(TTL 1, loopback on) reaches every host on the local segment. See
[RUNBOOKS/network-exposure.md](RUNBOOKS/network-exposure.md).

**Sharing a multicast group.** If WSJT-X, a logger and manta's own
`[[wsjtx_relay]]` already share a group such as `224.0.0.1:2237` (see the
`[[wsjtx_relay]]` section above), point `destination` at the same group.
`[[wsjtx_relay]]` ignores every datagram whose `Id` starts with `manta-`,
counts it as `own_output`, and never forwards it to the uplink.

| Key | Default | Wired | Notes |
|---|---|---|---|
| `destination` | none; example `"127.0.0.1:2237"`; required | live: `run` with `[server]` | A logger's `IP:port`, an IPv4 broadcast address such as `192.168.1.255:2237`, or an IPv4 multicast group such as `224.0.0.1:2237`. Port `0`, `0.0.0.0`, `::` and IPv6 multicast are rejected. |
| `enabled` | `true` | live: `run` with `[server]` | `false` keeps the block but sends nothing. |

Load errors (exit 1, from the same entry points as `[pskreporter]`'s):

```
manta.toml: [[wsjtx_output]] needs a [server] table (it sends the spots the servers publish)
manta.toml: [[wsjtx_output]] 192.168.1.255:2237 is listed twice
manta.toml: [[wsjtx_output]]: destination "0.0.0.0:2237" is not an address manta can send to -- use a logger's address, a broadcast address such as "192.168.1.255:2237", or a multicast group such as "224.0.0.1:2237"
manta.toml: [[wsjtx_output]]: destination "[ff02::1]:2237" is an IPv6 multicast group -- use an IPv4 group such as "224.0.0.1:2237", or a unicast address
manta.toml: wsjtx_output must be written [[wsjtx_output]] (an array of tables)
MANTA_WSJTX_OUTPUT_DESTINATION: [[wsjtx_output]] cannot be set from the environment; use the config file
```

## [callsign_lookup]

Spots only callsigns QRZ.com lists (MAN-318), off by default. A call QRZ.com
reports as not found is not spotted on any surface (telnet, JSON/WebSocket,
the RBN uplink, stdout); stderr says `callsign lookup: <CALL> not spotted:
QRZ.com does not list it (answer kept 24 h)` and
`manta_callsign_lookup_withheld_total` counts it. Validation runs every other
check first and asks QRZ.com last, so a call it would reject anyway costs no
lookup. A spot waits at most 10 s for an answer: one QRZ.com does not give in
time, a network error or a refused login spots it anyway, counted in
`manta_callsign_lookup_unverified_total` (see
[METRICS.md](METRICS.md#metric-families)). Answers, found or not found, are
kept 24 h in memory, so a call is looked up at most once a day per run;
failures are never kept. A held spot is published up to 10 s after its
`timestamp`, after spots decoded later.

- **Live sources only.** A file replay prints `note: callsign lookup is off
  for file replay, so the run is repeatable` and looks nothing up. Works with
  or without `[server]` (without it, no metrics). Restart-only: a SIGHUP that
  changes the table keeps the running values.
- **Exempt calls.** Calls on `[spot].allowlist` are never looked up and spot
  as before. QRZ.com does not list every licensed station: put known
  exceptions on the allowlist.
- **Account.** Needs a QRZ.com account; QRZ says its XML service needs a
  Logbook Data subscription beyond testing. A wrong password makes QRZ.com
  block the user name for 10 minutes, so manta tries a refused login again
  only after 600 s (24 h after QRZ's `Connection refused`).
- **Network.** Outbound HTTPS to `xmldata.qrz.com:443`, honouring
  `HTTPS_PROXY`. The password and session key go only in TLS POST bodies,
  never in a URL or a log line. At shutdown a stop waits up to 10 s more for
  answers still in flight.

| Key | Default | Wired | Notes |
|---|---|---|---|
| `enabled` | `false` | live: `run` | `true` withholds spots whose callsign QRZ.com does not list. |
| `qrz_username` | `""` | live: `run` | Your QRZ.com user name; required when enabled. `MANTA_CALLSIGN_LOOKUP_QRZ_USERNAME` sets it. |
| `qrz_password` | `""` | live: `run` | Required when enabled. `config check` prints only `set` or `none`. Keep it out of the file with `MANTA_CALLSIGN_LOOKUP_QRZ_PASSWORD`. On Unix, `config check` and `run` warn when the file holds it and any user can read the file. |
| `qrz_url` | `"https://xmldata.qrz.com/xml/current/"` | live: `run` | QRZ.com's XML service. Must be `https://`; `http://` is accepted only to a loopback address (`127.0.0.0/8`, `::1`, `localhost`), for tests and local proxies. |

## [input]

The receiver. `decode` never reads the source keys, and a command-line source
flag (`--device`, `--source`, `--kiwi-host`, `--soapy-driver`, `--hpsdr-host`,
`--ka9q-group`) replaces a typed `[input]` whole, its shared keys included. So does a
`MANTA_INPUT_TYPE` that differs from the file's `type` (see
[Precedence](#precedence)): only the `MANTA_INPUT_*` variables then set
`[input]`. SDRconnect, TCI and rtl_tcp are selected by `type = "sdrconnect"`,
`type = "tci"` or `type = "rtl_tcp"` in a config file; none has a command-line
source flag.
A tci input refuses `freq_hz`, `bands`, `center_freq_hz`,
`iq_calibrated_center_hz`, `digital_modes`, `spectrum_udp`, `record_iq` and
`record_required`, and the flags `--dial-freq-hz` and `--record-iq`. The radio
program owns the centre frequency and can move it while manta runs, and those
keys hold one centre for the whole run. See [GUIDES/tci.md](GUIDES/tci.md).
An rtl_tcp input reads an RTL-SDR dongle from an rtl_tcp server; it refuses
`bands` (one dongle is one band here). rtl_tcp never confirms a setting, so
manta checks what it can before connecting. See
[GUIDES/rtl_tcp.md](GUIDES/rtl_tcp.md).

| Key | Default | Wired | Notes |
|---|---|---|---|
| `type` | none; example `"kiwi"`; unset uses the default sound card, or the source the command line names | live: `run`, `soak`, `doctor`, `check` | `"audio"`, `"file"`, `"kiwi"`, `"soapy"`, `"hpsdr"`, `"ka9q"`, `"sdrconnect"`, `"tci"` or `"rtl_tcp"`. Each type accepts only its own keys below. |
| `name` | none; example `"20m"`; unset uses the input's `type` (`audio` when untyped) | live: `run`, `soak`, `doctor`, `calibrate`, `check` | The input's name in log lines and in `--input NAME`. Letters, digits, `.`, `_` and `-`, starting with a letter or digit, at most 32 characters. Required on every entry when there are several `[[input]]` entries (MAN-13). |
| `device` | none; example `"USB Audio"`; unset uses the system's default input | live: `type = "audio"` | Part of the device's name; `manta devices` lists them. `--device` overrides it. |
| `path` | none; example `"capture.wav"`; required for `type = "file"` | live: `type = "file"` | WAV recording replayed as if live. A named pipe (with `iq = true` and `iq_format`) is read as a live stream instead: another program writes IQ into it as it receives, spots take the current time, and manta exits when the writer closes the pipe (MAN-632). A relative path set in the file is relative to the file's directory; from `--source`, which overrides it, or `MANTA_INPUT_PATH` it is relative to the working directory. |
| `record_iq` | none; example `"captures/session.cf32"`; unset records nothing | `run` only; any type | Records this input's IQ while decoding: little-endian cf32 at this path plus `PATH.meta.jsonl`. Never overwrites, so a restart needs a new name; the directory must exist. A relative path set in the file is relative to the file's directory; from `MANTA_INPUT_RECORD_IQ` or `--record-iq`, which overrides it for a single input, it is relative to the working directory. Each `[[input]]` takes its own; two inputs, or the streams of one `bands` plan, cannot share one. It cannot be combined with `[recording]`, which selects and rotates recordings. See [GUIDES/iq-recording.md](GUIDES/iq-recording.md). |
| `record_required` | `false` | `run` only; any type; needs `record_iq` | When `true`, a recording that cannot continue (a write failure or a writer that falls behind) stops the run and exits 1 instead of decoding on without it; after a write failure the pair is closed at its last complete sample as `stopped` (MAN-617). `MANTA_INPUT_RECORD_REQUIRED` overrides it for a single input; `--record-required` turns it on for one input. Without `record_iq` it fails before any input opens. See [GUIDES/iq-recording.md](GUIDES/iq-recording.md). |
| `spectrum_udp` | none; example `"127.0.0.1:13064"`; unset sends nothing | `run` only; any type with an RF frequency; `soak` and `doctor` ignore it with a note | Sends this input's spectrum to N1MM+'s Spectrum Display, which listens on UDP 13064, as CW Skimmer's "Send Spectrum via UDP" does: one XML `<Spectrum>` datagram about 3 times a second of stream time, each the mean of 125 channelizer hops over the input's passband (93.75 Hz bins). An IP address and port only: no host name, no port 0, and no unspecified, multicast or broadcast address. An input with no real RF frequency (rig audio without `center_freq_hz`) refuses to start. `MANTA_INPUT_SPECTRUM_UDP` sets it for a single `[input]`. Restart-only. Counted in `manta_spectrum_datagrams_total` and `manta_spectrum_dropped_total` when `[server]` is set. See [GUIDES/n1mm-spectrum.md](GUIDES/n1mm-spectrum.md). |
| `spectrum_name` | none; example `"manta 20m"`; unset uses `manta <name>` | `run` only, with `spectrum_udp` | The source name N1MM+ lists for this feed: 1 to 64 characters, no control characters. Needs `spectrum_udp`. A `bands` entry that plans several streams refuses it (each stream then sends as `manta <stream name>`), and two inputs cannot send to one address under one name. `MANTA_INPUT_SPECTRUM_NAME` sets it and stays a string. Restart-only. |
| `iq` | `false` | live: `type = "file"` | `true` for a two-channel IQ recording or a manta IQ recording (`run --record-iq`, found by its `PATH.meta.jsonl`). `--source-iq` sets it. See [GUIDES/iq-recording.md](GUIDES/iq-recording.md). |
| `iq_format` | none; example `"cf32"`; unset reads a WAV or a manta recording | live: `type = "file"` with `iq = true` | Reads `path` as headerless little-endian IQ: `cf32` (float32 I, Q) or `ci16` (int16 I, Q, divided by 32768). Needs `sample_rate_hz` and a centre (`center_freq_hz` or `--dial-freq-hz`). `--iq-format` overrides it. Omit it for a manta recording, whose metadata describes it. |
| `sample_rate_hz` | none; example `96000`; required with `iq_format` | live: `type = "file"` with `iq_format` | The headerless file's stored sample rate, above 0 and at most 10 MS/s; `capture_rate_hz` still decimates after it. `--sample-rate-hz` overrides it. |
| `realtime` | `false` | live: `run`, `type = "file"`; `soak` and `doctor` ignore it with a note | `true` paces the replay to the recording's own clock, so telnet/JSON clients can watch it. `--realtime` sets it; a live source refuses it. See [DECISIONS/2026-10-10-man269-paced-looping-replay.md](DECISIONS/2026-10-10-man269-paced-looping-replay.md). |
| `loop` | `false` | live: `run`, `type = "file"`; `soak` and `doctor` ignore it with a note | `true` replays the file again from the start each time it ends, until stopped; implies `realtime`. `--loop` sets it; a live source refuses it. |
| `host` | none; example `"<your-receiver-host>"`; required for kiwi, sdrconnect, tci and rtl_tcp; optional for hpsdr | live: `type = "kiwi"`, `"hpsdr"`, `"sdrconnect"`, `"tci"` or `"rtl_tcp"` | Receiver host name; for tci, the machine running the radio program; for rtl_tcp, the machine running `rtl_tcp`. `--kiwi-host` or `--hpsdr-host` overrides it. For hpsdr, set host or mac, or neither to discover the only available radio. An explicit host skips the LAN broadcast, though under `protocol = "auto"` the protocol probe still goes to that host; host and mac together are refused. |
| `mac` | none; example `"02:11:22:33:44:55"`; unset selects the only discovered radio | live: `type = "hpsdr"` | Pin a radio across address changes. `--hpsdr-mac` or `MANTA_INPUT_MAC` sets it. Accepts colon, dash or bare hexadecimal spelling, case-insensitively; summaries print uppercase colon-separated bytes. Cannot be combined with host. |
| `port` | `8073`; `1024` for hpsdr; `5004` for ka9q; `5454` for sdrconnect; `40001` for tci; `1234` for rtl_tcp | live: `type = "kiwi"`, `"hpsdr"`, `"ka9q"`, `"sdrconnect"`, `"tci"` or `"rtl_tcp"` | Receiver port, 1 to 65535; for ka9q, the group's RTP data port; for tci, the radio program's TCI server port; for rtl_tcp, the server's port (`rtl_tcp -p`); for an hpsdr protocol-2 radio, the base of its port map (see [HPSDR protocol 2](#hpsdr-protocol-2)). `--kiwi-port`, `--hpsdr-port` or `--ka9q-port` overrides it. |
| `protocol` | `"auto"` | live: `type = "hpsdr"` | openHPSDR protocol the radio speaks: `"auto"`, `"1"` or `"2"`; the integers `1` and `2` are accepted too. `"auto"` sends a discovery probe to `host` on every open and uses protocol 2 when the radio answers as protocol 2, protocol 1 otherwise (a warning names the key when the radio does not answer within 1 s). `"1"` (Hermes-Lite 2) and `"2"` (ANAN) skip the probe. `--hpsdr-protocol` or `MANTA_INPUT_PROTOCOL` (read verbatim as a string) overrides it. Any other `type` refuses the key. |
| `auto_attenuation` | `false` | live: `type = "hpsdr"` with protocol 2; restart required | `true` lets manta set the radio's ADC0 step attenuator: ADC overload reported for 2 s adds 6 dB (up to 30 dB), and 10 minutes with none removes 6 dB. Off by default because it changes the radio's settings. Refused with `protocol = "1"` and on a radio with several receivers; under `"auto"` a radio that answers as protocol 1 gets a warning and is left alone. `MANTA_INPUT_AUTO_ATTENUATION` sets it. See [Automatic attenuation](#automatic-attenuation). |
| `password` | `""` | live: `type = "kiwi"` | KiwiSDR password; empty for a public receiver. `config check` prints only whether it is set. `--kiwi-password` overrides it. |
| `driver` | none; example `"driver=rtlsdr"`; required for soapy | live: `type = "soapy"` (needs the build feature) | SoapySDR device arguments. `--soapy-driver` overrides it. |
| `gain_db` | none; example `30.0`; unset uses the device's automatic gain | live: `type = "soapy"` (needs the build feature) or `"rtl_tcp"` | Receiver gain, dB. `--soapy-gain` overrides it. For rtl_tcp, 0 to 50 dB, sent in tenths of a dB after switching the tuner to manual gain; the tuner rounds it to its nearest step and rtl_tcp does not say which. Unset sends no gain command and leaves the dongle as the last client set it. Refused with `direct_sampling` other than `"off"`. On an SDRplay this is an attenuation scale: a higher value is less sensitive, and `0` is the most sensitive setting. On the RSP1B measured, `40` already puts the IF stage at its maximum reduction and `46` to `48` failed to start the stream ([gain record](DECISIONS/2026-09-09-soapy-gain-is-inverted-attenuation-scale.md)). |
| `freq_hz` | none; example `7030000.0`; required for sdrconnect and rtl_tcp; required for kiwi, soapy and hpsdr unless `bands` is set | live: `type = "kiwi"`, `"soapy"`, `"hpsdr"`, `"sdrconnect"` or `"rtl_tcp"`; reloads on SIGHUP for live-retunable protocol-1 inputs | Receiver centre frequency, Hz. For rtl_tcp, the true RF frequency, rounded to whole Hz; behind an upconverter set `freq_offset_hz` too, and spots still carry this frequency. `--kiwi-freq-hz`, `--soapy-freq-hz` or `--hpsdr-freq-hz` overrides it. |
| `lna_state` | none; example `4` | live: `type = "sdrconnect"`; restart required | RSP RF gain reduction step. The radio reports its range and the applied value; `/status` shows provenance `reported`. `MANTA_INPUT_LNA_STATE` overrides it. |
| `bands` | none; example `["40m"]`; set instead of `freq_hz` | live: `type = "kiwi"`, `"soapy"` or `"hpsdr"`; restart required | `"all"`, band names such as `"40m"`, or centre frequencies in kHz such as `"7030"` (a string, a number or a list of them). manta plans one stream per slice of each band's CW segment and runs each as an input. `"all"` is 160m to 10m, plus 6m when `tuning_range_hz` overlaps its segment (MAN-543). See [Band plans: bands](#band-plans-bands) (MAN-310). |
| `tuning_range_hz` | `[0.0, 30000000.0]`; only with `bands` | live: `type = "kiwi"`, `"soapy"` or `"hpsdr"`; restart required | The receiver's tuning range, `[low, high]` in Hz. A band outside it is skipped and a band partly outside it is clipped, each with a note. See [Band plans: bands](#band-plans-bands). |
| `rate_hz` | none; example `192000.0`; required for soapy, hpsdr and rtl_tcp; optional for tci | live: `type = "soapy"`, `"hpsdr"`, `"tci"` or `"rtl_tcp"` | Sample rate, Hz. SoapySDR needs a rate supported by the receiver that equals 93.75 Hz times a power of two of at least 4. Use `capture_rate_hz` to decimate to a lower channelizer rate. `--soapy-rate-hz` or `--hpsdr-rate-hz` overrides it. For tci, one of `24000`, `48000`, `96000`, `192000` or `384000`; manta asks the radio program for that IQ rate. Unset keeps the program's rate. A TCI 1.6 program shares one IQ rate among all its clients, so setting it also changes the rate for every other TCI client of that program. For rtl_tcp, the dongle's rate: a whole number from 225001 to 300000 or from 900001 to 3200000 (the rates an RTL2832U takes). manta resamples it to the largest 375 × 2^k S/s not above it (240000 decodes at 192000, 2048000 at 1536000); 1536000 and 3072000 pass through unchanged. A rate with no small ratio to that rate, such as 225001, is refused. Network load is 2 bytes per sample. On a Raspberry Pi, 240000, or 1536000 with `capture_rate_hz = 192000`, keeps the CPU load down. `capture_rate_hz` must divide the decoded rate, not `rate_hz`. |
| `receivers` | none; example `4` | live: `type = "hpsdr"` | Optional hardware capacity declaration, integer 1 to 255, on the first entry for a radio only. Shared HL2 radios report capacity at startup; other gateware needs this fallback. The smaller reported/declared count applies. This is not the active receiver count. |
| `group` | none; example `"239.101.6.1"`; required for ka9q | live: `type = "ka9q"` | Multicast data group of one ka9q-radio (radiod) IQ channel: an IPv4 multicast address, or the name in the channel's `data =` line, resolved by the system resolver when the source opens. Checked when the file loads; an IPv6 group is refused. manta reads the channel's sample rate, encoding and frequency from radiod's status packets. `--ka9q-group` overrides it. |
| `ssrc` | none; example `14100000`; unset reads the group's only channel | live: `type = "ka9q"` | SSRC of the channel to read, 0 to 4294967295; needed only when the group carries more than one channel. `--ka9q-ssrc` overrides it. |
| `direct_sampling` | `"off"`; or `"i"` or `"q"` | live: `type = "rtl_tcp"`; restart required | Sample HF directly on the RTL2832U's I or Q ADC, bypassing the tuner: `"q"` for an RTL-SDR Blog V3 on HF. manta sends the mode on every connect, `0` for `"off"`, so a previous client's mode cannot linger. Any other value is refused, and so are a non-zero `freq_offset_hz` and a `gain_db` with `"i"` or `"q"`. `MANTA_INPUT_DIRECT_SAMPLING` sets it and stays a string. Any other `type` refuses the key. See [GUIDES/rtl_tcp.md](GUIDES/rtl_tcp.md). |
| `freq_offset_hz` | `0`; example `125000000` for a 125 MHz upconverter | live: `type = "rtl_tcp"`; restart required | An upconverter's shift, Hz, rounded to whole Hz and possibly negative: manta tunes the dongle to `freq_hz + freq_offset_hz` and labels every spot with `freq_hz`. That sum must be from 1 to 4294967295 Hz. Any other `type` refuses the key. |
| `interface` | none; example `"192.168.1.20"`; unset joins on the kernel's choice | live: `type = "ka9q"` | IPv4 address of the local interface to join the group on (an interface name is refused). manta also joins on `127.0.0.1`, for a radiod on the same machine. `--ka9q-interface` overrides it. |
| `iq_correction` | `"off"` | live: `decode`, `run`, `soak`; restart required | `off`, `observe` or `apply`. Observe never changes samples. Apply requires the complete controlled-tone calibration triple below. |
| `iq_swap` | `false` | live: `run`, `decode`; per input; restart required | Swap I and Q of every sample, for a receiver that delivers its spectrum mirror-image so each signal appears reflected about the tuned centre (a Red Pitaya on HPSDR protocol 1 reports board 1 like a Hermes, so discovery cannot tell; [MAN-606 record](DECISIONS/2026-12-15-man606-red-pitaya-iq-mirrored.md)). Applied at the source, before `record_iq` and before any DSP: a recording made with it stores corrected samples and says so in its metadata (`"iq_swapped": true`), so it replays at true frequency with no setting, and `iq_swap` on such a replay is refused rather than swapping it back. MAN-648. |
| `iq_gain_ratio` | none; example `1.05` | per input; restart required | Finite gain ratio, 0.5 through 2.0. Supply all three calibration values together. |
| `iq_phase_deg` | none; example `2.0` | per input; restart required | Finite phase error, -45 through 45 degrees, from a controlled tone. Remeasure after a receiver gain change. |
| `iq_calibrated_center_hz` | none; example `14000000.0` | per input; restart required | Finite positive receiver centre in Hz when measured. Apply requires actual source centre agreement within 1 Hz. A mismatch leaves samples unchanged and warns once per input, including reconnects. Calibration is refused with `bands`. |
| `freq_correction_ppm` | `0.0` | live: `run`, `soak`, `doctor`, `decode`; dropped when a source flag replaces a typed `[input]` | Oscillator correction, ppm, -1000 to 1000. `--freq-correction-ppm` overrides it. |
| `digital_modes` | `[]` | `run` only; any type; restart required | Decode `"FT8"`, `"FT4"` or both from windows fully inside this input's usable passband. Needs a build with `--features ftx` and a `[server]` table; unknown or repeated modes are refused. `MANTA_INPUT_DIGITAL_MODES='["FT8"]'` overrides the file. Startup lines say which windows are decoded or skipped. A KiwiSDR input with `digital_modes` streams at 24000 S/s, the lowest rate FT8/FT4 accept, instead of 12000 (MAN-758). Spots go only to the [JSON stream](SPOT-SCHEMA.md). Keep the system clock synchronised to network time; the first FT8 spot can take up to 30 s because the partial startup slot is skipped. One FT8 window cost about 4% of one core at 96 kS/s in the MAN-323 prototype; FT4 doubles the decode rate on 7.5 s slots. |
| `dc_block` | `"off"` | live: `decode`, `run`, `soak`; restart required | The DC-removal input-conditioning stage's mode: `off`, `observe` (measure and annotate, never write a sample) or `apply` (correct the samples and annotate them). MAN-496; `decode --json` reports what ran as `inputConditioning`. See [docs/DECISIONS/2026-11-03-man203-reversible-input-conditioning.md](DECISIONS/2026-11-03-man203-reversible-input-conditioning.md). |
| `impulse_suppress` | `"off"` | live: `decode`, `run`, `soak`; restart required | The short-impulse-suppression conditioning stage's mode: `off`, `observe` or `apply` (repair isolated runs of a few samples, keeping the originals in the log). MAN-496. |
| `cw_segments_hz` | none; example `[[14000000, 14030000], [14040000, 14060000]]`; unset keeps full CW coverage | live: `run`, `decode`; restart required | Inclusive calibrated RF ranges, Hz, in which manta decodes CW; an empty list pauses CW decoding. MAN-30; see [CW sub-segments and UTC schedules](#cw-sub-segments-and-utc-schedules) below. |
| `cw_schedule` | none; example `[]` | live: `run`, `decode`; restart required | Daily `[[input.cw_schedule]]` entries (`at_utc`, `segments_hz`) that replace the base ranges from that UTC time. MAN-30. |
| `cw_overrides` | none; example `[]` | live: `run`, `decode`; restart required | Dated `[[input.cw_overrides]]` entries that replace the base and daily ranges during an absolute UTC interval. MAN-30. |
| `center_freq_hz` | none; example `14030000.0`; unset leaves frequencies as audio offsets, and `run` with `[server]` refuses a source that carries no frequency of its own | live: `run`, `soak`, `doctor`, `check`; dropped when a source flag replaces a typed `[input]` | Your radio's dial frequency, Hz, for a source that carries none. `--dial-freq-hz` overrides it. |
| `capture_rate_hz` | none; example `48000.0`; unset decodes at the receiver's own rate | live: `run`, `soak`, `doctor`, `check`; dropped when a source flag replaces a typed `[input]` | Decimated sample rate, Hz. It must be at least 1000 (checked before the receiver opens), divide the receiver's rate by a power of two, and be 93.75 Hz (the channel spacing) times a power of two of at least 4, so in practice 1500, 3000, 6000, 12000, 24000, 48000, 96000 and so on. A rate that divides evenly but fails the last rule, such as 50000 from a 100 kS/s receiver, is rejected at startup. The decimator's transition band (the outer ~9.4% of each side, 24 of 256 channels at 48 kS/s — beyond the <= 1 dB point at 0.4526 x the rate) is not usable: the reported passband, `manta check`, SETT segments and tracked channels stop at the trusted band, and `run`/`soak` say so in one startup line naming the source's intersected passband. On a KiwiSDR input, 12000, 24000, 48000 or 96000 picks the rate the receiver's stream is resampled to, with no decimator and no trusted-band line; unset streams at 12000, or 24000 when the input sets `digital_modes` (MAN-758). `--capture-rate-hz` overrides it. |
| `replay_epoch` | none; example `1700000000`; unset uses the file's modification time | live: `run` with `[server]` and a file source; ignored elsewhere | Unix seconds that the recording's first sample stands for. `--replay-epoch` overrides it. |

The IQ keys also work in each `[[input]]` entry. Each input keeps its own
calibration. A recording decoded with multiple entries must have identical IQ
settings in every entry, or `decode` refuses the ambiguous configuration.
`MANTA_INPUT_IQ_CORRECTION=observe` and the three numeric environment overlays
use the same validation as the file. All four keys require a restart.
`check` and frequency `calibrate` inspect raw samples. IQ values come from a
controlled tone capture, never from a suspected mirror in ordinary traffic.
The doctor measurement command is separate work in MAN-495.

### HPSDR protocol 2

MAN-305: ANAN-class radios (Hermes, Angelia, Orion, Orion II, Saturn/G2)
speak openHPSDR protocol 2; Hermes-Lite 2 and older boards speak protocol 1.
Both use `type = "hpsdr"` and `--hpsdr-*`, chosen by `protocol` above
(`--hpsdr-protocol auto|1|2`). The probe under `"auto"` goes to one
address: the configured host, or, with no host, the radio that LAN discovery
selected (MAN-306), so a hostless protocol-2 radio streams through this
driver too. `manta devices` lists the radios that answer discovery, of
either protocol.

Protocol 2 uses a port map relative to `port` (`1024` by default):

| Direction | Stream | Port |
|---|---|---|
| manta → radio | general (and discovery) | `port` (1024) |
| manta → radio | receiver settings | `port + 1` (1025) |
| manta → radio | transmitter settings | `port + 2` (1026) |
| manta → radio | high priority (run, frequency, filters) | `port + 3` (1027) |
| radio → manta | command response | from `port` (1024) |
| radio → manta | high-priority status | from `port + 1` (1025) |
| radio → manta | microphone | from `port + 2` (1026) |
| radio → manta | wideband | from `port + 3` to `port + 10` (1027–1034) |
| radio → manta | DDC0 IQ, the stream manta decodes | from `port + 11` (1035) |

manta receives every stream on one unconnected UDP socket and sorts the
datagrams by the radio's source port.

- **Firewall.** Protocol 2 needs a host firewall rule allowing inbound UDP
  from the radio: IQ arrives from `port + 11`, which manta never sent to, so
  a stateful firewall does not treat it as a reply. Without the rule the
  open succeeds and the stream stalls after 10 s with an error that names
  the firewall.
- **Network.** Protocol 2 radios want Gigabit Ethernet. One receiver at
  192 kHz is about 9.6 Mbit/s, which 100 Mbit/s carries, but the radios are
  built and tested for Gigabit.
- **Receive buffer.** manta asks for a 4 MiB socket receive buffer; Linux
  grants at most `net.core.rmem_max` (about 416 KiB by default, 0.36 s at
  192 kHz). Raise `net.core.rmem_max` if
  `manta_input_dropped_packets_total{source="hpsdr"}` climbs on a quiet LAN.
- A radio that reports itself already streaming to another program is
  refused under `"auto"`; `protocol = "2"` takes it over.
- One receiver (DDC0) per radio: several receivers on one radio (MAN-307)
  speak protocol 1, so a shared radio refuses `protocol = "2"`. The rate
  must be exactly 48000, 96000, 192000 or 384000 Hz, and `freq_hz` a whole
  number of Hz below 61440000.
- With `protocol = "2"`, or a board manta does not know, the radio's
  front-end filters are bypassed (ANT1, no high-pass, the 6 m low-pass).

See [DECISIONS/2026-10-19-man305-hpsdr-protocol-2-input.md](DECISIONS/2026-10-19-man305-hpsdr-protocol-2-input.md).

#### Automatic attenuation

MAN-308: with `auto_attenuation = true`, manta reads the radio's
high-priority status datagram (from `port + 1`) and drives ADC0's step
attenuator:

- ADC overload reported for 2 s (reports no more than 500 ms apart count as
  one overload) adds 6 dB, up to 30 dB. Overload that continues adds
  another 6 dB every 2 s.
- 10 minutes with no overload reported removes 6 dB, and every further quiet
  10 minutes another 6 dB, down to 0 dB.

It writes to the radio, so it is off by default. Another program driving
the same radio's attenuator would fight it. It needs protocol 2: config
load refuses it with `protocol = "1"` and on a radio that several
`[[input]]` entries share, and under `"auto"` a radio that answers as
protocol 1 gets a warning naming the key and is left alone.

Each change prints one line, for example:

```
note: HPSDR radio 192.0.2.10:1024: ADC overload for 2 s; automatic attenuation raised the step attenuator from 0 dB to 6 dB
note: HPSDR radio 192.0.2.10:1024: no ADC overload for 10 min; automatic attenuation lowered the step attenuator from 12 dB to 6 dB
```

With a `[server]` table, `/metrics` carries `manta_input_attenuation_db` and
`manta_input_attenuation_changes_total` (see [METRICS.md](METRICS.md)). A
reconnect keeps the level manta had learned; a manta restart starts at
0 dB. See
[DECISIONS/2026-10-27-man308-hpsdr-auto-attenuation.md](DECISIONS/2026-10-27-man308-hpsdr-auto-attenuation.md).

### Band plans: bands

`bands` names what a receiver skims instead of one centre (MAN-310). Write
`"all"`, band names, or centre frequencies in kHz:

```toml
[input]
type = "kiwi"
host = "kiwi.example.net"
bands = ["60m"]            # or "all", ["40m", "20m"], "7030", 7030
#tuning_range_hz = [3000000.0, 30000000.0]
#bands = ["6m"] with tuning_range_hz = [0.0, 61440000.0] (hpsdr or soapy that tunes 50 MHz)
```

The band table below is the one manta uses (`manta_server::band_plan::CW_SEGMENTS`;
a test holds the two equal). Each band's skimmed span runs from the bottom
of its CW segment up to the higher of the segment's top and its NCDXF/IARU
beacon. The segment limits are not configurable.

| band | CW segment, kHz | NCDXF beacon, kHz | skimmed span, kHz |
|---|---|---|---|
| 160m | 1810–1840 | – | 1810–1840 |
| 80m | 3500–3580 | – | 3500–3580 |
| 60m | 5351.5–5366.5 | – | 5351.5–5366.5 |
| 40m | 7000–7040 | – | 7000–7040 |
| 30m | 10100–10130 | – | 10100–10130 |
| 20m | 14000–14070 | 14100 | 14000–14100 |
| 17m | 18068–18095 | 18110 | 18068–18110 |
| 15m | 21000–21070 | 21150 | 21000–21150 |
| 12m | 24890–24915 | 24930 | 24890–24930 |
| 10m | 28000–28070 | 28200 | 28000–28200 |
| 6m | 50000–50100 | – | 50000–50100 |

6m is the one band above 30 MHz (MAN-543). Its segment is the CW-only part
of the 6 m band plans, and its bottom is the 6 m beacon sub-band, so beacon
callsigns are spotted from it. NCDXF has no 6 m beacon. To skim 6m, set
`tuning_range_hz` to reach it (the default stops at 30 MHz), and give the
stream at least 110.5 kHz (192000 Hz in practice): at 96000 Hz it is two
streams, which an hpsdr or soapy entry refuses. `"all"` adds 6m only when
`tuning_range_hz` overlaps its segment. See
[the 6m decision record](DECISIONS/2026-11-08-man543-6m-band.md).

How a plan is made:

- **Width.** One stream skims 2 × 0.4526 × its width: the decimator's
  <= 1 dB band. The width is one KiwiSDR channel (10 kHz) for kiwi, and
  `rate_hz` for soapy and hpsdr, capped by `capture_rate_hz` when set. A
  96000 Hz stream skims 86.899 kHz.
- **Split.** A span wider than that is cut into equal slices, one stream
  each, centred on whole Hz. `"all"` on a 0 to 30 MHz receiver is 14
  streams at 96 kS/s, 11 at 192 kS/s and 20 at 48 kS/s.
- **Ownership.** Streams whose bands overlap split the overlap at the
  midpoint of their centres: each starts new tracks only on its own side,
  plus one channel (93.75 Hz). A signal in the overlap is decoded by the
  nearer stream; within one channel of the split both may decode it, and
  the cross-input dedupe spots it once. A running track is never stopped.
- **Tuning range.** A band outside `tuning_range_hz` is skipped, a band
  partly outside it is clipped, and a bare centre outside it is skipped,
  each with a note. Nothing left to skim is an error. `"all"` is 160m to
  10m, plus 6m when `tuning_range_hz` overlaps its segment, so the default
  range never adds a 6m note.
- **Repeats.** A band listed twice, a band `"all"` already includes, or a
  bare centre inside a listed band is refused.

**Names.** A plan of one stream keeps the entry's name (`[input]`'s is its
type). Several streams are named `<entry>-<label>`: `kiwi-60m-1`,
`kiwi-60m-2`, `kiwi-7030`. Each is an ordinary input: its own `/healthz`
line, metric series and `--input` name. `calibrate --input kiwi-60m-1`
saves into the entry the stream came from, so one measurement corrects
every stream of that receiver.

**Capacity.** A kiwi entry opens one KiwiSDR channel per stream, within the
receiver's free channels. An hpsdr or soapy entry opens one stream; a plan
that needs more is refused naming it (several receivers on one HPSDR radio
are one `[[input]]` each — see
[the multiple-receivers guide](GUIDES/multiple-receivers.md#several-bands-on-one-hpsdr-radio)).
All inputs together stay within manta's 16, and one entry
plans at most 256 streams before that check (a near-zero `rate_hz` is
refused rather than split into millions of slices). A plan of several
streams refuses `center_freq_hz`: one fixed centre cannot describe
differently tuned streams. ka9q, file and audio inputs do not take
`bands`.

**CPU.** Each stream is one input thread with its own channelizer. At one
Raspberry Pi 4 core per 192 kS/s stream, 14 streams at 96 kS/s need about
seven cores.

**Environment.** `MANTA_INPUT_BANDS=all`, `MANTA_INPUT_BANDS=7030` or
`MANTA_INPUT_BANDS='["40m","20m"]'`. For a single `[input]` or one-entry
`[[input]]`, a nonempty environment selector replaces the file's tuning
mode:

```sh
# File sets freq_hz = 7040000; skim 7030 kHz instead.
MANTA_INPUT_BANDS=7030 manta config check --config manta.toml
# File sets bands = "7030"; tune to 7040000 Hz instead.
MANTA_INPUT_FREQ_HZ=7040000 manta config check --config manta.toml
```

The first drops the file's `freq_hz`. The second drops the file's `bands`
and its `tuning_range_hz`, if present. Other input settings stay in place.
Setting both environment selectors to nonempty values is an error naming
both variables. Empty values count as unset and leave file settings in
place. An explicit `MANTA_INPUT_TUNING_RANGE_HZ` still needs bands; it is
not discarded with the file's range. With two or more `[[input]]` entries,
`MANTA_INPUT_*` overrides remain ambiguous and are refused. Tuning changes
need a restart. See [the MAN-414 decision](DECISIONS/2026-10-29-man414-environment-tuning-mode.md).

`config check` and `run` print the plan and every skipped or clipped band
as notes before their output:

```text
note: [input]: bands = ["160m", "60m"] plans 2 streams: 60m (2)
note: [input]: 160m skipped: 1810 to 1840 kHz is outside the receiver's tuning range, 3000 to 30000 kHz
```

`run` logs, for each stream of a split, where it starts new tracks:
`input kiwi-60m-1: new tracks start only from 5350.25 to 5359.094 kHz; the
rest of its passband is nearer another stream's centre`.

### Several receivers: [[input]]

MAN-13: one `run` can decode several receivers -- several SDRs, or several
receiver channels of one SDR (ka9q-radio SSRCs on one radiod, channels of one
KiwiSDR) -- into one spot output. Write the input table as `[[input]]` once
per receiver. Each entry takes the keys above, plus `name`. A one-entry
`[[input]]` is the same as `[input]`.

- With two or more entries, every entry needs a `name` and a `type`. Names
  are unique; at most 16 entries.
- `freq_correction_ppm`, `center_freq_hz` and `capture_rate_hz` belong to
  their entry. An `audio` entry needs `center_freq_hz`, and a file entry
  needs a sidecar or `center_freq_hz`, so every input's frequencies can be
  compared.
- File replay and live receivers do not mix in one run. `replay_epoch` goes
  on the first entry only, and every file entry has the same `realtime` and
  `loop`.
- HPSDR entries sharing a case-insensitive host and effective port, or
  hostless entries sharing an `input.mac` (or neither), use one radio
  session, with receivers assigned in file order. Native `rate_hz`
  and `protocol` must match, and `protocol = "2"` is refused there.
  Capacity is checked at startup, while `config check` remains
  offline. See [the four-band example and diagnostics](GUIDES/multiple-receivers.md#several-bands-on-one-hpsdr-radio).
- `MANTA_INPUT_*` and the per-receiver flags `--freq-correction-ppm`,
  `--dial-freq-hz` and `--capture-rate-hz` cannot say which entry they set,
  so they are refused; a source flag (`--source`, `--kiwi-host`, ...) still
  replaces every entry with the one receiver it names.
- `calibrate`, `doctor`, `soak` and `check` examine one receiver: pass
  `--input NAME`.
- A station two receivers both hear is spotted once (the shared validator's
  cross-input dedupe), on stdout and, with `[server]`, on the one telnet,
  JSON and metrics server. `/healthz` stays `ok` while at least one input
  is healthy. SIGHUP reloads `[spot]` lists and `dry_run`, `refresh_lists`
  refreshes `cty.dat` and `MASTER.SCP` for every input, `manta_rtty_signals`
  counts every input's RTTY marks, each input keeps its own
  `manta_input_*{source}` counters, and with `live_port` set each input
  sends its own `bandState` record, named in its `source` field. See
  [DECISIONS/2026-10-15-man13-multi-input-daemon.md](DECISIONS/2026-10-15-man13-multi-input-daemon.md).

## [[band_set]]

Daily UTC band sets work with one `[input]`, one `[[input]]` entry, or several entries. At each `at_utc`,
manta retunes the named protocol-1 receivers without restarting the radio.
Before the first time of a day, the previous day's last set remains active.
A receiver omitted from a set uses its own `freq_hz`. Eligible receivers use HPSDR
protocol 1, either in a group or explicitly with `protocol = "1"`.
`record_iq`, `record_required`, `center_freq_hz`,
`iq_calibrated_center_hz`, `bands`, `digital_modes` and `spectrum_udp`
fix a centre for the run and exclude that input from a band set.
For one input, a source selector such as `--source` replaces the configured
receiver and bypasses its schedules. `--dial-freq-hz`, `--record-iq` and
`--record-required` conflict with a band set. A scheduled single receiver uses
the named-input log lines described in MAN-13 D13; without schedules, the
single-input log lines stay unchanged.

```toml
[input]
name = "rx1"
type = "hpsdr"
host = "192.168.1.40"
protocol = "1"
freq_hz = 14050000.0
rate_hz = 48000.0

[[band_set]]
name = "day"
at_utc = "13:00"
receivers = { rx1 = 14050000 }

[[band_set]]
name = "night"
at_utc = "23:00"
receivers = { rx1 = 7050000 }

[recording]
dir = "captures"
max_bands = 1
chunk_minutes = 60
```

| Key | Default | Wired | Notes |
|---|---|---|---|
| `name` | none; example `"night"` | `run`; reloads on SIGHUP | Unique name for logs. |
| `at_utc` | none; example `"21:00"` | `run`; reloads on SIGHUP | Daily `HH:MM` UTC transition. |
| `receivers` | none; example `{ rx1 = 3525000 }` | `run`; reloads on SIGHUP | Input name to whole-Hz centre frequency. At least one entry. |

## [recording]

Scheduled IQ recording accepts one or more live inputs. An omitted single-input
name defaults to its source type, such as `hpsdr`. Create the destination
directory before starting `manta run`. It selects up to
`max_bands` inputs at each UTC-aligned chunk boundary. Contest bands rank
first, then recent spot activity, then least recorded time in the trailing
window, then config order. Contest bands count against the cap. The output
is `<dir>/<YYYYMMDD>/<input>_<HHMM>.cf32` with a `.meta.jsonl` sidecar.
Names that exist gain `-2`, `-3` and so on. A `selection_HHMM.json` file
lists every candidate and the reason for each choice. Chunk headers add
`input`, `band` and `chunk`; a retune rolls the file at the new centre.
The `min_free_gb` floor pauses scheduled recording before the volume fills.
`record_iq`, `--record-iq` and `--record-required` cannot be combined with
`[recording]`. A source selector bypasses the configured recording schedule.

| Key | Default | Wired | Notes |
|---|---|---|---|
| `dir` | none; example `"captures"` | `run` | Existing destination directory; manta creates UTC date folders. |
| `max_bands` | none; example `4` | `run`; reloads on SIGHUP at next chunk | 1 to 16; hard recording cap. |
| `contest_bands` | `[]` | `run`; reloads on SIGHUP at next chunk | Band names chosen first, within the cap. |
| `chunk_minutes` | `60` | `run` | UTC-aligned chunk length; must divide 60. |
| `history_days` | `7` | `run` | 1 to 31 trailing days of recorded-time history. |
| `min_free_gb` | `25` | `run`; reloads on SIGHUP | 0 to 1000000 whole gigabytes (10^9 bytes) to keep free on the volume that holds `dir`. Below it no chunk starts and open chunks close cleanly; recording resumes at the first chunk boundary with this much free. `0` turns the check off. |

## [spot]

Which decodes become spots. `allowlist`, `blocklist_path` and `notch_path`
reload on SIGHUP; every other key needs a restart. With `refresh_lists` on,
`run` from a live receiver also replaces `cty.dat`, `MASTER.SCP` and, when
`pattern_url` is set, the callsign-pattern list on its own schedule. See
[DECISIONS/2026-10-12-man316-reference-list-refresh.md](DECISIONS/2026-10-12-man316-reference-list-refresh.md)
and
[DECISIONS/2026-11-09-man542-pattern-list-refresh.md](DECISIONS/2026-11-09-man542-pattern-list-refresh.md).

| Key | Default | Wired | Notes |
|---|---|---|---|
| `allowlist` | `[]` | live: `run`, `soak`, `doctor`, `decode`; reloads on SIGHUP | Callsigns that skip the plausibility checks (grammar, country allocation, repetition). A listed call heard only as the station called or mentioned (`W1AW` in `W1AW DE K1ABC`) is not spotted. A call followed by a lone `T` (an NCDXF-style power-step beacon ID) spots as `BEACON` only when listed; see `manta.example.toml` for the 18 NCDXF calls (MAN-201). Listed calls are still suppressed by `blocklist_path` and `notch_path`, which are checked first. A non-empty `--allowlist` replaces the list. |
| `blocklist_path` | none; example `"bad-calls.txt"`; unset blocks no callsign | live: `run`, `soak`, `doctor`, `decode`; reloads on SIGHUP | File of callsigns never spotted, one per line. A relative path set in the file is relative to the file's directory; from `--blocklist`, which overrides it, or `MANTA_SPOT_BLOCKLIST_PATH` it is relative to the working directory. |
| `notch_path` | none; example `"notches.txt"`; unset notches no frequency | live: `run`, `soak`, `doctor`, `decode`; reloads on SIGHUP | File of `low_hz-high_hz` ranges never spotted, one per line. A relative path set in the file is relative to the file's directory; from `--notch`, which overrides it, or `MANTA_SPOT_NOTCH_PATH` it is relative to the working directory. |
| `cty_path` | none; example `"cty.dat"`; unset uses the built-in `cty.dat` | live: `run`, `soak`, `doctor`, `decode` | AD1C's country-prefix file. A relative path set in the file is relative to the file's directory; from `--cty`, which overrides it, or `MANTA_SPOT_CTY_PATH` it is relative to the working directory. See [DECISIONS/2026-10-10-man79-operator-cty-scp-override.md](DECISIONS/2026-10-10-man79-operator-cty-scp-override.md). |
| `scp_path` | none; example `"MASTER.SCP"`; unset uses the built-in `master.scp` | live: `run`, `soak`, `doctor`, `decode` | Known-callsign list that raises confidence. A relative path set in the file is relative to the file's directory; from `--scp`, which overrides it, or `MANTA_SPOT_SCP_PATH` it is relative to the working directory. |
| `calls_heard_path` | none; example `"calls-heard.txt"` | restart-only: `run`, `soak`, `doctor`, `decode` | Optional local calls-heard file. One CALL per line with an optional count, e.g. `W1AW 12`. Blank and `#`/`!!` comment lines are skipped; a missing file supplies no frequency evidence. Relative paths resolve against the config file directory, or the working directory for `MANTA_SPOT_CALLS_HEARD_PATH`. SIGHUP does not reload this file. No download is performed. |
| `refresh_lists` | `false` | live: `run` with a live source; file replay ignores it | Downloads `cty.dat` every 7 days and `MASTER.SCP` every day from `cty_url` and `scp_url` and, when `pattern_url` is set, the callsign-pattern list every 7 days, with `If-Modified-Since`. A download replaces the list in use only after it parses and passes the completeness checks. A `cty.dat` download must also be plausible: at most 8 times the built-in copy's size and 8 times its prefix count in aliases, every continent `AF`, `AN`, `AS`, `EU`, `NA`, `OC` or `SA`, every CQ zone 1 to 40, latitudes -90 to 90 and longitudes -180 to 180 ([MAN-797](DECISIONS/2026-12-28-man797-cty-download-plausibility.md)). A failed or rejected one is logged as a `warning: list refresh:` line, counted in `manta_list_refresh_total{outcome="failed"}` and retried an hour later, and the list in use stays. Skipped for a list that `cty_path`/`scp_path`/`pattern_path` or `cty_sha256`/`scp_sha256` sets. `soak`, `decode` and file replay never download. Needs outbound TCP port 443 to the two list hosts, or the configured pattern-list or `http://` mirror URL's port. `HTTPS_PROXY`/`HTTP_PROXY` are not used. |
| `list_cache_dir` | none; example `"/var/cache/manta"`; unset keeps downloads in memory only | live: `run` with a live source; file replay ignores it | Where accepted downloads are kept (`cty/<sha256>.dat`, `scp/<sha256>.scp`, `patterns/<sha256>.lst`, each list's `state.json`; the 30 newest versions per list), so a restart starts from the last good download. `cty_sha256`/`scp_sha256` pins also look here, for every validating command, when `cty_path`/`scp_path` is not set. A relative path set in the file is relative to the file's directory; from `MANTA_SPOT_LIST_CACHE_DIR` it is relative to the working directory. The systemd unit and Compose file set it to `/var/cache/manta`. |
| `cty_url` | `"https://www.country-files.com/cty/cty.dat"` | live: `run` with a live source; file replay ignores it | Where `refresh_lists` downloads `cty.dat`: an `https://` URL, whose certificate is checked against the Mozilla roots built into manta (not the system trust store), or an `http://` URL for a local mirror. Other schemes, a user name, or a character a URL cannot carry are refused at load. Redirects and chunked responses count as failures. Point it at a mirror to share one download. |
| `scp_url` | `"https://www.supercheckpartial.com/MASTER.SCP"` | live: `run` with a live source; file replay ignores it | Where `refresh_lists` downloads `MASTER.SCP`. Same rules as `cty_url`. |
| `pattern_url` | none; example `"http://data.reversebeacon.net/downloads/patt3ch/patt3ch.lst"`; unset downloads no pattern list | live: `run` with a live source; file replay ignores it | Where `refresh_lists` downloads the callsign-pattern list, checked every 7 days under the same rules as `cty_url`. Unset: the pattern list is never downloaded. Not used when `pattern_path` is set. Accepts manta's `[+]PATTERN` format and RBN's `Patt3Ch.lst`; lines longer than 7 characters or in a shape manta's rule never produces are skipped and counted in the `updated` line. A download that is not pattern-shaped, lacks a canary call's pattern or lists under half the built-in copy's patterns is rejected. Changing it changes which calls need 2, 3 or 5 repetitions; see [DECISIONS/2026-11-09-man542-pattern-list-refresh.md](DECISIONS/2026-11-09-man542-pattern-list-refresh.md). `MANTA_SPOT_PATTERN_URL` sets it. |
| `cty_sha256` | none; example `"e9ff91a3c3ab28c5f7dbcffb4280944a84645ed53d41cb4c68a41f132ee13fd1"`; unset uses `cty_path`, the cache or the built-in copy | live: `run`, `soak`, `doctor`, `decode` | Use exactly the `cty.dat` whose SHA-256 is this (64 hex digits, as in the `lists:` log line). If `cty_path` is set, that file must match and nothing else is tried; otherwise manta looks in the built-in copy, then `list_cache_dir`. manta stops before reading the source if no copy matches. A pinned list is never refreshed. `--cty-sha256` overrides it; `MANTA_SPOT_CTY_SHA256` sets it. |
| `scp_sha256` | none; example `"00692208fa86b1498dcd6fc0f88e14d2a1a0462ba5d481855da5de69be4e3cf0"`; unset uses `scp_path`, the cache or the built-in copy | live: `run`, `soak`, `doctor`, `decode` | Use exactly the `MASTER.SCP` whose SHA-256 is this, looked up like `cty_sha256`. `--scp-sha256` overrides it; `MANTA_SPOT_SCP_SHA256` sets it. |
| `validation_level` | `"normal"` | live: `run`, `soak`, `doctor`, `decode` | `"normal"`: 2 repetitions for a common pattern, 3 for a listed pattern, 5 for an unlisted pattern. An unlisted US 1x1 call (`K`, `N` or `W`, a digit, a letter) needs 3, like a listed one (MAN-638). `"minimal"`: 2 for every call. Allowlisted calls and beacons are exempt. Advertised to the Aggregator as `vlNormal` or `vlMinimal`. `MANTA_SPOT_VALIDATION_LEVEL` overrides the file for live commands. |
| `repetition_fusion` | `false` | restart-only: `run`, `soak`, `doctor`, `decode` | `true` lets damaged copies of one station's CQ, DE or UP self-ID count toward its repetition requirement. Copies on one input within one channel (93.75 Hz) and 90 s, each at most 2 edits from every other, are lined up character by character. A call is confirmed when every position holds a strict majority of the copies with a lead of at least half a copy, from at least as many separate messages as the call's pattern tier needs. Copies of the same samples (a replay, a second track on one signal) count once. No character is used that no copy read or listed as an alternative. The confirmed call then passes the usual checks, and its `candidateDecision` carries `"confirmation": "fused"`. The default stays off until recorded and live RBN regression gates pass. `MANTA_SPOT_REPETITION_FUSION` overrides the file for live commands. See [DECISIONS/2026-11-03-man200-repetition-evidence-fusion.md](DECISIONS/2026-11-03-man200-repetition-evidence-fusion.md). |
| `resegment` | `false` | restart-only: `run`, `soak`, `doctor`, `decode` | `true` repairs word spacing around callsigns before roles are read. A word that fuses keywords and calls is split (`CQCQDEWB5NHH`, `IO0AIO0ATEST`, `5NN14TUEF6T`); up to five fragments are joined into one call (`NZ 0 T`) only when MASTER.SCP knows the result. Two different calls side by side need both on MASTER.SCP. On a 15-minute CQ WW recording it doubled true spots at 98.4% precision against RBN. `MANTA_SPOT_RESEGMENT` overrides the file for live commands. See [DECISIONS/2026-12-16-man607-resegmentation-and-spot-yield.md](DECISIONS/2026-12-16-man607-resegmentation-and-spot-yield.md). |
| `repetition_count` | `"strict"` | restart-only: `run`, `soak`, `doctor`, `decode` | How separate copies of a call count toward its repetition requirement. `"strict"`: copies must be a full message apart, so a doubled call in one message counts once. `"every_copy"`: every separate copy counts, as CW Skimmer counts; more spots, slightly lower precision (97.3% against 98.4% on the same recording). `MANTA_SPOT_REPETITION_COUNT` overrides the file for live commands. |
| `station_memory_s` | `0` (off) | restart-only: `run`, `soak`, `doctor`, `decode` | Seconds of cross-track station memory. A CQ or DE self-ID that is one repetition short still spots when the same call identified itself in an earlier transmission on a different track within 100 Hz in the last `station_memory_s` seconds, and MASTER.SCP lists the call. A second track on the same transmission never counts. This catches a station that calls CQ every few minutes and is copied once per track. Its `candidateDecision` carries `"confirmation": "stationMemory"`. On a 15-minute CQ WW recording, `600` with `bust_suppression` added 16 true spots and no false ones (385/7 to 401/7). `MANTA_SPOT_STATION_MEMORY_S` overrides the file for live commands. See [DECISIONS/2026-12-16-station-memory-and-bust-suppression.md](DECISIONS/2026-12-16-station-memory-and-bust-suppression.md). |
| `station_memory_unlisted_copies` | `0` (MASTER.SCP calls only) | restart-only: `run`, `soak`, `doctor`, `decode` | With `station_memory_s` set, an unlisted call can spot after self-identifying on at least this many distinct tracks (this one included), each in its own transmission, within 100 Hz and the memory window. Each track counts at most once, and overlapping transmissions cannot both count. The search has a work limit and may miss a qualifying set. `0` keeps station memory to listed calls. `MANTA_SPOT_STATION_MEMORY_UNLISTED_COPIES` overrides the file for live commands. |
| `bust_suppression` | `false` | restart-only: `run`, `soak`, `doctor`, `decode` | `true` withholds a spot whose call is one character (one edit) from a different call already spotted within 100 Hz in the previous 300 s, as RBN marks busted calls. The decision is `withheld` with reason `bust`. Allowlisted calls and beacons are exempt. `MANTA_SPOT_BUST_SUPPRESSION` overrides the file for live commands. |
| `signoff_self_id_copies` | `0` (off) | restart-only: `run`, `soak`, `doctor`, `decode` | A call seen after a sign-off (`TU <call>`) in at least this many separate transmissions within 100 Hz and 600 s spots as a CQ: the contest or CWT runner who signs every QSO `TU K3WW` and rarely sends CQ. Copies of one transmission on several tracks count once. The spot still passes grammar, `cty.dat`, dedupe and bust checks, and its `candidateDecision` carries `"confirmation": "signOff"` when it met no other requirement. `2` added many false spots on live 20 m; `3` is the measured profile value. `MANTA_SPOT_SIGNOFF_SELF_ID_COPIES` overrides the file for live commands. See [DECISIONS/2026-12-16-signoff-self-id-spots.md](DECISIONS/2026-12-16-signoff-self-id-spots.md). |
| `known_call_copies` | `0` (off) | restart-only: `run`, `soak`, `doctor`, `decode` | A CQ or DE self-ID of a call on MASTER.SCP (bundled, `scp_path`, `--scp` or a refreshed list), copied exactly on a track at 6 dB SNR or more, is confirmed once this many separate transmissions of it were copied within 100 Hz and the last hour, on any track and whatever its pattern tier. Transmissions are counted by the repetition gate's message rule with every track treated as open: copies on one track are separate when 3 words apart (1 under `repetition_count = "every_copy"`) or 60 s apart, and copies on different tracks when 60 s apart. So a doubled call in one CQ counts once under `"strict"`, and one transmission heard on two tracks counts once. The 6 dB floor and the one-hour window are fixed. A copy in a noise-dominated window (MAN-639) neither confirms nor counts. The spot still passes grammar, `cty.dat`, dedupe and bust checks, and its `candidateDecision` carries `"confirmation": "knownCall"` when no other route confirmed it. `0` or `2` to `5`; any other value fails config load. `2` is the value under grading against RBN. `MANTA_SPOT_KNOWN_CALL_COPIES` overrides the file for live commands. See [DECISIONS/2026-12-20-man684-known-call-copies.md](DECISIONS/2026-12-20-man684-known-call-copies.md). |
| `heard_call_copies` | `0` (off) | restart-only: `run`, `soak`, `doctor`, `decode` | Spots a call on MASTER.SCP (bundled, `scp_path`, `--scp` or a refreshed list) that is never framed by CQ or DE, such as `W3VD W3VD` answering a POTA station, once this many separate bare copies of it were heard on one track within 600 s. A copy is a settled word read as neither a self-ID, an addressee, a relayed mention nor a `TU <call>` sign-off, whose text is on MASTER.SCP when it is copied and is not allowlisted (an allowlisted call already spots as `unknown`). Copies are counted by the repetition gate's message rule: separate when 3 words apart (1 under `repetition_count = "every_copy"`) or 60 s apart, so a doubled call counts once under `"strict"`. Copies on two tracks never combine, and a track's copies end with the track. The 600 s window is fixed and inclusive. The copy that reaches the count publishes a spot with `spotType` `heard` at `policyLevel` `permissive`; its `candidateDecision` is `withheld`/`heard` with `reps` the copy count and `requiredReps` this value. It still passes blocklist, notch, grammar, `cty.dat`, evidence and bust checks, and a call already spotted within 600 s and 300 Hz, or heard-spotted there, is `withheld`/`dedupe`. CLI output, local WSJT-X (as `DE <call>`) and a `json_spot_policy = "permissive"` stream carry a heard spot; telnet, `sh/dx`, the RBN uplink (even with `spot_types = "all"`), RBN compare, PSKReporter and the default JSON stream never do. A heard spot never enters the bust or misread ledgers and changes no other spot. `0` or `3` to `10`; any other value fails config load. `4` is the recommended value: on the B2 recording, 4 copies within 10 minutes measured 88% precision against RBN, and 3 copies within 5 minutes 79%. Unrelated to `calls_heard_path`. `MANTA_SPOT_HEARD_CALL_COPIES` overrides the file for live commands. See [DECISIONS/2027-01-02-man618-heard-call-spots.md](DECISIONS/2027-01-02-man618-heard-call-spots.md). |
| `misread_hold` | `false` | restart-only: `run`, `soak`, `doctor`, `decode` | Keeps a probable misread of a known active call off canonical output. A call that is on no known-call list (MASTER.SCP, the `active_calls_path` snapshot, this node's canonical spots in the last hour), is one character from a call active within 100 Hz in the last hour of sample time (a canonical spot by this node, or an `active_calls_path` entry), was copied in fewer than three separate transmissions and whose differing character was copied below 0.80 confidence spots only at `permissive`: telnet, the RBN uplink, PSKReporter and the default JSON stream omit it, while CLI output, local WSJT-X and a `json_spot_policy = "permissive"` stream keep it. Its `candidateDecision` is `withheld`/`misread` with the active call as `rival`. A third separate copy, or a clearly copied differing character, always releases the call. With the key on, `run` and `decode` print a `known calls:` line naming the MASTER.SCP copy and the active-calls file with their ages. `MANTA_SPOT_MISREAD_HOLD` overrides the file for live commands. See [DECISIONS/2026-12-22-man673-probable-misreads.md](DECISIONS/2026-12-22-man673-probable-misreads.md). |
| `active_calls_path` | none; example `"active-calls.txt"` | restart-only: `run`, `soak`, `doctor`, `decode` | Calls heard active in the hour before the run, for `misread_hold`, which must be on for the file to be read. One `CALL FREQ_KHZ` per line, e.g. `K9JB 14025.0`; blank and `#` lines are skipped, and a line of another shape is skipped and counted. Each entry makes its call active within 100 Hz of its frequency for the first hour of sample time. A missing file supplies no activity; any other read error stops startup. Relative paths resolve against the config file directory, or the working directory for `MANTA_SPOT_ACTIVE_CALLS_PATH`. SIGHUP does not reload this file. No download is performed. |
| `contest_names` | `false` | restart-only: `run`, `soak`, `doctor`, `decode` | MAN-712: when true, 9A, OK, OM, SP, UA, YO, HA, LZ and PA continue a CQ frame; split CQ from a fused call and a name from TEST or CQ; an unframed `CQ9A TEST` does not identify CQ9A. No new wire field or label. `MANTA_SPOT_CONTEST_NAMES` overrides the file for live commands. [Decision](DECISIONS/2026-12-21-man712-prefix-contest-names.md). |
| `pattern_path` | none; example `"patterns.lst"`; unset uses the built-in list | live: `run`, `soak`, `doctor`, `decode` | Callsign-pattern list, independent of `scp_path`. One pattern per line; `+K5@@@` marks a common pattern, `K5@@@` a listed one. Leading `#` starts a comment; `@` represents a letter, `#` a digit after the literal prefix. A relative path set in the file is relative to the file's directory; `--patterns` or `MANTA_SPOT_PATTERN_PATH` overrides it relative to the working directory. `pattern_path` takes manta's format only; to use RBN's list, set `pattern_url`. A set `pattern_path` is never refreshed. |

## [detector]

When a signal becomes a decoded track and when the track ends. Durations are in
milliseconds, 0 to 3600000.

| Key | Default | Wired | Notes |
|---|---|---|---|
| `on_snr_db` | `11.5` | live | Threshold, dB over the detection floor, that both disjoint power windows must average before rise; 0 to 100. The 40 ms EMA also rises at this threshold or 12 dB, whichever is higher. See [SPEC §9](SPEC-decode-core.md#9-configuration-keys). |
| `integrator_hops` | `[38, 38]` | live | Two integration lengths, each 1 to 375 hops. Each length requires two full disjoint windows above `on_snr_db`; either length can produce rise. Window rise applies only where the channel's window is the largest within two channels, and only to start or wake a track. |
| `off_snr_db` | `3.0` | live | SNR, dB, below which a track counts as silent; 0 to `on_snr_db`. |
| `confirm_ms` | `50.0` | live | How long rise must stay true before a candidate becomes active; at most 3600000 (1 h), and must round to at least one hop. |
| `hang_ms` | `5000.0` | live | How long a silent track waits before it closes; at most 3600000 (1 h), and must round to at least one hop. |
| `reacquire_ms` | `10000.0` | live | After `hang_ms`, how long a track that has decoded characters keeps its identity and frequency while its signal is gone. No decoder runs in that time. If the signal comes back, the track resumes under the same track ID with a fresh decoder. 0 to 3600000 (1 h); `0` restores the previous behaviour (close at `hang_ms`). See [SPEC §2.4](SPEC-decode-core.md#24-track-lifecycle-state-machine) and [MAN-108](DECISIONS/2026-10-17-man108-dormant-track-reacquisition.md). |
| `gc_ms` | `30000.0` | live | A track that decodes no character for this long is closed; at most 3600000 (1 h), and must round to at least one hop. |
| `warmup_ms` | `25.0` | live | Start-up time spent measuring the noise; no track opens before it ends. 0 to 3600000 (1 h); 0 means no warmup. |
| `track_cap` | `1200` | live | Most tracks open at once, counting unconfirmed candidates that have no decoder yet; past it the lowest-SNR track is evicted. At least 1. |
| `silent_respawn_cooldown_ms` | `30000.0` | live | Wait before a channel whose track went silent may start another. 0 to 3600000 (1 h); 0 means no cooldown. |
| `crash_filter` | `"full"` | live | What a static crash (a band-wide lift of 3 dB or more on at least three quarters of the passband's channels for 8 ms or more) does. `"full"`: no track starts on it, and running tracks do not decode it. `"starts-only"`: no track starts on it, but running tracks decode it as received. `"off"`: no filtering. Crashes are counted in `manta_static_crashes_total` whatever the value. Inactive when the source passband holds fewer than 96 channels (rig audio; captures of 6 kHz or less). Needs a restart. See [SPEC §2.7](SPEC-decode-core.md#27-band-wide-static-crash-detection-man-312) and [MAN-312](DECISIONS/2026-10-13-man312-static-crash-filter.md). |
| `rtty_filter` | `true` | live | Recognise RTTY (two-tone FSK) signals and start no CW track on them or their keying sidebands; `false` restores the previous behaviour. See [SPEC §2.6](SPEC-decode-core.md#26-two-tone-fsk-rtty-recognition) and [MAN-314](DECISIONS/2026-10-11-man314-rtty-recognition.md). |
| `rtty_dwell_ms` | `20000.0` | live | How long an FSK signal must last before it is marked as RTTY; 1000 to 3600000 (1 h), counted in whole 1000 ms detector blocks. |
| `digital_window_filter` | `true` | live | Skip the common HF FT8, FT4, WSPR and JS8 windows when starting CW tracks (see [Digital-mode windows](#digital-mode-windows)). Set `false` to include them. Applies to file decoding and every service input. Restart required. |
| `neighbour_mask` | `false` | live | `true` stops a much stronger neighbour's keying from being read as marks on a weak signal next to it. While a signal at least 15 dB stronger within two channels (about 190 Hz) changes level, the weak track's decoder input is capped at its level from just before. The decoder runs 16 ms later. A 10 dB station 140 Hz from a 30 dB one went from 66% to 1% character errors, and a 15-minute CQ WW recording gained 23 true spots for 1 false. Restart required. See [DECISIONS/2026-12-16-man607-resegmentation-and-spot-yield.md](DECISIONS/2026-12-16-man607-resegmentation-and-spot-yield.md). |
| `non_cw_filter` | `true` | live | A new track is decoded only once it shows CW keying. Noise-like wideband data, swept carriers and strong SSB voice start no CW track (0 in-band tracks at +15 to +45 dB is not yet universal: 8 at +15 dB and 2 at +20 dB remain, none spotted; 0 at +30/+45 dB, against 81 at +30 dB with the filter off, testkit voice seed 1), and a track whose signal stops keying closes after `unkeyed_close_ms`. `false` restores the pre-MAN-313 behaviour. See [SPEC §2.8](SPEC-decode-core.md#28-non-cw-rejection-man-313), [MAN-313](DECISIONS/2026-10-13-man313-non-cw-rejection.md) and [MAN-372](DECISIONS/2026-10-21-man372-speech-band-veto.md). Restart required (every `[detector]` key is). |
| `unkeyed_close_ms` | `10000.0` | live | With `non_cw_filter` on, two limits: how long a qualified track may stay key-down with no keying, no decoded character and no callsign read before it closes; and how long a new track may take to show CW keying. Range 1000 to 3600000 (1 h). |

### Digital-mode windows

`digital_window_filter` defaults to `true`, including in existing files that
omit the key. To include CW signals in these windows, set a boolean:

```toml
[detector]
digital_window_filter = false
```

The environment override is `MANTA_DETECTOR_DIGITAL_WINDOW_FILTER=false`.
The quoted TOML string `"false"` is invalid. Restart the process after a change.
Opting in enables CW decoding there; it does not decode digital protocols or
disable other signal filters.

Each window starts at the USB dial below and ends 3 kHz above it, with two
exceptions (MAN-611). WSPR covers only its 200 Hz signal band, 1400 to 1600 Hz
above the dial; the full 3 kHz hid 7.040 MHz, the 40 m QRP CW calling
frequency. The 80 m and 40 m FT4 windows (3575 and 7047.5) are not skipped,
because they sit inside contest CW: one 15-minute CQ WW recording lost 9 of a
reference skimmer's calls in 7047.5-7050.5 alone. FT4 decoding still uses those
dials. All values are in kHz; `-` means no entry. Overlapping windows act as
their union.

| Band | FT8 | FT4 | WSPR | JS8 |
|---|---:|---:|---:|---:|
| 160 m | 1840 | - | 1836.6 | 1842 |
| 80 m | 3573 | 3575 | 3568.6 | 3578 |
| 60 m | 5357 | 5357 | - | - |
| 40 m | 7074 | 7047.5 | 7038.6 | 7078 |
| 30 m | 10136 | 10140 | 10138.7 | 10130 |
| 20 m | 14074 | 14080 | 14095.6 | 14078 |
| 17 m | 18100 | 18104 | 18104.6 | 18104 |
| 15 m | 21074 | 21140 | 21094.6 | 21078 |
| 12 m | 24915 | 24919 | 24924.6 | 24922 |
| 10 m | 28074 | 28180 | 28124.6 | 28078 |

Membership is half-open, `[dial_hz, dial_hz + 3000)`, evaluated at each
channel's source-reported RF center before frequency correction. Thus
14074.5 kHz is excluded, while 14077 kHz is outside the isolated FT8 window.
An endpoint can still lie in another mode's overlapping window. Boundaries
follow the channel grid, normally 93.75 Hz. This is a track-start restriction;
leakage near an edge can reach an allowed channel, and an existing track can
drift across an edge without being closed.

The table covers common HF defaults, including 60 m. It excludes regional
and DXpedition alternatives and VHF/UHF. It makes no statement about transmit
permissions. See the [MAN-311 decision](DECISIONS/2026-10-19-man311-digital-window-exclusions.md)
for pinned frequency sources and verification.

## [decode]

Expert tuning. Which keys take effect depends on the engine. The defaults are
the measured best values.

| Key | Default | Wired | Notes |
|---|---|---|---|
| `engine` | `"legacy"` | live | `"legacy"`, `"edge-legacy"` or `"hsmm"`. `--engine` overrides it on `run`, `decode`, `oracle` and `bench sensitivity`; `hsmm` is experimental, see [DECISIONS/2026-09-09-decode-core-v2-stage2-gate.md](DECISIONS/2026-09-09-decode-core-v2-stage2-gate.md). |
| `prior` | `"off"` | restart-only: legacy and edge-legacy | `"on"` holds acoustically viable word readings and reweights them with bounded list evidence. The default stays off until recorded and live RBN regression gates pass. `--prior on|off` overrides it on `run`, `decode`, `oracle` and `bench sensitivity`; `MANTA_DECODE_PRIOR` sets it for live commands. The HSMM engine rejects an enabled prior. |
| `prior_weight` | `2.0` | restart-only: legacy and edge-legacy | Maximum language bonus per reading in nats. Must be finite and at least zero. |
| `reading_margin` | `3.0` | restart-only: legacy and edge-legacy | Acoustic score margin in nats. Readings beyond it are dropped before language scoring. Must be finite and at least 0.1. |
| `held_readings` | `4` | restart-only: legacy and edge-legacy | Maximum word readings retained, from 1 through 16. Acoustic score and lexical order determine retention. |
| `timing_sigma` | `0.25` | live: legacy and edge-legacy | Timing tolerance when matching dots and dashes; at least 0.001. See [SPEC §9](SPEC-decode-core.md#9-configuration-keys). |
| `beam_width` | `4` | live: legacy and edge-legacy | Character guesses kept at each step; at least 1. |
| `debounce_ms` | `12.0` | live: legacy and edge-legacy | Shortest key-down or key-up accepted, ms; above 0. |
| `hyst_frac` | `0.15` | live: legacy only | Keying-threshold hysteresis as a fraction of keying depth, above 0 and below 0.5. See [SPEC §9](SPEC-decode-core.md#9-configuration-keys). |
| `tau_lo_ms` | `500.0` | live: legacy only | Noise-level tracking time constant, ms; above 0. |
| `tau_hi_bounds_ms` | `[100.0, 400.0]` | live: legacy only | Signal-level tracking time constant, `[low, high]` ms, with 0 < low <= high. |
| `tau_hi_decay_ms` | none; example `10000.0` | live: legacy only | `E_hi` rail's downward time constant, ms; above 0. Unset keeps the symmetric rail (bit-identical decode). Set to make the keying threshold fall slowly after strong keying, so adjacent-keying leakage into a key-up track stays below the key-down bound. MAN-619's measured value: `10000` clears the leak flood 92 -> 0 characters at +150 Hz spacing; it does not clear a one-channel (93.75 Hz) leak. See [DECISIONS/2026-12-18-man619-noise-run-attribution.md](DECISIONS/2026-12-18-man619-noise-run-attribution.md). |
| `flush_gap_dits` | `7.0` | live: legacy and edge-legacy | Silence, in dot lengths, that ends a word; above 0. |
| `sigma_u` | `0.3` | live: hsmm only | Keying-edge timing spread; at least 0.001. edge-legacy reads it but uses only the sign of the evidence, which this key cannot change; see [SPEC-v2 §7](SPEC-decode-core-v2.md#7-configuration-keys-v1-9-additive). |
| `llr_clip` | `10.0` | live: hsmm only | Cap on per-sample mark/space evidence; above 0. edge-legacy reads it but uses only the sign of the evidence, which a positive cap cannot change. |
| `hold_dits` | `4.0` | live: edge-legacy and hsmm | Mark-level hold window, dot lengths; above 0 and below about 73.1: `round(hold_dits × 56)` (56 hops/dit is the fixed HSMM `u_max`) must stay under the 4096-sample evidence retention limit, under every engine. See [SPEC-v2 §7](SPEC-decode-core-v2.md#7-configuration-keys-v1-9-additive). |
| `fallback_hops` | `8` | live: hsmm only | Evidence interval when no keying edge is seen; at least 1. edge-legacy computes these anchors but never reads them. |
| `noise_window_ms` | `1500.0` | live: edge-legacy and hsmm | Noise-floor window, ms; above 0. |
| `noise_min_bias_db` | `2.16` | live: edge-legacy and hsmm | Noise-floor minimum correction, dB. |
| `spectral_min_bias_db` | `1.5` | live: edge-legacy and hsmm; not `oracle` | Neighbouring-channel noise correction, dB. |
| `spectral_beta` | `0.5` | live: edge-legacy and hsmm; not `oracle` | Weight of the neighbouring-channel noise estimate; 0 or more. |
| `refine_bw_hz` | `0.0` | live: every engine; not `oracle` | Narrowband refiner bandwidth before decoding, Hz; 0 or more, and `0` turns it off. The track manager applies it, and `oracle` decodes without one. |
| `refine` | `{ enabled = true, lookback_secs = 10.0, max_refinements_per_episode = 2, replay_hops_per_batch = 1500, backlog = 16, learned = "off", learned_admit_below = 0.5 }` | every engine | Delayed refinement of ambiguous decodes, as the `[decode.refine]` sub-table; an absent sub-table means these documented defaults, and `enabled = false` restores the pure causal baseline. Experimental (MAN-645): `learned` picks the learned second reader for weak words -- `learned = off` (the default) keeps every output byte-identical, `observe` reports what it read without changing spots, and `apply` lets a reading replace a word only when another copy of the same call already supports it. `learned_weights` names its `.mlw` file (required unless `learned = "off"`), and `learned_admit_below` is the weak-word admission threshold, 0.0 through 1.0. |
| `dur_sigma` | `0.22` | live: hsmm only | Element-length tolerance; at least 0.001. See [SPEC-v2 §7](SPEC-decode-core-v2.md#7-configuration-keys-v1-9-additive). |
| `mark_insert_penalty` | `-1.5` | live: hsmm only | Penalty against reading noise as an extra element. |
| `beam` | `12` | live: hsmm only | Hypotheses kept per step; at least 1. |
| `lookahead_dits` | `25.0` | live: hsmm only | How far ahead, in dot lengths, the decoder looks before a character is final; 0 or more. |
| `speed_alpha` | `0.2` | live: hsmm only | How quickly the speed estimate follows the sender; 0 or more. |
| `seed_units_hops` | `[9.0, 13.0, 18.0, 26.0, 38.0]` | live: hsmm only | Starting dot lengths tried, hops; at least one, each within the HSMM decoder's supported speed range of 7.5 to 56 hops per dit (fixed, not configurable); `manta config check` and startup reject anything outside it. |
| `conf_kappa` | `6.0` | live: hsmm only | Confidence scale; above 0. |

## [ensemble]

Runs several decoder settings in one process and publishes a call at
`canonical` only once `agree` distinct settings have spotted it; a call
fewer settings spotted is published at `permissive`. The main config's own
`[decode]`, `[detector]` and `[spot]` settings are the first member, always
named `primary`. Each `[[ensemble.member]]` names a profile: a whole config
file, of which the member takes only `[decode]`, `[detector]` and the
`[spot]` tuning keys (`validation_level`, `repetition_fusion`, `resegment`,
`repetition_count`, `station_memory_s`, `station_memory_unlisted_copies`,
`bust_suppression`, `signoff_self_id_copies`, `known_call_copies`,
`heard_call_copies`, `misread_hold`, `contest_names`). A member with `misread_hold` on reads the
main config's `active_calls_path`. A profile that sets an operator list or
reference-table key under `[spot]` (`active_calls_path` included),
or holds its own `[ensemble]`, is refused. A profile must still load as a
config file on its own, every table checked as usual; the member then
ignores its other tables, with a note. Relative profile paths resolve
against the config file's directory. Members whose `[detector]` and
`[decode]` settings match share one track manager (a decoder group).

`manta decode --config` applies the table to a recording: its JSON report
gains an `ensemble` key (see [CLI-JSON.md](CLI-JSON.md)) and its summary
line counts spots by level. `manta config check` reads the profiles and
prints one `ensemble:` line with the members and the number of decoder
groups. `--engine` and `--prior` change the main config's `[decode]` only;
members keep their profile's `[decode]`. `--key-transitions` applies to
every member. `[ensemble]` needs two or more inputs on `run` and `config
check`, and in this build `manta run` refuses the table rather than run
without it (`config check` notes this); the live path follows in MAN-729's
next change. The table is file-only
(`MANTA_ENSEMBLE_*` is refused) and restart-only. See
[DECISIONS/2026-12-22-man729-agreement-ensemble.md](DECISIONS/2026-12-22-man729-agreement-ensemble.md).

| Key | Default | Wired | Notes |
|---|---|---|---|
| `agree` | `2` | `decode`, `config check` | Distinct members, `primary` included, that must spot a call before it is canonical; 1 to the member count. |
| `freq_hz` | `150.0` | `decode`, `config check` | Furthest a report may sit from its cluster's first report, Hz; finite and above 0. |
| `window_s` | `120` | `decode`, `config check` | Longest gap from the cluster's latest report, seconds; at least 1. |
| `member` | none; example `[{ name = "v10dw", profile = "v10dw.toml" }]` | `decode`, `config check` | 1 to 7 members besides `primary`, each `{ name, profile }`; also written as `[[ensemble.member]]` tables. Names are 1 to 32 letters, digits, `-` or `_`, unique, and never `primary` or `ensemble`. |

## Not settable (compile-time constants)

[SPEC §9](SPEC-decode-core.md#9-configuration-keys) lists these keys with their
values, commented out. They are still constants in the code: the loader rejects
each one with "not configurable yet" rather than ignoring it.

| Key | Table | Fixed in |
|---|---|---|
| `floor_quantile` | `[detector]` | `manta-dsp::floor` |
| `floor_window_ms` | `[detector]` | `manta-dsp::floor` |
| `block_channels` | `[detector]` | `manta-dsp::floor` |
| `block_allowance_db` | `[detector]` | `manta-dsp::floor` |
| `mu_ratio_bounds` | `[decode]` | `manta-decode::timing` |
| `char_gap_dits` | `[decode]` | `manta-decode::timing` |
| `word_gap_dits` | `[decode]` | `manta-decode::timing` |
| `cluster_alpha` | `[decode]` | `manta-decode::timing` |

The loader also rejects `[detector] guard_hz`, which SPEC §9 does not list:
it is the internal DC/Nyquist spawn guard, set from the input source
(600 Hz for live audio, 0 otherwise; see
[MAN-273](DECISIONS/2026-10-16-man273-hilbert-image-guard.md)).

### CW sub-segments and UTC schedules

Each `[input]` or `[[input]]` can restrict CW decoder coverage. These fields
never retune a receiver. They reduce per-track work, not the full-passband FFT
cost. Capture and tuning coverage do not promise active CW coverage.

```toml
[[input]]
name = "20m"
type = "kiwi"
host = "kiwi.example.org"
port = 8073
freq_hz = 14050000
cw_segments_hz = [[14000000, 14030000], [14040000, 14060000]]

[[input.cw_schedule]]
at_utc = "06:00"
segments_hz = [[14000000, 14060000]]

[[input.cw_schedule]]
at_utc = "18:00"
segments_hz = [[14000000, 14030000], [14040000, 14060000]]

[[input.cw_overrides]]
start_utc = 2026-11-28T00:00:00Z
end_utc = 2026-11-30T00:00:00Z
segments_hz = [[14000000, 14060000]]
```

`cw_segments_hz` lists inclusive absolute RF ranges in Hz. Omit it for current
coverage; an empty list disables CW decoding for this input. Every range needs
two finite, positive endpoints with lower < upper. Overlapping or touching
ranges are combined. Ranges outside the captured passband contribute no coverage;
a band-plan entry can span several streams.

`cw_schedule` selects the most recent daily `at_utc`, including yesterday's last
entry before today's first switch. Use exactly `HH:MM`, `00:00` through `23:59`,
without duplicate times. UTC has no daylight-saving adjustment. Each entry
replaces the base ranges rather than adding to them.

`cw_overrides` replaces daily or base coverage during an absolute interval,
including its start and excluding its end. Use UTC TOML datetimes with `Z`, whole
seconds, from 1970 through 2100-01-01. Intervals must not overlap; adjacent
intervals are valid. At an interval's end, the current daily or base coverage
resumes. Empty `segments_hz` pauses CW decoding.

Membership uses the calibrated RF estimate, with the estimator's existing
boundary uncertainty. Trusted-band, analytic-image and digital-window vetoes
still apply. Decoding inside a default digital exclusion also needs the existing
`digital_window_filter` setting to permit it. Newly admitted signals acquire
normally. Excluded tracks release their decoders without flushing a final word.
Retained tracks keep their state. Acquisition, spectrum and other modes continue.

Live inputs switch before the first processing batch after the UTC boundary.
A blocked read postpones processing; resumed processing selects current coverage.
File inputs use replay epoch plus sample time, even with realtime playback.
Scheduled legacy files require `replay_epoch`; native recordings can use their
recorded epoch. Looped files use the advancing session sample clock. Replay
boundaries split decoder batches so excluded input never reaches a decoder.

Policy edits require restart. Loaded schedules switch automatically without
signals on all supported operating systems. SIGHUP reports edits as restart-only.
Use `manta config check --config <file>` to validate. No new RBN registration
exchange is provided. Local timezones, recurring weekday rules and sunrise/sunset
scheduling are deferred. Removing the keys and restarting restores old coverage;
remove them before downgrading to a version that does not recognize them.
