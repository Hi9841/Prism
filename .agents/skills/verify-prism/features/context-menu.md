# Context menu

Each result row has a context menu. Apps show Open, Run as administrator, Open location, Copy as
path, Pin to taskbar, Properties. Files show Open, Open location, Copy as path, Properties (plus Run
as administrator for scripts and executables). Escape or a click away closes it.

## Sub-features

- `menu-keys`: Shift+F10 or the Menu key opens the menu for the selected row, with Open focused.
- `menu-close`: Escape closes the menu and keeps the query and the results.
- `menu-admin`: Down then Enter on an app runs Run as administrator.
- `menu-shortcuts`: Ctrl+Shift+Enter (administrator), Ctrl+Enter (location), Ctrl+Shift+C (path) and Alt+Enter
  (Properties) work on the selected row, and the menu shows them.
- `menu-items`: the items depend on the row type (app vs. `.pdf` file).

## How to get to it (user POV)

- Select a row and press Shift+F10 or the Menu key, or right-click the row.

## Driving it with verify.py

Preconditions: `doctor: ready`; fixture `base`.

- **File menu by keys.** Run `run context-menu-keys --forbid open_path`. `menu-open.png` shows the
  menu next to `report.pdf` with Open, Open location, Copy as path, Properties. `menu-closed.png`
  shows the results without the menu.
- **Shortcuts.** Run `run menu-shortcuts --expect open_path_location --expect 'plugin:clipboard-manager|write_text'
  --expect show_path_properties --forbid open_path`.
- **Run as administrator.** Run `run context-menu-admin --expect 'launch_app_as_admin:id=c:\windows\system32\notepad.exe|'
  --forbid launch_app`. `menu-app.png` shows the six app items; `menu-app-down.png` shows Run as
  administrator highlighted. The calls show `is_pinned_to_taskbar` (to label the pin item) before
  the launch.

## Gotchas

- `--forbid launch_app` matches only that exact command; `launch_app_as_admin` is a different one.
- Parity does not show the UAC prompt; the real elevation needs `functest.py` and owner approval.
- Right-click needs a click point (`"button": "right"`); prefer `shift-f10`.
