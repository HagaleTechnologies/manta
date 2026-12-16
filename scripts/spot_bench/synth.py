# Synthetic hand-keyed 40 m scene for manta's per-phase bench (MAN-607/608).
# Writes OUT.cf32 + OUT.cf32.meta.jsonl (manta-iq.v1) and OUT.truth.jsonl.
# Usage: python3 -I synth.py OUT [--seed N] [--minutes M]
import argparse, json, math
import numpy as np

FS = 96000
CENTER = 7_030_000.0

MORSE = {
    "A": ".-", "B": "-...", "C": "-.-.", "D": "-..", "E": ".", "F": "..-.", "G": "--.",
    "H": "....", "I": "..", "J": ".---", "K": "-.-", "L": ".-..", "M": "--", "N": "-.",
    "O": "---", "P": ".--.", "Q": "--.-", "R": ".-.", "S": "...", "T": "-", "U": "..-",
    "V": "...-", "W": ".--", "X": "-..-", "Y": "-.--", "Z": "--..",
    "0": "-----", "1": ".----", "2": "..---", "3": "...--", "4": "....-", "5": ".....",
    "6": "-....", "7": "--...", "8": "---..", "9": "----.",
    "=": "-...-", "?": "..--..", "/": "-..-.", ",": "--..--", ".": ".-.-.-",
}

# Timing in dits: (mean, relative sigma). Measured on the 2026-12-16 recording
# with manta's own timing estimator, except "keyer".
FISTS = {
    "keyer": dict(dot=(1.0, .02), dash=(3.0, .02), egap=(1.0, .02), cgap=(3.0, .03), wgap=(7.0, .03)),
    "k4ewg": dict(dot=(1.12, .05), dash=(3.18, .03), egap=(0.86, .07), cgap=(3.19, .12), wgap=(7.16, .29)),
    "bug":   dict(dot=(1.05, .06), dash=(2.81, .21), egap=(1.00, .11), cgap=(3.12, .11), wgap=(6.13, .38)),
    "heavy": dict(dot=(1.27, .05), dash=(3.18, .03), egap=(0.74, .05), cgap=(3.95, .26), wgap=(8.61, .24)),
}

NAMES = ["BILL", "JIM", "DAVE", "BOB", "TOM", "MIKE", "JOHN", "STEVE", "AL", "ED"]
QTHS = ["SHELL KNOB MO", "FOLSOM CA", "TULSA OK", "DAYTON OH", "AUSTIN TX", "BANGOR ME", "BOISE ID"]
RIGS = ["HEATHKIT HW101", "K3 AT 100W", "IC7300", "FT DX10", "KX2 5W"]


def load_scp(path):
    try:
        return [l.strip() for l in open(path, errors="ignore") if l.strip() and not l.startswith("#")]
    except OSError:
        return []


def random_us_call(rng):
    pfx = rng.choice(["K", "W", "N", "KA", "KB", "KC", "KD", "KE", "KF", "WA", "WB", "WD", "AA", "AE"])
    suf = "".join(rng.choice(list("ABCDEFGHIJKLMNOPQRSTUVWXYZ"), size=int(rng.choice([2, 3]))))
    return f"{pfx}{rng.integers(0, 10)}{suf}"


def qso_texts(rng, a, b, name, qth, rig):
    rst = rng.choice(["579", "589", "599", "559", "449"])
    return [
        (a, f"CQ CQ CQ DE {a} {a} K"),
        (b, f"{a} DE {b} {b} K"),
        (a, f"{b} DE {a} R TNX FER CALL = UR RST {rst} {rst} = NAME {name} {name} = QTH {qth} = HW? {b} DE {a} K"),
        (b, f"R R {a} DE {b} = GM {name} TNX RPT = RIG HR IS {rig} = 73 {a} DE {b} K"),
        (a, f"{b} DE {a} FB TNX QSO 73 ES GL {b} DE {a} SK"),
    ]


