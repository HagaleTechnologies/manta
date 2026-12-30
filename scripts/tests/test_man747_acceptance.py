"""MAN-747: scripts/man747-acceptance.py — the manifest validation, the exact
commands and scoring of `single` (AC1), the eight-file replay control and its
generated configs (AC2), the live config validation and evidence parsers, the
live scorer's rejection of missing, stale or lossy inputs (AC3), its core
budget with both bounds (AC4), and the rule that a diagnostic trace, missing
hardware metadata or an invalid capture can never produce a hardware pass
(AC5).

stdlib unittest only; a scripted child runner stands in for manta, so nothing
here builds or runs cargo.
Run: python3 -m unittest scripts.tests.test_man747_acceptance -v
"""
import contextlib
import importlib.util
import io
import json
import os
import re
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
SCRIPT = os.path.join(ROOT, "scripts", "man747-acceptance.py")


def load(name="man747_acceptance", path=SCRIPT):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


man = load()

SINGLE_BYTES = man.SINGLE_FRAMES * man.BYTES_PER_FRAME
BANDS = ["b160", "b80", "b40", "b30", "b20", "b17", "b15", "b10"]
CENTRES = {"b160": 1_835_000.0, "b80": 3_540_000.0, "b40": 7_040_000.0,
           "b30": 10_120_000.0, "b20": 14_040_000.0, "b17": 18_085_000.0,
           "b15": 21_040_000.0, "b10": 28_040_000.0}
SPOTS = [
    "SPOT: K5ARH 14045.0 20 CQ 12:34:56 20m",
    "SPOT: JA1ABC 14047.0 19 CQ 12:34:57 20m",
    "SPOT: ZL2XYZ 14049.0 21 CQ 12:34:58 20m",
]


def cf32_file(path, frames):
    """A cf32 recording of `frames` complex frames. Sparse: the scripted
    runner never reads the samples, only the size, so a 300 s file costs no
    disk (the same trick test_release_profile_ab's header-only WAVs pull)."""
    with open(path, "wb") as f:
        f.truncate(frames * man.BYTES_PER_FRAME)
    return path


def write_manifest(dir_path, names, frames, name="inputs.json", centres=None):
    """A manifest of `names` with `frames`-frame recordings beside it. Each
    manifest gets its own subdirectory, so a short fixture never overwrites
    another manifest's recordings."""
    sub = os.path.splitext(name)[0]
    where = os.path.join(dir_path, sub)
    os.makedirs(where, exist_ok=True)
    entries = []
    for ident in names:
        path = cf32_file(os.path.join(where, f"{ident}.cf32"), frames)
        entries.append({
            "id": ident,
            "path": os.path.relpath(path, dir_path),
            "center_freq_hz": (centres or CENTRES)[ident],
        })
    path = os.path.join(dir_path, name)
    with open(path, "w") as f:
        json.dump(entries, f)
    return path


def fake_manta(dir_path):
    """An executable file standing in for the binary; the scripted runner
    replaces anything it would do."""
    path = os.path.join(dir_path, "manta")
    with open(path, "w") as f:
        f.write("#!/bin/sh\nexit 0\n")
    os.chmod(path, 0o755)
    return path


class ScriptedRunner:
    """A fake manta child: records every call's argv, environment, cwd and
    timeout, then plays a scripted result. A decode is told apart from a run
    by argv; a paced run from an unpaced one by the `--realtime` flag (the
    single-band commands) or by the `realtime` line of the config argv names
    (the replay arms). The audio duration comes from the recording a command
    names. Ready and input lines are written from the config's input names,
    and the scripted spot lines to stdout."""

    def __init__(self, decode=None, paced=None, unpaced=None, spots=None,
                 paced_spots=None, ready_names=None, wall_pad=0.5):
        self.calls = []
        self.decode = {"exit": 0, "user_s": 90.0, "sys_s": 10.0}
        self.paced = {"exit": 0, "user_s": 120.0, "sys_s": 10.0}
        self.unpaced = {"exit": 0, "user_s": 110.0, "sys_s": 10.0}
        if decode:
            self.decode.update(decode)
        if paced:
            self.paced.update(paced)
        if unpaced:
            self.unpaced.update(unpaced)
        self.spots = list(SPOTS if spots is None else spots)
        self.paced_spots = None if paced_spots is None else list(paced_spots)
        self.ready_names = ready_names
        self.wall_pad = wall_pad

    def __call__(self, argv, env, stdout=None, stderr=None, cwd=None,
                 timeout_s=None):
        self.calls.append({"argv": list(argv), "env": dict(env), "cwd": cwd,
                           "timeout_s": timeout_s})
        config = argv[argv.index("--config") + 1] if "--config" in argv else None
        if argv[1] == "decode":
            kind = "decode"
            names, paths = [], [argv[2]]
        else:
            with open(config) as f:
                text = f.read()
            kind = "run_paced" if "--realtime" in argv else "run_unpaced"
            m = re.search(r"^realtime = (.*)$", text, re.M)
            if m and m.group(1) == "true":
                kind = "run_paced"
            names = re.findall(r'^name = "(.*)"$', text, re.M)
            paths = re.findall(r'^path = "(.*)"$', text, re.M)
            if "--source" in argv:
                paths = [argv[argv.index("--source") + 1]]
        audio = self._audio_of(paths)
        if stderr is not None:
            body = ""
            for n in names:
                body += (f"input {n}: type=file sample_rate_hz=96000 "
                         f"dial_frequency=14040.0 kHz\n")
                if self.ready_names is None or n in self.ready_names:
                    body += f"ready: decoding source={n} sample_rate_hz=96000\n"
            stderr.write(body.encode())
        if stdout is not None and kind != "decode":
            spots = self.spots if kind != "run_paced" or self.paced_spots \
                is None else self.paced_spots
            stdout.write(("\n".join(spots) + "\n").encode())
        preset = {"decode": self.decode, "run_paced": self.paced,
                  "run_unpaced": self.unpaced}[kind]
        result = {
            "exit": preset.get("exit", 0),
            "user_s": preset.get("user_s", 90.0 if kind == "decode" else 120.0),
            "sys_s": preset.get("sys_s", 10.0),
            "timeout": preset.get("timeout", False),
            "maxrss": 0,
        }
        result["cpu_s"] = result["user_s"] + result["sys_s"]
        result["wall_s"] = preset.get("wall_s")
        if result["wall_s"] is None:
            result["wall_s"] = audio + self.wall_pad if kind == "run_paced" \
                else 5.0
        return result

    def _audio_of(self, paths):
        if not paths:
            return 0.0
        return os.path.getsize(paths[0]) // man.BYTES_PER_FRAME / man.SAMPLE_RATE_HZ


