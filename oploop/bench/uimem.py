# /// script
# requires-python = ">=3.10"
# dependencies = ["psutil>=5.9"]
# ///
"""Memory and threads of the UI layer alone, with the palette open and hidden (parity mode, no file index).

    uv run oploop/bench/uimem.py <base prism.exe> [<candidate prism.exe> ...] [--runs 3]

Each run starts `prism.exe --parity` (fixture data, a parked window), opens the palette, types a query, and
hides it. The script samples the process 2.4 s after the open and 2 s after the hide: committed private
memory, working set, unshared resident memory, threads, handles, and the GPU memory of the process (the
counters that Task Manager shows). It also gives the time from the process start to the visible window. Several
exes run in turns, in the reverse order in every second round. One run takes about 9 s.
"""

from __future__ import annotations

import argparse
import ctypes as C
import ctypes.wintypes as W
import json
import statistics
import subprocess
import time
from pathlib import Path

import psutil

import uiidle

WORK = uiidle.REPO / "target/tmp/bench/uimem"
MIB = 2**20
STEPS = [
    {"open": True}, {"wait": 1200}, {"type": "note"}, {"wait": 1800},
    # The first Escape clears the query, the second hides the palette.
    {"key": "escape"}, {"key": "escape"}, {"wait": 5000},
]


class CounterValue(C.Structure):
    _fields_ = [("status", W.DWORD), ("large", C.c_longlong)]


class CounterItem(C.Structure):
    _fields_ = [("name", W.LPWSTR), ("value", CounterValue)]


def gpu_memory(pid: int) -> list[float]:
    """Dedicated and shared GPU memory of the process in MiB."""
    pdh, query, totals = C.WinDLL("pdh"), W.HANDLE(), []
    pdh.PdhOpenQueryW(None, 0, C.byref(query))
    counters = []
    for name in ("Dedicated Usage", "Shared Usage"):
        counter = W.HANDLE()
        pdh.PdhAddEnglishCounterW(query, f"\\GPU Process Memory(pid_{pid}*)\\{name}", 0, C.byref(counter))
        counters.append(counter)
    pdh.PdhCollectQueryData(query)
    for counter in counters:
        size, count = W.DWORD(0), W.DWORD(0)
        large = 0x400  # PDH_FMT_LARGE
        pdh.PdhGetFormattedCounterArrayW(counter, large, C.byref(size), C.byref(count), None)
        buffer = C.create_string_buffer(max(size.value, 1))
        pdh.PdhGetFormattedCounterArrayW(counter, large, C.byref(size), C.byref(count), buffer)
        items = C.cast(buffer, C.POINTER(CounterItem * count.value)).contents if count.value else []
        totals.append(sum(item.value.large for item in items) / MIB)
    pdh.PdhCloseQuery(query)
    return totals


def sample(process: psutil.Process) -> dict[str, float]:
    memory = process.memory_full_info()
    dedicated, shared = gpu_memory(process.pid)
    return {
        "private": memory.private / MIB, "working set": memory.wset / MIB, "unshared": memory.uss / MIB,
        "threads": process.num_threads(), "handles": process.num_handles(), "GPU": dedicated, "GPU shared": shared,
    }


def once(exe: Path, script: Path) -> dict:
    started = time.perf_counter()
    proc = subprocess.Popen([exe, "--parity", uiidle.FIXTURE, script, "memory", WORK],
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        process, window = psutil.Process(proc.pid), []
        uiidle.wait_for(lambda: window.append(uiidle.palette_window(proc.pid) or 0) or window[-1], 10, "window")
        visible = lambda: uiidle.user32.IsWindowVisible(window[-1])  # noqa: E731
        uiidle.wait_for(visible, 10, "palette visible")
        shown_ms = (time.perf_counter() - started) * 1000
        time.sleep(2.4)
        opened = sample(process)
        uiidle.wait_for(lambda: not visible(), 10, "palette hidden")
        time.sleep(2.0)
        hidden = sample(process)
        code = proc.wait(20)
    finally:
        if proc.poll() is None:
            proc.kill()
    return {"exit": code, "shown": {"ms": shown_ms}, "open": opened, "hidden": hidden}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("exes", nargs="+", type=Path)
    parser.add_argument("--runs", type=int, default=3)
    args = parser.parse_args()
    WORK.mkdir(parents=True, exist_ok=True)
    script = WORK / "script.json"
    script.write_text(json.dumps({"backdrop": "#1c1d22", "scenarios": [{"name": "memory", "steps": STEPS}]}))
    runs: dict[Path, list[dict]] = {exe.resolve(): [] for exe in args.exes}
    for round_number in range(args.runs):
        for exe in list(runs)[:: 1 if round_number % 2 == 0 else -1]:
            runs[exe].append(once(exe, script))
    for exe, results in runs.items():
        print(f"{exe} n={args.runs} exit codes {sorted({result['exit'] for result in results})}")
        for phase in ("shown", "open", "hidden"):
            values = {name: sorted(result[phase][name] for result in results) for name in results[0][phase]}
            print(f"  {phase:6} " + ", ".join(
                f"{name} {statistics.median(v):.1f} ({v[0]:.1f}-{v[-1]:.1f})" for name, v in values.items()))


if __name__ == "__main__":
    main()
