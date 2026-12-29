"""Tests for the MAN-678 analysis host preflight and recording-host audit."""

import argparse
import importlib.util
import io
import json
import os
import re
import shlex
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "analysis-host.py"
spec = importlib.util.spec_from_file_location("analysis_host", SCRIPT)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
BUILD = "cdcd3a610b3e"
VERSION = "manta 0.2.0 (git %s; features: none)" % BUILD


class ClassifyTests(unittest.TestCase):
    def test_analysis_live_and_other_command_lines(self):
        cases = [
            ("/x/target/release/manta decode a.cf32 --json", "analysis"),
            ("manta run --config /etc/manta.toml", "live"),
            ("manta listen", "live"),
            ("manta run --source a.wav --source-iq", "analysis"),
            ("manta-without-sc decode x", "analysis"),
            ("manta.exe bench sensitivity", "analysis"),
            ("manta status", None),
            ("python3 /r/scripts/score-against-rbn.py a b", "analysis"),
            (
                "/Library/Frameworks/Python.framework/Versions/3.12/Resources/Python.app/Contents/MacOS/Python scripts/progress-trend.py nightly",
                "analysis",
            ),
            ("python3 -u scripts/corpus.py score", "analysis"),
            ("python3 -W ignore scripts/corpus.py", "analysis"),
            (
                "python3 scripts/ensemble.py run-check --url http://127.0.0.1:7302/metrics",
                None,
            ),
            ("python3 scripts/ensemble.py gate m.json", "analysis"),
            (
                "/bin/bash /Volumes/data/manta-rec/bench/tools/ab_gate.sh base cand",
                "analysis",
            ),
            ("vim scripts/score-against-rbn.py", None),
            ("python3 -c import scripts/corpus.py", None),
            ("python3 scripts/field-node.py sample", None),
            ("mantaray decode", None),
            ("/usr/sbin/cron", None),
        ]
        for command, expected in cases:
            with self.subTest(command=command):
                self.assertEqual(mod.classify(command), expected)

    def test_also_adds_an_unlisted_driver(self):
        self.assertIsNone(mod.classify("/bin/sh hourly-grade.sh"))
        self.assertEqual(
            mod.classify("/bin/sh hourly-grade.sh", ("hourly-grade.sh",)), "analysis"
        )

    def test_flattened_paths_keep_program_and_script_roles(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp) / "operator's  tools"
            folder.mkdir()
            for name in ("manta", "python3", "ensemble.py", "hourly-grade.sh"):
                (folder / name).touch()
            cases = (
                (f"{folder}/manta run --config local.toml", "live"),
                (f"{folder}/manta decode input.wav", "analysis"),
                (f"{folder}/python3 {folder}/ensemble.py gate m.json", "analysis"),
                (f"python3 {folder}/ensemble.py run-check", None),
                (f"/bin/sh {folder}/hourly-grade.sh", "analysis"),
                (f"vim {folder}/ensemble.py", None),
                (f"python3 -c import {folder}/ensemble.py", None),
                (f"python3 /some/other.py {folder}/ensemble.py", None),
            )
            for command, expected in cases:
                with self.subTest(command=command):
                    self.assertEqual(
                        mod.classify(command, also=("hourly-grade.sh",)), expected
                    )


class PsTests(unittest.TestCase):
    def test_parses_linux_and_macos_ps_output(self):
        for header in ("    PID %CPU COMMAND", "  PID  %CPU ARGS"):
            fixture = (
                header
                + "\n  812  3.0 manta run --config /etc/manta.toml\n  4242 98.0 manta decode a.cf32 --json\n  bad\n"
            )
            self.assertEqual(
                mod.parse_ps(fixture),
                [
                    (812, 3.0, "manta run --config /etc/manta.toml"),
                    (4242, 98.0, "manta decode a.cf32 --json"),
                ],
            )

    def test_a_failed_ps_is_an_error_not_an_empty_list(self):
        from unittest.mock import patch

        with patch.object(mod.subprocess, "run", side_effect=OSError("missing")):
            with self.assertRaises(mod.ProcessListError):
                mod.list_processes()
        with patch.object(
            mod.subprocess,
            "run",
            return_value=subprocess.CompletedProcess([], 1, "", "denied"),
        ), self.assertRaises(mod.ProcessListError):
            mod.list_processes()


class AuditTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.ledger = Path(self.tmp.name) / "audit.jsonl"
        self.now = 1798502400.0

    def args(self, duration=10, interval=5):
        return argparse.Namespace(
            duration_s=duration, interval_s=interval, ledger=str(self.ledger), also=[]
        )

    def run_audit(self, processes, duration=10, interval=5):
        out = io.StringIO()
        iterator = iter(processes)

        def listing():
            value = next(iterator)
            if isinstance(value, (Exception, KeyboardInterrupt)):
                raise value
            return value

        def sleep(seconds):
            self.now += seconds

        result = mod.cmd_audit(
            self.args(duration, interval),
            list_processes=listing,
            clock=lambda: self.now,
            sleep=sleep,
            out=out,
        )
        lines = (
            [json.loads(line) for line in self.ledger.read_text().splitlines()]
            if self.ledger.exists()
            else []
        )
        return result, out.getvalue(), lines

    def test_no_analysis_in_any_sample_passes(self):
        quiet = [
            (1, 2.0, "manta run --config /etc/manta.toml"),
            (2, 1.0, "python3 scripts/ensemble.py run-check --url x"),
            (3, 0.0, "/usr/sbin/cron"),
        ]
        code, output, ledger = self.run_audit([quiet] * 3)
        self.assertEqual(code, 0)
        self.assertEqual(len(output.splitlines()), 4)
        self.assertIn(
            "window: 2026-12-29T00:00:00Z to 2026-12-29T00:00:10Z, 3 samples every 5 s",
            output,
        )
        self.assertIn("analysis processes seen: 0", output)
        self.assertTrue(
            output.endswith(
                "PASS: no analysis process ran on this host in any of 3 samples\n"
            )
        )
        self.assertEqual(len(ledger), 3)
        self.assertTrue(
            all(
                x["kind"] == "audit" and x["ok"] and x["analysis"] == [] for x in ledger
            )
        )
        self.ledger.unlink()
        code, _, ledger = self.run_audit([quiet], duration=0)
        self.assertEqual((code, len(ledger)), (0, 1))

    def test_analysis_in_a_sample_fails_and_names_the_process(self):
        command = "/usr/local/bin/manta decode /Volumes/data/manta-rec/20261230/rx1_0000.cf32 --json"
        code, output, _ = self.run_audit(
            [[], [(4242, 98.0, command)], [(4242, 70.0, command)]]
        )
        self.assertEqual(code, 1)
        self.assertIn("analysis processes seen: 1 (in 2 of 3 samples)", output)
        self.assertRegex(
            output,
            r"pid 4242: 2026-12-29T00:00:05Z to 2026-12-29T00:00:10Z; samples 2; peak 98.0 %CPU",
        )
        self.assertIn(command, output)
        self.assertIn("FAIL: analysis ran on this host", output)

    def test_a_sample_that_cannot_list_processes_fails_the_window(self):
        code, output, ledger = self.run_audit([[], mod.ProcessListError("denied"), []])
        self.assertEqual(code, 1)
        self.assertIn("FAIL: 1 of 3 samples could not list processes", output)
        self.assertEqual(ledger[1]["error"], "denied")
        self.assertFalse(ledger[1]["ok"])

    def test_an_interrupted_audit_reports_the_incomplete_window(self):
        for completed in (0, 1):
            with self.subTest(completed=completed):
                code, output, ledger = self.run_audit(
                    [[]] * completed + [KeyboardInterrupt()]
                )
                self.assertEqual(code, 1, output)
                self.assertEqual(len(ledger), completed)
                self.assertIn(
                    f"FAIL: audit interrupted after {completed} of 3 samples", output
                )
                self.ledger.unlink(missing_ok=True)

    def test_bad_interval_or_duration_is_a_usage_error(self):
        for duration, interval in (
            (10, 0),
            (10, float("nan")),
            (10, 3601),
            (-1, 5),
            (2592001, 5),
        ):
            with self.subTest(duration=duration, interval=interval):
                self.assertEqual(
                    mod.cmd_audit(self.args(duration, interval), out=io.StringIO()), 2
                )


class CheckTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.folder = Path(self.tmp.name)
        self.args = argparse.Namespace(
            recording_host="aldebaran",
            recordings=[str(self.folder)],
            manta="manta",
            build=BUILD,
        )

    def run_check(self, hosts=("rigel",), processes=(), version=VERSION):
        out = io.StringIO()

        def v(_):
            if isinstance(version, Exception):
                raise version
            return version

        code = mod.cmd_check(
            self.args,
            host_names=lambda: set(hosts),
            list_processes=lambda: list(processes),
            run_version=v,
            out=out,
        )
        return code, out.getvalue()

    def recording(self):
        folder = self.folder / "20261228"
        folder.mkdir()
        (folder / "rx1_2300.cf32").write_bytes(b"x" * 70000)
        (folder / "rx1_2300.cf32.meta.jsonl").write_text("{}\n")

    def test_a_separate_host_with_the_named_build_and_readable_recordings_passes(self):
        self.recording()
        code, output = self.run_check()
        self.assertEqual(code, 0)
        self.assertIn("recording host: aldebaran (this host is not it)", output)
        self.assertIn("manta: %s (" % VERSION, output)
        self.assertIn("live manta on this host: none", output)
        self.assertIn("build: %s matches --build" % BUILD, output)
        self.assertIn(
            "1 complete, 0 still recording, 0 without metadata, 0 WAV; read 65536 bytes of 20261228/rx1_2300.cf32",
            output,
        )
        self.assertTrue(
            output.endswith(
                "PASS: this host can run analysis without sharing a CPU with a recorder\n"
            )
        )

    def test_the_recording_host_fails_by_any_of_its_names(self):
        self.recording()
        self.args.recording_host = "Aldebaran.local"
        code, output = self.run_check(hosts=("aldebaran",))
        self.assertEqual(code, 1)
        self.assertIn("FAIL: this is the recording host aldebaran", output)

    def test_a_live_manta_here_fails_and_a_replay_does_not(self):
        self.recording()
        code, output = self.run_check(
            processes=[(812, 3.0, "manta run --config /etc/manta.toml")]
        )
        self.assertEqual(code, 1)
        self.assertIn("FAIL: a live manta is running here (pid 812)", output)
        self.assertEqual(
            self.run_check(
                processes=[(812, 3.0, "manta run --source a.wav --source-iq")]
            )[0],
            0,
        )

    def test_a_different_or_unknown_build_fails(self):
        self.recording()
        for build in ("987d2f4af64e", "unknown"):
            code, output = self.run_check(
                version="manta 0.2.0 (git %s; features: none)" % build
            )
            self.assertEqual(code, 1)
            self.assertIn(
                "FAIL: manta build is %s, --build names %s" % (build, BUILD), output
            )
        self.assertIn("FAIL: cannot run", self.run_check(version=OSError("missing"))[1])

    def test_recordings_without_a_complete_recording_fail(self):
        (self.folder / "rx1_2300.cf32").write_bytes(b"x")
        (self.folder / "rx1_2300.cf32.meta.jsonl.partial").write_text("")
        (self.folder / "rx2_2300.cf32").write_bytes(b"x")
        code, output = self.run_check()
        self.assertEqual(code, 1)
        self.assertIn(
            "0 complete, 1 still recording, 1 without metadata, 0 WAV", output
        )
        self.assertIn("holds no complete recording and no WAV file", output)

    @unittest.skipIf(
        hasattr(os, "geteuid") and os.geteuid() == 0, "root can read mode 000"
    )
    def test_an_unreadable_recordings_folder_fails(self):
        self.folder.chmod(0)
        self.addCleanup(self.folder.chmod, 0o700)
        self.assertIn("FAIL: %s: cannot read" % self.folder, self.run_check()[1])

    def test_every_failure_is_listed(self):
        self.recording()
        code, output = self.run_check(
            hosts=("aldebaran",),
            processes=[(812, 3.0, "manta run")],
            version="manta 0.2 (git unknown)",
        )
        self.assertEqual(code, 1)
        self.assertEqual(output.count("FAIL:"), 3)

    def test_an_empty_recording_host_is_a_usage_error(self):
        self.args.recording_host = " "
        self.assertEqual(self.run_check()[0], 2)

    def test_a_missing_recording_host_is_a_usage_error(self):
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "check"], capture_output=True, text=True
        )
        self.assertEqual(result.returncode, 2)

    def test_a_malformed_build_id_is_a_usage_error(self):
        for build in ("CDCD3A610B3E", "cdcd3a6"):
            self.args.build = build
            self.assertEqual(self.run_check()[0], 2)

    def test_empty_build_is_rejected_but_omission_is_allowed(self):
        self.recording()
        version = "manta 0.2.0 (git unknown)"
        self.args.build = ""
        self.assertEqual(self.run_check(version=version)[0], 2)
        self.args.build = None
        self.assertEqual(self.run_check(version=version)[0], 0)