def run_single(tmp, manifest, runner, extra=()):
    out = tempfile.mkdtemp(dir=tmp)
    argv = ["--manta", fake_manta(tmp), "--out", out, "--inputs", manifest,
            *extra]
    with contextlib.redirect_stdout(io.StringIO()), \
            contextlib.redirect_stderr(io.StringIO()):
        code = man.single_main(argv, runner=runner)
    path = os.path.join(out, "results.json")
    results = None
    if os.path.exists(path):
        with open(path) as f:
            results = json.load(f)
    return code, results, out


def run_replay(tmp, manifest, runner, seconds=300, extra=()):
    out = tempfile.mkdtemp(dir=tmp)
    argv = ["--manta", fake_manta(tmp), "--out", out, "--inputs", manifest,
            "--seconds", str(seconds), *extra]
    with contextlib.redirect_stdout(io.StringIO()), \
            contextlib.redirect_stderr(io.StringIO()):
        code = man.replay_main(argv, runner=runner)
    path = os.path.join(out, "results.json")
    results = None
    if os.path.exists(path):
        with open(path) as f:
            results = json.load(f)
    return code, results, out


class ManifestTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = self._tmp.name
        self.addCleanup(self._tmp.cleanup)

    def manifest(self, entries, name="inputs.json"):
        path = os.path.join(self.tmp, name)
        with open(path, "w") as f:
            json.dump(entries, f)
        return path

    def test_paths_resolve_against_the_manifest_and_sizes_are_checked(self):
        frames = 24 * man.SAMPLE_RATE_HZ
        path = write_manifest(self.tmp, ["b20"], frames)
        entries = man.load_manifest(path)
        self.assertEqual(len(entries), 1)
        self.assertEqual(entries[0]["id"], "b20")
        self.assertEqual(entries[0]["center_freq_hz"], CENTRES["b20"])
        self.assertTrue(os.path.isabs(entries[0]["path"]))
        self.assertEqual(man.frames_of(entries[0]["path"]), frames)

    def test_int_centres_are_accepted_and_kept_numeric(self):
        cf32_file(os.path.join(self.tmp, "b20.cf32"), 100)
        path = self.manifest([{"id": "b20", "path": "b20.cf32",
                               "center_freq_hz": 14040000}])
        self.assertEqual(man.load_manifest(path)[0]["center_freq_hz"],
                         14040000.0)

    def test_rejections_name_every_problem(self):
        cf32_file(os.path.join(self.tmp, "good.cf32"), 100)
        cf32_file(os.path.join(self.tmp, "short.cf32"), 99)
        entries = [
            {"id": "a", "path": "good.cf32", "center_freq_hz": 14000000.0},
            {"id": "a", "path": "nope.cf32", "center_freq_hz": 14000000.0},
            {"id": "bad id!", "path": "good.cf32", "center_freq_hz": -1.0},
            {"id": "c", "path": "good.cf32", "center_freq_hz": 0},
            {"id": "d", "path": "short.cf32", "center_freq_hz": True},
            {"id": "e", "path": "good.cf32"},
            {"id": "f", "path": "good.cf32", "center_freq_hz": 14000000.0,
             "extra": 1},
        ]
        with self.assertRaises(ValueError) as cm:
            man.load_manifest(self.manifest(entries))
        text = str(cm.exception)
        for needle in ("duplicate id 'a'", "recording", "nope.cf32 does not exist",
                       "id must be", "center_freq_hz must be a positive number",
                       "center_freq_hz must be a number", "missing keys",
                       "unknown keys extra"):
            self.assertIn(needle, text, text)

    def test_partial_frames_and_wrong_size_are_refused_before_running(self):
        partial = os.path.join(self.tmp, "partial.cf32")
        with open(partial, "wb") as f:
            f.truncate(man.SINGLE_BYTES + 4)
        for path, needle in (
            (partial, "not a whole number of cf32 frames"),
        ):
            with self.assertRaises(ValueError) as cm:
                man.load_manifest(self.manifest(
                    [{"id": "a", "path": os.path.basename(path),
                      "center_freq_hz": 14000000.0}]),
                    required_frames=man.SINGLE_FRAMES)
            self.assertIn(needle, str(cm.exception))
        wrong = cf32_file(os.path.join(self.tmp, "wrong.cf32"),
                          man.SINGLE_FRAMES - 1)
        with self.assertRaises(ValueError) as cm:
            man.load_manifest(self.manifest(
                [{"id": "a", "path": "wrong.cf32",
                  "center_freq_hz": 14000000.0}]),
                required_frames=man.SINGLE_FRAMES)
        self.assertIn(f"holds {man.SINGLE_FRAMES - 1} frames", str(cm.exception))
        # The diagnostic flag admits a wrong-size fixture: its result is
        # marked diagnostic, never a pass, so the short file is loadable.
        entries = man.load_manifest(self.manifest(
            [{"id": "a", "path": "wrong.cf32",
              "center_freq_hz": 14000000.0}]),
            required_frames=man.SINGLE_FRAMES, diagnostic=True)
        self.assertEqual(len(entries), 1)

    def test_diagnostic_admits_a_short_fixture(self):
        path = write_manifest(self.tmp, ["b20"], 24 * man.SAMPLE_RATE_HZ)
        entries = man.load_manifest(path, required_frames=man.SINGLE_FRAMES,
                                    diagnostic=True)
        self.assertEqual(entries[0]["id"], "b20")


