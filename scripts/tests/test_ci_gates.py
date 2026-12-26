"""MAN-156: CI gates for dependencies (cargo deny), rustdoc, Windows releases and PR titles;
MAN-240: the Dependabot diff verifier's tests in the required `test` job.
MAN-245: the Codex gate's verdict (a complete thread read, a check-run title naming what produced
it) and the record of which source may report each required check.
MAN-520: test-soapy runs only the tests the soapy feature can change.
MAN-788: the Codex gate keeps an unresolved P0/P1 (or unreadable-badge) finding open.

stdlib unittest only -- workflows are read as text with test_ci_trust_boundary.py's helpers.
Run: python3 -m unittest scripts.tests.test_ci_gates -v
"""
import contextlib
import glob
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import re
import shlex
import subprocess
import sys
import tempfile
import time
import tomllib
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


wf = _load("_ci_workflow_text", os.path.join(HERE, "test_ci_trust_boundary.py"))
release_ci = _load("check_release_ci", os.path.join(ROOT, "scripts", "check-release-ci.py"))
title = _load("check_pr_title", os.path.join(ROOT, "scripts", "check-pr-title.py"))
sources = _load("required_check_sources", os.path.join(ROOT, "scripts", "required-check-sources.py"))


def steps_running(job_lines, command):
    return [s for s in wf.steps(job_lines) if (wf.run_body(s) or "").strip() == command]


class RustdocGateTests(unittest.TestCase):
    def setUp(self):
        self.test_job = wf.job_block(wf.read("ci-full.yml"), "ubuntu-support")

    def test_test_job_builds_docs_with_warnings_denied(self):
        found = steps_running(self.test_job, "cargo doc --no-deps --workspace --locked")
        self.assertEqual(len(found), 1)
        self.assertEqual(wf.field(found[0], "if"), "runner.os == 'Linux'")
        self.assertEqual(wf.field(wf.sub(found[0], "env"), "RUSTDOCFLAGS"), "-D warnings")

    def test_docs_build_before_the_test_suite(self):
        all_steps = wf.steps(self.test_job)
        doc = next(i for i, s in enumerate(all_steps)
                   if (wf.run_body(s) or "").strip() == "cargo doc --no-deps --workspace --locked")
        tests = next(i for i, s in enumerate(all_steps)
                     if wf.field(s, "id") == "doctests")
        self.assertLess(doc, tests)

    def test_this_module_runs_in_the_required_test_job(self):
        found = steps_running(self.test_job, "python3 -m unittest scripts.tests.test_ci_gates -v")
        self.assertEqual(len(found), 1)
        self.assertEqual(wf.field(found[0], "if"), "runner.os == 'Linux'")


VERIFIER_TESTS = "python3 -m unittest scripts.tests.test_verify_dependabot_diff_safe -v"


def setup_python_steps(job_lines):
    return [s for s in wf.steps(job_lines)
            if (wf.field(s, "uses") or "").startswith("actions/setup-python@")]


class FieldNodeTestsGateTests(unittest.TestCase):
    """MAN-445: field-node tests must fail the required Unix test checks."""

    def setUp(self):
        self.test_job = wf.job_block(wf.read("ci-full.yml"), "ubuntu-support")

    def test_field_node_tests_run_in_the_required_test_job_on_unix(self):
        found = steps_running(self.test_job, "python3 -m unittest scripts.tests.test_field_node -v")
        self.assertEqual(len(found), 1)
        self.assertEqual(wf.field(found[0], "if"), "runner.os != 'Windows'")
        self.assertIsNone(wf.field(found[0], "continue-on-error"))

    def test_field_node_tests_run_before_every_python_pin(self):
        found = steps_running(self.test_job, "python3 -m unittest scripts.tests.test_field_node -v")
        self.assertEqual(len(found), 1)
        all_steps = wf.steps(self.test_job)
        here = all_steps.index(found[0])
        pins = setup_python_steps(self.test_job)
        self.assertTrue(pins, "expected the verifier's setup-python pin")
        for pin in pins:
            self.assertLess(here, all_steps.index(pin))


# MAN-520: test roots that observe the soapy build without naming it.
SOAPY_EXTRA_TESTS = {
    "completions_and_man_pages": "reads every long flag from --help, so it checks the --soapy-* flags",
}
SOAPY_INPUT_TESTS = "cargo test -p manta-input --features soapy --locked --lib soapy"
SOAPY_CLI_TESTS_PREFIX = "cargo test -p manta-cli --features soapy"
SOAPY_CLIPPY = "cargo clippy -p manta-input -p manta-cli --all-targets --features soapy --locked -- -D warnings"
# Options of the manta-cli command that take a value, and the bare flags it may carry.
SOAPY_CLI_VALUED = {"-p", "--features", "--bin", "--test"}
SOAPY_CLI_BARE = {"--locked", "--no-fail-fast"}


def _mentions_soapy(paths):
    for path in paths:
        with open(path, encoding="utf-8") as f:
            if "soapy" in f.read().lower():
                return True
    return False


def soapy_test_stems(crate):
    """Names of crates/<crate>'s integration-test targets as Cargo discovers them (tests/<name>.rs,
    and tests/<name>/main.rs with the rest of that directory) whose text contains 'soapy',
    case-insensitively."""
    tests = os.path.join(ROOT, "crates", crate, "tests")
    stems = {os.path.splitext(os.path.basename(path))[0]
             for path in glob.glob(os.path.join(tests, "*.rs")) if _mentions_soapy([path])}
    for main in glob.glob(os.path.join(tests, "*", "main.rs")):
        target = os.path.dirname(main)
        if _mentions_soapy(glob.glob(os.path.join(target, "**", "*.rs"), recursive=True)):
            stems.add(os.path.basename(target))
    return stems


def soapy_test_helpers(crate):
    """Shared test code (.rs under a crates/<crate>/tests/ directory that is not a target of its
    own) whose text contains 'soapy': the roots that use it are not visible to a text grep."""
    tests = os.path.join(ROOT, "crates", crate, "tests")
    found = []
    for target in sorted(glob.glob(os.path.join(tests, "*", ""))):
        if os.path.isfile(os.path.join(target, "main.rs")):
            continue
        for path in sorted(glob.glob(os.path.join(target, "**", "*.rs"), recursive=True)):
            if _mentions_soapy([path]):
                found.append(os.path.relpath(path, ROOT))
    return found


# An item (fn or mod) and the attribute lines directly above it.
ATTRIBUTED_ITEM = re.compile(r"((?:^[ \t]*#\[[^\n]*\][ \t]*\n)+)[ \t]*(?:pub(?:\([^)]*\))? )?(fn|mod)\s+(\w+)",
                             re.MULTILINE)


def soapy_gated_tests_outside_the_filter(crate):
    """'<file>: <item>' for each unit test or module in crates/<crate>/src that only a soapy build
    compiles (a #[cfg(...)] naming feature = "soapy", not negated) but whose test path would not
    contain 'soapy', so `--lib soapy` would skip it. Items in soapy.rs or under soapy/ match by
    their module path."""
    src = os.path.join(ROOT, "crates", crate, "src")
    found = []
    for path in sorted(glob.glob(os.path.join(src, "**", "*.rs"), recursive=True)):
        rel = os.path.relpath(path, src)
        if "soapy" in rel.lower():
            continue
        with open(path, encoding="utf-8") as f:
            text = f.read()
        for m in ATTRIBUTED_ITEM.finditer(text):
            attrs, kind, name = m.group(1), m.group(2), m.group(3)
            gated = any(line.strip().startswith("#[cfg(") and 'feature = "soapy"' in line
                        and 'not(feature = "soapy")' not in line for line in attrs.splitlines())
            is_test = kind == "mod" or any(line.strip() == "#[test]" for line in attrs.splitlines())
            if gated and is_test and "soapy" not in name.lower():
                found.append(f"{os.path.relpath(path, ROOT)}: {kind} {name}")
    return found


def cargo_test_args(tokens):
    """(option/value pairs, bare flags, unexpected tokens) of the tokens after `cargo test`. A
    valued option with no value, or a value that starts with '-', is reported as unexpected."""
    pairs, bare, unexpected, i = [], [], [], 0
    while i < len(tokens):
        tok = tokens[i]
        if tok in SOAPY_CLI_VALUED and i + 1 < len(tokens) and not tokens[i + 1].startswith("-"):
            pairs.append((tok, tokens[i + 1]))
            i += 2
        elif tok in SOAPY_CLI_BARE:
            bare.append(tok)
            i += 1
        else:
            unexpected.append(tok)
            i += 1
    return pairs, bare, unexpected


class SoapyTestSelectionTests(unittest.TestCase):
    """MAN-520: the non-required test-soapy leg runs manta-input's soapy unit tests and the
    manta-cli test roots the feature can change, not the whole feature-on suite, and the list of
    roots stays equal to the manta-cli test files that mention soapy."""

    def setUp(self):
        self.job = wf.job_block(wf.read("ci-full.yml"), "test-soapy")
        self.assertTrue(self.job, "ci-full.yml: no test-soapy job")
        self.job_steps = wf.steps(self.job)

    def bodies(self):
        return [(wf.run_body(s) or "").strip() for s in self.job_steps]

    def cli_step(self):
        found = [s for s in self.job_steps
                 if (wf.run_body(s) or "").strip().startswith(SOAPY_CLI_TESTS_PREFIX + " ")]
        self.assertEqual(len(found), 1,
                         f"test-soapy: expected one step starting {SOAPY_CLI_TESTS_PREFIX!r}, found {len(found)}")
        return found[0]

    def cli_tokens(self):
        tokens = shlex.split(wf.run_body(self.cli_step()).replace("\\\n", " "))
        self.assertEqual(tokens[:2], ["cargo", "test"])
        return tokens[2:]

    def test_manta_input_runs_only_its_soapy_tests(self):
        found = steps_running(self.job, SOAPY_INPUT_TESTS)
        self.assertEqual(len(found), 1, f"test-soapy: expected one step running {SOAPY_INPUT_TESTS!r}")
        self.assertIsNone(wf.field(found[0], "continue-on-error"),
                          "test-soapy: the manta-input soapy tests must be able to fail the leg")
        skipped = soapy_gated_tests_outside_the_filter("manta-input")
        self.assertFalse(skipped, "these items only build with the soapy feature, but `--lib soapy` skips "
                                  f"them because their test path lacks 'soapy': {skipped}. Put soapy in "
                                  "the test's name or module.")

    def test_manta_cli_runs_every_test_file_that_mentions_soapy(self):
        pairs, _, _ = cargo_test_args(self.cli_tokens())
        listed = [value for opt, value in pairs if opt == "--test"]
        duplicated = sorted({name for name in listed if listed.count(name) > 1})
        self.assertFalse(duplicated, f"test-soapy: --test listed more than once: {duplicated}")
        for name, why in SOAPY_EXTRA_TESTS.items():
            path = os.path.join(ROOT, "crates", "manta-cli", "tests", name + ".rs")
            self.assertTrue(os.path.isfile(path),
                            f"SOAPY_EXTRA_TESTS names {name} ({why}), but {path} does not exist")
        expected = soapy_test_stems("manta-cli") | set(SOAPY_EXTRA_TESTS)
        missing = sorted(expected - set(listed))
        extra = sorted(set(listed) - expected)
        self.assertFalse(missing, "test-soapy: these crates/manta-cli/tests/*.rs mention soapy but the "
                                  f"manta-cli cargo test step has no --test for them: {missing}")
        self.assertFalse(extra, "test-soapy: the manta-cli cargo test step runs test roots that neither "
                                f"mention soapy nor appear in SOAPY_EXTRA_TESTS: {extra}")
        helpers = soapy_test_helpers("manta-cli")
        self.assertFalse(helpers, "shared manta-cli test code mentions soapy, so the roots that use it "
                                  f"cannot be found by text: {helpers}. List those roots in test-soapy and "
                                  "SOAPY_EXTRA_TESTS, then extend this guard.")

    def test_manta_cli_runs_whole_targets_and_the_binary(self):
        pairs, bare, unexpected = cargo_test_args(self.cli_tokens())
        self.assertFalse(unexpected, "test-soapy: the manta-cli cargo test step may carry only -p, --features, "
                                     "--bin and --test with a value, --locked and --no-fail-fast; a name "
                                     "filter or `--` would drop tests that are not named for soapy. "
                                     f"Unexpected: {unexpected}")
        self.assertIn(("--bin", "manta"), pairs,
                      "test-soapy: --bin manta must stay (only its unit tests catch a SoapyOpts::from_file break)")
        self.assertIn("--no-fail-fast", bare,
                      "test-soapy: --no-fail-fast keeps one red test root from hiding another")
        self.assertIn("--locked", bare, "test-soapy: the manta-cli cargo test step must keep --locked (MAN-219)")
        self.assertIsNone(wf.field(self.cli_step(), "continue-on-error"),
                          "test-soapy: the manta-cli soapy tests must be able to fail the leg")

    def test_no_manta_input_integration_test_mentions_soapy(self):
        found = sorted(soapy_test_stems("manta-input")) + soapy_test_helpers("manta-input")
        self.assertFalse(found, "these crates/manta-input/tests/*.rs mention soapy, but test-soapy's "
                                f"manta-input command runs only --lib soapy: {found}. Add them to that "
                                "command and to SoapyTestSelectionTests.")

    def test_clippy_still_builds_every_target_with_the_feature(self):
        found = steps_running(self.job, SOAPY_CLIPPY)
        self.assertEqual(len(found), 1, f"test-soapy: expected one step running {SOAPY_CLIPPY!r}")

    def test_no_step_runs_the_whole_feature_on_suite(self):
        for body in self.bodies():
            for whole in ("cargo test -p manta-input -p manta-cli", "cargo test -p manta-cli -p manta-input"):
                self.assertNotIn(whole, body, "test-soapy: a step runs the whole feature-on suite again")
            if "cargo test" in body:
                self.assertTrue(body == SOAPY_INPUT_TESTS or body.startswith(SOAPY_CLI_TESTS_PREFIX + " "),
                                f"test-soapy: a cargo test step outside the MAN-520 selection: {body!r}")


