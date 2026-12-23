#!/usr/bin/env python3
"""MAN-680: judge an agreement ensemble of decoder settings.

Three subcommands, stdlib only:

`gate MANIFEST.json` scores ensemble decode reports against RBN. Each hour
in the manifest is one `manta decode --json` report from a config with an
`[ensemble]` table, so its top-level `spots` are the ensemble's output and
`ensemble.members[].spots` are each setting's own spots, all decoded from
the same samples. Every spot list is scored at `canonical` (permissive
spots count in neither matched nor false) with `score-against-rbn.py`, and
false spots are counted after MAN-636's RBN-near and corroborated
exclusions. Matched and false are summed per setting over the hours.

The verdict (plan decision D14) is a precision floor. The reference R is
the single setting with the most matched spots among those whose precision
is at least the primary's (the main config's own settings). PASS needs the
ensemble's precision to be at least R's and its matched count to be
strictly higher. Exit 1 on FAIL.

    {"hours": [{"name": "...", "report": "hour.json", "rbn": "rbn.csv",
                "capture_start": "2026-10-11T12:00:00Z", "sample_rate_hz": 96000,
                "also_heard_by": [["peer.json", "2026-10-11T12:00:00Z", 96000]]}]}

Relative paths resolve against the manifest's directory.

`run-check` judges a live run from two `/metrics` scrapes: one at the start
and one at the end (`--url` fetches them `--duration` seconds apart;
`--before FILE --after FILE` reads saved ones). It passes only when
`manta_start_time_seconds` is the same in both scrapes (no restart), no
source's `manta_input_queue_dropped_samples_total` or
`manta_input_lost_samples_total` grew (a counter absent from the start
scrape counts from zero), every source reports both counters in the end
scrape and at least `--expect-sources` do, the p99 of
`manta_decode_latency_seconds` over the interval (interpolated as
Prometheus's `histogram_quantile` does) is at most `2048 / --sample-rate-hz`,
and every member's `manta_ensemble_member_busy_seconds_total` is in both
scrapes. It prints each setting's busy seconds and share of one core.

`gate` refuses a manifest whose hours do not all carry the same member
names, so no setting's total covers fewer hours than the ensemble's.

MAN-729 adds the station hour (decision P9 of the MAN-729 plan), judged
under the host's normal load rather than on a quiet host:

`run-check --baseline` judges the single-setting hour (run A): it needs no
ensemble series and keeps every other gate. With `--duration`, the
`manta_uptime_seconds` delta must lie within 60 s of it. `--pid PID`
samples the host (`/proc/stat`, `/proc/PID/stat`, `/proc/pressure/cpu`,
`/proc/loadavg`, manta's affinity and the `cpu.max` quotas on its cgroup
path) every `--sample-every` seconds during the `--url --duration` wait,
Linux only. `--json-out FILE` writes every gate result and reported value.
Run-check also prints the fractions of latency observations at or under
10 ms and 25 ms and the front-end real-time ratio, reported, never gated.

`station-compare A.json B.json` applies the station-hour rule to the
single-setting hour A and the ensemble hour B: both pass gives PASS, A
passes and B fails gives FAIL, both fail gives INCONCLUSIVE, A fails and B
passes gives PASS with a note that the background load differed. It
refuses (exit 2) a pair from different builds, a pair whose B started more
than 300 s after A ended, and a pair with different source sets. Notes:
`thin headroom` when B's lowest-minute spare cores is under 0.5 or B's
manta process cores exceeds 0.8 of manta's ceiling; `load differed` when
the mean other busy cores differ by more than 1.0 core. Exit 0 for PASS,
1 for FAIL, 2 for INCONCLUSIVE or a refused pair.

`paired MANIFEST.json [--matched-tolerance-pct 2]` (MAN-673) compares two
settings decoded from the same hours: a `base` and a candidate `cand`, for
example the base config plus `[spot] misread_hold = true`. Each hour names
both `manta decode --json` reports:

    {"hours": [{"name": "...", "base": "base-hour.json", "cand": "cand-hour.json",
                "rbn": "rbn.csv", "capture_start": "2026-12-17T01:00:00Z",
                "sample_rate_hz": 96000, "also_heard_by": [...]}]}

Each report is scored at `canonical` with `score-against-rbn.py`, as `gate`
scores, and matched and false (after MAN-636's exclusions) are summed per
setting over the hours. PASS is the ticket's rule: the candidate's false
spots strictly fall, and its matched count moves no more than the tolerance
(percent of the base's matched, either way). A base with no matched spots
passes the matched check only when the candidate has none either. Exit 1 on
FAIL. Relative paths resolve against the manifest's directory.
"""
import argparse
import importlib.util
import json
import math
import os
import re
import sys
import tempfile
import time
import urllib.request
from datetime import datetime

HERE = os.path.dirname(os.path.abspath(__file__))
PRIMARY = "primary"
ENSEMBLE = "ensemble"
CHUNK_SAMPLES = 2048


