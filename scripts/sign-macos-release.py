#!/usr/bin/env python3
"""Sign, notarize and verify the macOS release binary (MAN-647).

The release workflow's `sign-macos` job (.github/workflows/release-publish.yml)
runs this on a macOS runner between the `build` job and the `release` job, so
the archive the release checksums and attests already carries the signature:

  notarize  imports the Developer ID Application certificate into a temporary
            keychain, signs the binary in place under the hardened runtime
            with packaging/macos/manta.entitlements, zips it with `ditto` and
            submits it to Apple's notary service with an App Store Connect
            team API key, waiting for the verdict.
  verify    unpacks the repackaged archive as a downloader would get it, marks
            the binary quarantined and checks the signature, the signer's
            team, the hardened runtime, the secure timestamp, the identifier,
            the entitlements, the linked libraries, the notarization and that
            the binary still runs.
  sign      signs a binary with a given identity; `--identity -` signs ad hoc
            (no secure timestamp), which the macOS test leg uses to check the
            flags against the real `codesign`.

The credentials come only from the environment (SECRET_ENV; the certificate
and the API key base64-encoded), never from this script's argv, and no secret
value is printed. The one secret a tool's argv carries is the .p12 password,
for `security import -P`, which has no stdin form (decision D15); the notary
key's contents never reach an argv. A notarization ticket cannot be stapled to a bare Mach-O binary, so
Gatekeeper looks it up online on first run. Tools (`security`, `codesign`,
`ditto`, `xcrun`, `xattr`, `otool`) are called by bare name through PATH.
Tested by scripts/tests/test_release_checksums.py; decisions in
docs/DECISIONS/*-man647-macos-signing-and-notarization.md.

Release tooling only: this script is not itself shipped in the archive.

Exit codes: 0 on success, 1 if a check or tool failed or an input or
credential is missing, 2 on a usage error.
"""
import argparse
import base64
import binascii
import hashlib
import json
import os
import plistlib
import re
import secrets
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time

PROG = "sign-macos-release"
IDENTIFIER = "com.hagaletechnologies.manta"
SECRET_ENV = (
    "APPLE_DEVELOPER_ID_P12",
    "APPLE_DEVELOPER_ID_P12_PASSWORD",
    "APPLE_NOTARY_KEY",
    "APPLE_NOTARY_KEY_ID",
    "APPLE_NOTARY_ISSUER",
)
# Variables holding a base64-encoded file rather than a plain value.
BASE64_ENV = ("APPLE_DEVELOPER_ID_P12", "APPLE_NOTARY_KEY")
TEAM_ID_RE = re.compile(r"^[A-Z0-9]{10}$")
# Every library the signed binary links must be part of macOS itself: a
# Homebrew or bundled dylib would not be on an operator's Mac.
SYSTEM_LIB_PREFIXES = ("/usr/lib/", "/System/Library/")
# What packaging/macos/manta.entitlements must grant, and all it may grant.
ENTITLEMENTS = {"com.apple.security.device.audio-input": True}
ARTIFACT = "manta-macos-arm64"
BINARY_IN_ARCHIVE = ARTIFACT + "/manta"
KEYCHAIN_LOCK_SECONDS = "21600"
NOTARY_TIMEOUT = "30m"
VERSION_TIMEOUT_SECONDS = 60
# `security find-identity -v` lines: `  1) <SHA-1> "<name>"`.
IDENTITY_LINE_RE = re.compile(r'^\s*\d+\)\s+([0-9A-F]{40})\s+"(.*)"\s*$')
# notarytool's plain-text output names the submission as `id: <UUID>`.
SUBMISSION_ID_RE = re.compile(r"\bid:\s*([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})\b")
VERIFY_CHECKS = (
    "signature",
    "authority",
    "team",
    "runtime",
    "timestamp",
    "identifier",
    "entitlements",
    "libraries",
    "notarization",
    "runs",
)


class Failure(Exception):
    """A tool, check, input or credential failed: exit 1."""