class VerifierTestsGateTests(unittest.TestCase):
    """MAN-240: the Dependabot diff verifier's tests ride the required `test` job, under the
    Python dependabot-auto-merge.yml runs the verifier with."""

    def setUp(self):
        self.test_job = wf.job_block(wf.read("ci-full.yml"), "ubuntu-support")
        self.verify_job = wf.job_block(wf.read("dependabot-auto-merge.yml"), "verify")

    def test_verifier_tests_run_in_the_required_test_job_on_linux(self):
        found = steps_running(self.test_job, VERIFIER_TESTS)
        self.assertEqual(len(found), 1)
        self.assertEqual(wf.field(found[0], "if"), "runner.os == 'Linux'")

    def test_verifier_tests_use_the_auto_merge_python(self):
        ours, theirs = setup_python_steps(self.test_job), setup_python_steps(self.verify_job)
        self.assertEqual(len(ours), 1)
        self.assertEqual(len(theirs), 1)
        self.assertEqual(wf.field(ours[0], "uses").split()[0], wf.field(theirs[0], "uses").split()[0])
        version = wf.field(wf.sub(theirs[0], "with"), "python-version")
        self.assertIsNotNone(version)
        self.assertEqual(wf.field(wf.sub(ours[0], "with"), "python-version"), version)
        self.assertEqual(wf.field(ours[0], "if"), "runner.os == 'Linux'")
        all_steps = wf.steps(self.test_job)
        setup = all_steps.index(ours[0])
        tests = next(i for i, s in enumerate(all_steps)
                     if (wf.run_body(s) or "").strip() == VERIFIER_TESTS)
        self.assertLess(setup, tests)


COPPA_GIT = "https://github.com/HagaleTechnologies/coppa.git"
PANCETTA_GIT = "https://github.com/HagaleTechnologies/pancetta.git"
# MAN-318: CDLA-Permissive-2.0 is webpki-roots' (Mozilla's CA list, as data).
PERMISSIVE = {"0BSD", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "BSD-2-Clause", "BSD-3-Clause",
              "BSL-1.0", "CDLA-Permissive-2.0", "ISC", "MIT", "Unicode-3.0", "Unlicense", "Zlib"}
SHA_PIN = re.compile(r"^taiki-e/install-action@[0-9a-f]{40}$")


class SupplyChainWorkflowTests(unittest.TestCase):
    def setUp(self):
        self.text = wf.read("supply-chain.yml")
        self.audit = wf.job_block(self.text, "audit")

    def test_required_job_keeps_its_name(self):
        self.assertEqual(wf.field(self.audit, "name"), "Supply Chain")

    def test_runs_cargo_deny_installed_from_a_sha_pinned_action(self):
        installs = [s for s in wf.steps(self.audit)
                    if (wf.field(s, "uses") or "").startswith("taiki-e/install-action@")]
        self.assertEqual(len(installs), 1)
        self.assertRegex(wf.field(installs[0], "uses").split()[0], SHA_PIN)
        self.assertEqual(wf.field(wf.sub(installs[0], "with"), "tool"), "cargo-deny@0.20.2")
        self.assertEqual(len(steps_running(self.audit, "cargo deny --locked check")), 1)

    def test_cargo_audit_is_gone(self):
        code = "\n".join(wf.code_lines(self.text))
        self.assertNotIn("rustsec/audit-check", code)
        self.assertNotIn("audit.toml", code)

    def test_deny_toml_change_triggers_the_scan(self):
        self.assertIn("- 'deny.toml'", "\n".join(wf.code_lines(wf.job_block(self.text, "changes"))))

    def test_daily_schedule_always_scans(self):
        self.assertRegex(self.text, r"(?m)^  schedule:\n    - cron: '[^']+'$")
        outputs = wf.sub(wf.job_block(self.text, "changes"), "outputs")
        self.assertIn("github.event_name == 'schedule' && 'true'", wf.field(outputs, "deps"))

    def test_fail_closed_step_kept(self):
        self.assertTrue(any(wf.field(s, "if") == "needs.changes.result != 'success'"
                            for s in wf.steps(self.audit)))


class DenyPolicyTests(unittest.TestCase):
    def setUp(self):
        with open(os.path.join(ROOT, "deny.toml"), "rb") as f:
            self.cfg = tomllib.load(f)

    def test_every_feature_is_in_the_graph(self):
        self.assertIs(self.cfg["graph"]["all-features"], True)

    def test_advisory_ignores_carry_a_reason(self):
        adv = self.cfg["advisories"]
        self.assertEqual(adv.get("yanked"), "deny")
        for entry in adv.get("ignore", []):
            self.assertRegex(entry["id"], r"^RUSTSEC-\d{4}-\d{4}$")
            self.assertTrue(entry.get("reason", "").strip(), entry)

    def test_only_permissive_licenses(self):
        allow = set(self.cfg["licenses"]["allow"])
        self.assertLessEqual(allow, PERMISSIVE)
        for lic in allow:
            self.assertNotRegex(lic, r"GPL|MPL|EUPL|CDDL|SSPL|CC-BY-SA")

    def test_license_exceptions_name_one_crate_version(self):
        # MAN-573: a licence outside `allow` passes only for a named crate at one version.
        self.assertEqual([(e["crate"], e["allow"]) for e in self.cfg["licenses"].get("exceptions", [])],
                         [("option-ext@0.2.0", ["MPL-2.0"])])

    def test_sources_are_crates_io_coppa_and_pancetta(self):
        src = self.cfg["sources"]
        self.assertEqual(src["unknown-registry"], "deny")
        self.assertEqual(src["unknown-git"], "deny")
        self.assertEqual(src["allow-git"], [COPPA_GIT, PANCETTA_GIT])

    def test_wildcards_denied_except_workspace_paths(self):
        self.assertEqual(self.cfg["bans"]["wildcards"], "deny")
        self.assertIs(self.cfg["bans"]["allow-wildcard-paths"], True)


SHA = "cb4fff9290f643bc4d9ebc1ef26fd8707ed9852d"
CHECKS = ("test (ubuntu-latest)", "test (macos-latest)", "test (windows-latest)")


def run(number=1, status="completed", conclusion="success"):
    return {"id": 100 + number, "run_number": number, "status": status, "conclusion": conclusion,
            "html_url": f"https://example.invalid/runs/{100 + number}"}


def jobs(**overrides):
    out = [{"name": n, "conclusion": overrides.get(n, "success")}
           for n in CHECKS + ("test-soapy (ubuntu-latest)",)]
    out += [{"name": "Create required test check-runs on the reviewed SHA", "conclusion": "skipped"}]
    return [j for j in out if j["conclusion"] != "absent"]


class WindowsVisibilityTests(unittest.TestCase):
    def setUp(self):
        self.text = wf.read("ci-full.yml")

    def test_windows_stays_in_the_test_matrix(self):
        self.assertIn("os: [windows-latest]",
                      "\n".join(wf.job_block(self.text, "windows-support")))

    def test_create_ci_check_mints_the_windows_check_run(self):
        job = wf.job_block(self.text, "create-ci-check")
        body = wf.run_body(wf.step_by_id(job, "create"))
        self.assertIn('-f name="test (windows-latest)"', body)
        self.assertIn('windows_check_id=$windows_id', body)
        self.assertEqual(wf.field(wf.sub(job, "outputs"), "windows_check_id"),
                         "${{ steps.create.outputs.windows_check_id }}")

    def test_create_ci_check_fails_closed_for_every_leg(self):
        # MAN-371: all three check-runs are required, so a failed POST must fail the step; a
        # warning and an empty id would leave the PR on "Expected" behind a green job.
        body = wf.run_body(wf.step_by_id(wf.job_block(self.text, "create-ci-check"), "create"))
        for failing in ("", *CHECKS):
            with self.subTest(failing=failing or "none"), tempfile.TemporaryDirectory() as tmp:
                gh = os.path.join(tmp, "gh")
                with open(gh, "w", encoding="utf-8") as f:
                    f.write('#!/bin/sh\ncase "$*" in *"name=$FAIL_NAME"*) exit 1;; esac\n'
                            'case "$*" in *ubuntu*) echo 11;; *macos*) echo 12;; *windows*) echo 13;; esac\n')
                os.chmod(gh, 0o755)
                script, out = os.path.join(tmp, "create.sh"), os.path.join(tmp, "out")
                with open(script, "w", encoding="utf-8") as f:
                    f.write(body)
                open(out, "w").close()
                env = {"PATH": f"{tmp}:{os.environ.get('PATH', '/usr/bin:/bin')}", "GITHUB_OUTPUT": out,
                       "REPO": "o/r", "HEAD_SHA": "0" * 40, "FAIL_NAME": failing or "-"}
                # The step sets no `shell:`, so the runner runs it as `bash -e {0}`.
                proc = subprocess.run(["bash", "-e", script], env=env, capture_output=True, text=True)
                with open(out, encoding="utf-8") as f:
                    written = f.read().split()
                if not failing:
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertEqual(written, ["ubuntu_check_id=11", "macos_check_id=12",
                                               "windows_check_id=13"])
                else:
                    self.assertNotEqual(proc.returncode, 0, f"a failed {failing} POST must fail the step")
                    self.assertNotIn("::warning::", proc.stdout)
                    self.assertEqual([w for w in written if w.endswith("=")], [], "no empty check-run id")

    def test_relay_reports_the_windows_leg(self):
        # MAN-516: the Windows check-run has its own relay, waiting only on the Windows job.
        relay = wf.job_block(self.text, "relay-windows-check-run")
        step = wf.steps(relay)[-1]
        self.assertEqual(wf.field(wf.sub(step, "env"), "WINDOWS_CHECK_ID"),
                         "${{ needs.create-ci-check.outputs.windows_check_id }}")
        self.assertIn('relay "test (windows-latest)" "$WINDOWS_CHECK_ID"', wf.run_body(step))


class ReleaseCiVerdictTests(unittest.TestCase):
    def test_green_default_jobs_pass_without_hpsdr_jobs(self):
        ok, msg = release_ci.verdict(SHA, [run()], jobs())
        self.assertTrue(ok, msg)
        self.assertTrue(msg.startswith("OK: "))

    def test_windows_only_failure_is_refused_and_named(self):
        ok, msg = release_ci.verdict(SHA, [run(conclusion="failure")],
                                     jobs(**{"test (windows-latest)": "failure"}))
        self.assertFalse(ok)
        self.assertIn("test (windows-latest)=failure", msg)

    def test_surviving_soapy_job_failure_is_refused(self):
        ok, msg = release_ci.verdict(SHA, [run(conclusion="failure")],
                                     jobs(**{"test-soapy (ubuntu-latest)": "failure"}))
        self.assertFalse(ok)
        self.assertIn("test-soapy (ubuntu-latest)=failure", msg)

    def test_unfinished_run_is_refused(self):
        ok, msg = release_ci.verdict(SHA, [run(status="in_progress", conclusion=None)], [])
        self.assertFalse(ok)
        self.assertIn("in_progress", msg)

    def test_missing_run_is_refused(self):
        ok, msg = release_ci.verdict(SHA, [], [])
        self.assertFalse(ok)
        self.assertIn("no ci-full.yml push run", msg)

    def test_a_leg_missing_from_the_matrix_is_refused(self):
        ok, msg = release_ci.verdict(SHA, [run()], jobs(**{"test (windows-latest)": "absent"}))
        self.assertFalse(ok)
        self.assertIn("test (windows-latest)=missing", msg)

    def test_newest_run_decides(self):
        ok, _ = release_ci.verdict(SHA, [run(1, conclusion="failure"), run(2)], jobs())
        self.assertTrue(ok)

    def test_bad_sha_is_a_usage_error_without_an_api_call(self):
        self.assertEqual(release_ci.main(["x", "HagaleTechnologies/manta", "main"]), 2)

    def test_image_build_failure_is_refused_and_named(self):
        # MAN-767: ci-full.yml's docker-image legs are not required checks, but a red one in
        # main's push run must still stop the tag, naming the image build.
        for leg in ("docker image (linux/amd64)", "docker image (linux/arm64)"):
            with self.subTest(leg=leg):
                ok, msg = release_ci.verdict(SHA, [run(conclusion="failure")],
                                             jobs() + [{"name": leg, "conclusion": "failure"}])
                self.assertFalse(ok)
                self.assertIn(f"{leg}=failure", msg)


class ImageBuildGateTests(unittest.TestCase):
    """MAN-767: ci-full.yml builds the release Dockerfile natively for linux/amd64 and linux/arm64
    on every event, checks the loaded image, and pushes nothing."""

    def setUp(self):
        self.text = wf.read("ci-full.yml")
        self.job = wf.job_block(self.text, "docker-image")
        self.assertTrue(self.job, "ci-full.yml: no docker-image job")
        self.steps = wf.steps(self.job)

    def test_job_name_names_the_image_build(self):
        self.assertEqual(wf.field(self.job, "name"), "docker image (${{ matrix.platform }})")

    def test_builds_amd64_and_arm64_natively(self):
        body = "\n".join(self.job)
        self.assertIn("- platform: linux/amd64\n            runner: ubuntu-latest", body)
        self.assertIn("- platform: linux/arm64\n            runner: ubuntu-24.04-arm", body)
        self.assertEqual(wf.field(self.job, "runs-on"), "${{ matrix.runner }}")
        self.assertIn("fail-fast: false", body)
        self.assertNotIn("linux/arm/v7", "\n".join(wf.code_lines(self.job)))
        self.assertFalse(any((wf.field(s, "uses") or "").startswith("docker/setup-qemu-action@")
                             for s in self.steps), "the CI image build runs natively, without QEMU")

    def test_runs_on_every_ci_full_event_it_reaches(self):
        # NATIVE_IF is true for push, merge_group and workflow_dispatch, so main's push run,
        # the one check-release-ci.py reads, always builds the image.
        self.assertEqual(wf.field(self.job, "if"), wf.NATIVE_IF)
        self.assertIsNone(wf.field(self.job, "needs"))

    def test_build_step_loads_the_repo_dockerfile_and_never_pushes(self):
        builds = [s for s in self.steps
                  if (wf.field(s, "uses") or "").startswith("docker/build-push-action@")]
        self.assertEqual(len(builds), 1)
        w = wf.sub(builds[0], "with")
        self.assertEqual(wf.field(w, "context"), ".")
        self.assertEqual(wf.field(w, "platforms"), "${{ matrix.platform }}")
        self.assertEqual(wf.field(w, "load"), "true")
        self.assertIsNone(wf.field(w, "push"))
        self.assertEqual(wf.field(w, "build-args"), "MANTA_GIT_SHA=${{ steps.commit.outputs.sha }}")
        code = "\n".join(wf.code_lines(self.job))
        for forbidden in ("docker/login-action@", "packages:", "secrets.", "environment:", "push: true"):
            self.assertNotIn(forbidden, code)

    def test_loaded_image_is_checked_for_its_commit(self):
        checks = [s for s in self.steps
                  if "scripts/check-soapy-release.py --docker-image" in (wf.run_body(s) or "")]
        self.assertEqual(len(checks), 1)
        self.assertEqual(wf.run_body(checks[0]).strip(),
                         'python3 scripts/check-soapy-release.py --docker-image manta-ci-check:local '
                         '--platform "$PLATFORM" --expect-git-sha "$COMMIT"')
        env = wf.sub(checks[0], "env")
        self.assertEqual(wf.field(env, "PLATFORM"), "${{ matrix.platform }}")
        self.assertEqual(wf.field(env, "COMMIT"), "${{ steps.commit.outputs.sha }}")
        commit = wf.step_by_id(self.job, "commit")
        self.assertIsNotNone(commit)
        self.assertEqual(wf.run_body(commit).strip(),
                         'echo "sha=$(git rev-parse HEAD)" >> "$GITHUB_OUTPUT"')
        order = [wf.field(s, "id") or wf.field(s, "name") or wf.field(s, "uses") for s in self.steps]
        self.assertLess(order.index("merge-main"), order.index("commit"))

    def test_not_a_required_aggregate_dependency(self):
        for platform in ("ubuntu", "macos", "windows"):
            self.assertNotIn("docker-image",
                             wf.field(wf.job_block(self.text, f"{platform}-aggregate"), "needs"))

    def test_man767_decision_record_is_named_and_exists(self):
        refs = set(re.findall(r"docs/DECISIONS/[0-9]{4}-[0-9]{2}-[0-9]{2}-man767-[A-Za-z0-9._-]*?\.md",
                              self.text))
        self.assertTrue(refs, "ci-full.yml never names the MAN-767 decision record")
        for ref in refs:
            self.assertTrue(os.path.isfile(os.path.join(ROOT, ref)), f"ci-full.yml names missing {ref}")


