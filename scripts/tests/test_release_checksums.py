"""Tests for the release job: SHA256SUMS and provenance (MAN-80), notes and image-failure recovery (MAN-298),
and MAN-647's macOS signing and notarization (scripts/sign-macos-release.py against fake Apple tools).

stdlib unittest only; workflows are read as text through test_ci_trust_boundary.py's helpers. The
static tests pin the release job's permissions and step order; the executed tests run the job's own
checksum step against fake archives and then the operator commands docs/RUNBOOKS/release.md prints.
Run: python3 -m unittest scripts.tests.test_release_checksums -v
"""
import base64
import fnmatch
import hashlib
import importlib.util
import json
import os
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
_spec = importlib.util.spec_from_file_location("_ci_workflow_text", os.path.join(HERE, "test_ci_trust_boundary.py"))
wf = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(wf)

WORKFLOW = "release-publish.yml"
RELEASE_WORKFLOWS = ("release-publish.yml",)
RELEASE_PERMISSIONS = {"contents": "write", "id-token": "write", "attestations": "write"}
SIGNING_SCOPE = re.compile(r"^\s*(id-token|attestations)\s*:|write-all")
PINNED_ATTEST = re.compile(r"^actions/attest-build-provenance@[0-9a-f]{40} # v[0-9]+\.[0-9]+\.[0-9]+$")
DECISION_PATH_RE = re.compile(r"docs/DECISIONS/[0-9]{4}-[0-9]{2}-[0-9]{2}-man80-[A-Za-z0-9._-]*?\.md")
RUNBOOK = "docs/RUNBOOKS/release.md"
RUNBOOK_HEADING = "## Verifying a downloaded release"
RUNBOOK_LINK = RUNBOOK + "#verifying-a-downloaded-release"
RETRY_HEADING = "## If the image publish fails"
# MAN-647: the runbook's macOS signing steps, the decision record the workflow cites, and the
# fresh-Mac check that is the ticket's real acceptance test.
MAN647_DECISION_PATH_RE = re.compile(r"docs/DECISIONS/[0-9]{4}-[0-9]{2}-[0-9]{2}-man647-[A-Za-z0-9._-]*?\.md")
MAN647_RUNBOOK_SECRETS = ("APPLE_DEVELOPER_ID_P12", "APPLE_DEVELOPER_ID_P12_PASSWORD", "APPLE_NOTARY_KEY",
                          "APPLE_NOTARY_KEY_ID", "APPLE_NOTARY_ISSUER")
MAN647_REHEARSAL = ("gh workflow run release-publish.yml --repo HagaleTechnologies/manta --ref main"
                    " -f publish=false -f sign_macos=true")
MAN647_MANUAL_CHECK_HEADING = "## Manual check: the macOS archive opens on a fresh Mac without a Gatekeeper override"
# The release's six archives: the build matrix's four, build-soapy's one (MAN-82) and
# build-soapy-arm64's one (MAN-539); sorted under any collation.
ARCHIVES = (
    "manta-linux-arm64-soapy.tar.gz",
    "manta-linux-arm64.tar.gz",
    "manta-linux-x86_64-soapy.tar.gz",
    "manta-linux-x86_64.tar.gz",
    "manta-macos-arm64.tar.gz",
    "manta-windows-x86_64.zip",
)
# MAN-540: build's two Linux legs also upload <artifact>.deb in the same artifact, so the release
# job publishes, checksums and attests eight files. Sorted in byte order, which is not every locale's
# collation order, so ChecksumStepExecutionTests.run_step runs the step under LC_ALL=C.
DEBS = ("manta-linux-arm64.deb", "manta-linux-x86_64.deb")
RELEASE_FILES = tuple(sorted(ARCHIVES + DEBS))
DOWNLOADED = "manta-linux-x86_64.tar.gz"
DOWNLOADED_DEB = "manta-linux-x86_64.deb"
# MAN-82: the jobs whose `manta-*` uploads the release job publishes, and the jobs it must not wait for.
ARCHIVE_PRODUCERS = ("build", "build-soapy", "build-soapy-arm64", "sign-macos")
IMAGE_JOBS = ("docker-publish-release", "docker-build-dispatch", "publish-latest")
SOAPY_ARCHIVE = "manta-linux-x86_64-soapy.tar.gz"
SOAPY_ARM64_ARCHIVE = "manta-linux-arm64-soapy.tar.gz"
# The commands the runbook gives operators; the executed tests below run exactly these.
LINUX_CHECK = "sha256sum -c --ignore-missing SHA256SUMS"
MACOS_CHECK = "shasum -a 256 -c --ignore-missing SHA256SUMS"
ATTEST_FLAGS = (
    "gh attestation verify ",
    "--repo HagaleTechnologies/manta",
    "--source-ref refs/tags/",
    "--signer-workflow HagaleTechnologies/manta/.github/workflows/release-publish.yml",
)
EXPR = re.compile(r"\$\{\{")
# Decision D7 (2026-09-06 broad review), MAN-298: what the notes of every release must say until
# manta clears its M2/M3 acceptance gates. Compared lowercased and whitespace-normalised.
D7_PHRASE = "pre-stability alpha, expect breakage"
# gh before 2.102.0 matched --source-ref case-insensitively and --signer-workflow as a prefix
# (GHSA-4mq3-hpgx-9cx8, GHSA-wjmr-j3rp-mh2g), so the runbook's guard must stop the verify for these.
GH_TOO_OLD = ("2.101.9", "2.99.0", "1.150.0", "DEV")
GH_NEW_ENOUGH = ("2.102.0", "2.110.1", "3.0.0")
FAKE_GH = """#!/bin/sh
if [ "$1" = "--version" ]; then
  printf 'gh version %s (2026-09-30)\\nhttps://github.com/cli/cli/releases/latest\\n' "$FAKE_GH_VERSION"
  exit 0
fi
echo "VERIFY RAN: $*"
"""


def executable(body):
    """A run: body without its shell comment lines."""
    return "\n".join(wf.code_lines(body or ""))


def release_steps():
    return wf.steps(wf.job_block(wf.read(WORKFLOW), "release"))


def uses(step):
    return wf.field(step, "uses") or ""


def with_field(step, key):
    block = wf.sub(step, "with")
    return None if block is None else wf.field(block, key)


def checksum_step():
    found = [s for s in release_steps() if "sha256sum" in executable(wf.run_body(s))]
    if len(found) != 1:
        raise AssertionError(f"{WORKFLOW} release job: expected one step running sha256sum, found {len(found)}")
    return found[0]


def index_where(steps, pred, what):
    found = [i for i, s in enumerate(steps) if pred(s)]
    if len(found) != 1:
        raise AssertionError(f"{WORKFLOW} release job: expected one {what} step, found {len(found)}")
    return found[0]


def publish_step():
    """The release job's softprops/action-gh-release step."""
    steps = release_steps()
    return steps[index_where(steps, lambda s: uses(s).startswith("softprops/action-gh-release@"), "Release")]


def fenced_commands(text):
    """Command lines of the ```sh / ```console blocks in text, `\\` continuations joined and a
    leading `$ ` prompt dropped."""
    commands, pending = [], ""
    for block in re.findall(r"^```(?:sh|console)\n(.*?)^```$", text, re.M | re.S):
        for line in block.splitlines():
            line = line.strip()
            if line.endswith("\\"):
                pending += line[:-1] + " "
                continue
            commands.append((pending + line).removeprefix("$ "))
            pending = ""
    return commands


def gnu_sha256sum():
    """Path of a GNU coreutils sha256sum, or None (macOS's BSD sha256sum is not the release runner's)."""
    exe = shutil.which("sha256sum")
    if exe is None:
        return None
    try:
        out = subprocess.run([exe, "--version"], capture_output=True, text=True).stdout
    except OSError:
        return None
    return exe if "GNU coreutils" in out else None


def archive_bytes(name):
    return f"fake {name} payload\n".encode("utf-8") + bytes(range(256))


def sums_text(names, data=archive_bytes):
    """The sha256sum text format: '<hex>  <name>' per file, in the order given."""
    return "".join(f"{hashlib.sha256(data(n)).hexdigest()}  {n}\n" for n in names)


def write_file(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)


def run(cmd, cwd, env=None):
    return subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True)


# A second class named OperatorDocsTests further down used to replace this one, so this test
# never ran. MAN-647 (AC11) relies on it, so it has its own name.
class ReadmeDownloadStatusTests(unittest.TestCase):
    def test_readme_download_statuses(self):
        with open(os.path.join(ROOT, "README.md"), encoding="utf-8") as file:
            readme = file.read()
        table = readme.split("### Download a release", 1)[1].split("On Linux,", 1)[0]
        rows = [line for line in table.splitlines() if line.startswith("| ") and "`manta-" in line]
        expected = {
            "manta-linux-x86_64.tar.gz": "Supported",
            "manta-linux-arm64.tar.gz": "Supported",
            "manta-macos-arm64.tar.gz": "Supported",
            "manta-windows-x86_64.zip": "Supported",
            "manta-linux-x86_64-soapy.tar.gz": "Supported",
            "manta-linux-arm64-soapy.tar.gz": "Experimental",
            "manta-linux-x86_64.deb": "Supported",
            "manta-linux-arm64.deb": "Experimental",
        }
        actual = {re.search(r"`(manta-[^`]+)`", row).group(1): row.split("|")[-2].strip() for row in rows}
        self.assertEqual(actual, expected)
        self.assertEqual(set(actual), set(RELEASE_FILES))
        self.assertIn("[Report your results][hardware-report]", table)
        self.assertRegex(readme, r"(?m)^\[hardware-report\]: https://github.com/HagaleTechnologies/manta/issues/new\?template=hardware_report\.md$")


