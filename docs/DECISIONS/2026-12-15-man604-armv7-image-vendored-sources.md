# 2026-12-15 — MAN-604: the linux/arm/v7 image builds from vendored sources

> **Superseded in part (MAN-767, 2026-12-25).** The vendor config moved from `/vendor.toml` to `/vendor-config/vendor.toml`: cargo panics on a `--config` file with no grandparent directory, so no image built from this change until MAN-767. See [MAN-767](2026-12-25-man767-image-build-in-ci.md).

## Context

Release-publish dry run 49288692681 (2026-12-14) failed in
`docker-build-dispatch`. Cargo in the Docker build reported `revspec
'f8a4d16df7e5776a0756943c05712038774e6c70' not found` for coppa-dsp. All
five binary release legs built. MAN-604 read this as an unreachable pin: it
said `f8a4d16d` was only on coppa side branches and proposed moving the pin
to coppa main or tagging the commit.

The evidence says otherwise:

- The pin is on coppa main. In a fresh bare clone, `git merge-base
  --is-ancestor f8a4d16d… main` exits 0. The commit is the squash merge of
  coppa PR #40 (2026-07-15), at position 280 of 404 in `git rev-list
  --first-parent main`. Coppa has no tags.
- The pin predates MAN-526. Dispatch run 37330523145 (2026-10-05) compiled
  `coppa-dsp … ?rev=f8a4d16d…` for `linux/amd64` and `linux/arm64` and
  succeeded (job 111834930865).
- Only `linux/arm/v7` failed. In run 49288692681, job 151664483447, the
  amd64 and arm64 builds fetched and compiled coppa at the pin. The arm/v7
  leg logged `* [new ref] f8a4d16d… -> refs/commit/f8a4d16d…` and then
  `revspec 'f8a4d16d…' not found; class=Reference (4)`. In the same leg,
  rustup warned `Value too large for defined data type (os error 75)`
  (EOVERFLOW).
- `linux/arm/v7` was added by MAN-81 (#257, 2026-10-12). Run 49288692681 was
  the first image build with it, so this leg had never built before.

## Mechanism

The arm/v7 leg runs the builder stage under 32-bit user-mode QEMU. Cargo's
`git-fetch-with-cli` setting (`.cargo/config.toml`) makes the system `git`
do the fetch, and that fetch succeeds: native `git cat-file -t f8a4d16d` on
the cargo database afterwards prints `commit`. Cargo then resolves the rev
with its own libgit2, which lists `objects/pack/` to find the pack index.

Under `qemu-arm-static -strace`, libgit2 opens `objects/pack/`, makes one
`getdents64` call that returns 264 bytes, and closes the directory without
opening any `.idx`. Other directory reads in the same process make the
normal second `getdents64` call, which returns 0. On a 32-bit glibc, the non-LFS
`readdir` libgit2 uses returns NULL with EOVERFLOW when the 64-bit host
kernel hands back a 64-bit directory offset, and libgit2 treats that as the
end of the directory. The pack is never seen, so the rev looks missing.
This is rust-lang/cargo#8719. It depends on the host filesystem, which is
why a cargo home on tmpfs gets further (see Rejected options).

MAN-81's record (`2026-10-11-man81-docker-config-mount-and-healthcheck.md`,
item 7) said `git-fetch-with-cli` avoids this. It does not: that setting
covers only the fetch, and resolving the rev afterwards still uses libgit2.
This record supersedes that sentence of MAN-81 item 7.

## Decision

- **D1. Keep the pin.** All three coppa crates stay at
  `f8a4d16df7e5776a0756943c05712038774e6c70`; `Cargo.lock` is unchanged.
  There is no coppa change and no dispensa coordination. The ticket's fix
  options (move the pin, tag the commit) answer a reachability problem that
  does not exist. Current coppa main differs from the pin by 4,859 inserted
  lines across the three crates; moving the pin is a separate behaviour
  change that would also need the fading vectors regenerated (AGENTS.md).
- **D2. Vendor natively, build offline.** A new `sources` stage, `FROM
  --platform=$BUILDPLATFORM`, runs `cargo vendor --locked` on the build
  host's own architecture. Each per-platform `builder` copies the vendored
  sources and runs `cargo build --release --locked --offline --config
  /vendor.toml`. No libgit2 runs under emulation, on any filesystem. The
  builder compiles the same `Cargo.lock` packages, so the binary keeps the
  same pin. BuildKit runs the `sources` stage once for all three platforms,
  and `cargo vendor` copies every platform's dependencies.
- **D3. Paths outside `/build`.** The vendored crates go to `/vendor` and the
  config `cargo vendor` prints goes to `/vendor.toml`. The builder's `COPY .
  .` cannot collide with them, and the absolute `directory = "/vendor"`
  resolves the same way in both stages. The builder takes a `COPY
  --from=sources` rather than a read-only bind mount, because some build
  scripts write next to their sources.
- **D4. `git` moves to `sources`.** The `git` package and its MAN-48 comment
  move from `builder` to `sources`, the one stage that fetches. With
  `git-fetch-with-cli` set, a builder with no `git` fails loudly if anything
  there ever tries to fetch. `crates/manta-cli/build.rs` already reports
  `unknown` when it cannot run `git`, and `.dockerignore` keeps `.git` out of
  the context anyway; `MANTA_GIT_SHA` still names the commit (MAN-537).
- **D5. Local image builds need BuildKit.** `$BUILDPLATFORM` is defined only
  under BuildKit. `docker build` uses BuildKit by default since Docker Engine
  23.0. On an older engine, such as Debian bookworm's `docker.io` 20.10,
  `DOCKER_BUILDKIT=1 docker build -t manta:local .` works; without it the
  build stops at the first `FROM`, because an empty `--platform=` does not
  parse. `packaging/README.md` says so. Every fix that keeps QEMU out of
  dependency resolution needs `$BUILDPLATFORM`, MAN-81's cross-compiling
  fallback included.
- **D6. Old records stay as written.** This record supersedes MAN-81 item
  7's statement that `git-fetch-with-cli` avoids the EOVERFLOW.

`crates/manta-cli/tests/docker_image.rs`
`dockerfile_resolves_sources_natively_and_builds_offline` keeps D2 to D4:
`sources` runs on `$BUILDPLATFORM`, installs `git` and vendors to
`/vendor`; `builder` installs no `git`, copies `/vendor` and `/vendor.toml`
from `sources`, and runs one `cargo build` with `--locked`, `--offline` and
`--config /vendor.toml`; neither `builder` nor the runtime stage has a
`--platform` flag. `dockerfile_base_images_are_pinned_by_tag_and_digest` now
expects three `FROM`s and the same pinned image for `sources` and `builder`.

## Rejected options

- **Move the pin to current coppa main, or tag `f8a4d16d` in coppa.** The pin
  is already on coppa main, so neither fixes anything. Moving it changes
  behaviour (D1).
- **Cargo home on tmpfs** (`/dev/shm`). Coppa resolved and the fetch moved
  on to pancetta, then failed because `/dev/shm` is 64 MB in the test
  container. This shows the failure depends on the filesystem. Rejected: it
  relies on filesystem internals, and it needs `RUN --mount`, which is
  BuildKit-only anyway.
- **Loose objects** (`fetch.unpackLimit` set very high). Still failed, with
  `object not found - no match for id prefix (f8a4d16)`, because the prefix
  lookup also lists directories.
- **A cross-compiling builder.** MAN-81's named fallback. It would also
  shorten the 50-minute image job, but it changes how all three binaries
  link against ALSA and SoapySDR. A possible follow-up, not this fix.

## Evidence

AC1, the pin is on coppa main (2026-12-15):

```text
$ git clone -q --bare https://github.com/HagaleTechnologies/coppa.git /tmp/coppa.git
$ git --git-dir=/tmp/coppa.git merge-base --is-ancestor f8a4d16df7e5776a0756943c05712038774e6c70 main; echo $?
0
$ git --git-dir=/tmp/coppa.git rev-parse main
96b879714ce03ac919c889715b402280ff801e00
$ git --git-dir=/tmp/coppa.git log -1 --format='%H %cs %s' f8a4d16df7e5776a0756943c05712038774e6c70
f8a4d16df7e5776a0756943c05712038774e6c70 2026-07-15 wiki: refresh for Phases 2-4 (NR BG2, estimation, system layer, field readiness) (#40)
$ git --git-dir=/tmp/coppa.git rev-list --first-parent main | grep -n f8a4d16d
280:f8a4d16df7e5776a0756943c05712038774e6c70
$ git --git-dir=/tmp/coppa.git tag | wc -l
0
$ git diff origin/main -- Cargo.lock | wc -c
0
```

AC4, the failure and the fix without Docker or root (2026-12-15). Debian
bookworm's `qemu-user-static` 7.2 (`qemu-arm version 7.2.22`), armhf
`libc6` 2.36 and `libgcc-s1` 12.2 were unpacked with `dpkg-deb -x`. The
official `cargo-1.98.0-armv7-unknown-linux-gnueabihf.tar.gz` matched the
channel manifest's sha256 `31ce71bd…5727d`. `RUSTC` pointed at the native
1.98.0 `rustc`. The tree was a copy of the checkout's tracked files.

```text
$ CARGO_HOME=<cold> qemu-arm-static -L armroot <armv7 cargo> fetch --locked
Caused by:
  failed to load source for dependency `coppa-dsp`
Caused by:
  unable to update https://github.com/HagaleTechnologies/coppa.git?rev=f8a4d16df7e5776a0756943c05712038774e6c70#f8a4d16d
Caused by:
  revspec 'f8a4d16df7e5776a0756943c05712038774e6c70' not found; class=Reference (4); code=NotFound (-3)
exit 101
$ git --git-dir=<cold>/git/db/coppa-*/ cat-file -t f8a4d16df7e5776a0756943c05712038774e6c70
commit

$ cargo vendor --locked <dir>/vendor > vendor.toml          # native
exit 0   (589M; vendor/coppa-audio, coppa-channel, coppa-dsp)
$ CARGO_HOME=<empty> qemu-arm-static -L armroot <armv7 cargo> metadata --offline --locked --format-version 1 --config vendor.toml
exit 0   (277 packages; coppa IDs still git+https://github.com/HagaleTechnologies/coppa.git?rev=f8a4d16d…)
$ CARGO_HOME=<empty> qemu-arm-static -L armroot <armv7 cargo> check -p manta-dsp --offline --locked --config vendor.toml
    Checking coppa-dsp v0.1.0 (https://github.com/HagaleTechnologies/coppa.git?rev=f8a4d16df7e5776a0756943c05712038774e6c70#f8a4d16d)
    Finished `dev` profile [optimized + debuginfo] target(s) in 7.07s
exit 0   (no git/ directory created in the empty cargo home)
```

The same failing fetch under `qemu-arm-static -strace`, after git printed
`* [new ref] f8a4d16d… -> refs/commit/f8a4d16d…`:

```text
openat(AT_FDCWD,".../git/db/coppa-…/objects/pack/",O_RDONLY|O_DIRECTORY|O_LARGEFILE|O_NONBLOCK|O_CLOEXEC) = 7
statx(7,"",AT_EMPTY_PATH|AT_NO_AUTOMOUNT,STATX_BASIC_STATS,…) = 0
getdents64(7,…,32768) = 264
close(7) = 0
```

The directory held `pack-47641a6d….idx`, `.pack` and `.rev`; no `.idx` was
opened before cargo wrote the `revspec … not found` error.

Recipe, for a re-run:

1. From `https://deb.debian.org/debian/dists/bookworm/main/binary-{amd64,armhf}/Packages.xz`,
   take the `Filename:` of `qemu-user-static` (amd64) and of `libc6` and
   `libgcc-s1` (armhf). Download them and run `dpkg-deb -x` for each into
   `qemu/` and `armroot/`.
2. Fetch `cargo-1.98.0-armv7-unknown-linux-gnueabihf.tar.gz`, using the URL
   and sha256 from `https://static.rust-lang.org/dist/channel-rust-1.98.0.toml`,
   and untar it.
3. In a copy of the tree without `target/` and `.git/`, set
   `RUSTC=$(rustup which rustc)` and a cold `CARGO_HOME`, then run
   `qemu/usr/bin/qemu-arm-static -L armroot <cargo> fetch --locked`.
4. Run native `cargo vendor --locked <dir>/vendor > vendor.toml`. With an
   empty `CARGO_HOME`, run the emulated cargo `metadata --offline --locked
   --config vendor.toml` and `check -p manta-dsp --offline --locked --config
   vendor.toml`.

Not run here: a full arm/v7 image build under QEMU, because the test
container has no Docker. A native release build of `manta-cli` peaked at
1,452 MiB in its largest process, inside a 32-bit address space, and
aws-lc-sys 0.48.0 (MAN-599) builds for 32-bit ARM Linux with its `cc`
builder. The owner proves the image with a `release-publish` dispatch with
`publish=false` on this branch (ticket scenario 2): `docker-build-dispatch`,
all five `build` legs, `build-soapy` and `build-soapy-arm64` must pass.
