#!/usr/bin/env python3
"""MAN-528: A/B the release profile on the shipped `manta decode` binary.

Builds `manta` once per release-profile variant (`lto`, `codegen-units`, `panic`, set through
`CARGO_PROFILE_RELEASE_*` so no source edit is needed), records each binary's size and build cost,
then times `manta decode <scene> --json` on the MAN-49 CPU-budget scene that
`crates/manta-engine/tests/cpu_budget.rs`'s `write_cpu_budget_scene` renders. The verdict comes
from `choose()`, a decision rule fixed in advance (decision D4 of
docs/DECISIONS/2026-11-10-man528-release-profile.md):

1. Drop any variant whose decode output digest differs from base on any run.
2. Drop any variant with `panic = "abort"` (decision D2). It is still reported.
3. margin = max(3%, (base median - base min) / base median). A variant wins on speed when its
   median CPU is below base median x (1 - margin) and its best-of-N CPU is below
   base min x (1 - margin). Among winners, pick the lowest median; ties go to the smaller binary,
   then to variant order.
4. Otherwise, among the remaining variants (base included) whose clean-build CPU seconds stay
   within +50% of base, pick the smallest binary; ties go to variant order.

The rule reads the single-thread mode (`RAYON_NUM_THREADS=1`, plus `taskset -c N` on Linux with
`--cpu N`), which matches the Pi 4 budget of one core. The multi-thread mode is informational and
is never pinned to one CPU.

Unix only (it uses os.wait4 for child CPU time). Run from the repo root, e.g. on a Pi 4:

    python3 scripts/release-profile-ab.py --out /tmp/ab --threads 1,all --cpu 3 --reps 7

and on macOS (no taskset there, so no --cpu):

    python3 scripts/release-profile-ab.py --out /tmp/ab --threads 1,all --reps 7

MAN-761 adds a `compare` mode for a PREBUILT pair: the pinned-profile release binary and its
profile-guided (PGO) build. It builds nothing. It decodes every input in an ordered JSON list
(`[{"id": ..., "path": ..., "decode_args": [...]}]`, paths relative to the list file; use
absolute paths inside `decode_args`) with both binaries, the same argv and environment
(`RAYON_NUM_THREADS=1`), and compares raw `manta decode --json` stdout byte for byte. stderr is
kept apart. Default: one parity pass. `--reps N` adds a warm-up per input and arm, then N timed
rounds that alternate which arm runs first (Pi 4: `--reps 3`). `--pi5-gate` is the ticket's Pi 5
verdict: exactly four 300 s, 96 kS/s inputs (160, 40, 20, 15 m), three rounds, and PASS only when
the sum of per-input minimum user+system CPU seconds of the PGO arm is at most 120.5, below the
pinned arm's sum, and every decode (warm-ups included) succeeded with identical stdout:

    python3 scripts/release-profile-ab.py compare --pinned-bin "$pinned" --pgo-bin "$candidate" \
        --inputs four_bands.json --out /tmp/pi5 --pi5-gate

Exit 0 on PASS, 1 on a failed decode, a stdout difference or a missed Pi 5 verdict, 2 on bad
arguments or inputs (checked before any decode). Writes results.json and results.md in --out,
with both binaries' SHA-256, every output digest and the first differing byte of a mismatch.

Tests: python3 -m unittest scripts.tests.test_release_profile_ab -v
"""
import argparse
import gzip
import hashlib
import json
import os
import platform
import re
import shutil
import statistics
import struct
import subprocess
import sys
import time

ROOT = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

# name -> (lto, codegen-units, panic). Base names Cargo's release defaults explicitly, so it still
# means "no [profile.release]" after Cargo.toml pins one.
VARIANTS = {
    "base": ("false", "16", "unwind"),
    "thin": ("thin", "16", "unwind"),
    "fat": ("fat", "16", "unwind"),
    "cu1": ("false", "1", "unwind"),
    "thin_cu1": ("thin", "1", "unwind"),
    "fat_cu1": ("fat", "1", "unwind"),
    "abort": ("false", "16", "abort"),
    "fat_cu1_abort": ("fat", "1", "abort"),
}
ENV_KEYS = (
    "CARGO_PROFILE_RELEASE_LTO",
    "CARGO_PROFILE_RELEASE_CODEGEN_UNITS",
    "CARGO_PROFILE_RELEASE_PANIC",
)
HOP_RATE_HZ = 375.0  # manta_decode::FO_HZ (crates/manta-decode/src/lib.rs)
SPEED_MARGIN = 0.03
BUILD_CPU_CAP = 0.50
INELIGIBLE = {"panic": "abort"}
MODES = ("1", "all")
SCENE_NAME = "cpu_budget"


