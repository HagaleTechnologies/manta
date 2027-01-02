<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-lockup-dark.svg">
    <img src="assets/logo-lockup-light.svg" alt="manta" width="400">
  </picture>
</h1>

<p align="center">
  Open-source wideband CW skimmer. Every CW signal in an SDR passband, decoded at once,
  emitted as RBN-compatible spots.
</p>

<p align="center">
  <a href="https://github.com/HagaleTechnologies/manta/actions/workflows/ci-full.yml"><img alt="CI" src="https://github.com/HagaleTechnologies/manta/actions/workflows/ci-full.yml/badge.svg"></a>
  <a href="https://github.com/HagaleTechnologies/manta/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/HagaleTechnologies/manta"></a>
  <img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg">
  <img alt="Rust 1.98+" src="https://img.shields.io/badge/rust-1.98%2B-orange.svg">
</p>

`manta` is a headless daemon written in Rust. It takes wideband IQ from a
commodity SDR, an OpenHPSDR/Hermes device, a KiwiSDR over the network, or a
WAV file, channelizes the whole passband with a polyphase filterbank, runs an
independent CW decoder on every signal it finds, validates the callsigns, and
emits spots. Output is the standard `DX de` cluster format over telnet plus a
JSON Lines / WebSocket stream, so existing aggregators (including the Reverse
Beacon Network) and modern consumers (such as [cqdx](https://cqdx.app)) can
ingest it without changes.

No GUI. CLI, a TOML config file, and Prometheus metrics.

Live listening (one input or several) and offline `manta decode` can replay
ambiguous observations under bounded budgets. `[decode.refine] enabled = false` opts out. See the
[configuration reference](docs/CONFIG.md) and
[measurement limits](docs/DECISIONS/2026-11-05-man208-delayed-refinement.md).

```console
$ telnet manta.example.org 7300
login: W1XYZ
de W5AU-# >
DX de W5AU-#:   14000.70  K5ARH          CW     7 dB  20 WPM  CQ      1533Z
```

## Why

The Reverse Beacon Network is infrastructure the whole amateur radio hobby
leans on for CW spotting, contest scoring, propagation awareness, and antenna
testing. Nearly all of it is skimmed by
**[CW Skimmer](https://www.dxatlas.com/CwSkimmer/)** and
**[CW Skimmer Server](https://www.dxatlas.com/SkimServer/)**, written by Alex
Shovkoplyas, VE3NEA — the reference implementation of wideband CW skimming,
and the reason the network works as well as it does.

Those are Windows programs, and Skimmer Server's own system requirements ask
for an x86 CPU with SSE3, so there is no native build for the platforms a lot
of amateur radio now runs on: Linux, ARM, a headless Raspberry Pi at a remote
antenna. `manta` is a second, independent implementation with native builds
for exactly those platforms — and for macOS and Windows as well — a headless
daemon, open source, with documented algorithms and golden-vector regression
tests anyone can read, run, and check. Shared infrastructure is healthier with
more than one implementation of it, on more than one operating system.

[docs/COMPARISON.md](docs/COMPARISON.md) links SparkSDR, sdroxide,
OpenWebRX+/csdr-skimmer and sdrainer, with no capability claims about
any of them.

## Installation

### Download a release

Each tagged release on the [Releases page](https://github.com/HagaleTechnologies/manta/releases) offers the builds below.
You need neither Rust nor a clone of this repository.

| Platform | Download | Status |
|---|---|---|
| Linux x86-64 | `manta-linux-x86_64.tar.gz` | Supported |
| Linux arm64 (64-bit Raspberry Pi OS and other ARM boards) | `manta-linux-arm64.tar.gz` | Supported |
| macOS, Apple Silicon | `manta-macos-arm64.tar.gz` | Supported |
| Windows x86-64 | `manta-windows-x86_64.zip` | Supported |
| Linux x86-64 with SoapySDR, Ubuntu 24.04 | `manta-linux-x86_64-soapy.tar.gz` | Supported |
| Linux arm64 with SoapySDR, 64-bit Raspberry Pi OS bookworm | `manta-linux-arm64-soapy.tar.gz` | Experimental |
| Debian package, Linux x86-64 (Debian 12+, Ubuntu 24.04) | `manta-linux-x86_64.deb` | Supported |
| Debian package, Linux arm64 (64-bit Raspberry Pi OS bookworm, Debian 12+) | `manta-linux-arm64.deb` | Experimental |

The standard Linux arm64 archive is validated on a Raspberry Pi 4 and a Raspberry Pi 5
([MAN-665](docs/DECISIONS/2026-12-22-man665-linux-arm64-supported.md)).
The Linux arm64 SoapySDR archive and Debian package stay experimental pending real-hardware validation.
[Report your results][hardware-report].

On Linux, download into an empty directory. Replace the archive and
directory names below if you use a different build:

```sh
curl -fLO https://github.com/HagaleTechnologies/manta/releases/latest/download/manta-linux-x86_64.tar.gz &&
curl -fLO https://github.com/HagaleTechnologies/manta/releases/latest/download/SHA256SUMS &&
sha256sum -c --ignore-missing SHA256SUMS &&
tar xzf manta-linux-x86_64.tar.gz &&
cd manta-linux-x86_64 &&
./manta --version
```

On macOS, follow the [unsigned macOS download steps](#unsigned-macos-download).
On Windows, download the ZIP and `SHA256SUMS` from the
Releases page, check them as
[Verifying a downloaded release](docs/RUNBOOKS/release.md#verifying-a-downloaded-release)
shows, unzip, and run `.\manta.exe --version` in the unpacked folder.

Each archive holds the binary, this README, both licence files, an example
config, the man pages (see [Tab completion and man pages](#tab-completion-and-man-pages))
and the kit for running manta as a service
([packaging/README.md](packaging/README.md)). The standard release
archives support every input except SoapySDR: KiwiSDR, OpenHPSDR,
ka9q-radio, SDRconnect, TCI, rtl_tcp, sound card, and WAV or raw IQ files. There is
no Windows SoapySDR build. For SoapySDR on
Ubuntu 24.04 x86_64, download `manta-linux-x86_64-soapy.tar.gz`. On
64-bit Raspberry Pi OS (bookworm or later), download
`manta-linux-arm64-soapy.tar.gz`. Each includes the SoapySDR input support
and requires the system libraries and device module below. You do not need Rust or a manta source checkout.
Linux binaries need the ALSA runtime library (`libasound2`, see the notes
below). macOS binaries are not signed or notarized yet. If macOS refuses to
run one, see [Unsigned macOS download](#unsigned-macos-download).

### Unsigned macOS download

The Apple Silicon archive, `manta-macos-arm64.tar.gz`, is not signed or
notarized. Signed and notarized macOS builds are planned.

A browser download carries a quarantine flag, and Gatekeeper then refuses
to open `./manta` because it cannot check the developer. From the
[Releases page](https://github.com/HagaleTechnologies/manta/releases), put
the archive and `SHA256SUMS` from the same release in one directory. Run
these commands there. The remaining commands run only after the checksum
for your archive passes.

```sh
grep -E '^[[:xdigit:]]{64}  manta-macos-arm64\.tar\.gz$' SHA256SUMS | shasum -a 256 -c &&
tar xzf manta-macos-arm64.tar.gz &&
xattr -dr com.apple.quarantine manta-macos-arm64 &&
cd manta-macos-arm64 &&
./manta --version
```

To approve the binary once in System Settings, run the same block without
the `xattr` line. Close the warning from `./manta --version`. Open System
Settings, then Privacy & Security, and find the message about `manta`
under Security. Click Open Anyway and enter your login password. The
button is there for about an hour after the blocked
run. Run `./manta --version` again, and choose Open Anyway if macOS asks
once more.

### Debian, Ubuntu and Raspberry Pi OS package

On Debian 12 (bookworm) or later, Ubuntu 24.04 and 64-bit Raspberry Pi OS,
the Debian package installs manta and its systemd service in one step. Use
`manta-linux-arm64.deb` on a Pi or other arm64 board and
`manta-linux-x86_64.deb` on a PC. Download into an empty directory:

```sh
curl -fLO https://github.com/HagaleTechnologies/manta/releases/latest/download/manta-linux-arm64.deb &&
curl -fLO https://github.com/HagaleTechnologies/manta/releases/latest/download/SHA256SUMS &&
sha256sum -c --ignore-missing SHA256SUMS &&
sudo apt install ./manta-linux-arm64.deb &&
sudoedit /etc/manta/manta.toml &&
sudo manta config check --config /etc/manta/manta.toml &&
sudo systemctl start manta
```

The package installs `/usr/bin/manta`, its man pages, the systemd unit
(enabled, not started) and `/etc/manta/manta.toml`, a copy of the
`manta config init` scaffold. Set your callsign and receiver in that file
before you start the service. Upgrading to a newer `.deb` never replaces
your edited config. The package supports every input except SoapySDR:
KiwiSDR, OpenHPSDR, ka9q-radio, SDRconnect, TCI, rtl_tcp, sound card, and WAV
or raw IQ files; for SoapySDR use the archives below. Upgrading, moving from
an archive install and removal are in
[packaging/README.md](packaging/README.md#debian-ubuntu-and-raspberry-pi-os-the-package).

### SoapySDR on Linux x86_64

`manta-linux-x86_64-soapy.tar.gz` is the Linux x86-64 binary with SoapySDR
input (RTL-SDR, Airspy, SDRplay, HackRF), built and tested on Ubuntu
24.04. It loads the SoapySDR library installed on your system, so install
that library and your receiver's SoapySDR module first. The archive
bundles neither the vendor API nor driver modules. On other Linux systems,
use `manta-linux-x86_64.tar.gz`, or [build from source](#build-from-source)
with `--features soapy`. Run the commands from an empty directory.

```sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends libasound2t64 libsoapysdr0.8 soapysdr0.8-module-rtlsdr
curl -fLO https://github.com/HagaleTechnologies/manta/releases/latest/download/manta-linux-x86_64-soapy.tar.gz &&
curl -fLO https://github.com/HagaleTechnologies/manta/releases/latest/download/SHA256SUMS &&
sha256sum -c --ignore-missing SHA256SUMS &&
tar xzf manta-linux-x86_64-soapy.tar.gz &&
cd manta-linux-x86_64-soapy &&
./manta --version &&
./manta devices
```

`apt-get` and `curl` print their usual, host-dependent output. The
checksum command prints `manta-linux-x86_64-soapy.tar.gz: OK` when only
this archive is present. `./manta --version` shows the release's
version, build ID and selected Cargo feature:

```text
manta 0.2.0 (git <build-id>; features: soapy)
```

The example installs the RTL-SDR module. Install your receiver's module
instead, in addition to the core runtime:

| Receiver | Install in addition to the core runtime |
|---|---|
| RTL-SDR | `soapysdr0.8-module-rtlsdr` |
| Airspy R2 or Airspy Mini | `soapysdr0.8-module-airspy` |
| Airspy HF+ | The SoapyAirspyHF module, which Ubuntu 24.04 does not package: build it from [SoapyAirspyHF](https://github.com/pothosware/SoapyAirspyHF) with `libairspyhf-dev`, `libsoapysdr-dev`, `cmake` and `g++` installed. |
| HackRF | `soapysdr0.8-module-hackrf` |
| SDRplay | The vendor's SDRplay API and a compatible SoapySDRPlay3 module, following [SoapySDRPlay3 installation requirements](https://github.com/pothosware/SoapySDRPlay3/blob/master/README.md). |

`soapysdr0.8-module-airspy` drives the Airspy R2 and Mini, not the HF+.
On Ubuntu 24.04, getting the Airspy HF+ module means compiling a C++
SoapySDR module yourself, and getting the SDRplay one can too
(SoapySDRPlay3 also needs SDRplay's API); running this manta binary still
needs no Rust toolchain.

On an SDRplay, `--soapy-gain` (and `[input] gain_db`) is an attenuation
scale: a higher value makes the receiver less sensitive, and `0` is the
most sensitive setting. Leave it unset to use the receiver's AGC, or
compare settings on a signal you know is present.

`./manta devices` lists a selector string for each receiver it finds; pass
it to `--soapy-driver`. Choose a frequency and a sample rate your receiver
supports: the rate rules and the remaining flags are in [Inputs](#inputs).
With no receiver attached, or no module for it, `./manta devices` prints
`SoapySDR devices: none found.`; it exits 0 unless enumerating a backend
failed (then 1, with that backend's error on stderr).

If the SoapySDR runtime library is missing, the binary cannot start at
all, not even for `--version`. The system's loader prints this and exits
127:

```text
./manta: error while loading shared libraries: libSoapySDR.so.0.8: cannot open shared object file: No such file or directory
```

Install the SoapySDR runtime with `sudo apt-get install libsoapysdr0.8`,
then install your receiver's module from the table above. If you do not
need SoapySDR, use `manta-linux-x86_64.tar.gz` instead. An `unexpected
argument '--soapy-driver'` error means you are running a binary without
SoapySDR support; check `./manta --version` and the archive name.

When the library is present but no installed module matches the selector,
manta exits 1:

```console
$ ./manta check --soapy-driver driver=man82_nonexistent --soapy-freq-hz 14025000 --soapy-rate-hz 96000
error: cannot open source: Other: SoapySDR::Device::make() no match
```

That can mean the receiver's module is not installed, the receiver is
unplugged, or your user lacks permission to open the device. The module's
own messages can add more lines on stderr.

### SoapySDR on Raspberry Pi OS (arm64)

`manta-linux-arm64-soapy.tar.gz` is the Linux arm64 binary with SoapySDR
input, built and tested on Debian bookworm, for 64-bit Raspberry Pi OS
bookworm or later (MAN-539). Like the x86_64 archive, it loads the
SoapySDR library installed on your system and bundles no device module. Run the
commands from an empty directory:

```sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends libasound2 libsoapysdr0.8 soapysdr0.8-module-rtlsdr
curl -fLO https://github.com/HagaleTechnologies/manta/releases/latest/download/manta-linux-arm64-soapy.tar.gz &&
curl -fLO https://github.com/HagaleTechnologies/manta/releases/latest/download/SHA256SUMS &&
sha256sum -c --ignore-missing SHA256SUMS &&
tar xzf manta-linux-arm64-soapy.tar.gz &&
cd manta-linux-arm64-soapy &&
./manta --version &&
./manta devices
```

Bookworm's ALSA runtime package is `libasound2`; on a Raspberry Pi OS
based on Debian 13 it is `libasound2t64`. `./manta --version` lists the
feature:

```text
manta 0.2.0 (git <build-id>; features: soapy)
```

The module table, the SDRplay prerequisites, the loader error for a
missing `libsoapysdr0.8` and the `no match` error are the same as in
[SoapySDR on Linux x86_64](#soapysdr-on-linux-x86_64); Debian bookworm
packages the same modules as Ubuntu 24.04. If you do not need SoapySDR,
use `manta-linux-arm64.tar.gz` instead. The
[Raspberry Pi guide](docs/GUIDES/raspberry-pi.md) installs either archive
as a service.

### Build from source

You need Rust 1.98.0 or newer, installed with [rustup](https://rustup.rs) (a
distribution's packaged `rustc` is often older), and a C compiler. On Linux
also install `pkg-config` and the ALSA headers (see [Notes](#notes)):

```sh
sudo apt install -y git build-essential pkg-config libasound2-dev   # Debian, Ubuntu, Raspberry Pi OS
xcode-select --install                                              # macOS
```

One command installs the newest `main` from this repository, with no clone:

```sh
cargo install --git https://github.com/HagaleTechnologies/manta manta-cli --locked
manta --version
```

`manta --version` prints the installed version, the commit it was built
from and the selected Cargo features:

```text
manta 0.2.0 (git <build-id>; features: none)
```

To install a tagged release instead of `main`, add its tag from the
[Releases page](https://github.com/HagaleTechnologies/manta/releases), for
example `--tag v0.2.0`. The build takes a few minutes on a desktop; on a
Raspberry Pi see [Raspberry Pi](#raspberry-pi).

If cargo stops with `it requires rustc 1.98.0 or newer`, run
`rustup update stable`. If it stops fetching a dependency with
`revision ... not found`, run the command again with
`CARGO_NET_GIT_FETCH_WITH_CLI=true` in front of it. That fetches through the
`git` executable, which is why this repository's `.cargo/config.toml` sets
`git-fetch-with-cli`.

To work on manta, install from a clone instead. Inside a clone,
`.cargo/config.toml` makes cargo fetch the rev-pinned
[`coppa`](https://github.com/HagaleTechnologies/coppa) dependency through
`git`, so the build fails at the fetch step without `git` on `PATH`:

```sh
git clone https://github.com/HagaleTechnologies/manta
cd manta
cargo install --path crates/manta-cli
```

That puts a `manta` binary in Cargo's bin directory (`~/.cargo/bin`
unless you moved `CARGO_HOME`), which a standard Rust install already has
on `PATH` — every command below assumes a bare `manta` resolves. To build
without installing, `cargo build --release -p manta-cli`
leaves the binary at `target/release/manta`; run that path instead.

HPSDR input is included in every build and needs no native radio library.
The `hpsdr` Cargo feature remains accepted for compatibility and has no
effect on input support. `--version` lists selected Cargo features, so
`features: none` still includes HPSDR. SoapySDR remains optional; build it
with `--features soapy` after installing its native library.

### Raspberry Pi

manta runs on a Raspberry Pi 4 or 5 with 64-bit Raspberry Pi OS, Bookworm
or later; `uname -m` must print `aarch64`. The standard arm64 archive is
validated on both
([MAN-665](docs/DECISIONS/2026-12-22-man665-linux-arm64-supported.md)): a
Pi 4 (4 GB) replayed a 96 kS/s recording 3.4 times faster than real time,
and a Pi 4 and a Pi 5 each streamed a live KiwiSDR channel for an hour with
no input loss or throttling. A single KiwiSDR channel is a light load:
a Pi 4 does not yet keep up with the full 8-band, 300-track budget. The Pi 4
CPU-budget run used 1.55 core-seconds per second of audio against a limit of
1.0. It sustained 286 of the scene's 300 tracks. The previously reported Pi 5
ratio was 0.60. The full 300-track workload still needs a hardware rerun
([ROADMAP.md](ROADMAP.md) M2). A Pi 5 remains the board to use. A Pi with a
USB receiver plugged in has not been measured.

Not supported: 32-bit Raspberry Pi OS, and Pi Zero and Pi Zero W boards,
whose ARMv6 processor runs none of the release binaries. A Pi Zero 2 W, and
any board with less than 2 GB of memory, is below the minimum.

Minimum memory is 2 GB. Install the
[Debian package](#debian-ubuntu-and-raspberry-pi-os-package) or
`manta-linux-arm64.tar.gz`; neither needs Rust or a build. A source build
with the default settings needs a 4 GB board. On a 2 GB board, build with
the low-memory settings, which make a larger binary that decodes the same
way:

```sh
CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 cargo install --git https://github.com/HagaleTechnologies/manta manta-cli --locked -j 2
```

Expected build time, an estimate: about an hour or more on a Pi 4 with the
default settings, roughly half that on a Pi 5, and about 15 to 30 minutes
on a Pi 4 with the low-memory settings. No build has been timed on a Pi
yet. The figures scale desktop measurements
([MAN-662 record](https://github.com/HagaleTechnologies/manta/blob/main/docs/DECISIONS/2026-12-19-man662-readme-install-paths.md)).

Start with these inputs, in this order:

1. No receiver: run the [60-second demo](#60-second-demo) to confirm the
   install.
2. A public KiwiSDR, which needs no hardware of your own and sends a
   narrow passband. Read
   [KiwiSDR etiquette](docs/GUIDES/kiwisdr.md) first.
3. Your own receiver, from [Supported receivers](#supported-receivers).

The [Raspberry Pi guide](docs/GUIDES/raspberry-pi.md) covers the service,
a USB SDR and how to check that decoding keeps pace.

### Docker

Each release also publishes a multi-arch image (`linux/amd64`,
`linux/arm64`, `linux/arm/v7`) to GitHub Container Registry:

```sh
docker run --rm ghcr.io/hagaletechnologies/manta:latest --help
```

The image includes SoapySDR with the RTL-SDR, Airspy and HackRF modules
(MAN-539). A USB receiver needs `--device /dev/bus/usb --group-add plugdev`
on `docker run` and a udev rule on the host that gives `plugdev` access to
the receiver: see
[packaging/README.md](packaging/README.md#docker-compose).

### Tab completion and man pages

`manta completions <shell>` prints a tab-completion script for `bash`,
`zsh`, `fish`, `powershell` or `elvish`. Load it from your shell's startup
file:

| Shell | Where | What to add or run |
|---|---|---|
| bash | `~/.bashrc` | `eval "$(manta completions bash)"` |
| zsh | `~/.zshrc`, after `autoload -Uz compinit && compinit` | `eval "$(manta completions zsh)"` |
| fish | run once | `manta completions fish > ~/.config/fish/completions/manta.fish` |
| PowerShell | `$PROFILE` | `manta completions powershell \| Out-String \| Invoke-Expression` |
| elvish | `~/.config/elvish/rc.elv` | `eval (manta completions elvish \| slurp)` |

The script covers the commands and flags of the binary that printed it, so
run the fish line again after an upgrade; the other shells reload it with
every new shell.

Each release archive carries man pages in `man/man1`: `manta.1` and one
page per command (`manta-run.1`, `manta-config-check.1`, ...). On Linux or
macOS, from the unpacked archive:

```sh
sudo install -d /usr/local/share/man/man1
sudo install -m 0644 man/man1/*.1 /usr/local/share/man/man1/
man manta
```

After a build from source, `manta man-pages --out <dir>` writes the same
pages into `<dir>`.

### Notes

- Building on Linux compiles the ALSA bindings (audio input is an
  unconditional dependency, even if you only ever use file, KiwiSDR, or
  HPSDR input), so the build host needs the ALSA development headers and
  `pkg-config` — `sudo apt install libasound2-dev pkg-config` on
  Debian/Ubuntu/Raspberry Pi OS, or the equivalent `alsa-lib` devel
  package elsewhere. A machine that only *runs* a binary built elsewhere
  needs just the ALSA runtime library (`libasound2`, `libasound2t64` on
  Debian 13).
- Stop a long-running container with `docker stop -t 60 <container>`.
  Docker's own default 10-second grace period before SIGKILL is far
  shorter than manta's graceful-shutdown window: the daemon's internal
  cutoff (`SHUTDOWN_DRAIN_DEADLINE`) is 50 s, so 60 s on the caller side
  lets the daemon always reach its own cutoff first and record what it
  abandoned on `manta_spots_dropped_write_failed_total` instead of being
  truncated silently. Use the same 60 s for `--stop-timeout` on `docker
  run`, `stop_grace_period` on Compose, and `terminationGracePeriodSeconds`
  on Kubernetes.
- SoapySDR is optional. A build without `soapy` rejects `--soapy-driver`
  with `error: unexpected argument`. SoapySDR support for RTL-SDR, Airspy,
  SDRplay and HackRF is in the `manta-linux-x86_64-soapy.tar.gz` release
  archive for Ubuntu 24.04 x86_64 (see [SoapySDR on Linux
  x86_64](#soapysdr-on-linux-x86_64)), in the
  `manta-linux-arm64-soapy.tar.gz` archive for 64-bit Raspberry Pi OS
  bookworm (see [SoapySDR on Raspberry Pi OS
  (arm64)](#soapysdr-on-raspberry-pi-os-arm64)) and in the Docker image. To
  build it yourself, install the native SoapySDR development library first,
  then use `--features soapy`.
- Windows binaries from the release workflow link the MSVC runtime
  statically, so they need no Visual C++ Redistributable. A Windows build
  from source links it dynamically unless you set
  `RUSTFLAGS="-C target-feature=+crt-static"` yourself, so a binary built
  that way needs the [Visual C++
  Redistributable](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist)
  on any machine that doesn't already have it.
- In a container, the metrics endpoint (`/metrics`, `/healthz`) listens on
  the container's own loopback by default, which a published port cannot
  reach. To scrape or probe it through `-p`, set
  `MANTA_SERVER_METRICS_BIND_ADDR=0.0.0.0` and publish it as
  `-p 127.0.0.1:7302:7302`, which keeps it on the host — see
  [docs/RUNBOOKS/network-exposure.md](docs/RUNBOOKS/network-exposure.md).
- With no arguments, the image runs the daemon from a config mounted at
  `/etc/manta/manta.toml` (or the file `MANTA_CONFIG` names), and prints
  `--help` when there is none. Any arguments run `manta <arguments>`
  unchanged. The image reports its health to `docker ps` and orchestrators
  by running `manta health`, which asks the daemon's own `/healthz` from
  inside the container, so the metrics endpoint can stay on loopback. Setup,
  timing and how to turn the check off are in
  [packaging/README.md](packaging/README.md#docker-compose).
- The image is built for `linux/amd64`, `linux/arm64` and `linux/arm/v7`.
  The `linux/arm/v7` image is built but untested, and 32-bit Raspberry Pi OS
  is not supported (see [Raspberry Pi](#raspberry-pi)).
- If the `docker run` above returns an authorization error, the GHCR
  package still needs its one-time "make public" step — see
  [docs/RUNBOOKS/release.md](docs/RUNBOOKS/release.md).
- Every release also carries a `SHA256SUMS` file and a GitHub
  build-provenance attestation. Check a download before running it:
  [Verifying a downloaded release](docs/RUNBOOKS/release.md#verifying-a-downloaded-release).

## 60-second demo

No SDR, no radio. With `manta` on `PATH` from the install above, generate
a synthetic golden vector and decode it:

```sh
manta gen v1 --out /tmp/v1              # 120 s of synthetic CW, 20 WPM, +20 dB
manta decode /tmp/v1/v1.wav
# CQ DE W1AW W1AW K CQ CQ DE W1AW W1AW K CQ CQ DE W1AW W1AW K CQ …
```

`decode` reads the recording's RF centre frequency from the `<name>.json`
sidecar next to it (`gen` writes `v1.json`). Without one it warns that
reported frequencies are baseband offsets; `--center-freq-hz 14000000`
supplies or overrides the centre.

Then point it at a real signal — a public KiwiSDR needs no hardware of
your own. `<your-kiwi-host>` is a placeholder: pick a receiver that covers
the band you want from the public KiwiSDR directory at
<https://kiwisdr.com/public/> (or the map at <http://rx.linkfanel.net/>)
and substitute its hostname and port — there is no default receiver and
the command will not connect until you do. `--kiwi-port` defaults to 8073,
the standard KiwiSDR port; a receiver the directory lists on any other port
needs it spelled out, so it is a placeholder here too and you can drop the
flag entirely when yours is on 8073:

```sh
manta listen --kiwi-host <your-kiwi-host> --kiwi-port <your-kiwi-port> --kiwi-freq-hz 7030000
```

Someone else's KiwiSDR is shared: read [docs/GUIDES/kiwisdr.md](docs/GUIDES/kiwisdr.md) before you leave manta connected to one.

File replay (`listen --source`) takes 48 kHz mono audio, or a raw complex-IQ
WAV with `--source-iq`. IQ replay is not resampled: the channelizer runs
only at its table rates — any rate whose `fs / 93.75` is a power of two,
which among the rates recorders commonly produce means 12, 24, 48, 96,
192, 384 and 768 kS/s — and `--source-iq` only changes how the WAV is
interpreted, so a recording at an off-table rate (100 or 250 kS/s, say) is
rejected with `unsupported sample rate …: fs/93.75 must be a power of two`.
That list is examples, not the whole set: divide your own rate by 93.75,
and it replays if the answer is a power of two of at least 4 and the rate
is at most 10 MS/s.
`--source-iq` also reads a manta IQ recording (`run --record-iq PATH`
writes one while it decodes, from any input) and headerless cf32/ci16
files given `--iq-format`, `--sample-rate-hz` and `--dial-freq-hz`; see
[docs/GUIDES/iq-recording.md](docs/GUIDES/iq-recording.md).
`--capture-rate-hz` decimates by a power of two into a *lower* table rate
(`--capture-rate-hz 48000` on a 192 kS/s capture, to spend less CPU on a
narrower passband); it is not a general resampler and cannot rescue an
off-table recording.

Replay runs as fast as the machine manages unless you add `--realtime`,
which plays the file at the recording's own pace, so a hardware-free replay
can drive the servers described below:

```sh
cat > /tmp/v1/demo.toml <<'EOF'
[server]
station_callsign = "W5AU"   # your call; becomes `DX de W5AU-#:`
bind_addr = "127.0.0.1"     # this machine only
json_spot_policy = "permissive"  # the local JSON stream keeps W1AW
EOF
manta run --source /tmp/v1/v1.wav --source-iq --realtime --config /tmp/v1/demo.toml
```

In a second terminal, within about 20 seconds, run `nc localhost 7301`:
after the stream's `hello`, W1AW's CQ arrives as a JSON spot about 21
seconds into the replay, and the server stays up for the full 120 seconds.
The telnet server on port 7300 is canonical and never spots W1AW, whose
scheduled broadcasts RBN does not spot (MAN-635), so this demo uses the
permissive JSON stream. Add `--loop` to keep a recording playing until you
press Ctrl-C (a station is spotted again at most every 10 minutes).

`manta --help` lists every subcommand and flag.

## Run it as a node

For a step-by-step walk from install to a firewalled node with the uplink in dry-run, follow [docs/GUIDES/rbn-node.md](docs/GUIDES/rbn-node.md).

One TOML file describes a node: the station and servers in `[server]`, the
receiver in `[input]`. With a `[server]` table, `run --config` starts the
DX cluster telnet server, the JSON/WebSocket stream, and the metrics
endpoint alongside the decoder:

```toml
# manta.toml
[server]
station_callsign = "W5AU"   # your call; becomes `DX de W5AU-#:` and JSON `deCall`
bind_addr = "127.0.0.1"     # telnet + JSON; 0.0.0.0 to accept remote clients
metrics_bind_addr = "127.0.0.1"  # the default; metrics stays on this machine
telnet_port = 7300
json_port   = 7301
metrics_port = 7302

[input]
type = "kiwi"               # audio | file | kiwi | soapy | hpsdr | sdrconnect | tci
host = "<your-kiwi-host>"   # a receiver from the public directory above
port = 8073   # <your-kiwi-port>: replace if your receiver is not on 8073
freq_hz = 7030000.0
```

To start from a file that lists every setting instead, `manta config init`
writes a `manta.toml` with each one commented out at its default and
explained. Before you run a file, `manta config check` validates it,
including any `MANTA_*` variables, and prints the settings it resolves to.
It opens no receiver and no port, and exits non-zero naming the setting
and the problem when something is wrong:

```sh
manta config init                         # writes ./manta.toml; never replaces one
manta config check --config manta.toml
```

Then `manta doctor` checks the machine itself: the audio library, that the
server ports are free, the clock against an NTP server, that each enabled
RBN uplink target accepts a connection, and that the receiver opens and
hears something. Each check prints `PASS`, `WARN`, `FAIL` or `SKIP` with a
fix for every problem, and it exits 1 when a check fails; with `--strict`
it also exits 3 unless the verdict is `DECODING`. See
[docs/RUNBOOKS/setup-checks.md](docs/RUNBOOKS/setup-checks.md).

```sh
manta doctor --config manta.toml
```

Start the server in one terminal. It runs in the foreground until you stop it:

```sh
manta run --config manta.toml
```

Every flag still overrides the file, for one-off runs: `run --config
manta.toml --freq-correction-ppm 2.5` corrects this session only, and
`--source`, `--device` or `--kiwi-host` replace the whole `[input]` table.
Service managers can set `MANTA_CONFIG=/etc/manta/manta.toml` instead of
passing `--config`, and override single keys with `MANTA_<TABLE>_<KEY>`
variables (`MANTA_INPUT_FREQ_HZ=14030000`). `[spot]`, `[detector]` and
`[decode]` tables tune the rest;
[docs/SPEC-decode-core.md](docs/SPEC-decode-core.md) §9 lists every key,
its default and its precedence. An unknown table or key is an error, not
silently ignored.

Keep `cty.dat` current by downloading it and pointing `[spot] cty_path`
(or `--cty`) at it. manta warns at startup when its built-in copy is more
than 180 days old.

Then probe it from a second terminal:

```sh
telnet localhost 7300          # DX de … lines
nc localhost 7301              # one JSON object per spot
curl -s localhost:7302/metrics # Prometheus text
```

Check a running daemon's health at a glance (spot counts, RBN uplink
connection and reconnect state per target) instead of reading its logs:

```sh
manta status --config server.toml
```

The supported route into the Reverse Beacon Network is an RBN Aggregator
reading this node's telnet server (see the
[secondary-skimmer field-node runbook](docs/RUNBOOKS/secondary-skimmer-field-node.md)).
Forwarding straight to an upstream collector is an experimental
`[[rbn_uplink]]` block. `dry_run` defaults to `true`, so an uplink connects
and logs in but transmits nothing until you set it to `false` deliberately.
Going live (`dry_run = false`) also needs `[server].operator_grid` set to a
6-character Maidenhead locator (e.g. `"FN03ab"`); `config check` refuses the
flip without one.

To see, live, whether RBN heard what manta spots, add an `[rbn_compare]`
table (MAN-301). manta then reads RBN's public CW feed, read-only, and
publishes a grade for each spot on the JSON stream and `/metrics` about
3 minutes after the spot. Allow outbound TCP to
`telnet.reversebeacon.net:7000`:

```toml
[rbn_compare]
enabled = true             # or pass --rbn-compare for a single run
# spotters = ["K5TR"]     # grade against one co-located skimmer only
```

[docs/RUNBOOKS/rbn-comparison.md](docs/RUNBOOKS/rbn-comparison.md) explains
each grade and metric, and `manta grade` for replaying a recorded node's
spot log against RBN's daily archive.

### Changing lists without a restart

With a `[server]` table, `SIGHUP` makes a running daemon re-read its config
file and apply the `[spot]` lists (`allowlist` and the `blocklist_path` and
`notch_path` files) and each `[[rbn_uplink]]` block's `dry_run`. Connected
clients, the `sh/dx` history and uplink connections stay up (MAN-78).

```sh
manta config check --config server.toml   # the same checks a reload runs
kill -HUP "$(pidof manta)"               # systemd: systemctl reload manta
# Docker: docker kill --signal=HUP <container>
```

The log reports `reload: applied` with the new list sizes, or
`reload: rejected; still running the previous configuration` with the
reason; a rejected reload changes nothing.
Every other setting still needs a restart: a reload that finds one changed
applies the lists anyway and names the setting in a warning.
That includes `cty_path` and `scp_path`: a reload checks that those
files still parse, but keeps the tables manta started with, so a new
cty.dat or master.scp, even at the same path, needs a restart.
Command-line `--allowlist`/`--blocklist`/`--notch` keep overriding the file. Without a
`[server]` table, `SIGHUP` stops manta just as `SIGINT` and `SIGTERM` do.
Windows has no `SIGHUP`, so no reload. During shutdown the daemon logs
`SIGHUP ignored; the daemon is shutting down` at INFO and applies nothing.

`bind_addr` has no loopback default — omit it and the telnet and JSON
servers bind `0.0.0.0`, every interface, as a public cluster node expects.
The example above pins `127.0.0.1` on purpose. Metrics is the exception:
it listens on `metrics_bind_addr`, `127.0.0.1` by default, because it has
no password. The optional live-state stream for dashboards is another
exception: set `live_port` (for example `7303`) to start it, and it listens
on `live_bind_addr`, also `127.0.0.1` by default, for the same reason
([docs/LIVE-STATE.md](docs/LIVE-STATE.md)). Read
[docs/RUNBOOKS/network-exposure.md](docs/RUNBOOKS/network-exposure.md)
before you widen either.

### Calibrate the receiver's frequency

Spot frequencies are only as accurate as the receiver's oscillator.
`manta calibrate` listens to a carrier whose frequency is known exactly (the
WWV, WWVH, BPM or RWM time signals, or an NCDXF beacon) and reports the
`freq_correction_ppm` that corrects the receiver. Stop `manta run` first if
your receiver serves only one program at a time.

```sh
manta calibrate --config manta.toml
manta calibrate --config manta.toml --tune-hz 9998500
```

The first command measures a reference that already sits inside the
configured receiver's passband. The second retunes a KiwiSDR, SoapySDR or
HPSDR receiver to 9998500 Hz for this measurement only, which puts the
10 MHz time signal 1.5 kHz above centre; the 40 m example above needs it.
Either way, manta prints the measured frequency, the correction and the
evidence for it, then asks before it saves `freq_correction_ppm` to
`[input]` in your config file. Nothing else in the file changes. Restart
`manta run` to apply the new value. In a script, `--write` saves without
asking. A measurement takes 60 seconds; NCDXF beacons share each frequency
in turns, so give them `--duration 180`.

### Check the NCDXF beacons in a recording

`manta beacons PATH` reads an IQ recording made with `manta run --record-iq`
and reports which of the 18 NCDXF/IARU beacons it heard on each beacon band,
with the 100 W dash's SNR and the lowest of the 100, 10, 1 and 0.1 W dashes
that was heard. Bands outside the recording read `not covered`, and a
recording whose clock does not match the beacon schedule gets a warning and
no power steps. `--json` prints the same report as one object. See
[docs/GUIDES/iq-recording.md](docs/GUIDES/iq-recording.md#check-the-ncdxf-beacons-in-a-recording).

```sh
manta beacons session.cf32
```

## Running unattended

To run a node as a service that starts at boot and restarts after a
failure, use the kit in [packaging/README.md](packaging/README.md): a
systemd unit, a macOS LaunchDaemon and a Docker Compose file, with install
steps for each. Release archives carry the same files next to the binary.
Start from [manta.example.toml](manta.example.toml): copy it to
`manta.toml`, replace `N0CALL` with your station callsign, configure your
receiver, and run `manta config check --config manta.toml` before you
enable a service. `manta run` refuses to start while the station callsign
is still `N0CALL`.

## Logs

`manta run` writes its log to stderr: the startup banner, the readiness
line, a periodic status line, client connections and rejections, and
uplink events. Under the service kit it lands in the journal (systemd),
in `/var/log/manta/manta.log` (launchd) or in the container log (Docker).

Log lines are coloured only when stderr is a terminal, so a file, a pipe
or the journal gets plain text; `NO_COLOR=1` turns colour off on a
terminal too.

For leveled records, `-v` adds debug detail and `-vv` trace; `-q` keeps
warnings and errors, `-qq` only errors, `-qqq` none. `--log-level` names a
level (`off`, `error`, `warn`, `info`, `debug`, `trace`). Each is shorthand for the
`RUST_LOG` environment variable, the underlying mechanism, and overrides
it. With none of them `RUST_LOG` decides, and `info` is the default. Use
`RUST_LOG` itself to filter by module.

In text format, startup notes, plain warnings, the `manta: listening;`
readiness marker and source-reconnect lines are unfiltered, even with
`-qqq` or `--log-level off`. In JSON format these become INFO or WARN
records and follow the selected filter. Fatal errors remain visible in
both formats at every level. Decoded text in text format and stdout's
`SPOT:` lines are product output and are not controlled by the log level.

For example:

```sh
manta run --config manta.toml -q        # leveled warnings and errors, plus unfiltered text lines
RUST_LOG=info,manta_server=debug manta run --config manta.toml
```

For a log aggregator, `--log-format json` writes one JSON object per line:

```sh
manta run --config manta.toml --log-format json
```

Each record has `timestamp`, `level`, `message` and `target`; an event's
own fields (`ip`, `login`, …) are top-level keys, and events inside a
client connection carry a `span` object with its `peer`. With
`--log-format json` every line `manta run` writes to stderr is a JSON
object, except clap usage errors, the deprecation warning for a retired
flag spelling, and a panic. Decoded text on stderr, when enabled, becomes
INFO records with target `manta::text`. stdout (`SPOT:` lines, or `--json`'s
JSON Lines) is unchanged.

## Inputs

See [Supported receivers](#supported-receivers) for each input's verification level and evidence.

| Source | How | Notes |
| --- | --- | --- |
| IQ / audio WAV file | `decode`, `listen --source` (`--dial-freq-hz` sets absolute frequencies for audio files) | `decode` takes IQ; `listen --source` takes 48 kHz mono audio, or raw complex IQ with `--source-iq`. IQ is never resampled: the rate must be one the channelizer supports (`fs / 93.75` a power of two — commonly 12, 24, 48, 96, 192, 384, 768 kS/s, but the rule decides, not that list), and `--capture-rate-hz` only decimates from one of those to a lower one |
| Sound card (rig audio passband) | `listen --device`, `--dial-freq-hz` for absolute frequencies | 48 kHz input only |
| KiwiSDR over the network | `listen --kiwi-host` — any receiver from the public directory at <https://kiwisdr.com/public/> | Network input |
| OpenHPSDR radios: protocol 1 (Hermes-Lite 2, Red Pitaya, QMTech) and protocol 2 (ANAN-class: Hermes, Angelia, Orion, Orion II, Saturn/G2) | `listen --hpsdr-host` or `--hpsdr-mac`, included in every build, no native radio dependency; radios that answer Metis UDP discovery on the LAN are found automatically when no host is set (Hermes-Lite 2 and ANAN-class radios are expected to answer it, emulator only, see [Supported receivers](#supported-receivers)); a Red Pitaya always needs `--hpsdr-host`, because its avahi/mDNS discovery is not implemented. `--hpsdr-protocol auto` (the default) asks the radio which protocol it speaks | A Red Pitaya SDRlab 122-16 needs its receiver server rebuilt first ([DECISIONS/2026-11-24](docs/DECISIONS/2026-11-24-red-pitaya-shipped-hpsdr-binary.md)) and `iq_swap = true` ([DECISIONS/2026-12-15](docs/DECISIONS/2026-12-15-man606-red-pitaya-iq-mirrored.md)) |
| RTL-SDR, Airspy, SDRplay, HackRF, anything SoapySDR drives | `listen --soapy-driver`, feature `soapy` — in the `manta-linux-x86_64-soapy.tar.gz` and `manta-linux-arm64-soapy.tar.gz` release archives ([SoapySDR on Linux x86_64](#soapysdr-on-linux-x86_64), [on Raspberry Pi OS](#soapysdr-on-raspberry-pi-os-arm64)) and the Docker image, **not** in the other archives, the Debian packages or the install line above, and there is no Windows SoapySDR build; from source, needs the SoapySDR system library, then `--features soapy` | SoapySDR needs a rate supported by the receiver that equals 93.75 Hz times a power of two of at least 4. Use `capture_rate_hz` to decimate to a lower channelizer rate. Needs hardware soak |
| SDRplay RSPs through SDRconnect headless or GUI | `[input] type = "sdrconnect"` in a config file; no build feature | Resamples to the next channelizer rate below the server's; built from SDRplay's published WebSocket API |
| Radio programs with a TCI server: ExpertSDR, AetherSDR and others | `[input] type = "tci"` in a config file; no build feature | Listen only; follows the program's dial; built from the published TCI specification |
| RTL-SDR dongles shared by an rtl_tcp server | `[input] type = "rtl_tcp"` in a config file; no build feature | Resamples to the next channelizer rate below the dongle's; built from the rtl-sdr documentation |
| ka9q-radio (radiod) multicast IQ channel: RX-888, Airspy, anything radiod drives | `listen --ka9q-group`; no build feature | Protocol checked against ka9q-radio's docs and headers, not yet against a live radiod |

The source frequency and rate flags end in `-hz`: `--kiwi-freq-hz`,
`--soapy-freq-hz`, `--soapy-rate-hz`, `--hpsdr-freq-hz` and
`--hpsdr-rate-hz`. The older `--kiwi-freq` / `--soapy-freq` /
`--soapy-rate` / `--hpsdr-freq` / `--hpsdr-rate` spellings still work.

### Supported receivers

"verified on hardware" means a dated run passed using the hardware or
recording named in the row. The evidence says whether the run checked
replay, sample delivery or off-air decoding.
"emulator only" means tests passed with a simulated receiver, server or test signal.
"untested" means there is no qualifying pass on record. A partial result may be listed.
If you try an input, [send a hardware report][hardware-report], whether it
worked or not.

| Input | Verification level | Latest passing hardware run (UTC) | Evidence |
|---|---|---|---|
| IQ WAV file replay (`decode`) | verified on hardware | 2026-12-30 [MAN-698 B2 owner replay](https://github.com/HagaleTechnologies/manta/blob/5d482f122b56bb2a89833d970da8d16573821865/docs/DECISIONS/2026-12-29-man698-pre-digit-call-join.md) | The owner replay decoded B2, an off-air stereo IQ WAV of 40 m from CQ WW CW 2025, and passed the B2 false-call check. |
| Audio WAV file replay (`listen --source`) | emulator only | | Generated 48 kHz mono audio WAV fixtures pass. |
| Raw IQ file replay (`decode`, `listen --source`) | verified on hardware | 2026-12-24 [MAN-760 B1 paired replay](https://github.com/HagaleTechnologies/manta/blob/5d482f122b56bb2a89833d970da8d16573821865/docs/DECISIONS/2026-12-24-man760-live-reads-fill-full-blocks.md) | manta replayed the two recorded Red Pitaya bands on a Raspberry Pi 4. |
| Named-pipe IQ (`listen --source <pipe> --source-iq --iq-format`) | verified on hardware | 2026-12-17 [MAN-632 FIFO run](https://github.com/HagaleTechnologies/manta/commit/c42b9699dead5f65648991829cbd46befa21ed40) | Live SDRplay RSP1B IQ via SDRconnect reached `ready: decoding` within two seconds. |
| HPSDR protocol 1, Red Pitaya SDRlab 122-16 (`--hpsdr-host`) | verified on hardware | 2026-12-24 [MAN-760 B1 repeat](https://github.com/HagaleTechnologies/manta/blob/5d482f122b56bb2a89833d970da8d16573821865/docs/DECISIONS/2026-12-24-man760-live-reads-fill-full-blocks.md) | Two 96 kS/s live inputs ran on a Raspberry Pi 4 with zero recorded input loss. Use a rebuilt receiver server and `iq_swap = true`. |
| HPSDR protocol 1, Hermes-Lite 2 and other protocol 1 radios | emulator only | | Simulated protocol 1 radio. |
| HPSDR protocol 2, ANAN-class radios and Red Pitaya | emulator only | | Simulated protocol 2 radio. No protocol 2 hardware run is recorded, and whether the Red Pitaya receiver image speaks protocol 2 is unconfirmed. |
| ka9q-radio (radiod): RX-888 and others (`--ka9q-group`) | emulator only | | Fake radiod replayed IQ over loopback. |
| SDRconnect headless, SDRplay RSPs (`type = "sdrconnect"`) | emulator only | | Simulated SDRconnect server. |
| TCI radio programs, ExpertSDR and AetherSDR (`type = "tci"`) | emulator only | | Simulated TCI server. |
| rtl_tcp server, RTL-SDR dongles (`type = "rtl_tcp"`) | emulator only | | Simulated rtl_tcp server. |
| KiwiSDR over the network (`--kiwi-host`) | verified on hardware | 2026-12-25 [MAN-758 Pi 4 live run](https://github.com/HagaleTechnologies/manta/blob/5d482f122b56bb2a89833d970da8d16573821865/docs/DECISIONS/2026-12-24-man758-kiwi-stream-rate.md) | A public KiwiSDR streamed at 12 kS/s during the five-minute CPU measurement. The run reported no spots. |
| Sound card, rig audio (`--device`) | untested | | Live W1AW copy through 48 kHz rig audio is still outstanding. |
| SoapySDR: RTL-SDR, Airspy, SDRplay, HackRF (`--soapy-driver`) | untested | | An SDRplay RSP1B decoded four callsigns within 6 to 40 Hz of simultaneous RBN spots. Recurring stream failures at 192 kS/s leave stability unproven. |

Verification level applies to the named input and the result in Evidence.
The run column gives the UTC date and a link to the latest documented
passing run for that scope. A blank run cell means the row makes no
hardware claim. The named-pipe row is an example of verified delivery to
the decoder: it proves live IQ reached the decoder, not off-air spots.

[hardware-report]: https://github.com/HagaleTechnologies/manta/issues/new?template=hardware_report.md

### Check that samples reach manta

List inputs, check the selected source, then use `doctor` to assess decoding:

```sh
manta devices
manta check --device "USB Audio"
manta check --config manta.toml --json
manta check capture.wav --source-iq
manta doctor --config manta.toml --duration 10
```

Audio selectors are names matched case-insensitively by substring, not numeric
indexes. `devices` lists input-capable devices without opening a stream. From
a SoapySDR archive (`manta-linux-x86_64-soapy.tar.gz` or
`manta-linux-arm64-soapy.tar.gz`), the Docker image or a `--features soapy`
build, it also lists complete Soapy selector strings for `--soapy-driver`; any other
binary says where to get one. openHPSDR radios are discovered automatically when
no host is set: a Hermes-Lite 2 or an ANAN-class radio answers and connects,
and a Red Pitaya needs `--hpsdr-host HOST`
because its avahi/mDNS discovery is not implemented. `devices` lists each
discovered radio's address, MAC and board type. Pin one with
`--hpsdr-mac AA:BB:CC:DD:EE:FF` or `input.mac`, or use `--hpsdr-host HOST`
to bypass discovery. Frequency and sample rate are still required. Discovery
uses limited broadcast on the default-route LAN; set a host for other subnets.
With a host, manta sends a directed discovery probe to that host only (never a
broadcast) to learn the radio's protocol. KiwiSDR uses `--kiwi-host HOST`. ka9q-radio uses
`--ka9q-group GROUP`, the data group of a radiod IQ channel;
`avahi-browse -rt _rtp._udp` lists them. `devices --json` reports
empty, unavailable and failed enumeration separately; a backend error exits 1
while retaining the other results.

`check [SOURCE]` treats SOURCE as an audio WAV path, equivalent to `--source`.
Audio files must be mono at 48000 Hz; add `--source-iq` for complex stereo IQ.
Only one source selector is accepted. It replaces a configured input wholesale,
just like `run`. With no selector, `check` uses `--config`, then `MANTA_CONFIG`,
then environment/default settings; it does not search for `./manta.toml`.
`manta config check` validates configuration without opening a receiver;
`manta check` opens it and reads samples without decoding, listeners or uplinks.
It validates typed config but does not read unused spot asset files.

The default window is three seconds of delivered samples; `--duration` accepts
1 to 60 seconds. The report shows the actual **stream sample rate** after
resampling and `--capture-rate-hz` decimation, center frequency, passband,
received sample count, input power and a brief per-channel noise-floor estimate.
KiwiSDR's stream rate is 12000 Hz after resampling (24000 with `digital_modes`, or its `capture_rate_hz`), not its native receiver rate.
With `--ka9q-group`, the rate and center frequency are the ones the radiod
channel's status packets report, and the passband is its `low`/`high` filter
edges ([ka9q-radio guide](docs/GUIDES/ka9q-radio.md#6-check-the-stream)).
Power is relative dBFS, not calibrated RF power, dBm or spot SNR. The floor is
the lower quartile in each eligible channel, summarized across the passband.
See the [measurement definition](docs/DECISIONS/2026-10-10-man125-source-diagnostics.md).

Digital silence is reported explicitly and can exit 0 because samples arrived.
It does not prove that an antenna is connected. Empty input or input too short
for a complete channelizer hop has no floor and exits 1; a shorter file with a
measured floor exits 0 and reports its actual duration and end of file. Errors
go to stderr; `--json` emits one report on stdout. A sampling deadline exits 1
and retains any measurements. The deadline is duration plus five seconds after
opening, checked between reads. Native open/read calls can exceed it, so
`--duration` is not a hard wall-clock timeout. No reconnect loop runs.

Audio input errors name the input (as `manta devices` spells it) and the
48000 Hz requirement, and say what to check next. A sound card that delivers
no samples for 5 seconds is an error; one that delivers only exact zeros for
2 seconds gets a `warning: ... is delivering digital silence` line. On macOS
either usually means the microphone permission is denied: allow the app
running manta in System Settings > Privacy & Security > Microphone, quit and
reopen that app, then confirm with `manta check`. See
[MAN-131](docs/DECISIONS/2026-10-11-man131-actionable-errors.md).

Targets Linux (x86-64 and ARM, Raspberry Pi 4 class), macOS, and Windows.
The CPU budget is a full 192 kS/s passband inside one Raspberry Pi 4 core,
enforced by criterion benches.

## Outputs

`manta run --config <file>` starts the telnet server, the JSON/WebSocket
stream and the metrics endpoint together when the file has a `[server]`
table. The outbound uplink starts only if that config also carries at
least one `[[rbn_uplink]]` block. The live-state stream starts only if the
config sets `[server].live_port`.

- **DX cluster telnet server** (`:7300`) — standard login prompt and
  RBN-format `DX de` lines, with enough command grammar (`sh/dx`,
  `set/dx/filter`) for stock clients. This is the RBN/aggregator
  compatibility surface and the supported route into RBN: an RBN Aggregator
  reads it as it reads CW Skimmer Server, following the published CW Skimmer
  and Aggregator manuals. A logger can request the last 30 minutes with
  `sh/dx 30m`; `[server].history_minutes` sets retained history depth
  (default 30). A bare `sh/dx` shows the last 10. See
  [history limits](docs/DECISIONS/2026-10-11-man93-sh-dx-history-window.md).
  A client can ask for CQ spots only, a band list or a minimum SNR on its
  own connection, for example `set/dx/filter cq band 40m,20m snr 10`; the
  SNR is the figure the row shows. See
  [MAN-546](docs/DECISIONS/2026-11-10-man546-telnet-client-filters.md).
- **JSON Lines / WebSocket stream** (`:7301`) — one full-fidelity spot
  object per line; a raw TCP client and a WebSocket client share the
  port. [cqdx](https://cqdx.app) reads it through its node program; see
  [Delivery to cqdx](docs/SPOT-SCHEMA.md#delivery-to-cqdx).
- **Live-state stream** (optional, on `live_port`, for example `:7303`) —
  for dashboards: each band's noise floor and activity every second, each
  track's decoded text and candidate calls, and why each candidate was or
  was not spotted. Off unless `[server].live_port` is set. It has no
  password and carries every track's decoded text, so it listens on
  `127.0.0.1` unless `live_bind_addr` says otherwise. Same raw TCP and
  WebSocket rules as `:7301`; see [docs/LIVE-STATE.md](docs/LIVE-STATE.md).
- **RTTY telnet server** (optional, for example `:7304`). Set
  `[server].rtty_telnet_port` to open a listener reserved for RTTY spots.
  With the setting unset, the listener is off. It serves no spots yet.
  manta recognises RTTY and decodes it to diagnostic text only.
  See the [configuration reference](docs/CONFIG.md#server).
- **Live comparison with the RBN** — with `[rbn_compare]` enabled, manta
  reads RBN's public CW telnet feed and grades each spot `match`,
  `disagree`, `elsewhere`, `none` or `unknown` against what RBN's
  skimmers heard within 3 minutes of it. Each grade is a `spotGrade`
  record on the `:7301` stream and a per-band count on `/metrics`;
  `manta grade` replays a recorded spot log against RBN's daily archive.
  manta only reads the feed: it sends its login callsign and nothing else.
- **Outbound RBN uplink (experimental)** — forwards validated spots to an
  upstream collector as `DX de` lines, with reconnect and multiple
  simultaneous targets. Tested only against manta's own mock collector: RBN
  publishes nothing about what its ingest accepts, so the login and line
  format are manta's assumption, and the uplink ships in dry-run. To reach
  RBN today, let an RBN Aggregator read the telnet server above.
- **PSKReporter (opt-in, public)** — with `[pskreporter] enabled = true`,
  manta reports CQ and beacon spots to pskreporter.info's public map, each
  call at most once per band every 5 minutes. See
  [docs/GUIDES/pskreporter-and-lan-loggers.md](docs/GUIDES/pskreporter-and-lan-loggers.md).
- **WSJT-X UDP for LAN loggers (opt-in)** — a `[[wsjtx_output]]` block sends
  every spot to a LAN address as WSJT-X `Status` and `Decode` messages, so
  loggers that listen for WSJT-X, such as GridTracker, can read them. Same
  [guide](docs/GUIDES/pskreporter-and-lan-loggers.md).
- **Prometheus metrics** (`:7302/metrics`). The endpoint reports spot,
  client, uplink and source-health counters. Input-loss series are absent
  for sources that do not count loss, such as file replays. Absence means
  loss was unmeasured. Per-stage queue depths, spots per minute and a
  spot-confidence histogram are still missing. See [Metrics](docs/METRICS.md).

`run` (alias `listen`) prints a `SPOT:` line on stdout for each confirmed
spot, and decoded text on stderr, one line per track labelled with its track
number, frequency and speed. A `SPOT:` line ends with ` rst=599` when its
track decoded a signal report and ` QRL?` when the station asked whether the
frequency is in use; the JSON stream carries both as `rst`/`qrlQuery` (see
[docs/SPOT-SCHEMA.md](docs/SPOT-SCHEMA.md)). With a `[server]` table the decoded text is off
unless you pass `--decoded-text`, so a service log holds spots and diagnostics
only. Startup messages, warnings and errors also go to stderr, so the two
streams can be captured separately:

```sh
manta run --config manta.toml > spots.log 2> monitor.log
```

If stdout's reader exits early — `manta run --json | head -1` — manta logs
`manta: stdout closed; stopping`, stops as it does for SIGTERM, drains
connected clients and exits 141. `decode`, `doctor`, `oracle`, `soak` and
`status` exit 141 without a message. For `run`/`listen` and these five, a
closed stderr is ignored and never stops or fails the command. Other
commands are not all converted yet: a closed output can still make
`bench`, `calibrate`, `completions`, `config`, `grade`, `health` or `check`
exit 101, and a closed stdout makes `devices` exit 1. Output to a reader
that is still open but not reading waits for it; to stop such a run, send
SIGINT or SIGTERM again at least half a second after the first: that ends
manta at once, without the drain (exit 130 for SIGINT, 143 for SIGTERM). A
stop signal within half a second of the first, such as the copy GNU
`timeout` sends, counts as the same stop request.
See [closed or stalled output](docs/DECISIONS/2026-10-14-man232-closed-and-stalled-output.md).

`decode` prints decoded text on stdout and a measurement summary on stderr.
`run --json` and `decode --json` keep full-precision JSON on stdout. Their
fields, and those of `doctor --json`, are listed in
[docs/CLI-JSON.md](docs/CLI-JSON.md). This terminal output is a debugging
aid, not a stable interface — the servers above are. Human units, report
streams and error conventions are defined in the
[command output style decision](docs/DECISIONS/2026-10-10-man270-cli-output-style.md).

The decode path is deterministic: the same file in produces byte-identical
spot logs out. That is a hard requirement, and CI enforces it with golden
test vectors.

### Outbound RBN uplink

**Experimental.** manta can also log into a spot collector as a client and
forward its own spots there. RBN has not published what its own ingest
accepts, and this uplink has only been tested against a mock collector, so it
may not work against RBN's servers. To get spots into RBN today, run manta's
telnet server behind an RBN Aggregator; the
[secondary-skimmer field-node runbook](docs/RUNBOOKS/secondary-skimmer-field-node.md)
walks through it.

Add one `[[rbn_uplink]]` block per target to the daemon config:

```toml
[server]
station_callsign = "W3XYZ"

[[rbn_uplink]]
enabled = true
target_host = "rbn.example.org"
target_port = 7000
# dry_run defaults to TRUE: manta connects and logs in, so you can verify
# credentials and reachability, but transmits no spots. Set it to false
# only once you actually intend to feed a live target; going live then also
# needs [server] operator_grid set to a 6-character Maidenhead locator.
# dry_run = false
# spot_types defaults to "cq_beacon": only CQ and beacon spots, as RBN
# requires. "all" also sends DE and untyped spots.
# spot_types = "all"
```

Spots an uplink holds back still appear on manta's own telnet and JSON
output; `spot_types` only decides what goes to that target.

What the uplink sends, and each part of that still unverified, is recorded
in
[docs/DECISIONS/2026-10-11-man90-uplink-protocol-verification.md](docs/DECISIONS/2026-10-11-man90-uplink-protocol-verification.md).
The capture that would settle it is described in
[docs/RUNBOOKS/aggregator-rbn-capture.md](docs/RUNBOOKS/aggregator-rbn-capture.md).
That is also why dry-run is the default. manta logs which mode each target is
in at startup.

The uplink can also carry the spots of your own other local decoders. A
`[[skimmer_relay]]` block logs in to another CW skimmer on your network (CW
Skimmer, SkimSrv or a second manta) by telnet and forwards the CW spots it
makes under its own call, such as `W3XYZ-2`. A `[[wsjtx_relay]]` block
listens for WSJT-X or JTDX decodes by UDP (in WSJT-X: Settings > Reporting >
UDP Server) and forwards new FT8/FT4 CQ decodes as digital spots. Relayed
spots go only to `[[rbn_uplink]]`, through its `dry_run`, `spot_types` and
`max_spots_per_minute`; they never appear on manta's own telnet or JSON
output. Both tables are described in [docs/CONFIG.md](docs/CONFIG.md), and the
decision behind them in
[docs/DECISIONS/2026-10-27-man320-relay-local-skimmers-and-wsjtx.md](docs/DECISIONS/2026-10-27-man320-relay-local-skimmers-and-wsjtx.md).

## Status

**Pre-stability alpha, expect breakage.** manta has not cleared its own
M2/M3 acceptance gates ([ROADMAP.md](ROADMAP.md)), and command-line flags,
configuration keys and output formats can change between releases before
1.0. What is true today:

- **Shipped:** the full wideband pipeline — polyphase channelizer,
  noise-floor detector, track manager, decoder pool — with every input
  in [Inputs](#inputs) (files, named pipes, sound card, KiwiSDR, OpenHPSDR,
  SoapySDR, ka9q-radio, SDRconnect, TCI, rtl_tcp), callsign validation (cty.dat,
  SCP, CQ/DE parsing, dedupe), and
  every output surface above.
- **RBN grading.** The hourly grade compares recorded slices with RBN
  spots, and the bench host records one aggregate score per passed build.
  See the [hourly method](docs/DECISIONS/2026-12-20-man643-hourly-grade-bust-rate.md),
  [build trend](docs/DECISIONS/2026-12-22-man676-progress-trend-and-heldout-check.md),
  [held-out results](docs/DECISIONS/2026-12-23-man755-busy-band-recall-ladder.md)
  and [v0.2.0 comparison](docs/DECISIONS/2026-12-26-man825-night-40m-recall-ladder.md).
  The [ROADMAP M3](ROADMAP.md) parity gate remains open. It requires at
  least 80% recall and at most 5% false spots on at least two hours of
  recorded contest-weekend IQ, measured against a co-located RBN spotter.
- **CPU budget.** The [Raspberry Pi 4 run](#raspberry-pi) exceeded its
  limit with 286 sustained tracks. The full 300-track rerun is outstanding.
  The desktop leg of [ROADMAP M2](ROADMAP.md) is also open. See the
  [Mac measurements](docs/DECISIONS/2026-09-02-man18-pi4-cpu-budget-gate.md)
  and the [current test scene](docs/DECISIONS/2026-12-30-man746-cpu-budget-scene-centre.md).
- **Live-SDR soak.** The 24-hour run is outstanding.
- **Known limits:** the classical decoder loses copy under heavy HF
  fading on several golden vectors, and at low SNR the validator still
  admits occasional bogus callsigns from noise. Closing the fading gap is
  classical-DSP work in flight, with ML fusion behind it at M4. The
  outbound RBN uplink is experimental: its login and line format are
  unverified against RBN's real ingest (MAN-90), and it ships dry-run by
  default.
- **Decode engine:** `decode.engine` defaults to `legacy`. A rewritten
  `hsmm` engine (decode-core-v2, `docs/SPEC-decode-core-v2.md`) is
  implemented and reachable via `--engine hsmm`, but its stage-2
  measurement gate (`docs/DECISIONS/2026-09-09-decode-core-v2-stage2-gate.md`)
  came back FAIL on 2026-09-09: real B2/K5TR oracle recall roughly doubles
  over `legacy` (`as_word` 27%→56%, `framed` 13%→32%) but falls short of
  the 60%/40% bar, and most VR/V golden vectors still fail. Not yet a
  default-engine candidate.
- **Measured sensitivity:** `manta bench sensitivity` regenerates recall
  and character error rate against SNR (500 Hz) on synthetic AWGN and
  Watterson-faded signals; the curve at landing is in
  [docs/DECISIONS/2026-10-10-man116-sensitivity-benchmark.md](docs/DECISIONS/2026-10-10-man116-sensitivity-benchmark.md).

[ROADMAP.md](ROADMAP.md) has the milestone breakdown with acceptance
criteria.

## Non-goals

- Not an interactive receiver or panadapter. Use SDR++ or similar for a
  waterfall. manta can feed N1MM+'s Spectrum Display the power spectrum it
  already computes (`[input] spectrum_udp`, MAN-141), but it draws no
  waterfall or band scope itself.
- Not a general digital-mode skimmer. manta decodes FT8 and FT4 when built
  with `--features ftx` and an input sets
  [`digital_modes`](docs/CONFIG.md#input) (MAN-323/MAN-485), publishing CQ
  spots on the JSON stream only; RTTY decoding remains a non-goal, though
  recognising its tones so they never become CW tracks is in scope
  (MAN-314). For now, manta recognises RTTY and decodes it only to
  diagnostic text (`decode --json`), and the optional `rtty_telnet_port`
  serves no spots. It can also forward WSJT-X's FT8/FT4 CQ decodes through
  its uplink (MAN-320).
- Not a cluster network. `manta` relays its own spots, and those of the
  operator's own local skimmers and WSJT-X (MAN-320), to RBN; it takes no
  spots from other stations and serves no relayed spots to clients.
- Not a logger. No QSO state.
- Not a multi-process orchestrator. `manta` is a single Rust binary, not a
  stack of programs to sequence-launch.
- No CW Skimmer-style dual MME/WDM soundcard configuration surface, and no
  CAT/rig control (OmniRig, live rig polling) to align a narrowband
  receiver with the channelizer. `manta` does ingest a local audio device
  (`listen`/`listen --device`, rig-audio passband), and that input mode
  accepts a manually-supplied dial frequency (`--dial-freq-hz`, MAN-34) so
  its spots report an absolute RF frequency rather than a baseband offset
  — entering the dial frequency once, not live rig polling. What remains a
  non-goal is CAT/OmniRig's live rig polling and the legacy Windows
  driver-selection and band-scope-alignment machinery around it, not the
  frequency reference itself. None of this applies to the wideband sources
  (OpenHPSDR/Hermes, SoapySDR, KiwiSDR), which already report their own
  tuned frequency and don't need CAT at all since the channelizer covers
  the whole passband at once.

## Documentation

- [SDRconnect headless setup](docs/GUIDES/sdrconnect.md): run an SDRplay RSP directly through SDRconnect.
- [TCI radio program setup](docs/GUIDES/tci.md): read IQ from ExpertSDR, AetherSDR or another program with a TCI server.
- [rtl_tcp setup](docs/GUIDES/rtl_tcp.md): read an RTL-SDR dongle shared by an rtl_tcp server on another machine.

[docs/README.md](docs/README.md) says where operators, contributors and
researchers each start, and lists every runbook.

**Running a node:** [docs/GUIDES/rbn-node.md](docs/GUIDES/rbn-node.md)
(from install to a running node) · [docs/GUIDES/kiwisdr.md](docs/GUIDES/kiwisdr.md)
(KiwiSDR etiquette) · [docs/GUIDES/raspberry-pi.md](docs/GUIDES/raspberry-pi.md)
(Pi install and service) · [docs/GUIDES/ka9q-radio.md](docs/GUIDES/ka9q-radio.md)
(a ka9q-radio (radiod) channel over multicast) ·
[docs/GUIDES/n1mm-spectrum.md](docs/GUIDES/n1mm-spectrum.md)
(a receiver's spectrum in N1MM+'s Spectrum Display) ·
[docs/GUIDES/pskreporter-and-lan-loggers.md](docs/GUIDES/pskreporter-and-lan-loggers.md)
(spots to PSKReporter and to WSJT-X-aware LAN loggers) ·
[docs/RUNBOOKS/network-exposure.md](docs/RUNBOOKS/network-exposure.md)
(exposing the servers safely) · the "Run it as a node" section above ·
[docs/CONFIG.md](docs/CONFIG.md) (every config key, its default and what
reads it) · [docs/METRICS.md](docs/METRICS.md) (every `/metrics` family,
`/healthz` and `/status`) · [docs/SPOT-SCHEMA.md](docs/SPOT-SCHEMA.md)
(every field of the `:7301` JSON spot stream) ·
[packaging/README.md](packaging/README.md) (running unattended under
systemd, launchd or Docker Compose) ·
[docs/RUNBOOKS/secondary-skimmer-field-node.md](docs/RUNBOOKS/secondary-skimmer-field-node.md)
(a 30-day secondary-skimmer field node behind an RBN Aggregator, MAN-96) ·
`manta <subcommand> --help` for every flag.

**Contributing:** [CONTRIBUTING.md](CONTRIBUTING.md) — setup, build and
test commands, golden-vector rules and the pull request review process ·
[ARCHITECTURE.md](ARCHITECTURE.md) — the nine-crate
workspace, data flow, and the channelizer, decoder, validation and output
design · [docs/DECISIONS/](docs/DECISIONS/) — dated design decisions and
implementation pins · [wiki/INDEX.md](wiki/INDEX.md) — accumulated
gotchas · [CHANGELOG.md](CHANGELOG.md) — changes and the decoder-output
versioning rule.

**Algorithms and research:** [docs/SPEC-decode-core.md](docs/SPEC-decode-core.md) —
channelizer constants, noise-floor estimator, track state machine,
decoder equations, confidence formulas, determinism rules, golden
vectors, config-key table · [ROADMAP.md](ROADMAP.md) — milestones M0 to
M4 with acceptance criteria · `manta bench sensitivity` — the
recall/CER-vs-SNR curve on synthetic signals, regenerable from any build.

## Related projects

- [docs/COMPARISON.md](docs/COMPARISON.md): neutral links to SparkSDR,
  sdroxide, OpenWebRX+/csdr-skimmer and sdrainer — no capability claims
  about any of them (MAN-360).
- [coppa](https://github.com/HagaleTechnologies/coppa): `manta` reuses its
  FFT and its AWGN / Watterson HF channel models for the DSP core and test
  harness.
- **dit**: `manta`'s decoder is the wideband, headless evolution of dit's
  single-channel CW engine.
- [cqdx](https://cqdx.app): `manta`'s JSON spot stream is designed as a
  first-class cqdx ingest source.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for setup, build and test commands,
golden-vector rules, and the pull request review process.

Open an issue or a pull request. Main moves only by PR, CI must be green, and
the golden-vector determinism tests are the bar every decoder change has to
clear. See [SECURITY.md](SECURITY.md) for vulnerability reporting.

When you report a problem, include the output of `manta --version`. It names
the exact commit and the compiled-in features. The published Docker image
names its release commit too: the release build passes it in as the
`MANTA_GIT_SHA` build-arg. A change that alters decoder
output adds a `### Decoder output` entry to [CHANGELOG.md](CHANGELOG.md).

## License

MIT OR Apache-2.0, at your option. Unless you explicitly state otherwise, any
contribution intentionally submitted for inclusion in this project shall be
dual licensed as above, without any additional terms or conditions.

Read the [MIT license](LICENSE-MIT) or the
[Apache-2.0 license](LICENSE-APACHE). The
[contributor guide](CONTRIBUTING.md#license) explains GitHub's license display.

## Keeping the prefix table current

A new prefix must appear in the country table before manta can spot it.
Download AD1C's `cty.dat`, set its path under `[spot]` in your config,
check the config, and restart the daemon:

```sh
sudo curl -fsSL -o /etc/manta/cty.dat https://www.country-files.com/cty/cty.dat
sudoedit /etc/manta/manta.toml
# Under [spot], set cty_path = "/etc/manta/cty.dat"
sudo manta config check --config /etc/manta/manta.toml
# If manta is installed as a systemd service:
sudo systemctl restart manta
```

Use `scp_path` or `--scp` for an updated known-callsign list downloaded
from https://www.supercheckpartial.com/MASTER.SCP. Both settings replace
only their own table and take effect on restart. A missing, unreadable,
non-UTF-8 or empty table stops startup; `config check` catches the same
errors before opening a receiver or binding a port. Its `spot:` line
shows the resolved paths, or `bundled` for a table built into manta.

Config-file paths are relative to that config's directory. Flag values
and `MANTA_SPOT_CTY_PATH` / `MANTA_SPOT_SCP_PATH` are relative to the
working directory; flags override environment values, which override
the file. `decode` accepts flags and config keys but ignores environment
variables and never prints an age warning.

For a systemd config copied into a credentials directory, use absolute
paths for `cty_path`, `scp_path`, `blocklist_path` and `notch_path`. On
macOS, keep the table readable by the service account (`_manta` when
using that account) and restart the launchd service. In Docker, mount
each table read-only at the configured container path and restart the
container. Mounting the config alone does not mount the tables it names.