def segments(text, wpm, fist, rng):
    """On/off segments in seconds for `text`, word gaps from the fist, plus truth gaps."""
    dit = 1.2 / wpm
    f = FISTS[fist]
    draw = lambda k: max(0.3, f[k][0] * (1 + f[k][1] * float(np.clip(rng.standard_normal(), -3, 3)))) * dit
    segs, gaps = [], []
    words = text.split()
    for wi, w in enumerate(words):
        for ci, ch in enumerate(w):
            code = MORSE[ch]
            for ei, e in enumerate(code):
                segs.append((True, draw("dot" if e == "." else "dash")))
                if ei < len(code) - 1:
                    segs.append((False, draw("egap")))
            if ci < len(w) - 1:
                d = draw("cgap"); segs.append((False, d)); gaps.append(("c", d / dit))
        if wi < len(words) - 1:
            d = draw("wgap"); segs.append((False, d)); gaps.append(("w", d / dit))
    return segs, gaps


def envelope(segs, rise=0.005):
    n = int(sum(d for _, d in segs) * FS) + 1
    env = np.zeros(n, np.float32)
    t = 0.0
    edge = int(rise * FS)
    ramp = 0.5 - 0.5 * np.cos(np.linspace(0, math.pi, edge, dtype=np.float32)) if edge else None
    for on, d in segs:
        a, b = int(t * FS), int((t + d) * FS)
        if on and b > a:
            env[a:b] = 1.0
            if edge and b - a > 2 * edge:
                env[a:a + edge] *= ramp
                env[b - edge:b] *= ramp[::-1]
        t += d
    return env


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("out")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--minutes", type=float, default=8.0)
    ap.add_argument("--scp", default="")
    ap.add_argument("--center", type=float, default=7_030_000.0)
    ap.add_argument("--wpm", type=float, default=0.0, help="fixed speed for every station")
    ap.add_argument("--snrs", default="", help="comma-separated SNR per --offsets entry")
    ap.add_argument("--qrm", type=int, default=0, help="interfering CQers per station slot")
    ap.add_argument("--qrm-min-hz", type=float, default=120.0)
    ap.add_argument("--qrm-max-hz", type=float, default=400.0)
    ap.add_argument("--snr", type=float, default=None, help="fixed SNR (dB in 2500 Hz) for every station")
    ap.add_argument("--offsets", default="", help="comma-separated Hz offsets: lone CQers only, fixed 20 dB")
    ap.add_argument("--fists", default=",".join(FISTS), help="comma-separated fist profiles to draw from")
    args = ap.parse_args()
    global CENTER
    CENTER = args.center
    rng = np.random.default_rng(args.seed)
    scp = load_scp(args.scp)
    total = int(args.minutes * 60 * FS)
    iq = np.zeros(total, np.complex64)
    truth = []
    # 6 QSO pairs and 4 lone CQers across the window; half the calls from SCP.
    def pick_call():
        if scp and rng.random() < 0.5:
            c = str(rng.choice(scp))
            if c.isalnum():
                return c
        return random_us_call(rng)
    fixed = [float(o) for o in args.offsets.split(",") if o]
    # manta's default digital-window filter (MAN-311) blocks CW starts in these
    # 40 m ranges; random slots avoid them so the bench measures CW decoding.
    blocked = [(7_038_600, 7_041_600), (7_047_500, 7_050_500), (7_074_000, 7_077_000), (7_078_000, 7_081_000)]
    def free(off):
        f = CENTER + off
        return all(not (lo - 300 <= f <= hi + 300) for lo, hi in blocked)
    if fixed:
        slots = np.array(fixed)
    else:
        cand = [o for o in rng.permutation(np.arange(-42000, 42000, 2600)) if free(o)]
        slots = np.array(cand[:10]) + rng.uniform(-300, 300, 10)
    fist_names = args.fists.split(",")
    for i, off in enumerate(slots):
        snr_list = [float(x) for x in args.snrs.split(",") if x]
        snr = snr_list[i] if snr_list else (args.snr if args.snr is not None else (20.0 if fixed else float(rng.uniform(8, 30))))
        a, b = pick_call(), pick_call()
        fa, fb = rng.choice(fist_names), rng.choice(fist_names)
        wa, wb = (args.wpm, args.wpm) if args.wpm else (float(rng.uniform(14, 28)), float(rng.uniform(14, 28)))
        lone = bool(fixed) or i >= 6
        script = ([(a, f"CQ CQ CQ DE {a} {a} K")] * 12) if lone else qso_texts(
            rng, a, b, str(rng.choice(NAMES)), str(rng.choice(QTHS)), str(rng.choice(RIGS))) * 3
        t = float(rng.uniform(0, 20))
        # 2500 Hz noise bandwidth at FS: per-sample noise power = FS/2500 * signal power at snr
        amp = math.sqrt(10 ** (snr / 10) * 2500 / FS)
        df = float(rng.normal(0, 0.3))  # slight per-station drift-free offset
        for sender, text in script:
            fist = fa if sender == a else fb
            wpm = wa if sender == a else wb
            segs, gaps = segments(text, wpm, fist, rng)
            env = envelope(segs)
            s0 = int(t * FS)
            if s0 + len(env) >= total:
                break
            n = np.arange(len(env))
            phase = float(rng.uniform(0, 2 * math.pi))
            iq[s0:s0 + len(env)] += (amp * env * np.exp(1j * (2 * math.pi * (off + df) * n / FS + phase))).astype(np.complex64)
            truth.append(dict(start_s=t, end_s=t + len(env) / FS, freq_hz=CENTER + off, snr_db=snr,
                              sender=sender, fist=fist, wpm=wpm, text=text,
                              gaps=[[k, round(v, 3)] for k, v in gaps]))
            t += len(env) / FS + float(rng.uniform(1.5, 4.0))
    # QRM: lone CQers near each slot, not in the truth file (scored stations
    # stay the slot stations); they share the band but carry their own calls.
    qrm_truth = []
    for off in slots:
        for _ in range(args.qrm):
            side = rng.choice([-1, 1])
            qoff = off + side * float(rng.uniform(args.qrm_min_hz, args.qrm_max_hz))
            qsnr = float(rng.uniform(8, 30)) + float(rng.uniform(-6, 6))
            qamp = math.sqrt(10 ** (qsnr / 10) * 2500 / FS)
            qcall = random_us_call(rng)
            qwpm = float(rng.uniform(18, 34))
            t = float(rng.uniform(0, 10))
            while True:
                segs, _ = segments(f"CQ TEST {qcall} {qcall} TEST", qwpm, str(rng.choice(fist_names)), rng)
                env = envelope(segs)
                s0 = int(t * FS)
                if s0 + len(env) >= total:
                    break
                n = np.arange(len(env))
                iq[s0:s0 + len(env)] += (qamp * env * np.exp(1j * (2 * math.pi * qoff * n / FS + float(rng.uniform(0, 6.3))))).astype(np.complex64)
                qrm_truth.append(dict(start_s=t, freq_hz=CENTER + qoff, sender=qcall))
                t += len(env) / FS + float(rng.uniform(1.0, 6.0))
    noise = (rng.standard_normal(total) + 1j * rng.standard_normal(total)).astype(np.complex64) * np.float32(math.sqrt(0.5))
    iq += noise
    iq *= np.float32(0.01)
    iq.tofile(args.out + ".cf32")
    hdr = {"type": "header", "schema": "manta-iq.v1", "sample_format": "cf32_le", "sample_rate_hz": float(FS),
           "center_freq_hz": CENTER, "start_unix_seconds": 1797400000, "start_nanoseconds": 0,
           "rf_passband_hz": [-48000.0, 48000.0], "trusted_band_hz": None, "analytic_guard_hz": 0.0}
    with open(args.out + ".cf32.meta.jsonl", "w") as m:
        m.write(json.dumps(hdr) + "\n")
        m.write(json.dumps({"type": "end", "sample_count": total, "reason": "stopped"}) + "\n")
    with open(args.out + ".qrm.jsonl", "w") as f:
        for r in qrm_truth:
            f.write(json.dumps(r) + "\n")
    with open(args.out + ".truth.jsonl", "w") as f:
        for r in sorted(truth, key=lambda r: r["start_s"]):
            f.write(json.dumps(r) + "\n")
    print(f"wrote {args.out}.cf32 ({args.minutes} min), {len(truth)} transmissions, "
          f"{len({r['sender'] for r in truth})} stations")


if __name__ == "__main__":
    main()
