# SDRconnect headless input

Enable SDRconnect's WebSocket server on port 5454 and select the RSP radio in SDRconnect. The manta input uses plain `ws://` and has no password or TLS support. Run the server on a trusted network.

For station setup after checking IQ, see [Running an RBN node](rbn-node.md).

Save `station.toml`:

```toml
[server]
station_callsign = "W1AW"

[input]
type = "sdrconnect"
host = "192.168.1.20"
port = 5454
freq_hz = 7030000
lna_state = 4
# capture_rate_hz = 192000
```

Run `manta check --config station.toml --duration 10` first. Compare “Samples received” with the reported stream sample rate multiplied by ten seconds. Then run `manta run --config station.toml`. At a 2 MS/s server rate, manta resamples to 1,536,000 S/s; set `capture_rate_hz = 192000` to reduce CPU load on a Raspberry Pi.

`lna_state` is the RSP's RF gain reduction step. Omit it to keep the radio's current value. The startup line reports the radio's value and range; `manta status` shows the reported value. A server restart logs a loss and retry, then creates a gap in IQ recording metadata when recording is enabled. Another client changing the centre frequency makes manta reconnect and retune.

If startup says `can_control = false`, give manta control of the RSP in SDRconnect. If it asks for authentication, use a plain local WebSocket server. If the configured LNA state is outside the radio's range, choose a state within the reported bounds. A sample-rate ratio error means SDRconnect needs a round sample rate. An unanswered property or unconfirmed tune usually means SDRconnect is not ready to control the selected radio.
