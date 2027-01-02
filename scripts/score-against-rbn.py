#!/usr/bin/env python3
"""Score a `manta decode --json` report against a Reverse Beacon Network
(RBN) ground-truth window for the same recording.

The RBN truth CSV is RBN's own raw daily-dump format (see
`data.reversebeacon.net/rbn_history/<YYYYMMDD>.zip`), pre-filtered to the
recording's time/frequency window -- e.g.
`crates/manta-testkit/audio-corpus/ground-truth/B2_20251129_000000_7080kHz.rbn.csv`.
It may keep the dump's closing `(N rows)` line, which is skipped as
`manta bench rbn-busts` skips it.

Matches manta spots to RBN truth by callsign + frequency (within
--freq-tol-hz, checked against the nearest kHz bins) AND time (within
--time-tol-s of some real RBN observation of that call+freq -- not just
"anywhere in the whole recording"): without a time bound, a station that
moves frequency mid-recording lets a later, unrelated garbled decode of
its old callsign on its old (now-vacated) frequency count as a true
positive against an RBN observation from minutes earlier, inflating both
precision and recall (Codex review, PR #144). --time-tol-s defaults to
90s, matching RepetitionGate's own repetition-confirmation window
(crates/manta-spot/src/gate.rs) as a reasoned "same episode" scale, not an
arbitrary pick.

Truth entries whose callsign manta's own grammar would structurally
reject (crates/manta-spot/src/grammar.rs -- e.g. prefix-portable calls
like "EA8/TF3CW", which manta's `is_valid_portable` doesn't recognize as
a portable suffix and so rejects the whole call) are excluded from the
denominator, not counted as false negatives: manta cannot spot these
regardless of decode quality, so counting them as misses would
misrepresent what "better decode accuracy" could achieve, not just
under-count recall (same review). `_is_plausible_callsign` below is a
Python port of that Rust function -- keep it in sync if grammar.rs
changes.

Replaying a node's log (MAN-301): `--node-log PATH... --rbn PATH...`
grades a node's SpotMessage archive (the `field-node.py record-spots`
files, or directories of them) against RBN daily dumps (`.csv`, or RBN's
`.zip`, which this script unzips into a temporary directory). The grading
code is `manta grade`'s, in Rust -- the same engine `[rbn_compare]` runs
live -- not Python's: this mode only finds the binary (--manta, then
$MANTA_BIN, then `manta` on PATH, then target/release/manta, then
target/debug/manta under the repo root), maps --spotter,
--exclude-spotter, --window-s and --freq-tol-hz onto its flags, and relays
its stdout and exit status verbatim. The decode-report-only options
(--capture-start, --sample-rate-hz, --time-tol-s, --bracket-s,
--min-spotters, --show-samples, --also-heard-by) are refused there.

Evidence beyond the strict match (MAN-636): a primary spot the strict pass
misses is "RBN near" when the supplied CSV holds the same call within
+-900 s and +-1000 Hz (any spotter, even under --spotter/--min-spotters),
else "corroborated, not in RBN" when an --also-heard-by report from an
independent receiver holds the same call in the same amateur band within
+-120 s and +-1000 Hz. Only what is left counts toward the false-spot rate.
Recall and the truth-bin counts stay strict; precision and `tp` also count
MAN-731's spots between RBN reports.

Repeat spots between RBN reports (MAN-731): RBN skimmers report a CQing
station about every 10 minutes, so manta's correct repeat spots between
those reports miss the 90 s window. A strict miss is still a true positive
when the selected RBN reference (after --spotter/--min-spotters) heard the
same call within --freq-tol-hz of the spot both at or before it and at or
after it, each within --bracket-s (default 900 s; 0 turns it off), and no
row of the CSV, from any spotter, puts that call farther than --freq-tol-hz
from the spot between those two reports. The PR #144 guard holds: a station
that has left the frequency lends no credit there. The grade prints these
as `  between RBN reports on its frequency:` under `true positives:`.
Recall stays strict: did manta spot what RBN heard, when RBN heard it.

Spots scored (MAN-735): the grade scores what an RBN-style (canonical)
output sends. By default it leaves out spots whose `policyLevel` is
`permissive`, such as W1AW's scheduled bulletins and code practice
(MAN-635), which RBN never spots; a spot with no `policyLevel` counts as
canonical. Recall counts a truth bin as found only when a scored spot
matched it. `--policy all` scores every spot, as grades did before MAN-735.
The header always prints `policy:`. The bust rate already counted only
canonical CW CQ spots, and `score_report()` still defaults to all.

Bust rate (MAN-643): `--rbn-day` names one unzipped RBN daily CSV for the
recording's UTC day. The report's canonical CW `cq` spots (no `mode` is CW,
no `policyLevel` is canonical) join that day's CW CQ and DX rows as one more
node, and MAN-642's RBN-consensus rule (`manta bench rbn-busts`, defaults
fixed) grades them: a spot is a bust when at most 2 nodes heard its call all
day and at least 6 heard a call one edit away within 500 Hz and 300 s. The
grade adds `bust day:`, `RBN-consensus busts: B of N canonical CW CQ spots`
and `bust rate:` (n/a when N is 0); without the flag the output is unchanged.
`load_rbn_day` and `find_busts` below port the Rust benchmark -- keep them in
sync with crates/manta-server/src/rbn_compare/bust.rs and
crates/manta-cli/src/bench_rbn.rs.

Usage:
  score-against-rbn.py <decode_report.json> <rbn_truth_csv> \
      --capture-start 2025-11-29T00:00:00Z --sample-rate-hz 192000 \
      [--also-heard-by peer.json 2025-11-29T00:00:00Z 48000]
  score-against-rbn.py hour-0100.json rbn-0100.csv \
      --capture-start 2026-12-17T01:00:00Z --sample-rate-hz 192000 \
      --rbn-day rbn-20261217.csv
  score-against-rbn.py hour-0100.json rbn-0100.csv \
      --capture-start 2026-12-17T01:00:00Z --sample-rate-hz 192000 --bracket-s 0
  score-against-rbn.py --node-log node/ --rbn 20261011.zip --spotter K5TR
"""
import sys
import json
import csv
import argparse
import bisect
import math
import os
import re
import shutil
import subprocess
import tempfile
import zipfile
from datetime import datetime, timedelta, timezone


