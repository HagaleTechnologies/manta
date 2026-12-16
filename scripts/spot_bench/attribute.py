# Miss attribution: for every station a reference skimmer spotted that manta
# did not, decide which phase lost it.
#
# Usage: python3 -I attribute.py DECODE.json OBS.jsonl TRUTH.csv \
#            --capture-start 2025-11-29T00:00:00Z --fs 192000 [--spotter K5TR] [--examples 6]
#
# Phases, first failure wins:
#   no_track        no manta track within --freq-tol-hz while the station was active
#   not_decoded     a track, but nothing within 2 edits of the call in its text
#   garbled         the call appears only with 1-2 character errors
#   segmentation    the call appears only with spaces removed (fused or split)
#   <decision>      the call decoded as a word: the observation record's verdict
#                   (withheld:<reason>, notCandidate:<role>, or spotted_unmatched)
import argparse, bisect, collections, csv, datetime as dt, json

ap = argparse.ArgumentParser()
ap.add_argument("decode"); ap.add_argument("obs"); ap.add_argument("truth")
ap.add_argument("--capture-start", required=True)
ap.add_argument("--fs", type=float, required=True)
ap.add_argument("--spotter", default="")
ap.add_argument("--freq-tol-hz", type=float, default=150.0)
ap.add_argument("--before-s", type=float, default=120.0)
ap.add_argument("--after-s", type=float, default=15.0)
ap.add_argument("--examples", type=int, default=6)
ap.add_argument("--dump", default="")
a = ap.parse_args()

t0 = dt.datetime.fromisoformat(a.capture_start.replace("Z", "+00:00"))
FS = a.fs

# --- truth: one target per (call, 100 Hz bin) ---
targets = collections.defaultdict(list)
for row in csv.DictReader(open(a.truth)):
    if a.spotter and row["callsign"].upper() != a.spotter.upper():
        continue
    if row.get("tx_mode", "CW") != "CW":
        continue
    t = (dt.datetime.fromisoformat(row["date"]).replace(tzinfo=dt.timezone.utc) - t0).total_seconds()
    f = float(row["freq"]) * 1000
    targets[(row["dx"].upper(), round(f / 100))].append((t, f))

# --- manta: tracks, their text with timestamps, spots ---
d = json.load(open(a.decode))
spots = d.get("spots") or []
tracks = {}
def track(tid):
    return tracks.setdefault(tid, {"freq": None, "start": None, "end": None, "snr": None, "chars": []})
for e in d["events"]:
    tid = e.get("trackId")
    if tid is None:
        continue
    tr = track(tid)
    ts = e.get("sampleTs")
    if ts is not None:
        s = ts / FS
        tr["start"] = s if tr["start"] is None else min(tr["start"], s)
        tr["end"] = s if tr["end"] is None else max(tr["end"], s)
    kind = e["event"]
    if kind in ("TrackPromoted", "TrackMeta") and e.get("frequency"):
        tr["freq"] = e["frequency"]
        if kind == "TrackMeta":
            tr["snr"] = e.get("snr")
    elif kind == "CharDecoded":
        g = e.get("glyph")
        if isinstance(g, str) and len(g) == 1:
            tr["chars"].append((ts / FS, g.upper()))
    elif kind == "WordBoundary":
        tr["chars"].append((ts / FS, " "))
by_freq = sorted((tr["freq"], tid) for tid, tr in tracks.items() if tr["freq"])
freqs = [f for f, _ in by_freq]

obs_by_call = collections.defaultdict(list)
for l in open(a.obs):
    o = json.loads(l)
    if o.get("kind") == "observation":
        obs_by_call[o["call"].upper()].append(o)


def lev(x, y):
    prev = list(range(len(y) + 1))
    for i, cx in enumerate(x, 1):
        cur = [i]
        for j, cy in enumerate(y, 1):
            cur.append(min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (cx != cy)))
        prev = cur
    return prev[-1]


def best_substring(call, text):
    """Smallest edit distance from `call` to any substring of `text` of length len(call)-1..+1."""
    best = 99
    n = len(call)
    for L in (n - 1, n, n + 1):
        for i in range(0, max(0, len(text) - L) + 1):
            best = min(best, lev(call, text[i:i + L]))
            if best == 0:
                return 0
    return best


def spotted(call, f):
    return any(s["dxCall"].upper() == call and abs(s["frequency"] - f) <= 600 for s in spots)


results = collections.Counter()
examples = collections.defaultdict(list)
dump = []
for (call, _), hits in sorted(targets.items()):
    ts = [t for t, _ in hits]
    f = sum(x for _, x in hits) / len(hits)
    if spotted(call, f):
        results["SPOTTED"] += 1
        continue
    lo, hi = min(ts) - a.before_s, max(ts) + a.after_s
    i, j = bisect.bisect_left(freqs, f - a.freq_tol_hz), bisect.bisect_right(freqs, f + a.freq_tol_hz)
    near = [tid for _, tid in by_freq[i:j]
            if tracks[tid]["start"] is not None and tracks[tid]["start"] <= hi and tracks[tid]["end"] >= lo]
    info = {"call": call, "freq": round(f), "t": round(min(ts)), "tracks": len(near)}
    if not near:
        cat = "no_track"
    else:
        texts = []
        for tid in near:
            texts.append("".join(c for s, c in tracks[tid]["chars"] if lo <= s <= hi))
        joined = " | ".join(texts)
        words = set(joined.split())
        nospace = joined.replace(" ", "")
        info["text"] = " ".join(joined.split())[:160]
        info["snr"] = max((tracks[t]["snr"] or -99) for t in near)
        if call in words:
            os_ = [o for o in obs_by_call.get(call, []) if abs(o["frequency"] - f) <= a.freq_tol_hz + 500]
            if any(o["decision"] == "spotted" for o in os_):
                cat = "spotted_unmatched"
            elif not os_:
                cat = "decoded_no_record"
            else:
                # the furthest stage any occurrence reached
                rank = {"withheld": 2, "notCandidate": 1}
                o = max(os_, key=lambda o: (rank.get(o["decision"], 0), o.get("reps") or 0))
                cat = f'{o["decision"]}:{o["reason"] or o["role"]}'
                info["reps"] = f'{o.get("reps")}/{o.get("requiredReps")}'
        elif call in nospace:
            cat = "segmentation"
        else:
            dist = best_substring(call, nospace)
            info["dist"] = dist
            cat = "garbled" if dist <= 2 else "not_decoded"
    results[cat] += 1
    if len(examples[cat]) < a.examples:
        examples[cat].append(info)
    dump.append(dict(info, cat=cat))

total = sum(results.values())
print(f"targets: {total} (call x 100 Hz) from {'spotter ' + a.spotter if a.spotter else 'all spotters'}")
for cat, n in results.most_common():
    print(f"  {cat:28s} {n:5d}  {100 * n / total:5.1f}%")
for cat, ex in examples.items():
    print(f"\n== {cat}")
    for e in ex:
        print("  ", json.dumps(e)[:300])
if a.dump:
    with open(a.dump, "w") as fh:
        for r in dump:
            fh.write(json.dumps(r) + "\n")
