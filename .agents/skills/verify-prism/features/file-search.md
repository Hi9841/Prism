# File search

Typing a name also searches the local file index and shows FILES & FOLDERS rows with their parent
folder. Typing a folder path that ends with `\` browses that folder (FOLDER CONTENTS). Enter opens
the selected file or folder and adds it to Recent. Before the first index finishes, the list shows
"Searching local files..." and the footer shows "indexing files".

## Sub-features

- `file-results`: `report` shows 6 rows (files and the `Reports` folder) with parent paths.
- `file-select-open`: Down then Enter records `open_path` for the second row.
- `file-drag`: a drag from anywhere on a file row starts the native file drag; a plain click opens the file.
- `file-path-text`: a path that does not fit loses its middle folders and keeps the drive and the last ones.
- `file-path-browse`: `C:\Users\demo\` shows matching Quick Access folders and FOLDER CONTENTS.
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
- **Path browse.** Run `run file-search-path --forbid open_path`. `path-browse.png` shows QUICK
  ACCESS (Music, Desktop, Pictures) and FOLDER CONTENTS (Desktop, Documents, `notes.txt`).
- **Indexing.** Run `run file-search-indexing` (fixture `empty`). `indexing.png` shows "Searching
  local files..." and "The first file index finishes in the background".

## Gotchas

- The fixture answers only the queries in its `files` map, keyed by the trimmed, lowercased query
  (`report`, `c:\users\demo\`). Other queries return no files.
- In `journeys.json`, a backslash in a `type` string is written `\\`.
- Real ranking and paging come from the backend; prove them with the judge, not with parity.
