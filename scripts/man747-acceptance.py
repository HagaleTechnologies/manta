#!/usr/bin/env python3
"""MAN-747: the Pi 4 eight-band qualification check.

Two scenarios from the ticket, as repeatable maintainer commands:

  single  The first scenario: one complete 300 s, 96 kS/s cf32 recording of one
          HF CW band, decoded offline by `manta decode` and replayed in real
          time through `manta run`, both under the default settings an empty
          scratch config and a scrubbed environment pin. The verdict compares
          child user+system CPU seconds per audio-second against an inclusive
          1.30 ratio limit. On a miss the same file's unpaced `run` is recorded
          as a diagnostic control.
  replay  The eight-file replay control: the same manifest through one
          `manta run` over `[[input]] type = "file"` entries, unpaced and paced,
          with only the `realtime` setting differing between the two generated
          configs. Complete EOF and every input's ready line are required, and
          the ordered `SPOT: ` lines are compared: changed spot output fails
          the control. Sequential `manta decode` of the same files is recorded
          as bench context. Exactly eight inputs score the AC2 verdict; any
          other count is a diagnostic control.
  live    The second scenario: a real eight-receiver protocol-1 radio feeding
          one `manta run`, scored over a 1200 s steady-state window from
          per-source `bandState` ticks (stream advance and tick freshness at
          five-second checkpoints, no tick gaps), per-input loss counters,
          continuous source health, reconnect evidence in manta's log, and
          process and host CPU from /proc: at most 3.00 process cores and at
          least 1.00 idle core of the 4-core host over the same window. A
          diagnostic trace, missing hardware metadata, throttling, a clock
          step, a truncated window or a lost live-state client is inconclusive
          and can never produce a hardware pass.

File modes take `--inputs MANIFEST`, an ordered JSON list of `{"id", "path",
"center_freq_hz"}` with paths resolved against the manifest file. Recordings
are contiguous little-endian cf32 at 96 kS/s (8 bytes per complex frame).
Duplicate ids, invalid centres, partial frames and wrong-size files are
refused before anything runs; `--diagnostic` admits a short fixture and marks
the result diagnostic, never a pass. Live mode takes `--config FILE`, an
explicit eight-receiver HPSDR protocol-1 config the script validates and
rewrites with loopback port-0 listeners; recording, relays and uplinks stay
disabled and the native input rates are kept. `--window-secs` below 1200
requires `--diagnostic`.

Unix only (os.wait4 for child CPU); live additionally needs Linux /proc. Run
from the repo root, e.g. on a Pi 4:

    python3 scripts/man747-acceptance.py single --manta ./target/release/manta \
        --out /tmp/man747 --inputs one_band.json
    python3 scripts/man747-acceptance.py replay --manta ./target/release/manta \
        --out /tmp/man747 --inputs eight_bands.json --seconds 300
    python3 scripts/man747-acceptance.py live --manta ./target/release/manta \
        --out /tmp/man747 --config live8.toml

Exit codes: 0 a pass, or a completed `--diagnostic` run (clearly marked); 1 a
measured failure; 2 invalid arguments or inputs (nothing ran); 3 an
inconclusive run: a failed child, an incomplete replay, or evidence a valid
measurement needs (missing metrics, a counter reset, throttling, a clock step,
a truncated window, a lost live-state client). results.json and results.md are
written in `--out`, with the child logs and generated configs under `--out`.

Tests: python3 -m unittest scripts.tests.test_man747_acceptance -v
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time

try:
    import tomllib
except ImportError:  # pragma: no cover - Python < 3.11
    tomllib = None

ROOT = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

SAMPLE_RATE_HZ = 96_000
BYTES_PER_FRAME = 8
SINGLE_SECONDS = 300.0
SINGLE_FRAMES = 28_800_000
SINGLE_BYTES = 230_400_000
REPLAY_SECONDS_CHOICES = (300, 1200)
RATIO_LIMIT = 1.30
SOURCE_COUNT = 8
LIVE_WINDOW_S = 1200.0
LIVE_CHECKPOINT_S = 5.0
LIVE_LAG_TOL_S = 2.0
LIVE_FRESH_TOL_S = 2.0
LIVE_CORE_CAP = 3.00
LIVE_IDLE_FLOOR = 1.00
LIVE_CORES_REQUIRED = 4
LIVE_RATE_HZ = 96_000.0
STARTUP_TIMEOUT_S = 60.0
WARMUP_S = 15.0
CHILD_GRACE_S = 10.0
LIVE_STOP_GRACE_S = 30.0
CLOCK_STEP_TOL_S = 1.0
STATION_CALLSIGN = "K5TR"
INPUT_ID = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
MANIFEST_KEYS = {"id", "path", "center_freq_hz"}
LIVE_INPUT_KEYS = {
    "name", "type", "host", "port", "mac", "protocol", "freq_hz", "rate_hz",
    "receivers", "freq_correction_ppm",
}
LIVE_FORBIDDEN_TABLES = (
    "recording", "rbn_uplink", "skimmer_relay", "wsjtx_relay", "pskreporter",
    "wsjtx_output",
)
LOSS_SERIES = (
    "manta_input_dropped_packets_total",
    "manta_input_gaps_detected_total",
    "manta_input_malformed_packets_total",
    "manta_input_queue_dropped_samples_total",
    "manta_input_lost_samples_total",
)
HEALTH_SERIES = "manta_source_health"
OUTAGES_SERIES = "manta_source_outages_total"
READY_LINE = re.compile(r"ready: decoding source=(\S+)")
INPUT_LINE = re.compile(
    r"input (\S+): type=(\S+) sample_rate_hz=([0-9.]+) dial_frequency="
)
BANNER_PORT = re.compile(r" (\w+)=([0-9.]+):(\d+)\b")
CPU_N_LINE = re.compile(r"^cpu(\d+)\b")
VERDICT_PASS = "pass"
VERDICT_FAIL = "fail"
VERDICT_INCONCLUSIVE = "inconclusive"
VERDICT_DIAGNOSTIC = "diagnostic"
EXIT_PASS = 0
EXIT_FAIL = 1
EXIT_INVALID = 2
EXIT_INCONCLUSIVE = 3


def child_env(env=None):
    """A copy of the environment with every `MANTA_*` and `RAYON_*` override
    removed, so the commands under test run the shipped defaults and no
    ambient config leaks in through `MANTA_CONFIG`."""
    out = dict(os.environ if env is None else env)
    for key in list(out):
        if key.startswith("MANTA_") or key.startswith("RAYON_"):
            out.pop(key)
    return out


def run_measured(argv, env, stdout=None, stderr=None, cwd=None, timeout_s=None):
    """Runs argv to completion and returns its wall seconds, the child's own
    user and system CPU seconds (os.wait4 rusage, the descendants it waited
    for included), and its exit code.

    timeout_s bounds the child: past it the child gets SIGTERM, then SIGKILL
    after CHILD_GRACE_S, the result is marked `timeout`, and its exit code
    reads 124, as `timeout(1)` reports. The pattern is scripts/release-profile-ab.py's
    run_measured, split into user and system time for this ticket's per-audio-
    second scoring."""
    start = time.monotonic()
    proc = subprocess.Popen(argv, env=env, stdout=stdout, stderr=stderr, cwd=cwd)
    timed_out = [False]

    def expire():
        timed_out[0] = True
        try:
            os.kill(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            return
        time.sleep(CHILD_GRACE_S)
        try:
            os.kill(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    timer = threading.Timer(timeout_s, expire) if timeout_s is not None else None
    if timer is not None:
        timer.daemon = True
        timer.start()
    try:
        _, status, usage = os.wait4(proc.pid, 0)
    finally:
        if timer is not None:
            timer.cancel()
    wall = time.monotonic() - start
    code = os.waitstatus_to_exitcode(status)
    proc.returncode = code
    return {
        "wall_s": wall,
        "user_s": usage.ru_utime,
        "sys_s": usage.ru_stime,
        "cpu_s": usage.ru_utime + usage.ru_stime,
        "maxrss": usage.ru_maxrss,
        "exit": 124 if timed_out[0] else code,
        "timeout": timed_out[0],
    }


def file_sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def frames_of(path):
    """Complex frames in a contiguous cf32 file; a partial frame raises."""
    size = os.path.getsize(path)
    if size % BYTES_PER_FRAME:
        raise ValueError(f"{path}: {size} bytes is not a whole number of cf32 frames")
    return size // BYTES_PER_FRAME


def load_manifest(path, required_frames=None, diagnostic=False):
    """The ordered input list as [{"id", "path" (absolute), "center_freq_hz"}].
    Raises ValueError naming every problem: an unreadable or non-array list, a
    bad or duplicate id, a missing key, an unknown key, an invalid centre, a
    missing recording, a partial frame, or (unless `diagnostic`) a size other
    than `required_frames` frames."""
    try:
        with open(path) as f:
            data = json.load(f)
    except (OSError, ValueError) as e:
        raise ValueError(f"{path}: cannot read the input list: {e}") from e
    if not isinstance(data, list) or not data:
        raise ValueError(f"{path}: the input list must be a non-empty JSON array")
    base = os.path.dirname(os.path.abspath(path))
    problems, entries, seen = [], [], set()
    for i, item in enumerate(data):
        where = f"{path}: entry {i}"
        if not isinstance(item, dict):
            problems.append(f"{where}: not a JSON object")
            continue
        extra = sorted(set(item) - MANIFEST_KEYS)
        if extra:
            problems.append(f"{where}: unknown keys {', '.join(extra)}")
        missing = sorted(MANIFEST_KEYS - set(item))
        if missing:
            problems.append(f"{where}: missing keys {', '.join(missing)}")
        ident = item.get("id")
        if not isinstance(ident, str) or not INPUT_ID.match(ident):
            problems.append(f"{where}: id must be letters, digits, '.', '_' or '-'")
        elif ident in seen:
            problems.append(f"{where}: duplicate id {ident!r}")
        else:
            seen.add(ident)
        rel = item.get("path")
        full = None
        if not isinstance(rel, str) or not rel:
            problems.append(f"{where}: path must be a non-empty string")
        else:
            full = os.path.normpath(os.path.join(base, rel))
            if not os.path.isfile(full):
                problems.append(f"{where}: recording {full} does not exist")
            else:
                try:
                    frames = frames_of(full)
                except ValueError as e:
                    problems.append(str(e))
                    frames = None
                if frames is not None and required_frames is not None and not diagnostic:
                    if frames != required_frames:
                        problems.append(
                            f"{where}: {full} holds {frames} frames; this check needs "
                            f"{required_frames}"
                        )
        centre = item.get("center_freq_hz")
        if isinstance(centre, bool) or not isinstance(centre, (int, float)):
            problems.append(f"{where}: center_freq_hz must be a number")
        elif centre != centre or centre <= 0:
            problems.append(f"{where}: center_freq_hz must be a positive number")
        entries.append({
            "id": ident if isinstance(ident, str) else None,
            "path": full,
            "center_freq_hz": float(centre) if isinstance(centre, (int, float))
            and not isinstance(centre, bool) else None,
        })
    if problems:
        raise ValueError("\n".join(problems))
    return entries


def number_arg(value):
    """A decimal the CLI parses back to the same f64, however the manifest
    spelled it (int or float)."""
    return repr(float(value))


def toml_str(value):
    """A TOML basic string; JSON's escaping is a subset of TOML's."""
    return json.dumps(str(value))


def toml_float(value):
    return repr(float(value))


def decode_command(manta, entry, config):
    return [
        manta, "decode", entry["path"], "--config", config,
        "--iq-format", "cf32", "--sample-rate-hz", str(SAMPLE_RATE_HZ),
        "--center-freq-hz", number_arg(entry["center_freq_hz"]),
    ]


def run_command(manta, entry, config, realtime):
    argv = [
        manta, "run", "--config", config, "--source", entry["path"],
        "--source-iq", "--iq-format", "cf32",
        "--sample-rate-hz", str(SAMPLE_RATE_HZ),
        "--dial-freq-hz", number_arg(entry["center_freq_hz"]),
    ]
    if realtime:
        argv.append("--realtime")
    return argv


def score_single(decode, run, audio_s, diagnostic=False, limit=RATIO_LIMIT):
    """(verdict, reasons, figures) for the first scenario. Both `decode` and
    `run` are run_measured results; the ratio compares user+system CPU per
    audio-second and is pinned against the unrounded value. An incomplete
    paced replay or a failed child is inconclusive, never a pass: the run is
    scored against the fixed audio duration, not its own wall time."""
    reasons = []
    figures = {
        "audio_s": audio_s,
        "decode_cpu_per_s": None,
        "run_cpu_per_s": None,
        "ratio": None,
        "limit": limit,
    }
    if decode["exit"] != 0:
        reasons.append(f"decode exited {decode['exit']}")
    if run["exit"] != 0:
        reasons.append(f"run exited {run['exit']}")
    if run.get("timeout"):
        reasons.append(
            f"the paced run hit its {run.get('timeout_s', 0):.0f} s timeout bound"
        )
    elif run["wall_s"] < audio_s - 0.25:
        reasons.append(
            f"the paced run covered only {run['wall_s']:.1f} s of wall; a complete "
            f"replay of {audio_s:.0f} s of audio takes at least that long"
        )
    if decode.get("cpu_s", 0.0) <= 0.0:
        reasons.append("decode used no measurable CPU time")
    if reasons:
        return VERDICT_INCONCLUSIVE, reasons, figures
    figures["decode_cpu_per_s"] = decode["cpu_s"] / audio_s
    figures["run_cpu_per_s"] = run["cpu_s"] / audio_s
    figures["ratio"] = figures["run_cpu_per_s"] / figures["decode_cpu_per_s"]
    if figures["ratio"] > limit:
        reasons.append(
            f"the paced run costs {figures['ratio']:.3f}x decode per audio-second, "
            f"above the {limit:.2f}x limit"
        )
        verdict = VERDICT_FAIL
    else:
        verdict = VERDICT_PASS
    if diagnostic:
        verdict = VERDICT_DIAGNOSTIC
    return verdict, reasons, figures


def file_inputs_toml(entries, realtime):
    """The replay config for one arm: one `[[input]] type = "file"` entry per
    manifest line, at the file's own centre, with only `realtime` differing
    between arms."""
    blocks = []
    for e in entries:
        blocks.append(
            "[[input]]\n"
            f"name = {toml_str(e['id'])}\n"
            'type = "file"\n'
            f"path = {toml_str(e['path'])}\n"
            "iq = true\n"
            'iq_format = "cf32"\n'
            f"sample_rate_hz = {SAMPLE_RATE_HZ}\n"
            f"center_freq_hz = {toml_float(e['center_freq_hz'])}\n"
            f"realtime = {'true' if realtime else 'false'}\n"
        )
    return "\n".join(blocks)


def spot_lines(path):
    """The ordered `SPOT: ` lines of a run's stdout log: the half-open
    [child start, child exit) window both arms share."""
    lines = []
    with open(path, "r", encoding="utf-8", errors="replace") as f:
        for line in f:
            line = line.rstrip("\r\n")
            if line.startswith("SPOT: "):
                lines.append(line)
    return lines


DECODE_SPOTS = re.compile(r"\bspots: (\d+)\s*$")


def decode_spot_count(path):
    """The spot count of `manta decode`'s human summary line: decode prints
    no `SPOT: ` lines on stdout; its `... spots: N` summary goes to stderr,
    so this reads the child's stderr log."""
    count = 0
    with open(path, "r", encoding="utf-8", errors="replace") as f:
        for line in f:
            m = DECODE_SPOTS.search(line)
            if m:
                count = int(m.group(1))
    return count


