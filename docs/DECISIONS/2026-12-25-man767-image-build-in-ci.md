# 2026-12-25 — MAN-767: the container image builds again, and CI builds it on every change

## Context

The `v0.1.0` release run 51658499640 (tag at `74c06d2`) published the GitHub
Release, its archives and its Debian packages, but `docker-publish-release`
failed at "Build the arm64 image to check" after 91 s. The 2026-12-22
`publish=false` dispatch 51159139388 on `main` at `464c492` failed at the same
step after 91 s. In both, `cargo build --release --locked --offline --config
/vendor.toml -p manta-cli --features soapy` exited 101 after cargo 1.98.0
panicked:

```text
thread 'main' panicked at src/tools/cargo/src/cargo/util/context/value.rs:110:92:
called `Option::unwrap()` on a `None` value
```

The last successful arm64 check build was dispatch 49288692681 (2026-12-14,
47 min 28 s under QEMU), on the Dockerfile from before MAN-604. No run has
ever pushed a three-platform image, so `ghcr.io/hagaletechnologies/manta` has
no tag for any version.

`ci-full.yml` did not build the image. The `docker_image` tests read the
Dockerfile as text, and all 21 of them passed against the broken one. Main
stayed green and the failure first showed at the tag.

## Root cause

MAN-604 (PR #665, 2026-12-15) moved the source-replacement config cargo
prints to `/vendor.toml`, directly under `/`, and passed it as `--config
/vendor.toml`.

For a file passed with `--config PATH`, cargo records the definition as
`Definition::Cli(Some(path))`. When source replacement resolves `directory =
"/vendor"`, it calls `ConfigRelativePath::resolve_path`, which evaluates
`Definition::root()` before it joins the value, even for an absolute value.
`root()` is:

```rust
Definition::Path(p) | Definition::Cli(Some(p)) => p.parent().unwrap().parent().unwrap(),
```

It assumes every config file is `<dir>/.cargo/config.toml`. The parent of
`/vendor.toml` is `/`, and `/` has no parent, so the second `unwrap()`
panics. In cargo 1.98.0 that is `src/cargo/util/context/value.rs:110`, and
the second `unwrap` starts at column 92: the ticket's `110:92`. The same
expression is in cargo 1.64, 1.70, 1.80 and 1.90 (at other line numbers), so
no toolchain bump or downgrade fixes it. Architecture and QEMU play no part:
the panic reproduces natively on x86_64.

MAN-604's evidence missed it because it ran `--config vendor.toml` as a
relative path from a nested working directory. cargo joins that to the
working directory, so the file it evaluated had a grandparent. The absolute
`/vendor.toml` was first evaluated on a hosted runner.

## Reproduction

The plan phase ran this on Linux x86_64 with cargo 1.98.0 (`797e8a9bc
2026-08-05`) and no Docker daemon. The container could not write to `/`, so
an `LD_PRELOAD` shim (`rootshim.so`) wrapped `open`, `stat`, `access`,
`opendir`, `realpath`, `readlink` and their variants, and mapped the literal
paths `/vendor`, `/vendor/...`, `/vendor.toml` and `/vendor-config...` onto a
scratch directory named by `SHIM_ROOT`. cargo still sees and evaluates the
literal path strings, and the bug lives in those strings. The shim cannot map
`chdir`, so a full build through it stops when cargo starts rustc in
`/vendor/<crate>`; that is a shim limit, not a cargo result. Its source is in
the MAN-767 plan (`thoughts/shared/plans/`, Appendix A).

A probe crate with no dependencies, and the config exactly as `cargo vendor
--locked /vendor` prints it, written to both `$SHIM_ROOT/vendor.toml` and
`$SHIM_ROOT/vendor-config/vendor.toml`:

```toml
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "/vendor"
```

```text
$ SHIM_ROOT=$dir LD_PRELOAD=$dir/rootshim.so cargo build --offline --config /vendor.toml
thread 'main' (928) panicked at src/tools/cargo/src/cargo/util/context/value.rs:110:92:
called `Option::unwrap()` on a `None` value
exit 101

$ SHIM_ROOT=$dir LD_PRELOAD=$dir/rootshim.so cargo build --offline --config /vendor-config/vendor.toml
Finished ...
exit 0

$ cargo build --offline --config /tmp/vendor-man767.toml     # no shim, same two-level shape
exit 0
```

On the real repository, after `cargo vendor --locked <tmp>/root/vendor` (exit
0, 589 MB) with the printed `directory` rewritten to `/vendor`:

- `cargo build --release --locked --offline --config /vendor.toml -p
  manta-cli` through the shim: the same panic at `value.rs:110:92`, exit 101.
  `--features soapy` was left out because the container has no SoapySDR; the
  panic happens while cargo loads config, before features matter.
- `cargo metadata --offline --locked --format-version 1 --config
  /vendor-config/vendor.toml` through the shim: exit 0, 277 packages, 268 of
  them with a manifest under the literal `/vendor/`.
- Without the shim, `cargo build --release --locked --offline --config
  <tmp>/vendor.toml -p manta-cli` (two-level config path, vendor directory at
  its real path): ``Finished `release` profile [optimized] target(s) in 5m
  07s``, exit 0. So the whole graph builds offline from the vendored copy
  once the config path has a grandparent.

## Decisions

- **D1. The vendor config moves to `/vendor-config/vendor.toml`; the crates
  stay at `/vendor`.** This is the smallest change that gives the config a
  grandparent, and it stays outside `/build` as MAN-604 D3 intended. The
  `sources` stage runs `mkdir /vendor-config && cargo vendor --locked /vendor
  > /vendor-config/vendor.toml`, the `builder` stage copies that file to the
  same path, and its `cargo build` passes it as its only `--config`, so
  `directory = "/vendor"` resolves the same way in both stages.
- **D2. A test guards the path class, not just the string.**
  `dockerfile_vendor_config_path_has_a_grandparent`
  (`crates/manta-cli/tests/docker_image.rs`) asserts that the file `sources`
  writes is the file `builder` copies to the same path and passes as its one
  `--config`, and that the path is absolute with a grandparent. It catches a
  move back to `/` and a half-applied rename. It fails on the MAN-604
  Dockerfile.
- **D3. `ci-full.yml` builds the image natively on every run, in two legs.**
  The `docker-image` job, shown as `docker image (linux/amd64)` on
  `ubuntu-latest` and `docker image (linux/arm64)` on `ubuntu-24.04-arm`,
  builds the repository's Dockerfile with the release workflow's pinned
  `docker/setup-buildx-action` and `docker/build-push-action`, `context: .`,
  `load: true` and `MANTA_GIT_SHA` set to the commit under test. It then runs
  `scripts/check-soapy-release.py --docker-image manta-ci-check:local
  --platform <platform> --expect-git-sha <commit>`, the release workflow's
  image check: entrypoint, `--version` with the commit, help, the SoapySDR
  library and its three modules. It has no registry login, no push, no
  secrets, no `packages:` permission and no build cache
  (`scripts/tests/test_ci_trust_boundary.py` forbids `cache-from` and
  `cache-to`). It is one of `CI_TEST_JOBS`, so the MAN-243 routing `if:` and
  the MAN-340 merge-main step apply to it as to the test jobs. `context: .`
  and the recorded `git rev-parse HEAD` matter on a dispatched run: there the
  merge-main step makes a merge commit, so `github.sha` is not the tree under
  test. `timeout-minutes: 60`; a leg is expected to take 10 to 20 minutes, an
  estimate from the 7 min 45 s native `build-soapy` release build, not a
  measurement.
- **D4. The image job gates releases; it is not a required merge check.** A
  red leg in a commit's newest `ci-full.yml` push run fails `validate-tag`,
  because `scripts/check-release-ci.py` requires every job of that run other
  than the three `test (…)` legs to be `success` or `skipped`, and its message
  names `docker image (<platform>)=failure`.
  `ReleaseCiVerdictTests.test_image_build_failure_is_refused_and_named` pins
  that. Main Alert also opens "main is red: CI". `test-soapy` is the
  precedent. Untrusted and Dependabot PRs see the two legs as native checks
  on the PR head. Trusted PRs run `ci-full.yml` through `workflow_dispatch`,
  so the legs show in the dispatched run, not on the PR head.
- **D5. `linux/arm/v7` stays release-only.** It needs QEMU, and no hosted
  runner is 32-bit Arm. A full arm/v7 build has never completed; its first
  real run is owner step O2.
- **D6. `v0.1.0` stays without an image.** A re-run uses the tag's original
  commit and workflow file (`docs/RUNBOOKS/release.md`, "If the image publish
  fails"), so it would hit the same panic. The next PATCH release is the
  first with an image. This change does not touch decoder output, so `0.1.1`
  is a valid PATCH.
- **D7. `release-publish.yml`, `scripts/check-release-ci.py`,
  `scripts/check-soapy-release.py`, `README.md` and `docker-compose.yml` are
  unchanged.** The cargo fix is enough for the release job's build, and the
  README already documents the image this change makes exist.
- **D8. MAN-604's record gets a one-line "Superseded in part" banner.** This
  record supersedes MAN-604 D3's `/vendor.toml` path only; the rest of
  MAN-604 (native `sources` stage, offline `builder`, no `git` in the
  builder) stands.

## Rejected options

- `$CARGO_HOME/config.toml`: works implicitly, but depends on the base
  image's `CARGO_HOME`, and nothing on the command line shows it.
- Appending to `/build/.cargo/config.toml`: collides with the repository's
  own config, which `COPY . .` brings in.
- A relative `--config` under `/build`: gives up MAN-604 D3.
- A toolchain bump: `root()` is the same from cargo 1.64 to 1.98.0.
- Making the image job a required check: it would change `ubuntu-aggregate`'s
  `length == 3` and the aggregate graph tests, and put Docker Hub and
  crates.io availability on every merge's critical path.
- QEMU legs in CI: the emulated arm64 build took 47 min 28 s; arm64 runs
  natively on `ubuntu-24.04-arm`.
- Relaying the legs onto trusted PR heads: it needs a new Checks-API
  producer, which `PinnedCheckProducerTests` restricts to required checks.

## Owner steps

- **O1 (after merge).** Main's `ci-full.yml` push run for the merge commit
  shows both `docker image (…)` legs green. If one is red, the next tag is
  refused until it is fixed.
- **O2 (after O1).** Run `gh workflow run release-publish.yml --repo
  HagaleTechnologies/manta --ref main -f publish=false` and approve
  `ghcr-test-publish`. `docker-build-dispatch` must pass. This is the first
  complete three-platform build, `linux/arm/v7` under QEMU included; expect
  one to three hours. The arm64 check prints `OK: image commit <12 hex>
  matches --expect-git-sha`.
- **O3 (after O2).** Cut `v0.1.1` per `docs/RUNBOOKS/release.md` and approve
  `ghcr-publish`. `docker buildx imagetools inspect
  ghcr.io/hagaletechnologies/manta:0.1.1` must then list `linux/amd64`,
  `linux/arm64` and `linux/arm/v7`. If the anonymous-pull probe warns, make
  the package public as the runbook's MAN-65 step says: the first push
  creates a private package.

## Verification limits

- No `docker build` ran while this change was written: the containers had no
  Docker daemon. The first real build of this Dockerfile is the PR's own
  `ci-full.yml` run.
- The panic and the fix were reproduced through the `LD_PRELOAD` shim above,
  plus a full release build without the shim at a two-level config path.
- `linux/arm/v7` has never been built from this Dockerfile (O2).
