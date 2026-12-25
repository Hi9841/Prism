---
name: verify-prism
description: Drive the real Prism launcher views (GPUI palette, search, context menu, settings sheet) the way a user does and capture proof (PNG captures plus the recorded backend calls). Use when a change to crates/prism-ui, crates/prism-app or vendor/gpui needs proof in the running app, when asked to "verify", "screenshot", "check in the app" or "prove" a Prism UI behavior, or before a release. Runs off-screen through `prism.exe --parity` with fixture data, so it never touches the owner's running Prism.
---

# Verify Prism

Prism is a Windows command palette (Rust, GPUI). The user touches one surface: the palette window
(search field, result rows, context menu, settings sheet, footer). This skill drives that surface
through the app's own parity mode and keeps the evidence.

## What the parity mode is, and what it is not

`prism.exe --parity <fixture.json> <journeys.json> <scenario> <out-dir>`
(`crates/prism-app/src/parity.rs`) runs the shipping views and state on canned backend answers.

- The window is parked at x = -4000, never activated, never on screen. It does not take Prism's
  single-instance mutex. It does not install the Win-key hook, the tray, or hotkeys.
- Input goes through GPUI's normal input path: key strokes go to the window, clicks and the wheel are
  posted window messages. Captures use `PrintWindow`.
- Every backend and window call is recorded, NOT done, into `<scenario>.calls.json` (launches, file
  opens, clipboard writes, `save_state`, taskbar and window changes). The calls are the proof of side
  effects. The real clipboard and the owner's `prism.json` are never touched.

It does not cover the host integration: the global shortcut, the Win key and Start button, the tray,
real launches, the real file index, window placement, topmost, single instance, and real taskbar
changes. See "Beyond parity" at the end.

## Launch

From the repo root (`C:\Users\hi\Prism`), in Git Bash. This shell cannot write `%TEMP%`:

```sh
export TMP=$PWD/target/tmp TEMP=$PWD/target/tmp
cargo build -p prism-app          # target/debug/prism.exe
```

Use cargo, not blaze: `blaze build` fails on this Windows machine (its ra-jit cannot build build
scripts with inline assembly); the owner approved cargo for this build on 2026-10-30.

There is no server to keep alive. Each `run` starts one parity process per scenario. The process
quits by itself when the scenario ends; it reads only the fixture and writes only into the evidence
folder. A fresh process is an empty data dir: all state comes from the fixture.

## Doctor

Run it first, and again whenever anything looks wrong. It is read-only.

```sh
uv run .agents/skills/verify-prism/scripts/verify.py doctor
```

It checks: the exe exists and is newer than every source file (else rebuild), the journeys and
fixtures parse, no parity process from an earlier run of this helper is left, the evidence folder is
writable. It lists every `prism.exe` that runs, and marks the owner's launcher "never stop it".
`doctor: ready` is the go signal.

## Drive

```sh
H=.agents/skills/verify-prism/scripts/verify.py
uv run $H list                                   # scenarios, their fixture and captures
uv run $H run smoke                              # one scenario
uv run $H run app-search-launch --expect 'launch_app:id=c:\windows\system32\notepad.exe|'
uv run $H run app-search-escape --forbid launch_app
```

- `--expect CMD` passes when a call with that command was recorded. `--expect 'CMD:dotted.path=value'`
  also compares one argument (`save_state:state.settings.theme=light`, list items by index:
  `save_state:state.history.0.id=calc::96`). `--forbid` is the reverse. Repeat them as needed.
- A run fails on: a non-zero exit, a panic or `parity:` error line, a timeout (60 s, `--timeout`), a
  missing or blank capture, a missing calls file, an unmet `--expect` or `--forbid`, or a change of the
  owner's `%APPDATA%\app.prism.launcher\prism.json` or `apps.json` during the run.
- Then look at the captures with the Read tool. A PASS only says the run finished; the capture is
  where you check what the user sees.

### Journeys and fixtures

Journeys are in `.agents/skills/verify-prism/journeys.json`, one object per scenario:
`{"name", "fixture", "steps"}`. `fixture` names a file in `fixtures/` (`base`: populated data;
`empty`: no apps, no history, file index still indexing; `rtl`: `base` with Hebrew and Arabic names). Add a scenario for a new proof; keep the
existing ones stable, the feature map names them.

A scenario can have `"dpi": 144`: the window then gets the display scale (96 = 100%, 144 = 150%) as Windows sends
it. Click points stay physical pixels.

`key-during-slow-frames` proves GPUI patch 47 only with its test hook, in a debug build:
`PRISM_TEST_SLOW_FRAMES=20 uv run $H run key-during-slow-frames` (each frame takes 20 ms longer than it needs, so the
next one is always due). `output.log` must show two lines `late key 'down' waited` of less than 200 ms. Without the
patch the key waits for as long as the spinner turns, the app cannot quit, and the run ends with a timeout.