def parse_stderr_evidence(text):
    """({source name: rate_hz}, [ready source names]) from a run's stderr:
    each input's `input NAME: type=... sample_rate_hz=N ...` line and its
    `ready: decoding source=NAME` line, searched anywhere in the line so the
    timestamped `INFO` prefix a configured log level adds still matches."""
    rates, ready = {}, []
    for line in text.splitlines():
        m = INPUT_LINE.search(line)
        if m:
            rates[m.group(1)] = float(m.group(3))
            continue
        m = READY_LINE.search(line)
        if m:
            ready.append(m.group(1))
    return rates, ready


def first_spot_difference(a, b):
    """(index, line from a, line from b) of the first differing spot line, or
    (None, None, None) when the ordered lines are equal."""
    for i, (x, y) in enumerate(zip(a, b)):
        if x != y:
            return i, x, y
    if len(a) != len(b):
        i = min(len(a), len(b))
        return i, (a[i] if i < len(a) else None), (b[i] if i < len(b) else None)
    return None, None, None


def score_replay(arms, entries, diagnostic=False):
    """(verdict, reasons) for the eight-file control. `arms` maps "paced" and
    "unpaced" to the arm records replay_arm() built. A changed spot line is a
    measured failure; an incomplete arm is inconclusive. Eight inputs score
    the control; any other count (or --diagnostic) is a diagnostic result,
    with the same verdict precedence as the other modes: inconclusive, then
    the diagnostic flag, then a measured failure."""
    reasons = []
    names = [e["id"] for e in entries]
    for arm in ("paced", "unpaced"):
        rec = arms[arm]
        if rec["exit"] != 0:
            reasons.append(f"the {arm} run exited {rec['exit']}")
        missing = [n for n in names if n not in rec["ready"]]
        if missing:
            reasons.append(
                f"the {arm} run never reached ready on {', '.join(missing)}"
            )
    if arms["paced"]["exit"] == 0 and \
            arms["paced"]["wall_s"] < arms["paced"]["audio_s"] - 0.25:
        reasons.append(
            f"the paced run covered only {arms['paced']['wall_s']:.1f} s of wall; a "
            f"complete replay of {arms['paced']['audio_s']:.0f} s of audio takes at "
            f"least that long"
        )
    if reasons:
        return VERDICT_INCONCLUSIVE, reasons
    index, left, right = first_spot_difference(arms["unpaced"]["spots"],
                                               arms["paced"]["spots"])
    if index is not None:
        reasons.append(
            f"spot line {index} differs between the unpaced and paced runs: "
            f"{left!r} vs {right!r}"
        )
        reasons.append(
            f"the arms decoded {len(arms['unpaced']['spots'])} and "
            f"{len(arms['paced']['spots'])} spots"
        )
    if not arms["paced"]["spots"]:
        reasons.append("both arms decoded no spots; the comparison carries no signal")
    if len(entries) != SOURCE_COUNT:
        reasons.append(
            f"a {len(entries)}-input control: eight inputs are required for the "
            f"replay verdict"
        )
        return VERDICT_DIAGNOSTIC, reasons
    if diagnostic:
        return VERDICT_DIAGNOSTIC, reasons
    if index is not None:
        return VERDICT_FAIL, reasons
    return VERDICT_PASS, reasons


