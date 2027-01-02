"""MAN-615: scripts/spot_bench/score.py joins a slot's decoded lines in the
order `manta listen` printed them, even when the track's kHz label jitters
between lines. Fixtures are hand-written truth, listen-stderr and observation
files, so no Rust build or NumPy is needed.

Run: python3 -m unittest scripts.tests.test_spot_bench_score -v
"""
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "..", "spot_bench", "score.py")

SLOT_HZ = 7030050
LINES = ["AAAA AAAA AAAA", "BBBB BBBB BBBB", "CCCC CCCC CCCC"]


def truth_record(freq_hz, text, sender="K1ABC"):
    return {"freq_hz": freq_hz, "text": text, "fist": "keyer",
            "snr_db": 20.0, "sender": sender}


def listen_line(track, khz, text):
    return "[track %d %s kHz 20 WPM] %s" % (track, khz, text)


def slot_cers(truth, listen, tmp):
    """Run score.py --per-slot; return {slot_hz: CER} from its slot rows."""
    truth_path = os.path.join(tmp, "scene.truth.jsonl")
    listen_path = os.path.join(tmp, "listen.err")
    obs_path = os.path.join(tmp, "obs.jsonl")
    with open(truth_path, "w") as f:
        f.writelines(json.dumps(r) + "\n" for r in truth)
    with open(listen_path, "w") as f:
        f.writelines(l + "\n" for l in listen)
    with open(obs_path, "w") as f:
        senders = sorted({r["sender"] for r in truth})
        f.writelines(json.dumps({"kind": "observation", "decision": "spotted",
                                 "call": s}) + "\n" for s in senders)
    out = subprocess.run(
        [sys.executable, "-I", SCRIPT, truth_path, listen_path, obs_path,
         "--per-slot"],
        capture_output=True, text=True, check=True).stdout
    rows = re.findall(r"^  slot (\d+)  CER ([\d.]+)", out, re.M)
    return {int(f): float(c) for f, c in rows}


class DecodeOrderTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = self._tmp.name

    def tearDown(self):
        self._tmp.cleanup()

    def test_stable_label_scores_zero(self):
        truth = [truth_record(SLOT_HZ, t) for t in LINES]
        listen = [listen_line(3, "7030.0", t) for t in LINES]
        self.assertEqual(slot_cers(truth, listen, self.tmp), {SLOT_HZ: 0.0})

    def test_jitter_preserves_slot_order(self):
        # AC1: a correct transcript whose label goes 7030.0, 7030.1, 7030.0.
        # Grouping by label read it as A, C, B and scored CER 0.667.
        truth = [truth_record(SLOT_HZ, t) for t in LINES]
        listen = [listen_line(3, khz, t)
                  for khz, t in zip(["7030.0", "7030.1", "7030.0"], LINES)]
        self.assertEqual(slot_cers(truth, listen, self.tmp), {SLOT_HZ: 0.0})

    def test_interleaved_slots_keep_their_own_order(self):
        other = 7033000
        truth = ([truth_record(SLOT_HZ, t) for t in LINES]
                 + [truth_record(other, t, sender="K2XYZ")
                    for t in ["DDDD DDDD", "EEEE EEEE"]])
        listen = [
            listen_line(3, "7030.0", LINES[0]),
            listen_line(4, "7033.0", "DDDD DDDD"),
            listen_line(3, "7030.1", LINES[1]),
            listen_line(4, "7033.0", "EEEE EEEE"),
            listen_line(3, "7030.0", LINES[2]),
        ]
        self.assertEqual(slot_cers(truth, listen, self.tmp),
                         {SLOT_HZ: 0.0, other: 0.0})

    def test_slot_frequency_window(self):
        # AC2: a line exactly 60 Hz from the slot belongs to it; one 61 Hz
        # away does not. Labels are 0.1 kHz, so the slot itself moves.
        text = "AAAA AAAA"
        within = 7030060
        self.assertEqual(
            slot_cers([truth_record(within, text)],
                      [listen_line(3, "7030.0", text)], self.tmp),
            {within: 0.0})
        # At 61 Hz the 7030.0 line's unrelated text is left out, and the
        # 7030.1 line (39 Hz away) supplies the expected text on its own.
        outside = 7030061
        self.assertEqual(
            slot_cers([truth_record(outside, text)],
                      [listen_line(3, "7030.0", "ZZZZ ZZZZ"),
                       listen_line(3, "7030.1", text)], self.tmp),
            {outside: 0.0})


if __name__ == "__main__":
    unittest.main()