# grammar.rs's REGIONS (MAN-824): the US states and DC, and the Canadian
# provinces and territories a special-event call may sign after its
# call-area digit. US territories and the legacy Canadian codes (PQ, NF, LB,
# YK) are excluded, same as grammar.rs.
_REGIONS = (
    "AL", "AK", "AZ", "AR", "CA", "CO", "CT", "DE", "FL", "GA", "HI", "ID", "IL", "IN", "IA", "KS",
    "KY", "LA", "ME", "MD", "MA", "MI", "MN", "MS", "MO", "MT", "NE", "NV", "NH", "NJ", "NM", "NY",
    "NC", "ND", "OH", "OK", "OR", "PA", "RI", "SC", "SD", "TN", "TX", "UT", "VT", "VA", "WA", "WV",
    "WI", "WY", "DC",
    "AB", "BC", "MB", "NB", "NL", "NS", "NT", "NU", "ON", "PE", "QC", "SK", "YT",
)


def _is_valid_portable(p):
    return (
        p in ("P", "QRP", "MM", "AM", "M")
        or (len(p) == 1 and p.isdigit())
        # MAN-824: a call-area digit plus a US state, DC or Canadian
        # province/territory code, as in W1AW/4FL (grammar.rs's
        # is_area_region). The digit need not agree with the region.
        or (len(p) == 3 and "0" <= p[0] <= "9" and p[1:] in _REGIONS)
    )


def _is_valid_base(base):
    if not (3 <= len(base) <= 7):
        return False
    if not base.isalnum() or not base.isascii():
        return False
    has_digit = any(c.isdigit() for c in base)
    has_letter = any(c.isalpha() for c in base)
    return has_digit and has_letter and base[-1].isalpha()


# grammar.rs's NON_CALLSIGN_TOKENS (MAN-105): CW conventions that are never a
# callsign, matched exactly against the base call. score-transcript.py
# (MAN-119) needs this: `5NN` is callsign-shaped and in nearly every exchange.
_NON_CALLSIGN_TOKENS = ("5NN", "4NN", "3NN", "599", "TEST", "TU", "QRZ", "AGN", "K", "KN")


def _is_plausible_callsign(call):
    """Port of crates/manta-spot/src/grammar.rs::is_plausible."""
    if "/" in call:
        base, portable = call.split("/", 1)
    else:
        base, portable = call, None
    if base.upper() in _NON_CALLSIGN_TOKENS:
        return False
    if portable is not None and not _is_valid_portable(portable):
        return False
    return _is_valid_base(base)


def load_manta_spots(path, capture_start, sample_rate_hz):
    with open(path) as f:
        report = json.load(f)
    out = []
    for s in report["spots"]:
        t = capture_start + timedelta(seconds=s["sampleTs"] / sample_rate_hz)
        # Left: this script's internal names (match(), confidence-separation.py); right: decode --json's.
        out.append({
            "callsign": s["dxCall"].upper(),
            "freq_hz": s["frequency"],
            "time": t,
            "snr_db": s["snr"],
            "confidence": s["decodeConfidence"],
            "spot_type": s["spotType"],
            # MAN-643: the bust rate counts only canonical CW spots. Older
            # reports carry neither field: they are CW and canonical.
            "mode": s.get("mode"),
            "policy_level": s.get("policyLevel"),
        })
    return out


def load_rbn_truth(path, capture_start, spotters=None, min_spotters=1):
    """RBN daily-dump rows -> ([{callsign, freq_hz, time}], excluded_count).

    `capture_start` is accepted for call-site signature compatibility with the rest of
    this script (main's decode-report loading uses it); this function itself has never
    used it for anything -- truth-row timestamps come entirely from each row's own `date`
    column, not from the recording's start time.

    `spotters`, if given, restricts truth rows to that set of spotter callsigns (e.g.
    {"K5TR"} for the co-located reference spotter) before grammar exclusion or dedup --
    this makes `excluded` count only rows within the spotter-filtered scope, not the
    ones filtered out entirely. `min_spotters`, if > 1, additionally drops any call+kHz
    bin not corroborated by at least that many distinct (post-spotter-filter) spotters.
    """
    truth = []
    excluded = 0
    with open(path) as f:
        reader = csv.DictReader(f)
        for row in reader:
            # RBN's daily dump ends with a `(N rows)` line, which csv reads as a row whose
            # other fields are None; skip it as Rust's `is_trailer` does (MAN-702).
            if _RBN_TRAILER.match(row["callsign"].strip()):
                continue
            spotter = row["callsign"].upper()
            if spotters and spotter not in spotters:
                continue
            call = row["dx"].upper()
            if not _is_plausible_callsign(call):
                excluded += 1
                continue
            ts = datetime.strptime(row["date"], "%Y-%m-%d %H:%M:%S").replace(tzinfo=timezone.utc)
            truth.append({
                "spotter": spotter,
                "callsign": call,
                "freq_hz": float(row["freq"]) * 1000.0,
                "time": ts,
            })
    if min_spotters > 1:
        heard = {}
        for t in truth:
            heard.setdefault((t["callsign"], round(t["freq_hz"] / 1000.0)), set()).add(t["spotter"])
        truth = [t for t in truth if len(heard[(t["callsign"], round(t["freq_hz"] / 1000.0))]) >= min_spotters]
    return truth, excluded


def dedup_truth(truth):
    seen = {}
    for t in truth:
        key = (t["callsign"], round(t["freq_hz"] / 1000.0))  # nearest kHz bin
        seen.setdefault(key, []).append(t)
    return seen


# Amateur allocations, edges inclusive: a copy of crates/manta-server/src/band.rs's
# BANDS_HZ (keep it in sync). Local to receiver corroboration (MAN-636), because
# shadow-compare.py's own 60 m bounds differ.
_AMATEUR_BANDS_HZ = (
    ("2200m", 135_700.0, 137_800.0),
    ("630m", 472_000.0, 479_000.0),
    ("160m", 1_800_000.0, 2_000_000.0),
    ("80m", 3_500_000.0, 4_000_000.0),
    ("60m", 5_330_000.0, 5_407_000.0),
    ("40m", 7_000_000.0, 7_300_000.0),
    ("30m", 10_100_000.0, 10_150_000.0),
    ("20m", 14_000_000.0, 14_350_000.0),
    ("17m", 18_068_000.0, 18_168_000.0),
    ("15m", 21_000_000.0, 21_450_000.0),
    ("12m", 24_890_000.0, 24_990_000.0),
    ("10m", 28_000_000.0, 29_700_000.0),
    ("6m", 50_000_000.0, 54_000_000.0),
)


def amateur_band(freq_hz):
    """The amateur band holding `freq_hz`, edges inclusive; None outside every allocation."""
    for name, lo, hi in _AMATEUR_BANDS_HZ:
        if lo <= freq_hz <= hi:
            return name
    return None


