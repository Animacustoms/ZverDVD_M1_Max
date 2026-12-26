#!/usr/bin/env python3
"""Tests of tools/macos/bench-ab.py (mac): the numbers of a made-up log, and whole runs with a stand-in for the game's
launcher, in a temporary folder. Usage: python3 tools/macos/tests/bench-ab-test.py"""
import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True
TOOL = Path(__file__).resolve().parents[1] / "bench-ab.py"
spec = importlib.util.spec_from_file_location("bench_ab", TOOL)
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)

# A stand-in for forjavi-play.sh: says what it was given, and writes the log of a scenario at so many frames a second.
PLAYER = r'''#!/bin/sh
exec python3 - "$@" <<'PY'
import datetime, os, pathlib, sys
fps = {"zverdvd": 20, "zverdvd_eco": 25}[sys.argv[1]] + (5 if os.environ.get("VICTORY_METAL_TILE16") else 0) + (1 if os.environ.get("VICTORY_SLEEP_ZERO") else 0)
data = pathlib.Path(os.environ["VICTORY_DATA_DIR"][2:].replace("\\", "/"))
assert (data / ".victory-rush-copy").is_file() and (data / "7952987A/saves/one").read_text() == "a save"
(data / "7952987A/saves/one").write_text("changed by the run")
assert os.environ["VICTORY_RUSH"] == "1" and os.environ["VICTORY_FRAMEGEN"] == "" and "VICTORY_LEFT_OVER" not in os.environ
passes = os.environ.get("VICTORY_SHADER_CLEAN_PASSES") if os.environ.get("VICTORY_METAL_AB") != "clean" else None
assert os.environ["VICTORY_METAL_CACHE"].endswith("cache-clean" + passes if passes else "cache")
out = pathlib.Path(os.environ["FORJA_LOG_DIR"])
def stamp(s): return "\x1b[2m" + (datetime.datetime(2026, 12, 25, 10) + datetime.timedelta(seconds=s)).strftime("%Y-%m-%dT%H:%M:%S.000000Z") + "\x1b[0m  INFO "
lines = [stamp(0) + "rush: armed"]
for s in range(0, 201, 5):
    if s == 20: lines.append(stamp(s) + f"rush: measuring begin frame={s * fps}")
    lines += [stamp(s + k) + f"Rush hour t={s + k - 20}.0" for k in range(5)]
    n = 5 * fps
    lines.append(stamp(s) + f"\x1b[3mx\x1b[0m: metal frame summary \x1b[3mframe\x1b[0m\x1b[2m=\x1b[0m{s * fps} fps={fps} gpu_ms=40.0 skipped_refused=0.00 worst_ms=95 frame_hist=40:0,60:{n - 2},100:2,+:0 waits=none")
    if os.environ.get("VICTORY_METAL_AB"):
        half = "frames 50, frame time {} ms, frames over 100 ms 0, the longest 60.0 ms, command buffers 700, gpu {} ms, compute {}, vertex 1.0, fragment {}, gaps 1.0"
        name = {"rects": "rects"}.get(os.environ["VICTORY_METAL_AB"], "frames " + os.environ["VICTORY_METAL_AB"])
        lines.append(f"victory_metal: ab {name} (5 s): A " + half.format(2500.0, 2200.0, 1000.0, 300.0) + " x; B " + half.format(2450.0, 2100.0, 900.0 + s % 10, 275.0) + " x; ")
        lines.append("victory_metal: ab bounds (5 s): programs 1 of 2; A 2815 1.000/2, B 2815 1.000/2")
    if s == 170: lines.append(stamp(s) + f"rush: measuring end frame={s * fps}")
lines.append(stamp(201) + "rush: complete")
name = f"stand-in{os.getpid()}_" + sys.argv[1] + "_" + os.environ["FORJA_TAG"] + ".log"
(out / name).write_text("\n".join(lines) + "\n")
PY
'''


