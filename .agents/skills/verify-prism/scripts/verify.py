# /// script
# requires-python = ">=3.11"
# ///
"""Drives Prism's real views through `prism.exe --parity` and keeps the evidence.

Run from the repo root:

    uv run .agents/skills/verify-prism/scripts/verify.py doctor
    uv run .agents/skills/verify-prism/scripts/verify.py list
    uv run .agents/skills/verify-prism/scripts/verify.py run <scenario> [<scenario> ...]
        [--expect CMD[:dotted.arg=value]] [--forbid CMD] [--exe PATH] [--journeys PATH] [--timeout S]
    uv run .agents/skills/verify-prism/scripts/verify.py clean

Parity mode runs the shipping views on fixture data in a window that is parked off-screen and never
activated. It has no backend: every backend and window call is recorded to `<scenario>.calls.json`
instead of done. It does not take the single-instance mutex, so it never touches the owner's Prism.

Evidence goes to `target/verify/runs/<stamp>/<scenario>/`. `clean` never removes it.
"""

import argparse
import hashlib
import json
import os
import subprocess
import sys
import time
import zlib
from datetime import datetime
from pathlib import Path

SKILL = Path(__file__).resolve().parent.parent
REPO = SKILL.parent.parent.parent
EXE = REPO / "target" / "debug" / "prism.exe"
JOURNEYS = SKILL / "journeys.json"
FIXTURES = SKILL / "fixtures"
VERIFY = REPO / "target" / "verify"
RUNS = VERIFY / "runs"
SCRATCH = VERIFY / "scratch"
ACTIVE = VERIFY / "active.json"
OWNER_DATA = Path(os.environ.get("APPDATA", "")) / "app.prism.launcher"
SOURCE_ROOTS = ("crates", "vendor/gpui/src", "Cargo.toml", "Cargo.lock")


def fail(message):
    print(f"FAIL {message}")
    return False


def ok(message):
    print(f"ok   {message}")
    return True


def newest_source():
    newest, newest_path = 0.0, None
    for root in SOURCE_ROOTS:
        path = REPO / root
        files = [path] if path.is_file() else path.rglob("*")
        for file in files:
            if file.is_file() and file.suffix in (".rs", ".toml", ".lock", ".json", ".svg", ".ttf", ".png", ""):
                mtime = file.stat().st_mtime
                if mtime > newest:
                    newest, newest_path = mtime, file
    return newest, newest_path


def owner_fingerprint():
    """Hashes of the owner's Prism data. A parity run must leave them unchanged."""
    out = {}
    for name in ("prism.json", "apps.json"):
        path = OWNER_DATA / name
        out[name] = hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else None
    return out


def process_path(pid):
    """The image path of a process that runs now, else None."""
    result = subprocess.run(
        ["powershell", "-NoProfile", "-Command", f"(Get-Process -Id {pid} -ErrorAction SilentlyContinue).Path"],
        capture_output=True, text=True,
    )
    path = result.stdout.strip()
    return path or None


def prism_processes():
    """(pid, command line) of every prism.exe that runs now."""
    script = ("Get-CimInstance Win32_Process -Filter \"Name='prism.exe'\" | "
              "ForEach-Object { \"$($_.ProcessId)`t$($_.CommandLine)\" }")
    result = subprocess.run(["powershell", "-NoProfile", "-Command", script], capture_output=True, text=True)
    rows = []
    for line in result.stdout.splitlines():
        if "\t" in line:
            pid, command = line.split("\t", 1)
            rows.append((int(pid), command.strip()))
    return rows


def read_active():
    return json.loads(ACTIVE.read_text(encoding="utf8")) if ACTIVE.exists() else []


def write_active(entries):
    VERIFY.mkdir(parents=True, exist_ok=True)
    ACTIVE.write_text(json.dumps(entries, indent=2), encoding="utf8")


