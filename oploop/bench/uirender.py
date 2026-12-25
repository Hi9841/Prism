# /// script
# requires-python = ">=3.10"
# dependencies = ["psutil>=5.9"]
# ///
"""What a frame costs: the time to the finished frame, the wait from the input to it, and the process CPU, for each
kind of input (parity mode).

    uv run oploop/bench/uirender.py <prism.exe>[@NAME=VALUE...] [...] [--rounds 3] [--dpi 96,144,192] [--cores 4]
        [--fixture FIXTURE.json]

Each run starts `prism.exe --parity` with `ZED_MEASUREMENTS=1`: GPUI prints one `frame duration` line for each
frame. The renderer runs on the CPU and shows the frame before the line prints, so the time is the time to the
finished frame. (Of a Direct3D build, the line covers only the CPU side unless the build waits for the GPU.) The
`input to frame` lines give the time from an input to the end of the first frame after it: the wait for the frame
and its drawing, which is the part of the latency that Prism decides. Marks in the output carry the CPU cycles of all threads of the process, so a phase also gives the cycles for each step:
layout, drawing, and everything that the input starts. `--dpi` simulates the display scale (96 = 100%, 192 =
200%, a window of 1280 physical pixels), and `--cores` limits the process to that many processor cores.
`exe@NAME=VALUE` sets environment variables, so that two modes of one build can be compared. The runs of all
exes alternate, and the table gives the median, the 95th percentile and the maximum over all rounds, and in the best round.

The phase `steady scroll` sends small wheel steps every 15 ms, as a touchpad does, so the list moves all the time and
each refresh of the display needs a new frame. The table lists the refreshes that got none, for each round.
"""

from __future__ import annotations

import argparse
import ctypes as C
import json
import os
import re
import statistics
import subprocess
from pathlib import Path

import psutil

REPO = Path(__file__).resolve().parents[2]
FIXTURE = REPO / ".agents/skills/verify-prism/fixtures/base.json"
WORK = REPO / "target/tmp/bench/uirender"
FRAME = re.compile(r"frame duration: ([0-9.]+)(ns|µs|ms|s)")
INPUT = re.compile(r"input to frame: ([0-9.]+)(ns|µs|ms|s)")
SHOWN = re.compile(r"frame shown at: ([0-9.]+)(ns|µs|ms|s)")
CYCLES = re.compile(r"parity-info cycles=(\d+)")
UNIT_MS = {"ns": 1e-6, "µs": 1e-3, "ms": 1.0, "s": 1000.0}
KEYS, SCROLLS, STEADY = 16, 5, 180


def refresh_ms() -> float:
    """The refresh period of the display, from the desktop compositor."""
    class Timing(C.Structure):  # DWM_TIMING_INFO: the period is the third of its fields
        _pack_ = 1
        _fields_ = [("size", C.c_uint32), ("rate", C.c_uint32 * 2), ("period", C.c_uint64), ("rest", C.c_uint8 * 272)]
    timing, frequency = Timing(), C.c_uint64()
    timing.size = C.sizeof(Timing)
    C.OleDLL("dwmapi").DwmGetCompositionTimingInfo(None, C.byref(timing))
    C.WinDLL("kernel32").QueryPerformanceFrequency(C.byref(frequency))
    return timing.period * 1000 / frequency.value