class SingleTests(unittest.TestCase):
    """AC1: the single-band checker's commands, its inclusive 1.30 limit on
    the unrounded per-audio-second ratio, and the unwarranted results it
    refuses."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = self._tmp.name
        self.addCleanup(self._tmp.cleanup)
        self.manifest = write_manifest(self.tmp, ["b20"], man.SINGLE_FRAMES)

    def test_single_band_ratio(self):
        # 150 CPU-s against 195 CPU-s over the same 300 s of audio: the
        # per-audio-second figures 0.5 and fl(0.65) divide to exactly fl(1.3),
        # so the inclusive limit is testable at the boundary itself.
        cases = [
            ("exactly at the limit passes", 195.0, man.VERDICT_PASS, 0),
            ("below the limit passes", 194.0, man.VERDICT_PASS, 0),
            ("above the limit fails", 196.0, man.VERDICT_FAIL, 1),
            ("an unrounded hair above the limit still fails",
             195.0000001, man.VERDICT_FAIL, 1),
        ]
        for label, cpu, verdict, code in cases:
            with self.subTest(label):
                runner = ScriptedRunner(
                    decode={"user_s": 140.0, "sys_s": 10.0},
                    paced={"user_s": cpu - 10.0, "sys_s": 10.0},
                )
                with mock.patch.dict(os.environ,
                                     {"MANTA_CONFIG": "/tmp/other.toml",
                                      "RAYON_NUM_THREADS": "8"}):
                    got, results, out = run_single(self.tmp, self.manifest,
                                                   runner)
                self.assertEqual(got, code)
                self.assertEqual(results["verdict"], verdict)
                self.assertAlmostEqual(results["figures"]["ratio"],
                                       cpu / 150.0, places=9)
                # The commands, verbatim: decode and the paced run, on the
                # same recording and centre, through one empty scratch config.
                # A miss adds the unpaced control as a third child.
                self.assertEqual(len(runner.calls), 3 if code == 1 else 2)
                manta = runner.calls[0]["argv"][0]
                empty = os.path.join(out, "scratch", "empty.toml")
                with open(empty) as f:
                    self.assertEqual(f.read(), "")
                recording = os.path.join(self.tmp, "inputs", "b20.cf32")
                self.assertEqual(
                    runner.calls[0]["argv"],
                    [manta, "decode", recording, "--config", empty,
                     "--iq-format", "cf32", "--sample-rate-hz", "96000",
                     "--center-freq-hz", "14040000.0"],
                )
                self.assertEqual(
                    runner.calls[1]["argv"],
                    [manta, "run", "--config", empty, "--source", recording,
                     "--source-iq", "--iq-format", "cf32",
                     "--sample-rate-hz", "96000", "--dial-freq-hz",
                     "14040000.0", "--realtime"],
                )
                # The same one-band path and centre in both commands.
                self.assertEqual(runner.calls[0]["argv"][2],
                                 runner.calls[1]["argv"][5])
                self.assertEqual(runner.calls[0]["argv"][-1],
                                 runner.calls[1]["argv"][-2])
                # Defaults pinned: MANTA_*/RAYON_* scrubbed, one fresh working
                # directory for both children, each child bounded.
                for call in runner.calls:
                    self.assertEqual(call["env"].get("MANTA_CONFIG"), None)
                    self.assertNotEqual(call["env"].get("RAYON_NUM_THREADS"), "8")
                    self.assertEqual(call["cwd"],
                                     os.path.join(out, "scratch", "single"))
                    self.assertEqual(call["timeout_s"], 900.0)
                # Scored against the fixed audio duration.
                self.assertAlmostEqual(results["audio_s"], 300.0)
                self.assertAlmostEqual(results["figures"]["decode_cpu_per_s"],
                                       150.0 / 300.0)
                self.assertAlmostEqual(results["figures"]["run_cpu_per_s"],
                                       cpu / 300.0)
                self.assertIn(f"verdict: {verdict}", results["markdown"])

        with self.subTest("a miss also records the unpaced control"):
            runner = ScriptedRunner(
                decode={"user_s": 90.0, "sys_s": 10.0},
                paced={"user_s": 200.0, "sys_s": 10.0},
                unpaced={"user_s": 100.0, "sys_s": 10.0},
            )
            got, results, _ = run_single(self.tmp, self.manifest, runner)
            self.assertEqual(got, 1)
            self.assertEqual([c["argv"][1] for c in runner.calls],
                             ["decode", "run", "run"])
            self.assertNotIn("--realtime", runner.calls[2]["argv"])
            self.assertIsNotNone(results.get("unpaced_control"))
            self.assertAlmostEqual(results["unpaced_control"]["cpu_s"], 110.0)

    def test_single_band_rejects_incomplete_replay(self):
        short = write_manifest(self.tmp, ["b20"], 24 * man.SAMPLE_RATE_HZ,
                               name="short.json")
        with self.subTest("a short input is refused before anything runs"):
            runner = ScriptedRunner()
            got, _, out = run_single(self.tmp, short, runner)
            self.assertEqual(got, 2)
            self.assertEqual(runner.calls, [])
            self.assertFalse(os.path.exists(os.path.join(out, "results.json")))
        with self.subTest("a wrong sample count is refused the same way"):
            wrong = write_manifest(self.tmp, ["b20"], man.SINGLE_FRAMES - 1,
                                   name="wrong.json")
            runner = ScriptedRunner()
            got, _, _ = run_single(self.tmp, wrong, runner)
            self.assertEqual(got, 2)
            self.assertEqual(runner.calls, [])
        with self.subTest("a short fixture runs only as a diagnostic"):
            runner = ScriptedRunner(paced={"user_s": 120.0, "sys_s": 10.0})
            got, results, _ = run_single(self.tmp, short, runner,
                                         extra=["--diagnostic"])
            self.assertEqual(got, 0)
            self.assertEqual(results["verdict"], man.VERDICT_DIAGNOSTIC)
            self.assertTrue(results["diagnostic"])
            self.assertIn("DIAGNOSTIC result: not a qualification",
                          results["markdown"])
        for which, decode, paced in (
            ("a nonzero decode exit", {"exit": 3}, {}),
            ("a nonzero run exit", {}, {"exit": 3}),
        ):
            with self.subTest(which):
                runner = ScriptedRunner(decode=decode, paced=paced)
                got, results, _ = run_single(self.tmp, self.manifest, runner)
                self.assertEqual(got, 3)
                self.assertEqual(results["verdict"], man.VERDICT_INCONCLUSIVE)
        with self.subTest("a paced run that exits early is unwarranted"):
            runner = ScriptedRunner(paced={"exit": 0, "wall_s": 100.0,
                                           "user_s": 120.0, "sys_s": 10.0})
            got, results, _ = run_single(self.tmp, self.manifest, runner)
            self.assertEqual(got, 3)
            self.assertEqual(results["verdict"], man.VERDICT_INCONCLUSIVE)
            self.assertTrue(any("covered only 100" in r
                                for r in results["reasons"]), results["reasons"])
        with self.subTest("a timed-out paced run is unwarranted"):
            runner = ScriptedRunner(paced={"exit": 124, "timeout": True})
            got, results, _ = run_single(self.tmp, self.manifest, runner)
            self.assertEqual(got, 3)
            self.assertEqual(results["verdict"], man.VERDICT_INCONCLUSIVE)
            self.assertTrue(any("timeout bound" in r for r in results["reasons"]),
                            results["reasons"])
        with self.subTest("a decode with no measurable CPU is unwarranted"):
            runner = ScriptedRunner(decode={"user_s": 0.0, "sys_s": 0.0},
                                    paced={"user_s": 120.0, "sys_s": 10.0})
            got, results, _ = run_single(self.tmp, self.manifest, runner)
            self.assertEqual(got, 3)
            self.assertTrue(any("no measurable CPU" in r
                                for r in results["reasons"]))
        with self.subTest("a missing binary is refused"):
            argv = ["--manta", os.path.join(self.tmp, "nope"),
                    "--out", tempfile.mkdtemp(dir=self.tmp),
                    "--inputs", self.manifest]
            with contextlib.redirect_stderr(io.StringIO()) as err:
                got = man.single_main(argv, runner=ScriptedRunner())
            self.assertEqual(got, 2)
            self.assertIn("not an executable file", err.getvalue())


class ReplayTests(unittest.TestCase):
    """AC2: the eight-file control compares complete paced and unpaced runs,
    flags changed spot output, and needs every band covered."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = self._tmp.name
        self.addCleanup(self._tmp.cleanup)

    def test_replay_pair_covers_every_band(self):
        manifest = write_manifest(self.tmp, BANDS, man.SINGLE_FRAMES)
        with self.subTest("identical nonempty spot output on eight inputs passes"):
            runner = ScriptedRunner()
            got, results, out = run_replay(self.tmp, manifest, runner)
            self.assertEqual(got, 0)
            self.assertEqual(results["verdict"], man.VERDICT_PASS)
            self.assertEqual(results["spots"]["paced"], SPOTS)
            self.assertEqual(results["spots"]["unpaced"], SPOTS)
            self.assertTrue(results["spots"]["paced"])
            self.assertEqual(results["spots"]["paced"],
                             results["spots"]["unpaced"])
            # Two arms first, then one sequential decode per file as context.
            self.assertEqual([c["argv"][1] for c in runner.calls],
                             ["run", "run"] + ["decode"] * len(BANDS))
            # Both arms read configs generated from the same manifest, and
            # only the realtime setting differs between them.
            paced_cfg, unpaced_cfg = (results["configs"]["paced"],
                                      results["configs"]["unpaced"])
            with open(paced_cfg) as f:
                paced_text = f.read()
            with open(unpaced_cfg) as f:
                unpaced_text = f.read()
            self.assertEqual(
                paced_text.replace("realtime = true", "realtime = false"),
                unpaced_text,
            )
            for ident in BANDS:
                self.assertIn(f'name = "{ident}"', paced_text)
            for arm, text in (("paced", paced_text), ("unpaced", unpaced_text)):
                self.assertIn('type = "file"', text)
                self.assertIn('iq_format = "cf32"', text)
                self.assertIn("sample_rate_hz = 96000", text)
                self.assertIn(f"center_freq_hz = {CENTRES['b20']}", text)
            # The half-open capture window both arms share produced the same
            # ordered spot lines, kept in the scratch logs.
            for arm in ("paced", "unpaced"):
                path = os.path.join(out, "runs", f"{arm}.stdout.log")
                self.assertTrue(os.path.isfile(path))
            self.assertEqual(results["audio_s"], 300.0)
            self.assertEqual(len(results["decode_context"]), len(BANDS))
            for row in results["decode_context"]:
                self.assertEqual(row["exit"], 0)
            for arm in ("paced", "unpaced"):
                self.assertEqual(results["arms"][arm]["ready"], BANDS)
            self.assertAlmostEqual(results["arms"]["paced"]["wall_s"], 300.5)
            self.assertAlmostEqual(results["arms"]["unpaced"]["wall_s"], 5.0)
            self.assertIn("spot lines: identical", results["markdown"])
        with self.subTest("a missing band never passes"):
            runner = ScriptedRunner(ready_names=[n for n in BANDS if n != "b40"])
            got, results, _ = run_replay(self.tmp, manifest, runner)
            self.assertEqual(got, 3)
            self.assertEqual(results["verdict"], man.VERDICT_INCONCLUSIVE)
            self.assertTrue(any("never reached ready on b40" in r
                                for r in results["reasons"]),
                            results["reasons"])
        with self.subTest("a changed spot line fails"):
            runner = ScriptedRunner(spots=SPOTS,
                                    paced_spots=SPOTS[:2] + ["SPOT: DIFFER"])
            got, results, _ = run_replay(self.tmp, manifest, runner)
            self.assertEqual(got, 1)
            self.assertEqual(results["verdict"], man.VERDICT_FAIL)
            self.assertTrue(any("spot line 2 differs" in r
                                for r in results["reasons"]),
                            results["reasons"])
        with self.subTest("a changed spot line under --diagnostic stays a "
                          "diagnostic result, not a measured failure"):
            runner = ScriptedRunner(spots=SPOTS,
                                    paced_spots=SPOTS[:2] + ["SPOT: DIFFER"])
            got, results, _ = run_replay(self.tmp, manifest, runner,
                                         extra=["--diagnostic"])
            self.assertEqual(got, 0)
            self.assertEqual(results["verdict"], man.VERDICT_DIAGNOSTIC)
            self.assertTrue(any("spot line 2 differs" in r
                                for r in results["reasons"]),
                            results["reasons"])
        with self.subTest("a changed spot line on a four-input control stays "
                          "a diagnostic result"):
            four_diff = write_manifest(self.tmp, BANDS[:4], man.SINGLE_FRAMES,
                                       name="four-diff.json")
            runner = ScriptedRunner(spots=SPOTS,
                                    paced_spots=SPOTS[:2] + ["SPOT: DIFFER"])
            got, results, _ = run_replay(self.tmp, four_diff, runner)
            self.assertEqual(got, 0)
            self.assertEqual(results["verdict"], man.VERDICT_DIAGNOSTIC)
            self.assertTrue(any("spot line 2 differs" in r
                                for r in results["reasons"]),
                            results["reasons"])
        with self.subTest("a paced arm that decodes nothing the unpaced arm "
                          "heard is a changed line"):
            runner = ScriptedRunner(spots=SPOTS, paced_spots=[])
            got, results, _ = run_replay(self.tmp, manifest, runner)
            self.assertEqual(got, 1)
            self.assertEqual(results["verdict"], man.VERDICT_FAIL)
            self.assertTrue(any("spot line 0 differs" in r
                                for r in results["reasons"]),
                            results["reasons"])
        with self.subTest("a nonzero arm exit is inconclusive"):
            runner = ScriptedRunner(unpaced={"exit": 3})
            got, results, _ = run_replay(self.tmp, manifest, runner)
            self.assertEqual(got, 3)
            self.assertEqual(results["verdict"], man.VERDICT_INCONCLUSIVE)
        with self.subTest("an early-paced arm is inconclusive"):
            runner = ScriptedRunner(paced={"exit": 0, "wall_s": 10.0})
            got, results, _ = run_replay(self.tmp, manifest, runner)
            self.assertEqual(got, 3)
            self.assertTrue(any("covered only 10" in r
                                for r in results["reasons"]),
                            results["reasons"])
        with self.subTest("a four-input control is a diagnostic"):
            four = write_manifest(self.tmp, BANDS[:4], man.SINGLE_FRAMES,
                                  name="four.json")
            runner = ScriptedRunner()
            got, results, _ = run_replay(self.tmp, four, runner)
            self.assertEqual(got, 0)
            self.assertEqual(results["verdict"], man.VERDICT_DIAGNOSTIC)
            self.assertTrue(any("eight inputs are required" in r
                                for r in results["reasons"]),
                            results["reasons"])
        with self.subTest("a short fixture without --diagnostic is refused"):
            short = write_manifest(self.tmp, BANDS, 24 * man.SAMPLE_RATE_HZ,
                                   name="short.json")
            runner = ScriptedRunner()
            got, _, out = run_replay(self.tmp, short, runner, seconds=1200)
            self.assertEqual(got, 2)
            self.assertEqual(runner.calls, [])
        with self.subTest("a short fixture with --diagnostic is marked"):
            short = write_manifest(self.tmp, BANDS, 24 * man.SAMPLE_RATE_HZ,
                                   name="short2.json")
            runner = ScriptedRunner()
            got, results, _ = run_replay(self.tmp, short, runner,
                                         seconds=1200, extra=["--diagnostic"])
            self.assertEqual(got, 0)
            self.assertEqual(results["verdict"], man.VERDICT_DIAGNOSTIC)
            self.assertIn("DIAGNOSTIC result: not a qualification",
                          results["markdown"])

    def test_replay_seconds_is_300_or_1200(self):
        manifest = write_manifest(self.tmp, BANDS, 24 * man.SAMPLE_RATE_HZ)
        for seconds in (299, 1201, 60):
            with self.subTest(seconds=seconds):
                with contextlib.redirect_stderr(io.StringIO()):
                    with self.assertRaises(SystemExit) as cm:
                        run_replay(self.tmp, manifest, ScriptedRunner(),
                                   seconds=seconds)
                self.assertEqual(cm.exception.code, 2)


