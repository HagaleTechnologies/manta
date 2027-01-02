"""MAN-680: scoring and judging an agreement ensemble.

`score-against-rbn.py --policy canonical` leaves `permissive` spots (W1AW,
and the calls only one ensemble member spotted) out of the matched and
false counts, so an ensemble report scores as canonical output reads it.
Since MAN-735 that is the command line's default, and the header always
prints `policy:`; `--policy all` scores every spot, as grades did before.
`score_report()` itself still defaults to all.
`scripts/ensemble.py gate` sums each setting's score and applies the
precision-floor verdict; `scripts/ensemble.py run-check` judges a live run
from two `/metrics` scrapes; `scripts/ensemble.py paired` (MAN-673) passes a
candidate setting only when its false spots fall and its matched count stays
within the tolerance of the base's.

Stdlib only: `python3 -m unittest scripts.tests.test_ensemble_tools -v`.
"""
import contextlib
import http.server
import importlib.util
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
from datetime import datetime, timezone

HERE = os.path.dirname(os.path.abspath(__file__))
SCORE = os.path.join(HERE, "..", "score-against-rbn.py")
ENSEMBLE = os.path.join(HERE, "..", "ensemble.py")

FS = 96_000.0
START = datetime(2026, 10, 11, 12, 0, 0, tzinfo=timezone.utc)

CSV = ("callsign,de_pfx,de_cont,freq,band,dx,dx_pfx,dx_cont,mode,db,date,speed,tx_mode\n"
       "K5TR,K,NA,14025.0,20m,K9JB,K,NA,CQ,21,2026-10-11 12:00:20,22,CW\n"
       "K5TR,K,NA,14005.0,20m,W6RIF,K,NA,CQ,18,2026-10-11 12:00:30,22,CW\n")


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def load_score():
    return load("score_against_rbn", SCORE)


def spot(call, khz, seconds, level):
    return {"dxCall": call, "frequency": khz * 1000.0, "snr": 12.0, "wpm": 22.0,
            "spotType": "cq", "decodeConfidence": 0.5, "emissionState": "confirmed",
            "policyLevel": level, "trackId": 1, "sampleTs": int(seconds * FS),
            "rst": None, "qrlQuery": False, "mode": "CW", "baud": None}


class ScorePolicyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.score = load_score()

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ensemble-tools-test-")
        self.addCleanup(shutil.rmtree, self.tmp)
        self.csv = os.path.join(self.tmp, "rbn.csv")
        with open(self.csv, "w") as f:
            f.write(CSV)

    def report(self, spots):
        path = os.path.join(self.tmp, "report.json")
        with open(path, "w") as f:
            json.dump({"spots": spots}, f)
        return path

    def test_canonical_policy_leaves_permissive_spots_out_of_matched_and_false(self):
        path = self.report([
            spot("K9JB", 14025.0, 20, "canonical"),
            spot("W6RIF", 14005.0, 30, "permissive"),
            spot("K7XYZ", 14010.0, 40, "permissive"),
        ])
        every = self.score.score_report(path, self.csv, START, FS)
        canonical = self.score.score_report(path, self.csv, START, FS, policy="canonical")
        self.assertEqual((every["n_manta"], len(every["tp"]), len(every["fp"])), (3, 2, 1))
        self.assertEqual((canonical["n_manta"], len(canonical["tp"]), len(canonical["fp"])),
                         (1, 1, 0))
        self.assertEqual([s["callsign"] for s in canonical["tp"]], ["K9JB"])
        self.assertEqual(canonical["false_spots"], [])

    def test_the_default_scores_exactly_as_policy_all(self):
        path = self.report([
            spot("K9JB", 14025.0, 20, "canonical"),
            spot("W6RIF", 14005.0, 30, "permissive"),
        ])
        default = self.score.score_report(path, self.csv, START, FS)
        every = self.score.score_report(path, self.csv, START, FS, policy="all")
        self.assertEqual(default, every)
        self.assertEqual(default["n_manta"], 2)

    def test_a_report_without_policy_level_is_canonical_throughout(self):
        old = spot("W6RIF", 14005.0, 30, "canonical")
        del old["policyLevel"]
        path = self.report([old])
        canonical = self.score.score_report(path, self.csv, START, FS, policy="canonical")
        self.assertEqual((canonical["n_manta"], len(canonical["tp"])), (1, 1))

    def test_an_unknown_policy_is_refused(self):
        path = self.report([])
        with self.assertRaises(ValueError):
            self.score.score_report(path, self.csv, START, FS, policy="permissive")

    def run_script(self, args):
        return subprocess.run([sys.executable, SCORE] + args, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True)

    def test_the_cli_scores_canonical_spots_by_default(self):
        # MAN-735: a canonical K9JB that RBN heard and a permissive W1AW
        # bulletin copy on 21.0675 MHz, which RBN never spots.
        path = self.report([
            spot("K9JB", 14025.0, 20, "canonical"),
            spot("W1AW", 21067.5, 40, "permissive"),
        ])
        base = [path, self.csv, "--capture-start", "2026-10-11T12:00:00Z",
                "--sample-rate-hz", "96000"]
        default = self.run_script(base)
        canonical = self.run_script(base + ["--policy", "canonical"])
        every = self.run_script(base + ["--policy", "all"])
        for result in (default, canonical, every):
            self.assertEqual(result.returncode, 0, result.stderr)
        lines = default.stdout.splitlines()
        self.assertEqual(lines[:3], ["spotters: all", "min_spotters: 1", "policy: canonical"])
        self.assertIn("manta spots: 1", lines)
        self.assertIn("false positives: 0", lines)
        self.assertNotIn("W1AW", default.stdout)
        self.assertEqual(default.stdout, canonical.stdout)

        lines = every.stdout.splitlines()
        self.assertEqual(lines[:3], ["spotters: all", "min_spotters: 1", "policy: all"])
        self.assertIn("manta spots: 2", lines)
        self.assertIn("false positives: 1", lines)
        samples = every.stdout.split("--- sample false positives", 1)[1]
        self.assertIn("W1AW", samples)

    def test_the_policy_flag_is_refused_with_a_node_log(self):
        result = self.run_script(["--node-log", self.tmp, "--rbn", self.csv,
                                  "--policy", "canonical"])
        self.assertEqual(result.returncode, 2)
        self.assertIn("--policy applies to decode-report scoring, not --node-log",
                      result.stderr)


class GateTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.ens = load("ensemble_tool", ENSEMBLE)

    def test_the_ticket_totals_pass(self):
        # MAN-672: the ensemble's 2,467 matched / 251 false against the best
        # single precise setting's 2,296 / 237, the primary less precise.
        totals = {"ensemble": (2467, 251), "primary": (1900, 260),
                  "v10dw": (2296, 237), "v11dw": (2600, 400)}
        self.assertEqual(self.ens.verdict(totals), ("v10dw", True))

    def test_the_reference_is_the_most_matched_setting_at_the_primary_precision(self):
        # v11dw matches most but is less precise than the primary, so it
        # cannot be the reference; v10dw is.
        totals = {"ensemble": (900, 40), "primary": (700, 40),
                  "v10dw": (800, 40), "v11dw": (1000, 300)}
        self.assertEqual(self.ens.verdict(totals), ("v10dw", True))

    def test_more_matched_at_lower_precision_fails(self):
        totals = {"ensemble": (2500, 400), "primary": (2296, 237), "v10dw": (2000, 200)}
        reference, passed = self.ens.verdict(totals)
        self.assertEqual(reference, "primary")
        self.assertFalse(passed)

    def test_equal_matched_fails(self):
        totals = {"ensemble": (2296, 200), "primary": (2296, 237)}
        self.assertEqual(self.ens.verdict(totals), ("primary", False))

    def write(self, tmp, name, body):
        path = os.path.join(tmp, name)
        with open(path, "w") as f:
            if isinstance(body, str):
                f.write(body)
            else:
                json.dump(body, f)
        return path

    def run_gate(self, report):
        tmp = tempfile.mkdtemp(prefix="ensemble-gate-test-")
        self.addCleanup(shutil.rmtree, tmp)
        self.write(tmp, "hour.json", report)
        self.write(tmp, "rbn.csv", CSV)
        manifest = self.write(tmp, "manifest.json", {"hours": [{
            "name": "hour", "report": "hour.json", "rbn": "rbn.csv",
            "capture_start": "2026-10-11T12:00:00Z", "sample_rate_hz": 96000}]})
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            status = self.ens.main(["gate", manifest])
        return status, out.getvalue()

    def test_a_fixture_hour_runs_end_to_end(self):
        k9jb, w6rif = spot("K9JB", 14025.0, 20, "canonical"), spot("W6RIF", 14005.0, 30, "canonical")
        report = {
            "spots": [k9jb, dict(w6rif, policyLevel="permissive"), w6rif],
            "ensemble": {"agree": 2, "freqHz": 150.0, "windowS": 120, "members": [
                {"name": "primary", "decoderGroup": 0, "spots": [k9jb]},
                {"name": "v10dw", "decoderGroup": 1,
                 "spots": [k9jb, spot("K7XYZ", 14010.0, 40, "canonical")]},
                {"name": "v11dw", "decoderGroup": 1, "spots": [w6rif]},
            ]},
        }
        status, out = self.run_gate(report)
        self.assertEqual(status, 0, out)
        self.assertRegex(out, r"ensemble\s+2\s+0\s+1\.0000")
        self.assertRegex(out, r"primary\s+1\s+0\s+1\.0000")
        self.assertRegex(out, r"v10dw\s+1\s+1\s+0\.5000")
        self.assertIn("reference: primary", out)
        self.assertIn("PASS: ensemble matched 2 > 1", out)

    def test_a_report_without_members_is_refused(self):
        with self.assertRaises(ValueError):
            self.run_gate({"spots": []})

    def test_duplicate_or_reserved_member_names_are_refused(self):
        k9jb = spot("K9JB", 14025.0, 20, "canonical")
        for names in (["primary", "primary"], ["primary", "ensemble"]):
            members = [{"name": n, "decoderGroup": 0, "spots": [k9jb]} for n in names]
            with self.subTest(names=names), self.assertRaises(ValueError):
                self.run_gate({"spots": [k9jb], "ensemble": {"members": members}})

    def test_hours_with_different_member_names_are_refused(self):
        # The same settings labelled differently in the second hour would
        # sum each label over one hour against the ensemble's two.
        tmp = tempfile.mkdtemp(prefix="ensemble-gate-test-")
        self.addCleanup(shutil.rmtree, tmp)
        k9jb = spot("K9JB", 14025.0, 20, "canonical")

        def hour(names):
            return {"spots": [k9jb], "ensemble": {"members": [
                {"name": n, "decoderGroup": 0, "spots": [k9jb]} for n in names]}}

        self.write(tmp, "one.json", hour(["primary", "v10dw", "v11dw"]))
        self.write(tmp, "two.json", hour(["primary", "wide", "narrow"]))
        self.write(tmp, "rbn.csv", CSV)
        manifest = self.write(tmp, "manifest.json", {"hours": [
            {"name": name, "report": name + ".json", "rbn": "rbn.csv",
             "capture_start": "2026-10-11T12:00:00Z", "sample_rate_hz": 96000}
            for name in ("one", "two")]})
        with contextlib.redirect_stdout(io.StringIO()), \
                self.assertRaisesRegex(ValueError, "hour 'two' has settings"):
            self.ens.main(["gate", manifest])

    def test_a_member_name_never_becomes_a_path(self):
        k9jb = spot("K9JB", 14025.0, 20, "canonical")
        report = {"spots": [k9jb, spot("W6RIF", 14005.0, 30, "canonical")],
                  "ensemble": {"members": [
                      {"name": "primary", "decoderGroup": 0, "spots": [k9jb]},
                      {"name": "../../escaped", "decoderGroup": 1, "spots": [k9jb]}]}}
        status, out = self.run_gate(report)
        self.assertEqual(status, 0, out)
        self.assertIn("../../escaped", out)


