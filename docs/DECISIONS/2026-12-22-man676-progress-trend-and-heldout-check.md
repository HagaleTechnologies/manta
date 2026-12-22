# MAN-676: fixed build progress and sealed held-out check

Date: 2026-12-22

The bench-host nightly job records one aggregate score per passed build in
`bench/trend.tsv`. `matched` is the total strict matched spot occurrences
across the frozen 21-slice v1 set. `false` is the total after RBN-near and
independent receiver exclusions. Injected recall is unique eligible stations
spotted divided by the full fixed set-s1 cohort. The TSV retains both counts.
The daily digest shows the latest 14 builds and their change in matched count.

Use the operator-selected 33-slice `corpus/v2` cohort for the held-out check.
It supersedes the ticket's earlier 20-slice wording. The seal depends on
capture-hour provenance, not the dates alone. The host audits every v2 hour
against development and PR-grading inventory before enabling it. `pr_gate.sh`
continues to use v1 only. Real corpus material, build identities and job
installation remain on the bench host.

Compare each candidate against the latest baseline or successful check. A
fixed matched gain of at least 5% triggers the advisory comparison. Flag when
held-out matched gain is strictly less than half the fixed gain. A flag records
the row and exits successfully, but does not advance the comparison baseline.
A subthreshold gain also keeps that baseline. Equality passes and advances it.
All threshold arithmetic uses integer counts, with percentages rounded only
for display. The external pass gate still owns false-spot policy.

The repo's `scripts/progress-trend.py` specifies the host packet format,
validation, scoring and atomic TSV publication. The runbook records the
operator rollout and digest integration steps. No public decoder or GitHub PR
gate changes are made by this decision.