class ReleaseJobTests(unittest.TestCase):
    def test_release_job_permissions_are_exactly_contents_id_token_and_attestations(self):
        job = wf.job_block(wf.read(WORKFLOW), "release")
        self.assertEqual(wf.field(job, "permissions"), "", "permissions must be a mapping, not write-all")
        perms = {}
        for line in wf.code_lines(wf.sub(job, "permissions")[1:]):
            if line.strip():
                key, _, value = line.strip().partition(":")
                perms[key.strip()] = value.strip()
        self.assertEqual(perms, RELEASE_PERMISSIONS)

    def test_steps_run_download_checksum_attest_then_release(self):
        steps = release_steps()
        download = index_where(steps, lambda s: uses(s).startswith("actions/download-artifact@"), "download")
        checksum = index_where(steps, lambda s: "sha256sum" in executable(wf.run_body(s)), "sha256sum")
        attest = index_where(steps, lambda s: uses(s).startswith("actions/attest"), "attest")
        publish = index_where(steps, lambda s: uses(s).startswith("softprops/action-gh-release@"), "Release")
        self.assertEqual(with_field(steps[download], "path"), "dist")
        self.assertEqual(with_field(steps[download], "merge-multiple"), "true")
        # Only the build legs' archives: docker/build-push-action's `*.dockerbuild` build record is
        # a run artifact too, and must not be checksummed, attested or published.
        self.assertEqual(with_field(steps[download], "pattern"), "manta-*")
        self.assertLess(download, checksum)
        self.assertLess(checksum, attest, "SHA256SUMS must exist before it is attested")
        self.assertLess(attest, publish, "fail closed: attest before the Release exists")

    def test_download_pattern_keeps_every_build_archive(self):
        text = wf.read(WORKFLOW)
        build = wf.job_block(text, "build")
        names = re.findall(r"^\s*(?:- )?artifact:\s*(\S+)\s*$", "\n".join(wf.code_lines(build)), re.M)
        # MAN-761's pinned arm64 baseline (`pgo-arm64-baseline`, outside the `manta-*` download
        # pattern) is a measurement input, never a release asset.
        uploads = [s for s in wf.steps(build) if uses(s).startswith("actions/upload-artifact@")
                   and with_field(s, "name") != "pgo-arm64-baseline"]
        self.assertEqual(len(uploads), 1)
        self.assertEqual(with_field(uploads[0], "name"), "${{ matrix.artifact }}")
        # MAN-540: the build upload's path list, so a leg's .deb reaches the release job.
        paths = [p.strip() for p in wf.sub(wf.sub(uploads[0], "with"), "path")[1:] if p.strip()]
        self.assertIn("${{ matrix.artifact }}.deb", paths)
        files = []
        for name in names:
            files.append(name + (".zip" if "windows" in name else ".tar.gz"))
            if name.startswith("manta-linux-"):
                files.append(name + ".deb")
        # MAN-82, MAN-539: build-soapy and build-soapy-arm64 each upload one archive under a
        # literal name.
        for job, archive in (("build-soapy", SOAPY_ARCHIVE), ("build-soapy-arm64", SOAPY_ARM64_ARCHIVE)):
            with self.subTest(job=job):
                soapy = [s for s in wf.steps(wf.job_block(text, job))
                         if uses(s).startswith("actions/upload-artifact@")]
                self.assertEqual(len(soapy), 1)
                names.append(with_field(soapy[0], "name"))
                files.append(archive)
                self.assertEqual(with_field(soapy[0], "path"), archive)
        self.assertEqual(sorted(files), list(RELEASE_FILES))
        for name in names:
            self.assertTrue(fnmatch.fnmatchcase(name, "manta-*"), f"pattern manta-* drops {name}")

    def test_release_waits_for_every_archive_producer_and_not_the_image(self):
        # A `manta-*` upload from a job the release does not wait for can be missing when the
        # download runs; MAN-298 keeps the image's outcome out of the release.
        text = wf.read(WORKFLOW)
        needs = wf.field(wf.job_block(text, "release"), "needs")
        # MAN-647: sign-macos re-uploads manta-macos-arm64 signed, so the release waits for it too.
        self.assertEqual(needs, "[validate-tag, build, build-soapy, build-soapy-arm64, sign-macos]")
        listed = {n.strip() for n in needs.strip("[]").split(",")}
        producers = set()
        for job in wf.job_ids(text):
            for step in wf.steps(wf.job_block(text, job)):
                name = with_field(step, "name") or ""
                if uses(step).startswith("actions/upload-artifact@") and (
                        fnmatch.fnmatchcase(name, "manta-*") or "matrix.artifact" in name):
                    producers.add(job)
        self.assertEqual(producers, set(ARCHIVE_PRODUCERS))
        self.assertLessEqual(producers, listed, "the release must wait for every archive it publishes")
        self.assertFalse(listed & set(IMAGE_JOBS), "the release must not wait for the image")

    def test_checksum_step_runs_bash_inside_dist(self):
        step = checksum_step()
        self.assertEqual(wf.field(step, "shell"), "bash")
        self.assertEqual(wf.field(step, "working-directory"), "dist")
        self.assertIsNone(wf.field(step, "if"))
        self.assertIsNone(EXPR.search(wf.run_body(step)), "the step body takes no ${{ }} expressions")

    def test_attest_step_is_pinned_and_reads_sha256sums(self):
        steps = release_steps()
        step = steps[index_where(steps, lambda s: uses(s).startswith("actions/attest"), "attest")]
        self.assertRegex(uses(step), PINNED_ATTEST)
        self.assertEqual(with_field(step, "subject-checksums"), "dist/SHA256SUMS")
        self.assertIsNone(with_field(step, "subject-path"))
        self.assertIsNone(with_field(step, "push-to-registry"), "the release job pushes nothing to a registry")
        self.assertIsNone(wf.field(step, "if"))

    def test_release_upload_still_takes_all_of_dist(self):
        self.assertEqual(with_field(publish_step(), "files"), "dist/*", "SHA256SUMS rides the dist/* upload")

    def test_release_notes_open_with_the_pre_stability_label(self):
        step = publish_step()
        self.assertIn(D7_PHRASE, (with_field(step, "body") or "").lower(),
                      "the Release body must carry decision D7's label")
        self.assertEqual(with_field(step, "generate_release_notes"), "true",
                         "the body is prepended to the generated notes")

    def test_release_notes_list_platform_support(self):
        body = " ".join((with_field(publish_step(), "body") or "").split())
        self.assertIn("**Supported:** macOS arm64 (Apple Silicon), Linux x86-64, Linux arm64 and Windows x86-64,", body)
        # MAN-665: the standard arm64 archive is supported; its SoapySDR and Debian variants are not yet.
        self.assertIn("**Experimental:** the Linux arm64 SoapySDR archive and the Linux arm64 Debian package", body)
        self.assertIn("https://github.com/HagaleTechnologies/manta/issues/new?template=hardware_report.md", body)
        self.assertLess(body.index(D7_PHRASE.capitalize()), body.index("**Supported:**"))
        # MAN-647 (decision D1): the Raspberry Pi download is the supported arm64 archive.
        self.assertIn("The Linux arm64 archive is validated on a Raspberry Pi 4 and a Raspberry Pi 5", body)

    def test_release_notes_link_receiver_verification_and_unsigned_macos(self):
        # MAN-689: the notes stop restating receiver status and point at the tagged README's
        # Supported receivers table for each input's verification level and run evidence,
        # keeping the RBN-uplink sentence, the hardware report link and the unsigned macOS
        # instructions, linking README at the released tag rather than a fixed version.
        body = " ".join((with_field(publish_step(), "body") or "").split())
        # The anchor and the tag ref are one needle: a receiver link to `main` must fail even
        # while other links in the body carry the tag.
        for needle in ("**Receivers:**", "verification level and run evidence",
                       "(https://github.com/${{ github.repository }}/blob/${{ github.ref_name }}"
                       "/README.md#supported-receivers)",
                       "RBN uplink is experimental and dry-run by default",
                       "issues/new?template=hardware_report.md",
                       # MAN-647: the macOS sentence is the note step's output for this run;
                       # MacosNoteStepTests runs that step for both decisions.
                       "${{ steps.macos-note.outputs.text }}", "gh attestation verify"):
            with self.subTest(needle=needle):
                self.assertIn(needle, body)
        for stale in ("**Receivers proven on hardware:**", "**Software-only so far**",
                      "iq_swap = true", "Red Pitaya SDRlab 122-16"):
            with self.subTest(stale=stale):
                self.assertNotIn(stale, body, "the notes restate receiver status")
        self.assertNotRegex(body, r"\bv\d+\.\d+\.\d+", "the body serves every release: no fixed version")
        self.assertIn("/blob/${{ github.ref_name }}/README.md", body)

    def test_release_notes_point_soapy_users_at_their_archive(self):
        # MAN-82, MAN-539: the notes keep the alpha label, the verification link and the ALSA
        # note, and say which archive SoapySDR users take and what to install first.
        body = " ".join((with_field(publish_step(), "body") or "").split())
        for needle in (D7_PHRASE, "/blob/${{ github.ref_name }}/docs/RUNBOOKS/release.md"
                       "#verifying-a-downloaded-release", "libasound2", SOAPY_ARCHIVE,
                       "Ubuntu 24.04 x86_64", "libsoapysdr0.8", "SoapySDR module", "SDRplay",
                       SOAPY_ARM64_ARCHIVE, "Raspberry Pi OS"):
            with self.subTest(needle=needle):
                self.assertIn(needle.lower(), body.lower())

    def test_semver_prereleases_are_github_prereleases(self):
        self.assertEqual(with_field(publish_step(), "prerelease"), "${{ contains(github.ref_name, '-') }}",
                         "an -rc tag must not become the release that releases/latest serves")

    def test_only_the_newest_stable_tag_becomes_the_latest_release(self):
        # GitHub marks every new non-prerelease Release "Latest" unless told otherwise, so an
        # older-version tag released after a newer one would take over releases/latest.
        self.assertEqual(with_field(publish_step(), "make_latest"), "${{ steps.latest.outputs.latest }}")
        job = wf.job_block(wf.read(WORKFLOW), "release")
        steps = wf.steps(job)
        latest = index_where(steps, lambda s: wf.field(s, "id") == "latest", "recency")
        publish = index_where(steps, lambda s: uses(s).startswith("softprops/action-gh-release@"), "Release")
        attest = index_where(steps, lambda s: uses(s).startswith("actions/attest"), "attest")
        checkout = index_where(steps, lambda s: uses(s).startswith("actions/checkout@"), "checkout")
        self.assertLess(attest, checkout)
        self.assertLess(checkout, latest)
        self.assertEqual(latest + 1, publish, "check recency immediately before publication")
        self.assertEqual(with_field(steps[checkout], "path"), "release-source")
        self.assertEqual(with_field(steps[checkout], "persist-credentials"), "false")
        self.assertEqual(with_field(steps[checkout], "sparse-checkout"), "scripts/release-version.sh")
        self.assertEqual(wf.field(steps[latest], "working-directory"), "release-source")
        self.assertIn('scripts/release-version.sh is-newest-stable "$GITHUB_REF_NAME"',
                      executable(wf.run_body(steps[latest])),
                      "the same recency predicate as publish-latest's :latest write")

    def test_latest_check_sees_a_tag_created_during_the_build(self):
        # Exercise the workflow's actual recency script against a stale checkout.
        # The remote gains a newer tag after checkout, as an overlapping build would.
        text = wf.read(WORKFLOW)
        release = wf.job_block(text, "release")
        step = wf.step_by_id(release, "latest")
        if step is None:
            step = wf.step_by_id(wf.job_block(text, "validate-tag"), "latest")
        self.assertIsNotNone(step)
        with tempfile.TemporaryDirectory() as tmp:
            seed = os.path.join(tmp, "seed")
            remote = os.path.join(tmp, "remote.git")
            work = os.path.join(tmp, "work")

            git_env = dict(os.environ, GIT_CONFIG_COUNT="0")

            def git(*args):
                proc = subprocess.run(["git", *args], cwd=tmp, env=git_env,
                                      capture_output=True, text=True)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                return proc.stdout.strip()

            git("init", "-q", seed)
            git("-C", seed, "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                "commit", "-q", "--allow-empty", "-m", "fixture")
            git("-C", seed, "tag", "v0.1.0")
            git("clone", "-q", "--bare", seed, remote)
            git("clone", "-q", remote, work)
            os.makedirs(os.path.join(work, "scripts"))
            shutil.copy2(os.path.join(ROOT, "scripts", "release-version.sh"),
                         os.path.join(work, "scripts", "release-version.sh"))
            output = os.path.join(tmp, "output")
            env = dict(git_env, GITHUB_REF_NAME="v0.1.0", GITHUB_OUTPUT=output)

            def check_latest():
                write_file(output, b"")
                proc = subprocess.run(["bash", "-e", "-o", "pipefail", "-c", wf.run_body(step)],
                                      cwd=work, env=env, capture_output=True, text=True)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                with open(output, encoding="utf-8") as f:
                    return f.read().strip()

            self.assertEqual(check_latest(), "latest=true")
            git("--git-dir", remote, "tag", "v0.2.0")
            self.assertEqual(git("-C", work, "tag", "--list"), "v0.1.0")
            self.assertEqual(check_latest(), "latest=false",
                             "a newer tag pushed during the build must block Latest promotion")

    def test_no_other_release_job_can_mint_a_signing_token(self):
        for name in RELEASE_WORKFLOWS:
            text = wf.read(name)
            lines = text.splitlines()
            regions = {"(workflow)": lines[:lines.index("jobs:")]}
            for job in wf.job_ids(text):
                if (name, job) != (WORKFLOW, "release"):
                    regions[job] = wf.job_block(text, job)
            for where, block in regions.items():
                with self.subTest(workflow=name, job=where):
                    hits = [line for line in wf.code_lines(block) if SIGNING_SCOPE.search(line)]
                    self.assertEqual(hits, [])

    def test_workflow_names_an_existing_decision_record(self):
        refs = set(DECISION_PATH_RE.findall(wf.read(WORKFLOW)))
        self.assertTrue(refs, f"{WORKFLOW} never names the MAN-80 decision record")
        for ref in refs:
            self.assertTrue(os.path.isfile(os.path.join(ROOT, ref)), f"{WORKFLOW} names missing {ref}")


class OperatorDocsTests(unittest.TestCase):
    def read(self, rel):
        with open(os.path.join(ROOT, *rel.split("/")), encoding="utf-8") as f:
            return f.read()

    def test_readme_links_the_runbook_section(self):
        self.assertTrue(RUNBOOK_LINK in self.read("README.md"), f"README.md never links {RUNBOOK_LINK}")
        self.assertTrue(RUNBOOK_HEADING + "\n" in self.read(RUNBOOK), f"{RUNBOOK} has no {RUNBOOK_HEADING!r}")

    def test_runbook_gives_the_commands_these_tests_run(self):
        text = self.read(RUNBOOK)
        start = text.index(RUNBOOK_HEADING + "\n")
        end = text.find("\n## ", start + 1)
        section = text[start:] if end == -1 else text[start:end]
        for command in (LINUX_CHECK, MACOS_CHECK) + ATTEST_FLAGS:
            with self.subTest(command=command):
                self.assertIn(command, section)

    def test_runbook_lists_the_debian_packages(self):
        """MAN-540: "What each artifact contains" names both packages, the scaffold the
        postinst copies and the release-time checker."""
        text = self.read(RUNBOOK)
        heading = "## What each artifact contains\n"
        self.assertIn(heading, text)
        start = text.index(heading)
        end = text.find("\n## ", start + 1)
        section = text[start:] if end == -1 else text[start:end]
        for needle in DEBS + ("/usr/share/manta/manta.toml", "scripts/check-deb.py"):
            with self.subTest(needle=needle):
                self.assertIn(needle, section)

    def test_runbook_says_how_to_retry_only_the_image_publish(self):
        text = self.read(RUNBOOK)
        self.assertIn(RETRY_HEADING + "\n", text, f"{RUNBOOK} has no {RETRY_HEADING!r}")
        start = text.index(RETRY_HEADING + "\n")
        end = text.find("\n## ", start + 1)
        section = text[start:] if end == -1 else text[start:end]
        reruns = [c for c in fenced_commands(section) if c.startswith("gh run rerun ")]
        self.assertTrue(any("--failed" in c for c in reruns), f"{RETRY_HEADING!r} gives no gh run rerun --failed")
        flat = " ".join(section.split())
        for needle in ("publish-latest", "docker buildx imagetools create"):
            with self.subTest(needle=needle):
                self.assertIn(needle, flat)

    def runbook_section(self, heading):
        """The runbook's `## <heading>` section, up to the next `## ` heading."""
        text = self.read(RUNBOOK)
        self.assertIn(heading + "\n", text, f"{RUNBOOK} has no {heading!r}")
        start = text.index(heading + "\n")
        end = text.find("\n## ", start + 1)
        return text[start:] if end == -1 else text[start:end]

    def test_runbook_documents_macos_signing(self):
        """MAN-647: the owner's steps to switch on macOS signing, and the fresh-Mac check that is
        the ticket's real acceptance test."""
        secrets = MAN647_RUNBOOK_SECRETS
        section = self.runbook_section("## Signing and notarizing the macOS binary (MAN-647)")
        flat = " ".join(section.split())
        for needle in ("macos-signing",) + secrets + (
                "MACOS_SIGNING_QUALIFIED", "MACOS_SIGNING_TEAM_ID", "-f sign_macos=true",
                "US$99", "Developer ID Application", "App Store Connect"):
            with self.subTest(needle=needle):
                self.assertIn(needle, flat)
        for word in ("rehearsal", "rollback"):
            with self.subTest(word=word):
                self.assertIn(word, flat.lower())
        commands = fenced_commands(section)
        self.assertIn(MAN647_REHEARSAL, flat)
        secret_commands = [c for c in commands if "gh secret set " in c]
        self.assertEqual(sorted(c.split("gh secret set ", 1)[1].split()[0] for c in secret_commands),
                         sorted(secrets), "one gh secret set command per Apple secret")
        for command in secret_commands:
            with self.subTest(command=command):
                self.assertIn("--env macos-signing --repo HagaleTechnologies/manta", command)
        check = " ".join(self.runbook_section(MAN647_MANUAL_CHECK_HEADING).split())
        for needle in ("--check-notarization", "xattr -p com.apple.quarantine", "./manta --version"):
            with self.subTest(needle=needle):
                self.assertIn(needle, check)
        cutting = " ".join(self.runbook_section("## Cutting a release").split())
        for needle in ("sign-macos", MAN647_MANUAL_CHECK_HEADING.removeprefix("## ")):
            with self.subTest(needle=needle):
                self.assertIn(needle, cutting)

    def test_workflow_names_the_man647_decision_record(self):
        refs = set(MAN647_DECISION_PATH_RE.findall(wf.read(WORKFLOW)))
        self.assertTrue(refs, f"{WORKFLOW} never names the MAN-647 decision record")
        for ref in refs:
            path = os.path.join(ROOT, ref)
            self.assertTrue(os.path.isfile(path), f"{WORKFLOW} names missing {ref}")
            with open(path, encoding="utf-8") as f:
                lines = f.read().splitlines()
            self.assertTrue(lines[0].startswith("# MAN-647: "), f"{ref} must open with a one-line MAN-647 heading")
            self.assertTrue(any(line.startswith("Date: ") for line in lines), f"{ref} has no Date: line")

    def test_runbook_commands_name_the_repository_and_keep_every_platform(self):
        commands = fenced_commands(self.read(RUNBOOK))
        repo_commands = [c for c in commands if re.match(r"gh (run|release|workflow|attestation) ", c)]
        self.assertTrue(repo_commands)
        for command in repo_commands:
            with self.subTest(command=command):
                self.assertIn("--repo HagaleTechnologies/manta", command,
                              "gh outside a clone has no repository to default to")
        for command in commands:
            with self.subTest(command=command):
                self.assertFalse(command.startswith("docker pull "),
                                 "a single-platform engine pulls one platform of the multi-arch image")

    @unittest.skipIf(shutil.which("sh") is None or shutil.which("awk") is None, "needs sh and awk")
    def test_verify_block_refuses_gh_older_than_2_102_0(self):
        text = self.read(RUNBOOK)
        start = text.index(RUNBOOK_HEADING + "\n")
        blocks = [b for b in re.findall(r"^```sh\n(.*?)^```$", text[start:], re.M | re.S)
                  if ATTEST_FLAGS[0] in b]
        self.assertEqual(len(blocks), 1, f"{RUNBOOK}: expected one sh block running gh attestation verify")
        with tempfile.TemporaryDirectory() as tmp:
            gh = os.path.join(tmp, "gh")
            with open(gh, "w", encoding="utf-8") as f:
                f.write(FAKE_GH)
            os.chmod(gh, 0o755)
            for version, ok in [(v, False) for v in GH_TOO_OLD] + [(v, True) for v in GH_NEW_ENOUGH]:
                with self.subTest(gh=version):
                    env = dict(os.environ, PATH=tmp + os.pathsep + os.environ.get("PATH", ""),
                               FAKE_GH_VERSION=version)
                    proc = subprocess.run([shutil.which("sh"), "-c", blocks[0]], cwd=tmp, env=env,
                                          capture_output=True, text=True)
                    if ok:
                        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                        self.assertIn("VERIFY RAN: attestation verify", proc.stdout)
                    else:
                        self.assertNotEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                        self.assertNotIn("VERIFY RAN", proc.stdout, "an old gh must never run the verify")
                        self.assertIn("need gh 2.102.0 or newer", proc.stdout + proc.stderr)


# MAN-647: the macOS signing switch, the sign-macos job, the release gate and the notes' macOS
# sentence. Step bodies run as GitHub runs them: bash, with the step's env and a GITHUB_OUTPUT file.
APPLE_SECRETS = ("APPLE_DEVELOPER_ID_P12", "APPLE_DEVELOPER_ID_P12_PASSWORD", "APPLE_NOTARY_KEY",
                 "APPLE_NOTARY_KEY_ID", "APPLE_NOTARY_ISSUER")
SIGN_JOB = "sign-macos"
TEAM = "ABCDE12345"
NOTE_README_URL = "https://github.com/HagaleTechnologies/manta/blob/v9.9.9/README.md"
UNSIGNED_NOTE = (
    "macOS builds are not signed or notarized: after the checksum passes, run "
    "`xattr -dr com.apple.quarantine manta-macos-arm64` on the unpacked folder, or allow it once "
    "under System Settings > Privacy & Security > Open Anyway "
    "([Unsigned macOS download](https://github.com/HagaleTechnologies/manta/blob/v9.9.9/README.md"
    "#unsigned-macos-download)).")
SIGNED_NOTE = (
    "macOS builds are signed with a Developer ID certificate of Apple team `ABCDE12345` and "
    "notarized by Apple: after the checksum passes, unpack the archive and run `./manta --version` "
    "from Terminal, with an internet connection the first time so macOS can look up the "
    "notarization ([macOS download](https://github.com/HagaleTechnologies/manta/blob/v9.9.9/README.md"
    "#macos-download)).")


def run_output_step(body, env):
    """Runs a step body under bash with env and a fresh GITHUB_OUTPUT; (exit code, {key: value}, stderr)."""
    with tempfile.TemporaryDirectory() as tmp:
        out = os.path.join(tmp, "github output")
        open(out, "w").close()
        proc = subprocess.run(["bash", "-c", body], env=dict(os.environ, GITHUB_OUTPUT=out, **env),
                              capture_output=True, text=True)
        with open(out, encoding="utf-8") as f:
            lines = [l.rstrip("\n") for l in f if l.strip()]
    outputs = dict(l.partition("=")[::2] for l in lines)
    return proc.returncode, outputs, proc.stderr


def step_env(step):
    """{name: raw value} of a step's env: block."""
    block = wf.sub(step, "env") or []
    return dict(line.strip().split(": ", 1) for line in block[1:] if line.strip() and not line.strip().startswith("#"))


def sign_job():
    return wf.job_block(wf.read(WORKFLOW), SIGN_JOB)


class MacosSigningDecisionTests(unittest.TestCase):
    def decide_step(self):
        step = wf.step_by_id(wf.job_block(wf.read(WORKFLOW), "validate-tag"), "macos")
        self.assertIsNotNone(step, "validate-tag has no `id: macos` step")
        return step

    def decide(self, event, sign_macos, qualified, team):
        return run_output_step(wf.run_body(self.decide_step()), {
            "EVENT": event, "SIGN_MACOS": sign_macos,
            "MACOS_SIGNING_QUALIFIED": qualified, "MACOS_SIGNING_TEAM_ID": team})

    def test_switch_is_checked_in_off(self):
        text = wf.read(WORKFLOW)
        self.assertRegex(text, r"(?m)^env:\n(?:  .*\n)*?  MACOS_SIGNING_QUALIFIED: 'false'\n")
        self.assertRegex(text, r"(?m)^env:\n(?:  .*\n)*?  MACOS_SIGNING_TEAM_ID: ''\n")
        gate = wf.job_block(text, "validate-tag")
        self.assertEqual(wf.field(wf.sub(gate, "outputs"), "macos_sign"), "${{ steps.macos.outputs.sign }}")
        step = self.decide_step()
        self.assertEqual(wf.field(step, "name"), "Decide whether this run signs the macOS binary")
        self.assertEqual(wf.field(step, "shell"), "bash")
        self.assertIsNone(wf.field(step, "if"), "every run decides")
        self.assertEqual(step_env(step), {"EVENT": "${{ github.event_name }}",
                                          "SIGN_MACOS": "${{ inputs.sign_macos }}"})
        self.assertIsNone(EXPR.search(wf.run_body(step)), "the step body takes no ${{ }} expressions")
        # After the tag checks, before the man-page build.
        names = [wf.field(s, "name") or wf.field(s, "run") or "" for s in wf.steps(gate)]
        at = names.index("Decide whether this run signs the macOS binary")
        self.assertLess(names.index("Require a green CI run on the release commit"), at)
        self.assertLess(at, names.index("Build (host)"))

    def test_decide_step_truth_table(self):
        # (event, sign_macos input as GitHub renders it, switch, Team ID) -> sign, or None for a failure
        cases = {
            ("push", "", "false", ""): "false",             # today: a tag ships unsigned
            ("push", "", "false", TEAM): "false",           # Team ID merged, not yet activated
            ("push", "", "true", TEAM): "true",             # activated
            ("push", "", "true", ""): None,                 # activated without a reviewed signer
            ("push", "", "yes", TEAM): None,                # a switch that is not 'true' or 'false'
            ("workflow_dispatch", "false", "false", TEAM): "false",
            ("workflow_dispatch", "true", "false", TEAM): "true",   # the owner's rehearsal
            ("workflow_dispatch", "true", "false", ""): None,
            ("workflow_dispatch", "false", "true", TEAM): "false",  # a dispatch follows its input
            ("push", "", "true", "abcde12345"): None,       # not an Apple Team ID
            ("push", "", "true", "ABCDE1234"): None,
        }
        for (event, sign_macos, qualified, team), want in cases.items():
            with self.subTest(event=event, sign_macos=sign_macos, qualified=qualified, team=team):
                code, outputs, err = self.decide(event, sign_macos, qualified, team)
                if want is None:
                    self.assertNotEqual(code, 0, outputs)
                    self.assertNotIn("sign", outputs)
                    self.assertTrue(err.strip(), "a refusal says why")
                else:
                    self.assertEqual(code, 0, err)
                    self.assertEqual(outputs, {"sign": want})

    def test_dispatch_input_defaults_off(self):
        text = wf.read(WORKFLOW)
        on = text[text.index("\non:\n"):text.index("\nenv:\n")].splitlines()
        inputs = wf.sub(wf.sub(on[1:], "workflow_dispatch"), "inputs")
        sign = wf.sub(inputs, "sign_macos")
        self.assertIsNotNone(sign, "workflow_dispatch has no sign_macos input")
        self.assertEqual(wf.field(sign, "type"), "boolean")
        self.assertEqual(wf.field(sign, "default"), "false")
        self.assertIn("never creates a GitHub Release", wf.field(sign, "description"))


class SignMacosJobTests(unittest.TestCase):
    def test_job_runs_only_when_this_run_signs(self):
        job = sign_job()
        self.assertTrue(job, "release-publish.yml has no sign-macos job")
        self.assertEqual(wf.field(job, "needs"), "[validate-tag, build]")
        cond = wf.field(job, "if")
        self.assertEqual(cond, "needs.validate-tag.outputs.macos_sign == 'true'")
        for decision, want in (("true", True), ("false", False), ("", False)):
            with self.subTest(decision=decision):
                self.assertEqual(wf.gh_eval(cond, {"needs.validate-tag.outputs.macos_sign": decision}), want)

    def test_job_is_environment_gated_and_read_only(self):
        job = sign_job()
        self.assertEqual(wf.field(job, "runs-on"), "macos-15")
        self.assertEqual(wf.field(job, "environment"), "macos-signing")
        perms = [l.strip() for l in wf.sub(job, "permissions")[1:] if l.strip()]
        self.assertEqual(perms, ["contents: read"])
        active = "\n".join(wf.code_lines(job))
        self.assertNotRegex(active, r"continue-on-error:|always\(|\|\| true")

    def test_no_build_runs_where_the_signing_secrets_are(self):
        for step in wf.steps(sign_job()):
            body = executable(wf.run_body(step))
            with self.subTest(step=wf.field(step, "name") or uses(step)):
                self.assertNotRegex(body, r"\b(cargo|cross|rustup)\b")
                self.assertNotIn("dtolnay/rust-toolchain", uses(step))
                self.assertNotIn("rust-cache", uses(step))
                if body:
                    self.assertIsNone(EXPR.search(wf.run_body(step)), "run bodies take no ${{ }} expressions")

    def test_apple_secrets_reach_only_the_signing_step(self):
        signing = [s for s in wf.steps(sign_job()) if "secrets.APPLE_" in "\n".join(s)]
        self.assertEqual(len(signing), 1, "exactly one step carries the Apple secrets")
        self.assertEqual(wf.field(signing[0], "name"), "Sign and notarize the macOS binary")
        self.assertEqual(step_env(signing[0]), {n: "${{ secrets.%s }}" % n for n in APPLE_SECRETS})
        self.assertIn("scripts/sign-macos-release.py notarize", executable(wf.run_body(signing[0])))
        # Nowhere else: not in another step's run or with, and not in any other workflow.
        inside = "\n".join(wf.sub(signing[0], "env"))
        for name in sorted(os.listdir(wf.WF)):
            if not name.endswith((".yml", ".yaml")):
                continue
            text = wf.read(name)
            if name == WORKFLOW:
                self.assertEqual(text.count(inside), 1)
                text = text.replace(inside, "")
            with self.subTest(workflow=name):
                self.assertNotIn("secrets.APPLE_", text)
                for secret in APPLE_SECRETS:
                    self.assertNotIn(f"secrets.{secret}", text)

    def test_steps_sign_package_verify_then_replace_the_archive(self):
        steps = wf.steps(sign_job())
        build_steps = wf.steps(wf.job_block(wf.read(WORKFLOW), "build"))
        pinned = {uses(s).split("@")[0]: uses(s) for s in build_steps if uses(s)}

        def kind(step):
            u = uses(step).split("@")[0]
            if u == "actions/checkout":
                return "checkout"
            if u == "actions/download-artifact":
                return "download " + with_field(step, "name")
            if u == "actions/upload-artifact":
                return "upload"
            return wf.field(step, "name")

        self.assertEqual([kind(s) for s in steps], [
            "checkout", "download manta-macos-arm64", "download man-pages",
            "Sign and notarize the macOS binary", "Package", "Verify the signed archive", "upload"])
        for step in steps:
            if uses(step):
                with self.subTest(uses=uses(step)):
                    self.assertEqual(uses(step), pinned[uses(step).split("@")[0]],
                                     "the same pinned action as build")
        self.assertEqual(with_field(steps[0], "persist-credentials"), "false")
        def joined(step):
            return " ".join(executable(wf.run_body(step)).replace("\\\n", " ").split())

        sign_body = joined(steps[3])
        self.assertIn("tar -xzf unsigned/manta-macos-arm64.tar.gz -C signed manta-macos-arm64/manta", sign_body)
        self.assertIn("--binary signed/manta-macos-arm64/manta", sign_body)
        self.assertIn("--entitlements packaging/macos/manta.entitlements", sign_body)
        self.assertIn('--team-id "$MACOS_SIGNING_TEAM_ID"', sign_body)
        package = joined(steps[4])
        for flag in ("scripts/package-release.py", "--binary signed/manta-macos-arm64/manta",
                     "--artifact manta-macos-arm64", "--format tar.gz", "--man-dir man-pages", "--out-dir ."):
            with self.subTest(flag=flag):
                self.assertIn(flag, package)
        verify = joined(steps[5])
        self.assertIn('scripts/sign-macos-release.py verify --archive manta-macos-arm64.tar.gz '
                      '--team-id "$MACOS_SIGNING_TEAM_ID"', verify)
        upload = steps[6]
        build_upload = [s for s in build_steps if uses(s).startswith("actions/upload-artifact@")][0]
        self.assertEqual(with_field(upload, "name"), "manta-macos-arm64")
        self.assertEqual(with_field(upload, "path"), "manta-macos-arm64.tar.gz")
        self.assertEqual(with_field(upload, "overwrite"), "true")
        self.assertEqual(with_field(upload, "if-no-files-found"), "error")
        self.assertEqual(with_field(upload, "retention-days"), with_field(build_upload, "retention-days"))
        self.assertTrue(os.access(os.path.join(ROOT, "scripts", "sign-macos-release.py"), os.X_OK))


class ReleaseGateTests(unittest.TestCase):
    def test_release_if_truth_table(self):
        cond = wf.field(wf.job_block(wf.read(WORKFLOW), "release"), "if")
        self.assertIn("!cancelled()", cond)
        self.assertNotIn("always(", cond)
        base = {"cancelled()": False, "github.event_name": "push",
                "needs.validate-tag.result": "success", "needs.build.result": "success",
                "needs.build-soapy.result": "success", "needs.build-soapy-arm64.result": "success",
                "needs.validate-tag.outputs.macos_sign": "true", "needs.sign-macos.result": "success"}
        cases = (
            ("signed run, signing passed", {}, True),
            ("signed run, signing failed", {"needs.sign-macos.result": "failure"}, False),
            ("signed run, signing skipped", {"needs.sign-macos.result": "skipped"}, False),
            ("signed run, signing cancelled", {"needs.sign-macos.result": "cancelled"}, False),
            ("unsigned run", {"needs.validate-tag.outputs.macos_sign": "false",
                              "needs.sign-macos.result": "skipped"}, True),
            ("unsigned run, but signing ran", {"needs.validate-tag.outputs.macos_sign": "false"}, False),
            ("no decision", {"needs.validate-tag.outputs.macos_sign": "",
                             "needs.sign-macos.result": "skipped"}, False),
            ("a build failed", {"needs.build-soapy.result": "failure"}, False),
            ("a dispatch", {"github.event_name": "workflow_dispatch"}, False),
            ("the run was cancelled", {"cancelled()": True}, False),
        )
        for label, change, want in cases:
            with self.subTest(label):
                self.assertEqual(wf.gh_eval(cond, dict(base, **change)), want)
        for job in ("validate-tag", "build", "build-soapy", "build-soapy-arm64"):
            with self.subTest(need=job):
                self.assertFalse(wf.gh_eval(cond, dict(base, **{f"needs.{job}.result": "skipped"})))

    def test_image_jobs_do_not_wait_for_signing(self):
        text = wf.read(WORKFLOW)
        for job in IMAGE_JOBS:
            with self.subTest(job=job):
                self.assertNotIn(SIGN_JOB, wf.field(wf.job_block(text, job), "needs") or "")


class MacosNoteStepTests(unittest.TestCase):
    def note_step(self):
        step = wf.step_by_id(wf.job_block(wf.read(WORKFLOW), "release"), "macos-note")
        self.assertIsNotNone(step, "the release job has no `id: macos-note` step")
        return step

    def note(self, decision):
        return run_output_step(wf.run_body(self.note_step()), {
            "MACOS_SIGN": decision, "MACOS_SIGNING_TEAM_ID": TEAM, "README_URL": NOTE_README_URL})

    def test_unsigned_note_keeps_todays_words(self):
        code, outputs, err = self.note("false")
        self.assertEqual(code, 0, err)
        self.assertEqual(outputs, {"text": UNSIGNED_NOTE})

    def test_signed_note_names_the_team_and_section(self):
        code, outputs, err = self.note("true")
        self.assertEqual(code, 0, err)
        self.assertEqual(outputs, {"text": SIGNED_NOTE})

    def test_unknown_decision_fails(self):
        for decision in ("", "yes", "TRUE"):
            with self.subTest(decision=decision):
                code, outputs, _ = self.note(decision)
                self.assertNotEqual(code, 0)
                self.assertEqual(outputs, {})

    def test_note_step_precedes_checkout_and_recency(self):
        step = self.note_step()
        self.assertEqual(wf.field(step, "shell"), "bash")
        self.assertEqual(step_env(step), {
            "MACOS_SIGN": "${{ needs.validate-tag.outputs.macos_sign }}",
            "README_URL": "https://github.com/${{ github.repository }}/blob/${{ github.ref_name }}/README.md"})
        self.assertIsNone(EXPR.search(wf.run_body(step)), "the step body takes no ${{ }} expressions")
        steps = release_steps()
        note = index_where(steps, lambda s: wf.field(s, "id") == "macos-note", "macOS note")
        checkout = index_where(steps, lambda s: uses(s).startswith("actions/checkout@"), "checkout")
        latest = index_where(steps, lambda s: wf.field(s, "id") == "latest", "recency")
        publish = index_where(steps, lambda s: uses(s).startswith("softprops/action-gh-release@"), "Release")
        self.assertLess(note, checkout)
        # The recency check still sits directly before publication.
        self.assertEqual((checkout + 1, latest + 1), (latest, publish))
        self.assertIn("${{ steps.macos-note.outputs.text }}", with_field(publish_step(), "body") or "")


class CiWiringTests(unittest.TestCase):
    def test_runs_in_required_test_job_on_unix_legs(self):
        wanted = "python3 -m unittest scripts.tests.test_release_checksums -v"
        steps = wf.steps(wf.job_block(wf.read("ci-full.yml"), "windows-support"))
        matches = [s for s in steps if wf.field(s, "run") == wanted]
        self.assertEqual(len(matches), 1, f"ci-full.yml job test has no step running {wanted!r}")
        self.assertEqual(wf.field(matches[0], "if"), "runner.os != 'Windows'")


@unittest.skipIf(shutil.which("bash") is None or gnu_sha256sum() is None,
                 "needs bash and GNU coreutils sha256sum, as on the ubuntu-latest release runner")
class ChecksumStepExecutionTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.work = os.path.join(self._tmp.name, "work tree")  # a space in every path
        os.makedirs(os.path.join(self.work, "dist"))
        self.step = checksum_step()

    def tearDown(self):
        self._tmp.cleanup()

    def run_step(self, names):
        """Write fake archives into dist/ and run the step's own body as GitHub's `shell: bash` does."""
        for name in names:
            write_file(os.path.join(self.work, "dist", name), archive_bytes(name))
        script = os.path.join(self._tmp.name, "step.sh")
        with open(script, "wb") as f:
            f.write(wf.run_body(self.step).encode("utf-8"))
        cwd = os.path.join(self.work, wf.field(self.step, "working-directory") or ".")
        # The glob's order follows the locale; C gives the byte order sorted() gives these names.
        env = dict(os.environ, LC_ALL="C")
        return run([shutil.which("bash"), "--noprofile", "--norc", "-eo", "pipefail", script], cwd, env)

    def read_sums(self):
        with open(os.path.join(self.work, "dist", "SHA256SUMS"), encoding="utf-8") as f:
            return f.read()

    def test_lists_every_archive_by_bare_name(self):
        proc = self.run_step(RELEASE_FILES)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        want = sums_text(sorted(RELEASE_FILES))
        self.assertEqual(self.read_sums(), want, "bare names, sorted, and never SHA256SUMS itself")
        self.assertEqual(proc.stdout, want, "the step log shows the published digests")
        check = run([gnu_sha256sum(), "-c", "--strict", "SHA256SUMS"], os.path.join(self.work, "dist"))
        self.assertEqual(check.returncode, 0, check.stdout + check.stderr)

    def test_bare_name_order_ignores_the_callers_locale(self):
        """MAN-540: en_US.UTF-8 sorts manta-linux-arm64.deb before manta-linux-arm64-soapy.tar.gz
        and byte order does the opposite, so run_step pins LC_ALL=C. This fails without the pin
        only on a host that has an en_US.UTF-8 locale; elsewhere bash falls back to C."""
        with mock.patch.dict(os.environ, {"LANG": "en_US.UTF-8", "LC_ALL": "en_US.UTF-8"}):
            proc = self.run_step(RELEASE_FILES)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(self.read_sums(), sums_text(sorted(RELEASE_FILES)))

    def test_operator_check_passes_for_a_download_and_fails_once_it_changes(self):
        proc = self.run_step(RELEASE_FILES)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        # MAN-540: the same command verifies a downloaded Debian package.
        for downloaded in (DOWNLOADED, DOWNLOADED_DEB):
            with self.subTest(downloaded=downloaded):
                downloads = os.path.join(self._tmp.name, "my downloads " + downloaded)
                os.makedirs(downloads)
                for name in (downloaded, "SHA256SUMS"):
                    shutil.copyfile(os.path.join(self.work, "dist", name), os.path.join(downloads, name))
                good = run(LINUX_CHECK.split(), downloads)
                self.assertEqual(good.returncode, 0, good.stdout + good.stderr)
                self.assertEqual(good.stdout, f"{downloaded}: OK\n")
                with open(os.path.join(downloads, downloaded), "ab") as f:
                    f.write(b"\x00")
                bad = run(LINUX_CHECK.split(), downloads)
                self.assertNotEqual(bad.returncode, 0, "an altered download must fail the check")
                self.assertIn(f"{downloaded}: FAILED", bad.stdout)

    def test_empty_dist_fails_the_step(self):
        proc = self.run_step(())
        self.assertNotEqual(proc.returncode, 0, "a Release with no archives must not get a SHA256SUMS")


@unittest.skipIf(shutil.which("shasum") is None, "shasum is not installed")
class MacosCheckTests(unittest.TestCase):
    def test_documented_macos_check_passes_and_fails_once_the_download_changes(self):
        with tempfile.TemporaryDirectory() as tmp:
            downloads = os.path.join(tmp, "my downloads")
            write_file(os.path.join(downloads, "SHA256SUMS"), sums_text(RELEASE_FILES).encode("utf-8"))
            write_file(os.path.join(downloads, DOWNLOADED), archive_bytes(DOWNLOADED))
            good = run(MACOS_CHECK.split(), downloads)
            self.assertEqual(good.returncode, 0, good.stdout + good.stderr)
            self.assertIn(f"{DOWNLOADED}: OK", good.stdout)
            with open(os.path.join(downloads, DOWNLOADED), "ab") as f:
                f.write(b"\x00")
            bad = run(MACOS_CHECK.split(), downloads)
            self.assertNotEqual(bad.returncode, 0, "an altered archive must fail the check")
            self.assertIn(f"{DOWNLOADED}: FAILED", bad.stdout)


# MAN-647: scripts/sign-macos-release.py and packaging/macos/manta.entitlements. The helper runs
# against fake Apple tools (security, codesign, ditto, xcrun, xattr, otool) placed first on PATH:
# each logs its argv as one JSON line to $SHIM_LOG and answers from $SHIM_RESPONSES/<key>.json.
SIGN_HELPER = os.path.join(ROOT, "scripts", "sign-macos-release.py")
PACKAGE_HELPER = os.path.join(ROOT, "scripts", "package-release.py")
ENTITLEMENTS_PLIST = os.path.join(ROOT, "packaging", "macos", "manta.entitlements")
AUDIO_INPUT = {"com.apple.security.device.audio-input": True}
SIGNING_IDENTIFIER = "com.hagaletechnologies.manta"
SIGNING_TEAM = "ABCDE12345"
IDENTITY_SHA1 = "0123456789ABCDEF0123456789ABCDEF01234567"
IDENTITY_NAME = f"Developer ID Application: Example ({SIGNING_TEAM})"
SUBMISSION_ID = "2efe2717-52ef-43a5-96dc-0797e4ca1041"
PREVIOUS_KEYCHAINS = ("/Users/runner/Library/Keychains/login.keychain-db", "/Library/Keychains/System.keychain")
NOTARY_KEY_TEXT = "-----BEGIN PRIVATE KEY-----\nMIGTAgEAMBMGByqGSM49NOTARYKEYSECRET\n-----END PRIVATE KEY-----\n"
FAKE_SECRETS = {
    "APPLE_DEVELOPER_ID_P12": base64.b64encode(b"FAKE-P12\x00\x01SECRET-CERT-BYTES").decode("ascii"),
    "APPLE_DEVELOPER_ID_P12_PASSWORD": "p12-password-SECRET-7",
    "APPLE_NOTARY_KEY": base64.b64encode(NOTARY_KEY_TEXT.encode("ascii")).decode("ascii"),
    "APPLE_NOTARY_KEY_ID": "KEYID5SECRET",
    "APPLE_NOTARY_ISSUER": "69a6de70-aaaa-47e3-e053-5b8c7c11a4d1",
}
STUB_VERSION = "manta 0.2.0 (git 290c3104792b; features: none)"
STUB_MANTA = f'#!/bin/sh\nif [ -n "$MANTA_STUB_FAIL" ]; then exit 1; fi\necho "{STUB_VERSION}"\n'
VERIFY_CHECK_NAMES = ("signature", "authority", "team", "runtime", "timestamp", "identifier", "entitlements",
                      "libraries", "notarization", "runs")
FAKE_TOOL = """#!@PYTHON@
import json, os, sys
tool = os.path.basename(sys.argv[0])
args = sys.argv[1:]
with open(os.environ["SHIM_LOG"], "a", encoding="utf-8") as log:
    log.write(json.dumps([tool] + args) + "\\n")
if tool == "codesign":
    if "--check-notarization" in args:
        key = "codesign check-notarization"
    elif "--verify" in args:
        key = "codesign verify"
    elif "-d" in args and "--entitlements" in args:
        key = "codesign entitlements"
    elif "-d" in args:
        key = "codesign display"
    else:
        key = "codesign sign"
elif tool == "security" and args[:1] == ["list-keychains"]:
    key = "security list-keychains-set" if "-s" in args else "security list-keychains"
elif tool == "security":
    key = " ".join([tool] + args[:1])
elif tool == "xcrun":
    key = " ".join([tool] + args[:2])
else:
    key = tool
if tool == "ditto":
    open(args[-1], "wb").close()
path = os.path.join(os.environ["SHIM_RESPONSES"], key.replace(" ", "_") + ".json")
answer = {}
if os.path.exists(path):
    with open(path, encoding="utf-8") as f:
        answer = json.load(f)
sys.stdout.write(answer.get("stdout", ""))
sys.stderr.write(answer.get("stderr", ""))
sys.exit(answer.get("exit", 0))
"""


class FakeMacTools:
    """A scratch PATH of fake Apple tools, their argv log and TMPDIR for one test."""

    TOOLS = ("security", "codesign", "ditto", "xcrun", "xattr", "otool")

    def __init__(self, test):
        self.root = tempfile.mkdtemp(prefix="fake-mac-tools-")
        test.addCleanup(shutil.rmtree, self.root, True)
        self.bin = os.path.join(self.root, "bin")
        self.responses = os.path.join(self.root, "responses")
        self.tmp = os.path.join(self.root, "tmp")
        self.log = os.path.join(self.root, "calls.jsonl")
        for d in (self.bin, self.responses, self.tmp):
            os.makedirs(d)
        for tool in self.TOOLS:
            path = os.path.join(self.bin, tool)
            with open(path, "w", encoding="utf-8") as f:
                f.write(FAKE_TOOL.replace("@PYTHON@", sys.executable))
            os.chmod(path, 0o755)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("APPLE_", "MANTA_STUB"))}
        self.env.update(PATH=self.bin + os.pathsep + os.environ.get("PATH", ""), SHIM_LOG=self.log,
                        SHIM_RESPONSES=self.responses, TMPDIR=self.tmp)

    def answer(self, key, stdout="", stderr="", exit=0):
        with open(os.path.join(self.responses, key.replace(" ", "_") + ".json"), "w", encoding="utf-8") as f:
            json.dump({"stdout": stdout, "stderr": stderr, "exit": exit}, f)

    def calls(self):
        if not os.path.exists(self.log):
            return []
        with open(self.log, encoding="utf-8") as f:
            return [json.loads(line) for line in f if line.strip()]

    def reset(self):
        if os.path.exists(self.log):
            os.unlink(self.log)

    def run(self, *args, env=None):
        return subprocess.run([sys.executable, SIGN_HELPER, *args], env=dict(self.env, **(env or {})),
                              capture_output=True, text=True)

    def leftovers(self):
        """What the helper left in its TMPDIR: it must remove every scratch file."""
        return os.listdir(self.tmp)


