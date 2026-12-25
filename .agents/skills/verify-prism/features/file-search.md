# File search

Typing a name also searches the local file index and shows Files & Folders rows with their parent
folder. Typing a folder path that ends with `\` browses that folder (Folder Contents). Enter opens
the selected file or folder and adds it to Recent. Before the first index finishes, the list shows
"Searching local files..." and the footer shows "indexing files".

## Sub-features

- `file-results`: `report` shows 6 rows (files and the `Reports` folder) with parent paths.
- `file-select-open`: Down then Enter records `open_path` for the second row.
- `file-drag`: a drag from anywhere on a file row starts the native file drag; a plain click opens the file.
- `file-path-text`: a path that does not fit loses its middle folders and keeps the drive and the last ones.
- `file-path-browse`: `C:\Users\demo\` shows Folder Contents only: Enter opens what the path names.
- `file-exact-name`: a file of exactly the typed name goes above weak matches of other sections, and
  below every row that starts a word with the query, so late file results do not move a real match.
- `file-gone`: the rows show at once, and a row whose file is gone leaves the list when its check says so.
- `file-old-reply`: the reply for an older text never shows.
- `file-right-to-left`: Hebrew and Arabic names read from the right, also in the search field and in messages.
- `file-indexing`: with the index not ready, the search shows the indexing placeholder.
- States not reached: a search error, thumbnails (the fixture has none), many pages of results.

## How to get to it (user POV)

- Open Prism and type part of a file name, or a path such as `C:\Users\demo\`.

## Driving it with verify.py

Preconditions: `doctor: ready`.

- **Results and open.** Run `run file-search-open --expect 'open_path:path=C:\Users\demo\Documents\report-final.docx'
  --expect 'save_state:state.history.0.id=file::f::C:\Users\demo\Documents\report-final.docx'`.
  `file-results.png` shows `report.pdf` selected with the drag grip, then `report-final.docx`,
  `Reports` (folder icon), `report-data.xlsx`, `setup-report.exe`, `build-report.ps1`.
  `file-second.png` shows `report-final.docx` selected.
- **Drag.** Run `run file-row-drag --expect start_file_drag --forbid open_path`.
- **Late files.** Run `run late-files-keep-selection --expect 'execute_action:id=settings.ghosts' --forbid open_path`
  (fixture `late-files`: the rows come 900 ms after the others). Down selects "Show host names"; the file `hosts`
  then goes first, and the highlight and Enter stay on "Show host names".
- **Gone file.** Run `run file-gone-row --expect 'open_path:path=C:\Users\demo\Documents\ledger-2026.xlsx'`.
  The answer for `ledger` has `ledger-old.xlsx` first, which is in `goneFiles` of the fixture. The
  capture shows the other two rows, and Enter opens the first of them.
- **Old reply.** Run `run file-old-reply`. The rows for `ho` come while `hosts` is typed. Neither
  capture shows `only-for-ho.txt`; `after-the-new-reply.png` shows the file `hosts`.
- **Hebrew and Arabic.** Run `run rtl-names rtl-names-150 rtl-field rtl-toast` (fixture `rtl`, which answers `דוח` and
  `تقرير`). In `hebrew.png` the row `דוח 2026 final.pdf` shows, from the left: 2026, the Hebrew word, final.pdf.
  `(דוח) [סופי]` has each bracket around its word. The long name ends in "..." at the right end, as Windows draws it.
  In `arabic.png` the letters join and the marks sit on their letters. `rtl-field`: `word-selected` and
  `selected-in-hebrew` show the last word and its last two letters, at the left end of the Hebrew text;
  `selected-both-ways` has two parts with one free letter between them; the `ב` is one letter in from the left, the
  `1` where the click was. The positions are proven against DirectWrite in `crates/prism-ui/tests/bidi_text.rs`.
- **Marks and long paths.** Run `run thai-marks toast-long-path` (fixture `rtl`). In the Thai names each tone mark is above
  its vowel, not in it. The path in the toast wraps inside the toast, and its lines start below the title.
- **Path browse.** Run `run file-search-path --forbid open_path`. `path-browse.png` shows
  Folder Contents (Desktop, Documents, `notes.txt`) and no Quick Access rows.
- **Indexing.** Run `run file-search-indexing` (fixture `empty`). `indexing.png` shows "Searching
  local files..." and "The first file index finishes in the background".

## Gotchas

- The fixture answers only the queries in its `files` map, keyed by the trimmed, lowercased query
  (`report`, `c:\users\demo\`). Other queries return no files.
- In `journeys.json`, a backslash in a `type` string is written `\\`.
- Real ranking and paging come from the backend; prove them with the judge, not with parity.
