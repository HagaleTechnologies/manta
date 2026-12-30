#!/usr/bin/env bash
# MAN-761: the profile-guided (PGO) build of the default-feature Linux arm64 release binary.
#
# Usage: bash scripts/build-arm64-pgo.sh --baseline PATH --scratch DIR --output PATH
#
#   --baseline  the cross-built pinned-profile binary (MAN-528), read only. It is the parity
#               reference and the glibc floor the candidate must not raise.
#   --scratch   a fresh directory (absent or empty) for the scene, the target directories, the
#               raw and merged profiles, the instrumented binary and the logs.
#   --output    the packaging input (target/aarch64-unknown-linux-gnu/release/manta). Replaced
#               atomically, and only after every check below passes; untouched on any failure.
#
# Steps: render the deterministic 300-signal cpu_budget scene natively; cross-build an
# instrumented arm64 binary; run it on the scene under QEMU in an arm64 Debian bookworm
# container; merge the raw profile with the pinned toolchain's llvm-profdata; cross-build again
# with the merged profile; check the ELF machine and glibc floor; check decode parity against the
# baseline with crates/manta-cli/tests/decode_fingerprints.rs (both binaries run in the same
# arm64 container); then hand the candidate to packaging.
#
# The profile is regenerated on every run, never checked in: a profile goes stale silently when
# the code moves, and it must come from the same compiler as the build that reads it. The
# instrumented build's own build scripts also write .profraw files into the raw directory, so the
# directory is emptied after that build and only the training decode's profiles are merged.
# The training is CW-only: the `ftx` feature's decoder is not built or exercised here.
# See docs/DECISIONS/2026-11-10-man528-release-profile.md (MAN-761) and docs/RUNBOOKS/release.md.
#
# Command overrides (for tests and odd hosts): CARGO, CROSS, DOCKER, RUSTC, READELF,
# LLVM_PROFDATA (default: the pinned toolchain's llvm-tools copy), PGO_TRAINING_IMAGE.
# Tests: python3 -m unittest scripts.tests.test_release_profile_ab -v (Arm64PgoBuildTests).
set -euo pipefail

TARGET=aarch64-unknown-linux-gnu
CARGO=${CARGO:-cargo}
CROSS=${CROSS:-cross}
DOCKER=${DOCKER:-docker}
RUSTC=${RUSTC:-rustc}
READELF=${READELF:-readelf}
PGO_TRAINING_IMAGE=${PGO_TRAINING_IMAGE:-debian:bookworm}

die() {
  echo "error: $*" >&2
  exit 1
}

usage() {
  echo "usage: $0 --baseline PATH --scratch DIR --output PATH" >&2
  exit 2
}

baseline=
scratch=
output=
while [ $# -gt 0 ]; do
  case "$1" in
    --baseline) [ $# -ge 2 ] || usage; baseline=$2; shift 2 ;;
    --scratch) [ $# -ge 2 ] || usage; scratch=$2; shift 2 ;;
    --output) [ $# -ge 2 ] || usage; output=$2; shift 2 ;;
    *) usage ;;
  esac
done
if [ -z "$baseline" ] || [ -z "$scratch" ] || [ -z "$output" ]; then usage; fi

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT"