class FileTomlTests(unittest.TestCase):
    def test_file_inputs_toml_flips_only_realtime(self):
        entries = [
            {"id": "b20", "path": "/tmp/x/b20.cf32",
             "center_freq_hz": 14040000.0},
            {"id": "b40", "path": "/tmp/x/b40.cf32", "center_freq_hz": 7040000.0},
        ]
        paced = man.file_inputs_toml(entries, realtime=True)
        unpaced = man.file_inputs_toml(entries, realtime=False)
        self.assertEqual(paced.replace("realtime = true", "realtime = false"),
                         unpaced)
        self.assertIn('name = "b20"', paced)
        self.assertIn('path = "/tmp/x/b20.cf32"', paced)
        self.assertIn("sample_rate_hz = 96000", paced)
        self.assertIn("center_freq_hz = 14040000.0", paced)


class LiveConfigTests(unittest.TestCase):
    def live_doc(self, **kwargs):
        doc = {}
        for i, name in enumerate(BANDS):
            entry = {
                "name": name, "type": "hpsdr", "host": "192.168.1.40",
                "port": 1024, "protocol": "1", "freq_hz": CENTRES[name],
                "rate_hz": 96000.0,
            }
            doc.setdefault("input", []).append(entry)
        if kwargs.get("receivers"):
            doc["input"][0]["receivers"] = kwargs["receivers"]
        return doc

    def test_a_valid_eight_receiver_config_has_no_problems(self):
        doc = self.live_doc()
        self.assertEqual(man.live_config_problems(doc), [])
        doc["input"][0]["receivers"] = 8
        self.assertEqual(man.live_config_problems(doc), [])
        doc["input"][3]["freq_correction_ppm"] = 2.5
        self.assertEqual(man.live_config_problems(doc), [])
        for entry in doc["input"]:
            entry.pop("host")
            entry.pop("port")
        self.assertEqual(man.live_config_problems(doc), [])

    def test_problems_name_the_rule_each_entry_breaks(self):
        doc = self.live_doc()
        del doc["input"][7]
        self.assertTrue(any("7 [[input]] entries" in p
                            for p in man.live_config_problems(doc)))
        doc = self.live_doc()
        doc["input"][2]["type"] = "kiwi"
        doc["input"][2]["protocol"] = "2"
        doc["input"][2]["rate_hz"] = 192000.0
        doc["input"][3]["freq_hz"] = doc["input"][2]["freq_hz"]
        doc["input"][4]["capture_rate_hz"] = 48000.0
        doc["input"][5]["record_iq"] = "/tmp"
        doc["input"][1]["name"] = doc["input"][0]["name"]
        doc["input"][6]["host"] = "192.168.1.41"
        problems = man.live_config_problems(doc)
        for needle in ('type = "hpsdr" is required',
                       'protocol = "1" is required', "rate_hz must be 96000",
                       "not distinct", "unknown keys capture_rate_hz",
                       "unknown keys record_iq", "duplicate name",
                       "must be one radio"):
            self.assertTrue(any(needle in p for p in problems),
                            (needle, problems))
        for table in man.LIVE_FORBIDDEN_TABLES:
            doc = self.live_doc()
            doc[table] = {}
            self.assertTrue(any(f"[{table}]" in p
                                for p in man.live_config_problems(doc)), table)

    def test_receivers_capacity_is_first_entry_only_and_covers_eight(self):
        doc = self.live_doc()
        doc["input"][0]["receivers"] = 4
        self.assertTrue(any("cannot cover 8 receivers" in p
                            for p in man.live_config_problems(doc)))
        doc = self.live_doc()
        doc["input"][2]["receivers"] = 8
        self.assertTrue(any("first entry only" in p
                            for p in man.live_config_problems(doc)))

    def test_run_config_is_the_receivers_plus_loopback_port_zero(self):
        doc = self.live_doc()
        doc["input"][0]["receivers"] = 8
        doc["input"][0]["freq_correction_ppm"] = 1.5
        text = man.live_run_config_toml(doc["input"])
        self.assertIn("station_callsign = \"K5TR\"", text)
        for line in ("bind_addr = \"127.0.0.1\"", "metrics_port = 0",
                     "live_port = 0", "metrics_max_requests_per_ip = 0",
                     'protocol = "1"', "rate_hz = 96000.0",
                     "receivers = 8", "freq_correction_ppm = 1.5"):
            self.assertIn(line, text)
        self.assertEqual(text.count("[[input]]"), 8)
        for name in BANDS:
            self.assertIn(f'name = "{name}"', text)
        for table in ("[recording]", "[[rbn_uplink]]", "[[skimmer_relay]]",
                      "[[wsjtx_relay]]"):
            self.assertNotIn(table, text)
        import tomllib
        parsed = tomllib.loads(text)
        self.assertEqual(len(parsed["input"]), 8)
        self.assertEqual(parsed["server"]["live_port"], 0)
        self.assertEqual(parsed["input"][0]["freq_hz"], CENTRES["b160"])


