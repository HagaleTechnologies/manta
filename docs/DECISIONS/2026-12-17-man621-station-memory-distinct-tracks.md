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

`prior_occurrences` takes the smaller of the number of distinct earlier tracks
and the number of mutually disjoint earlier spans. Thus a repeat on one track
adds nothing, and overlapping copies on different tracks count as one
transmission. Three separate transmissions on three tracks still qualify.

Greedily selecting one span per track can undercount: overlapping tracks 1
and 2 followed by a later repeat on track 1 have two distinct tracks and two
disjoint transmissions. Exact selection of disjoint spans with distinct
tracks is NP-hard in general; the minimum of these two counts is an upper
bound that does not undercount this case.

## Consequences

The bound can overcount when one track's single span straddles two disjoint
spans on another track. Self-ID spans are decoded words, making that layout
unlikely in practice. Merged-track aliases still count by raw track ID, and
`copies = 1` still allows one unlisted self-ID. Both are outside this change.

The MASTER.SCP arm asks only for one prior occurrence. Both counts are
positive exactly when a qualifying prior exists, so that arm is unchanged.
The unlisted option remains off by default, leaving default output unchanged.
