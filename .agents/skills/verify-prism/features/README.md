# Prism verification map

This directory is the maintained source for verifying the user-facing behavior of the Prism palette.
Read this index before you drive the app, then use the matching feature file as the recipe.

## Baseline preconditions

- Repo root is the working directory, in Git Bash, with `TMP`/`TEMP` set to `target/tmp`.
- `target/debug/prism.exe` is built from the current tree (`cargo build -p prism-app`).
- `uv run .agents/skills/verify-prism/scripts/verify.py doctor` prints `doctor: ready`.
- Each scenario starts a fresh parity process on its fixture: `base` (populated) or `empty`
  (no apps, no history, file index still indexing). No state carries over between scenarios.
- Never drive the owner's running Prism from these recipes. Parity runs do not touch it.

## Driving conventions

- `run` means `uv run .agents/skills/verify-prism/scripts/verify.py run`.
- Prefer key strokes over clicks. Click points are client pixels of the 640 x 620 `base` window.
- Each journey opens the palette, waits 600 ms, then acts. Copy that start for new journeys.
- Treat names in backticks as literal (query text, call names, argument values).

## Proof and skip reporting

- Capture the state before and after the action; read the PNGs, a PASS alone is not proof.
- Prove side effects with `--expect` on the recorded calls; prove the absence of one with `--forbid`.
- Record the run folder (`target/verify/runs/<stamp>`), the scenario, and the sub-feature IDs.
- A state that the fixture cannot reach is a gap: report it with the reason, do not edit the
  fixture into an impossible state to pass.
- Host behavior (real launch, Win key, tray, taskbar) is not proven by parity. Say so in the report.

## Feature entry contract

Each feature file starts with an H1 title and one paragraph on the user-visible behavior, then four
H2 sections in this order: `Sub-features`, `How to get to it (user POV)`, `Driving it with
verify.py`, `Gotchas`.

## Features

- [Home sections](./home.md): pinned, recent, quick access, apps, keyboard selection, empty state.
- [App search](./app-search.md): typing a name, launching desktop and packaged apps, escape, no match, long names.
- [File search](./file-search.md): file and folder results, path browsing, open, the indexing state.
- [Calculator and copy](./calculator.md): inline results and copy to the clipboard.
- [Context menu](./context-menu.md): the row menu by key and mouse, run as administrator.
- [Settings sheet](./settings.md): open and close, theme, accent, persisted with `save_state`.
- [Windows tools and power](./windows-tools.md): Windows Settings actions, power plans, the power menu.