def replay_arm(manta, name, entries, config, out, runner, audio_s, cwd,
               timeout_s):
    """Runs one `manta run --config` arm to completion and returns its
    measurement, its per-input ready evidence and its ordered spot lines
    (kept in the arm's scratch logs)."""
    stdout_path = os.path.join(out, "runs", f"{name}.stdout.log")
    stderr_path = os.path.join(out, "logs", f"{name}.stderr.log")
    argv = [manta, "run", "--config", config]
    with open(stdout_path, "wb") as sink, open(stderr_path, "wb") as err:
        r = runner(argv, child_env(), stdout=sink, stderr=err, cwd=cwd,
                   timeout_s=timeout_s)
    with open(stderr_path, "r", encoding="utf-8", errors="replace") as f:
        rates, ready = parse_stderr_evidence(f.read())
    spots = spot_lines(stdout_path)
    return {
        "arm": name,
        "argv": argv,
        "config": config,
        "exit": r["exit"],
        "timeout": r.get("timeout", False),
        "wall_s": r["wall_s"],
        "user_s": r["user_s"],
        "sys_s": r["sys_s"],
        "cpu_s": r["cpu_s"],
        "audio_s": audio_s,
        "ready": ready,
        "input_rates": rates,
        "spots": spots,
        "spots_sha256": hashlib.sha256(
            ("\n".join(spots) + "\n").encode("utf-8")
        ).hexdigest(),
        "stdout_log": stdout_path,
        "stderr_log": stderr_path,
    }


def host_facts():
    """What the file-mode results record about the bench host: CPU model,
    load, and a Pi's throttling state when vcgencmd exists. Never part of a
    verdict."""
    model = ""
    if os.path.exists("/proc/cpuinfo"):
        with open("/proc/cpuinfo") as f:
            first = {}
            for line in f:
                if ":" in line:
                    key, value = line.split(":", 1)
                    first.setdefault(key.strip().lower(), value.strip())
            model = first.get("model name") or first.get("model") or ""

    def capture(argv):
        try:
            return subprocess.run(argv, capture_output=True, text=True,
                                  check=False).stdout.strip()
        except OSError:
            return ""

    facts = {
        "machine": os.uname().machine if hasattr(os, "uname") else sys.platform,
        "platform": sys.platform,
        "cpu_model": model or "unknown CPU",
        "cpus": os.cpu_count(),
        "load_start": "/".join(f"{x:.2f}" for x in os.getloadavg()),
        "python": sys.version.split()[0],
        "commit": capture(["git", "-C", ROOT, "rev-parse", "HEAD"]),
    }
    if shutil.which("vcgencmd"):
        facts["throttled_start"] = capture(["vcgencmd", "get_throttled"])
        facts["arm_clock_start"] = capture(["vcgencmd", "measure_clock", "arm"])
    return facts


def finish_host_facts(facts):
    facts = dict(facts)
    facts["load_end"] = "/".join(f"{x:.2f}" for x in os.getloadavg())
    if shutil.which("vcgencmd"):
        for key, argv in (("throttled_end", ["vcgencmd", "get_throttled"]),
                          ("arm_clock_end", ["vcgencmd", "measure_clock", "arm"])):
            try:
                out = subprocess.run(argv, capture_output=True, text=True,
                                     check=False).stdout.strip()
            except OSError:
                out = ""
            if out:
                facts[key] = out
    return facts


def render_report(lines):
    return "\n".join(lines) + "\n"


def verdict_line(verdict, reasons):
    text = f"verdict: {verdict}"
    if reasons:
        text += " (" + "; ".join(reasons) + ")"
    return text


def exit_code_of(verdict):
    return {
        VERDICT_PASS: EXIT_PASS,
        VERDICT_DIAGNOSTIC: EXIT_PASS,
        VERDICT_FAIL: EXIT_FAIL,
        VERDICT_INCONCLUSIVE: EXIT_INCONCLUSIVE,
    }[verdict]


def write_results(out, report, verdict):
    with open(os.path.join(out, "results.json"), "w") as f:
        json.dump(report, f, indent=2)
    with open(os.path.join(out, "results.md"), "w") as f:
        f.write(report["markdown"])
    print(report["markdown"], end="")
    return exit_code_of(verdict)


def prepare_out(out, subdirs=("logs", "runs", "scratch")):
    out = os.path.abspath(out)
    for sub in subdirs:
        os.makedirs(os.path.join(out, sub), exist_ok=True)
    return out


def check_manta(path):
    if not (os.path.isfile(path) and os.access(path, os.X_OK)):
        return [f"--manta {path}: not an executable file"]
    return []


def parse_single_args(argv):
    p = argparse.ArgumentParser(
        prog="man747-acceptance.py single",
        description="MAN-747 scenario 1: paced run CPU against decode CPU, "
                    "one 300 s 96 kS/s cf32 band",
    )
    p.add_argument("--manta", required=True, help="the manta binary under test")
    p.add_argument("--out", required=True, help="scratch directory for logs and results")
    p.add_argument("--inputs", required=True,
                   help='ordered JSON list of {"id", "path", "center_freq_hz"}')
    p.add_argument("--diagnostic", action="store_true",
                   help="admit a short fixture and mark the result diagnostic")
    p.add_argument("--child-timeout-secs", type=float, default=900.0,
                   help="bound each child (default 900)")
    return p.parse_args(argv)


def single_main(argv, runner=run_measured):
    args = parse_single_args(argv)
    manta = os.path.abspath(args.manta)
    problems = check_manta(manta)
    entries = []
    try:
        entries = load_manifest(args.inputs, required_frames=SINGLE_FRAMES,
                                diagnostic=args.diagnostic)
    except ValueError as e:
        problems.append(str(e))
    if problems:
        for line in problems:
            print(line, file=sys.stderr)
        return EXIT_INVALID
    out = prepare_out(args.out)
    scratch = os.path.join(out, "scratch")
    band = entries[0]
    frames = frames_of(band["path"])
    audio_s = frames / SAMPLE_RATE_HZ
    empty_config = os.path.join(scratch, "empty.toml")
    with open(empty_config, "w") as f:
        f.write("")
    workdir = os.path.join(scratch, "single")
    os.makedirs(workdir, exist_ok=True)
    env = child_env()
    commands, runs = {}, {}

    def child(name, argv):
        stdout_path = os.path.join(out, "logs", f"{name}.stdout.log")
        stderr_path = os.path.join(out, "logs", f"{name}.stderr.log")
        with open(stdout_path, "wb") as sink, open(stderr_path, "wb") as err:
            r = runner(argv, env, stdout=sink, stderr=err, cwd=workdir,
                       timeout_s=args.child_timeout_secs)
        r["timeout_s"] = args.child_timeout_secs
        r["argv"] = argv
        r["stdout_log"] = stdout_path
        r["stderr_log"] = stderr_path
        r["spots"] = (decode_spot_count(stderr_path) if argv[1] == "decode"
                      else len(spot_lines(stdout_path)))
        runs[name] = r
        return r

    commands["decode"] = decode_command(manta, band, empty_config)
    r_decode = child("decode", commands["decode"])
    commands["run_paced"] = run_command(manta, band, empty_config, realtime=True)
    r_run = child("run_paced", commands["run_paced"])
    verdict, reasons, figures = score_single(r_decode, r_run, audio_s,
                                              diagnostic=args.diagnostic)
    unpaced = None
    if verdict == VERDICT_FAIL:
        commands["run_unpaced_control"] = run_command(
            manta, band, empty_config, realtime=False
        )
        unpaced = child("run_unpaced_control", commands["run_unpaced_control"])
    host = finish_host_facts(host_facts())
    report = {
        "mode": "single",
        "ticket": "MAN-747",
        "diagnostic": args.diagnostic,
        "manta": {"path": manta, "sha256": file_sha256(manta)},
        "manifest": [os.path.abspath(args.inputs)],
        "band": band,
        "audio_s": audio_s,
        "frames": frames,
        "commands": commands,
        "children": {k: {kk: vv for kk, vv in v.items() if kk != "argv"}
                     for k, v in runs.items()},
        "figures": figures,
        "unpaced_control": (None if unpaced is None else
                            {k: v for k, v in unpaced.items() if k != "argv"}),
        "host": host,
        "verdict": verdict,
        "reasons": reasons,
    }
    md = [
        f"host: {host['cpu_model']}, {host['cpus']} cpus, load {host['load_start']}",
        f"manta: {manta} sha256 {report['manta']['sha256'][:16]}",
        f"band: {band['id']} {band['path']} centre {band['center_freq_hz']:.0f} Hz, "
        f"{audio_s:.0f} s of audio ({frames} frames)",
        f"decode: {r_decode['cpu_s']:.2f} CPU-s ({r_decode['user_s']:.2f} user + "
        f"{r_decode['sys_s']:.2f} sys), {r_decode['wall_s']:.1f} s wall, "
        f"{r_decode['spots']} spots, exit {r_decode['exit']}",
        f"run paced: {r_run['cpu_s']:.2f} CPU-s ({r_run['user_s']:.2f} user + "
        f"{r_run['sys_s']:.2f} sys), {r_run['wall_s']:.1f} s wall, {r_run['spots']} "
        f"spots, exit {r_run['exit']}",
        "ratio: " + ("-" if figures["ratio"] is None else f"{figures['ratio']:.3f}")
        + f" (limit {RATIO_LIMIT})",
    ]
    if unpaced is not None:
        md.append(
            f"run unpaced control: {unpaced['cpu_s']:.2f} CPU-s "
            f"({unpaced['user_s']:.2f} user + {unpaced['sys_s']:.2f} sys), "
            f"{unpaced['wall_s']:.1f} s wall"
        )
    if args.diagnostic:
        md.append("DIAGNOSTIC result: not a qualification")
    md.append("")
    md.append(verdict_line(verdict, reasons))
    report["markdown"] = render_report(md)
    return write_results(out, report, verdict)


