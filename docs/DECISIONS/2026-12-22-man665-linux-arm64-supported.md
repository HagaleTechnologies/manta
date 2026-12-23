# MAN-665: the standard Linux arm64 archive is supported

Date: 2026-12-22

The standard Linux arm64 archive (`manta-linux-arm64.tar.gz`) moves from
experimental to supported. The Linux arm64 SoapySDR archive and the Linux
arm64 Debian package stay experimental: neither has run on ARM hardware yet.

Evidence, from a build-only Release Publish run of main (git `464c492c2eae`),
installed by following only the README on stock 64-bit Raspberry Pi OS
(Debian 13) with no Rust toolchain:

- Raspberry Pi 4 Model B, 4 GB, passive cooling: a 720 s, 96 kS/s corpus
  slice decoded with the canonical settings produced the same 48,548 events
  as the macOS arm64 build, with identical event content and numeric fields
  within 1.3e-7 relative. It ran 3.4 times faster than real time, peaking at
  38 MiB and 39.9 °C.
- Live public KiwiSDR on 40 m for 60 minutes each, on a Raspberry Pi 5 (8 GB,
  active cooler) and the same Pi 4: no input health loss, no dropped packets,
  no queue-dropped samples, no throttling. CPU averaged 7.7% (Pi 5) and 22.3%
  (Pi 4) of one core; peaks 57.6 °C and 38.9 °C; under 50 MiB.

Not covered: MAN-49's 8-band, 300-track CPU budget on a Pi 4 remains open,
and a single KiwiSDR channel is a light load. Detailed results are on the
MAN-665 ticket.
