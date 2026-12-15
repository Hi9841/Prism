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
- Not yet mapped: width, view zoom, taskbar, shortcut, quick access, collections, reset, quit. The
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

## Gotchas

- The gear has no key binding; it needs the click `[593, 44]`.
- Click points are for width 640 and zoom 100. A journey that changes width or zoom moves every
  later point; capture after each click.
- The fixture's `systemTheme` is dark, so System looks like Dark: prove it with the saved value.
