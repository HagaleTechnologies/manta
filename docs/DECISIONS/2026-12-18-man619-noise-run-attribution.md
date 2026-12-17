# MAN-619: the noise-run flood is adjacent-keying leakage; the slicer lands opt-in, the blanker adds nothing, and neither is promoted

Date: 2026-12-17 (the file keeps the plan's 2026-12-18 name). Ticket
[MAN-619](https://linear.app/hagale/issue/MAN-619): on the 2026-12-16 20 m
recording, strong tracks (20-37 dB) emit long runs of `E`, `T` and
`TTTT TTTT` between real copy. Written from the measurements below, all
reproducible in this repository at this commit.

## The counting definition

A **noise run** is a maximal sequence of decoded words on one track in
which every word consists only of `E` and `T` characters, with at most
10 s between consecutive words (last character of one word to the first
character of the next). Words are the `CharDecoded` runs between
`WordBoundary` events. Prosigns never count, so real copy (`TEST`, `CQ`)
is never noise. The secondary metric counts one-character E/T words —
each of the neighbour's dits read as its own `E`, the sharpest signature.
`scripts/noise-runs.py` implements this over any `manta decode --json`
report; `scripts/tests/test_noise_run_stats.py` pins the rules on
hand-counted fixtures.

## Attribution: synthetic scenes, per cause

Scenes: 96 kS/s, `PipelineConfig::default()`, fixed seeds, target 25 dB
keyed lead-in once ("V V V CQ TEST DE W1AW K", ~11.6 s) then 25 s key-up,
target exactly on channel 128 (12 000 Hz); neighbour 35 dB looping at the
stated offset; crash train seed 0x3333 after key-up. Characters counted
on tracks whose mean `TrackMeta` frequency is within half a channel of
the target. `cargo run -p manta-engine --example man619_noise_runs`
prints this table; `crates/manta-engine/tests/man619_noise_runs.rs` pins
every row's side of the 5-character bound.

| Scene | Unkeyed-window characters | Verdict |
|---|---|---|
| Isolated target, 10 dB-power-depth 0.1 Hz QSB | 0 | Fading does not flood a key-up track. |
| Watterson-Moderate faded target, keyed then key-up | 0 | Fading does not flood a key-up track. |
| Neighbour keying at +150 Hz | 92 (`HISIEEEEE…`) | **Adjacent-keying leakage: the ticket's symptom.** |
| Neighbour keying at +93.75 Hz (one channel) | 90 (`SSEISEEEE…`) | Adjacent-keying leakage, stronger source. |
| Crash train (+20..60 dB, 1-4 s apart) during key-up | 0 | Impulses already held by MAN-312's crash detector. |

Attribution: the flood needs band excitation while the key is up, and the
exciter must be keyed CW nearby. The per-track demod's rails re-anchor
onto the leaked keyed envelope (`crates/manta-decode/src/envelope.rs`
`step`: `a > t_cls` feeds the `E_hi` EMA, and the MAN-213 fade-zone
re-anchor fires on in-zone leak key-downs), so the demod decodes the
neighbour's timing as single-character garbage. The neighbour's own track
decodes it cleanly. Fading alone and impulses alone emit nothing.

## The A/B: both candidates, every scene

Legs: unset (shipped default), slicer (`[decode] tau_hi_decay_ms`, the
fast-attack/slow-decay `E_hi` rail asymmetry), blanker observe and apply
(`[input] impulse_suppress`, MAN-203's pre-channelizer conditioner).

| Scene | unset | slicer 10000 ms | blanker observe | blanker apply |
|---|---|---|---|---|
| Isolated + QSB 10 dB | 0 | 0 | 0 | 0 |
| Adjacent +150 Hz | 92 | **0** | 92 | 92 |
| Adjacent +93.75 Hz | 90 | 163 | 90 | 90 |
| Crash train | 0 | 0 | 0 | 0 |
| Watterson-Poor copy cost: chars (in-order matched of 86 keyed) | 88 (59) | 88 (59) | 88 (59) | 88 (59) |

- The slicer at 10 000 ms clears the +150 Hz leak entirely (92 -> 0) at no
  measured cost on faded copy (identical characters and matched count on
  the Watterson-Poor scene; the 14 envelope unit tests and
  `golden_v34_fade_reacquire` run at the unset default and stay green).
  At 3000 ms the same scenes still flood (88 residual characters), so
  10000 ms is the measured value this record ships. The plan-phase probe
  measured 98 -> 8 at 3000 ms on its uncommitted scenes; the committed,
  reproducible scenes above are the authority.
- At one-channel spacing the slicer makes the flood *worse* (90 -> 163):
  the leak is a strong in-band keyed signal and the fast-attack arm
  captures it, after which the slow decay holds the rail on the leak.
- The blanker changes nothing on any scene, in either mode: the impulses
  are already suppressed by MAN-312's band-wide `CrashDetector` (default
  `full`), and the conditioner repairs only runs of up to 4 samples. The
  impulse candidate is a measurement, not a build: it already exists.

## The decision

**Neither candidate is promoted to a default.**

- The slicer (`[decode] tau_hi_decay_ms`, wired live: legacy only) ships
  **opt-in, unset**: unset keeps the symmetric rail and a bit-identical
  decode (`default_config_decode_is_unchanged`), and setting it clears
  only the moderate (+150 Hz) leak while making the one-channel leak
  worse. The on-air A/B below has not run, so the trade on real 2026-12-16
  traffic is unconfirmed; an operator with known adjacent-keying noise
  can set it deliberately.
- The blanker is not built further: measured to add nothing (impulses are
  already held by the crash detector).
- The flood's measured cause is adjacent-keying leakage; at one-channel
  spacing the lever is frequency (selectivity or track merge), not the
  slicer. Filed as **MAN-627** (per-track selectivity or merge for
  one-channel-adjacent leakage), carrying the 90/163 numbers above.

Promotion criteria for a set default (recorded for whoever runs the
on-air leg): `tau_hi_decay_ms` at 10 000 ms must (1) cut total noise-run
characters per strong track on `rp20m_01..03` by an order of magnitude,
(2) not reduce RBN-graded true spots nor raise false spots on those
chunks, and (3) not reduce matched characters on the Watterson-Poor copy
scene. Until then it stays unset.

## The on-air leg: absent, with the recipe

The 2026-12-16 recordings `rp20m_01..03` are not present in this
container (not in `crates/manta-testkit/audio-corpus/manifest.json`, not
on disk, not fetchable: `MANTA_CORPUS_BASE_URL` unset, redistribution
rights unresolved per the corpus README). No criterion depends on them.
When they arrive:

```sh
manta decode rp20m_03.wav --center-freq-hz 14035000 --json > unset.json
# slicer leg: add [decode] tau_hi_decay_ms = 10000.0 via --config
# blanker leg: add [input] impulse_suppress = "apply" via --config
python3 scripts/noise-runs.py <leg>.json --sample-rate-hz 96000
scripts/score-against-rbn.py …  # RBN extract per the B2 recipe
```

The RBN truth for the window is reproducible from RBN's public daily
archive (`https://data.reversebeacon.net/rbn_history/20261216.zip`)
exactly like the B2 recipe in `crates/manta-testkit/audio-corpus/README.md`.
Per-chunk true/false/precision and noise-run counts per leg go into a
follow-up record; prior rp20m_03 RBN scores exist only as the MAN-616
record's history (`docs/DECISIONS/2026-12-16-man616-activity-fillers.md`).
