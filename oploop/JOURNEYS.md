# Prism benchmark journeys

The bench compares release builds of `crates/prism-app` on the same Windows machine. The original
React/Tauri app left the repo after 1.0.11; its measurements remain in `results/`.

The bench starts each build from a copy in `%LOCALAPPDATA%\PrismGpuiE2E\<app>\prism.exe`, with
`--autostart` (hidden start). The builds use the same app data.
Only one Prism runs at a time. The commands are in `bench/README.md`.

## Common rules

### Input

- **Input.** The bench sends input only to the palette with `PostMessage`. It sends no global input.
  The keys are `WM_CHAR` for text and `WM_KEYDOWN`/`WM_KEYUP` for Escape. The bench never sends Enter.
  The target is the palette window (class `Zed::Window`).
- **Activation.** The bench signals `Local\PrismGpuiActivate`, as a second launch does.
### Frames and time

- **Frames.** The bench reads the palette with `PrintWindow(PW_RENDERFULLCONTENT)` about every 7 ms.
  This is the content that DWM has for the window. Windows behind the palette and the mouse pointer do not change it.
  A hidden palette reads as a blank (all zero) frame.
- **Change.** A frame changed when pixels changed by more than 24 levels and the changed columns are 8 px wide or more.
  The rule ignores the text caret, which blinks (1 px wide). The bench compares frames at half resolution.
- **Resolution.** The capture interval is the time resolution: about 7 ms.
- **Clock.** All times are `QueryPerformanceCounter` time in the bench process.
### Sessions

- **Backend share.** With `--trace --out`, each build writes timing events to `PRISM_PERF_LOG`.
  The bench keeps the events inside each measurement (`palette_toggle`, `palette_present`, `query_phase1`, `search_files`).
- **Order.** The bench interleaves builds in the order from `--apps`, with two blocks by default.
  The spread of the block medians shows the drift between sessions.
- **Readiness.** After a start, the bench waits at least 20 s. Then it waits until the process tree uses less than 3% of one core for 3 s.

## J2: open latency

The time from the activation signal to the painted palette.

| Point | Definition |
|---|---|
| Start | Immediately before the bench sends the activation signal. |
| Window visible | The first poll where `IsWindowVisible` is true and DWM does not cloak the window. |
| First painted frame | The first `PrintWindow` frame that is not blank. This is the first frame of the open animation. |
| Settled frame | The last frame that is different from the frame before it, when no change follows for 700 ms. The open animation and late rows are complete at this point. |

- Each run starts with a hidden palette and an empty query.
- After each run, the bench sends Escape and waits until the window is hidden, plus 600 ms.
- Run 1 of each session is the first open after the start ("first open after start"). The other runs are "warm".
- The bench also records if the palette window has the foreground after the open.
- Default: 20 runs per build, split across two sessions. The first open of each session is cold.

## J3: type latency

The time from the posted keys to the painted result rows, for each query in the fixed list.

| Point | Definition |
|---|---|
| Start | Immediately before the bench posts the `WM_CHAR` messages of the query. The bench posts all characters of the query at the same time, as a fast paste. |
| First changed frame | The first frame that is different from the reference frame (the palette with an empty query). Usually the input box shows the query in this frame. |
| Rows done | The last change before the first quiet gap of 300 ms (`compare.py`, from the change list). Late changes, such as a thumbnail arriving after the gap, do not move this point. This is the main J3 measure. |
| Settled frame | The last frame that is different from the frame before it, when no change follows for 1000 ms (limit 5 s). Late changes move this point. |

- The palette stays open. Before each query, the query is empty and the frame does not change for 400 ms.
- After each query, the bench sends one Escape. Escape clears the query and does not close the palette.
- Queries (13): `c`, `ch`, `chrome`, `notepad`, `uac`, `settings`, `calc`, `2+2*3`, `crhome` (typo),
  `HyperType-snippets.json`, `apply_rose_pine_moon_accent.ps1`, `problem solving practice.excalidraw`
  (three files in `%USERPROFILE%\Documents`), and `C:\Windows\` (path).
- Default: 20 reps for each query and build, split across two sessions.

## J4: resources

The resource use of the full process tree.

| Point | Definition |
|---|---|
| After start | 60 s after the start, hidden, no input. |
| Hidden idle | 60 s more, hidden, no input. The CPU time of this period is the idle CPU. |
| After cycles | 20 cycles of: open, wait until the frame does not change for 300 ms, type `chrome`, wait 500 ms, Escape until hidden. Then 60 s hidden idle. |

- Measures: private bytes (`PrivateUsage`), working set, handle count, thread count, process count, CPU time (user + kernel).
- A leak shows as private bytes or handles that increase across the 20 cycles.
- Default: 3 runs per build, interleaved in `--apps` order.

## J5: historical search comparison

J5 compared the visible J3 results against the original React/Tauri app. This comparison is no longer
runnable. Use the behavior judge and parity journeys for correctness checks now.

- The bench keeps the settled frame of the first 2 reps of each query in each session (8 frames for each app and query).
- `report.py` finds the text boxes in the union of all the frames of one query. Then it reads the same box in each frame with Windows OCR (`Windows.Media.Ocr`).
- J5 does not compare the search box (the top 80 px). The search box only shows the query, and J3 measures it. The blinking caret in it makes OCR errors.
- For each box, it compares the GPUI text with the Tauri text:
  - `same`: equal after normalization (case, spaces, ellipsis).
  - `ocr-noise`: 90% similar or more. OCR reads the same text in two different ways.
  - `truncated`: one text is the start of the other. The two apps cut long text at a different point.
  - `different`, `only gpui`, `only tauri`: the text is not the same.
- `report.py` also writes `frames/pair-qNN.png` (GPUI left, Tauri right) for each query.
- OCR can make errors. A person must examine each reported difference on the side-by-side PNG. The results file gives only the differences that a person examined.

## Limits

- The machine is in use. Other processes (for example other agents, builds, and parity runs) add noise. Each row records the machine CPU load before the measurement.
- The apps share the owner's app data. Dynamic sections (open windows, recent items) can change between sessions.
- The GPUI palette did not take the foreground on this activation path (see the results). Typed keys still arrive, because the bench posts them to the window.
- PrintWindow sees the frame that DWM has. It does not see the time that the monitor shows the frame (no display latency).

## Session H journeys (2026-11-14), on the agent desktop

| ID | Journey | Start | End | Where |
|---|---|---|---|---|
| H1 | Win key to palette | `SendInput` VK_LWIN down+up in the guest | first non-blank `PrintWindow` frame of the palette; also "settled" as J2 | guest |
| H1t | Win key tail | as H1, at 2, 5, 10, 20, 40 s after a start, and after `EmptyWorkingSet` of the hidden app | as H1 | guest |
| H2 | Win key to choice | Win key, type a query, Enter | palette hidden and the target window shown | guest |
| H2c | Close | Escape or a second Win key with the palette open | palette hidden (not visible, not cloaked) | guest |
| H3 | First index of a tree | `catalog_sweep` on an empty catalog, fixed root | JSON summary: wall ms, CPU ms, entries, bytes read/written | host, headless |
| H4 | Every state | `functest.py` + a screenshot of each state | defects found (count), all tests pass | guest |