@unittest.skipIf(os.name == "nt", "the fake Apple tools are #! scripts")
class MacosSignHelperTests(unittest.TestCase):
    """AC5: `notarize` fails closed, signs with the pinned flags and keeps secrets out of logs."""

    def setUp(self):
        self.tools = FakeMacTools(self)
        self.binary = os.path.join(self.tools.root, "work", "signed", "manta-macos-arm64", "manta")
        write_file(self.binary, b"\xcf\xfa\xed\xfe fake Mach-O")
        self.tools.answer("security list-keychains", stdout="".join(f'    "{k}"\n' for k in PREVIOUS_KEYCHAINS))
        self.identities(f'  1) {IDENTITY_SHA1} "{IDENTITY_NAME}"\n')
        self.tools.answer("xcrun notarytool submit",
                          stdout=json.dumps({"id": SUBMISSION_ID, "status": "Accepted", "message": "Processing complete"}))

    def identities(self, lines):
        count = lines.count(") ")
        self.tools.answer("security find-identity", stdout=f"{lines}     {count} valid identities found\n")

    def notarize(self, secrets=None):
        env = {k: v for k, v in self.tools.env.items()}
        env.update(FAKE_SECRETS if secrets is None else secrets)
        return subprocess.run([sys.executable, SIGN_HELPER, "notarize", "--binary", self.binary,
                               "--entitlements", ENTITLEMENTS_PLIST, "--team-id", SIGNING_TEAM],
                              env=env, capture_output=True, text=True)

    def keychain(self):
        created = [c for c in self.tools.calls() if c[:2] == ["security", "create-keychain"]]
        self.assertEqual(len(created), 1, self.tools.calls())
        return created[0][-1]

    def assert_cleaned_up(self):
        calls = self.tools.calls()
        keychain = self.keychain()
        self.assertEqual(calls[-2], ["security", "list-keychains", "-d", "user", "-s", *PREVIOUS_KEYCHAINS],
                         "the keychain search list must be restored")
        self.assertEqual(calls[-1], ["security", "delete-keychain", keychain])
        self.assertFalse(os.path.exists(os.path.dirname(keychain)), "the scratch directory must be removed")
        self.assertEqual(self.tools.leftovers(), [])

    def test_missing_credentials_fail_before_any_tool_runs(self):
        names = tuple(FAKE_SECRETS)
        cases = [("all unset", {}, names)]
        cases += [(f"{name} empty", dict(FAKE_SECRETS, **{name: ""}), (name,)) for name in names]
        cases += [(f"{name} unset", {k: v for k, v in FAKE_SECRETS.items() if k != name}, (name,)) for name in names]
        for label, secrets, missing in cases:
            with self.subTest(label):
                self.tools.reset()
                proc = self.notarize(secrets)
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertEqual(set(re.findall(r"\bAPPLE_[A-Z0-9_]+", proc.stderr)), set(missing), proc.stderr)
                self.assertEqual(self.tools.calls(), [], "no tool may run without every credential")
                self.assertEqual(self.tools.leftovers(), [])

    @unittest.skipUnless(hasattr(os, "symlink") and sys.platform != "win32", "needs symlinks")
    def test_symlinked_binary_is_refused_before_any_tool_runs(self):
        # The binary comes from build's artifact; a link would have codesign sign its target.
        target = os.path.join(self.tools.root, "elsewhere")
        write_file(target, b"not the release binary")
        os.remove(self.binary)
        os.symlink(target, self.binary)
        proc = self.notarize()
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("not a regular file", proc.stderr)
        self.assertEqual(self.tools.calls(), [])

    def test_sign_and_notarize_call_sequence(self):
        proc = self.notarize()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        calls = self.tools.calls()
        keychain = self.keychain()
        scratch = os.path.dirname(keychain)
        self.assertEqual([c[:2] for c in calls], [
            ["security", "list-keychains"], ["security", "create-keychain"], ["security", "set-keychain-settings"],
            ["security", "unlock-keychain"], ["security", "import"], ["security", "set-key-partition-list"],
            ["security", "list-keychains"], ["security", "find-identity"], ["codesign", "--force"],
            ["codesign", "--verify"], ["ditto", "-c"], ["xcrun", "notarytool"], ["security", "list-keychains"],
            ["security", "delete-keychain"]])
        self.assertEqual(calls[0], ["security", "list-keychains", "-d", "user"])
        password = calls[1][3]
        self.assertEqual(calls[1], ["security", "create-keychain", "-p", password, keychain])
        self.assertRegex(password, r"^[0-9a-f]{64}$")
        self.assertEqual(calls[2], ["security", "set-keychain-settings", "-lut", "21600", keychain])
        self.assertEqual(calls[3], ["security", "unlock-keychain", "-p", password, keychain])
        p12 = calls[4][2]
        self.assertEqual(os.path.dirname(p12), scratch)
        self.assertEqual(calls[4], ["security", "import", p12, "-k", keychain, "-f", "pkcs12", "-P",
                                    FAKE_SECRETS["APPLE_DEVELOPER_ID_P12_PASSWORD"], "-T", "/usr/bin/codesign"])
        self.assertEqual(calls[5], ["security", "set-key-partition-list", "-S", "apple-tool:,apple:,codesign:",
                                    "-s", "-k", password, keychain])
        self.assertEqual(calls[6], ["security", "list-keychains", "-d", "user", "-s", keychain, *PREVIOUS_KEYCHAINS])
        self.assertEqual(calls[7], ["security", "find-identity", "-v", "-p", "codesigning", keychain])
        self.assertEqual(calls[8], ["codesign", "--force", "--options", "runtime", "--timestamp",
                                    "--entitlements", ENTITLEMENTS_PLIST, "--identifier", SIGNING_IDENTIFIER,
                                    "--keychain", keychain, "--sign", IDENTITY_SHA1, self.binary])
        self.assertEqual(calls[9][:3], ["codesign", "--verify", "--strict"])
        self.assertEqual(calls[9][-1], self.binary)
        zip_path = calls[10][-1]
        self.assertEqual(os.path.dirname(zip_path), scratch)
        self.assertEqual(calls[10], ["ditto", "-c", "-k", "--keepParent", self.binary, zip_path])
        key = calls[11][5]
        self.assertEqual(os.path.dirname(key), scratch)
        self.assertEqual(calls[11], ["xcrun", "notarytool", "submit", zip_path, "--key", key,
                                     "--key-id", FAKE_SECRETS["APPLE_NOTARY_KEY_ID"],
                                     "--issuer", FAKE_SECRETS["APPLE_NOTARY_ISSUER"],
                                     "--wait", "--timeout", "30m", "--output-format", "json"])
        self.assertIn(IDENTITY_NAME, proc.stdout)
        self.assertIn(SUBMISSION_ID, proc.stdout)
        self.assertIn("Accepted", proc.stdout)
        self.assert_cleaned_up()

    def test_secrets_never_reach_the_log_or_argv(self):
        secret_values = list(FAKE_SECRETS.values()) + ["NOTARYKEYSECRET", "SECRET-CERT-BYTES"]
        leaky_error = ("Error: HTTP status code: 401. Unable to authenticate with key "
                       f"{FAKE_SECRETS['APPLE_NOTARY_KEY_ID']} for issuer {FAKE_SECRETS['APPLE_NOTARY_ISSUER']}\n")
        cases = [
            ("accepted", dict(stdout=json.dumps({"id": SUBMISSION_ID, "status": "Accepted"})), 0),
            ("tool error echoing the key id and issuer", dict(stdout="", stderr=leaky_error, exit=1), 1),
        ]
        for label, submit, code in cases:
            with self.subTest(label):
                self.tools.reset()
                self.tools.answer("xcrun notarytool submit", **submit)
                proc = self.notarize()
                self.assertEqual(proc.returncode, code, proc.stdout + proc.stderr)
                for value in secret_values:
                    self.assertNotIn(value, proc.stdout)
                    self.assertNotIn(value, proc.stderr)
                imports = 0
                for call in self.tools.calls():
                    argv = "\0".join(call)
                    for value in (FAKE_SECRETS["APPLE_NOTARY_KEY"], "NOTARYKEYSECRET",
                                  FAKE_SECRETS["APPLE_DEVELOPER_ID_P12"], "SECRET-CERT-BYTES"):
                        self.assertNotIn(value, argv, f"file contents in argv: {call[:2]}")
                    if FAKE_SECRETS["APPLE_DEVELOPER_ID_P12_PASSWORD"] in argv:
                        self.assertEqual(call[:2], ["security", "import"], "the .p12 password left security import")
                        imports += 1
                self.assertEqual(imports, 1)
                self.assert_cleaned_up()

    def test_rejected_submission_prints_log_and_cleans_up(self):
        log_text = json.dumps({"issues": [{"message": "The binary is not signed with a valid Developer ID certificate."}]})
        plain = f"Conducting pre-submission checks...\n  id: {SUBMISSION_ID}\n  status: Invalid\n"
        cases = [
            ("Invalid", dict(stdout=json.dumps({"id": SUBMISSION_ID, "status": "Invalid"})), True),
            ("notarytool exits non-zero", dict(stdout=json.dumps({"id": SUBMISSION_ID, "status": "In Progress"}), exit=1), True),
            ("not JSON, with an id", dict(stdout=plain), True),
            ("not JSON, no id", dict(stdout="Error: unexpected server response\n", exit=1), False),
        ]
        self.tools.answer("xcrun notarytool log", stdout=log_text)
        for label, submit, has_id in cases:
            with self.subTest(label):
                self.tools.reset()
                self.tools.answer("xcrun notarytool submit", **submit)
                proc = self.notarize()
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                calls = self.tools.calls()
                submit_call = next(c for c in calls if c[:3] == ["xcrun", "notarytool", "submit"])
                logs = [c for c in calls if c[:3] == ["xcrun", "notarytool", "log"]]
                if has_id:
                    self.assertEqual(logs, [["xcrun", "notarytool", "log", SUBMISSION_ID, *submit_call[4:10]]])
                    self.assertIn("not signed with a valid Developer ID", proc.stderr)
                else:
                    self.assertEqual(logs, [])
                self.assertIn("not accepted", proc.stderr)
                self.assert_cleaned_up()

    def test_identity_must_be_one_developer_id_for_the_team(self):
        other_sha1 = "FEDCBA9876543210FEDCBA9876543210FEDCBA98"
        cases = [
            ("no identity", ""),
            ("two identities", f'  1) {IDENTITY_SHA1} "{IDENTITY_NAME}"\n  2) {other_sha1} "{IDENTITY_NAME}"\n'),
            ("another team", f'  1) {IDENTITY_SHA1} "Developer ID Application: Other (OTHERTEAM1)"\n'),
            ("not a Developer ID", f'  1) {IDENTITY_SHA1} "Apple Development: Example ({SIGNING_TEAM})"\n'),
        ]
        for label, lines in cases:
            with self.subTest(label):
                self.tools.reset()
                self.identities(lines)
                proc = self.notarize()
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                tools = [c[0] for c in self.tools.calls()]
                self.assertNotIn("codesign", tools)
                self.assertNotIn("xcrun", tools)
                self.assert_cleaned_up()

    def test_bad_base64_is_named_not_printed(self):
        bad = "%%not-base64%%BAD-SECRET-VALUE"
        for name in ("APPLE_DEVELOPER_ID_P12", "APPLE_NOTARY_KEY"):
            with self.subTest(name):
                self.tools.reset()
                proc = self.notarize(dict(FAKE_SECRETS, **{name: bad}))
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertIn(name, proc.stderr)
                self.assertNotIn("BAD-SECRET-VALUE", proc.stdout + proc.stderr)
                self.assertEqual(self.tools.calls(), [], "no tool may run with an undecodable credential")
                self.assertEqual(self.tools.leftovers(), [])


