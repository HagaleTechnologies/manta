# Drop the code-owner review gate

## Context

Since MAN-209 (2026-09-12) the `manta-review-gate` ruleset required code-owner
review, and `.github/CODEOWNERS` listed @thagale on `.github/`, `scripts/`,
every `Cargo.toml`, `Cargo.lock`, `build.rs`, `deny.toml`, the toolchain and
cross-build files, `Dockerfile`, `.catalyst/`, `CLAUDE.md`/`AGENTS.md` and the
policy decision records. The owner approved every one of those requests
without reading it, so the gate added a notification and a wait, not a review.

## Decision

Decided by the owner on 2026-12-05:

- `manta-review-gate` sets `require_code_owner_review: false` (repository
  settings, not this repository).
- `.github/CODEOWNERS` is deleted, so GitHub no longer requests the owner's
  review.
- The tests that pinned CODEOWNERS entries (`test_ci_gates.py`, MAN-247) are
  removed, and `CLAUDE.md`'s merge rules no longer list owner approval.

A PR that touches a formerly owned path now merges like any other: the four
required checks, resolved review threads and the merge queue.
`auto-merge-trigger.yml` already armed thagale and Catalyst PRs without a
path check.

## What stays

- Required checks, the Codex review gate, the merge queue and
  `queue-retry-handler.yml`'s `needs-human` handoff.
- `dependabot-auto-merge.yml`: the diff-safety verifier, the real-user
  approval of the verified head, and the `needs-review` label on majors,
  Actions and Docker bumps. Those still wait for the owner.

## Accepted risk

A change to workflows, scripts, the dependency graph or the release build now
merges on green CI and a clean Codex review alone. That was already true in
practice.
