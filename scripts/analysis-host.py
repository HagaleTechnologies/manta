#!/usr/bin/env python3
"""Check an analysis host and audit the recording host (MAN-678).

Analysis is recording replay, grading, scoring and gate work. The audit measures
analysis processes, not total CPU. Exit 0 on pass, 1 on failed check/audit, and
2 on invalid usage or a missing ps. See docs/RUNBOOKS/analysis-host.md and
docs/DECISIONS/2026-12-29-man678-analysis-off-the-recording-host.md.
"""

import argparse
import json
import math
import os
import platform
import re
import shlex
import shutil
import socket
import subprocess
import sys
import time
from datetime import datetime, timezone

ANALYSIS_SUBCOMMANDS = ("decode", "bench", "grade", "gen", "oracle", "beacons")
LIVE_SUBCOMMANDS = ("run", "listen", "soak")
ANALYSIS_SCRIPTS = (
    "score-against-rbn.py",
    "progress-trend.py",
    "corpus.py",
    "ensemble.py",
    "noise-runs.py",
    "engine-overlap.py",
    "confidence-separation.py",
    "score-transcript.py",
    "shadow-compare.py",
    "release-profile-ab.py",
)
EXTERNAL_DRIVERS = ("ab_gate.sh", "pr_gate.sh")
MONITOR_SUBCOMMANDS = {"ensemble.py": ("run-check",)}
MANTA_BIN = re.compile(r"^manta(-[A-Za-z0-9_.-]+)?(\.exe)?$")
INTERPRETER = re.compile(r"^(python[0-9.]*|pypy[0-9.]*|sh|bash|zsh|dash|ksh)$")
BUILD = re.compile(r"\(git ([0-9a-f]{12}|unknown)[;)]")


class ProcessListError(RuntimeError):
    pass


def short_name(name):
    return name.split(".", 1)[0].lower()


def host_label():
    return "%s (%s %s, %s CPUs)" % (
        short_name(socket.gethostname()),
        platform.system(),
        platform.machine(),
        os.cpu_count(),
    )


def host_names():
    names = {short_name(socket.gethostname()), short_name(platform.node())}
    if platform.system() == "Darwin":
        for key in ("LocalHostName", "ComputerName"):
            try:
                result = subprocess.run(
                    ["scutil", "--get", key], capture_output=True, text=True, timeout=30
                )
                if result.returncode == 0:
                    names.add(short_name(result.stdout.strip()))
            except (OSError, subprocess.TimeoutExpired):
                pass
    return names


def first_positional(tokens):
    for index, token in enumerate(tokens):
        if token in ("-c", "-m"):
            return None, []
        if token in ("-W", "-X"):
            return first_positional(tokens[index + 2 :])
        if token.startswith("-"):
            continue
        return token, tokens[index + 1 :]
    return None, []


def restore_path(words, start, matches):
    """Join a path split by ps, using the filesystem to disambiguate it."""
    first = words[start].rstrip()
    if "/" not in first and matches(first):
        return first
    for index in range(start + 1, len(words)):
        part = words[index].rstrip()
        if part.startswith(("-", "/", "./", "../")):
            break
        if "/" not in part or not matches(os.path.basename(part)):
            continue
        path = "".join(words[start : index + 1]).rstrip()
        if not os.path.isfile(path):
            continue
        if any(
            os.path.isfile("".join(words[start:end]).rstrip())
            for end in range(start + 1, index + 1)
        ):
            break
        words[start : index + 1] = [path]
        return path
    return first


def restore_ps_paths(args, scripts):
    # Keep the whitespace inside candidate paths exactly as ps printed it.
    words = re.findall(r"\S+\s*", args)
    if not words:
        return []
    count = len(words)

    def known_program(name):
        return (
            MANTA_BIN.fullmatch(name)
            or INTERPRETER.fullmatch(name.lower())
            or name in scripts
        )

    program = restore_path(words, 0, known_program)
    if INTERPRETER.fullmatch(os.path.basename(program).lower()):
        script, rest = first_positional([word.rstrip() for word in words[1:]])
        if script is not None:
            restore_path(words, len(words) - len(rest) - 1, scripts.__contains__)
    if len(words) < count:
        return [word.rstrip() for word in words]
    return []


def classify(args, also=()):
    scripts = ANALYSIS_SCRIPTS + EXTERNAL_DRIVERS + tuple(also)
    try:
        tokens = shlex.split(args)
    except ValueError:
        tokens = args.split()
    category = classify_command(tokens, scripts)
    if category is not None:
        return category
    return classify_command(restore_ps_paths(args, scripts), scripts)


