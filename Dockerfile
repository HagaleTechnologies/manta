# MAN-21: lowest-friction non-developer install path, independent of
# native packaging. Multi-stage: build with the full Rust toolchain +
# ALSA dev headers (cpal, manta-input's unconditional audio dependency,
# needs them at build time), ship only the built binary + runtime ALSA
# lib in a slim runtime image.
#
# MAN-604: three stages. `sources` runs on the build host's own platform
# (`--platform=$BUILDPLATFORM`) and is the only stage that fetches: it runs
# `cargo vendor --locked`, once for every target platform. `builder` runs
# per target platform and builds offline from that vendored copy, so no
# dependency resolution runs under QEMU. On the `linux/arm/v7` leg, cargo's
# 32-bit libgit2 could not list a git dependency's pack directory under
# emulation, and the build failed with `revspec 'f8a4d16d...' not found` for
# coppa-dsp (docs/DECISIONS/2026-12-15-man604-armv7-image-vendored-sources.md).
# `$BUILDPLATFORM` is set only by BuildKit, so this Dockerfile needs it:
# `docker build` uses it by default since Docker Engine 23.0; on an older
# engine, run `DOCKER_BUILDKIT=1 docker build ...`.
#
# HPSDR is included in every build (pure UDP/std, no native radio library).
# The image also has SoapySDR (MAN-539): the builder links Debian's
# `libsoapysdr-dev`, and the runtime installs `libsoapysdr0.8` and the
# RTL-SDR, Airspy and HackRF modules, so the binary starts and those
# receivers open. The native release archives keep default features;
# SoapySDR has its own archives (.github/workflows/release-publish.yml,
# `build-soapy` and `build-soapy-arm64`). Both Docker jobs there check the
# arm64 image's SoapySDR input before the multi-platform push.
# MAN-767: ci-full.yml's `docker-image` job builds linux/amd64 and
# linux/arm64 natively on every CI run and runs the same check, so a
# Dockerfile that cannot build fails before a release tag.
#
# Built for linux/amd64, linux/arm64 and linux/arm/v7 (32-bit Raspberry Pi
# OS) via `docker buildx build --platform
# linux/amd64,linux/arm64,linux/arm/v7` (release-publish.yml); a plain `docker build`
# on any of those architectures also works natively, cross-compiling nothing.
#
# MAN-81: the entrypoint is packaging/docker/docker-entrypoint.sh. With no
# arguments it runs the daemon from a config mounted at
# /etc/manta/manta.toml (or MANTA_CONFIG); with arguments it runs
# `manta <arguments>` unchanged. HEALTHCHECK asks the daemon through
# `manta health`.
#
# MAN-537: both base images are pinned by tag and manifest-list digest, one
# digest for all three platforms; Dependabot's `docker` entry
# (.github/dependabot.yml) opens a PR when either digest moves. The builder
# takes the commit as `--build-arg MANTA_GIT_SHA=<sha>`, which
# release-publish.yml passes, so `manta --version`, `decoderVersion` and
# `manta_build_info` name it; without the arg they report `unknown`.

FROM --platform=$BUILDPLATFORM rust:1-slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS sources

# `git` is a BUILD-TIME requirement here, not a convenience: this repo's
# own .cargo/config.toml sets `[net] git-fetch-with-cli = true`, and it is
# copied into the build context by the `COPY . .` below (.dockerignore does
# not exclude .cargo). Under that setting cargo shells out to the `git`
# binary to fetch the coppa-{dsp,audio,channel} git dependencies instead of
# using its built-in libgit2 transport -- and `rust:1-slim-*` ships no git
# (unlike the non-slim `rust:1-*`, which inherits one from buildpack-deps).
# Without it the fetch fails to spawn at all: `could not execute process
# 'git fetch ...' (never executed) / No such file or directory (os error 2)`,
# and `cargo vendor` exits 101 before vendoring a single crate (PR #65
# docker-build failure, MAN-48). MAN-604: this is the only stage that
# fetches, and it runs natively, because after the fetch cargo still
# resolves the pinned rev with libgit2, which fails under 32-bit QEMU.
RUN apt-get update && apt-get install --no-install-recommends -y \
    git \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY . .
# The vendored crates go to /vendor and the source-replacement config cargo
# prints goes to /vendor-config/vendor.toml, both outside /build, so the
# builder's `COPY . .` cannot collide with them and `directory = "/vendor"`
# resolves the same way in both stages. `cargo vendor` copies every
# platform's dependencies, so one run serves all three target platforms.
# MAN-767: the config sits two directories below `/`. cargo panics on a
# `--config` file with no grandparent (`/vendor.toml`: value.rs:110:92,
# `Option::unwrap()` on `None`), because it takes the file's parent's
# parent as the config root. That broke every image build from MAN-604
# (2026-12-15) to MAN-767 (docs/DECISIONS/2026-12-25-man767-image-build-in-ci.md).
RUN mkdir /vendor-config && cargo vendor --locked /vendor > /vendor-config/vendor.toml

FROM rust:1-slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS builder

# `libsoapysdr-dev` is the link-time SoapySDR library for `--features soapy`
# (MAN-539); device modules are runtime packages, installed below.
# No `git` (MAN-604): this stage builds offline, and with
# `git-fetch-with-cli` set, anything here that tried to fetch would fail
# loudly instead of reaching libgit2 under emulation.
RUN apt-get update && apt-get install --no-install-recommends -y \
    libasound2-dev \
    pkg-config \
    libsoapysdr-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY . .
# A copy, not a read-only bind mount: some build scripts write next to
# their sources.
COPY --from=sources /vendor /vendor
COPY --from=sources /vendor-config/vendor.toml /vendor-config/vendor.toml
# MAN-537: the release commit, from `--build-arg MANTA_GIT_SHA=<sha>`.
# .dockerignore keeps .git out of the context, so without it
# crates/manta-cli/build.rs reports `unknown`; an unset arg is empty, which
# build.rs treats as no override. Only this stage sees it.
ARG MANTA_GIT_SHA
ENV MANTA_GIT_SHA=${MANTA_GIT_SHA}
RUN cargo build --release --locked --offline --config /vendor-config/vendor.toml -p manta-cli --features soapy

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e

# MAN-539: the binary links libSoapySDR, so it cannot start without
# `libsoapysdr0.8`. The modules open RTL-SDR, Airspy R2/Mini and HackRF
# receivers; SDRplay needs the vendor's API, which Debian does not package.
RUN apt-get update && apt-get install --no-install-recommends -y \
    libasound2 \
    ca-certificates \
    libsoapysdr0.8 \
    soapysdr0.8-module-rtlsdr \
    soapysdr0.8-module-airspy \
    soapysdr0.8-module-hackrf \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home --home-dir /home/manta manta

COPY --from=builder /build/target/release/manta /usr/local/bin/manta
# No `--chmod` (BuildKit-only): git's 100755 mode carries the execute bit.
COPY packaging/docker/docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh

# MAN-316: [spot].list_cache_dir for docker-compose.yml's manta-lists
# volume. Owned by manta here so a named volume mounted on it inherits that
# owner on first mount and the daemon can store downloaded lists.
RUN mkdir -p /var/cache/manta && chown manta:manta /var/cache/manta

USER manta
WORKDIR /home/manta

# Telnet DX cluster (:7300), JSON/WebSocket spot stream (:7301), Prometheus
# metrics (:7302) -- ARCHITECTURE.md §7/§8. Defaults; override via config.
# Metrics listens on the container's 127.0.0.1 (metrics_bind_addr, MAN-132),
# which a published port cannot reach, unless MANTA_SERVER_METRICS_BIND_ADDR
# is set to 0.0.0.0.
EXPOSE 7300 7301 7302

# No STOPSIGNAL override. This image carried `STOPSIGNAL SIGINT` from PR
# #78 until MAN-85, because manta-cli's `ctrlc` handler was registered for
# SIGINT only and `docker stop`'s default SIGTERM killed the process
# outright -- bypassing manta_engine::listen's cleanup, track finalization
# and the server-drain sequence. Since MAN-85, SIGTERM and SIGINT drive the
# same drain path (since MAN-78 through `signal-hook` for SIGTERM); Docker's
# default stop signal is the correct one again, and retargeting it would
# only hide whether that path still works. With a `[server]` table, SIGHUP
# reloads the `[spot]` lists and each `[[rbn_uplink]]` `dry_run` instead of
# stopping (MAN-78): `docker kill --signal=HUP <container>`.
# `crates/manta-cli/tests/signal_shutdown.rs` keeps both halves honest.