def phases(scale: float, words: str = "") -> list[tuple[str, int, list[dict]]]:
    """Name, number of inputs, and steps of each phase whose name has one of the words. `open` is always the first."""
    x, y = 320 * scale, 400 * scale
    every = [
        ("open", 1, [{"open": True}, {"wait": 900}]),
        ("arrow key", KEYS, [s for i in range(KEYS) for s in ({"key": "down" if i < 9 else "up"}, {"wait": 40})]),
        ("scroll", SCROLLS, [s for i in range(SCROLLS) for s in (
            {"wheel": [x, y, 300 if i % 2 == 0 else -300]}, {"wait": 220})]),
        ("steady scroll", STEADY, [
            {"wheel": [x, y, delta], "times": STEADY // 2, "every": 15} for delta in (4, -4)] + [{"wait": 300}]),
        ("typing", 6, [s for c in "report" for s in ({"type": c}, {"wait": 160})] + [{"wait": 100}]),
        ("menu", 1, [{"key": "shift-f10"}, {"wait": 400}, {"key": "escape"}, {"wait": 300}]),
        ("settings", 1, [{"click": [593 * scale, 44 * scale]}, {"wait": 700}, {"key": "escape"}, {"wait": 300}]),
        ("close, open", 1, [{"key": "escape"}, {"key": "escape"}, {"wait": 300}, {"open": True}, {"wait": 500}]),
    ]
    return [phase for phase in every if phase[0] == "open" or any(word in phase[0] for word in words.split(","))]


def run_once(spec: str, dpi: int, cores: int, fixture: Path, words: str) -> dict[str, tuple[list[float], list[float], float, list[float]]]:
    exe, *settings = spec.split("@")
    WORK.mkdir(parents=True, exist_ok=True)
    plan = phases(dpi / 96, words)
    steps: list[dict] = [{"info": True}]
    for _, _, part in plan:
        steps += [*part, {"info": True}]
    script = WORK / "script.json"
    script.write_text(json.dumps({"backdrop": "#1c1d22", "scenarios": [{"name": "r", "dpi": dpi, "steps": steps}]}))
    env = {**os.environ, "ZED_MEASUREMENTS": "1", **dict(s.split("=", 1) for s in settings)}
    proc = subprocess.Popen([Path(exe).resolve(), "--parity", fixture, script, "r", WORK],
                            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, env=env)
    if cores:
        # One logical processor of each core, away from core 0, which serves the interrupts.
        logical, physical = psutil.cpu_count(), psutil.cpu_count(logical=False)
        step = logical // physical
        psutil.Process(proc.pid).cpu_affinity([logical - step * (i + 1) for i in range(cores)])
    text = proc.communicate(timeout=90)[1].decode("utf-8", "replace")
    if proc.returncode:
        raise SystemExit(f"{spec}: exit {proc.returncode}\n{text[-2000:]}")
    marks = [int(m) for m in CYCLES.findall(text)]
    parts = text.split("parity-info")
    result = {}
    for index, (name, inputs, _) in enumerate(plan):
        frames, waits = ([float(t) * UNIT_MS[u] for t, u in kind.findall(parts[index + 1])] for kind in (FRAME, INPUT))
        shown = [float(t) * UNIT_MS[u] for t, u in SHOWN.findall(parts[index + 1])]
        result[name] = (frames, waits, (marks[index + 1] - marks[index]) / inputs / 1e6, shown)
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("exes", nargs="+")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--dpi", default="96")
    parser.add_argument("--cores", type=int, default=0)
    parser.add_argument("--phases", default="", help="only the phases that contain one of these words, comma separated")
    parser.add_argument("--fixture", type=Path, default=FIXTURE)
    args = parser.parse_args()
    period = refresh_ms()
    for dpi in map(int, args.dpi.split(",")):
        runs: dict[str, list] = {exe: [] for exe in args.exes}
        for number in range(args.rounds):
            for exe in args.exes[:: 1 if number % 2 == 0 else -1]:
                runs[exe].append(run_once(exe, dpi, args.cores, args.fixture, args.phases))
        print(f"scale {dpi * 100 // 96}%, {args.cores or 'all'} cores, {args.rounds} rounds, a refresh takes {period:.2f} ms")
        for name, _, _ in phases(1, args.phases):
            for exe, results in runs.items():
                frames = sorted(t for result in results for t in result[name][0]) or [0.0]
                waits = sorted(t for result in results for t in result[name][1]) or [0.0]
                cycles = [result[name][2] for result in results]
                # A busy machine only adds time: the round with the least of it says the most about the build.
                best = sorted(min((result[name][0] for result in results), key=sum)) or [0.0]
                misses = [sum(max(0, round((b - a) / period) - 1) for a, b in zip(shown, shown[1:]))
                          for shown in (result[name][3] for result in results)]
                steady = f"  refreshes without a frame {sorted(misses)};" if name == "steady scroll" else ""
                label = Path(exe.split("@")[0]).stem + "".join("@" + s for s in exe.split("@")[1:])
                print(f"  {name:13} {label:34} {len(frames) / args.rounds:5.0f} frames, median {statistics.median(frames):6.2f}"
                      f"  p95 {frames[int(len(frames) * 0.95)]:6.2f}  max {frames[-1]:6.2f} ms;"
                      f"  best round {statistics.median(best):.2f}, p95 {best[int(len(best) * 0.95)]:.2f}, max {best[-1]:.2f};"
                      f"{steady}  input to frame {statistics.median(waits):5.1f} (max {waits[-1]:5.1f}) ms;"
                      f"  {statistics.median(cycles):7.1f} ({min(cycles):.1f}-{max(cycles):.1f}) Mcycles an input")


if __name__ == "__main__":
    main()