Steps (all from `parity.rs`):

| Step | Effect |
|---|---|
| `{"open": true}` | Opens the palette (the same event as the shortcut). Follow it with `{"wait": 600}`. |
| `{"type": "text"}` | One key stroke per character into the focused element. |
| `{"key": "spec"}` | One GPUI key stroke with its release: `enter`, `escape`, `down`, `up`, `tab`, `shift-tab`, `menu`, `shift-f10`, `ctrl-backspace`, `ctrl-=`, `ctrl-0`, `end`. |
| `{"click": [x, y]}`, `"button": "right"` | Left or right click at client pixels. |
| `{"move": [x, y]}`, `{"down": [x, y]}`, `{"up": [x, y]}` | Hover and drags. |
| `{"wheel": [x, y, deltaY]}`, `"ctrl": true` | Wheel; 100 = one notch down. `"times": 90, "every": 15` repeats it as a touchpad does. |
| `{"wait": ms}` | Lets timers and animations finish. |
| `{"late_key": "down", "after": 200}` | Presses a key from a `WM_TIMER`, which waits behind all posted messages, as the real keyboard does. Prints how long it waited. |
| `{"modal_loop": 800}` | Runs a message loop of its own for this long, as a dialog or a drag does. |
| `{"dpi": 144}` | The display gets another scale while the window is open (96 = 100%). |
| `{"capture": "name"}` | Waits 120 ms, writes `name.png`. |
| `{"info": true}` | Prints window, client and GPUI bounds to `output.log` (use it when clicks miss). |

Prefer keys over clicks: keys do not depend on layout. Clicks are client pixels of the 640 x 620
window that the `base` fixture sets (`width: 640`, `viewZoom: 100`). Known click points: settings
gear `[593, 44]`; in the settings sheet: theme Light `[568, 171]`, System `[372, 171]`, third
accent (mint) `[397, 269]`, close X `[612, 34]`; footer power button `[604, 598]`.
A click point that misses changes nothing, and the run still passes: always check the capture or
`--expect` the call.

### Fixture data (base)

Apps: Notepad, Spotify (packaged), Paint, Calculator, Task Manager, Character Map, Command Prompt,
Windows PowerShell, Visual Studio Code, and one very long name (`contoso`). Pinned: Notepad,
Spotify. Recent: Command Prompt, `report.pdf`. Files answer only these queries: `report` (6 rows),
`C:\Users\demo\` (path browse). Windows actions: `display`, `lock`. Power plans: `power`. Any other
query gets no files and no actions: that is the fixture, not a bug.

## Evidence

Each run writes `target/verify/runs/<stamp>/`:

- `<scenario>/<capture>.png`: what the user sees, at each step that captures.
- `<scenario>/<scenario>.calls.json`: every recorded backend and window call, in order.
- `<scenario>/summary.json`: command line, exit code, captures, call list, problems.
- `<scenario>/output.log`: the app's stdout and stderr.
- `run.json`: the scenarios, pass or fail, and the owner-data check.

Proof standards:

- Drive the user path: open, type, keys, clicks. Do not call state setters or edit the fixture to
  reach a state the user cannot reach.
- Capture the state before and after the action, not only the end screen.
- Prove side effects with the calls file (`--expect`): a launch is `launch_app`, a file open
  `open_path`, a copy `plugin:clipboard-manager|write_text`, a persisted change `save_state`.
- The fixture is the only mock, and it sits on the real production boundary (`lib/bridge.rs`): every
  backend call goes through it. Do not claim a backend behavior (real search ranking, real launch)
  from a parity run.
- Report the run folder and the scenario names with the result.

## Cleanup

```sh
uv run .agents/skills/verify-prism/scripts/verify.py clean
```

It stops only parity processes that this helper started and that still run (the pid in
`target/verify/active.json` and the same exe path), then removes `target/verify/scratch`. It never
stops a process by name, never touches the owner's Prism, and never deletes `target/verify/runs`.
Delete old runs by hand only when the owner asks.

## Feature map

`features/README.md` indexes one file per user-facing feature: its states, its user entry points, the
scenarios that drive it, and the observable pass conditions. Read the feature file before you verify
that feature. When you add or change a user-visible behavior, update its feature file and its
journeys in the same change.

## Beyond parity (host integration)

These need the real launcher and real Windows side effects. Ask the owner before each session: they
stop the owner's Prism, and they have real effects.

- `uv run oploop/bench/functest.py list` / `run [test ...]`: launches, context menu, settings,
  taskbar settings, global hotkey, single instance, Quit, on a real build. Read
  `oploop/bench/README.md` first (safety rules, restore steps).
- `uv run oploop/bench/probe.py gpui`: smoke of the real palette (open, type, clear, close, PNGs).
- Backend behavior (search ranking, intents, calculator rules): `cargo test -p prism-core`.
- After any desktop run, check that `explorer.exe` still runs. A bench must stop only processes it
  started.