def codesign_display(**changes):
    """`codesign -d --verbose=4` output for a good Developer ID signature; `changes` maps a line's
    key to its replacement line (None drops it)."""
    lines = {
        "Executable": "Executable=/private/var/folders/xy/T/manta-verify-x/manta-macos-arm64/manta",
        "Identifier": f"Identifier={SIGNING_IDENTIFIER}",
        "Format": "Format=Mach-O thin (arm64)",
        "CodeDirectory": "CodeDirectory v=20500 size=1838 flags=0x10000(runtime) hashes=46+7 location=embedded",
        "Signature": "Signature size=9054",
        "Authority": f"Authority={IDENTITY_NAME}",
        "Authority2": "Authority=Developer ID Certification Authority",
        "Authority3": "Authority=Apple Root CA",
        "Timestamp": "Timestamp=1 Jan 2027 at 11:00:00",
        "Info.plist": "Info.plist=not bound",
        "TeamIdentifier": f"TeamIdentifier={SIGNING_TEAM}",
        "Runtime": "Runtime Version=15.0.0",
    }
    lines.update(changes)
    return "".join(line + "\n" for line in lines.values() if line is not None)


@unittest.skipIf(os.name == "nt", "the fake Apple tools and the stub manta are #! scripts")
class MacosVerifyHelperTests(unittest.TestCase):
    """AC6: `verify` unpacks the final archive, quarantines the binary and runs every check."""

    @classmethod
    def setUpClass(cls):
        cls.work = tempfile.mkdtemp(prefix="macos-verify-")
        man = os.path.join(cls.work, "man")
        write_file(os.path.join(man, "manta.1"), b".TH MANTA 1\n")
        cls.archive = cls.package("manta", man)
        cls.no_binary = cls.package("manta.exe", man)

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.work, ignore_errors=True)

    @classmethod
    def package(cls, binary_name, man):
        stub = os.path.join(cls.work, "stub-" + binary_name, binary_name)
        write_file(stub, STUB_MANTA.encode("utf-8"))
        os.chmod(stub, 0o755)
        out = os.path.join(cls.work, "out-" + binary_name)
        proc = subprocess.run([sys.executable, PACKAGE_HELPER, "--binary", stub, "--artifact", "manta-macos-arm64",
                               "--format", "tar.gz", "--man-dir", man, "--out-dir", out],
                              capture_output=True, text=True)
        if proc.returncode != 0:
            raise AssertionError(f"package-release.py failed: {proc.stdout}{proc.stderr}")
        return os.path.join(out, "manta-macos-arm64.tar.gz")

    def setUp(self):
        self.tools = FakeMacTools(self)
        self.tools.answer("codesign verify", stderr="manta: valid on disk\nmanta: satisfies its Designated Requirement\n")
        self.tools.answer("codesign display", stderr=codesign_display())
        self.tools.answer("codesign entitlements", stdout=plistlib.dumps(AUDIO_INPUT).decode("utf-8"))
        self.tools.answer("otool", stdout=(
            "manta:\n\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1351.0.0)\n"
            "\t/System/Library/Frameworks/CoreAudio.framework/Versions/A/CoreAudio "
            "(compatibility version 1.0.0, current version 1.0.0)\n"))
        self.tools.answer("codesign check-notarization", stderr=(
            "manta: valid on disk\nmanta: satisfies its Designated Requirement\nmanta: explicit requirement satisfied\n"))

    def verify(self, archive=None, env=None):
        return self.tools.run("verify", "--archive", archive or self.archive, "--team-id", SIGNING_TEAM, env=env)

    @staticmethod
    def failed(proc):
        return set(re.findall(r"^FAIL (\S+):", proc.stdout, re.M))

    def test_good_archive_passes_every_check(self):
        proc = self.verify()
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(re.findall(r"^OK (\S+)$", proc.stdout, re.M), list(VERIFY_CHECK_NAMES))
        calls = self.tools.calls()
        self.assertEqual(calls[0][:3], ["xattr", "-w", "com.apple.quarantine"], "quarantine before any check")
        self.assertRegex(calls[0][3], r"^0081;[0-9a-f]{8};Safari;$")
        binary = calls[0][4]
        self.assertTrue(binary.endswith(os.path.join("manta-macos-arm64", "manta")), binary)
        self.assertTrue(binary.startswith(self.tools.tmp), "unpacked into a fresh scratch directory")
        self.assertTrue(all(c[-1] == binary for c in calls), calls)
        self.assertIn(["codesign", "-vvvv", "-R=notarized", "--check-notarization", binary], calls)
        self.assertEqual(self.tools.leftovers(), [])

    def test_each_bad_signature_fails_its_check(self):
        ad_hoc = "CodeDirectory v=20400 size=1838 flags=0x10002(adhoc,runtime) hashes=46+7 location=embedded"
        no_runtime = "CodeDirectory v=20400 size=1838 flags=0x0(none) hashes=46+7 location=embedded"
        cases = [
            ("signature", "codesign --verify --strict fails", "codesign verify",
             dict(stderr="manta: a sealed resource is missing or invalid\n", exit=1), None),
            ("authority", "Apple Development certificate", "codesign display",
             dict(stderr=codesign_display(Authority=f"Authority=Apple Development: Example ({SIGNING_TEAM})")), None),
            ("team", "another team", "codesign display",
             dict(stderr=codesign_display(TeamIdentifier="TeamIdentifier=OTHERTEAM1")), None),
            ("runtime", "ad hoc", "codesign display", dict(stderr=codesign_display(CodeDirectory=ad_hoc)), None),
            ("runtime", "no hardened runtime", "codesign display",
             dict(stderr=codesign_display(CodeDirectory=no_runtime)), None),
            ("timestamp", "no secure timestamp", "codesign display", dict(stderr=codesign_display(Timestamp=None)), None),
            ("identifier", "wrong identifier", "codesign display",
             dict(stderr=codesign_display(Identifier="Identifier=manta-55554944")), None),
            ("entitlements", "an extra entitlement", "codesign entitlements",
             dict(stdout=plistlib.dumps(dict(AUDIO_INPUT, **{"com.apple.security.cs.allow-jit": True})).decode()), None),
            ("entitlements", "no entitlement", "codesign entitlements", dict(stdout=plistlib.dumps({}).decode()), None),
            ("libraries", "a Homebrew library", "otool",
             dict(stdout="manta:\n\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\n"
                         "\t/opt/homebrew/lib/libfftw3f.3.dylib (compatibility version 10.0.0)\n"), None),
            ("notarization", "not notarized", "codesign check-notarization",
             dict(stderr="manta: code has no notarization ticket\n", exit=3), None),
            ("runs", "--version exits 1", None, None, {"MANTA_STUB_FAIL": "1"}),
        ]
        for check, label, key, answer, env in cases:
            with self.subTest(f"{check}: {label}"):
                self.setUp()
                if key is not None:
                    self.tools.answer(key, **answer)
                proc = self.verify(env=env)
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertEqual(self.failed(proc), {check}, proc.stdout)
                self.assertIn(check, proc.stderr)
                self.assertEqual(self.tools.leftovers(), [])

    def test_archive_without_the_binary_fails(self):
        proc = self.verify(self.no_binary)
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn("manta-macos-arm64/manta", proc.stderr)
        self.assertEqual(self.tools.calls(), [], "nothing is checked without the binary")
        self.assertEqual(self.tools.leftovers(), [])