def parse_replay_args(argv):
    p = argparse.ArgumentParser(
        prog="man747-acceptance.py replay",
        description="MAN-747: the eight-file paced/unpaced replay control",
    )
    p.add_argument("--manta", required=True, help="the manta binary under test")
    p.add_argument("--out", required=True, help="scratch directory for logs and results")
    p.add_argument("--inputs", required=True,
                   help='ordered JSON list of {"id", "path", "center_freq_hz"}')
    p.add_argument("--seconds", type=int, required=True, choices=REPLAY_SECONDS_CHOICES,
                   help="audio seconds every file must hold: 300 or 1200")
    p.add_argument("--diagnostic", action="store_true",
                   help="admit a short fixture and mark the result diagnostic")
    p.add_argument("--child-timeout-secs", type=float, default=None,
                   help="bound each child (default: 2x the audio plus 600 s)")
    return p.parse_args(argv)


def replay_main(argv, runner=run_measured):
    args = parse_replay_args(argv)
    manta = os.path.abspath(args.manta)
    problems = check_manta(manta)
    entries = []
    try:
        entries = load_manifest(args.inputs,
                                required_frames=args.seconds * SAMPLE_RATE_HZ,
                                diagnostic=args.diagnostic)
    except ValueError as e:
        problems.append(str(e))
    if problems:
        for line in problems:
            print(line, file=sys.stderr)
        return EXIT_INVALID
    out = prepare_out(args.out)
    scratch = os.path.join(out, "scratch")
    frames = frames_of(entries[0]["path"])
    audio_s = frames / SAMPLE_RATE_HZ
    timeout_s = args.child_timeout_secs
    if timeout_s is None:
        timeout_s = audio_s * 2 + 600.0
    configs = {}
    for arm, realtime in (("paced", True), ("unpaced", False)):
        path = os.path.join(scratch, f"replay-{arm}.toml")
        with open(path, "w") as f:
            f.write(file_inputs_toml(entries, realtime))
        configs[arm] = path
    workdir = os.path.join(scratch, "replay")
    os.makedirs(workdir, exist_ok=True)
    empty_config = os.path.join(scratch, "empty.toml")
    with open(empty_config, "w") as f:
        f.write("")
    arms = {
        arm: replay_arm(manta, arm, entries, configs[arm], out, runner, audio_s,
                        workdir, timeout_s)
        for arm in ("paced", "unpaced")
    }
    verdict, reasons = score_replay(arms, entries, diagnostic=args.diagnostic)
    context = []
    for e in entries:
        argv = decode_command(manta, e, empty_config)
        stdout_path = os.path.join(out, "logs", f"decode-{e['id']}.stdout.log")
        stderr_path = os.path.join(out, "logs", f"decode-{e['id']}.stderr.log")
        with open(stdout_path, "wb") as sink, open(stderr_path, "wb") as err:
            r = runner(argv, child_env(), stdout=sink, stderr=err, cwd=workdir,
                       timeout_s=timeout_s)
        context.append({
            "id": e["id"], "path": e["path"],
            "center_freq_hz": e["center_freq_hz"],
            "exit": r["exit"], "cpu_s": r["cpu_s"], "user_s": r["user_s"],
            "sys_s": r["sys_s"], "wall_s": r["wall_s"],
            "spots": decode_spot_count(stderr_path),
        })
    host = finish_host_facts(host_facts())
    report = {
        "mode": "replay",
        "ticket": "MAN-747",
        "diagnostic": args.diagnostic,
        "seconds": args.seconds,
        "manta": {"path": manta, "sha256": file_sha256(manta)},
        "inputs": [{"id": e["id"], "path": e["path"],
                    "center_freq_hz": e["center_freq_hz"]} for e in entries],
        "audio_s": audio_s,
        "configs": configs,
        "arms": {arm: {k: v for k, v in rec.items() if k not in ("spots", "argv")}
                 for arm, rec in arms.items()},
        "spots": {arm: arms[arm]["spots"] for arm in arms},
        "decode_context": context,
        "host": host,
        "verdict": verdict,
        "reasons": reasons,
    }
    md = [
        f"host: {host['cpu_model']}, {host['cpus']} cpus, load {host['load_start']}",
        f"manta: {manta} sha256 {report['manta']['sha256'][:16]}",
        f"inputs: {len(entries)} files, {audio_s:.0f} s of audio each",
    ]
    for arm in ("unpaced", "paced"):
        rec = arms[arm]
        md.append(
            f"{arm} run: exit {rec['exit']}, {rec['cpu_s']:.2f} CPU-s, "
            f"{rec['wall_s']:.1f} s wall, {len(rec['spots'])} spots, "
            f"{len(rec['ready'])} of {len(entries)} inputs ready"
        )
    if arms["unpaced"]["spots"] == arms["paced"]["spots"]:
        md.append(
            f"spot lines: identical, {len(arms['paced']['spots'])} lines, "
            f"sha256 {arms['paced']['spots_sha256'][:16]}"
        )
    for row in context:
        md.append(
            f"decode {row['id']}: exit {row['exit']}, {row['cpu_s']:.2f} CPU-s, "
            f"{row['spots']} spots"
        )
    if args.diagnostic:
        md.append("DIAGNOSTIC result: not a qualification")
    md.append("")
    md.append(verdict_line(verdict, reasons))
    report["markdown"] = render_report(md)
    return write_results(out, report, verdict)


# ---- live mode: config validation, evidence parsing, scoring ----

def live_config_problems(doc):
    """Why the config cannot run the ticket's live scenario: it must name
    exactly eight HPSDR protocol-1 receivers at 96 kS/s with distinct centres
    on one radio, native input rates only, no recording, relay or uplink
    tables, and (when declared) a capacity that covers eight receivers."""
    problems = []
    for table in LIVE_FORBIDDEN_TABLES:
        if table in doc:
            problems.append(
                f"the config sets [{table}]; live qualification runs it disabled"
            )
    inputs = doc.get("input")
    if not isinstance(inputs, list) or not inputs:
        problems.append("the config has no [[input]] entries")
        return problems
    if len(inputs) != SOURCE_COUNT:
        problems.append(
            f"the config names {len(inputs)} [[input]] entries; the live scenario "
            f"needs {SOURCE_COUNT}"
        )
    names, centres, radios = [], [], set()
    for i, entry in enumerate(inputs):
        where = f"[[input]] entry {i}"
        if not isinstance(entry, dict):
            problems.append(f"{where}: not a table")
            continue
        extra = sorted(set(entry) - LIVE_INPUT_KEYS)
        if extra:
            problems.append(f"{where}: unknown keys {', '.join(extra)}")
        if entry.get("type") != "hpsdr":
            problems.append(f'{where}: type = "hpsdr" is required')
        name = entry.get("name")
        if not isinstance(name, str) or not name:
            problems.append(f"{where}: name is required")
        elif name in names:
            problems.append(f"{where}: duplicate name {name!r}")
        else:
            names.append(name)
        if entry.get("protocol") not in ("1", 1):
            problems.append(f'{where}: protocol = "1" is required')
        rate = entry.get("rate_hz")
        if isinstance(rate, bool) or not isinstance(rate, (int, float)) \
                or float(rate) != LIVE_RATE_HZ:
            problems.append(f"{where}: rate_hz must be {LIVE_RATE_HZ:.0f}")
        freq = entry.get("freq_hz")
        if isinstance(freq, bool) or not isinstance(freq, (int, float)) or freq <= 0:
            problems.append(f"{where}: freq_hz must be a positive number")
        elif freq in centres:
            problems.append(f"{where}: freq_hz {freq} is not distinct")
        else:
            centres.append(freq)
        host = entry.get("host")
        port = entry.get("port", 1024)
        if "host" in entry and "mac" in entry:
            problems.append(f"{where}: host and mac cannot be combined")
        if host is not None and (not isinstance(host, str) or not host):
            problems.append(f"{where}: host must be a non-empty string when set")
        if isinstance(port, bool) or not isinstance(port, int) or not 1 <= port <= 65535:
            problems.append(f"{where}: port must be an integer 1 to 65535")
            port = None
        receivers = entry.get("receivers")
        if receivers is not None:
            if i != 0:
                problems.append(f"{where}: receivers goes on the first entry only")
            if isinstance(receivers, bool) or not isinstance(receivers, int) \
                    or receivers < SOURCE_COUNT:
                problems.append(
                    f"{where}: a declared receivers capacity of {receivers!r} cannot "
                    f"cover {SOURCE_COUNT} receivers"
                )
        ppm = entry.get("freq_correction_ppm")
        if ppm is not None and (isinstance(ppm, bool)
                                or not isinstance(ppm, (int, float))):
            problems.append(f"{where}: freq_correction_ppm must be a number")
        if port is not None:
            mac = entry.get("mac")
            radios.add((
                host.lower() if isinstance(host, str) else None,
                port,
                mac.upper() if isinstance(mac, str) else None,
            ))
    if len(inputs) == SOURCE_COUNT and len(radios) != 1:
        problems.append(
            f"the {len(radios)} radios named by the entries must be one radio"
        )
    return problems


