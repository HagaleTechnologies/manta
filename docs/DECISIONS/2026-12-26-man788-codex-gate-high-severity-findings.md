# MAN-788: an unresolved Codex P0/P1 finding keeps the gate red until someone resolves it on purpose

Date: 2026-12-26. Ticket: MAN-788. Baseline: main `bc794173`. Status:
accepted. No decoder-output change.

## Problem

The `compute-verdict` step of `.github/workflows/wait-for-codex.yml`
never asked for a review-thread comment body, so it could not read a
finding's severity badge. An unresolved baseline thread counted as
neither new nor restated, so on a genuine synchronize the gate reported
the revision clean, applied `codex-clean:<sha12>`, and — when the push
had touched the flagged file — replied "Auto-resolved" and resolved the
thread itself. A P1 could therefore be closed by the very automation
that was supposed to hold the gate for it, the path
[vanity#593](../../CONTRIBUTING.md) merged an unfixed P1 through before
credenza fixed the same hole (HAG-124). The record for what a green gate
is otherwise worth is [MAN-245](2026-10-16-man245-gate-verdict-integrity.md).

## The rule

`compute-verdict` now reads the first comment of every thread
(`firstComment: comments(first: 1) { nodes { body } }` beside the
existing `comments(first: 50)`; the alias is required because GraphQL
rejects two fields of one response name with different arguments) and
computes a severity from it: the number of the first case-sensitive
`P<n> Badge` in that body. A body that is missing, null, or carries no
readable badge reads as high severity — the fail-safe reading the
[convergence policy](2026-08-07-pr-review-convergence-policy.md) asks
for ("when genuinely unsure, treat it as P1"). `P0` and `P1` are high;
every `n >= 2` is not.

While any unresolved Codex-started thread is high-severity — baseline
member or not, maintainer-replied or not, flagged file touched or not —
the round fails with one `::error::` line per open thread naming the
file and the thread id. No `codex-clean` label is applied and no thread
is replied to or resolved. P2 and lower keep today's behaviour: the
label applies and a genuine synchronize still auto-resolves a touched
file's thread. The failing branch sits after the new-concern and
restated checks and before the rerun branch, so a finding Codex raised
this round still reports as `Codex raised N new concern(s)`, and on a
rerun the specific P0/P1 line wins over the generic rerun line. The
printed path passes through `gsub("[\r\n]"; " ")`: a Git path can
contain a newline, and an unsanitised one could start a second line the
Actions runner would read as a workflow command.

`resolvable` also gains `| select(high_severity_safe | not)`, verbatim
as the ticket words the port. For a Codex-started thread it is defence
in depth — the round already failed before the loop — and its one
observable effect is on a `github-actions`-started thread with no
readable badge, which is no longer auto-resolved. That has never
occurred in 1,454 real thread starters, and the failure direction is
safe: it leaves a thread open instead of blocking the gate. The gate
reads the badge, not the substance; an open high-severity thread blocks
even when its code is outdated; and a failing round skips auto-resolve
for P2 threads raised in the same round, as the new-concern failure
already did.

## How to unblock a failed head

A failed round completes the check-run as `failure`. `Update the
check-run` only patches a check whose status is `in_progress`, so no
later comment on the same head can turn it green. Two ways forward:

1. Resolve the thread, then push a commit. A new head gets its own
   `in_progress` check, a fresh request and a fresh round, in which the
   resolved thread no longer counts.
2. Resolve the thread, then re-run the `codex-review-request` job for
   the pull request. It creates a fresh `in_progress` check for the
   same head and posts a new request.

A bare re-request of the Codex review cannot revive a completed check.

## Ordering rule for remediation

The round is evaluated once, when Codex answers. If the remediation
commit lands, Codex answers, and the thread is still unresolved at that
moment, the head fails and needs another push. Resolve the thread
before the fix push, or immediately after it and well before Codex
re-answers. (The review tooling that pushes first and resolves second
already fits this window.)

## Why no body truncation or JSON compaction

The sibling ports (coppa COP-326, pancetta PAN-637, propagation PRO-49)
cut each body to 200 characters and compacted their JSON because their
steps accumulate pages through `--argjson`, and Linux caps one argument
at 128 KiB. manta's thread list reaches `jq` on stdin; only the two
baseline id lists are arguments, and the severity change leaves those
alone. Measured in this container: 100 threads (the page limit) with
1,100-character bodies and 650-character paths run to completion with
no `Argument list too long`. The 100-thread page limit and its
MAN-245 fail-closed check stay the only size cliff.

## Test path

`scripts/tests/test_ci_gates.py`, class `CodexSeverityGateTests` (11
methods): the three ticket scenarios, maintainer replies, a P1 beside a
P2, resolved and person-started threads, the rerun message precedence,
the newline-in-path guard, and text pins that the `firstComment` alias
and the severity machinery live in `compute-verdict` and none of them
in `baseline`. The stub is query-aware — the fixture carries
`firstComment` only when the query text asks for it — so a dropped
alias fails behaviourally, not only as text. Run:

```
python3 -m unittest scripts.tests.test_ci_gates scripts.tests.test_ci_trust_boundary
```

Post-merge observation (not a merge condition; the workflow runs from
main's copy of the file, so a PR never exercises its own edit before
merge): leave a Codex P1 thread open on a real PR, push a commit
touching the flagged file, let Codex answer with nothing new — expect
the check to fail, the log to name the file, the thread to stay open.
Then resolve it and push — expect the check to pass.