class MacosEntitlementsTests(unittest.TestCase):
    """AC7: the entitlements grant audio input and nothing else, and do not ship in the archive."""

    def test_entitlements_allow_only_audio_input(self):
        with open(ENTITLEMENTS_PLIST, "rb") as f:
            granted = plistlib.load(f)
        self.assertEqual(granted, AUDIO_INPUT)
        self.assertIs(granted["com.apple.security.device.audio-input"], True)
        with open(ENTITLEMENTS_PLIST, encoding="utf-8") as f:
            self.assertIn("MAN-647", f.read())
        with open(PACKAGE_HELPER, encoding="utf-8") as f:
            self.assertNotIn("manta.entitlements", f.read(), "the entitlements file is not a release asset")
        spec = importlib.util.spec_from_file_location("_sign_macos_release", SIGN_HELPER)
        helper = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(helper)
        self.assertEqual(helper.ENTITLEMENTS, AUDIO_INPUT, "verify must expect exactly the checked-in grant")
        self.assertEqual(helper.IDENTIFIER, SIGNING_IDENTIFIER)
        self.assertEqual(tuple(helper.SECRET_ENV), tuple(FAKE_SECRETS))


@unittest.skipUnless(sys.platform == "darwin" and shutil.which("codesign") and shutil.which("cc"),
                     "needs macOS with codesign and cc; runs in test (macos-latest)")
