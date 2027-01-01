# Cutting a manta release

This is the operational runbook for the release pipeline
(`.github/workflows/release-publish.yml`).
It exists so a maintainer who has never cut a manta release can do so from
this document alone. See
`docs/DECISIONS/2026-09-05-man65-release-pipeline-hardening.md` for the
design rationale behind the behaviour described here.

## Release governance and activation (MAN-244)

This is the desired configuration, not proof that live settings have been
applied or rehearsals have passed. Owner activation and hosted acceptance
remain pending; the first release (MAN-298, which replaced MAN-84) waits
until the evidence below exists.
Local tests prove the helper and workflow wiring only.

Configure and verify settings first, merge the owner-reviewed workflow,
then rehearse and release. Both environments must be protected before this
workflow edit is merged or used. A workflow can create a named environment
without protection, so the YAML declaration alone provides no approval gate.
Owner review of the PR confirms the selected manual-path policy and the
change to MAN-66's earlier no-reviewer disposition.

### Settings contract

| Setting | Required state |
|---|---|
| Release tag ruleset | Existing `release-tags-owner-only`, reported ID `24550865`, verified by name/target before editing; active; target `tag`; include `refs/tags/v*`; no exclusions; creation, update and deletion restricted. Preserve unrelated rules and inspect applicable organization rules. |
| Bypass identity | Exactly `thagale`, resolved to the numeric user ID, with `actor_type: User`, `bypass_mode: always`. No broad admin/write role, integration, deploy key or extra user bypass. |
| `ghcr-publish` reviewers | Sole required reviewer `thagale`; self-review allowed because the owner also pushes the tag. |
| `ghcr-publish` ref policy | Preserve selected tag policy `v*`, without adding branch deployment permission. |
| `ghcr-test-publish` reviewers | Sole required reviewer `thagale`; self-review allowed; configure before any workflow references the new environment. |
| `ghcr-test-publish` ref policy | All branches and tags, preserving deliberate manual builds of arbitrary refs. Approval applies whether `publish` is true or false. |
| `macos-signing` reviewers | Sole required reviewer `thagale`; self-review allowed; create it before the first macOS signing rehearsal (MAN-647). It holds the five Apple signing secrets as environment secrets (see "Signing and notarizing the macOS binary (MAN-647)" below). |
| `macos-signing` ref policy | Selected branches and tags: the `main` branch and `v*` tags only. A leaked Developer ID certificate could sign malware in the project's name, so no other branch may reach it; the rehearsal runs from `main`. |
| Both `ghcr-*` environments | Administrator bypass (`Allow administrators to bypass configured protection rules`) stays **on** by owner decision (2026-12-23): the owner is both the sole required reviewer and the only admin, so turning it off adds little, and it keeps a stuck release recoverable. An admin must still choose to bypass; nothing is skipped automatically. |