def load_scorer():
    spec = importlib.util.spec_from_file_location(
        "score_against_rbn", os.path.join(HERE, "score-against-rbn.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# --- gate -------------------------------------------------------------------


def precision(matched, false):
    return matched / (matched + false) if matched + false else 0.0


def verdict(totals, primary=PRIMARY):
    """`totals` maps each setting's name, and "ensemble", to (matched, false).

    Returns (reference name, passed). The reference is the single setting
    with the most matched spots among those whose precision is at least the
    primary's; ties keep the earlier name in `totals` order.
    """
    if ENSEMBLE not in totals or primary not in totals:
        raise ValueError("totals need %r and %r" % (ENSEMBLE, primary))
    floor = precision(*totals[primary])
    reference = None
    for name, (matched, false) in totals.items():
        if name == ENSEMBLE or precision(matched, false) < floor:
            continue
        if reference is None or matched > totals[reference][0]:
            reference = name
    ens_matched, ens_false = totals[ENSEMBLE]
    ref_matched, ref_false = totals[reference]
    passed = (precision(ens_matched, ens_false) >= precision(ref_matched, ref_false)
              and ens_matched > ref_matched)
    return reference, passed


def score_hour(scorer, hour, base_dir):
    """One manifest hour -> {setting: (matched, false)}, the ensemble first."""
    def path(p):
        return p if os.path.isabs(p) else os.path.join(base_dir, p)

    report_path, rbn = path(hour["report"]), path(hour["rbn"])
    start = scorer.parse_iso(hour["capture_start"])
    rate = float(hour["sample_rate_hz"])
    peers = [(path(p), scorer.parse_iso(s), float(r)) for p, s, r in hour.get("also_heard_by", [])]
    with open(report_path) as f:
        report = json.load(f)
    members = (report.get("ensemble") or {}).get("members")
    if not members:
        raise ValueError("%s has no ensemble.members; decode it with an [ensemble] config"
                         % report_path)

    def score(spots_path):
        r = scorer.score_report(spots_path, rbn, start, rate, receiver_reports=peers,
                                policy="canonical")
        return len(r["tp"]), len(r["false_spots"])

    names = [member["name"] for member in members]
    if ENSEMBLE in names or len(set(names)) != len(names):
        raise ValueError("%s: member names must be distinct and not %r, got %s"
                         % (report_path, ENSEMBLE, ", ".join(names)))
    out = {ENSEMBLE: score(report_path)}
    with tempfile.TemporaryDirectory(prefix="manta-ensemble-gate-") as tmp:
        for k, member in enumerate(members):
            # By index: a member name read from the report never becomes a path.
            member_path = os.path.join(tmp, "member-%d.json" % k)
            with open(member_path, "w") as f:
                json.dump({"spots": member["spots"]}, f)
            out[member["name"]] = score(member_path)
    return out


def gate(manifest_path, out=None):
    out = out or sys.stdout
    scorer = load_scorer()
    with open(manifest_path) as f:
        manifest = json.load(f)
    base_dir = os.path.dirname(os.path.abspath(manifest_path))
    totals = {}
    settings = None
    for hour in manifest["hours"]:
        scores = score_hour(scorer, hour, base_dir)
        # Summing a setting over only some hours would compare its partial
        # total with the ensemble's full one, so every hour needs the same
        # member names.
        if settings is None:
            settings = set(scores)
        elif set(scores) != settings:
            raise ValueError("hour %r has settings %s, but the first hour has %s; every hour "
                             "must decode the same ensemble members"
                             % (hour.get("name", hour["report"]), ", ".join(sorted(scores)),
                                ", ".join(sorted(settings))))
        for name, (matched, false) in scores.items():
            m, fa = totals.get(name, (0, 0))
            totals[name] = (m + matched, fa + false)
    reference, passed = verdict(totals)
    print("hours: %d" % len(manifest["hours"]), file=out)
    print("%-12s %8s %8s %10s" % ("setting", "matched", "false", "precision"), file=out)
    for name, (matched, false) in totals.items():
        print("%-12s %8d %8d %10.4f" % (name, matched, false, precision(matched, false)),
              file=out)
    ens, ref = totals[ENSEMBLE], totals[reference]
    print("reference: %s (precision %.4f, at least %s's)"
          % (reference, precision(*ref), PRIMARY), file=out)
    if passed:
        print("PASS: ensemble matched %d > %d at precision %.4f >= %.4f"
              % (ens[0], ref[0], precision(*ens), precision(*ref)), file=out)
        return 0
    print("FAIL: ensemble matched %d vs %d at precision %.4f vs %.4f; PASS needs more "
          "matched at no lower precision" % (ens[0], ref[0], precision(*ens), precision(*ref)),
          file=out)
    return 1


# --- paired -----------------------------------------------------------------

BASE = "base"
CAND = "cand"


def paired_verdict(base, cand, tolerance_pct):
    """`base` and `cand` are (matched, false) summed over the hours.

    Returns the list of failure lines; empty means PASS. False spots must
    strictly fall, and matched may move at most `tolerance_pct` percent of
    the base's matched, either way (MAN-673).
    """
    base_matched, base_false = base
    cand_matched, cand_false = cand
    failures = []
    if not cand_false < base_false:
        failures.append("false %d is not below %d" % (cand_false, base_false))
    if base_matched == 0:
        if cand_matched != 0:
            failures.append("matched %d is not 0, the base's" % cand_matched)
    elif abs(cand_matched - base_matched) * 100 > tolerance_pct * base_matched:
        failures.append("matched %d is %.2f%% from %d, over %.2f%%"
                        % (cand_matched, 100.0 * abs(cand_matched - base_matched) / base_matched,
                           base_matched, tolerance_pct))
    return failures


def score_paired_hour(scorer, hour, base_dir):
    """One manifest hour -> {"base": (matched, false), "cand": (matched, false)}."""
    def path(p):
        return p if os.path.isabs(p) else os.path.join(base_dir, p)

    rbn = path(hour["rbn"])
    start = scorer.parse_iso(hour["capture_start"])
    rate = float(hour["sample_rate_hz"])
    peers = [(path(p), scorer.parse_iso(s), float(r)) for p, s, r in hour.get("also_heard_by", [])]
    out = {}
    for setting in (BASE, CAND):
        r = scorer.score_report(path(hour[setting]), rbn, start, rate, receiver_reports=peers,
                                policy="canonical")
        out[setting] = (len(r["tp"]), len(r["false_spots"]))
    return out


def paired(manifest_path, tolerance_pct=2.0, out=None):
    out = out or sys.stdout
    scorer = load_scorer()
    with open(manifest_path) as f:
        manifest = json.load(f)
    base_dir = os.path.dirname(os.path.abspath(manifest_path))
    totals = {BASE: (0, 0), CAND: (0, 0)}
    for hour in manifest["hours"]:
        for setting, (matched, false) in score_paired_hour(scorer, hour, base_dir).items():
            m, fa = totals[setting]
            totals[setting] = (m + matched, fa + false)
    print("hours: %d" % len(manifest["hours"]), file=out)
    print("%-12s %8s %8s %10s" % ("setting", "matched", "false", "precision"), file=out)
    for name, (matched, false) in totals.items():
        print("%-12s %8d %8d %10.4f" % (name, matched, false, precision(matched, false)),
              file=out)
    (base_matched, base_false), (cand_matched, cand_false) = totals[BASE], totals[CAND]
    change = cand_matched - base_matched
    if base_matched:
        print("matched change: %+d (%+.2f%%), limit %.2f%%"
              % (change, 100.0 * change / base_matched, tolerance_pct), file=out)
    else:
        print("matched change: %+d (the base has none), limit %.2f%%" % (change, tolerance_pct),
              file=out)
    failures = paired_verdict(totals[BASE], totals[CAND], tolerance_pct)
    if failures:
        for reason in failures:
            print("FAIL: %s" % reason, file=out)
        return 1
    print("PASS: false %d < %d with matched within %.2f%% of %d"
          % (cand_false, base_false, tolerance_pct, base_matched), file=out)
    return 0


# --- run-check --------------------------------------------------------------

_SAMPLE = re.compile(r"^([A-Za-z_:][A-Za-z0-9_:]*)(?:\{([^}]*)\})?\s+(\S+)")
_LABEL = re.compile(r'([A-Za-z_][A-Za-z0-9_]*)="((?:[^"\\]|\\.)*)"')


def parse_metrics(text):
    """Prometheus text -> {(name, ((label, value), ...)): float}."""
    out = {}
    for line in text.splitlines():
        if not line or line.startswith("#"):
            continue
        m = _SAMPLE.match(line)
        if not m:
            continue
        labels = tuple(sorted(_LABEL.findall(m.group(2) or "")))
        out[(m.group(1), labels)] = float(m.group(3))
    return out


def series(metrics, name):
    """{labels dict as a sorted tuple: value} for one family."""
    return {labels: v for (n, labels), v in metrics.items() if n == name}


def histogram_quantile(q, buckets):
    """`buckets` is [(upper bound, cumulative count)], `+Inf` last, as
    Prometheus's `histogram_quantile` reads them. None with no observations."""
    buckets = sorted(buckets)
    if not buckets or buckets[-1][1] <= 0:
        return None
    rank = q * buckets[-1][1]
    prev_bound, prev_count = 0.0, 0.0
    for bound, count in buckets:
        if count >= rank:
            if math.isinf(bound):
                return prev_bound
            if count == prev_count:
                return bound
            return prev_bound + (bound - prev_bound) * (rank - prev_count) / (count - prev_count)
        prev_bound, prev_count = bound, count
    return prev_bound


def latency_buckets(before, after):
    def by_le(metrics):
        return {float(dict(labels)["le"]): v
                for labels, v in series(metrics, "manta_decode_latency_seconds_bucket").items()}
    b, a = by_le(before), by_le(after)
    return [(le, a[le] - b.get(le, 0.0)) for le in a]


def fraction_at_or_under(bound, buckets):
    """The share of observations at or under `bound`, interpolated within a
    bucket as `histogram_quantile` does. None with no observations."""
    buckets = sorted(buckets)
    if not buckets or buckets[-1][1] <= 0:
        return None
    total = buckets[-1][1]
    prev_bound, prev_count = 0.0, 0.0
    for le, count in buckets:
        if bound <= le:
            if math.isinf(le) or le == prev_bound:
                return prev_count / total
            return (prev_count + (count - prev_count) * (bound - prev_bound)
                    / (le - prev_bound)) / total
        prev_bound, prev_count = le, count
    return 1.0


def build_info(metrics):
    """`manta_build_info`'s labels as a dict, or {} when absent."""
    for labels in series(metrics, "manta_build_info"):
        return dict(labels)
    return {}


def run_check(before_text, after_text, sample_rate_hz, expect_sources, duration=None,
              out=None, baseline=False, result=None):
    """Judge one run from two scrapes; returns the exit code. MAN-729:
    `baseline` drops the ensemble-series requirement (the single-setting
    hour); `result`, when given, is filled with every gate and value."""
    out = out or sys.stdout
    res = result if result is not None else {}
    status = _run_check(before_text, after_text, sample_rate_hz, expect_sources, duration,
                        out, baseline, res)
    res["passed"] = status == 0
    return status


def _run_check(before_text, after_text, sample_rate_hz, expect_sources, duration, out,
               baseline, res):
    before, after = parse_metrics(before_text), parse_metrics(after_text)
    failures = []
    # Every key `station-compare` reads exists even when a gate fails early.
    sources_seen = sorted({dict(labels).get("source", "")
                           for metrics in (before, after)
                           for family in ("manta_input_queue_dropped_samples_total",
                                          "manta_input_lost_samples_total")
                           for labels in series(metrics, family)})
    res.update({"baseline": bool(baseline), "failures": failures,
                "build_info": build_info(after), "sample_rate_hz": sample_rate_hz,
                "sources": sources_seen, "reporting_sources": 0, "interval": None,
                "p99_seconds": None, "bound_seconds": CHUNK_SAMPLES / sample_rate_hz,
                "fraction_le_10ms": None, "fraction_le_25ms": None,
                "realtime_ratio": None, "members": [], "shared_busy_seconds": None})

    up_b = series(before, "manta_uptime_seconds").get(())
    up_a = series(after, "manta_uptime_seconds").get(())
    start_b = series(before, "manta_start_time_seconds").get(())
    start_a = series(after, "manta_start_time_seconds").get(())
    # Counters restart from zero with the process, so no delta is valid. A
    # restart shows as a changed start time even when the new process has
    # run longer than the old one had at the first scrape.
    # Wall time of each scrape, from manta's own clock: start + uptime.
    if start_b is not None and up_b is not None:
        res["start_wall"] = start_b + up_b
    if start_a is not None and up_a is not None:
        res["end_wall"] = start_a + up_a
    if start_b != start_a:
        print("interval: unknown (manta_start_time_seconds %s to %s)" % (start_b, start_a),
              file=out)
        print("FAIL: manta restarted between the scrapes", file=out)
        failures.append("manta restarted between the scrapes")
        return 1
    if up_b is not None and up_a is not None and up_a <= up_b:
        print("interval: unknown (manta_uptime_seconds %.1f to %.1f)" % (up_b, up_a), file=out)
        print("FAIL: manta restarted between the scrapes", file=out)
        failures.append("manta restarted between the scrapes")
        return 1
    if up_b is not None and up_a is not None:
        interval = up_a - up_b
        print("interval: %.1f s (manta_uptime_seconds %.1f to %.1f)" % (interval, up_b, up_a),
              file=out)
    elif duration:
        interval = float(duration)
        print("interval: %.1f s (--duration)" % interval, file=out)
    else:
        interval = None
        failures.append("no interval: manta_uptime_seconds did not advance")
    res["interval"] = interval
    # G2: the scrapes span the requested hour (MAN-729 P9). Saved scrapes
    # without --duration have nothing to compare against.
    if duration and up_b is not None and up_a is not None:
        if abs(interval - float(duration)) > 60.0:
            failures.append("interval %.1f s is not within 60 s of --duration %.1f s"
                            % (interval, float(duration)))
    elif not duration:
        print("interval check: skipped (no --duration)", file=out)

    families = ("manta_input_queue_dropped_samples_total", "manta_input_lost_samples_total")
    counters = {}
    for which, metrics in (("start", before), ("end", after)):
        for family in families:
            for labels, v in series(metrics, family).items():
                counters[(dict(labels).get("source", ""), family, which)] = v
    sources = sorted({source for source, _, _ in counters})
    # A source counts only when it reports both families in the end scrape:
    # an absent counter is not a zero one. manta publishes no series for a
    # source before its first report, so one absent from the start scrape
    # counts from zero, which charges the run every drop since manta started.
    reporting = 0
    print("input samples dropped (queue + lost) by source:", file=out)
    for source in sources:
        missing = [family for family in families if (source, family, "end") not in counters]
        if missing:
            print("  %s: missing %s in the end scrape" % (source, ", ".join(missing)), file=out)
            failures.append("source %s lacks %s in the end scrape" % (source, ", ".join(missing)))
            continue
        reporting += 1
        q, lost = (counters[(source, family, "end")] - counters.get((source, family, "start"), 0.0)
                   for family in families)
        print("  %s: %d + %d" % (source, q, lost), file=out)
        if q > 0 or lost > 0:
            failures.append("source %s dropped %d samples" % (source, q + lost))
    if reporting < expect_sources:
        failures.append("%d sources report drop counters, expected %d"
                        % (reporting, expect_sources))
    res["sources"] = sources
    res["reporting_sources"] = reporting

    bound = CHUNK_SAMPLES / sample_rate_hz
    p99 = histogram_quantile(0.99, latency_buckets(before, after))
    if p99 is None:
        print("decode latency p99: no observations", file=out)
        failures.append("no decode latency observations in the interval")
    else:
        print("decode latency p99: %.4f s (bound %d / %g = %.4f s)"
              % (p99, CHUNK_SAMPLES, sample_rate_hz, bound), file=out)
        if p99 > bound:
            failures.append("decode p99 %.4f s is above the %.4f s bound" % (p99, bound))
    res["p99_seconds"] = p99
    res["bound_seconds"] = bound
    # Reported, never gated (P9): the latency fractions and the front end's
    # real-time ratio.
    buckets = latency_buckets(before, after)
    le10, le25 = fraction_at_or_under(0.010, buckets), fraction_at_or_under(0.025, buckets)
    res["fraction_le_10ms"], res["fraction_le_25ms"] = le10, le25
    if le10 is not None:
        print("decode latency observations at or under 10 ms: %.2f%%; at or under 25 ms: "
              "%.2f%%" % (100.0 * le10, 100.0 * le25), file=out)
    sum_b = series(before, "manta_decode_latency_seconds_sum").get((), 0.0)
    sum_a = series(after, "manta_decode_latency_seconds_sum").get(())
    ratio = None
    if sum_a is not None and interval and reporting:
        ratio = (sum_a - sum_b) / interval / reporting
        print("front-end real-time ratio: %.2f (latency sum / interval / %d sources)"
              % (ratio, reporting), file=out)
    res["realtime_ratio"] = ratio

    busy_b = series(before, "manta_ensemble_member_busy_seconds_total")
    busy_a = series(after, "manta_ensemble_member_busy_seconds_total")
    shared_b = series(before, "manta_ensemble_shared_busy_seconds_total").get((), 0.0)
    shared_a = series(after, "manta_ensemble_shared_busy_seconds_total").get(())
    # The run must report CPU by setting: every member's series in both
    # scrapes. The single-setting hour (--baseline) has none to report.
    if not busy_a and not baseline:
        failures.append("no manta_ensemble_member_busy_seconds_total series in the end scrape")
    members = []
    res["members"] = members
    res["shared_busy_seconds"] = None
    for labels in sorted(set(busy_a) ^ set(busy_b)):
        failures.append("member %s has manta_ensemble_member_busy_seconds_total in only the %s "
                        "scrape" % (dict(labels).get("member", "?"),
                                    "end" if labels in busy_a else "start"))
    if busy_a and interval:
        print("CPU by setting (busy seconds, share of one core):", file=out)
        total = 0.0
        for labels, v in busy_a.items():
            if labels not in busy_b:
                continue
            d = dict(labels)
            busy = v - busy_b[labels]
            total += busy
            members.append({"member": d.get("member", "?"),
                            "decoder_group": d.get("decoder_group", "?"),
                            "busy_seconds": busy, "share": busy / interval})
            print("  %-8s decoder group %-3s %8.1f s %6.1f%%"
                  % (d.get("member", "?"), d.get("decoder_group", "?"), busy,
                     100.0 * busy / interval), file=out)
        if shared_a is not None:
            shared = shared_a - shared_b
            total += shared
            res["shared_busy_seconds"] = shared
            print("  %-30s %8.1f s %6.1f%%" % ("shared channelizer", shared,
                                                100.0 * shared / interval), file=out)
        print("  %-30s %8.1f s %6.1f%%" % ("total", total, 100.0 * total / interval), file=out)
    else:
        print("CPU by setting: no manta_ensemble_member_busy_seconds_total series", file=out)

    if failures:
        for reason in failures:
            print("FAIL: %s" % reason, file=out)
        return 1
    print("PASS: %d sources, no input dropped samples, decode p99 within the bound"
          % reporting, file=out)
    return 0


# ---- MAN-729: host sampling for the station hour (Linux /proc) ----

def parse_proc_stat(text):
    """`/proc/stat` -> (busy jiffies, total jiffies, online cores) from the
    aggregate `cpu` line; idle counts idle plus iowait. Guest time is
    already inside user and nice, so only the first eight fields count."""
    busy = total = None
    cores = 0
    for line in text.splitlines():
        fields = line.split()
        if not fields:
            continue
        if fields[0] == "cpu":
            vals = [int(v) for v in fields[1:9]]
            vals += [0] * (8 - len(vals))
            total = sum(vals)
            busy = total - vals[3] - vals[4]
        elif re.match(r"cpu\d+$", fields[0]):
            cores += 1
    if total is None:
        raise ValueError("no aggregate cpu line in /proc/stat")
    return busy, total, cores


def parse_pid_stat(text):
    """`/proc/PID/stat` -> utime + stime in clock ticks. The command name
    may hold spaces and parentheses, so fields count from the last ')'."""
    rest = text[text.rindex(")") + 1:].split()
    # rest[0] is field 3 (state); utime and stime are fields 14 and 15.
    return int(rest[11]) + int(rest[12])


def parse_cpu_max(text):
    """A cgroup v2 `cpu.max` -> cores it allows, or None for `max`."""
    fields = text.split()
    if not fields or fields[0] == "max":
        return None
    period = float(fields[1]) if len(fields) > 1 else 100000.0
    return float(fields[0]) / period


def parse_pressure(text):
    """`/proc/pressure/cpu` -> the `some` line's `total` in microseconds."""
    for line in text.splitlines():
        if line.startswith("some "):
            for field in line.split()[1:]:
                key, _, value = field.partition("=")
                if key == "total":
                    return int(value)
    return None


def ceiling(affinity, quotas):
    """Cores manta can use: its affinity count, capped by the tightest
    `cpu.max` quota on its cgroup path (None entries are unlimited)."""
    caps = [q for q in quotas if q is not None]
    return min([float(affinity)] + caps)


def cgroup_cpu_max_files(pid, root="/"):
    """The `cpu.max` files from manta's cgroup (v2) up to the root."""
    try:
        with open(os.path.join(root, "proc", str(pid), "cgroup")) as f:
            text = f.read()
    except OSError:
        return []
    path = None
    for line in text.splitlines():
        if line.startswith("0::"):
            path = line[3:].strip()
    if path is None:
        return []
    files = []
    parts = [p for p in path.split("/") if p]
    for i in range(len(parts), -1, -1):
        files.append(os.path.join(root, "sys", "fs", "cgroup", *parts[:i], "cpu.max"))
    return files


def read_text(path):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return None


def host_sample(pid, root="/", now=None):
    """One reading of the host and manta's process, for `summarize_host`."""
    stat = read_text(os.path.join(root, "proc", "stat"))
    if stat is None:
        raise RuntimeError("cannot read %s" % os.path.join(root, "proc", "stat"))
    busy, total, cores = parse_proc_stat(stat)
    pid_stat = read_text(os.path.join(root, "proc", str(pid), "stat"))
    pressure = read_text(os.path.join(root, "proc", "pressure", "cpu"))
    loadavg = read_text(os.path.join(root, "proc", "loadavg"))
    quotas = [parse_cpu_max(t) for t in
              (read_text(p) for p in cgroup_cpu_max_files(pid, root)) if t is not None]
    try:
        affinity = len(os.sched_getaffinity(pid))
    except (AttributeError, OSError):
        affinity = cores
    return {
        "t": time.monotonic() if now is None else now,
        "busy": busy, "total": total, "cores": cores,
        "pid_ticks": parse_pid_stat(pid_stat) if pid_stat else None,
        "pressure_us": parse_pressure(pressure) if pressure else None,
        "loadavg": float(loadavg.split()[0]) if loadavg else None,
        "affinity": affinity, "quotas": quotas,
    }


def summarize_host(samples, clk_tck=100):
    """Per-interval host figures over consecutive samples (P9's reported
    values): host busy and spare cores (mean, busiest interval, lowest
    spare), manta process cores, other busy cores (host minus manta), the
    CPU pressure `some` share and the load average at start and end."""
    if len(samples) < 2:
        return None
    host, spare, proc, other = [], [], [], []
    for a, b in zip(samples, samples[1:]):
        cores = b["cores"]
        dt_jiffies = b["total"] - a["total"]
        busy = cores * (b["busy"] - a["busy"]) / dt_jiffies if dt_jiffies > 0 else 0.0
        host.append(busy)
        spare.append(cores - busy)
        dt = b["t"] - a["t"]
        if a["pid_ticks"] is not None and b["pid_ticks"] is not None and dt > 0:
            p = (b["pid_ticks"] - a["pid_ticks"]) / clk_tck / dt
            proc.append(p)
            other.append(busy - p)
    first, last = samples[0], samples[-1]
    span = last["t"] - first["t"]
    pressure = None
    if first["pressure_us"] is not None and last["pressure_us"] is not None and span > 0:
        pressure = (last["pressure_us"] - first["pressure_us"]) / (span * 1e6)

    def mean(xs):
        return sum(xs) / len(xs) if xs else None
    return {
        "samples": len(samples),
        "online_cores": last["cores"],
        "affinity": last["affinity"],
        "ceiling": ceiling(last["affinity"], last["quotas"]),
        "quota_limited": any(q is not None for q in last["quotas"]),
        "host_busy_mean": mean(host), "host_busy_max": max(host),
        "spare_mean": mean(spare), "spare_lowest": min(spare),
        "manta_cores_mean": mean(proc), "other_busy_mean": mean(other),
        "pressure_some_share": pressure,
        "loadavg_start": first["loadavg"], "loadavg_end": last["loadavg"],
    }


def fmt_num(v, spec="%.2f"):
    return "n/a" if v is None else spec % v


def print_host(h, every, out):
    print("host (%d samples, every %g s):" % (h["samples"], every), file=out)
    print("  online cores %d; manta ceiling %g (affinity %d, %s)"
          % (h["online_cores"], h["ceiling"], h["affinity"],
             "cgroup quota" if h["quota_limited"] else "no cgroup quota"), file=out)
    print("  host busy cores: mean %s, busiest interval %s"
          % (fmt_num(h["host_busy_mean"], "%.1f"), fmt_num(h["host_busy_max"], "%.1f")),
          file=out)
    print("  spare cores: mean %s, lowest interval %s"
          % (fmt_num(h["spare_mean"], "%.1f"), fmt_num(h["spare_lowest"], "%.1f")), file=out)
    print("  manta process cores: mean %s" % fmt_num(h["manta_cores_mean"]), file=out)
    print("  other busy cores: mean %s" % fmt_num(h["other_busy_mean"], "%.1f"), file=out)
    share = h["pressure_some_share"]
    print("  cpu pressure (some): %s" % ("n/a" if share is None else
                                         "%.1f%% of the interval" % (100.0 * share)), file=out)
    print("  load average: %s at start, %s at end"
          % (fmt_num(h["loadavg_start"], "%.1f"), fmt_num(h["loadavg_end"], "%.1f")), file=out)


# ---- MAN-729: the station-hour verdict (P9) ----

MAX_PAIR_GAP_S = 300.0
THIN_SPARE_CORES = 0.5
THIN_CEILING_SHARE = 0.8
LOAD_DIFFERED_CORES = 1.0


def station_compare(a, b, out=None):
    """P9: the single-setting hour `a` against the ensemble hour `b`, both
    `run-check --json-out` results. Returns (verdict, exit code)."""
    out = out or sys.stdout
    refusals = []
    if a.get("build_info") != b.get("build_info"):
        refusals.append("the runs are from different builds (manta_build_info %s and %s)"
                        % (a.get("build_info"), b.get("build_info")))
    a_end, b_start = a.get("end_wall"), b.get("start_wall")
    if a_end is None or b_start is None:
        refusals.append("a run lacks its scrape times (manta_start_time_seconds)")
    elif b_start - a_end > MAX_PAIR_GAP_S:
        refusals.append("B started %.0f s after A ended, more than %.0f s"
                        % (b_start - a_end, MAX_PAIR_GAP_S))
    elif b_start < a_end:
        refusals.append("B started before A ended")
    if sorted(a.get("sources", [])) != sorted(b.get("sources", [])):
        refusals.append("the runs have different sources (%s and %s)"
                        % (",".join(a.get("sources", [])), ",".join(b.get("sources", []))))
    if not a.get("baseline"):
        refusals.append("A is not a --baseline run")
    if b.get("baseline"):
        refusals.append("B is a --baseline run")
    if refusals:
        for reason in refusals:
            print("REFUSED: %s" % reason, file=out)
        return "REFUSED", 2
    ha, hb = a.get("host") or {}, b.get("host") or {}

    def row(label, va, vb, spec="%.2f", extra=""):
        print("%-24s %-12s %-12s%s" % (label, fmt_num(va, spec), fmt_num(vb, spec), extra),
              file=out)
    print("%-24s %-12s %-12s" % ("", "single (A)", "ensemble (B)"), file=out)
    print("%-24s %-12s %-12s" % ("gates", "PASS" if a.get("passed") else "FAIL",
                                 "PASS" if b.get("passed") else "FAIL"), file=out)
    row("decode p99", a.get("p99_seconds"), b.get("p99_seconds"), "%.4f s")
    ma, mb = ha.get("manta_cores_mean"), hb.get("manta_cores_mean")
    added = "" if ma is None or mb is None else "   (ensemble adds %.2f)" % (mb - ma)
    row("manta process cores", ma, mb, extra=added)
    row("other busy cores", ha.get("other_busy_mean"), hb.get("other_busy_mean"), "%.1f")
    row("spare cores, mean", ha.get("spare_mean"), hb.get("spare_mean"), "%.1f")
    row("spare cores, lowest", ha.get("spare_lowest"), hb.get("spare_lowest"), "%.1f")
    members = b.get("members") or []
    parts = ["%s %.1f%%" % (m["member"], 100.0 * m["share"]) for m in members]
    if b.get("shared_busy_seconds") is not None and b.get("interval"):
        parts.append("shared %.1f%%" % (100.0 * b["shared_busy_seconds"] / b["interval"]))
    print("CPU by setting (B): %s" % (", ".join(parts) or "none reported"), file=out)

    notes = []
    if a.get("passed") and b.get("passed"):
        verdict, code = "PASS", 0
        why = "the ensemble hour passed its gates under the host's normal load"
    elif a.get("passed"):
        verdict, code = "FAIL", 1
        why = "the ensemble does not fit under the host's normal load"
    elif b.get("passed"):
        verdict, code = "PASS", 0
        why = "the ensemble hour passed its gates"
        notes.append("the single-setting hour failed its own gates, so the background load "
                     "differed between the hours")
    else:
        verdict, code = "INCONCLUSIVE", 2
        why = ("the host could not carry even the single setting that hour; re-run at "
               "another time of day")
    spare_low, ceil = hb.get("spare_lowest"), hb.get("ceiling")
    if (spare_low is not None and spare_low < THIN_SPARE_CORES) or (
            mb is not None and ceil is not None and mb > THIN_CEILING_SHARE * ceil):
        notes.append("thin headroom")
    oa, ob = ha.get("other_busy_mean"), hb.get("other_busy_mean")
    if oa is not None and ob is not None and abs(oa - ob) > LOAD_DIFFERED_CORES:
        notes.append("load differed")
    for note in notes:
        print("NOTE: %s" % note, file=out)
    print("VERDICT: %s (%s)" % (verdict, why), file=out)
    return verdict, code


def fetch(url):
    with urllib.request.urlopen(url, timeout=30) as r:
        return r.read().decode("utf-8")


def positive(value):
    v = float(value)
    if not math.isfinite(v) or v <= 0:
        raise argparse.ArgumentTypeError("must be a finite number above 0, got %r" % value)
    return v


def non_negative(value):
    v = float(value)
    if not math.isfinite(v) or v < 0:
        raise argparse.ArgumentTypeError("must be a finite number of at least 0, got %r" % value)
    return v


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="command", required=True)
    g = sub.add_parser("gate", help="Score ensemble decode reports against RBN")
    g.add_argument("manifest")
    p = sub.add_parser("paired", help="Compare a base and a candidate setting on the same hours")
    p.add_argument("manifest")
    p.add_argument("--matched-tolerance-pct", type=non_negative, default=2.0,
                   help="How far the candidate's matched may move, in percent of the "
                        "base's (default 2)")
    rc = sub.add_parser("run-check", help="Judge a live run from two /metrics scrapes")
    rc.add_argument("--url", help="The /metrics URL to scrape at the start and the end")
    rc.add_argument("--duration", type=float, default=None,
                    help="Seconds between the two --url scrapes")
    rc.add_argument("--before", help="A saved scrape from the start of the run")
    rc.add_argument("--after", help="A saved scrape from the end of the run")
    rc.add_argument("--sample-rate-hz", type=positive, required=True)
    rc.add_argument("--expect-sources", type=int, default=1)
    rc.add_argument("--baseline", action="store_true",
                    help="The single-setting hour: no ensemble series required")
    rc.add_argument("--pid", type=int, default=None,
                    help="Sample the host and this manta process during --duration (Linux)")
    rc.add_argument("--sample-every", type=positive, default=60.0,
                    help="Seconds between --pid host samples (default 60)")
    rc.add_argument("--json-out", default=None, help="Write every gate and value here")
    sc = sub.add_parser("station-compare",
                        help="The station-hour verdict: single-setting A against ensemble B")
    sc.add_argument("a")
    sc.add_argument("b")
    args = ap.parse_args(argv)

    if args.command == "gate":
        return gate(args.manifest)
    if args.command == "station-compare":
        runs = []
        for path in (args.a, args.b):
            with open(path) as f:
                runs.append(json.load(f))
        return station_compare(runs[0], runs[1])[1]
    if args.command == "paired":
        return paired(args.manifest, args.matched_tolerance_pct)
    if args.pid is not None:
        if not sys.platform.startswith("linux"):
            print("run-check: --pid reads /proc and runs only on Linux", file=sys.stderr)
            return 2
        if not args.url:
            ap.error("--pid samples during --url --duration")
    if args.url and (args.before or args.after):
        ap.error("--url and --before/--after are alternatives")
    if args.url:
        if args.duration is None or args.duration < 0:
            ap.error("--url needs --duration SECONDS")
        before = fetch(args.url)
        started = datetime.now()
        samples = []
        if args.pid is not None:
            # Sample the host through the wait, then once more at the end.
            # The first sample must succeed; a later failed read skips that
            # sample rather than losing the hour.
            deadline = time.monotonic() + args.duration
            try:
                samples.append(host_sample(args.pid))
            except (OSError, RuntimeError, ValueError, IndexError) as e:
                print("run-check: --pid %d: %s" % (args.pid, e), file=sys.stderr)
                return 2

            def sample_or_skip():
                try:
                    samples.append(host_sample(args.pid))
                except (OSError, RuntimeError, ValueError, IndexError) as e:
                    print("run-check: skipped a host sample: %s" % e, file=sys.stderr)
            while time.monotonic() + args.sample_every <= deadline:
                time.sleep(args.sample_every)
                sample_or_skip()
            time.sleep(max(0.0, deadline - time.monotonic()))
            if time.monotonic() - samples[-1]["t"] > 1.0:
                sample_or_skip()
        else:
            time.sleep(args.duration)
        after = fetch(args.url)
        print("scraped %s at %s and %.1f s later" % (args.url, started.isoformat(timespec="seconds"),
                                                     args.duration))
    elif args.before and args.after:
        with open(args.before) as f:
            before = f.read()
        with open(args.after) as f:
            after = f.read()
    else:
        ap.error("run-check needs --url or both --before and --after")
    result = {}
    status = run_check(before, after, args.sample_rate_hz, args.expect_sources,
                       duration=args.duration, baseline=args.baseline, result=result)
    result["host"] = None
    if args.url and args.pid is not None:
        host = summarize_host(samples, os.sysconf("SC_CLK_TCK"))
        result["host"] = host
        if host:
            print_host(host, args.sample_every, sys.stdout)
    if args.json_out:
        with open(args.json_out, "w") as f:
            json.dump(result, f, indent=2, sort_keys=True)
            f.write("\n")
        print("wrote %s" % args.json_out)
    return status


if __name__ == "__main__":
    sys.exit(main())