class MacosAdHocSignTests(unittest.TestCase):
    """AC7 on a real Mac: the flags `sign` passes are ones the real codesign accepts."""

    def test_ad_hoc_signature_has_hardened_runtime_and_audio_input(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = os.path.join(tmp, "main.c")
            write_file(source, b"int main(void){return 0;}\n")
            exe = os.path.join(tmp, "manta")
            built = run(["cc", "-o", exe, source], tmp)
            self.assertEqual(built.returncode, 0, built.stdout + built.stderr)
            signed = run([sys.executable, SIGN_HELPER, "sign", "--binary", exe, "--entitlements", ENTITLEMENTS_PLIST,
                          "--identity", "-"], tmp)
            self.assertEqual(signed.returncode, 0, signed.stdout + signed.stderr)
            ents = run(["codesign", "-d", "--entitlements", "-", "--xml", exe], tmp)
            self.assertEqual(ents.returncode, 0, ents.stderr)
            start = ents.stdout.find("<?xml")
            start = ents.stdout.find("<plist") if start < 0 else start
            self.assertGreaterEqual(start, 0, ents.stdout)
            self.assertEqual(plistlib.loads(ents.stdout[start:].encode("utf-8")), AUDIO_INPUT)
            shown = run(["codesign", "-dv", exe], tmp)
            self.assertEqual(shown.returncode, 0, shown.stderr)
            flags = re.search(r"flags=0x[0-9a-fA-F]+\(([^)]*)\)", shown.stderr)
            self.assertIsNotNone(flags, shown.stderr)
            self.assertIn("runtime", flags.group(1).split(","))
            self.assertIn(f"Identifier={SIGNING_IDENTIFIER}", shown.stderr)
            checked = run(["codesign", "--verify", "--strict", exe], tmp)
            self.assertEqual(checked.returncode, 0, checked.stderr)
            self.assertEqual(run([exe], tmp).returncode, 0)


if __name__ == "__main__":
    unittest.main()
