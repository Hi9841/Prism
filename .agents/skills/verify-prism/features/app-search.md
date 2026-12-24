# App search

Typing in the search field filters the installed apps and shows them under Apps. A name, its start,
a word in it, its initials (`tm`), its words in any order, and a name with a typing error all match
(`crates/prism-core/src/query/score.rs` has the table). The section with the best match goes first.
Enter launches the selected app, hides the palette, and adds it to Recent. Escape clears the query.

## Sub-features

- `app-match`: a partial name (`note`, `spo`) shows the matching app first and selected.
- `app-launch-desktop`: Enter on a desktop app records `launch_app` with its app id.
- `app-launch-packaged`: Enter on a packaged (Store) app records `launch_app` with its AUMID.
- `app-clear`: with text in the field, an X takes the place of the shortcut; it clears the field and keeps the focus.
- `app-escape`: Escape with text clears the field and shows the home list; nothing launches.
- `app-nomatch`: a query with no match shows No Local Matches and a `Copy "<query>"` row.
- `app-overflow`: a very long app name ends with an ellipsis and does not push the pin button out.

## How to get to it (user POV)

- Open Prism and type part of an app name. Use Down/Up to choose, Enter to launch.

## Driving it with verify.py

Preconditions: `doctor: ready`; fixture `base`.

- **Match and launch.** Run `run app-search-launch --expect 'launch_app:id=c:\windows\system32\notepad.exe|'
  --expect 'save_state:state.history.0.title=Notepad'`. `typed-note.png` shows Apps with Notepad
  selected.
- **Packaged app.** Run `run app-search-packaged --expect 'launch_app:id=SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify'`.
  `typed-spo.png` shows Spotify selected.
- **Escape.** Run `run app-search-escape --forbid launch_app`. `before-escape.png` shows `spo` and
  Spotify; `after-escape.png` shows the empty field and the home list.
- **Clear button.** Run `run clear-button --forbid launch_app`. `typed-after-clear.png` shows `note` and Notepad.
- **No match.** Run `run app-search-nomatch --forbid launch_app`. `no-match.png` shows No Local
  Matches and `Copy "zzqx"` with "Enter to copy".
- **Long name.** Run `run app-search-overflow`. `long-name.png` shows the Contoso name cut with an
  ellipsis and the pin icon still inside the row.

## Gotchas

- Desktop app ids are lowercase paths that end with `|`; quote the `--expect` value in single quotes.
- Parity does not launch anything. A real launch (focus, the app window) needs `functest.py`.
- `type` sends one key stroke per character; wait 400 ms before a capture so the results settle.
