"""Tests for scripts/field-node.py (MAN-96). stdlib unittest only:
python3 -m unittest discover -s scripts/tests -p 'test_field_node.py' -v
"""
import importlib.util
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "..", "field-node.py")
FIXTURES = os.path.join(HERE, "fixtures", "field-node")
spec = importlib.util.spec_from_file_location("field_node", SCRIPT)
fn = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fn)


def fixture(name):
    with open(os.path.join(FIXTURES, name), encoding="utf-8") as f:
        return f.read()


def fixture_value(name, metric):
    for line in fixture(name).splitlines():
        if line.startswith(metric + " "):
            return float(line.split()[1])
    raise AssertionError("%s not in %s" % (metric, name))


def fixture_git_sha():
    for line in fixture("metrics-live.txt").splitlines():
        if line.startswith("manta_build_info{"):
            return line.split('git_sha="', 1)[1].split('"', 1)[0]
    raise AssertionError("no manta_build_info in fixture")


def closed_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


class FixtureServer:
    """Serves {path: (status, body)} on 127.0.0.1:<ephemeral>."""

    def __init__(self, routes):
        routes_ref = routes

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802
                status, body = routes_ref.get(self.path, (404, "not found\n"))
                data = body.encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "text/plain; charset=utf-8")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *a):
                pass

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = "http://127.0.0.1:%d" % self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.httpd.shutdown()
        self.httpd.server_close()


def read_ledger(path):
    with open(path, encoding="utf-8") as f:
        return [json.loads(line) for line in f if line.strip()]


class Args:
    def __init__(self, **kw):
        self.__dict__.update(kw)


def sample_args(url, ledger, **kw):
    a = dict(metrics_url=url, ledger=ledger, loop=False, interval_s=60.0, rss_unit=None,
             recover_cmd=None, recover_after_s=600.0, recover_cooldown_s=1800.0,
             recover_max_per_day=6, recover_timeout_s=120.0)
    a.update(kw)
    return Args(**a)


# ---------------------------------------------------------------------------


class ParsePrometheusTests(unittest.TestCase):
    def test_parses_live_fixture(self):
        samples, types = fn.parse_prometheus_text(fixture("metrics-live.txt"))
        by = {}
        for name, labels, value in samples:
            by.setdefault(name, []).append((labels, value))
        self.assertEqual(by["manta_spots_total"][0][0], {})
        self.assertEqual(by["manta_spots_total"][0][1], fixture_value("metrics-live.txt", "manta_spots_total"))
        self.assertIn(({"source": "file"}, 1.0), by["manta_source_health"])
        build = by["manta_build_info"][0][0]
        self.assertEqual(build["git_sha"], fixture_git_sha())
        self.assertIn("version", build)
        self.assertIn("features", build)
        les = [lab["le"] for lab, _ in by["manta_decode_latency_seconds_bucket"]]
        self.assertIn("+Inf", les)
        self.assertEqual(types["manta_decode_latency_seconds"], "histogram")
        for m in fn.REQUIRED_METRICS:
            self.assertTrue(fn._family_present(m, samples, types), m)

    def test_ignores_comments_and_blank_lines(self):
        text = "# HELP x a help line\n\n# TYPE x counter\n   \nx 3\n# a comment\n"
        samples, types = fn.parse_prometheus_text(text)
        self.assertEqual(samples, [("x", {}, 3.0)])
        self.assertEqual(types, {"x": "counter"})

    def test_label_values_with_escaped_quotes(self):
        text = 'm{a="say \\"hi\\"",b="back\\\\slash",c="x}y"} 2\n'
        samples, _ = fn.parse_prometheus_text(text)
        self.assertEqual(samples, [("m", {"a": 'say "hi"', "b": "back\\slash", "c": "x}y"}, 2.0)])


class SampleTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.ledger = os.path.join(self.tmp.name, "ledger.jsonl")

    def tearDown(self):
        self.tmp.cleanup()

    def test_sample_record_fields(self):
        routes = {"/metrics": (200, fixture("metrics-live.txt")), "/healthz": (200, fixture("healthz-ok.txt"))}
        with FixtureServer(routes) as srv:
            self.assertEqual(fn.cmd_sample(sample_args(srv.url, self.ledger)), 0)
        [rec] = read_ledger(self.ledger)
        self.assertEqual(rec["v"], 1)
        self.assertEqual(rec["kind"], "sample")
        self.assertIs(rec["reachable"], True)
        self.assertEqual(rec["healthz"], 200)
        self.assertEqual(rec["healthz_status"], "ok")
        self.assertIn("source file: healthy", rec["checks"])
        self.assertIn("decode: ok", rec["checks"])
        self.assertEqual(rec["start_time"], fixture_value("metrics-live.txt", "manta_start_time_seconds"))
        self.assertEqual(rec["uptime"], fixture_value("metrics-live.txt", "manta_uptime_seconds"))
        self.assertEqual(rec["git_sha"], fixture_git_sha())
        self.assertTrue(rec["git_sha"].startswith("ee0d183"))
        self.assertEqual(rec["spots_total"], fixture_value("metrics-live.txt", "manta_spots_total"))
        self.assertIsInstance(rec["spots_by_band"], dict)
        for key in rec["spots_by_band"]:
            self.assertRegex(key, r"^[^/]+/[^/]+$")
        self.assertEqual(rec["source_health"], {"file": 1})
        self.assertEqual(rec["source_outages"], {"file": 0})
        self.assertEqual(rec["source_down_s"], {"file": 0.0})
        self.assertEqual(rec["telnet_clients"], 0)
        self.assertEqual(rec["json_clients"], 0)
        self.assertEqual(rec["spots_dropped_lagged"], 0)
        self.assertIn("decode_latency_sum", rec)
        self.assertIn("decode_latency_count", rec)
        self.assertIsNotNone(rec["decode_latency_count"])
        self.assertIsNone(rec["rss_kb"])
        self.assertEqual(rec["missing"], [])
        self.assertIsInstance(rec["ts"], float)

    def test_spots_by_band_keyed_band_slash_type(self):
        body = fixture("metrics-live.txt") + '\nmanta_spots_by_band_total{band="20m",type="cq"} 3\n'
        rec = fn.build_sample(200, body, 200, fixture("healthz-ok.txt"), 1.0)
        self.assertEqual(rec["spots_by_band"], {"20m/cq": 3})

    def test_healthz_503_is_recorded_not_raised(self):
        routes = {"/metrics": (200, fixture("metrics-live.txt")),
                  "/healthz": (503, fixture("healthz-unhealthy.txt"))}
        with FixtureServer(routes) as srv:
            fn.cmd_sample(sample_args(srv.url, self.ledger))
        [rec] = read_ledger(self.ledger)
        self.assertEqual(rec["healthz"], 503)
        self.assertEqual(rec["healthz_status"], "unhealthy")
        self.assertIn("source soapy: unhealthy", rec["checks"])
        self.assertTrue(rec["reachable"])

    def test_unreachable_metrics_url(self):
        url = "http://127.0.0.1:%d" % closed_port()
        self.assertEqual(fn.cmd_sample(sample_args(url, self.ledger)), 0)
        [rec] = read_ledger(self.ledger)
        self.assertIs(rec["reachable"], False)
        self.assertIsInstance(rec["error"], str)
        self.assertTrue(rec["error"])
        self.assertIsNone(rec["healthz"])

    def test_missing_required_metric_is_reported(self):
        body = "".join(line + "\n" for line in fixture("metrics-live.txt").splitlines()
                       if "manta_source_outages_total" not in line)
        routes = {"/metrics": (200, body), "/healthz": (200, fixture("healthz-ok.txt"))}
        with FixtureServer(routes) as srv:
            fn.cmd_sample(sample_args(srv.url, self.ledger))
        [rec] = read_ledger(self.ledger)
        self.assertEqual(rec["missing"], ["manta_source_outages_total"])
        self.assertEqual(rec["source_outages"], {})

    def test_ledger_append_is_one_json_line_and_flushed(self):
        fn.append_ledger(self.ledger, {"kind": "x", "ts": 1.0, "s": "a\nb"})
        fn.append_ledger(self.ledger, {"kind": "y", "ts": 2.0})
        with open(self.ledger, encoding="utf-8") as f:
            raw = f.read()
        lines = raw.split("\n")
        self.assertEqual(lines[-1], "")
        self.assertEqual(len(lines), 3)
        self.assertEqual(json.loads(lines[0])["s"], "a\nb")
        self.assertEqual(json.loads(lines[1])["kind"], "y")


def wd_sample(ts, reachable=True, health=1):
    return {"kind": "sample", "ts": float(ts), "reachable": reachable,
            "source_health": {"soapy": health} if reachable else {}}


T_NOON = datetime(2026, 10, 1, 12, 0, tzinfo=timezone.utc).timestamp()


class WatchdogTests(unittest.TestCase):
    def bad_run(self, start, seconds, step=60):
        out = []
        t = start
        i = 0
        while t <= start + seconds:
            # alternate unreachable and source-unhealthy: both are "bad"
            out.append(wd_sample(t, reachable=(i % 2 == 0), health=0))
            t += step
            i += 1
        return out

    def test_no_recovery_before_threshold(self):
        s = [wd_sample(T_NOON - 60)] + self.bad_run(T_NOON, 540)
        self.assertFalse(fn.should_recover(s, [], T_NOON + 599, 600, 1800, 6))

    def test_recovery_at_threshold(self):
        s = [wd_sample(T_NOON - 60)] + self.bad_run(T_NOON, 600)
        self.assertTrue(fn.should_recover(s, [], T_NOON + 600, 600, 1800, 6))
        unreachable_only = [wd_sample(T_NOON + i * 60, reachable=False) for i in range(11)]
        self.assertTrue(fn.should_recover(unreachable_only, [], T_NOON + 600, 600, 1800, 6))
        unhealthy_only = [wd_sample(T_NOON + i * 60, health=0) for i in range(11)]
        self.assertTrue(fn.should_recover(unhealthy_only, [], T_NOON + 600, 600, 1800, 6))

    def test_healthy_sample_resets_streak(self):
        s = self.bad_run(T_NOON, 600) + [wd_sample(T_NOON + 660)] + self.bad_run(T_NOON + 720, 300)
        self.assertFalse(fn.should_recover(s, [], T_NOON + 1020, 600, 1800, 6))
        # the newest sample healthy -> never recover
        s2 = self.bad_run(T_NOON, 900) + [wd_sample(T_NOON + 960)]
        self.assertFalse(fn.should_recover(s2, [], T_NOON + 960, 600, 1800, 6))

    def test_cooldown_blocks(self):
        s = self.bad_run(T_NOON, 3000)
        now = T_NOON + 3000
        self.assertFalse(fn.should_recover(s, [now - 1799], now, 600, 1800, 6))
        self.assertTrue(fn.should_recover(s, [now - 1800], now, 600, 1800, 6))

    def test_daily_cap_blocks(self):
        midnight = datetime(2026, 10, 2, tzinfo=timezone.utc).timestamp()
        now = midnight - 3600  # 23:00 UTC
        s = self.bad_run(now - 900, 900)
        today = [midnight - 86400 + 3600 * (i + 1) for i in range(6)]  # 01:00..06:00 today
        self.assertFalse(fn.should_recover(s, today, now, 600, 1800, 6))
        self.assertTrue(fn.should_recover(s, today[:5], now, 600, 1800, 6))
        # the cap resets at UTC midnight
        after = midnight + 3600
        s2 = self.bad_run(after - 900, 900)
        self.assertTrue(fn.should_recover(s2, today, after, 600, 1800, 6))

    def _tmp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        return tmp.name

    def test_recovery_runs_command_and_logs(self):
        d = self._tmp()
        ledger = os.path.join(d, "ledger.jsonl")
        marker = os.path.join(d, "marker")
        cmd = '%s -c "open(r\'%s\',\'w\')"' % (sys.executable, marker)
        clock = [T_NOON]
        wd = fn.Watchdog(cmd, ledger, 600, 1800, 6, 30, 60, clock=lambda: clock[0])
        rec = None
        for i in range(11):
            clock[0] = T_NOON + 60 * i
            rec = wd.observe(wd_sample(clock[0], reachable=False))
            if i < 10:
                self.assertIsNone(rec)
        self.assertIsNotNone(rec)
        self.assertTrue(os.path.exists(marker))
        [logged] = read_ledger(ledger)
        self.assertEqual(logged["kind"], "recovery")
        self.assertEqual(logged["cmd"][0], sys.executable)
        self.assertEqual(logged["exit"], 0)
        self.assertEqual(logged["bad_for_s"], 600)
        # cooldown: the next bad sample does not re-run it
        clock[0] += 60
        self.assertIsNone(wd.observe(wd_sample(clock[0], reachable=False)))

    def test_recovery_via_sample_loop_cli_path(self):
        d = self._tmp()
        ledger = os.path.join(d, "ledger.jsonl")
        marker = os.path.join(d, "marker")
        cmd = '%s -c "open(r\'%s\',\'w\')"' % (sys.executable, marker)
        url = "http://127.0.0.1:%d" % closed_port()
        args = sample_args(url, ledger, loop=True, interval_s=1.0, recover_cmd=cmd, recover_after_s=0.0)
        sleeps = []
        self.assertEqual(fn.cmd_sample(args, sleep=sleeps.append, max_iterations=2), 0)
        kinds = [r["kind"] for r in read_ledger(ledger)]
        self.assertEqual(kinds, ["sample", "recovery", "sample"])
        self.assertTrue(os.path.exists(marker))
        self.assertEqual(len(sleeps), 1)

    def test_recovery_command_timeout_is_logged(self):
        d = self._tmp()
        ledger = os.path.join(d, "ledger.jsonl")
        cmd = '%s -c "import time; time.sleep(30)"' % sys.executable
        rec = fn.run_recovery(cmd, 1, ledger, 600.0)
        self.assertIsNone(rec["exit"])
        self.assertEqual(rec["error"], "timeout")
        [logged] = read_ledger(ledger)
        self.assertIsNone(logged["exit"])
        self.assertEqual(logged["error"], "timeout")


