# 2026-12-14 — MAN-599: rustls uses the aws-lc-rs crypto provider

## Context

MAN-318 (D4, `2026-10-27-man318-callsign-lookup.md`) took `ureq`'s `rustls`
feature, which then meant rustls with the ring provider. Two upstream changes
moved under it:

- ureq 3.6.0 switched its `rustls` feature from ring to aws-lc-rs (ureq #1248),
  for hybrid post-quantum key exchange.
- rustls 0.23.48 deprecates `rustls::crypto::ring::default_provider` ("no
  support for post-quantum algorithms").

Dependabot's ureq 3.6.0 bump (#648) failed every test leg: the two hermetic
test TLS servers (`list_http.rs` `tls_serve`, `tests/list_refresh.rs`
`TlsListServer::start`) called the deprecated ring provider under
`-D warnings`. #648 landed with ureq held at 3.5.1 and `#[allow(deprecated)]`
on both servers. The next minor-and-patch group (#658, 2026-12-15) then moved
the lockfile to ureq 3.6.0 under the old `3.5` requirement, so main's client
already ran on aws-lc-rs while both test servers stayed on the deprecated ring
provider and the rustls dev-dependency still pulled ring in.

## Decision

Decided by the owner on 2026-12-14: adopt aws-lc-rs, provided every release
target builds; fall back to ring only if one cannot.

- `ureq = "3.6"` with its `rustls` feature, so the client uses aws-lc-rs and
  a lockfile can no longer fall back to a ring-backed 3.5.
- Both test TLS servers use `rustls::crypto::aws_lc_rs::default_provider()`;
  the `#[allow(deprecated)]` attributes are gone. Client and server use the
  same provider, as before.
- manta-cli's `rustls` dev-dependency takes `aws_lc_rs` instead of `ring`.

This supersedes MAN-318's choice of ring (D4). MAN-318's note that ring
compiles C under `+crt-static` on Windows now applies to aws-lc-sys; the
release workflow's static-CRT assertion stays the guard.

## Why

- **Ecosystem default.** aws-lc-rs is rustls's default provider and, since 3.6,
  ureq's. Staying on ring means opting out of both with `rustls-no-provider`
  and setting the provider on every `TlsConfig` by hand.
- **Post-quantum key exchange.** aws-lc-rs offers the hybrid X25519MLKEM768
  group; ring has no post-quantum algorithms.
- **ring's provider is deprecated** in rustls 0.23.48, so keeping it means
  carrying `#[allow(deprecated)]` and waiting for removal.

The cost is a C build: aws-lc-sys compiles AWS-LC, and the lockfile gains
aws-lc-rs, aws-lc-sys, cmake, dunce and jobserver. `cargo deny check` passes
with no `deny.toml` edit: aws-lc-sys declares `ISC AND (Apache-2.0 OR ISC) AND
Apache-2.0 AND MIT AND BSD-3-Clause AND ...` (its OpenSSL-derived code is
covered by those terms) and aws-lc-rs `ISC AND (Apache-2.0 OR ISC)`, all
already allowed.

## Evidence

Release Publish dispatched on the branch in its non-publishing mode
(`publish=false`; the Release, `:latest` and tag-push image jobs run only on a
`push` event): run 49288692681
(https://github.com/HagaleTechnologies/manta/actions/runs/49288692681), at
`0655e9f9`. Nothing was published.

| Job | Target / runner | Result |
|---|---|---|
| build | x86_64-pc-windows-msvc, windows-latest, `+crt-static` | success |
| build | x86_64-unknown-linux-gnu, ubuntu-latest, cross | success |
| build | aarch64-unknown-linux-gnu, ubuntu-latest, cross | success |
| build | x86_64-apple-darwin, macos-15-intel | success |
| build | aarch64-apple-darwin, macos-15 | success |
| build-soapy | x86_64 Linux, SoapySDR | success |
| build-soapy-arm64 | aarch64 Linux, SoapySDR | success |
| validate-tag | — | success |
| docker-build-dispatch | Docker image | failure, unrelated (below) |
| release, publish-latest, docker-publish-release | — | skipped (`publish=false`) |

Every release binary target built with aws-lc-sys, including the Windows
static-CRT leg, so the ring fallback was not needed.

**Runner move.** The first dispatch (run 49287614226, at `fdddb2d1`) had its
aarch64-apple-darwin leg cancelled on `macos-14` with the annotation "The
configuration 'macos-14-arm64-us-default' is not supported". That leg now runs on `macos-15`
(`release-publish.yml`); the run above is on the new runner.

**Unrelated Docker failure (MAN-604).** `docker-build-dispatch` failed with
`failed to get coppa-dsp as a dependency of package manta-dsp`: manta pins
coppa-dsp to a coppa commit (`f8a4d16d`) that is not on coppa's main. That pin
was already on main before this branch and does not touch TLS; it is tracked
in MAN-604 and is not fixed here.

Locally (macOS arm64, toolchain 1.98.0, after merging main at `f1e85f06`):
`cargo deny --locked check` (advisories, bans, licenses, sources ok; no
`deny.toml` change), `cargo clippy --workspace --all-targets --locked -- -D
warnings` (clean), and `cargo test -p manta-cli --locked` (1824 passed, 0
failed, 22 ignored).

## Notes

- `ring` stays listed in `Cargo.lock` but is never built: rustls-webpki's
  `alloc` feature names `ring?/alloc`, and Cargo's lockfile resolver records
  weak (`?`) optional dependencies whether or not they are enabled.
  `cargo tree -i ring --all-features --target all` prints nothing.
- If aws-lc-sys ever fails to build on a release target, the fallback is
  MAN-599's ring path: ureq's `rustls-no-provider` + `rustls-webpki-roots`,
  with the ring provider set on every ureq `TlsConfig` (`qrz.rs`,
  `list_http.rs`).
