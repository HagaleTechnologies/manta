# MAN-640: Confirm exact repeated calls across misplaced word boundaries

The canonical validator now recognizes two identical, clean calls directly
after a standalone `DE` when the decoder split characters into separate
words or joined the boundary between copies. This is a local proof for the
second call. It does not change the decoder text or the strict repetition
count, and it is not used for other words.

The matcher examines at most twelve payload characters and twelve completed
words. A call has four to six ASCII alphanumeric characters, both copies
must match exactly, and at least one word boundary must differ from the
reconstructed boundary. Each copy needs a finite, positive geometric mean
confidence of at least 0.80. Calls still pass grammar, allocation, blocklist,
notch, role, variant, dedupe and policy checks. A failed match releases the
original words, with their original timestamps, into normal validation.
The second reconstructed word carries a one-use proof tied to the adjacent
first word and their disjoint spans. Refinement invalidates the proof.

The checked-in event replays spot WA0GTR from
`CQ CQ DE W A 0 G T R W A 0 GT R K` and N1BBR from
`DE N1BB RN1BB R CQ DE N1BB RN1BB R` as confirmed canonical calls.
The first N1BBR pair also suffices alone; neither replay spots N1BB.
Negative, operator-control, source-track, turn-end and fallback tests cover
the bounded path. The existing `manta-spot` suite, including MAN-638 and
MAN-639, passes.

This change does not stage a `DE` token exposed by splitting a fused word.
In the existing rp20m_23 word replay, staging such a token withheld the
W2T CQ spot; retaining that established path keeps the replay green.
The KX2P `QDE ... PC$` audit string remains outside the literal `DE`
scope.

The container contains none of the rp30m_23, rp20m_22,
rspw20m_210000 or B2 recordings, their truth, or canonical replay config.
Real-audio precision, recall, new and lost calls, and B2 floors remain
unmeasured. The event tests establish the validator behavior for the
reported word boundaries, not whether a current audio decoder produces
those boundaries.
