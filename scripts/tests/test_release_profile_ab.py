"""MAN-528: scripts/release-profile-ab.py -- the release-profile variant matrix, the commands it
runs, its timing arithmetic, the float-WAV reader and the decision rule `choose()` (decision D4
of docs/DECISIONS/2026-11-10-man528-release-profile.md), including the research run's
single-thread numbers as a fixture that must pick fat_cu1.

stdlib unittest only; nothing here builds or runs cargo.
Run: python3 -m unittest scripts.tests.test_release_profile_ab -v
"""
import contextlib
import importlib.util
import io
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
SCRIPT = os.path.join(ROOT, "scripts", "release-profile-ab.py")


def load(name="release_profile_ab", path=SCRIPT):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


ab = load()

REF = "00ef6b13fd582a48" + "0" * 48
OTHER = "ffffffffffffffff" + "0" * 48


def record(name, size, build_cpu, cpu_min, cpu_median, reps=7, digest=REF, mode="1"):
    """A result record whose runs have exactly the given best-of-N and median CPU."""
    lto, cgu, panic = ab.VARIANTS.get(name, ("false", "16", "unwind"))
    cpu = [cpu_min] + [cpu_median] * (reps - 1)
    return {
        "lto": lto, "codegen_units": cgu, "panic": panic,
        "size_bytes": size, "gzip_bytes": size // 3,
        "build_wall_s": build_cpu / 2, "build_cpu_s": build_cpu,
        "runs": {mode: [{"cpu_s": c, "wall_s": c, "sha256": digest} for c in cpu]},
    }


# Research run at de39a71 (AMD Ryzen 9 5950X, RAYON_NUM_THREADS=1 taskset -c 9): size, clean-build
# CPU seconds, single-thread CPU min and median.
RESEARCH = {
    "base": (25_486_488, 307.2, 14.27, 14.72),
    "thin": (25_678_744, 335.0, 14.68, 15.13),
    "fat": (18_092_160, 304.3, 13.93, 14.59),
    "cu1": (20_543_496, 306.0, 14.20, 15.80),
    "thin_cu1": (20_700_592, 326.2, 14.08, 15.18),
    "fat_cu1": (17_229_944, 379.2, 14.28, 14.92),
    "fat_cu1_abort": (14_866_624, 311.4, 14.46, 14.96),
    "abort": (21_585_336, 296.2, 14.05, 14.75),
}


def research_results():
    return {n: record(n, *v) for n, v in RESEARCH.items()}


class VariantTests(unittest.TestCase):
    def test_matrix_is_the_ticket_matrix(self):
        self.assertEqual(
            list(ab.VARIANTS),
            ["base", "thin", "fat", "cu1", "thin_cu1", "fat_cu1", "abort", "fat_cu1_abort"],
        )
        self.assertEqual(ab.VARIANTS["fat_cu1"], ("fat", "1", "unwind"))
        self.assertEqual(ab.VARIANTS["thin"], ("thin", "16", "unwind"))
        self.assertEqual(ab.VARIANTS["abort"], ("false", "16", "abort"))

    def test_base_resets_every_key_to_cargo_defaults(self):
        env = ab.variant_env("base", {"CARGO_PROFILE_RELEASE_LTO": "fat",
                                      "CARGO_PROFILE_RELEASE_CODEGEN_UNITS": "1",
                                      "PATH": "/bin"})
        self.assertEqual(env["CARGO_PROFILE_RELEASE_LTO"], "false")
        self.assertEqual(env["CARGO_PROFILE_RELEASE_CODEGEN_UNITS"], "16")
        self.assertEqual(env["CARGO_PROFILE_RELEASE_PANIC"], "unwind")
        self.assertEqual(env["PATH"], "/bin")

    def test_variant_env_does_not_mutate_its_input(self):
        given = {"CARGO_PROFILE_RELEASE_LTO": "fat"}
        ab.variant_env("base", given)
        self.assertEqual(given, {"CARGO_PROFILE_RELEASE_LTO": "fat"})

    def test_fat_cu1_abort_env(self):
        env = ab.variant_env("fat_cu1_abort", {})
        self.assertEqual(
            [env[k] for k in ab.ENV_KEYS], ["fat", "1", "abort"],
        )

    def test_unknown_variant_raises(self):
        with self.assertRaises(ValueError):
            ab.variant_env("lto_max", {})

    def test_build_command_is_the_shipped_build(self):
        self.assertEqual(ab.build_command(),
                         ["cargo", "build", "--release", "--locked", "-p", "manta-cli"])

    def test_scene_command_runs_the_harness_writer(self):
        self.assertEqual(
            ab.scene_command(),
            ["cargo", "test", "--release", "--locked", "-p", "manta-engine", "--test",
             "cpu_budget", "write_cpu_budget_scene", "--", "--ignored", "--exact", "--nocapture"],
        )

    def test_scene_writer_exists_in_the_harness(self):
        with open(os.path.join(ROOT, "crates", "manta-engine", "tests", "cpu_budget.rs")) as f:
            text = f.read()
        self.assertIn("fn write_cpu_budget_scene()", text)
        self.assertIn("MANTA_CPU_BUDGET_SCENE_DIR", text)
        self.assertIn(f'"{ab.SCENE_NAME}"', text)

    def test_single_thread_decode_is_pinned_and_multi_thread_is_not(self):
        self.assertEqual(ab.decode_command("m", "s.wav", "1", 3),
                         ["taskset", "-c", "3", "m", "decode", "s.wav", "--json"])
        self.assertEqual(ab.decode_command("m", "s.wav", "all", 3),
                         ["m", "decode", "s.wav", "--json"])
        self.assertEqual(ab.decode_env("1", {})["RAYON_NUM_THREADS"], "1")
        self.assertNotIn("RAYON_NUM_THREADS", ab.decode_env("all", {"RAYON_NUM_THREADS": "1"}))


def float_wav(frames, rate, channels=2):
    """A 32-bit float WAV (format tag 3), which Python's wave module refuses."""
    block = 4 * channels
    data = struct.pack(f"<{frames * channels}f", *([0.25] * frames * channels))
    fmt = struct.pack("<HHIIHH", 3, channels, rate, rate * block, block, 32)
    body = (b"WAVE" + b"fmt " + struct.pack("<I", len(fmt)) + fmt
            + b"LIST" + struct.pack("<I", 3) + b"abc\x00"  # odd-sized chunk, padded
            + b"data" + struct.pack("<I", len(data)) + data)
    return b"RIFF" + struct.pack("<I", len(body)) + body