class ReleaseCiWiringTests(unittest.TestCase):
    CMD = 'python3 scripts/check-release-ci.py "$GITHUB_REPOSITORY" "$RELEASE_COMMIT"'

    def setUp(self):
        self.job = wf.job_block(wf.read("release-publish.yml"), "validate-tag")
        self.steps = wf.steps(self.job)

    def test_validate_tag_runs_the_gate_on_tag_pushes(self):
        found = steps_running(self.job, self.CMD)
        self.assertEqual(len(found), 1)
        self.assertEqual(wf.field(found[0], "if"), "github.event_name == 'push'")
        env = wf.sub(found[0], "env")
        self.assertEqual(wf.field(env, "GH_TOKEN"), "${{ github.token }}")
        self.assertEqual(wf.field(env, "RELEASE_COMMIT"), "${{ github.sha }}")

    def test_gate_sits_between_the_ancestry_check_and_the_build(self):
        bodies = [(wf.run_body(s) or "") for s in self.steps]
        ancestry = next(i for i, b in enumerate(bodies) if "check-release-ancestry.sh" in b)
        gate = next(i for i, b in enumerate(bodies) if "check-release-ci.py" in b)
        build = next(i for i, b in enumerate(bodies) if "cargo build --release -p manta-cli" in b)
        self.assertLess(ancestry, gate)
        self.assertLess(gate, build)

    def test_validate_tag_may_read_actions_and_nothing_more(self):
        perms = [l.strip() for l in wf.code_lines(wf.sub(self.job, "permissions")[1:]) if l.strip()]
        self.assertEqual(sorted(perms), ["actions: read", "contents: read"])


ACCEPT = [
    "feat: MAN-133 — manta should support shell completions and a man page like other CLI tools operators already…",
    "fix(dsp,engine,cli,server,testkit): MAN-312 — keep a static crash out of every track",
    "chore(deps): bump syn from 2.0.119 to 3.0.4",
    "ci: MAN-156 — CI should catch dependency, documentation, and platform regressions",
    "feat(cli)!: drop --old-flag",
    'Revert "feat: MAN-301 — grade every spot"',
]
REJECT = [
    "Add Catalyst starter skills",          # PR #89
    "measure(manta): MAN-19 24h unattended soak harness",  # PR #70: unknown type
    "M1: live audio, one signal",           # PR #5
    "Feat: capitalised type",
    "feat:no space",
    "feat: ",
    "fix(): empty scope",
    "wip: not a type",
]


class PrTitleRuleTests(unittest.TestCase):
    def test_conventional_titles_pass(self):
        for t in ACCEPT:
            with self.subTest(title=t):
                self.assertIsNone(title.problem(t))

    def test_other_titles_fail_with_a_reason(self):
        for t in REJECT:
            with self.subTest(title=t):
                self.assertTrue(title.problem(t))

    def test_unknown_type_lists_the_allowed_ones(self):
        self.assertIn("build, chore, ci, docs, feat, fix, perf, refactor, revert, style, test",
                      title.problem("wip: x"))

    def test_main_exit_codes_and_annotation(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(title.main(["x", "Add Catalyst starter skills"]), 1)
        self.assertTrue(out.getvalue().startswith("::error title=PR title is not a Conventional Commits header::"))
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(title.main(["x", ACCEPT[0]]), 0)
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(title.main(["x"]), 2)


class PrTitleWorkflowTests(unittest.TestCase):
    def setUp(self):
        self.text = wf.read("pr-title.yml")
        self.job = wf.job_block(self.text, "title")

    def test_triggers(self):
        self.assertRegex(self.text, r"(?m)^  pull_request:\n    types: \[opened, edited, reopened, synchronize\]$")
        self.assertRegex(self.text, r"(?m)^  merge_group:\n    types: \[checks_requested\]$")

    def test_job_is_the_check_named_pr_title_and_always_runs(self):
        self.assertEqual(wf.field(self.job, "name"), "PR title")
        self.assertIsNone(wf.field(self.job, "if"))

    def test_title_reaches_the_script_through_env_only(self):
        found = steps_running(self.job, 'python3 scripts/check-pr-title.py "$PR_TITLE"')
        self.assertEqual(len(found), 1)
        self.assertEqual(wf.field(wf.sub(found[0], "env"), "PR_TITLE"),
                         "${{ github.event.pull_request.title }}")
        for step in wf.steps(self.job):
            self.assertNotIn("${{", wf.run_body(step) or "")

    def test_merge_group_passes_and_no_secret_is_used(self):
        self.assertTrue(any(wf.field(s, "if") == "github.event_name == 'merge_group'"
                            for s in wf.steps(self.job)))
        self.assertNotIn("secrets.", "\n".join(wf.code_lines(self.text)))


# Every call is recorded as its arguments, each NUL-terminated, then a record separator, so a test
# can match one argument exactly (a title that is a prefix of another must not match it).
GH_STUB_HEADER = "#!/bin/bash\n{ printf '%s\\0' \"$@\"; printf '\\036'; } >> \"$GH_CALLS\"\n"


def run_step(body, env, gh_script, *, tmp):
    """Run a workflow run: body under GitHub's bash flags with a stub gh first on PATH.
    gh_script is the stub's bash text, run after it records the call in $GH_CALLS.
    Returns (CompletedProcess, GITHUB_OUTPUT text, gh calls as argument lists)."""
    bindir = os.path.join(tmp, "bin")
    os.makedirs(bindir, exist_ok=True)
    gh = os.path.join(bindir, "gh")
    with open(gh, "w", encoding="utf-8") as f:
        f.write(GH_STUB_HEADER + gh_script)
    os.chmod(gh, 0o755)
    script, out, calls = (os.path.join(tmp, n) for n in ("run.sh", "out", "calls"))
    with open(script, "w", encoding="utf-8") as f:
        f.write(body)
    for path in (out, calls):
        open(path, "w").close()
    full_env = {"PATH": f"{bindir}:/usr/bin:/bin", "GITHUB_OUTPUT": out, "GH_CALLS": calls, **env}
    proc = subprocess.run(["bash", "--noprofile", "--norc", "-eo", "pipefail", script],
                          cwd=tmp, env=full_env, capture_output=True, text=True)
    with open(out, encoding="utf-8") as f:
        written = f.read()
    with open(calls, encoding="utf-8") as f:
        recorded = [rec.split("\0")[:-1] for rec in f.read().split("\x1e") if rec]
    return proc, written, recorded


def step_by_name(block, name):
    """The step whose 'name:' is name, or None."""
    for step in wf.steps(block):
        if wf.field(step, "name") == name:
            return step
    return None


def gate_step(job, *, sid=None, name=None):
    block = wf.job_block(wf.read("wait-for-codex.yml"), job)
    step = wf.step_by_id(block, sid) if sid else step_by_name(block, name)
    if step is None:
        raise AssertionError(f"wait-for-codex.yml {job}: no step {sid or name!r}")
    return step


def output_lines(written):
    return written.splitlines()


def has_call(calls, *needles):
    """True when one recorded call carries every needle as an exact argument."""
    return any(all(n in call for n in needles) for call in calls)


def arg_prefixed(call, prefix):
    return [a for a in call if a.startswith(prefix)]


INCOMPLETE_DEF = ('def thread_list_incomplete: (.pageInfo.hasNextPage != false) or '
                  '([.nodes[] | select(.isResolved == false) | select((.comments.totalCount | type) != "number" '
                  'or .comments.totalCount > (.comments.nodes | length))] | length > 0);')
CODEX_BOT = "chatgpt-codex-connector[bot]"
GATE_REPO = "HagaleTechnologies/manta"
GATE_PR = "999"
HEAD_SHA = "a" * 40
LABEL = "codex-clean:" + "a" * 12
RUN_STARTED = "2026-10-16T10:00:00Z"
CHECK_NAME = "Codex review clean (gate before expensive downstream jobs)"


def review_threads(n, *, unresolved=(), long=(), has_next=False, page_info=True):
    """The GraphQL answer for a PR's first page of review threads, as GitHub returns it.
    Threads 1..n; those numbered in `unresolved` are open and started by Codex after RUN_STARTED,
    the rest resolved. A thread numbered in `long` returns 50 of its 51 comments."""
    nodes = []
    for i in range(1, n + 1):
        returned = 50 if i in long else 1
        comments = [{"author": {"login": CODEX_BOT}, "createdAt": "2026-10-16T10:05:00Z",
                     "originalCommit": {"oid": "b" * 40}} for _ in range(returned)]
        nodes.append({"id": f"PRRT_{i}", "isResolved": i not in unresolved, "path": "src/lib.rs",
                      "comments": {"totalCount": 51 if i in long else returned, "nodes": comments}})
    threads = {"nodes": nodes}
    if page_info:
        threads["pageInfo"] = {"hasNextPage": has_next}
    return {"data": {"repository": {"pullRequest": {"reviewThreads": threads}}}}


VERDICT_GH = """case "$*" in
  *"/pulls/"*"--jq .head.sha"*) echo "$HEAD_SHA" ;;
  "api graphql"*) cat "$FIXTURE" ;;
  "label create"*) ;;
  *"/labels"*) ;;
  *) echo "unexpected gh call: $*" >&2; exit 1 ;;
esac
"""
UPDATE_GH = """case "$*" in
  *"check-runs"*"--jq"*) echo 12345 ;;
esac
"""


class CodexThreadListCompletenessTests(unittest.TestCase):
    """MAN-245 scenario 1: a review-thread list the gate could not read in full never reports clean."""

    def setUp(self):
        self.baseline = wf.run_body(gate_step("codex-review-response", sid="baseline"))
        self.verdict_step = gate_step("codex-review-response", sid="compute-verdict")
        self.verdict = wf.run_body(self.verdict_step)
        self.update = wf.run_body(gate_step("codex-review-response", name="Update the check-run"))

    def test_both_thread_queries_request_page_info_and_comment_totals(self):
        for label, body in (("baseline", self.baseline), ("compute-verdict", self.verdict)):
            with self.subTest(step=label):
                self.assertIn("pageInfo { hasNextPage }", body)
                self.assertIn("comments(first: 50) { totalCount nodes", body)

    def test_completeness_def_is_identical_in_both_steps(self):
        for label, body in (("baseline", self.baseline), ("compute-verdict", self.verdict)):
            with self.subTest(step=label):
                self.assertIn(INCOMPLETE_DEF, body)

    def test_compute_verdict_body_has_no_expressions(self):
        self.assertNotIn("${{", self.verdict)
        env = wf.sub(self.verdict_step, "env")
        self.assertEqual(wf.field(env, "BASELINE"), "${{ steps.baseline.outputs.baseline_pure }}")
        self.assertEqual(wf.field(env, "BASELINE_INITIATED"), "${{ steps.baseline.outputs.baseline_initiated }}")
        self.assertEqual(wf.field(env, "BASELINE_INCOMPLETE"), "${{ steps.baseline.outputs.incomplete }}")

    def _verdict(self, fixture, baseline_incomplete=""):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "threads.json")
            with open(path, "w", encoding="utf-8") as f:
                json.dump(fixture, f)
            env = {"GH_TOKEN": "x", "RESOLVE_TOKEN": "y", "REPO": GATE_REPO, "PR": GATE_PR,
                   "HEAD_SHA": HEAD_SHA, "RUN_STARTED": RUN_STARTED, "IS_GENUINE_SYNC": "true",
                   "BASELINE": "", "BASELINE_INITIATED": "", "BASELINE_INCOMPLETE": baseline_incomplete,
                   "FIXTURE": path}
            return run_step(self.verdict, env, VERDICT_GH, tmp=tmp)

    def test_verdict_table(self):
        cases = [  # (case, fixture, BASELINE_INCOMPLETE, exit, incomplete, label POST, log)
            ("over-limit", review_threads(100, has_next=True), "", 1, True, False,
             "Review thread list incomplete"),
            ("truncated thread", review_threads(1, unresolved={1}, long={1}), "", 1, True, False,
             "Review thread list incomplete"),
            ("baseline incomplete", review_threads(3), "true", 1, True, False,
             "Review thread list incomplete"),
            ("missing pageInfo", review_threads(3, page_info=False), "", 1, True, False,
             "Review thread list incomplete"),
            ("control: concern in page", review_threads(100, unresolved={37}), "", 1, False, False,
             "Codex raised 1 new concern(s)"),
            ("control: exactly 100 clean", review_threads(100), "", 0, False, True,
             f"Applied {LABEL}."),
            ("resolved long thread", review_threads(1, long={1}), "", 0, False, True,
             "Applied codex-clean:"),
        ]
        for case, fixture, base_inc, code, incomplete, labelled, log in cases:
            with self.subTest(case=case):
                proc, written, calls = self._verdict(fixture, base_inc)
                self.assertEqual(proc.returncode, code, proc.stdout + proc.stderr)
                self.assertEqual("incomplete=true" in output_lines(written), incomplete, written)
                label_posts = [c for c in calls if f"repos/{GATE_REPO}/issues/{GATE_PR}/labels" in c]
                self.assertEqual(bool(label_posts), labelled, calls)
                self.assertFalse(any("resolveReviewThread" in a for c in calls for a in c), calls)
                self.assertIn(log, proc.stdout)
                if incomplete:
                    self.assertIn("::error::Review thread list incomplete", proc.stdout)

    def _baseline(self, fixture):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "threads.json")
            with open(path, "w", encoding="utf-8") as f:
                json.dump(fixture, f)
            env = {"GH_TOKEN": "x", "REPO": GATE_REPO, "PR": GATE_PR, "SINCE": RUN_STARTED, "FIXTURE": path}
            return run_step(self.baseline, env, VERDICT_GH, tmp=tmp)

    def test_baseline_step_records_incompleteness(self):
        for case, fixture, incomplete in (("over-limit", review_threads(100, has_next=True), "true"),
                                          ("exactly 100 clean", review_threads(100), "false")):
            with self.subTest(case=case):
                proc, written, _ = self._baseline(fixture)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                self.assertIn(f"incomplete={incomplete}", output_lines(written))
                self.assertIn("baseline_pure<<", written)
                self.assertIn("baseline_initiated<<", written)
                if incomplete == "true":
                    self.assertIn("::warning::", proc.stdout)
                    self.assertIn(f"PR #{GATE_PR}", proc.stdout)
                else:
                    self.assertNotIn("::warning::", proc.stdout)

    def _update(self, **env):
        with tempfile.TemporaryDirectory() as tmp:
            base = {"GH_TOKEN": "x", "DISPATCH_TOKEN": "", "REPO": GATE_REPO, "HEAD_SHA": HEAD_SHA,
                    "OUTCOME": "failure", "DISPATCH": "false", "INCOMPLETE": ""}
            return run_step(self.update, {**base, **env}, UPDATE_GH, tmp=tmp)

    def test_update_step_titles_an_incomplete_read(self):
        for incomplete, wanted in (("true", "Review thread list incomplete"),
                                   ("", "Codex raised new concerns")):
            with self.subTest(incomplete=incomplete or "unset"):
                proc, _, calls = self._update(OUTCOME="failure", INCOMPLETE=incomplete)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                patches = [c for c in calls if "PATCH" in c]
                self.assertEqual(len(patches), 1, calls)
                self.assertIn("conclusion=failure", patches[0])
                self.assertEqual(arg_prefixed(patches[0], "output[title]="), [f"output[title]={wanted}"])