def live_run_config_toml(inputs):
    """The derived run config: the validated receivers as written, plus a
    loopback [server] whose listeners all take port 0 so no fixed port is
    held, and a metrics endpoint the checker can poll without its rate limit."""
    lines = [
        "[server]",
        f"station_callsign = {toml_str(STATION_CALLSIGN)}",
        'bind_addr = "127.0.0.1"',
        'metrics_bind_addr = "127.0.0.1"',
        "telnet_port = 0",
        "json_port = 0",
        "metrics_port = 0",
        "status_interval_secs = 0",
        "metrics_max_requests_per_ip = 0",
        "live_port = 0",
        "",
    ]
    for entry in inputs:
        lines.append("[[input]]")
        lines.append(f"name = {toml_str(entry['name'])}")
        lines.append('type = "hpsdr"')
        if "host" in entry:
            lines.append(f"host = {toml_str(entry['host'])}")
        if "port" in entry:
            lines.append(f"port = {int(entry['port'])}")
        if "mac" in entry:
            lines.append(f"mac = {toml_str(entry['mac'])}")
        lines.append('protocol = "1"')
        lines.append(f"freq_hz = {toml_float(entry['freq_hz'])}")
        lines.append(f"rate_hz = {toml_float(LIVE_RATE_HZ)}")
        if "receivers" in entry:
            lines.append(f"receivers = {int(entry['receivers'])}")
        if "freq_correction_ppm" in entry:
            lines.append(
                f"freq_correction_ppm = {toml_float(entry['freq_correction_ppm'])}"
            )
        lines.append("")
    return "\n".join(lines) + "\n"


def parse_banner_ports(line):
    """{name: port} for every ` name=host:port` field of the `listening:`
    banner: the checker reads the bound endpoints from the banner, as
    live_state_acceptance.rs does."""
    ports = {}
    for m in BANNER_PORT.finditer(line):
        try:
            ports[m.group(1)] = int(m.group(3))
        except ValueError:
            continue
    return ports


def parse_metrics(text):
    """{(family, source): value} for every `family{source="NAME"} VALUE` line
    of a /metrics scrape; only the `source` label is keyed, so the per-source
    families the live checker reads stay simple."""
    out = {}
    line_re = re.compile(
        r'^([a-zA-Z_:][a-zA-Z0-9_:]*)(\{([^}]*)\})?\s+(-?[0-9.eE+]+)\s*$'
    )
    label_re = re.compile(r'([a-zA-Z_][a-zA-Z0-9_]*)="((?:[^"\\]|\\.)*)"')
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        m = line_re.match(line)
        if not m:
            continue
        family, labels, value = m.group(1), m.group(3), m.group(4)
        source = None
        if labels:
            for lm in label_re.finditer(labels):
                if lm.group(1) == "source":
                    source = lm.group(2).replace('\\"', '"').replace("\\\\", "\\")
                    break
        try:
            number = float(value)
        except ValueError:
            continue
        out[(family, source)] = number
    return out


def parse_pid_stat(text):
    """(utime, stime) in clock ticks from a /proc/<pid>/stat read. The comm
    field can hold spaces and parentheses, so the fields after the last ')'
    are counted from `state` (field 3): utime is field 14, stime field 15."""
    rest = text.rsplit(")", 1)[1].split()
    return int(rest[11]), int(rest[12])


def parse_proc_stat(text):
    """{idle, iowait, cores} from /proc/stat: the aggregate cpu line's idle
    (field 5) and iowait (field 6) in ticks, and how many `cpuN` lines exist.
    The idle field already excludes iowait, which is a field of its own."""
    idle = iowait = cores = None
    for line in text.splitlines():
        if CPU_N_LINE.match(line):
            cores = (cores or 0) + 1
        elif line.startswith("cpu ") or line == "cpu":
            fields = line.split()
            if len(fields) > 5:
                idle = int(fields[4])
                iowait = int(fields[5])
    return {"idle": idle, "iowait": iowait, "cores": cores}


def cpu_cores(delta_ticks, clk_tck, window_s):
    """Cores occupied by `delta_ticks` of CPU over `window_s` seconds."""
    return (delta_ticks / clk_tck) / window_s if window_s > 0 else float("inf")


def hardware_facts():
    """{board, firmware, governor, throttled}: the qualification's host
    metadata. Board from /proc/cpuinfo's `Model` line (a Pi names its revision
    there; x86's lowercase numeric `model` is not one), firmware and
    throttling from vcgencmd, the governor from sysfs. Values the host cannot
    supply stay None, which the scorer reads as an unqualified host."""
    facts = {"board": None, "firmware": None, "governor": None, "throttled": None}

    def capture(argv):
        try:
            r = subprocess.run(argv, capture_output=True, text=True, check=False)
            return r.stdout.strip() if r.returncode == 0 else ""
        except OSError:
            return ""

    if os.path.exists("/proc/cpuinfo"):
        with open("/proc/cpuinfo") as f:
            for line in f:
                if ":" not in line:
                    continue
                key, value = line.split(":", 1)
                if key.strip() in ("Model", "Hardware") and value.strip():
                    facts["board"] = value.strip()
                    break
    if shutil.which("vcgencmd"):
        facts["firmware"] = capture(["vcgencmd", "version"])
        facts["throttled"] = capture(["vcgencmd", "get_throttled"])
    governor_path = "/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"
    if os.path.exists(governor_path):
        with open(governor_path) as f:
            facts["governor"] = f.read().strip()
    return facts


def throttled_clean(value):
    """Whether a `vcgencmd get_throttled` reading shows no throttling: clean
    output is `throttled=0x0`; a missing reading is unknown, not clean."""
    if not value:
        return False
    return value.split("=")[-1].strip().lower() in ("0x0", "0")