def variant_env(name, env=None):
    """A copy of `env` (default: os.environ) with the variant's three profile keys set."""
    if name not in VARIANTS:
        raise ValueError(f"unknown variant {name!r}; known: {', '.join(VARIANTS)}")
    out = dict(os.environ if env is None else env)
    for key, value in zip(ENV_KEYS, VARIANTS[name]):
        out[key] = value
    return out


def build_command():
    """The shipped build, as every release route runs it."""
    return ["cargo", "build", "--release", "--locked", "-p", "manta-cli"]


def scene_command():
    """Renders the MAN-49 scene through the harness's own writer test."""
    return [
        "cargo", "test", "--release", "--locked", "-p", "manta-engine", "--test", "cpu_budget",
        "write_cpu_budget_scene", "--", "--ignored", "--exact", "--nocapture",
    ]


def decode_command(binary, wav, mode, cpu=None):
    argv = [binary, "decode", wav, "--json"]
    if mode == "1" and cpu is not None:
        argv = ["taskset", "-c", str(cpu)] + argv
    return argv


def decode_env(mode, env=None):
    out = dict(os.environ if env is None else env)
    if mode == "1":
        out["RAYON_NUM_THREADS"] = "1"
    else:
        out.pop("RAYON_NUM_THREADS", None)
    return out


def run_measured(argv, env, stdout=None, stderr=None, cwd=None):
    """Runs argv to completion; returns wall seconds, user+sys CPU seconds of the child and the
    descendants it waited for, max RSS in KiB (Linux) or bytes (macOS), and the exit code."""
    start = time.monotonic()
    proc = subprocess.Popen(argv, env=env, stdout=stdout, stderr=stderr, cwd=cwd)
    _, status, usage = os.wait4(proc.pid, 0)
    wall = time.monotonic() - start
    code = os.waitstatus_to_exitcode(status)
    proc.returncode = code
    return {
        "wall_s": wall,
        "cpu_s": usage.ru_utime + usage.ru_stime,
        "maxrss": usage.ru_maxrss,
        "exit": code,
    }


def wav_info(path):
    """Reads the RIFF `fmt `/`data` chunks; works for 32-bit float WAVs, which Python's `wave`
    module refuses."""
    with open(path, "rb") as f:
        head = f.read(12)
        if len(head) != 12 or head[:4] != b"RIFF" or head[8:12] != b"WAVE":
            raise ValueError(f"{path}: not a RIFF/WAVE file")
        fmt = None
        data_size = None
        while True:
            chunk = f.read(8)
            if len(chunk) < 8:
                break
            cid, size = chunk[:4], struct.unpack("<I", chunk[4:])[0]
            if cid == b"fmt ":
                body = f.read(size)
                tag, channels, rate, _byte_rate, block_align, bits = struct.unpack(
                    "<HHIIHH", body[:16]
                )
                fmt = {"format_tag": tag, "channels": channels, "rate": rate,
                       "block_align": block_align, "bits": bits}
            elif cid == b"data":
                data_size = size
                f.seek(size, os.SEEK_CUR)
            else:
                f.seek(size, os.SEEK_CUR)
            if size % 2:
                f.seek(1, os.SEEK_CUR)
    if fmt is None or data_size is None:
        raise ValueError(f"{path}: missing fmt or data chunk")
    if fmt["block_align"] == 0 or fmt["rate"] == 0:
        raise ValueError(f"{path}: zero block_align or sample rate")
    fmt["frames"] = data_size // fmt["block_align"]
    return fmt


def wav_duration_s(path):
    info = wav_info(path)
    return info["frames"] / info["rate"]


def summarize(values):
    """min, median, max and spread ((max - min) / min) of a non-empty list."""
    if not values:
        raise ValueError("no values to summarize")
    lo, hi = min(values), max(values)
    return {
        "n": len(values),
        "min": lo,
        "median": statistics.median(values),
        "max": hi,
        "spread": (hi - lo) / lo if lo > 0 else 0.0,
    }


def per_hop_us(cpu_s, audio_s):
    """CPU microseconds per decoder hop: cpu_s / (audio_s x 375 Hz)."""
    return cpu_s / (audio_s * HOP_RATE_HZ) * 1e6


def _ineligible_reason(record):
    for key, value in INELIGIBLE.items():
        if record.get(key) == value:
            return f'{key} = "{value}", decision D2'
    return None


