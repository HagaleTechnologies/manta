# MAN-688: Diagnose receiver input levels in daemon status

## Decision

The daemon reports complex decoder-input full-scale fractions and calibrated
per-band channel floors through the existing schema-1 `/status` response.
The status text gives concrete receiver checks for clipping and for a floor
that stays within 1 dB over 360 complete minutes. Configuration-only doctor
reads this history from the running daemon. The readings are advisory.

## Measurement

Clipping uses complete 60-second windows in stream time. The per-band floor
uses trusted calibrated channel centres, one observation per stream second,
and bounded in-memory minute medians. Replay, active AGC and the digital
silence floor cannot produce a receiver-noise-limited warning. A new daemon
session begins with empty history.

## Determinism

Input observation is passive. It does not feed a sample, floor or warning
back into the detector, decoder, validator or spot stream. The spot output
for a fixed recording and clock must remain byte-identical.