def live_checkpoints(start_mono, end_mono, step=LIVE_CHECKPOINT_S):
    """[t, ...] every `step` seconds after the window start, ending at the
    window end: where the plan samples each source's latest tick."""
    span = end_mono - start_mono
    if span <= 0:
        return [end_mono]
    marks = [start_mono + step * k for k in range(1, int(span // step) + 1)]
    if not marks or marks[-1] < end_mono - 1e-9:
        marks.append(end_mono)
    return [m for m in marks if m <= end_mono + 1e-9]


def latest_tick_at(ticks, at_mono):
    """The newest tick received at or before `at_mono`, or None. Ticks are
    [recv_mono, stream_ts, recv_utc] in arrival order."""
    latest = None
    for tick in ticks:
        if tick[0] <= at_mono:
            latest = tick
        else:
            break
    return latest


def live_input_names(trace):
    names = []
    for row in trace.get("inputs") or []:
        if isinstance(row, dict) and row.get("name"):
            names.append(row["name"])
    if not names:
        for row in (trace.get("config") or {}).get("inputs") or []:
            if isinstance(row, dict) and row.get("name"):
                names.append(row["name"])
    return names


def score_live(trace, window_s=LIVE_WINDOW_S, source_count=SOURCE_COUNT,
               rate_hz=LIVE_RATE_HZ, cores_required=LIVE_CORES_REQUIRED):
    """(verdict, reasons) for the live scenario, from the trace live_main
    collected.

    Evidence a valid measurement needs comes first: hardware metadata, no
    throttling, a healthy startup, all four cores online, a connected
    live-state client, manta alive through a full window with no clock step,
    every input opened at 96 kS/s, every loss series present and no counter
    reset. Any of those missing makes the run inconclusive, however the
    measured checks read, because a failure from an invalid capture or an
    unavailable receiver is not a measured result.

    Only then are the measured checks scored: per-source stream advance and
    tick freshness at every five-second checkpoint, no tick gaps, zero deltas
    on every loss series, continuous health, no reconnect evidence in manta's
    log, and the CPU budget: at most 3.00 process cores and at least 1.00
    idle core over the same window, both bounds checked so a stalled or
    starved process cannot appear to meet the budget.

    Precedence: inconclusive, then the diagnostic flag, then a measured
    failure, then a pass."""
    invalid, measured = [], []
    worst_lag_s = {}
    diagnostic = bool(trace.get("diagnostic"))
    hardware = trace.get("hardware") or {}
    for key in ("board", "firmware", "governor"):
        if not hardware.get(key):
            invalid.append(f"no {key} metadata: the host is not a qualified board")
    if not hardware.get("throttled"):
        invalid.append("no throttling reading: the host state is unknown")
    elif not throttled_clean(hardware["throttled"]):
        invalid.append(f"the board reports throttling: {hardware['throttled']}")
    startup = trace.get("startup") or {}
    if not startup.get("all_healthy"):
        invalid.append(
            f"startup: {startup.get('error') or 'the receivers did not open healthy'}"
        )
    if (trace.get("listener") or {}).get("client_loss"):
        invalid.append(
            "the live-state client lost its connection: the progress evidence is "
            "invalid; repair the collector and repeat"
        )
    manta = trace.get("manta") or {}
    if manta.get("exited_early"):
        invalid.append(
            f"manta exited early (code {manta.get('exit')}) during the window"
        )
    window = trace.get("window") or {}
    start_mono = window.get("start_mono_s")
    end_mono = window.get("end_mono_s")
    start_utc = window.get("start_utc_s")
    end_utc = window.get("end_utc_s")
    duration = (end_mono - start_mono) if start_mono is not None and \
        end_mono is not None else 0.0
    if start_mono is None or end_mono is None:
        invalid.append("no measurement window was recorded")
    elif duration < window_s - 0.5:
        invalid.append(
            f"the measured window is {duration:.0f} s, not the required "
            f"{window_s:.0f} s"
        )
    if start_mono is not None and end_mono is not None and \
            start_utc is not None and end_utc is not None:
        if abs((end_utc - start_utc) - (end_mono - start_mono)) > CLOCK_STEP_TOL_S:
            invalid.append(
                f"the wall clock moved {(end_utc - start_utc) - (end_mono - start_mono):+.1f} s "
                f"against the monotonic clock: the comparison is invalid"
            )
    cpu = trace.get("cpu") or {}
    cores_online = cpu.get("cores_online")
    if cores_online is None or cores_online < cores_required:
        invalid.append(
            f"{cores_online if cores_online is not None else 'an unknown number of'} "
            f"cores online; {cores_required} are required"
        )
    inputs = live_input_names(trace)
    if source_count and len(inputs) != source_count:
        invalid.append(
            f"the trace covers {len(inputs)} inputs; the live scenario needs "
            f"{source_count}"
        )
    rates = startup.get("input_rates") or {}
    for name in inputs:
        rate = rates.get(name)
        if rate is None:
            invalid.append(f"no opened-input line for {name}")
        elif rate != rate_hz:
            invalid.append(
                f"{name} opened at {rate:.0f} S/s, not the required "
                f"{rate_hz:.0f} S/s"
            )
    progress = trace.get("progress") or {}
    loss = trace.get("loss") or {}
    health = trace.get("health") or {}
    for name in inputs:
        if name not in progress or not progress[name]:
            measured.append(f"no bandState ticks from {name} in the window")
    for name in inputs:
        entry = loss.get(name) or {}
        for family in LOSS_SERIES:
            pair = entry.get(family)
            if pair is None:
                invalid.append(
                    f"no {family} series for {name}: the loss evidence is missing"
                )
        for family in LOSS_SERIES + (OUTAGES_SERIES,):
            pair = entry.get(family)
            if isinstance(pair, (list, tuple)) and len(pair) == 2 \
                    and pair[1] < pair[0]:
                invalid.append(f"{family} for {name} reset during the window")
    for key in ("utime", "stime"):
        pair = (cpu.get("process") or {}).get(key)
        if isinstance(pair, (list, tuple)) and len(pair) == 2 and pair[1] < pair[0]:
            invalid.append(f"the process {key} counter reset during the window")
    idle = (cpu.get("host") or {}).get("idle")
    if isinstance(idle, (list, tuple)) and len(idle) == 2 and idle[1] < idle[0]:
        invalid.append("the host idle counter reset during the window")

    for name in inputs:
        ticks = progress.get(name) or []
        if not ticks or start_mono is None or end_mono is None:
            continue
        baseline = latest_tick_at(ticks, start_mono) or ticks[0]
        worst_lag = 0.0
        for cp in live_checkpoints(start_mono, end_mono):
            tick = latest_tick_at(ticks, cp)
            elapsed = cp - start_mono
            if tick is None:
                measured.append(
                    f"{name} had no tick by the checkpoint {elapsed:.0f} s in"
                )
                continue
            lag = (tick[1] - baseline[1]) - elapsed
            worst_lag = max(worst_lag, abs(lag))
            if abs(lag) > LIVE_LAG_TOL_S:
                measured.append(
                    f"{name} fell {'behind' if lag < 0 else 'ahead'} by "
                    f"{abs(lag):.1f} s at the checkpoint {elapsed:.0f} s in"
                )
            if abs(tick[1] - tick[2]) > LIVE_FRESH_TOL_S:
                measured.append(
                    f"{name}'s newest tick is {tick[2] - tick[1]:.1f} s behind wall "
                    f"time at the checkpoint {elapsed:.0f} s in"
                )
        worst_lag_s[name] = worst_lag
        for a, b in zip(ticks, ticks[1:]):
            if b[1] - a[1] != 1:
                measured.append(
                    f"{name}'s stream jumped {b[1] - a[1]} stream seconds at "
                    f"{a[1]} (a lost or skipped second)"
                )
                break
    for name in inputs:
        entry = loss.get(name) or {}
        for family in LOSS_SERIES:
            pair = entry.get(family)
            if isinstance(pair, (list, tuple)) and len(pair) == 2:
                delta = pair[1] - pair[0]
                if delta:
                    measured.append(
                        f"{name} lost {delta:.0f} on {family} during the window"
                    )
        row = health.get(name) or {}
        if row.get("min") is not None and row["min"] < 1:
            measured.append(f"{name} was reported unhealthy during the window")
        outages = entry.get(OUTAGES_SERIES)
        if isinstance(outages, (list, tuple)) and len(outages) == 2 \
                and outages[1] - outages[0] > 0:
            measured.append(f"{name} logged {outages[1] - outages[0]:.0f} outage(s)")
    for line in (trace.get("reconnect_evidence") or [])[:3]:
        measured.append(f"reconnect evidence in manta's log: {line.strip()}")
    figures = {"worst_lag_s": worst_lag_s}
    if duration > 0 and start_mono is not None:
        clk = cpu.get("clk_tck") or 100
        process = cpu.get("process") or {}
        host = cpu.get("host") or {}
        utime = process.get("utime") or [0, 0]
        stime = process.get("stime") or [0, 0]
        idle = host.get("idle") or [0, 0]
        process_cores = cpu_cores(
            (utime[1] - utime[0]) + (stime[1] - stime[0]), clk, duration
        )
        idle_cores = cpu_cores(idle[1] - idle[0], clk, duration)
        figures.update({"process_cores": process_cores, "idle_cores": idle_cores,
                        "window_s": duration})
        if process_cores > LIVE_CORE_CAP:
            measured.append(
                f"the eight-band run used {process_cores:.2f} process cores, above "
                f"the {LIVE_CORE_CAP:.2f} cap"
            )
        if idle_cores < LIVE_IDLE_FLOOR:
            measured.append(
                f"the host idled only {idle_cores:.2f} cores, below the "
                f"{LIVE_IDLE_FLOOR:.2f} floor"
            )
    if isinstance(trace, dict):
        trace.setdefault("figures", {}).update(figures)
    if invalid:
        return VERDICT_INCONCLUSIVE, invalid + (measured and
                                                ["measured observations (not a "
                                                 "qualification):"] + measured or [])
    if diagnostic:
        return VERDICT_DIAGNOSTIC, measured
    if measured:
        return VERDICT_FAIL, measured
    return VERDICT_PASS, []


class LiveProgress:
    """The live-state collector's record: one row per `bandState` tick, per
    source, holding both clocks the scorer needs (the monotonic instant it
    arrived and the wall-clock UTC then), and whether the client connection
    was lost while manta was still running."""

    def __init__(self):
        self.sources = {}
        self.lock = threading.Lock()
        self.client_loss = False
        self.records = 0

    def record(self, source, ts, recv_mono, recv_utc):
        with self.lock:
            self.sources.setdefault(source, []).append([recv_mono, ts, recv_utc])
            self.records += 1

    def latest(self, source):
        with self.lock:
            ticks = self.sources.get(source)
            return ticks[-1] if ticks else None

    def snapshot(self, source):
        with self.lock:
            return list(self.sources.get(source, []))


def bandstate_tick(line):
    """(source, timestamp) when the live-state line is a `bandState` naming a
    source, else None: only those records are kept for progress."""
    try:
        value = json.loads(line)
    except ValueError:
        return None
    if not isinstance(value, dict) or value.get("kind") != "bandState":
        return None
    source, ts = value.get("source"), value.get("timestamp")
    if not isinstance(source, str) or not isinstance(ts, int):
        return None
    return source, ts


RECONNECT_NEEDLES = ("reconnect", "lost; retrying")


def scan_reconnect_evidence(lines):
    """The log lines that show an input reconnected during the run, scored by
    the plan as a miss however well the counters read."""
    return [line for line in lines
            if any(n in line for n in RECONNECT_NEEDLES)]


def get_metrics_text(host, port, timeout_s=10.0):
    """One /metrics scrape over raw TCP, as the acceptance tests do it."""
    with socket.create_connection((host, port), timeout=timeout_s) as sock:
        sock.settimeout(timeout_s)
        sock.sendall(b"GET /metrics HTTP/1.0\r\nHost: localhost\r\n\r\n")
        chunks = []
        while True:
            try:
                chunk = sock.recv(65536)
            except socket.timeout:
                break
            if not chunk:
                break
            chunks.append(chunk)
    body = b"".join(chunks).split(b"\r\n\r\n", 1)
    text = body[1] if len(body) == 2 else body[0]
    return text.decode("utf-8", "replace")


def read_proc(path):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return None


class LiveChild:
    """manta under the live checker: stderr lines forwarded as they arrive
    into a list and a scratch log, the banner waited for, and shutdown by
    SIGTERM with a bounded grace before SIGKILL."""

    def __init__(self, argv, env, cwd, stderr_log_path):
        self.argv = argv
        self.proc = subprocess.Popen(argv, env=env, cwd=cwd,
                                     stdout=subprocess.DEVNULL,
                                     stderr=subprocess.PIPE)
        self.lines = []
        self.lock = threading.Lock()
        self._log = open(stderr_log_path, "wb")
        self._reader = threading.Thread(target=self._pump, daemon=True)
        self._reader.start()

    def _pump(self):
        for raw in self.proc.stderr:
            with self.lock:
                self.lines.append(raw.decode("utf-8", "replace").rstrip("\r\n"))
                self._log.write(raw)
                self._log.flush()
        self._log.close()

    def alive(self):
        return self.proc.poll() is None

    def wait_for(self, needle, deadline_mono):
        while time.monotonic() < deadline_mono:
            with self.lock:
                for line in self.lines:
                    if needle in line:
                        return line
            if not self.alive():
                return None
            time.sleep(0.2)
        return None

    def tail(self, count=15):
        with self.lock:
            return list(self.lines[-count:])

    def stop(self, grace_s=LIVE_STOP_GRACE_S):
        """SIGTERM, then SIGKILL after the grace period; the child is reaped
        either way and its exit code returned."""
        if self.proc.poll() is None:
            try:
                self.proc.terminate()
            except ProcessLookupError:
                pass
            try:
                self.proc.wait(timeout=grace_s)
            except subprocess.TimeoutExpired:
                try:
                    self.proc.kill()
                except ProcessLookupError:
                    pass
                self.proc.wait()
        if self.proc.returncode is None:
            self.proc.wait()
        self._reader.join(timeout=5.0)
        return self.proc.returncode


def parse_live_args(argv):
    p = argparse.ArgumentParser(
        prog="man747-acceptance.py live",
        description="MAN-747 scenario 2: eight live receivers, one manta run, "
                    "a 1200 s scored window",
    )
    p.add_argument("--manta", required=True, help="the manta binary under test")
    p.add_argument("--out", required=True, help="scratch directory for logs and results")
    p.add_argument("--config", required=True,
                   help="the eight-receiver HPSDR protocol-1 config to score")
    p.add_argument("--window-secs", type=float, default=LIVE_WINDOW_S,
                   help=f"steady-state window to score (default "
                        f"{LIVE_WINDOW_S:.0f}); below {LIVE_WINDOW_S:.0f} needs "
                        f"--diagnostic")
    p.add_argument("--warmup-secs", type=float, default=WARMUP_S,
                   help=f"seconds to warm up before the window "
                        f"(default {WARMUP_S:.0f})")
    p.add_argument("--startup-timeout-secs", type=float,
                   default=STARTUP_TIMEOUT_S,
                   help=f"bound on opening the receivers (default "
                        f"{STARTUP_TIMEOUT_S:.0f})")
    p.add_argument("--diagnostic", action="store_true",
                   help="mark the result diagnostic and allow a short window")
    args = p.parse_args(argv)
    if args.window_secs < LIVE_WINDOW_S and not args.diagnostic:
        p.error(f"--window-secs below {LIVE_WINDOW_S:.0f} needs --diagnostic")
    if args.window_secs <= 0 or args.warmup_secs < 0 or args.startup_timeout_secs <= 0:
        p.error("the window, warmup and startup bounds must be positive")
    return args


def _wait_inputs_healthy(child, names, scrape, progress, deadline):
    """None once every input has opened at its native rate, every source's
    health series reads 1 and every source has a bandState tick; else the
    observed startup error, ending the run before its window starts."""
    while time.monotonic() < deadline:
        if not child.alive():
            return f"manta exited during startup: {' | '.join(child.tail())}"
        try:
            metrics = scrape() or {}
        except OSError:
            metrics = {}
        rates, _ = parse_stderr_evidence("\n".join(child.tail(count=200)))
        healthy = all(metrics.get((HEALTH_SERIES, name)) == 1.0 for name in names)
        ticking = all(progress.latest(name) is not None for name in names)
        opened = all(name in rates for name in names)
        if healthy and ticking and opened:
            return None
        time.sleep(1.0)
    return "startup timed out after the configured bound: " + \
        " | ".join(child.tail())


def _scrape_or_none(ports):
    """A /metrics scrape that returns None instead of raising when manta has
    closed its listener: a dead daemon ends the window, not the script."""
    try:
        return get_metrics_text("127.0.0.1", ports["metrics"])
    except OSError:
        return None


def live_main(argv):
    args = parse_live_args(argv)
    if not sys.platform.startswith("linux"):
        print("live mode reads /proc and needs Linux", file=sys.stderr)
        return EXIT_INVALID
    if tomllib is None:
        print("live mode needs Python 3.11+ (tomllib)", file=sys.stderr)
        return EXIT_INVALID
    manta = os.path.abspath(args.manta)
    problems = check_manta(manta)
    doc = None
    try:
        with open(args.config, "rb") as f:
            doc = tomllib.load(f)
    except (OSError, ValueError) as e:
        problems.append(f"{args.config}: cannot read the config: {e}")
    if doc is not None:
        problems += live_config_problems(doc)
    if problems:
        for line in problems:
            print(line, file=sys.stderr)
        return EXIT_INVALID
    out = prepare_out(args.out)
    scratch = os.path.join(out, "scratch")
    inputs = doc["input"]
    names = [e["name"] for e in inputs]
    run_config = os.path.join(scratch, "live-run.toml")
    with open(run_config, "w") as f:
        f.write(live_run_config_toml(inputs))
    trace = {
        "mode": "live",
        "ticket": "MAN-747",
        "diagnostic": args.diagnostic,
        "manta_path": manta,
        "manta_sha256": file_sha256(manta),
        "config": {"path": os.path.abspath(args.config),
                   "sha256": file_sha256(args.config),
                   "derived_path": run_config,
                   "inputs": [{"name": e["name"], "freq_hz": e["freq_hz"]}
                              for e in inputs]},
        "inputs": [{"name": e["name"], "freq_hz": e["freq_hz"]} for e in inputs],
        "startup": {"timeout_s": args.startup_timeout_secs, "all_healthy": False,
                    "error": None, "input_rates": {}, "banner": None, "ports": {}},
        "window": {},
        "progress": {},
        "loss": {},
        "health": {},
        "reconnect_evidence": [],
        "listener": {"connected": False, "client_loss": False},
        "manta": {"exit": None, "exited_early": False},
        "cpu": {"clk_tck": os.sysconf("SC_CLK_TCK")
                if hasattr(os, "sysconf") else 100},
        "hardware": hardware_facts(),
        "figures": {},
        "window_args": {"window_secs": args.window_secs,
                        "warmup_secs": args.warmup_secs},
    }
    workdir = os.path.join(scratch, "live")
    os.makedirs(workdir, exist_ok=True)
    child = LiveChild([manta, "run", "--config", run_config], child_env(), workdir,
                      os.path.join(out, "logs", "manta.stderr.log"))
    progress = LiveProgress()
    ticks_path = os.path.join(out, "runs", "bandstate.jsonl")
    metrics_snapshots = []
    try:
        startup_deadline = time.monotonic() + args.startup_timeout_secs
        banner = child.wait_for("listening:", startup_deadline)
        trace["startup"]["banner"] = banner
        ports = parse_banner_ports(banner) if banner else {}
        trace["startup"]["ports"] = ports
        if banner is None:
            trace["startup"]["error"] = "no listening banner within the startup " \
                "bound: " + " | ".join(child.tail())
        elif "live" not in ports or "metrics" not in ports:
            trace["startup"]["error"] = f"the banner names no live or metrics port: {banner}"
        else:
            live_sock = socket.create_connection(("127.0.0.1", ports["live"]),
                                                 timeout=5.0)
            trace["listener"]["connected"] = True
            stop = threading.Event()
            ticks_file = open(ticks_path, "w")
            reader = threading.Thread(
                target=_pump_live_state,
                args=(live_sock, progress, stop, ticks_file),
                daemon=True,
            )
            reader.start()

            def scrape():
                text = _scrape_or_none(ports)
                if text is not None:
                    metrics_snapshots.append(text)
                    return parse_metrics(text)
                return None

            trace["startup"]["error"] = _wait_inputs_healthy(
                child, names, scrape, progress, startup_deadline
            )
            if trace["startup"]["error"] is None:
                trace["startup"]["all_healthy"] = True
                rates, _ = parse_stderr_evidence("\n".join(child.tail(count=400)))
                trace["startup"]["input_rates"] = rates
                _live_window(child, names, scrape, progress, trace,
                             metrics_snapshots, ticks_file, stop, reader, args)
            stop.set()
            reader.join(timeout=5.0)
            ticks_file.close()
            if progress.client_loss and not trace["manta"]["exited_early"] \
                    and child.alive():
                trace["listener"]["client_loss"] = True
    finally:
        was_alive = child.alive()
        trace["manta"]["exit"] = child.stop()
        if trace["startup"]["error"] is None and not trace["startup"]["all_healthy"]:
            trace["startup"]["error"] = "the receivers never opened healthy: " + \
                " | ".join(child.tail())
        if not was_alive:
            trace["manta"]["exited_early"] = True
        after = hardware_facts()
        trace["hardware"]["throttled_before"] = trace["hardware"].get("throttled")
        if after.get("throttled"):
            trace["hardware"]["throttled"] = after["throttled"]
        if metrics_snapshots:
            with open(os.path.join(out, "logs", "metrics-last.txt"), "w") as f:
                f.write(metrics_snapshots[-1])
        trace["reconnect_evidence"] = scan_reconnect_evidence(child.lines)
    verdict, reasons = score_live(trace, window_s=args.window_secs)
    return _live_report(out, trace, verdict, reasons)


def _pump_live_state(sock, progress, stop, ticks_file):
    """Consumes the raw live-state stream without sending bytes, keeping the
    timestamped `bandState` records needed for progress and copying every
    line to the evidence file. A closed connection while manta still runs is
    client loss: the collector's fault, invalid evidence, not a measurement."""
    sock.settimeout(1.0)
    buf = b""
    while not stop.is_set():
        try:
            chunk = sock.recv(65536)
        except socket.timeout:
            continue
        except OSError:
            progress.client_loss = True
            break
        if not chunk:
            progress.client_loss = True
            break
        buf += chunk
        while b"\n" in buf:
            raw, buf = buf.split(b"\n", 1)
            line = raw.decode("utf-8", "replace")
            ticks_file.write(line + "\n")
            tick = bandstate_tick(line)
            if tick is not None:
                progress.record(tick[0], tick[1], time.monotonic(), time.time())
    ticks_file.flush()


def _live_window(child, names, scrape, progress, trace, metrics_snapshots,
                 ticks_file, stop, reader, args):
    """The warmup, the scored window and the final counter scrape, in trace
    form: window endpoints on both clocks, every tick, loss deltas, health
    minima, CPU counter endpoints and the per-checkpoint tick samples."""
    if args.warmup_secs:
        time.sleep(args.warmup_secs)
    start_metrics = scrape()
    start_utc = time.time()
    start_mono = time.monotonic()
    trace["window"] = {"start_mono_s": start_mono, "start_utc_s": start_utc,
                       "end_mono_s": None, "end_utc_s": None}
    for name in names:
        trace["progress"][name] = progress.snapshot(name)
    start_loss = _loss_snapshot(start_metrics, names)
    _cpu_snapshot(trace, child)
    health_min = {name: 1 for name in names}
    checkpoints = []
    end_mono = start_mono + args.window_secs
    while True:
        left = end_mono - time.monotonic()
        if left <= 0:
            break
        time.sleep(min(LIVE_CHECKPOINT_S, left))
        metrics = scrape()
        if not child.alive() or metrics is None:
            if time.monotonic() < end_mono - 1.0:
                trace["manta"]["exited_early"] = True
            break
        now = time.monotonic()
        _cpu_snapshot(trace, child)
        for name in names:
            tick = progress.latest(name)
            checkpoints.append({"at_s": now - start_mono, "source": name,
                                "ts": None if tick is None else tick[1]})
            value = metrics.get((HEALTH_SERIES, name))
            if value is not None:
                health_min[name] = min(health_min.get(name, 1.0), value)
    end_metrics = scrape()
    end_utc = time.time()
    end_mono = time.monotonic()
    trace["window"]["end_mono_s"] = end_mono
    trace["window"]["end_utc_s"] = end_utc
    for name in names:
        trace["progress"][name] = progress.snapshot(name)
    end_loss = _loss_snapshot(end_metrics, names)
    for name in names:
        trace["loss"][name] = {}
        for family in LOSS_SERIES + (OUTAGES_SERIES,):
            start = (start_loss.get(name) or {}).get(family)
            end = (end_loss.get(name) or {}).get(family)
            trace["loss"][name][family] = (
                [start, end] if start is not None and end is not None else None
            )
        trace["health"][name] = {
            "min": health_min.get(name),
            "samples": len(metrics_snapshots),
        }
    _cpu_snapshot(trace, child)
    trace["checkpoints"] = checkpoints
    trace["metrics_scrapes"] = len(metrics_snapshots)
    trace["bandstate_records"] = progress.records


def _loss_snapshot(metrics, names):
    """{name: {family: value|None}} from one metrics scrape; a series the
    scrape cannot supply reads None, which the scorer reports as missing
    evidence."""
    if not metrics:
        return {name: {family: None
                       for family in LOSS_SERIES + (OUTAGES_SERIES,)}
                for name in names}
    return {
        name: {family: metrics.get((family, name))
               for family in LOSS_SERIES + (OUTAGES_SERIES,)}
        for name in names
    }


def _cpu_snapshot(trace, child):
    """Process and host CPU counter endpoints from /proc: utime+stime of
    manta's pid, the aggregate idle of /proc/stat (iowait is a separate field
    and never counted as idle), and the cores online now."""
    pid_text = read_proc(f"/proc/{child.proc.pid}/stat")
    stat_text = read_proc("/proc/stat")
    cpu = trace["cpu"]
    if pid_text is not None:
        utime, stime = parse_pid_stat(pid_text)
        process = cpu.setdefault("process", {})
        for key, value in (("utime", utime), ("stime", stime)):
            pair = process.setdefault(key, [value, value])
            pair[1] = value
    if stat_text is not None:
        info = parse_proc_stat(stat_text)
        host = cpu.setdefault("host", {})
        if info["idle"] is not None:
            pair = host.setdefault("idle", [info["idle"], info["idle"]])
            pair[1] = info["idle"]
        if info["iowait"] is not None:
            pair = host.setdefault("iowait", [info["iowait"], info["iowait"]])
            pair[1] = info["iowait"]
        if info["cores"] is not None:
            cpu["cores_online"] = info["cores"]


def _live_report(out, trace, verdict, reasons):
    hardware = trace.get("hardware") or {}
    window = trace.get("window") or {}
    figures = trace.get("figures") or {}
    md = [
        f"manta: {trace['manta_path']} sha256 {trace['manta_sha256'][:16]}",
        f"config: {trace['config']['path']} sha256 "
        f"{trace['config']['sha256'][:16]}",
        f"receivers: {', '.join(e['name'] for e in trace['inputs'])}",
    ]
    if hardware.get("board"):
        md.append(
            f"host: {hardware['board']}, governor {hardware.get('governor')}, "
            f"throttled {hardware.get('throttled')}"
        )
    else:
        md.append("host: no board metadata (not a qualified Pi 4)")
    if window.get("start_mono_s") is not None and \
            window.get("end_mono_s") is not None:
        md.append(
            f"window: {window['end_mono_s'] - window['start_mono_s']:.0f} s of "
            f"steady state, {trace.get('bandstate_records', 0)} bandState records, "
            f"{trace.get('metrics_scrapes', 0)} metric scrapes"
        )
    if figures:
        md.append(
            f"cpu: {figures.get('process_cores', 0.0):.2f} process cores, "
            f"{figures.get('idle_cores', 0.0):.2f} idle cores"
        )
    if trace.get("diagnostic"):
        md.append("DIAGNOSTIC result: not a qualification")
    md.append("")
    md.append(verdict_line(verdict, reasons))
    report = dict(trace)
    report["verdict"] = verdict
    report["reasons"] = reasons
    report["markdown"] = render_report(md)
    with open(os.path.join(out, "results.json"), "w") as f:
        json.dump(report, f, indent=2)
    with open(os.path.join(out, "results.md"), "w") as f:
        f.write(report["markdown"])
    print(report["markdown"], end="")
    return exit_code_of(verdict)


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if argv and argv[0] in ("single", "replay", "live"):
        mode, rest = argv[0], argv[1:]
        if mode == "single":
            return single_main(rest)
        if mode == "replay":
            return replay_main(rest)
        return live_main(rest)
    print(__doc__.split("\n\n")[0], file=sys.stderr)
    print("usage: man747-acceptance.py {single|replay|live} ...", file=sys.stderr)
    return EXIT_INVALID


if __name__ == "__main__":
    sys.exit(main())