class PairedGateTest(unittest.TestCase):
    """MAN-673: `ensemble.py paired` passes only when the candidate's false
    spots fall and its matched count stays within the tolerance of the base's."""

    @classmethod
    def setUpClass(cls):
        cls.ens = load("ensemble_tool", ENSEMBLE)

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ensemble-paired-test-")
        self.addCleanup(shutil.rmtree, self.tmp)
        self.k9jb = spot("K9JB", 14025.0, 20, "canonical")
        self.w6rif = spot("W6RIF", 14005.0, 30, "canonical")
        # Not in the RBN CSV and nowhere near a listed call: a false spot.
        self.k7xyz = spot("K7XYZ", 14010.0, 40, "canonical")

    def write(self, directory, name, body):
        os.makedirs(directory, exist_ok=True)
        path = os.path.join(directory, name)
        with open(path, "w") as f:
            if isinstance(body, str):
                f.write(body)
            else:
                json.dump(body, f)
        return path

    def manifest(self, hours, directory=None):
        """`hours` is [(base spots, cand spots)]; writes every file and returns
        the manifest's path, its report paths relative to it."""
        directory = directory or self.tmp
        self.write(directory, "rbn.csv", CSV)
        entries = []
        for k, (base, cand) in enumerate(hours):
            self.write(directory, "base-%d.json" % k, {"spots": base})
            self.write(directory, "cand-%d.json" % k, {"spots": cand})
            entries.append({"name": "hour-%d" % k, "base": "base-%d.json" % k,
                            "cand": "cand-%d.json" % k, "rbn": "rbn.csv",
                            "capture_start": "2026-10-11T12:00:00Z", "sample_rate_hz": 96000})
        return self.write(directory, "manifest.json", {"hours": entries})

    def run_paired(self, manifest, *flags):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            status = self.ens.main(["paired", manifest, *flags])
        return status, out.getvalue()

    def test_pass_when_false_falls_and_matched_within_tolerance(self):
        # Two hours. The candidate keeps both matched spots each hour and
        # holds the false K7XYZ at permissive, which scores in neither count.
        base = [self.k9jb, self.w6rif, self.k7xyz]
        cand = [self.k9jb, self.w6rif, dict(self.k7xyz, policyLevel="permissive")]
        status, out = self.run_paired(self.manifest([(base, cand), (base, cand)]))
        self.assertEqual(status, 0, out)
        self.assertIn("hours: 2", out)
        self.assertRegex(out, r"setting\s+matched\s+false\s+precision")
        self.assertRegex(out, r"base\s+4\s+2\s+0\.6667")
        self.assertRegex(out, r"cand\s+4\s+0\s+1\.0000")
        self.assertIn("matched change: +0 (+0.00%), limit 2.00%", out)
        self.assertIn("PASS: false 0 < 2 with matched within 2.00% of 4", out)

    def test_fail_when_matched_moves_more_than_tolerance(self):
        # The candidate drops the false spot but also loses W6RIF: matched
        # falls from 2 to 1, 50% of the base, over the default 2%.
        status, out = self.run_paired(self.manifest([
            ([self.k9jb, self.w6rif, self.k7xyz], [self.k9jb])]))
        self.assertEqual(status, 1, out)
        self.assertIn("matched change: -1 (-50.00%), limit 2.00%", out)
        self.assertIn("FAIL: matched 1 is 50.00% from 2, over 2.00%", out)
        self.assertNotIn("PASS", out)
        # Gaining matched spots beyond the tolerance fails too: either way.
        status, out = self.run_paired(self.manifest([
            ([self.k9jb, self.k7xyz], [self.k9jb, self.w6rif])]))
        self.assertEqual(status, 1, out)
        self.assertIn("FAIL: matched 2 is 100.00% from 1, over 2.00%", out)

    def test_fail_when_false_does_not_fall(self):
        same = [self.k9jb, self.w6rif, self.k7xyz]
        status, out = self.run_paired(self.manifest([(same, list(same))]))
        self.assertEqual(status, 1, out)
        self.assertIn("FAIL: false 1 is not below 1", out)
        self.assertNotIn("FAIL: matched", out)
        # A base with no matched spots passes the matched check only with none.
        status, out = self.run_paired(self.manifest([([self.k7xyz], [self.k9jb])]))
        self.assertEqual(status, 1, out)
        self.assertIn("matched change: +1 (the base has none)", out)
        self.assertIn("FAIL: matched 1 is not 0, the base's", out)
        status, out = self.run_paired(self.manifest([([self.k7xyz], [])]))
        self.assertEqual(status, 0, out)
        self.assertIn("PASS: false 0 < 1 with matched within 2.00% of 0", out)

    def test_tolerance_flag_changes_the_bound(self):
        manifest = self.manifest([([self.k9jb, self.w6rif, self.k7xyz], [self.k9jb])])
        # 1 of 2 is 50%: inside a 50% bound (inclusive), outside 49%.
        status, out = self.run_paired(manifest, "--matched-tolerance-pct", "50")
        self.assertEqual(status, 0, out)
        self.assertIn("matched change: -1 (-50.00%), limit 50.00%", out)
        self.assertIn("PASS: false 0 < 1 with matched within 50.00% of 2", out)
        status, out = self.run_paired(manifest, "--matched-tolerance-pct", "49")
        self.assertEqual(status, 1, out)
        self.assertIn("FAIL: matched 1 is 50.00% from 2, over 49.00%", out)
        for bad in ("-1", "nan", "inf"):
            with self.subTest(bad=bad), self.assertRaises(SystemExit), \
                    contextlib.redirect_stderr(io.StringIO()):
                self.ens.main(["paired", manifest, "--matched-tolerance-pct", bad])

    def test_paths_resolve_against_the_manifest(self):
        # The manifest and its reports sit in a subdirectory; the script runs
        # from elsewhere, so relative paths must resolve against the manifest.
        nested = os.path.join(self.tmp, "graded", "hours")
        manifest = self.manifest([([self.k9jb, self.k7xyz], [self.k9jb])], directory=nested)
        elsewhere = os.path.join(self.tmp, "elsewhere")
        os.makedirs(elsewhere)
        proc = subprocess.run([sys.executable, ENSEMBLE, "paired", manifest],
                              cwd=elsewhere, capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("PASS: false 0 < 1 with matched within 2.00% of 1", proc.stdout)
        # An absolute path in the manifest is used as it is.
        with open(manifest) as f:
            body = json.load(f)
        body["hours"][0]["base"] = os.path.join(nested, "base-0.json")
        with open(manifest, "w") as f:
            json.dump(body, f)
        status, out = self.run_paired(manifest)
        self.assertEqual(status, 0, out)


def scrape(uptime, drops, buckets, busy=None, shared=None, start=None):
    """A `/metrics` body. `drops` maps source -> (queue, lost); `buckets`
    maps le -> cumulative count; `busy` maps (member, group) -> seconds;
    `start` is `manta_start_time_seconds`."""
    lines = []
    if start is not None:
        lines += ["# TYPE manta_start_time_seconds gauge", "manta_start_time_seconds %s" % start]
    lines += ["# TYPE manta_uptime_seconds gauge", "manta_uptime_seconds %s" % uptime,
              "# TYPE manta_input_queue_dropped_samples_total counter"]
    lines += ['manta_input_queue_dropped_samples_total{source="%s"} %d' % (s, q)
              for s, (q, _) in drops.items()]
    lines.append("# TYPE manta_input_lost_samples_total counter")
    lines += ['manta_input_lost_samples_total{source="%s"} %d' % (s, lost)
              for s, (_, lost) in drops.items()]
    lines.append("# TYPE manta_decode_latency_seconds histogram")
    for le, count in buckets.items():
        lines.append('manta_decode_latency_seconds_bucket{le="%s"} %d' % (le, count))
    if busy is not None:
        lines.append("# TYPE manta_ensemble_member_busy_seconds_total counter")
        lines += ['manta_ensemble_member_busy_seconds_total{member="%s",decoder_group="%s"} %s'
                  % (m, g, v) for (m, g), v in busy.items()]
    if shared is not None:
        lines.append("# TYPE manta_ensemble_shared_busy_seconds_total counter")
        lines.append("manta_ensemble_shared_busy_seconds_total %s" % shared)
    return "\n".join(lines) + "\n"


SOURCES = ["160m", "80m", "40m", "30m", "20m", "17m", "15m", "10m"]
STARTED = 1797900000.0
BEFORE = scrape(120.4, {s: (5, 7) for s in SOURCES},
                {"0.005": 10, "0.01": 10, "0.025": 10, "+Inf": 10},
                busy={("primary", 0): 10.0, ("v10dw", 1): 5.0, ("v11dw", 1): 5.0}, shared=1.0,
                start=STARTED)


def after(drops=None, buckets=None, uptime=3720.4, start=STARTED):
    return scrape(uptime, drops or {s: (5, 7) for s in SOURCES},
                  buckets or {"0.005": 1000, "0.01": 1100, "0.025": 1110, "+Inf": 1110},
                  busy={("primary", 0): 370.0, ("v10dw", 1): 185.0, ("v11dw", 1): 185.0},
                  shared=37.0, start=start)


def without(text, prefix):
    """`text` with every sample line starting `prefix` removed."""
    return "".join(line for line in text.splitlines(True) if not line.startswith(prefix))


class RunCheckTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.ens = load("ensemble_tool", ENSEMBLE)

    def check(self, before, after_text, expect=8, rate=96000.0):
        out = io.StringIO()
        status = self.ens.run_check(before, after_text, rate, expect, out=out)
        return status, out.getvalue()

    def test_a_clean_run_passes_and_prints_cpu_by_setting(self):
        status, out = self.check(BEFORE, after())
        self.assertEqual(status, 0, out)
        self.assertIn("interval: 3600.0 s (manta_uptime_seconds 120.4 to 3720.4)", out)
        self.assertIn("  160m: 0 + 0", out)
        self.assertRegex(out, r"primary\s+decoder group 0\s+360\.0 s\s+10\.0%")
        self.assertRegex(out, r"v10dw\s+decoder group 1\s+180\.0 s\s+5\.0%")
        self.assertRegex(out, r"v11dw\s+decoder group 1\s+180\.0 s\s+5\.0%")
        self.assertRegex(out, r"shared channelizer\s+36\.0 s\s+1\.0%")
        self.assertRegex(out, r"total\s+756\.0 s\s+21\.0%")
        self.assertIn("PASS: 8 sources", out)

    def test_a_grown_queue_drop_fails(self):
        drops = {s: (5, 7) for s in SOURCES}
        drops["20m"] = (6, 7)
        status, out = self.check(BEFORE, after(drops=drops))
        self.assertEqual(status, 1)
        self.assertIn("FAIL: source 20m dropped 1 samples", out)

    def test_a_grown_lost_count_fails(self):
        drops = {s: (5, 7) for s in SOURCES}
        drops["40m"] = (5, 9)
        status, out = self.check(BEFORE, after(drops=drops))
        self.assertEqual(status, 1)
        self.assertIn("FAIL: source 40m dropped 2 samples", out)

    def test_a_restart_between_the_scrapes_fails(self):
        restarted = after().replace("manta_uptime_seconds 3720.4", "manta_uptime_seconds 60.0")
        status, out = self.check(BEFORE, restarted)
        self.assertEqual(status, 1)
        self.assertIn("FAIL: manta restarted between the scrapes", out)

    def test_a_restart_with_a_longer_uptime_fails(self):
        # The new process has run longer than the old one had at the first
        # scrape, so only the start time shows the restart.
        restarted = after(uptime=3300.0, start=STARTED + 420.0)
        status, out = self.check(BEFORE, restarted)
        self.assertEqual(status, 1, out)
        self.assertIn("FAIL: manta restarted between the scrapes", out)
        self.assertNotIn("PASS", out)

    def test_missing_lost_counters_fail(self):
        status, out = self.check(BEFORE, without(after(), "manta_input_lost_samples_total{"))
        self.assertEqual(status, 1, out)
        self.assertIn("FAIL: source 20m lacks manta_input_lost_samples_total in the end scrape",
                      out)
        self.assertIn("FAIL: 0 sources report drop counters, expected 8", out)

    def test_a_counter_first_seen_at_the_end_counts_from_zero(self):
        # manta publishes no series for a source before its first report.
        start = without(BEFORE, 'manta_input_queue_dropped_samples_total{source="40m"}')
        drops = {s: (5, 7) for s in SOURCES}
        drops["40m"] = (0, 7)
        status, out = self.check(start, after(drops=drops))
        self.assertEqual(status, 0, out)
        self.assertIn("PASS: 8 sources", out)
        drops["40m"] = (3, 7)
        status, out = self.check(start, after(drops=drops))
        self.assertEqual(status, 1, out)
        self.assertIn("FAIL: source 40m dropped 3 samples", out)

    def test_missing_cpu_series_fail(self):
        status, out = self.check(BEFORE, without(after(),
                                                 "manta_ensemble_member_busy_seconds_total{"))
        self.assertEqual(status, 1, out)
        self.assertIn("FAIL: no manta_ensemble_member_busy_seconds_total series in the end "
                      "scrape", out)
        self.assertIn("FAIL: member primary has manta_ensemble_member_busy_seconds_total in "
                      "only the start scrape", out)

    def test_a_member_missing_from_one_scrape_fails(self):
        status, out = self.check(
            BEFORE, without(after(), 'manta_ensemble_member_busy_seconds_total{member="v11dw"'))
        self.assertEqual(status, 1, out)
        self.assertIn("FAIL: member v11dw has manta_ensemble_member_busy_seconds_total in "
                      "only the start scrape", out)

    def test_too_few_sources_fail(self):
        status, out = self.check(BEFORE, after(), expect=9)
        self.assertEqual(status, 1)
        self.assertIn("FAIL: 8 sources report drop counters, expected 9", out)

    def test_a_p99_above_the_chunk_bound_fails(self):
        slow = {"0.005": 10, "0.01": 10, "0.025": 500, "+Inf": 1110}
        status, out = self.check(BEFORE, after(buckets=slow))
        self.assertEqual(status, 1)
        self.assertIn("FAIL: decode p99 0.0250 s is above the 0.0213 s bound", out)

    def test_the_p99_interpolates_like_histogram_quantile(self):
        q = self.ens.histogram_quantile
        inf = float("inf")
        # 1100 observations: rank 1089 lies in (0.005, 0.01], 89 of 100 in.
        self.assertAlmostEqual(q(0.99, [(0.005, 1000), (0.01, 1100), (inf, 1100)]),
                               0.005 + 0.005 * 89 / 100)
        # The first bucket starts at 0.
        self.assertAlmostEqual(q(0.5, [(0.01, 100), (inf, 100)]), 0.005)
        # A rank in +Inf answers the highest finite bound.
        self.assertEqual(q(0.99, [(0.01, 10), (inf, 1000)]), 0.01)
        self.assertIsNone(q(0.99, [(0.01, 0), (inf, 0)]))
        status, out = self.check(BEFORE, after())
        # Interval buckets: 990 / 1090 / 1100 / 1100; rank 1089 -> 0.005 + 0.005 * 99 / 100.
        self.assertIn("decode latency p99: %.4f s" % (0.005 + 0.005 * 99 / 100), out)

    def test_url_mode_scrapes_a_server_twice(self):
        bodies = [BEFORE, after()]

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                body = bodies.pop(0).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        url = "http://127.0.0.1:%d/metrics" % server.server_address[1]
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            status = self.ens.main(["run-check", "--url", url, "--duration", "0",
                                    "--sample-rate-hz", "96000", "--expect-sources", "8"])
        self.assertEqual(status, 0, out.getvalue())
        self.assertEqual(bodies, [])
        self.assertIn("PASS: 8 sources", out.getvalue())

    def test_saved_scrapes_are_judged_through_main(self):
        tmp = tempfile.mkdtemp(prefix="ensemble-run-check-test-")
        self.addCleanup(shutil.rmtree, tmp)
        before_path, after_path = os.path.join(tmp, "before"), os.path.join(tmp, "after")
        with open(before_path, "w") as f:
            f.write(BEFORE)
        with open(after_path, "w") as f:
            f.write(after(buckets={"0.025": 0, "+Inf": 1100}))
        result = subprocess.run([sys.executable, ENSEMBLE, "run-check", "--before", before_path,
                                 "--after", after_path, "--sample-rate-hz", "96000",
                                 "--expect-sources", "8"],
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("FAIL: decode p99", result.stdout)



def build(sha="464c492c2eae"):
    return ('# TYPE manta_build_info gauge\n'
            'manta_build_info{version="0.1.0",git_sha="%s",features=""} 1\n' % sha)


def baseline_after(drops=None, uptime=3720.4):
    """`after()` without any ensemble series: a single-setting hour."""
    text = after(drops=drops, uptime=uptime)
    text = without(text, "manta_ensemble_member_busy_seconds_total{")
    return without(text, "manta_ensemble_shared_busy_seconds_total ")


class RunCheckBaselineTests(unittest.TestCase):
    """MAN-729 (AC10): `run-check --baseline` judges the single-setting hour."""

    @classmethod
    def setUpClass(cls):
        cls.ens = load("ensemble_tool_baseline", ENSEMBLE)

    def check(self, before, after_text, baseline, duration=None):
        out, res = io.StringIO(), {}
        status = self.ens.run_check(before, after_text, 96000.0, 8, duration=duration,
                                    out=out, baseline=baseline, result=res)
        return status, out.getvalue(), res

    def test_a_pair_without_ensemble_series_passes_only_as_a_baseline(self):
        before = without(without(BEFORE, "manta_ensemble_member_busy_seconds_total{"),
                         "manta_ensemble_shared_busy_seconds_total ")
        status, out, res = self.check(before, baseline_after(), baseline=True)
        self.assertEqual(status, 0, out)
        self.assertTrue(res["passed"])
        self.assertTrue(res["baseline"])
        self.assertEqual(res["members"], [])
        status, out, _ = self.check(before, baseline_after(), baseline=False)
        self.assertEqual(status, 1, out)
        self.assertIn("FAIL: no manta_ensemble_member_busy_seconds_total series", out)

    def test_a_baseline_with_a_grown_drop_counter_fails(self):
        drops = {s: (5, 7) for s in SOURCES}
        drops["15m"] = (9, 7)
        status, out, res = self.check(BEFORE, baseline_after(drops=drops), baseline=True)
        self.assertEqual(status, 1, out)
        self.assertFalse(res["passed"])
        self.assertIn("source 15m dropped 4 samples", res["failures"])

    def test_fractions_and_the_real_time_ratio_match_hand_computed_values(self):
        # Interval buckets: 990 at 5 ms, 1090 at 10 ms, 1100 at 25 ms, 1100 total.
        text = after() + ("manta_decode_latency_seconds_sum 2880.0\n")
        before = BEFORE + "manta_decode_latency_seconds_sum 0.0\n"
        status, out, res = self.check(before, text, baseline=False)
        self.assertEqual(status, 0, out)
        self.assertAlmostEqual(res["fraction_le_10ms"], 1090 / 1100)
        self.assertAlmostEqual(res["fraction_le_25ms"], 1.0)
        self.assertIn("at or under 10 ms: %.2f%%" % (100.0 * 1090 / 1100), out)
        # 2880 s of latency over 3600 s and 8 sources.
        self.assertAlmostEqual(res["realtime_ratio"], 0.1)
        self.assertIn("front-end real-time ratio: 0.10", out)

    def test_the_interval_must_match_the_duration(self):
        status, out, _ = self.check(BEFORE, after(), baseline=False, duration=3600)
        self.assertEqual(status, 0, out)
        status, out, res = self.check(BEFORE, after(uptime=3000.4), baseline=False,
                                      duration=3600)
        self.assertEqual(status, 1, out)
        self.assertIn("interval 2880.0 s is not within 60 s of --duration 3600.0 s",
                      res["failures"])
        _, out, _ = self.check(BEFORE, after(), baseline=False)
        self.assertIn("interval check: skipped (no --duration)", out)

    def test_scrape_wall_times_and_build_come_from_the_scrapes(self):
        _, _, res = self.check(BEFORE + build(), after() + build(), baseline=False)
        self.assertAlmostEqual(res["start_wall"], STARTED + 120.4)
        self.assertAlmostEqual(res["end_wall"], STARTED + 3720.4)
        self.assertEqual(res["build_info"]["git_sha"], "464c492c2eae")
        self.assertEqual(res["sources"], sorted(SOURCES))


def stat_text(user, nice, system, idle, iowait, irq=0, softirq=0, steal=0, cores=4):
    agg = "cpu  %d %d %d %d %d %d %d %d 0 0" % (user, nice, system, idle, iowait, irq,
                                               softirq, steal)
    lines = [agg] + ["cpu%d 0 0 0 0 0 0 0 0 0 0" % i for i in range(cores)]
    return "\n".join(lines + ["intr 1", "ctxt 2"]) + "\n"


def pid_stat_text(utime, stime):
    fields = ["S"] + ["0"] * 10 + [str(utime), str(stime)] + ["0"] * 30
    return "4242 (manta (main)) " + " ".join(fields) + "\n"


class HostSampleTests(unittest.TestCase):
    """MAN-729 (AC10): `--pid` turns /proc and cgroup texts into P9's
    reported host figures."""

    @classmethod
    def setUpClass(cls):
        cls.ens = load("ensemble_tool_host", ENSEMBLE)

    def test_proc_stat_gives_busy_total_and_cores(self):
        busy, total, cores = self.ens.parse_proc_stat(stat_text(100, 10, 50, 800, 40,
                                                                cores=32))
        self.assertEqual((busy, total, cores), (160, 1000, 32))

    def test_pid_stat_reads_utime_plus_stime_past_the_command_name(self):
        self.assertEqual(self.ens.parse_pid_stat(pid_stat_text(1200, 300)), 1500)

    def test_cpu_max_and_the_ceiling(self):
        quota = self.ens.parse_cpu_max("200000 100000\n")
        self.assertEqual(quota, 2.0)
        self.assertEqual(self.ens.ceiling(32, [None, quota]), 2.0)
        self.assertIsNone(self.ens.parse_cpu_max("max 100000\n"))
        self.assertEqual(self.ens.ceiling(32, [self.ens.parse_cpu_max("max 100000")]), 32.0)

    def test_pressure_some_total(self):
        text = ("some avg10=1.00 avg60=2.00 avg300=3.00 total=123456\n"
                "full avg10=0.00 avg60=0.00 avg300=0.00 total=99\n")
        self.assertEqual(self.ens.parse_pressure(text), 123456)

    def test_an_unreadable_proc_stat_is_a_clear_error(self):
        tmp = tempfile.mkdtemp(prefix="ensemble-host-test-")
        self.addCleanup(shutil.rmtree, tmp)
        with self.assertRaisesRegex(RuntimeError, "cannot read"):
            self.ens.host_sample(4242, root=tmp, now=0.0)

    def test_a_missing_pressure_file_reports_n_a(self):
        tmp = tempfile.mkdtemp(prefix="ensemble-host-test-")
        self.addCleanup(shutil.rmtree, tmp)
        os.makedirs(os.path.join(tmp, "proc", "4242"))
        with open(os.path.join(tmp, "proc", "stat"), "w") as f:
            f.write(stat_text(0, 0, 0, 100, 0))
        with open(os.path.join(tmp, "proc", "4242", "stat"), "w") as f:
            f.write(pid_stat_text(0, 0))
        sample = self.ens.host_sample(4242, root=tmp, now=0.0)
        self.assertIsNone(sample["pressure_us"])
        later = dict(sample, t=60.0)
        host = self.ens.summarize_host([sample, later])
        self.assertIsNone(host["pressure_some_share"])
        out = io.StringIO()
        self.ens.print_host(host, 60, out)
        self.assertIn("cpu pressure (some): n/a", out.getvalue())

    def series(self):
        """Three samples a minute apart on a 4-core host with no quota:
        the host is 2 then 3.5 cores busy, manta 0.5 then 1 core."""
        def sample(t, busy, total, ticks, pressure):
            return {"t": t, "busy": busy, "total": total, "cores": 4, "pid_ticks": ticks,
                    "pressure_us": pressure, "loadavg": 2.0 + t / 60.0, "affinity": 4,
                    "quotas": [None]}
        return [sample(0.0, 0, 0, 0, 0), sample(60.0, 12000, 24000, 3000, 6_000_000),
                sample(120.0, 33000, 48000, 9000, 12_000_000)]

    def test_mean_busiest_and_lowest_spare_over_a_short_series(self):
        host = self.ens.summarize_host(self.series(), clk_tck=100)
        self.assertEqual(host["online_cores"], 4)
        self.assertEqual(host["ceiling"], 4.0)
        self.assertAlmostEqual(host["host_busy_mean"], 2.75)
        self.assertAlmostEqual(host["host_busy_max"], 3.5)
        self.assertAlmostEqual(host["spare_mean"], 1.25)
        self.assertAlmostEqual(host["spare_lowest"], 0.5)
        self.assertAlmostEqual(host["manta_cores_mean"], 0.75)
        self.assertAlmostEqual(host["other_busy_mean"], 2.0)
        self.assertAlmostEqual(host["pressure_some_share"], 0.1)
        self.assertEqual((host["loadavg_start"], host["loadavg_end"]), (2.0, 4.0))

    def test_json_out_round_trips_every_field(self):
        host = self.ens.summarize_host(self.series(), clk_tck=100)
        res = {}
        self.ens.run_check(BEFORE, after(), 96000.0, 8, out=io.StringIO(), result=res)
        res["host"] = host
        back = json.loads(json.dumps(res))
        self.assertEqual(back, res)
        for key in ("passed", "failures", "p99_seconds", "bound_seconds", "members",
                    "fraction_le_10ms", "fraction_le_25ms", "sources", "interval"):
            self.assertIn(key, back)


def run(passed, baseline, start_wall, end_wall, host=None, sha="464c492c2eae",
        sources=None):
    return {"passed": passed, "baseline": baseline, "start_wall": start_wall,
            "end_wall": end_wall, "build_info": {"git_sha": sha},
            "sources": sources or list(SOURCES), "p99_seconds": 0.006,
            "interval": 3600.0, "shared_busy_seconds": 36.0,
            "members": [] if baseline else [
                {"member": "primary", "decoder_group": "0", "busy_seconds": 360.0,
                 "share": 0.1}],
            "host": host or {"manta_cores_mean": 0.7, "other_busy_mean": 9.6,
                             "spare_mean": 5.7, "spare_lowest": 2.9, "ceiling": 16.0}}


class StationCompareTests(unittest.TestCase):
    """MAN-729 (AC10): `station-compare` applies the station-hour rule."""

    @classmethod
    def setUpClass(cls):
        cls.ens = load("ensemble_tool_compare", ENSEMBLE)

    def compare(self, a, b):
        out = io.StringIO()
        verdict, code = self.ens.station_compare(a, b, out=out)
        return verdict, code, out.getvalue()

    def pair(self, a_passed, b_passed, b_host=None, a_host=None):
        return (run(a_passed, True, 0.0, 3600.0, host=a_host),
                run(b_passed, False, 3700.0, 7300.0, host=b_host))

    def test_the_four_gate_combinations(self):
        self.assertEqual(self.compare(*self.pair(True, True))[:2], ("PASS", 0))
        self.assertEqual(self.compare(*self.pair(True, False))[:2], ("FAIL", 1))
        self.assertEqual(self.compare(*self.pair(False, False))[:2], ("INCONCLUSIVE", 2))
        verdict, code, out = self.compare(*self.pair(False, True))
        self.assertEqual((verdict, code), ("PASS", 0))
        self.assertIn("NOTE: the single-setting hour failed its own gates, so the background "
                      "load differed between the hours", out)

    def test_different_builds_are_refused(self):
        a, b = self.pair(True, True)
        b["build_info"] = {"git_sha": "0000000"}
        verdict, code, out = self.compare(a, b)
        self.assertEqual((verdict, code), ("REFUSED", 2))
        self.assertIn("different builds", out)

    def test_a_pair_more_than_300_s_apart_is_refused(self):
        a = run(True, True, 0.0, 3600.0)
        verdict, code, _ = self.compare(a, run(True, False, 3900.0, 7500.0))
        self.assertEqual((verdict, code), ("PASS", 0))
        verdict, code, out = self.compare(a, run(True, False, 3900.5, 7500.0))
        self.assertEqual((verdict, code), ("REFUSED", 2))
        self.assertIn("more than 300 s", out)

    def test_an_hour_that_failed_early_still_gets_a_verdict(self):
        # A restart between A's scrapes ends its check early; its result
        # still names its sources, so the pair is judged, not refused.
        res = {}
        restarted = after(uptime=3300.0, start=STARTED + 420.0)
        status = self.ens.run_check(BEFORE, restarted, 96000.0, 8, out=io.StringIO(),
                                    baseline=True, result=res)
        self.assertEqual(status, 1)
        self.assertEqual(res["sources"], sorted(SOURCES))
        a = run(True, True, 0.0, 3600.0)
        a.update({"passed": False, "sources": res["sources"], "p99_seconds": None})
        verdict, code, out = self.compare(a, run(True, False, 3700.0, 7300.0))
        self.assertEqual((verdict, code), ("PASS", 0), out)

    def test_different_source_sets_are_refused(self):
        a, b = self.pair(True, True)
        b["sources"] = SOURCES[:7]
        verdict, code, out = self.compare(a, b)
        self.assertEqual((verdict, code), ("REFUSED", 2))
        self.assertIn("different sources", out)

    def test_thin_headroom_at_its_thresholds(self):
        base = {"manta_cores_mean": 1.4, "other_busy_mean": 9.6, "spare_mean": 4.8,
                "spare_lowest": 0.5, "ceiling": 16.0}
        _, _, out = self.compare(*self.pair(True, True, b_host=dict(base)))
        self.assertNotIn("thin headroom", out)
        _, _, out = self.compare(*self.pair(True, True, b_host=dict(base, spare_lowest=0.49)))
        self.assertIn("NOTE: thin headroom", out)
        _, _, out = self.compare(*self.pair(True, True,
                                            b_host=dict(base, manta_cores_mean=1.6,
                                                        ceiling=2.0)))
        self.assertNotIn("thin headroom", out)
        _, _, out = self.compare(*self.pair(True, True,
                                            b_host=dict(base, manta_cores_mean=1.61,
                                                        ceiling=2.0)))
        self.assertIn("NOTE: thin headroom", out)

    def test_load_differed_at_its_threshold(self):
        a_host = {"manta_cores_mean": 0.7, "other_busy_mean": 9.0, "spare_mean": 5.7,
                  "spare_lowest": 2.9, "ceiling": 16.0}
        _, _, out = self.compare(*self.pair(True, True, a_host=a_host,
                                            b_host=dict(a_host, other_busy_mean=10.0)))
        self.assertNotIn("load differed", out)
        _, _, out = self.compare(*self.pair(True, True, a_host=a_host,
                                            b_host=dict(a_host, other_busy_mean=10.01)))
        self.assertIn("NOTE: load differed", out)

    def test_station_compare_through_main(self):
        tmp = tempfile.mkdtemp(prefix="ensemble-compare-test-")
        self.addCleanup(shutil.rmtree, tmp)
        a, b = self.pair(True, False)
        paths = []
        for name, data in (("A.json", a), ("B.json", b)):
            path = os.path.join(tmp, name)
            with open(path, "w") as f:
                json.dump(data, f)
            paths.append(path)
        result = subprocess.run([sys.executable, ENSEMBLE, "station-compare"] + paths,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("VERDICT: FAIL", result.stdout)


if __name__ == "__main__":
    unittest.main()