class LiveParseTests(unittest.TestCase):
    def test_banner_ports_read_the_bound_endpoints(self):
        banner = ("manta 0.2.0 (git 5d876280eced) listening: inputs=b160,b80 "
                  "station=K5TR telnet=127.0.0.1:39401 json=127.0.0.1:39402 "
                  "metrics=127.0.0.1:39403 live=127.0.0.1:39404")
        ports = man.parse_banner_ports(banner)
        self.assertEqual(ports, {"telnet": 39401, "json": 39402,
                                 "metrics": 39403, "live": 39404})
        self.assertEqual(man.parse_banner_ports("listening: inputs=a,b"), {})

    def test_metrics_parser_keeps_only_source_labels(self):
        text = (
            "# HELP manta_source_health Gauge.\n"
            "# TYPE manta_source_health gauge\n"
            'manta_source_health{source="b160"} 1\n'
            'manta_source_health{source="b40"} 0\n'
            'manta_input_dropped_packets_total{source="b160"} 0\n'
            'manta_input_lost_samples_total{source="b160"} 12\n'
            'manta_spots_total 3\n'
            'manta_listener_up{listener="live"} 1\n'
            'manta_source_outages_total{source="b160"} 0\n'
        )
        metrics = man.parse_metrics(text)
        self.assertEqual(metrics[("manta_source_health", "b160")], 1.0)
        self.assertEqual(metrics[("manta_source_health", "b40")], 0.0)
        self.assertEqual(metrics[("manta_input_dropped_packets_total", "b160")], 0.0)
        self.assertEqual(metrics[("manta_input_lost_samples_total", "b160")], 12.0)
        self.assertEqual(metrics[("manta_spots_total", None)], 3.0)
        self.assertEqual(metrics[("manta_listener_up", None)], 1.0)
        self.assertNotIn(("manta_listener_up", "live"), metrics)

    def test_pid_stat_reads_fields_after_the_comm(self):
        text = ("4242 (manta-inp ut) S 1 4242 4242 0 -1 4194624 100 200 0 0 "
                "12 8 0 0 20 0 1 0 12345")
        # utime/stime deliberately at the end: fields 14 and 15.
        rest = text.rsplit(")", 1)[1].split()
        self.assertEqual((rest[11], rest[12]), ("12", "8"))
        self.assertEqual(man.parse_pid_stat(text), (12, 8))

    def test_proc_stat_idle_excludes_iowait_and_counts_cores(self):
        text = ("cpu  74608 2520 24282 4080091 12873 0 19400 0 0 0\n"
                "cpu0 37000 1200 12000 2040000 6000 0 9700 0 0 0\n"
                "cpu1 37608 1320 12282 2040091 6873 0 9700 0 0 0\n"
                "intr 1 2 3\n")
        info = man.parse_proc_stat(text)
        self.assertEqual(info["idle"], 4080091)
        self.assertEqual(info["iowait"], 12873)
        self.assertEqual(info["cores"], 2)

    def test_stderr_evidence_reads_input_and_ready_lines(self):
        text = ("input b160: type=hpsdr sample_rate_hz=96000 "
                "dial_frequency=1835.0 kHz\n"
                "input b80: type=hpsdr sample_rate_hz=96000 "
                "dial_frequency=3540.0 kHz\n"
                "ready: decoding source=b160 sample_rate_hz=96000\n"
                "ready: decoding source=b80 sample_rate_hz=96000\n"
                "some other log line\n")
        rates, ready = man.parse_stderr_evidence(text)
        self.assertEqual(rates, {"b160": 96000.0, "b80": 96000.0})
        self.assertEqual(ready, ["b160", "b80"])

    def test_bandstate_tick_keeps_only_sourced_records(self):
        good = json.dumps({"kind": "bandState", "source": "b40",
                           "timestamp": 1700000005, "bands": []})
        self.assertEqual(man.bandstate_tick(good), ("b40", 1700000005))
        self.assertIsNone(man.bandstate_tick(
            json.dumps({"kind": "trackState", "source": "b40",
                        "timestamp": 1700000005})))
        self.assertIsNone(man.bandstate_tick(
            json.dumps({"kind": "bandState", "timestamp": 1700000005})))
        self.assertIsNone(man.bandstate_tick("not json"))

    def test_checkpoints_and_latest_tick(self):
        marks = man.live_checkpoints(100.0, 112.5)
        self.assertEqual(marks, [105.0, 110.0, 112.5])
        self.assertEqual(man.live_checkpoints(100.0, 100.0), [100.0])
        ticks = [[100.0 + k, 1700000000 + k, 1700000000.4 + k]
                 for k in range(10)]
        self.assertEqual(man.latest_tick_at(ticks, 104.5)[1], 1700000004)
        self.assertIsNone(man.latest_tick_at(ticks, 99.0))

    def test_throttled_reading(self):
        self.assertTrue(man.throttled_clean("throttled=0x0"))
        self.assertFalse(man.throttled_clean("throttled=0x50000"))
        self.assertFalse(man.throttled_clean(""))
        self.assertFalse(man.throttled_clean(None))

    def test_reconnect_scan_matches_the_log_lines_that_show_one(self):
        lines = ["input 40m: lost; retrying, 3 of 8 inputs decoding",
                 "source b160 reconnect attempt failed: timed out; retrying in 5s",
                 "ready: decoding source=b40"]
        self.assertEqual(len(man.scan_reconnect_evidence(lines)), 2)
        self.assertEqual(man.scan_reconnect_evidence(["all quiet"]), [])