# MAN-788 fixtures. The Codex login here is the bare form GraphQL returns; the stub is query-aware
# (the fixture carries firstComment only when the query text asks for it, as GitHub does), so a
# dropped `firstComment` alias cannot pass silently.
CODEX_LOGIN = "chatgpt-codex-connector"
FINDING_SHA = "b" * 40
SEVERITY_GH = """case "$*" in
  *"/pulls/"*"--jq .head.sha"*) echo "$HEAD_SHA" ;;
  *"/compare/"*) cat "$COMPARE" ;;
  *"addPullRequestReviewThreadReply"*) echo '{"data":{}}' ;;
  *"resolveReviewThread"*) echo '{"data":{}}' ;;
  *"reviewThreads(first: 100"*"firstComment: comments(first: 1)"*) cat "$FIXTURE_FC" ;;
  *"reviewThreads(first: 100"*) cat "$FIXTURE_NOFC" ;;
  *"node(id: "*) n=$(cat "$COUNT" 2>/dev/null || echo 0); echo $((n+1)) > "$COUNT"; if [ $((n % 2)) -eq 0 ]; then cat "$LIVE1"; else cat "$LIVE2"; fi ;;
  "label create"*|*"/labels"*) ;;
  *) echo "unexpected gh call: $*" >&2; exit 1 ;;
esac
"""


def badge_body(n):
    return f"**<sub><sub>![P{n} Badge](https://img.shields.io/badge/P{n}-orange?style=flat)</sub></sub>  Title**\n\nbody"


def codex_thread(i, body, *, path="src/lib.rs", resolved=False, author=CODEX_LOGIN, replies=()):
    cs = [{"author": {"login": author}, "createdAt": "2026-10-16T09:00:00Z",
           "originalCommit": {"oid": FINDING_SHA}}]
    cs += [{"author": {"login": a}, "createdAt": "2026-10-16T09:30:00Z", "originalCommit": {"oid": FINDING_SHA}}
           for a in replies]
    return {"id": f"PRRT_{i}", "isResolved": resolved, "path": path, "_body": body,
            "comments": {"totalCount": len(cs), "nodes": cs}}


def threads_page(threads, with_first_comment):
    nodes = []
    for t in threads:
        node = {k: v for k, v in t.items() if k != "_body"}
        if with_first_comment:
            node["firstComment"] = {"nodes": [{"body": t["_body"]}]}
        nodes.append(node)
    return {"data": {"repository": {"pullRequest": {"reviewThreads": {"pageInfo": {"hasNextPage": False},
                                                                      "nodes": nodes}}}}}


class CodexSeverityGateTests(unittest.TestCase):
    """MAN-788: an unresolved Codex-started P0/P1 (or unreadable-badge) thread fails the verdict
    round and is never auto-resolved, even on a genuine synchronize whose commit touched the
    flagged file; P2 and lower keep today's touched-file auto-resolve."""

    def setUp(self):
        self.baseline = wf.run_body(gate_step("codex-review-response", sid="baseline"))
        self.verdict = wf.run_body(gate_step("codex-review-response", sid="compute-verdict"))

    def run_verdict(self, threads, *, genuine=True, baseline=None):
        ids = [t["id"] for t in threads] if baseline is None else baseline
        with tempfile.TemporaryDirectory() as tmp:
            def w(name, obj):
                p = os.path.join(tmp, name)
                with open(p, "w", encoding="utf-8") as f:
                    json.dump(obj, f)
                return p
            files = {"FIXTURE_FC": w("fc.json", threads_page(threads, True)),
                     "FIXTURE_NOFC": w("nofc.json", threads_page(threads, False)),
                     "COMPARE": w("cmp.json", {"merge_base_commit": {"sha": FINDING_SHA},
                                               "files": [{"filename": t["path"]} for t in threads]}),
                     "LIVE1": w("l1.json", {"data": {"node": {"isResolved": False, "comments": {"nodes": [
                         {"author": {"login": CODEX_LOGIN}, "createdAt": "2026-10-16T09:00:00Z"}]}}}}),
                     "LIVE2": w("l2.json", {"data": {"node": {"isResolved": False, "comments": {"nodes": [
                         {"author": {"login": CODEX_LOGIN}}, {"author": {"login": "github-actions"}}]}}}}),
                     "COUNT": os.path.join(tmp, "count")}
            env = {"GH_TOKEN": "x", "RESOLVE_TOKEN": "y", "REPO": GATE_REPO, "PR": GATE_PR,
                   "HEAD_SHA": HEAD_SHA, "RUN_STARTED": RUN_STARTED,
                   "IS_GENUINE_SYNC": "true" if genuine else "false",
                   "BASELINE": json.dumps(ids), "BASELINE_INITIATED": json.dumps(ids),
                   "BASELINE_INCOMPLETE": "false", **files}
            return run_step(self.verdict, env, SEVERITY_GH, tmp=tmp)

    def assertBlocked(self, threads, **kw):
        proc, _, calls = self.run_verdict(threads, **kw)
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertFalse([c for c in calls if f"repos/{GATE_REPO}/issues/{GATE_PR}/labels" in c],
                         "label applied")
        self.assertFalse(any("addPullRequestReviewThreadReply" in a or "resolveReviewThread" in a
                             for c in calls for a in c), "thread touched")
        return proc

    def assertPassesAndResolves(self, threads):
        proc, _, calls = self.run_verdict(threads)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertTrue([c for c in calls if f"repos/{GATE_REPO}/issues/{GATE_PR}/labels" in c])
        self.assertEqual(sum("resolveReviewThread" in a for c in calls for a in c), 1)

    def test_p1_on_a_touched_file_blocks_and_names_the_file(self):
        proc = self.assertBlocked(
            [codex_thread(1, badge_body(1), path="crates/manta-spot/src/validator.rs")])
        self.assertIn("::error::Open P0/P1", proc.stdout)
        self.assertIn("crates/manta-spot/src/validator.rs", proc.stdout)
        self.assertIn("PRRT_1", proc.stdout)

    def test_unreadable_badge_blocks(self):
        for body in ("no badge here", None, "![p1 badge](x)"):
            with self.subTest(body=body):
                self.assertBlocked([codex_thread(1, body)])

    def test_p2_p3_and_p10_keep_auto_resolving(self):
        for n in (2, 3, 10):
            with self.subTest(n=n):
                self.assertPassesAndResolves([codex_thread(1, badge_body(n))])

    def test_p0_blocks(self):
        self.assertBlocked([codex_thread(1, badge_body(0))])

    def test_p1_with_a_maintainer_reply_still_blocks(self):
        self.assertBlocked([codex_thread(1, badge_body(1), replies=["thagale"])])

    def test_p1_beside_p2_names_only_the_p1(self):
        proc = self.assertBlocked([codex_thread(1, badge_body(1), path="a.rs"),
                                   codex_thread(2, badge_body(2), path="b.rs")])
        self.assertIn("a.rs", proc.stdout)
        self.assertNotIn("b.rs", proc.stdout)

    def test_a_resolved_p1_and_a_human_thread_do_not_block(self):
        proc, _, _ = self.run_verdict([codex_thread(1, badge_body(1), resolved=True),
                                       codex_thread(2, "please look", author="thagale")])
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

    def test_rerun_prints_the_severity_line_not_the_rerun_line(self):
        proc = self.assertBlocked([codex_thread(1, badge_body(1))], genuine=False)
        self.assertIn("Open P0/P1", proc.stdout)
        self.assertNotIn("This is a rerun", proc.stdout)

    def test_newline_in_a_path_stays_on_one_error_line(self):
        proc = self.assertBlocked([codex_thread(1, badge_body(1), path="a.rs\n::add-mask::secret")])
        lines = proc.stdout.splitlines()
        self.assertFalse([l for l in lines if l.startswith("::add-mask::")], proc.stdout)
        self.assertEqual(len([l for l in lines if l.startswith("::error::")]), 1, proc.stdout)

    def test_query_asks_for_the_first_comment(self):
        self.assertIn("firstComment: comments(first: 1) { nodes { body } }", self.verdict)

    def test_severity_machinery_lives_only_in_compute_verdict(self):
        for needle in ("def severity:", "def high_severity_safe:", "high_severity_open:",
                       "| select(high_severity_safe | not)"):
            self.assertIn(needle, self.verdict)
        for needle in ("firstComment", "severity", "high_severity"):
            self.assertNotIn(needle, self.baseline)


LABEL_GH = """case "$*" in
  *"/labels"*)
    if [[ " $* " == *" --paginate "* ]]; then cat "$LABELS"; else head -n 100 "$LABELS"; fi ;;
  *"/timeline"*)
    if [ -n "$TIMELINE_FAIL" ]; then exit 1; fi
    cat "$TIMELINE" ;;
  *"/check-runs"*)
    if [ -n "$CHECKS_FAIL" ]; then exit 1; fi
    cat "$CHECKS" ;;
  *) echo "unexpected gh call: $*" >&2; exit 1 ;;
esac
"""
CREATE_GH = """case "$*" in
  *"--jq"*) echo 777 ;;
esac
"""


def labeled(actor, at, name=LABEL):
    return {"event": "labeled", "label": {"name": name}, "actor": {"login": actor}, "created_at": at}


def check_run(app_id, title, conclusion="success", name=CHECK_NAME, completed="2026-10-16T10:00:05Z"):
    # completed_at defaults to just after the gate-verdict label below (10:00:00Z): the verdict
    # step applies the label, then the response job PATCHes the check-run (MAN-245 F1 binding).
    return {"name": name, "app": {"id": app_id}, "conclusion": conclusion,
            "completed_at": completed, "output": {"title": title}}


VERDICT_RUN = check_run(4696353, "Codex review clean")


