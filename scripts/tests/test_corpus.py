"""MAN-119: the real-audio corpus manifest, `scripts/corpus.py fetch|score`,
`score-against-rbn.py`'s extracted `score_report`, and corpus.yml's shape.

No network and no audio: fetch reads a file:// base URL over a temp dir, and
score runs a stub `manta` (a temporary Python script) that records its argv,
prints a canned report and exits with a chosen status. Workflows are read as
text with test_ci_trust_boundary.py's helpers.

Run: python3 -m unittest scripts.tests.test_corpus -v
"""
import contextlib
import csv
import hashlib
import http.client
import importlib.util
import io
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
SCRIPT = os.path.join(ROOT, "scripts", "corpus.py")
CORPUS = os.path.join(ROOT, "crates", "manta-testkit", "audio-corpus")
B2_PIN = "74eba71e00fede9cab8067f9ff5a043396066015bbf8c23232788279b9f1c5f2"
TRANSCRIPT_FIXTURES = os.path.join(HERE, "fixtures", "transcript")


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


corpus = _load("corpus", SCRIPT)
scorer = _load("score_against_rbn", os.path.join(ROOT, "scripts", "score-against-rbn.py"))
rbn_tests = _load("test_score_against_rbn", os.path.join(HERE, "test_score_against_rbn.py"))
wf = _load("_ci_workflow_text", os.path.join(HERE, "test_ci_trust_boundary.py"))

STUB = """#!{python}
import json, sys
with open({log!r}, "a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\\n")
with open({canned!r}[sys.argv[1]], encoding="utf-8") as f:
    sys.stdout.write(f.read())
sys.exit({status})
"""

# RBN truth: N4RV (K5TR and DL1ABC), 9A2L (DL1ABC), N3RS (K5TR).
RBN_ROWS = [
    ("K5TR", "7021.0", "N4RV", "2025-11-29 00:00:30"),
    ("DL1ABC", "7021.0", "N4RV", "2025-11-29 00:00:40"),
    ("DL1ABC", "7032.0", "9A2L", "2025-11-29 00:01:00"),
    ("K5TR", "7049.4", "N3RS", "2025-11-29 00:02:00"),
]


def write_rbn_csv(path):
    with open(path, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["callsign", "de_pfx", "de_cont", "freq", "band", "dx", "dx_pfx", "dx_cont",
                    "mode", "db", "date", "speed", "tx_mode"])
        for spotter, freq, dx, date in RBN_ROWS:
            w.writerow([spotter, "", "", freq, "40m", dx, "", "", "CQ", "20", date, "28", "CW"])


def decode_report(rate=192000):
    """N4RV matches truth; W9ZZZ is a false positive."""
    def s(call, frequency, t):
        return {"dxCall": call, "frequency": frequency, "snr": 12.0, "wpm": 28.0,
                "spotType": "cq", "decodeConfidence": 0.9, "trackId": 1, "sampleTs": int(t * rate)}
    return {"events": [], "spots": [s("N4RV", 7021000.0, 35.0), s("W9ZZZ", 7040000.0, 50.0)]}