# `docker stop`'s own default grace period (10s on Linux) before SIGKILL
# is SHORTER than manta-cli's own supported graceful-shutdown drain
# window (SHUTDOWN_DRAIN_DEADLINE, 50s -- crates/manta-cli/src/main.rs)
# for a legitimately-slow client's final write (PR #78 review round 5).
# Handling the signal is only half of it: the container can still be
# SIGKILLed mid-drain, dropping the final spots the drain exists to
# preserve. A Dockerfile has no way to change the CALLER's stop grace
# period -- operators must pass it explicitly: `docker stop -t 60
# <container>`, or `--stop-timeout 60` on `docker run`, or the
# equivalent `stop_grace_period`/`terminationGracePeriodSeconds` on
# Compose/Kubernetes. Documented in README's Docker install section too.
#
# MAN-45 remediate (code-review round 19, P1): 60, not the 30 this
# comment and the README previously specified. MAN-45's per-client drain
# work raised SHUTDOWN_DRAIN_DEADLINE from 25s to 50s (a stalled client
# can burn up to 2 * telnet::WRITE_TIMEOUT = 20s finishing one in-flight
# write and then a further CLIENT_DRAIN_DEADLINE = 20s draining its own
# backlog). A 30s caller-side grace period is now SHORTER than the
# window it is supposed to cover, so following it would SIGKILL the
# daemon before it can record the abandoned backlog -- reintroducing the
# exact silent truncation MAN-45 exists to remove. 60 leaves margin over
# the 50s registry-wide deadline; if SHUTDOWN_DRAIN_DEADLINE ever grows
# again, this number and README's must grow with it.

# MAN-81: Docker health. `manta health` asks the daemon's own /healthz and
# exits 0 (healthy) or 1, never Docker's reserved 2. It reads the same config
# the entrypoint runs -- MANTA_CONFIG, else the mounted /etc/manta/manta.toml
# -- with the same MANTA_SERVER_* overrides, so a metrics_port or
# metrics_bind_addr set in manta.toml is the one dialled; a curl at a fixed
# port would misreport that daemon (and the image carries no curl). It
# re-reads the file at every check, while the daemon keeps the listener it
# started with (both keys are restart-only; SIGHUP reloads only [spot] lists
# and dry_run): until the container restarts, an edit to either key can
# send the check to an address the daemon is not listening on, and an edit
# after which the file no longer loads, or has no [server] table, fails the
# check until the file is fixed. It probes from inside the container, so
# metrics_bind_addr can stay 127.0.0.1.
# Shell form, so /bin/sh expands ${MANTA_CONFIG:-...} at check time (Docker
# does no variable substitution in HEALTHCHECK).
#  - start-period 60s: a KiwiSDR source may take up to its 30 s connect
#    bound (crates/manta-input/src/kiwi.rs) plus its handshake before
#    /healthz answers; the first passing check ends the period early.
#  - interval 10s x retries 3: the Kubernetes probe in
#    docs/RUNBOOKS/node-health.md; at most ~35 s from a 503 to (unhealthy).
#  - `--timeout-secs 3` inside Docker's 5s timeout: the probe prints its own
#    reason before Docker kills it, and docker inspect shows it.
#  - no --start-interval: it needs Docker Engine 25+, and an older builder
#    rejects it at build time.
# A container started for something other than the daemon (`decode`, or
# `listen` without a config) has nothing to probe and reports unhealthy:
# turn the check off with `docker run --no-healthcheck` or Compose's
# `healthcheck: disable: true`. The RBN uplink is not part of the verdict
# (MAN-128 D9): `manta status` reports it.
HEALTHCHECK --interval=10s --timeout=5s --start-period=60s --retries=3 \
    CMD manta health --config "${MANTA_CONFIG:-/etc/manta/manta.toml}" --timeout-secs 3

# There is deliberately no CMD: setting ENTRYPOINT resets the base image's
# CMD, so a bare `docker run` passes the script no arguments, and the script
# picks the daemon (a mounted config or MANTA_CONFIG) or `manta --help`.
ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
