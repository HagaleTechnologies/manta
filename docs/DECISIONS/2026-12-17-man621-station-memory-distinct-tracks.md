# MAN-621: station memory counts distinct tracks for unlisted calls

Date: 2026-12-17. Ticket: MAN-621 (Codex review round 2 on manta#671).

**Status:** accepted. Live-RBN 20 m grading is outstanding.

## Problem

With station memory set to 600 s and three unlisted copies, QQ9ZZZ identified
twice on track 1 at 0 and 180 s, then once on track 2 at 300 s within 40 Hz.
The earlier implementation counted the two track 1 transmissions separately.
Its decisions were withheld, withheld, spotted with `stationMemory`. The
three-track requirement should instead yield withheld, withheld, withheld.

## Decision

`prior_occurrences` counts a set of earlier transmissions with disjoint spans
and one span per track. The smaller of the distinct-track count and disjoint
span count is an upper bound. Validation found that the bound can overcount
when tracks 1, 2 and 3 copy the same transmission and only track 1 copies two
later transmissions. The bound is three, and only two tracks can contribute
separate transmissions.

The search tries spans in end-time order, then tries other assignments until
it reaches the upper bound or runs out of work. For example, when tracks 1
and 2 overlap and track 1 repeats later, it can select track 2's first span
and track 1's later span.

## Consequences

The search allows one pass through the candidates plus 4,096 steps. If it
runs out of steps, it returns the best set found and can withhold an otherwise
qualifying spot. Merged-track aliases still count by raw track ID, and
`copies = 1` still allows one unlisted self-ID.

The MASTER.SCP arm asks only for one prior occurrence. The first qualifying
prior satisfies it.
The unlisted option remains off by default, leaving default output unchanged.
