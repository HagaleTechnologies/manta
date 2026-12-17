# Station memory and bust suppression: stations copied once per track are spotted, one-character busts of a nearby spot are withheld

Date: 2026-12-16.

**Status:** accepted. Both are `[spot]` keys, off by default:
`station_memory_s`, `station_memory_unlisted_copies` and
`bust_suppression`. They join the canonical/permissive profiles of
[2026-12-16-man607-resegmentation-and-spot-yield.md](2026-12-16-man607-resegmentation-and-spot-yield.md)
pending the same RBN grading of the 2026-12-16 Red Pitaya recordings.

## Problem

On an hour of everyday 20 m (Red Pitaya, 2026-12-16 16:34–17:34Z, I/Q
swapped per MAN-606), manta copied many stations cleanly and spotted few of
them. The observation records showed two causes.

1. **One copy per track.** POTA activators call CQ every few minutes. KJ9X
   was read cleanly in a DE frame on three different tracks at 14054.5 kHz,
   at about 1, 5 and 20 minutes. Each copy was withheld for repetition
   (1 of 2), because the repetition gate's window is 90 s and each track
   saw the call once. KA3LOC, VA3CJV and N3PDT show the same pattern.
2. **Busts next to a real spot.** On the B2 CQ WW recording, two of the
   permissive profile's false spots were one character from a call manta
   had spotted moments earlier at the same frequency: 9H6T after 9H6A
   (42 Hz, 21 s), N2TA after N2AA (2 Hz, 34 s). RBN's aggregator marks
   exactly this shape as a bust.

## Decision

- **Station memory** (`station_memory_s`, profile value 600). A CQ/DE
  self-ID that is withheld only for repetition still spots when the same
  call self-identified in an *earlier, non-overlapping* transmission on a
  *different* track within 100 Hz in the last `station_memory_s` seconds,
  and MASTER.SCP lists the call. A second track on the same transmission
  never counts, and a reading later refined to another call is forgotten. The decision
  carries `"confirmation": "stationMemory"`. A different track is required
  so that one track's repeated garble cannot confirm itself.
- **Unlisted calls** (`station_memory_unlisted_copies`, default 0 = off).
  The 20 m POTA calls above are not on MASTER.SCP, so the listed arm alone
  does not help them. With this set to N, an unlisted call spots once it
  self-identified in N separate transmissions on different tracks (the
  current one included) within 100 Hz and the window. Its value will be tuned against live-RBN grades of
  the 2026-12-16 20 m recording.
- **Bust suppression** (`bust_suppression`). A spot is withheld, reason
  `bust`, when its call is one edit (Levenshtein) from a different call
  already emitted within 100 Hz in the previous 300 s. Only earlier spots
  suppress later ones, so nothing already published is retracted.
  Allowlisted calls and beacons are exempt. A spot held for a callsign
  lookup is checked again when it is released.

## Measurements

B2 (15-minute CQ WW 40 m, RBN truth, `scripts/score-against-rbn.py
--capture-start 2025-11-29T00:00:00Z --sample-rate-hz 192000`):

| Profile | True | False | Precision |
|---|---|---|---|
| canonical (v6dw: fusion, resegment, neighbour mask, windows) | 385 | 7 | 98.21% |
| canonical + station memory 600 s + bust suppression | 401 | 7 | 98.28% |
| permissive (v7dw: canonical + every_copy) | 406 | 11 | 97.36% |
| permissive + station memory 600 s + bust suppression | 417 | 11 | 97.43% |

An offline simulation over the observation records predicted 396/7 for the
canonical row. The simulation also tested:

- Station memory **without** the MASTER.SCP gate: +10 true, +12 false. The
  false spots were systematic garbles that repeat at one frequency (DD2D,
  E73B, P3AA), which is why the listed arm needs SCP and the unlisted arm
  needs several tracks.
- Spotting calls heard outside a CQ/DE frame (`W3VD W3VD`, the called
  station in `KA3LOC DE AC5TC`): precision fell to 54–88% against RBN.
  Many of those are probably real contest callers that RBN does not spot,
  but RBN cannot confirm them. Not built; a permissive-only option is a
  follow-up at most.
- Bust suppression at 50/100/200 Hz and 120/300/900 s: no true spot lost
  at any setting; 2 false spots removed (3 at 900 s).

At least 4 of the 11 permissive false spots on B2 are scoring artifacts:
RBN lists E7CW, LZ9W, DF8V and P3X at those frequencies, outside the
scorer's time tolerance near the start of the window.