def choose(results, mode="1"):
    """Decision D4. `results` maps variant name -> record with `panic`, `size_bytes`,
    `build_cpu_s` and `runs[mode]` (a list of {"cpu_s", "sha256"}). Returns
    (winner, reason, ineligible), where ineligible is a list of (name, why)."""
    if "base" not in results:
        raise ValueError("results have no base variant")
    order = [n for n in VARIANTS if n in results] + sorted(n for n in results if n not in VARIANTS)

    def runs(name):
        r = results[name]["runs"].get(mode) or []
        if not r:
            raise ValueError(f"{name} has no runs in mode {mode!r}")
        return r

    base_digests = {run["sha256"] for run in runs("base")}
    if len(base_digests) != 1:
        raise ValueError("base decode output differs between its own runs")
    ref = next(iter(base_digests))

    ineligible = []
    eligible = []
    for name in order:
        rec = results[name]
        if any(run["sha256"] != ref for run in runs(name)):
            ineligible.append((name, "decode output differs from base"))
            continue
        why = _ineligible_reason(rec)
        if why:
            ineligible.append((name, why))
            continue
        eligible.append(name)

    stats = {n: summarize([run["cpu_s"] for run in runs(n)]) for n in eligible}
    base = stats["base"]
    if base["min"] <= 0:
        raise ValueError("base decode used no measurable CPU time; check the scene")
    margin = max(SPEED_MARGIN, (base["median"] - base["min"]) / base["median"])
    rank = {n: i for i, n in enumerate(order)}
    fast = [
        n for n in eligible
        if n != "base"
        and stats[n]["median"] < base["median"] * (1 - margin)
        and stats[n]["min"] < base["min"] * (1 - margin)
    ]
    if fast:
        winner = min(fast, key=lambda n: (stats[n]["median"], results[n]["size_bytes"], rank[n]))
        gain = 1 - stats[winner]["median"] / base["median"]
        reason = (
            f"speed winner: median CPU {gain:.1%} below base, beyond the {margin:.1%} margin on "
            f"both median and best-of-N"
        )
        return winner, reason, ineligible

    cap = results["base"]["build_cpu_s"] * (1 + BUILD_CPU_CAP)
    affordable = [n for n in eligible if results[n]["build_cpu_s"] <= cap]
    winner = min(affordable, key=lambda n: (results[n]["size_bytes"], rank[n]))
    reason = (
        f"no speed winner: no variant beat base by more than {margin:.1%} on both median and "
        f"best-of-N; smallest binary within +{BUILD_CPU_CAP:.0%} build CPU"
    )
    return winner, reason, ineligible


def format_ineligible(ineligible):
    groups = {}
    for name, why in ineligible:
        groups.setdefault(why, []).append(name)
    if not groups:
        return "ineligible: none"
    return "ineligible: " + "; ".join(f"{', '.join(names)} ({why})" for why, names in groups.items())