# The two evidence passes (MAN-636). Fixed: --freq-tol-hz and --time-tol-s tune the
# strict pass only. Limits are inclusive.
RBN_NEAR_TIME_S = 900.0
RBN_NEAR_FREQ_HZ = 1000.0
PEER_TIME_S = 120.0
PEER_FREQ_HZ = 1000.0
# With a 1000 Hz window, Python's half-to-even round() can put two frequencies 1000 Hz
# apart two kHz bins apart (14040.5 -> 14040, 14041.5 -> 14042), so the evidence passes
# look two bins either side and then check the real deltas.
EVIDENCE_BIN_OFFSETS = (0, -1, 1, -2, 2)


def match(manta_spots, truth_by_key, freq_tol_hz, time_tol_s, *,
          bin_offsets=(0, -1, 1), same_band=False):
    """Splits `manta_spots` into matched (`tp`) and unmatched (`fp`) against
    `truth_by_key` (dedup_truth's index); `fn_keys` are the unmatched index keys.
    `bin_offsets` are the kHz bins searched around each spot; `same_band` also
    requires both frequencies in one known amateur band (receiver corroboration)."""
    tp, fp = [], []
    matched_truth_keys = set()
    for m in manta_spots:
        best_key = None
        band = amateur_band(m["freq_hz"]) if same_band else None
        if same_band and band is None:
            fp.append(m)
            continue
        for df_khz in bin_offsets:
            key = (m["callsign"], round(m["freq_hz"] / 1000.0) + df_khz)
            candidates = truth_by_key.get(key)
            if not candidates:
                continue
            for t in candidates:
                if abs(t["freq_hz"] - m["freq_hz"]) > freq_tol_hz:
                    continue
                if abs((t["time"] - m["time"]).total_seconds()) > time_tol_s:
                    continue
                if same_band and amateur_band(t["freq_hz"]) != band:
                    continue
                best_key = key
                break
            if best_key:
                break
        if best_key:
            tp.append(m)
            matched_truth_keys.add(best_key)
        else:
            fp.append(m)
    fn_keys = set(truth_by_key.keys()) - matched_truth_keys
    return tp, fp, fn_keys


# MAN-731: a strict miss is a true positive when the selected RBN reference heard the
# same call within --freq-tol-hz of it at or before it and at or after it, each within
# --bracket-s, and no row of the CSV (any spotter) puts that call farther than
# --freq-tol-hz from the spot between those two reports. Limits are inclusive.
BRACKET_S = 900.0


def rows_by_call(truth):
    """{callsign: [truth row, ...]}: the frequency-change guard's index."""
    out = {}
    for t in truth:
        out.setdefault(t["callsign"], []).append(t)
    return out


def bracket(misses, truth_by_key, guard_by_call, freq_tol_hz, bracket_s, *,
            bin_offsets=(0, -1, 1)):
    """Splits strict misses into (bracketed, rest). Endpoints come from
    `truth_by_key` (the strict reference, strict bins); the guard reads
    `guard_by_call` (every plausible row). A bracketed item is a copy of the spot
    plus `rbn_before` and `rbn_after`, the nearest bracketing RBN times; `rest`
    holds the original dicts."""
    bracketed, rest = [], []
    for m in misses:
        before = after = None
        for df_khz in bin_offsets:
            key = (m["callsign"], round(m["freq_hz"] / 1000.0) + df_khz)
            for t in truth_by_key.get(key, ()):
                if abs(t["freq_hz"] - m["freq_hz"]) > freq_tol_hz:
                    continue
                dt = (t["time"] - m["time"]).total_seconds()
                if -bracket_s <= dt <= 0 and (before is None or t["time"] > before):
                    before = t["time"]
                if 0 <= dt <= bracket_s and (after is None or t["time"] < after):
                    after = t["time"]
        moved = before is None or after is None or any(
            before <= g["time"] <= after and abs(g["freq_hz"] - m["freq_hz"]) > freq_tol_hz
            for g in guard_by_call.get(m["callsign"], ()))
        if moved:
            rest.append(m)
        else:
            bracketed.append(dict(m, rbn_before=before, rbn_after=after))
    return bracketed, rest


class ReceiverReportError(Exception):
    """An --also-heard-by report that cannot be used as evidence; `path` names it."""

    def __init__(self, path, reason):
        super().__init__("%s: %s" % (path, reason))
        self.path = path
        self.reason = reason


def same_file(a, b):
    """True when `a` and `b` are one file (symlink and hard-link aliases included)."""
    try:
        return os.path.samefile(a, b)
    except OSError:
        return False


def check_independent(decode_report, receiver_reports):
    """Raises ReceiverReportError when a peer report is the primary report or
    repeats another peer report: a receiver cannot corroborate itself."""
    seen = []
    for path, _, _ in receiver_reports:
        if same_file(path, decode_report) or any(same_file(path, p) for p in seen):
            raise ReceiverReportError(
                path, "--also-heard-by must refer to a different receiver report")
        seen.append(path)


def load_receiver_report(path, capture_start, sample_rate_hz):
    """One --also-heard-by report's spots, on its own clock. Raises
    ReceiverReportError for an unreadable or malformed report."""
    try:
        spots = load_manta_spots(path, capture_start, sample_rate_hz)
    except OSError as e:
        raise ReceiverReportError(path, "cannot read: %s" % (e.strerror or e)) from e
    except (ValueError, KeyError, TypeError, AttributeError, OverflowError) as e:
        raise ReceiverReportError(path, "not a manta decode --json report (%s: %s)"
                                  % (type(e).__name__, e)) from e
    for i, sp in enumerate(spots):
        f = sp["freq_hz"]
        if isinstance(f, bool) or not isinstance(f, (int, float)) or f != f \
                or f in (float("inf"), float("-inf")):
            raise ReceiverReportError(path, "spot %d has no finite frequency" % i)
    # An audio decode run without its dial frequency reports pitch (e.g. 700 Hz), which
    # would silently corroborate nothing: refuse it rather than grade as if it were empty.
    if spots and not any(amateur_band(sp["freq_hz"]) for sp in spots):
        raise ReceiverReportError(path, "no spot has an amateur-band RF frequency "
                                        "(decoded without its dial frequency?)")
    return spots