class CodexCheckRunProvenanceTests(unittest.TestCase):
    """MAN-245 (decision D3): a codex-clean label still passes the gate, and the check-run says
    whether the label was this workflow's own verdict or someone else's override."""

    def setUp(self):
        self.label_body = wf.run_body(gate_step("codex-review-request", sid="existing-label"))
        self.create_body = wf.run_body(gate_step("codex-review-request", sid="create-check"))
        self.update_body = wf.run_body(gate_step("codex-review-response", name="Update the check-run"))

    def _lookup(self, labels, timeline=None, timeline_fail=False, checks=(), checks_fail=False):
        with tempfile.TemporaryDirectory() as tmp:
            lpath, tpath, cpath = (os.path.join(tmp, n) for n in ("labels.txt", "timeline.json", "checks.json"))
            with open(lpath, "w", encoding="utf-8") as f:
                f.write("".join(n + "\n" for n in labels))
            with open(tpath, "w", encoding="utf-8") as f:
                json.dump(timeline or [[]], f)
            with open(cpath, "w", encoding="utf-8") as f:  # pages, as --paginate --slurp returns them
                json.dump([{"total_count": len(checks), "check_runs": list(checks)}], f)
            env = {"GH_TOKEN": "x", "REPO": GATE_REPO, "PR": GATE_PR, "HEAD_SHA": HEAD_SHA,
                   "LABELS": lpath, "TIMELINE": tpath, "TIMELINE_FAIL": "1" if timeline_fail else "",
                   "CHECKS": cpath, "CHECKS_FAIL": "1" if checks_fail else ""}
            return run_step(self.label_body, env, LABEL_GH, tmp=tmp)

    def test_label_lookup(self):
        gate = labeled("github-actions[bot]", "2026-10-16T10:00:00Z")
        human = labeled("thagale", "2026-10-16T11:00:00Z")
        other = labeled("thagale", "2026-10-16T12:00:00Z", name="codex-clean:" + "b" * 12)
        # Any GITHUB_TOKEN workflow labels as github-actions[bot], one defined on an unreviewed
        # branch included; only hagale-agent's completed "Codex review clean" shows a verdict ran.
        forged = [check_run(15368, "Codex review clean"), check_run(4696353, "Codex raised new concerns", "failure"),
                  check_run(4696353, "Codex review clean", name="other")]
        cases = [  # (case, labels, timeline pages, timeline fails, check-runs, check-runs fail,
                   #  already_clean, label_actor, earlier_verdict)
            ("none", ["bug"], None, False, (), False, "false", "", "false"),
            ("gate verdict", [LABEL], [[gate]], False, [VERDICT_RUN], False, "true", "github-actions[bot]", "true"),
            # F1: the verdict check-run must be at or after the latest label event -- the verdict
            # step labels before the response job PATCHes -- so a bot label newer than every
            # verdict check-run was reapplied by another GITHUB_TOKEN workflow: an override.
            ("later bot label, older verdict", [LABEL],
             [[labeled("github-actions[bot]", "2026-10-16T11:00:00Z")]], False,
             [check_run(4696353, "Codex review clean", completed="2026-10-16T09:05:00Z")], False,
             "true", "github-actions[bot]", "false"),
            ("label and verdict check same second", [LABEL], [[gate]], False,
             [check_run(4696353, "Codex review clean", completed="2026-10-16T10:00:00Z")], False,
             "true", "github-actions[bot]", "true"),
            ("workflow label, no verdict check-run", [LABEL], [[gate]], False, forged, False,
             "true", "github-actions[bot]", "false"),
            ("workflow label, check-runs unreadable", [LABEL], [[gate]], False, [VERDICT_RUN], True,
             "true", "github-actions[bot]", "false"),
            ("human override", [LABEL], [[gate], [human, other]], False, [VERDICT_RUN], False,
             "true", "thagale", "false"),
            ("label on page 2", [f"other-{i}" for i in range(100)] + [LABEL], [[human]], False, (), False,
             "true", "thagale", "false"),
            ("timeline unreadable", [LABEL], None, True, [VERDICT_RUN], False, "true", "", "false"),
        ]
        for case, labels, timeline, fail, checks, checks_fail, clean, actor, earlier in cases:
            with self.subTest(case=case):
                proc, written, _ = self._lookup(labels, timeline, fail, checks, checks_fail)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                lines = output_lines(written)
                self.assertIn(f"already_clean={clean}", lines)
                self.assertIn(f"label_actor={actor}", lines)
                self.assertIn(f"earlier_verdict={earlier}", lines)

    def test_later_bot_label_is_titled_an_override(self):
        # F1 (validate attempt 3, PR #327): a github-actions[bot] label applied AFTER an older
        # clean verdict check-run must not read as this workflow's own verdict label. The
        # lookup feeds create-check exactly as the request job does, so the pass-through the
        # validator reproduced -- "Codex review clean (earlier verdict...)" with no warning --
        # becomes override attribution.
        later_label = [[labeled("github-actions[bot]", "2026-10-16T11:00:00Z")]]
        older_verdict = [check_run(4696353, "Codex review clean", completed="2026-10-16T09:05:00Z")]
        genuine_label = [[labeled("github-actions[bot]", "2026-10-16T10:00:00Z")]]
        genuine_verdict = [check_run(4696353, "Codex review clean", completed="2026-10-16T10:00:05Z")]
        for case, timeline, checks, wanted, warning in (
            ("later bot label, older verdict", later_label, older_verdict,
             "Codex review overridden by github-actions[bot] (codex-clean label)", True),
            ("genuine order: label then verdict PATCH", genuine_label, genuine_verdict,
             "Codex review clean (earlier verdict for this revision)", False),
        ):
            with self.subTest(case=case):
                proc, written, _ = self._lookup([LABEL], timeline, checks=checks)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                outs = dict(l.split("=", 1) for l in output_lines(written))
                self.assertEqual(outs["already_clean"], "true")
                proc, written, calls = self._create(ALREADY_CLEAN=outs["already_clean"],
                                                    LABEL_ACTOR=outs["label_actor"],
                                                    EARLIER_VERDICT=outs["earlier_verdict"])
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                posts = [c for c in calls if f"repos/{GATE_REPO}/check-runs" in c]
                self.assertEqual(len(posts), 1, calls)
                self.assertEqual(arg_prefixed(posts[0], "output[title]="), [f"output[title]={wanted}"])
                self.assertEqual("::warning::" in proc.stdout, warning, proc.stdout)

    def _create(self, **env):
        with tempfile.TemporaryDirectory() as tmp:
            base = {"GH_TOKEN": "x", "REPO": GATE_REPO, "HEAD_SHA": HEAD_SHA, "ALREADY_CLEAN": "false",
                    "LABEL_ACTOR": "", "EARLIER_VERDICT": "false", "IS_EXCLUDED_DEPENDABOT": "false",
                    "APP_TOKEN_MINTED": "true", "IS_DRAFT": "false", "PRODUCER_ACTION": "synchronize"}
            return run_step(self.create_body, {**base, **env}, CREATE_GH, tmp=tmp)

    def test_pass_through_titles(self):
        cases = [  # (case, env, title, warning)
            ("draft", {"IS_DRAFT": "true"}, "Draft: not reviewed", False),
            ("dependabot update", {"IS_EXCLUDED_DEPENDABOT": "true"}, "Dependabot update: not sent to Codex", False),
            ("gate verdict label", {"ALREADY_CLEAN": "true", "LABEL_ACTOR": "github-actions[bot]",
                                    "EARLIER_VERDICT": "true"},
             "Codex review clean (earlier verdict for this revision)", False),
            ("workflow label, no verdict check-run", {"ALREADY_CLEAN": "true", "LABEL_ACTOR": "github-actions[bot]"},
             "Codex review overridden by github-actions[bot] (codex-clean label)", True),
            ("human override", {"ALREADY_CLEAN": "true", "LABEL_ACTOR": "thagale"},
             "Codex review overridden by thagale (codex-clean label)", True),
            ("applier unknown", {"ALREADY_CLEAN": "true", "LABEL_ACTOR": ""},
             "Codex review overridden (codex-clean label; applier unknown)", True),
        ]
        for case, env, wanted, warning in cases:
            with self.subTest(case=case):
                proc, written, calls = self._create(**env)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                posts = [c for c in calls if f"repos/{GATE_REPO}/check-runs" in c]
                self.assertEqual(len(posts), 1, calls)
                self.assertIn(f"name={CHECK_NAME}", posts[0])
                self.assertIn("status=completed", posts[0])
                self.assertIn("conclusion=success", posts[0])
                self.assertEqual(arg_prefixed(posts[0], "output[title]="), [f"output[title]={wanted}"])
                self.assertEqual(len(arg_prefixed(posts[0], "output[summary]=")), 1)
                self.assertEqual("::warning::" in proc.stdout, warning, proc.stdout)
                self.assertIn("conclusion=success", output_lines(written))
        with self.subTest(case="all false: a real round"):
            proc, written, calls = self._create()
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            posts = [c for c in calls if f"repos/{GATE_REPO}/check-runs" in c]
            self.assertEqual(len(posts), 1, calls)
            self.assertIn("status=in_progress", posts[0])
            self.assertEqual(arg_prefixed(posts[0], "output[title]="), [])
            self.assertEqual(arg_prefixed(posts[0], "conclusion="), [])
            self.assertIn("conclusion=", output_lines(written))

    def test_no_app_token_fails_instead_of_waiting(self):
        # Codex P1, PR #327: a dependabot[bot]-triggered event on a PR that is not a Dependabot
        # update has no request PAT and no hagale-agent token, so an in_progress check-run made with
        # github.token could never be completed. The review path fails the gate visibly instead.
        request = gate_step("codex-review-request", sid="create-check")
        self.assertEqual(wf.field(wf.sub(request, "env"), "APP_TOKEN_MINTED"),
                         "${{ steps.app-token.outcome == 'success' }}")
        self.assertEqual(wf.field(gate_step("codex-review-request", name="Request a review"), "if"),
                         "steps.create-check.outputs.check_run_id != '' && steps.create-check.outputs.conclusion == ''")
        for minted in ("false", ""):
            with self.subTest(app_token_minted=minted):
                proc, written, calls = self._create(APP_TOKEN_MINTED=minted)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                posts = [c for c in calls if f"repos/{GATE_REPO}/check-runs" in c]
                self.assertEqual(len(posts), 1, calls)
                self.assertIn("status=completed", posts[0])
                self.assertIn("conclusion=failure", posts[0])
                self.assertEqual(arg_prefixed(posts[0], "output[title]="),
                                 ["output[title]=Codex review not requested: event triggered by dependabot[bot]"])
                self.assertIn("::warning::", proc.stdout)
                self.assertIn("conclusion=failure", output_lines(written))
        # A genuine Dependabot update has no app token either, and still passes through as before;
        # so do the other pass-throughs, which need no cross-run write.
        passes = [
            ("dependabot update", {"IS_EXCLUDED_DEPENDABOT": "true"}, "Dependabot update: not sent to Codex"),
            ("draft", {"IS_DRAFT": "true"}, "Draft: not reviewed"),
            ("label override", {"ALREADY_CLEAN": "true", "LABEL_ACTOR": "thagale"},
             "Codex review overridden by thagale (codex-clean label)"),
        ]
        for case, env, wanted in passes:
            with self.subTest(case=case):
                proc, written, calls = self._create(APP_TOKEN_MINTED="false", **env)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                posts = [c for c in calls if f"repos/{GATE_REPO}/check-runs" in c]
                self.assertEqual(len(posts), 1, calls)
                self.assertIn("conclusion=success", posts[0])
                self.assertEqual(arg_prefixed(posts[0], "output[title]="), [f"output[title]={wanted}"])

    def test_clean_verdict_title(self):
        with tempfile.TemporaryDirectory() as tmp:
            env = {"GH_TOKEN": "x", "DISPATCH_TOKEN": "", "REPO": GATE_REPO, "HEAD_SHA": HEAD_SHA,
                   "OUTCOME": "success", "DISPATCH": "false", "INCOMPLETE": ""}
            proc, _, calls = run_step(self.update_body, env, UPDATE_GH, tmp=tmp)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        patches = [c for c in calls if "PATCH" in c]
        self.assertEqual(len(patches), 1, calls)
        self.assertIn("conclusion=success", patches[0])
        self.assertEqual(arg_prefixed(patches[0], "output[title]="), ["output[title]=Codex review clean"])
        self.assertFalse(has_call(calls, "POST"), "DISPATCH=false must not dispatch ci-full.yml")


# The `rules` of ruleset 18658768 (main-protection), read with
# `gh api repos/HagaleTechnologies/manta/rulesets/18658768` on 2026-10-16.
LIVE_2026_10_16 = {"rules": [
    {"type": "deletion"},
    {"type": "non_fast_forward"},
    {"type": "required_linear_history"},
    {"type": "required_status_checks", "parameters": {
        "strict_required_status_checks_policy": True,
        "do_not_enforce_on_create": False,
        "required_status_checks": [
            {"context": "test (macos-latest)"},
            {"context": "test (ubuntu-latest)"},
            {"context": CHECK_NAME},
            {"context": "Supply Chain"},
        ]}},
    {"type": "merge_queue", "parameters": {
        "merge_method": "SQUASH", "max_entries_to_build": 1, "min_entries_to_merge": 1,
        "max_entries_to_merge": 1, "min_entries_to_merge_wait_minutes": 0,
        "grouping_strategy": "ALLGREEN", "check_response_timeout_minutes": 60}},
]}


def ruleset(change=None, add=()):
    """LIVE_2026_10_16 with `change` ({context: integration_id}) applied and `add` entries appended."""
    doc = json.loads(json.dumps(LIVE_2026_10_16))
    checks = next(r for r in doc["rules"] if r["type"] == "required_status_checks")
    entries = checks["parameters"]["required_status_checks"]
    for entry in entries:
        if entry["context"] in (change or {}):
            entry["integration_id"] = change[entry["context"]]
    entries.extend(add)
    return doc


class RequiredCheckSourcesTests(unittest.TestCase):
    """MAN-245 scenario 3: listing the required checks shows each one's allowed source, or the
    recorded decision not to pin it."""

    def run_script(self, doc=None, raw=None):
        stdin = io.StringIO(raw if raw is not None else json.dumps(doc))
        out, err = io.StringIO(), io.StringIO()
        code = sources.main(["required-check-sources.py"], stdin, out, err)
        return code, out.getvalue().splitlines(), err.getvalue()

    def line(self, lines, context):
        found = [l for l in lines if l.startswith(context + " ")]
        self.assertEqual(len(found), 1, lines)
        return found[0]

    def test_live_ruleset_as_read(self):
        code, lines, _ = self.run_script(LIVE_2026_10_16)
        self.assertEqual(code, 1)
        supply = self.line(lines, "Supply Chain")
        self.assertIn("PIN NOT APPLIED", supply)
        self.assertIn("GitHub Actions (15368)", supply)
        for context in ("test (macos-latest)", "test (ubuntu-latest)", CHECK_NAME):
            with self.subTest(context=context):
                line = self.line(lines, context)
                self.assertIn("any source", line)
                self.assertIn("not pinned:", line)

    def test_supply_chain_pinned_as_recorded(self):
        code, lines, _ = self.run_script(ruleset({"Supply Chain": 15368}))
        self.assertEqual(code, 0, lines)
        self.assertIn("pinned as recorded", self.line(lines, "Supply Chain"))
        self.assertIn("GitHub Actions (15368)", self.line(lines, "Supply Chain"))

    def test_supply_chain_pinned_to_the_wrong_app(self):
        code, lines, _ = self.run_script(ruleset({"Supply Chain": 4696353}))
        self.assertEqual(code, 1)
        line = self.line(lines, "Supply Chain")
        self.assertIn("hagale-agent (4696353)", line)
        self.assertIn("recorded GitHub Actions (15368)", line)

    def test_windows_added_unpinned(self):  # MAN-371 owner step O1
        code, lines, _ = self.run_script(ruleset({"Supply Chain": 15368}, [{"context": "test (windows-latest)"}]))
        self.assertEqual(code, 0, lines)
        self.assertIn("not pinned:", self.line(lines, "test (windows-latest)"))

    def test_pr_title_must_be_pinned(self):  # MAN-156 owner step O4
        code, lines, _ = self.run_script(ruleset({"Supply Chain": 15368}, [{"context": "PR title"}]))
        self.assertEqual(code, 1)
        self.assertIn("PIN NOT APPLIED", self.line(lines, "PR title"))
        code, lines, _ = self.run_script(
            ruleset({"Supply Chain": 15368}, [{"context": "PR title", "integration_id": 15368}]))
        self.assertEqual(code, 0, lines)

    def test_unknown_context_has_no_decision(self):
        code, lines, _ = self.run_script(ruleset({"Supply Chain": 15368}, [{"context": "Foo"}]))
        self.assertEqual(code, 1)
        self.assertIn("NO RECORDED DECISION", self.line(lines, "Foo"))

    def test_codex_check_pinned_against_the_record(self):
        for iid in (15368, 4696353):
            with self.subTest(integration_id=iid):
                code, lines, _ = self.run_script(ruleset({"Supply Chain": 15368, CHECK_NAME: iid}))
                self.assertEqual(code, 1)
                self.assertIn("BUT recorded not pinned:", self.line(lines, CHECK_NAME))

    def test_unusable_input_is_a_usage_error(self):
        no_checks = {"rules": [r for r in LIVE_2026_10_16["rules"] if r["type"] != "required_status_checks"]}
        for case, kwargs in (("no required_status_checks rule", {"doc": no_checks}),
                             ("invalid JSON", {"raw": "{not json"}),
                             ("not a ruleset", {"raw": "42"})):
            with self.subTest(case=case):
                code, lines, err = self.run_script(**kwargs)
                self.assertEqual(code, 2)
                self.assertEqual(lines, [])
                self.assertIn("usage:", err)

    def test_last_line_names_the_decision_record(self):
        _, lines, _ = self.run_script(LIVE_2026_10_16)
        self.assertEqual(lines[-1], f"decisions: {sources.DECISION_RECORD}")
        self.assertTrue(os.path.isfile(os.path.join(ROOT, sources.DECISION_RECORD)), sources.DECISION_RECORD)

    def test_decision_record_lists_every_recorded_check(self):
        with open(os.path.join(ROOT, sources.DECISION_RECORD), encoding="utf-8") as f:
            record = f.read()
        for context in sources.DECISIONS:
            with self.subTest(context=context):
                self.assertIn(f"`{context}`", record)

    def test_script_runs_as_a_command(self):
        proc = subprocess.run([os.path.join(ROOT, "scripts", "required-check-sources.py")],
                              input=json.dumps(LIVE_2026_10_16), capture_output=True, text=True)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("PIN NOT APPLIED", proc.stdout)


