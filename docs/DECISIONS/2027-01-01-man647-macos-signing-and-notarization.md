# MAN-647: macOS releases can be signed and notarized

Date: 2027-01-01

The release workflow gains a `sign-macos` job that signs the macOS arm64
binary with a Developer ID Application certificate under the hardened
runtime, notarizes it with Apple, repackages the archive and checks it as a
downloader gets it. It replaces the `manta-macos-arm64` artifact before the
`release` job writes `SHA256SUMS`, attests and publishes. The job is off
behind a reviewed switch, `MACOS_SIGNING_QUALIFIED: 'false'` in
`.github/workflows/release-publish.yml`, until the owner has the Apple
identity and merges the activation change. Until then every release ships
the unsigned macOS archive, and its notes say so in today's words. The
owner's steps are in `docs/RUNBOOKS/release.md`, "Signing and notarizing the
macOS binary (MAN-647)".

The ticket's last line, "the macOS binary runs on a fresh Mac without a
Gatekeeper override", can only be shown on a real Mac with the real Apple
identity. It is proven by the runbook's "Manual check: the macOS archive
opens on a fresh Mac without a Gatekeeper override", run by the owner on the
rehearsal artifact and on the first signed release. Until then that
criterion is unproven.

## Decisions

- **D1. The Raspberry Pi download is `manta-linux-arm64.tar.gz` and
  `manta-linux-arm64.deb`.** MAN-665 made the arm64 archive supported on a
  Raspberry Pi 4 and Pi 5 after this ticket was written
  ([record](2026-12-22-man665-linux-arm64-supported.md)). No Pi-named
  duplicate and no armv7 build: 32-bit Pi OS and Pi Zero are not supported,
  and a second asset with identical bytes would add a checksum line and
  nothing else. `test_release_notes_list_platform_support` pins the notes'
  Pi sentence.
- **D2. Sign in a separate `sign-macos` job on `macos-15`, not in
  `build`.** `build` runs dependency build scripts, and the MAN-80 rule
  keeps signing credentials off those runners. `sign-macos` runs only
  Apple's tools, `tar` and the repository's standard-library Python, and no
  `cargo`, `cross` or `rustup`. The one other program it runs is the built
  `manta --version`, in `verify`, after the credentialed step has cleaned up
  its keychain. `verify` re-hashes the archive afterwards, so a binary that
  rewrote it fails the job. `notarize` refuses a `--binary` that is a
  symlink, so a crafted artifact cannot have `codesign` sign another file.
- **D3. The Apple credentials are environment secrets of a new
  `macos-signing` environment.** Its sole required reviewer is `thagale`,
  with self-review allowed, and it deploys from the `main` branch and `v*`
  tags only. A leaked Developer ID certificate could sign malware in the
  project's name, a higher stake than `ghcr-test-publish`'s any-ref policy
  allows. The rehearsal runs from `main` after the Team ID change merges.
- **D4. A reviewed off switch plus a reviewed Team ID.**
  `MACOS_SIGNING_QUALIFIED` and `MACOS_SIGNING_TEAM_ID` live in the workflow,
  like `ARM64_PGO_QUALIFIED`. The expected signer is pinned in reviewed
  code, so secrets swapped for another team's fail `verify`. There is no
  silent fallback: a run that decided to sign either signs or publishes no
  Release. This replaces the intake default of signing whenever the
  secrets are present, under which missing secrets would silently ship an
  unsigned archive.
- **D5. Notarize with an App Store Connect team API key
  (`notarytool --key`).** The alternative, an Apple ID with an
  app-specific password, is a person's login and needs a two-factor
  prompt. The key can be revoked on its own.
- **D6. Keep `.tar.gz` and do not staple.** A notarization ticket cannot be
  stapled to a bare Mach-O, so the first run needs an internet connection
  to look it up, and the README says so. A `.pkg` or `.dmg` would need a
  Developer ID Installer certificate and new install steps everywhere.
- **D7. Hardened runtime with exactly one entitlement,
  `com.apple.security.device.audio-input`.** Sound-card input uses CoreAudio
  through `cpal`, which the hardened runtime blocks without it. No other
  exception is needed: the binary uses no JIT and links only system
  libraries, which `verify` checks with `otool -L`.
- **D8. Replace the `manta-macos-arm64` artifact with `overwrite: true`.**
  This keeps `build` and its tests unchanged. `release` needs `sign-macos`,
  so it only ever downloads the replaced artifact.
- **D9. `release`'s `if:` uses `!cancelled()` with each need's result
  named.** The implicit `success()` would skip the Release whenever
  `sign-macos` is skipped. `always()` stays banned. The Release runs only
  when the four build and validation needs succeeded and either the run
  signs and `sign-macos` succeeded, or it does not sign and `sign-macos`
  was skipped. An empty decision blocks it.