class Bench(unittest.TestCase):
    def test_settings(self):
        self.assertEqual(bench.setting("max"), ("max", "zverdvd", {}))
        self.assertEqual(bench.setting("max+A_LIST=1f,2e,B=x")[2], {"A_LIST": "1f,2e", "B": "x"})
        for bad in ("best", "max+a=1", "max+VICTORY_X"):
            with self.assertRaises(SystemExit):
                bench.setting(bad)

    def test_a_run_that_did_not_end_gives_nothing(self):
        lines = ["scenario run: not applied: another build of the game"]
        log = bench.Log(lines)
        self.assertIsNone(log.result())
        self.assertIn("another build", log.why)

    def test_quantiles(self):
        self.assertAlmostEqual(bench.quantile({40.0: 0, 60.0: 100}, 0, 60.0, 0.5, ms=True), 50.0)
        self.assertAlmostEqual(bench.quantile({50.0: 50}, 50, 200.0, 0.99), 5.0)
        self.assertIsNone(bench.quantile({}, 0, 0.0, 0.5))

    def test_whole_runs(self):
        with tempfile.TemporaryDirectory() as t:
            root = Path(t).resolve()
            (root / "tools/macos").mkdir(parents=True)
            (root / "tools/macos/bench-ab.py").write_text(TOOL.read_text())
            (root / "tools/macos/forjavi-play.sh").write_text(PLAYER)
            data = root / "data"
            (data / "7952987A/saves").mkdir(parents=True)
            (data / "7952987A/saves/one").write_text("a save")
            run = lambda *a: subprocess.run([sys.executable, str(root / "tools/macos/bench-ab.py"), "--data", str(data), "--game", "Z:\\game.exe",
                                             "--cache", str(root / "cache"), *a], capture_output=True, text=True,
                                            env={"PATH": "/usr/bin:/bin:/usr/local/bin", "HOME": t, "VICTORY_LEFT_OVER": "1"})
            got = run("max", "max+VICTORY_METAL_TILE16=1", "max+VICTORY_METAL_TILE16=1,VICTORY_SLEEP_ZERO=1")
            self.assertEqual(got.returncode, 0, got.stderr)
            rows = (root / "runs/bench/last.txt").read_text().splitlines()
            self.assertEqual(len(rows), 4, rows)
            self.assertRegex(rows[1], r"^max +2 +20\.0 +20\.0-20\.0 ")
            self.assertRegex(rows[2], r"^max\+VICTORY_METAL_TILE16=1 +2 +25\.0 .*\+5\.0 fps \(\+25\.0 %\)$")
            self.assertRegex(rows[3], r"\+6\.0 fps")
            # Three to fill the cache, then forth and back; nothing left of the copies, and the save as it was.
            self.assertEqual(len(list((root / "runs/bench").glob("*.log"))), 9)
            self.assertEqual([p.name for p in (root / "runs/bench").iterdir() if p.is_dir()], [])
            self.assertEqual((data / "7952987A/saves/one").read_text(), "a save")
            for ab in ("sort", "rects"):
                one = run("--no-warm", f"max+VICTORY_METAL_AB={ab},VICTORY_METAL_GPU_TIMES=1")
                self.assertRegex(one.stdout, rf"halves of {ab}, with it less without, \d+ windows: frame -1\.00 ± 0\.00 ms \(from 50\.0\), GPU -2\.00 .* fragments -0\.50 ± 0\.00 ms \(from 6\.0\)")
                self.assertNotIn("halves of bounds", one.stdout)
            other = run("--no-warm", "eco+VICTORY_SHADER_CLEAN=1,VICTORY_SHADER_CLEAN_PASSES=95")
            self.assertEqual(other.returncode, 0, other.stderr)
            self.assertIn("25.0", other.stdout)
            inside = run("--out", str(data / "logs"), "max")
            self.assertNotEqual(inside.returncode, 0)


if __name__ == "__main__":
    unittest.main()
