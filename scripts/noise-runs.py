#!/usr/bin/env python3
"""MAN-619: count noise-run characters per track in a `manta decode --json` report.

A noise run is a maximal sequence of decoded words on one track in which
every word consists only of `E` and `T` characters (the noise words the
ticket describes: runs of `E`, `T`, `TTTT TTTT`), with the gap between
consecutive noise words at most the run-gap threshold. Words are the
`CharDecoded` runs between `WordBoundary` events on the same track, in
`sampleTs` order. Prosigns (`<AR>`, `<SK>`, ...) are never E/T, so a word
containing one is real copy, not noise.

    manta decode rp20m_03.wav --center-freq-hz 14035000 --json > rp20m_03.json
    python3 scripts/noise-runs.py rp20m_03.json --sample-rate-hz 96000

The run-gap threshold (`--run-gap-secs`, default 10 s) is measured between
the last character of one noise word and the first character of the next,
in seconds: `sampleTs` is an input-sample counter, so `--sample-rate-hz`
is required to convert it. The secondary metric `single_char_words`
counts one-character E/T words (the sharpest signature of the leak: each
of the neighbour's dits read as its own `E`).

`--json` prints the same numbers as one machine-readable document.
Real copy is never counted: a word with any character other than E or T
(like `TEST` or `CQ`) is not a noise word and ends any run in progress,
and an isolated E/T-only word is a noise run of one word.
"""

import argparse
import json
import sys

DEFAULT_RUN_GAP_SECS = 10.0
NOISE_CHARS = {"E", "T"}


class ReportError(Exception):
    """The input is not a decode report the counter can read."""


def _is_noise_word(word):
    """True when every glyph in the word (a list of (ts, glyph)) is E or T."""
    return bool(word) and all(glyph in NOISE_CHARS for _, glyph in word)


def _track_events(report):
    """[(track_id, [(sample_ts, kind, value)...])] sorted by sample_ts.

    kind is 'char' (value: glyph string) or 'boundary'. Emission order is
    the tie-break (stable sort).
    """
    if not isinstance(report, dict):
        raise ReportError("the decode report must be a JSON object")
    events = report.get("events")
    if not isinstance(events, list):
        raise ReportError("the decode report has no 'events' array")
    per_track = {}
    for idx, e in enumerate(events):
        if not isinstance(e, dict):
            continue
        kind = e.get("event")
        track = e.get("trackId")
        if kind == "CharDecoded":
            per_track.setdefault(track, []).append(
                (e.get("sampleTs", 0), idx, "char", e.get("glyph", ""))
            )
        elif kind == "WordBoundary":
            per_track.setdefault(track, []).append(
                (e.get("sampleTs", 0), idx, "boundary", None)
            )
    out = []
    for track, evs in per_track.items():
        evs.sort(key=lambda x: (x[0], x[1]))
        out.append((track, [(ts, kind, val) for ts, _, kind, val in evs]))
    return sorted(out, key=lambda t: (t[0] is None, t[0]))


def _words(track_events):
    """Words on one track: lists of (sample_ts, glyph), split on boundaries."""
    words = []
    current = []
    for ts, kind, val in track_events:
        if kind == "boundary":
            if current:
                words.append(current)
                current = []
        else:
            current.append((ts, val))
    if current:
        words.append(current)
    return words


def track_stats(track_events, run_gap_secs, sample_rate_hz):
    """One track's counters: total chars, noise-run chars, runs, words.

    Returns a dict with keys chars, noise_run_chars, single_char_words,
    longest_run_s, longest_run_chars, runs (list of dicts with first_ts,
    last_ts, chars, text).
    """
    words = _words(track_events)
    chars = sum(len(w) for w in words)
    single = sum(1 for w in words if _is_noise_word(w) and len(w) == 1)
    noise_words = [(i, w) for i, w in enumerate(words) if _is_noise_word(w)]
    runs = []
    current = None
    prev_i = None
    for i, w in noise_words:
        if current is not None:
            gap_secs = (w[0][0] - current["last_ts"]) / sample_rate_hz
            if i != prev_i + 1 or gap_secs > run_gap_secs:
                runs.append(current)
                current = None
        if current is None:
            current = {
                "first_ts": w[0][0],
                "last_ts": w[-1][0],
                "chars": 0,
                "text": [],
            }
        current["chars"] += len(w)
        current["last_ts"] = w[-1][0]
        current["text"].append("".join(g for _, g in w))
        prev_i = i
    if current is not None:
        runs.append(current)
    for r in runs:
        r["span_s"] = (r["last_ts"] - r["first_ts"]) / sample_rate_hz
        r["text"] = " ".join(r["text"])
    longest = max(runs, key=lambda r: r["chars"]) if runs else None
    return {
        "chars": chars,
        "noise_run_chars": sum(r["chars"] for r in runs),
        "single_char_words": single,
        "longest_run_s": round(longest["span_s"], 2) if longest else 0.0,
        "longest_run_chars": longest["chars"] if longest else 0,
        "runs": runs,
    }


