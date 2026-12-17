"""MAN-619: scripts/noise-runs.py, the per-track noise-run character counter
over a `manta decode --json` report. Fixtures are hand-written JSON event
streams with hand-counted expectations, so no Rust build is needed.

Run: python3 -m unittest scripts.tests.test_noise_run_stats -v
"""
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "..", "noise-runs.py")

spec = importlib.util.spec_from_file_location("noise_runs", SCRIPT)
nr = importlib.util.module_from_spec(spec)
spec.loader.exec_module(nr)

RATE = 1000  # 1 sample = 1 ms; gaps in samples are gaps in ms


def char(track, ts, glyph):
    return {"event": "CharDecoded", "trackId": track, "sampleTs": ts,
            "glyph": glyph, "confidence": 0.5}


def boundary(track, ts):
    return {"event": "WordBoundary", "trackId": track, "sampleTs": ts,
            "confidence": 1.0}


def meta(track, ts, freq):
    return {"event": "TrackMeta", "trackId": track, "sampleTs": ts,
            "snr": 20.0, "frequency": freq, "lastCharTs": ts}


def report(events):
    return {"frequency": 14000000.0, "wpm": 20.0, "text": "", "events": events,
            "spots": []}


class AnalyzeTests(unittest.TestCase):
    def test_et_only_word_runs_count(self):
        # One run: "EE", "T", "TTTT" with gaps of 1 s, then a boundary.
        events = [
            meta(7, 0, 14031205),
            char(7, 100, "E"), char(7, 150, "E"), boundary(7, 200),
            char(7, 1200, "T"), boundary(7, 1300),
            char(7, 2200, "T"), char(7, 2250, "T"), char(7, 2300, "T"),
            char(7, 2350, "T"), boundary(7, 2400),
        ]
        res = nr.analyze(report(events), run_gap_secs=10.0, sample_rate_hz=RATE)
        t = res["tracks"][0]
        self.assertEqual(t["chars"], 7)
        self.assertEqual(t["noise_run_chars"], 7)
        self.assertEqual(t["single_char_words"], 1)
        self.assertEqual(len(t["runs"]), 1)
        self.assertEqual(t["longest_run_s"], 2.25)  # 100 -> 2350
        self.assertEqual(res["total"]["noise_run_chars"], 7)

    def test_real_copy_does_not_count(self):
        # "TEST" and "CQ" are real copy; the isolated E/T word between them
        # is a noise run of its own (1 char), but the copy never counts.
        events = [
            char(1, 100, "T"), char(1, 150, "E"), char(1, 200, "S"),
            char(1, 250, "T"), boundary(1, 300),
            char(1, 1100, "E"), boundary(1, 1200),
            char(1, 2100, "C"), char(1, 2150, "Q"), boundary(1, 2200),
        ]
        res = nr.analyze(report(events), run_gap_secs=10.0, sample_rate_hz=RATE)
        t = res["tracks"][0]
        self.assertEqual(t["chars"], 7)
        self.assertEqual(t["noise_run_chars"], 1)
        self.assertEqual(t["single_char_words"], 1)
        self.assertEqual(res["total"]["noise_run_chars"], 1)

    def test_real_copy_between_noise_words_splits_the_run(self):
        # "TTTT", then real copy "CQ" and "TEST", then "EEE", all 1 s apart:
        # two runs of 4 and 3 characters, not one joined run of 7.
        events = [
            char(1, 100, "T"), char(1, 150, "T"), char(1, 200, "T"),
            char(1, 250, "T"), boundary(1, 300),
            char(1, 1100, "C"), char(1, 1150, "Q"), boundary(1, 1200),
            char(1, 2100, "T"), char(1, 2150, "E"), char(1, 2200, "S"),
            char(1, 2250, "T"), boundary(1, 2300),
            char(1, 3100, "E"), char(1, 3150, "E"), char(1, 3200, "E"),
            boundary(1, 3300),
        ]
        res = nr.analyze(report(events), run_gap_secs=10.0, sample_rate_hz=RATE)
        t = res["tracks"][0]
        self.assertEqual(len(t["runs"]), 2)
        self.assertEqual([r["chars"] for r in t["runs"]], [4, 3])
        self.assertEqual([r["text"] for r in t["runs"]], ["TTTT", "EEE"])
        self.assertEqual(t["noise_run_chars"], 7)
        self.assertEqual(t["longest_run_chars"], 4)
        self.assertEqual(t["longest_run_s"], 0.15)  # 100 -> 250

    def test_gap_threshold_splits_runs(self):
        # Two E/T words 11 s apart: with a 10 s gap threshold they are two
        # runs; the longest run (by characters) is reported.
        events = [
            char(1, 100, "E"), char(1, 150, "E"), boundary(1, 200),
            char(1, 11300, "T"), boundary(1, 11400),
        ]
        res = nr.analyze(report(events), run_gap_secs=10.0, sample_rate_hz=RATE)
        t = res["tracks"][0]
        self.assertEqual(len(t["runs"]), 2)
        self.assertEqual(t["noise_run_chars"], 3)
        self.assertEqual(t["longest_run_chars"], 2)
        self.assertEqual(t["longest_run_s"], 0.05)
        # Same stream under a 15 s threshold is one run.
        res = nr.analyze(report(events), run_gap_secs=15.0, sample_rate_hz=RATE)
        self.assertEqual(len(res["tracks"][0]["runs"]), 1)

    def test_per_track_grouping_and_summary(self):
        events = [
            char(1, 100, "E"), boundary(1, 200),
            char(2, 100, "E"), char(2, 150, "T"), boundary(2, 200),
        ]
        res = nr.analyze(report(events), run_gap_secs=10.0, sample_rate_hz=RATE)
        self.assertEqual([t["track"] for t in res["tracks"]], [1, 2])
        self.assertEqual(res["total"]["noise_run_chars"], 3)
        self.assertEqual(res["total"]["tracks"], 2)
        self.assertEqual(res["total"]["chars"], 3)
        self.assertEqual(res["total"]["single_char_words"], 1)

    def test_prosign_is_real_copy(self):
        events = [
            char(1, 100, "E"), char(1, 150, "<AR>"), boundary(1, 200),
        ]
        res = nr.analyze(report(events), run_gap_secs=10.0, sample_rate_hz=RATE)
        self.assertEqual(res["total"]["noise_run_chars"], 0)

    def test_trailing_word_without_boundary_counts(self):
        # A stream that ends mid-word (EOF flush) still counts its last word.
        events = [char(1, 100, "T"), char(1, 150, "T")]
        res = nr.analyze(report(events), run_gap_secs=10.0, sample_rate_hz=RATE)
        self.assertEqual(res["total"]["noise_run_chars"], 2)

    def test_mean_frequency_from_track_meta(self):
        events = [
            meta(1, 0, 14000000.0), meta(1, 500, 14000100.0),
            char(1, 100, "E"), boundary(1, 200),
        ]
        res = nr.analyze(report(events), run_gap_secs=10.0, sample_rate_hz=RATE)
        self.assertEqual(res["tracks"][0]["freq_hz"], 14000050)

    def test_sample_rate_is_required(self):
        with self.assertRaises(nr.ReportError):
            nr.analyze(report([]), run_gap_secs=10.0, sample_rate_hz=None)