def classify_command(tokens, scripts):
    if not tokens:
        return None
    program = os.path.basename(tokens[0])
    if MANTA_BIN.fullmatch(program):
        subcommand, rest = first_positional(tokens[1:])
        if subcommand in ANALYSIS_SUBCOMMANDS:
            return "analysis"
        if subcommand in LIVE_SUBCOMMANDS:
            return (
                "analysis"
                if "--source" in rest or any(x.startswith("--source=") for x in rest)
                else "live"
            )
        return None
    script = program
    rest = tokens[1:]
    if INTERPRETER.fullmatch(program.lower()):
        script, rest = first_positional(tokens[1:])
        if script is None:
            return None
        script = os.path.basename(script)
    if script in scripts:
        subcommand, _ = first_positional(rest)
        if subcommand in MONITOR_SUBCOMMANDS.get(script, ()):
            return None
        return "analysis"
    return None


def parse_ps(data):
    result = []
    for line in data.splitlines():
        parts = line.strip().split(None, 2)
        if len(parts) != 3:
            continue
        try:
            result.append((int(parts[0]), float(parts[1]), parts[2]))
        except ValueError:
            continue
    return result


def list_processes():
    try:
        result = subprocess.run(
            ["ps", "-A", "-ww", "-o", "pid,pcpu,args"],
            capture_output=True,
            text=True,
            timeout=30,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise ProcessListError(str(exc)) from exc
    if result.returncode:
        raise ProcessListError(
            result.stderr.strip() or "ps exited %d" % result.returncode
        )
    return parse_ps(result.stdout)


def stamp(epoch):
    return datetime.fromtimestamp(epoch, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def append_ledger(path, entry):
    if not path:
        return
    with open(path, "a", encoding="utf-8") as stream:
        stream.write(json.dumps(entry, sort_keys=True, separators=(",", ":")) + "\n")
        stream.flush()
        os.fsync(stream.fileno())


def valid_audit(args):
    if not math.isfinite(args.duration_s) or not 0 <= args.duration_s <= 2592000:
        raise ValueError("--duration-s must be finite and between 0 and 2592000")
    if not math.isfinite(args.interval_s) or not 0 < args.interval_s <= 3600:
        raise ValueError("--interval-s must be finite and above 0 through 3600")


def cmd_audit(
    args,
    list_processes=list_processes,
    clock=time.time,
    sleep=time.sleep,
    out=sys.stdout,
):
    try:
        valid_audit(args)
    except ValueError as exc:
        print("analysis-host: " + str(exc), file=sys.stderr)
        return 2
    label = host_label()
    start = clock()
    total = math.floor(args.duration_s / args.interval_s) + 1
    offenders = {}
    errors = 0
    samples = 0
    interrupted = False
    print("host: " + label, file=out)
    try:
        for number in range(total):
            if number:
                sleep(max(0, start + number * args.interval_s - clock()))
            ts = stamp(clock())
            entry = {
                "v": 1,
                "kind": "audit",
                "ts": ts,
                "host": label,
                "ok": True,
                "analysis": [],
            }
            try:
                for pid, pcpu, cmd in list_processes():
                    if classify(cmd, args.also) != "analysis":
                        continue
                    entry["analysis"].append({"pid": pid, "pcpu": pcpu, "args": cmd})
                    found = offenders.setdefault(
                        (pid, cmd),
                        {
                            "first": ts,
                            "last": ts,
                            "samples": 0,
                            "peak": pcpu,
                            "sample_ids": set(),
                        },
                    )
                    found["sample_ids"].add(number)
                    found["last"] = ts
                    found["samples"] += 1
                    found["peak"] = max(found["peak"], pcpu)
            except ProcessListError as exc:
                entry["ok"] = False
                entry["error"] = str(exc)
                errors += 1
            append_ledger(args.ledger, entry)
            samples += 1
    except KeyboardInterrupt:
        interrupted = True
    except OSError as exc:
        print("analysis-host: cannot write ledger: " + str(exc), file=sys.stderr)
        return 2
    print(
        "window: %s to %s, %d samples every %s s"
        % (stamp(start), stamp(clock()), samples, args.interval_s),
        file=out,
    )
    if offenders:
        affected = len(set().union(*(v["sample_ids"] for v in offenders.values())))
        print(
            "analysis processes seen: %d (in %d of %d samples)"
            % (len(offenders), affected, samples),
            file=out,
        )
    else:
        print("analysis processes seen: 0", file=out)
    for (pid, cmd), item in sorted(offenders.items()):
        print(
            "  pid %d: %s to %s; samples %d; peak %s %%CPU; %s"
            % (pid, item["first"], item["last"], item["samples"], item["peak"], cmd),
            file=out,
        )
    if errors:
        print(
            "FAIL: %d of %d samples could not list processes" % (errors, samples),
            file=out,
        )
    if offenders:
        print("FAIL: analysis ran on this host", file=out)
    if interrupted:
        print(
            f"FAIL: audit interrupted after {samples} of {total} samples",
            file=out,
        )
    if errors or offenders or interrupted:
        return 1
    print(
        "PASS: no analysis process ran on this host in any of %d samples" % samples,
        file=out,
    )
    return 0


def recording_summary(root):
    complete, partial, orphan, wav = [], [], [], []
    walk_errors = []
    if not os.path.isdir(root):
        raise OSError("cannot read %s: not a directory" % root)
    for folder, dirs, files in os.walk(
        root, onerror=walk_errors.append, followlinks=False
    ):
        dirs[:] = [d for d in dirs if not d.startswith(".")]
        names = set(files)
        for name in files:
            path = os.path.join(folder, name)
            if name.lower().endswith(".wav"):
                wav.append(path)
            elif name.endswith(".cf32"):
                if name + ".meta.jsonl" in names:
                    complete.append(path)
                elif name + ".meta.jsonl.partial" in names:
                    partial.append(path)
                else:
                    orphan.append(path)
    if walk_errors:
        raise OSError(
            "cannot read %s: %s" % (walk_errors[0].filename, walk_errors[0].strerror)
        )
    newest = max(complete + wav, key=os.path.getmtime) if complete or wav else None
    read = None
    if newest:
        with open(newest, "rb") as stream:
            read = len(stream.read(65536))
    line = (
        "recordings %s: %d complete, %d still recording, %d without metadata, %d WAV"
        % (root, len(complete), len(partial), len(orphan), len(wav))
    )
    if newest:
        line += "; read %d bytes of %s" % (read, os.path.relpath(newest, root))
    return line, newest is not None


def run_version(binary):
    return subprocess.run(
        [binary, "--version"], capture_output=True, text=True, timeout=30, check=True
    ).stdout.strip()


def cmd_check(
    args,
    host_names=host_names,
    list_processes=list_processes,
    run_version=run_version,
    out=sys.stdout,
):
    if not args.recording_host.strip():
        print("analysis-host: --recording-host needs a host name", file=sys.stderr)
        return 2
    if args.build is not None and not re.fullmatch(r"[0-9a-f]{12}", args.build):
        print("analysis-host: --build needs 12 lowercase hex digits", file=sys.stderr)
        return 2
    failures = []
    print("host: " + host_label(), file=out)
    recording = short_name(args.recording_host)
    if recording in host_names():
        failures.append(
            "this is the recording host %s; run analysis on another machine (docs/RUNBOOKS/analysis-host.md)"
            % recording
        )
    else:
        print("recording host: %s (this host is not it)" % recording, file=out)
    try:
        live = [
            (pid, cmd) for pid, _, cmd in list_processes() if classify(cmd) == "live"
        ]
        for pid, cmd in live:
            print("live manta on this host: pid %d %s" % (pid, cmd), file=out)
            failures.append(
                "a live manta is running here (pid %d); analysis must not share a CPU with a recorder"
                % pid
            )
        if not live:
            print("live manta on this host: none", file=out)
    except ProcessListError as exc:
        failures.append("cannot list processes: %s" % exc)
    version = None
    try:
        version = run_version(args.manta)
        print(
            "manta: %s (%s)" % (version, shutil.which(args.manta) or args.manta),
            file=out,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        failures.append("cannot run %s --version: %s" % (args.manta, exc))
    if args.build is not None and version is not None:
        match = BUILD.search(version)
        found = match.group(1) if match else "unknown"
        if found != args.build:
            failures.append("manta build is %s, --build names %s" % (found, args.build))
        else:
            print("build: %s matches --build" % args.build, file=out)
    for root in args.recordings:
        try:
            summary, has_recording = recording_summary(root)
            print(summary, file=out)
            if not has_recording:
                failures.append("%s holds no complete recording and no WAV file" % root)
        except OSError as exc:
            failures.append("%s: %s" % (root, exc))
    for failure in failures:
        print("FAIL: " + failure, file=out)
    if failures:
        return 1
    print(
        "PASS: this host can run analysis without sharing a CPU with a recorder",
        file=out,
    )
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    check = sub.add_parser("check")
    check.add_argument("--recording-host", required=True)
    check.add_argument("--recordings", action="append", default=[])
    check.add_argument("--manta", default="manta")
    check.add_argument("--build")
    audit = sub.add_parser("audit")
    audit.add_argument("--duration-s", type=float, default=0)
    audit.add_argument("--interval-s", type=float, default=5)
    audit.add_argument("--ledger")
    audit.add_argument("--also", action="append", default=[])
    args = parser.parse_args(argv)
    if shutil.which("ps") is None:
        print("analysis-host: needs ps (macOS or Linux)", file=sys.stderr)
        return 2
    return cmd_check(args) if args.command == "check" else cmd_audit(args)


if __name__ == "__main__":
    sys.exit(main())