# MAN-643: the RBN-consensus bust rule of MAN-642's per-software benchmark
# (`manta bench rbn-busts`), ported from crates/manta-server/src/rbn_compare/bust.rs
# (`find_busts` and its DEFAULT_* constants) and crates/manta-cli/src/bench_rbn.rs
# (`read_archive`). Keep them in sync: the hourly bust rate is only comparable with
# the benchmark's table while both apply the same rule to the same rows.
BUST_FEW_NODES = 2
BUST_MANY_NODES = 6
BUST_WITHIN_HZ = 500
BUST_WITHIN_S = 300
# The report joins the jury as one node under a label no RBN spotter can carry.
REPORT_NODE = "manta (this report)"
_EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)
_ASCII_UPPER = str.maketrans("abcdefghijklmnopqrstuvwxyz", "ABCDEFGHIJKLMNOPQRSTUVWXYZ")
# ASCII digits only, as Rust's parsers and `is_trailer` accept. The date pattern is
# oracle.rs::parse_utc_timestamp's common form: trailing Zs after an optional zero offset.
_RUST_F64 = re.compile(r"[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?\Z", re.ASCII)
_RBN_DATE = re.compile(r"(\d+)-(\d+)-(\d+)[T ](\d+):(\d+):(\d+)([+-]00:?00)?Z*\Z", re.ASCII)
_RBN_TRAILER = re.compile(r"\(\d+ rows\)\Z", re.ASCII)


def _ascii_upper(s):
    """Rust's `to_ascii_uppercase`: only a-z change."""
    return s.translate(_ASCII_UPPER)


def levenshtein(a, b):
    """Port of crates/manta-spot/src/variant.rs::levenshtein (per character)."""
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a):
        curr = [i + 1] + [0] * len(b)
        for j, cb in enumerate(b):
            curr[j + 1] = min(prev[j + 1] + 1, curr[j] + 1, prev[j] + (ca != cb))
        prev = curr
    return prev[len(b)]


def normalize_spotter(s):
    """Port of rbn_compare/grade.rs::normalize_spotter: trimmed, uppercase, no `-#`."""
    upper = _ascii_upper(s.strip())
    return upper[:-2] if upper.endswith("-#") else upper


def _round_half_away(x):
    """Rust's f64::round: halves go away from zero."""
    a = abs(x)
    whole = math.floor(a)
    r = whole + 1 if a - whole >= 0.5 else whole
    return int(math.copysign(r, x)) if r else 0


def _split_csv(line):
    """Port of manta-cli's grade_cmd.rs::split_csv: quotes toggle, fields trimmed."""
    fields, cur, quoted = [], [], False
    line = line.rstrip("\r")
    i = 0
    while i < len(line):
        c = line[i]
        if c == '"' and quoted and line[i + 1:i + 2] == '"':
            cur.append('"')
            i += 1
        elif c == '"':
            quoted = not quoted
        elif c == "," and not quoted:
            fields.append("".join(cur).strip())
            cur = []
        else:
            cur.append(c)
        i += 1
    fields.append("".join(cur).strip())
    return fields


def _rbn_unix_seconds(s):
    """An RBN `date` as Unix seconds, UTC; None when it is not one."""
    m = _RBN_DATE.match(s)
    if not m:
        return None
    try:
        y, mo, d, h, mi, se = (int(g) for g in m.groups()[:6])
        when = datetime(y, mo, d, h, mi, se, tzinfo=timezone.utc)
    except ValueError:
        return None
    return (when - _EPOCH) // timedelta(seconds=1)


def _utc(seconds):
    return _EPOCH + timedelta(seconds=seconds)


class RbnDayError(Exception):
    """An --rbn-day file that cannot be the bust jury; `path` names it."""

    def __init__(self, path, reason):
        super().__init__("%s: %s" % (path, reason))
        self.path = path
        self.reason = reason


def load_rbn_day(path):
    """One unzipped RBN daily CSV, read as `manta bench rbn-busts` reads it: its CW
    rows of mode CQ or DX, fields trimmed, the call uppercased, kHz rounded to Hz,
    spotters normalized, RBN's `(N rows)` trailer skipped.

    Returns {path, spots: [{spotter, call, freq_hz, time}] (time in Unix seconds),
    spotters (distinct), first, last (earliest and latest time), day (UTC date of
    the first row)}. Raises RbnDayError for a .zip, an unreadable or malformed
    file, or one with no CW CQ or DX row."""
    if path.lower().endswith(".zip"):
        raise RbnDayError(path, "unzip RBN's daily archive first and pass its .csv")
    try:
        with open(path, encoding="utf-8", newline="") as f:
            body = f.read()
    except OSError as e:
        raise RbnDayError(path, "cannot read: %s" % (e.strerror or e)) from e
    except UnicodeDecodeError as e:
        raise RbnDayError(path, "cannot read: not UTF-8 text (%s)" % e.reason) from e
    lines = enumerate(body.split("\n"), start=1)
    header = None
    for _, line in lines:
        if line.strip():
            header = _split_csv(line.lstrip("﻿"))
            break
    if header is None:
        raise RbnDayError(path, "empty RBN CSV (no header row)")
    missing = [n for n in ("callsign", "freq", "dx", "date", "mode", "tx_mode")
               if n not in header]
    if missing:
        raise RbnDayError(path, "lacks column(s) %s" % ", ".join(missing))
    col = {name: header.index(name) for name in ("callsign", "freq", "dx", "date", "mode", "tx_mode")}
    spots = []
    for number, line in lines:
        if not line.strip() or _RBN_TRAILER.match(line.strip()):
            continue
        fields = _split_csv(line)

        def field(name):
            i = col[name]
            return fields[i] if i < len(fields) else ""

        if _ascii_upper(field("tx_mode")) != "CW" or _ascii_upper(field("mode")) not in ("CQ", "DX"):
            continue
        freq = float(field("freq")) if _RUST_F64.match(field("freq")) else None
        if freq is None or not math.isfinite(freq):
            raise RbnDayError(path, "line %d: bad freq '%s'" % (number, field("freq")))
        when = _rbn_unix_seconds(field("date"))
        if when is None:
            raise RbnDayError(path, "line %d: bad date '%s'" % (number, field("date")))
        call = _ascii_upper(field("dx").strip())
        if not call:
            raise RbnDayError(path, "line %d: empty dx" % number)
        spots.append({"spotter": normalize_spotter(field("callsign")), "call": call,
                      "freq_hz": _round_half_away(freq * 1000.0), "time": when})
    if not spots:
        raise RbnDayError(path, "holds no CW CQ or DX rows")
    times = [s["time"] for s in spots]
    return {
        "path": path,
        "spots": spots,
        "spotters": len({s["spotter"] for s in spots}),
        "first": min(times),
        "last": max(times),
        "day": _utc(spots[0]["time"]).date(),
    }