- **D10. The notes' macOS sentence is a step output keyed on this run's
  decision, not static text.** The notes cannot claim a signature the run
  did not make, and the unsigned text is word for word the text releases
  used before MAN-647.
- **D11. `README.md` and `packaging/README.md` stay unchanged until
  activation.** The activation change swaps in the text below.
  `readme_macos_download_matches_the_signing_switch` makes the swap and the
  switch move together, and
  `macos_signed_section_checks_accept_the_activation_text` checks the text
  below now.
- **D12. The CI gate uses `codesign -vvvv -R=notarized
  --check-notarization`, not `spctl`.** `spctl` reports a bare binary as
  not an app, and whether Gatekeeper is enabled on the hosted runner is
  unknown, so the quarantined `--version` run in `verify` is supporting
  evidence only. The fresh-Mac manual check is the real acceptance test,
  as the clean-Windows check is for MAN-65.
- **D13. The new tests go in `scripts/tests/test_release_checksums.py`.**
  It already runs on the Linux and macOS CI legs; a new module would need
  five wiring edits. `MacosAdHocSignTests` runs only on macOS, in
  `test (macos-latest)`.
- **D14. `gh_eval` moves into `scripts/tests/test_ci_trust_boundary.py`.**
  That file holds the shared workflow-text helpers, and both the PGO and
  the signing truth tables use it. It gains zero-argument status functions
  such as `cancelled()`.
- **D15. Secrets reach the helper through `env:`, never argv.** The one
  exception is `security import -P`, which has no stdin form; GitHub masks
  it, and the job runs no third-party code. No third-party signing action
  is added.
- **D16. This change files no ticket of its own.** The owner's activation
  steps are listed in the runbook. The implementing session filed them as a
  follow-up ticket: "Owner should be able to switch on signed, notarised
  macOS releases once the Apple Developer identity exists".

## Activation text

The activation change replaces the README's `### Unsigned macOS download`
section with this text, with `ABCDE12345` replaced by the real Team ID, and
changes the `### Download a release` link to
`[macOS download steps](#macos-download)`:

````markdown
### macOS download

The Apple Silicon archive, `manta-macos-arm64.tar.gz`, is signed with a
Developer ID certificate of Apple team `ABCDE12345` and notarized by Apple.
From the [Releases page](https://github.com/HagaleTechnologies/manta/releases),
put the archive and `SHA256SUMS` from the same release in one directory.
Run these commands there, in Terminal. The remaining commands run only after
the checksum for your archive passes.

```sh
grep -E '^[[:xdigit:]]{64}  manta-macos-arm64\.tar\.gz$' SHA256SUMS | shasum -a 256 -c &&
tar xzf manta-macos-arm64.tar.gz &&
cd manta-macos-arm64 &&
./manta --version
```

The first run needs an internet connection. A notarization ticket cannot be
stapled to a command-line binary, so macOS looks it up online. Start `manta`
from Terminal: macOS refuses a command-line tool that is double-clicked in
Finder. To check the signer, run `codesign -dv ./manta`. It prints
`TeamIdentifier=ABCDE12345`.

Older releases are not signed or notarized; their release notes say so. For
one of those, run `xattr -dr com.apple.quarantine manta-macos-arm64` after
the checksum passes and before `cd`, or allow it once under System
Settings > Privacy & Security > Open Anyway.
````

`packaging/README.md`'s macOS bullet becomes:

```markdown
- **macOS:** release binaries are signed with a Developer ID and notarized by
  Apple, so a browser download runs from Terminal without a Gatekeeper
  override; the first run needs an internet connection. Older releases that
  are not signed or notarized need `xattr -dr com.apple.quarantine manta-macos-arm64`
  once after unpacking, or System Settings > Privacy & Security > Open Anyway.
  See the [README steps](../README.md#macos-download).
```

The Release notes' macOS sentence switches with the same decision. Unsigned
(today's words):

> macOS builds are not signed or notarized: after the checksum passes, run
> `xattr -dr com.apple.quarantine manta-macos-arm64` on the unpacked folder,
> or allow it once under System Settings > Privacy & Security > Open Anyway
> ([Unsigned macOS download](…/README.md#unsigned-macos-download)).

Signed:

> macOS builds are signed with a Developer ID certificate of Apple team
> `ABCDE12345` and notarized by Apple: after the checksum passes, unpack the
> archive and run `./manta --version` from Terminal, with an internet
> connection the first time so macOS can look up the notarization
> ([macOS download](…/README.md#macos-download)).

## Not run

The implementing container had no Mac and no Apple identity, so these were
not run: `codesign`, `notarytool`, `xattr`, `otool` and `spctl` against a
real signature, a tagged or dispatched workflow run, the GitHub environment
settings, and a Raspberry Pi. The helper's logic is tested against fake
tools on every platform, and `MacosAdHocSignTests` checks the real
`codesign` flags with an ad-hoc signature on the macOS CI leg. The owner's
rehearsal and the fresh-Mac manual check close the rest.
