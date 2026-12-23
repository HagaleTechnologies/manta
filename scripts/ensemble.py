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


def run_check(before_text, after_text, sample_rate_hz, expect_sources, duration=None,
              out=None):
    out = out or sys.stdout
    before, after = parse_metrics(before_text), parse_metrics(after_text)
    failures = []

    up_b = series(before, "manta_uptime_seconds").get(())
    up_a = series(after, "manta_uptime_seconds").get(())
    start_b = series(before, "manta_start_time_seconds").get(())
    start_a = series(after, "manta_start_time_seconds").get(())
    # Counters restart from zero with the process, so no delta is valid. A
    # restart shows as a changed start time even when the new process has
    # run longer than the old one had at the first scrape.
    if start_b != start_a:
        print("interval: unknown (manta_start_time_seconds %s to %s)" % (start_b, start_a),
              file=out)
        print("FAIL: manta restarted between the scrapes", file=out)
        return 1
    if up_b is not None and up_a is not None and up_a <= up_b:
        print("interval: unknown (manta_uptime_seconds %.1f to %.1f)" % (up_b, up_a), file=out)
        print("FAIL: manta restarted between the scrapes", file=out)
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

    busy_b = series(before, "manta_ensemble_member_busy_seconds_total")
    busy_a = series(after, "manta_ensemble_member_busy_seconds_total")
    shared_b = series(before, "manta_ensemble_shared_busy_seconds_total").get((), 0.0)
    shared_a = series(after, "manta_ensemble_shared_busy_seconds_total").get(())
    # The run must report CPU by setting: every member's series in both
    # scrapes.
    if not busy_a:
        failures.append("no manta_ensemble_member_busy_seconds_total series in the end scrape")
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
            print("  %-8s decoder group %-3s %8.1f s %6.1f%%"
                  % (d.get("member", "?"), d.get("decoder_group", "?"), busy,
                     100.0 * busy / interval), file=out)
        if shared_a is not None:
            shared = shared_a - shared_b
            total += shared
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
    args = ap.parse_args(argv)

    if args.command == "gate":
        return gate(args.manifest)
    if args.command == "paired":
        return paired(args.manifest, args.matched_tolerance_pct)
    if args.url and (args.before or args.after):
        ap.error("--url and --before/--after are alternatives")
    if args.url:
        if args.duration is None or args.duration < 0:
            ap.error("--url needs --duration SECONDS")
        before = fetch(args.url)
        started = datetime.now()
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
    return run_check(before, after, args.sample_rate_hz, args.expect_sources,
                     duration=args.duration)


if __name__ == "__main__":
    sys.exit(main())