def find_busts(spots, candidates=None):
    """Port of rbn_compare/bust.rs::find_busts with MAN-642's defaults.

    `spots` are {spotter, call, freq_hz, time} dicts, every one a juror. A
    candidate is a bust when its call was heard by at most BUST_FEW_NODES
    distinct spotters across all of `spots`, and a call exactly one edit away was
    heard by at least BUST_MANY_NODES within BUST_WITHIN_HZ and BUST_WITHIN_S of it
    (inclusive). The rival heard by more nodes wins, then the smaller call.
    `candidates` limits which indices are checked (None: all). Returns
    [(index, rival, rival_nodes)] in index order."""
    call_nodes = {}
    for s in spots:
        call_nodes.setdefault(s["call"], set()).add(s["spotter"])
    by_time = sorted(range(len(spots)), key=lambda i: spots[i]["time"])
    times = [spots[i]["time"] for i in by_time]
    # Rust compares `str::len`, the UTF-8 byte length, in its pre-filter.
    byte_len = [len(s["call"].encode("utf-8")) for s in spots]
    indices = range(len(spots)) if candidates is None else sorted(set(candidates))
    busts = []
    for index in indices:
        cand = spots[index]
        if len(call_nodes[cand["call"]]) > BUST_FEW_NODES:
            continue
        first = bisect.bisect_left(times, cand["time"] - BUST_WITHIN_S)
        last = bisect.bisect_right(times, cand["time"] + BUST_WITHIN_S)
        nearby = {}
        for other_index in by_time[first:last]:
            other = spots[other_index]
            if (abs(other["freq_hz"] - cand["freq_hz"]) > BUST_WITHIN_HZ
                    or other["call"] == cand["call"]
                    or abs(byte_len[other_index] - byte_len[index]) > 1):
                continue
            nearby.setdefault(other["call"], set()).add(other["spotter"])
        best = None
        # Python orders str by code point, which is Rust's (UTF-8 byte) order.
        for rival in sorted(nearby):
            count = len(nearby[rival])
            if count < BUST_MANY_NODES or levenshtein(cand["call"], rival) != 1:
                continue
            if best is None or count > best[1] or (count == best[1] and rival < best[0]):
                best = (rival, count)
        if best is not None:
            busts.append((index, best[0], best[1]))
    return busts


def is_bust_counted(spot):
    """MAN-643's bust population: a CW `cq` spot that is not `permissive`, the spots
    a manta node would put in RBN's archive. No `mode` is CW; no `policyLevel` is
    canonical."""
    return ((spot["mode"] is None or _ascii_upper(str(spot["mode"])) == "CW")
            and spot["spot_type"] == "cq"
            and spot["policy_level"] != "permissive")


