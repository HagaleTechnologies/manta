# rtl_tcp input: an RTL-SDR dongle on another machine

An RTL-SDR dongle plugged into one machine can feed manta on another through `rtl_tcp`, the network server that ships with the rtl-sdr tools. manta talks to the server directly, so it needs no SoapySDR and no driver on the machine that runs manta. The input is untested on hardware: it was built from the rtl-sdr documentation and tested against a simulated server.

For station setup after checking IQ, see [Running an RBN node](rbn-node.md). Every key is in [CONFIG.md](../CONFIG.md#input).

## 1. Start the server

On the machine with the dongle, start `rtl_tcp` listening on an address the manta machine can reach. The default port is 1234.

```sh
rtl_tcp -a 0.0.0.0
```

rtl_tcp serves one client at a time. A second client connects but receives nothing until the first leaves, so stop any other program that reads the same server before you start manta.

## 2. Write the config

Save `station.toml` on the manta machine:

```toml
[server]
station_callsign = "W1AW"

[input]
type = "rtl_tcp"
host = "192.168.1.30"
port = 1234
freq_hz = 14050000
rate_hz = 240000
gain_db = 30.0
```

`host` and `port` name the rtl_tcp server. `freq_hz` is the RF centre frequency in Hz. `rate_hz` is the dongle's sample rate: a whole number from 225001 to 300000 or from 900001 to 3200000. manta resamples a rate its channelizer cannot take to the largest 375 × 2^k S/s below it, so 240000 S/s is decoded at 192000 S/s and 2048000 S/s at 1536000 S/s. A rate with no small ratio to that rate, such as 225001, is refused; choose a round rate such as 240000, 1024000 or 2048000. `gain_db` is the tuner gain, 0 to 50 dB. Omit it and manta sends no gain command, so the dongle keeps the gain the last client set. manta never turns on automatic gain.

Run `manta config check --config station.toml` to check the file before you connect.

## 3. Check the IQ

```sh
manta check --config station.toml --duration 10
```

The report starts with `Source: rtl_tcp`. Compare "Samples received" with ten times the "Stream sample rate". A much smaller count means samples are being lost on the way. Then run:

```sh
manta run --config station.toml
```

On every connect manta prints one line that names the server, its tuner and gain count, the frequency it tuned to, the rate it set, the gain and the direct-sampling mode. That line ends `rtl_tcp confirms no setting`, for the reason below.

## 4. HF: a V4 dongle, an upconverter or direct sampling

An RTL-SDR Blog V4 tunes HF directly and needs no extra keys.

Behind an upconverter, set `freq_offset_hz` to the converter's shift. manta tunes the dongle to `freq_hz + freq_offset_hz` and still labels every spot with `freq_hz`, the true RF frequency. For a 125 MHz upconverter:

```toml
[input]
type = "rtl_tcp"
host = "192.168.1.30"
freq_hz = 14050000
rate_hz = 240000
gain_db = 30.0
freq_offset_hz = 125000000
```

An RTL-SDR Blog V3 samples HF directly on its Q input. Set `direct_sampling = "q"` (or `"i"` for a dongle wired to the I input). Direct sampling bypasses the tuner, so `gain_db` and a non-zero `freq_offset_hz` are refused with it:

```toml
[input]
type = "rtl_tcp"
host = "192.168.1.30"
freq_hz = 14050000
rate_hz = 240000
direct_sampling = "q"
```

manta sends the `direct_sampling` mode on every connect, `"off"` included, because rtl_tcp keeps the dongle's settings between clients. If spots appear mirrored about the centre frequency, add `iq_swap = true`.

## 5. What manta cannot check

rtl_tcp never confirms a command, so a wrong setting cannot be detected. A frequency the tuner cannot reach, a gain the tuner rounds to its nearest step, and a rate the dongle refused all look like a working setup until spots are missing or wrong. manta checks what it can before it connects: the rate ranges, the gain range and the tuner frequency. After it connects, it warns when IQ arrives well below `rate_hz`. A server that cannot keep up drops samples, and so does a network or a manta machine that reads too slowly.

rtl_tcp has no login: anyone who can reach its port can retune the dongle and read its stream, so use it on a trusted network only. Do not forward port 1234 through a router.

## 6. Network and CPU load

The stream is 2 bytes per sample: 480 kB/s at 240000 S/s and 6.4 MB/s at 3.2 MS/s. On a Raspberry Pi, 240000 S/s, or 1536000 S/s with `capture_rate_hz = 192000`, keeps the CPU load down:

```toml
[input]
type = "rtl_tcp"
host = "192.168.1.30"
freq_hz = 14050000
rate_hz = 1536000
gain_db = 30.0
capture_rate_hz = 192000
```

`capture_rate_hz` must divide the rate manta decodes at (192000 S/s for a 240000 S/s dongle), not `rate_hz` itself.

## 7. When the server restarts

When the server closes the connection, manta logs `source rtl_tcp lost:` and retries after 1, 2 and 4 s, then every 5 s. On reconnect it sends every setting again, logs `source rtl_tcp reconnected after`, and records one gap in an IQ recording's metadata when `record_iq` is set.

If startup says the server "is not an rtl_tcp server", the host and port reach another service: check both. If it says the server "sent 0 of the 12 header bytes", another client is probably connected, because rtl_tcp serves one client at a time.

## Gain on HF

No gain has been measured on HF hardware yet. The examples use 30 dB.
