# MAN-627: a key-up track caps its decoder input when a one-channel neighbour explains the energy

Date: 2026-12-22. Ticket [MAN-627](https://linear.app/hagale/issue/MAN-627),
the follow-up to MAN-619
([2026-12-18-man619-noise-run-attribution.md](2026-12-18-man619-noise-run-attribution.md),
which stays the historical baseline). Every number below is a synthetic
measurement on generated IQ, reproducible in this repository at this
commit. No on-air recording or Raspberry Pi 4 run was available.

## The problem

A 35 dB neighbour keying one channel (93.75 Hz) above a key-up 25 dB target
leaks into the target's channel as a strong in-band keyed signal. With the
default pipeline the target's track decoded 90 characters of the
neighbour's keying while the target was unkeyed. MAN-619's slow-decay rail
(`tau_hi_decay_ms = 10000`) made it worse (163). The discriminator is
frequency, so the fix sits in the track's decoder feed, not the slicer.

## What was built

The legacy engine's raw-channel decoder feed gets an adjacent-leakage
limiter (`AdjacentLimiter` in `crates/manta-engine/src/track.rs`). It is
automatic: no configuration key, CLI flag or schema change.

1. **Guard centre.** At promotion, after MAN-112 reseeds an isolated
   centroid, the track records its centre as the guard. It keeps it for
   that decoder lease. Dormancy releases it; reacquisition reseeds it from
   the track's current centre.
2. **Eligible peer.** Another track counts when its centre is 0.55 to 1.35
   channels from both the guard centre and the live centre, on a different
   rounded channel. The lower bound excludes observations of the target's
   own carrier. The guard keeps a +150 Hz (1.6 channel) neighbour outside
   the window even when the live centroid drifts toward it. The search
   reads only the MAN-524 `CenterIndex` neighbourhood.
3. **Retained peak.** Each hop, `peak = max(peer_power, 0.997 * peak)`
   over the largest eligible peer home-channel power (about 0.9 s at the
   375 Hz hop rate). It clears when no peer qualifies, on a skipped hop
   and on a MAN-202 unknown-length input gap (`Track::note_input_gap`).
   A crash-held hop only decays it. A crash is declared on its third
   lifted hop, so its first two lifted hops reach the limiter unheld. The
   first held hop therefore first restores the peak from before those two
   hops, decayed as if they had been held, so the crash's power does not
   cap the target's marks after it ends (Codex review, PR #748).
4. **Cap.** When the peak exceeds 100 times (20 dB) the decoder channel's
   effective floor power and the target's home-channel power is below
   `0.04 * peak` (about -14 dB), the entry's amplitude becomes the quieter
   of its own and the floor amplitude. Raw power, timestamp, SNR,
   frequency and crash flag are unchanged. The limiter runs before the
   MAN-613 neighbour mask and the MAN-312 crash hold consume the entry,
   with either rail setting and with the mask on or off. The refiner,
   the steered frontend and the non-legacy engines keep their paths.

An instantaneous comparison was not enough: after the target's key-up the
neighbour's own home power can already be falling at the hop the leak
arrives (MAN-613 measured the same spill timing). The retained peak gives
the comparison a reference through the neighbour's pauses and edges.

## Measurements

`cargo test -p manta-engine --test man619_noise_runs -- --nocapture`
prints each census. Target and neighbour are identified by track ID: the
track promoted near the target before its key-up with the most lead-in
characters, plus any replacement track promoted or reporting `TrackMeta`
nearer the target than the neighbour.

| Scene (96 kS/s, seed 7) | Before | After |
|---|---|---|
| +93.75 Hz, default rail: target window characters | 90 | 0 |
| +93.75 Hz, slow rail | 163 | 0 |
| +93.75 Hz, target lead-in on track 4 | `TTTTITTTT...SK` | `VCQTESTDEW1AWK` |
| +93.75 Hz, neighbour track 1 during the pause | `CQDEW1AWK...` | unchanged |
| +150 Hz, default / slow rail (mean-frequency count) | 92 / 0 | 92 / 0 |
| 25/25 dB pair 93.75 Hz apart (AC4), distinct IDs | — | 15 copies `K1ABC`, 1 copies `W1XYZ` |
| Return after a 3 s pause beside the 35 dB neighbour (AC5) | first call garbled, 9 pause chars | `K1ABC`, 0 pause chars, `N1AA` on the same ID |

The "Before" column comes from the same tests run against the starting
`track.rs`: AC1, AC2 and AC5 failed there, the lead-in assertion first.

`cargo run -p manta-engine --example man619_noise_runs` keeps MAN-619's
mean-frequency count for comparison. It reports +93.75 Hz at 0 in every
leg (unset, slicer, both blanker legs), +150 Hz at 92 unset and 0 with the
slicer, isolated QSB and the crash train at 0, and Watterson-Poor copy at
88 characters with 59 of 86 matched, the MAN-619 baseline.

Further alignments, measured once with a scratch test (not committed;
target window characters on tracks promoted nearer the target):

| Scene | Window | Lead-in on the target track |
|---|---|---|
| +93.75 Hz, `neighbour_mask = true` | 0 | `VCQTESTDEW1AWK` |
| -93.75 Hz (neighbour below), on-bin | 0 | `VCQTESTDEW1AWK` |
| +93.75 Hz, both shifted +23.4375 Hz (quarter bin) | 0 | `ETTTT...ITDEW1AWK` |
| +93.75 Hz, both shifted +46.875 Hz (half bin) | 2 | `ETTTT...ETDEW1AWK` |
| neighbour +120 Hz (1.28 channels), on-bin target | 0 | `EVCQTESTDEW1AWK` |

## Tested values

The constants are the plan-phase prototype's starting values: window 0.55
to 1.35 channels, decay 0.997 per hop, peak over floor 100, home fraction
0.04. They met the whole regression set unchanged, so no tuning was
needed. Gating on the live centroid alone regressed the +150 Hz slow-rail
case from 0 to 42 in the prototype; the guard centre restores it.

The existing CLI close-pair goldens (`golden_close_pairs`, 100 to 200 Hz),
`golden_v34_fade_reacquire` and `golden_v7_v9_v10` pass at their original
bounds, as does the manta-engine unit suite.

## Weak station beside a strong one

A self-review asked whether the 0.04 home fraction erases a weak
station's own marks next to a much stronger neighbour. A scratch probe
(not committed) sent `V V V CQ TEST DE K1ABC K` looping at the target and
`CQ CQ DE W1XYZ K` looping one channel away, 30 s, seed 7:

| Target / neighbour | Before (base `track.rs`) | After |
|---|---|---|
| 15 dB / 35 dB, +93.75 Hz | no `K1ABC`; 79 chars `ETTITTEMTTT...` | no `K1ABC`; nothing decoded |
| 18 dB / 35 dB, +93.75 Hz | no `K1ABC`; 139 chars `ETTEETTE...` | no `K1ABC`; nothing decoded |
| 15 dB / 35 dB, -93.75 Hz | no `K1ABC`; 81 chars `ETTITTEM...` | no `K1ABC`; nothing decoded |
| 12 dB / 25 dB, +93.75 Hz | no `K1ABC`; `TTTTEETTTT...` | `...TESTDEX_ABC...`, partial copy |

No copy was lost. The added rule "skip the cap when the target's channel
is louder than the peer's own channel this hop" was also measured: it let
33 and 39 noise characters back on the 15 dB and 18 dB targets and still copied
no call, so it was not kept. Copying a station 15-20 dB below a
one-channel neighbour stays open.

## CPU cost

`cargo bench -p manta-engine --bench cpu_budget --locked -- --exact
cpu_budget/192khz_300tracks` (bench profile, the bench's own 150 s
measurement and 10 samples), one run each on the same shared 32-core
container, base `track.rs` first: 3.952 s before, 4.141 s after, a
+9.6% change (criterion's 95% interval +6.4% to +12.7%). The added work
is one `CenterIndex` window walk (radius 1.35 channels) per promoted
track per hop on the legacy raw path, plus constant per-track state; no
whole-band scan was added. This is a shared-worker profiling comparison,
not the ROADMAP Pi 4 budget, which remains a manual check. Skipping the
peer walk for tracks with no neighbour inside the index window is the
obvious optimisation if the budget needs it back.

## Closed and open

- **Closed:** the on-bin one-channel key-up leak in both directions, with
  either rail and with the neighbour mask on.
- **Open:** at quarter- and half-bin alignments the key-up window stayed
  quiet (0 and 2 characters), but both signals started together, so the
  target did not acquire first and the neighbour still corrupted its
  *keyed* lead-in (`ETTTT...` before the call). Those counts do not
  establish off-bin suppression. Keyed-period contamination, while the
  target's own home power is high, is outside this limiter. General
  close-pair admission below 100 Hz remains separate work.
- **Open:** the MAN-199 lead-in replay at promotion and reacquisition is
  built from recorded history, not from `decoder_input`, so it is not
  limited. The plan kept the lead-in protocol unchanged; a target that
  wakes from DORMANT beside a keying neighbour can replay up to the
  lead-in depth of leaked hops.
- **Unchanged:** a key-up track that decodes nothing still closes Silent
  after `gc_hops`, as an isolated key-up track does. AC5 covers a 3 s
  pause inside the hang period; the V34 golden covers dormant wake.
- **Not available:** on-air recordings. The synthetic scenes are the only
  evidence.
