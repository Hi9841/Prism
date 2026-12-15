# Calculator and copy

A math expression shows its result under CALCULATOR. Enter copies the result to the clipboard,
shows a "Copied to clipboard" toast, and adds the calculation to Recent. A query with no match offers
to copy the query text.

## Sub-features

- `calc-result`: `12*8` shows `96` with "Copy result to clipboard".
- `calc-copy`: Enter writes `96` to the clipboard and shows the toast; the palette stays open.
- `nomatch-copy`: Enter on `Copy "<query>"` writes the query text (see app-search `app-nomatch`).

## How to get to it (user POV)

- Open Prism and type an expression, then press Enter.

## Driving it with verify.py

Preconditions: `doctor: ready`; fixture `base`.

- **Result and copy.** Run `run calculator-copy --expect 'plugin:clipboard-manager|write_text:text=96'
  --expect 'save_state:state.history.0.id=calc::96' --forbid hide_palette`. `calc-result.png` shows
  CALCULATOR, `96`, "Enter to copy". `calc-copied.png` shows the toast "Copied to clipboard 96".

## Gotchas

- Parity never writes the real clipboard. The `write_text` call is the proof; do not read the
  clipboard after a run.
- The `|` in `plugin:clipboard-manager|write_text` is part of the call name; quote the argument.