def grade_busts(manta_spots, rbn_day):
    """The report's counted spots graded against one RBN day (load_rbn_day's
    result), the report joining the jury as one node. Returns {day, counted,
    busts, rate}: each bust is the spot dict plus `rival` and `rival_nodes`;
    `rate` is None with nothing counted. Raises RbnDayError for a counted spot
    outside the file's UTC day."""
    counted = [s for s in manta_spots if is_bust_counted(s)]
    for s in counted:
        if s["time"].astimezone(timezone.utc).date() != rbn_day["day"]:
            raise RbnDayError(rbn_day["path"], "a counted spot at %s is not on %s, the day "
                              "this file holds" % (s["time"].isoformat(),
                                                   rbn_day["day"].isoformat()))
    jury = list(rbn_day["spots"])
    first = len(jury)
    for s in counted:
        jury.append({"spotter": REPORT_NODE, "call": s["callsign"],
                     "freq_hz": _round_half_away(float(s["freq_hz"])),
                     "time": (s["time"] - _EPOCH) // timedelta(seconds=1)})
    busts = [dict(counted[i - first], rival=rival, rival_nodes=nodes)
             for i, rival, nodes in find_busts(jury, range(first, len(jury)))]
    return {
        "day": rbn_day,
        "counted": len(counted),
        "busts": busts,
        "rate": len(busts) / len(counted) if counted else None,
    }


# MAN-680: the spot sets `score_report(..., policy=)` and `--policy` accept.
SCORE_POLICIES = ("all", "canonical")


def score_report(decode_report, rbn_truth_csv, capture_start, sample_rate_hz,
                 spotters=None, min_spotters=1, freq_tol_hz=500.0, time_tol_s=90.0,
                 *, receiver_reports=(), rbn_day=None, policy="all", bracket_s=BRACKET_S):
    """Scores one `manta decode --json` report against an RBN truth CSV.

    Returns a dict: `n_manta` (manta spots), `n_truth` (unique call+kHz truth
    bins), `excluded` (truth rows manta's grammar can never accept), `tp`/`fp`
    (manta spot dicts), `fn_keys` (unmatched truth bins), `precision` and
    `recall` (0.0 when their denominator is 0). `main` prints these;
    `scripts/corpus.py score` (MAN-119) imports this function rather than
    re-implementing it.

    MAN-636 splits the strict misses (`fp`, unchanged for existing callers)
    into three ordered lists of primary spots: `rbn_near` (the CSV holds the
    call within RBN_NEAR_TIME_S/RBN_NEAR_FREQ_HZ, any spotter),
    `corroborated_not_in_rbn` (an independent receiver's report holds it in
    the same band within PEER_TIME_S/PEER_FREQ_HZ) and `false_spots` (the
    rest). `false_spot_rate` is len(false_spots) / n_manta, 0.0 when empty.
    `receiver_reports` is a sequence of (path, capture_start, sample_rate_hz)
    triples, one per independent receiver; ReceiverReportError for a peer
    report that is the primary report, a repeat, unreadable or malformed.

    MAN-643: `bust` is None unless `rbn_day` names an unzipped RBN daily CSV;
    then it is grade_busts' {day, counted, busts, rate}, the report's canonical
    CW `cq` spots graded by MAN-642's RBN-consensus bust rule. RbnDayError for
    a day file that cannot be used.

    MAN-680: `policy` picks the spots scored. "all" (the default) scores
    every spot, as before; "canonical" leaves out spots whose `policyLevel`
    is "permissive" (W1AW, and an agreement ensemble's single-member calls),
    so they count in neither matched nor false. A report without
    `policyLevel` is canonical throughout. ValueError for another value.
    `main` passes "canonical" unless `--policy all` is given (MAN-735).

    MAN-731: `bracketed` lists the strict misses that lie between two RBN
    reports of their call on their frequency: the selected reference heard the
    call within `freq_tol_hz` of the spot at or before it and at or after it,
    each within `bracket_s`, and no row of the CSV (any spotter) puts the call
    farther than `freq_tol_hz` from the spot between those two reports. Each
    item is a copy of the spot plus `rbn_before` and `rbn_after`. `tp` (report
    order) and `precision` include these spots and `fp` leaves them out;
    `fn_keys`, `n_truth` and `recall` stay the strict pass's. `bracket_s=0`
    turns the pass off.
    """
    if policy not in SCORE_POLICIES:
        raise ValueError("policy must be one of %s, got %r" % (", ".join(SCORE_POLICIES), policy))
    day = load_rbn_day(rbn_day) if rbn_day is not None else None
    receiver_reports = tuple(receiver_reports)
    check_independent(decode_report, receiver_reports)
    peer_spots = []
    for path, peer_start, peer_rate in receiver_reports:
        peer_spots.extend(load_receiver_report(path, peer_start, peer_rate))

    manta_spots = load_manta_spots(decode_report, capture_start, sample_rate_hz)
    if policy == "canonical":
        manta_spots = [s for s in manta_spots if s["policy_level"] != "permissive"]
    truth, excluded = load_rbn_truth(rbn_truth_csv, capture_start,
                                      spotters=spotters, min_spotters=min_spotters)
    truth_by_key = dedup_truth(truth)

    _, misses, fn_keys = match(manta_spots, truth_by_key, freq_tol_hz, time_tol_s)

    # RBN near and the bracket guard read every plausible-call row of the supplied
    # CSV, even when the strict reference is spotter-filtered, without touching the
    # strict truth counts above.
    if spotters or min_spotters > 1:
        near_truth, _ = load_rbn_truth(rbn_truth_csv, capture_start)
        near_by_key = dedup_truth(near_truth)
    else:
        near_truth, near_by_key = truth, truth_by_key
    bracketed, fp = bracket(misses, truth_by_key, rows_by_call(near_truth),
                            freq_tol_hz, bracket_s)
    unmatched = {id(s) for s in fp}
    tp = [s for s in manta_spots if id(s) not in unmatched]
    rbn_near, not_near, _ = match(fp, near_by_key, RBN_NEAR_FREQ_HZ, RBN_NEAR_TIME_S,
                                  bin_offsets=EVIDENCE_BIN_OFFSETS)
    # Receiver agreement: only the primary's spots are counted; the pooled peer
    # spots are an index, and one peer observation may support several primaries.
    corroborated, false_spots, _ = match(not_near, dedup_truth(peer_spots),
                                         PEER_FREQ_HZ, PEER_TIME_S,
                                         bin_offsets=EVIDENCE_BIN_OFFSETS, same_band=True)

    n_manta = len(manta_spots)
    n_truth = len(truth_by_key)
    precision = len(tp) / n_manta if n_manta else 0.0
    # Codex review, PR #161: `len(tp)` counts manta SPOTS, not unique matched
    # truth bins -- a re-spot of the same call+kHz (e.g. after the 10-minute
    # dedupe window) appends a second entry to `tp` for the same truth item,
    # which would double-count that one truth item and can inflate recall
    # past 100%. `n_truth - len(fn_keys)` is the count of truth bins that
    # matched at least one manta spot, which is what recall means.
    recall = (n_truth - len(fn_keys)) / n_truth if n_truth else 0.0
    return {
        "n_manta": n_manta,
        "n_truth": n_truth,
        "excluded": excluded,
        "tp": tp,
        "fp": fp,
        "fn_keys": fn_keys,
        "precision": precision,
        "recall": recall,
        "bracketed": bracketed,
        "rbn_near": rbn_near,
        "corroborated_not_in_rbn": corroborated,
        "false_spots": false_spots,
        "false_spot_rate": len(false_spots) / n_manta if n_manta else 0.0,
        "bust": grade_busts(manta_spots, day) if day is not None else None,
    }


def parse_iso(s):
    """Parses --capture-start. A timezone-naive value (no trailing Z or
    explicit offset) is assumed UTC, matching every other timestamp this
    script handles (RBN truth rows, sampleTs-derived spot times) --
    otherwise a naive value here would crash the time-tolerance matching
    in `match()` (Codex review, PR #144) the first time it's subtracted
    against an RBN truth row's timezone-aware UTC timestamp."""
    dt = datetime.fromisoformat(s.replace("Z", "+00:00"))
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt


def _finite(name, *, min_exclusive=None, min_inclusive=None):
    """argparse type for a numeric option: rejects non-finite (nan/inf)
    values, plus an optional lower bound (Codex review, PR #144). Without
    this, `x > nan` is always False in Python, so e.g. an un-validated
    `--time-tol-s nan` would silently disable the time bound entirely
    (any spot, arbitrarily far from a truth observation, would pass); a
    negative tolerance would silently reject even an exact match; and a
    zero or negative `--sample-rate-hz` would crash or corrupt every
    spot's derived time (dividing `sampleTs` by it)."""
    def parse(s):
        v = float(s)
        finite = (v == v) and v not in (float("inf"), float("-inf"))
        in_bounds = finite and (
            (min_exclusive is None or v > min_exclusive)
            and (min_inclusive is None or v >= min_inclusive)
        )
        if not in_bounds:
            bound = (
                f"> {min_exclusive}" if min_exclusive is not None
                else f">= {min_inclusive}" if min_inclusive is not None
                else "finite"
            )
            raise argparse.ArgumentTypeError(f"{name} must be finite and {bound}, got {s!r}")
        return v
    return parse


PROG = "score-against-rbn.py"
REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# --node-log refuses these: they describe a decode report, not a node log.
DECODE_REPORT_ONLY = ("--capture-start", "--sample-rate-hz", "--time-tol-s",
                      "--min-spotters", "--show-samples", "--also-heard-by", "--rbn-day",
                      "--policy", "--bracket-s")


def resolve_manta(explicit, environ=None, repo_root=None):
    """The `manta` binary for --node-log: --manta, then $MANTA_BIN, then
    `manta` on PATH, then target/release/manta, then target/debug/manta
    under the repo root. None when there is none."""
    environ = os.environ if environ is None else environ
    repo_root = REPO_ROOT if repo_root is None else repo_root
    if explicit:
        return explicit
    if environ.get("MANTA_BIN"):
        return environ["MANTA_BIN"]
    on_path = shutil.which("manta", path=environ.get("PATH"))
    if on_path:
        return on_path
    for build in ("release", "debug"):
        candidate = os.path.join(repo_root, "target", build, "manta")
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate
    return None


def _display_path(path):
    rel = os.path.relpath(path)
    return path if rel.startswith("..") else rel


def _unzip_rbn(path, into):
    """Extracts a zip's .csv members (by base name, never a member's own
    directory part) into a fresh subdirectory of `into`; returns their paths."""
    out_dir = tempfile.mkdtemp(dir=into)
    extracted = []
    with zipfile.ZipFile(path) as zf:
        for info in zf.infolist():
            name = os.path.basename(info.filename)
            if info.is_dir() or not name.lower().endswith(".csv"):
                continue
            target = os.path.join(out_dir, name)
            with zf.open(info) as src, open(target, "wb") as dst:
                shutil.copyfileobj(src, dst)
            extracted.append(target)
    if not extracted:
        raise ValueError("%s holds no .csv file" % path)
    return sorted(extracted)


def run_node_log(args):
    """--node-log: run `manta grade` and relay its stdout and exit status."""
    manta = resolve_manta(args.manta)
    if manta is None:
        sys.stderr.write("%s: error: no manta binary found; build one "
                         "(cargo build --release -p manta-cli) or pass --manta PATH\n" % PROG)
        return 2
    with tempfile.TemporaryDirectory(prefix="score-against-rbn-") as tmp:
        rbn_paths, unzipped = [], []
        for path in args.rbn:
            if path.lower().endswith(".zip"):
                try:
                    rbn_paths.extend(_unzip_rbn(path, tmp))
                except (OSError, ValueError, zipfile.BadZipFile) as e:
                    sys.stderr.write("%s: error: cannot unzip %s: %s\n" % (PROG, path, e))
                    return 2
                unzipped.append(os.path.basename(path))
            else:
                rbn_paths.append(path)
        cmd = [manta, "grade"]
        for path in args.node_log:
            cmd += ["--spots", path]
        for path in rbn_paths:
            cmd += ["--rbn", path]
        for call in args.spotter or []:
            cmd += ["--spotter", call]
        for call in args.exclude_spotter or []:
            cmd += ["--exclude-spotter", call]
        if args.window_s is not None:
            cmd += ["--window-secs", str(args.window_s)]
        if args.freq_tol_hz is not None:
            cmd += ["--freq-tol-hz", repr(args.freq_tol_hz)]
        note = " (unzipped %s)" % ", ".join(unzipped) if unzipped else ""
        sys.stderr.write("%s: grading with %s grade%s\n" % (PROG, _display_path(manta), note))
        sys.stderr.flush()
        try:
            proc = subprocess.run(cmd, stdout=subprocess.PIPE, text=True)
        except OSError as e:
            sys.stderr.write("%s: error: cannot run %s: %s\n" % (PROG, manta, e))
            return 2
        sys.stdout.write(proc.stdout)
        sys.stdout.flush()
        return proc.returncode


def main(argv=None):
    ap = argparse.ArgumentParser(prog=PROG, description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("decode_report", nargs="?",
                    help="manta decode --json report (decode-report scoring; not with --node-log)")
    ap.add_argument("rbn_truth_csv", nargs="?",
                    help="RBN daily-dump CSV for the recording's window (decode-report scoring)")
    ap.add_argument("--capture-start", type=parse_iso, default=None,
                     help="Recording's capture start, ISO-8601 UTC (e.g. 2025-11-29T00:00:00Z)")
    ap.add_argument("--sample-rate-hz", type=_finite("--sample-rate-hz", min_exclusive=0), default=None)
    ap.add_argument("--freq-tol-hz", type=_finite("--freq-tol-hz", min_inclusive=0), default=None,
                     help="Frequency tolerance in Hz (default: 500)")
    ap.add_argument("--time-tol-s", type=_finite("--time-tol-s", min_inclusive=0), default=None,
                     help="Max seconds between a manta spot and some real RBN observation of that call+freq (default: 90s, matching RepetitionGate's own window)")
    ap.add_argument("--bracket-s", type=_finite("--bracket-s", min_inclusive=0), default=None,
                    help="Also count a spot as a true positive when RBN heard its call on its "
                         "frequency within this many seconds before and after it, and nowhere "
                         "else in between (default: 900; 0 turns it off; MAN-731)")
    ap.add_argument("--show-samples", type=int, default=None)
    ap.add_argument("--policy", choices=SCORE_POLICIES, default=None,
                    help="Spots to score: canonical (default), the spots RBN-style outputs "
                         "send, or all, which adds permissive spots such as W1AW "
                         "(MAN-680, MAN-735)")
    ap.add_argument("--spotter", action="append", default=None,
                     help="Only use truth rows from this spotter callsign (repeatable), e.g. --spotter K5TR for the co-located reference")
    ap.add_argument("--min-spotters", type=int, default=None,
                     help="Only count call+kHz bins heard by at least N distinct spotters")
    ap.add_argument("--also-heard-by", nargs=3, action="append", default=None,
                    metavar=("REPORT", "CAPTURE_START", "SAMPLE_RATE_HZ"),
                    help="Independent receiver's decode report, ISO-8601 capture start and "
                         "sample rate in Hz (repeatable; decode-report mode).")
    ap.add_argument("--rbn-day", metavar="CSV", default=None,
                    help="One unzipped RBN daily CSV holding the recording's UTC day: adds the "
                         "RBN-consensus bust rate of the report's canonical CW CQ spots "
                         "(MAN-643; decode-report mode).")
    node = ap.add_argument_group("replaying a node's log (MAN-301; graded by `manta grade`)")
    node.add_argument("--node-log", nargs="+", metavar="PATH",
                      help="SpotMessage JSON Lines files or directories (spots-*.jsonl) to grade")
    node.add_argument("--rbn", nargs="+", metavar="PATH",
                      help="RBN daily-dump .csv or .zip files, or directories of CSVs")
    node.add_argument("--exclude-spotter", action="append", default=None, metavar="CALL",
                      help="Never count this RBN skimmer (repeatable)")
    node.add_argument("--window-s", type=int, default=None,
                      help="Seconds either side of a spot an RBN report counts (manta grade --window-secs)")
    node.add_argument("--manta", metavar="PATH", help="The manta binary to run")
    args = ap.parse_args(argv)

    if args.node_log is not None:
        for opt in DECODE_REPORT_ONLY:
            if getattr(args, opt[2:].replace("-", "_")) is not None:
                ap.error("%s applies to decode-report scoring, not --node-log" % opt)
        if args.decode_report is not None:
            ap.error("the positional decode_report/rbn_truth_csv apply to decode-report scoring, not --node-log")
        if not args.rbn:
            ap.error("--node-log needs --rbn PATH")
        return run_node_log(args)

    for opt in ("--rbn", "--exclude-spotter", "--window-s", "--manta"):
        if getattr(args, opt[2:].replace("-", "_")) is not None:
            ap.error("%s applies to --node-log, not decode-report scoring" % opt)
    if args.decode_report is None or args.rbn_truth_csv is None:
        ap.error("the following arguments are required: decode_report, rbn_truth_csv (or --node-log)")
    if args.capture_start is None:
        ap.error("the following arguments are required: --capture-start")
    if args.sample_rate_hz is None:
        ap.error("the following arguments are required: --sample-rate-hz")
    if args.freq_tol_hz is None:
        args.freq_tol_hz = 500.0
    if args.time_tol_s is None:
        args.time_tol_s = 90.0
    if args.bracket_s is None:
        args.bracket_s = BRACKET_S
    if args.show_samples is None:
        args.show_samples = 10
    if args.policy is None:
        args.policy = "canonical"
    if args.min_spotters is None:
        args.min_spotters = 1

    receiver_reports = []
    parse_rate = _finite("--also-heard-by SAMPLE_RATE_HZ", min_exclusive=0)
    for path, start, rate in args.also_heard_by or []:
        try:
            peer_start = parse_iso(start)
        except ValueError:
            ap.error("--also-heard-by CAPTURE_START must be ISO-8601, got %r (report %s)"
                     % (start, path))
        try:
            peer_rate = parse_rate(rate)
        except (ValueError, argparse.ArgumentTypeError) as e:
            ap.error("%s (report %s)" % (e, path))
        receiver_reports.append((path, peer_start, peer_rate))

    spotters = {s.upper() for s in args.spotter} if args.spotter else None
    try:
        r = score_report(args.decode_report, args.rbn_truth_csv, args.capture_start,
                         args.sample_rate_hz, spotters=spotters, min_spotters=args.min_spotters,
                         freq_tol_hz=args.freq_tol_hz, time_tol_s=args.time_tol_s,
                         receiver_reports=receiver_reports, rbn_day=args.rbn_day,
                         policy=args.policy, bracket_s=args.bracket_s)
    except ReceiverReportError as e:
        if e.reason.startswith("--also-heard-by"):
            ap.error("%s: %s" % (e.reason, e.path))
        ap.error("--also-heard-by report %s: %s" % (e.path, e.reason))
    except RbnDayError as e:
        ap.error("--rbn-day %s: %s" % (e.path, e.reason))
    n_manta, n_truth, excluded = r["n_manta"], r["n_truth"], r["excluded"]
    tp, fn_keys = r["tp"], r["fn_keys"]
    rbn_near, corroborated = r["rbn_near"], r["corroborated_not_in_rbn"]
    false_spots = r["false_spots"]
    precision, recall = r["precision"], r["recall"]

    # Codex review, PR #161 round 19: the implementation plan
    # (docs/archive/plans/plans/2026-09-09-decode-core-v2.md lines 135-147)
    # requires printing the resolved truth filter in the header --
    # otherwise runs with different --spotter/--min-spotters values are
    # indistinguishable except by their resulting counts, making the
    # reported precision/recall impossible to reproduce reliably.
    spotters_desc = ", ".join(sorted(spotters)) if spotters else "all"
    print(f"spotters: {spotters_desc}")
    print(f"min_spotters: {args.min_spotters}")
    print(f"policy: {args.policy}")
    if args.bracket_s != BRACKET_S:
        print(f"bracket_s: {args.bracket_s:g}")
    bust = r["bust"]
    if bust is not None:
        day = bust["day"]
        first, last = _utc(day["first"]), _utc(day["last"])
        last_fmt = "%H:%M:%S" if last.date() == first.date() else "%Y-%m-%d %H:%M:%S"
        print(f"bust day: {day['path']}, {len(day['spots'])} CW CQ and DX spots from "
              f"{day['spotters']} spotters, {first:%Y-%m-%d %H:%M:%S}Z to {last.strftime(last_fmt)}Z")
    print(f"manta spots: {n_manta}")
    print(f"RBN truth rows excluded (callsign shape manta's grammar can never accept): {excluded}")
    print(f"RBN truth unique call+kHz bins in window: {n_truth}")
    print(f"true positives: {len(tp)}")
    print(f"  between RBN reports on its frequency: {len(r['bracketed'])}")
    print(f"confirmed elsewhere: {len(rbn_near) + len(corroborated)}")
    print(f"  RBN near: {len(rbn_near)}")
    print(f"  corroborated, not in RBN: {len(corroborated)}")
    print(f"false positives: {len(false_spots)}")
    print(f"false-spot rate: {r['false_spot_rate']:.3%}")
    if bust is not None:
        print(f"RBN-consensus busts: {len(bust['busts'])} of {bust['counted']} canonical CW CQ spots")
        print("bust rate: " + ("n/a" if bust["rate"] is None else f"{bust['rate']:.3%}"))
    print(f"false negatives: {len(fn_keys)}")
    print(f"precision: {precision:.3%}")
    print(f"recall:    {recall:.3%}")

    def spot_rows(spots, extra=lambda s: ""):
        for s in spots[:n]:
            print(f"  {s['callsign']:12s} {s['freq_hz']/1000:9.2f} kHz  {s['time'].isoformat()}  conf={s['confidence']:.2f} type={s['spot_type']}{extra(s)}")

    n = args.show_samples
    if n:
        print(f"\n--- sample true positives (up to {n}) ---")
        spot_rows(tp)

        print(f"\n--- sample true positives between RBN reports (up to {n}) ---")
        spot_rows(r["bracketed"],
                  lambda s: f"  RBN {s['rbn_before']:%H:%M:%S}Z and {s['rbn_after']:%H:%M:%S}Z")

        print(f"\n--- sample RBN near (up to {n}) ---")
        spot_rows(rbn_near)

        print(f"\n--- sample corroborated, not in RBN (up to {n}) ---")
        spot_rows(corroborated)

        print(f"\n--- sample false positives (no supporting observation; up to {n}) ---")
        spot_rows(false_spots)

        if bust is not None:
            print(f"\n--- sample RBN-consensus busts (up to {n}) ---")
            spot_rows(bust["busts"], lambda s: f"  rival={s['rival']} nodes={s['rival_nodes']}")

        print(f"\n--- sample false negatives (strict RBN reference; up to {n}) ---")
        for k in list(fn_keys)[:n]:
            print(f"  {k[0]:12s} ~{k[1]} kHz")
    return 0


if __name__ == "__main__":
    sys.exit(main())