# A literal check-run name in a Checks API POST (`-f name="$name"` is a GraphQL repository name).
CHECK_POST_NAME = re.compile(r'-f name="([^"$][^"]*)"')


def workflow_texts():
    for path in sorted(glob.glob(os.path.join(ROOT, ".github", "workflows", "*.yml"))):
        yield os.path.basename(path), wf.read(os.path.basename(path))


class PinnedCheckProducerTests(unittest.TestCase):
    """A check pinned to one app must have exactly one producer on every path, or the pin stalls
    every merge: one native job of that name, and no Checks API POST of it."""

    def test_pinned_checks_have_one_native_producer(self):
        pinned = [c for c, d in sources.DECISIONS.items() if d[0] == "pin"]
        self.assertEqual(sorted(pinned), ["PR title", "Supply Chain"])
        jobs, posted = {}, set()
        for name, text in workflow_texts():
            for job in wf.job_ids(text):
                jobs.setdefault(wf.field(wf.job_block(text, job), "name") or job, []).append(f"{name}:{job}")
            for line in wf.code_lines(text):
                posted.update(CHECK_POST_NAME.findall(line))
        for context in pinned:
            with self.subTest(context=context):
                self.assertEqual(sources.DECISIONS[context][1], 15368)
                self.assertEqual(len(jobs.get(context, [])), 1, jobs.get(context))
                self.assertNotIn(context, posted)
        unpinned = {c for c, d in sources.DECISIONS.items() if d[0] == "unpinned"}
        self.assertEqual(posted, unpinned, "the Checks-API POST sites create exactly the unpinned checks")


class MainAlertWatchTests(unittest.TestCase):
    """MAN-241: main-alert.yml kept watching `Release` after release.yml was deleted. A
    workflow_run filter entry naming no workflow never fires, so every watched name must exist."""

    def test_every_watched_workflow_exists(self):
        names = set()
        for path in wf.workflow_files():
            m = re.search(r"^name:\s*(.+?)\s*$", wf.read(os.path.basename(path)), re.M)
            if m:
                names.add(m.group(1).strip("'\""))
        lines = wf.read("main-alert.yml").splitlines()
        trigger = wf.sub(lines[lines.index("on:"):], "workflow_run")
        self.assertIsNotNone(trigger, "main-alert.yml: no workflow_run trigger")
        workflows = wf.sub(trigger, "workflows")
        self.assertIsNotNone(workflows, "main-alert.yml: workflow_run has no workflows list")
        # code_lines drops comment lines, so an entry after one is still checked.
        watched = [line.strip()[2:].strip().strip("'\"")
                   for line in wf.code_lines(workflows[1:]) if line.strip().startswith("- ")]
        self.assertTrue(watched, "main-alert.yml: workflows is not a block list")
        self.assertEqual([w for w in watched if w not in names], [])