def analyze(report, run_gap_secs=DEFAULT_RUN_GAP_SECS, sample_rate_hz=None):
    """Per-track and total noise-run statistics for a decode report."""
    if sample_rate_hz is None or sample_rate_hz <= 0:
        raise ReportError("--sample-rate-hz is required (a positive Hz number)")
    tracks = []
    for track_id, evs in _track_events(report):
        freqs = [
            e.get("frequency")
            for e in report.get("events", [])
            if isinstance(e, dict)
            and e.get("event") == "TrackMeta"
            and e.get("trackId") == track_id
            and isinstance(e.get("frequency"), (int, float))
        ]
        stats = track_stats(evs, run_gap_secs, sample_rate_hz)
        stats["track"] = track_id
        stats["freq_hz"] = (
            round(sum(freqs) / len(freqs)) if freqs else None
        )
        tracks.append(stats)
    total = {
        "tracks": len(tracks),
        "chars": sum(t["chars"] for t in tracks),
        "noise_run_chars": sum(t["noise_run_chars"] for t in tracks),
        "single_char_words": sum(t["single_char_words"] for t in tracks),
    }
    return {"tracks": tracks, "total": total}


def _fmt_text(stats, limit=40):
    longest = max(stats["runs"], key=lambda r: r["chars"]) if stats["runs"] else None
    if longest is None:
        return ""
    text = longest["text"]
    return text if len(text) <= limit else text[: limit - 1] + "…"


def print_table(result, run_gap_secs, out=sys.stdout):
    """The human-readable per-cause table."""
    print(
        "track  freq_hz  chars  noise_run_chars  single_char_words  "
        "longest_run_s  run_chars_text",
        file=out,
    )
    for t in result["tracks"]:
        print(
            "{:<6} {:<8} {:<6} {:<16} {:<18} {:<14} {:<}".format(
                t["track"],
                t["freq_hz"] if t["freq_hz"] is not None else "-",
                t["chars"],
                t["noise_run_chars"],
                t["single_char_words"],
                t["longest_run_s"],
                '"{}"'.format(_fmt_text(t)),
            ),
            file=out,
        )
    tot = result["total"]
    print(
        "TOTAL noise-run characters: {} across {} tracks "
        "(single-char words: {}, run gap <= {} s)".format(
            tot["noise_run_chars"], tot["tracks"], tot["single_char_words"], run_gap_secs
        ),
        file=out,
    )


def main(argv=None):
    ap = argparse.ArgumentParser(
        description="Count noise-run characters per track in a manta decode report."
    )
    ap.add_argument("report", help="path to a `manta decode --json` report")
    ap.add_argument(
        "--sample-rate-hz",
        type=float,
        required=True,
        help="the report's input sample rate, to convert sampleTs to seconds",
    )
    ap.add_argument(
        "--run-gap-secs",
        type=float,
        default=DEFAULT_RUN_GAP_SECS,
        help="max gap between noise words in one run, seconds (default %(default)s)",
    )
    ap.add_argument("--json", action="store_true", help="machine-readable output")
    args = ap.parse_args(argv)

    try:
        with open(args.report, "r", encoding="utf-8") as f:
            report = json.load(f)
    except (OSError, json.JSONDecodeError) as e:
        print("noise-runs: cannot read {}: {}".format(args.report, e), file=sys.stderr)
        return 2
    try:
        result = analyze(report, args.run_gap_secs, args.sample_rate_hz)
    except ReportError as e:
        print("noise-runs: {}".format(e), file=sys.stderr)
        return 2
    if args.json:
        json.dump(result, sys.stdout, indent=2, sort_keys=True)
        print()
    else:
        print_table(result, args.run_gap_secs)
    return 0


if __name__ == "__main__":
    sys.exit(main())
