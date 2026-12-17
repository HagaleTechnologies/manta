# Sign-off self-IDs: a runner who signs every QSO "TU <call>" spots as a CQ after three separate sign-offs

Date: 2026-12-16. Follows MAN-201's deferred "spots from `TU <call>`
self-IDs".

**Status:** accepted. `[spot] signoff_self_id_copies` is off by default;
the measured profile value is 3. It joins the canonical/permissive
profiles pending RBN grading.

## Problem

Contest and CWT runners send CQ rarely and sign every QSO:
`TEST K3WW … TU K3WW … TU K3WW`. MAN-201 reads `TU <call>` as the sender's
self-ID (role `self_id`, basis `afterSignOff`), but a sign-off has no spot
form, so the call was never a candidate. On the 2026-12-16 20 m recording
(a CWT session) these runners were heard clearly, repeatedly, and not
spotted.

## Decision

A call seen after a sign-off in at least `signoff_self_id_copies` separate
transmissions within 100 Hz and 600 s, on any tracks, is offered as a CQ
candidate. Copies whose RF spans overlap (one transmission on two tracks)
count once, the lesson of MAN-621. The candidate then passes grammar,
`cty.dat`, variant arbitration, dedupe and bust suppression like any other.
Its repetition requirement is met by the sign-offs, and its decision
carries `"confirmation": "signOff"` when nothing else confirmed it. Each
occurrence is judged against the sign-offs that ended by its own end, so
earlier occurrences never spot retroactively.

## Measurements

See the PR for the full table. An offline simulation over the observation
records (`simmem.py --rule S --copies 3 --win 600`) predicted B2 permissive
417/11 → 437/11 and, on the live-RBN 20 m chunks, call-level pairs
110/3 → 121/5 (19:34Z hour) and 125/10 → 131/12 (18:34Z hour). Two copies
was clearly worse: +32 false pairs on the 19:34Z hour.