class MathTests(unittest.TestCase):
    def test_hop_rate_is_the_decoder_hop_rate(self):
        with open(os.path.join(ROOT, "crates", "manta-decode", "src", "lib.rs")) as f:
            self.assertIn("pub const FO_HZ: f64 = 375.0;", f.read())
        self.assertEqual(ab.HOP_RATE_HZ, 375.0)

    def test_per_hop_us_matches_research(self):
        self.assertAlmostEqual(ab.per_hop_us(14.72, 60.0), 654.2, delta=0.1)

    def test_summarize_min_median_spread(self):
        s = ab.summarize([16.90, 18.29, 17.79, 17.5, 18.0])
        self.assertEqual(s["n"], 5)
        self.assertEqual(s["min"], 16.90)
        self.assertEqual(s["max"], 18.29)
        self.assertAlmostEqual(s["median"], 17.79)
        self.assertAlmostEqual(s["spread"], (18.29 - 16.90) / 16.90)
        with self.assertRaises(ValueError):
            ab.summarize([])

    def test_wav_duration_reads_a_float_wav_header(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "s.wav")
            with open(path, "wb") as f:
                f.write(float_wav(4800, 1600))
            info = ab.wav_info(path)
            self.assertEqual((info["format_tag"], info["channels"], info["bits"]), (3, 2, 32))
            self.assertEqual(info["rate"], 1600)
            self.assertEqual(info["frames"], 4800)
            self.assertAlmostEqual(ab.wav_duration_s(path), 3.0)

    def test_cpu_model_reads_x86_and_pi4_cpuinfo(self):
        x86 = "processor\t: 0\nmodel name\t: AMD Ryzen 9 5950X 16-Core Processor\n"
        self.assertEqual(ab.cpu_model_from_cpuinfo(x86), "AMD Ryzen 9 5950X 16-Core Processor")
        pi4 = ("processor\t: 0\nBogoMIPS\t: 108.00\nCPU part\t: 0xd08\n\n"
               "Hardware\t: BCM2835\nModel\t\t: Raspberry Pi 4 Model B Rev 1.4\n")
        self.assertEqual(ab.cpu_model_from_cpuinfo(pi4),
                         "Raspberry Pi 4 Model B Rev 1.4, Cortex-A72")
        self.assertEqual(ab.cpu_model_from_cpuinfo(""), "")

    def test_wav_reader_refuses_a_non_wav(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "x.wav")
            with open(path, "wb") as f:
                f.write(b"not a wav at all")
            with self.assertRaises(ValueError):
                ab.wav_info(path)


class ChooseTests(unittest.TestCase):
    def test_research_single_thread_numbers_pick_fat_cu1(self):
        winner, reason, ineligible = ab.choose(research_results())
        self.assertEqual(winner, "fat_cu1")
        self.assertIn("no speed winner", reason)
        self.assertIn("3.1%", reason)  # (14.72 - 14.27) / 14.72
        self.assertEqual(sorted(n for n, _ in ineligible), ["abort", "fat_cu1_abort"])

    def test_clear_speed_winner_is_chosen(self):
        results = {
            "base": record("base", 100, 300, 10.0, 10.2),
            "thin": record("thin", 101, 320, 9.0, 9.18),
            "fat_cu1": record("fat_cu1", 70, 380, 10.0, 10.1),
        }
        winner, reason, _ = ab.choose(results)
        self.assertEqual(winner, "thin")
        self.assertIn("speed", reason)
        self.assertNotIn("no speed winner", reason)

    def test_speed_needs_both_median_and_best_of_n(self):
        results = {
            "base": record("base", 100, 300, 10.0, 10.2),
            # median 3.9% faster, best-of-N only 2.5%: not a speed win, so size decides
            "thin": record("thin", 101, 300, 9.75, 9.8),
            # best-of-N 10% faster, median no better: not a speed win either
            "cu1": record("cu1", 102, 300, 9.0, 10.2),
            "fat": record("fat", 80, 300, 10.0, 10.3),
        }
        self.assertEqual(ab.choose(results)[0], "fat")

    def test_noisy_base_widens_the_margin(self):
        results = {
            "base": record("base", 100, 300, 9.0, 10.0),  # margin 10%
            "thin": record("thin", 101, 300, 8.5, 9.2),   # 8% faster: inside the margin
            "fat": record("fat", 90, 300, 9.0, 10.0),
        }
        winner, reason, _ = ab.choose(results)
        self.assertEqual(winner, "fat")
        self.assertIn("10.0%", reason)

    def test_abort_is_never_chosen_even_if_fastest_and_smallest(self):
        results = {
            "base": record("base", 100, 300, 10.0, 10.2),
            "abort": record("abort", 50, 280, 5.0, 5.1),
            "fat_cu1_abort": record("fat_cu1_abort", 40, 280, 5.0, 5.0),
        }
        winner, _, ineligible = ab.choose(results)
        self.assertEqual(winner, "base")
        self.assertEqual(dict(ineligible)["abort"], 'panic = "abort", decision D2')
        self.assertIn("fat_cu1_abort", dict(ineligible))

    def test_output_mismatch_is_excluded(self):
        results = {
            "base": record("base", 100, 300, 10.0, 10.2),
            "fat": record("fat", 60, 300, 8.0, 8.1),
            "cu1": record("cu1", 90, 300, 10.0, 10.2),
        }
        results["fat"]["runs"]["1"][3]["sha256"] = OTHER  # one run out of seven differs
        winner, _, ineligible = ab.choose(results)
        self.assertEqual(winner, "cu1")
        self.assertEqual(dict(ineligible)["fat"], "decode output differs from base")

    def test_nondeterministic_base_raises(self):
        results = {"base": record("base", 100, 300, 10.0, 10.2)}
        results["base"]["runs"]["1"][0]["sha256"] = OTHER
        with self.assertRaises(ValueError):
            ab.choose(results)

    def test_build_cpu_cap_excludes_an_expensive_smallest_variant(self):
        results = {
            "base": record("base", 100, 300, 10.0, 10.2),
            "fat_cu1": record("fat_cu1", 50, 451, 10.0, 10.2),  # +50.3% build CPU
            "fat": record("fat", 70, 450, 10.0, 10.2),          # exactly +50%: allowed
        }
        self.assertEqual(ab.choose(results)[0], "fat")

    def test_ties_break_by_variant_order(self):
        results = {
            "base": record("base", 100, 300, 10.0, 10.2),
            "fat_cu1": record("fat_cu1", 70, 300, 10.0, 10.2),
            "fat": record("fat", 70, 300, 10.0, 10.2),
        }
        self.assertEqual(ab.choose(results)[0], "fat")
        fast = {
            "base": record("base", 100, 300, 10.0, 10.2),
            "cu1": record("cu1", 90, 300, 8.0, 8.0),
            "thin": record("thin", 90, 300, 8.0, 8.0),
        }
        self.assertEqual(ab.choose(fast)[0], "thin")

    def test_missing_base_raises(self):
        with self.assertRaises(ValueError):
            ab.choose({"fat": record("fat", 70, 300, 10.0, 10.2)})

    def test_zero_base_cpu_raises(self):
        results = {"base": record("base", 100, 300, 0.0, 0.0),
                   "fat": record("fat", 70, 300, 0.0, 0.0)}
        with self.assertRaises(ValueError):
            ab.choose(results)

    def test_rule_reads_the_requested_mode(self):
        results = {
            "base": record("base", 100, 300, 10.0, 10.2, mode="all"),
            "fat": record("fat", 70, 300, 10.0, 10.2, mode="all"),
        }
        self.assertEqual(ab.choose(results, "all")[0], "fat")
        with self.assertRaises(ValueError):
            ab.choose(results, "1")