abspath() {
  case "$1" in
    /*) printf '%s\n' "$1" ;;
    *) printf '%s/%s\n' "$PWD" "$1" ;;
  esac
}
baseline=$(abspath "$baseline")
scratch=$(abspath "$scratch")
output=$(abspath "$output")

[ -s "$baseline" ] || die "baseline binary $baseline is missing or empty"
[ -f "$output" ] || die "packaging input $output does not exist"
if [ -e "$scratch" ]; then
  [ -d "$scratch" ] || die "scratch $scratch exists and is not a directory"
  [ -z "$(ls -A "$scratch")" ] || die "scratch $scratch is not empty; give a fresh directory"
fi
mkdir -p "$scratch"/{scene,native-target,cross-target,bin,logs,tmp}

if [ -z "${LLVM_PROFDATA:-}" ]; then
  host=$("$RUSTC" -vV | sed -n 's/^host: //p')
  LLVM_PROFDATA="$("$RUSTC" --print sysroot)/lib/rustlib/$host/bin/llvm-profdata"
fi
command -v "$LLVM_PROFDATA" >/dev/null 2>&1 \
  || die "llvm-profdata not found at $LLVM_PROFDATA; run: rustup component add llvm-tools"

pgo_dir=$scratch/cross-target/pgo
raw=$pgo_dir/raw
merged=$pgo_dir/merged.profdata
built=$scratch/cross-target/$TARGET/release/manta
uid_gid="$(id -u):$(id -g)"
container=manta-pgo-$$
container_up=

cleanup() {
  if [ -n "$container_up" ]; then
    # Best effort: a failed removal is reported, not discarded, and leaves the script's own exit
    # status as it was while stderr is writable. If even the warning cannot be written, errexit
    # makes the script exit non-zero, which fails the release job: it fails closed.
    "$DOCKER" rm -f "$container" >/dev/null 2>&1 \
      || echo "warning: could not remove the arm64 container $container" >&2
  fi
}
trap cleanup EXIT

now() { date +%s; }
t_start=$(now)

# 1. The training input: the MAN-49 cpu_budget scene, rendered natively (it is deterministic).
echo "== rendering the cpu_budget training scene"
t=$(now)
env MANTA_CPU_BUDGET_SCENE_DIR="$scratch/scene" CARGO_TARGET_DIR="$scratch/native-target" \
  "$CARGO" test --release --locked -p manta-engine --test cpu_budget \
  write_cpu_budget_scene -- --ignored --exact --nocapture \
  || die "rendering the cpu_budget scene failed"
scene=$scratch/scene/cpu_budget.wav
[ -s "$scene" ] || die "the scene render wrote no $scene"
t_scene=$(($(now) - t))

# 2. The instrumented arm64 build. cross mounts CARGO_TARGET_DIR at /target; the passthrough
#    setting makes it forward RUSTFLAGS into its container. Both are scoped to this one command.
#    Instrumentation keeps every function alive, including alsa-crate wrappers that the pinned
#    build drops as dead code. Three of them call ALSA functions newer than the libasound in
#    cross 0.2.5's Ubuntu 16.04 image (snd_config_unref, snd_config_update_ref,
#    snd_seq_client_info_get_card), so a strict link of this binary fails there. This build alone
#    links with --warn-unresolved-symbols, which leaves such calls unresolved instead of failing.
#    The pinned build proves no live path reaches them; a call to one would crash the training
#    decode, which fails this helper. The profile-use build in step 6, the candidate, keeps the
#    strict link.
echo "== instrumented build"
t=$(now)
env CARGO_TARGET_DIR="$scratch/cross-target" CROSS_BUILD_ENV_PASSTHROUGH=RUSTFLAGS \
  RUSTFLAGS="-Cprofile-generate=/target/pgo/raw -Clink-arg=-Wl,--warn-unresolved-symbols" \
  "$CROSS" build --release --locked -p manta-cli --target "$TARGET" \
  || die "the instrumented build failed"
[ -s "$built" ] || die "the instrumented build wrote no $built"
cp "$built" "$scratch/bin/manta-instrumented"
chmod +x "$scratch/bin/manta-instrumented"
# Build scripts ran instrumented too and left their own profiles here; drop them.
rm -rf "$raw"
mkdir -p "$raw"
t_instrumented=$(($(now) - t))

# 3. One arm64 container (QEMU on an x86_64 runner) for training and parity.
echo "== starting the arm64 training container ($PGO_TRAINING_IMAGE)"
"$DOCKER" run -d --rm --platform linux/arm64 --name "$container" \
  -v "$scratch:$scratch" "$PGO_TRAINING_IMAGE" sleep infinity >/dev/null \
  || die "could not start the arm64 container"
container_up=1
"$DOCKER" exec "$container" sh -c \
  'apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends libasound2' \
  >"$scratch/logs/container-setup.log" 2>&1 \
  || die "installing libasound2 in the arm64 container failed; see $scratch/logs/container-setup.log"

# 4. Training: one single-thread decode of the scene.
echo "== training decode"
t=$(now)
"$DOCKER" exec --user "$uid_gid" -e RAYON_NUM_THREADS=1 \
  -e LLVM_PROFILE_FILE="$raw/manta-%p-%m.profraw" "$container" \
  "$scratch/bin/manta-instrumented" decode "$scene" --json >"$scratch/train.json" \
  || die "the instrumented training decode failed"
profraws=()
for f in "$raw"/*.profraw; do
  [ -s "$f" ] && profraws+=("$f")
done
[ ${#profraws[@]} -gt 0 ] || die "the training decode wrote no nonempty .profraw into $raw"
t_training=$(($(now) - t))

# 5. Merge the training profiles only, and check they counted the decoder.
echo "== merging ${#profraws[@]} raw profile(s)"
"$LLVM_PROFDATA" merge -o "$merged" "${profraws[@]}" || die "llvm-profdata merge failed"
[ -s "$merged" ] || die "llvm-profdata merge wrote no data to $merged"
"$LLVM_PROFDATA" show --topn=200 "$merged" >"$scratch/logs/profile-show.txt" \
  || die "llvm-profdata show failed"
max_count=$(sed -n 's/^Maximum function count: *\([0-9][0-9]*\).*/\1/p' "$scratch/logs/profile-show.txt" | head -n1)
if [ -z "$max_count" ] || [ "$max_count" -le 0 ]; then
  die "the merged profile has no positive function count; see $scratch/logs/profile-show.txt"
fi
grep -Eq 'manta_(engine|decode|dsp|cli)' "$scratch/logs/profile-show.txt" \
  || die "the merged profile counts no manta decoder or engine function"

# 6. The profile-use build, into the same target directory. Before it starts its container, cross
#    runs cargo on the host, and that cargo passes the same RUSTFLAGS to rustc, which refuses a
#    -Cprofile-use file it cannot find. So the profile directory is also mounted in the container
#    at its host path, read only, and the flag names that path: it is valid on both sides.
echo "== profile-use build"
t=$(now)
set +e
env CARGO_TARGET_DIR="$scratch/cross-target" CROSS_BUILD_ENV_PASSTHROUGH=RUSTFLAGS \
  CROSS_CONTAINER_OPTS="-v $pgo_dir:$pgo_dir:ro" \
  RUSTFLAGS="-Cprofile-use=$merged" \
  "$CROSS" build --release --locked -p manta-cli --target "$TARGET" 2>&1 \
  | tee "$scratch/logs/build-pgo.log"
status=${PIPESTATUS[0]}
set -e
[ "$status" -eq 0 ] || die "the profile-use build failed (exit $status)"
if grep -Eiq 'hash mismatch|profile data may be corrupted' "$scratch/logs/build-pgo.log"; then
  die "the profile-use build reported a stale or corrupt profile; see $scratch/logs/build-pgo.log"
fi
[ -s "$built" ] || die "the profile-use build wrote no $built"
cp "$built" "$scratch/bin/manta-pgo"
chmod +x "$scratch/bin/manta-pgo"
t_pgo=$(($(now) - t))

# 7. The candidate is an AArch64 ELF that needs no newer glibc than the pinned build.
"$READELF" -h "$scratch/bin/manta-pgo" | grep -Eq 'Machine:.*AArch64' \
  || die "the candidate is not an AArch64 ELF"
max_glibc() {
  "$READELF" --version-info "$1" | grep -Eo 'GLIBC_[0-9]+(\.[0-9]+)*' | sed 's/^GLIBC_//' \
    | sort -V | tail -n1
}
base_glibc=$(max_glibc "$baseline")
cand_glibc=$(max_glibc "$scratch/bin/manta-pgo")
[ -n "$cand_glibc" ] || die "no GLIBC version found in the candidate"
[ -n "$base_glibc" ] || die "no GLIBC version found in the baseline"
highest=$(printf '%s\n%s\n' "$base_glibc" "$cand_glibc" | sort -V | tail -n1)
[ "$highest" = "$base_glibc" ] \
  || die "the candidate needs GLIBC_$cand_glibc, above the pinned build's GLIBC_$base_glibc"

# 8. Decode parity: both engines, every golden vector, both binaries in the arm64 container.
echo "== decode parity against the pinned binary"
t=$(now)
cp "$baseline" "$scratch/bin/manta-pinned"
chmod +x "$scratch/bin/manta-pinned"
for arm in pinned pgo; do
  {
    echo '#!/bin/sh'
    printf 'exec %q exec -i --user %q -e RAYON_NUM_THREADS=1 %q %q "$@"\n' \
      "$DOCKER" "$uid_gid" "$container" "$scratch/bin/manta-$arm"
  } >"$scratch/bin/run-$arm"
  chmod +x "$scratch/bin/run-$arm"
done
env MANTA_FINGERPRINT_BASE_BIN="$scratch/bin/run-pinned" \
  MANTA_FINGERPRINT_CANDIDATE_BIN="$scratch/bin/run-pgo" \
  MANTA_FINGERPRINT_JOBS="${MANTA_FINGERPRINT_JOBS:-4}" \
  TMPDIR="$scratch/tmp" CARGO_TARGET_DIR="$scratch/native-target" \
  "$CARGO" test --release --locked -p manta-cli --test decode_fingerprints \
  -- --ignored --exact decode_fingerprints \
  || die "decode parity between the pinned and PGO binaries failed"
t_parity=$(($(now) - t))

# 9. Hand the checked candidate to packaging, atomically.
tmp_out="$output.pgo.$$"
cp "$scratch/bin/manta-pgo" "$tmp_out"
chmod +x "$tmp_out"
mv -f "$tmp_out" "$output"
cmp -s "$scratch/bin/manta-pgo" "$output" || die "the packaging input does not match the candidate"

sha() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi \
    | cut -d' ' -f1
}
echo "pinned sha256: $(sha "$baseline")"
echo "pgo sha256:    $(sha "$output")"
echo "seconds: scene $t_scene, instrumented build $t_instrumented, training $t_training," \
  "profile-use build $t_pgo, parity $t_parity, total $(($(now) - t_start))"
