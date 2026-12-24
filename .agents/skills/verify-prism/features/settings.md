# Settings sheet

The gear button in the search field opens the settings sheet over the palette: appearance
(theme, accent, background, window width, view zoom), taskbar, behavior (shortcut, keep on top,
quick access, collections, recent), about (quit), and reset. Each change applies at once and is
saved. Escape, the X, or a click on the dimmed palette closes the sheet.

## Sub-features

- `settings-open`: the gear opens the sheet; the palette behind it dims.
- `settings-close`: Escape and the X close the sheet without a save.
- `settings-theme`: Light and System change the theme and save it.
- `settings-accent`: an accent dot changes the highlight color and saves it.
- `settings-width`: Small, Medium and Large change the window width and save it.
- `settings-delete`: deleting a collection takes two presses. Escape, another key or a press
  elsewhere cancels, and a double click only asks.
- `settings-clear-recent`: Clear empties the recent items, shows a toast, and is off on an empty list.
- `settings-reset`: Reset asks in its own row (Cancel, Reset now). Escape cancels the question first.
- Not yet mapped: view zoom, taskbar, shortcut, quick access, adding to a collection, quit. The
  old click points for these are in git history (`gpui/migration/parity/ux-scenarios.json` at
  `503a5d9b^`); prove each one before you add it.

## How to get to it (user POV)

- Open Prism and click the gear (sliders icon) at the right of the search field.

## Driving it with verify.py

Preconditions: `doctor: ready`; fixture `base` (theme dark, accent iris, width 640).

- **Open and Escape.** Run `run settings-open-close --forbid save_state`. `settings-open.png` shows
  the "Settings" sheet with Appearance on Dark. `settings-closed.png` shows the home list.
- **Close with X.** Run `run settings-close-x --forbid save_state`. `closed-by-x.png` shows the
  home list.
- **Light theme.** Run `run settings-theme-light --expect 'save_state:state.settings.theme=light'`.
  `theme-light.png` shows the light palette.
- **System theme.** Run `run settings-theme-system --expect 'save_state:state.settings.theme=system'`.
- **Accent.** Run `run settings-accent --expect 'save_state:state.settings.accent=mint'
  --expect 'set_osd_accent:accent=mint'`. `accent-changed.png` shows the mint highlight.

- **Width.** Run `run settings-width --expect 'save_state:state.settings.width=720'
  --expect 'set_window_width:width=720'`.
- **Delete, cancelled.** Run `run settings-delete-cancel --forbid save_state`. `delete-ask.png` shows
  a red "Delete?" button; `delete-cancelled.png` shows the sheet still open with the collection.
- **Delete.** Run `run settings-delete-collection --expect save_state`. `deleted.png` shows no
  collection; `sheet-closed.png` shows that Escape still closes the sheet after the deletion.
- **Clear recent.** Run `run settings-clear-recent --expect save_state`.
  `cleared.png` shows the toast "Recent items cleared" and a dimmed Clear button.
- **Reset.** Run `run settings-reset --expect 'save_state:state.settings.width=640'
  --expect set_shortcut`. `reset-ask.png` shows "This cannot be undone." with Cancel and Reset now;
  `reset-done.png` shows the toast "Settings reset".

## Gotchas

- Lower controls are reached with Shift+Tab from the Close button, which has the focus on open: Reset 1,
  Quit 2, Clear 3, then the last collection (its apps, "Add apps", delete).
- Hover does not show off-screen: Windows reports that the pointer left the parked window.
- An off-screen window can present its last frame late on a busy PC. If a capture shows a half-done
  fade, capture again.

- The gear has no key binding; it needs the click `[593, 44]`.
- Click points are for width 640 and zoom 100. A journey that changes width or zoom moves every
  later point; capture after each click.
- The fixture's `systemTheme` is dark, so System looks like Dark: prove it with the saved value.
