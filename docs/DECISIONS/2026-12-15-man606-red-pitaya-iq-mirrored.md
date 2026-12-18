# MAN-606: manta reads a Red Pitaya's spectrum mirror-image; protocol 1 is not yet verified on hardware

Date: 2026-12-15. Ticket: MAN-606.

**Status:** accepted (field finding). The setting shipped with MAN-648: `iq_swap = true` on the input (docs/CONFIG.md). MAN-606 closed with this record only, so until MAN-648 every live Red Pitaya spot carried a mirrored frequency.

This record supersedes the hardware claim in
[2026-11-24-red-pitaya-shipped-hpsdr-binary.md](2026-11-24-red-pitaya-shipped-hpsdr-binary.md).
That record's finding about the packaged server binary stands. Its statement
that protocol 1 was verified on a Red Pitaya does not: the samples were well
formed, but manta read the spectrum mirror-image, so every reported
frequency was reflected around the tuned centre.

## Setup

The same Red Pitaya SDRlab 122-16 (OS 3.00-57), with the
`sdr_receiver_hpsdr_122_88` server rebuilt from upstream source, an antenna
connected, and manta main at 9ff4702c. Discovery reports protocol 1,
board 1, firmware 25.

## Evidence

**WWV.** Raw captures tuned 1.5 kHz below each WWV carrier, 96 kS/s, about
4 s each, looking for the strongest peak within 100 Hz of the carrier:

| Carrier | As manta reads it | With I and Q swapped |
|---|---|---|
| 5 MHz | +6.87 ppm, +8.8 dB (noise) | +0.87 ppm, +67.1 dB |
| 10 MHz | +2.80 ppm, +10.5 dB (noise) | +1.00 ppm, +65.8 dB |
| 15 MHz | +5.18 ppm, +24.4 dB (noise) | +0.98 ppm, +47.8 dB |

Read as manta reads it, each carrier shows up at its mirror, about 1.5 kHz
*below* centre. `manta calibrate` therefore reported "carrier in 0 of 60
one-second segments" on 10 MHz. Swapped, all three carriers agree on a
clock error of about +1 ppm.

**A known station.** A 3-minute `listen --record-iq` on 40 m, centred on
7.030 MHz, replayed both ways through `listen --source-iq`:

| Replay | Spot |
|---|---|
| As recorded | W1AW at 7012.5 kHz |
| I and Q swapped | W1AW at 7047.5 kHz |

W1AW's published 40 m CW frequency is 7.0475 MHz. 7012.5 kHz is its mirror
around 7.030 MHz.

## Consequences

- Red Pitaya calibration was never the missing piece. Red Pitaya's own
  calibration (ADC gain and offset) is not used by the HPSDR gateware or
  server. The only correction manta needs is frequency, about +1 ppm here,
  which `freq_correction_ppm` already covers once the orientation is right.
- The radio reports board 1, the same as a real Hermes, so discovery cannot
  detect it. MAN-648 adds the per-input setting to swap I and Q (`iq_swap`). Having
  `manta calibrate` say so when it finds the reference only at its mirror
  is still open.
- Spot yield is a separate problem. Both orientations confirmed exactly
  one spot from the same 3 minutes, with 170 to 224 decoded tracks.

## Open question

Is this specific to Pavel Demin's Red Pitaya gateware, or wrong for every
protocol 1 radio? piHPSDR's `old_protocol.c` reads the first 24-bit word as
I and the second as Q, the same as manta's `decode_i24_be` and
`demux_usb_payload`. Its downstream DSP's sign convention was not checked.
A Hermes-Lite 2 on the air would settle it. manta's fake-radio tests share
manta's own assumption, so they cannot.
