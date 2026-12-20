# MAN-662: README install paths and hardware evidence

Date: 2026-12-19

## Decision

The README supports a one-command source install, a 64-bit Raspberry Pi OS route,
and an unsigned macOS download route. The source command installs `manta-cli`
from the public repository with `--locked`. A release binary or Debian package
avoids a source build on a small Pi.

A supported Pi needs 64-bit Raspberry Pi OS on a Pi 4 or 5 and at least 2 GB
of memory. A default source build needs 4 GB. The 2 GB route disables release
LTO, uses 16 codegen units, and limits parallelism to two jobs. This makes a
larger binary with the same decode behavior. Pi Zero and Zero W cannot run the
release binaries; Pi Zero 2 W is below the memory floor. The `linux/arm/v7`
Docker image remains built but untested; 32-bit Raspberry Pi OS is not
supported. Removing that image belongs to release workflow work.

## Build measurements and estimates

On an x86-64 Ryzen 9 5950X, with four pinned cores and fresh targets, the
default fat-LTO build took 9m33s and peaked at 2,438 MiB across the process
tree (1,414 MiB in one process). With LTO disabled and 16 codegen units it
took 2m41s and peaked at 1,643 MiB (966 MiB in one process). The two-job
low-memory `cargo install --git` took 2m39s and peaked at 1,082 MiB across
the tree (909 MiB in one process). That installed binary reported `manta
0.1.0` with its Git commit and `features: none`.

The Pi 4 estimates of an hour or more by default and 15 to 30 minutes with
the low-memory route scale the desktop timings using the Pi-to-desktop core
comparison in MAN-18. The Pi 5 estimate is roughly half the Pi 4 time.
No build time, peak memory, or full-passband decode budget has been measured
on a Pi. Runtime memory on a Pi has not been measured either.

## Hardware status

"Proven on hardware" means a recorded result for the input path using real
receiver data. The evidence can show replay of a capture, live IQ reaching
the decoder, or verified off-air spots. "Untested on hardware" also covers
inputs with live results that still need a stable hardware run.

| Input | Status | Evidence |
|---|---|---|
| File and IQ replay | Proven | Golden vectors and real receiver captures, including Red Pitaya captures in MAN-648. |
| Named-pipe IQ | Proven | MAN-632 fed live SDRplay RSP1B IQ through SDRconnect into a FIFO and reached `ready: decoding` within two seconds. The recorded result verifies delivery of live IQ to the decoder. |
| HPSDR protocol 1, Red Pitaya SDRlab 122-16 | Proven | MAN-648 live proof decoded WA5YZD at 7065.003 kHz and W1AW at 7047.505 kHz with `iq_swap = true`; the receiver server must be rebuilt. |
| HPSDR protocol 1, Hermes-Lite 2 and others | Untested | Reference sources and simulated radio only. |
| HPSDR protocol 2 | Untested | Reference sources and simulated radio only. |
| ka9q-radio, including RX-888 | Untested | Protocol checked against ka9q-radio docs and headers; no live radiod run. |
| KiwiSDR live | Untested | Public streams exist, but no qualifying on-air decode record. |
| Sound card | Untested | Manual live W1AW copy through rig audio remains outstanding. |
| SoapySDR | Untested | The [RSP1B run](2026-09-10-post-antenna-fix-90min-soak-and-service-reliability.md) decoded four callsigns within 6 to 40 Hz of simultaneous RBN spots. Recurring stream failures at 192 kS/s prevented a stable hardware run. |

## Verification limits

The README's Gatekeeper procedure follows Apple's support page at
<https://support.apple.com/guide/mac-help/mh40616/mac>. It and the recursive
`xattr` command were not run on a Mac in this phase. A real unsigned v0.1.0
archive is a downstream release check. The `aws-lc-sys` need for `cmake` on
macOS or aarch64 and a libgit2 `revision ... not found` failure were not
verified here; the README states the git-CLI setting as a fallback.