class CliTests(unittest.TestCase):
    def run_cli(self, *args):
        return subprocess.run(
            [sys.executable, SCRIPT, *args], capture_output=True, text=True
        )

    def write_report(self, events):
        f = tempfile.NamedTemporaryFile(
            "w", suffix=".json", delete=False, encoding="utf-8"
        )
        self.addCleanup(os.unlink, f.name)
        json.dump(report(events), f)
        f.close()
        return f.name

    def test_table_output_and_total_row(self):
        events = [
            meta(7, 0, 14031205),
            char(7, 100, "E"), char(7, 150, "E"), boundary(7, 200),
            char(7, 1200, "T"), boundary(7, 1300),
            char(12, 100, "C"), char(12, 150, "Q"), boundary(12, 200),
        ]
        path = self.write_report(events)
        out = self.run_cli(path, "--sample-rate-hz", str(RATE))
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("noise_run_chars", out.stdout)
        self.assertIn("7", out.stdout.splitlines()[1])  # track 7 row
        self.assertIn("TOTAL noise-run characters: 3 across 2 tracks", out.stdout)
        # Track 12's real copy row shows 0 noise-run characters.
        self.assertIn("12     -        2      0 ", out.stdout)

    def test_json_output(self):
        events = [char(3, 100, "E"), boundary(3, 200)]
        path = self.write_report(events)
        out = self.run_cli(path, "--sample-rate-hz", str(RATE), "--json")
        self.assertEqual(out.returncode, 0, out.stderr)
        doc = json.loads(out.stdout)
        self.assertEqual(doc["total"]["noise_run_chars"], 1)
        self.assertEqual(doc["tracks"][0]["track"], 3)

    def test_bad_input_exits_nonzero(self):
        f = tempfile.NamedTemporaryFile(
            "w", suffix=".json", delete=False, encoding="utf-8"
        )
        self.addCleanup(os.unlink, f.name)
        f.write("not json")
        f.close()
        out = self.run_cli(f.name, "--sample-rate-hz", str(RATE))
        self.assertEqual(out.returncode, 2)
        self.assertIn("cannot read", out.stderr)
        # A JSON document without events is refused too.
        g = tempfile.NamedTemporaryFile(
            "w", suffix=".json", delete=False, encoding="utf-8"
        )
        self.addCleanup(os.unlink, g.name)
        json.dump({"frequency": 1.0}, g)
        g.close()
        out = self.run_cli(g.name, "--sample-rate-hz", str(RATE))
        self.assertEqual(out.returncode, 2)
        self.assertIn("events", out.stderr)

    def test_missing_sample_rate_is_required(self):
        path = self.write_report([char(1, 100, "E")])
        out = self.run_cli(path)
        self.assertEqual(out.returncode, 2)
        self.assertIn("--sample-rate-hz", out.stderr)


if __name__ == "__main__":
    unittest.main()
