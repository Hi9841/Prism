# Home sections

When the palette opens with an empty search field, it shows the home list: Pinned, Recent, Quick
Access and the app collections, in the saved section order. The first row is selected; the arrow keys
move the selection and Enter opens the selected row.

## Sub-features

- `home-populated`: all sections show with their headers; the list scrolls.
- `home-select`: Down and Up move the highlight; Enter opens the row and hides the palette.
- `home-focus`: a press on a row, a header, or empty space leaves the keyboard in the search field.
- `home-page`: Page Up and Page Down move the selection by 8 rows.
- `home-rows-meet`: a press between two row highlights runs one of the two rows.
- `home-empty`: with no data, a "Start typing to search" placeholder shows, and the footer shows
  "indexing files" while the index is not ready.
- States not reachable in parity: the loading state before apps arrive (the fixture answers at once).

## How to get to it (user POV)

- Open Prism (Win key or the shortcut). The search field is empty and focused.
- Scroll with the wheel, or use Down/Up.

## Driving it with verify.py

Preconditions: `doctor: ready`.

- **Populated.** Run `run home-populated`. `home-top.png` shows PINNED (Notepad, Spotify), RECENT
  (Command Prompt, `report.pdf`), QUICK ACCESS (Home, Desktop, Downloads), with Notepad highlighted.
  `home-scrolled.png` shows rows further down (the scroll moved).
- **Keyboard select.** Run `run home-keyboard --expect 'launch_app:id=c:\windows\system32\cmd.exe|'
  --expect 'save_state:state.history.0.id=app::c:\windows\system32\cmd.exe|'`. `home-third-row.png`
  shows Command Prompt highlighted (two Down presses from Notepad). The calls show `launch_app`,
  `hide_palette`, then `save_state` with Command Prompt first in history.
- **Focus.** Run `run focus-after-row-click focus-after-header-click`. The first capture shows `12*8+1` and 97; the
  second shows `note` in the field and Notepad.
- **Rows meet.** Run `run row-gap-click --expect launch_app` (y 159 lies between the first two highlights).
- **Page keys.** Run `run page-keys`.
- **Empty.** Run `run home-empty`. `home-empty.png` shows "Start typing to search" and the footer
  "indexing files".

## Gotchas

- The first row starts selected, so two Down presses select the third row, not the second.
- A capture after `hide_palette` shows a hidden window; capture before the Enter.
- The wheel step `[x, y, 600]` is six notches; small values may not move the list.
