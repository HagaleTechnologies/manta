# TCI radio program input

manta reads IQ from the TCI server of a radio program such as ExpertSDR or AetherSDR. manta only listens. It sends `iq_start` when it connects and `iq_stop` when it disconnects. It sends `iq_samplerate` only when you set `rate_hz`. It never transmits, tunes or changes the mode.

For station setup after checking IQ, see [Running an RBN node](rbn-node.md). The design is in the [MAN-733 decision record](../DECISIONS/2026-12-23-man733-tci-input.md).

## Enable the TCI server

Turn on the TCI server in the radio program's settings and copy its port. ExpertSDR-era clients use 40001, manta's default. AetherSDR documents 50001. The input uses plain `ws://` and has no password or TLS support. Run the server on a trusted network.

Save `station.toml`:

```toml
[server]
station_callsign = "W1AW"

[input]
type = "tci"
host = "127.0.0.1"
port = 40001
# rate_hz = 96000
```

`host` is the machine running the radio program. There is no `freq_hz`: the radio program owns the centre frequency.

## Check the IQ stream

Run `manta check --config station.toml --duration 10` first. The startup line names the program, its centre and its IQ rate, for example `note: TCI 127.0.0.1:40001 (ExpertSDR3,1.6, SunSDR2PRO): centre 14050000 Hz; IQ at 96000 S/s as found`. Compare "Samples received" with that rate multiplied by ten seconds: at 96000 S/s, expect about 960,000. Then run `manta run --config station.toml`.

If spots appear on the wrong side of the centre, the spectrum is mirrored. Add `iq_swap = true` under `[input]`.

## Turning the dial

The radio program can move its centre while manta runs. manta drops the queued samples and the next 100 ms, then logs `note: TCI 127.0.0.1:40001: the radio program moved its centre from 14050000 Hz to 7030000 Hz; spots follow the new centre`. Spots after that line carry the new frequencies on telnet, JSON and the RBN uplink.

Two things keep the startup centre. The startup banner still shows it. The coverage that `SKIMMER/SETT` advertises also stays at the startup centre.

## The IQ rate

Without `rate_hz`, manta uses the rate the program announces. With `rate_hz`, manta asks the program for that rate: 24000, 48000, 96000, 192000 or 384000. In TCI 1.6 the IQ rate is shared by every client of the program, so setting `rate_hz` also changes it for your other TCI clients. If the rate changes while manta runs, manta reconnects, and a reopen at another rate ends the run.

## Troubleshooting

A `no IQ samples for 30 s on an open connection` loss means the program accepted the connection but sent no IQ. Check that IQ streaming over TCI is allowed in the program. manta reconnects after 1, 2 and 4 s, then every 5 s.

The warning `sent an IQ frame manta cannot read` names the first bad frame. manta drops such frames and counts them in `manta_input_malformed_packets_total{source="tci"}`. It warns once per connection.

Startup errors:

- `did not send ready;` means the program did not finish its opening state within 10 s. Check the port.
- `without the receiver 0 centre` means the program reported no centre for receiver 0. Start the receiver in the program.
- `announced no IQ sample rate` means the program named no rate and sent no IQ. Set `rate_hz`.
- `which manta cannot decode` means the program streams at another rate. Choose one of the five rates above in the program, or set `rate_hz`.

`record_iq`, `record_required` and `--record-iq` are refused for a tci input, because a recording holds one centre and the program can move it.