The rules API can omit `bypass_actors` unless the caller has ruleset write
access. An omitted field is not an empty list, and `current_user_can_bypass:
never` describes the caller only. Do not replace a concealed bypass list from
a permission-limited response. [GitHub repository rules API](https://docs.github.com/en/rest/repos/rules#get-a-repository-ruleset).

The owner first reads the complete ruleset with an administration-capable identity
and records the existing settings privately for rollback. If the bypass already
matches, leave it alone. The current REST schema supports direct user bypass; if
the live API rejects that type, use a non-secret team with exactly `thagale` as
its sole effective member, no inherited members, and one `Team` bypass in `always`
mode. This is a predetermined fallback, never a reason to grant a whole repository
role. Verify team membership during the trial. [GitHub ruleset
configuration](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/creating-rulesets-for-a-repository)

The owner then confirms the selected manual-path policy and MAN-66 note change
through code review. Settings can be applied before merge; at minimum both
environments must be protected before merging/using the workflow, and every
control must be verified before a release tag or manual package-write run.

### Rehearsal sequence

1. **Trial tag restrictions without triggering a release.** Create a temporary
   active tag ruleset for a unique `man244-rule-trial-<nonce>*` pattern with the
   same restrictions and bypass. These names match neither release trigger. Using
   existing appropriately authorized owner and non-owner identities, test
   creation, movement and deletion independently. The owner seeds tags needed for
   the negative update/delete attempts. Owner operations must succeed; non-owner
   operations must fail and leave refs unchanged. Record rule insight entries with
   actor, ref, operation, timestamp and rule ID. Do not substitute a read-only
   credential's ordinary push denial for evidence that the ruleset blocked a
   writer. Clean up the trial tags/rule as the owner.
2. **Verify production settings.** Read back the full production ruleset and both
   environment configurations. Preserve the protected `v*` pattern, its broader
   scope than the trigger, and the owner bypass. Confirm the environment reviewer
   and admin-bypass states. Export a sanitized evidence record or use owner
   screenshots; the cloud's permission-limited response is insufficient.
3. **Merge reviewed workflow changes.** Let the normal PR checks and owner review
   govern the merge. Confirm the target commit contains the guard, the dispatch
   environment declaration and the desired dependency chain. Do not tag an earlier
   commit whose workflow lacks the fix.
4. **Off-branch negative rehearsal.** From the reviewed commit, create a temporary
   branch with one harmless non-workflow change. The owner pushes a unique, valid
   prerelease tag such as `v<workspace-version>-man244.offbranch.<nonce>` pointing
   to it. It must match `v*`, `v[0-9]*` and the current SemVer validator. Observe
   `validate-tag` fail ancestry in every retained tag-triggered release workflow,
   with builds and all publication skipped. Record the run URL and failure/skip
   results. Owner deletes the tag/temporary branch after evidence capture. Never
   test using a commit that disables its own guard.
5. **Positive approval rehearsal: the first release.** MAN-298 uses the
   `v0.1.0` release itself, on a reviewed default-branch commit containing
   this fix, rather than a throwaway pre-release: a pre-release would leave a
   GitHub pre-release and a GHCR version tag to clean up and exercises
   nothing `v0.1.0` does not. Before approving, observe
   `docker-publish-release` and `release` waiting for `ghcr-publish`, and no
   image or Release for the tag. Confirm the run's commit and passing
   ancestry log. The owner approves `ghcr-publish`, handles any later prompt
   for `publish-latest`, and verifies the version image, the `latest` write
   and the GitHub Release. Record every approval identity and prompt count.
6. **Manual path.** Dispatch once with `publish=false` on a harmless feature
   branch and confirm its package-write job waits for `ghcr-test-publish`
   approval, then builds without a push. A deliberate `publish=true` trial must
   also wait, then publish only `dispatch-<run_id>` after owner approval. Neither
   run creates a GitHub Release or updates `latest`. Record run URLs and outcomes.

Do not close live acceptance on a settings screenshot alone. If rule insight
capture, owner bypass, pending deployment or off-branch failure cannot be
observed, preserve the pending gate and hold the first release (MAN-298).
Owner-controlled evidence should record the actual run/actor/ref/results; it
need not be committed by the cloud worker.

### Rollback and trust limits

Revert the workflow/helper change through a reviewed PR. The owner can restore
settings from the privately captured prior state; disabling the ruleset or
removing reviewers reopens the original exposure. Never delete an environment
while a workflow still references it: a later run can recreate it unprotected.
Rollback does not remove artifacts already published.

Ancestry checks membership in the default branch at validation time, relying
on that branch's review controls. A tag runs the workflow at its own commit,
so an older commit may lack the guard. Select a reviewed commit containing
this fix. A write-capable identity can introduce a different workflow that
omits these gates and requests a package-write `GITHUB_TOKEN`. MAN-66's
accepted credential-boundary risk and the app-permission audit remain outside
this change. See [the MAN-244 decision](../DECISIONS/2026-10-10-man244-release-governance.md).

## Cutting a release

1. Complete the activation checks above. Move `CHANGELOG.md`'s
   `## [Unreleased]` entries under `## [X.Y.Z] - YYYY-MM-DD`. If they
   include a `### Decoder output` section, X.Y.Z must bump at least the
   MINOR version over the previous release. A PATCH release never changes
   decoder output (see
   [the MAN-83 decision](../DECISIONS/2026-10-10-man83-build-identity-and-decoder-versioning.md)).
   `manta --version` and the JSON stream's `decoderVersion` carry the
   workspace version, so tag the release with that same version. If the
   release changes it, bump the workspace `version` in `Cargo.toml` through
   a reviewed PR and merge it to the default branch. The workflows do not
   compare the crate and tag versions, so keeping them equal is this step's
   job.
2. As `thagale`, select the reviewed default-branch commit containing the
   MAN-244 guard **whose CI push run passed every test leg, Windows
   included** (MAN-156: `release-publish.yml` refuses any other; see "If
   'Require a green CI run on the release commit' fails" below). Tag that
   explicit commit `vX.Y.Z` (see "Accepted tag
   grammar" below), then push: `git tag v1.2.3 <reviewed-commit-sha>` and
   `git push origin refs/tags/v1.2.3`. Only the owner may create, move or
   delete a release tag.
  3. Pushing the tag triggers the release workflow,
     **`release-publish.yml`**: `validate-tag` (checks tag grammar and
     default-branch ancestry before any platform build starts, and that
     the tagged commit's `ci-full.yml` push run passed every default
     `test` leg, Windows included (MAN-156), then renders the man pages
     every `build` archive ships (see "What each artifact contains") from
     one native Linux build, with the same default features as every
     standard build leg, after the tag checks and before the matrix starts) → `build` (builds and packages all four
     targets — macOS arm64, Windows x86_64, Linux x86_64/arm64 —
     and, in the two Linux legs, the Debian packages `manta-linux-x86_64.deb`
     and `manta-linux-arm64.deb` (MAN-540; see "The Debian packages" below),
     and needs only `validate-tag`) and, beside it, `build-soapy` (the
     fifth archive, `manta-linux-x86_64-soapy.tar.gz`, MAN-82) and
     `build-soapy-arm64` (the sixth, `manta-linux-arm64-soapy.tar.gz`,
     MAN-539; see "The SoapySDR archives" below; both also need only
     `validate-tag`, and each renders its own man pages from the binary it
     packages) → `sign-macos` (MAN-647; runs only when `validate-tag`
     decides this run signs, which needs `MACOS_SIGNING_QUALIFIED: 'true'`
     in the workflow. It needs `validate-tag` and `build`, waits for
     `macos-signing` approval, signs and notarizes the macOS binary, and
     replaces the `manta-macos-arm64` artifact with the signed archive; see
     "Signing and notarizing the macOS binary (MAN-647)" below. While the
     switch is off it is skipped and the unsigned archive ships) → two jobs
     side by side, both in the `ghcr-publish` environment:
     `docker-publish-release` (pushes the multi-arch image to GHCR as
     `ghcr.io/hagaletechnologies/manta:X.Y.Z`, then `publish-latest` runs
     after it; see below) and `release` (needs `build`, `build-soapy`,
     `build-soapy-arm64` and `sign-macos`, so a failed or skipped Soapy
     build publishes no Release, and neither does a failed `sign-macos` in
     a run that signs; writes `SHA256SUMS` over the six archives and two Debian
     packages, attests their
     build provenance, then creates the
     GitHub Release from those files and `SHA256SUMS`; MAN-80, see
     "Verifying a downloaded release" below). The Release notes open with
     the pre-stability label above GitHub's generated list of merged pull
     requests. `release` does not wait for the image; see "If the image
     publish fails" below.

   The release workflow builds all four targets and both Soapy archives cold: no build cache is restored
   (MAN-243, `docs/DECISIONS/2026-10-10-man243-ci-trust-boundary.md`).
   Platform builds therefore take longer than a warm CI run. On 2026-10-05 a
   cold dispatch took 1m47s–6m11s per target, while the Docker job took
   about 24 min and still dominates.
4. When `docker-publish-release` and `release` wait for deployment
   approval, the owner verifies the run's commit and ancestry log, then
   approves `ghcr-publish`. GitHub reviews pending deployments per
   environment, so one approval should start both jobs; if it asks again,
   approve that too and record it. Rejecting publishes neither the image nor
   the Release. Until then, no version image or GitHub Release is published.
   A later `publish-latest` job may request a second approval; inspect and
   approve it too, without removing its protection. Record the actual prompt
   count.
5. Watch the `release-publish.yml` run's summary for the GHCR visibility
   warning and the `:latest`-not-updated warning — see below.
6. **Before announcing the release, run the clean-Windows check** below
   ("Manual check: the Windows ZIP starts without the Visual C++
   Redistributable"). CI cannot prove it. When the run signed the macOS
   binary (`sign-macos` ran), also run the fresh-Mac check ("Manual check:
   the macOS archive opens on a fresh Mac without a Gatekeeper override"
   below).
7. **Before announcing the release, verify a download.** Once the Release
   is published, download one archive and `SHA256SUMS` from it and run both
   checks in "Verifying a downloaded release" below. The `release` job
   attests before it creates the Release, so if the attestation step
   failed, no Release exists: re-run the failed `release` job ("Re-run
   failed jobs"). It waits for `ghcr-publish` approval again; the Docker
   jobs do not run again. Also confirm the notes open with "Pre-stability
   alpha, expect breakage." above the generated list.

## If the image publish fails

The GitHub Release does not wait for the Docker image (MAN-298). Once the
owner approves `ghcr-publish`, `docker-publish-release` and `release` run
side by side, so a failed image push leaves the Release in place. The run
then shows `docker-publish-release` failed, `publish-latest` skipped and
`release` succeeded: the Release has its six archives, two Debian packages
and `SHA256SUMS`,
and GHCR has no `:X.Y.Z` image.

Do not delete or re-push the tag. The binaries are published and attested,
and a new tag is a new release. Retry only the image publish, from the
original run:

```sh
gh run list --repo HagaleTechnologies/manta --workflow release-publish.yml \
    --event push --limit 5 --json databaseId,headBranch,conclusion
gh run rerun <run-id> --failed --repo HagaleTechnologies/manta
```

Outside a clone, `gh` has no repository to default to: keep
`--repo HagaleTechnologies/manta` on every command, or set `GH_REPO`. The
**Re-run failed jobs** button on the run's page does the same as `--failed`.

- The re-run starts `docker-publish-release` again, then `publish-latest`,
  the job that depends on it.
  `gh run rerun --job <job-id> --repo HagaleTechnologies/manta` also
  re-runs the jobs that depend on the one you name (`gh`'s help calls them
  "dependencies"). Its job ID is the `databaseId` from
  `gh run view <run-id> --repo HagaleTechnologies/manta --json jobs`, not
  the number in the job's browser URL.
- `release` does not run again: it neither needs the Docker job nor is
  needed by it, so nothing re-uploads or re-attests the archives.
- `docker-publish-release` waits for `ghcr-publish` approval again, and so
  does `publish-latest`.
- A re-run uses the original commit and the original workflow file. A fix
  merged since then is not picked up: if the failure is in the workflow or
  the `Dockerfile`, fix it on the default branch and cut a new PATCH
  release.
- GitHub allows a re-run up to 30 days after the original run. After that,
  this version stays without an image; the next release publishes its own.

Since MAN-767, `ci-full.yml` builds the `linux/amd64` and `linux/arm64`
image on every run (`docker image (linux/amd64)` and
`docker image (linux/arm64)`), and a red `docker image (…)` leg in the
commit's push run stops `validate-tag` through
`scripts/check-release-ci.py`. A `Dockerfile` that cannot build on those
platforms therefore no longer reaches a tag, so a failure here is more
likely in `linux/arm/v7`, QEMU, the push or GHCR
([MAN-767](../DECISIONS/2026-12-25-man767-image-build-in-ci.md)).

If `:latest` then needs repairing, copy the manifest list with
`docker buildx imagetools create` as "If `:latest` ends up wrong" shows. Do
not pull and push it: a single-platform Docker engine pulls only its own
architecture, and the pushed `:latest` would lose the other one.

## Manual builds and ancestry failures

A `workflow_dispatch` against either a branch or a tag keeps the version
`dispatch-<run_id>`. It skips ancestry validation and does not create a
version release or update `latest`. After the read-only platform builds,
`docker-build-dispatch` waits for the owner's `ghcr-test-publish` approval
in both modes, since the whole job holds package-write permission.
With `publish=false` it builds without login or push; with `publish=true`
it logs in and pushes only the dispatch image tag. This environment allows
all branches and tags, without widening production's tag-only policy.

An ancestry rejection blocks every dependent build, registry login, image
push, `latest` update and GitHub Release. Check `validate-tag`'s stderr:
non-ancestor means the selected commit is outside the freshly fetched
default branch; a fetch/object/history error means membership could not be
proved. Repair remote access or history errors and retry; do not bypass the
check or use an old local tracking ref as evidence. For an incorrect tag,
the owner corrects or deletes it and selects a reviewed commit containing
the guard. Prefer a new release version if artifacts were already published.
A failure in `validate-tag`'s man-page steps (after both checks) says nothing
about the tag: fix the cause or re-run the job; keep the tag.

## If 'Require a green CI run on the release commit' fails

Windows becomes required for merge once MAN-371's owner step O1 is applied
(see [the MAN-371 decision](../DECISIONS/2026-10-15-man371-windows-required-check.md)).
Release verification checks Windows regardless of that protection setting. `validate-tag`
runs `scripts/check-release-ci.py`, which reads the newest
`ci-full.yml` push run for the tagged commit and requires it completed and
successful, with `test (ubuntu-latest)`, `test (macos-latest)`,
`test (windows-latest)` present and green. Nothing is built or published until
it passes. Its error names the run and each failed or missing leg:

- **A flaky leg.** Open the named run, choose **Re-run failed jobs**, and
  wait for it to finish green; the run's latest attempt is what counts.
  Then re-run the release workflow's failed jobs. Keep the tag.
- **A real failure.** Fix it on the default branch through a reviewed PR,
  then tag a later commit whose push run passed. Prefer a new version if
  artifacts were already published.
- **A run still in progress.** Wait for it to finish, then re-run the
  release workflow's failed jobs.
- **No run.** GitHub keeps runs for 90 days, and a commit that never landed
  on the default branch by a push has none. Tag a recent default-branch
  commit instead.

## Accepted tag grammar

Accepted: `vX.Y.Z` with an optional SemVer pre-release, e.g. `v1.2.3`,
`v0.1.0`, `v1.2.3-rc.1`.

**Rejected: SemVer build metadata** (`v1.2.3+linux`) and anything else that
isn't the shape above. `+` is legal in a Git ref and in SemVer, but is not
in Docker/OCI's tag grammar (`[A-Za-z0-9_][A-Za-z0-9._-]{0,127}`) — pushing
such a tag used to reach Buildx 30 minutes into the build, get rejected
there, and silently skip the GitHub Release along with it (MAN-65 finding
1). Today, `validate-tag` rejects it within seconds of the push, before any
of the platform builds start, and the job's own log names the
accepted grammar. If this happens, the owner deletes the bad tag
(`git push origin :refs/tags/v1.2.3+linux`) and re-tags the reviewed commit
without the suffix. Non-owners must not attempt to bypass the tag rule.

The tag *trigger* itself is also narrower than a bare `v*` glob
(`v[0-9]*`), so an unrelated tag like `vendor-freeze` never invokes either
release workflow at all — but the trigger glob can't express the full
SemVer grammar, so `validate-tag` is still what gives a near-miss release
tag its explicit, readable failure.

## Pre-releases never become `:latest`

A pre-release tag (`v1.3.0-rc.1`) still publishes its own version tag
(`ghcr.io/hagaletechnologies/manta:1.3.0-rc.1`) but `publish-latest`
deliberately leaves `:latest` untouched — README's `docker run
ghcr.io/hagaletechnologies/manta:latest` install command must always hand
users a release, never a release candidate. They are also published as
GitHub pre-releases, so `releases/latest` (README's download links) never
serves one (MAN-298). The same recency check decides which GitHub Release
is "Latest": after builds, approval and attestation, `release` refreshes tags
and runs `is-newest-stable` immediately before passing the answer to
`make_latest`. A tag older than the newest stable tag seen by that check
publishes its Release without taking over `releases/latest`. A newer tag
pushed between the check and Release creation can still race.

## The one-time GHCR visibility step

GitHub Container Registry creates a brand-new container package with
**private** visibility on its first push, and there is no supported REST
endpoint reachable from a workflow's `GITHUB_TOKEN` to change that. This is
deliberately **not automated** — the only way to close it with the token
this workflow holds would be storing a long-lived personal access token
with `admin:packages` in the repo purely to flip one switch once, which is
a worse security posture than a single manual click (the same "flag it to
a human, don't silently work around it" disposition this repo already
applies to MAN-66, `.github/workflows/release-publish.yml`'s own header
comment).

What *is* automated is noticing: the `docker-publish-release` job's "Verify
the image is anonymously pullable" step (and its copy in
`docker-build-dispatch`, for a `publish=true` manual run) performs an anonymous pull probe on
every release — including a pre-release's first publish, which is when
this package is most likely to be created — and writes to the run's own
step summary:

- If the probe succeeds, an "OK" line.
- If it fails, a warning block with the exact click-path:
  1. `https://github.com/HagaleTechnologies/manta/pkgs/container/manta`
  2. **Package settings** → **Danger Zone** → **Change visibility** →
     **Public**

This step never fails the job — the release itself is fine even when the
package is still private; the fix is the out-of-band human action above.
Do this once, the first time a real tag is published; subsequent releases
push to the same already-public package and the probe reports "OK".

## Manual check: the Windows ZIP starts without the Visual C++ Redistributable

The Windows build links the MSVC C runtime statically (MAN-65 finding 2),
and every release build checks that: the "Assert the Windows binary is
statically CRT-linked" step fails the build if `manta.exe` imports
`VCRUNTIME140`, `MSVCP140` or any `api-ms-win-crt-*` DLL. What CI cannot
show is that the binary *starts* on a machine without the redistributable.
GitHub's `windows-latest` runner already has it installed, so a binary
that runs there proves nothing either way. This check is manual, and it
is the finding's real acceptance test. Do it for every release, before
announcing it:

1. Download `manta-windows-x86_64.zip` from the GitHub Release's assets.
2. Use a Windows x86_64 machine or VM that has never had the Visual C++
   2015-2022 Redistributable installed. Confirm that no copy of the runtime
   is reachable, from a PowerShell prompt opened in the folder you will
   unzip into:

   ```powershell
   where.exe vcruntime140.dll   # must find nothing
   ```

   `where.exe` searches the current folder and every `PATH` directory
   (System32 included), the same places Windows would load the DLL from.
   Other software can ship its own `vcruntime140.dll` on `PATH` without the
   redistributable being installed. If it finds any copy, this machine
   cannot tell a static build from a dynamic one. Use a different one.
3. Unzip the archive and run the binary from the unpacked
   `manta-windows-x86_64` folder:

   ```powershell
   .\manta.exe --help
   ```

   It must print manta's help text. A dialog or error naming
   `VCRUNTIME140.dll`, `MSVCP140.dll` or an `api-ms-win-crt-*` DLL means
   the release shipped a dynamically linked binary.

If the check fails, edit the GitHub Release to warn Windows users before
announcing it. Then look at the Windows entry's `rustflags` in the build
matrix of `release-publish.yml`, and at any other
place that sets rustflags for that build: Cargo takes rustflags from one
source and does not merge them, so a flag set somewhere else can replace
`+crt-static` without any error.

## Manual check: the macOS archive opens on a fresh Mac without a Gatekeeper override

`sign-macos` checks the signature, the Team ID, the hardened runtime, the
entitlements and Apple's notarization record (`codesign -vvvv
-R=notarized --check-notarization`), and runs the quarantined binary's
`--version` on the runner. What CI cannot show is that Gatekeeper on an
operator's Mac lets a downloaded copy run: whether Gatekeeper is enabled on
the hosted runner is unknown. This check is manual, and it is the real
acceptance test for MAN-647, as the clean-Windows check is for MAN-65. Do
it on the rehearsal's artifact, and for every signed release before
announcing it. It does not apply while `MACOS_SIGNING_QUALIFIED` is
`'false'`.

1. Use an Apple Silicon Mac or macOS VM that has never run manta, with an
   internet connection and Gatekeeper at its default: `spctl --status`
   prints `assessments enabled`.
2. Download `manta-macos-arm64.tar.gz` and `SHA256SUMS` from the Release's
   assets with Safari. Check the archive in Terminal, in the download
   directory:

   ```sh
   grep -E '^[[:xdigit:]]{64}  manta-macos-arm64\.tar\.gz$' SHA256SUMS | shasum -a 256 -c
   ```

3. Unpack the archive by double-clicking it in Finder, so Archive Utility
   carries the quarantine flag onto the unpacked files. Confirm the flag:

   ```sh
   xattr -p com.apple.quarantine manta-macos-arm64/manta
   ```

   It must print a value. If it prints `No such xattr`, this download
   carries no quarantine flag and the check proves nothing; download again
   with Safari.
4. Run the binary from Terminal, not Finder (macOS refuses a double-clicked
   command-line tool even when it is notarized):

   ```sh
   cd manta-macos-arm64 &&
   ./manta --version
   ```

   It must print `manta X.Y.Z (git …)` with no dialog. A dialog saying
   macOS cannot verify the developer, or that Apple could not check it for
   malicious software, means Gatekeeper refused the release.
5. Check the signature on this Mac:

   ```sh
   codesign -vvvv -R=notarized --check-notarization ./manta
   codesign -dv ./manta
   ```

   The first must end with `explicit requirement satisfied`. The second
   must print `TeamIdentifier=` followed by the workflow's
   `MACOS_SIGNING_TEAM_ID`, and a `flags=` line with `runtime`.
6. Run `./manta check --duration 3` with no config. macOS asks whether
   Terminal may use the microphone; allow it, and a level must be reported.
   A refusal without a prompt means the audio-input entitlement is missing.

If the check fails, edit the GitHub Release to warn macOS users before
announcing it. Then switch signing off as "Failures and rollback" in
"Signing and notarizing the macOS binary (MAN-647)" below says, and find
the cause before switching it on again.

## If `:latest` ends up wrong

`publish-latest` re-checks, immediately before writing `:latest`, whether
its own tag is still the newest **tagged** stable release (comparing
against every `vX.Y.Z` *git tag* in the repo, numerically, ignoring
pre-releases) — this closes the race where two tags pushed close together
used to let the older build's `:latest` write win if it finished last
(MAN-65 finding 3).

This check is deliberately a Git-tag comparison, not a check of what GHCR
has actually published: if a numerically newer tag's own
`release-publish` run failed before reaching `docker-publish-release` (so
no image was ever pushed for it), this run still declines to write
`:latest` on that tag's account. A decline shows up as a `::warning` and a
`$GITHUB_STEP_SUMMARY` block on the `Is this still the newest stable
release?` step — watch for it the same way you watch for the GHCR
visibility warning above. See
`docs/DECISIONS/2026-09-05-man65-release-pipeline-hardening.md` ("a second
deliberate asymmetry") for why this is accepted rather than made to query
the registry.

The remaining timing window is narrow (seconds: the check happens right
after the multi-arch image is already pushed, and the `:latest` write is a
manifest-only copy, not a rebuild) but not zero — two tags pushed within
that window could still resolve out of order.

If `:latest` is ever wrong (from either of the above, or a manual
mistake), recovery is one command:

```sh
docker buildx imagetools create \
  -t ghcr.io/hagaletechnologies/manta:latest \
  ghcr.io/hagaletechnologies/manta:X.Y.Z   # the version that SHOULD be latest
```

Verify with:

```sh
docker buildx imagetools inspect ghcr.io/hagaletechnologies/manta:latest
docker buildx imagetools inspect ghcr.io/hagaletechnologies/manta:X.Y.Z
```

Both should report the same digest.

## The SoapySDR archives

Two release archives carry SoapySDR input: `manta-linux-x86_64-soapy.tar.gz`
for Ubuntu 24.04 x86_64 (`build-soapy`, MAN-82) and
`manta-linux-arm64-soapy.tar.gz` for 64-bit Raspberry Pi OS bookworm and later
(`build-soapy-arm64`, MAN-539). Both run the same verifier.

### x86_64: `build-soapy`

`build-soapy` (MAN-82, in the release workflow) builds
`manta-linux-x86_64-soapy.tar.gz` natively on `ubuntu-24.04` with
`--features soapy`, against the distro's `libsoapysdr-dev`. Before
uploading the archive it:

1. runs the ten real-library Soapy input tests (`cargo test --release
   --locked -p manta-input --features soapy --lib soapy::tests`);
2. renders the man pages from the binary it packages, then packages it
   with `scripts/package-release.py`;
3. runs `scripts/check-soapy-release.py` on the archive, which extracts it
   to a temporary directory and runs only the extracted `manta`:
   `--version` lists `soapy`, `run`/`listen`/`check --help` offer
   `--hpsdr-host` and the four Soapy flags, the archive's `manta-run.1`
   and `manta-check.1` document the Soapy flags, a nonexistent driver fails with SoapySDR's own `no match`
   error (exit 1, not clap's exit 2), and `devices --json` enumerates Soapy
   without error;
4. repeats that in a fresh `ubuntu:24.04` container that sees only the
   archive and the verifier, read-only: first, with only Python and the
   ALSA runtime installed, `--version` must fail with the loader's
   `libSoapySDR.so.0.8: cannot open shared object file`; then, after
   installing `libsoapysdr0.8` and the RTL-SDR, Airspy and HackRF modules
   (and checking that no Rust toolchain, compiler or `-dev` package is
   present), every check above must pass.

A failure in any of these stops the upload, and `release` publishes
nothing. Fix the cause and re-run the failed jobs; keep the tag.

### arm64: `build-soapy-arm64`

`build-soapy-arm64` (MAN-539) runs on the native arm64 runner
`ubuntu-24.04-arm` and builds inside a `rust:1-slim-bookworm` container (the
Dockerfile's builder base; the checkout's `rust-toolchain.toml` pins the
compiler there too). Building in Debian bookworm, the base of Raspberry Pi OS
bookworm, keeps the binary's glibc floor at what Pi OS ships: a build on the
runner's own Ubuntu 24.04 can link glibc 2.39 symbols bookworm lacks. It is not
built with `cross`, whose 0.2.5 aarch64 image is Ubuntu 16.04 with no SoapySDR
package. Inside the container, after installing `pkg-config`, `libasound2-dev`,
`libsoapysdr-dev` and `git`, it builds `--features soapy` for
`aarch64-unknown-linux-gnu`, runs the same ten `soapy::tests` against
bookworm's library and renders the man pages. On the runner it packages the
archive. It then verifies it in a clean `debian:bookworm` container with the
same two-stage check as step 4 above: the loader failure with only Python and
`libasound2` installed, then every check after installing `libsoapysdr0.8` and
the RTL-SDR, Airspy and HackRF modules. The container sees only the archive and
the verifier, read-only. The runner itself is not the claimed platform, so no
check runs there. A failure stops the upload, as above.

If the `ubuntu-24.04-arm` runner label is unavailable to this repository, run
the same job on `ubuntu-24.04` with `docker/setup-qemu-action` and
`--platform linux/arm64` on both `docker run` lines. It is slower and gives the
same result (`docs/DECISIONS/2026-11-08-man539-arm64-soapy-archive-and-image.md`,
A1).

### Checking a local build

To run the verifier on a local x86_64 build (Linux, with `libsoapysdr-dev`
installed):

```sh
cargo build --release --locked -p manta-cli --features soapy
target/release/manta man-pages --out man-pages-soapy
python3 scripts/package-release.py --binary target/release/manta --artifact manta-linux-x86_64-soapy --format tar.gz --man-dir man-pages-soapy --out-dir .
python3 scripts/check-soapy-release.py manta-linux-x86_64-soapy.tar.gz
```

On an arm64 Debian bookworm or Raspberry Pi OS machine, run the same commands
with `--target aarch64-unknown-linux-gnu` on the `cargo build` line, the binary
at `target/aarch64-unknown-linux-gnu/release/manta`, and
`--artifact manta-linux-arm64-soapy`; check `manta-linux-arm64-soapy.tar.gz`.

After publishing, repeat the check on the downloaded archive once it
passes `sha256sum -c` (see "Verifying a downloaded release"). An operator
whose binary will not start with `error while loading shared libraries:
libSoapySDR.so.0.8` needs `sudo apt-get install libsoapysdr0.8` and their
receiver's module; the install steps, the module table, SDRplay's external
prerequisites and the other failure messages are in README's
[SoapySDR on Linux x86_64](../../README.md#soapysdr-on-linux-x86_64).
None of these checks attach a receiver: a hardware run with a real
receiver is still a separate, manual check.

## The Debian packages

`build`'s two Linux legs (MAN-540) package the binary each leg's
`.tar.gz` ships as a Debian package, `manta-linux-x86_64.deb` (amd64) and
`manta-linux-arm64.deb` (arm64), and upload it in the same `manta-linux-*`
artifact, so `release` checksums, attests and publishes it with no step of
its own. Four steps run after the archive's Package step and before the
upload:

- **Package (.deb)**, both legs: `scripts/package-deb.py` stages the binary,
  the kit unit with `ExecStart=` changed to `/usr/bin/manta`, the config
  scaffold at `/usr/share/manta/manta.toml`, the man pages and the
  maintainer scripts in `packaging/deb/`, then runs `dpkg-deb --build`. The
  package version comes from the tag: `v0.2.0` gives `0.2.0-1`,
  `v0.2.0-rc.1` gives `0.2.0~rc.1-1`, and a dispatch rehearsal gives
  `0~dispatch.<run_id>-1`, which sorts below every release.
- **Set up QEMU for the arm64 package check**, arm64 leg only.
- **Verify the .deb in a clean Debian bookworm**, both legs:
  `scripts/check-deb.py` in a `debian:bookworm` container that sees only
  the package and the checker, read-only. It installs the package with
  `apt-get`, checks the layout, modes and owners, that
  `/etc/manta/manta.toml` is 0600 and equals `manta config init --out -`,
  that the package has no conffiles, that `manta config check` passes and
  that the service is enabled; then reinstalls over an edited config (the
  edit is kept and no `manta.toml.dpkg-*` file appears) and purges.
- **Verify the .deb under systemd on this runner**, x86_64 leg only:
  `sudo python3 scripts/check-deb.py --systemd` on the GitHub-hosted
  runner, whose PID 1 is systemd. Beyond the container checks it confirms
  the service is enabled but not started after install, runs
  `systemd-analyze verify`, starts the service on a looping IQ recording
  until `manta health` answers, reads back the sandbox `packaging/README.md`
  documents under "What the service may do" with `systemctl show`, checks
  that a reinstall restarts the running service and keeps the config, and
  purges.

A failed check fails its leg, so `release` publishes nothing. To rerun the
container check on a Debian or Ubuntu host, build the package as the step
does and run the checker as root in a disposable container:

```sh
cargo build --release --locked -p manta-cli
target/release/manta man-pages --out man-pages
python3 scripts/package-deb.py --binary target/release/manta --target x86_64-unknown-linux-gnu --version 0.1.0 --artifact manta-linux-x86_64 --man-dir man-pages --out-dir .
docker run --rm -v "$PWD/manta-linux-x86_64.deb:/release/manta-linux-x86_64.deb:ro" -v "$PWD/scripts/check-deb.py:/release/check-deb.py:ro" debian:bookworm bash -c 'apt-get update && apt-get install -y --no-install-recommends python3 && python3 /release/check-deb.py /release/manta-linux-x86_64.deb'
```

The checker changes the system it runs on: run
`sudo python3 scripts/check-deb.py ./manta-linux-x86_64.deb` only inside a
disposable container or VM. The decisions behind the package are in
[docs/DECISIONS/2026-11-09-man540-debian-package.md](../DECISIONS/2026-11-09-man540-debian-package.md).

## Qualifying the arm64 PGO build (MAN-761)

The default Linux arm64 archive and `.deb` can ship a profile-guided build.
`.github/workflows/release-publish.yml` keeps it off for tags until
`ARM64_PGO_QUALIFIED` is `'true'`. A `publish=false` dispatch always builds
the candidate, so you can test it before turning it on. The decision, the
thresholds and the status of each check are in
[section 12 of the MAN-528 record](../DECISIONS/2026-11-10-man528-release-profile.md#12-man-761-profile-guided-optimisation-for-the-linux-arm64-release).
Record every result there.

### 1. Build the candidate

Dispatch the workflow on the ref you want to qualify:

```sh
gh workflow run release-publish.yml --repo HagaleTechnologies/manta --ref <ref> -f publish=false
```

The `build (aarch64-unknown-linux-gnu, ...)` leg runs
`scripts/build-arm64-pgo.sh`. Note the leg's wall time and the training
step's time from its log. From that same run, download
`manta-linux-arm64` (the archive and the `.deb`) and `pgo-arm64-baseline`
(the pinned binary built in the same job):

```sh
gh run download <run-id> --repo HagaleTechnologies/manta -n manta-linux-arm64 -D cand
gh run download <run-id> --repo HagaleTechnologies/manta -n pgo-arm64-baseline -D base
tar -xzf cand/manta-linux-arm64.tar.gz -C cand
dpkg-deb -x cand/manta-linux-arm64.deb cand/deb
candidate=cand/manta-linux-arm64/manta
pinned=base/manta
chmod +x "$candidate" "$pinned"
cmp "$candidate" cand/deb/usr/bin/manta
"$candidate" --version && "$pinned" --version
sha256sum "$candidate" "$pinned"
```

`cmp` must print nothing: the archive and the `.deb` carry the same binary.
Record the run ID and both SHA-256 values. Use these two files for every
check below.

### 2. Pi 5 performance

On an idle 64-bit Raspberry Pi 5 (`barnard` or equivalent), write
`four_bands.json` with the 160, 40, 20 and 15 m 300 s, 96 kS/s slices from
2026-12-20 13Z, in that order:

```json
[{"id": "160m", "path": "160m.wav"}, {"id": "40m", "path": "40m.wav"},
 {"id": "20m", "path": "20m.wav"}, {"id": "15m", "path": "15m.wav"}]
```

Paths are relative to the list file. Then run:

```sh
python3 scripts/release-profile-ab.py compare --pinned-bin "$pinned" --pgo-bin "$candidate" \
  --inputs four_bands.json --out pi5-results --pi5-gate
```

It passes at 120.5 CPU-s or less, below the pinned sum, with identical
stdout on every decode. Record the totals, the per-band times, the board,
the OS, the load and `vcgencmd get_throttled` before and after (the tool
prints them). Repeat a session that other load or throttling disturbed.

### 3. Pi 4 compatibility

On a 64-bit Raspberry Pi 4 (`ross` or equivalent), run both binaries with
`--version`, then the same comparison with `--reps 3` in place of
`--pi5-gate`:

```sh
python3 scripts/release-profile-ab.py compare --pinned-bin "$pinned" --pgo-bin "$candidate" \
  --inputs four_bands.json --out pi4-results --reps 3
```

It passes if both binaries start and finish every decode without an illegal
instruction, and every comparison is identical. Record the saving.

### 4. Frozen corpus

On a Linux arm64 analysis host with read-only access to the bench corpus
(`/Volumes/data/manta-rec/bench` or its mount), run the preamble from
[the analysis-host runbook](analysis-host.md) once per binary:

```sh
python3 scripts/analysis-host.py check --recording-host "$RECORDING_HOST" \
  --recordings "$RECORDINGS_DIR" --manta "$pinned" --build "$BUILD" || exit 1
python3 scripts/analysis-host.py check --recording-host "$RECORDING_HOST" \
  --recordings "$RECORDINGS_DIR" --manta "$candidate" --build "$BUILD" || exit 1
```

Write an inputs list that names every recording in the frozen corpus
manifest, with the same per-input `decode_args` the gate uses, and compare
the default `manta decode --json` output of both binaries on all of them:

```sh
python3 scripts/release-profile-ab.py compare --pinned-bin "$pinned" --pgo-bin "$candidate" \
  --inputs corpus.json --out corpus-results
"$bench/tools/ab_gate.sh" "$pinned" "$candidate"
```

Both must pass: every slice identical, and `GATE PASS` with no fewer matched
spots and no more false spots. Record the slice count, the matched and false
spot totals and the output digests. Keep the recordings and reports on the
bench host.

### 5. Activation and rollback

When all four checks pass for the same candidate recipe, open a reviewed PR
that records the results in section 12.6 of the MAN-528 record and sets
`ARM64_PGO_QUALIFIED: 'true'` in `release-publish.yml`. After that, a tag
builds the PGO binary, and a PGO step that fails stops the release. To roll
back, revert that PR. The next tag ships the pinned binary again. If any
check fails or a host is unavailable, record which one and leave the setting
at `'false'`.

## Signing and notarizing the macOS binary (MAN-647)

The `sign-macos` job in `release-publish.yml` signs `manta-macos-arm64/manta`
with a Developer ID Application certificate under the hardened runtime,
notarizes it with Apple through `xcrun notarytool`, repackages the archive
with `scripts/package-release.py`, checks the new archive as a downloader
gets it (`scripts/sign-macos-release.py verify`), and replaces the
`manta-macos-arm64` artifact. All of this happens before `release` writes
`SHA256SUMS`, attests and publishes, so the checksum and the attestation
cover the signed archive. The binary carries one entitlement,
`com.apple.security.device.audio-input` (`packaging/macos/manta.entitlements`):
without it the hardened runtime blocks sound-card input through CoreAudio.
The job runs on `macos-15`, needs only `validate-tag` and `build`, and runs
Apple's tools, `tar` and the repository's standard-library Python. It runs
no `cargo` build, so the signing credentials never reach a runner that ran
dependency build scripts (the MAN-80 rule). See
[the MAN-647 record](../DECISIONS/2027-01-01-man647-macos-signing-and-notarization.md).

Signing is off until the owner switches it on. `release-publish.yml`'s
workflow `env:` holds `MACOS_SIGNING_QUALIFIED: 'false'` and an empty
`MACOS_SIGNING_TEAM_ID`. While the switch is off, a tag skips `sign-macos`,
ships the unsigned macOS archive, and the Release notes say it is not
signed or notarized. `validate-tag`'s "Decide whether this run signs the
macOS binary" step fails the run if the switch is anything but `'true'` or
`'false'`, or if a run that signs has no valid Team ID.

### Prerequisites and cost

- **Apple Developer Program membership** for the owner or the organisation.
  Apple lists it at US$99 a year; confirm the price at enrolment. It renews
  yearly, and signing stops working when it lapses.
- **A Developer ID Application certificate.** Create it under Certificates,
  IDs & Profiles in the Apple Developer account. Export it with its private
  key from Keychain Access as a `.p12` file with a strong password.
- **An App Store Connect team API key** with the Developer role, created
  under Users and Access > Integrations > Team Keys. Download the `.p8` file
  (Apple offers it once) and note its Key ID and the Issuer ID. A team key
  is not a person's login, needs no two-factor prompt and can be revoked
  on its own.
- **The Team ID**, ten characters, from the account's Membership details.
  `verify` requires the certificate's team to match it.

### The `macos-signing` environment and its secrets

Create the `macos-signing` environment under the repository's Settings >
Environments before the first rehearsal. Its required reviewer is
`thagale` alone, with self-review allowed. Under Deployment branches and
tags, choose Selected branches and tags, and add the `main` branch and the
`v*` tag pattern only: a leaked Developer ID certificate could sign malware
in the project's name. Then store the five secrets as environment secrets,
on a Mac, from the directory holding the two files:

```sh
base64 -i developer-id-application.p12 | gh secret set APPLE_DEVELOPER_ID_P12 --env macos-signing --repo HagaleTechnologies/manta
gh secret set APPLE_DEVELOPER_ID_P12_PASSWORD --env macos-signing --repo HagaleTechnologies/manta
base64 -i AuthKey_KEYID.p8 | gh secret set APPLE_NOTARY_KEY --env macos-signing --repo HagaleTechnologies/manta
gh secret set APPLE_NOTARY_KEY_ID --env macos-signing --repo HagaleTechnologies/manta
gh secret set APPLE_NOTARY_ISSUER --env macos-signing --repo HagaleTechnologies/manta
```

`gh secret set` with no `--body` prompts for the value, so the password and
the two IDs stay out of shell history. The five names appear only in the
`env:` of `sign-macos`'s signing step; the helper reads them from there and
never from its arguments. Delete the local `.p12` and `.p8` copies once the
secrets are stored, or keep them in an encrypted vault.

### Switching it on: Team ID, rehearsal, activation

Do these in order.

1. **Team ID change.** Merge a reviewed PR that sets
   `MACOS_SIGNING_TEAM_ID: '<your Team ID>'` in `release-publish.yml` and
   leaves `MACOS_SIGNING_QUALIFIED: 'false'`. Tags still ship the unsigned
   archive.
2. **Rehearsal.** Dispatch the workflow from `main`:

   ```sh
   gh workflow run release-publish.yml --repo HagaleTechnologies/manta --ref main -f publish=false -f sign_macos=true
   ```

   Approve `ghcr-test-publish` for the image build and `macos-signing` for
   `sign-macos`. `sign-macos` must pass, including `verify`'s
   `--check-notarization`. A dispatch never creates a GitHub Release. Then
   download the run's `manta-macos-arm64` artifact in Safari, from the run's
   summary page, and run "Manual check: the macOS archive opens on a fresh
   Mac without a Gatekeeper override" above on the archive inside it.
3. **Activation change.** Merge a reviewed PR that sets
   `MACOS_SIGNING_QUALIFIED: 'true'`, replaces the README's
   `### Unsigned macOS download` section with the `### macOS download` text
   in the MAN-647 record, points `### Download a release` at
   `#macos-download`, and replaces the macOS bullet in
   `packaging/README.md` with the record's signed bullet.
   `readme_macos_download_matches_the_signing_switch` in
   `crates/manta-cli/tests/docs_consistency.rs` fails unless the switch and
   both files change together.
4. **Next tag.** `sign-macos` waits for `macos-signing` approval beside the
   `ghcr-publish` approvals, and `release` waits for `sign-macos`. Check the
   Release assets, `SHA256SUMS` and the attestation as "Verifying a
   downloaded release" shows, confirm the notes' macOS sentence names the
   Team ID, and run the fresh-Mac manual check on the published archive
   before announcing.

### Failures and rollback

A run that decided to sign either signs or publishes no Release: `release`
needs `sign-macos` to succeed whenever `validate-tag` chose to sign. There is
no silent fallback to the unsigned archive. If `sign-macos` fails, its log
names the failed step: a missing secret, no single Developer ID identity
for the Team ID, a rejected notarization (the helper prints Apple's
notarization log for it), or a `verify` check. An expired membership or
certificate, or a revoked API key, fails the same way. Renew or rotate the
secret with the `gh secret set` command above, then re-run the failed jobs
of the same run.

Rollback is a reviewed PR back to `MACOS_SIGNING_QUALIFIED: 'false'` with
the README and `packaging/README.md` swapped back to the unsigned text;
`readme_macos_download_matches_the_signing_switch` checks that pair too.
A re-run of an earlier run keeps that run's decision, so publish the
unsigned archive by tagging a new release from the rollback commit.
Archives signed earlier stay valid: the signature carries a secure
timestamp and Apple's notarization ticket stays on record.

## What each artifact contains

Every binary below is built with `[profile.release]` from the root
`Cargo.toml` (MAN-528: fat LTO, one codegen unit, `panic = "unwind"`), since
every route runs plain `cargo build --release` or `cross build --release`.
A change to that profile is re-measured with
`scripts/release-profile-ab.py` and checked with
`gh workflow run release-publish.yml --repo HagaleTechnologies/manta --ref <branch> -f publish=false`
before approval, so the Windows static-CRT, soapy and QEMU image builds run
under it. See [the MAN-528 record](../DECISIONS/2026-11-10-man528-release-profile.md).
Once `ARM64_PGO_QUALIFIED` is `'true'`, the default Linux arm64 binary is a
profile-guided build of the same profile (see "Qualifying the arm64 PGO
build (MAN-761)" above).

- **Windows** (`manta-windows-x86_64.zip`): `manta.exe`, `README.md`,
  the two license files, and the unattended-service kit listed below. The
  binary links the MSVC C runtime **statically** (MAN-65 finding 2), so it
  needs no Visual C++ Redistributable installed — unpack and run.
- **macOS** (`manta-macos-arm64.tar.gz`) and **Linux**
  (`manta-linux-{x86_64,arm64}.tar.gz`): the `manta` binary, `README.md`,
  the two license files, and the unattended-service kit. **Linux binaries
  need `libasound2` installed** (`sudo apt install libasound2` on
  Debian/Ubuntu/Raspberry Pi OS, or the
  equivalent ALSA runtime package elsewhere) — audio input is an
  unconditional dependency even for file/KiwiSDR/HPSDR-only use, and
  without it the binary fails to start. While `MACOS_SIGNING_QUALIFIED` is
  `'false'` the macOS binary is not signed or notarized. Once it is
  `'true'`, the binary is signed with a Developer ID Application
  certificate of the team in `MACOS_SIGNING_TEAM_ID`, under the hardened
  runtime with the `com.apple.security.device.audio-input` entitlement and
  the identifier `com.hagaletechnologies.manta`, and notarized by Apple
  (MAN-647; see "Signing and notarizing the macOS binary (MAN-647)" above).
- **Unattended-service kit** (MAN-268, every archive, assembled by
  `scripts/package-release.py`): `manta.example.toml`, `docker-compose.yml`,
  `packaging/README.md`, `packaging/systemd/manta.service`,
  `packaging/launchd/` (both plists, `create-service-account.sh`,
  `rotate-log.sh`) and `docs/RUNBOOKS/network-exposure.md`. See
  [docs/DECISIONS/2026-10-10-man268-unattended-packaging.md](../DECISIONS/2026-10-10-man268-unattended-packaging.md).
- **SoapySDR Linux** (`manta-linux-x86_64-soapy.tar.gz`, MAN-82): the
  same files as the Linux x86_64 archive, but the binary is built with
  `--features soapy` on Ubuntu 24.04 and links
  `libSoapySDR.so.0.8` dynamically. It needs `libsoapysdr0.8` and the
  receiver's SoapySDR module installed as well as `libasound2t64`; it
  bundles no SoapySDR library, device module or SDRplay API. See "The
  SoapySDR archives" above.
- **SoapySDR Linux arm64** (`manta-linux-arm64-soapy.tar.gz`, MAN-539):
  the same files as the Linux arm64 archive, but the binary is built with
  `--features soapy` in Debian bookworm, for 64-bit Raspberry Pi OS
  bookworm and later. It needs `libasound2`, `libsoapysdr0.8` and the
  receiver's SoapySDR module installed, and bundles none of them. See "The
  SoapySDR archives" above.
- **Debian packages** (`manta-linux-x86_64.deb`, `manta-linux-arm64.deb`,
  MAN-540): the Linux archive's binary as `/usr/bin/manta`, the man pages,
  `/usr/lib/systemd/system/manta.service` (the kit unit running
  `/usr/bin/manta`), the config scaffold `/usr/share/manta/manta.toml` and
  the licence in `/usr/share/doc/manta/copyright`. `Depends: libasound2
  (>= 1.0.16) | libasound2t64` and `Breaks: systemd (<< 247)`. The postinst
  copies the scaffold to `/etc/manta/manta.toml` (0600) only when no file
  exists, and enables but does not start the service; the config is not a
  conffile, so upgrades never replace it, and purge deletes it. Built by
  `scripts/package-deb.py` in `build`'s Linux legs and checked by
  `scripts/check-deb.py`; see "The Debian packages" above.
- **Man pages** (MAN-133, every archive): `man/man1/manta.1` and one page
  per command, rendered by the `validate-tag` job's man-page steps running
  `manta man-pages` (the Soapy archives' by `build-soapy` and
  `build-soapy-arm64` from their own binaries, so they document the Soapy
  flags); `scripts/package-release.py --man-dir` refuses to
  build an archive without them.
- **`SHA256SUMS`** (MAN-80, every Release): one `<sha256>  <file>` line
  per archive and package above, bare file names, in `sha256sum` format. The same
  digests are the subjects of the Release's build-provenance attestation.
  See "Verifying a downloaded release" below.
- **Docker image** (`ghcr.io/hagaletechnologies/manta`): multi-arch
  (`linux/amd64`, `linux/arm64`, `linux/arm/v7`), tagged `:X.Y.Z` for
  every release and `:latest` for the newest stable release only. The
  `linux/arm/v7` image is built but untested, and 32-bit Raspberry Pi OS is
  not supported (MAN-662; see the [Raspberry Pi section](../../README.md#raspberry-pi)).
  With no arguments the image runs the daemon from
  a config mounted at `/etc/manta/manta.toml`, and its `HEALTHCHECK` runs
  `manta health` (see `packaging/README.md`). Since MAN-539 the image is
  built with `--features soapy` and includes `libsoapysdr0.8` and the
  RTL-SDR, Airspy and HackRF modules on every platform; each Docker job
  builds the `linux/arm64` image alone and runs
  `scripts/check-soapy-release.py --docker-image` on it before the
  multi-platform push. A USB receiver needs `--device /dev/bus/usb` and
  host group access (`packaging/README.md`). Since MAN-537 both builds
  pass `MANTA_GIT_SHA=${{ github.sha }}`, so the image names the release
  commit in `--version`, `decoderVersion` and `manta_build_info`, and the
  check runs with `--expect-git-sha "$GITHUB_SHA"`: an image that reports
  another commit or `unknown` fails before the push.

## Reviewing a Dependabot base-image bump

The `Dockerfile` pins `rust:1-slim-bookworm` and `debian:bookworm-slim` by
tag and manifest-list digest, and Dependabot's `docker` entry opens a PR
when either digest or tag moves (MAN-537). Such a PR never auto-merges:
`scripts/verify-dependabot-diff-safe.py` accepts only Cargo manifests and
the lockfile, so `dependabot-auto-merge.yml` labels it `needs-review`, as it
does every Actions bump, and the owner approves it.

The PR's `docker image (linux/amd64)` and `docker image (linux/arm64)`
checks build the image natively from the PR's `Dockerfile` and run
`scripts/check-soapy-release.py --docker-image` on it (MAN-767). They do
not build `linux/arm/v7`, which only the release workflow builds, under
QEMU, so still run the dispatch below before approving:

```sh
gh workflow run release-publish.yml --repo HagaleTechnologies/manta \
    --ref <dependabot-branch> -f publish=false
```

Approve only when `docker-build-dispatch` passes and both PR checks pass
too. Its arm64 check prints
`OK: image commit <12 hex of the branch head> matches --expect-git-sha`.
A pinned digest freezes the base OS layer, so a Debian security fix reaches
the image only when such a PR merges: review these PRs promptly.

## Verifying a downloaded release

Every GitHub Release carries a `SHA256SUMS` file next to its six
archives and two Debian packages, and a GitHub build-provenance attestation
covers each of them (MAN-80). Both checks below work unchanged on a `.deb`:
`sha256sum -c --ignore-missing SHA256SUMS` prints `manta-linux-arm64.deb: OK`,
and `gh attestation verify manta-linux-arm64.deb` takes the same flags as
for an archive. Run both checks before you run a downloaded binary:

- **The checksum** catches a corrupted or swapped download: the file you
  have is byte-for-byte the file the Release published.
- **The attestation** proves `release-publish.yml` built the file from the
  release tag in this repository. Someone who can edit the Release can
  replace both an archive and `SHA256SUMS`, but cannot forge the
  attestation: it is signed through Sigstore with a certificate GitHub
  issues only to that workflow run.

### Checksum

Download the archive and `SHA256SUMS` from the same Release into one
folder and run the command for your system there. `--ignore-missing`
skips the archives you did not download.

```console
$ sha256sum -c --ignore-missing SHA256SUMS          # Linux
manta-linux-x86_64.tar.gz: OK
$ shasum -a 256 -c --ignore-missing SHA256SUMS      # macOS
manta-macos-arm64.tar.gz: OK
```

A line ending in `FAILED`, or `no file was verified`, means stop: do not
run the file. Download both files again; if the check still fails, report
it as described in [SECURITY.md](../../SECURITY.md).

On Windows, in PowerShell, from the download folder:

```powershell
$want = (Select-String -Path SHA256SUMS -SimpleMatch '  manta-windows-x86_64.zip').Line.Split(' ')[0]
$got  = (Get-FileHash manta-windows-x86_64.zip -Algorithm SHA256).Hash
if ($got -eq $want) { 'OK' } else { 'MISMATCH: do not run this file' }
```

(`-eq` ignores case, so `Get-FileHash`'s upper-case digest matches the
file's lower-case one.)

### Build provenance

This needs the [GitHub CLI](https://cli.github.com/) **2.102.0 or newer**,
signed in (`gh auth login`). Older versions compared `--source-ref`
case-insensitively and matched `--signer-workflow` against only the start
of the signer's identity
([GHSA-4mq3-hpgx-9cx8](https://github.com/cli/cli/security/advisories/GHSA-4mq3-hpgx-9cx8),
[GHSA-wjmr-j3rp-mh2g](https://github.com/cli/cli/security/advisories/GHSA-wjmr-j3rp-mh2g)).
On those versions, an attestation from a `V0.1.0` tag, or from a
workflow whose path starts with `release-publish.yml`, could pass the
check below. On any system, `gh --version` must report 2.102.0 or newer
before you trust the result.

Run this, with your file name and tag in place of
`manta-linux-x86_64.tar.gz` and `v0.1.0`. Its first command prints
`need gh 2.102.0 or newer` and stops before the check if `gh` is older:

```sh
gh --version | awk 'NR == 1 { have = $3; split(have, n, ".") }
    END { if (n[1] + 0 > 2 || (n[1] + 0 == 2 && n[2] + 0 >= 102)) exit 0
          print "need gh 2.102.0 or newer, found: " have; exit 1 }' &&
gh attestation verify manta-linux-x86_64.tar.gz --repo HagaleTechnologies/manta \
    --source-ref refs/tags/v0.1.0 \
    --signer-workflow HagaleTechnologies/manta/.github/workflows/release-publish.yml \
    --deny-self-hosted-runners
```

Success prints `✓ Verification succeeded!` and names
`.github/workflows/release-publish.yml@refs/tags/v0.1.0` as both the build
and the signer workflow. A file that is not the one the workflow built
fails with `Error: no attestations found`; a file built from any other ref
fails with `Error: expected SourceRepositoryRef to be refs/tags/v0.1.0,
got …`. Both exit non-zero.

Keep `--source-ref` and `--signer-workflow`. Only the owner can push a
release tag (MAN-244), so on `gh` 2.102.0 or newer, together they
reject an attestation made by a modified copy of the workflow run from a
branch. Why the job is shaped this way:
[docs/DECISIONS/2026-10-10-man80-release-checksums-attestation.md](../DECISIONS/2026-10-10-man80-release-checksums-attestation.md).