def run_cli(*argv):
    return subprocess.run([sys.executable, SCRIPT] + list(argv), capture_output=True, text=True, timeout=120)


class NoteTests(unittest.TestCase):
    def test_note_kinds(self):
        with tempfile.TemporaryDirectory() as d:
            ledger = os.path.join(d, "l.jsonl")
            for kind in ("start", "planned", "manual", "end"):
                r = run_cli("note", "--ledger", ledger, "--kind", kind, "--reason", "why " + kind)
                self.assertEqual(r.returncode, 0, r.stderr)
            recs = read_ledger(ledger)
            self.assertEqual([r["note"] for r in recs], ["start", "planned", "manual", "end"])
            for r in recs:
                self.assertEqual(r["kind"], "note")
                self.assertEqual(r["reason"], "why " + r["note"])
                self.assertEqual(r["v"], 1)
                self.assertIsInstance(r["ts"], float)

    def test_note_rejects_unknown_kind(self):
        with tempfile.TemporaryDirectory() as d:
            ledger = os.path.join(d, "l.jsonl")
            r = run_cli("note", "--ledger", ledger, "--kind", "oops", "--reason", "x")
            self.assertEqual(r.returncode, 2)
            self.assertFalse(os.path.exists(ledger))


def spot_line(call, ts, freq=14012362):
    return json.dumps({"id": "X", "dxCall": call, "frequency": freq, "timestamp": ts, "deCall": "N0CALL-1"},
                      separators=(",", ":")).encode()


class LineServer:
    """Accepts len(batches) connections in turn; sends each batch then closes."""

    def __init__(self, batches):
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(5)
        self.port = self.sock.getsockname()[1]
        self.batches = batches
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def run(self):
        for batch in self.batches:
            conn, _ = self.sock.accept()
            conn.sendall(batch)
            conn.close()
        self.sock.close()


class RecordSpotsTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.out = os.path.join(self.tmp.name, "spots")

    def tearDown(self):
        self.tmp.cleanup()

    def run_until(self, srv, disconnects, sleeps=None, logs=None):
        state = {}
        sleeps = [] if sleeps is None else sleeps
        logs = [] if logs is None else logs
        return fn.record_spots(
            "127.0.0.1", srv.port, self.out, sleep=sleeps.append,
            should_stop=lambda: state.get("stats", {}).get("disconnects", 0) >= disconnects,
            log=logs.append, stats_out=state)

    def files(self):
        return sorted(os.listdir(self.out))

    def read(self, name):
        with open(os.path.join(self.out, name), "rb") as f:
            return f.read()

    def test_writes_by_utc_date_of_timestamp(self):
        d1 = datetime(2026, 10, 1, 23, 59, 59, tzinfo=timezone.utc).timestamp()
        d2 = datetime(2026, 10, 2, 0, 0, 1, tzinfo=timezone.utc).timestamp()
        l1, l2 = spot_line("W1AW", int(d1)), spot_line("K1JT", int(d2))
        srv = LineServer([l1 + b"\n" + l2 + b"\n"])
        stats = self.run_until(srv, 1, logs=[])
        self.assertEqual(stats["written"], 2)
        self.assertEqual(self.files(), ["spots-2026-10-01.jsonl", "spots-2026-10-02.jsonl"])
        self.assertEqual(self.read("spots-2026-10-01.jsonl"), l1 + b"\n")
        self.assertEqual(self.read("spots-2026-10-02.jsonl"), l2 + b"\n")

    def test_invalid_line_counted_and_skipped(self):
        ts = int(datetime(2026, 10, 1, 12, tzinfo=timezone.utc).timestamp())
        good = spot_line("W1AW", ts)
        bad = [b"not json", b'{"frequency":1,"timestamp":2}', b'{"dxCall":"A1A","timestamp":2}',
               b'{"dxCall":"A1A","frequency":1}', b"[1,2]"]
        srv = LineServer([b"\n".join(bad + [good]) + b"\n"])
        logs = []
        stats = self.run_until(srv, 1, logs=logs)
        self.assertEqual(stats["invalid"], 5)
        self.assertEqual(stats["written"], 1)
        self.assertEqual(self.read("spots-2026-10-01.jsonl"), good + b"\n")
        self.assertEqual(sum(1 for m in logs if m.startswith("invalid line")), 5)

    def test_spot_without_de_call_is_invalid(self):
        # PRRT_kwDOTQvU8M6qkqnn (MAN-289): a spot with no deCall was archived, and
        # shadow-compare.py then had no node identity to exclude from corroboration.
        ts = int(datetime(2026, 10, 1, 12, tzinfo=timezone.utc).timestamp())
        good = spot_line("W1AW", ts)
        base = json.loads(good)
        bad = [json.dumps({k: v for k, v in base.items() if k != "deCall"}).encode()]
        bad += [json.dumps(dict(base, deCall=v)).encode() for v in (None, "", "   ", 5)]
        srv = LineServer([b"\n".join(bad + [good]) + b"\n"])
        logs = []
        stats = self.run_until(srv, 1, logs=logs)
        self.assertEqual((stats["invalid"], stats["written"]), (5, 1))
        self.assertEqual(self.read("spots-2026-10-01.jsonl"), good + b"\n")
        self.assertEqual(sum(1 for m in logs if m.startswith("invalid line skipped (missing deCall)")), 5)

    def test_record_spots_archives_grades_separately(self):
        spot_ts = int(datetime(2026, 10, 11, 23, 58, tzinfo=timezone.utc).timestamp())
        spot = spot_line("W1AW", spot_ts)
        # Graded after its window closes, past midnight: filed by windowClose.
        grade = json.dumps({
            "kind": "spotGrade", "spotId": "N0CALL-1:1:7:960000:W1AW", "call": "W1AW",
            "band": "20m", "spotTime": spot_ts, "windowClose": spot_ts + 180, "windowS": 180,
            "grade": "match", "disagreements": [], "mantaFreqHz": 14012362, "mantaWpm": 25,
            "rbnModalFreqHz": 14012400, "rbnMedianWpm": 24.0, "rbnSkimmers": 2,
            "rbnReports": 2, "freqOffsetHz": -38, "rbnBands": ["20m"], "spotterFilter": [],
        }, separators=(",", ":")).encode()
        later = spot_line("K1JT", spot_ts + 1)
        srv = LineServer([spot + b"\n" + grade + b"\n" + later + b"\n"])
        logs = []
        stats = self.run_until(srv, 1, logs=logs)
        self.assertEqual(stats["written"], 2)
        self.assertEqual(stats["grades"], 1)
        self.assertEqual(stats["invalid"], 0)
        self.assertFalse([m for m in logs if m.startswith("invalid line")], logs)
        self.assertEqual(self.files(), ["grades-2026-10-12.jsonl", "spots-2026-10-11.jsonl"])
        self.assertEqual(self.read("spots-2026-10-11.jsonl"), spot + b"\n" + later + b"\n")
        self.assertEqual(self.read("grades-2026-10-12.jsonl"), grade + b"\n")
        # The report's spot counter never reads a grade file.
        self.assertEqual(fn.load_recorded_spots(self.out), {"2026-10-11": 2})

    def test_record_spots_skips_hello(self):
        hello = b'{"kind":"hello","schema":"stream.v1","session":"1","seq":0,"historyFrom":1,"resumed":false}'
        spot = spot_line("W1AW", 1791720000)
        grade = b'{"kind":"spotGrade","windowClose":1791720180}'
        srv = LineServer([hello + b"\n" + spot + b"\n" + grade + b"\n"])
        logs = []
        stats = self.run_until(srv, 1, logs=logs)
        self.assertEqual((stats["written"], stats["grades"], stats["invalid"]), (1, 1, 0))
        self.assertFalse([m for m in logs if m.startswith("invalid line")])
        self.assertTrue(all(hello not in self.read(name) for name in self.files()))

    def test_classify_line_hello(self):
        hello = b'{"kind":"hello","schema":"stream.v1","session":"1","seq":0,"historyFrom":1,"resumed":false}'
        self.assertEqual(fn.classify_line(hello), ("hello", json.loads(hello)))

    def test_classify_line_needs_a_numeric_window_close(self):
        kind, obj = fn.classify_line(b'{"kind":"spotGrade","windowClose":1791720180}')
        self.assertEqual(kind, "grade")
        self.assertEqual(obj["windowClose"], 1791720180)
        with self.assertRaises(ValueError):
            fn.classify_line(b'{"kind":"spotGrade","windowClose":"soon"}')
        kind, _ = fn.classify_line(spot_line("W1AW", 1791720000))
        self.assertEqual(kind, "spot")

    def test_reconnects_after_server_closes(self):
        ts = int(datetime(2026, 10, 1, 12, tzinfo=timezone.utc).timestamp())
        a, b = spot_line("W1AW", ts), spot_line("K1JT", ts + 1)
        srv = LineServer([a + b"\n", b + b"\n"])
        sleeps = []
        stats = self.run_until(srv, 2, sleeps=sleeps)
        self.assertEqual(stats["written"], 2)
        self.assertEqual(sleeps, [1])
        self.assertEqual(self.read("spots-2026-10-01.jsonl"), a + b"\n" + b + b"\n")

    def test_backoff_resets_after_productive_connection(self):
        self.assertEqual(fn.next_backoff(32, True), 1)
        self.assertEqual(fn.next_backoff(32, False), 60)
        self.assertEqual(fn.next_backoff(1, False), 2)

    def test_backoff_doubles_to_60_when_never_connected(self):
        port = closed_port()
        sleeps = []
        fn.record_spots("127.0.0.1", port, self.out, sleep=sleeps.append,
                        should_stop=lambda: len(sleeps) >= 8, log=lambda m: None)
        self.assertEqual(sleeps, [1, 2, 4, 8, 16, 32, 60, 60])


class CliTests(unittest.TestCase):
    def test_help_lists_subcommands(self):
        r = run_cli("--help")
        self.assertEqual(r.returncode, 0)
        for sub in ("sample", "note", "record-spots", "report", "digest"):
            self.assertIn(sub, r.stdout)
        self.assertIn("2026-10-07-man96-secondary-skimmer-field-node.md", r.stdout)

    def test_digest_help_documents_days_and_node(self):
        r = run_cli("digest", "--help")
        self.assertEqual(r.returncode, 0)
        out = " ".join(r.stdout.split())
        for text in ("--days", "default: 7", "--node", "--ledger", "MAN-692"):
            self.assertIn(text, out)

    def test_report_help_documents_thresholds_and_decision_doc(self):
        r = run_cli("report", "--help")
        self.assertEqual(r.returncode, 0)
        out = " ".join(r.stdout.split())
        self.assertIn("2026-10-07-man96-secondary-skimmer-field-node.md", out)
        for flag, default in (("--interval-s", "60"), ("--min-days", "30"), ("--min-availability", "0.99"),
                              ("--min-aggregator", "0.95"), ("--planned-window-max-s", "1800")):
            self.assertIn(flag, out)
            self.assertIn("default: %s" % default, out)

    def test_sample_once_cli_writes_ledger(self):
        routes = {"/metrics": (200, fixture("metrics-live.txt")), "/healthz": (200, fixture("healthz-ok.txt"))}
        with tempfile.TemporaryDirectory() as d, FixtureServer(routes) as srv:
            ledger = os.path.join(d, "l.jsonl")
            r = run_cli("sample", "--metrics-url", srv.url + "/", "--ledger", ledger)
            self.assertEqual(r.returncode, 0, r.stderr)
            [rec] = read_ledger(ledger)
            self.assertEqual(rec["kind"], "sample")
            self.assertEqual(rec["healthz"], 200)
            self.assertEqual(rec["git_sha"], fixture_git_sha())

    def test_bad_metrics_url_scheme_exit_2(self):
        with tempfile.TemporaryDirectory() as d:
            ledger = os.path.join(d, "l.jsonl")
            for url in ("https://127.0.0.1:7302", "ftp://x", "127.0.0.1:7302"):
                r = run_cli("sample", "--metrics-url", url, "--ledger", ledger)
                self.assertEqual(r.returncode, 2, url)
                self.assertIn("http://", r.stderr)
            self.assertFalse(os.path.exists(ledger))

    def test_non_finite_or_huge_interval_is_usage_error_before_any_sample(self):
        # PRRT_kwDOTQvU8M6qedLU (MAN-277): nan and inf passed the old `<= 0` check
        # and crashed sleep() after one sample (nan with --recover-cmd: the watchdog
        # constructor, before it). Under Restart=always that is a restart loop.
        url = "http://127.0.0.1:%d" % closed_port()
        with tempfile.TemporaryDirectory() as d:
            ledger = os.path.join(d, "l.jsonl")
            for interval in (["--interval-s", "nan"], ["--interval-s", "inf"], ["--interval-s", "-inf"],
                             ["--interval-s=-inf"], ["--interval-s", "1e308"]):
                for extra in ([], ["--recover-cmd", "true"]):
                    with self.subTest(interval=interval, extra=extra):
                        r = run_cli("sample", "--loop", *interval, "--metrics-url", url,
                                    "--ledger", ledger, *extra)
                        self.assertEqual(r.returncode, 2, r.stderr)
                        self.assertIn("field-node.py sample: error:", r.stderr)
                        self.assertIn("--interval-s", r.stderr)
                        self.assertNotIn("Traceback", r.stderr)
            self.assertFalse(os.path.exists(ledger))

    def test_interval_over_a_day_is_usage_error(self):
        # report rejects --interval-s above a day, so sample cannot write a
        # ledger the report could not read at its own interval.
        url = "http://127.0.0.1:%d" % closed_port()
        with tempfile.TemporaryDirectory() as d:
            ledger = os.path.join(d, "l.jsonl")
            sleeps = []
            args = sample_args(url, ledger, loop=True, interval_s=86400.5)
            with self.assertRaisesRegex(fn.UsageError, r"--interval-s must be > 0 and <= 86400"):
                fn.cmd_sample(args, sleep=sleeps.append, max_iterations=2)
            self.assertEqual(sleeps, [])
            self.assertFalse(os.path.exists(ledger))

    def test_finite_interval_still_samples(self):
        url = "http://127.0.0.1:%d" % closed_port()
        with tempfile.TemporaryDirectory() as d:
            ledger = os.path.join(d, "l.jsonl")
            for interval in (60.0, 86400.0):
                with self.subTest(interval=interval):
                    sleeps = []
                    args = sample_args(url, ledger, loop=True, interval_s=interval)
                    self.assertEqual(fn.cmd_sample(args, sleep=sleeps.append, clock=lambda: 1000.0,
                                                   max_iterations=2), 0)
                    self.assertEqual(sleeps, [interval - 1000.0 % interval])
            self.assertEqual([r["kind"] for r in read_ledger(ledger)], ["sample"] * 4)

    def test_bad_json_addr_exit_2(self):
        with tempfile.TemporaryDirectory() as d:
            r = run_cli("record-spots", "--json-addr", "localhost", "--out-dir", d)
            self.assertEqual(r.returncode, 2)