class ScoreReportTests(unittest.TestCase):
    """score_report(...) returns the numbers score-against-rbn.py's main prints."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="corpus-score-report-")
        self.addCleanup(shutil.rmtree, self.tmp)
        self.csv = os.path.join(self.tmp, "t.csv")
        rbn_tests.write_csv(self.csv)  # test_score_against_rbn.py's fixture rows
        self.report = os.path.join(self.tmp, "r.json")
        spots = [{"dxCall": c, "frequency": f, "snr": 10.0, "decodeConfidence": 0.8,
                  "spotType": "cq", "sampleTs": 0}
                 for c, f in (("N4RV", 7021000.0), ("N3RS", 7049400.0), ("W9ZZZ", 7040000.0))]
        with open(self.report, "w") as f:
            json.dump({"spots": spots}, f)

    def printed(self, *extra):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = scorer.main([self.report, self.csv, "--capture-start", "2025-11-29T00:00:00Z",
                                "--sample-rate-hz", "192000", "--show-samples", "0"] + list(extra))
        self.assertEqual(code, 0)
        return dict(line.split(": ", 1) for line in out.getvalue().splitlines() if ": " in line)

    def check(self, spotters, *extra):
        r = scorer.score_report(self.report, self.csv, rbn_tests.CAPTURE_START, 192000.0,
                                spotters=spotters)
        p = self.printed(*extra)
        self.assertEqual(p["manta spots"], str(r["n_manta"]))
        self.assertEqual(p["RBN truth unique call+kHz bins in window"], str(r["n_truth"]))
        self.assertEqual(p["RBN truth rows excluded (callsign shape manta's grammar can never accept)"],
                         str(r["excluded"]))
        self.assertEqual(p["true positives"], str(len(r["tp"])))
        # MAN-636: the printed false positives are the residual false spots; the
        # legacy `fp` list keeps every strict miss for corpus.py.
        self.assertEqual(p["false positives"], str(len(r["false_spots"])))
        self.assertEqual(p["false-spot rate"], f"{r['false_spot_rate']:.3%}")
        self.assertEqual(p["  RBN near"], str(len(r["rbn_near"])))
        self.assertEqual(p["  corroborated, not in RBN"], str(len(r["corroborated_not_in_rbn"])))
        self.assertEqual(p["false negatives"], str(len(r["fn_keys"])))
        self.assertEqual(p["precision"], f"{r['precision']:.3%}")
        self.assertEqual(p["recall"].strip(), f"{r['recall']:.3%}")
        strict_misses = [s for s in self.spots() if s["callsign"] not in {t["callsign"] for t in r["tp"]}]
        self.assertEqual([s["callsign"] for s in r["fp"]], [s["callsign"] for s in strict_misses])
        return r

    def spots(self):
        return scorer.load_manta_spots(self.report, rbn_tests.CAPTURE_START, 192000.0)

    def test_all_rbn(self):
        r = self.check(None)
        self.assertEqual((r["n_manta"], r["n_truth"], len(r["tp"])), (3, 3, 2))
        self.assertAlmostEqual(r["precision"], 2 / 3)
        self.assertAlmostEqual(r["recall"], 2 / 3)

    def test_spotter_only(self):
        r = self.check({"K5TR"}, "--spotter", "K5TR")
        self.assertEqual((r["n_truth"], len(r["tp"])), (2, 2))
        self.assertEqual(r["recall"], 1.0)

    def test_empty_denominators_are_zero(self):
        with open(self.report, "w") as f:
            json.dump({"spots": []}, f)
        r = self.check(None)
        self.assertEqual((r["n_manta"], r["precision"]), (0, 0.0))
        self.assertEqual(r["false_spot_rate"], 0.0)
        self.assertEqual((r["rbn_near"], r["corroborated_not_in_rbn"], r["false_spots"]), ([], [], []))


# MAN-636: the 122-16 primary hour (12:00-13:00 UTC, 192 kS/s) and an RSP1B
# report started at 12:58 UTC at 48 kS/s. K1ABC is a strict match, KA3L is in
# RBN 600 s and 400 Hz away, W0RH is heard only by the RSP1B (80 s later, across
# the hour boundary) and K9ZZZ is heard by nobody.
PRIMARY_START = "2026-12-17T12:00:00Z"
PEER_START = "2026-12-17T12:58:00Z"
EVIDENCE_RBN = [
    ("K5TR", "14020.0", "K1ABC", "2026-12-17 12:10:30"),
    ("DL1ABC", "14030.4", "KA3L", "2026-12-17 12:25:00"),
]
PRIMARY_SPOTS = [("K1ABC", 14020000.0, 600), ("KA3L", 14030000.0, 900),
                 ("K9ZZZ", 14037000.0, 1200), ("W0RH", 14041250.0, 3560)]
PEER_SPOTS = [("W0RH", 14041000.0, 160)]

DESIGN_STDOUT = """spotters: all
min_spotters: 1
policy: canonical
manta spots: 4
RBN truth rows excluded (callsign shape manta's grammar can never accept): 0
RBN truth unique call+kHz bins in window: 2
true positives: 1
  between RBN reports on its frequency: 0
confirmed elsewhere: 2
  RBN near: 1
  corroborated, not in RBN: 1
false positives: 1
false-spot rate: 25.000%
false negatives: 1
precision: 25.000%
recall:    50.000%

--- sample true positives (up to 10) ---
  K1ABC         14020.00 kHz  2026-12-17T12:10:00+00:00  conf=0.80 type=cq

--- sample true positives between RBN reports (up to 10) ---

--- sample RBN near (up to 10) ---
  KA3L          14030.00 kHz  2026-12-17T12:15:00+00:00  conf=0.80 type=cq

--- sample corroborated, not in RBN (up to 10) ---
  W0RH          14041.25 kHz  2026-12-17T12:59:20+00:00  conf=0.80 type=cq

--- sample false positives (no supporting observation; up to 10) ---
  K9ZZZ         14037.00 kHz  2026-12-17T12:20:00+00:00  conf=0.80 type=cq

--- sample false negatives (strict RBN reference; up to 10) ---
  KA3L         ~14030 kHz
"""


def write_evidence_report(path, spots, rate):
    """`spots`: (call, RF Hz, seconds after the report's capture start)."""
    with open(path, "w") as f:
        json.dump({"events": [], "spots": [
            {"dxCall": c, "frequency": fq, "snr": 10.0, "decodeConfidence": 0.8,
             "spotType": "cq", "sampleTs": int(t * rate)} for c, fq, t in spots]}, f)
    return path


def write_evidence_rbn(path, rows):
    with open(path, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["callsign", "de_pfx", "de_cont", "freq", "band", "dx", "dx_pfx", "dx_cont",
                    "mode", "db", "date", "speed", "tx_mode"])
        for spotter, freq, dx, date in rows:
            w.writerow([spotter, "", "", freq, "20m", dx, "", "", "CQ", "20", date, "28", "CW"])
    return path


class ReceiverEvidenceTests(unittest.TestCase):
    """MAN-636: strict misses split into RBN near, corroborated by an independent
    receiver, and residual false spots; only the residual counts as false."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="corpus-receiver-evidence-")
        self.addCleanup(shutil.rmtree, self.tmp)
        self.primary = write_evidence_report(self.path("122-16.json"), PRIMARY_SPOTS, 192000)
        self.peer = write_evidence_report(self.path("rsp1b.json"), PEER_SPOTS, 48000)
        self.csv = write_evidence_rbn(self.path("rbn.csv"), EVIDENCE_RBN)

    def path(self, name):
        return os.path.join(self.tmp, name)

    def score(self, primary=None, peers=(), start=PRIMARY_START, rate=192000.0, csv_path=None,
              **kw):
        return scorer.score_report(primary or self.primary, csv_path or self.csv,
                                   scorer.parse_iso(start), rate,
                                   receiver_reports=[(p, scorer.parse_iso(s), r) for p, s, r in peers],
                                   **kw)

    def run_main(self, *args):
        out, err = io.StringIO(), io.StringIO()
        code = None
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = scorer.main(list(args))
            except SystemExit as e:
                code = e.code
        return code, out.getvalue(), err.getvalue()

    def main_args(self, primary=None, start=PRIMARY_START, rate="192000"):
        return [primary or self.primary, self.csv, "--capture-start", start,
                "--sample-rate-hz", rate]

    @staticmethod
    def calls(spots):
        return [s["callsign"] for s in spots]

    def buckets(self, r):
        return (self.calls(r["tp"]), self.calls(r["rbn_near"]),
                self.calls(r["corroborated_not_in_rbn"]), self.calls(r["false_spots"]))

    def test_corroborates_w0rh_across_hour_boundary(self):
        peer = (self.peer, PEER_START, 48000.0)
        r = self.score(peers=[peer])
        self.assertEqual(self.buckets(r), (["K1ABC"], ["KA3L"], ["W0RH"], ["K9ZZZ"]))
        self.assertEqual(r["corroborated_not_in_rbn"][0]["time"].isoformat(),
                         "2026-12-17T12:59:20+00:00")

        # The design's complete stdout, one relevant and one unrelated peer report.
        unrelated = write_evidence_report(self.path("other.json"),
                                          [("W0RH", 7041000.0, 60), ("N0CALL", 14041000.0, 160)],
                                          96000)
        code, out, err = self.run_main(*self.main_args(), "--also-heard-by", self.peer,
                                       PEER_START, "48000")
        self.assertEqual((code, err), (0, ""))
        self.assertEqual(out, DESIGN_STDOUT)
        code, out2, _ = self.run_main(*self.main_args(), "--also-heard-by", self.peer,
                                      PEER_START, "48000", "--also-heard-by", unrelated,
                                      PEER_START, "96000")
        self.assertEqual((code, out2), (0, DESIGN_STDOUT))

        # Without the peer, W0RH is a false spot again.
        code, out, _ = self.run_main(*self.main_args())
        self.assertEqual(code, 0)
        self.assertIn("  corroborated, not in RBN: 0\nfalse positives: 2\nfalse-spot rate: 50.000%\n", out)
        self.assertIn("  W0RH          14041.25 kHz", out.split("no supporting observation")[1])

        # --show-samples 0 keeps the counts and drops every sample section.
        code, out, _ = self.run_main(*self.main_args(), "--show-samples", "0",
                                     "--also-heard-by", self.peer, PEER_START, "48000")
        self.assertEqual((code, out), (0, DESIGN_STDOUT.split("\n\n", 1)[0] + "\n"))

        # The reversal: the RSP1B is primary, the 122-16 the peer.
        r = self.score(primary=self.peer, start=PEER_START, rate=48000.0,
                       peers=[(self.primary, PRIMARY_START, 192000.0)])
        self.assertEqual(r["n_manta"], 1)
        self.assertEqual(self.buckets(r), ([], [], ["W0RH"], []))
        self.assertEqual(r["false_spot_rate"], 0.0)
        code, out, _ = self.run_main(*self.main_args(primary=self.peer, start=PEER_START,
                                                     rate="48000"),
                                     "--also-heard-by", self.primary, PRIMARY_START, "192000")
        self.assertEqual(code, 0)
        self.assertIn("manta spots: 1\n", out)
        self.assertIn("  corroborated, not in RBN: 1\nfalse positives: 0\nfalse-spot rate: 0.000%\n", out)

    def test_rbn_near_precedes_receiver_agreement(self):
        # The peer hears KA3L too; RBN near still wins.
        peer = write_evidence_report(self.path("peer.json"),
                                     [("KA3L", 14030000.0, 900), ("W0RH", 14041000.0, 3600)],
                                     48000)
        peers = [(peer, PRIMARY_START, 48000.0)]
        # (strict filter, strict truth bins, strict recall, RBN near). The evidence pass
        # reads every plausible row of the CSV but credits nothing to strict recall.
        cases = [
            ({}, 2, 0.5, ["KA3L"]),
            ({"spotters": {"K5TR"}}, 1, 1.0, ["KA3L"]),  # KA3L's only RBN row is DL1ABC's
            ({"min_spotters": 2}, 0, 0.0, ["K1ABC", "KA3L"]),  # no bin has two spotters
        ]
        for kw, n_truth, recall, near in cases:
            with self.subTest(**{k: str(v) for k, v in kw.items()}):
                r = self.score(peers=peers, **kw)
                self.assertEqual(self.calls(r["rbn_near"]), near)
                self.assertEqual(self.calls(r["corroborated_not_in_rbn"]), ["W0RH"])
                self.assertEqual((r["n_truth"], r["recall"], r["excluded"]), (n_truth, recall, 0))
        # RBN near needs no peer argument.
        r = self.score()
        self.assertEqual(self.buckets(r), (["K1ABC"], ["KA3L"], [], ["K9ZZZ", "W0RH"]))
        code, out, _ = self.run_main(*self.main_args(), "--spotter", "K5TR")
        self.assertEqual(code, 0)
        self.assertIn("RBN truth unique call+kHz bins in window: 1\n", out)
        self.assertIn("  RBN near: 1\n", out)
        self.assertIn("  KA3L          14030.00 kHz", out.split("sample RBN near")[1].split("---")[1])

    def test_evidence_window_boundaries(self):
        t0, f0 = 1800, 14041000.0
        # (peer spot, primary freq, corroborated?)
        peer_cases = [
            ("exact +120 s +1000 Hz", ("W0RH", f0 + 1000, t0 + 120), f0, True),
            ("exact -120 s -1000 Hz", ("W0RH", f0 - 1000, t0 - 120), f0, True),
            ("half-kHz bins two apart", ("W0RH", 14041500.0, t0), 14040500.0, True),
            ("121 s", ("W0RH", f0, t0 + 121), f0, False),
            ("-121 s", ("W0RH", f0, t0 - 121), f0, False),
            ("1001 Hz", ("W0RH", f0 + 1001, t0), f0, False),
            ("another call", ("W0RG", f0, t0), f0, False),
            ("another band", ("W0RH", 7041000.0, t0), f0, False),
            ("20 m edge, peer out of band", ("W0RH", 13999800.0, t0), 14000500.0, False),
            ("20 m edge, both in band", ("W0RH", 14000000.0, t0), 14000500.0, True),
        ]
        for name, peer_spot, primary_f, want in peer_cases:
            with self.subTest(pass_="peer", case=name):
                primary = write_evidence_report(self.path("p.json"), [("W0RH", primary_f, t0)], 192000)
                # N0CALL keeps the report in band; a report with no in-band spot exits 2.
                peer = write_evidence_report(self.path("q.json"),
                                             [peer_spot, ("N0CALL", 14020000.0, t0)], 48000)
                r = self.score(primary=primary, peers=[(peer, PRIMARY_START, 48000.0)])
                self.assertEqual(r["tp"] + r["rbn_near"], [])
                self.assertEqual(len(r["corroborated_not_in_rbn"]), int(want))
                self.assertEqual(len(r["false_spots"]), int(not want))

        # (RBN freq kHz, RBN time, primary freq, RBN near?); primary at 12:30:00.
        rbn_cases = [
            ("exact +900 s +1000 Hz", "14042.0", "2026-12-17 12:45:00", f0, True),
            ("exact -900 s -1000 Hz", "14040.0", "2026-12-17 12:15:00", f0, True),
            ("half-kHz bins two apart", "14041.5", "2026-12-17 12:30:00", 14040500.0, True),
            ("901 s", "14041.0", "2026-12-17 12:45:01", f0, False),
            ("-901 s", "14041.0", "2026-12-17 12:14:59", f0, False),
            ("1001 Hz", "14042.001", "2026-12-17 12:30:00", f0, False),
            ("another band", "7041.0", "2026-12-17 12:30:00", f0, False),
        ]
        for name, freq, when, primary_f, want in rbn_cases:
            with self.subTest(pass_="rbn", case=name):
                primary = write_evidence_report(self.path("p.json"), [("KA3L", primary_f, t0)], 192000)
                rbn = write_evidence_rbn(self.path("near.csv"), [("DL1ABC", freq, "KA3L", when)])
                r = self.score(primary=primary, csv_path=rbn)
                self.assertEqual(r["tp"], [])
                self.assertEqual(len(r["rbn_near"]), int(want))
                self.assertEqual(len(r["false_spots"]), int(not want))
        rbn = write_evidence_rbn(self.path("call.csv"),
                                 [("DL1ABC", "14041.0", "KA3M", "2026-12-17 12:30:00")])
        primary = write_evidence_report(self.path("p.json"), [("KA3L", f0, t0)], 192000)
        self.assertEqual(self.calls(self.score(primary=primary, csv_path=rbn)["false_spots"]), ["KA3L"])

        # Strict tolerances do not move the evidence windows.
        r = self.score(peers=[(self.peer, PEER_START, 48000.0)], time_tol_s=10.0, freq_tol_hz=100.0)
        self.assertEqual(self.buckets(r), ([], ["K1ABC", "KA3L"], ["W0RH"], ["K9ZZZ"]))

    def test_false_spot_rate_counts_only_residual_spots(self):
        # K1ABC is also in a peer report and RBN-near: the strict match wins. W0RH is
        # heard twice by one peer and once by another: still one corroborated spot.
        peer_a = write_evidence_report(self.path("a.json"),
                                       [("W0RH", 14041000.0, 160), ("W0RH", 14041100.0, 170),
                                        ("K1ABC", 14020000.0, 0)], 48000)
        peer_b = write_evidence_report(self.path("b.json"), [("W0RH", 14041200.0, 100)], 24000)
        r = self.score(peers=[(peer_a, PEER_START, 48000.0), (peer_b, PEER_START, 24000.0)])
        self.assertEqual(self.buckets(r), (["K1ABC"], ["KA3L"], ["W0RH"], ["K9ZZZ"]))
        self.assertEqual(r["n_manta"], len(r["tp"]) + len(r["rbn_near"])
                         + len(r["corroborated_not_in_rbn"]) + len(r["false_spots"]))
        self.assertEqual(r["false_spot_rate"], 0.25)
        # Every primary occurrence counts once: two W0RH spots, both corroborated.
        twice = write_evidence_report(self.path("twice.json"),
                                      PRIMARY_SPOTS + [("W0RH", 14041250.0, 3570)], 192000)
        r = self.score(primary=twice, peers=[(self.peer, PEER_START, 48000.0)])
        self.assertEqual(self.calls(r["corroborated_not_in_rbn"]), ["W0RH", "W0RH"])
        self.assertEqual(r["false_spot_rate"], 1 / 5)
        # An empty primary report.
        empty = write_evidence_report(self.path("empty.json"), [], 192000)
        header_only = write_evidence_rbn(self.path("header.csv"), [])
        r = self.score(primary=empty, csv_path=header_only, peers=[(self.peer, PEER_START, 48000.0)])
        self.assertEqual((r["n_manta"], r["false_spot_rate"]), (0, 0.0))
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = scorer.main([empty, header_only, "--capture-start", PRIMARY_START,
                                "--sample-rate-hz", "192000", "--show-samples", "0"])
        self.assertEqual(code, 0)
        self.assertEqual(out.getvalue(), (
            "spotters: all\nmin_spotters: 1\npolicy: canonical\nmanta spots: 0\n"
            "RBN truth rows excluded (callsign shape manta's grammar can never accept): 0\n"
            "RBN truth unique call+kHz bins in window: 0\ntrue positives: 0\n"
            "  between RBN reports on its frequency: 0\n"
            "confirmed elsewhere: 0\n  RBN near: 0\n  corroborated, not in RBN: 0\n"
            "false positives: 0\nfalse-spot rate: 0.000%\nfalse negatives: 0\n"
            "precision: 0.000%\nrecall:    0.000%\n"))
        # With samples on, empty buckets keep their heading and print no rows.
        code, out, _ = self.run_main(empty, header_only, "--capture-start", PRIMARY_START,
                                     "--sample-rate-hz", "192000")
        self.assertEqual(code, 0)
        self.assertIn("\n--- sample corroborated, not in RBN (up to 10) ---\n\n", out)

    def test_rejects_self_corroboration(self):
        # The primary's own repeats are not evidence.
        repeats = write_evidence_report(self.path("repeats.json"),
                                        [("W0RH", 14041250.0, 3560), ("W0RH", 14041250.0, 3570)],
                                        192000)
        r = self.score(primary=repeats)
        self.assertEqual(self.calls(r["false_spots"]), ["W0RH", "W0RH"])
        link = self.path("alias.json")
        os.symlink(self.primary, link)
        hard = self.path("hard.json")
        os.link(self.primary, hard)
        for alias in (self.primary, link, hard):
            with self.subTest(alias=os.path.basename(alias)):
                code, out, err = self.run_main(*self.main_args(), "--also-heard-by", alias,
                                               PRIMARY_START, "192000")
                self.assertEqual((code, out), (2, ""))
                self.assertEqual(err.splitlines()[-1],
                                 "score-against-rbn.py: error: --also-heard-by must refer to a "
                                 "different receiver report: %s" % alias)
                with self.assertRaises(scorer.ReceiverReportError):
                    self.score(peers=[(alias, PRIMARY_START, 192000.0)])
        # The same peer twice is one receiver, not two.
        code, out, err = self.run_main(*self.main_args(), "--also-heard-by", self.peer, PEER_START,
                                       "48000", "--also-heard-by", self.peer, PEER_START, "48000")
        self.assertEqual((code, out), (2, ""))
        self.assertIn("--also-heard-by must refer to a different receiver report", err)

    def test_invalid_peer_input_exits_2(self):
        bad_json = self.path("bad.json")
        with open(bad_json, "w") as f:
            f.write("{not json")
        no_spots = self.path("nospots.json")
        with open(no_spots, "w") as f:
            json.dump({"events": []}, f)
        bad_freq = write_evidence_report(self.path("badfreq.json"), [("W0RH", "14041000", 1)], 48000)
        baseband = write_evidence_report(self.path("baseband.json"), [("W0RH", 700.0, 1)], 48000)
        missing = self.path("missing.json")
        cases = [
            ("missing fields", ["--also-heard-by", self.peer, PEER_START], "expected 3 arguments"),
            ("bad capture start", ["--also-heard-by", self.peer, "yesterday", "48000"],
             "CAPTURE_START must be ISO-8601"),
            ("zero rate", ["--also-heard-by", self.peer, PEER_START, "0"], "SAMPLE_RATE_HZ"),
            ("nan rate", ["--also-heard-by", self.peer, PEER_START, "nan"], "SAMPLE_RATE_HZ"),
            ("inf rate", ["--also-heard-by", self.peer, PEER_START, "inf"], "SAMPLE_RATE_HZ"),
            ("text rate", ["--also-heard-by", self.peer, PEER_START, "fast"], "SAMPLE_RATE_HZ"),
            ("missing file", ["--also-heard-by", missing, PEER_START, "48000"], missing),
            ("invalid JSON", ["--also-heard-by", bad_json, PEER_START, "48000"], bad_json),
            ("no spots", ["--also-heard-by", no_spots, PEER_START, "48000"], no_spots),
            ("bad frequency", ["--also-heard-by", bad_freq, PEER_START, "48000"], bad_freq),
            ("baseband frequencies", ["--also-heard-by", baseband, PEER_START, "48000"],
             "no spot has an amateur-band RF frequency"),
        ]
        for name, extra, needle in cases:
            with self.subTest(case=name):
                code, out, err = self.run_main(*self.main_args(), *extra)
                self.assertEqual((code, out), (2, ""))
                self.assertIn("score-against-rbn.py: error:", err)
                self.assertIn(needle, err)

    def test_strict_score_is_unchanged(self):
        peers = [(self.peer, PEER_START, 48000.0)]
        strict_keys = ("n_manta", "n_truth", "excluded", "tp", "fp", "fn_keys", "precision", "recall")
        for kw in ({}, {"freq_tol_hz": 500.0, "time_tol_s": 90.0},
                   {"freq_tol_hz": 1000.0, "time_tol_s": 900.0}, {"spotters": {"K5TR"}},
                   {"min_spotters": 2}):
            with self.subTest(**{k: str(v) for k, v in kw.items()}):
                base = self.score(**kw)
                with_peer = self.score(peers=peers, **kw)
                for key in strict_keys:
                    self.assertEqual(with_peer[key], base[key], key)
        r = self.score(peers=peers)
        self.assertEqual(self.calls(r["fp"]), ["KA3L", "K9ZZZ", "W0RH"])
        self.assertEqual((r["precision"], r["recall"]), (0.25, 0.5))
        self.assertEqual(r["fn_keys"], {("KA3L", 14030)})
        # Wider strict tolerances turn KA3L into a true positive; W0RH stays a strict miss.
        r = self.score(peers=peers, time_tol_s=900.0, freq_tol_hz=1000.0)
        self.assertEqual(self.buckets(r), (["K1ABC", "KA3L"], [], ["W0RH"], ["K9ZZZ"]))


# MAN-643: MAN-642's committed RBN days and the Rust benchmark's goldens for them.
# MAN-731: the ticket's sample hour (2026-12-20 20:00-21:00 UTC, 192 kS/s). W5ESE CQs on
# 7060.0 kHz all hour and RBN reports it every 10 minutes; manta spots it 30 s after the
# first report (a strict match) and twice between reports. K1ABC leaves 14025.0 kHz for
# 14040.0 kHz before manta's spot on 14025.0; N4RV is a strict match; K9ZZZ nobody heard.
BRACKET_START = "2026-12-20T20:00:00Z"


def _at(hms):
    """Seconds from BRACKET_START to 20:MM:SS given as "20:MM:SS"."""
    h, m, s = (int(x) for x in hms.split(":"))
    return (h - 20) * 3600 + m * 60 + s


def _d(hms):
    return "2026-12-20 " + hms


def _utc(hms):
    return scorer.parse_iso("2026-12-20T%sZ" % hms)


BRACKET_RBN = [
    ("K5TR", "7060.0", "W5ESE", _d("20:01:00")),
    ("K5TR", "14025.0", "K1ABC", _d("20:01:00")),
    ("N5RZ", "7060.1", "W5ESE", _d("20:11:00")),
    ("N5RZ", "14040.0", "K1ABC", _d("20:15:00")),
    ("K5TR", "7060.0", "W5ESE", _d("20:21:00")),
    ("K5TR", "7021.0", "N4RV", _d("20:30:00")),
]
BRACKET_SPOTS = [
    ("W5ESE", 7060000.0, _at("20:01:30")),
    ("W5ESE", 7060000.0, _at("20:06:00")),
    ("K1ABC", 14025000.0, _at("20:10:00")),
    ("W5ESE", 7060000.0, _at("20:16:00")),
    ("K9ZZZ", 7037000.0, _at("20:20:00")),
    ("N4RV", 7021000.0, _at("20:30:20")),
]
# A spot whose truth bin has no strict match but is bracketed (N0BIN), and a bin with one
# strict and two bracketed spots (W1MIX).
MIXED_RBN = BRACKET_RBN + [
    ("K5TR", "7030.0", "N0BIN", _d("20:02:00")),
    ("N5RZ", "7030.0", "N0BIN", _d("20:12:00")),
    ("K5TR", "7040.0", "W1MIX", _d("20:00:00")),
    ("N5RZ", "7040.0", "W1MIX", _d("20:10:00")),
    ("K5TR", "7040.0", "W1MIX", _d("20:20:00")),
]
MIXED_SPOTS = BRACKET_SPOTS + [
    ("N0BIN", 7030000.0, _at("20:07:00")),
    ("W1MIX", 7040000.0, _at("20:00:30")),
    ("W1MIX", 7040000.0, _at("20:05:00")),
    ("W1MIX", 7040000.0, _at("20:15:00")),
]

BRACKET_DESIGN_STDOUT = """spotters: all
min_spotters: 1
policy: canonical
manta spots: 6
RBN truth rows excluded (callsign shape manta's grammar can never accept): 0
RBN truth unique call+kHz bins in window: 4
true positives: 4
  between RBN reports on its frequency: 2
confirmed elsewhere: 1
  RBN near: 1
  corroborated, not in RBN: 0
false positives: 1
false-spot rate: 16.667%
false negatives: 2
precision: 66.667%
recall:    50.000%

--- sample true positives (up to 3) ---
  W5ESE          7060.00 kHz  2026-12-20T20:01:30+00:00  conf=0.80 type=cq
  W5ESE          7060.00 kHz  2026-12-20T20:06:00+00:00  conf=0.80 type=cq
  W5ESE          7060.00 kHz  2026-12-20T20:16:00+00:00  conf=0.80 type=cq

--- sample true positives between RBN reports (up to 3) ---
  W5ESE          7060.00 kHz  2026-12-20T20:06:00+00:00  conf=0.80 type=cq  RBN 20:01:00Z and 20:11:00Z
  W5ESE          7060.00 kHz  2026-12-20T20:16:00+00:00  conf=0.80 type=cq  RBN 20:11:00Z and 20:21:00Z

--- sample RBN near (up to 3) ---
  K1ABC         14025.00 kHz  2026-12-20T20:10:00+00:00  conf=0.80 type=cq

--- sample corroborated, not in RBN (up to 3) ---

--- sample false positives (no supporting observation; up to 3) ---
  K9ZZZ          7037.00 kHz  2026-12-20T20:20:00+00:00  conf=0.80 type=cq

"""
BRACKET_DESIGN_FALSE_NEGATIVES = {"  K1ABC        ~14025 kHz", "  K1ABC        ~14040 kHz"}


class BracketTests(unittest.TestCase):
    """MAN-731: a strict miss between two RBN reports of its call on its frequency is a
    true positive, unless RBN put the call on another frequency in between; recall stays
    strict."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="corpus-bracket-")
        self.addCleanup(shutil.rmtree, self.tmp)
        self.n = 0

    def write(self, rows, spots):
        self.n += 1
        report = write_evidence_report(os.path.join(self.tmp, "r%d.json" % self.n), spots, 192000)
        rbn = write_evidence_rbn(os.path.join(self.tmp, "r%d.csv" % self.n), rows)
        return report, rbn

    def grade(self, rows, spots, **kw):
        report, rbn = self.write(rows, spots)
        return scorer.score_report(report, rbn, scorer.parse_iso(BRACKET_START), 192000.0, **kw)

    def run_main(self, *args):
        out, err = io.StringIO(), io.StringIO()
        code = None
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = scorer.main(list(args))
            except SystemExit as e:
                code = e.code
        return code, out.getvalue(), err.getvalue()

    @staticmethod
    def calls(spots):
        return [s["callsign"] for s in spots]

    @staticmethod
    def ids(spots):
        return {(s["callsign"], s["freq_hz"], s["time"]) for s in spots}

    def test_spot_between_two_reports_on_its_frequency_is_a_true_positive(self):
        rows = [("K5TR", "7060.0", "W5ESE", _d("20:01:00")),
                ("N5RZ", "7060.1", "W5ESE", _d("20:11:00"))]
        spots = [("W5ESE", 7060000.0, _at("20:06:00"))]
        # No RBN row lands within 90 s of the spot: the strict pass misses it.
        strict = self.grade(rows, spots, bracket_s=0)
        self.assertEqual((self.calls(strict["fp"]), strict["precision"]), (["W5ESE"], 0.0))
        r = self.grade(rows, spots)
        self.assertEqual(self.calls(r["tp"]), ["W5ESE"])
        self.assertEqual(r["fp"], [])
        self.assertEqual(self.calls(r["bracketed"]), ["W5ESE"])
        self.assertEqual((r["bracketed"][0]["rbn_before"], r["bracketed"][0]["rbn_after"]),
                         (_utc("20:01:00"), _utc("20:11:00")))
        self.assertEqual(r["precision"], 1.0)

    def test_spot_on_a_frequency_the_station_left_stays_a_miss(self):
        spots = [("K1ABC", 14025000.0, _at("20:10:00"))]
        cases = [
            ("moved", [("K5TR", "14025.0", "K1ABC", _d("20:01:00")),
                       ("N5RZ", "14040.0", "K1ABC", _d("20:15:00"))], {}),
            ("moved and returned", [("K5TR", "14025.0", "K1ABC", _d("20:01:00")),
                                    ("N5RZ", "14040.0", "K1ABC", _d("20:05:00")),
                                    ("K5TR", "14025.0", "K1ABC", _d("20:12:00"))], {}),
            ("moved, seen only by another skimmer",
             [("K5TR", "14025.0", "K1ABC", _d("20:01:00")),
              ("N5RZ", "7070.0", "K1ABC", _d("20:05:00")),
              ("K5TR", "14025.0", "K1ABC", _d("20:12:00"))], {"spotters": {"K5TR"}}),
        ]
        for name, rows, kw in cases:
            with self.subTest(case=name):
                r = self.grade(rows, spots, **kw)
                self.assertEqual(self.calls(r["fp"]), ["K1ABC"])
                self.assertEqual((r["tp"], r["bracketed"]), ([], []))
                self.assertEqual(r["precision"], 0.0)
                # Without the report from the other frequency, the same endpoints bracket it.
                if len(rows) == 3:
                    kept = [rows[0], rows[2]]
                    self.assertEqual(self.calls(self.grade(kept, spots, **kw)["bracketed"]),
                                     ["K1ABC"])

    def test_recall_and_truth_bins_do_not_change(self):
        for kw in ({}, {"spotters": {"K5TR"}}, {"min_spotters": 2}):
            with self.subTest(**{k: str(v) for k, v in kw.items()}):
                strict = self.grade(MIXED_RBN, MIXED_SPOTS, bracket_s=0, **kw)
                new = self.grade(MIXED_RBN, MIXED_SPOTS, **kw)
                for key in ("n_truth", "fn_keys", "recall"):
                    self.assertEqual(new[key], strict[key], key)
        r = self.grade(MIXED_RBN, MIXED_SPOTS)
        self.assertEqual(self.calls(r["bracketed"]), ["W5ESE", "W5ESE", "N0BIN", "W1MIX", "W1MIX"])
        # N0BIN is credited for precision but its bin is still a false negative.
        self.assertIn(("N0BIN", 7030), r["fn_keys"])
        self.assertNotIn(("W1MIX", 7040), r["fn_keys"])

    def test_bracket_boundaries(self):
        spot = [("W5ESE", 7060000.0, _at("20:15:00"))]
        off_bin_spot = [("W5ESE", 7060400.0, _at("20:15:00"))]
        k5tr, n5rz = "K5TR", "N5RZ"
        cases = [
            ("endpoints exactly 900 s before and after",
             [(k5tr, "7060.0", "W5ESE", _d("20:00:00")), (k5tr, "7060.0", "W5ESE", _d("20:30:00"))],
             spot, {}, True),
            ("later endpoint 901 s after",
             [(k5tr, "7060.0", "W5ESE", _d("20:00:00")), (k5tr, "7060.0", "W5ESE", _d("20:30:01"))],
             spot, {}, False),
            ("endpoints 500 Hz from the spot on either side",
             [(k5tr, "7059.5", "W5ESE", _d("20:05:00")), (k5tr, "7060.5", "W5ESE", _d("20:25:00"))],
             spot, {}, True),
            ("an endpoint 501 Hz from the spot",
             [(k5tr, "7060.0", "W5ESE", _d("20:05:00")), (k5tr, "7060.501", "W5ESE", _d("20:25:00"))],
             spot, {}, False),
            ("off-frequency row at the same second as an endpoint",
             [(k5tr, "7060.0", "W5ESE", _d("20:05:00")), (k5tr, "7060.0", "W5ESE", _d("20:25:00")),
              (n5rz, "7070.0", "W5ESE", _d("20:25:00"))],
             spot, {}, False),
            ("off-frequency row 600 Hz away between the endpoints",
             [(k5tr, "7060.0", "W5ESE", _d("20:05:00")), (n5rz, "7060.6", "W5ESE", _d("20:10:00")),
              (k5tr, "7060.0", "W5ESE", _d("20:25:00"))],
             spot, {}, False),
            ("off-frequency row before the nearest earlier endpoint",
             [(k5tr, "7060.0", "W5ESE", _d("20:01:00")), (n5rz, "7070.0", "W5ESE", _d("20:03:00")),
              (k5tr, "7060.0", "W5ESE", _d("20:05:00")), (k5tr, "7060.0", "W5ESE", _d("20:25:00"))],
             spot, {}, True),
            ("only an earlier report",
             [(k5tr, "7060.0", "W5ESE", _d("20:05:00"))], spot, {}, False),
            ("CSV rows out of time order",
             [(k5tr, "7060.0", "W5ESE", _d("20:25:00")), (k5tr, "7060.0", "W5ESE", _d("20:05:00"))],
             spot, {}, True),
            ("an endpoint from another skimmer counts without --spotter",
             [(k5tr, "7060.0", "W5ESE", _d("20:05:00")), (n5rz, "7060.1", "W5ESE", _d("20:25:00"))],
             spot, {}, True),
            ("--spotter K5TR: an endpoint only N5RZ reported does not count",
             [(k5tr, "7060.0", "W5ESE", _d("20:05:00")), (n5rz, "7060.1", "W5ESE", _d("20:25:00"))],
             spot, {"spotters": {"K5TR"}}, False),
            ("--min-spotters 2: the later endpoint's bin has one spotter",
             [(k5tr, "7060.0", "W5ESE", _d("20:05:00")), (n5rz, "7060.0", "W5ESE", _d("20:06:00")),
              (k5tr, "7060.6", "W5ESE", _d("20:25:00"))],
             off_bin_spot, {"min_spotters": 2}, False),
            ("--min-spotters 2: both endpoints' bins have two spotters",
             [(k5tr, "7060.0", "W5ESE", _d("20:05:00")), (n5rz, "7060.0", "W5ESE", _d("20:06:00")),
              (k5tr, "7060.6", "W5ESE", _d("20:25:00")), (n5rz, "7060.6", "W5ESE", _d("20:26:00"))],
             off_bin_spot, {"min_spotters": 2}, True),
        ]
        for name, rows, spots, kw, expected in cases:
            with self.subTest(case=name):
                r = self.grade(rows, spots, **kw)
                # No case has an RBN row within 90 s of the spot.
                self.assertEqual(self.grade(rows, spots, bracket_s=0, **kw)["tp"], [])
                self.assertEqual(self.calls(r["bracketed"]), ["W5ESE"] if expected else [])
                self.assertEqual(self.calls(r["tp"]), ["W5ESE"] if expected else [])
                self.assertEqual(self.calls(r["fp"]), [] if expected else ["W5ESE"])

    def test_bracket_lands_between_strict_and_900_s_tolerance(self):
        strict = self.grade(MIXED_RBN, MIXED_SPOTS, bracket_s=0)
        new = self.grade(MIXED_RBN, MIXED_SPOTS)
        wide = self.grade(MIXED_RBN, MIXED_SPOTS, bracket_s=0, time_tol_s=900.0)
        self.assertLess(self.ids(strict["tp"]), self.ids(new["tp"]))
        self.assertLess(self.ids(new["tp"]), self.ids(wide["tp"]))
        self.assertLess(strict["precision"], new["precision"])
        self.assertLess(new["precision"], wide["precision"])
        # The plain 900 s tolerance credits K1ABC on the frequency it left; the bracket does not.
        self.assertIn(("K1ABC", 14025000.0, _utc("20:10:00")), self.ids(wide["tp"]))
        self.assertNotIn(("K1ABC", 14025000.0, _utc("20:10:00")), self.ids(new["tp"]))
        # At default settings every bracketed spot was RBN near before: the residual
        # false spots and their rate do not move.
        self.assertEqual(self.ids(new["false_spots"]), self.ids(strict["false_spots"]))
        self.assertEqual(new["false_spot_rate"], strict["false_spot_rate"])

    def test_report_order_and_bucket_invariants(self):
        for bracket_s in (scorer.BRACKET_S, 0):
            with self.subTest(bracket_s=bracket_s):
                r = self.grade(BRACKET_RBN, BRACKET_SPOTS, bracket_s=bracket_s)
                self.assertEqual(len(r["tp"]) + len(r["fp"]), r["n_manta"])
                self.assertEqual(r["n_manta"], len(r["tp"]) + len(r["rbn_near"])
                                 + len(r["corroborated_not_in_rbn"]) + len(r["false_spots"]))
        r = self.grade(BRACKET_RBN, BRACKET_SPOTS)
        self.assertEqual([(s["callsign"], s["time"]) for s in r["tp"]],
                         [("W5ESE", _utc("20:01:30")), ("W5ESE", _utc("20:06:00")),
                          ("W5ESE", _utc("20:16:00")), ("N4RV", _utc("20:30:20"))])
        # `tp` holds the report's own spot dicts; only `bracketed` carries the RBN times.
        self.assertFalse(any("rbn_before" in s for s in r["tp"]))
        self.assertEqual([(s["rbn_before"], s["rbn_after"]) for s in r["bracketed"]],
                         [(_utc("20:01:00"), _utc("20:11:00")), (_utc("20:11:00"), _utc("20:21:00"))])
        self.assertEqual((self.calls(r["rbn_near"]), self.calls(r["false_spots"])),
                         (["K1ABC"], ["K9ZZZ"]))

    def test_bracket_flag(self):
        report, rbn = self.write(BRACKET_RBN, BRACKET_SPOTS)
        args = [report, rbn, "--capture-start", BRACKET_START, "--sample-rate-hz", "192000",
                "--show-samples", "0"]
        code, out, _ = self.run_main(*args, "--bracket-s", "0")
        self.assertEqual(code, 0)
        lines = out.splitlines()
        self.assertEqual(lines[:4], ["spotters: all", "min_spotters: 1", "policy: canonical",
                                     "bracket_s: 0"])
        for line in ("true positives: 2", "  between RBN reports on its frequency: 0",
                     "precision: 33.333%", "recall:    50.000%"):
            self.assertIn(line, lines)
        code, out, _ = self.run_main(*args, "--bracket-s", "600")
        self.assertEqual((code, out.splitlines()[3]), (0, "bracket_s: 600"))
        for extra in ((), ("--bracket-s", "900")):
            with self.subTest(extra=extra):
                code, out, _ = self.run_main(*args, *extra)
                self.assertEqual(code, 0)
                self.assertNotIn("bracket_s:", out)
                self.assertIn("true positives: 4\n", out)
                self.assertIn("recall:    50.000%\n", out)
        for bad in ("nan", "inf", "-1"):
            with self.subTest(bad=bad):
                code, out, err = self.run_main(*args, "--bracket-s", bad)
                self.assertEqual((code, out), (2, ""))
                self.assertIn("--bracket-s must be finite and >= 0, got %r" % bad, err)
        code, out, err = self.run_main("--node-log", self.tmp, "--rbn", rbn, "--bracket-s", "900")
        self.assertEqual((code, out), (2, ""))
        self.assertIn("--bracket-s applies to decode-report scoring, not --node-log", err)
        self.assertEqual(scorer.BRACKET_S, 900.0)
        # bracket_s=0 is the strict grade `match()` alone gives.
        start = scorer.parse_iso(BRACKET_START)
        r = scorer.score_report(report, rbn, start, 192000.0, bracket_s=0)
        manta = scorer.load_manta_spots(report, start, 192000.0)
        truth, _ = scorer.load_rbn_truth(rbn, start)
        tp, fp, fn_keys = scorer.match(manta, scorer.dedup_truth(truth), 500.0, 90.0)
        self.assertEqual(r["bracketed"], [])
        self.assertEqual((r["tp"], r["fp"], r["fn_keys"]), (tp, fp, fn_keys))
        self.assertEqual(r["precision"], len(tp) / len(manta))

    def test_design_stdout(self):
        report, rbn = self.write(BRACKET_RBN, BRACKET_SPOTS)
        code, out, err = self.run_main(report, rbn, "--capture-start", BRACKET_START,
                                       "--sample-rate-hz", "192000", "--show-samples", "3")
        self.assertEqual((code, err), (0, ""))
        head, sep, tail = out.partition("--- sample false negatives (strict RBN reference; up to 3) ---\n")
        self.assertEqual(sep, "--- sample false negatives (strict RBN reference; up to 3) ---\n")
        self.assertEqual(head, BRACKET_DESIGN_STDOUT)
        # Set order: false-negative keys print in hash order.
        self.assertEqual(set(tail.splitlines()), BRACKET_DESIGN_FALSE_NEGATIVES)
        self.assertEqual(len(tail.splitlines()), 2)
        # --show-samples 0 prints exactly the counts block.
        code, out, _ = self.run_main(report, rbn, "--capture-start", BRACKET_START,
                                     "--sample-rate-hz", "192000", "--show-samples", "0")
        self.assertEqual(out, BRACKET_DESIGN_STDOUT.split("\n\n", 1)[0] + "\n")


BUSTS = os.path.join(ROOT, "crates", "manta-cli", "tests", "fixtures", "rbn_busts")
SYNTHETIC_DAY = os.path.join(BUSTS, "rbn-20261217.csv")
EXCERPT_DAY = os.path.join(BUSTS, "rbn-20261217-excerpt.csv")
HOUR_START = "2026-12-17T01:00:00Z"
# (call, RF Hz, seconds after 01:00:00Z, spotType, mode, policyLevel). PX2V is a strict
# true positive and a bust (rival PX2W, 6 nodes); W0EA and N4RLT match RBN and are not
# busts; K9ZZZ is a false spot nobody heard; PX2X (`de`), K1BCN (beacon) and PX2Y (RTTY)
# are false spots outside the bust population.
HOUR_SPOTS = [
    ("PX2V", 7050500.0, 2700, "cq", "CW", "canonical"),
    ("W0EA", 7026100.0, 60, "cq", "CW", "canonical"),
    ("K9ZZZ", 7060000.0, 1200, "cq", "CW", "canonical"),
    ("N4RLT", 7035000.0, 3590, "cq", "CW", "canonical"),
    ("PX2X", 7050500.0, 2690, "de", "CW", "canonical"),
    ("K1BCN", 28200000.0, 1800, "beacon", "CW", "canonical"),
    ("PX2Y", 7050400.0, 2680, "cq", "RTTY", "canonical"),
]
BUST_ARGS = ["hour-0100.json", "rbn-0100.csv", "--capture-start", HOUR_START,
             "--sample-rate-hz", "192000"]
BUST_DESIGN_COUNTS = """spotters: all
min_spotters: 1
policy: canonical
bust day: rbn-20261217.csv, 45 CW CQ and DX spots from 11 spotters, 2026-12-17 01:00:00Z to 02:01:20Z
manta spots: 7
RBN truth rows excluded (callsign shape manta's grammar can never accept): 0
RBN truth unique call+kHz bins in window: 16
true positives: 3
  between RBN reports on its frequency: 0
confirmed elsewhere: 0
  RBN near: 0
  corroborated, not in RBN: 0
false positives: 4
false-spot rate: 57.143%
RBN-consensus busts: 1 of 4 canonical CW CQ spots
bust rate: 25.000%
false negatives: 13
precision: 42.857%
recall:    18.750%
"""
BUST_LINES = ("bust day: ", "RBN-consensus busts: ", "bust rate: ")


def write_bust_report(path, spots, rate=192000):
    """`spots`: (call, RF Hz, seconds, spotType, mode, policyLevel); a None mode or
    policyLevel leaves the field out, as reports older than MAN-322/MAN-610 do."""
    out = []
    for call, freq, t, spot_type, mode, policy in spots:
        spot = {"dxCall": call, "frequency": freq, "snr": 10.0, "decodeConfidence": 0.8,
                "spotType": spot_type, "sampleTs": int(t * rate)}
        if mode is not None:
            spot["mode"] = mode
        if policy is not None:
            spot["policyLevel"] = policy
        out.append(spot)
    with open(path, "w") as f:
        json.dump({"events": [], "spots": out}, f)
    return path


class BustRateTests(unittest.TestCase):
    """MAN-643: --rbn-day adds the RBN-consensus bust rate of MAN-642's benchmark to
    the hourly grade, beside the unchanged matched and false counts."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="corpus-bust-rate-")
        self.addCleanup(shutil.rmtree, self.tmp)
        self.day = os.path.join(self.tmp, "rbn-20261217.csv")
        shutil.copyfile(SYNTHETIC_DAY, self.day)
        with open(SYNTHETIC_DAY) as f:
            lines = f.read().splitlines(keepends=True)
        self.assertEqual(lines[-1].strip(), "(48 rows)")
        self.hour_csv = os.path.join(self.tmp, "rbn-0100.csv")
        with open(self.hour_csv, "w") as f:
            f.writelines(lines[:-1])
        self.report = write_bust_report(self.path("hour-0100.json"), HOUR_SPOTS)

    def path(self, name):
        return os.path.join(self.tmp, name)

    def run_main(self, *args):
        out, err = io.StringIO(), io.StringIO()
        code = None
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = scorer.main(list(args))
            except SystemExit as e:
                code = e.code
        return code, out.getvalue(), err.getvalue()

    def in_tmp(self):
        cwd = os.getcwd()
        os.chdir(self.tmp)
        self.addCleanup(os.chdir, cwd)

    def bust(self, spots, start=HOUR_START, day=None):
        report = write_bust_report(self.path("r.json"), spots)
        return scorer.score_report(report, self.hour_csv, scorer.parse_iso(start), 192000.0,
                                   rbn_day=day or self.day)["bust"]

    @staticmethod
    def calls(spots):
        return [s["callsign"] for s in spots]

    def test_grade_prints_bust_rate_beside_matched_and_false(self):
        self.in_tmp()
        code, out, err = self.run_main(*BUST_ARGS, "--rbn-day", "rbn-20261217.csv",
                                       "--show-samples", "0")
        self.assertEqual((code, err), (0, ""))
        self.assertEqual(out, BUST_DESIGN_COUNTS)
        # Removing the three new lines gives the same run without --rbn-day.
        code, plain, _ = self.run_main(*BUST_ARGS, "--show-samples", "0")
        self.assertEqual(code, 0)
        self.assertEqual(plain, "".join(line for line in out.splitlines(keepends=True)
                                        if not line.startswith(BUST_LINES)))

        # With samples on, the bust sample follows the false-positive sample.
        code, out, _ = self.run_main(*BUST_ARGS, "--rbn-day", "rbn-20261217.csv")
        self.assertEqual(code, 0)
        section = ("\n--- sample RBN-consensus busts (up to 10) ---\n"
                   "  PX2V           7050.50 kHz  2026-12-17T01:45:00+00:00  conf=0.80 type=cq"
                   "  rival=PX2W nodes=6\n\n--- sample false negatives")
        self.assertIn(section, out)
        self.assertLess(out.index("--- sample false positives"), out.index(section))
        code, plain, _ = self.run_main(*BUST_ARGS)
        self.assertEqual(code, 0)
        self.assertNotIn("RBN-consensus", plain)

        # score_report carries the same numbers.
        r = scorer.score_report(self.report, self.hour_csv, scorer.parse_iso(HOUR_START),
                                192000.0, rbn_day=self.day)
        self.assertEqual((len(r["tp"]), len(r["false_spots"])), (3, 4))
        self.assertIn("PX2V", self.calls(r["tp"]))
        bust = r["bust"]
        self.assertEqual((bust["counted"], bust["rate"]), (4, 0.25))
        self.assertEqual([(b["callsign"], b["rival"], b["rival_nodes"]) for b in bust["busts"]],
                         [("PX2V", "PX2W", 6)])
        self.assertEqual((len(bust["day"]["spots"]), bust["day"]["spotters"]), (45, 11))

    def test_grade_reads_a_csv_that_keeps_rbns_row_count_trailer(self):
        # MAN-702: the positional CSV may keep RBN's `(48 rows)` last line.
        start = scorer.parse_iso(HOUR_START)
        self.assertEqual(scorer.load_rbn_truth(self.day, start),
                         scorer.load_rbn_truth(self.hour_csv, start))
        for extra in ([], ["--spotter", "N1AA"], ["--min-spotters", "2"]):
            with self.subTest(extra=extra):
                code, out, err = self.run_main(self.report, self.day, "--capture-start",
                                               HOUR_START, "--sample-rate-hz", "192000",
                                               "--show-samples", "0", *extra)
                self.assertEqual((code, err), (0, ""))
                _, plain, _ = self.run_main(*self.main_args(), "--show-samples", "0", *extra)
                self.assertEqual(out, plain)
        # The committed real-data excerpt keeps `(398234 rows)`.
        code, out, err = self.run_main(self.report, EXCERPT_DAY, "--capture-start", HOUR_START,
                                       "--sample-rate-hz", "192000", "--show-samples", "0")
        self.assertEqual((code, err), (0, ""))
        self.assertIn("precision: ", out)

    def test_port_matches_the_rust_benchmark_goldens(self):
        with open(os.path.join(BUSTS, "expected-synthetic.json")) as f:
            golden = json.load(f)
        day = scorer.load_rbn_day(SYNTHETIC_DAY)
        self.assertEqual((len(day["spots"]), day["spotters"], day["first"], day["last"]),
                         (golden["spots"], golden["spotters"], golden["from"], golden["to"]))
        self.assertEqual((scorer.BUST_FEW_NODES, scorer.BUST_MANY_NODES, scorer.BUST_WITHIN_HZ,
                          scorer.BUST_WITHIN_S),
                         (golden["fewNodes"], golden["manyNodes"], golden["withinHz"],
                          golden["withinS"]))
        spots = day["spots"]
        found = [{"time": spots[i]["time"], "spotter": spots[i]["spotter"],
                  "call": spots[i]["call"], "rival": rival, "rivalNodes": nodes,
                  "freqHz": spots[i]["freq_hz"]}
                 for i, rival, nodes in scorer.find_busts(spots)]
        self.assertEqual(found, [{k: b[k] for k in ("time", "spotter", "call", "rival",
                                                    "rivalNodes", "freqHz")}
                                 for b in golden["busts"]])
        self.assertEqual(len(found), golden["total"]["busts"])

        with open(os.path.join(BUSTS, "expected-excerpt.txt")) as f:
            text = f.read()
        spots_n = int(re.search(r"^rbn: (\d+) CW CQ and DX spots", text, re.M).group(1))
        nodes_n, total_spots, total_busts = map(int, re.search(
            r"^total\s+(\d+)\s+(\d+)\s+(\d+)\s", text, re.M).groups())
        day = scorer.load_rbn_day(EXCERPT_DAY)
        busts = scorer.find_busts(day["spots"])
        self.assertEqual((len(day["spots"]), day["spotters"], len(busts)),
                         (spots_n, nodes_n, total_busts))
        self.assertEqual((total_spots, nodes_n, total_busts), (253, 139, 4))
        self.assertEqual([day["spots"][i]["call"] for i, _, _ in busts],
                         ["BA8AT", "N4RLT", "W0EA", "W0AS"])

    def test_report_joins_the_jury_as_one_node(self):
        # The benchmark flags K5TR's W0EA (2 RBN nodes); the report makes W0EA 3 nodes.
        day = scorer.load_rbn_day(self.day)
        self.assertIn(("W0EA", "W0EAS", 6),
                      [(day["spots"][i]["call"], r, n) for i, r, n in scorer.find_busts(day["spots"])])
        bust = self.bust([("W0EA", 7026100.0, 60, "cq", "CW", "canonical")])
        self.assertEqual((bust["counted"], bust["busts"], bust["rate"]), (1, [], 0.0))

        # K1ABE beside K1ABC (5 RBN nodes) is not a bust alone ...
        k1abe = ("K1ABE", 7030000.0, 650, "cq", "CW", "canonical")
        bust = self.bust([k1abe])
        self.assertEqual((bust["counted"], bust["busts"]), (1, []))
        # ... and is one once the report also holds K1ABC 10 s earlier on 7030 kHz.
        k1abc = ("K1ABC", 7030000.0, 640, "cq", "CW", "canonical")
        bust = self.bust([k1abc, k1abe])
        self.assertEqual([(b["callsign"], b["rival"], b["rival_nodes"]) for b in bust["busts"]],
                         [("K1ABE", "K1ABC", 6)])
        self.assertEqual((bust["counted"], bust["rate"]), (2, 0.5))
        write_bust_report(self.path("k1.json"), [k1abc, k1abe])
        code, out, _ = self.run_main(self.path("k1.json"), self.hour_csv, "--capture-start",
                                     HOUR_START, "--sample-rate-hz", "192000",
                                     "--rbn-day", self.day)
        self.assertEqual(code, 0)
        self.assertIn("RBN-consensus busts: 1 of 2 canonical CW CQ spots\nbust rate: 50.000%\n",
                      out)
        self.assertIn("  K1ABE          7030.00 kHz  2026-12-17T01:10:50+00:00  conf=0.80 type=cq"
                      "  rival=K1ABC nodes=6\n", out)
        # The report's label is no callsign, so it cannot merge with an RBN spotter.
        self.assertFalse(scorer._is_plausible_callsign(scorer.normalize_spotter(scorer.REPORT_NODE)))
        self.assertNotIn(scorer.REPORT_NODE, {s["spotter"] for s in day["spots"]})

    def test_a_call_area_region_call_is_plausible(self):
        """MAN-824: the Python port accepts a call-area digit plus a US state,
        DC or Canadian province code, and keeps the hour's busts rejected."""
        self.assertTrue(scorer._is_plausible_callsign("W1AW/4FL"))
        self.assertTrue(scorer._is_plausible_callsign("W1AW/4TN"))
        self.assertFalse(scorer._is_plausible_callsign("W1AW/45"))
        self.assertFalse(scorer._is_plausible_callsign("W1AW/4F"))
        self.assertFalse(scorer._is_plausible_callsign("W1AW/I"))

    def test_only_canonical_cw_cq_spots_are_counted(self):
        day = scorer.load_rbn_day(self.day)
        px2v_counted = ("PX2V", 7050500.0, 2700, "cq", None, None)
        for name, spot in (("de", ("PX2X", 7050500.0, 2690, "de", "CW", "canonical")),
                           ("RTTY", ("PX2Y", 7050400.0, 2680, "cq", "RTTY", "canonical")),
                           ("permissive", ("PX2V", 7050500.0, 2700, "cq", "CW", "permissive")),
                           ("beacon", ("K1BCN", 28200000.0, 1800, "beacon", "CW", "canonical"))):
            with self.subTest(case=name):
                # It would be a bust if it were counted (the beacon is heard by too many).
                jury = day["spots"] + [{"spotter": scorer.REPORT_NODE, "call": spot[0],
                                        "freq_hz": int(spot[1]), "time": 1797469200 + spot[2]}]
                would = scorer.find_busts(jury, [len(jury) - 1])
                self.assertEqual(len(would), 0 if name == "beacon" else 1)
                bust = self.bust([spot])
                self.assertEqual((bust["counted"], bust["busts"]), (0, []))
                bust = self.bust([spot, px2v_counted])
                self.assertEqual(bust["counted"], 1)
                self.assertEqual(self.calls(bust["busts"]), ["PX2V"])
                self.assertIsNone(bust["busts"][0]["mode"])
        # No mode is CW, no policyLevel is canonical; lower-case cw is CW.
        for mode, policy in ((None, None), ("CW", None), (None, "canonical"), ("cw", "canonical")):
            with self.subTest(mode=mode, policy=policy):
                bust = self.bust([("PX2V", 7050500.0, 2700, "cq", mode, policy)])
                self.assertEqual((bust["counted"], self.calls(bust["busts"])), (1, ["PX2V"]))

    def test_no_counted_spot_is_n_a(self):
        for name, spots in (("empty", []),
                            ("uncounted", [s for s in HOUR_SPOTS if s[0] in ("PX2X", "K1BCN", "PX2Y")])):
            with self.subTest(report=name):
                bust = self.bust(spots)
                self.assertEqual((bust["counted"], bust["busts"], bust["rate"]), (0, [], None))
                write_bust_report(self.path("none.json"), spots)
                code, out, _ = self.run_main(self.path("none.json"), self.hour_csv,
                                             "--capture-start", HOUR_START, "--sample-rate-hz",
                                             "192000", "--rbn-day", self.day, "--show-samples", "0")
                self.assertEqual(code, 0)
                self.assertIn("RBN-consensus busts: 0 of 0 canonical CW CQ spots\n"
                              "bust rate: n/a\n", out)

    def test_bad_rbn_day_input_exits_2(self):
        with open(SYNTHETIC_DAY) as f:
            lines = f.read().splitlines(keepends=True)

        def write(name, body):
            with open(self.path(name), "w") as f:
                f.write(body)
            return self.path(name)

        header = lines[0]
        no_cols = write("nocols.csv", header.replace(",mode", "").replace(",tx_mode", "")
                        + "".join(lines[1:3]))
        bad_freq_lines = list(lines)
        bad_freq_lines[6] = bad_freq_lines[6].replace(",7026,", ",x,")
        bad_freq = write("badfreq.csv", "".join(bad_freq_lines))
        bad_date = write("baddate.csv", header + lines[1].replace("2026-12-17 01:00:00", "noon"))
        # A bad field in a row that is not counted is not an error.
        uncounted_bad = write("uncountedbad.csv", "".join(lines[:2]) + lines[46].replace(
            ",14100,", ",x,") + lines[-1])
        no_rows = write("norows.csv", header + "".join(lines[46:]))
        header_only = write("header.csv", header)
        empty = write("empty.csv", "\n\n")
        missing = self.path("nope.csv")
        cases = [
            ("zip", self.path("day.zip"), "unzip RBN's daily archive first and pass its .csv"),
            ("missing file", missing, "cannot read: No such file or directory"),
            ("missing columns", no_cols, "lacks column(s) mode, tx_mode"),
            ("bad freq", bad_freq, "line 7: bad freq 'x'"),
            ("bad date", bad_date, "line 2: bad date 'noon'"),
            ("no CW CQ or DX rows", no_rows, "holds no CW CQ or DX rows"),
            ("header only", header_only, "holds no CW CQ or DX rows"),
            ("empty", empty, "empty RBN CSV (no header row)"),
        ]
        for name, path, reason in cases:
            with self.subTest(case=name):
                with self.assertRaises(scorer.RbnDayError) as ctx:
                    scorer.load_rbn_day(path)
                self.assertEqual((ctx.exception.path, ctx.exception.reason), (path, reason))
                code, out, err = self.run_main(*self.main_args(), "--rbn-day", path)
                self.assertEqual((code, out), (2, ""))
                self.assertEqual(err.splitlines()[-1],
                                 "score-against-rbn.py: error: --rbn-day %s: %s" % (path, reason))
        # RBN's `(N rows)` trailer is skipped, and so is a bad field in an uncounted row.
        self.assertEqual(len(scorer.load_rbn_day(self.day)["spots"]), 45)
        self.assertEqual(len(scorer.load_rbn_day(uncounted_bad)["spots"]), 1)

        # A counted spot on another UTC date: 23:59:00 + 65 s is 2026-12-18.
        write_bust_report(self.path("late.json"), [("K9ZZZ", 7060000.0, 65, "cq", "CW", None)])
        code, out, err = self.run_main(self.path("late.json"), self.hour_csv, "--capture-start",
                                       "2026-12-17T23:59:00Z", "--sample-rate-hz", "192000",
                                       "--rbn-day", self.day)
        self.assertEqual((code, out), (2, ""))
        self.assertEqual(err.splitlines()[-1],
                         "score-against-rbn.py: error: --rbn-day %s: a counted spot at "
                         "2026-12-18T00:00:05+00:00 is not on 2026-12-17, the day this file holds"
                         % self.day)
        # An uncounted spot on another date is not graded, so it is not an error.
        write_bust_report(self.path("late-de.json"), [("K9ZZZ", 7060000.0, 65, "de", "CW", None)])
        code, out, _ = self.run_main(self.path("late-de.json"), self.hour_csv, "--capture-start",
                                     "2026-12-17T23:59:00Z", "--sample-rate-hz", "192000",
                                     "--rbn-day", self.day, "--show-samples", "0")
        self.assertEqual(code, 0)
        self.assertIn("bust rate: n/a\n", out)

    def main_args(self):
        return [self.report, self.hour_csv, "--capture-start", HOUR_START,
                "--sample-rate-hz", "192000"]


class ManifestTests(unittest.TestCase):
    def setUp(self):
        self.manifest = corpus.load_manifest()
        self.by_file = {r["file"]: r for r in self.manifest["recordings"]}

    def test_every_entry_has_the_required_shape(self):
        self.assertTrue(self.manifest["recordings"])
        for rec in self.manifest["recordings"]:
            with self.subTest(file=rec.get("file")):
                self.assertIsInstance(rec["file"], str)
                self.assertIn(rec["kind"], {"iq", "audio"})
                self.assertIsInstance(rec["sample_rate_hz"], int)
                self.assertGreater(rec["sample_rate_hz"], 0)
                self.assertIn("sha256", rec)
                if rec["sha256"] is not None:
                    self.assertRegex(rec["sha256"], r"^[0-9a-f]{64}$")
                if rec["kind"] == "iq":
                    self.assertIn(rec["bits_per_sample"], {16, 24, 32})
                # RBN truth is third-party data, rebuilt locally and ignored by git
                # (MAN-249), so only its path is checked; transcripts are tracked.
                if (rec.get("truth") or {}).get("kind") == "rbn":
                    self.assertRegex(rec["truth"]["path"], r"^ground-truth/[^/]+\.rbn\.csv$")
                elif rec.get("truth"):
                    self.assertTrue(os.path.isfile(os.path.join(CORPUS, rec["truth"]["path"])),
                                    rec["truth"]["path"])

    def test_b2_is_pinned_with_rbn_truth_and_floors(self):
        b2 = self.by_file["B2_20251129_000000_7080kHz.source.wav"]
        self.assertEqual(b2["sha256"], B2_PIN)
        self.assertEqual((b2["kind"], b2["sample_rate_hz"], b2["bits_per_sample"]), ("iq", 192000, 24))
        self.assertEqual(b2["center_freq_hz"], 7080000)
        self.assertEqual(b2["capture_start"], "2025-11-29T00:00:00Z")
        self.assertEqual(b2["truth"]["kind"], "rbn")
        self.assertEqual(b2["truth"]["spotter"], "K5TR")
        self.assertEqual(b2["truth"]["path"], "ground-truth/B2_20251129_000000_7080kHz.rbn.csv")
        self.assertEqual(b2["floors"], {"min_spots": 50, "min_precision": 0.20, "min_recall": 0.02})

    def test_wpx_and_vp8geo_are_unpinned(self):
        self.assertIsNone(self.by_file["wpx_cw_iq_96khz.wav"]["sha256"])
        self.assertEqual(self.by_file["wpx_cw_iq_96khz.wav"]["floors"], {"min_spots": 10})
        self.assertIsNone(self.by_file["vp8geo_cw_48khz.wav"]["sha256"])
        self.assertEqual(self.by_file["vp8geo_cw_48khz.wav"]["kind"], "audio")

    def test_a_malformed_entry_is_refused(self):
        tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, tmp)
        path = os.path.join(tmp, "m.json")
        for bad in ({"file": "x.wav", "kind": "mp3", "sha256": None, "sample_rate_hz": 1},
                    {"file": "x.wav", "kind": "iq", "sha256": "ABC", "sample_rate_hz": 1},
                    {"file": "x.wav", "kind": "iq", "sha256": None, "sample_rate_hz": 0},
                    {"file": "../x.wav", "kind": "iq", "sha256": None, "sample_rate_hz": 1},
                    {"file": "..", "kind": "iq", "sha256": None, "sample_rate_hz": 1},
                    {"file": "x.wav", "kind": "iq", "sha256": None, "sample_rate_hz": 1,
                     "truth": "ground-truth/x.csv"},
                    "x.wav"):
            with self.subTest(bad=bad):
                with open(path, "w") as f:
                    json.dump({"schema": 1, "recordings": [bad]}, f)
                with self.assertRaises(corpus.ManifestError):
                    corpus.load_manifest(path)


class ScriptTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="corpus-test-")
        self.addCleanup(shutil.rmtree, self.tmp)
        self.empty_path = os.path.join(self.tmp, "empty-path")
        os.mkdir(self.empty_path)

    def write_manifest(self, recordings, name="manifest.json"):
        path = os.path.join(self.tmp, name)
        with open(path, "w") as f:
            json.dump({"schema": 1, "recordings": recordings}, f)
        return path

    def run_script(self, args, env=None, script=SCRIPT):
        base = {k: v for k, v in os.environ.items()
                if k not in ("MANTA_BIN", "MANTA_CORPUS_BASE_URL", "GITHUB_STEP_SUMMARY")}
        base["PATH"] = self.empty_path
        base.update(env or {})
        return subprocess.run([sys.executable, script] + args, env=base,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)


class FetchTests(ScriptTest):
    CONTENT = b"RIFF fake corpus bytes" * 1000

    def setUp(self):
        super().setUp()
        self.src = os.path.join(self.tmp, "host")
        os.mkdir(self.src)
        for name in ("a.wav", "b.wav"):
            with open(os.path.join(self.src, name), "wb") as f:
                f.write(self.CONTENT)
        self.base_url = pathlib.Path(self.src).as_uri()
        self.dest = os.path.join(self.tmp, "dest")
        self.pin = hashlib.sha256(self.CONTENT).hexdigest()

    def manifest(self, pin=None):
        return self.write_manifest([
            {"file": "a.wav", "kind": "iq", "sha256": pin or self.pin, "sample_rate_hz": 96000,
             "bits_per_sample": 24},
            {"file": "b.wav", "kind": "iq", "sha256": None, "sample_rate_hz": 96000,
             "bits_per_sample": 24},
        ])

    def fetch(self, manifest, *extra, env=None):
        return self.run_script(["--manifest", manifest, "fetch", "--dest", self.dest] + list(extra), env=env)

    def test_downloads_and_verifies_a_pinned_entry(self):
        out = self.fetch(self.manifest(), "--base-url", self.base_url)
        self.assertEqual(out.returncode, 0, out.stderr)
        with open(os.path.join(self.dest, "a.wav"), "rb") as f:
            self.assertEqual(f.read(), self.CONTENT)
        self.assertFalse(os.path.exists(os.path.join(self.dest, "a.wav.part")))
        self.assertIn("a.wav: fetched %d bytes, SHA-256 verified" % len(self.CONTENT), out.stdout)

    def test_base_url_from_the_environment(self):
        out = self.fetch(self.manifest(), env={"MANTA_CORPUS_BASE_URL": self.base_url})
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertTrue(os.path.isfile(os.path.join(self.dest, "a.wav")))

    def test_skips_an_already_verified_file(self):
        manifest = self.manifest()
        self.assertEqual(self.fetch(manifest, "--base-url", self.base_url).returncode, 0)
        target = os.path.join(self.dest, "a.wav")
        os.utime(target, ns=(1_000_000_000, 1_000_000_000))
        os.remove(os.path.join(self.src, "a.wav"))  # a re-download would now fail
        out = self.fetch(manifest, "--base-url", self.base_url)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(os.stat(target).st_mtime_ns, 1_000_000_000)
        self.assertIn("a.wav: already present, SHA-256 verified; skipped", out.stdout)

    def test_hash_mismatch_deletes_the_download_and_exits_1(self):
        wrong = hashlib.sha256(b"something else").hexdigest()
        out = self.fetch(self.manifest(pin=wrong), "--base-url", self.base_url)
        self.assertEqual(out.returncode, 1)
        self.assertIn("expected %s" % wrong, out.stderr)
        self.assertIn("got %s" % self.pin, out.stderr)
        self.assertFalse(os.path.exists(os.path.join(self.dest, "a.wav")))
        self.assertFalse(os.path.exists(os.path.join(self.dest, "a.wav.part")))

    def test_missing_file_exits_1(self):
        os.remove(os.path.join(self.src, "a.wav"))
        out = self.fetch(self.manifest(), "--base-url", self.base_url)
        self.assertEqual(out.returncode, 1)
        self.assertIn("cannot fetch", out.stderr)
        self.assertEqual(os.listdir(self.dest), [])

    def test_a_connection_dropped_mid_body_deletes_the_download(self):
        class Dropped(io.BytesIO):
            def read(self, n=-1):
                if self.tell():
                    raise http.client.IncompleteRead(b"", 100)
                return super().read(n)

        os.mkdir(self.dest)
        rec = {"file": "a.wav", "sha256": self.pin}
        err = io.StringIO()
        with mock.patch.object(corpus.urllib.request, "urlopen",
                               lambda url, timeout: Dropped(b"x" * 10)), contextlib.redirect_stderr(err):
            self.assertFalse(corpus.fetch_one(rec, "https://example.invalid/corpus", self.dest))
        self.assertIn("a.wav: cannot fetch https://example.invalid/corpus/a.wav", err.getvalue())
        self.assertEqual(os.listdir(self.dest), [])

    def test_never_fetches_unpinned_entries(self):
        out = self.fetch(self.manifest(), "--base-url", self.base_url)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("b.wav: not pinned in manifest.json; skipped", out.stdout)
        self.assertFalse(os.path.exists(os.path.join(self.dest, "b.wav")))

    def test_only_limits_the_fetch(self):
        out = self.fetch(self.manifest(), "--base-url", self.base_url, "--only", "b.wav")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertFalse(os.path.exists(os.path.join(self.dest, "a.wav")))
        out = self.fetch(self.manifest(), "--base-url", self.base_url, "--only", "zzz.wav")
        self.assertEqual(out.returncode, 2)

    def test_no_base_url_exits_2(self):
        out = self.fetch(self.manifest())
        self.assertEqual(out.returncode, 2)
        self.assertIn("MANTA_CORPUS_BASE_URL", out.stderr)
        self.assertFalse(os.path.exists(os.path.join(self.dest, "a.wav")))


class ScoreTests(ScriptTest):
    def setUp(self):
        super().setUp()
        self.log = os.path.join(self.tmp, "argv.log")
        self.dir = os.path.join(self.tmp, "corpus")
        os.mkdir(self.dir)
        self.truth = os.path.join(self.tmp, "truth.csv")
        write_rbn_csv(self.truth)
        self.report = os.path.join(self.tmp, "canned-report.json")
        with open(self.report, "w") as f:
            json.dump(decode_report(), f)
        self.run_jsonl = os.path.join(self.tmp, "canned-run.jsonl")
        shutil.copy(os.path.join(TRANSCRIPT_FIXTURES, "run.jsonl"), self.run_jsonl)
        shutil.copy(os.path.join(TRANSCRIPT_FIXTURES, "transcript.csv"),
                    os.path.join(self.tmp, "vp.transcript.csv"))
        self.json_out = os.path.join(self.tmp, "results.json")

    def iq_entry(self, **over):
        rec = {"file": "iq.wav", "kind": "iq", "sha256": None, "sample_rate_hz": 192000,
               "bits_per_sample": 24, "center_freq_hz": 7080000,
               "capture_start": "2025-11-29T00:00:00Z",
               "truth": {"kind": "rbn", "path": "truth.csv", "spotter": "K5TR"},
               "floors": {"min_spots": 2, "min_precision": 0.20, "min_recall": 0.02}}
        rec.update(over)
        return rec

    def audio_entry(self, **over):
        rec = {"file": "vp.wav", "kind": "audio", "sha256": None, "sample_rate_hz": 48000,
               "truth": {"kind": "transcript", "path": "vp.transcript.csv"},
               "floors": {"min_precision": 0.5}}
        rec.update(over)
        return rec

    def present(self, *names):
        for name in names:
            with open(os.path.join(self.dir, name), "wb") as f:
                f.write(b"RIFF")

    def stub(self, status=0):
        where = os.path.join(self.tmp, "bin", "manta")
        os.makedirs(os.path.dirname(where), exist_ok=True)
        with open(where, "w") as f:
            f.write(STUB.format(python=sys.executable, log=self.log, status=status,
                                canned={"decode": self.report, "run": self.run_jsonl}))
        os.chmod(where, 0o755)
        return where

    def score(self, recordings, status=0, env=None):
        manifest = self.write_manifest(recordings)
        return self.run_script(["--manifest", manifest, "score", "--corpus-dir", self.dir,
                                "--json-out", self.json_out, "--manta", self.stub(status)], env=env)

    def calls(self):
        if not os.path.exists(self.log):
            return []
        with open(self.log) as f:
            return [json.loads(line) for line in f]

    def results(self):
        with open(self.json_out) as f:
            return json.load(f)

    def test_iq_entry_scores_all_rbn_and_spotter_only(self):
        self.present("iq.wav")
        out = self.score([self.iq_entry()])
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        res = self.results()
        self.assertTrue(res["passed"])
        (r,) = res["results"]
        self.assertEqual((r["exit_code"], r["spots"], r["missed_floors"]), (0, 2, []))
        all_rbn, only = r["score"]["rbn_all"], r["score"]["rbn_spotter"]
        self.assertEqual(all_rbn["precision"], 0.5)
        self.assertAlmostEqual(all_rbn["recall"], 1 / 3)
        self.assertEqual(only["spotter"], "K5TR")
        self.assertEqual((only["precision"], only["recall"]), (0.5, 0.5))
        self.assertIn("| iq.wav | 0 |", out.stdout)
        self.assertIn("K5TR only: P 50.0%, R 50.0%", out.stdout)

    def test_missed_floor_exits_1_and_names_it(self):
        self.present("iq.wav")
        out = self.score([self.iq_entry(floors={"min_spots": 5, "min_recall": 0.5})])
        self.assertEqual(out.returncode, 1)
        self.assertIn("min_spots 5: measured 2", out.stdout)
        self.assertIn("min_recall 0.5: measured 0.3333", out.stderr)
        self.assertFalse(self.results()["passed"])

    def test_invalid_floor_values_are_refused_before_decode(self):
        self.present("iq.wav")
        for key in ("min_spots", "min_precision", "min_recall"):
            invalid = [-1, "0.5", None, True, False, [], {},
                       float("nan"), float("inf"), float("-inf")]
            invalid += [0.5, 1.0] if key == "min_spots" else [1.01, 10 ** 400]
            for value in invalid:
                with self.subTest(key=key, value=value):
                    out = self.score([self.iq_entry(floors={key: value})])
                    self.assertEqual(out.returncode, 2, out.stdout + out.stderr)
                    self.assertIn(key, out.stderr)
                    self.assertNotIn("Traceback", out.stderr)
                    self.assertEqual(self.calls(), [])
        for floors in ([], ["min_spots"], "min_spots", False, 0):
            with self.subTest(floors=floors):
                out = self.score([self.iq_entry(floors=floors)])
                self.assertEqual(out.returncode, 2, out.stdout + out.stderr)
                self.assertIn("floors must be an object", out.stderr)
                self.assertEqual(self.calls(), [])

    def test_valid_floor_boundaries_are_accepted(self):
        for floors in ({}, {"min_spots": 0, "min_precision": 0, "min_recall": 0.0},
                       {"min_spots": 10 ** 400, "min_precision": 1.0, "min_recall": 1}):
            with self.subTest(floors=floors):
                path = self.write_manifest([self.iq_entry(floors=floors)])
                self.assertEqual(corpus.load_manifest(path)["recordings"][0]["floors"], floors)

    def test_failed_decode_fails_the_entry(self):
        self.present("iq.wav")
        out = self.score([self.iq_entry(floors={})], status=3)
        self.assertEqual(out.returncode, 1)
        (r,) = self.results()["results"]
        self.assertEqual(r["exit_code"], 3)
        self.assertIn("decode exited 3", r["errors"])
        self.assertIn("decode exited 3", out.stderr)

    def test_no_manifest_recording_present_exits_2(self):
        self.present("unrelated.wav")
        out = self.score([self.iq_entry()])
        self.assertEqual(out.returncode, 2)
        self.assertIn("holds none of the manifest's recordings", out.stderr)
        self.assertEqual(self.calls(), [])

    def test_no_binary_exits_2(self):
        # A copy of the scripts outside the repo, so target/{release,debug}/manta is not found.
        scripts = os.path.join(self.tmp, "repo", "scripts")
        os.makedirs(scripts)
        for name in ("corpus.py", "score-against-rbn.py", "score-transcript.py"):
            shutil.copy(os.path.join(ROOT, "scripts", name), scripts)
        self.present("iq.wav")
        manifest = self.write_manifest([self.iq_entry()])
        out = self.run_script(["--manifest", manifest, "score", "--corpus-dir", self.dir],
                              script=os.path.join(scripts, "corpus.py"))
        self.assertEqual(out.returncode, 2)
        self.assertIn("no manta binary found", out.stderr)

    def test_center_freq_passed_only_when_the_manifest_has_one(self):
        self.present("iq.wav", "plain.wav")
        out = self.score([self.iq_entry(floors={}),
                          self.iq_entry(file="plain.wav", center_freq_hz=None, truth=None, floors={})])
        self.assertEqual(out.returncode, 0, out.stderr)
        calls = self.calls()
        self.assertEqual(calls[0], ["decode", os.path.join(self.dir, "iq.wav"), "--json",
                                    "--center-freq-hz", "7080000"])
        self.assertEqual(calls[1], ["decode", os.path.join(self.dir, "plain.wav"), "--json"])

    def test_absent_entries_are_skipped(self):
        self.present("iq.wav")
        out = self.score([self.iq_entry(), self.iq_entry(file="gone.wav")])
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(len(self.calls()), 1)
        self.assertEqual(self.results()["absent"], ["gone.wav"])

    def test_markdown_summary_goes_to_github_step_summary(self):
        self.present("iq.wav")
        summary = os.path.join(self.tmp, "summary.md")
        with open(summary, "w") as f:
            f.write("earlier step\n")
        out = self.score([self.iq_entry()], env={"GITHUB_STEP_SUMMARY": summary})
        self.assertEqual(out.returncode, 0, out.stderr)
        with open(summary) as f:
            text = f.read()
        self.assertTrue(text.startswith("earlier step\n"))
        self.assertIn("| recording |", text)
        self.assertIn("| iq.wav |", text)

    def test_audio_entry_with_transcript_truth(self):
        self.present("vp.wav")
        out = self.score([self.audio_entry()])
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        self.assertEqual(self.calls(), [["run", "--source", os.path.join(self.dir, "vp.wav"), "--json"]])
        (r,) = self.results()["results"]
        t = r["score"]["transcript"]
        self.assertEqual(r["spots"], 1)
        self.assertEqual((t["spot_precision"], t["call_recall"]), (1.0, 0.5))
        self.assertAlmostEqual(t["word_recall"], 6 / 7)
        self.assertIn("word recall 85.7%", out.stdout)

    def test_transcript_min_precision_applies_to_spot_precision(self):
        # Move the one spot 60 s past its row: spot precision drops to 0.
        with open(self.run_jsonl) as f:
            text = f.read()
        moved = text.replace('"sampleTs":700800,"rst":null,"qrlQuery":false}}',
                             '"sampleTs":3600000,"rst":null,"qrlQuery":false}}')
        self.assertNotEqual(moved, text)
        with open(self.run_jsonl, "w") as f:
            f.write(moved)
        self.present("vp.wav")
        out = self.score([self.audio_entry()])
        self.assertEqual(out.returncode, 1)
        self.assertIn("min_precision 0.5: measured 0.0000", out.stdout)


class WorkflowTests(unittest.TestCase):
    def setUp(self):
        self.text = wf.read("corpus.yml")
        self.job = wf.job_block(self.text, "corpus")
        self.steps = wf.steps(self.job)

    def test_nightly_and_manual_triggers(self):
        self.assertRegex(self.text, re.compile(r"^on:\n  schedule:\n    - cron: '[0-9*/ ,-]+'$", re.M))
        self.assertRegex(self.text, re.compile(r"^  workflow_dispatch:", re.M))

    def test_job_waits_for_the_base_url_variable(self):
        self.assertTrue(self.job, "corpus.yml has no job named corpus")
        self.assertEqual(wf.field(self.job, "if"), "vars.MANTA_CORPUS_BASE_URL != ''")

    def test_read_only_token_timeout_and_no_persisted_credentials(self):
        self.assertRegex(self.text, re.compile(r"^permissions:\n  contents: read$", re.M))
        self.assertIsNotNone(wf.field(self.job, "timeout-minutes"))
        checkout = [s for s in self.steps if (wf.field(s, "uses") or "").startswith("actions/checkout@")]
        self.assertEqual(len(checkout), 1)
        self.assertEqual(wf.field(wf.sub(checkout[0], "with"), "persist-credentials"), "false")

    def test_fetches_tests_and_scores(self):
        runs = [(wf.run_body(s) or "").strip() for s in self.steps]
        self.assertTrue(any(r.startswith("python3 scripts/corpus.py fetch ") for r in runs), runs)
        self.assertTrue(any(r.startswith("python3 scripts/corpus.py score ") for r in runs), runs)
        self.assertTrue(any("--test real_audio_corpus" in r for r in runs), runs)
        upload = [s for s in self.steps if (wf.field(s, "uses") or "").startswith("actions/upload-artifact@")]
        self.assertEqual(len(upload), 1)
        self.assertEqual(wf.field(upload[0], "if"), "always()")

    def test_url_reaches_run_only_through_env(self):
        self.assertEqual(wf.field(wf.sub(self.job, "env"), "MANTA_CORPUS_BASE_URL"),
                         "${{ vars.MANTA_CORPUS_BASE_URL }}")
        for step in self.steps:
            body = wf.run_body(step)
            if body is not None:
                with self.subTest(run=body.strip()):
                    self.assertNotIn("${{", body)

    def test_actions_are_pinned_to_a_sha(self):
        for step in self.steps:
            uses = wf.field(step, "uses")
            if uses is not None:
                with self.subTest(uses=uses):
                    self.assertRegex(uses, r"^[^@\s]+@[0-9a-f]{40}( # \S.*)?$")

    def test_cited_decision_record_exists(self):
        refs = set(re.findall(r"docs/DECISIONS/[0-9]{4}-[0-9]{2}-[0-9]{2}-man119-[A-Za-z0-9._-]*?\.md", self.text))
        self.assertEqual(refs, {"docs/DECISIONS/2026-10-14-man119-streaming-wav-and-real-audio-corpus.md"})
        for ref in refs:
            self.assertTrue(os.path.isfile(os.path.join(ROOT, ref)), f"corpus.yml names missing {ref}")

    def test_ci_full_runs_both_unittest_modules(self):
        test_job = wf.job_block(wf.read("ci-full.yml"), "windows-support")
        for module in ("scripts.tests.test_corpus", "scripts.tests.test_score_transcript"):
            wanted = "python3 -m unittest %s -v" % module
            with self.subTest(module=module):
                matches = [s for s in wf.steps(test_job) if wf.field(s, "run") == wanted]
                self.assertEqual(len(matches), 1, f"job test has no step running {wanted!r}")
                self.assertEqual(wf.field(matches[0], "if"), "runner.os != 'Windows'")


if __name__ == "__main__":
    unittest.main()