class Redactor:
    """Replaces every secret value in text before it is printed."""

    def __init__(self, values=()):
        # Longest first, so a secret containing another is replaced whole.
        self.values = sorted({v for v in values if v}, key=len, reverse=True)

    def __call__(self, text):
        for value in self.values:
            text = text.replace(value, "***")
        return text


def say(message):
    print(f"{PROG}: {message}", flush=True)


def warn(message):
    print(f"{PROG}: {message}", file=sys.stderr, flush=True)


def run(argv, redact=None, check=True, what=None):
    """Run a tool, capturing its output; on failure raise Failure naming the
    tool and its subcommand (never the argv, which may hold a password)."""
    redact = redact or Redactor()
    label = what or " ".join(argv[:2])
    try:
        result = subprocess.run(argv, capture_output=True, text=True)
    except OSError as err:
        raise Failure(f"{argv[0]}: cannot run ({err.strerror or err})") from None
    if check and result.returncode != 0:
        detail = redact((result.stderr or result.stdout or "").strip())
        raise Failure(f"{label} failed (exit {result.returncode})" + (f": {detail}" if detail else ""))
    return result


def write_private(path, data):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as f:
        f.write(data)


def decode_secret(name, value):
    """Decode a base64 secret; the error names the variable, never the value."""
    try:
        data = base64.b64decode("".join(value.split()), validate=True)
    except (binascii.Error, ValueError):
        raise Failure(f"{name} is not valid base64") from None
    if not data:
        raise Failure(f"{name} decodes to nothing")
    return data


def require_regular_file(binary):
    """Refuse a symlink: the binary comes from the build job's artifact, and a link would have
    codesign sign whatever file it points at."""
    if os.path.islink(binary) or not os.path.isfile(binary):
        raise Failure(f"{binary} is not a regular file")


