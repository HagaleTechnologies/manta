# Spot-yield bench (MAN-607, prototype)

Python tools behind docs/DECISIONS/2026-12-16-man607-resegmentation-and-spot-yield.md.
To be ported to manta-testkit; until then they run from here with `python3 -I`.

- `synth.py OUT [--seed N] [--minutes M] [--fists keyer,k4ewg,bug,heavy] [--wpm W] [--snr S]
  [--offsets ... --snrs ...] [--qrm N --qrm-min-hz A --qrm-max-hz B] [--scp master.scp]`:
  a synthetic 40 m scene (`OUT.cf32` + `.meta.jsonl`) with per-station truth
  (`OUT.truth.jsonl`; interferers in `OUT.qrm.jsonl`). Fist profiles were
  measured with manta's timing estimator on the 2026-12-16 recording.
  Random slots avoid the default digital windows (MAN-311).
- `score.py TRUTH LISTEN_STDERR OBS.jsonl [--by-fist] [--per-slot]`: character
  error rate (spaces ignored), word-boundary precision/recall, spot recall and
  false spots. `LISTEN_STDERR` is `manta listen --source OUT.cf32 --source-iq`
  stderr; `OBS.jsonl` is `manta decode OUT.cf32 --observations OBS.jsonl`.
  A slot's decoded text is every line whose kHz label is within 60 Hz of
  the slot, joined in the order `listen` printed them; a label that flips
  between lines does not reorder the text (MAN-615).
- `attribute.py DECODE.json OBS.jsonl RBN.csv --capture-start T --fs RATE
  [--spotter CALL]`: for every call a reference skimmer spotted that manta did
  not, the phase that lost it (no track, not decoded, garbled, segmentation,
  or the observation record's verdict).

Profiles measured in the decision record, as config files:

```toml
# canonical
[spot]
repetition_fusion = true
resegment = true
[detector]
neighbour_mask = true
```

Permissive adds `repetition_count = "every_copy"` under `[spot]`.