class CliTests(unittest.TestCase):
    def test_dry_run_prints_commands_and_runs_nothing(self):
        boom = mock.Mock(side_effect=AssertionError("dry run started a process"))
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(subprocess, "Popen", boom), \
                mock.patch.object(subprocess, "run", boom), \
                mock.patch.object(os, "wait4", boom, create=True):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = ab.main(["--out", os.path.join(tmp, "ab"), "--dry-run"])
            self.assertEqual(code, 0)
            self.assertFalse(os.path.exists(os.path.join(tmp, "ab")))
        text = out.getvalue()
        builds = [l for l in text.splitlines()
                  if l.endswith("cargo build --release --locked -p manta-cli")]
        self.assertEqual(len(builds), 8)
        self.assertEqual(text.count("write_cpu_budget_scene"), 1)
        self.assertIn("CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 "
                      "CARGO_PROFILE_RELEASE_PANIC=unwind", text)

    def test_missing_scene_is_refused_before_anything_runs(self):
        boom = mock.Mock(side_effect=AssertionError("started a process"))
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(subprocess, "Popen", boom), \
                contextlib.redirect_stderr(io.StringIO()) as err:
            code = ab.main(["--out", os.path.join(tmp, "ab"), "--scene", tmp])
            self.assertFalse(os.path.exists(os.path.join(tmp, "ab")))
        self.assertEqual(code, 2)
        self.assertIn("cpu_budget.wav", err.getvalue())

    def test_variants_flag_always_adds_base(self):
        args = ab.parse_args(["--out", "x", "--variants", "fat_cu1"])
        self.assertEqual(args.variants, ["base", "fat_cu1"])
        self.assertEqual(args.modes, ["1"])

    def test_unknown_variant_flag_exits_2(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as cm:
            ab.parse_args(["--out", "x", "--variants", "fat,turbo"])
        self.assertEqual(cm.exception.code, 2)

    def test_cpu_flag_is_refused_off_linux(self):
        with mock.patch.object(sys, "platform", "darwin"), \
                contextlib.redirect_stderr(io.StringIO()), \
                self.assertRaises(SystemExit) as cm:
            ab.main(["--out", "x", "--cpu", "3", "--dry-run"])
        self.assertEqual(cm.exception.code, 2)

    def test_render_markdown_has_one_row_per_variant_and_the_verdict(self):
        results = research_results()
        verdict = ab.choose(results)
        host = {"machine": "x86_64", "platform": "Linux", "cpu_model": "AMD Ryzen 9 5950X",
                "cpus": 32, "rustc": "rustc 1.98.0", "commit": "de39a71"}
        md = ab.render_markdown(host, results, verdict, audio_s=60.0)
        for n in ab.VARIANTS:
            self.assertEqual(sum(1 for l in md.splitlines() if l.startswith(f"| {n} |")), 2, n)
        self.assertIn("| fat_cu1 | fat | 1 | unwind | 17229944 |", md)
        self.assertIn("| base | 1 thread | 7 | 14.27 | 14.72 |", md)
        self.assertIn("| 654.2 |", md)
        self.assertIn("AMD Ryzen 9 5950X", md)
        self.assertIn("\nverdict: fat_cu1 (no speed winner", md)
        self.assertIn('\nineligible: abort, fat_cu1_abort (panic = "abort", decision D2)', md)


PGO_SCRIPT = os.path.join(ROOT, "scripts", "build-arm64-pgo.sh")
PGO_TARGET = "aarch64-unknown-linux-gnu"
PGO_CROSS_ARGV = ["build", "--release", "--locked", "-p", "manta-cli", "--target", PGO_TARGET]
PGO_SCENE_ARGV = ["test", "--release", "--locked", "-p", "manta-engine", "--test", "cpu_budget",
                  "write_cpu_budget_scene", "--", "--ignored", "--exact", "--nocapture"]
PGO_PARITY_ARGV = ["test", "--release", "--locked", "-p", "manta-cli", "--test",
                   "decode_fingerprints", "--", "--ignored", "--exact", "decode_fingerprints"]
PGO_LOGGED_ENV = ("RUSTFLAGS", "CARGO_TARGET_DIR", "MANTA_CPU_BUDGET_SCENE_DIR", "TMPDIR",
                  "MANTA_FINGERPRINT_BASE_BIN", "MANTA_FINGERPRINT_CANDIDATE_BIN",
                  "MANTA_FINGERPRINT_JOBS", "CROSS_CONTAINER_OPTS")
PINNED_BYTES = b"\x7fELF pinned manta\n"
# The instrumented build alone tolerates the old image's missing ALSA symbols; the candidate's
# profile-use build keeps the strict link (MAN-761, first hosted dispatch).
PGO_GEN_RUSTFLAGS = "-Cprofile-generate=/target/pgo/raw -Clink-arg=-Wl,--warn-unresolved-symbols"
PGO_USE_PREFIX = "-Cprofile-use="
INSTRUMENTED_BYTES = b"\x7fELF instrumented manta\n"
PGO_BYTES = b"\x7fELF profile-use manta\n"

# One fake for every tool the helper runs. Each appends {"tool", "argv", "env"} to $FAKE_LOG;
# $FAKE_FAIL injects one failure.
PGO_FAKE = r'''
import json, os, subprocess, sys

tool = os.path.basename(sys.argv[0])
args = sys.argv[1:]
fail = os.environ.get("FAKE_FAIL", "")
KEYS = %(keys)r


def log(**extra):
    entry = {"tool": tool, "argv": args, "env": {k: os.environ.get(k) for k in KEYS}}
    entry.update(extra)
    with open(os.environ["FAKE_LOG"], "a") as f:
        f.write(json.dumps(entry) + "\n")


def write(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)


if tool == "rustc":
    if args == ["--print", "sysroot"]:
        print(os.environ["FAKE_SYSROOT"])
    elif args == ["-vV"]:
        print("rustc 1.98.0\nhost: x86_64-unknown-linux-gnu")
    sys.exit(0)

if tool == "cargo":
    log()
    if "write_cpu_budget_scene" in args:
        write(os.path.join(os.environ["MANTA_CPU_BUDGET_SCENE_DIR"], "cpu_budget.wav"),
              b"RIFF scene")
        sys.exit(0)
    if "decode_fingerprints" in args:
        outs = []
        for key in ("MANTA_FINGERPRINT_BASE_BIN", "MANTA_FINGERPRINT_CANDIDATE_BIN"):
            r = subprocess.run([os.environ[key], "decode", "--json", "v1.wav"],
                               capture_output=True)
            if r.returncode != 0:
                sys.exit(1)
            outs.append(r.stdout)
        sys.exit(0 if outs[0] == outs[1] and outs[0] else 1)
    sys.exit(2)

if tool == "cross":
    target_dir = os.environ["CARGO_TARGET_DIR"]
    flags = os.environ.get("RUSTFLAGS", "")
    out = os.path.join(target_dir, "%(target)s", "release", "manta")
    if flags == %(gen_flags)r:
        log()
        # A build script's own profile, which the helper must drop before training.
        write(os.path.join(target_dir, "pgo", "raw", "build-script-stale.profraw"), b"stale")
        write(out, %(instrumented)r)
        sys.exit(0)
    if flags.startswith(%(use_prefix)r):
        # cross runs cargo on the host first, and rustc there refuses a missing profile. The
        # path must also exist in the container, so its directory has to be mounted in place.
        profile = flags[len(%(use_prefix)r):]
        if not os.path.isfile(profile):
            print(f"error: file `{profile}` passed to `-C profile-use` does not exist",
                  file=sys.stderr)
            sys.exit(101)
        home = os.path.dirname(profile)
        if os.environ.get("CROSS_CONTAINER_OPTS") != f"-v {home}:{home}:ro":
            print(f"error: {home} is not mounted in the container", file=sys.stderr)
            sys.exit(101)
        log(profile=open(profile, "rb").read().decode())
        if fail == "use-build":
            print("error: could not compile manta-engine", file=sys.stderr)
            sys.exit(101)
        if fail == "hash-mismatch":
            print("warning: manta_engine/src/lib.rs: function control flow change detected "
                  "(hash mismatch) _ZN12manta_engine6decode", file=sys.stderr)
        write(out, %(pgo)r)
        sys.exit(0)
    sys.exit(3)

if tool == "docker":
    log()
    if args[0] == "run":
        print("0123456789ab")
        sys.exit(0)
    if args[0] == "rm":
        sys.exit(1 if os.environ.get("FAKE_FAIL_RM") else 0)
    assert args[0] == "exec", args
    rest = args[1:]
    env = {}
    while rest[0].startswith("-"):
        if rest[0] == "-i":
            rest = rest[1:]
        elif rest[0] == "--user":
            rest = rest[2:]
        elif rest[0] == "-e":
            key, _, value = rest[1].partition("=")
            env[key] = value
            rest = rest[2:]
        else:
            sys.exit(4)
    command = rest[1:]
    if command[0] == "sh":
        sys.exit(0)
    binary = os.path.basename(command[0])
    if binary == "manta-instrumented":
        if fail == "training":
            sys.exit(1)
        if fail != "no-profraw":
            path = env["LLVM_PROFILE_FILE"].replace("%%p", "4242").replace("%%m", "77")
            write(path, b"" if fail == "empty-profraw" else b"training counts")
        print("{}")
        sys.exit(0)
    if binary == "manta-pinned":
        sys.stdout.write("spots\n")
        sys.exit(0)
    if binary == "manta-pgo":
        sys.stdout.write("other spots\n" if fail == "parity" else "spots\n")
        sys.exit(0)
    sys.exit(5)

if tool == "llvm-profdata":
    log()
    if args[0] == "merge":
        if fail == "merge":
            sys.exit(1)
        out = args[args.index("-o") + 1]
        inputs = [a for a in args[1:] if a not in ("-o", out)]
        write(out, b"merged:" + b",".join(open(p, "rb").read() for p in inputs))
        sys.exit(0)
    if args[0] == "show":
        print("Instrumentation level: IR\nTotal functions: 812\nMaximum function count: 90210")
        print("  _RNvMs_NtCs1a_12manta_engine8pipeline6decode, max count = 90210")
        sys.exit(0)
    sys.exit(6)

if tool == "readelf":
    if args[0] == "-h":
        print("  Machine:                           AArch64")
    else:
        print("  0x0010:   Name: GLIBC_2.17  Flags: none  Version: 2")
        print("  0x0020:   Name: GLIBC_2.28  Flags: none  Version: 3")
    sys.exit(0)
sys.exit(7)
''' % {"keys": PGO_LOGGED_ENV, "target": PGO_TARGET, "instrumented": INSTRUMENTED_BYTES,
       "pgo": PGO_BYTES, "gen_flags": PGO_GEN_RUSTFLAGS, "use_prefix": PGO_USE_PREFIX}


@unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "the helper is a bash script")
class Arm64PgoBuildTests(unittest.TestCase):
    """MAN-761: scripts/build-arm64-pgo.sh, run for real against fake cargo, cross, docker,
    rustc, llvm-profdata and readelf."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = os.path.realpath(self._tmp.name)
        self.addCleanup(self._tmp.cleanup)
        fakes = os.path.join(self.tmp, "fakes")
        sysroot = os.path.join(self.tmp, "sysroot")
        tools_dir = os.path.join(sysroot, "lib", "rustlib", "x86_64-unknown-linux-gnu", "bin")
        os.makedirs(fakes)
        os.makedirs(tools_dir)
        body = f"#!{sys.executable}\n{PGO_FAKE}"
        self.env = {k: v for k, v in os.environ.items()
                    if k not in PGO_LOGGED_ENV
                    and k not in ("LLVM_PROFDATA", "FAKE_FAIL", "FAKE_FAIL_RM")}
        for tool in ("cargo", "cross", "docker", "rustc", "readelf", "llvm-profdata"):
            path = os.path.join(tools_dir if tool == "llvm-profdata" else fakes, tool)
            with open(path, "w") as f:
                f.write(body)
            os.chmod(path, 0o755)
            if tool != "llvm-profdata":
                self.env[tool.upper()] = path
        self.log = os.path.join(self.tmp, "calls.jsonl")
        self.env.update(FAKE_LOG=self.log, FAKE_SYSROOT=sysroot)
        self.baseline = os.path.join(self.tmp, "baseline", "manta")
        self.output = os.path.join(self.tmp, "target", PGO_TARGET, "release", "manta")
        for path in (self.baseline, self.output):
            os.makedirs(os.path.dirname(path))
            with open(path, "wb") as f:
                f.write(PINNED_BYTES)
        self.scratch = os.path.join(self.tmp, "scratch")

    def run_helper(self, fail="", fail_rm=False):
        env = dict(self.env, FAKE_FAIL=fail)
        if fail_rm:
            env["FAKE_FAIL_RM"] = "1"
        return subprocess.run(
            ["bash", PGO_SCRIPT, "--baseline", self.baseline, "--scratch", self.scratch,
             "--output", self.output],
            env=env, capture_output=True, text=True, timeout=120,
        )

    def calls(self):
        if not os.path.exists(self.log):
            return []
        with open(self.log) as f:
            return [json.loads(line) for line in f]

    def output_bytes(self):
        with open(self.output, "rb") as f:
            return f.read()

    def test_arm64_pgo_build_uses_fresh_training_profile(self):
        r = self.run_helper()
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        calls = self.calls()
        scratch = self.scratch
        cross_target = os.path.join(scratch, "cross-target")
        raw = os.path.join(cross_target, "pgo", "raw")

        def index(pred, what):
            found = [i for i, c in enumerate(calls) if pred(c)]
            self.assertEqual(len(found), 1, f"{what}: {calls}")
            return found[0]

        scene = index(lambda c: c["tool"] == "cargo" and c["argv"] == PGO_SCENE_ARGV, "scene")
        gen = index(lambda c: c["tool"] == "cross" and c["env"]["RUSTFLAGS"] == PGO_GEN_RUSTFLAGS,
                    "instrumented build")
        run = index(lambda c: c["tool"] == "docker" and c["argv"][0] == "run", "container")
        train = index(lambda c: c["tool"] == "docker" and c["argv"][0] == "exec"
                      and c["argv"][-4:-3] == [os.path.join(scratch, "bin", "manta-instrumented")],
                      "training decode")
        merge = index(lambda c: c["tool"] == "llvm-profdata" and c["argv"][0] == "merge", "merge")
        use = index(lambda c: c["tool"] == "cross"
                    and c["env"]["RUSTFLAGS"].startswith(PGO_USE_PREFIX), "profile-use build")
        parity = index(lambda c: c["tool"] == "cargo" and c["argv"] == PGO_PARITY_ARGV, "parity")
        rm = index(lambda c: c["tool"] == "docker" and c["argv"][:2] == ["rm", "-f"], "cleanup")
        self.assertEqual(sorted([scene, gen, run, train, merge, use, parity, rm]),
                         [scene, gen, run, train, merge, use, parity, rm])

        # Only the instrumented build may leave symbols unresolved; the candidate links strictly.
        self.assertIn("--warn-unresolved-symbols", calls[gen]["env"]["RUSTFLAGS"])
        self.assertNotIn("unresolved", calls[use]["env"]["RUSTFLAGS"])

        # Both arm64 builds: locked, default features, the same scratch target dir cross mounts
        # at /target. The flags reach only those two builds.
        for i in (gen, use):
            self.assertEqual(calls[i]["argv"], PGO_CROSS_ARGV)
            self.assertEqual(calls[i]["env"]["CARGO_TARGET_DIR"], cross_target)
        for c in calls:
            if c["tool"] == "cargo":
                self.assertIsNone(c["env"]["RUSTFLAGS"], c)
                self.assertEqual(c["env"]["CARGO_TARGET_DIR"],
                                 os.path.join(scratch, "native-target"))
        self.assertEqual(calls[scene]["env"]["MANTA_CPU_BUDGET_SCENE_DIR"],
                         os.path.join(scratch, "scene"))

        # The container: arm64, the scratch tree at its host path, nothing else mounted.
        run_argv = calls[run]["argv"]
        self.assertIn("--platform", run_argv)
        self.assertEqual(run_argv[run_argv.index("--platform") + 1], "linux/arm64")
        mounts = [run_argv[i + 1] for i, a in enumerate(run_argv) if a == "-v"]
        self.assertEqual(mounts, [f"{scratch}:{scratch}"])
        self.assertIn("debian:bookworm", run_argv)

        # Training: single-thread, as this user, profiles into the emptied raw dir, on the scene.
        train_argv = calls[train]["argv"]
        self.assertIn("RAYON_NUM_THREADS=1", train_argv)
        self.assertIn(f"{os.getuid()}:{os.getgid()}", train_argv)
        profile_env = [a for a in train_argv if a.startswith("LLVM_PROFILE_FILE=")]
        self.assertEqual(len(profile_env), 1)
        self.assertTrue(profile_env[0].startswith(f"LLVM_PROFILE_FILE={raw}/"), profile_env)
        self.assertEqual(train_argv[-3:],
                         ["decode", os.path.join(scratch, "scene", "cpu_budget.wav"), "--json"])

        # Merge reads the training profile only; the build script's stale one was dropped.
        merge_argv = calls[merge]["argv"]
        merged = os.path.join(cross_target, "pgo", "merged.profdata")
        self.assertEqual(merge_argv[:3], ["merge", "-o", merged])
        inputs = merge_argv[3:]
        self.assertEqual([os.path.dirname(p) for p in inputs], [raw])
        self.assertFalse(any("stale" in p for p in inputs), inputs)
        self.assertFalse(os.path.exists(os.path.join(raw, "build-script-stale.profraw")))
        self.assertEqual(calls[use]["profile"], "merged:training counts")
        # The profile-use build names the merged profile by its host path, mounted read only at
        # the same path for the container. No other call gets the extra mount.
        pgo_dir = os.path.dirname(merged)
        self.assertEqual(calls[use]["env"]["RUSTFLAGS"], PGO_USE_PREFIX + merged)
        self.assertEqual(calls[use]["env"]["CROSS_CONTAINER_OPTS"], f"-v {pgo_dir}:{pgo_dir}:ro")
        self.assertIsNone(calls[gen]["env"]["CROSS_CONTAINER_OPTS"])

        # Parity runs the native test against both binaries through the container.
        penv = calls[parity]["env"]
        bin_dir = os.path.join(scratch, "bin")
        self.assertEqual(penv["MANTA_FINGERPRINT_BASE_BIN"], os.path.join(bin_dir, "run-pinned"))
        self.assertEqual(penv["MANTA_FINGERPRINT_CANDIDATE_BIN"], os.path.join(bin_dir, "run-pgo"))
        self.assertEqual(penv["TMPDIR"], os.path.join(scratch, "tmp"))
        decodes = [c["argv"][-4] for c in calls[parity:]
                   if c["tool"] == "docker" and c["argv"][0] == "exec"]
        self.assertEqual(decodes, [os.path.join(scratch, "bin", "manta-pinned"),
                                   os.path.join(scratch, "bin", "manta-pgo")])

        # The packaging input is now the profile-use build, and the report names both binaries.
        self.assertEqual(self.output_bytes(), PGO_BYTES)
        self.assertIn("pinned sha256: ", r.stdout)
        self.assertIn("pgo sha256: ", r.stdout)
        self.assertIn("training", r.stdout)

    def test_arm64_pgo_build_failure_blocks_candidate(self):
        failures = {
            "training": "training decode failed",
            "no-profraw": "no nonempty .profraw",
            "empty-profraw": "no nonempty .profraw",
            "merge": "llvm-profdata merge failed",
            "use-build": "profile-use build failed",
            "hash-mismatch": "stale or corrupt profile",
            "parity": "decode parity",
        }
        for fail, message in failures.items():
            with self.subTest(fail=fail):
                shutil.rmtree(self.scratch, ignore_errors=True)
                if os.path.exists(self.log):
                    os.remove(self.log)
                r = self.run_helper(fail)
                self.assertNotEqual(r.returncode, 0, r.stdout + r.stderr)
                self.assertIn("error: ", r.stderr)
                self.assertIn(message, r.stderr)
                self.assertEqual(self.output_bytes(), PINNED_BYTES)
                self.assertEqual(
                    [f for f in os.listdir(os.path.dirname(self.output)) if f != "manta"], [])
                # The container is removed on the failure path too.
                self.assertTrue(any(c["tool"] == "docker" and c["argv"][:2] == ["rm", "-f"]
                                    for c in self.calls()))

    def test_arm64_pgo_build_reports_a_failed_container_removal(self):
        # The EXIT trap's docker rm is best effort: its failure is reported on stderr and never
        # replaces the helper's own exit status.
        for fail, code in (("", 0), ("training", 1)):
            with self.subTest(fail=fail or "success"):
                shutil.rmtree(self.scratch, ignore_errors=True)
                with open(self.output, "wb") as f:
                    f.write(PINNED_BYTES)
                r = self.run_helper(fail, fail_rm=True)
                self.assertEqual(r.returncode, code, r.stdout + r.stderr)
                self.assertRegex(r.stderr,
                                 r"warning: could not remove the arm64 container manta-pgo-\d+")
                self.assertEqual(self.output_bytes(), PGO_BYTES if code == 0 else PINNED_BYTES)

    def test_arm64_pgo_build_refuses_a_used_scratch_directory(self):
        os.makedirs(self.scratch)
        with open(os.path.join(self.scratch, "leftover.profraw"), "wb") as f:
            f.write(b"old")
        r = self.run_helper()
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("not empty", r.stderr)
        self.assertEqual(self.calls(), [])
        self.assertEqual(self.output_bytes(), PINNED_BYTES)


COMPARE_HOST = {"machine": "aarch64", "platform": "Linux", "cpu_model": "Raspberry Pi 5",
                "cpus": 4, "commit": "test", "load_start": "0.00/0.00/0.00"}


def header_only_wav(path, seconds, rate=96_000, channels=2):
    """A float WAV header that claims `seconds` of audio; wav_info() reads sizes, not samples."""
    block = 4 * channels
    data = int(round(seconds * rate)) * block
    fmt = struct.pack("<HHIIHH", 3, channels, rate, rate * block, block, 32)
    with open(path, "wb") as f:
        f.write(b"RIFF" + struct.pack("<I", 4 + 8 + len(fmt) + 8 + data) + b"WAVE")
        f.write(b"fmt " + struct.pack("<I", len(fmt)) + fmt)
        f.write(b"data" + struct.pack("<I", data))


class CompareTests(unittest.TestCase):
    """MAN-761: `release-profile-ab.py compare` on a prebuilt pinned / PGO pair."""

    def run_compare(self, tmp, pinned, pgo, inputs, extra=(), runner=None):
        import json
        out = tempfile.mkdtemp(dir=tmp)
        argv = ["--pinned-bin", pinned, "--pgo-bin", pgo, "--inputs", inputs, "--out", out,
                *extra]
        kwargs = {} if runner is None else {"runner": runner}
        with mock.patch.object(ab, "host_facts", return_value=dict(COMPARE_HOST)), \
                contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()) as err:
            code = ab.compare_main(argv, **kwargs)
        path = os.path.join(out, "results.json")
        results = None
        if os.path.exists(path):
            with open(path) as f:
                results = json.load(f)
        return code, results, err.getvalue()

    def test_prebuilt_pair_checks_every_recording(self):
        import json
        import shlex
        with tempfile.TemporaryDirectory() as tmp:
            recs = os.path.join(tmp, "recs")
            os.makedirs(recs)
            for name, data in (("a.wav", b"alpha\n"), ("b.wav", b"bravo\n"), ("empty.wav", b"")):
                with open(os.path.join(recs, name), "wb") as f:
                    f.write(data)
            cfg = os.path.join(tmp, "my config.toml")
            open(cfg, "w").close()
            entries = [{"id": "a", "path": "a.wav"},
                       {"id": "b", "path": "b.wav", "decode_args": ["--config", cfg]},
                       {"id": "quiet", "path": "empty.wav"}]

            def input_list(name, items):
                path = os.path.join(recs, name)
                with open(path, "w") as f:
                    json.dump(items, f)
                return path

            good = input_list("inputs.json", entries)

            def fixture(name, body):
                """A fake manta: logs its argv (one <arg> per argument), then runs `body`."""
                log = os.path.join(tmp, f"{name}.argv")
                path = os.path.join(tmp, name)
                with open(path, "w") as f:
                    f.write("#!/bin/sh\n"
                            f'{{ for a in "$@"; do printf "<%s>" "$a"; done; echo; }} '
                            f">> {shlex.quote(log)}\n" + body + "\n")
                os.chmod(path, 0o755)
                return path, log

            def argv_log(log):
                if not os.path.exists(log):
                    return []
                with open(log) as f:
                    return f.read().splitlines()

            # stderr differs between the two; only stdout is compared.
            same, same_log = fixture("same", 'cat "$2"; echo "pinned stderr" >&2')
            twin, twin_log = fixture("twin", 'cat "$2"; echo "other stderr" >&2')
            differ, differ_log = fixture(
                "differ", 'cat "$2"; case "$2" in */b.wav) printf extra;; esac')
            failing, failing_log = fixture(
                "failing", 'case "$2" in */b.wav) exit 3;; esac; cat "$2"')
            silent, silent_log = fixture("silent", 'case "$2" in */a.wav) ;; *) cat "$2";; esac')
            expected_argv = [
                f"<decode><{os.path.join(recs, 'a.wav')}><--json>",
                f"<decode><{os.path.join(recs, 'b.wav')}><--json><--config><{cfg}>",
                f"<decode><{os.path.join(recs, 'empty.wav')}><--json>",
            ]

            with self.subTest("identical output, including two empty stdouts"):
                code, res, _ = self.run_compare(tmp, same, twin, good)
                self.assertEqual(code, 0)
                self.assertTrue(res["verdict"]["passed"])
                self.assertEqual([r["id"] for r in res["inputs"]], ["a", "b", "quiet"])
                for rec in res["inputs"]:
                    self.assertEqual([d["arm"] for d in rec["decodes"]], ["pinned", "pgo"])
                    self.assertTrue(all(d["exit"] == 0 and "problem" not in d
                                        for d in rec["decodes"]))
                quiet = res["inputs"][2]["decodes"]
                self.assertEqual([d["bytes"] for d in quiet], [0, 0])
                # Both arms ran every input with the same argv, decode_args kept whole.
                self.assertEqual(argv_log(same_log), expected_argv)
                self.assertEqual(argv_log(twin_log), expected_argv)
                self.assertEqual(res["binaries"]["pinned"]["sha256"], ab.file_sha256(same))
                self.assertEqual(res["binaries"]["pgo"]["path"], twin)
                self.assertIsNone(res["timing"])

            with self.subTest("different output fails and every input still runs"):
                os.remove(same_log)
                code, res, _ = self.run_compare(tmp, same, differ, good)
                self.assertEqual(code, 1)
                self.assertFalse(res["verdict"]["passed"])
                self.assertEqual(len(res["verdict"]["reasons"]), 1)
                self.assertIn("b pgo parity: stdout differs", res["verdict"]["reasons"][0])
                self.assertEqual(res["inputs"][1]["decodes"][1]["first_difference"], 6)
                self.assertEqual(argv_log(same_log), expected_argv)
                self.assertEqual(argv_log(differ_log), expected_argv)

            with self.subTest("a failed decode fails"):
                code, res, _ = self.run_compare(tmp, same, failing, good)
                self.assertEqual(code, 1)
                self.assertEqual(len(res["verdict"]["reasons"]), 1)
                self.assertIn("b pgo parity: exited 3", res["verdict"]["reasons"][0])
                self.assertEqual(len(argv_log(failing_log)), 3)

            with self.subTest("empty stdout from one arm only is a difference"):
                code, res, _ = self.run_compare(tmp, same, silent, good)
                self.assertEqual(code, 1)
                self.assertEqual(res["inputs"][0]["decodes"][1]["first_difference"], 0)
                self.assertNotIn("problem", res["inputs"][2]["decodes"][1])

            for label, items, needle in (
                ("empty input list", [], "non-empty JSON array"),
                ("missing recording", entries + [{"id": "gone", "path": "nope.wav"}],
                 "does not exist"),
                ("duplicate ids", entries + [{"id": "a", "path": "b.wav"}], "duplicate id 'a'"),
                ("decode_args not a list of strings",
                 [{"id": "a", "path": "a.wav", "decode_args": "--config x"}], "list of strings"),
            ):
                with self.subTest(label):
                    for log in (same_log, twin_log):
                        if os.path.exists(log):
                            os.remove(log)
                    code, res, err = self.run_compare(
                        tmp, same, twin, input_list(f"{label}.json", items))
                    self.assertEqual(code, 2)
                    self.assertIsNone(res)
                    self.assertIn(needle, err)
                    # Validated whole before the first decode: nothing ran.
                    self.assertEqual(argv_log(same_log), [])
                    self.assertEqual(argv_log(twin_log), [])

    def test_pi5_four_band_verdict(self):
        import json
        bands = ("160m", "40m", "20m", "15m")
        pinned_mins = {"160m": 39.0, "40m": 33.0, "20m": 32.0, "15m": 24.0}  # 128.0, the ticket
        with tempfile.TemporaryDirectory() as tmp:
            for band in bands:
                header_only_wav(os.path.join(tmp, f"{band}.wav"), 300.0)
            header_only_wav(os.path.join(tmp, "short.wav"), 60.0)
            header_only_wav(os.path.join(tmp, "48k.wav"), 300.0, rate=48_000)
            pinned = os.path.join(tmp, "manta-pinned")
            pgo = os.path.join(tmp, "manta-pgo")
            for path in (pinned, pgo):
                with open(path, "w") as f:
                    f.write("#!/bin/sh\nexit 0\n")
                os.chmod(path, 0o755)

            def input_list(name, files):
                path = os.path.join(tmp, name)
                with open(path, "w") as f:
                    json.dump([{"id": os.path.splitext(x)[0], "path": x} for x in files], f)
                return path

            four = input_list("four.json", [f"{b}.wav" for b in bands])

            def gate(pgo_mins, pinned_mins=pinned_mins, mismatch=None):
                calls = []

                def fake(argv, env, stdout=None, stderr=None, cwd=None):
                    self.assertEqual(env.get("RAYON_NUM_THREADS"), "1")
                    self.assertEqual(argv[1:4], ["decode", argv[2], "--json"])
                    arm = "pgo" if argv[0] == pgo else "pinned"
                    band = os.path.splitext(os.path.basename(argv[2]))[0]
                    n = sum(1 for a, b in calls if (a, b) == (arm, band))  # 0 is the warm-up
                    calls.append((arm, band))
                    body = f"spots {band}\n".encode()
                    if mismatch == (arm, band, n):
                        body += b"!"
                    stdout.write(body)
                    base = (pgo_mins if arm == "pgo" else pinned_mins)[band]
                    # Warm-up fastest so a leak into the minimum would show; min is round 2.
                    cpu = {0: base - 10.0, 1: base + 1.0, 2: base, 3: base + 0.5}[n]
                    return {"exit": 0, "cpu_s": cpu, "wall_s": cpu, "maxrss": 0}

                code, res, err = self.run_compare(tmp, pinned, pgo, four, ["--pi5-gate"], fake)
                return code, res, err, calls

            # 36.0 + 31.3 + 31.7 + 21.5 = 120.5 CPU-s: exactly the cap.
            at_cap = {"160m": 36.0, "40m": 31.3, "20m": 31.7, "15m": 21.5}
            with self.subTest("exactly 120.5 CPU-s passes"):
                code, res, _, calls = gate(at_cap)
                self.assertEqual(code, 0, res["verdict"])
                self.assertAlmostEqual(res["timing"]["sum_min_cpu_s"]["pinned"], 128.0)
                self.assertAlmostEqual(res["timing"]["sum_min_cpu_s"]["pgo"], 120.5)
                self.assertAlmostEqual(res["timing"]["reduction"], 1 - 120.5 / 128.0)
                for row in res["timing"]["bands"]:
                    self.assertEqual(len(row["pinned"]["trials"]), 3)
                    self.assertEqual(row["pgo"]["min"], at_cap[row["id"]])
                # Warm-up of both arms per band, then three rounds alternating the first arm.
                self.assertEqual(len(calls), 4 * 2 * 4)
                self.assertEqual(calls[:8], [(a, b) for b in bands for a in ("pinned", "pgo")])
                for r, first in enumerate(("pinned", "pgo", "pinned")):
                    rnd = calls[8 + 8 * r: 16 + 8 * r]
                    self.assertEqual([b for _, b in rnd[::2]], list(bands))
                    self.assertEqual({a for a, _ in rnd[::2]}, {first})

            with self.subTest("above the cap fails"):
                code, res, _, _ = gate(dict(at_cap, **{"15m": 21.6}))
                self.assertEqual(code, 1)
                self.assertTrue(any("above the 120.5" in r for r in res["verdict"]["reasons"]))

            fast_pinned = {"160m": 30.0, "40m": 30.0, "20m": 30.0, "15m": 28.0}  # 118.0
            for label, pgo_mins in (
                ("slower than the paired baseline fails",
                 {"160m": 30.0, "40m": 30.0, "20m": 30.0, "15m": 29.0}),
                ("tied with the paired baseline fails", dict(fast_pinned)),
            ):
                with self.subTest(label):
                    code, res, _, _ = gate(pgo_mins, pinned_mins=fast_pinned)
                    self.assertEqual(code, 1)
                    self.assertEqual(len(res["verdict"]["reasons"]), 1)
                    self.assertIn("not below the pinned total", res["verdict"]["reasons"][0])

            with self.subTest("an output mismatch on one repeat fails"):
                code, res, _, calls = gate(at_cap, mismatch=("pgo", "20m", 2))
                self.assertEqual(code, 1)
                self.assertEqual(len(calls), 32)
                self.assertEqual(len(res["verdict"]["reasons"]), 1)
                self.assertIn("20m pgo round2: stdout differs", res["verdict"]["reasons"][0])

            for label, files, needle in (
                ("three inputs", [f"{b}.wav" for b in bands[:3]], "exactly 4 inputs"),
                ("a 60 s input", ["160m.wav", "40m.wav", "20m.wav", "short.wav"], "60.0 s"),
                ("a 48 kS/s input", ["160m.wav", "40m.wav", "20m.wav", "48k.wav"], "48000 Hz"),
            ):
                with self.subTest(f"--pi5-gate refuses {label}"):
                    runner = mock.Mock(side_effect=AssertionError("decoded a refused input"))
                    code, res, err = self.run_compare(
                        tmp, pinned, pgo, input_list(f"{len(files)}-{needle[:2]}.json", files),
                        ["--pi5-gate"], runner)
                    self.assertEqual(code, 2)
                    self.assertIsNone(res)
                    self.assertIn(needle, err)
                    runner.assert_not_called()

            with self.subTest("--reps 3 without the gate reports the saving, no cap"):
                runner_calls = []

                def slow(argv, env, stdout=None, stderr=None, cwd=None):
                    runner_calls.append(argv[0])
                    stdout.write(b"same\n")
                    cpu = 200.0 if argv[0] == pgo else 100.0
                    return {"exit": 0, "cpu_s": cpu, "wall_s": cpu, "maxrss": 0}

                code, res, _ = self.run_compare(tmp, pinned, pgo, four, ["--reps", "3"], slow)
                self.assertEqual(code, 0)
                self.assertAlmostEqual(res["timing"]["reduction"], -1.0)
                self.assertEqual(len(runner_calls), 32)

            with self.subTest("--pi5-gate fixes three rounds"):
                with contextlib.redirect_stderr(io.StringIO()), \
                        self.assertRaises(SystemExit) as cm:
                    ab.parse_compare_args(["--pinned-bin", pinned, "--pgo-bin", pgo, "--inputs",
                                           four, "--out", tmp, "--pi5-gate", "--reps", "5"])
                self.assertEqual(cm.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