def good_live_trace(duration=1200.0, window_s=1200.0):
    """A trace an eight-receiver Pi 4 would produce when it keeps up: every
    source ticking every stream second, fresh against wall time, no loss,
    continuous health, no reconnect, 2.0 process cores and 1.5 idle cores on
    a qualified, unthrottled board. Tests copy it and break one thing."""
    start_mono = 5000.0
    start_utc = 1_700_000_000.0
    trace = {
        "diagnostic": False,
        "inputs": [{"name": n, "freq_hz": CENTRES[n]} for n in BANDS],
        "startup": {"timeout_s": 60.0, "all_healthy": True, "error": None,
                    "input_rates": {n: 96000.0 for n in BANDS},
                    "banner": "manta listening: ...",
                    "ports": {"live": 1, "metrics": 2}},
        "window": {"start_mono_s": start_mono, "start_utc_s": start_utc,
                   "end_mono_s": start_mono + duration,
                   "end_utc_s": start_utc + duration},
        "progress": {},
        "loss": {},
        "health": {},
        "reconnect_evidence": [],
        "listener": {"connected": True, "client_loss": False},
        "manta": {"exit": 0, "exited_early": False},
        "cpu": {
            "clk_tck": 100,
            "process": {"utime": [0, 200_000], "stime": [0, 40_000]},
            "host": {"idle": [1_000_000, 1_180_000], "iowait": [5, 5]},
            "cores_online": 4,
        },
        "hardware": {
            "board": "Raspberry Pi 4 Model B Rev 1.4",
            "firmware": "Feb 20 2025 13:22:14 (HEAD)",
            "governor": "performance",
            "throttled": "throttled=0x0",
        },
    }
    for name in BANDS:
        trace["progress"][name] = [
            [start_mono + k + 0.4, int(start_utc) + k, start_utc + k + 0.4]
            for k in range(-15, int(duration) + 2)
        ]
        trace["loss"][name] = {family: [0.0, 0.0]
                               for family in man.LOSS_SERIES}
        trace["loss"][name][man.OUTAGES_SERIES] = [0.0, 0.0]
        trace["health"][name] = {"min": 1, "samples": 240}
    return trace


