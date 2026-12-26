#!/usr/bin/env python3
"""Rush Hour, by turns, for two settings or more, and a table of what came out (mac).

    tools/macos/bench-ab.py --data <data folder> --game 'Z:\\path\\to\\the\\game.exe' max 'max+VICTORY_<SWITCH>=1'
    tools/macos/bench-ab.py --read runs/<log> [<log> ...]          only read logs that are there

Settings are `max` (the profile zverdvd) and `eco` (zverdvd_eco), each with switches of your own after it:
    max  'max+VICTORY_METAL_TILE16=0'  'eco+VICTORY_OUTPUT=1280x720'
(a comma begins a new switch only where a NAME= follows it, so lists keep theirs). A run with VICTORY_METAL_AB and
VICTORY_METAL_GPU_TIMES=1 among them also says what its halves differ by, with the error.

What it does: every run plays the scenario (VICTORY_RUSH=1, the README's benchmark) on a copy of the data folder made
for it and removed after it; the folder itself is only read. One run of each setting first, not counted, to fill the
shader cache (--no-warm leaves it out), then --rounds times all of them, forth and back (A B B A). No generated frames, so
the rates are the game's own. Mains power, the screen unlocked, no key or mouse while it runs. Python 3.9, nothing else.
"""
import argparse
import datetime
import os
import re
import shutil
import signal
import statistics
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SETTINGS = {"max": "zverdvd", "eco": "zverdvd_eco"}
MARK = ".victory-rush-copy"  # (rush.rs, COPY_MARK: the scenario runs on a folder with this file in it, and on no other)
# The switches of the ZverDVD app's performance test (Benchmark.switches), and no generated frames.
RUSH = {
    "VICTORY_RUSH": "1", "VICTORY_RUSH_EXIT": "1", "VICTORY_RUSH_SETTLE": "15", "VICTORY_RUSH_CLOCK": "game",
    "VICTORY_RUSH_PRESS_HOLD": "1", "VICTORY_EXIT_BY_HOST": "1", "VICTORY_KEYS": "menu:Enter", "VICTORY_FRAMEGEN": "",
}
FIRST_RUN_FROM = 200  # programs translated or built anew from which a run is a first one (BenchmarkLog.firstRunFrom)
TO_BEGIN, STALL, IN_ALL = 300, 120, 1200  # seconds: BenchmarkWatch's
FIRST_IN_ALL = 3600  # and a run that fills the cache


def setting(text):
    """`max+A=1,B=x,y` as (its name, the profile, its switches)."""
    base, _, rest = text.partition("+")
    if base not in SETTINGS:
        raise SystemExit(f"{base}: the settings are {', '.join(SETTINGS)}, with +NAME=value after them")
    profile, own = SETTINGS[base], {}
    for part in re.split(r",(?=[A-Z][A-Z0-9_]*=)", rest) if rest else []:
        name, eq, value = part.partition("=")
        if not eq or not re.fullmatch(r"[A-Z][A-Z0-9_]*", name):
            raise SystemExit(f"{text}: not NAME=value: {part}")
        own[name] = value
    return text, profile, own


# ---- a log ----

def plain(line):
    return re.sub(r"\x1b\[[0-9;]*m", "", line)