def file_digest(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def sign_binary(binary, entitlements, identity, keychain=None, redact=None):
    """Sign `binary` in place under the hardened runtime, then verify it."""
    argv = ["codesign", "--force", "--options", "runtime"]
    # An ad-hoc signature carries no secure timestamp.
    argv.append("--timestamp=none" if identity == "-" else "--timestamp")
    argv += ["--entitlements", entitlements, "--identifier", IDENTIFIER]
    if keychain is not None:
        argv += ["--keychain", keychain]
    argv += ["--sign", identity, binary]
    run(argv, redact, what="codesign (sign)")
    run(["codesign", "--verify", "--strict", "--verbose=2", binary], redact, what="codesign --verify")


def keychain_search_list():
    out = run(["security", "list-keychains", "-d", "user"]).stdout
    return [line.strip().strip('"') for line in out.splitlines() if line.strip()]


def pick_identity(keychain, team_id):
    """The SHA-1 and name of the keychain's one Developer ID Application
    identity for `team_id`; anything else is a failure."""
    out = run(["security", "find-identity", "-v", "-p", "codesigning", keychain]).stdout
    found = [m.groups() for m in map(IDENTITY_LINE_RE.match, out.splitlines()) if m]
    if not found:
        raise Failure("the certificate in APPLE_DEVELOPER_ID_P12 holds no valid code-signing identity")
    if len(found) != 1:
        raise Failure(f"expected exactly one code-signing identity in APPLE_DEVELOPER_ID_P12, found {len(found)}")
    sha1, name = found[0]
    expected = re.compile(r"^Developer ID Application: .+ \(" + re.escape(team_id) + r"\)$")
    if not expected.match(name):
        raise Failure(f"identity {name!r} is not a Developer ID Application identity of team {team_id}")
    return sha1, name


def submit(zip_path, key_path, key_id, issuer, redact):
    """Submit to the notary service and wait; raise Failure unless Accepted."""
    auth = ["--key", key_path, "--key-id", key_id, "--issuer", issuer]
    result = run(["xcrun", "notarytool", "submit", zip_path] + auth
                 + ["--wait", "--timeout", NOTARY_TIMEOUT, "--output-format", "json"],
                 redact, check=False)
    submission, status = None, None
    try:
        data = json.loads(result.stdout)
    except ValueError:
        data = None
    if isinstance(data, dict):
        submission, status = data.get("id"), data.get("status")
    else:
        found = SUBMISSION_ID_RE.search(result.stdout or "")
        submission = found.group(1) if found else None
    if submission:
        say(redact(f"notary submission id: {submission}"))
    say(redact(f"notary status: {status if status is not None else 'unknown (output was not JSON)'}"))
    if result.returncode == 0 and status == "Accepted":
        return
    if result.stderr.strip():
        warn(redact(result.stderr.strip()))
    if submission:
        log = run(["xcrun", "notarytool", "log", str(submission)] + auth, redact, check=False)
        warn("notary log:")
        warn(redact((log.stdout + log.stderr).strip()) or "(empty)")
    raise Failure(f"notarization was not accepted (notarytool exit {result.returncode}, status {status})")


def notarize(binary, entitlements, team_id):
    missing = [name for name in SECRET_ENV if not os.environ.get(name)]
    if missing:
        raise Failure("missing credential(s): " + ", ".join(missing))
    for path in (binary, entitlements):
        if not os.path.isfile(path):
            raise Failure(f"missing input: {path}")
    require_regular_file(binary)
    values = {name: os.environ[name] for name in SECRET_ENV}
    decoded = {name: decode_secret(name, values[name]) for name in BASE64_ENV}
    key_text = decoded["APPLE_NOTARY_KEY"].decode("utf-8", "replace")
    keychain_password = secrets.token_hex(32)
    redact = Redactor(list(values.values()) + [key_text, keychain_password]
                      + [l.strip() for l in key_text.splitlines() if len(l.strip()) >= 8])

    scratch = tempfile.mkdtemp(prefix="manta-sign-")  # 0700
    keychain = os.path.join(scratch, "manta-signing.keychain-db")
    previous, created, search_changed, completed = None, False, False, False
    try:
        p12_path = os.path.join(scratch, "developer-id.p12")
        key_path = os.path.join(scratch, "notary-key.p8")
        write_private(p12_path, decoded["APPLE_DEVELOPER_ID_P12"])
        write_private(key_path, decoded["APPLE_NOTARY_KEY"])

        previous = keychain_search_list()
        run(["security", "create-keychain", "-p", keychain_password, keychain], redact)
        created = True
        run(["security", "set-keychain-settings", "-lut", KEYCHAIN_LOCK_SECONDS, keychain], redact)
        run(["security", "unlock-keychain", "-p", keychain_password, keychain], redact)
        run(["security", "import", p12_path, "-k", keychain, "-f", "pkcs12",
             "-P", values["APPLE_DEVELOPER_ID_P12_PASSWORD"], "-T", "/usr/bin/codesign"], redact)
        run(["security", "set-key-partition-list", "-S", "apple-tool:,apple:,codesign:",
             "-s", "-k", keychain_password, keychain], redact)
        run(["security", "list-keychains", "-d", "user", "-s", keychain] + previous, redact)
        search_changed = True

        sha1, name = pick_identity(keychain, team_id)
        say(redact(f"signing identity: {name}"))
        sign_binary(binary, entitlements, sha1, keychain, redact)
        say(f"signed {binary} as {IDENTIFIER} with the hardened runtime")

        zip_path = os.path.join(scratch, "manta-notarize.zip")
        run(["ditto", "-c", "-k", "--keepParent", binary, zip_path], redact)
        submit(zip_path, key_path, values["APPLE_NOTARY_KEY_ID"], values["APPLE_NOTARY_ISSUER"], redact)
        say("notarization accepted")
        completed = True
    finally:
        problems = []
        if search_changed:
            try:
                run(["security", "list-keychains", "-d", "user", "-s"] + previous, redact)
            except Failure as err:
                problems.append(f"restoring the keychain search list: {err}")
        if created:
            try:
                run(["security", "delete-keychain", keychain], redact)
            except Failure as err:
                problems.append(f"deleting the temporary keychain: {err}")
        shutil.rmtree(scratch, ignore_errors=True)
        if os.path.exists(scratch):
            problems.append(f"removing {scratch}")
        for problem in problems:
            warn("cleanup failed: " + problem)
        if problems and completed:  # never mask the failure that is already propagating
            raise Failure("cleanup failed")


def extract(archive, dest):
    try:
        with tarfile.open(archive, "r:gz") as tar:
            if hasattr(tarfile, "data_filter"):
                tar.extractall(dest, filter="data")
            else:  # Python without extraction filters: refuse unsafe members ourselves
                for member in tar.getmembers():
                    target = os.path.realpath(os.path.join(dest, member.name))
                    if not (member.isfile() or member.isdir()) or \
                            not target.startswith(os.path.realpath(dest) + os.sep):
                        raise Failure(f"{archive}: unsafe member {member.name!r}")
                tar.extractall(dest)
    except (tarfile.TarError, OSError) as err:
        raise Failure(f"{archive}: cannot unpack ({err})") from None


def display_fields(text):
    """`key=value` lines of `codesign -d --verbose=4` output, in order."""
    fields = []
    for line in text.splitlines():
        key, sep, value = line.partition("=")
        if sep:
            fields.append((key.strip(), value.strip()))
    return fields


def verify_binary(binary, team_id):
    """Run every check; return {check: None if it passed, else the reason}."""
    results = {}
    results["signature"] = None if run(
        ["codesign", "--verify", "--strict", "--verbose=2", binary], check=False).returncode == 0 \
        else "codesign --verify --strict failed"

    shown = run(["codesign", "-d", "--verbose=4", binary], check=False)
    fields = display_fields(shown.stderr + "\n" + shown.stdout)
    values = {}
    for key, value in fields:
        values.setdefault(key, value)
    dev_id = re.compile(r"^Developer ID Application: .+ \(" + re.escape(team_id) + r"\)$")
    if shown.returncode != 0:
        for check in ("authority", "team", "runtime", "timestamp", "identifier"):
            results[check] = f"codesign -d failed (exit {shown.returncode})"
    else:
        authority = values.get("Authority")
        results["authority"] = None if authority and dev_id.match(authority) else \
            f"first Authority= is {authority!r}, not Developer ID Application: ... ({team_id})"
        team = values.get("TeamIdentifier")
        results["team"] = None if team == team_id else f"TeamIdentifier={team}, not {team_id}"
        flags = None
        for key, value in fields:
            m = re.search(r"\bflags=0x[0-9a-fA-F]+\(([^)]*)\)", key + "=" + value)
            if m:
                flags = m.group(1)
                break
        names = set((flags or "").split(","))
        results["runtime"] = None if "runtime" in names and "adhoc" not in names else \
            f"flags=({flags}) must include runtime and not adhoc"
        results["timestamp"] = None if values.get("Timestamp") else "no secure Timestamp= line"
        ident = values.get("Identifier")
        results["identifier"] = None if ident == IDENTIFIER else f"Identifier={ident}, not {IDENTIFIER}"

    ents = run(["codesign", "-d", "--entitlements", "-", "--xml", binary], check=False)
    start = ents.stdout.find("<?xml")
    if start < 0:
        start = ents.stdout.find("<plist")
    try:
        granted = plistlib.loads(ents.stdout[start:].encode("utf-8")) if ents.returncode == 0 and start >= 0 else None
    except Exception:  # plistlib raises several parser errors
        granted = None
    ok = isinstance(granted, dict) and granted == ENTITLEMENTS and all(type(v) is bool for v in granted.values())
    results["entitlements"] = None if ok else f"entitlements are {granted!r}, not {ENTITLEMENTS!r}"

    libs = run(["otool", "-L", binary], check=False)
    linked = [line.strip().split(" (")[0] for line in libs.stdout.splitlines()[1:] if line.strip()]
    foreign = [lib for lib in linked if not lib.startswith(SYSTEM_LIB_PREFIXES)]
    if libs.returncode != 0 or not linked:
        results["libraries"] = f"otool -L failed (exit {libs.returncode}) or listed no libraries"
    else:
        results["libraries"] = None if not foreign else "links non-system libraries: " + ", ".join(foreign)

    notarized = run(["codesign", "-vvvv", "-R=notarized", "--check-notarization", binary], check=False)
    results["notarization"] = None if notarized.returncode == 0 else \
        f"codesign --check-notarization failed (exit {notarized.returncode})"

    try:
        ran = subprocess.run([binary, "--version"], capture_output=True, text=True, timeout=VERSION_TIMEOUT_SECONDS)
        results["runs"] = None if ran.returncode == 0 and ran.stdout.startswith("manta ") else \
            f"--version exited {ran.returncode} and printed {ran.stdout.strip()[:80]!r}"
    except (OSError, subprocess.TimeoutExpired) as err:
        results["runs"] = f"--version did not run: {err}"
    return results


def verify(archive, team_id):
    if not os.path.isfile(archive):
        raise Failure(f"missing input: {archive}")
    # The `runs` check executes the binary; the archive the job uploads next must be the one
    # these checks unpacked, so its digest is compared again after them.
    digest = file_digest(archive)
    scratch = tempfile.mkdtemp(prefix="manta-verify-")
    try:
        extract(archive, scratch)
        binary = os.path.join(scratch, *BINARY_IN_ARCHIVE.split("/"))
        if os.path.islink(binary) or not os.path.isfile(binary):
            raise Failure(f"{archive} has no {BINARY_IN_ARCHIVE}")
        # As a browser download would carry it (flags;hex time;agent;).
        run(["xattr", "-w", "com.apple.quarantine", f"0081;{int(time.time()):08x};Safari;", binary],
            what="xattr -w com.apple.quarantine")
        results = verify_binary(binary, team_id)
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    if file_digest(archive) != digest:
        raise Failure(f"{archive} changed while it was being verified")
    failed = [check for check in VERIFY_CHECKS if results.get(check) is not None]
    for check in VERIFY_CHECKS:
        if results.get(check) is None:
            print(f"OK {check}", flush=True)
        else:
            print(f"FAIL {check}: {results[check]}", flush=True)
    if failed:
        raise Failure(f"{archive}: {len(failed)} check(s) failed: " + ", ".join(failed))
    say(f"{archive}: every check passed")


def team_id(value):
    if not TEAM_ID_RE.match(value):
        raise argparse.ArgumentTypeError(f"must be a 10-character Apple Team ID ([A-Z0-9]{{10}}), got {value!r}")
    return value


def parse_args(argv):
    p = argparse.ArgumentParser(prog=PROG, description="Sign, notarize and verify the macOS release binary.")
    sub = p.add_subparsers(dest="command", required=True)
    s = sub.add_parser("sign", help="sign a binary in place with the hardened runtime")
    s.add_argument("--binary", required=True)
    s.add_argument("--entitlements", required=True)
    s.add_argument("--identity", required=True, help="a signing identity, or - for an ad-hoc signature")
    n = sub.add_parser("notarize", help="sign with the Developer ID from the environment and notarize")
    n.add_argument("--binary", required=True)
    n.add_argument("--entitlements", required=True)
    n.add_argument("--team-id", required=True, type=team_id)
    v = sub.add_parser("verify", help="check a release archive as a downloader gets it")
    v.add_argument("--archive", required=True)
    v.add_argument("--team-id", required=True, type=team_id)
    return p.parse_args(argv)


def main(argv=None):
    args = parse_args(argv)
    try:
        if args.command == "sign":
            for path in (args.binary, args.entitlements):
                if not os.path.isfile(path):
                    raise Failure(f"missing input: {path}")
            require_regular_file(args.binary)
            sign_binary(args.binary, args.entitlements, args.identity)
            say(f"signed {args.binary} as {IDENTIFIER}")
        elif args.command == "notarize":
            notarize(args.binary, args.entitlements, args.team_id)
        else:
            verify(args.archive, args.team_id)
    except Failure as err:
        warn(str(err))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
