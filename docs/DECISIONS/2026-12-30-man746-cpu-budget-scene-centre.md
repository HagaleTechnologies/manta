# MAN-746: Move the CPU-budget scene clear of digital windows

## Decision

Move the deterministic 300-signal CPU-budget fixture from a 14.000 MHz RF
center to 14.200 MHz. Keep its 192 kS/s sample rate, 60-second gate duration,
baseband tone offsets of ±90 kHz, spacing, seed, signal text, 20 WPM, and
15 dB SNR. The sample workload and decoder settings stay the same. Only the
RF interpretation changes. The 14.200 MHz passband spans 14.104–14.296 MHz,
clear of the nearby 20 m digital windows; the WSPR slice ends at 14.0972 MHz.

At 14.000 MHz, the upper tones overlap the FT8, JS8, and FT4 spawn mask.
`digital_vetoes_spawn` rejects 14 signals between +74.3 and +82.8 kHz, so
the gate sustained 286 rather than the claimed 300. One tone just below
14.078 MHz also starts on the inclusive JS8 channel edge. The default filter
is a production policy, so the gate must exercise it on an RF placement where
all intended CW tracks can spawn. The gate now prints sustained count, wall
ratio, and CPU-time ratio before the exact-300 assertion. A short count remains
a failure, but its measured ratios are visible for diagnosis.

The ratios still divide elapsed wall time and process user plus system CPU
time by audio duration less detector warmup. With the default nine hops at
375 hops/s, 60 seconds yields 59.976 seconds of steady-state audio, displayed
as 59.98 seconds. The same `decode_samples` call is timed; rendering and event
census remain outside the measurement.

## Evidence and comparability

On x86-64 Linux with Rust 1.98.0, the release gate on the old center reported
286 sustained tracks and failed before printing ratios. The MAN-746 research
probe that moved only the assertion printed 0.228x wall and 0.227x CPU for
that 286-track scene. With the center at 14.200 MHz, the research release
test reported 300 sustained tracks, 0.219x wall and 0.223x CPU and passed.
The implementation run on x86-64 Linux reported 300 tracks, 0.303x wall and
0.272x CPU and passed. The baseline and shifted exports had byte-identical
11,520,000-sample WAVs at 192 kS/s; their sidecars differed only in center
frequency. These are host measurements, not a Pi 4 or Mac hardware
qualification.

The Pi 4 run reported on MAN-49 on 2026-12-23 measured 1.55 core-seconds per
audio second with 286 sustained tracks, against the Pi 4 limit of 1.0. The
previously published Pi 5 ratio was 0.60; its fixture details were not
recorded in those public passages. The full 300-track workload still needs a
hardware rerun. Old ratios and new ratios must identify their fixture and
revision before comparison. Historical MAN-54, MAN-117, MAN-524 and MAN-528
results remain measurements of their original inputs and revisions; their
286-track or 14.000 MHz descriptions are not current gate results.

The `write_cpu_budget_scene` exporter keeps the same name and WAV samples;
its JSON sidecar now publishes `center_freq_hz: 14200000.0`. The MAN-528
release-profile A/B script and the MAN-761 release job consume that exporter,
so subsequent runs inherit the shifted RF workload. MAN-761's published on-Pi
A/B trained on real band slices; its x86-64 synthetic parity work used the old
fixture. Neither qualifies a future release candidate on this new scene. The
Criterion bench and MAN-117 allocation probe also use the new center; the
bench's restricted 20 kHz policy slot follows that center.

## Alternatives

Respacing to ±75 kHz avoided much of the mask but recovered only 298–299
tracks in the MAN-524 investigation and changed tone packing. Disabling the
digital filter produced 300 in research but would make the gate differ from
default CLI use of the exported fixture. Changing the production veto would
alter RF policy beyond this benchmark correction. Shifting the center keeps
the fixed baseband scene and default policy intact.

See [MAN-524](2026-11-08-man524-linear-track-neighbour-queries.md),
[MAN-117](2026-11-09-man117-per-hop-allocations.md),
[MAN-528](2026-11-10-man528-release-profile.md), and the
[Pi 4 runbook](../RUNBOOKS/m2-pi4-cpu-budget.md).