def png_info(path):
    """(width, height, distinct sampled bytes) of a PNG, with no image library."""
    data = path.read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError("not a PNG")
    width, height = int.from_bytes(data[16:20], "big"), int.from_bytes(data[20:24], "big")
    pos, idat = 8, bytearray()
    while pos < len(data):
        length = int.from_bytes(data[pos:pos + 4], "big")
        kind = data[pos + 4:pos + 8]
        if kind == b"IDAT":
            idat += data[pos + 8:pos + 8 + length]
        pos += 12 + length
    raw = zlib.decompress(bytes(idat))
    return width, height, len(set(raw[:: max(1, len(raw) // 20000)]))


def dig(value, dotted):
    for part in dotted.split("."):
        if isinstance(value, dict):
            value = value.get(part)
        elif isinstance(value, list) and part.isdigit() and int(part) < len(value):
            value = value[int(part)]
        else:
            return None
    return value


def call_matches(call, spec):
    """`spec` is CMD or CMD:dotted.arg=value. Call names can hold a colon, so match on the call's own name."""
    cmd = call.get("cmd", "")
    if spec == cmd:
        return True
    if not spec.startswith(cmd + ":"):
        return False
    condition = spec[len(cmd) + 1:]
    key, _, expected = condition.partition("=")
    actual = dig(call.get("args"), key)
    return actual is not None and (actual if isinstance(actual, str) else json.dumps(actual)) == expected


def load_journeys(path):
    script = json.loads(Path(path).read_text(encoding="utf8"))
    return script, {s["name"]: s for s in script["scenarios"]}


def cmd_doctor(args):
    good = True
    exe = Path(args.exe)
    if exe.exists():
        good &= ok(f"exe {exe} ({exe.stat().st_size // 1_000_000} MB, built {datetime.fromtimestamp(exe.stat().st_mtime):%Y-%m-%d %H:%M})")
        newest, newest_path = newest_source()
        if newest > exe.stat().st_mtime:
            good &= fail(f"exe is older than {newest_path.relative_to(REPO)}: rebuild with `cargo build -p prism-app`")
        else:
            ok("exe is newer than every source file")
    else:
        good &= fail(f"no exe at {exe}: run `cargo build -p prism-app`")
    try:
        _, scenarios = load_journeys(args.journeys)
        fixtures = {s.get("fixture", "base") for s in scenarios.values()}
        for name in sorted(fixtures):
            json.loads((FIXTURES / f"{name}.json").read_text(encoding="utf8"))
        ok(f"journeys: {len(scenarios)} scenarios, fixtures {sorted(fixtures)} parse")
    except (OSError, ValueError, KeyError) as error:
        good &= fail(f"journeys or fixtures: {error}")
    stale = [e for e in read_active() if process_path(e["pid"])]
    if stale:
        good &= fail(f"parity processes from an earlier run still run: {[e['pid'] for e in stale]} (run `clean`)")
    else:
        ok("no parity process of ours runs")
    try:
        probe = VERIFY / ".write-probe"
        VERIFY.mkdir(parents=True, exist_ok=True)
        probe.write_text("x")
        probe.unlink()
        ok(f"evidence folder {RUNS} is writable")
    except OSError as error:
        good &= fail(f"cannot write {VERIFY}: {error}")
    for pid, command in prism_processes():
        kind = "parity run (not ours)" if "--parity" in command else "owner's launcher: never stop it"
        print(f"info prism.exe pid {pid}: {kind}: {command[:120]}")
    print("doctor: ready" if good else "doctor: NOT ready")
    return 0 if good else 1


def cmd_list(args):
    _, scenarios = load_journeys(args.journeys)
    for scenario in scenarios.values():
        captures = [s["capture"] for s in scenario["steps"] if "capture" in s]
        print(f"{scenario['name']:<24} fixture={scenario.get('fixture', 'base'):<6} captures={captures}")
    return 0


def run_one(name, scenario, args, run_dir):
    out = run_dir / name
    out.mkdir(parents=True, exist_ok=True)
    fixture = Path(args.fixture) if args.fixture else FIXTURES / f"{scenario.get('fixture', 'base')}.json"
    command = [str(Path(args.exe).resolve()), "--parity", str(fixture.resolve()), str(Path(args.journeys).resolve()), name, str(out)]
    env = dict(os.environ, TMP=str(SCRATCH), TEMP=str(SCRATCH))
    SCRATCH.mkdir(parents=True, exist_ok=True)
    started = time.monotonic()
    process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=env, cwd=REPO)
    write_active(read_active() + [{"pid": process.pid, "exe": command[0], "scenario": name}])
    timed_out = False
    try:
        output, _ = process.communicate(timeout=args.timeout)
    except subprocess.TimeoutExpired:
        timed_out = True
        process.kill()
        output, _ = process.communicate()
    write_active([e for e in read_active() if e["pid"] != process.pid])
    log = output.decode("utf8", "replace")
    (out / "output.log").write_text(log, encoding="utf8")

    problems = []
    if timed_out:
        problems.append(f"timed out after {args.timeout} s (killed pid {process.pid})")
    elif process.returncode != 0:
        problems.append(f"exit code {process.returncode}")
    problems += [line for line in log.splitlines() if line.startswith("parity:") or "panicked" in line]

    captures = []
    for step in scenario["steps"]:
        if "capture" not in step:
            continue
        png = out / f"{step['capture']}.png"
        if not png.exists():
            problems.append(f"capture {png.name} missing")
            continue
        width, height, distinct = png_info(png)
        captures.append({"file": png.name, "width": width, "height": height})
        if distinct < 4:
            problems.append(f"capture {png.name} is blank ({distinct} distinct values)")

    calls_path = out / f"{name}.calls.json"
    calls = json.loads(calls_path.read_text(encoding="utf8") or "[]") if calls_path.exists() else []
    if not calls_path.exists():
        problems.append("calls.json missing (the run did not finish its script)")
    calls_path.write_text(json.dumps(calls, indent=2), encoding="utf8")
    for spec in args.expect:
        if not any(call_matches(c, spec) for c in calls):
            problems.append(f"expected call {spec!r} not recorded")
    for spec in args.forbid:
        if any(call_matches(c, spec) for c in calls):
            problems.append(f"forbidden call {spec!r} recorded")

    summary = {
        "scenario": name,
        "fixture": str(fixture),
        "command": command,
        "exit_code": process.returncode,
        "seconds": round(time.monotonic() - started, 2),
        "captures": captures,
        "calls": [c.get("cmd") for c in calls],
        "expect": args.expect,
        "forbid": args.forbid,
        "problems": problems,
    }
    (out / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf8")
    status = "PASS" if not problems else "FAIL"
    print(f"{status} {name} ({summary['seconds']} s) -> {out.relative_to(REPO)}")
    for capture in captures:
        print(f"     capture {capture['file']} {capture['width']}x{capture['height']}")
    print(f"     calls {summary['calls']}")
    for problem in problems:
        print(f"     problem: {problem}")
    return not problems


def cmd_run(args):
    _, scenarios = load_journeys(args.journeys)
    unknown = [n for n in args.scenarios if n not in scenarios]
    if unknown:
        print(f"unknown scenarios {unknown}; `list` shows them")
        return 2
    if not Path(args.exe).exists():
        print(f"no exe at {args.exe}: run `cargo build -p prism-app`")
        return 2
    run_dir = RUNS / datetime.now().strftime("%Y%m%d-%H%M%S")
    before = owner_fingerprint()
    results = [run_one(name, scenarios[name], args, run_dir) for name in args.scenarios]
    after = owner_fingerprint()
    isolated = before == after
    print(("ok   " if isolated else "FAIL ") + f"owner's Prism data in {OWNER_DATA} "
          + ("unchanged" if isolated else f"CHANGED: {before} -> {after}"))
    (run_dir / "run.json").write_text(json.dumps({
        "scenarios": args.scenarios, "passed": results, "owner_data_unchanged": isolated,
        "exe": str(Path(args.exe).resolve()),
    }, indent=2), encoding="utf8")
    print(f"evidence: {run_dir}")
    return 0 if all(results) and isolated else 1


def cmd_clean(args):
    """Stops only the parity processes this helper started, then removes scratch files."""
    for entry in read_active():
        path = process_path(entry["pid"])
        if path is None:
            continue
        if Path(path).resolve() == Path(entry["exe"]).resolve():
            subprocess.run(["taskkill", "/PID", str(entry["pid"]), "/F"], capture_output=True)
            print(f"stopped parity pid {entry['pid']} ({entry['scenario']})")
        else:
            print(f"pid {entry['pid']} is now {path}: not ours, left alone")
    write_active([])
    if SCRATCH.exists():
        for file in sorted(SCRATCH.rglob("*"), reverse=True):
            file.unlink() if file.is_file() else file.rmdir()
        SCRATCH.rmdir()
    runs = sorted(RUNS.iterdir()) if RUNS.exists() else []
    print(f"clean: done; evidence kept in {RUNS} ({len(runs)} runs)")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--exe", default=str(EXE))
    parser.add_argument("--journeys", default=str(JOURNEYS))
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("doctor")
    sub.add_parser("list")
    run = sub.add_parser("run")
    run.add_argument("scenarios", nargs="+")
    run.add_argument("--fixture", help="a fixture file for every scenario (default: each scenario's own)")
    run.add_argument("--expect", action="append", default=[], help="CMD or CMD:dotted.arg=value")
    run.add_argument("--forbid", action="append", default=[], help="CMD or CMD:dotted.arg=value")
    run.add_argument("--timeout", type=float, default=60.0)
    sub.add_parser("clean")
    args = parser.parse_args()
    return {"doctor": cmd_doctor, "list": cmd_list, "run": cmd_run, "clean": cmd_clean}[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