class LiveScoreTests(unittest.TestCase):
    """AC3: the live checker detects whether each of eight receivers kept
    up; a missing, stale, lagging, lossy or reconnecting source cannot pass."""

    def test_live_rejects_missing_stale_or_lossy_input(self):
        with self.subTest("a good eight-source trace passes"):
            trace = good_live_trace()
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_PASS)
            self.assertEqual(reasons, [])
            self.assertAlmostEqual(trace["figures"]["process_cores"], 2.0)
            self.assertAlmostEqual(trace["figures"]["idle_cores"], 1.5)
        with self.subTest("a missing source has no ticks to show"):
            trace = good_live_trace()
            del trace["progress"]["b40"]
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("no bandState ticks from b40" in r
                                for r in reasons), reasons)
        with self.subTest("a stale source stops advancing while the other "
                          "seven keep up"):
            trace = good_live_trace()
            trace["progress"]["b40"] = trace["progress"]["b40"][:115]
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("b40 fell behind" in r for r in reasons),
                            reasons)
            self.assertFalse(any("b160" in r for r in reasons), reasons)
        with self.subTest("a source that falls behind mid-run then catches up "
                          "is still caught"):
            trace = good_live_trace()
            ticks = trace["progress"]["b30"]
            stalled = []
            for k, tick in enumerate(ticks):
                recv, ts, utc = tick
                stall = 12.0 if k > 100 else 0.0
                stalled.append([recv + stall, ts, utc + stall])
            trace["progress"]["b30"] = stalled
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("b30 fell behind" in r for r in reasons),
                            reasons)
        with self.subTest("a skipped stream second is a gap"):
            trace = good_live_trace()
            trace["progress"]["b20"] = [t for k, t in
                                        enumerate(trace["progress"]["b20"])
                                        if k != 500]
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("b20's stream jumped 2 stream seconds" in r
                                for r in reasons), reasons)
        for family, label in (
            ("manta_input_dropped_packets_total", "packet loss"),
            ("manta_input_queue_dropped_samples_total", "queue loss"),
            ("manta_input_lost_samples_total", "lost samples"),
            ("manta_input_gaps_detected_total", "a detected gap"),
            ("manta_input_malformed_packets_total", "a malformed packet"),
        ):
            with self.subTest(label):
                trace = good_live_trace()
                trace["loss"]["b17"][family] = [0.0, 427.0]
                verdict, reasons = man.score_live(trace)
                self.assertEqual(verdict, man.VERDICT_FAIL)
                self.assertTrue(any(f"b17 lost 427 on {family}" in r
                                    for r in reasons), reasons)
        with self.subTest("reconnect evidence in manta's log is a miss"):
            trace = good_live_trace()
            trace["reconnect_evidence"] = [
                "input 40m: lost; retrying, 3 of 8 inputs decoding"]
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("reconnect evidence" in r for r in reasons),
                            reasons)
        with self.subTest("an unhealthy source is a miss"):
            trace = good_live_trace()
            trace["health"]["b15"] = {"min": 0, "samples": 240}
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("b15 was reported unhealthy" in r
                                for r in reasons), reasons)
        with self.subTest("an outage is a miss"):
            trace = good_live_trace()
            trace["loss"]["b15"][man.OUTAGES_SERIES] = [0.0, 1.0]
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("b15 logged 1 outage" in r for r in reasons),
                            reasons)

    def test_live_marks_invalid_evidence_inconclusive(self):
        for label, mutate in (
            ("a counter reset", lambda t: t["loss"]["b40"].update(
                {"manta_input_dropped_packets_total": [10.0, 4.0]})),
            ("missing metrics for a source", lambda t: t["loss"]["b40"].update(
                {"manta_input_lost_samples_total": None})),
            ("a wrong opened rate", lambda t: t["startup"]["input_rates"]
                .update({"b80": 48000.0})),
            ("an early manta exit", lambda t: t["manta"].update(
                {"exited_early": True, "exit": 1})),
            ("a truncated window", lambda t: t["window"].update(
                {"end_mono_s": t["window"]["start_mono_s"] + 300.0,
                 "end_utc_s": t["window"]["start_utc_s"] + 300.0})),
            ("a disconnected live listener", lambda t: t["listener"].update(
                {"client_loss": True})),
            ("a failed startup", lambda t: t["startup"].update(
                {"all_healthy": False, "error": "radio unreachable"})),
            ("a clock step", lambda t: t["window"].update(
                {"end_utc_s": t["window"]["end_utc_s"] + 30.0})),
            ("three cores online", lambda t: t["cpu"].update(
                {"cores_online": 3})),
            ("a process utime reset", lambda t: t["cpu"]["process"].update(
                {"utime": [200_000, 150_000]})),
            ("a host idle reset", lambda t: t["cpu"]["host"].update(
                {"idle": [1_180_000, 1_000_000]})),
        ):
            with self.subTest(label):
                trace = good_live_trace()
                mutate(trace)
                verdict, reasons = man.score_live(trace)
                self.assertEqual(verdict, man.VERDICT_INCONCLUSIVE, reasons)
                self.assertTrue(reasons)
        with self.subTest("seven inputs named is not the eight-band workload"):
            trace = good_live_trace()
            trace["inputs"] = trace["inputs"][:7]
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_INCONCLUSIVE)
            self.assertTrue(any("covers 7 inputs" in r for r in reasons),
                            reasons)
        with self.subTest("invalid evidence stays inconclusive even with "
                          "measured loss"):
            trace = good_live_trace()
            trace["listener"]["client_loss"] = True
            trace["loss"]["b40"]["manta_input_dropped_packets_total"] = [0.0, 9.0]
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_INCONCLUSIVE)
            self.assertTrue(any("live-state client" in r for r in reasons))
            self.assertTrue(any("measured observations" in r for r in reasons))


class LiveCoreBudgetTests(unittest.TestCase):
    """AC4: at least one spare core is reported only when the run uses at
    most 3.00 process cores and the 4-core host has at least 1.00 idle core
    over the same window; both bounds are checked."""

    def budget_trace(self, process_ticks, idle_ticks):
        trace = good_live_trace()
        trace["cpu"]["process"] = {"utime": [0, process_ticks // 3 * 2],
                                   "stime": [0, process_ticks // 3]}
        trace["cpu"]["host"] = {"idle": [0, idle_ticks]}
        return trace

    def test_live_core_budget(self):
        clk, window = 100, 1200.0
        with self.subTest("exactly 3.00 process cores and 1.00 idle core "
                          "passes"):
            trace = self.budget_trace(int(3.00 * window * clk),
                                      int(1.00 * window * clk))
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_PASS, reasons)
            self.assertAlmostEqual(trace["figures"]["process_cores"], 3.0)
            self.assertAlmostEqual(trace["figures"]["idle_cores"], 1.0)
        with self.subTest("a process above the cap fails"):
            trace = self.budget_trace(int(3.00 * window * clk) + 100,
                                      int(2.00 * window * clk))
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("process cores, above the 3.00 cap" in r
                                for r in reasons), reasons)
        with self.subTest("a process below the cap on a saturated host "
                          "fails the idle bound"):
            trace = self.budget_trace(int(2.00 * window * clk),
                                      int(0.50 * window * clk))
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("idled only 0.50 cores" in r
                                for r in reasons), reasons)
            self.assertFalse(any("process cores, above" in r for r in reasons),
                             reasons)
        with self.subTest("the progress checks still apply to a stalled "
                          "process with idle to spare"):
            trace = self.budget_trace(int(0.10 * window * clk),
                                      int(2.00 * window * clk))
            del trace["progress"]["b10"]
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("no bandState ticks from b10" in r
                                for r in reasons), reasons)