class LiveTests(unittest.TestCase):
    @unittest.skipIf(os.name == "nt", "ps is Unix only")
    def test_audit_finds_a_running_scorer_through_the_real_ps(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = Path(tmp) / "score-against-rbn.py"
            script.write_text("import time\ntime.sleep(30)\n")
            child = subprocess.Popen([sys.executable, str(script)])
            try:
                result = subprocess.run(
                    [sys.executable, str(SCRIPT), "audit"],
                    text=True,
                    capture_output=True,
                    timeout=10,
                )
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("pid %d" % child.pid, result.stdout)
            finally:
                child.kill()
                child.wait()

    @unittest.skipIf(os.name == "nt", "ps is Unix only")
    def test_audit_finds_a_scorer_in_a_path_with_spaces(self):
        with tempfile.TemporaryDirectory(prefix="analysis  checkout ") as tmp:
            script = Path(tmp) / "score-against-rbn.py"
            script.write_text("import time\ntime.sleep(30)\n")
            child = subprocess.Popen([sys.executable, "-u", str(script)])
            try:
                result = subprocess.run(
                    [sys.executable, str(SCRIPT), "audit"],
                    text=True,
                    capture_output=True,
                    timeout=10,
                    check=False,
                )
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn(f"pid {child.pid}:", result.stdout)
            finally:
                child.kill()
                child.wait()

    @unittest.skipIf(os.name == "nt", "ps is Unix only")
    def test_check_fails_on_this_host_when_named_as_the_recording_host(self):
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "manta"
            binary.write_text("#!/bin/sh\necho '%s'\n" % VERSION)
            binary.chmod(0o755)
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "check",
                    "--recording-host",
                    socket.gethostname(),
                    "--manta",
                    str(binary),
                ],
                text=True,
                capture_output=True,
                timeout=10,
            )
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn("FAIL: this is the recording host", result.stdout)