class ShardedRequiredChecksTests(unittest.TestCase):
    def test_doctests_run_every_package(self):
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos', 'windows'):
            support = wf.job_block(text, f'{platform}-support')
            matches = [step for step in wf.steps(support)
                       if wf.field(step, 'id') == 'doctests']
            self.assertEqual(len(matches), 1)
            step = matches[0]
            self.assertEqual(wf.field(step, 'shell'), 'bash')
            self.assertIsNone(wf.field(step, 'continue-on-error'))
            if platform != 'windows':
                self.assertEqual(wf.field(wf.sub(step, 'env'), 'CARGO_TERM_COLOR'), 'never')
            self.assertIn('set -o pipefail', wf.run_body(step))
            self.assertIn('cargo test --workspace --doc --locked --no-fail-fast 2>&1 | tee doctest-output.log', wf.run_body(step))
            record = next(s for s in wf.steps(support)
                          if wf.field(s, 'name') == 'Record support and doctest results')
            for key in ('parse_doctest_failures', 'doctestFailures', 'omittedDoctestFailures', 'doctestOutputTail'):
                self.assertIn(key, wf.run_body(record))

    def test_unix_doctest_failure_keeps_both_packages(self):
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos'):
            with self.subTest(platform=platform), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root/'rust-toolchain.toml').write_text((Path(ROOT)/'rust-toolchain.toml').read_text())
                (root/'Cargo.toml').write_text('[workspace]\nmembers = ["a", "b"]\nresolver = "2"\n')
                for crate in ('a', 'b'):
                    (root/crate/'src').mkdir(parents=True)
                    (root/crate/'Cargo.toml').write_text(f'[package]\nname = "{crate}"\nversion = "0.1.0"\nedition = "2021"\n')
                    (root/crate/'src/lib.rs').write_text(f'/// ```\n/// assert!(false, "{crate} failed");\n/// ```\npub fn marker() {{}}\n')
                subprocess.run(['cargo', 'generate-lockfile', '--offline'], cwd=root, check=True, capture_output=True)
                (root/'scripts').mkdir()
                for name in ('ci-failure-summary.py', 'ci-flake-classes.json'):
                    shutil.copyfile(Path(ROOT)/'scripts'/name, root/'scripts'/name)
                support = wf.job_block(text, f'{platform}-support')
                step = wf.step_by_id(support, 'doctests')
                env = {**os.environ, 'CARGO_TERM_COLOR': wf.field(wf.sub(step, 'env'), 'CARGO_TERM_COLOR')}
                proc = subprocess.run(['bash', '-c', wf.run_body(step)], cwd=root, env=env, text=True, capture_output=True)
                self.assertNotEqual(proc.returncode, 0)
                for crate in ('a', 'b'):
                    self.assertIn(f'Doc-tests {crate}', proc.stdout)
                record = next(s for s in wf.steps(support) if wf.field(s, 'name') == 'Record support and doctest results')
                env.update(SUPPORT_RESULT='failure', DOCTEST_RESULT='failure', SUPPORT_STARTED='1', GITHUB_RUN_ID='1', RUNNER_OS=platform)
                subprocess.run(['bash', '-c', wf.run_body(record)], cwd=root, env=env, check=True)
                evidence = json.loads((root/'support-evidence.json').read_text())
                self.assertEqual({f['crate'] for f in evidence['doctestFailures']}, {'a', 'b'})

    def test_support_record_survives_a_failed_checkout(self):
        # A failed checkout leaves neither doctest-output.log nor scripts/, and the
        # upload step is if-no-files-found: error, so the record must still be written.
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos', 'windows'):
            with self.subTest(platform=platform), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                support = wf.job_block(text, f'{platform}-support')
                record = next(s for s in wf.steps(support)
                              if wf.field(s, 'name') == 'Record support and doctest results')
                bindir = os.path.join(tmp, 'bin')
                os.mkdir(bindir)
                for name in ('python', 'python3'):
                    os.symlink(sys.executable, os.path.join(bindir, name))
                env = {**os.environ, 'PATH': bindir + os.pathsep + os.environ['PATH'],
                       'SUPPORT_RESULT': 'failure', 'DOCTEST_RESULT': 'skipped', 'SUPPORT_STARTED': '1',
                       'GITHUB_RUN_ID': '1', 'RUNNER_OS': platform}
                subprocess.run(['bash', '-c', wf.run_body(record)], cwd=root, env=env, check=True)
                evidence = json.loads((root/'support-evidence.json').read_text())
                self.assertEqual(evidence['conclusion'], 'failure')
                self.assertEqual(evidence['doctests'], 'skipped')
                self.assertEqual(evidence['doctestFailures'], [])
                self.assertEqual(evidence['omittedDoctestFailures'], 0)
                self.assertEqual(evidence['doctestOutputTail'], '')

    def test_failure_summary_is_wired_fail_open(self):
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos', 'windows'):
            shards = wf.steps(wf.job_block(text, f'{platform}-shards'))
            runner = next(s for s in shards if 'ci-shards.py --count 8 --shard' in (wf.run_body(s) or ''))
            self.assertIsNone(wf.field(runner, 'continue-on-error'))
            summary = [s for s in shards if 'scripts/ci-failure-summary.py' in (wf.run_body(s) or '')]
            self.assertEqual(len(summary), 1)
            self.assertIn('--shard ${{ matrix.shard }}', wf.run_body(summary[0]))
            self.assertEqual(wf.field(summary[0], 'if'), 'always()')
            self.assertEqual(wf.field(summary[0], 'continue-on-error'), 'true')
            if platform != 'windows':
                self.assertEqual(wf.field(summary[0], 'timeout-minutes'), '1')
            aggregate = wf.job_block(text, f'{platform}-aggregate')
            steps = wf.steps(aggregate)
            self.assertIn('length == 3', wf.run_body(steps[0]))
            self.assertEqual(wf.field(aggregate, 'timeout-minutes'), '10')
            for step in steps[1:]:
                self.assertEqual(wf.field(step, 'if'), 'always()')
                self.assertEqual(wf.field(step, 'continue-on-error'), 'true')
                self.assertIsNotNone(wf.field(step, 'timeout-minutes'))
            self.assertIn('--expect-shards 8', wf.run_body(steps[-1]))
            self.assertIn('persist-credentials: false', '\n'.join(steps[1]))
            self.assertIn('sparse-checkout-cone-mode: false', '\n'.join(steps[1]))
            self.assertIn(f'pattern: shard-{platform}-latest-*', '\n'.join(aggregate))
            self.assertIn(f'name: build-{platform}-latest', '\n'.join(aggregate))
            self.assertIn(f'name: support-{platform}', '\n'.join(aggregate))

    def test_unix_summary_steps_render_a_classified_failure(self):
        text = wf.read('ci-full.yml')
        record = {'index': 3, 'results': [{'key': 'pkg::test::health_command', 'exitCode': 1,
                  'failedTests': ['health_escapes_peer_text'], 'failureExcerpts': {'health_escapes_peer_text': 'Address already in use'}}]}
        for platform in ('ubuntu', 'macos'):
            with self.subTest(platform=platform), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root/'scripts').mkdir()
                for name in ('ci-failure-summary.py', 'ci-flake-classes.json'):
                    shutil.copyfile(Path(ROOT)/'scripts'/name, root/'scripts'/name)
                (root/'shard-evidence').mkdir()
                (root/'shard-evidence'/f'{platform}-latest-3.json').write_text(json.dumps(record))
                (root/f'{platform}-evidence/shards').mkdir(parents=True)
                (root/f'{platform}-evidence/shards/3.json').write_text(json.dumps(record))
                summary = root/'summary.md'
                env = {**os.environ, 'GITHUB_STEP_SUMMARY': str(summary), 'RESULTS': json.dumps({f'{platform}-shards': {'result': 'failure'}})}
                for job in (f'{platform}-shards', f'{platform}-aggregate'):
                    steps = wf.steps(wf.job_block(text, job))
                    step = next(s for s in steps if 'scripts/ci-failure-summary.py' in (wf.run_body(s) or ''))
                    body = wf.run_body(step).replace('${{ matrix.os }}', f'{platform}-latest').replace('${{ matrix.shard }}', '3')
                    subprocess.run(['bash', '-c', body], cwd=root, env=env, check=True)
                rendered = summary.read_text()
                self.assertEqual(rendered.count('| 3 | health_command | health_escapes_peer_text | port reuse |'), 2)
                self.assertEqual(rendered.count(f'{"Linux" if platform == "ubuntu" else "macOS"} ({platform}-latest)'), 2)

    def test_unix_graph_is_complete_and_independent(self):
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos', 'windows'):
            aggregate = wf.job_block(text, f'{platform}-aggregate')
            self.assertEqual(wf.field(aggregate, 'name'), f'test ({platform}-latest)')
            self.assertEqual(wf.field(aggregate, 'needs'), f'[{platform}-support, {platform}-build, {platform}-shards]')
            self.assertIn('always() &&', wf.field(aggregate, 'if'))
            self.assertIn('github.event.pull_request.head.repo.full_name != github.repository', wf.field(aggregate, 'if'))
            shards = wf.job_block(text, f'{platform}-shards')
            self.assertIn('shard: [0, 1, 2, 3, 4, 5, 6, 7]', '\n'.join(shards))
            self.assertIn('fail-fast: false', '\n'.join(shards))
            self.assertNotIn('max-parallel', '\n'.join(shards))
            self.assertEqual(wf.field(shards, 'timeout-minutes'), '90')  # MAN-523/568: room for ten repeats, whole helper-wide targets included
            self.assertEqual(wf.field(shards, 'needs'), f'{platform}-build')
            self.assertTrue(any('scripts/ci-shards.py --count 8' in (wf.run_body(s) or '')
                                and '--from-bundle' in (wf.run_body(s) or '') for s in wf.steps(shards)))
            # MAN-518: one build job per OS compiles every test executable once.
            build = wf.job_block(text, f'{platform}-build')
            self.assertEqual(wf.field(build, 'timeout-minutes'), '35')
            self.assertIn('fail-fast: false', '\n'.join(build))
            self.assertIn(f'os: [{platform}-latest]', '\n'.join(build))
            builds = [s for s in wf.steps(build) if 'scripts/ci-shards.py --count 8' in (wf.run_body(s) or '')]
            self.assertEqual(len(builds), 1)
            self.assertIn('--build-bundles test-bundles', wf.run_body(builds[0]))
            upload = next(s for s in wf.steps(shards) if 'actions/upload-artifact@' in (wf.field(s, 'uses') or ''))
            self.assertEqual(wf.field(upload, 'if'), 'always()')
            support = wf.job_block(text, f'{platform}-support')
            doctest_steps = [step for step in wf.steps(support) if wf.field(step, 'id') == 'doctests']
            self.assertEqual(len(doctest_steps), 1)
            self.assertEqual(steps_running(support, 'cargo test --workspace --locked'), [])
            self.assertFalse(any('--no-run' in (wf.run_body(s) or '') or 'ci-shards.py' in (wf.run_body(s) or '')
                                 for s in wf.steps(support)))
            self.assertIsNone(wf.field(build, 'needs'))
            self.assertIsNone(wf.field(support, 'needs'))
            if platform != 'windows':
                self.assertEqual(len(steps_running(support, 'python3 -m unittest scripts.tests.test_ci_shards -v')), 1)
        self.assertNotIn('test', wf.job_ids(text))
        # MAN-516: Unix check-runs are relayed from the aggregates alone; Windows has its own relay.
        self.assertNotIn('relay-check-runs', wf.job_ids(text))
        unix = wf.job_block(text, 'relay-unix-check-runs')
        self.assertEqual(wf.field(unix, 'needs'), '[create-ci-check, ubuntu-aggregate, macos-aggregate]')
        windows = wf.job_block(text, 'relay-windows-check-run')
        self.assertEqual(wf.field(windows, 'needs'), '[create-ci-check, windows-aggregate]')
        for relay in (unix, windows):
            self.assertEqual(wf.field(relay, 'if'), "always() && github.event_name == 'workflow_dispatch'")
            self.assertEqual(wf.field(wf.sub(relay, 'environment'), 'name'), 'codex-review')

    def test_aggregate_verdict_fails_closed(self):
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos', 'windows'):
            aggregate = wf.job_block(text, f'{platform}-aggregate')
            body = wf.run_body(wf.steps(aggregate)[0])
            # (build, shards, support, expected); None leaves the key out. A failed build skips
            # the shards, and the old two-key shape (no build) must not pass either.
            for build, shard, support, expected in [
                    ('success', 'success', 'success', 0),
                    ('success', 'failure', 'success', 1), ('success', 'cancelled', 'success', 1),
                    ('success', 'skipped', 'success', 1), ('success', 'success', 'failure', 1),
                    ('success', 'success', 'cancelled', 1), ('success', 'success', 'skipped', 1),
                    ('success', 'success', None, 1),
                    ('success', None, 'success', 1),
                    ('failure', 'skipped', 'success', 1), ('cancelled', 'skipped', 'success', 1),
                    ('skipped', 'skipped', 'success', 1), ('failure', 'success', 'success', 1),
                    ('cancelled', 'success', 'success', 1), ('skipped', 'success', 'success', 1),
                    (None, 'success', 'success', 1)]:
                results = {}
                if support is not None:
                    results[f'{platform}-support'] = {'result': support}
                if build:
                    results[f'{platform}-build'] = {'result': build}
                if shard:
                    results[f'{platform}-shards'] = {'result': shard}
                proc = subprocess.run(['bash', '-c', body], env={**os.environ, 'RESULTS': json.dumps(results)}, capture_output=True)
                self.assertEqual(proc.returncode, expected, (build, shard, support, proc.stderr))

    def test_support_record_passes_the_audit_as_uploaded(self):
        # MAN-565 (Codex, PR #591): `ci-shards.py --audit` reads the support record's `started`, so
        # each support job records its own start time and the uploaded record audits unrepaired.
        ci_shards = _load('ci_shards', os.path.join(ROOT, 'scripts', 'ci-shards.py'))
        records = [dict(index=i, count=2, inventory=[], selected=[], results=[]) for i in range(2)]
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos', 'windows'):
            with self.subTest(platform=platform), tempfile.TemporaryDirectory() as tmp:
                support = wf.job_block(text, f'{platform}-support')
                start = wf.step_by_id(support, 'support-start')
                self.assertIsNotNone(start, f'{platform}-support: no support-start step')
                self.assertIsNone(wf.field(start, 'if'))
                ids = [wf.field(s, 'id') for s in wf.steps(support)]
                self.assertLess(ids.index('support-start'), ids.index('doctests'))
                record = next(s for s in wf.steps(support)
                              if wf.field(s, 'name') == 'Record support and doctest results')
                self.assertEqual(wf.field(wf.sub(record, 'env'), 'SUPPORT_STARTED'),
                                 '${{ steps.support-start.outputs.epoch }}')
                bindir = os.path.join(tmp, 'bin')
                os.mkdir(bindir)
                for name in ('python', 'python3'):
                    os.symlink(sys.executable, os.path.join(bindir, name))
                output = os.path.join(tmp, 'github-output')
                env = {**os.environ, 'PATH': bindir + os.pathsep + os.environ['PATH'], 'GITHUB_OUTPUT': output}
                workflow_started = int(time.time())
                subprocess.run(['bash', '-c', wf.run_body(start)], env=env, check=True)
                with open(output, encoding='utf-8') as f:
                    outputs = dict(line.rstrip('\n').split('=', 1) for line in f if line.strip())
                env.update(SUPPORT_RESULT='success', DOCTEST_RESULT='success', SUPPORT_STARTED=outputs['epoch'],
                           GITHUB_RUN_ID='1', RUNNER_OS=platform)
                os.mkdir(os.path.join(tmp, 'scripts'))
                for name in ('ci-failure-summary.py', 'ci-flake-classes.json'):
                    shutil.copyfile(os.path.join(ROOT, 'scripts', name), os.path.join(tmp, 'scripts', name))
                subprocess.run(['bash', '-c', wf.run_body(record)], cwd=tmp, env=env, check=True)
                completed = time.time()
                with open(os.path.join(tmp, 'support-evidence.json'), encoding='utf-8') as f:
                    evidence = json.load(f)
                self.assertEqual(evidence['started'], int(outputs['epoch']))
                # Real wall-clock bounds around the two steps, as the hosted audit uses.
                self.assertEqual(ci_shards.audit_evidence(records, evidence, workflow_started, completed),
                                 completed - workflow_started)

    def test_build_job_uploads_one_bundle_per_shard(self):
        # MAN-518: the build job cuts one slice per shard; every shard index has its own upload.
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos', 'windows'):
            shards = wf.job_block(text, f'{platform}-shards')
            m = re.search(r'^\s*shard: \[([0-9, ]+)\]$', '\n'.join(shards), re.M)
            self.assertIsNotNone(m, f'{platform}-shards: no shard matrix list')
            indices = [int(x) for x in m.group(1).split(',')]
            self.assertEqual(indices, list(range(len(indices))))
            build = wf.job_block(text, f'{platform}-build')
            for job in (shards, build):
                counts = {int(c) for s in wf.steps(job)
                          for c in re.findall(r'scripts/ci-shards\.py --count (\d+)', wf.run_body(s) or '')}
                self.assertEqual(counts, {len(indices)})
            uploads = [s for s in wf.steps(build) if (wf.field(s, 'uses') or '').startswith('actions/upload-artifact@')]
            bundles = {}
            for step in uploads:
                with_block = wf.sub(step, 'with')
                self.assertIsNotNone(with_block)
                name = wf.field(with_block, 'name')
                if name == 'build-${{ matrix.os }}':
                    self.assertEqual(wf.field(step, 'if'), 'always()')
                    self.assertEqual(wf.field(with_block, 'path'), 'build-evidence/*.json')
                    self.assertEqual(wf.field(with_block, 'if-no-files-found'), 'error')
                    bundles.setdefault('evidence', []).append(step)
                    continue
                m = re.fullmatch(r'test-bundle-\$\{\{ matrix\.os \}\}-(\d+)', name or '')
                self.assertIsNotNone(m, f'{platform}-build: unexpected upload {name}')
                i = int(m.group(1))
                self.assertNotIn(i, bundles, f'{platform}-build: two uploads for slice {i}')
                bundles[i] = step
                self.assertEqual(wf.field(with_block, 'path'), f'test-bundles/slice-{i}.tar.gz')
                self.assertEqual(wf.field(with_block, 'compression-level'), '0')
                self.assertEqual(wf.field(with_block, 'retention-days'), '1')
                self.assertEqual(wf.field(with_block, 'if-no-files-found'), 'error')
            self.assertEqual(len(bundles.pop('evidence', [])), 1, f'{platform}-build: one evidence upload')
            self.assertEqual(sorted(bundles), indices)

    def test_shards_run_their_bundle_without_a_compiler(self):
        # MAN-518: a shard downloads its slice and runs it; nothing in the job compiles.
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos', 'windows'):
            job_steps = wf.steps(wf.job_block(text, f'{platform}-shards'))
            downloads = [i for i, s in enumerate(job_steps)
                         if (wf.field(s, 'uses') or '').startswith('actions/download-artifact@')]
            self.assertEqual(len(downloads), 1, f'{platform}-shards: expected one download step')
            with_block = wf.sub(job_steps[downloads[0]], 'with')
            self.assertIsNotNone(with_block)
            self.assertEqual(wf.field(with_block, 'name'), 'test-bundle-${{ matrix.os }}-${{ matrix.shard }}')
            self.assertEqual(wf.field(with_block, 'path'), 'test-bundle')
            runs = [i for i, s in enumerate(job_steps) if 'scripts/ci-shards.py' in (wf.run_body(s) or '')]
            self.assertEqual(len(runs), 1, f'{platform}-shards: expected one ci-shards.py step')
            self.assertLess(downloads[0], runs[0])
            self.assertIn('--from-bundle test-bundle/slice-${{ matrix.shard }}.tar.gz', wf.run_body(job_steps[runs[0]]))
            for step in job_steps:
                uses = wf.field(step, 'uses') or ''
                self.assertFalse(uses.startswith(('dtolnay/rust-toolchain@', 'Swatinem/rust-cache@')), uses)
                body = wf.run_body(step) or ''
                self.assertNotIn('check-rust-toolchain-pin', body)
                self.assertIsNone(re.search(r'\b(cargo|rustc|rustup)\b', body), body)
            apt = [s for s in job_steps if 'apt-get install -y libasound2-dev' in (wf.run_body(s) or '')]
            self.assertEqual(len(apt), 1, f'{platform}-shards: the Linux apt step is gone')
            self.assertEqual(wf.field(apt[0], 'if'), "runner.os == 'Linux'")

    def run_relay(self, job, results, ids):
        """PATCH calls (one string each) of a relay job's real step body, against stub gh."""
        relay = wf.job_block(wf.read('ci-full.yml'), job)
        body = wf.run_body(wf.steps(relay)[-1]).replace('${{ github.run_id }}', '123')
        with tempfile.TemporaryDirectory() as tmp:
            stub = os.path.join(tmp, 'gh')
            with open(stub, 'w') as f:
                f.write('#!/usr/bin/env python3\nimport os,sys\n'
                        'if "--paginate" in sys.argv: print(os.environ["JOBS"])\n'
                        'else:\n with open(os.environ["CALLS"],"a") as f: f.write(" ".join(sys.argv[1:])+"\\n")\n')
            os.chmod(stub, 0o755)
            calls = os.path.join(tmp, 'calls')
            env = {**os.environ, 'PATH': tmp+os.pathsep+os.environ['PATH'], 'CALLS': calls,
                   'JOBS': json.dumps({'jobs': results}), 'REPO': 'o/r', 'APP_TOKEN': 'stub', **ids}
            proc = subprocess.run(['bash', '-e', '-c', body], env=env, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            if not os.path.exists(calls):
                return []
            with open(calls) as f:
                return f.read().splitlines()

    def test_relay_uses_independent_actual_job_results(self):
        unix_ids = {'UBUNTU_CHECK_ID': '11', 'MACOS_CHECK_ID': '12'}
        for mac in ('failure', 'cancelled', 'skipped', None):
            results = [{'name': CHECKS[0], 'conclusion': 'success'},
                       # MAN-516: Windows is still running when the Unix relay fires.
                       {'name': CHECKS[2], 'conclusion': None, 'status': 'in_progress'}]
            if mac is not None:
                results.append({'name': CHECKS[1], 'conclusion': mac})
            with self.subTest(mac=mac):
                written = self.run_relay('relay-unix-check-runs', results, unix_ids)
                self.assertEqual(len(written), 2, written)
                self.assertIn('conclusion=success', written[0])
                self.assertIn('check-runs/11', written[0])
                self.assertIn(f'conclusion={mac or "failure"}', written[1])
                self.assertIn('check-runs/12', written[1])

    def test_windows_relay_marks_only_the_windows_check_run(self):
        # The Unix legs were relayed green; the Windows job then fails (or is missing).
        for windows, expected in (('success', 'success'), ('failure', 'failure'),
                                  ('cancelled', 'cancelled'), (None, 'failure')):
            results = [{'name': CHECKS[0], 'conclusion': 'success'},
                       {'name': CHECKS[1], 'conclusion': 'success'}]
            if windows is not None:
                results.append({'name': CHECKS[2], 'conclusion': windows})
            with self.subTest(windows=windows):
                written = self.run_relay('relay-windows-check-run', results, {'WINDOWS_CHECK_ID': '13'})
                self.assertEqual(len(written), 1, written)
                self.assertIn('check-runs/13', written[0])
                self.assertIn(f'conclusion={expected}', written[0])

    def test_each_relay_reads_only_jobs_it_waits_for(self):
        # relay() marks a job with no conclusion failed, so a relay naming a job outside its
        # `needs` would fail that check-run while the job is still running.
        text = wf.read('ci-full.yml')
        owner = {CHECKS[0]: 'ubuntu-aggregate', CHECKS[1]: 'macos-aggregate', CHECKS[2]: 'windows-aggregate'}
        for job, expected in (('relay-unix-check-runs', {CHECKS[0], CHECKS[1]}),
                              ('relay-windows-check-run', {CHECKS[2]})):
            block = wf.job_block(text, job)
            body = wf.run_body(wf.steps(block)[-1])
            # Any mention of a test job, not just one call form, counts as a lookup.
            named = set(re.findall(r'test \([a-z]+-latest\)', body))
            self.assertEqual(named, expected, job)
            needs = {n.strip() for n in wf.field(block, 'needs').strip('[]').split(',')}
            self.assertTrue({owner[n] for n in named} <= needs, job)

    def test_relays_share_one_fail_closed_relay_function(self):
        # MAN-516: the two relay jobs carry the same relay() so neither drifts from the
        # fail-closed rule (no conclusion found -> the check-run is marked failed).
        text = wf.read('ci-full.yml')
        defs = []
        for job in ('relay-unix-check-runs', 'relay-windows-check-run'):
            body = wf.run_body(wf.steps(wf.job_block(text, job))[-1])
            m = re.search(r'^relay\(\) \{\n.*?^\}$', body, re.M | re.S)
            self.assertIsNotNone(m, job)
            defs.append(m.group(0))
        self.assertEqual(defs[0], defs[1])
        self.assertIn('conclusion="failure"', defs[0])

    SUPPORT_COMMANDS = [
        ('sudo apt-get update && sudo apt-get install -y libasound2-dev', "runner.os == 'Linux'"),
        ('scripts/check-rust-toolchain-pin.sh', None),
        ('cargo fmt --all --check', None),
        ('cargo clippy --workspace --all-targets --locked -- -D warnings', None),
        ('cargo doc --no-deps --workspace --locked', "runner.os == 'Linux'"),
        ('cargo clippy -p manta-engine -p manta-cli --all-targets --features manta-cli/ftx --locked -- -D warnings', "runner.os != 'Windows'"),
        ('cargo test -p manta-engine --features ftx --locked --lib ftx', "runner.os != 'Windows'"),
        ('cargo test -p manta-engine --features ftx --locked --test ftx_band_stream', "runner.os != 'Windows'"),
        ('cargo test -p manta-cli --features ftx --locked --test ftx_acceptance', "runner.os != 'Windows'"),
        ('bash scripts/tests/release-version.test.sh', "runner.os != 'Windows'"),
        ('bash scripts/tests/release-ancestry.test.sh', "runner.os != 'Windows'"),
        ('python3 -m unittest scripts.tests.test_ci_trust_boundary -v', "runner.os != 'Windows'"),
        ('python3 -m unittest scripts.tests.test_release_checksums -v', "runner.os != 'Windows'"),
        ('python3 -m unittest scripts.tests.test_soapy_release -v', "runner.os != 'Windows'"),
        ('python3 -m unittest scripts.tests.test_packaging -v', "runner.os != 'Windows'"),
        ('py=python3\nif [ "${{ runner.os }}" = "Windows" ]; then py=python; fi\n"$py" -m unittest scripts.tests.test_package_release -v', None),
        ('python3 -m unittest scripts.tests.test_package_deb -v', "runner.os != 'Windows'"),
        ('python3 -m unittest scripts.tests.test_score_against_rbn_replay -v', "runner.os != 'Windows'"),
        ('python3 -m unittest scripts.tests.test_corpus -v', "runner.os != 'Windows'"),
        ('python3 -m unittest scripts.tests.test_progress_trend -v', "runner.os != 'Windows'"),
        ('python3 -m unittest scripts.tests.test_score_transcript -v', "runner.os != 'Windows'"),
        ('python3 -m unittest scripts.tests.test_engine_overlap -v', "runner.os != 'Windows'"),
        ('python3 -m unittest scripts.tests.test_ci_gates -v', "runner.os == 'Linux'"),
        ('python3 -m unittest scripts.tests.test_decisions_index -v', "runner.os == 'Linux'"),
        ('python3 -m unittest scripts.tests.test_field_node -v', "runner.os != 'Windows'"),
        ('python3 -m unittest scripts.tests.test_verify_dependabot_diff_safe -v', "runner.os == 'Linux'"),
    ]

    def assert_support_commands(self, support):
        for command, condition in self.SUPPORT_COMMANDS:
            matches = steps_running(support, command)
            self.assertEqual(len(matches), 1, command)
            self.assertEqual(wf.field(matches[0], 'if'), condition, command)

    def test_support_coverage_reference_is_nonempty(self):
        self.assertGreater(len(self.SUPPORT_COMMANDS), 20)
        self.assertIn(('cargo fmt --all --check', None), self.SUPPORT_COMMANDS)
        self.assertIn(('cargo clippy --workspace --all-targets --locked -- -D warnings', None), self.SUPPORT_COMMANDS)
        support = wf.job_block(wf.read('ci-full.yml'), 'ubuntu-support')
        broken = [line for line in support if 'cargo fmt --all --check' not in line]
        with self.assertRaises(AssertionError):
            self.assert_support_commands(broken)

    def test_every_unix_command_has_a_required_home(self):
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos', 'windows'):
            self.assert_support_commands(wf.job_block(text, f'{platform}-support'))

    def test_windows_bundle_smoke_is_native_and_read_only(self):
        text = wf.read('ci-windows-bundle-smoke.yml')
        self.assertIn('  pull_request:', text)
        self.assertIn('types: [opened, reopened, synchronize, ready_for_review]', text)
        self.assertIn('permissions:\n  contents: read', text)
        for forbidden in ('secrets.', 'environment:', 'app-token', 'rust-cache', 'actions/cache', 'paths:', 'test (windows-latest)'):
            self.assertNotIn(forbidden, text)
        jobs = wf.job_ids(text)
        self.assertEqual(len(jobs), 1)
        job = wf.job_block(text, jobs[0])
        self.assertEqual(wf.field(job, 'runs-on'), 'windows-latest')
        self.assertEqual(wf.field(job, 'timeout-minutes'), '15')
        self.assertIsNone(wf.field(job, 'if'))
        self.assertEqual(len(steps_running(job, 'python -m unittest -v scripts.tests.test_ci_shards_windows')), 1)
        checkout = wf.steps(job)[0]
        self.assertEqual(wf.field(wf.sub(checkout, 'with'), 'persist-credentials'), 'false')
        pin = steps_running(job, 'scripts/check-rust-toolchain-pin.sh')
        self.assertEqual(len(pin), 1)
        self.assertEqual(wf.field(pin[0], 'shell'), 'bash')



PRE_PUSH = os.path.join(ROOT, "scripts", "pre-push.sh")


def ci_support_commands():
    """(command, if) for each ubuntu-support `run:` step from the toolchain pin up to the evidence
    step, written the way scripts/pre-push.sh runs it."""
    out, started = [], False
    for s in wf.steps(wf.job_block(wf.read("ci-full.yml"), "ubuntu-support")):
        if wf.field(s, "name") == "Record support and doctest results":
            break
        if wf.field(s, "id") == "doctests":
            continue
        body = (wf.run_body(s) or "").strip()
        started = started or body == "scripts/check-rust-toolchain-pin.sh"
        if not started or not body:
            continue
        suite = re.search(r"-m unittest (scripts\.tests\.test_\w+) -v", body)
        if "\n" in body and suite:  # test_package_release's python/python3 switch
            body = f"python3 -m unittest {suite.group(1)} -v"
        env = wf.sub(s, "env")
        if env:
            body = f'RUSTDOCFLAGS="{wf.field(env, "RUSTDOCFLAGS")}" {body}'
        out.append((body, wf.field(s, "if")))
    return out


def pre_push_list(path_prefix=None):
    env = dict(os.environ)
    if path_prefix:
        env["PATH"] = path_prefix + os.pathsep + env["PATH"]
    return subprocess.run(["bash", PRE_PUSH, "--list"], capture_output=True, text=True,
                          check=True, env=env).stdout.splitlines()


def claude_md_commands():
    """CLAUDE.md's Build and test fence, one command per entry, the brace list expanded."""
    with open(os.path.join(ROOT, "AGENTS.md"), encoding="utf-8") as f:
        build = f.read().split("\n## Build and test", 1)[1].split("\n## ", 1)[0]
    tick3 = "`" * 3  # the fence marker, spelled out so this file has no literal fence
    fence = build.split(tick3 + "sh\n", 1)[1].split(tick3, 1)[0].replace("\\\n", "")
    cmds = []
    for line in (l.strip() for l in fence.splitlines()):
        if not line or line.startswith("#"):
            continue
        brace = re.fullmatch(r"python3 -m unittest -v scripts\.tests\.test_\{([^}]*)\}", line)
        if brace:
            cmds += [f"python3 -m unittest scripts.tests.test_{n.strip()} -v"
                     for n in brace.group(1).split(",")]
        else:
            cmds += [c.strip() for c in line.split(" && ")]
    return cmds


def _stub(directory, name, body):
    path = os.path.join(directory, name)
    with open(path, "w", encoding="utf-8") as f:
        f.write("#!/bin/sh\n" + body)
    os.chmod(path, 0o755)


class PrePushScriptTests(unittest.TestCase):
    """MAN-522: scripts/pre-push.sh runs CLAUDE.md's pre-push list with one command, in the order
    ci-full.yml's ubuntu-support job runs it, then `cargo test --workspace --locked` last, and
    stops at the first failure with the failing command named. These tests fail when the script
    drifts from the workflow or from CLAUDE.md; a PR that changes ubuntu-support's steps changes
    the script in the same PR."""

    def test_full_list_is_ci_support_order_then_workspace_tests(self):
        expected = [cmd for cmd, _ in ci_support_commands()]
        expected.append("cargo test --workspace --locked")
        self.assertEqual(pre_push_list(), expected)

    def test_every_claude_md_command_is_a_step(self):
        def unbash(cmd):
            return cmd[len("bash "):] if cmd.startswith("bash ") else cmd

        listed = [unbash(c) for c in pre_push_list()]
        commands = claude_md_commands()
        self.assertGreater(len(commands), 20)
        for cmd in commands:
            self.assertIn(unbash(cmd), listed, cmd)

    def test_macos_skips_only_ci_linux_only_suites(self):
        linux_only = {cmd for cmd, cond in ci_support_commands()
                      if cond == "runner.os == 'Linux'" and "-m unittest" in cmd}
        self.assertEqual(len(linux_only), 3, linux_only)
        with tempfile.TemporaryDirectory() as d:
            _stub(d, "uname", "echo Darwin\n")
            darwin = pre_push_list(d)
        linux = pre_push_list()
        self.assertEqual(darwin, [c for c in linux if c not in linux_only])

    def test_first_failure_stops_the_run_and_names_the_command(self):
        with open(os.path.join(ROOT, "rust-toolchain.toml"), "rb") as f:
            channel = tomllib.load(f)["toolchain"]["channel"]
        with tempfile.TemporaryDirectory() as d:
            log = os.path.join(d, "cargo.log")
            _stub(d, "cargo", f'echo "$*" >> "{log}"\n'
                              'case "$1" in clippy) exit 7 ;; esac\nexit 0\n')
            _stub(d, "rustc", f'echo "rustc {channel} (stub)"\n')
            # A script that ran on past the failure would reach the python3 suites, and
            # test_ci_gates would run this test again. The stub keeps that a failure, not a loop.
            _stub(d, "python3", f'echo "python3 $*" >> "{log}"\n')
            env = dict(os.environ)
            env["PATH"] = d + os.pathsep + env["PATH"]
            run = subprocess.run(["bash", PRE_PUSH], capture_output=True, text=True, env=env,
                                 cwd=ROOT, timeout=300)
            with open(log, encoding="utf-8") as f:
                calls = f.read().splitlines()
        self.assertEqual(run.returncode, 7, run.stdout + run.stderr)
        self.assertIn("FAILED", run.stderr)
        self.assertIn("cargo clippy --workspace --all-targets --locked -- -D warnings", run.stderr)
        self.assertEqual(calls, ["fmt --all --check",
                                 "clippy --workspace --all-targets --locked -- -D warnings"])


class SocketTestRepeatTests(unittest.TestCase):
    """MAN-523: every OS repeats the socket tests a change adds or edits, from the event's base."""

    BASE = ("${{ github.event_name == 'workflow_dispatch' && github.sha || "
            "github.event_name == 'pull_request' && 'HEAD^1' || "
            "github.event_name == 'merge_group' && github.event.merge_group.base_sha || github.event.before }}")

    def repeat_steps(self, block):
        return [s for s in wf.steps(block) if re.search(r'--repeat-base "\$(?:env:)?REPEAT_BASE"', wf.run_body(s) or '')]

    def test_unix_shards_repeat_from_their_bundle_with_the_event_base(self):
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos', 'windows'):
            steps = self.repeat_steps(wf.job_block(text, f'{platform}-shards'))
            self.assertEqual(len(steps), 1, platform)
            body = wf.run_body(steps[0])
            self.assertIn('scripts/ci-shards.py', body)
            self.assertIn('--from-bundle', body)
            self.assertNotIn('--repeat-count', body)  # fixed at ten in the script
            self.assertEqual(wf.field(wf.sub(steps[0], 'env'), 'REPEAT_BASE'), self.BASE)
            self.assertIsNone(wf.field(steps[0], 'continue-on-error'))
            uploads = [s for s in wf.steps(wf.job_block(text, f'{platform}-shards'))
                       if (wf.field(s, 'uses') or '').startswith('actions/upload-artifact@')]
            self.assertEqual([wf.field(s, 'if') for s in uploads], ['always()'], platform)

    def test_windows_repeats_after_its_ordinary_suite(self):
        block = wf.job_block(wf.read('ci-full.yml'), 'windows-shards')
        repeats = self.repeat_steps(block)
        self.assertEqual(len(repeats), 1)
        body = wf.run_body(repeats[0])
        self.assertIn('--from-bundle', body)
        self.assertIn('--repeat-base "$env:REPEAT_BASE"', body)
        self.assertEqual(wf.field(repeats[0], 'shell'), 'pwsh')
        self.assertEqual(wf.field(wf.sub(repeats[0], 'env'), 'REPEAT_BASE'), self.BASE)
        self.assertIsNone(wf.field(repeats[0], 'continue-on-error'))
        self.assertNotIn('--inventory-only', wf.read('ci-full.yml'))

    def test_the_selector_suite_runs_on_both_unix_supports(self):
        text = wf.read('ci-full.yml')
        for platform in ('ubuntu', 'macos'):
            support = wf.job_block(text, f'{platform}-support')
            self.assertEqual(len(steps_running(support, 'python3 -m unittest scripts.tests.test_socket_test_repeat -v')), 1)


if __name__ == '__main__':
    unittest.main()