def at(line):
    m = re.search(r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(\.\d+)?Z", line[:60])
    if not m:
        return None
    t = datetime.datetime.strptime(m[1], "%Y-%m-%dT%H:%M:%S").replace(tzinfo=datetime.timezone.utc)
    return t.timestamp() + float(m[2] or 0)


def number(key, line):
    m = re.search(re.escape(key) + r"(-?\d+(?:\.\d+)?)", line)
    return float(m[1]) if m else None


class Log:
    """What a run's log says, as the app reads it (BenchmarkLog.swift), with the GPU's time beside it."""

    def __init__(self, lines=()):
        self.reports, self.ticks, self.halves = [], [], []
        self.begin = self.end = None
        self.armed = self.complete = False
        self.why = None
        self.translated = self.misses = self.real_input = 0
        for line in lines:
            self.read(line)

    def read(self, raw):
        line = plain(raw).rstrip("\n")
        if line.startswith("scenario run"):
            if re.search(r": (not applied|off|unknown)", line):
                self.why = line[len("scenario run"):].strip()
        elif "metal frame summary" in line:
            t, frame = at(line), number("frame=", line)
            if t is None or frame is None:
                return
            hist = re.search(r"frame_hist=(\S+)", line)
            buckets = [p.split(":") for p in hist[1].split(",")] if hist else []
            self.reports.append({
                "at": t, "frame": int(frame), "gpu": number("gpu_ms=", line), "worst": number("worst_ms=", line) or 0.0,
                "skipped": number("skipped_refused=", line) or 0.0,
                "hist": [(None if e == "+" else float(e), int(n)) for e, n in buckets],
            })
        elif "Rush hour t=" in line:
            self.ticks.append(number("Rush hour t=", line))
        elif "shader translated" in line:
            self.translated += "cached=false" in line
        elif "pipeline archive: loaded" in line:
            self.misses = max(self.misses, int(number("misses ", line) or 0))
        elif line.startswith("victory_metal: ab "):
            self.half(line)
        elif "rush: " in line:
            if "rush: armed" in line:
                self.armed = True
            elif "rush: measuring begin" in line:
                self.begin = (at(line), number("frame=", line))
            elif "rush: measuring end" in line:
                self.end = (at(line), number("frame=", line))
            elif "rush: complete" in line:
                self.complete = True
            elif "rush: failed" in line and self.why is None:
                self.why = line.split("rush: failed", 1)[1].strip(": ")
            elif "real_input_polls=" in line:
                self.real_input = int(number("real_input_polls=", line))

    def half(self, line):
        """A 5 s line of VICTORY_METAL_AB (with VICTORY_METAL_GPU_TIMES=1): both halves, side by side. (The bridge gives
        it no time: it counts while the scenario does.)"""
        name = re.search(r"ab (?:frames )?(\S+) \(5 s\):", line)
        got = []
        for h in "AB":
            m = re.search(rf" {h} frames (\d+), frame time ([\d.]+) ms,.*?gpu ([\d.]+) ms, compute ([\d.]+), vertex [\d.]+, fragment ([\d.]+),", line)
            if not m or not int(m[1]):
                return
            n = int(m[1])
            got.append([float(m[k]) / n for k in (2, 3, 4, 5)])
        if name and self.begin and not self.end:
            self.halves.append((name[1], got))

    def result(self):
        """The counted part's numbers; None for a run that did not come to its end."""
        if not (self.complete and self.begin and self.end) or self.end[0] <= self.begin[0]:
            return None
        inside = [(b, r) for b, r in zip(self.reports, self.reports[1:])
                  if b["at"] >= self.begin[0] and r["at"] <= self.end[0] and r["at"] > b["at"]]
        rates = [(r["frame"] - b["frame"]) / (r["at"] - b["at"]) for b, r in inside]
        if not rates:
            return None
        frames = [r["frame"] - b["frame"] for b, r in inside]
        gpu = [(r["gpu"], n) for (_, r), n in zip(inside, frames) if r["gpu"] is not None]
        counts, over, longest = {}, 0, max(r["worst"] for _, r in inside)
        for _, r in inside:
            for edge, n in r["hist"]:
                if edge is None:
                    over += n
                else:
                    counts[edge] = counts.get(edge, 0) + n
        return {
            "fps": (self.end[1] - self.begin[1]) / (self.end[0] - self.begin[0]),
            "worst": min(rates), "low1": quantile(counts, over, longest, 0.99), "median": quantile(counts, over, longest, 0.5, ms=True),
            "gpu": sum(g * n for g, n in gpu) / sum(n for _, n in gpu) if gpu else None,
            "first": self.translated + self.misses >= FIRST_RUN_FROM, "disturbed": self.real_input > 0,
            "skipped": max(r["skipped"] for _, r in inside),
        }


def quantile(counts, over, longest, share, ms=False):
    """The frame time `share` of the frames stay under, evenly spread inside its bucket (or as a rate)."""
    total = sum(counts.values()) + over
    if not total:
        return None
    wanted, passed, lower = share * total, 0, 0.0
    value = max(longest, max(counts, default=0.0))
    for edge, n in sorted(counts.items()):
        if n and passed + n >= wanted:
            value = lower + (min(edge, max(longest, lower)) - lower) * (wanted - passed) / n
            break
        passed, lower = passed + n, edge
    return value if ms else 1000 / value if value else None


# ---- a run ----

def copy_of(data, to):
    """The folder's titles as the app copies them (saves, storage, temp), clones where the disk has them."""
    to.mkdir(parents=True)
    (to / MARK).touch()
    found = False
    for title in sorted(data.iterdir()):
        if not title.is_dir() or title.name.startswith(".") or title.is_symlink():
            continue
        for part in ("saves", "storage", "temp"):
            src = title / part
            if not src.is_dir():
                continue
            if any(p.is_symlink() for p in [src, *src.rglob("*")]):
                raise SystemExit(f"{src}: there is a link in it, and what it names would not be a copy")
            (to / title.name).mkdir(exist_ok=True)
            dst = to / title.name / part
            if sys.platform != "darwin" or subprocess.run(["/bin/cp", "-cpR", str(src), str(dst)], stderr=subprocess.DEVNULL).returncode:
                shutil.rmtree(dst, ignore_errors=True)
                shutil.copytree(src, dst)
            found = True
    if not found:
        shutil.rmtree(to)
        raise SystemExit(f"{data}: no title's folder with saves or storage in it: give the folder that holds 7952987A")


def play(name, profile, own, args, number_, first):
    """One run; the path of its log. The game is closed if the scenario does not begin, stands still or takes too long."""
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    copy = args.out / f"copy-{stamp}-{number_}"
    copy_of(args.data, copy)
    env = {k: v for k, v in os.environ.items() if not k.startswith("VICTORY_")}
    env.update(RUSH)
    env.update(own)
    env["VICTORY_DATA_DIR"] = "Z:" + str(copy).replace("/", "\\")
    # (Other translations of the same shaders have a folder of their own: in one they push each other out.)
    other = own.get("VICTORY_SHADER_CLEAN") == "1" and own.get("VICTORY_METAL_AB") != "clean"
    env["VICTORY_METAL_CACHE"] = f"{args.cache}-clean{own.get('VICTORY_SHADER_CLEAN_PASSES', '')}" if other else str(args.cache)
    env["FORJA_LOG_DIR"], env["FORJA_TAG"] = str(args.out), f"bench{number_}"
    before = set(args.out.glob("*.log"))
    # (A session of its own: its whole group can be ended.)
    game = subprocess.Popen(["sh", str(ROOT / "tools/macos/forjavi-play.sh"), profile, args.game], cwd=ROOT, env=env,
                            stdout=subprocess.DEVNULL, start_new_session=True)
    if sys.platform == "darwin":  # (the screen stays on while the game is there, and no longer)
        subprocess.Popen(["/usr/bin/caffeinate", "-dims", "-w", str(game.pid)])
    log, seen, path, handle = Log(), time.monotonic(), None, None
    start = moved = seen
    limit = FIRST_IN_ALL if first else IN_ALL
    try:
        while game.poll() is None:
            time.sleep(1)
            if path is None:
                new = sorted(set(args.out.glob("*.log")) - before)
                if new:
                    path, handle = new[-1], open(new[-1], errors="replace")
            ticks = len(log.ticks)
            for line in handle or ():
                log.read(line)
            now = time.monotonic()
            moved = now if len(log.ticks) != ticks or not log.armed else moved
            why = (f"the scenario does not run: {log.why}" if log.why and not log.armed else
                   "the scenario did not begin" if not log.armed and now - start > (limit if first else TO_BEGIN) else
                   "it stood still" if log.armed and not log.complete and now - moved > (600 if first else STALL) else
                   "it took too long" if now - start > limit else None)
            if why:
                print(f"    closed: {why}", file=sys.stderr)
                break
    finally:
        if game.poll() is None:
            os.killpg(game.pid, signal.SIGTERM)
            try:
                game.wait(30)
            except subprocess.TimeoutExpired:
                os.killpg(game.pid, signal.SIGKILL)
                game.wait()
        if handle:
            handle.close()
        # Only what was made above: by its name, and with the mark in it.
        if copy.parent == args.out and copy.name.startswith("copy-") and (copy / MARK).is_file():
            shutil.rmtree(copy, ignore_errors=True)
    if game.returncode in (2, 3, 4):
        raise SystemExit("forjavi-play.sh did not start the game: see what it said above (ZV_REBUILD=1 builds first)")
    return path


# ---- what came out ----

def text(x, form="{:.1f}"):
    return "-" if x is None else form.format(x)


def table(runs):
    """`runs`: (setting, result) of the counted ones, in the order they were played."""
    names = list(dict.fromkeys(n for n, _ in runs))
    rows = [("setting", "runs", "fps", "spread", "1% low", "worst 5 s", "median ms", "GPU ms", "against the first")]
    base = None
    for n in names:
        got = [r for m, r in runs if m == n]
        mean = lambda k: statistics.fmean(v) if (v := [r[k] for r in got if r[k] is not None]) else None
        fps = mean("fps")
        base = base or fps
        spread = f"{min(r['fps'] for r in got):.1f}-{max(r['fps'] for r in got):.1f}"
        rows.append((n, str(len(got)), text(fps), spread, text(mean("low1")), text(mean("worst")), text(mean("median")), text(mean("gpu")),
                     "" if n == names[0] else f"{fps - base:+.1f} fps ({100 * (fps / base - 1):+.1f} %)"))
    wide = [max(len(r[k]) for r in rows) for k in range(len(rows[0]))]
    return "\n".join("  ".join(c.ljust(w) for c, w in zip(r, wide)).rstrip() for r in rows)


def halves(log):
    """The halves of a run with VICTORY_METAL_AB: B less A, over the 5 s lines, with twice its standard error."""
    out = []
    for name in dict.fromkeys(n for n, _ in log.halves):
        got = [g for n, g in log.halves if n == name]
        parts = []
        for k, what in enumerate(("frame", "GPU", "compute", "fragments")):
            d = [b[k] - a[k] for a, b in got]
            err = 2 * statistics.stdev(d) / len(d) ** 0.5 if len(d) > 1 else float("nan")
            parts.append(f"{what} {statistics.fmean(d):+.2f} ± {err:.2f} ms (from {statistics.fmean(a[k] for a, _ in got):.1f})")
        out.append(f"    halves of {name}, with it less without, {len(got)} windows: " + ", ".join(parts))
    return "\n".join(out)


def said(path, name, counted=True):
    """Reads a log and says how the run was; its result, or None where it is not to be counted."""
    with open(path, errors="replace") as f:
        log = Log(f)
    r = log.result()
    if r is None:
        print(f"  {name}: no result ({log.why or 'the scenario did not come to its end'}): {path}")
        return None
    notes = [w for w, on in (("a first run: shaders were being made", r["first"]), ("a key or the mouse was moved", r["disturbed"]),
                             ("draws were left out", r["skipped"] > 0)) if on]
    print(f"  {name}: {r['fps']:.1f} fps, GPU {text(r['gpu'])} ms{'' if counted else ' (not counted)'}{'; ' + ', '.join(notes) if notes else ''}")
    if log.halves:
        print(halves(log))
    return None if notes else r


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("settings", nargs="*", help="max, eco, each with +NAME=value,...")
    p.add_argument("--data", type=Path, help="the folder that holds the title's (7952987A): it is only read")
    p.add_argument("--game", help="the game's executable, as Wine sees it (Z:\\...)")
    p.add_argument("--rounds", type=int, default=1, help="forth and back once a round: two runs of each setting (1)")
    p.add_argument("--no-warm", action="store_true", help="no uncounted run of each setting first")
    p.add_argument("--cache", type=Path, default=Path.home() / "zverdvd-cache", help="VICTORY_METAL_CACHE (~/zverdvd-cache)")
    p.add_argument("--out", type=Path, default=ROOT / "runs/bench", help="logs, and the copies while a run lasts (runs/bench)")
    p.add_argument("--read", nargs="+", type=Path, metavar="LOG", help="only read these logs")
    args = p.parse_args()
    if args.read:
        got = [(f.name, r) for f in args.read if (r := said(f, f.name))]
        if got:
            print("\n" + table(got))
        return
    if not args.data or not args.game or not args.settings:
        p.error("--data, --game and a setting or more are needed")
    args.data, args.out = args.data.expanduser().resolve(), args.out.expanduser().resolve()
    if not args.data.is_dir():
        p.error(f"{args.data}: no such folder")
    if args.out == args.data or args.data in args.out.parents or args.out in args.data.parents:
        p.error("--out and --data lie in one another")
    chosen = [setting(s) for s in args.settings]
    args.out.mkdir(parents=True, exist_ok=True)
    order = [] if args.no_warm else [(c, True) for c in chosen]
    for _ in range(args.rounds):
        order += [(c, False) for c in chosen + chosen[::-1]]
    print(f"{len(order)} runs, about {4 * len(order)} minutes once the shaders are made; logs in {args.out}")
    results = []
    for k, ((name, profile, own), warm) in enumerate(order, 1):
        print(f"run {k} of {len(order)}: {name}{' (fills the shader cache)' if warm else ''}", flush=True)
        path = play(name, profile, own, args, k, warm)
        r = said(path, name, not warm) if path else print("  no log")
        if r and not warm:
            results.append((name, r))
    if results:
        out = table(results)
        print("\n" + out)
        (args.out / "last.txt").write_text(out + "\n")


if __name__ == "__main__":
    main()