class WiringTests(unittest.TestCase):
    def test_this_module_runs_in_every_support_job_before_the_python_pin(self):
        workflow = (ROOT / ".github/workflows/ci-full.yml").read_text()
        for job in ("windows-support", "ubuntu-support", "macos-support"):
            block = re.split(
                r"(?m)^  [a-z][a-z0-9_-]+:",
                workflow.split("  %s:" % job, 1)[1],
                maxsplit=1,
            )[0]
            self.assertEqual(
                block.count(
                    "run: python3 -m unittest scripts.tests.test_analysis_host -v"
                ),
                1,
            )
            self.assertIn(
                "- if: runner.os != 'Windows'\n        run: python3 -m unittest scripts.tests.test_analysis_host -v",
                block,
            )
            self.assertLess(
                block.index("test_analysis_host"), block.index("actions/setup-python@")
            )

    def test_agents_md_pre_push_list_names_this_module(self):
        self.assertIn("analysis_host}", (ROOT / "AGENTS.md").read_text())
        self.assertIn("suite analysis_host", (ROOT / "scripts/pre-push.sh").read_text())

    def test_every_in_repo_analysis_script_exists(self):
        for name in mod.ANALYSIS_SCRIPTS:
            self.assertTrue((ROOT / "scripts" / name).exists(), name)

    def test_manta_subcommand_lists_match_the_cli(self):
        source = (ROOT / "crates/manta-cli/src/main.rs").read_text()
        section = source.split("enum Command {", 1)[1].split("\n}\n", 1)[0]
        variants = set()
        for name in re.findall(r"^    ([A-Z][A-Za-z]+)[ ({,]", section, re.MULTILINE):
            variants.add(re.sub(r"(?<!^)(?=[A-Z])", "-", name).lower())
        self.assertTrue(set(mod.ANALYSIS_SUBCOMMANDS + ("run", "soak")) <= variants)
        self.assertIn('visible_alias = "listen"', section)


class DocsTests(unittest.TestCase):
    def test_runbook_parity_command_compares_fixed_and_held_out_reports(self):
        data = (ROOT / "docs/RUNBOOKS/analysis-host.md").read_text()
        section = data.split("## Parity before moving a baseline", 1)[1]
        command = section.split("```sh\n", 1)[1].split("\n```", 1)[0]
        _, script, *args = shlex.split(command.replace("\\\n", " "))
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            bench = folder / "bench"
            bench.mkdir()
            (bench / "truth.csv").write_text("callsign,freq,dx,mode,date\n")
            entry = {
                "capture_start": "2026-12-29T00:00:00Z",
                "duration_s": 60,
                "sample_rate_hz": 48000,
                "rbn_csv": "truth.csv",
            }
            (bench / "nightly-sets.json").write_text(
                json.dumps(
                    {
                        "fixed": [dict(entry, id="fixed")],
                        "heldout": [dict(entry, id="heldout")],
                    }
                )
            )
            for arm in ("recording", "analysis"):
                reports = folder / "reports" / arm
                reports.mkdir(parents=True)
                for slice_id in ("fixed", "heldout"):
                    (reports / (slice_id + ".json")).write_text('{"spots": []}')
            result = subprocess.run(
                [sys.executable, str(ROOT / script), *args],
                cwd=folder,
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Slices: fixed, heldout", result.stdout)
        self.assertTrue(result.stdout.endswith("none\n"), result.stdout)

    def test_runbook_names_both_commands_and_its_links_resolve(self):
        runbook = ROOT / "docs/RUNBOOKS/analysis-host.md"
        data = runbook.read_text()
        for phrase in (
            "scripts/analysis-host.py check",
            "scripts/analysis-host.py audit",
            "ensemble.py run-check --baseline",
            "progress-trend.py compare",
            "MANTA_",
        ):
            self.assertIn(phrase, data)
        for target in re.findall(r"\]\(([^)]+)\)", data):
            target = target.split("#", 1)[0]
            if target and not target.startswith(("http://", "https://", "mailto:")):
                self.assertTrue((runbook.parent / target).exists(), target)

    def test_real_audio_runbook_points_at_the_analysis_host(self):
        self.assertIn(
            "[analysis-host.md](analysis-host.md)",
            (ROOT / "docs/RUNBOOKS/real-audio-corpus.md").read_text(),
        )

    def test_decision_record_names_the_measures(self):
        files = list(
            (ROOT / "docs/DECISIONS").glob(
                "*-man678-analysis-off-the-recording-host.md"
            )
        )
        self.assertEqual(len(files), 1)
        data = files[0].read_text()
        self.assertIn("scripts/analysis-host.py audit", data)
        self.assertIn("ensemble.py run-check --baseline", data)