def render_markdown(host, results, verdict, audio_s=None):
    winner, reason, ineligible = verdict
    lines = [
        "host: {machine}, {platform}, {cpu_model} x{cpus}, {rustc}, commit {commit}".format(
            **{k: host.get(k, "?") for k in
               ("machine", "platform", "cpu_model", "cpus", "rustc", "commit")}
        ),
    ]
    if host.get("load_start") or host.get("load_end"):
        lines.append(f"load average: start {host.get('load_start')}, end {host.get('load_end')}")
    if host.get("cpu_pin") is not None:
        lines.append(f"single-thread runs pinned with taskset -c {host['cpu_pin']}")
    for key in ("throttled_start", "throttled_end", "arm_clock_start", "arm_clock_end"):
        if host.get(key):
            lines.append(f"{key}: {host[key]}")
    if audio_s:
        lines.append(f"scene: {audio_s:.1f} s of audio = {audio_s * HOP_RATE_HZ:,.0f} hops")
    lines += [
        "",
        "| variant | lto | cgu | panic | size B | gzip -9 B | build wall s | build CPU s |",
        "|---|---|---|---|---|---|---|---|",
    ]
    names = [n for n in VARIANTS if n in results]
    for n in names:
        r = results[n]
        lines.append(
            f"| {n} | {r['lto']} | {r['codegen_units']} | {r['panic']} | {r['size_bytes']} | "
            f"{r['gzip_bytes']} | {r['build_wall_s']:.1f} | {r['build_cpu_s']:.1f} |"
        )
    lines += [
        "",
        "| variant | mode | runs | CPU min s | CPU median s | spread | median us/hop | output sha256 |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for mode in MODES:
        for n in names:
            runs = results[n]["runs"].get(mode)
            if not runs:
                continue
            s = summarize([run["cpu_s"] for run in runs])
            hop = f"{per_hop_us(s['median'], audio_s):.1f}" if audio_s else "?"
            digests = sorted({run["sha256"][:16] for run in runs})
            label = "1 thread" if mode == "1" else "all threads"
            lines.append(
                f"| {n} | {label} | {s['n']} | {s['min']:.2f} | {s['median']:.2f} | "
                f"{s['spread']:.1%} | {hop} | {' '.join(digests)} |"
            )
    lines += ["", format_ineligible(ineligible), f"verdict: {winner} ({reason})"]
    return "\n".join(lines) + "\n"


def _capture(argv):
    try:
        return subprocess.run(argv, capture_output=True, text=True, check=False).stdout.strip()
    except OSError:
        return ""


ARM_PARTS = {"0xd03": "Cortex-A53", "0xd08": "Cortex-A72", "0xd0b": "Cortex-A76"}


def cpu_model_from_cpuinfo(text):
    """x86 names the CPU in `model name`; a Pi 4's aarch64 kernel has no such key, so fall back
    to `Model` (the board) plus the ARM `CPU part` (0xd08 is a Cortex-A72)."""
    first = {}
    for line in text.splitlines():
        if ":" in line:
            key, value = line.split(":", 1)
            first.setdefault(key.strip().lower(), value.strip())
    if first.get("model name"):
        return first["model name"]
    part = first.get("cpu part", "").lower()
    core = ARM_PARTS.get(part, f"ARM part {part}" if part else "")
    board = first.get("model") or first.get("hardware") or ""
    return ", ".join(x for x in (board, core) if x)


def host_facts(cpu_pin):
    model = ""
    if os.path.exists("/proc/cpuinfo"):
        with open("/proc/cpuinfo") as f:
            model = cpu_model_from_cpuinfo(f.read())
    if not model and sys.platform == "darwin":
        model = _capture(["sysctl", "-n", "machdep.cpu.brand_string"])
    facts = {
        "machine": platform.machine(),
        "platform": platform.platform(),
        "cpu_model": model or "unknown CPU",
        "cpus": os.cpu_count(),
        "rustc": _capture(["rustc", "-V"]),
        "commit": _capture(["git", "-C", ROOT, "rev-parse", "HEAD"]),
        "load_start": "/".join(f"{x:.2f}" for x in os.getloadavg()),
        "cpu_pin": cpu_pin,
    }
    if shutil.which("vcgencmd"):
        facts["throttled_start"] = _capture(["vcgencmd", "get_throttled"])
        facts["arm_clock_start"] = _capture(["vcgencmd", "measure_clock", "arm"])
    return facts


def _parse_list(text, known, what):
    items = [x.strip() for x in text.split(",") if x.strip()]
    bad = [x for x in items if x not in known]
    if bad:
        raise argparse.ArgumentTypeError(f"unknown {what}: {', '.join(bad)}")
    return items


def parse_args(argv):
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--out", required=True, help="scratch directory for targets, binaries, results")
    p.add_argument("--variants", default=",".join(VARIANTS),
                   help="comma list (default: all 8); base is always added")
    p.add_argument("--reps", type=int, default=7, help="timed rounds per variant and mode")
    p.add_argument("--threads", default="1",
                   help="comma list of modes: 1 (verdict) and/or all (informational)")
    p.add_argument("--cpu", type=int, default=None,
                   help="Linux only: pin single-thread decodes with taskset -c N")
    p.add_argument("--scene", default=None, help="reuse a directory holding cpu_budget.wav")
    p.add_argument("--dry-run", action="store_true", help="print the commands, run nothing")
    args = p.parse_args(argv)
    try:
        chosen = set(_parse_list(args.variants, VARIANTS, "variant")) | {"base"}
        args.variants = [n for n in VARIANTS if n in chosen]
        args.modes = [m for m in MODES if m in _parse_list(args.threads, MODES, "thread mode")]
    except argparse.ArgumentTypeError as e:
        p.error(str(e))
    if not args.modes:
        p.error("--threads names no mode")
    if args.reps < 1:
        p.error("--reps must be at least 1")
    if args.cpu is not None and not sys.platform.startswith("linux"):
        p.error("--cpu needs taskset, which only Linux has; drop it on this platform")
    return args


# MAN-761: compare a prebuilt pinned / profile-guided pair (see the module docstring).
ARMS = ("pinned", "pgo")
PI5_CAP_CPU_S = 120.5
PI5_INPUTS = 4
PI5_DURATION_S = 300.0
PI5_DURATION_TOL_S = 0.5
PI5_RATE_HZ = 96_000
PI5_REPS = 3
INPUT_ID = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
INPUT_KEYS = {"id", "path", "decode_args"}


def load_inputs(path):
    """The ordered input list as [{"id", "path" (absolute), "decode_args"}]. Raises ValueError
    naming every problem: not a non-empty array, a bad or duplicate id, a missing recording, or
    decode_args that is not a list of strings."""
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
        extra = sorted(set(item) - INPUT_KEYS)
        if extra:
            problems.append(f"{where}: unknown keys {', '.join(extra)}")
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
        args = item.get("decode_args", [])
        if not isinstance(args, list) or not all(isinstance(a, str) for a in args):
            problems.append(f"{where}: decode_args must be a list of strings")
            args = []
        entries.append({"id": ident, "path": full, "decode_args": list(args)})
    if problems:
        raise ValueError("\n".join(problems))
    return entries


def pi5_input_problems(entries, info=wav_info):
    """Why `entries` is not the ticket's Pi 5 set: four 300 s, 96 kS/s WAVs. Empty when it is."""
    problems = []
    if len(entries) != PI5_INPUTS:
        problems.append(f"--pi5-gate needs exactly {PI5_INPUTS} inputs (160, 40, 20 and 15 m), "
                        f"got {len(entries)}")
    for e in entries:
        try:
            i = info(e["path"])
        except (OSError, ValueError) as err:
            problems.append(f"{e['id']}: {err}")
            continue
        if i["rate"] != PI5_RATE_HZ:
            problems.append(f"{e['id']}: {i['rate']} Hz; --pi5-gate needs {PI5_RATE_HZ} Hz")
        seconds = i["frames"] / i["rate"]
        if abs(seconds - PI5_DURATION_S) > PI5_DURATION_TOL_S:
            problems.append(f"{e['id']}: {seconds:.1f} s; --pi5-gate needs "
                            f"{PI5_DURATION_S:.0f} s")
    return problems


def file_sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def first_difference(a, b):
    """Byte offset of the first difference between two files, or None when they are equal. A
    file that is a strict prefix of the other differs at its own length."""
    with open(a, "rb") as fa, open(b, "rb") as fb:
        offset = 0
        while True:
            x, y = fa.read(1 << 16), fb.read(1 << 16)
            if x != y:
                n = min(len(x), len(y))
                for i in range(n):
                    if x[i] != y[i]:
                        return offset + i
                return offset + n
            if not x:
                return None
            offset += len(x)


def compare_decode_command(binary, path, decode_args):
    return [binary, "decode", path, "--json"] + list(decode_args)


def decode_schedule(entries, reps):
    """[(label, entry, arm)] in run order, one decode at a time. reps 0: one parity pass, pinned
    then pgo per input. Otherwise a warm-up of both arms per input, then `reps` rounds over the
    inputs in list order; round r runs the arms rotated by r, so each goes first in turn."""
    if reps == 0:
        return [("parity", e, arm) for e in entries for arm in ARMS]
    schedule = [("warmup", e, arm) for e in entries for arm in ARMS]
    for r in range(reps):
        order = ARMS[r % len(ARMS):] + ARMS[:r % len(ARMS)]
        schedule += [(f"round{r + 1}", e, arm) for e in entries for arm in order]
    return schedule


def compare_pair(bins, entries, out, reps, runner=run_measured):
    """Runs decode_schedule(); returns one record per input with every decode, its exit code,
    stdout digest and any problem (a failed decode or stdout that differs from the input's
    first successful decode, warm-ups included), plus the timed CPU seconds per arm."""
    for sub in ("runs", "logs"):
        os.makedirs(os.path.join(out, sub), exist_ok=True)
    records = {
        e["id"]: {"id": e["id"], "path": e["path"], "decode_args": e["decode_args"],
                  "decodes": [], "reference": None, "cpu_s": {arm: [] for arm in ARMS}}
        for e in entries
    }
    for label, entry, arm in decode_schedule(entries, reps):
        rec = records[entry["id"]]
        argv = compare_decode_command(bins[arm], entry["path"], entry["decode_args"])
        stdout_path = os.path.join(out, "runs", f"{entry['id']}.{arm}.{label}.json")
        err_path = os.path.join(out, "logs", f"{entry['id']}.{arm}.stderr.log")
        with open(stdout_path, "wb") as sink, open(err_path, "ab") as err:
            r = runner(argv, decode_env("1"), stdout=sink, stderr=err)
        d = {"label": label, "arm": arm, "exit": r["exit"], "cpu_s": r.get("cpu_s"),
             "wall_s": r.get("wall_s"), "stdout": stdout_path,
             "bytes": os.path.getsize(stdout_path), "sha256": file_sha256(stdout_path)}
        if r["exit"] != 0:
            d["problem"] = f"exited {r['exit']}; see {err_path}"
        elif rec["reference"] is None:
            rec["reference"] = stdout_path
        else:
            offset = first_difference(rec["reference"], stdout_path)
            if offset is not None:
                d["first_difference"] = offset
                d["problem"] = (f"stdout differs from {os.path.basename(rec['reference'])} "
                                f"at byte {offset}")
        if label.startswith("round"):
            rec["cpu_s"][arm].append(r.get("cpu_s"))
        rec["decodes"].append(d)
        status = d.get("problem", "ok")
        print(f"{entry['id']} {arm} {label}: {status}", flush=True)
    return [records[e["id"]] for e in entries]


def timing_summary(records):
    """Per input: each arm's timed CPU seconds and their minimum; the sums of those minima and
    the PGO arm's reduction against the pinned arm."""
    bands, sums = [], {arm: 0.0 for arm in ARMS}
    for rec in records:
        row = {"id": rec["id"]}
        for arm in ARMS:
            trials = [c for c in rec["cpu_s"][arm] if c is not None]
            if not trials:
                raise ValueError(f"{rec['id']}: no timed {arm} decode")
            row[arm] = {"trials": trials, "min": min(trials)}
            sums[arm] += row[arm]["min"]
        bands.append(row)
    reduction = 1 - sums["pgo"] / sums["pinned"] if sums["pinned"] > 0 else None
    return {"bands": bands, "sum_min_cpu_s": sums, "reduction": reduction}


def compare_verdict(records, summary=None, pi5=False, cap=PI5_CAP_CPU_S):
    """(passed, reasons). Every decode must succeed with identical stdout; under the Pi 5 gate
    the PGO sum must also be at most `cap` and below the pinned sum (rounded to 1 us)."""
    reasons = [f"{rec['id']} {d['arm']} {d['label']}: {d['problem']}"
               for rec in records for d in rec["decodes"] if d.get("problem")]
    if pi5:
        pgo = round(summary["sum_min_cpu_s"]["pgo"], 6)
        pinned = round(summary["sum_min_cpu_s"]["pinned"], 6)
        if pgo > cap:
            reasons.append(f"PGO total {pgo:.2f} CPU-s is above the {cap} CPU-s cap")
        if pgo >= pinned:
            reasons.append(f"PGO total {pgo:.2f} CPU-s is not below the pinned total "
                           f"{pinned:.2f} CPU-s")
    return not reasons, reasons


def render_compare_markdown(report):
    host = report["host"]
    lines = [
        "host: {machine}, {platform}, {cpu_model} x{cpus}, commit {commit}".format(
            **{k: host.get(k, "?") for k in ("machine", "platform", "cpu_model", "cpus", "commit")}
        ),
    ]
    if host.get("load_start") or host.get("load_end"):
        lines.append(f"load average: start {host.get('load_start')}, end {host.get('load_end')}")
    for key in ("throttled_start", "throttled_end", "arm_clock_start", "arm_clock_end"):
        if host.get(key):
            lines.append(f"{key}: {host[key]}")
    for arm in ARMS:
        b = report["binaries"][arm]
        lines.append(f"{arm}: {b['path']} sha256 {b['sha256']} ({b['size_bytes']} B)")
    lines += [
        f"mode: {report['mode']}",
        "",
        "| input | decodes | pinned stdout sha256 | pgo stdout sha256 | parity |",
        "|---|---|---|---|---|",
    ]
    for rec in report["inputs"]:
        digests = {arm: " ".join(sorted({d["sha256"][:16] for d in rec["decodes"]
                                         if d["arm"] == arm and d["exit"] == 0})) or "-"
                   for arm in ARMS}
        problems = [d["problem"] for d in rec["decodes"] if d.get("problem")]
        parity = "identical" if not problems else problems[0]
        lines.append(f"| {rec['id']} | {len(rec['decodes'])} | {digests['pinned']} | "
                     f"{digests['pgo']} | {parity} |")
    summary = report.get("timing")
    if summary:
        lines += [
            "",
            "| input | pinned CPU s | pinned min s | pgo CPU s | pgo min s | reduction |",
            "|---|---|---|---|---|---|",
        ]
        for row in summary["bands"]:
            p, g = row["pinned"], row["pgo"]
            red = f"{1 - g['min'] / p['min']:.1%}" if p["min"] > 0 else "?"
            lines.append(
                f"| {row['id']} | {' '.join(f'{c:.2f}' for c in p['trials'])} | {p['min']:.2f} | "
                f"{' '.join(f'{c:.2f}' for c in g['trials'])} | {g['min']:.2f} | {red} |"
            )
        sums = summary["sum_min_cpu_s"]
        red = f"{summary['reduction']:.1%}" if summary["reduction"] is not None else "?"
        lines.append(f"| sum of minima | | {sums['pinned']:.2f} | | {sums['pgo']:.2f} | {red} |")
    verdict = report["verdict"]
    lines.append("")
    lines.append("verdict: PASS" if verdict["passed"] else "verdict: FAIL")
    lines += [f"- {r}" for r in verdict["reasons"]]
    return "\n".join(lines) + "\n"


def parse_compare_args(argv):
    p = argparse.ArgumentParser(
        prog="release-profile-ab.py compare",
        description="MAN-761: decode-parity and CPU A/B of a prebuilt pinned / PGO binary pair",
    )
    p.add_argument("--pinned-bin", required=True, help="the pinned-profile release binary")
    p.add_argument("--pgo-bin", required=True, help="the profile-guided candidate binary")
    p.add_argument("--inputs", required=True,
                   help='ordered JSON list of {"id", "path", "decode_args"} entries')
    p.add_argument("--out", required=True, help="directory for outputs, logs and results")
    p.add_argument("--reps", type=int, default=None,
                   help="timed rounds after a warm-up (default 0: one parity pass)")
    p.add_argument("--pi5-gate", action="store_true",
                   help=f"the ticket's Pi 5 verdict: four 300 s 96 kS/s inputs, {PI5_REPS} "
                        f"rounds, PGO sum of minima <= {PI5_CAP_CPU_S} CPU-s")
    args = p.parse_args(argv)
    if args.pi5_gate:
        if args.reps not in (None, PI5_REPS):
            p.error(f"--pi5-gate runs exactly {PI5_REPS} rounds; drop --reps")
        args.reps = PI5_REPS
    elif args.reps is None:
        args.reps = 0
    if args.reps < 0:
        p.error("--reps must be at least 0")
    return args


def compare_main(argv, runner=run_measured):
    args = parse_compare_args(argv)
    bins = {"pinned": os.path.abspath(args.pinned_bin), "pgo": os.path.abspath(args.pgo_bin)}
    problems = [f"--{arm}-bin {path}: not an executable file" for arm, path in bins.items()
                if not (os.path.isfile(path) and os.access(path, os.X_OK))]
    entries = []
    try:
        entries = load_inputs(args.inputs)
    except ValueError as e:
        problems.append(str(e))
    if args.pi5_gate and entries:
        problems += pi5_input_problems(entries)
    if problems:
        for line in problems:
            print(line, file=sys.stderr)
        return 2

    out = os.path.abspath(args.out)
    os.makedirs(out, exist_ok=True)
    host = host_facts(None)
    binaries = {arm: {"path": path, "sha256": file_sha256(path),
                      "size_bytes": os.path.getsize(path)} for arm, path in bins.items()}
    records = compare_pair(bins, entries, out, args.reps, runner)
    summary = timing_summary(records) if args.reps else None
    host["load_end"] = "/".join(f"{x:.2f}" for x in os.getloadavg())
    if shutil.which("vcgencmd"):
        host["throttled_end"] = _capture(["vcgencmd", "get_throttled"])
        host["arm_clock_end"] = _capture(["vcgencmd", "measure_clock", "arm"])
    passed, reasons = compare_verdict(records, summary, pi5=args.pi5_gate)
    if args.pi5_gate:
        mode = f"Pi 5 gate: {PI5_REPS} rounds, PGO sum of minima <= {PI5_CAP_CPU_S} CPU-s"
    elif args.reps:
        mode = f"timing: {args.reps} rounds, parity verdict only"
    else:
        mode = "parity: one decode per input and arm"
    report = {"host": host, "binaries": binaries, "mode": mode, "pi5_gate": args.pi5_gate,
              "reps": args.reps, "inputs": records, "timing": summary,
              "verdict": {"passed": passed, "reasons": reasons}}
    md = render_compare_markdown(report)
    with open(os.path.join(out, "results.json"), "w") as f:
        json.dump(report, f, indent=2)
    with open(os.path.join(out, "results.md"), "w") as f:
        f.write(md)
    print(md, end="")
    return 0 if passed else 1


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if argv and argv[0] == "compare":
        return compare_main(argv[1:])
    args = parse_args(argv)
    out = os.path.abspath(args.out)
    scene_dir = os.path.abspath(args.scene) if args.scene else os.path.join(out, "scene")
    wav = os.path.join(scene_dir, f"{SCENE_NAME}.wav")
    verdict_mode = "1" if "1" in args.modes else "all"
    if args.scene and not os.path.isfile(wav):
        print(f"--scene {args.scene}: no {SCENE_NAME}.wav there", file=sys.stderr)
        return 2

    if args.dry_run:
        if not args.scene:
            print(f"MANTA_CPU_BUDGET_SCENE_DIR={scene_dir} "
                  f"CARGO_TARGET_DIR={os.path.join(out, 'targets', 'scene')} "
                  + " ".join(scene_command()))
        for n in args.variants:
            lto, cgu, panic = VARIANTS[n]
            print(f"CARGO_PROFILE_RELEASE_LTO={lto} CARGO_PROFILE_RELEASE_CODEGEN_UNITS={cgu} "
                  f"CARGO_PROFILE_RELEASE_PANIC={panic} "
                  f"CARGO_TARGET_DIR={os.path.join(out, 'targets', n)} "
                  + " ".join(build_command()))
        for mode in args.modes:
            prefix = "RAYON_NUM_THREADS=1 " if mode == "1" else ""
            for n in args.variants:
                binary = os.path.join(out, "bin", f"manta-{n}")
                print(prefix + " ".join(decode_command(binary, wav, mode, args.cpu))
                      + f"  # x{args.reps} + 1 warm-up")
        if verdict_mode != "1":
            print("note: no single-thread mode, so the verdict would be informational only")
        return 0

    for sub in ("logs", "bin", "runs", "targets"):
        os.makedirs(os.path.join(out, sub), exist_ok=True)
    host = host_facts(args.cpu)

    if not args.scene:
        env = variant_env("base")
        env["CARGO_TARGET_DIR"] = os.path.join(out, "targets", "scene")
        env["MANTA_CPU_BUDGET_SCENE_DIR"] = scene_dir
        print("rendering scene:", " ".join(scene_command()), flush=True)
        with open(os.path.join(out, "logs", "scene.log"), "wb") as log:
            r = run_measured(scene_command(), env, stdout=log, stderr=subprocess.STDOUT, cwd=ROOT)
        if r["exit"] != 0:
            print(f"scene render failed (exit {r['exit']}); see {out}/logs/scene.log",
                  file=sys.stderr)
            return 1
    audio_s = wav_duration_s(wav)

    results = {}
    for n in args.variants:
        lto, cgu, panic = VARIANTS[n]
        target = os.path.join(out, "targets", n)
        # Clean builds only: a target dir left by an earlier run would make this an incremental
        # (near no-op) build and corrupt the build-cost figures the D4 cap reads.
        shutil.rmtree(target, ignore_errors=True)
        env = variant_env(n)
        env["CARGO_TARGET_DIR"] = target
        print(f"building {n} (lto={lto} codegen-units={cgu} panic={panic})", flush=True)
        with open(os.path.join(out, "logs", f"build-{n}.log"), "wb") as log:
            b = run_measured(build_command(), env, stdout=log, stderr=subprocess.STDOUT, cwd=ROOT)
        if b["exit"] != 0:
            print(f"build {n} failed (exit {b['exit']}); see {out}/logs/build-{n}.log",
                  file=sys.stderr)
            return 1
        binary = os.path.join(out, "bin", f"manta-{n}")
        shutil.copy2(os.path.join(target, "release", "manta"), binary)
        with open(binary, "rb") as f:
            blob = f.read()
        results[n] = {
            "lto": lto, "codegen_units": cgu, "panic": panic,
            "size_bytes": len(blob), "gzip_bytes": len(gzip.compress(blob, 9)),
            "build_wall_s": b["wall_s"], "build_cpu_s": b["cpu_s"], "build_maxrss": b["maxrss"],
            "runs": {m: [] for m in args.modes},
        }

    def decode(n, mode, timed):
        binary = os.path.join(out, "bin", f"manta-{n}")
        path = os.path.join(out, "runs", f"{n}-{mode}.json")
        with open(path, "wb") as sink, open(os.path.join(out, "logs", f"decode-{n}.log"), "ab") as err:
            r = run_measured(decode_command(binary, wav, mode, args.cpu), decode_env(mode),
                             stdout=sink, stderr=err, cwd=ROOT)
        if r["exit"] != 0:
            raise RuntimeError(f"{n} decode ({mode}) exited {r['exit']}; see logs/decode-{n}.log")
        h = hashlib.sha256()
        with open(path, "rb") as f:
            for block in iter(lambda: f.read(1 << 20), b""):
                h.update(block)
        if timed:
            results[n]["runs"][mode].append(
                {"cpu_s": r["cpu_s"], "wall_s": r["wall_s"], "sha256": h.hexdigest()}
            )

    try:
        for mode in args.modes:
            for n in args.variants:
                print(f"warm-up {n} ({mode})", flush=True)
                decode(n, mode, timed=False)
        for rnd in range(args.reps):
            k = rnd % len(args.variants)
            order = args.variants[k:] + args.variants[:k]
            for mode in args.modes:
                for n in order:
                    decode(n, mode, timed=True)
            print(f"round {rnd + 1}/{args.reps} done", flush=True)
    except RuntimeError as e:
        partial = os.path.join(out, "results.partial.json")
        with open(partial, "w") as f:
            json.dump({"host": host, "audio_s": audio_s, "results": results, "error": str(e)},
                      f, indent=2)
        print(f"{e}; timings so far are in {partial}", file=sys.stderr)
        return 1

    host["load_end"] = "/".join(f"{x:.2f}" for x in os.getloadavg())
    if shutil.which("vcgencmd"):
        host["throttled_end"] = _capture(["vcgencmd", "get_throttled"])
        host["arm_clock_end"] = _capture(["vcgencmd", "measure_clock", "arm"])
    verdict = choose(results, verdict_mode)
    md = render_markdown(host, results, verdict, audio_s)
    if verdict_mode != "1":
        md += "note: no single-thread mode was run, so this verdict is informational only\n"
    with open(os.path.join(out, "results.json"), "w") as f:
        json.dump({"host": host, "audio_s": audio_s, "results": results,
                   "verdict": {"winner": verdict[0], "reason": verdict[1],
                               "ineligible": verdict[2], "mode": verdict_mode}}, f, indent=2)
    with open(os.path.join(out, "results.md"), "w") as f:
        f.write(md)
    print(md, end="")
    return 0


if __name__ == "__main__":
    sys.exit(main())
