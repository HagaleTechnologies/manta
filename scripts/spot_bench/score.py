# Per-phase score of a manta decode against synth.py truth.
# Usage: python3 -I score.py TRUTH.jsonl LISTEN_STDERR OBSERVATIONS.jsonl [--by-fist]
# Phase 2: character error rate, spaces ignored.  Phase 3: word-boundary
# precision/recall on aligned characters.  Phase 5: spot recall/precision.
import collections, difflib, json, os, re, sys

truth_path, listen_err, obs_path = sys.argv[1:4]
by_fist = "--by-fist" in sys.argv
per_slot = "--per-slot" in sys.argv

truth = [json.loads(l) for l in open(truth_path)]
slots = collections.OrderedDict()
for r in truth:
    key = round(r["freq_hz"])
    slots.setdefault(key, []).append(r)

# (label_hz, text) in the order listen printed them.  A track's label is its
# latest estimate rounded to 0.1 kHz, so it can flip between lines; grouping by
# label would reorder a slot's text (MAN-615).
decoded = []
for line in open(listen_err):
    m = re.match(r"\[track \d+ ([\d.]+) kHz \d+ WPM\] (.*)", line)
    if m:
        decoded.append((float(m.group(1)) * 1000, m.group(2)))


def lev(a, b):
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        cur = [i]
        for j, cb in enumerate(b, 1):
            cur.append(min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (ca != cb)))
        prev = cur
    return prev[-1]


def strip(text):
    """Characters without spaces, and the set of indices after which a word ends."""
    chars, bounds = [], set()
    for w in text.split():
        chars.extend(w)
        bounds.add(len(chars) - 1)
    return "".join(chars), bounds


rows = []
for f, recs in slots.items():
    t_text = " ".join(r["text"] for r in recs)
    d_text = " ".join(t for df, t in decoded if abs(df - f) <= 60)
    tc, tb = strip(t_text)
    dc, db = strip(d_text)
    cer = lev(tc, dc) / max(1, len(tc))
    sm = difflib.SequenceMatcher(None, tc, dc, autojunk=False)
    pairs = [(a + k, b + k) for a, b, n in sm.get_matching_blocks() for k in range(n)]
    t_in = [i for i, _ in pairs]; d_of = dict(pairs); t_of = {j: i for i, j in pairs}
    tb_al = {i for i in tb if i in d_of}
    db_al = {j for j in db if j in t_of}
    hit = sum(1 for i in tb_al if d_of[i] in db)
    bp = hit / max(1, len(db_al)); br = hit / max(1, len(tb_al))
    rows.append(dict(freq=f, fist="/".join(sorted({r["fist"] for r in recs})), snr=recs[0]["snr_db"],
                     cer=cer, bp=bp, br=br, n=len(tc)))

spotted = set()
for l in open(obs_path):
    o = json.loads(l)
    if o.get("kind") == "observation" and o["decision"] == "spotted":
        spotted.add(o["call"])
senders = {r["sender"] for r in truth}
# Interferers (synth.py --qrm) are real stations: spotting one is not false,
# but they stay out of the recall denominator.
qrm_path = truth_path[: -len(".truth.jsonl")] + ".qrm.jsonl" if truth_path.endswith(".truth.jsonl") else None
qrm_senders = set()
if qrm_path and os.path.exists(qrm_path):
    qrm_senders = {json.loads(l)["sender"] for l in open(qrm_path) if l.strip()}
false_spots = spotted - senders - qrm_senders

def agg(rs):
    n = sum(r["n"] for r in rs) or 1
    return (sum(r["cer"] * r["n"] for r in rs) / n, sum(r["bp"] * r["n"] for r in rs) / n,
            sum(r["br"] * r["n"] for r in rs) / n)

cer, bp, br = agg(rows)
print("CER %.3f | word-boundary precision %.3f recall %.3f | spots: recall %d/%d = %.2f, false %d %s" % (
    cer, bp, br, len(spotted & senders), len(senders), len(spotted & senders) / len(senders),
    len(false_spots), sorted(false_spots)))
print("missed:", sorted(senders - spotted))
if by_fist:
    groups = collections.defaultdict(list)
    for r in rows:
        for fi in r["fist"].split("/"):
            groups[fi].append(r)
    for fi, rs in sorted(groups.items()):
        c, p, q = agg(rs)
        print("  %-6s CER %.3f  boundary P %.3f R %.3f  (%d slots)" % (fi, c, p, q, len(rs)))

if per_slot:
    for r in rows:
        print("  slot %.0f  CER %.3f  boundary P %.3f R %.3f" % (r["freq"], r["cer"], r["bp"], r["br"]))