class DiagnosticCannotQualifyTests(unittest.TestCase):
    """AC5: a measured hardware pass or miss is distinguished from an
    unmeasured or inconclusive run; a diagnostic trace, missing capture or
    unknown hardware state can never produce a hardware pass."""

    def test_diagnostic_cannot_qualify_hardware(self):
        with self.subTest("no board metadata"):
            trace = good_live_trace()
            trace["hardware"]["board"] = None
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_INCONCLUSIVE)
            self.assertTrue(any("no board metadata" in r for r in reasons))
        with self.subTest("no firmware metadata"):
            trace = good_live_trace()
            trace["hardware"]["firmware"] = ""
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_INCONCLUSIVE)
            self.assertTrue(any("no firmware metadata" in r for r in reasons))
        with self.subTest("a short measurement window"):
            trace = good_live_trace(duration=300.0)
            verdict, reasons = man.score_live(trace, window_s=300.0)
            self.assertNotEqual(verdict, man.VERDICT_PASS)
            trace = good_live_trace(duration=300.0)
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_INCONCLUSIVE)
            self.assertTrue(any("not the required 1200" in r for r in reasons),
                            reasons)
        with self.subTest("throttling reported"):
            trace = good_live_trace()
            trace["hardware"]["throttled"] = "throttled=0x50000"
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_INCONCLUSIVE)
            self.assertTrue(any("reports throttling" in r for r in reasons))
        with self.subTest("an unknown throttling reading"):
            trace = good_live_trace()
            trace["hardware"]["throttled"] = None
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_INCONCLUSIVE)
            self.assertTrue(any("host state is unknown" in r for r in reasons))
        with self.subTest("a diagnostic trace is never a hardware pass"):
            trace = good_live_trace()
            trace["diagnostic"] = True
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_DIAGNOSTIC)
            trace = good_live_trace()
            trace["diagnostic"] = True
            trace["cpu"]["process"] = {"utime": [0, 600_000], "stime": [0, 0]}
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_DIAGNOSTIC)
            self.assertNotEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("process cores, above the 3.00 cap" in r
                                for r in reasons), reasons)
        with self.subTest("a diagnostic short window is a diagnostic result"):
            trace = good_live_trace(duration=300.0)
            trace["diagnostic"] = True
            verdict, reasons = man.score_live(trace, window_s=300.0)
            self.assertEqual(verdict, man.VERDICT_DIAGNOSTIC)
        with self.subTest("a normal timing miss on a qualified host stays a "
                          "miss"):
            trace = good_live_trace()
            trace["cpu"]["process"] = {"utime": [0, 340_000], "stime": [0, 60_000]}
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("above the 3.00 cap" in r for r in reasons),
                            reasons)
        with self.subTest("an unavailable receiver is inconclusive"):
            trace = good_live_trace()
            trace["startup"]["all_healthy"] = False
            trace["startup"]["error"] = "no route to the radio"
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_INCONCLUSIVE)
            self.assertTrue(any("no route to the radio" in r for r in reasons))
        with self.subTest("real loss on a valid workload is a measured "
                          "failure"):
            trace = good_live_trace()
            trace["loss"]["b80"]["manta_input_dropped_packets_total"] = [0.0, 1.0]
            verdict, reasons = man.score_live(trace)
            self.assertEqual(verdict, man.VERDICT_FAIL)
            self.assertTrue(any("b80 lost 1 on" in r for r in reasons),
                            reasons)

    def test_verdict_exit_codes(self):
        self.assertEqual(man.exit_code_of("pass"), 0)
        self.assertEqual(man.exit_code_of("diagnostic"), 0)
        self.assertEqual(man.exit_code_of("fail"), 1)
        self.assertEqual(man.exit_code_of("inconclusive"), 3)

    def test_window_below_the_full_run_needs_diagnostic(self):
        argv = ["--manta", "m", "--out", "o", "--config", "c",
                "--window-secs", "300"]
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as cm:
                man.parse_live_args(argv)
        self.assertEqual(cm.exception.code, 2)
        argv.append("--diagnostic")
        args = man.parse_live_args(argv)
        self.assertEqual(args.window_secs, 300.0)
        self.assertEqual(args.warmup_secs, man.WARMUP_S)
        self.assertEqual(args.startup_timeout_secs, man.STARTUP_TIMEOUT_S)


class ScratchHelperTests(unittest.TestCase):
    def test_child_env_scrubs_manta_and_rayon_overrides(self):
        given = {"MANTA_CONFIG": "x", "MANTA_INPUT_RATE_HZ": "1",
                 "RAYON_NUM_THREADS": "4", "PATH": "/bin", "HOME": "/h"}
        env = man.child_env(given)
        self.assertEqual(env, {"PATH": "/bin", "HOME": "/h"})

    def test_first_spot_difference(self):
        a = ["SPOT: one", "SPOT: two", "SPOT: three"]
        self.assertEqual(man.first_spot_difference(a, a), (None, None, None))
        index, left, right = man.first_spot_difference(
            a, ["SPOT: one", "SPOT: other", "SPOT: three"])
        self.assertEqual((index, left, right), (1, "SPOT: two", "SPOT: other"))
        index, left, right = man.first_spot_difference(a[:2], a)
        self.assertEqual((index, left, right), (2, None, "SPOT: three"))

    def test_spot_lines_read_only_spot_prefixes_in_order(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "out.log")
            with open(path, "w") as f:
                f.write("SPOT: first\nnot a spot\nSPOT: second\n")
            self.assertEqual(man.spot_lines(path), ["SPOT: first",
                                                    "SPOT: second"])

    def test_number_arg_round_trips_ints_and_floats(self):
        self.assertEqual(man.number_arg(14000000), "14000000.0")
        self.assertEqual(man.number_arg(14040000.5), "14040000.5")

    def test_main_dispatches_modes_and_refuses_others(self):
        with contextlib.redirect_stderr(io.StringIO()) as err:
            code = man.main(["nonsense"])
        self.assertEqual(code, 2)
        self.assertIn("single", err.getvalue())
        seen = []

        def fake_single(argv):
            seen.append(argv)
            return 0

        with mock.patch.object(man, "single_main", fake_single):
            self.assertEqual(man.main(["single", "--manta", "m"]), 0)
        self.assertEqual(seen, [["--manta", "m"]])


if __name__ == "__main__":
    unittest.main()