# ---------------------------------------------------------------------------
# report

DAY = 86400.0
T0 = datetime(2026, 1, 1, tzinfo=timezone.utc).timestamp()
IV = 600.0


def make_ledger(days=30.0, start=T0, step=IV, start_note=True, end_note=True, sha="aaa111",
                overrides=None, skip=None, spots_per_sample=1, telnet=1, extra=None):
    """Synthetic ledger: one sample every `step` s over `days`. `overrides`
    maps sample index -> dict merged into that sample; `skip` is a set or
    predicate of indices to drop. Counters are tracked as the daemon would."""
    recs = []
    if start_note:
        recs.append({"v": 1, "kind": "note", "ts": start, "note": "start", "reason": "go"})
    n = int(round(days * DAY / step)) + 1
    st = start - 5.0
    spots = 0
    for i in range(n):
        ts = start + i * step
        o = (overrides or {}).get(i, {})
        if "start_time" in o and o["start_time"] != st:
            st = o["start_time"]
            spots = 0
        if i > 0:
            spots += o.get("spots_inc", spots_per_sample)
        rec = {"v": 1, "kind": "sample", "ts": ts, "reachable": True, "healthz": 200,
               "start_time": st, "spots_total": spots, "telnet_clients": telnet,
               "json_clients": 1, "source_health": {"soapy": 1}, "source_outages": {"soapy": 0},
               "source_down_s": {"soapy": 0.0}, "git_sha": sha, "version": "0.1.0",
               "decode_latency_sum": 0.01 * i, "decode_latency_count": 2 * i, "rss_kb": 50000,
               "missing": []}
        rec.update({k: v for k, v in o.items() if k != "spots_inc"})
        if skip is not None and (skip(i) if callable(skip) else i in skip):
            continue
        if not rec["reachable"]:
            for k in ("start_time", "spots_total", "telnet_clients", "source_health", "git_sha"):
                rec.pop(k, None)
            rec["healthz"] = None
        recs.append(rec)
    if end_note:
        recs.append({"v": 1, "kind": "note", "ts": start + days * DAY, "note": "end", "reason": "done"})
    recs.extend(extra or [])
    return recs


def summ(recs, **params):
    p = {"interval_s": IV}
    p.update(params)
    return fn.summarize(recs, p)


def crit(summary, cid):
    return [c for c in summary["criteria"] if c["id"] == cid][0]


def write_ledger(path, recs, tail=b""):
    with open(path, "wb") as f:
        for r in recs:
            f.write(json.dumps(r).encode() + b"\n")
        f.write(tail)


class ReportTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.ledger = os.path.join(self.tmp.name, "ledger.jsonl")

    def tearDown(self):
        self.tmp.cleanup()

    def report(self, recs, *extra, tail=b""):
        write_ledger(self.ledger, recs, tail)
        return run_cli("report", "--ledger", self.ledger, "--interval-s", str(IV), *extra)

    def test_clean_30_day_run_passes(self):
        recs = make_ledger()
        s = summ(recs)
        self.assertEqual(s["verdict"], "PASS")
        self.assertAlmostEqual(s["availability"], 1.0)
        r = self.report(recs)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("**Overall: PASS**", r.stdout)
        self.assertIn("100.00%", r.stdout)
        for section in ("## Verdict", "## Window", "## Restarts", "## Watchdog recoveries",
                        "## Source outages", "## Daily", "## Builds", "## Notes", "## Ledger integrity"):
            self.assertIn(section, r.stdout)

    def test_span_shorter_than_min_days_fails_in_progress(self):
        recs = make_ledger(days=7)
        r = self.report(recs, "--min-days", "30")
        self.assertEqual(r.returncode, 1)
        self.assertIn("IN PROGRESS: 7.0/30 days", r.stdout)
        r = self.report(recs, "--min-days", "7")
        self.assertEqual(r.returncode, 0, r.stdout)

    def test_unobserved_gap_counts_as_down(self):
        # samples 1000..1060 missing -> one 10 h (61 * 600 s - ...) gap
        recs = make_ledger(skip=set(range(1001, 1060)))
        s = summ(recs)
        self.assertAlmostEqual(s["unobserved_s"], 36000.0)
        self.assertAlmostEqual(s["availability"], 1 - 36000.0 / (30 * DAY), places=6)
        self.assertAlmostEqual(s["availability"] * 100, 98.6, places=1)
        self.assertEqual(s["verdict"], "FAIL")
        r = self.report(recs)
        self.assertEqual(r.returncode, 1)
        self.assertIn("FAIL (D-A)", r.stdout)

    def test_unsampled_prefix_counts_as_unobserved(self):
        # PRRT_kwDOTQvU8M6qhuV8, MAN-284: with the window start (a start
        # note or --from) before the first sample, nothing observed the
        # node before that sample, so the prefix is unobserved (D-A),
        # however soon the sample came and whatever it read. D-F's jitter
        # bridge needs a sample at both ends.
        note = {"v": 1, "kind": "note", "ts": T0 - 120.0, "note": "start", "reason": "go"}
        for name, ov, down in (("healthy first sample", None, 0.0),
                               ("down first sample", {0: {"healthz": 503}}, 60.0)):
            with self.subTest(name):
                recs = make_ledger(days=1, step=60.0, start_note=False,
                                   overrides=ov, extra=[note])
                s = summ(recs, interval_s=60.0)
                self.assertAlmostEqual(s["unobserved_s"], 120.0)
                self.assertAlmostEqual(s["window"]["span_s"], DAY + 120.0)
                self.assertAlmostEqual(s["down_s"], down)
        # --from instead of a start note reaches the same walk.
        recs = make_ledger(days=1, step=60.0, start_note=False, end_note=False)
        s = summ(recs, from_ts=T0 - 120.0, to_ts=T0 + DAY, interval_s=60.0)
        self.assertAlmostEqual(s["unobserved_s"], 120.0)
        write_ledger(self.ledger, make_ledger(days=1, step=60.0, start_note=False, extra=[note]))
        r = run_cli("report", "--ledger", self.ledger, "--interval-s", "60", "--min-days", "1")
        self.assertIn("unobserved 120 s", r.stdout)

    def test_sample_at_or_before_window_start_keeps_the_walk(self):
        # PRRT_kwDOTQvU8M6qhuV8, MAN-284: a sample at or before the window
        # start leaves the interval walk unchanged.
        recs = make_ledger(days=1, step=60.0, start_note=False, end_note=False)
        for from_ts in (T0, T0 + 30.0):
            with self.subTest(from_ts=from_ts):
                s = summ(recs, from_ts=from_ts, to_ts=T0 + DAY, interval_s=60.0)
                self.assertAlmostEqual(s["unobserved_s"], 0.0)
                self.assertAlmostEqual(s["up_s"], T0 + DAY - from_ts)
                self.assertAlmostEqual(s["availability"], 1.0)

    def test_planned_restart_window_excluded_and_listed(self):
        unreachable = {"reachable": False}
        ov = {101: unreachable, 102: unreachable}
        for i in range(103, 4321):
            ov[i] = {"start_time": T0 + 102 * IV + 30}
        note = {"v": 1, "kind": "note", "ts": T0 + 100 * IV + 60, "note": "planned", "reason": "upgrade"}
        recs = make_ledger(overrides=ov, extra=[note])
        s = summ(recs)
        self.assertEqual([r["class"] for r in s["restarts"]], ["planned"])
        # window: note .. first healthy sample after it (sample 103), under the 1800 s cap
        self.assertAlmostEqual(s["planned_excluded_s"], 3 * IV - 60)
        self.assertAlmostEqual(s["availability"], 1.0)
        self.assertEqual(s["verdict"], "PASS")
        r = self.report(recs)
        self.assertIn("Planned restarts: 1", r.stdout)

    def test_planned_window_survives_a_healthy_sample_before_the_restart(self):
        # note, one more healthy sample (restart not begun yet), then down
        ov = {102: {"reachable": False}}
        for i in range(103, 4321):
            ov[i] = {"start_time": T0 + 102 * IV + 30}
        note = {"v": 1, "kind": "note", "ts": T0 + 100 * IV + 500, "note": "planned", "reason": "upgrade"}
        s = summ(make_ledger(overrides=ov, extra=[note]))
        self.assertAlmostEqual(s["planned_excluded_s"], 3 * IV - 500)
        self.assertAlmostEqual(s["availability"], 1.0)
        self.assertEqual([r["class"] for r in s["restarts"]], ["planned"])

    def test_planned_window_capped_at_1800_s(self):
        ov = {i: {"reachable": False} for i in range(101, 113)}  # 2 h down
        for i in range(113, 4321):
            ov[i] = {"start_time": T0 + 112 * IV + 30}
        note = {"v": 1, "kind": "note", "ts": T0 + 101 * IV, "note": "planned", "reason": "x"}
        recs = make_ledger(overrides=ov, extra=[note])
        s = summ(recs)
        self.assertAlmostEqual(s["planned_excluded_s"], 1800.0)
        down = 12 * IV - 1800.0
        self.assertAlmostEqual(s["availability"], 1 - down / (30 * DAY - 1800.0))

    def test_planned_note_without_a_restart_excludes_nothing(self):
        # cancelled maintenance: a note, then only healthy samples of one process
        note = {"v": 1, "kind": "note", "ts": T0 + 100 * IV + 60, "note": "planned", "reason": "upgrade"}
        r = self.report(make_ledger(extra=[note]), "--format", "json")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        s = json.loads(r.stdout)
        self.assertEqual(s["planned_excluded_s"], 0)
        self.assertEqual(s["planned_windows"], [])
        self.assertEqual(s["restarts"], [])

    def test_outage_inside_a_cancelled_planned_window_counts_as_down(self):
        # 43 intervals down elsewhere put the run just above 99%; a further
        # 10 min outage after a cancelled note must still fail D-A
        ov = {i: {"reachable": False} for i in range(2001, 2044)}
        ov[101] = {"reachable": False}
        note = {"v": 1, "kind": "note", "ts": T0 + 100 * IV + 60, "note": "planned", "reason": "upgrade"}
        recs = make_ledger(overrides=ov, extra=[note])
        s = summ(recs)
        self.assertAlmostEqual(s["planned_excluded_s"], 0.0)
        self.assertAlmostEqual(s["down_s"], 44 * IV)
        self.assertEqual(s["verdict"], "FAIL")
        r = self.report(recs)
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("FAIL (D-A)", r.stdout)

    def test_planned_window_capped_without_a_restart_excludes_nothing(self):
        # 2 h down, but the same process comes back: an outage, not a restart
        ov = {i: {"reachable": False} for i in range(101, 113)}
        note = {"v": 1, "kind": "note", "ts": T0 + 101 * IV, "note": "planned", "reason": "x"}
        s = summ(make_ledger(overrides=ov, extra=[note]))
        self.assertAlmostEqual(s["planned_excluded_s"], 0.0)
        self.assertAlmostEqual(s["down_s"], 12 * IV)

    def test_planned_window_counts_a_reboot_seen_after_the_cap(self):
        # host reboot: no samples for 60 min, then a new process past the cap
        ov = {i: {"start_time": T0 + 105 * IV + 30} for i in range(106, 4321)}
        note = {"v": 1, "kind": "note", "ts": T0 + 100 * IV + 60, "note": "planned", "reason": "reboot"}
        s = summ(make_ledger(overrides=ov, skip=set(range(101, 106)), extra=[note]))
        self.assertAlmostEqual(s["planned_excluded_s"], 1800.0)
        self.assertEqual([r["class"] for r in s["restarts"]], ["planned"])

    def test_unexplained_restart_listed_not_failed(self):
        ov = {200: {"reachable": False}}
        for i in range(201, 4321):
            ov[i] = {"start_time": T0 + 200 * IV + 10}
        recs = make_ledger(overrides=ov)
        s = summ(recs)
        self.assertEqual([r["class"] for r in s["restarts"]], ["unexplained"])
        self.assertAlmostEqual(s["down_s"], IV)
        self.assertLess(s["availability"], 1.0)
        self.assertEqual(s["verdict"], "PASS")
        r = self.report(recs)
        self.assertEqual(r.returncode, 0)
        self.assertIn("Unexplained restarts (classify from `journalctl -u manta-field`): 1", r.stdout)

    def test_restart_between_two_healthy_samples_counts_as_down(self):
        # crash + fast restart: samples 200 and 201 are both healthy, but the
        # process restarted 10 s before sample 201, so (200.ts, start] is down
        new_st = T0 + 201 * IV - 10
        ov = {i: {"start_time": new_st} for i in range(201, 4321)}
        s = summ(make_ledger(overrides=ov))
        self.assertEqual([r["class"] for r in s["restarts"]], ["unexplained"])
        self.assertAlmostEqual(s["down_s"], IV - 10)
        self.assertAlmostEqual(s["availability"], 1 - (IV - 10) / (30 * DAY), places=9)

    def test_missing_required_metric_fails_the_run(self):
        # an otherwise clean run whose ledger lacked start_time in one sample
        recs = make_ledger(overrides={500: {"missing": ["manta_start_time_seconds"]}})
        s = summ(recs)
        self.assertFalse(s["integrity"]["pass"])
        self.assertEqual(s["verdict"], "FAIL")
        r = self.report(recs)
        self.assertEqual(r.returncode, 1)
        self.assertIn("FAIL (integrity)", r.stdout)

    def test_watchdog_recovery_listed_as_automated(self):
        ov = {i: {"reachable": False} for i in range(300, 312)}
        for i in range(312, 4321):
            ov[i] = {"start_time": T0 + 311 * IV + 20}
        rec = {"v": 1, "kind": "recovery", "ts": T0 + 310 * IV + 5, "cmd": ["/usr/local/bin/manta-field-recover"],
               "exit": 0, "bad_for_s": 600.0}
        recs = make_ledger(overrides=ov, extra=[rec])
        s = summ(recs)
        self.assertEqual([r["class"] for r in s["restarts"]], ["automated"])
        self.assertEqual(len(s["recoveries"]), 1)
        self.assertEqual(s["manual_interventions"], 0)
        r = self.report(recs)
        self.assertIn("Automated (watchdog) restarts: 1", r.stdout)
        self.assertIn("Recoveries: 1", r.stdout)
        self.assertIn("manta-field-recover", r.stdout)

    def test_manual_note_fails_d_d(self):
        note = {"v": 1, "kind": "note", "ts": T0 + 5 * DAY, "note": "manual", "reason": "USB replug"}
        recs = make_ledger(extra=[note])
        s = summ(recs)
        self.assertFalse(crit(s, "D-D")["pass"])
        self.assertEqual(s["verdict"], "FAIL")
        r = self.report(recs)
        self.assertEqual(r.returncode, 1)
        self.assertIn("FAIL (D-D)", r.stdout)
        self.assertIn("USB replug", r.stdout)

    def test_zero_spot_utc_day_fails_d_c(self):
        per_day = int(DAY / IV)
        # samples 00:00..23:50 on 2026-01-04 carry no new spots; the 01-05
        # 00:00 sample's interval crosses midnight, so it credits neither day
        ov = {i: {"spots_inc": 0} for i in range(3 * per_day, 4 * per_day)}
        recs = make_ledger(overrides=ov)
        s = summ(recs)
        c = crit(s, "D-C")
        self.assertFalse(c["pass"])
        self.assertEqual(c["zero_spot_days"], ["2026-01-04"])
        r = self.report(recs)
        self.assertIn("FAIL (D-C)", r.stdout)

    def test_cross_midnight_spot_delta_not_credited_to_later_day(self):
        # samples at hh:m0:30. 2026-01-04's only spot is at 23:59:30, seen by
        # the 00:00:30 sample on 2026-01-05, which emits nothing itself.
        per_day = int(DAY / IV)
        ov = {i: {"spots_inc": 0} for i in range(3 * per_day, 5 * per_day + 1)}
        ov[4 * per_day] = {"spots_inc": 1}
        recs = make_ledger(start=T0 + 30, overrides=ov)
        spots_dir = os.path.join(self.tmp.name, "spots")
        os.makedirs(spots_dir)
        with open(os.path.join(spots_dir, "spots-2026-01-04.jsonl"), "wb") as f:
            f.write(spot_line("W1AW", int(T0 + 4 * DAY - 30)) + b"\n")
        s = summ(recs, recorded_by_day=fn.load_recorded_spots(spots_dir))
        self.assertEqual(crit(s, "D-C")["zero_spot_days"], ["2026-01-05"])
        self.assertEqual([r["spots_emitted"] for r in s["daily"] if r["day"] == "2026-01-05"], [0])
        # 30 intervals cross a midnight; the ones into 01-04 and 01-06 emit nothing
        self.assertEqual(s["spots_unplaced_total"], 28)
        self.assertEqual(s["spots_emitted_total"], 30 * per_day - 2 * per_day)
        # without the archive the counters cannot place it: neither day is proven
        s = summ(recs)
        self.assertEqual(crit(s, "D-C")["zero_spot_days"], ["2026-01-04", "2026-01-05"])
        self.assertTrue(any("--spots-dir places them" in w for w in s["warnings"]))
        r = self.report(recs, "--spots-dir", spots_dir)
        self.assertIn("zero-spot days: 2026-01-05)", r.stdout)
        self.assertIn("28 in sample intervals that cross UTC midnight", r.stdout)

    def test_spot_emitted_after_its_midnight_counts_for_its_day(self):
        # the 23:59:30 spot on 2026-01-04 is emitted (counted) only after
        # the 00:00:30 sample, so the counters put it inside 2026-01-05
        per_day = int(DAY / IV)
        ov = {i: {"spots_inc": 0} for i in range(3 * per_day, 4 * per_day + 1)}
        recs = make_ledger(start=T0 + 30, overrides=ov)
        self.assertEqual(crit(summ(recs), "D-C")["zero_spot_days"], ["2026-01-04"])
        s = summ(recs, recorded_by_day={"2026-01-04": 1})
        self.assertTrue(crit(s, "D-C")["pass"])

    def test_restart_after_midnight_credits_its_day(self):
        # restart at 00:00:05 on 2026-01-05; its 1 spot is that day's only one
        per_day = int(DAY / IV)
        ov = {i: {"spots_inc": 0} for i in range(4 * per_day + 1, 5 * per_day + 1)}
        ov[4 * per_day] = {"start_time": T0 + 4 * DAY + 5, "spots_inc": 1}
        s = summ(make_ledger(start=T0 + 30, overrides=ov))
        self.assertEqual([r["spots_emitted"] for r in s["daily"] if r["day"] == "2026-01-05"], [1])
        self.assertTrue(crit(s, "D-C")["pass"])

    def test_spot_deltas_survive_restart(self):
        ov = {}
        for i in range(500, 4321):
            ov[i] = {"start_time": T0 + 500 * IV - 100}
        recs = make_ledger(overrides=ov, spots_per_sample=2)
        # 4320 intervals, each emitting 2 spots, restart included
        s = summ(recs)
        self.assertEqual(s["spots_emitted_total"], 2 * 4320)
        self.assertTrue(all(r["spots_emitted"] >= 0 for r in s["daily"]))

    def test_direct_counter_outage_credits_planned_overlap(self):
        # Later restart evidence registers the capped window under MAN-279.
        # The healthy left sample classifies [0, 60] as up even though the
        # next health check fails after the source outage has completed.
        for cap, delta, down, up in ((20, 20, 0, 40), (10, 20, 10, 40),
                                     (None, 20, 20, 40), (20, 5, 0, 40)):
            with self.subTest(cap=cap, delta=delta):
                note = {"v": 1, "kind": "note", "ts": 10, "note": "planned", "reason": "upgrade"}
                recs = make_ledger(days=120 / DAY, start=0, step=60, overrides={
                    1: {"healthz": 503, "source_down_s": {"soapy": float(delta)}},
                    2: {"start_time": 110},
                }, extra=[note] if cap is not None else [])
                s = summ(recs, interval_s=60, planned_window_max_s=cap or 20,
                         from_ts=0, to_ts=60, min_days=0.0001)
                self.assertEqual(s["down_s"], down)
                self.assertEqual(s["counter_down_s"], down)
                self.assertEqual(s["up_s"], up)
                self.assertEqual(s["unobserved_s"], 0)
                self.assertEqual(s["planned_excluded_s"], cap or 0)
                self.assertEqual(s["planned_windows"], [
                    {"start": "1970-01-01T00:00:10Z", "end": fn._iso(10 + cap), "s": cap}
                ] if cap is not None else [])
                self.assertEqual(s["source_outages"]["down_s"], delta)
                self.assertAlmostEqual(s["availability"], up / (60 - (cap or 0)))
                self.assertEqual(crit(s, "D-A")["pass"], down == 0)
                self.assertEqual(s["up_s"] + s["down_s"] + s["unobserved_s"],
                                 60 - s["planned_excluded_s"])

    def test_reassigned_counter_outage_credits_planned_overlap(self):
        # The unhealthy [60, 120] run consumes 60 of the 80 counter seconds.
        # Its 20-second remainder moves back into [0, 60] before accounting.
        for cap, down, counter in ((20, 60, 0), (10, 70, 10), (None, 80, 20)):
            with self.subTest(cap=cap):
                note = {"v": 1, "kind": "note", "ts": 10, "note": "planned", "reason": "upgrade"}
                recs = make_ledger(days=180 / DAY, start=0, step=60, overrides={
                    1: {"healthz": 503},
                    2: {"healthz": 503, "source_down_s": {"soapy": 80.0}},
                    3: {"start_time": 170},
                }, extra=[note] if cap is not None else [])
                s = summ(recs, interval_s=60, planned_window_max_s=cap or 20,
                         from_ts=0, to_ts=120)
                self.assertEqual(s["down_s"], down)
                self.assertEqual(s["counter_down_s"], counter)
                self.assertEqual(s["up_s"], 40)
                self.assertEqual(s["unobserved_s"], 0)
                self.assertEqual(s["planned_excluded_s"], cap or 0)
                self.assertEqual(s["planned_windows"], [
                    {"start": "1970-01-01T00:00:10Z", "end": fn._iso(10 + cap), "s": cap}
                ] if cap is not None else [])
                self.assertEqual(s["source_outages"]["down_s"], 80)
                self.assertAlmostEqual(s["availability"], 40 / (120 - (cap or 0)))
                self.assertEqual(s["up_s"] + s["down_s"] + s["unobserved_s"],
                                 120 - s["planned_excluded_s"])

    def test_counter_outage_with_cancelled_planned_note_counts_in_full(self):
        note = {"v": 1, "kind": "note", "ts": 10, "note": "planned", "reason": "cancelled"}
        recs = make_ledger(days=120 / DAY, start=0, step=60, overrides={
            1: {"healthz": 503, "source_down_s": {"soapy": 20.0}},
            2: {"source_down_s": {"soapy": 20.0}},
        }, extra=[note])
        s = summ(recs, interval_s=60, planned_window_max_s=20, from_ts=0, to_ts=60)
        self.assertEqual(s["planned_windows"], [])
        self.assertEqual(s["planned_excluded_s"], 0)
        self.assertEqual(s["restarts"], [])
        self.assertEqual(s["down_s"], 20)
        self.assertEqual(s["counter_down_s"], 20)
        self.assertEqual(s["source_outages"]["down_s"], 20)
        self.assertEqual(s["up_s"], 40)
        self.assertEqual(s["unobserved_s"], 0)
        self.assertAlmostEqual(s["availability"], 40 / 60)

    def test_planned_counter_overlap_report_passes_in_both_formats(self):
        note = {"v": 1, "kind": "note", "ts": 10, "note": "planned", "reason": "upgrade"}
        recs = make_ledger(days=120 / DAY, start=0, step=60, overrides={
            1: {"healthz": 503, "source_down_s": {"soapy": 20.0}},
            2: {"start_time": 110},
        }, extra=[note])
        for fmt in ("json", "markdown"):
            with self.subTest(format=fmt):
                r = self.report(recs, "--from", "1970-01-01T00:00:00Z",
                                "--to", "1970-01-01T00:01:00Z", "--interval-s", "60",
                                "--planned-window-max-s", "20", "--min-days", "0.0001",
                                "--format", fmt)
                self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
                if fmt == "json":
                    s = json.loads(r.stdout)
                    self.assertEqual(s["verdict"], "PASS")
                    self.assertTrue(crit(s, "D-A")["pass"])
                    self.assertEqual(s["availability"], 1.0)
                    self.assertEqual(s["up_s"], 40)
                    self.assertEqual(s["down_s"], 0)
                    self.assertEqual(s["counter_down_s"], 0)
                    self.assertEqual(s["planned_excluded_s"], 20)
                    self.assertEqual(s["source_outages"]["down_s"], 20)
                else:
                    self.assertIn("Availability: 100.00% (min 99.00%): PASS (D-A)", r.stdout)
                    self.assertIn("Up 40 s, down 0 s (of which 0 s from source-outage counters), "
                                  "unobserved 0 s", r.stdout)
                    self.assertIn("**Overall: PASS**", r.stdout)

    def test_sub_interval_outage_counted_from_counters(self):
        ov = {}
        for i in range(1000, 4321):
            ov[i] = {"source_outages": {"soapy": 2}, "source_down_s": {"soapy": 45.0}}
        recs = make_ledger(overrides=ov)
        s = summ(recs)
        self.assertEqual(s["source_outages"]["outages"], 2)
        self.assertAlmostEqual(s["source_outages"]["down_s"], 45.0)
        self.assertAlmostEqual(s["counter_down_s"], 45.0)
        self.assertAlmostEqual(s["down_s"], 45.0)
        r = self.report(recs)
        self.assertIn("Source outages: 2, down 45 s", r.stdout)

    def test_outage_spanning_unhealthy_samples_credits_counter_delta(self):
        # PRRT_kwDOTQvU8M6qh0kA: an outage from 100 s after sample 1000 to
        # 500 s after sample 1002 (1600 s) is seen unhealthy at 1001 and
        # 1002; its counter delta lands on the 1002 -> 1003 pair. Sampled
        # down covers (1001, 1003] = 1200 s; the other 400 s sit inside the
        # healthy-looking (1000, 1001] interval and must move to down.
        ov = {1001: {"healthz": 503, "source_health": {"soapy": 0}},
              1002: {"healthz": 503, "source_health": {"soapy": 0}}}
        for i in range(1003, 4321):
            ov[i] = {"source_outages": {"soapy": 1}, "source_down_s": {"soapy": 1600.0}}
        for i in (1001, 1002):
            ov[i]["source_outages"] = {"soapy": 1}
        recs = make_ledger(overrides=ov)
        s = summ(recs)
        self.assertAlmostEqual(s["down_s"], 1600.0)
        self.assertAlmostEqual(s["counter_down_s"], 400.0)
        self.assertAlmostEqual(s["availability"], 1 - 1600.0 / (30 * DAY))

    def test_outage_within_unhealthy_samples_not_double_counted(self):
        # A 1000 s outage fully inside the sampled-down (1001, 1003] span:
        # the 1200 s already counted down covers it, nothing moves.
        ov = {1001: {"healthz": 503, "source_health": {"soapy": 0}},
              1002: {"healthz": 503, "source_health": {"soapy": 0}}}
        for i in range(1003, 4321):
            ov[i] = {"source_outages": {"soapy": 1}, "source_down_s": {"soapy": 1000.0}}
        recs = make_ledger(overrides=ov)
        s = summ(recs)
        self.assertAlmostEqual(s["down_s"], 1200.0)
        self.assertAlmostEqual(s["counter_down_s"], 0.0)

    def gap_outage_ledger(self, delta=390, mixed=False):
        offsets = [0, 60, 120, 460, 520] if mixed else [0, 60, 400]
        recs = make_ledger(days=(len(offsets) - 1) * 60 / DAY, step=60)
        samples = [r for r in recs if r["kind"] == "sample"]
        for i, (sample, offset) in enumerate(zip(samples, offsets)):
            sample["ts"] = T0 + offset
            if 0 < i < len(samples) - 1:
                sample.update(healthz=503, source_health={"soapy": 0})
        samples[-1].update(source_down_s={"soapy": delta}, source_outages={"soapy": 1})
        recs[-1]["ts"] = T0 + offsets[-1] + 60
        recs[0]["reason"] = recs[-1]["reason"] = "MAN-292"
        return recs

    def assert_gap_buckets(self, summary, up, down, counter):
        self.assertAlmostEqual(summary["up_s"], up)
        self.assertAlmostEqual(summary["down_s"], down)
        self.assertAlmostEqual(summary["unobserved_s"], 340)
        self.assertAlmostEqual(summary["counter_down_s"], counter)
        self.assertAlmostEqual(
            summary["up_s"] + summary["down_s"] + summary["unobserved_s"],
            summary["window"]["span_s"] - summary["planned_excluded_s"])

    def test_outage_completing_across_long_gap_reconciles(self):
        recs = self.gap_outage_ledger()
        s = summ(recs, interval_s=60, min_days=0.001, min_availability=0.20)
        self.assert_gap_buckets(s, up=70, down=50, counter=50)
        self.assertAlmostEqual(s["availability"], 70 / 460)
        self.assertEqual(s["source_outages"]["down_s"], 390)
        self.assertFalse(crit(s, "D-A")["pass"])
        self.assertEqual(s["verdict"], "FAIL")
        # The excess belongs to the preceding healthy interval; the gap
        # itself remains unobserved, even when reporting only that interval.
        before = summ(recs, interval_s=60, from_ts=T0, to_ts=T0 + 60)
        self.assertEqual((before["up_s"], before["down_s"]), (10, 50))

    def test_long_gap_outage_report_json_and_markdown(self):
        recs = self.gap_outage_ledger()
        for fmt in ("json", "markdown"):
            with self.subTest(format=fmt):
                r = self.report(recs, "--interval-s", "60", "--min-days", "0.001",
                                "--min-availability", "0.20", "--format", fmt)
                self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
                self.assertEqual(r.stderr, "")
                if fmt == "json":
                    s = json.loads(r.stdout)
                    self.assert_gap_buckets(s, up=70, down=50, counter=50)
                    self.assertAlmostEqual(s["availability"], 70 / 460)
                    self.assertEqual(s["source_outages"]["down_s"], 390)
                    self.assertFalse(crit(s, "D-A")["pass"])
                    self.assertEqual(s["verdict"], "FAIL")
                else:
                    self.assertIn("**Overall: FAIL**", r.stdout)
                    self.assertIn("Availability: 15.22% (min 20.00%): FAIL (D-A)", r.stdout)
                    self.assertIn("Up 70 s, down 50 s (of which 50 s from source-outage counters), "
                                  "unobserved 340 s", r.stdout)
                    self.assertIn("Source outages: 1, down 390 s", r.stdout)

    def test_outage_covered_by_long_gap_not_double_counted(self):
        for delta in (300, 340):
            with self.subTest(delta=delta):
                s = summ(self.gap_outage_ledger(delta), interval_s=60)
                self.assert_gap_buckets(s, up=120, down=0, counter=0)

    def test_overlapping_source_outages_inside_a_gap_are_not_backdated(self):
        # Two inputs each report a completed 200 s outage wholly inside the
        # 340 s gap: their 400 s sum exceeds the gap, but no wall-clock
        # second of it precedes the gap (MAN-292 review).
        recs = self.gap_outage_ledger()
        samples = [r for r in recs if r["kind"] == "sample"]
        for sample in samples:
            sample["source_down_s"] = {"soapy": 0, "kiwi": 0}
            sample["source_outages"] = {"soapy": 0, "kiwi": 0}
        samples[-1].update(source_down_s={"soapy": 200, "kiwi": 200},
                           source_outages={"soapy": 1, "kiwi": 1})
        s = summ(recs, interval_s=60)
        self.assert_gap_buckets(s, up=120, down=0, counter=0)
        # One source past the gap backdates only its own excess.
        samples[-1].update(source_down_s={"soapy": 390, "kiwi": 200})
        s = summ(recs, interval_s=60, min_days=0.001, min_availability=0.20)
        self.assert_gap_buckets(s, up=70, down=50, counter=50)

    def test_successive_gap_recoveries_union_their_backdated_excess(self):
        # Samples at 0, 60, 400 and 740 s; both inputs fail at 10 s, A
        # recovers in the first gap (390 s), B in the second (730 s). Both
        # recoveries backdate the same 50 s into (0, 60]: it is down once
        # (MAN-292 review round 3).
        recs = make_ledger(days=3 * 60 / DAY, step=60)
        samples = [r for r in recs if r["kind"] == "sample"]
        for i, (sample, offset) in enumerate(zip(samples, (0, 60, 400, 740))):
            sample["ts"] = T0 + offset
            sample["source_down_s"] = {"a": 0, "b": 0}
            sample["source_outages"] = {"a": 0, "b": 0}
            if i in (1, 2):
                sample.update(healthz=503, source_health={"a": 0, "b": 0})
        samples[2].update(source_down_s={"a": 390, "b": 0}, source_outages={"a": 1, "b": 0},
                          source_health={"a": 1, "b": 0})
        samples[3].update(source_down_s={"a": 390, "b": 730}, source_outages={"a": 1, "b": 1})
        recs[-1]["ts"] = T0 + 800
        s = summ(recs, interval_s=60)
        self.assertAlmostEqual(s["unobserved_s"], 680)
        self.assertAlmostEqual(s["down_s"], 50)
        self.assertAlmostEqual(s["counter_down_s"], 50)
        # (0, 60] keeps 10 s; (740, 800] up to the end note is healthy.
        self.assertAlmostEqual(s["up_s"], 70)

    def test_outage_reconciles_through_mixed_down_and_gap_run(self):
        for delta, extra in ((510, 50), (460, 0)):
            with self.subTest(delta=delta):
                s = summ(self.gap_outage_ledger(delta, mixed=True), interval_s=60)
                self.assert_gap_buckets(s, up=120 - extra, down=120 + extra, counter=extra)

    def test_long_gap_reconciliation_stops_at_process_boundaries(self):
        for mixed in (False, True):
            # Include both gap endpoints, the preceding up pair, and the
            # short down pairs on either side of the gap in the mixed run.
            for index in range(5 if mixed else 3):
                for identity in (None, T0 - 1):
                    with self.subTest(mixed=mixed, index=index, identity=identity):
                        recs = self.gap_outage_ledger(510 if mixed else 390, mixed=mixed)
                        samples = [r for r in recs if r["kind"] == "sample"]
                        if identity is None:
                            samples[index].pop("start_time")
                        else:
                            samples[index]["start_time"] = identity
                        s = summ(recs, interval_s=60)
                        self.assertEqual(s["counter_down_s"], 0)
                        self.assertEqual(s["unobserved_s"], 340)
                        self.assertAlmostEqual(s["up_s"] + s["down_s"] + s["unobserved_s"],
                                               s["window"]["span_s"] - s["planned_excluded_s"])

    def test_long_gap_missing_or_decreasing_counters_add_no_down_time(self):
        for previous, current in ((None, 390), (0, None), (400, 390)):
            with self.subTest(previous=previous, current=current):
                recs = self.gap_outage_ledger()
                samples = [r for r in recs if r["kind"] == "sample"]
                for sample, value in zip(samples, (previous, previous, current)):
                    if value is None:
                        sample.pop("source_down_s")
                    else:
                        sample["source_down_s"] = {"soapy": value}
                self.assert_gap_buckets(summ(recs, interval_s=60), up=120, down=0, counter=0)

    def test_long_gap_excess_delta_is_capped_to_preceding_healthy_time(self):
        s = summ(self.gap_outage_ledger(1000), interval_s=60)
        self.assert_gap_buckets(s, up=60, down=60, counter=60)

    def test_aggregator_fraction_below_95_fails_d_b(self):
        ov = {i: {"telnet_clients": 0} for i in range(0, 4321, 10)}  # 10% without
        recs = make_ledger(overrides=ov)
        s = summ(recs)
        self.assertLess(s["aggregator_fraction"], 0.95)
        self.assertFalse(crit(s, "D-B")["pass"])
        r = self.report(recs)
        self.assertEqual(r.returncode, 1)
        self.assertIn("FAIL (D-B)", r.stdout)

    def test_truncated_last_line_tolerated(self):
        recs = make_ledger()
        r = self.report(recs, tail=b'{"v":1,"kind":"sample","ts":17')
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("unparseable ledger lines: 1", r.stdout)

    def test_corrupt_interior_line_fails_integrity(self):
        # a torn write followed by a restart's append leaves a bad line mid-ledger
        recs = make_ledger()
        write_ledger(self.ledger, recs[:500])
        with open(self.ledger, "ab") as f:
            f.write(b'{"v":1,"kind":"sample","ts":17{"v":1}\n')
            for rec in recs[500:]:
                f.write(json.dumps(rec).encode() + b"\n")
        r = run_cli("report", "--ledger", self.ledger, "--interval-s", str(IV))
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("unparseable ledger lines: 1 (1 not a torn final line)", r.stdout)
        self.assertIn("FAIL (integrity)", r.stdout)

    def test_span_starts_at_start_note_and_ends_at_end_note(self):
        recs = make_ledger(days=10)
        recs.append({"v": 1, "kind": "note", "ts": T0 + DAY + 0.5, "note": "start", "reason": "restart clock"})
        s = summ(recs, min_days=1)
        self.assertEqual(s["window"]["start"], T0 + DAY + 0.5)
        self.assertEqual(s["window"]["end"], T0 + 10 * DAY)
        self.assertEqual(s["warnings"], [])
        # fallback: no notes -> first/last sample, with warnings
        s2 = summ(make_ledger(days=10, start_note=False, end_note=False), min_days=1)
        self.assertEqual(s2["window"]["start"], T0)
        self.assertEqual(s2["window"]["end"], T0 + 10 * DAY)
        self.assertTrue(any("no start note" in w for w in s2["warnings"]))
        self.assertTrue(any("no end note" in w for w in s2["warnings"]))

    def test_recorded_vs_emitted_spot_coverage(self):
        # 100 emitted spots over the span; 98 recorded
        ov = {i: {"spots_inc": 0} for i in range(1, 4321)}
        for i in range(1, 101):
            ov[i * 40] = {"spots_inc": 1}
        recs = make_ledger(overrides=ov)
        spots_dir = os.path.join(self.tmp.name, "spots")
        os.makedirs(spots_dir)
        with open(os.path.join(spots_dir, "spots-2026-01-02.jsonl"), "wb") as f:
            for k in range(98):
                f.write(spot_line("W1AW", int(T0 + DAY + 60 * k)) + b"\n")
        s = summ(recs, recorded_by_day=fn.load_recorded_spots(spots_dir))
        self.assertEqual(s["spots_emitted_total"], 100)
        self.assertEqual(s["spots_recorded_total"], 98)
        self.assertTrue(any("coverage 98.0%" in w for w in s["warnings"]))
        r = self.report(recs, "--spots-dir", spots_dir, "--min-days", "1")
        self.assertIn("WARNING: spot archive coverage 98.0%", r.stdout)
        # Not a report criterion; Stage 1's D-I gate takes the missed count
        # instead (PRRT_kwDOTQvU8M6qktNv).
        self.assertNotIn("coverage", " ".join(c["name"] for c in s["criteria"]))
        self.assertEqual(s["spots_missed"], 2)
        self.assertIn("record-spots missed 2 spots; for Stage 1 (D-I) pass --missed-spots 2",
                      " ".join(s["warnings"]))
        self.assertIn("Spots missed by the recorder: 2 (Stage 1: shadow-compare.py --missed-spots 2)",
                      r.stdout)

    def test_spots_missed_counts_the_post_window_tail(self):
        # PRRT_kwDOTQvU8M6qlOc0: --to falls between scrapes; 3 spots emitted
        # after the last in-window sample show only on the first sample
        # after the window, and the recorder missed them.
        ov = {i: {"spots_inc": 0} for i in range(1, 145)}
        ov[144] = {"spots_inc": 3}
        recs = make_ledger(days=1, end_note=False, overrides=ov)
        s = summ(recs, from_ts=T0, to_ts=T0 + 143 * IV + 300, recorded_by_day={})
        self.assertEqual(s["spots_emitted_total"], 0)
        self.assertEqual(s["spots_missed"], 3)
        self.assertFalse(s["spots_missed_incomplete"])
        self.assertTrue(s["integrity"]["pass"])

    def test_no_post_window_sample_makes_spots_missed_incomplete(self):
        # PRRT_kwDOTQvU8M6qmtCB (MAN-291): report runs at END, before the
        # first scrape after --to. The 3 spots the recorder missed after the
        # last in-window sample are on no sample yet, so spots_missed must
        # not read 0 (a GO): it is incomplete and ledger integrity fails.
        ov = {i: {"spots_inc": 0} for i in range(1, 145)}
        ov[144] = {"spots_inc": 3}
        to = T0 + 143 * IV + 300
        recs = [r for r in make_ledger(days=1, end_note=False, overrides=ov) if r["ts"] <= to]
        s = summ(recs, from_ts=T0, to_ts=to, recorded_by_day={})
        self.assertIsNone(s["spots_missed"])
        self.assertTrue(s["spots_missed_incomplete"])
        self.assertFalse(s["spots_missed_indeterminate"])
        self.assertTrue(s["integrity"]["missing_post_window_sample"])
        self.assertFalse(s["integrity"]["pass"])
        self.assertEqual(s["verdict"], "FAIL")
        self.assertTrue(any("no reachable sample after the window end (2026-01-01T23:55:00Z) yet" in w
                            and "(2026-01-01T23:50:00Z)" in w for w in s["warnings"]))
        # A post-window sample without manta_spots_total cannot count the tail either.
        late = dict(make_ledger(days=1, end_note=False, overrides=ov)[-1], spots_total=None)
        self.assertTrue(summ(recs + [late], from_ts=T0, to_ts=to,
                             recorded_by_day={})["spots_missed_incomplete"])
        # Without --spots-dir nothing needs the tail, so integrity holds.
        s = summ(recs, from_ts=T0, to_ts=to)
        self.assertFalse(s["spots_missed_incomplete"])
        self.assertTrue(s["integrity"]["pass"])
        spots_dir = os.path.join(self.tmp.name, "spots")
        os.makedirs(spots_dir)
        frm, end = fn._iso(T0), "2026-01-01T23:55:00Z"
        r = self.report(recs, "--spots-dir", spots_dir, "--from", frm, "--to", end, "--min-days", "1")
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("Spots missed by the recorder: incomplete", r.stdout)
        self.assertIn("- Ledger integrity: no reachable sample after the window end yet "
                      "(see Ledger integrity): FAIL (integrity)", r.stdout)
        r = self.report(recs, "--spots-dir", spots_dir, "--from", frm, "--to", end, "--min-days", "1",
                        "--format", "json")
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        out = json.loads(r.stdout)
        self.assertIsNone(out["spots_missed"])
        self.assertTrue(out["spots_missed_incomplete"])
        self.assertTrue(out["integrity"]["missing_post_window_sample"])
        self.assertFalse(out["integrity"]["pass"])

    def test_first_post_window_sample_without_counters_is_incomplete(self):
        # PR #376 review: the first reachable scrape after --to lacks a
        # counter. The next one also counts the 5 spots emitted after the
        # window, which the archive (cut at --to) leaves out, so using it
        # would report them as missed. The tail stays incomplete instead.
        ov = {i: {"spots_inc": 0} for i in range(1, 146)}
        ov[144] = {"spots_inc": 3}
        ov[145] = {"spots_inc": 5}
        full = make_ledger(days=145 * IV / DAY, end_note=False, overrides=ov)
        to = T0 + 143 * IV + 300
        for key, metric in (("spots_total", "manta_spots_total"),
                            ("start_time", "manta_start_time_seconds")):
            recs = [dict(r, **{key: None}) if r["ts"] == T0 + 144 * IV else r for r in full]
            s = summ(recs, from_ts=T0, to_ts=to, recorded_by_day={})
            self.assertIsNone(s["spots_missed"], key)
            self.assertTrue(s["spots_missed_incomplete"])
            self.assertFalse(s["integrity"]["missing_post_window_sample"])
            self.assertTrue(s["integrity"]["post_window_sample_missing_metrics"])
            self.assertFalse(s["integrity"]["pass"])
            self.assertTrue(any("the first reachable sample after the window end (2026-01-01T23:55:00Z), "
                                "at 2026-01-02T00:00:00Z, lacks %s" % metric in w for w in s["warnings"]))
            md = fn.render_markdown(s)
            self.assertIn("Spots missed by the recorder: incomplete, the first reachable sample after "
                          "the window end lacks a required metric", md)
            self.assertIn("- Ledger integrity: the first sample after the window end lacks a required "
                          "metric (see Ledger integrity): FAIL (integrity)", md)

    def test_end_note_between_scrapes_waits_for_the_next_sample(self):
        # The day-30 path: `note --kind end`, then report with no --to.
        ov = {i: {"spots_inc": 0} for i in range(1, 145)}
        ov[144] = {"spots_inc": 3}
        full = make_ledger(days=1, end_note=False, overrides=ov)
        note = {"v": 1, "kind": "note", "ts": T0 + 143 * IV + 300, "note": "end", "reason": "day 30"}
        early = [r for r in full if r["ts"] <= note["ts"]] + [note]
        s = summ(early, recorded_by_day={})
        self.assertTrue(s["spots_missed_incomplete"])
        self.assertFalse(s["integrity"]["pass"])
        s = summ(full + [note], recorded_by_day={})
        self.assertFalse(s["spots_missed_incomplete"])
        self.assertEqual(s["spots_missed"], 3)

    def test_sample_at_window_end_needs_no_post_window_sample(self):
        # MAN-291 scenario 3: the last in-window sample sits on --to, so
        # there is no tail. Spots and a restart after --to are outside the
        # window and must not reach spots_missed.
        ov = {i: {"spots_inc": 0} for i in range(1, 145)}
        ov[144] = {"spots_inc": 3, "start_time": T0 + 143 * IV + 100}
        full = make_ledger(days=1, end_note=False, overrides=ov)
        to = T0 + 143 * IV
        for recs in ([r for r in full if r["ts"] <= to], full):
            s = summ(recs, from_ts=T0, to_ts=to, recorded_by_day={})
            self.assertEqual(s["spots_missed"], 0)
            self.assertFalse(s["spots_missed_incomplete"])
            self.assertFalse(s["spots_missed_indeterminate"])
            self.assertTrue(s["integrity"]["pass"])
        # The default window ends at the last sample, which is reachable here.
        s = summ([r for r in full if r["ts"] <= to], recorded_by_day={})
        self.assertFalse(s["spots_missed_incomplete"])

    def test_indeterminate_outranks_incomplete(self):
        # A restart in the window is final; the missing tail still fails integrity.
        ov = {i: {"spots_inc": 0} for i in range(1, 145)}
        ov[50] = {"spots_inc": 0, "start_time": T0 + 49 * IV + 300}
        to = T0 + 143 * IV + 300
        recs = [r for r in make_ledger(days=1, end_note=False, overrides=ov) if r["ts"] <= to]
        s = summ(recs, from_ts=T0, to_ts=to, recorded_by_day={})
        self.assertTrue(s["spots_missed_indeterminate"])
        self.assertTrue(s["spots_missed_incomplete"])
        self.assertFalse(s["integrity"]["pass"])
        md = fn.render_markdown(s)
        self.assertIn("Spots missed by the recorder: indeterminate", md)
        self.assertIn("no reachable sample after the window end yet", md)

    def test_restart_makes_spots_missed_indeterminate(self):
        # PRRT_kwDOTQvU8M6qo5Ff, Codex's example: 20 spots emitted and
        # recorded, then 3 more the recorder missed and a restart before the
        # next scrape. The new process's manta_spots_total starts at 0, so
        # the 3 vanish from the emitted count; spots_missed must not read 0
        # (a 0/20 GO) but indeterminate, so D-I fails closed.
        ov = {i: {"spots_inc": 1 if 1 <= i <= 20 else 0} for i in range(0, 145)}
        ov[21] = {"spots_inc": 0, "start_time": T0 + 20 * IV + 300}
        recs = make_ledger(days=1, overrides=ov)
        s = summ(recs, recorded_by_day={"2026-01-01": 20})
        self.assertEqual(len(s["restarts"]), 1)
        self.assertEqual(s["spots_emitted_total"], 20)
        self.assertIsNone(s["spots_missed"])
        self.assertTrue(s["spots_missed_indeterminate"])
        self.assertTrue(any("indeterminate" in w and "cannot GO" in w for w in s["warnings"]))
        spots_dir = os.path.join(self.tmp.name, "spots")
        os.makedirs(spots_dir)
        with open(os.path.join(spots_dir, "spots-2026-01-01.jsonl"), "wb") as f:
            for k in range(20):
                f.write(spot_line("W1AW", int(T0 + 60 * k + 30)) + b"\n")
        r = self.report(recs, "--spots-dir", spots_dir, "--min-days", "1")
        self.assertIn("Spots missed by the recorder: indeterminate", r.stdout)
        self.assertIn("--missed-spots indeterminate; D-I cannot GO", r.stdout)

    def test_no_sample_before_window_start_makes_spots_missed_indeterminate(self):
        # PRRT_kwDOTQvU8M6qtQQX, Codex's example: the start note lands
        # before the first sample; 3 spots the recorder missed are emitted
        # before that sample, then 20 recorded ones. With no baseline the
        # first sample's counter (3) is never differenced, so spots_missed
        # read 0 (a 0/20 GO); it must be indeterminate.
        ov = {i: {"spots_inc": 1 if 1 <= i <= 20 else 0} for i in range(0, 145)}
        recs = make_ledger(days=1, start_note=False, overrides=ov)
        for r in recs:
            if r["kind"] == "sample":
                r["spots_total"] += 3
        start = T0 - 120.0
        s = summ(recs, from_ts=start, to_ts=T0 + DAY, recorded_by_day={"2026-01-01": 20})
        self.assertEqual(s["restarts"], [])
        self.assertIsNone(s["spots_missed"])
        self.assertTrue(s["spots_missed_indeterminate"])
        self.assertTrue(any("no reachable sample at or before the window start" in w
                            for w in s["warnings"]))
        self.assertAlmostEqual(s["unobserved_s"], 120.0)

    def test_no_restart_keeps_spots_missed_a_count(self):
        ov = {i: {"spots_inc": 1 if 1 <= i <= 20 else 0} for i in range(0, 145)}
        s = summ(make_ledger(days=1, overrides=ov), recorded_by_day={"2026-01-01": 20})
        self.assertEqual(s["spots_missed"], 0)
        self.assertFalse(s["spots_missed_indeterminate"])

    def test_spots_missed_absent_without_spots_dir(self):
        s = summ(make_ledger(days=1))
        self.assertIsNone(s["spots_missed"])

    def test_recorded_spots_skip_out_of_range_timestamps(self):
        spots_dir = os.path.join(self.tmp.name, "spots")
        os.makedirs(spots_dir)
        with open(os.path.join(spots_dir, "spots-2026-01-02.jsonl"), "wb") as f:
            f.write(b'{"timestamp": 1e20, "dxCall": "W1AW", "frequency": 14025000}\n')
            f.write(b'{"timestamp": NaN, "dxCall": "W1AW", "frequency": 14025000}\n')
            f.write(spot_line("W1AW", int(T0 + DAY)) + b"\n")
        self.assertEqual(sum(fn.load_recorded_spots(spots_dir).values()), 1)

    def test_builds_listed(self):
        ov = {i: {"git_sha": "bbb222", "start_time": T0 + 2000 * IV - 5} for i in range(2000, 4321)}
        note = {"v": 1, "kind": "note", "ts": T0 + 1999 * IV + 1, "note": "planned", "reason": "upgrade"}
        recs = make_ledger(overrides=ov, extra=[note])
        s = summ(recs)
        self.assertEqual([b["git_sha"] for b in s["builds"]], ["aaa111", "bbb222"])
        r = self.report(recs)
        self.assertLess(r.stdout.index("aaa111"), r.stdout.index("bbb222"))

    def test_json_format(self):
        recs = make_ledger(skip=set(range(1001, 1060)))
        r = self.report(recs, "--format", "json")
        self.assertEqual(r.returncode, 1)
        out = json.loads(r.stdout)
        s = summ(recs)
        self.assertEqual(out["verdict"], "FAIL")
        self.assertAlmostEqual(out["availability"], s["availability"])
        self.assertAlmostEqual(out["aggregator_fraction"], s["aggregator_fraction"])
        self.assertEqual(out["spots_emitted_total"], s["spots_emitted_total"])
        self.assertEqual([c["pass"] for c in out["criteria"]], [c["pass"] for c in s["criteria"]])

    def test_from_to_window(self):
        recs = make_ledger(skip=set(range(1001, 1060)))  # gap on day 7
        frm = datetime(2026, 1, 2, tzinfo=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        to = datetime(2026, 1, 3, tzinfo=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        r = self.report(recs, "--from", frm, "--to", to, "--min-days", "1", "--format", "json")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        out = json.loads(r.stdout)
        self.assertAlmostEqual(out["window"]["span_days"], 1.0)
        self.assertAlmostEqual(out["availability"], 1.0)
        self.assertEqual(out["spots_emitted_total"], int(DAY / IV))
        # the same ledger over its whole span fails D-A
        self.assertEqual(self.report(recs).returncode, 1)

    def test_bad_from_is_usage_error(self):
        r = self.report(make_ledger(days=1), "--from", "yesterday")
        self.assertEqual(r.returncode, 2)

    def test_non_finite_or_out_of_range_thresholds_are_usage_errors(self):
        recs = make_ledger(days=1)
        for flag, value in (("--min-days", "nan"), ("--min-days", "inf"), ("--min-days", "-1"),
                            ("--interval-s", "nan"), ("--interval-s", "inf"), ("--interval-s", "1e308"),
                            ("--interval-s", "0"), ("--min-availability", "nan"),
                            ("--min-availability", "1.5"), ("--min-aggregator", "nan"),
                            ("--min-aggregator", "-0.1"), ("--planned-window-max-s", "inf"),
                            ("--planned-window-max-s", "nan"), ("--planned-window-max-s", "-1")):
            with self.subTest(flag=flag, value=value):
                r = self.report(recs, flag, value)
                self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
                self.assertNotIn("PASS", r.stdout)

    def test_missing_ledger_is_usage_error(self):
        r = run_cli("report", "--ledger", os.path.join(self.tmp.name, "nope.jsonl"))
        self.assertEqual(r.returncode, 2)


# ---------------------------------------------------------------------------
# digest: run health (MAN-692)


def _at(day, hour=0, minute=0):
    return datetime(2026, 1, day, hour, minute, tzinfo=timezone.utc).timestamp()


H_START = _at(1, 6)
H_END = _at(8, 6)
H_RESTART = _at(4, 2, 55)
WEEK_RSS = {"2026-01-01": 200000, "2026-01-02": 204000, "2026-01-03": 208000, "2026-01-04": 212000,
            "2026-01-05": 220000, "2026-01-06": 220002, "2026-01-07": 230000, "2026-01-08": 240000}
RESTART_RSS = {"2026-01-04": 150000, "2026-01-05": 160000, "2026-01-06": 170000, "2026-01-07": 166000,
               "2026-01-08": 171000}
# (radio, sample the outage counter rises on, sample the down-seconds counter
# rises on, seconds, [first, last] sample with health 0)
H_OUTAGES = (
    ("radio-a", _at(2, 10), _at(2, 10, 10), 120.0, None),
    ("radio-a", _at(3, 23), _at(4, 1), 7200.0, (_at(3, 23), _at(4, 0, 50))),
    ("radio-b", _at(5, 12), _at(6, 18), 108000.0, (_at(5, 12), _at(6, 17, 50))),
    ("radio-b", _at(7, 20, 10), None, 0.0, (_at(7, 20, 10), H_END)),
)


def make_health_ledger(restart=False, rss=True, extra=None):
    """The MAN-692 week: 600 s samples from 2026-01-01T06:00Z to
    2026-01-08T06:00Z inclusive (1009), two radios, four outages, memory by UTC
    day. With `restart`, a new process (started 2026-01-04T02:55Z) takes the
    samples from 2026-01-04T03:00Z, its counters rebuilt from 0."""
    recs = []
    n = int(round((H_END - H_START) / IV)) + 1
    for i in range(n):
        ts = H_START + i * IV
        new = restart and ts >= _at(4, 3)
        health = {"radio-a": 1, "radio-b": 1}
        outages = {"radio-a": 0, "radio-b": 0}
        down = {"radio-a": 0.0, "radio-b": 0.0}
        for radio, out_ts, down_ts, secs, zero in H_OUTAGES:
            if zero is not None and zero[0] <= ts <= zero[1]:
                health[radio] = 0
            if new and out_ts < H_RESTART:
                continue  # the old process's outage: not in the new process's counters
            if ts >= out_ts:
                outages[radio] += 1
            if down_ts is not None and ts >= down_ts:
                down[radio] += secs
        rec = {"v": 1, "kind": "sample", "ts": ts, "reachable": True, "healthz": 200,
               "start_time": H_RESTART if new else H_START - 5.0, "spots_total": i,
               "telnet_clients": 1, "source_health": health, "source_outages": outages,
               "source_down_s": down, "missing": []}
        rec["rss_kb"] = (RESTART_RSS if new else WEEK_RSS)[fn._utc_day(ts)] if rss else None
        recs.append(rec)
    recs.extend(extra or [])
    return recs


WEEK_DIGEST = """### Run health (last 7 days)

UTC days 2026-01-01 to 2026-01-07, from ledger samples up to 2026-01-08T06:00:00Z.

| Radio | UTC day | Full day | Gap (s) | Reconnects | Memory (kB) | vs first day |
| --- | --- | --- | ---: | ---: | ---: | --- |
| radio-a | 2026-01-01 | no | 0 | 0 | 200000 | baseline |
| radio-a | 2026-01-02 | yes | 120 | 1 | 204000 | +2.00% |
| radio-a | 2026-01-03 | yes | 3600 | 1 | 208000 | +4.00% |
| radio-a | 2026-01-04 | yes | 3600 | 0 | 212000 | +6.00% |
| radio-a | 2026-01-05 | yes | 0 | 0 | 220000 | +10.00% |
| radio-a | 2026-01-06 | yes | 0 | 0 | 220002 | +10.01% flagged |
| radio-a | 2026-01-07 | yes | 0 | 0 | 230000 | +15.00% flagged |
| radio-b | 2026-01-01 | no | 0 | 0 | 200000 | baseline |
| radio-b | 2026-01-02 | yes | 0 | 0 | 204000 | +2.00% |
| radio-b | 2026-01-03 | yes | 0 | 0 | 208000 | +4.00% |
| radio-b | 2026-01-04 | yes | 0 | 0 | 212000 | +6.00% |
| radio-b | 2026-01-05 | yes | 43200 | 1 | 220000 | +10.00% |
| radio-b | 2026-01-06 | yes | 64800 | 0 | 220002 | +10.01% flagged |
| radio-b | 2026-01-07 | yes | 0 | 1 | 230000 | +15.00% flagged |

Gap is seconds down from manta_source_down_seconds_total, placed on the days each outage covered. Reconnects counts drops from manta_source_outages_total. Memory is the manta process's median VmRSS for the day, shared by every radio it runs.
Memory baseline: 2026-01-01, 200000 kB, the first UTC day in the ledger of the manta process started 2026-01-01T05:59:55Z.
Flagged (memory more than 10% over the baseline): 2026-01-06 (+10.01%), 2026-01-07 (+15.00%).
Restarts: none.
Down at the newest sample: radio-b, first seen down 2026-01-07T20:10:00Z. Its gap seconds count on the day the outage ends.
"""


class RunHealthDigestTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def write(self, recs, name="ledger.jsonl", tail=b""):
        path = os.path.join(self.tmp.name, name)
        write_ledger(path, recs, tail)
        return path

    def digest(self, recs, *argv):
        return run_cli("digest", "--ledger", self.write(recs), *argv)

    @staticmethod
    def cells(rh):
        return {(r["radio"], r["day"]): r for r in rh["rows"]}

    def test_week_digest_matches_the_reviewed_section(self):
        r = self.digest(make_health_ledger())
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.stdout, WEEK_DIGEST)
        self.assertEqual(r.stderr, "")

    def test_week_reports_each_radio_each_day(self):
        rh = fn.run_health(make_health_ledger())
        self.assertEqual(rh["state"], "ok")
        days = ["2026-01-0%d" % d for d in range(1, 8)]
        self.assertEqual(rh["shown_days"], days)
        got = [(r["radio"], r["day"], r["gap_s"], r["reconnects"], r["memory_kb"]) for r in rh["rows"]]
        mem = [WEEK_RSS[d] for d in days]
        gap_a = [0, 120, 3600, 3600, 0, 0, 0]
        rec_a = [0, 1, 1, 0, 0, 0, 0]
        gap_b = [0, 0, 0, 0, 43200, 64800, 0]
        rec_b = [0, 0, 0, 0, 1, 0, 1]
        want = ([("radio-a", d, g, c, m) for d, g, c, m in zip(days, gap_a, rec_a, mem)]
                + [("radio-b", d, g, c, m) for d, g, c, m in zip(days, gap_b, rec_b, mem)])
        self.assertEqual(got, want)
        self.assertEqual([r["full_day"] for r in rh["rows"]][:7], [False] + [True] * 6)

    def test_memory_flag_is_strictly_more_than_ten_percent(self):
        rh = fn.run_health(make_health_ledger())
        c = self.cells(rh)
        self.assertEqual(rh["baseline"], {"day": "2026-01-01", "memory_kb": 200000,
                                          "start_time": H_START - 5.0})
        exact = c[("radio-a", "2026-01-05")]
        self.assertEqual((exact["memory_kb"], exact["growth_hundredths"], exact["flagged"]), (220000, 1000, False))
        over = c[("radio-a", "2026-01-06")]
        self.assertEqual((over["memory_kb"], over["growth_hundredths"], over["flagged"]), (220002, 1001, True))
        self.assertEqual(rh["flagged_days"], [("2026-01-06", 1001), ("2026-01-07", 1500)])
        self.assertEqual(fn._fmt_growth(1000), "+10.00%")
        self.assertEqual(fn._fmt_growth(1001), "+10.01%")
        self.assertEqual(fn._fmt_growth(-150), "-1.50%")
        out = fn.render_run_health(rh, 7)
        self.assertIn("| radio-a | 2026-01-05 | yes | 0 | 0 | 220000 | +10.00% |\n", out)
        self.assertIn("| radio-a | 2026-01-06 | yes | 0 | 0 | 220002 | +10.01% flagged |\n", out)
        self.assertEqual(out.count("Flagged ("), 1)
        self.assertIn("Flagged (memory more than 10% over the baseline): 2026-01-06 (+10.01%), "
                      "2026-01-07 (+15.00%).\n", out)

    def test_outage_seconds_are_placed_on_the_days_they_covered(self):
        rh = fn.run_health(make_health_ledger())
        c = self.cells(rh)
        self.assertEqual(c[("radio-b", "2026-01-05")]["gap_s"], 43200)
        self.assertEqual(c[("radio-b", "2026-01-06")]["gap_s"], 64800)
        self.assertEqual(c[("radio-a", "2026-01-03")]["gap_s"], 3600)
        self.assertEqual(c[("radio-a", "2026-01-04")]["gap_s"], 3600)
        for radio, by_day in rh["gap_s_by_day"].items():
            for day, secs in by_day.items():
                self.assertLessEqual(secs, DAY, (radio, day))
        acc = {}
        fn._place_seconds(_at(5, 12), _at(6, 18), acc)
        self.assertEqual(acc, {"2026-01-05": 43200.0, "2026-01-06": 64800.0})

    def test_count_on_a_midnight_sample_credits_the_previous_day(self):
        recs = []
        t = _at(1)
        while t <= _at(4):
            outages = 1 if t >= _at(3) else 0
            down = 300.0 if t >= _at(3, 0, 10) else 0.0
            recs.append({"v": 1, "kind": "sample", "ts": t, "reachable": True, "healthz": 200,
                         "start_time": _at(1) - 5.0, "source_health": {"radio-a": 1},
                         "source_outages": {"radio-a": outages}, "source_down_s": {"radio-a": down},
                         "rss_kb": 1000})
            t += IV
        rh = fn.run_health(recs)
        self.assertEqual(rh["shown_days"], ["2026-01-01", "2026-01-02", "2026-01-03"])
        self.assertEqual(rh["reconnects_by_day"], {"radio-a": {"2026-01-02": 1}})
        self.assertEqual(rh["gap_s_by_day"], {"radio-a": {"2026-01-03": 300.0}})
        self.assertEqual(fn._day_of_interval_end(_at(3)), "2026-01-02")
        self.assertEqual(fn._day_of_interval_end(_at(3) + 1), "2026-01-03")

    def test_daily_totals_reconcile_with_report_source_outages(self):
        for restart in (False, True):
            with self.subTest(restart=restart):
                recs = make_health_ledger(restart=restart)
                rh = fn.run_health(recs)
                by_source = summ(recs)["source_outages"]["by_source"]
                self.assertEqual(set(rh["gap_s_by_day"]), set(by_source))
                for radio, e in by_source.items():
                    self.assertEqual(sum(rh["gap_s_by_day"][radio].values()), e["down_s"], radio)
                    self.assertEqual(sum(rh["reconnects_by_day"].get(radio, {}).values()), e["outages"], radio)
        rh = fn.run_health(make_health_ledger())
        self.assertEqual(sum(rh["gap_s_by_day"]["radio-a"].values()), 7320)
        self.assertEqual(sum(rh["reconnects_by_day"]["radio-a"].values()), 2)
        self.assertEqual(sum(rh["gap_s_by_day"]["radio-b"].values()), 108000)
        self.assertEqual(sum(rh["reconnects_by_day"]["radio-b"].values()), 2)

    def test_restart_starts_a_new_memory_baseline(self):
        r = self.digest(make_health_ledger(restart=True), "--node", "shack")
        self.assertEqual(r.returncode, 0, r.stderr)
        out = r.stdout
        self.assertTrue(out.startswith("### Run health: shack (last 7 days)\n\n"), out)
        for radio in ("radio-a", "radio-b"):
            for day in ("2026-01-01", "2026-01-02", "2026-01-03"):
                self.assertRegex(out, r"\| %s \| %s \| [^\n]* \| earlier run \|\n" % (radio, day))
            self.assertRegex(out, r"\| %s \| 2026-01-04 \| yes \| \d+ \| \d+ \| 150000 \| baseline \|\n" % radio)
            self.assertRegex(out, r"\| %s \| 2026-01-05 \| yes \| \d+ \| \d+ \| 160000 \| \+6.67%% \|\n" % radio)
            self.assertRegex(out, r"\| %s \| 2026-01-06 \| yes \| \d+ \| \d+ \| 170000 \| \+13.34%% flagged \|\n" % radio)
            self.assertRegex(out, r"\| %s \| 2026-01-07 \| yes \| \d+ \| \d+ \| 166000 \| \+10.67%% flagged \|\n" % radio)
        self.assertIn("| radio-a | 2026-01-03 | yes | 3600 | 1 | 208000 | earlier run |\n", out)
        self.assertIn("| radio-a | 2026-01-04 | yes | 3600 | 0 | 150000 | baseline |\n", out)
        self.assertNotIn("212000", out)
        self.assertIn("Memory baseline: 2026-01-04, 150000 kB, the first UTC day in the ledger of the manta "
                      "process started 2026-01-04T02:55:00Z.\n", out)
        self.assertIn("Flagged (memory more than 10% over the baseline): 2026-01-06 (+13.34%), "
                      "2026-01-07 (+10.67%).\n", out)
        self.assertIn("Restarts: 1 (process started 2026-01-04T02:55:00Z).\n", out)
        rh = fn.run_health(make_health_ledger(restart=True))
        early = [r for r in rh["rows"] if r["day"] < "2026-01-04"]
        self.assertTrue(early and all(r["compare"] == "earlier run" and not r["flagged"] for r in early))

    def test_baseline_outside_the_shown_days_still_applies(self):
        r = self.digest(make_health_ledger(), "--days", "3")
        self.assertEqual(r.returncode, 0, r.stderr)
        rows = [ln for ln in r.stdout.splitlines() if ln.startswith("| radio-")]
        self.assertEqual(sorted({ln.split(" | ")[1] for ln in rows}), ["2026-01-05", "2026-01-06", "2026-01-07"])
        self.assertTrue(r.stdout.startswith("### Run health (last 3 days)\n\nUTC days 2026-01-05 to 2026-01-07,"))
        self.assertIn("Memory baseline: 2026-01-01, 200000 kB,", r.stdout)
        self.assertIn("| radio-a | 2026-01-06 | yes | 0 | 0 | 220002 | +10.01% flagged |\n", r.stdout)
        self.assertIn("| radio-a | 2026-01-07 | yes | 0 | 0 | 230000 | +15.00% flagged |\n", r.stdout)
        self.assertIn("Flagged (memory more than 10% over the baseline): 2026-01-06 (+10.01%), "
                      "2026-01-07 (+15.00%).\n", r.stdout)

    def test_outage_in_progress_is_named(self):
        rh = fn.run_health(make_health_ledger())
        self.assertEqual(rh["down_now"], [{"radio": "radio-b", "since": _at(7, 20, 10)}])
        self.assertIn("Down at the newest sample: radio-b, first seen down 2026-01-07T20:10:00Z.",
                      fn.render_run_health(rh, 7))

    def test_unanswered_newest_sample_is_named(self):
        extra = [{"v": 1, "kind": "sample", "ts": _at(8, 6, 10), "reachable": False, "healthz": None,
                  "error": "URLError: refused"}]
        rh = fn.run_health(make_health_ledger(extra=extra))
        self.assertEqual(rh["shown_days"], ["2026-01-0%d" % d for d in range(1, 8)])
        self.assertFalse(rh["newest_answered"])
        out = fn.render_run_health(rh, 7)
        self.assertIn("from ledger samples up to 2026-01-08T06:10:00Z.", out)
        self.assertIn("manta did not answer at the newest sample (2026-01-08T06:10:00Z).\n", out)
        self.assertNotIn("did not answer", WEEK_DIGEST)

    def test_empty_ledger_prints_the_empty_state(self):
        note = {"v": 1, "kind": "note", "ts": H_START, "note": "start", "reason": "go"}
        for recs in ([], [note]):
            with self.subTest(records=len(recs)):
                r = self.digest(recs)
                self.assertEqual(r.returncode, 0, r.stderr)
                self.assertEqual(r.stdout, "### Run health (last 7 days)\n\nNo run-health samples recorded yet.\n")

    def test_no_complete_day_yet(self):
        recs = [s for s in make_health_ledger() if s["ts"] >= _at(8)]
        r = self.digest(recs)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.stdout, "### Run health (last 7 days)\n\n"
                                   "No complete UTC day recorded yet. The ledger starts at 2026-01-08T00:00:00Z.\n")

    def test_unreadable_ledger_prints_unavailable_and_exits_2(self):
        path = os.path.join(self.tmp.name, "nope.jsonl")
        r = run_cli("digest", "--ledger", path)
        self.assertEqual(r.returncode, 2)
        self.assertEqual(r.stdout, "### Run health (last 7 days)\n\nRun health unavailable. See the digest job log.\n")
        self.assertIn("field-node.py digest: error: cannot read ledger %s" % path, r.stderr)

    def test_without_rss_memory_is_dashes_and_nothing_flags(self):
        r = self.digest(make_health_ledger(rss=False))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("| radio-a | 2026-01-02 | yes | 120 | 1 | - | - |\n", r.stdout)
        rows = [ln for ln in r.stdout.splitlines() if ln.startswith("| radio-")]
        self.assertEqual(len(rows), 14)
        self.assertTrue(all(ln.endswith("| - | - |") for ln in rows))
        self.assertIn("Memory: not recorded. Run the ledger sampler with --rss-unit to record it.\n", r.stdout)
        self.assertNotIn("Memory baseline", r.stdout)
        self.assertNotIn("Flagged", r.stdout)
        self.assertNotIn("flagged", r.stdout)

    def test_corrupt_line_is_counted_not_fatal(self):
        recs = make_health_ledger()
        path = os.path.join(self.tmp.name, "ledger.jsonl")
        with open(path, "wb") as f:
            for i, rec in enumerate(recs):
                f.write(json.dumps(rec).encode() + b"\n")
                if i == 500:
                    f.write(b"{not json\n")
        r = run_cli("digest", "--ledger", path)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue(r.stdout.endswith("Ledger lines that could not be read: 1.\n"), r.stdout)
        self.assertEqual(r.stdout[:-len("Ledger lines that could not be read: 1.\n")], WEEK_DIGEST)

    def test_bad_days_or_node_is_usage_error(self):
        path = self.write(make_health_ledger())
        for argv in (("--days", "0"), ("--days", "-1"), ("--days", "x"), ("--node", ""),
                     ("--node", "   "), ("--node", "a\nb")):
            with self.subTest(argv=argv):
                r = run_cli("digest", "--ledger", path, *argv)
                self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
                self.assertEqual(r.stdout, "")
                self.assertIn("error", r.stderr)

    def test_node_names_the_section_and_one_day_is_singular(self):
        path = self.write(make_health_ledger())
        r = run_cli("digest", "--ledger", path, "--node", "shack")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue(r.stdout.startswith("### Run health: shack (last 7 days)\n\n"), r.stdout)
        r = run_cli("digest", "--ledger", path, "--days", "1")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue(r.stdout.startswith("### Run health (last 1 day)\n\nUTC days 2026-01-07 to 2026-01-07,"),
                        r.stdout)
        r = run_cli("digest", "--ledger", os.path.join(self.tmp.name, "nope.jsonl"), "--node", "shack")
        self.assertEqual(r.returncode, 2)
        self.assertTrue(r.stdout.startswith("### Run health: shack (last 7 days)\n\n"), r.stdout)

    def test_digest_is_deterministic_and_order_independent(self):
        import random
        recs = make_health_ledger(restart=True)
        want = fn.render_run_health(fn.run_health(recs), 7)
        shuffled = list(recs)
        random.Random(692).shuffle(shuffled)
        self.assertEqual(fn.render_run_health(fn.run_health(shuffled), 7), want)
        path = self.write(shuffled)
        a = run_cli("digest", "--ledger", path)
        b = run_cli("digest", "--ledger", path)
        self.assertEqual(a.returncode, 0, a.stderr)
        self.assertEqual(a.stdout, b.stdout)
        self.assertEqual(a.stdout, want)
        # run_health never reads the wall clock.
        real_time = fn.time.time
        fn.time.time = lambda: (_ for _ in ()).throw(AssertionError("run_health read the clock"))
        try:
            fn.run_health(recs)
        finally:
            fn.time.time = real_time

    def test_radio_name_with_a_pipe_is_escaped(self):
        recs = make_health_ledger()
        for rec in recs:
            for key in ("source_health", "source_outages", "source_down_s"):
                rec[key] = {k.replace("radio-a", "a|b"): v for k, v in rec[key].items()}
        out = fn.render_run_health(fn.run_health(recs), 7)
        self.assertIn("| a\\|b | 2026-01-02 | yes | 120 | 1 | 204000 | +2.00% |\n", out)
        self.assertEqual(fn._md_cell("a\\|b"), "a\\\\\\|b")
        self.assertEqual(fn._md_cell("x\ny"), "x y")

    def test_ledger_without_radios_shows_one_dash_row_per_day(self):
        recs = make_health_ledger()
        for rec in recs:
            for key in ("source_health", "source_outages", "source_down_s"):
                rec[key] = {}
        rh = fn.run_health(recs)
        self.assertEqual(len(rh["rows"]), 7)
        self.assertIn("| - | 2026-01-01 | no | - | - | 200000 | baseline |\n", fn.render_run_health(rh, 7))


if __name__ == "__main__":
    unittest.main()
