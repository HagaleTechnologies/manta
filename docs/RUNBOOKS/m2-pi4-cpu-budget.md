# M2 manual acceptance: Raspberry Pi 4 CPU-budget gate

Not part of CI (same reasoning as `benches/cpu_budget.rs`'s module doc:
GitHub-hosted runners aren't Pi4 hardware, and perf assertions on shared CI
are flaky). Run this yourself against real Pi4 hardware before flipping
ROADMAP.md's M2 Pi4 leg from "outstanding" to measured, and before deciding
MAN-30's fate.

## What you need

- A physical Raspberry Pi 4 (any RAM size; this is a CPU, not a memory,
  gate), running Raspberry Pi OS **Bookworm** (2023-10+) or another
  glibc >= 2.35 aarch64 Linux — same baseline the sibling `pancetta`
  repo's aarch64 target assumes (not present in a standalone manta
  checkout — see
  [pancetta's README](https://github.com/HagaleTechnologies/pancetta#readme),
  a public repo, for that baseline's own rationale).
- Nothing else competing for the Pi4's cores during the run (no desktop
  environment doing real work, no other soak/benchmark process).
- A Rust toolchain on the Pi4 itself, **1.98.0 or newer** (this
  workspace's root `Cargo.toml` sets `rust-version = "1.98.0"`; check with
  `rustc --version` before the native build below — a fresh Raspberry Pi
  OS install's distro-packaged `rustc` is commonly older than this and
  will fail partway through an otherwise lengthy build. Install/update via
  [rustup](https://rustup.rs) if so). Cross-compiling and copying a binary
  over works too (same version requirement on the build host), but native
  `cargo test` is simpler and removes a class of "did the cross build
  actually match" doubt.

## Steps

1. `git clone` (or `git pull`) this repo on the Pi4, or `scp`/`rsync` a
   built binary over if you cross-compiled instead — see "Cross-compiling"
   below if the Pi4 itself is too slow to build from source in reasonable
   time (it isn't, in practice; a from-scratch `manta-engine` release build
   takes a few minutes on Pi4, not hours). **Before building natively on
   the Pi4**, install the ALSA dev headers and `pkg-config` — a fresh
   Raspberry Pi OS install has neither, and `manta-engine` pulls in
   `manta-input` → `cpal` → `alsa-sys`, which needs both to build. This
   mirrors the repo's own Linux CI step (`.github/workflows/ci-full.yml`):
   ```
   sudo apt-get update && sudo apt-get install -y libasound2-dev pkg-config
   ```
2. Record throttling/clock state *before* the first run, so a throttled
   or overclocked Pi doesn't get silently misread as a CPU-budget result:
   ```
   vcgencmd get_throttled
   vcgencmd measure_clock arm
   ```
   `get_throttled`'s bitmask: any of bits 0-3 set means it's throttled or
   under-voltage *right now*; bits 16-19 mean it happened at some point
   since boot. `0x0` is the clean baseline you want before you start.
   Record the raw hex value, and whether the board is running stock or
   overclocked config (`/boot/firmware/config.txt`'s `arm_freq`/`over_voltage`,
   if set).
3. `cargo test --release -p manta-engine --test cpu_budget -- --ignored --nocapture`
   **Must be `--release`.** Plain `cargo test` measures dev-profile speed
   (~1.45x slower per this workspace's `opt-level = 1` first-party dev
   profile — see `docs/DECISIONS/2026-07-24-m2-pileup-cpu-budget-pins.md`
   item 5) and will produce a misleadingly pessimistic number.
   Since MAN-528, `cargo test --release` builds the pinned
   `[profile.release]` (fat LTO, one codegen unit), which takes longer and
   peaks at about 1.5 GB in its final link. On a 1 or 2 GB board, use
   "Cross-compiling" below or the override in
   [the MAN-528 record](../DECISIONS/2026-11-10-man528-release-profile.md).
4. Read the printed output:
   ```
   cpu_budget: 300 tracks sustained across most of the run (scene has 300 signals)
   cpu_budget: <N>s wall / 59.98s steady-state audio (60.00s scene minus 0.0s detector warmup) = <ratio>x realtime wall-clock (Mac budget: < 0.5x)
   cpu_budget: <N>s (user+sys) CPU / 59.98s steady-state audio = <ratio>x core-seconds (Pi4 budget: < 1.0x; Mac budget: < 0.5x)
   ```
   Both ratios divide by 59.976s (the 60s scene minus the default nine
   detector hops at 375 hops/s). The 0.024s warmup displays as 0.0s and
   the divisor displays as 59.98s. They do not divide by the full
   60s -- dividing by the full scene duration understates the ratio by
   diluting the steady-state cost with warmup's share of near-free time (a
   bug in earlier versions of this bench, including the 0.360x number on
   record in `docs/DECISIONS/2026-07-24-m2-pileup-cpu-budget-pins.md`).
   Warmup's share was ~13% (2s of 15s) when the scene was still 15s long;
   the scene was later lengthened to 60s specifically to shrink that share
   to ~3.3% (2s of 60s) and empirically confirm the correction itself was
   accurate. That 2s default is historical; the current nine-hop default
   gives the 59.976s denominator in `tests/cpu_budget.rs`. See
   `docs/DECISIONS/2026-09-02-man18-pi4-cpu-budget-gate.md` for the full
   history.
   - **The "tracks sustained" line must read exactly 300** (the test
     asserts `== 300`, not a tolerance band — see
     `docs/DECISIONS/2026-09-02-man18-pi4-cpu-budget-gate.md`'s
     rationale). It counts tracks whose decode events span most of the
     file, not just distinct `track_id`s seen anywhere — a detector that
     promotes fewer tracks at once, or one that churns through more than
     300 short-lived IDs without ever holding close to 300 concurrently,
     both show up as a low
     count here. It's a proxy for "held ~300 tracks concurrently", not an
     exact instantaneous count (`decode_samples`'s public event stream has
     no track-opened/closed events to count that directly — see the
     function's doc comment in `tests/cpu_budget.rs`). A materially lower
     count than 300 means the run below is benchmarking a cheaper workload
     than ROADMAP.md's criterion — don't trust the timing numbers if this
     failed. A short count still prints both ratios before failing the
     workload assertion; those ratios describe the cheaper workload and
     cannot qualify M2.
   - **The `(user+sys) CPU / audio` line — not the wall-clock line — is
     the number to compare against the Pi4 budget (< 1.0x).** ROADMAP.md's
     criterion is a CPU-time budget ("< 1 full core"), and wall-clock only
     equals CPU time when the pipeline is single-core-bound. Measured
     2026-09-02: on Mac it isn't quite — `decode_samples` shows ~1.2x-1.25x
     parallelism (CPU-time ratio noticeably higher than wall-clock), which
     is why the test now asserts *both* ratios against the Mac 0.5x budget,
     not just wall-clock. Whether Pi4's 4 weaker, differently-scheduled
     cores show a similar, larger, or smaller parallelism factor is
     unconfirmed — this is exactly what running this test on real hardware
     answers. If the two ratios diverge noticeably, that divergence *is*
     part of the finding — record both, not just whichever one looks
     better.
   - With all 300 tracks sustained, the test's own `assert!`s check the Mac
     budget (< 0.5x, both ratios) and will `panic` on Pi4 even for a passing
     Pi4 CPU-time result (Pi4's budget is < 1.0x, a different number).
     Judge Pi4 pass/fail from the printed `core-seconds` line yourself
     rather than the test's exit code. (If this becomes a recurring manual
     step, consider adding a Pi4-specific `#[ignore]`d test with its own
     1.0x assertion on the CPU-time ratio instead of overloading this one
     — out of scope for this measurement-only change.)
5. Run it 3+ times back to back — SBC thermal throttling under sustained
   load is a real and common Pi4 failure mode. Re-check `vcgencmd
   get_throttled` and `measure_clock arm` after the last run, not just
   before the first: a Pi already throttled at the start, or throttled
   uniformly across all three runs, produces *flat* ratios and would look
   unthrottled by drift alone — the throttling flags are the direct
   signal, an upward drift across runs is only a secondary corroborating
   one.
   **How the runs decide pass/fail:** record every run's CPU-time ratio,
   not just the best or the last one. The gate is **PASS only if every
   non-throttled full-count run's CPU-time ratio is < 1.0x**. A short-count
   run fails the workload check regardless of its ratio. A single non-throttled
   run at or above 1.0x is a **FAIL**, even if other runs on the same Pi
   came in lower — don't average across runs or report only the most
   favorable one; ROADMAP's criterion is about the pipeline actually
   staying under budget, not about it being possible to catch it under
   budget on a good run. If every run is throttled (per step 2/this
   step's `vcgencmd` checks), the gate is **INCONCLUSIVE**, not a pass —
   fix cooling/config and re-run rather than reporting a throttled number
   either way.
6. Record the result in this file's "Runs" section below: date, Pi4
   revision/RAM size, OS version, stock vs. overclocked config, throttling
   flags before/after, track count, both ratios, pass/fail against the
   1.0x CPU-time bar -- **and which exact code was measured**: `git
   rev-parse HEAD` and `git status --porcelain` (empty output = clean) on
   the checkout you built from, plus `rustc --version`. This result closes
   a performance gate for a specific pipeline implementation; without the
   commit and clean-status recorded, nobody reading it later can tell
   whether it measured the code currently on `main`, an older revision, or
   a local modification.

## Cross-compiling (only if native build is impractical)

Cross-compiling for aarch64 needs a linker and glibc sysroot for that
target, not just Rust's own target libraries — `rustup target add` alone
does not provide either, and this repo has no `.cargo/config.toml`
supplying one (checked 2026-09-02), so a bare `cargo build --target
aarch64-unknown-linux-gnu` will fail at the link step on a non-aarch64
host. Two ways to get a working cross toolchain:

`manta-engine` pulls in `manta-input` → `cpal` → `alsa-sys`, a native
dependency needing ALSA's dev headers for whichever target you're building
— not just a Rust-level cross toolchain. Two ways to get a working setup:

**Option A — `cross` (Docker-based, simplest):**
```
cargo install cross --git https://github.com/cross-rs/cross
cross test --release --target aarch64-unknown-linux-gnu -p manta-engine \
  --test cpu_budget --no-run -- --ignored --nocapture
```
`cross`'s stock `aarch64-unknown-linux-gnu` image bundles the
`aarch64-linux-gnu` toolchain and sysroot, but has not been confirmed here
to include the aarch64 ALSA dev headers `alsa-sys`'s build script needs —
verify this actually links before relying on it (unverified as of
2026-09-02: no Docker available in the environment this runbook was
written in); if it fails on the `alsa-sys` build script, a custom `cross`
image (`Cross.toml` + `RUN apt-get install -y libasound2-dev:arm64`, or
equivalent) or Option B is the fallback. Requires Docker (or Podman) on
the build host.

**Option B — native cross-linker package + explicit Cargo linker config:**

Ubuntu and Debian need different apt setup here. Check which one your host
is *before* running anything below, and run only the matching block. Running
the **Ubuntu** block on a **Debian** host is not the hazard it might look
like: the block's own `case` guard checks `ID` for "ubuntu" before
touching anything, so on a Debian host it declines immediately (prints the
"run the Debian block below instead" message below) and writes nothing --
no `sources.list` edit, no `ubuntu.sources` stanza, no ports source file, no
`dpkg --add-architecture`. There is nothing to roll back in that case. An
`ID_LIKE`-only Ubuntu derivative like Linux Mint or Pop!_OS, which this
block can't safely fix (see the notes below), also declines and writes
nothing, but gets a *different* message: one that explicitly rules out the
Debian block too, since running that block there would enable arm64 against
that derivative's own untouched sources files. The
real hazard runs the other direction: running the **Debian** block on
**Ubuntu**. It is *not* harmless in general: run it before the Ubuntu block
(or by itself), and it is the exact `apt update` exit-100 / `binary-arm64`
404 failure this section exists to avoid, and it leaves arm64 enabled with
the default sources unrestricted, so every subsequent `apt update` on that
host keeps failing until you either run the Ubuntu block, or undo just the
architecture flag with `sudo dpkg --remove-architecture arm64` -- the
Debian block's `apt update` never succeeded, so no arm64 package was ever
actually installed and the removal isn't refused; there is no `.man47.bak`
or ports source file to restore for this case, so the "Sources" step of
"Undoing Option B" below doesn't apply to it. Running the Debian block on Ubuntu *after* the
Ubuntu block has already fixed the sources is harmless -- its commands just
re-run against sources that are already correct.

## Undoing Option B (manual)

This runbook does not automate a rollback: undoing apt changes safely
depends on what else changed on your host since, so review each piece
before touching it. Option B changes exactly three things. Undo them in
this order, because once arm64 is enabled without a valid index
`apt update` fails, and dpkg will not drop an architecture while any
package is still registered for it:

1. **Packages.** `/var/log/apt/history.log` records every apt run (use
   `zgrep` on `history.log.*.gz` if it has rotated). Find the entry whose
   `Commandline:` is the `apt install gcc-aarch64-linux-gnu
   libasound2-dev:arm64 pkg-config` from this runbook. Its `Install:` line
   lists only packages that were *not* installed before that run,
   including native ones such as `pkg-config` and auto-installed
   dependencies. Review that list, then `sudo apt purge` the packages you
   want gone. Do not use `apt autoremove`: it removes every unused
   auto-installed package on the host, including ones that predate this
   runbook.
2. **Sources.** The Ubuntu block backs up a default sources file once, as
   `<file>.man47.bak`, before editing it, and writes
   `/etc/apt/sources.list.d/ubuntu-ports-arm64.sources` (or `.list` on
   older releases). The block keeps a ports file only if it is byte-identical to what
   the block itself writes (an interrupted or completed earlier run), and
   refuses any other; so an identical file may pre-date this run, and its
   presence does not prove this run wrote it. Remove it only
   if you know it was created by this runbook (check its mtime against
   `history.log`, or whether you had a ports source before); a file you
   customised stays. A `<file>.man47.bak` that predates your current run
   is from an earlier run: the block never overwrites it, so it may be
   stale. Compare `diff <file>.man47.bak <file>`: restore the backup only
   if nothing else has edited that file since, otherwise remove just the
   `arm64` token by hand: delete an `Architectures-Remove: arm64` line only
   if `arm64` is its only value, and from a combined line such as
   `Architectures-Remove: i386 arm64` delete only the `arm64` word so the
   existing `i386` exclusion stays; likewise remove the `arm64` from an
   `[arch-=arm64]` prefix, or the whole prefix if that is all it holds. Delete each `.man47.bak` once you are done, so a later
   independent run starts from a fresh backup instead of a stale one.
3. **The architecture.** `dpkg --print-foreign-architectures` shows
   whether arm64 is enabled. Remove it only if you were not using arm64
   before this runbook: `sudo dpkg --remove-architecture arm64` (it
   refuses while any arm64 package remains, which tells you step 1 is not
   finished). Then `sudo apt update` should succeed.

If you expect to cross-build again, leave a *successful* Option B run in
place: apt still has a working ports source backing the arm64 packages.
Rolling back is only for when you want arm64 gone. Skipping step 1 and
step 3 after doing step 2 is the one unsafe combination: it leaves arm64
enabled with no index, and every later `apt update` fails with the same
`binary-arm64/Packages 404` / exit-100 error this section exists to avoid.

**Ubuntu build host** -- Unlike Debian, Ubuntu's default mirrors
(archive.ubuntu.com / security.ubuntu.com) don't carry an arm64 index at
all; arm64 lives on a separate mirror, ports.ubuntu.com. Without this
block, `sudo apt update` FAILS (exit 100, "E: Failed to fetch
.../binary-arm64/Packages 404 Not Found") as soon as arm64 is added, and
never reaches the install/build steps below. Two things are needed: point
apt at ports for arm64, AND tell the existing default sources to stop
being asked for an arm64 index they will never have. That's a subtraction
(`Architectures-Remove: arm64` / `arch-=arm64`), not an enumeration: it
leaves whatever other foreign architectures the host already has enabled
(i386 for Steam, Wine, 32-bit vendor libraries) untouched, instead of
guessing at the full list and silently dropping index coverage for
anything not guessed.
```
if case " $(. /etc/os-release && printf '%s' "$ID") " in
     *" ubuntu "*) true ;;
     *) false ;;
   esac; then
  codename=$(. /etc/os-release && echo "$UBUNTU_CODENAME")
  keyring=/usr/share/keyrings/ubuntu-archive-keyring.gpg
  ports_src=/etc/apt/sources.list.d/ubuntu-ports-arm64.sources
  ports_lst=/etc/apt/sources.list.d/ubuntu-ports-arm64.list
  # The exact text this block writes. It is defined once, up front, so the
  # same strings are both compared against an existing file and written.
  ports_src_want="Types: deb
URIs: http://ports.ubuntu.com/ubuntu-ports
Suites: ${codename} ${codename}-updates ${codename}-security
Components: main
Architectures: arm64
Signed-By: ${keyring}"
  ports_lst_want="deb [arch=arm64 signed-by=${keyring}] http://ports.ubuntu.com/ubuntu-ports ${codename} main
deb [arch=arm64 signed-by=${keyring}] http://ports.ubuntu.com/ubuntu-ports ${codename}-updates main
deb [arch=arm64 signed-by=${keyring}] http://ports.ubuntu.com/ubuntu-ports ${codename}-security main"
  # An existing ports source file is kept only if it is byte-for-byte what
  # this block would write (an interrupted or completed earlier run of this
  # block), so a rerun resumes at apt update/install. Anything else -- a
  # customised, edited, disabled, deb-src or other-architecture file -- is
  # refused rather than guessed at.
  if { [ -e "$ports_src" ] && [ "$(cat -- "$ports_src")" != "$ports_src_want" ]; } \
     || { [ -e "$ports_lst" ] && [ "$(cat -- "$ports_lst")" != "$ports_lst_want" ]; }; then
    echo "ERROR: /etc/apt/sources.list.d/ubuntu-ports-arm64.* exists but is" \
         "not identical to what this block writes. Review it by hand and" \
         "merge in the ports.ubuntu.com arm64 entries you need rather than" \
         "overwriting it (or, to skip this block, run the apt update/install" \
         "step yourself); nothing below has been touched." >&2
    false
  elif [ -z "$codename" ]; then
    echo "ERROR: \$UBUNTU_CODENAME is empty in /etc/os-release on" \
         "this ID=ubuntu host -- refusing to write an arm64 ports" \
         "source with an empty Suites field, which breaks apt" \
         "parsing on every subsequent invocation, not just this one." \
         "Find your release codename by hand (lsb_release -cs) and" \
         "investigate why /etc/os-release is missing it before" \
         "proceeding; nothing below has been touched, including" \
         "dpkg's architecture list -- no dpkg --remove-architecture" \
         "cleanup is needed for this path." >&2
    false
  else
    # Cleared by any failed source edit below, so a half-edited source set
    # never reaches `apt update` (this block is pasted, so there is no
    # `set -e` to stop it). arm64 is enabled in dpkg only AFTER every source
    # edit succeeds, so a failed edit leaves dpkg's architecture list alone
    # and later `apt update` runs are not broken.
    man47_ok=1
    if [ -f /etc/apt/sources.list.d/ubuntu.sources ]; then
      # 24.04 (noble) and later: deb822 stanza format. Architectures-Remove
      # is a per-stanza field, so check and patch each stanza individually
      # -- a file-wide check for the field's mere presence would let one
      # stanza that already excludes some other architecture (e.g. a
      # pre-existing "Architectures-Remove: i386") suppress the fix for
      # every other stanza in the file. Fields are matched per physical
      # line, anchored to line-start, so a commented-out stanza (or a
      # header comment like "## URIs: ...") is never mistaken for a live
      # field; the new field is appended at the end of the stanza rather
      # than spliced in right after URIs:, so a folded multi-line URIs
      # value isn't severed from its continuation lines.
      src=/etc/apt/sources.list.d/ubuntu.sources
      fixed=$(awk -v RS='' -v ORS='\n\n' '
        {
          n = split($0, lines, "\n")
          has_uris = 0; arch_line = 0; has_arm64 = 0
          for (i = 1; i <= n; i++) {
            if (tolower(lines[i]) ~ /^uris:/) has_uris = 1
            if (tolower(lines[i]) ~ /^architectures-remove:/) {
              arch_line = i
              if (tolower(lines[i]) ~ /arm64/) has_arm64 = 1
            }
          }
          if (arch_line && !has_arm64) lines[arch_line] = lines[arch_line] " arm64"
          out = lines[1]
          for (i = 2; i <= n; i++) out = out "\n" lines[i]
          if (!arch_line && has_uris) out = out "\nArchitectures-Remove: arm64"
          print out
        }
      ' "$src")
      if [ -n "$fixed" ] && [ "$fixed" != "$(cat -- "$src")" ]; then
        # Back up first and write only if the backup exists, so a failed
        # copy (e.g. a full disk) never leaves a rewritten file with no
        # restore point.
        if [ -e "$src.man47.bak" ] || sudo cp -- "$src" "$src.man47.bak"; then
          printf '%s\n' "$fixed" | sudo tee -- "$src" >/dev/null || man47_ok=0
        else
          echo "ERROR: could not back up $src; leaving it unchanged." >&2
          man47_ok=0
        fi
      fi
      [ "$man47_ok" = 1 ] && { [ -e "$ports_src" ] \
        || printf '%s\n' "$ports_src_want" | sudo tee "$ports_src" >/dev/null \
        || man47_ok=0; }
    else
      # 22.04 (jammy) and earlier, and in-place upgrades that kept this
      # format: classic one-line format. The substitution itself is
      # already safe to re-run (it only matches a still-unprefixed `deb `
      # line), but `sed -i.man47.bak` is not: it backs up whatever is on
      # disk at that invocation, so a second bare run would overwrite the
      # pristine backup with the already-edited file. Take the backup only
      # once, on the first run:
      if [ -e /etc/apt/sources.list.man47.bak ]; then
        sudo sed -i -E 's|^(deb[[:space:]]+)([a-z0-9+.-]+:)|\1[arch-=arm64] \2|' \
          /etc/apt/sources.list || man47_ok=0
      else
        sudo sed -i.man47.bak -E 's|^(deb[[:space:]]+)([a-z0-9+.-]+:)|\1[arch-=arm64] \2|' \
          /etc/apt/sources.list || man47_ok=0
      fi
      [ "$man47_ok" = 1 ] && { [ -e "$ports_lst" ] \
        || printf '%s\n' "$ports_lst_want" | sudo tee "$ports_lst" >/dev/null \
        || man47_ok=0; }
    fi
    if [ "$man47_ok" = 1 ]; then
      sudo dpkg --add-architecture arm64 && \
        sudo apt update && \
        sudo apt install gcc-aarch64-linux-gnu libasound2-dev:arm64 pkg-config
    else
      echo "ERROR: a source edit above failed; arm64 was not enabled and apt" \
           "update/install were skipped so a half-edited source set is not" \
           "used. Fix the error and rerun." >&2
      false
    fi
  fi
else
  if case " $(. /etc/os-release && printf '%s' "$ID_LIKE") " in
       *" ubuntu "*) true ;;
       *) false ;;
     esac; then
    echo "This is the Ubuntu-only block (checks ID=ubuntu only). Your" \
         "host sets ID_LIKE to something containing ubuntu instead" \
         "(Linux Mint, Pop!_OS) and is declined here on purpose: those" \
         "distros keep their Ubuntu archive entries in their own" \
         "separate sources files this block doesn't edit, and the" \
         "Debian block below isn't safe for them either -- it would" \
         "enable arm64 against those same unrestricted files. See" \
         "\"This block only runs at all on...\" in the notes below for" \
         "the by-hand fix for your distro's own sources file." >&2
  else
    echo "This is the Ubuntu-only block (checks ID=ubuntu only) --" \
         "run the Debian block below instead." >&2
  fi
fi
```

**Debian build host** -- Debian's mirrors serve every release architecture,
including arm64, from the same tree, so this is all it needs. Skip the
Ubuntu block above entirely -- on Debian it is simply unneeded, not harmful:
its `ID` guard declines immediately and writes nothing there (see the intro
above the Ubuntu block). That guard is a backstop against running the wrong
block, not a substitute for reading which one applies to your host -- the
real hazard runs the other direction, running the **Debian** block below on
**Ubuntu**, which is exactly what the intro above warns against:
```
sudo dpkg --add-architecture arm64
sudo apt update && \
  sudo apt install gcc-aarch64-linux-gnu libasound2-dev:arm64 pkg-config
```

Either host, once packages are installed:
```
# Rust's own target standard library -- gcc-aarch64-linux-gnu above gives
# a linker, not this; skipping it fails before linking with a missing-
# target/`core` error:
rustup target add aarch64-unknown-linux-gnu

# Either set this for one invocation. PKG_CONFIG_ALLOW_CROSS=1 alone only
# permits a cross query -- it does NOT point pkg-config at the arm64
# .pc files; PKG_CONFIG_LIBDIR overrides its search path to Debian's
# multiarch arm64 location (empty PKG_CONFIG_PATH so the host's own
# x86_64 paths aren't also searched and matched by mistake):
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
  PKG_CONFIG_ALLOW_CROSS=1 \
  PKG_CONFIG_PATH= \
  PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig \
  cargo test --release --target aarch64-unknown-linux-gnu -p manta-engine \
  --test cpu_budget --no-run -- --ignored --nocapture

# ...or add the linker line to .cargo/config.toml (not committed to this
# repo — local only, since the fleet's other build hosts aren't all
# cross-compiling for Pi4):
#   [target.aarch64-unknown-linux-gnu]
#   linker = "aarch64-linux-gnu-gcc"
```

Notes on the Ubuntu block above (verified 2026-09-06 against the live Ubuntu
mirrors from an x86_64 host, apt 3.0.3, using isolated apt roots rather than a
mutated host):

- Only `main` is listed for ports: `libasound2-dev` arm64 is in `main` on
  focal/jammy/noble and is *absent* from `universe` on all three, so the
  other components add index-fetch time and nothing else. Add them if some
  other arm64 `-dev` package you need turns out to live outside `main`.
- The branch keys on whether `/etc/apt/sources.list.d/ubuntu.sources` exists,
  not on the release number, so a 22.04-to-24.04 in-place upgrade that kept
  the classic format is still handled correctly.
- Both branches use a block-specific `.man47.bak` suffix rather than the
  generic `.bak`, precisely so that the rollback instructions above can
  never restore a stale backup some other tool left behind -- a file named
  `<original>.man47.bak` was, unambiguously, written by this block. Both
  branches are content-idempotent on their own (the deb822 branch's `awk`
  checks each stanza for an existing `arm64` exclusion before adding one;
  the classic branch's `sed` only matches a still-unprefixed `deb ` line),
  but *writing the file back* is not: the deb822 branch's `cp` + `tee` and
  the classic branch's `sed -i.man47.bak` both take a fresh backup from
  whatever is on disk *at that invocation* -- if that ran on every
  invocation instead of only the first, a second run would overwrite the
  pristine `.man47.bak` with already-edited content. Both branches above
  take the `.man47.bak` copy only when `<original>.man47.bak` doesn't
  already exist, and skip the backup (plain `tee` / plain `sed -i`)
  otherwise -- so the *first* run's backup (the one that actually reflects
  pre-block state) survives regardless of how many times the block runs
  after that. A second-or-later run therefore makes no additional backup
  of its own; that's intentional, since the first run's `.man47.bak` is
  the only one rollback should ever restore.
- This block does not exhaustively remove arm64 from every apt source --
  it covers the *default* sources file (`/etc/apt/sources.list` or
  `sources.list.d/ubuntu.sources`) in its common stock shape. Any `deb`
  source line that isn't carrying `arch-=arm64` (classic) or
  `Architectures-Remove: arm64` (deb822) after this block runs will still
  be asked for an arm64 index and can reproduce the same
  `binary-arm64/Packages 404` / exit-100 failure this block exists to
  avoid. Known gaps: a PPA or other third-party `.list`/`.sources` file
  under `/etc/apt/sources.list.d/` (e.g. Docker's own apt repo) needs the
  same exclusion applied to it separately; a host with *both* a populated
  `ubuntu.sources` and a populated `/etc/apt/sources.list` (possible after
  an in-place release upgrade) only gets one of the two restricted, since
  the branch above is either/or; and a `deb` line in the default file that
  already carries inline options (`deb [signed-by=...] https://...`) isn't
  matched by the classic branch's substitution, which expects a bare `deb`
  followed directly by a URI scheme.
- The deb822 branch checks each stanza for an existing `arm64` exclusion
  individually (`awk`'s paragraph mode, splitting on blank lines), rather
  than grepping the whole file for the field's mere presence. A file-wide
  `grep -q '^Architectures-Remove:'` guard would let one stanza that
  already excludes some *other* architecture (e.g. a pre-existing
  `Architectures-Remove: i386` on the `archive.ubuntu.com` stanza)
  silently suppress the fix for every other stanza in the file, leaving
  (for example) the `security.ubuntu.com` stanza unrestricted and still
  404ing on `binary-arm64`. Verified 2026-09-06 against a synthetic
  two-stanza `ubuntu.sources` with `Architectures-Remove: i386`
  pre-existing on the first stanza only: the awk pass appends `arm64` to
  that stanza's existing field and inserts a fresh
  `Architectures-Remove: arm64` line into the second, untouched stanza;
  re-running it against its own output changes nothing (idempotent).
  Within a stanza, `URIs:` and `Architectures-Remove:` are matched per
  physical line, anchored to line-start (`^URIs:`, not a bare `/URIs:/`
  substring search) -- a commented-out stanza, or a header comment like
  Ubuntu 24.04's own `## URIs: A URL to the repository...`, is never
  mistaken for a live field, and a `# Architectures-Remove: arm64` left
  commented out in one stanza can't short-circuit the fix for another.
  The new field is appended at the end of the stanza rather than spliced
  in immediately after `URIs:`, so a folded multi-line `URIs:` value
  (continuation lines with leading whitespace, e.g. two mirrors on
  separate lines) isn't severed from its own continuation -- deb822 field
  order within a stanza doesn't matter, so end-of-stanza placement is
  exactly as effective as inserting after `URIs:` and has none of that
  approach's failure modes. Verified 2026-09-06, with isolated apt roots
  against the live Ubuntu mirrors: a stock-shaped `ubuntu.sources` with a
  commented-out backports stanza no longer trips `apt update`'s
  `E: Malformed stanza ... / E: The list of sources could not be read.`;
  the real Ubuntu 24.04 header comment block no longer risks a
  misplaced field; and a synthetic stanza with `URIs:` folded across two
  physical lines keeps both mirrors in `apt-get update --print-uris`
  after the rewrite, where the previous version silently dropped the
  second one.
- This block only runs at all on a host whose `/etc/os-release` sets
  `ID=ubuntu` -- deliberately not on an `ID_LIKE`-only Ubuntu derivative.
  Linux Mint and Pop!_OS both set `ID_LIKE` to something containing
  `ubuntu` but keep their own Ubuntu archive entries in their own separate
  sources files (`/etc/apt/sources.list.d/official-package-repositories.list`
  on Mint, `/etc/apt/sources.list.d/system.sources` on Pop!_OS) -- neither
  is a file this block edits, so admitting those hosts here would enable
  arm64 and restrict the *wrong* file, leaving `apt update` permanently
  exit-100 with nothing in this block's own output to say why. The
  Debian block below isn't a safe fallback for them either -- it would
  run the same unrestricted `dpkg --add-architecture arm64` against
  those same untouched Ubuntu-derived files. So the decline branch
  checks `ID_LIKE` for `ubuntu` and, when it matches, does *not* point
  at the Debian block: it tells you to add `arch-=arm64` (classic) or
  `Architectures-Remove: arm64` (deb822) to the affected line(s) in
  *your distro's own* sources file by hand, **and** add a ports source
  stanza pointing at `ports.ubuntu.com/ubuntu-ports` for arm64 -- the same
  two-part fix as the Ubuntu block above. The exclusion alone only gets you
  a clean `apt update`; without the ports stanza too, `apt install
  libasound2-dev:arm64` still fails with `E: Unable to locate package`.
  Only a host where `ID_LIKE` doesn't contain `ubuntu` -- genuine Debian, or
  anything else -- gets pointed at the Debian block.
- `apt install`'s package list is resolved as one transaction: when
  `libasound2-dev:arm64` has no candidate, apt aborts and installs
  *nothing* -- not even `gcc-aarch64-linux-gnu`, an amd64 package from the
  host's own archive (`main`) that would otherwise have resolved fine on
  its own. So this failure is loud (`E: Unable to locate package
  libasound2-dev:arm64`, exit 100), not one that hides itself -- but the
  toolchain is genuinely absent afterwards, so re-running the `apt install`
  once the arm64 source is fixed is required, not optional cleanup.
- Unverified as of 2026-09-06: a full `apt install` + `cargo test --target
  aarch64-unknown-linux-gnu` run on a stock Ubuntu desktop/server host. What
  *was* verified is that apt resolves `libasound2-dev:arm64` to a real
  ports candidate in both sources formats and that `apt update` exits 0
  afterwards; the link step itself carries the same "verify before relying
  on it" status as Option A above.

Either way, `--no-run` only *builds* the test binary — it does not embed
`--ignored --nocapture` into it (those are libtest flags interpreted at
*run* time, not compile time, and `--no-run` skips the run entirely). Copy
the resulting binary over and invoke it directly with those same flags on
the Pi4 itself, or the `#[ignore]`d test silently no-ops:

```
scp target/aarch64-unknown-linux-gnu/release/deps/cpu_budget-<hash> pi4:~/cpu_budget
ssh pi4 './cpu_budget --ignored --nocapture'
```

Nothing in `manta-engine`'s own `Cargo.toml` pulls in SoapySDR or another
native SDR library beyond `manta-input`'s ALSA dependency above (checked
2026-09-02) — this bench only needs `manta-testkit`'s synthetic scene
generator, no additional hardware-specific features to disable.

## Release-profile A/B (MAN-528)

`[profile.release]` in the root `Cargo.toml` was chosen by
`scripts/release-profile-ab.py` on x86_64 only
([the MAN-528 record](../DECISIONS/2026-11-10-man528-release-profile.md)). The same script
re-measures it here. It renders this harness's own scene through the
`write_cpu_budget_scene` test, builds each of the eight variants (`base`,
`thin`, `fat`, `cu1`, `thin_cu1`, `fat_cu1`, `abort`, `fat_cu1_abort`) from
clean into `--out`, times `manta decode <scene> --json` single-threaded
(and multi-threaded with `all`), and prints the tables and the `ineligible:`
and `verdict:` lines. Eight clean release builds take hours on a Pi 4, and
the fat-LTO links need about 1.5 GB, so use a 4 GB or larger board.

On the Pi 4, record throttling and clock state before and after, as step 2
does (the script also records `vcgencmd` when it is on `PATH`):

```
vcgencmd get_throttled; vcgencmd measure_clock arm
python3 scripts/release-profile-ab.py --out ~/ab --threads 1,all --cpu 3 --reps 7
vcgencmd get_throttled; vcgencmd measure_clock arm
```

On an M-series Mac, drop `--cpu` (macOS has no `taskset`):

```
python3 scripts/release-profile-ab.py --out /tmp/ab --threads 1,all --reps 7
```

Append the run below either way. If the verdict differs from the pinned
profile, write a new decision record that supersedes the MAN-528 record and
re-pin `Cargo.toml` in the same PR.

## Runs

(append entries here as you run this on real Pi4 hardware)

- 2026-09-02 — not run. No Raspberry Pi 4 (or any other Linux/aarch64 SBC)
  was reachable from the environment this MAN-18 session ran in; the only
  aarch64 machines reachable were Apple Silicon Macs (M-series), which are
  the *other* leg of this gate, not a Pi4 substitute. **That other leg's
  own pass/fail status is unresolved too** — a warmup-dilution bug found
  on this same PR invalidates the Mac numbers recorded before 2026-09-02
  (including the 0.360x on record since 2026-07-24); a clean rerun of the
  now-fixed test on a quiet, uncontended machine is needed before either
  leg of this M2 criterion can be called settled. See
  `docs/DECISIONS/2026-09-02-man18-pi4-cpu-budget-gate.md` for the full
  history, a cross-architecture Pi4 *estimate* (not a measurement), and
  why neither should be treated as satisfying this gate.
