# OpLoop ledger: Prism GPUI port

## Workspace

- Baseline: `C:\Users\hi\Prism-parity-baseline` (git worktree, detached) at `11dc8f9` (release 1.0.10).
- Work: `C:\Users\hi\Prism`, uncommitted on `main` at loop start (the 2026-10-27 parity re-check, the
  `prism-core` move into `gpui/`, and the design fixes). They go to a branch as the loop's first commit.
- Machine: AMD Ryzen 9 7950X3D (32 logical), 31.6 GB RAM, NVIDIA RTX 4090, Windows 11 Pro 26200.
- Runtime: rustc 1.98.1, Bun 1.3.14, gpui 0.2.2 vendored (`vendor/gpui`, patches 1-9).
- The spec: the original React/Tauri app at the repo root. It stays unchanged.

## Correctness floor

| Check | Command (from the repo root, with `TMP`/`TEMP` set to `target/tmp`) | Baseline result | Current result |
|---|---|---|---|
| Judge vs original | `bun migration/judge/judge.mjs` | 244/277 (33 stale goldens, see RULEBOOK 2026-10-27) | 277/277 |
| Judge vs port | `PRISM_ADAPTER_CMD=target/debug/prism-judge.exe bun migration/judge/judge.mjs` | 244/277 (same 33, identical output) | 277/277 |
| Judge sensitivity | `bun migration/judge/mutate.mjs` | 24/26 (2 patterns did not match CRLF) | 26/26 |
| Typecheck | `cargo check --workspace --all-targets` | pass | pass |
| Backend tests | removed 2026-10-27 (owner: no unit tests) | 246 tests (HANDOFF) | n/a |
| Lint (JS) | `bunx oxlint <changed files>` | n/a | 0 problems |

## Journeys

| ID | Journey | Metric | Baseline (median, range, n) | Current | Change |
|---|---|---|---|---|---|
| J1a | UI parity, 33 captures (`bun migration/parity/run.mjs`) | mean / min score of 10 | 9.71 / 9.37 (context-menu); excl. menus 9.73 | 9.902 / 9.67 (context-menu); excl. menus 9.913 / 9.74 (zoom-80) | +0.192 (+0.183 excl. menus); the zoom captures also changed with the harness fix I-024 |
| J1b | UX parity, 37 scenarios (`--ux`) | passed, UX score | 36/37 (ux-context-keys, logged), 9.73 | 37/37, 10.0 | +1 scenario |
| J2 | Open latency (warm) | ms, activation to first painted frame | original 41 (p95 61, n=16) | GPUI 14 (p95 21) | -66%, p 1.5e-6 |
| J2b | First open after start | ms, first painted frame | original 204 (200-215, n=4) | GPUI 20 (19-22) | -90% |
| J3 | Type latency, 13 queries | ms, query shown / rows complete | original 20 / 69 (n=260) | GPUI 5 / 54 | 11 of 13 queries faster beyond noise; 2 equal |
| J4 | Resources | private MiB after start / after 20 cycles; CPU s first 60 s | original 498 / 601; 20.3 s; 7 processes | GPUI 401 / 433; 11.6 s; 1 process | -20% / -28% memory, -43% CPU |
| J5 | Search rows on the real catalog, 13 queries | differences | | 0 in sections, rows, order, subtitles | presentation only: no ellipsis on long text (I-013) |

Parity scorer noise: the same build gives the same score on a rerun (deterministic fixture, parked
window, PrintWindow capture); a +-0.01 change is at the noise floor of one capture.

## Iterations

### I-001 Design fixes from the static audit (V1-V5, S2, S5-S8, highlights, kbd radius, tnum, Oklab)

- Journey: J1a
- Profile: static CSS-vs-port audit (no pixel profile).
- Hypothesis: border-as-padding errors, missing highlights, and wrong easing cost points in settings,
  toast and zoom captures. Fixing them should raise those captures.
- Result: zoom-120 9.52 -> 9.57, zoom-80 9.65 -> 9.68, settings 9.78 -> 9.80; light-search 9.57 -> 9.54,
  keyboard-deep, search-files, search-settings -0.01.
- Pixel profile of the loss: the 40 px row icon tiles. With Oklab mixing, the low channel of the tile
  gradient drops far below the original (red 51 vs 72); the port's tile end colors were already off by
  about 13 levels in sRGB mode.
- Decision: KEEP the layout fixes; the tile Oklab change goes to I-004.

Parity profile after I-001 (`python -I oploop/parity/hotspots.py target/parity/run`): mean loss per
capture 0.287 = SSIM on edges 0.152 (53%), not-close on edges 0.083 (29%), SSIM on flat fills 0.049
(17%), not-close on flat 0.003. Text and icon edges are 82% of the gap. Top repeated region: the
right-aligned path text of file rows (x 448-576), about 0.025 per row in 8 captures; its ink ends 2 px
left of the original's (568 vs 570, centroid -1.9 px).

### I-002 Text width rounds up to 1/64 px, not 1 px

- Journey: J1a
- Profile: `vendor/gpui/src/elements/text.rs:419` `size.width.max(line_size.width).ceil()`.
- Hypothesis: GPUI rounds every text box up to a whole pixel; Blink rounds text width up to a
  LayoutUnit (1/64 px). Right-aligned and centered text moves left by up to 1 px. Rounding to 1/64 px
  should move the path text about 0.5-1 px right and raise the file-row captures by about 0.01 each.
- Test: judge 277/277; parity subset search-files, light-search, idle-scrolled, keyboard-deep,
  settings, zoom-120 against the I-001 run.
- Result: search-files 9.55 -> 9.58, light-search 9.54 -> 9.56, idle-scrolled 9.62 -> 9.66,
  keyboard-deep 9.56 -> 9.61, settings 9.80 -> 9.82, zoom-120 9.57 -> 9.57 (n=1 each; the scorer is
  deterministic). The hover-transition agent edited prism-ui during the run, so the next full run
  confirms it.
- Decision: KEEP (vendored patch 10).

### I-003 Fractional layout (taffy rounding off), probe

- Journey: J1a
- Profile: `vendor/gpui/src/taffy.rs:41` `taffy.enable_rounding()`: every box, and so every text origin,
  snaps to whole pixels. Blink keeps LayoutUnit (1/64 px) positions, snaps only box painting, and draws
  text at fractional x (4 sub-pixel positions, the same as GPUI's `SUBPIXEL_VARIANTS_X`).
- Hypothesis: whole-pixel text origins cost a large part of the 0.152 SSIM edge loss. A probe with
  rounding off (no paint snapping yet) shows the size: text should gain; 1 px borders and fills can
  lose sharpness. If the net is positive, patch 11 adds Blink-style paint snapping for quads.

### I-004 Outer shadows do not paint under their element (patch 12)

- Journey: J1a
- Profile: the 40 px row tiles in light-search (rows 330-369, x 21-60): port G/B 12-20 levels darker
  than the original at every sample. A model of the CSS gradient (145deg, Oklab, alpha 0.9 over the
  measured row color) matches the original within 1 level, so the interpolation is right (Oklab) and
  the darkening comes from somewhere else: `--shadow-tile` (black 40% + 30%) paints under the 90%
  opaque tile in GPUI, while CSS paints an outer box shadow only outside the border box.
- Hypothesis: cutting the element's rounded box out of its own shadow (shader `quad_sdf`) removes the
  darkening of every translucent element with an outer shadow (tiles, kbd, toast, menus) and should
  raise the light captures with tiles by about 0.02-0.04.
- Test: judge; full UI parity run.

### I-005 Glyph x to the nearest quarter pixel (patch 13)

- Journey: J1a
- Profile: `window.rs` `paint_glyph`: `floor(fract * 4)` picks the quarter below; Skia picks the
  nearest quarter. Text sits 1/8 px left of Chromium's on average.
- Hypothesis: rounding to the nearest quarter removes the bias and should raise text-heavy captures
  (settings-scroll-*, search-*) by about 0.005-0.01 each.

### I-003 result (probe, then patch 11)

- Probe (rounding off, no snapping): mean 9.70. Fractional text gained (light-search, search-files
  +0.10, keyboard-deep +0.08) and blurry box edges lost (settings-scroll-1 -0.11, settings -0.07).
- Patch 11 (`window.rs` `snap` / `snap_mask`: quads, shadow base boxes, SVG icons, images and clip
  masks snap each edge to a device pixel, as Blink's `PixelSnappedIntRect`; text keeps fractional x):
  mean 9.71 -> 9.74 (excluding the logged menus 9.73 -> 9.75), min 9.51 -> 9.52. Up: search-files +0.12,
  light-search +0.11, keyboard-deep +0.11, idle-scrolled +0.10, search-power +0.09,
  settings-scroll-3 +0.08. Down: settings-scroll-1 -0.05, idle-bottom -0.03, settings -0.02.
- Decision: KEEP (vendored patches 10 + 11). The settings losses go to I-006 (glyph row y).
- Result: mean 9.74 -> 9.74; settings, light-search, keyboard-deep +0.01; zoom-80 -0.04 (its loss is
  the scrollbar thumb and a 1 px row offset at zoom 80, not shadows; queued as its own item). Tile G/B
  now match the original at the start and middle (G 178/150 vs 171/151); the darkening is gone.
- Decision: KEEP (vendored patch 12; CSS rule, measured neutral-to-positive).

### I-007 CSS gradient line for angled gradients (patch 15)

- Journey: J1a
- Profile: after I-004 the tile is too light at the start (G 178 vs 171) and too dark at the end (124 vs
  131). `shaders.hlsl` `gradient_color` case 1 measures t over the box height for 145deg (40 px); CSS
  uses the gradient line |w sin a| + |h cos a| = 55.7 px. 90deg and 180deg gradients are the same in
  both, so only the angled tile and monogram gradients change.
- Hypothesis: the CSS gradient line makes the tile colors match within a few levels and should raise
  every capture with tiles by about 0.01-0.03.
- Result: mean 9.74 -> 9.74 (zoom-80 +0.04 back, four captures -0.01). Tile G/B now match within 1 level
  (170/238 vs 171/238 at the start, 131/205 vs 132/205 at the end).
- Decision: KEEP (vendored patch 15; the CSS rule, neutral on the mean, removes a visible color error).

### I-008 Unclipped Oklab gradient stops (queued)

- Profile: tile red is still low (60 vs 77 at the start, 34 vs 49 in the middle). Two tile ends are
  outside sRGB (azure end linear red -0.016, amber end blue -0.017). The port clips them in
  `theme::oklch` before the Oklab mix; Chromium mixes the real Oklab values and clips each pixel.
- Plan: a gradient color-space mode that takes Oklab stops as given (no sRGB round trip).

### I-009 Text gamma and contrast against Chromium (sweep)

- Journey: J1a
- Profile: 82% of the loss is on edges; the light theme port text has 12% more ink than Chromium's
  (dark theme +2%). GPUI applies Windows Terminal's alpha correction with the system DirectWrite gamma
  and grayscale enhanced contrast; Chromium applies Skia's mask gamma.
- Hypothesis: a gamma/contrast pair exists that matches Chromium's text weight in both themes and
  raises every text-heavy capture. Patch 16 adds `PRISM_TEXT_GAMMA` / `PRISM_TEXT_CONTRAST` overrides
  for the sweep (`oploop/parity/text_sweep.sh`, removed with patch 16).

### I-018 The shader's sRGB transfer helpers were swapped (patch 18)

- Profile: `shaders.hlsl` `srgb_to_linear` was `pow(c, 1/2.2)` and `linear_to_srgb` `pow(c, 2.2)`, but
  `hsla_to_rgba` returns sRGB-encoded values and the target is plain UNORM. So `srgb_to_oklab` encoded
  instead of decoding, and every "Oklab" mix ran on gamma-encoded values (an upstream gpui bug; the
  helpers are used only by the Oklab conversions).
- Change: the CSS Color 4 piecewise transfer functions, sign-extended; signed cube roots; a final clip.
- Result: mean 9.74 -> 9.74 (six captures +0.01, five -0.01: noise level). Tile red moved from too low
  to too high (82/64/42 vs 77/49/22), as predicted while the stops are still clipped (I-008).
- Decision: KEEP (vendored patch 18: a correctness fix; I-008 completes it).
- Result (sweep, 12 settings x 6 text-heavy captures, one build): every setting scores 9.662-9.673
  (gamma 1.0-2.2, contrast 0-1.0). The alpha correction is not the lever.
- Decision: REVERT (patch 16 removed; no gain for its code).

### I-006 Glyph row y rounds, not floors (patch 14), with I-008 (exact Oklab stops, patch 17)

- Profile: settings captures: the port's text sits about 1 px below the original's. With fractional
  layout (patch 11) a line can start between pixels; Skia rounds a horizontal glyph's y, GPUI floors it.
  The tile red channel is too high after patch 18 (82/64/42 vs 77/49/22) while the stops are clipped.
- Hypothesis: rounding y raises the settings captures; exact Oklab stops put the tile red within a few
  levels. The two touch different regions (text rows, 40 px tiles), so one run measures both.
- Result: mean 9.74 -> 9.70. Rounding y: search-settings +0.06, search-command +0.04, but the settings
  group -0.12 to -0.16 (settings, light-settings, settings-scroll-*), search-files/light-search -0.09.
  The settings text was already low, and rounding moves it lower. Tiles with exact Oklab stops now match
  within 1-2 levels in every channel (78/171/239 vs 77/171/238; 51/151/222 vs 49/151/221).
- Decision: REVERT patch 14 (floor stays, as patch 2 found). KEEP patch 17 (measured alone next).
- Patch 17 alone (after reverting 14): mean 9.740 -> 9.742 (excl. menus 9.752); search-power,
  search-files, light-search, keyboard-deep, idle-scrolled +0.01, accent-amber-settings -0.01.
- Decision: KEEP patch 17 (exact Oklab stops; tiles within 1-2 levels).
- Open: some settings lines sit 0.5-1 px low in the port (band cross-correlation: settings y40, y168,
  y264, y392 +1 px; other bands 0). Not floor vs round (I-006). Suspects: the half-leading split or the
  line-height LayoutUnit rounding on fractional line boxes.

### I-010 Glyph coverage as Skia makes it (patch 19)

- Journey: J1a
- Profile: text is 82% of the loss; position fixes and gamma do not close it. GPUI rasterizes with
  `DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE` into `DWRITE_TEXTURE_ALIASED_1x1`; Skia (Chromium) asks for
  ClearType coverage (`DWRITE_TEXTURE_CLEARTYPE_3x1`) and averages the three values into its A8 mask.
- Hypothesis: the averaged ClearType coverage is horizontally smoother, as Chromium's is, and should
  raise every text-heavy capture.
- Result: mean 9.742 -> 9.752 (excl. menus 9.752 -> 9.762), min 9.52 -> 9.54. 25 captures +0.01 to +0.03
  (settings +0.03, accent-amber-settings +0.03), none down.
- Decision: KEEP (vendored patch 19).

### I-005 measured: glyph x to the nearest quarter pixel (patch 13)
- Result: mean 9.752 -> 9.757 (excl. menus 9.762 -> 9.767), min 9.54 -> 9.56.
- Decision: KEEP (vendored patch 13).

### I-011 Unhinted glyph outlines (patch 20, probe)

- Profile: GPUI uses DirectWrite's recommended grid-fit mode (hinted at UI sizes). Chromium places
  glyphs at quarter pixels and Skia draws them from unhinted outlines.
- Hypothesis: grid fitting off makes stem widths and positions match Chromium's; text-heavy captures
  should rise.
- Result: mean 9.757 -> 9.708; 13 text captures -0.01 to -0.03 and settings-scroll-3 -1.40 (probably a
  broken capture; the direction is clear without it). Hinted outlines match Chromium better.
- Decision: REVERT (patch 20 removed).

### I-012 Weight 500/600 text sits 1 px low (investigation) and the font family (patch 21)

- Evidence (probe scenario with Chromium DOM rects, CDP `CSS.getPlatformFontsForNode`, and a temporary
  port trace of line origins): the port's line tops and baselines match Chromium within 0.02 px (title
  line 179.175 vs 179.156, baseline 194.097 vs 194.078; header 31.125 / 48.0 in both). Chromium draws
  weight 500 and 600 with `Segoe-UI-Variable-Text-Semibold` and 400 with `Segoe-UI-Variable-Text`.
  Still, the port's 500/600 ink is 1.0 px lower and about 10% lighter; 400 text matches in position.
- Ruled out by measurement: optical size (Chromium output identical with `font-optical-sizing: none`),
  vertical metrics (hhea/OS2 identical; MVAR varies only x-height), rendering mode (3, 4, 5 all 1 px
  low), hinting of the instances (unhinted 600: still 1.1 px low), gamma/contrast (I-009).
- Found: GPUI never resolved "Segoe UI Variable Text" (its font-set query does not match a named-instance
  family) and fell back to "Segoe UI" for all text. Patch 21 resolves it through the WWS family model,
  as Chromium does. Pixels: 6 changed by 1 level (the two fonts render alike at this optical size).
- Decision: KEEP patch 21 (correct family, no "font not found" fallback; neutral in pixels). The 500/600
  offset stays open: what is left is Skia's rasterization and preblend against DirectWrite + GPUI's
  shader correction, which depends on the text color.

### Note: zoom-80 / zoom-120 scrollbar (harness limit, not a port defect; fixed in the harness by I-024)

- At 80% Chromium in the harness draws a 9 px gutter, a 5 px thumb and 2 px inset (11/6/2 x 0.8,
  rounded); the port keeps 11/6/2. The harness emulates view zoom with `deviceScaleFactor = zoom`,
  which scales scrollbars. The real app zooms with `getCurrentWebview().setZoom()` (page zoom), and
  the port's scrollbar was measured on the real Tauri app ("follows the device scale, not CSS zoom").
  Kept as is; the two zoom captures carry this harness difference.

### E2E baseline (2026-10-27, `oploop/results/2026-10-27-baseline.md`, `oploop/bench/`)

- GPUI is as fast or faster in every journey (table above). Search rows are equal for all 13 queries.
- I-013 (defect): long titles and paths are cut with no "..." and a long title can reach the path
  column with no gap. The original truncates with an ellipsis (`truncate`).
- I-014 (defect, fixed, not yet verified on the desktop): opened by the single-instance signal, the GPUI
  palette took the foreground in 0 of 20 opens (Tauri 20 of 20). The second instance now calls
  `AllowSetForegroundWindow(ASFW_ANY)` before it signals (`prism-app/src/main.rs`); the running
  instance cannot grant the right to itself. Verify with a real second launch in the next E2E run.

### I-013 Text truncation never applied (patch 22)

- Profile: E2E J5: long titles and paths cut at the edge with no "...", a long title reaching the path
  column. `vendor/gpui/src/elements/text.rs` caches the measured size when the wrap width matches; a
  `nowrap` text has none, so taffy's first (max-content, untruncated) measure stayed cached.
- Change: the cache also keys on the truncation width.
- Test: a fixture with two long file names (`target/tmp/probe/make_long.py`): the original and the port
  now show the same "..." cuts in title and path, side by side.
- Decision: KEEP (vendored patch 22; full parity run follows with the motion fixes).
- I-014 follow-up: Tauri took the foreground on the bench path because tao's `set_focus` sends a
  synthetic Alt key (`SendInput`) to pass the foreground lock. The port does not copy that (global input
  injection). With the fix, a user launch (Start menu, shortcut; it holds the foreground right) passes
  the right on through `AllowSetForegroundWindow(ASFW_ANY)`. The bench signals the event from a process
  without that right, so it cannot measure this path; checked by reasoning, not measured.

### I-015 Skia mask-gamma preblend for glyphs (patch 23)

- Profile: text weight depended on the text color (dark-theme near-white text -10% ink, mid-grey +11%,
  light-theme dark text +12%). GPUI used Windows Terminal's alpha correction.
- Change: glyph coverage goes through Skia's preblend (`SkTMaskGamma<3,3,3>`, sRGB gamma, contrast 1.0:
  Chromium's Windows build defaults, used when the Avalon.Graphics key has no display subkey, as here);
  A8 mean truncates as `RGBToA8`; SVG icons get linear coverage (Chromium has no mask gamma for paths).
- Result (8 text-heavy captures, same original captures): mean 9.7259 -> 9.7346, none down; dark-theme
  ink ratio 0.978 -> 0.991; mean absolute pixel error -3% to -11% in every capture.
- Decision: KEEP (vendored patch 23). Full run: see the next entry.

### Combined state after I-015 (patches 8-13, 15, 17-19, 21-23; motion layer and its review fixes)

- UI parity: mean 9.757 -> 9.766 (excl. menus 9.767 -> 9.776), min 9.56; 25 captures +0.01/+0.02, none down.
- UX parity: 37/37 passed, UX score 10.0 (the baseline had 36/37: ux-context-keys rose above 9.4).
- Judge 277/277. All 14 HLSL entry points compile with fxc 10.0.28000 (/O3).
- I-012 follow-up (after patch 23): the semibold weight now matches (ink 47186 vs 46839, 55571 vs
  55627); the offset is a pure 1-row shift (identical row profile). Blink on Windows only rounds ascent
  and descent (`AscentDescentWithHacks`; the borrow-1px hack is Linux-family only), and Chromium's canvas
  metrics are the same for 400/500/600 (13 px: 14/3, 15 px: 16/4), so the baseline is the same. Chromium
  places the Semibold instance's glyph images 1 row higher at 12, 13 and 15 px but not at 11 px; hinting
  does not change it (I-012). Open; worth about +0.005 on the mean (settings captures). No unexplained
  1 px correction added.

### E2E final (2026-10-27, `results/2026-10-27-final.md`, release build at `7d79a97`)

| Journey | Baseline (first E2E run) | Final | Original (Tauri), final run |
|---|---|---|---|
| J2 first painted frame, warm | 14 ms | 14 ms (p95 20, n=16) | 41 ms (p95 42) |
| J2 first open after start | 20 ms | 21 ms (n=4) | 208 ms |
| J3 query shown, all queries | 5 ms | 5 ms (p95 7, n=260) | 20 ms (p95 75) |
| J3 rows done, all queries | 54 ms | 54 ms (p95 110) | 68 ms (p95 130) |
| J4 private MiB 60 s after start | 401 | 385 (n=3) | 428 |
| J4 private MiB after 20 cycles | 433 | 385 (growth +0.4/-30.8/+14.0) | 498 (growth +70 to +75) |
| J4 handles / threads after start | 1662 / 255 | 895 / 103 | 3889 / 311 |
| J4 CPU s, start to 60 s | 11.6 | 9.36 | 15.41 |
| J5 rows, 13 queries | 0 differences | 0 differences | |

- No journey regressed with the rendering patches (ClearType 3x1, preblend, snapping). The memory,
  handle and thread drops against the first run come mostly from a quieter machine (the first run had
  other agents' builds), so they are not claimed as wins of this loop.
- I-016 (open, minor): GPUI's `truncate_line` cuts some long titles 1-2 characters before Chromium's
  ellipsis point.

### I-019 Half-leading floors to a whole pixel, glyph row rounds (patch 24)

- Journey: J1a
- Profile: `oploop/parity/line_shift.py` (best (dx, dy) per text line): in every settings capture,
  some lines of every weight sit exactly 1.00 px low (error 0.02-0.05 at the shift, so the same
  pixels), others 0. A zero-size inline-block probe in Chromium gives the real baselines: "Appearance"
  (13 px, line-height 18.85) has its baseline at line top + 14.000. Patch 2 put it at + 14.92: it
  floored the half-leading (0.925) to 1/64 px, but Blink's `(leading / 2).Floor()` gives an int. The
  I-012 probe compared against a baseline it computed with the same 1/64 px rule, so it did not see it.
- Hypothesis: with Blink's whole-pixel floor, the port's baselines equal Chromium's; then Skia's
  row rounding (patch 14, reverted because the baseline was low) is right too. Every text capture
  should rise; settings most.
- Result: mean 9.767 -> 9.835 (excl. menus 9.776 -> 9.845), min 9.54 -> 9.58. 32 of 33 captures up
  (settings-scroll-1 +0.21, settings-scroll-2 +0.13, light-settings +0.13, settings +0.12, idle +0.08);
  zoom-120 -0.01.
- Decision: KEEP (vendored patch 24; patch 2 corrected). Closes I-012: the "semibold 1 px low" offset
  was this baseline error (13 px and 15 px lines lose 0.9 px; 11 px lines only 0.48, so they matched).

### I-020 Scrollbar gutter is 10 px, not 11 (measured in WebView2)

- Profile: in settings-scroll-2 the right-aligned shortcut chips and their note sit exactly 1 px left
  (error 0.02); the section dividers end at x 608 in the port, 609 in the original. Headless Chrome
  155: `offsetWidth - clientWidth` of `.scroll-thin` is 10. The real Tauri build (WebView2, Edge 155,
  scale 1.0, `oploop/bench/webview_probe.py`, read-only CDP, hidden window): thin 10, normal 15. The
  port reserves 11 (`gfx.rs` `SCROLLBAR_GUTTER`, from an earlier WebView2 measurement).
- Hypothesis: a 10 px gutter puts right-aligned content and divider ends where both engines put them;
  the thumb stays at 2 px from the right edge (now 2 px on both sides, as Chromium centers it).
- Result: mean 9.835 -> 9.861 (excl. menus 9.845 -> 9.870), min 9.58. settings-scroll-2 +0.18, light-search
  +0.12, search-files +0.11, keyboard-deep +0.10, idle-scrolled +0.07 (the right-aligned file paths: the
  last 1 px of the I-001 path offset was this gutter); zoom-120 -0.01.
- Decision: KEEP (`gfx.rs` `SCROLLBAR_GUTTER` 10; the real WebView2 value, not a harness value).

### I-021 Line height as a LayoutUnit (patch 25)

- Profile: settings-scroll-3 "Group apps like Creative..." still 1.00 px low (error 0.04). Chromium's
  line tops step by 18.84375 for an 18.85 px line height (LayoutUnit floor of 1206.4/64); the port
  stepped by 18.85, about 0.006 px more per line, enough to cross a pixel after some 20 lines.
- Hypothesis: flooring the line height to 1/64 px keeps the port's line tops on Chromium's.
- Result: the first build changed only 8 captures by a few pixels: `text.rs` converts the line height
  itself and did not use `line_height_in_pixels`. With both: mean 9.861 -> 9.864 (excl. menus 9.870 ->
  9.873); settings-scroll-3 +0.08, settings-scroll-1 +0.01, none down.
- Decision: KEEP (vendored patch 25).

### I-022 Maximum scroll offset in whole pixels (patch 26)

- Profile: settings-bottom (scrolled to the end): "Group apps like Creative..." 1.00 px low and the
  next line 1.00 px high. Chromium at the end: scrollTop 1600 = scrollHeight 2073 - clientHeight 473,
  both pixel-snapped; the port's maximum was the fractional content height minus the box height.
- Hypothesis: a pixel-snapped maximum (Blink `MaximumScrollOffsetInt`) puts the end of each list
  where Chromium puts it; only the captures scrolled to the end change.
- Result: mean 9.864 -> 9.867 (excl. menus 9.873 -> 9.877); settings-bottom +0.07, idle-bottom +0.04,
  no other capture changed.
- Decision: KEEP (vendored patch 26).

### I-023 Icon tiles: the icon box does not shrink (settings-scroll-2)

- Profile: the Start-button icon tiles: label 2 px high, icon squashed. The original is a CSS grid
  (`grid h-12 place-items-center`): its content (24 + 2 + 14.5 px) is taller than the 38 px content
  box, and grid rows overflow at the bottom. The port's flex column shrank the 24 px icon box to 21.5.
- Change: `flex_shrink_0` on the icon box (`taskbar_customization.rs`).
- Result (same run as I-024; it changes only this capture): settings-scroll-2 9.87 -> 9.91.
- Decision: KEEP.

### I-024 Harness: emulate WebView2 zoom with root CSS zoom, not the device scale

- Profile: zoom-120 / zoom-80 lost most at the scrollbar (`Note: zoom-80 / zoom-120 scrollbar`). Real
  WebView2 155 (`webview_probe.py 1.2` / `0.8`, `set_webview_zoom` as the app calls it): the thin
  gutter is 8 CSS px at 120% and 12 at 80%, so 10 device px at every zoom. The harness emulated zoom
  with `deviceScaleFactor`, which scales the scrollbar (thumb 7 px at 120%, 4 px at 80%).
- Change: `run-original.mjs` sets CSS `zoom` on the root at scale 1.0. Chromium applies browser zoom as
  a root zoom factor, so layout and text are the same, and scrollbars stay at device size. Input
  coordinates are device pixels, as in the port. The captured thumb is now x 631-636 at both zooms,
  the same pixels as the port.
- Result: zoom-120 9.58 -> 9.79, zoom-80 9.67 -> 9.73 (original captures only; the port did not
  change). Mean after I-023 + I-024: 9.867 -> 9.877 (excl. menus 9.877 -> 9.887), min 9.66.
- Decision: KEEP (a measured fidelity fix of the harness, not a port change).

### I-025 Start-icon SVGs drawn at their painted size

- Profile: the Gem and Diamond icons had no anti-aliasing (binary pixels). GPUI's `img` rasterizes an
  SVG once at its intrinsic size (96 px) and samples it down to 20 px; Chromium rasterizes it at 20 px.
- Change: the two one-color icons draw as `svg()` masks in their stroke colors (`#f8fafc`, `#60a5fa`),
  as every other icon in the port.
- Result: settings-scroll-2 SSIM 0.9889 -> 0.9891 (score 9.91 both); the icon now has the original's
  anti-aliased shape. It sits 1 px right because the tile row is 1 px narrower (label widths: I-026).
- Decision: KEEP (visible fix, score neutral).

### I-026 Kerning was off for all text (patch 27)

- Profile: after I-019..I-025 every line has dy 0, but some lines sit 0.5-1.5 px right. Column profile
  of "Taskbar density": the "T" is identical, the "a" after it starts 1.5 px later in the port, and
  the rest of the line keeps that offset. HarfBuzz (Chromium's shaper) on SegUIVar.ttf at wght 600:
  "Ta" kerns -1.46 px at 13 px. GPUI sets an `IDWriteTypography` on every run; it re-adds liga, clig
  and calt (and nothing at all when the run has no features), but not `kern`, and a typography
  object replaces DirectWrite's default features.
- Hypothesis: listing `kern` puts every glyph after a kerned pair where Chromium puts it, in every
  capture with text; label widths also change, so tile rows and right-aligned text move too.
- Result: mean 9.877 -> 9.902 (excl. menus 9.887 -> 9.913), min 9.66 -> 9.67. 31 of 33 captures up
  (settings-scroll-1 and -2 +0.07, settings +0.05, search-power +0.04, idle +0.02), none down.
- Decision: KEEP (vendored patch 27).

### Incident 2026-10-27 09:28: the bench restored an old prism.json

- `probe.py gpui` (before an E2E re-check of patches 24-27) found prism.json different from the
  backup of 00:14 and copied the backup over it. The installed Prism had saved the owner's newer state
  between 08:54 and 09:28 (parity mode cannot write it: every bridge call answers from the fixture).
  The installed Prism (not restarted) keeps that state in memory and writes the full state
  (`settings`, `history`) at its next change.
- Cause: `Session` took the backup once and treated any later difference as damage.
- Fix: each session stops the installed Prism, then backs up prism.json, then starts the guardian;
  the exit restores only what a test build changed. The E2E re-check waits until the owner's Prism has
  saved again (a session stops the installed Prism, which would drop the state in its memory).

## Session 2026-10-27 (B): performance, the port against the WebView original

Owner: "we need to optimize it much more compared to the webview tauri version". The file index is in the
shared backend (both apps carry it), so its wins shrink both apps; the port-only layers (GPUI window, host,
rendering) are where the port pulls ahead. Both kinds are in scope.

Harness: `PRISM_BENCH_DB=<catalog copy> cargo test --release -p prism-core --lib live_catalog -- --ignored
--nocapture` (index load time and size, per-query search time) on a copy of the owner's catalog (5.84 M rows,
`target/tmp/bench/catalog.db`, copied with the SQLite backup API). The E2E bench (`bench/`) for J2-J5.

Profile (temporary timers, removed): index load 6.98 s = SQL fetch with owned strings 3.11 s + push 3.07 s
(of which `path_penalty` 2.55 s) + other 0.8 s. Index memory 217 MiB of the app's 385 MiB.

### P-001 `path_penalty` tests only the needles that can start at each separator

- Hot spot: `catalog/search.rs` `path_penalty`: 2.55 s of the 6.98 s load (37%), because every backslash of
  every path tests all 25 `LOCATION_PENALTIES` needles.
- Hypothesis: group the needles by their first byte after the separator (a 128-entry bitmask table built at
  compile time); a path segment then tests 0-5 needles, not 25. `path_penalty` should drop to about 0.3 s and
  the load by about 2 s (6.9 -> 4.9 s), with identical penalties.
- Test first: an equivalence test against the sliding scan over generated paths (every needle, mixed case,
  at the start, middle and end).
- Result (interleaved test binaries, same catalog copy): load A 6.12/6.64/6.64/6.66/6.70 s, B 4.36/4.95/4.95/
  5.01/5.03/5.04 s: median 6.64 -> 4.95 s (-1.69 s, -25%), every B below every A (one-sided rank-sum p about
  0.002). Index size unchanged (217 MiB). prism-core 255 passed; judge 277/277.
- Decision: KEEP.

### P-002 No driver worker threads for GPUI's Direct3D device (patch 28)

- Profile: the port's UI layer alone (`bench/uimem.py`: the release build in parity mode, fixture data, no
  file index or SQLite) holds 143.5 MiB private and 116 threads. `bench/memmap.py` (committed private memory
  by region): 92 MiB in six blocks of 4-31 MiB; a tracing global allocator (temporary) showed no Rust
  allocation of 4 MiB or more, so the blocks are native: the GPU driver and the D3D runtime.
- Hypothesis: NVIDIA's threaded optimization starts worker threads with their own command-buffer pools for
  each D3D11 device. GPUI submits from one thread, so `D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS`
  should remove those threads and some memory, with identical pixels.
- Result (interleaved, n=3 per block, 2 blocks each): private 144.4-146.7 -> 134.8-135.7 MiB (-10 MiB, every
  B below every A), working set 72.3 -> 66.3 MiB, threads 116 -> 49 (-67). The idle-scrolled capture is
  pixel-identical. J2/J3 latency is checked in the combined E2E A/B at the end of the session.
- Decision: KEEP (vendored patch 28), pending the E2E latency check.
- E2E check (`results/raw/20261027-111527`, gpui-head = HEAD with P-001 and P-002 against gpui-base):
  warm first frame 12 (p95 17) -> 17 (p95 27) ms, p 0.0073; settled, echo and rows done unchanged. P-002 is
  the only change in that range that touches frame presentation. The owner stopped desktop testing before
  the attribution run (HEAD with and without the flag).
- Decision, revised: REVERT. Latency outranks the thread count; the 67 driver threads sleep when idle.

### P-003 One Direct3D device, not two (reverted)

- Hypothesis: `get_adapter` creates a full device only to test support and drops it; GPUI then creates the
  real one. One device should save driver memory.
- Result: private 133.0-137.6 MiB against 135.7-136.4 MiB (ranges overlap), working set -1 MiB. The dropped
  device's memory is released; no gain beyond noise.
- Decision: REVERT.

### P-004 Each distinct file name stored once (interned name index)

- Profile: the name index holds 217 MiB of the app's about 385 MiB (both apps carry it). On the owner's
  catalog only 1,253,313 of 5,842,337 names are distinct (21%): the name text is 117.2 MiB, the distinct text
  44.0 MiB. The search scans every row's name.
- Hypothesis: one copy per distinct name (with a u32 hash table, and per-name chains of rows for the posting
  lists) should cut about 50 MiB and make the scan up to about 4.7x shorter, with identical results.
- Change (a subagent, reviewed): `catalog/name_index.rs`. Distinct names in `text`/`ends`/`masks`/`heads`;
  rows in `ids`/`flags`/`places`/`next`; an open-addressing table of name numbers. A `Hit` carries the name
  number. Appends link a row in front of its name's chain.
- Result (interleaved test binaries, 11 runs each): index 217 -> 144.4 MiB (-72.6 MiB, -33%); every query
  faster (report 7.2 -> 4.3 ms, invoice 2024 15.0 -> 6.0, rpt 8.3 -> 4.4; the slowest B run below the
  fastest A run for each query); load 4.48 -> 4.68 s (+4.5%, inside the 10% limit set before the run). The
  top 10 equals the exhaustive reference for all 12 queries in every run. prism-core 262 passed (7 new
  tests; a cut-off mutation fails one).
- Decision: KEEP.

### P-005 The index load reads each path in place (no copy)

- Profile (temporary timers on HEAD after P-004): load 5.65 s = SQL fetch 3.37 s (60%) + push 1.38 s +
  totals query 0.42 s. The fetch copied every row's `display_path` into a new `String` (644 MB of path text
  on the owner's catalog), only for three numbers: the location penalty, the depth and the length.
- Hypothesis: `NameRow` carries the three numbers, computed from the borrowed SQLite text in the row
  callback (also outside the index's write lock); one allocation and about 640 MB of copying go away. The
  load should drop by about 0.5-1 s, with the same index.
- Result (interleaved test binaries): load A 4.83/5.36/5.31/5.29 s, B 4.15/4.39/4.41/4.36 s: median 5.30 ->
  4.38 s (-0.93 s, -17%), every B below every A; index 144.4 MiB both; the live reference checks passed in
  every run. prism-core 262 passed.
- Decision: KEEP.

### Defect 2026-10-27: descenders cut in result titles (patch 30)

- Owner's report: in folder results the last pixel row of each "g" is missing ("grill-with-docs-ui",
  "grilling"). The title is `truncate` (overflow hidden) at 13.5 px with leading 1.25: a 16.875 px box under
  18 px of ascent + descent, baseline at top + 14. With the clip edge and the glyph row both rounded
  (patches 11 and 24), a row top at a fractional y of 0.5-0.625 cuts the descender's last row; the owner's
  screenshot fits only that range. Reproduced in parity mode at view zoom 80 ("grilling": the original
  keeps row 241, the port lost row 242).
- Fix: patch 30 (single-line ellipsis clips only horizontally). The zoom-80 capture now keeps the row.

## Session 2026-10-28 (C): file search and indexing

Owner: "i want to work on the searching and indexing". Offline only (no desktop sessions): the harness runs
the shared backend on a copy of the owner's catalog.

- Catalog copy: `target/tmp/bench/catalog.db` (SQLite backup API, 2026-10-28): 5,850,699 `files` rows, 4.80
  GiB (C:\ 5.06 M, D:\ 1,181, E:\ 20; all on the directory backend, no NTFS rows). About 880 bytes a row.
- Harness: `crates/prism-core/examples/catalog_bench.rs` (index load, then 26 queries: the J3 queries, a
  key-by-key "package", the earlier catalog queries; the first run of each and the median of 7) and
  `oploop/bench/catalog_ab.py` (A B B A interleaving, private bytes at the MARK points, and the result
  lists of every run compared against the first A run).
- Cold cache: opening the file with `FILE_FLAG_NO_BUFFERING` purges it from the Windows file cache
  (`target/tmp/purge.py`), so a cold load (the first load after a reboot) is repeatable without admin rights.
- Baseline binary: `target/oploop/bench-base.exe` (HEAD 4b0903a4 + the new harness). Git branch and
  worktree commands were denied in this session, so the work stays uncommitted on `main` for the owner.
- Build: blaze 0.1.0 fails on this machine (ra-jit cannot build build scripts: inline assembly in std's
  `abort`). The owner approved cargo for this session. Builds use `CARGO_TARGET_DIR=target/oploop-search`
  (another session edits `prism-ui` in the same checkout).
- Disk: Samsung 970 EVO Plus NVMe. A cold sequential read of the whole catalog file takes 2.1 s.

### Journeys

| ID | Journey | Metric | Baseline (median, range, n) |
|---|---|---|---|
| S1 | Cold index load: first full-quality file search after a reboot | `load_ms` after a cache purge | 62.2 / 63.4 / 63.6 / 65.6 s (n=4; one more run took 180 s, cause unknown) |
| S2 | Warm index load: app restart | `load_ms` | 4.28 s (4.19-4.73, n=8, A/A) |
| S3 | Keystroke file search, 26 queries | median of 7 per query, summed; first run summed | 101 ms (98-118); first 155 ms (150-174) (n=8) |
| S4 | Index memory | private bytes after load minus before | 156.2 MiB (155.6-156.7, n=8) |

A/A noise (`results/raw/search-aa.jsonl`, 4 runs a side): load +-4%, per query up to +-13% (`ch`), the
summed search +-1%; no p below 0.11.

Profile S1 (temporary timers, removed), cold / warm: `file_name_totals` 5.5 / 0.36 s, row fetch
(`file_names_after`) 56.1-57.3 / 3.3 s, push about 0.5 s. The fetch scans the `files` table in id order;
its pages lie between the index pages, so SQLite reads one 4 KiB page at a time (about 85 MB/s). The disk
reads the same file in order at 2.3 GB/s.

### S-001 Read the catalog file in order while the index loads

- Hot spot: `db.rs` `file_names_after` during `NameIndex::load`: 56 s of the 62 s cold load (90%), because
  the table scan reads scattered 4 KiB pages one at a time.
- Hypothesis: a background thread that reads the whole catalog file in order (large reads through the
  file cache) while the load runs turns the scattered page reads into cache hits. The cold load should drop
  from about 62 s to about 7 s (2.1 s of reading, overlapped with the 4.2 s warm load). The warm load should
  not change (the thread copies cached pages on another core).
- Test: the load is unchanged code; the A/B compares index memory and the 26 result lists of every run.
- Result, first form (a thread that read the file in 4 MiB blocks, `FILE_FLAG_SEQUENTIAL_SCAN`): cold load
  59.1-62.9 s -> 5.8-6.6 s (n=4), but warm load 4.23 -> 4.36 s (+3.0%, p 0.02): on a warm cache the thread
  still copied 4.8 GB. Not kept in that form.
- Second form: map the file read-only and call `PrefetchVirtualMemory` on the whole view, on a thread
  beside the load; unmap when the call returns (cold 1.66 s, warm 0.19 s: cached pages are not read or
  copied, and nothing joins the working set). A mapped view blocks a truncation (incremental vacuum), so it
  stays mapped only for the call.
- Result (`results/raw/s001b-*.jsonl`): cold load 62.6 s (61.3-64.8) -> 5.75 s (5.63-5.87), -90.8%, every
  B below every A, p 0.03 (n=4); warm load 4.17 -> 4.09 s (-1.8%, p 0.17); index memory, first and warm
  search times unchanged; all 26 result lists identical in every run. Typecheck pass; judge 277/277.
- Decision: KEEP (uncommitted: git commands are denied in this session).

### S-002 Read the index rows on several connections at once

- Profile (after S-001, warm): load 4.1 s = `file_name_totals` 0.36 s + row fetch 3.3 s + push about 0.5 s.
  The fetch is one thread that decodes every row of the 5.85 M-row table (SQLite record decode, a
  `String` per name, `path_penalty`).
- Hypothesis: split the ids into fixed spans read by up to 8 threads, each with its own read-only
  connection; the loader pushes the spans in id order (one bounded channel per thread keeps the order and
  holds at most two spans per thread). The fetch should drop from 3.3 s to about 0.5 s and the warm load
  from 4.1 s to about 1.3 s; the cold load should drop too (more reads in flight). Index identical.
- Test: index memory and the 26 result lists in every A/B run must equal the baseline's.
- Change: `Database::file_names_in_spans` (one `sync_channel(1)` per thread, spans dealt round-robin, the
  caller takes them in span order), `file_id_bounds`, `open_bulk_reader` (read-only, 2 MB page cache, no
  mmap); `NameIndex::load_spans` (spans of 65,536 ids, up to 8 threads) before the existing catch-up loop.
- Result (`results/raw/s002-*.jsonl`, A = S-001b): warm load 4.12 s (3.98-4.16) -> 1.80 s (1.75-1.83),
  -56%, p 0.005 (n=6); cold load 5.65 -> 3.42 s, -40%, p 0.03 (n=4). Index memory 156.3 -> 151.6 MiB (the
  main reader's page cache no longer fills during the load). Summed search 94.9 -> 95.0 ms (p 1.0); four
  single queries 0.1-0.15 ms slower (apply_rose... 0.78 -> 0.90 ms, package* +4-5%, p < 0.05), probably
  the cold main-reader page cache. All result lists identical. Typecheck, clippy (changed files) pass;
  judge 277/277.
- Decision: KEEP.

Profile after S-002 (temporary timers, removed), warm: load 1.76 s = `file_name_totals` 0.36 s (serial,
before the spans) + spans 1.40 s (the loader pushes for 0.55 s of it and waits for decoded spans the
rest). Span phase by thread count: 1: 3.65 s, 2: 2.41, 4: 1.66, 8: 1.35, 12: 1.57, 16: 1.61, 24: 1.69.

### S-003 probes: why the span decode stops scaling at 8 threads (rejected)

- mimalloc as the global allocator (bench only): 8 threads 1.19 s against 1.20 s. The heap is not the limit.
- A 2 GiB memory map for the bulk readers (SQLite's limit): 8 threads 1.35 -> 1.20 s (-0.15 s, n=1 each).
  Remaining suspect: Windows page-cache copies and page faults in one process share kernel locks.
- Decision: REVERT both. The map gains about 9% of the warm load, but on a catalog below 2 GiB its view
  covers the whole file, and a mapped view makes an incremental-vacuum truncation fail during the load.

### S-004 Count the names on several connections

- Hot spot: `db.rs` `file_name_totals`: 0.36 s of the 1.76 s warm load (20%), one thread scanning the
  5.85 M-entry name index (`idx_files_lower_name`) before the spans start.
- Hypothesis: split the scan into 8 `lower_name` ranges on bulk-reader connections, in parallel. It
  should take about 0.06 s, and the warm load should drop from about 1.76 s to about 1.45 s, with the same
  totals (so the same buffer sizes and the same index memory).
- Test: index memory and the 26 result lists equal in every A/B run.
- Result (n=2 per probe, timers): totals 0.36 -> 0.17 s with identical totals (5,850,699 rows, 123,903,886
  bytes), but the span phase after it 1.40 -> 1.84 s, with or without the prefetch thread; load 1.76 ->
  2.00 s. The S-002 binary, run between the probes, still loads in 1.72-1.77 s. Cause not found.
- Decision: REVERT.

### S3 profile: keystroke search needs no change

Warm phase medians, summed over the 26 queries (temporary timers, removed): name scan 51.5 ms, by-id
fetch 13.4 ms, scoring 7.1 ms, disk-existence checks 23.1 ms (about 20 us a path): about 3.6 ms a
keystroke. The slowest are the typo-pass queries (`crhome` 6.1 ms, `invoice 2024` 6.4 ms with no result).
The palette waits 35 ms (`FILE_SEARCH_DELAY_MS`) before each file search, so the best case here saves 1-2
ms of about 55 ms to painted rows. Closed: not worth the code.

### Sweep journey (S5)

| ID | Journey | Metric | Baseline |
|---|---|---|---|
| S5 | Idle sweep of `C:\Users\hi\Desktop` (936,665 entries, 155k folders) into the catalog copy | wall, kernel, user; bytes read | 14.1-14.3 s wall = 10.6 s kernel + 3.75 s user; 1.98 GiB read; 0 written (n=3) |

Harness: `crates/prism-core/examples/catalog_sweep.rs` (`reconcile_scope` on one root; reads the real
disk, writes only the copy). The first run applied the changes since the copy (28.8 s, 66 MiB written).
Scaled to C:\ (5.06 M entries): about 77 s of CPU and 10.7 GB of page reads a sweep, at startup when the
last sweep is older than 24 h and every 6 h.

Profile (temporary timers, removed): `prune_removed_children` 2.2 s, `filter_changed` 2.1 s, insert 0;
the rest (about 10 s) is the walk: `FindFirstFileExW`/`FindNextFileW` and the per-entry strings.

Read-only audit (subagent, Opus): ranked hypotheses H1-H7 (one query per directory for filter and prune;
the sweep holds the reader mutex that keystroke searches need; one watcher transaction per removed path; a
directory rename runs a case-insensitive `LIKE` over the whole table; the upsert rewrites unchanged index
columns; 256 MiB mmap; 8-10 allocations an entry), schema options (integer parent and volume keys, no
`display_path`; about 2 GB smaller; owner decision), and five suspected correctness defects to confirm on
the copy (D1 trailing backslash in `parent` after a watcher rename; D2 `SUBSTR` counts characters but gets
byte offsets; D3 A->B->C rename in one flush; D4 case-only folder rename leaves stale `parent`; D5 new
junctions walked by scope repairs).

### S-005 One catalog query per folder for the change filter and the prune

- Hot spot: `db.rs` `filter_changed` (2.1 s) + `prune_removed_children` (2.2 s): 4.3 s of the 14.2 s idle
  sweep (30%). Each entry's row is looked up twice: by `(volume_id, normalized_path)` in batches of 500,
  then again through `(volume_id, parent)` per folder.
- Hypothesis: per folder, one query through `(volume_id, parent)` returns path, mtime, size and the folder
  flag; it serves both the change filter and the prune. The sweep should drop by about 2 s (14.2 -> about
  12.2 s) and read about half the page bytes (1.98 -> about 1 GiB). A row whose `parent` text is stale is
  then not "unchanged", so it is written again with the right parent (a fix for the D1/D4 class).
- Test first: `catalog_sweep --verify` (catalog rows under the root against a fresh walk of the disk) on a
  test tree in `target/tmp` that the driver changes between sweeps (add, modify, delete files and a folder);
  it must report 0 differences on the baseline and on the candidate.
- Floor first (`oploop/bench/sweep_check.py`: a test tree in `target/tmp`, sweep + `--verify` after each
  step): baseline passes steps 1-3 and fails step 4: after a case-only folder rename, a deleted child stays
  in the catalog (`EXTRA ...\gamma case\file-05.txt`): the audit's D4, confirmed. (Two harness artifacts
  fixed on the way: a folder's write time from its parent's index lags, so `--verify` ignores folder write
  times; a scope repair cannot remove its own deleted root, so that step was dropped.)
- Change: `Database::children_of` (one query per folder: path, write time, size, folder flag) and
  `remove_rows` replace `filter_changed` and `prune_removed_children`; the walk takes each entry out of the
  map, writes only entries that differ, and removes the rows left over (not after a stalled enumeration).
- Result: `sweep_check` PASS on all 4 steps, twice (D4 fixed: a row with a stale `parent` text is not in
  the folder's map, so it is written again with the current parent). Idle Desktop sweep
  (`results/raw/s005-sweep.jsonl`, A B B A x2): 14.3 s (14.0-14.6) -> 11.7 s (11.5-12.0), -18%, every B below
  every A (n=4); page reads 1,987 -> 924 MiB (-53%); user 3.7-4.8 -> 2.2-2.5 s; kernel 9.5-10.3 -> 9.1-9.5 s.
  The first B run wrote 44 MiB (rows with a stale parent, rewritten once). Typecheck, clippy pass; judge
  277/277.
- Decision: KEEP.

### Defect D1 confirmed on the catalog copy (not fixed: correctness work outside this loop)

- 3,931 of 5,856,417 rows have a `parent` with a trailing backslash (`db.rs` `rename_file` builds the
  children's parent as `<new folder>\`). Sources: `C:\Users\hi\source` 2,986, `Desktop` 848, `.vscode` 45,
  `node_modules` 41.
- After the S-005 sweep of Desktop, all 848 Desktop rows are still there, and none exists on disk: they lie
  under cargo `incremental\...\s-...` folders that the watcher saw renamed and that were deleted later.
  Their folder has no row, so no sweep walks or prunes them: ghost rows forever (search hides them with the
  existence check, but they hold index memory and candidate slots).
- Fix needs: the rename prefixes without the trailing separator (and D2: `SUBSTR` with character, not byte,
  offsets), plus a one-time removal of the ghost rows. Owner decision.

### S-006 A folder rename finds its descendants by range, not by `LIKE`

- Hot spot: `db.rs` `rename_file`: `WHERE volume_id = ? AND normalized_path LIKE ? || '%'`. `LIKE` is
  case-insensitive, so SQLite scans every key of the volume in the unique index (5.06 M on C:\) for each
  folder rename, under the writer lock: 1.01 s for a 40k-row folder and the same for a small one; the range
  `>= 'old\' AND < 'old]'` (as `delete_path_rows` uses) takes 5.7 ms (`target/tmp/like.py`, read-only).
  Cargo renames `incremental\...\s-*` folders in every build on this machine.
- Harness: `catalog_sweep --rename <old> <new>` applies a rename that happened on disk as the watcher does,
  then `--verify`; `sweep_check.py` step 5 renames `alpha`, `José`, `deep`. On the S-005 build each rename
  takes 1.15-1.32 s and leaves 9 / 31 / 32 differences: D1 (direct children get `parent` = `new\`) and D2
  (under `José`, `SUBSTR` gets byte offsets but counts characters: the children's paths lose a character).
  Both are the floor; S-006 must leave the same output, line for line.
- Hypothesis: the range finds the same rows (every `normalized_path` is stored lowercase, and the old
  prefix is lowercase), so a rename should drop from about 1.2 s to a few ms.
- Change: `rename_file` selects the descendants with `normalized_path >= 'old\' AND < 'old]'`; the
  unused `escape_like_pattern` goes.
- Result: `sweep_check.py` output identical to the S-005 build's (write times masked): steps 1-4 pass,
  the same 72 rename differences (D1/D2 floor). A 200-file folder rename on the copy, interleaved n=4:
  1,235-1,582 ms -> 1-2 ms. Typecheck, clippy pass; judge 277/277.
- Decision: KEEP.
- Harness notes: a root with a trailing backslash (`...\tmp\`) does not match the stored `parent` text, so
  such a run re-inserts rows instead of pruning them; a rename onto a path that still has rows fails with a
  UNIQUE error, and the watcher ignores the error (`if let Ok`), so the catalog keeps the old paths.

### Session C summary (2026-10-28)

Final A/B, baseline (`bench-base.exe`) against the working tree (`bench-final.exe`), interleaved; the machine
was busier than at the start (other work running), so both sides are slower than in the per-iteration runs:

| Journey | Baseline | Now | Change | n | Noise (A/A) |
|---|---|---|---|---|---|
| S1 cold index load | 77.7 s (73.2-86.1) | 4.12 s (3.94-4.26) | -95% | 4 | one 180 s outlier seen at baseline |
| S2 warm index load | 4.69 s (4.61-4.99) | 2.43 s (2.13-2.72) | -48% | 6 | +-4% |
| S3 keystroke search, 26 queries | 125 ms | 124 ms | 0 (not worked on) | 6 | +-1% |
| S4 index memory | 157.0 MiB | 151.1 MiB | -3.8% | 6 | +-0.5 MiB |
| S5 idle Desktop sweep | 14.3 s; 1.99 GiB read | 11.7 s; 0.92 GiB read | -18%; -53% | 4 | 14.0-14.6 s |
| S6 folder rename (watcher) | 1.24-1.58 s | 1-2 ms | -99.9% | 4 | |

Kept (uncommitted; git branch commands were denied): S-001 (prefetch with `PrefetchVirtualMemory`), S-002
(span load on 8 connections), S-005 (one query per folder in the sweep; fixes D4), S-006 (rename by key
range). Reverted: S-001 first form (read loop), S-003 probes (mimalloc, 2 GiB mmap), S-004 (parallel totals).

Correctness floor: judge 277/277 before and after; typecheck pass; `sweep_check.py` 3/4 steps -> 4/4 (D4);
rename floor (D1/D2) unchanged at 72 differences.

Open (owner decisions): D1/D2 fixes and a one-time removal of the 3,931 rows with a trailing-backslash
parent; schema slimming (integer parent and volume keys, no `display_path`: about 2 GB of the 4.8 GiB);
the 35 ms file-search debounce.

Next hypotheses: (1) the sweep walk with relative directory handles (`NtQueryDirectoryFile` from the parent
handle; the walk is 7.6 s kernel of 11.7 s); (2) one writer transaction per watcher flush, not per removed
path (audit H3; needs a watcher harness); (3) the upsert sets only the columns that can change (audit H5;
fewer index pages written per changed row).

## Session 2026-10-28 (C), continued

Owner: "continue to work on it". Same rules: offline, uncommitted, no schema change and no D1/D2 fix
without the owner.

### S-007 probe: where the walk's kernel time goes

Probe (temporary example, removed): Desktop walk three ways, warm cache, no EcoQoS, 3 rounds each:
A `FindFirstFileExW` with a full path per folder (today): wall 9.45-9.50 s, kernel 8.72-8.73 s, user
0.67-0.72 s; B `NtOpenFile` relative to the parent handle + `NtQueryDirectoryFile` (64 KiB buffer): wall
7.76-8.01 s, kernel 7.36-7.70 s, user 0.23-0.34 s; C as B with a full path: wall 7.73-8.06 s, kernel
7.56-7.72 s. The relative open gains nothing (B = C); the `FindFirstFile`/`FindNextFile` layer costs
about 1.1 s kernel + 0.4 s user. The rest (about 48 us a folder) is the file system and its filter
drivers.

### S-007 Read each folder with `GetFileInformationByHandleEx`

- Hot spot: `scanner.rs` `scan_volume_inner`, `FindFirstFileExW`/`FindNextFileW`: about 1.5 s of CPU of the
  11.7 s idle Desktop sweep over the direct reads (probe above).
- Hypothesis: open each folder with `CreateFileW` (`FILE_FLAG_BACKUP_SEMANTICS`) and read its entries with
  `GetFileInformationByHandleEx(FileFullDirectoryInfo)` into a 64 KiB buffer (the documented Win32 form of
  probe C; the reparse tag is in `EaSize`, as in `dwReserved0` today). The sweep should drop by about 1.2-1.5 s
  (11.7 -> about 10.3 s), with the same rows.
- Test: `sweep_check.py` (steps 1-4 pass, the same rename floor) and an idle Desktop sweep that writes 0 bytes.
- Change: `scanner.rs` `read_folder` (`CreateFileW` + `GetFileInformationByHandleEx(FileFullDirectoryInfo)`,
  one reused 64 KiB buffer; the stall detection moves into it; an error other than `ERROR_NO_MORE_FILES` now
  leaves the listing incomplete, so its rows are not pruned) and `win32_long_path` replace the
  `FindFirstFileExW` loop, `format_win32_search_pattern` and `wide_filename_to_string`.
- Result: `sweep_check.py` output identical to the S-005 build's (steps 1-4 pass, rename floor 72). The
  first idle Desktop sweep wrote 0 bytes (same write times and sizes as `FindFirstFile`). Idle Desktop sweep
  (`results/raw/s007-sweep.jsonl`, A = S-006, 4 x A B B A, n=8 each; the machine was busier than in S-005):
  13.16 s (13.00-13.80) -> 12.37 s (12.24-13.01), -6.0%, exact one-sided p 0.0002; kernel 10.77 -> 10.02 s
  (-7.0%); user unchanged. Smaller than the probe's 1.5 s: the sweep runs under EcoQoS, and the per-folder
  file-system cost is the same. Typecheck, clippy pass; judge 277/277.
- Decision: KEEP.

### S-008 The watcher removes each flush's paths in one transaction

- Hot spot: `watcher.rs` `apply_queued_events` calls `db.remove_file` once per removed path: one writer
  transaction each, so each commit writes the table and index pages again to the WAL.
- Probe (temporary example, removed; 2,000 files in a test tree swept into the copy, then removed, 3 rounds):
  one transaction per path 139.5-140.6 ms and 38.6-40.6 MiB written; one transaction (`remove_rows`)
  15.0-15.1 ms and 0.5 MiB. About 20 KB of WAL per removed file today: a `cargo clean` or a deleted
  `node_modules` of 100k files writes about 2 GB.
- Hypothesis: one `remove_rows` call per flush (same `delete_path_rows` per path, one transaction) cuts a
  flush's removal time about 9x and its WAL bytes about 75x, with the same rows removed.
- Test: the probe's removed-row count must be 2,000 in both forms; `sweep_check.py` unchanged. A flush that
  fails now rolls back all its removals (before: only the failed path); the next sweep removes them either way.
- Change: `apply_queued_events` passes all removed paths to `Database::remove_rows` (now returns the row
  count) in one call; `remove_file` stays for the rename fallback.
- Result: the probe removes 2,000 rows in both forms; 139.6 ms / 38.6 MiB -> 15.1 ms / 0.5 MiB per 2,000
  removed files. `sweep_check.py` PASS, rename floor 72. Typecheck, clippy pass; judge 277/277.
- Decision: KEEP.

### S-009 Write a changed row without touching its index columns

- Hot spot: `db.rs` `insert_batch` (sweep writes and every watcher flush of modified files): the upsert's
  `DO UPDATE SET` lists `lower_name`, `parent`, `is_directory`; SQLite then rewrites the entries of
  `idx_files_lower_name` and `idx_files_vol_parent` even when the values are equal.
- Probe (`target/tmp/h5.py`, a 200k-row SQLite test file, 2,000 updated rows, twice): `SET mtime` only:
  5.6 MiB WAL; with the index columns set to their own values: 12.7-12.9 MiB (2.3x).
- Hypothesis: first `UPDATE` only the non-index columns where the key, the `parent` text and the kind are
  unchanged; run the full upsert only for rows that statement did not match (new rows, a stale `parent`, a
  kind change). The WAL bytes of a sweep over modified files should drop by about half; new rows cost one
  extra key lookup.
- Test: `sweep_check.py` (the stale-parent step 4 must still pass) and an A/B on a test tree whose files are
  all modified between sweeps (bytes written, time).
- First form: an `UPDATE` of the non-index columns, then the full upsert when it matched no row. Modified
  files (5,000 per sweep, `target/tmp/modify_ab.py`, A B B A x3): 1.9 -> 1.2 MiB written, 35.5 -> 23 ms; but new
  files (20,000 per sweep, `target/tmp/insert_ab.py`): 198.5 -> 218 ms (+10%: one failed lookup per new row).
  Not kept in that form.
- Second form: one upsert whose `DO UPDATE` sets only the non-index columns, `WHERE` the name, parent text
  and kind are equal; a conflict it does not apply (0 rows) goes to the full upsert. New rows: one statement.
- Result (A = S-008, n=6 each, interleaved): modified files 4.5 -> 1.2 MiB written (median), 56 -> 26 ms; new
  files 200 ms (191-209) -> 138 ms (128-151) and 18.6 -> 10.7 MiB, every B below every A. The new rows are
  complete in the table and in all three indexes (`target/tmp/indexcheck.py`: 20,100 rows per tree in each);
  why the plain inserts write less was not found. `sweep_check.py` output identical to S-005's (step 4, the
  stale-parent repair, passes). Typecheck, clippy pass; judge 277/277.
- Decision: KEEP.
- Fixture: 241,457 rows of my test trees deleted from the copy (a scope sweep does not write its own root
  folder, so no later sweep prunes them); the copy holds 5,856,564 rows.

### Session C, continued: summary

Final idle Desktop sweep, original scanner (`sweep-base.exe`) against the working tree (`sweep-s009.exe`),
A B B A x2 (`results/raw/final-sweep.jsonl`; the machine was busier than at the S5 baseline): 16.3 s
(16.1-17.0) -> 12.4 s (12.1-12.7), -24%; kernel -18%, user -40%, page reads 1,987 -> 924 MiB; every B below
every A.

| Journey | Session start | Now | Change |
|---|---|---|---|
| S1 cold index load | 77.7 s | 4.1 s | -95% |
| S2 warm index load | 4.69 s | 2.43 s | -48% |
| S3 keystroke search | 125 ms / 26 queries | 124 ms | 0 (closed: 3.6 ms a key behind a 35 ms debounce) |
| S4 index memory | 157 MiB | 151 MiB | -4% |
| S5 idle Desktop sweep | 16.3 s; 1.99 GiB read | 12.4 s; 0.92 GiB read | -24%; -53% |
| S6 watcher folder rename | 1.24-1.58 s | 1-2 ms | -99.9% |
| S7 watcher removal of 2,000 files | 140 ms; 38.6 MiB WAL | 15 ms; 0.5 MiB | -89%; -99% |
| S8 sweep of 5,000 modified files | 4.5 MiB written; 56 ms | 1.2 MiB; 26 ms | -73%; -54% |
| S8b sweep of 20,000 new files | 200 ms; 18.6 MiB | 138 ms; 10.7 MiB | -31%; -42% |

Kept: S-001, S-002, S-005, S-006, S-007, S-008, S-009 (uncommitted). Reverted: S-001 first form, S-003
probes, S-004, S-009 first form.

Diminishing returns without a schema change: the load's span decode is bound by Windows cache copies (three
probes), the sweep is 75% Windows folder enumeration, and its database part reads one table row per child
(a covering `(volume_id, parent, ...)` index would remove those reads: schema, owner decision).

### Defects D1 and D2 fixed (2026-10-28, owner: "continue improving")

- `rename_file` replaces the old folder path in each descendant's path, display path and parent without a
  trailing separator (a direct child's parent becomes `new`, not `new\`: D1), and passes `SUBSTR` a
  character count (D2: a byte count cut characters under non-ASCII folders such as `José`).
- Result: `sweep_check.py` rename step 72 -> 0 differences; the rename step now counts toward PASS/FAIL (the
  S-009 build fails it with 72). Typecheck, clippy pass; judge 277/277.
- Not done (owner decision): a one-time removal of the 3,931 rows that already have a trailing-backslash
  parent. A migration runs inside `Database::open` and would need an unindexed scan at startup.

### UI: opaque surfaces and theme-aware shadows (outside the loop; RULEBOOK deviation 2026-10-28)

Parity captures (port only, `prism --parity`, scenarios restored from git history into `target/tmp/parity`):
dark shell over a white window 34,36,38 -> 11,13,16 (same as over a dark one); settings-panel ghosting 5
levels -> 0; light tile shadows at 40%; light text steps 13.9/7.4/5.7/5.2 -> 16.0/10.5/7.2/5.6:1.

## Session 2026-10-29 (D): app launch

Owner report: "apps take a long time to open sometimes"; the palette goes at once, the app comes late.
Owner approved desktop runs that launch and close real apps (also Discord and Spotify).

### Journeys

| ID | Journey | Harness | Metric |
|---|---|---|---|
| L1 | Enter on an app row to the app window, real Prism | `python oploop/bench/launch_e2e.py <query> <match> [reps] [--kill IMAGE]` (Win key, type, Enter with SendInput) | `hiddenMs` palette hidden, `windowMs` new app window visible, `focusMs` the app window has the foreground |
| L2 | `apps::launch` alone, same thread path as the palette | `cargo run --release -p prism-core --example launch_bench -- <apps.json> <name> <match> [reps]` | `callMs` launch call, `windowMs` app window visible |

### Correctness floor

`cargo check --workspace --all-targets`, `cargo clippy -p prism-core -p prism-ui -p prism-app`, judge
(`cargo build -p prism-judge`, `bun migration/judge/judge.mjs`). No unit tests (owner rule).

### Baseline (installed 1.0.14, 2026-10-29)

| App (launch path) | n | hiddenMs | windowMs | focusMs |
|---|---|---|---|---|
| WezTerm (exe, `ShellExecuteW`) | 11 | 5-8 | 349-405 | = windowMs |
| Spotify (exe, killed between reps) | 8 | 8 (40 first) | 249-276 (1069 cold) | = windowMs |
| Display settings (`ms-settings:`) | 3 | 211-274 | 151-419 | = windowMs |
| Calculator (packaged, `ActivateApplication`) | 6 | 221-357 | 306-455 | **never** |

L2 matches L1 for exe apps (WezTerm call 5 ms, window 351-408 ms; 7-Zip 56 ms): for an exe, Prism adds
about 8 ms. Prism's own CPU in the 3 s after Enter: 0-140 ms; the watcher writes 3-5 MiB while Spotify
starts.

Foreground trace of a Calculator launch: prism 0 ms -> previous window (WezTerm) 221 ms (the palette hides
when `ActivateApplication` returns) -> Calculator frame appears 307 ms -> the previous window keeps the
foreground. Packaged apps open without focus, often behind the window the user came from.

### L-001 Packaged apps get the right to take the foreground

Hypothesis: `apps.rs` `activate_packaged_app` calls `ActivateApplication` without
`CoAllowSetForegroundWindow` on the activation manager, so the activated app cannot take the foreground,
and the palette hide gives it back to the previous window. 125 of the owner's 412 apps take this path.
Calling `CoAllowSetForegroundWindow(&manager)` first (the documented pattern) should make `focusMs` equal
`windowMs` (about 300 ms instead of never).

Result (`launch_ab.py`, 2 blocks x 4 reps, A = HEAD, B = candidate): Calculator `focusMs` never (0/8) ->
304-315 ms, equal to `windowMs` (8/8); `hiddenMs` 219-241 -> 221-227, `windowMs` 302-327 -> 304-315
(unchanged). **Kept** (0f161ce9, branch `oploop-launch`).

Checked, no defect: Discord and Spotify (exe) take the foreground when their window shows; Discord in the
tray comes to the front 126 ms after Enter (3/3). `dedupe_apps` prefers the Start Menu alias, so of the 107
desktop-app AUMID entries only 15 run through the AUMID path (File Explorer, Control Panel, Run, Docker
Desktop, MSYS2 shells). File Explorer through the palette: foreground at 179-211 ms.

### L-002 Desktop app ids open through the Apps folder in-process

Hypothesis: for an AUMID without `!` (a desktop app id), `ActivateApplication` always fails (L2: call
24-36 ms for `org.wezfurlong.wezterm`), and the fallback starts a new `explorer.exe` that hands the item to
the shell (WezTerm window 797-960 ms by this path against 349-408 ms by its exe). Skipping the activation
for ids without `!` and opening `shell:AppsFolder\<id>` with `ShellExecuteW` in Prism's process should
save about 25 ms (activation) plus the `explorer.exe` start, about 100 ms or more.

Result, in-process form (L2, `bench-A` = HEAD, `bench-B` = candidate): File Explorer `windowMs` 493-559 ->
299-346 ms warm (first call in a process 470-480 ms, call 175-192 ms), Control Panel 415-452 -> 263 ms.
**Reverted**: MSYS2 is uninstalled but its Start Menu shortcuts remain, and opening `shell:AppsFolder\C:\msys64\ucrt64.exe`
in Prism's process blocked the launch thread: first with a modal "Problem with Shortcut" box (15.5 s, then
more than 9 min), and with `SEE_MASK_FLAG_NO_UI` still more than 120 s with no box (the shell searches for
the missing target). `explorer.exe` keeps that search out of Prism. The diff is in
`target/tmp/launch/l002-inprocess.diff`.

### L-002a Desktop app ids skip only the activation

Same first half: `aumid.contains('!') && activate_packaged_app(..)`, then `explorer.exe` as before.
L2, File Explorer, 3 interleaved blocks x 4 reps: call 23.6 (22.9-34.3) -> 1.9 (1.8-3.9) ms, p 3e-5;
`windowMs` 481 (459-499) -> 467 (430-535) ms, p 0.07 (not significant). The palette hides 22 ms sooner for
the 15 AUMID-only apps. **Kept** (41056d70). Gate: `cargo check --workspace --all-targets` pass; clippy
prism-core 3 warnings (floor 3); judge 277/277.

### Session D summary

| Journey | Baseline | Now | Change | n |
|---|---|---|---|---|
| L1 Calculator (packaged), Enter to app has focus | never (0/8) | 304-315 ms (8/8) | fixed | 8 + 8 |
| L2 File Explorer (desktop app id), launch call | 23.6 ms (22.9-34.3) | 1.9 ms (1.8-3.9) | -92%, p 3e-5 | 12 + 12 |
| L1 exe apps (WezTerm, Spotify, Discord), Enter to window | 249-405 ms, focus at window | not changed | Prism adds 5-8 ms | 22 |

Kept: L-001 (0f161ce9), L-002a (41056d70). Reverted: L-002 in-process form.

Open, for the owner:
- Packaged apps keep the palette on screen 220-360 ms after Enter: `ActivateApplication` returns after the
  app is activated, and the palette hides only then (the order gives the app Prism's foreground right).
  Hiding before the call changes the UI timing: a taste decision.
- `shell_open` (`ShellExecuteW`, error UI on) also opens `.lnk`/`.url` locations in Prism's process. A
  shortcut with a missing target shows a modal "Problem with Shortcut" box on the launch thread, and the
  launch gate holds until the box closes. The owner's index has no such entry today (the MSYS2
  entries are AUMID-only and go through `explorer.exe`).
- The first `ShellExecuteW` in a new Prism process costs 25-115 ms more (shell DLL load).

### Incident 2026-10-29 ~14:20-14:58: the launch bench ended Explorer

`launch_bench.rs` ended any process that outlived its closed window by 5 s. File Explorer and Control Panel
windows belong to the shell (`explorer.exe`), so the L-002 runs ended the owner's Explorer; Windows restarted
it for a time and then stopped. Prism 1.0.15 then started (update, 14:55) with no Explorer, gave up the
Win-key bridge after its 120 s startup retries, and showed "Win-key mode disabled". Explorer was started
again by hand at 14:58.

- Bench fix: `close` ends only a process created after the launch began.
- Product fix: the startup shortcut retries wait for Explorer for as long as it is missing; only attempts made
  while Explorer runs count toward the 480 (`backend.rs` `apply_startup_shortcut`).

## Session 2026-11-09 (E): search, app performance, and resource use

Owner: "optimize the search and the overall app performance and resource usage". Offline only (no desktop
sessions): parity mode for the UI layer, examples on a catalog copy for the backend, and read-only samples
of the installed app for the field profile.

- Work: branch `oploop-perf` from `9b591f3f` (release 1.0.20). Baseline binaries: `target/oploop/e/base/`
  (`prism.exe`, `catalog_bench.exe`, release profile, built at `9b591f3f`).
- Catalog copy: `target/tmp/bench/data/catalog.db` (SQLite backup API, 2026-11-09, 4.72 GiB), with copies of
  `apps.json`, `prism.json`, `intent-cache.db` and `icons/`.
- Build: cargo (blaze fails on this machine, see session C). `TMP`/`TEMP` = `target/tmp`.

### Field profile (installed 1.0.20, read-only samples, `bench/threads.py`, `bench/memmap.py`)

After 31 minutes: 420 MiB private, 392 MiB working set, 134 threads, 1,080 handles, 51.6 s CPU, 4.3 GB read,
204 MB written. Committed private memory by region: 380.6 MiB in 212 allocations (five blocks of 16 MiB or
more: 141.6 MiB; 22 blocks of 4-16 MiB: 204.6 MiB).

CPU by thread since the start: mouse hook thread (`audio_hook.rs`, `WH_MOUSE_LL`) 15.0 s (14.3 s kernel), main
11.5 s, `VSyncProvider` 5.6 s, 103 NVIDIA driver threads 3.2 s, `prism-flush` 1.8 s.

A sample of 393 s, hidden, while cargo builds ran on the machine (`target/tmp/bench/fieldwatch-1.jsonl`): 6.59 s
CPU (1.7% of one core) = scope repairs on the tokio blocking pool 3.0 s + `prism-flush` 1.6 s + `VSyncProvider`
0.76 s + mouse hook 0.34 s (all of it in the 26 s with cursor movement: 13 ms/s) + other 0.9 s. Writes: 174 MiB
in 76,094 operations (writes in 248 of the 393 s). Thread count: 133 at rest, **647** at the peak.

### Correctness floor (at `9b591f3f`)

| Check | Command | Baseline |
|---|---|---|
| Typecheck | `cargo check --workspace --all-targets` | pass |
| Lint | `cargo clippy -p prism-core -p prism-ui -p prism-app` | prism-core 10, prism-ui 24, prism-app 1 warnings |
| Judge | `cargo build -p prism-judge`, `bun migration/judge/judge.mjs` | 277/277 |
| Parity journeys | `uv run .agents/skills/verify-prism/scripts/verify.py run <scenario>` | see each iteration |

No unit tests (owner rule): each iteration names its end-to-end check.

### Journeys

| ID | Journey | Harness | Metric | Baseline (median, range, n) |
|---|---|---|---|---|
| E1 | UI layer at rest, palette hidden | `uv run oploop/bench/uiidle.py --a <exe>` (parity mode, no backend) | context switches per second (a count), CPU ms per second (cycle counters) | 300 /s (224-334); 2.22 ms/s (1.67-2.67), n=5 |
| E1b | UI layer at rest, palette open, no input | same | same | 1,366 /s (881-1,418); 10.07 ms/s (6.37-10.24), n=5 |

More journeys follow below as their harnesses are built (file churn, keystroke search, memory).

### E-001 The vsync thread waits while no window is visible (patch 33)

- Journey: E1.
- Profile: `vendor/gpui/src/platform/windows/platform.rs:240` `begin_vsync_thread`: the loop calls `DwmFlush`
  and `RedrawWindow` for each window on each vertical blank (144 Hz), also while the palette is hidden. In the
  E1 baseline the `VSyncProvider` thread uses 1.98 of the 2.22 ms/s (89%) and causes almost all of the 300
  context switches per second. In the field: 5.6 s of CPU in 31 minutes, 0.76 s in the 393 s sample.
- Hypothesis: a hidden window gets no `WM_PAINT`, so the loop does no useful work then. If the thread waits
  on a signal while no window is visible (set by `WM_SHOWWINDOW` and by `WM_WINDOWPOSCHANGED` with
  `SWP_SHOWWINDOW`; 1 s timeout as a safety net), E1 should drop from 300 to fewer than 10 context switches
  per second and from 2.2 to about 0.3 ms/s. The first frame after a show does not change: GPUI draws it
  inside `WM_SHOWWINDOW`. E1b should not change.
- Test: `uiidle.py` checks the capture after the hidden period (the palette must paint again), and the
  parity journeys that hide and reopen must pass.
- Change: `vsync.rs` `notify_window_shown` / `take_window_shown` / `wait_for_window_shown` (a flag and a
  condition variable); `platform.rs` `begin_vsync_thread` waits there when no window is visible and the 1 s
  grace after the last show is over; `events.rs` signals from `WM_SHOWWINDOW` (show) and from
  `WM_WINDOWPOSCHANGED` with `SWP_SHOWWINDOW` (`palette_window::raise` shows that way).
- Result (`results/raw/e001-uiidle.jsonl`, A B B A x3, n=6 a side; the machine was busier than at the
  baseline, so both sides are higher): hidden CPU 4.46 ms/s (4.15-4.87) -> 0.61 ms/s (0.50-0.65), -86%,
  every B below every A; context switches 262 /s (233-307) -> 67 /s (61-70), -74%. `VSyncProvider` 3.89 ->
  0.014 ms/s. What is left (0.6 ms/s, about 60 switches a second) is the NVIDIA driver's own threads
  (`nvwgf2umx.dll`). E1b (open, no input): 16.3 (14.8-17.2) -> 15.4 (14.5-16.8) ms/s, ranges overlap.
- Did the work happen: the capture 120 ms after "open, type `note`" that follows the hidden period shows the
  query and the Notepad row, and is the same image in all 8 runs of a second A/B (4 a side).
- Gate: typecheck pass; judge 277/277; parity journeys 23/23 (`target/verify/runs/20261109-235236`).
- Not checked offline: the real shell's show path (`shell.rs` `present_native`). It calls the same
  `ShowWindow(SW_SHOW)`, which sends both signals. A desktop smoke run (`bench/probe.py`) before a release
  covers it.
- Decision: KEEP.

### Journey E3: the catalog while files change (`churn_bench`, `bench/churn_ab.py`)

Harness: `crates/prism-core/examples/churn_bench.rs` opens the catalog copy, registers a test tree
(`target/tmp/bench/churn-tree`) as a volume of its own through the new `FileIndex::sync_volume` (the real
watcher, flusher and scope repairs; the host reports a hidden palette), and starts a child process that
changes files: 100 documents and 20 folders; a build of 150 crates (fingerprints, outputs, a temp folder that
lives 20 ms, a session folder of 20 files that is renamed when the crate is done); a second build of 50
crates; 100 safe saves (a temp file replaces the document), 100 downloads (a rename at the end), 20 folders
that are replaced by a renamed folder; an install of 1,200 packages of 24 files with no pause; a clean that
removes 1,000 packages and the fingerprints. About 80,000 file events in 25 s; 9,300 entries stay. The
child's own file writes are not in the numbers. The window ends 30 s after the child. A second kind of child
compares the catalog rows of the tree with the disk once a second (path, folder flag, parent).

| ID | Metric | Baseline (median, range, n=3) |
|---|---|---|
| E3 | CPU of the process | 4.13 s (3.47-4.41) |
| E3 | bytes written (catalog WAL) | 128.8 MiB (127.3-131.9) in 52,862 operations |
| E3 | threads at the peak (7 before the churn) | 373 (352-375) |
| E3 | private bytes at the peak (187 MiB after the window) | 1,084 MiB (248-1,180) |
| E3 | catalog rows that differ from the disk at the end | 1,220 / 1,212 / 1,220: never equal (an error in each run) |

The first form of the generator (no documents, `results/raw/e-churn-base.jsonl`, n=4) gave CPU 3.79 s
(3.53-4.22), 119.8 MiB (114.3-124.5), 364 threads (351-371), and 991-1,000 differences.

### Defect found by E3: the watcher loses files when a folder is renamed (the floor)

Every baseline run ends with about 1,220 entries of the disk missing from the catalog, for good (only the
6-hour sweep finds them): the 1,000 files of the second build's session folders, the 100 saved documents,
and the files of the replaced folders. Cause, `watcher.rs` `apply_queued_events`: one flush folds its events
into three unordered groups and applies them as renames, then additions, then removals.

- A file added in `a\`, then `a` renamed to `b` in the same flush: the addition still names `a\file`, which
  no longer exists, so it is dropped. The first build hides this: the parent folder is new too, and a new
  folder gets a repair walk.
- A safe save (`Removed(doc)`, `Renamed(tmp -> doc)`): the rename writes the row, and the removal, applied
  last, deletes it.

### E-002 The watcher's fold follows renames (fix)

- Journey: E3 (correctness floor).
- Hypothesis: if a rename moves the pending additions and removals under the old name to the new name, and
  cancels a pending removal of its target (removals below the target go before the renames), then the
  catalog equals the disk a few seconds after the churn ends: differences about 1,220 -> 0 in every run.
  The 1,220 rows are then written, so the WAL bytes should rise by a few percent. A rename that fails
  (a row already has the new path) asks for a repair walk of the target's parent, where it was ignored before.
- Test: `churn_bench` (differences at the end must be 0; it exits with code 1 if not).
- Change, `watcher.rs`: `EventFold` (ordered sets). `rename(from, to)` moves the pending additions and
  removals below `from` to below `to`, cancels a pending removal of `to`, sends removals below `to` ahead of
  the renames, and joins `a -> b`, `b -> c` into `a -> c`. A rename that fails asks for a walk of the
  target's parent.
- First result (`results/raw/e002-churn.jsonl`, n=4 a side): differences 1,204-1,222 -> 1, 0, 0, 40. The
  runs with differences lost one whole session folder: an earlier flush read its files after the rename,
  under the old name, and dropped them as missing; the rename came in the next flush and moved no rows.
- Second form: a renamed folder also gets a repair walk (as a new folder does).
- Result (`results/raw/e002b-churn.jsonl`, A B B A x3, n=6 a side): differences 1,203-1,220 -> 0 in all
  6 runs; the catalog equals the disk 1.06-1.6 s after the churn ends (before: never). Bytes written 130.6
  MiB (126.3-133.6) -> 98.1 MiB (91.7-100.2), -25%, p 0.005: the rows come in the flush's one transaction,
  not from many small repair walks. Read operations -69%. User CPU 1.37 -> 1.74 s (+27%, p 0.005); CPU total
  4.41 s (3.70-5.27) -> 5.25 s (3.89-5.64), +19%, p 0.23 (not significant). The fix does work that the
  baseline skipped (it lost those rows). Threads at the peak 312 -> 310 (no change).
- Gate: typecheck pass; clippy prism-core 10, prism-ui 24, prism-app 1 (the floor); judge 277/277.
- Decision: KEEP (a fix; E3's floor is now 0 differences, and the next A/B runs use this build as A).

### E-003 At most two repair walks at one time

- Journey: E3.
- Profile: `catalog/mod.rs` `request_scope_repair`: each new or renamed folder asks for a repair walk, and
  each walk runs on a blocking-pool thread of its own. When a burst goes quiet (`SCOPE_REPAIR_QUIET`, 2 s),
  all the waiting walks start together: 7 threads before the churn, 310-373 at the peak (647 in the field
  sample). Each walk also reserves a batch of 20,000 rows (`scanner.rs:221`, 3.4 MB) before it reads one
  folder: private bytes reached 1,084-1,241 MiB in 3 of 13 runs. All walks share one reader and one writer
  connection, so they mostly wait on each other.
- Hypothesis: a semaphore of two slots for the walks (and one slot for shard-root walks, so that a long
  walk leaves a slot for the short ones) should hold the peak below 20 threads and remove the private-bytes
  spikes, with the same rows at the end and no later freshness (about 1.1 s). CPU should drop a little
  (fewer thread starts, less lock contention).
- Test: `churn_bench` differences must stay 0; the time until the catalog equals the disk must not rise.
- Change, `catalog/mod.rs`: `repair_slots` (a semaphore of `SCOPE_REPAIR_SLOTS` = 2) and `shard_repair_slot`
  (1, for shard-root walks); a repair takes its slot after its quiet wait and marks the pass start then, so
  the pass covers the requests that came while it waited.
- Result (`results/raw/e003-churn.jsonl`, A = E-002 build, A B B A x3, n=6 a side): threads at the peak 310
  (289-349) -> 14 (14-14), p 0.003; handles at the peak 403 -> 107; private bytes at the peak 213.5 MiB
  (204.3-760.6: two runs above 500 MiB) -> 190.0 MiB (188.7-194.0), p 0.005; user CPU 1.79 -> 1.59 s (-11%,
  p 0.013); CPU total 4.98 s (4.72-5.49) -> 4.45 s (4.28-5.67), -10.5%, p 0.30 (not significant); bytes
  written 100.9 -> 93.4 MiB (ranges overlap). The catalog equals the disk 1.07-1.13 s after the churn in A
  and 1.07-1.10 s in B; differences 0 in all 12 runs.
- Gate: typecheck pass; clippy at the floor (10 / 24 / 1); judge 277/277.
- Decision: KEEP.

### Journey E4: phase 1 of a keystroke (`query_bench`)

Harness: `crates/prism-core/examples/query_bench.rs` loads the app list from the `apps.json` copy (409
apps), builds the settings index (1,028 entries) and the tools index (92) of this PC, and runs
`query::phase1` for 30 queries with no open windows (two words typed a key at a time, the J3 queries,
settings, tools, a phrase, a query with no match). It writes the hits of each query (kind, id, score) for an
identity check between builds. `--verify` compares the scorer with a copy of the original algorithm for
every target of the three indexes and every prefix of every query.

| ID | Metric | Baseline |
|---|---|---|
| E4 | `query::phase1`, median of 21 runs per query, summed over 30 queries | 69.1 ms (2.3 ms a keystroke), first reading |

Phase 1 runs on a runtime thread, not on the UI thread; its reply paints the app, settings and action rows.

### E-004 The phase-1 scorer allocates nothing for an ASCII target

- Journey: E4.
- Profile (by reading; the bench confirms the total): `query/score.rs:7-8` `score_text` makes a lowercase
  `String` of the query and of the target on every call, and `fuzzy_subsequence` (`:40-41`) makes two
  `Vec<char>`. One keystroke calls it for about 11,000 targets (each app, tool, setting and action title
  and each keyword): about 25,000-45,000 allocations. The callers also build a `Vec<&str>` of the keywords
  of each entry (`query/mod.rs:137`, `:149`, `:187`).
- Hypothesis: prepare the query once for each keystroke (lowercase text, characters, count of letters and
  digits). For an ASCII target, compare bytes with ASCII lowercase on the fly (the same result as
  `to_lowercase`, with no allocation); a target with other characters keeps the present path. Pass the
  keywords as an iterator. E4 should drop from 69 ms to about 10-15 ms (2.3 -> under 0.5 ms a keystroke)
  with identical hits and scores.
- Test: `query_bench --verify` (0 mismatches against the original algorithm) and identical hit lists.
- Change: `query/score.rs` `Query` (`new`, `score`, `score_with_keywords`); `query/mod.rs`, `query/catalog.rs`
  and `query/open_windows.rs` prepare one `Query` for each keystroke and pass the keywords as they are stored.
  `score_text` and `score_with_keywords` stay for single calls (`power.rs`).
- Did the result stay the same: `query_bench --verify` compared the scorer with a copy of the original
  algorithm for 2,098,698 pairs (every title and keyword of the three indexes, plus text with other
  scripts, a final sigma, a dotted capital I and full-width letters, against every prefix of 42 queries): 0
  mismatches. The hit lists of the 30 bench queries are identical in all 12 runs.
- Result (A B B A x3, n=6 a side; the machine was busier than at the first reading): 123.3 ms (113.2-128.0)
  -> 26.9 ms (20.3-29.5) for the 30 queries, -78%, p 0.005: 4.1 -> 0.9 ms a keystroke. The slowest query
  left is one letter (`e`, 2.2 ms): many hits to build and sort.
- Gate: typecheck pass (all targets); clippy at the floor (10 / 24 / 1); judge 277/277.
- Decision: KEEP.

### Journey E5: frames for a typed query (`bench/uiframes.py`)

Harness: `prism.exe --parity` with `ZED_MEASUREMENTS=1` (GPUI prints one `frame duration` line for each frame
it builds and paints). The scenario opens the palette, types the query one key at a time with 200 ms between
the keys, and captures the palette. The frame count is exact: the same in every run.

| ID | Query (keys) | Frames at open | Frames for the keys | Time in frames for the keys |
|---|---|---|---|---|
| E5 | `report` (6; 6 file rows) | 23 | 39 (6.5 a key) | 49.6 ms (46.0-54.1), n=3 |
| E5 | `power` (5; power plans) | 22 | 77 (15.4 a key) | 71.4 ms (68.8-73.9), n=2 |
| E5 | `zzqx` (4; no result) | 22-23 | 12 (3.0 a key) | 10.7 ms (9.7-11.6), n=2 |

A key with no result costs three frames: the echo, the file reply (35 ms later) and the power-plan reply
(50 ms later). The 22-23 frames at open paint a 150 ms fade of two footer icons (the only pixels that change
after the first frame, x 520-570, y 590-602): a state of the footer changes at each open. That is motion
design, so it is a note for the owner and not a change here.

### E-005 A power-plan reply that changes nothing draws no frame

- Journey: E5.
- Profile: `prism-ui/src/state/palette.rs:583-589` `query_power_plans`: 50 ms after each key the reply sets
  `power_plans` and calls `rebuild`, which builds every section again and paints a frame. `set_query`
  emptied the list before, and most queries match no plan, so the reply changes nothing: one of the three
  frames of a key with no result.
- Hypothesis: rebuild only when the reply differs from the list. `zzqx` should drop from 12 to 8 frames
  (3 -> 2 a key) and `report` from 39 to 33 (one frame less a key), with the same final image; `power`
  keeps its rows.
- Test: `uiframes.py` (same capture in all runs of both builds) and the parity journey `power-plan-switch`.
- Result (`results/raw/e005-uiframes.jsonl`, A B B A x2, n=4 a side; the counts are exact, the same in each
  run): `zzqx` 12 -> 8 frames (3 -> 2 a key; time in frames 11.5 -> 8.9 ms); `report` 39 -> 34 frames (6.5
  -> 5.67 a key; 52.1 -> 47.9 ms); `power` 77 -> 75. The captures after the typed query and after the second
  open are the same images in all 24 runs.
- Gate: typecheck pass; clippy at the floor; judge 277/277; parity journeys 23/23
  (`target/verify/runs/20261110-114351`), `power-plan-switch` with `--expect set_power_plan`.
- Decision: KEEP.
- Also measured with the frame harness and the owner's real app list (409 apps with icons, the owner's
  settings; `target/tmp/bench/fixture-real.json`, not in the repo): the first open after a start paints its
  first frame in 60.9 ms (55.0-63.3) and 17 frames in 126 ms; a later open paints one frame in 3.7 ms
  (3.1-4.4), n=4. The typed keys cost the same as with the small fixture (38 frames, 50 ms for `report`).

### Field recording of file events (`bench/fsevents.py`)

A read-only watch of `C:\Users\hi` for 600 s on 2026-11-10 (names only, as Prism's watcher sees them; the
bench's own test tree left out): 563,335 events (257,341 added, 250,946 removed, 27,524 renamed), 98% of them
from one other project's build folder. Of the added entries, 17.2% are gone again within 0.75 s, 19.6%
within 2 s, 20.3% within 5 s. Row writes that a watcher with a given flush window applies (additions and
removals that survive the window): 374,239 at 0.75 s; -13.5% at 2 s; -25.2% at 5 s; -32.0% at 10 s; -36.5%
at 30 s. So this machine removes about 250,000 rows from the catalog in 10 minutes of such work, and the
name index reloads in full after 730,000 removals (`name_index.rs` `needs_sync_with`).

### E-006 The name index keeps a small headroom and grows by 1/32

- Journey: S4 (index memory) and S3 (keystroke search), with the new first-append phase of `catalog_bench`
  (1,000 new rows, then one search; `append_ms`, `append_mib`).
- Profile: `name_index.rs:645-661` `Names::reserve` grows each of the eight buffers by 1/8 of its length
  when an append does not fit. The load sizes the buffers exactly, so the first search after any new file
  moves all of them (about 145 MiB copied) and leaves 1/8 of slack: `append_ms` 39.6-44.2 ms (a usual
  search takes about 4 ms), `append_mib` +8.2 to +10.8 MiB (n=4). In the installed app the row buffers are
  24.68 MiB each: 1.125 times their rows.
- Hypothesis: reserve 1/32 of headroom at the load (about 4 MiB, room for about 180,000 new rows) and grow
  by 1/32 after that. The first append then moves nothing: `append_ms` should drop from about 40 ms to
  about 5 ms, and the memory after the append should drop by about 5 MiB, with the same results.
- Test: `catalog_ab.py` compares the result lists of every run.
- Change, `name_index.rs`: `GROWTH_SHARE` = 32; `load_rows` reserves the rows plus 1/32; `shrink_names`
  shrinks the name buffers to their length plus 1/32; `reserve` grows by 1/32.
- Result (`results/raw/e006-catalog.jsonl`, A B B A x3, n=6 a side): the first search after 1,000 new rows
  37.1 ms (30.8-52.7) -> 13.2 ms (12.8-15.4), -64%, p 0.005; private bytes after that append 177.2 MiB
  (175.2-178.4) -> 161.1 MiB (160.3-164.8), -16.1 MiB, p 0.005 (the 1/8 slack of eight buffers: 17.5 MiB by
  arithmetic). Index memory right after the load 149.8 -> 153.5 MiB (+3.6 MiB: the headroom). Load 2.76 ->
  2.72 s (p 0.69); the 26 result lists are identical in all 12 runs.
- Gate: typecheck pass; clippy prism-core 10 (the floor); judge 277/277.
- Decision: KEEP. In the app the first append comes within minutes of each start, so the steady state is
  16 MiB lower.

### E-007 The writer connection's page cache: 8 MiB, not 32 MiB

- Journey: E3 (private bytes after the churn) and its write and CPU numbers as the guard.
- Profile: `catalog/db.rs:225` `configure_pragmas` sets `cache_size = -32000` (31 MiB) for both connections;
  the reader lowers its own to 8 MiB (`:190`), the writer keeps 31 MiB. The watcher's writes fill it: E3's
  private bytes are 161 MiB before the churn and 187-189 MiB after it (+27 MiB), and they stay.
- Hypothesis: with 8 MiB for the writer, the private bytes after the churn should drop by about 20 MiB.
  A flush writes its rows in path order, so few pages are needed twice in one transaction: the bytes
  written and the CPU should stay inside the noise (a cache that is too small writes a page to the WAL more
  than once). If they rise, the change goes out.
- Test: `churn_bench` differences 0; write bytes and CPU not above A beyond noise.
- Change, `catalog/db.rs`: `WRITER_CACHE_KIB` = -8000, set for the writer after `configure_pragmas`.
- Result (`results/raw/e007-churn.jsonl`, A = E-006 build, A B B A x3, n=6 a side): private bytes after the
  churn 193.0 MiB (191.4-194.4) -> 169.4 MiB (167.2-170.6), -23.6 MiB, p 0.005; at the peak 196.9 -> 176.0
  MiB. Bytes written 94.8 -> 95.4 MiB (p 1.0) and CPU 5.05 -> 5.13 s (p 0.94): no change. Page reads 58.7 ->
  74.5 MiB (+27%, p 0.005): pages that left the smaller cache come back from the system file cache, with
  no CPU cost that shows. Fresh after 1.07-1.23 s (A: 1.07-1.10 s); differences 0 in all 12 runs.
- Gate: typecheck pass; clippy prism-core 10 (the floor); judge 277/277.
- Decision: KEEP.

### Journey E3r: a replay of 60 s of real file events (`churn_bench --recording`)

The built-in script of E3 has 1,400 folders in 35,000 entries. The field recording has one folder for each
2.8 entries (a test suite that makes a sandbox for each test). `churn_bench --recording
target/tmp/bench/replay-60s.jsonl` replays the slice 430-490 s of the recording below the test tree, each
event at its recorded time: 193,093 events (88,295 added, 88,270 removed, 8,264 renamed; 96,109 paths, 34,323
of them folders). The 67,586 entries that the slice removes or renames but does not add are made before the
watcher starts.

| ID | Metric | Baseline (E-007 build, 2 runs) |
|---|---|---|
| E3r | CPU of the process for the 60 s of events | 28.9 s / 25.5 s (kernel 22.2 / 19.1, user 6.7 / 6.3) |
| E3r | bytes written | 858 / 845 MiB in about 355,000 operations |
| E3r | bytes read | 791 / 733 MiB |
| E3r | repair walks (`file-index-updated` events) | 27,413 / 27,442 |
| E3r | catalog equal to the disk | 3.1 s after the last event; 0 differences |

By thread (cycle counters, one run): the flusher 8.4 s, the watcher's readers 1.9 s; the rest (about 15 s)
is the repair walks on blocking-pool threads. So one minute of that test suite costs Prism half a core and
850 MiB of writes. The E-002 fix holds on the real pattern (0 differences).

### E-009 A new folder gets a repair walk only when it holds an entry without an event

- Journey: E3r (and E3 as the guard).
- Profile: `watcher.rs` `apply_queued_events`: every added folder asks for a repair walk
  (`dirty_scopes.insert`), 27,400 walks for the slice. A walk costs a task, two timers, a blocking-pool run,
  a listing of the volume root (`ensure_current_shards`), a folder listing, a catalog query, and a
  `file-index-updated` event: about 15 s of the 26-29 s. The walk exists for a folder that arrives with
  content: its children send no events.
- First hypothesis (wrong, logged as it was written): "a folder whose creation time is inside the current
  flush window cannot hold an entry without an event, so it needs no walk". Result of that form: CPU 28.9 ->
  11.0 s, but 1 file missing from the catalog in each run, the same file. Cause: a move between two folders
  is reported as a removal and an addition, not as a rename. A temp folder that is made, filled and moved
  inside one window is new by its creation time and still arrives with content. REVERTED in that form.
- The trace also showed a defect in the reader (and in the bench's first replay): renames that run at one
  time in different folders interleave their halves (old A, old B, new A, new B: 14 cases in the 60 s
  slice, 180 pairs with other events between them). `run_reader_loop` kept one waiting old name, so it
  paired old B with new A: the wrong folder is renamed in the catalog, and the rows of A stay as ghosts.
  The repair walks hid most of that.
- Second hypothesis: list each added or renamed folder at the flush (the listing carries the creation times)
  and ask for a walk only when it holds an entry that this flush has no addition for and that was there at
  the take. A folder made and filled in place needs no walk. With the reader's rename halves paired by
  folder, and the volume root listed only for a repair at the root or one level below it, walks should drop
  from 27,400 to a few thousand (moved folders, renamed folders with rows), CPU from about 27 s to about
  17 s, and bytes read by a third, with 0 differences in E3r and E3.
- Test: `churn_bench` on the replay (now faithful: the bench pairs rename halves by folder too, and prints
  how many replayed operations failed) and on the built-in script, which has a new phase: four threads that
  each make a temp folder with a file and rename it, 150 times, in a folder of their own. Differences must
  be 0, and the time until the catalog equals the disk must not rise.
- Change: `watcher.rs` `holds_unreported_entry` (one listing of the folder; an entry counts when this flush
  has no addition for it and it was made before the take), used for added and for renamed folders;
  `run_reader_loop` keeps up to `MAX_PENDING_RENAMES` old names and pairs a new name with the old name of
  its folder; `catalog/mod.rs` `reconcile_scope_sync` lists the volume root only near the root.
- Result on E3r (`results/raw/e009-replay.jsonl`, A = E-007 build, A B B A x2, n=4 a side; the replay did
  184,829 operations with 0 failures): CPU 33.9 s (33.6-34.3) -> 17.1 s (15.1-18.0), -50%, every B below
  every A, p 0.03; bytes read 807 -> 487 MiB (-40%); bytes written 882 -> 786 MiB (-11%); the catalog equals
  the disk after 3.4-5.6 s in A and 3.0-3.7 s in B; differences 0 in all 8 runs. Walks about 27,400 -> 2,970.
- Guard on E3 (built-in script with the new phase of renames on four threads, 3 runs): differences 0,
  equal after 1.1-1.2 s, repair walks 3,580 -> about 200, CPU and bytes written inside the earlier range.
- Gate: typecheck pass; clippy prism-core 10 (the floor); judge 277/277.
- Decision: KEEP.

### E-008 While the palette is hidden, the watcher flushes after 10 s (or 4,096 events)

- Journey: E3r.
- Profile: `watcher.rs` `run_flusher_loop` applies the queue each 750 ms. In the field recording 20% of new
  entries are gone within 5 s; the analysis gives 25% fewer row writes with a 5 s window and 32% with 10 s.
  Nobody reads the catalog while the palette is hidden.
- Hypothesis: while the host reports a hidden palette, hold the queue until its oldest event is 10 s old or
  4,096 events wait (a quarter of the limit where the queue collapses into walks); flush at the next tick
  when the palette shows. The slice has about 3,200 events a second, so the count limit acts after about
  1.3 s: bytes written should drop by about 10-15% and CPU a little, with 0 differences. Search freshness
  at an open stays inside one 750 ms tick, as now.
- Test: `churn_bench` on the replay (the bench host reports a hidden palette): differences 0.
- Change, `watcher.rs` `run_flusher_loop`: `HIDDEN_FLUSH_AGE` (10 s) and `HIDDEN_FLUSH_EVENTS` (4,096); the
  loop keeps its 750 ms tick and flushes at once when the palette is visible, the queue collapsed, or a
  limit is reached. With no host the palette counts as visible.
- Result (`results/raw/e008-replay.jsonl`, A = E-009 build, A B B A x2, n=4 a side): bytes written 802.3 MiB
  (792.5-814.1) -> 702.1 MiB (687.4-711.5), -12.5%, every B below every A, p 0.03; CPU 16.5 s (15.9-17.5) ->
  15.3 s (14.6-16.1), -7.5%, p 0.06 (not significant); differences 0 in all 8 runs. While hidden, the
  catalog equals the disk 2.9-12.7 s after the last event (A: 2.9-3.1 s): the hold, as designed.
- Gate: typecheck pass; clippy prism-core 10; judge 277/277.
- Decision: KEEP as its own commit. It changes when a hidden Prism writes, not what a search shows: at an
  open the flush comes inside one 750 ms tick, as before. The owner can remove this one commit.

### Session E summary (2026-11-09 and 2026-11-10)

| Journey | Before | Now | Change | n a side |
|---|---|---|---|---|
| E1 UI at rest, hidden: CPU / context switches | 4.46 ms/s / 262 /s | 0.61 ms/s / 67 /s | -86% / -74% | 6 |
| E3 threads at the peak under file churn | 310 (289-349) | 14 | -95% | 6 |
| E3 private bytes at the peak / after the churn | up to 1,241 MiB / 193 MiB | 176 MiB / 169 MiB | no spikes / -24 MiB | 6 |
| E3 catalog rows that differ from the disk | 1,203-1,220, for good | 0 | fixed | 6 |
| E3r 60 s of real file events: CPU | 33.9 s | 15.3 s | -55% | 4 |
| E3r bytes written / read | 882 / 807 MiB | 702 / 444 MiB | -20% / -45% | 4 |
| E4 phase 1, 30 queries | 123.3 ms | 26.9 ms | -78% | 6 |
| E5 frames for a key with no result | 3 | 2 | -1 frame | 4 |
| S3 first search after new files | 37.1 ms | 13.2 ms | -64% | 6 |
| S4 index memory after the first append | 177.2 MiB | 161.1 MiB | -16.1 MiB | 6 |

Kept: E-001 (20bfeec6), E-002 fix (2d12b825), E-003 (ac39df74), E-004 (9bcbc319), E-005 (7b451604), E-006
(877c2533), E-007 (510c9304), E-009 (ce317d21), E-008 (this commit). Reverted: E-009 first form (creation
time rule: it lost a file). Floor: typecheck pass, clippy 10 / 24 / 1, judge 277/277 before and after;
parity journeys 23/23.

Not done, for the owner: the 35 ms file-search debounce; the mouse hook (13 ms of CPU per second of cursor
movement; a hook only near the taskbar, or one inside Explorer); a slimmer catalog schema (rows are about
880 bytes: three copies of each path); a name-index snapshot file (each start reads 4.3 GB); the 6-hour sweep
(no search reads the sizes and times it refreshes); the 150 ms fade of two footer icons at the first open;
a real-app check of E-001 on the agent screen before a release.

Next hypotheses: (1) the name index reloads in full after 730,000 removed rows and searches use the slow SQL
path meanwhile: build the new index aside and swap; (2) one transaction for each flush (renames, additions
and removals are 3 + N transactions now); (3) the first open after a start paints its first frame in 61 ms
(later opens: 3.7 ms): warm the caches once after the app list loads.

## Session 2026-11-10 (F): UX and UI

Owner: "keep trying to optimize it also in the UX department and UI". Branch `oploop-ux` from release 1.0.21
(9a30019e). Same floor and harnesses as session E. GUI work goes to the agent screen (owner rule of
2026-11-10); these iterations stay offline.

### F-001 One hidden frame after the app icons load (the first open after a start)

- Journey: E5, first open with the owner's app list (`fixture-real.json`): first frame 60.9 ms (55.0-63.3),
  17 frames, 126 ms; a later open paints one frame in 3.7 ms.
- Profile: the first frame shapes each text for the first time, puts each glyph in the atlas, decodes the
  visible app icons, and rasterizes the SVG icons. A later open finds all of that in the caches.
- Hypothesis: draw the window once while it is hidden, when the first app icons arrive (`Window::draw`, no
  present). The first open should then paint its first frame in under 10 ms, with the same image.
- Test: `uiframes.py` (same captures in all runs) and the parity journeys.
- Change, `prism-ui/src/app.rs`: `Launcher` observes the palette state; at the first app icons, while the
  phase is hidden, it draws the window once (`window.defer` + `Window::draw`, no present).
- Result (`results/raw/f001-uiframes.jsonl`, real app list, A B B A x2, n=4 a side): first frame of the
  first open 48.9 ms (43.7-99.3) -> 14.8 ms (10.2-22.0); frames 18.5 -> 2; time in frames 109 -> 21 ms. The
  later open and the typed keys do not change (1 frame, 3.5-3.7 ms; 33 frames). Same captures in all 8
  runs. The 150 ms fade of two footer icons no longer plays at the first open: it ends in the hidden frame.
- Gate: clippy prism-ui 24 (the floor); judge 277/277; parity journeys 23/23.
- Decision: KEEP. Not checked offline: the real app gets its icons from the backend; the same observer runs.

### F-002 The first key after a pause searches files with no wait (owner decision 2026-11-10)

- Journey: J3 (key to file rows). `state/palette.rs` `run_file_search` waits `FILE_SEARCH_DELAY_MS` (35 ms)
  before each file search; the search takes about 4 ms. The owner chose: the first key after a pause
  searches at once, keys that follow within 35 ms still wait.
- Hypothesis: a key that comes 35 ms or more after the last one starts its file search at once, so the file
  rows of that key show about 35 ms sooner. Fast typing keeps the wait, so it looks as before.
- Test: `uiframes.py` (200 ms between keys: each key is a first key): same captures; parity journeys.
- Change, `state/palette.rs`: `last_file_search`; `run_file_search` skips the wait when 35 ms or more
  passed since the last request.
- Result (`results/raw/f002-uiframes.jsonl`, keys 200 ms apart, A B B A x2, n=4 a side, exact counts):
  `report` 34 -> 29 frames, `zzqx` 8 -> 5 frames: the file reply now lands with the frame of the key's
  echo. The time from a key to its file rows was not measured offline (the bench has no clock for it): by
  the code, the 35 ms wait is gone for such a key.
- Captures: B differs from A by 1 pixel (typed) and 10 pixels (second open), each by one level of 255. The
  eye cannot see that; the cause is probably the order in which glyphs enter the atlas.
- Gate: clippy prism-ui 24; judge 277/277; parity journeys 23/23.
- Decision: KEEP.

Owner rule from here on (2026-11-10): the main agent finds and measures; a Sonnet subagent at high effort
implements each fix.

### F-003 A name-index reload does not send searches to the SQL path

- Journey: S3 (keystroke search) during a reload.
- Profile: `name_index.rs` `load_rows`: a reload (`reload_requested`, after 730,000 removed rows or a
  quarter of the rows marked deleted) calls `reset()` first. `loaded` is false for the whole load (2.4-2.8 s),
  so `candidates` returns `None` and each search uses the SQL stages (no substring stage; about 200 ms for a
  common name against about 4 ms). The field recording removes 250,000 rows in 10 minutes.
- Hypothesis: load the new rows into a fresh `Names` beside the live one and swap it in under the write lock.
  Searches during a reload then keep the index speed (about 4 ms) and the substring results. Cost: both
  indexes are in memory for the 2.4-2.8 s of the load (about +150 MiB, then back).
- Test: `catalog_bench` gets a reload phase: request a reload, run the 26 queries while it loads, compare
  their result lists with the lists before the reload, and report the summed time.
- Change (Sonnet subagent, commit 8ecf9a85 picked as the commit before this entry): `reload()` builds a fresh
  `Names` with the next generation and swaps it in under the write lock; rewritten ids taken by live
  searches during the reload are logged and applied again after the swap; `catalog_bench` runs the 26
  queries in rounds during a reload.
- Result (A = the old reload code with the same bench phase, A B B A A B, n=3 a side): during the reload
  (A 3.4-3.6 s, B 2.9-3.1 s) A completes 0 rounds of the 26 queries (one round takes longer than the whole
  reload: more than 130 ms a query on the SQL path), B completes 6 rounds at 388 ms (349-388) a round, 15 ms
  a query, with result lists equal to the lists before the reload. After the reload the lists are equal on
  both sides. Private bytes at the peak 382 MiB -> 530 MiB (+148 MiB for about 3 s, then back).
- Gate: typecheck pass; clippy prism-core 10; judge 277/277.
- Decision: KEEP. The memory peak during a reload is the price; a reload comes only after 730,000 removed rows.

### F-004 One write transaction for each watcher flush

- Journey: E3r (bytes written, CPU of the flusher).
- Profile: `watcher.rs` `apply_queued_events` commits the removals that go first, then one transaction for
  each rename (`db.rename_file`; 8,264 renames in the 60 s slice), then the additions, then the removals.
  Each commit writes its changed pages to the WAL again.
- Hypothesis: one `Database` call that applies the whole fold in one transaction should cut the bytes
  written on E3r by 5% or more and the flusher's CPU a little, with 0 differences.
- Test: `churn_bench` on the replay and on the built-in script: differences 0.
- Change (Sonnet subagent, commit 39f8c6e8 picked; its unit test removed after it, owner rule):
  `Database::apply_flush` runs the removals that go first, the renames (each in a savepoint, so a failed
  rename is undone alone), the additions and the last removals in one transaction; `apply_queued_events`
  calls it once.
- Result on E3r (`results/raw/f004-replay.jsonl`, A B B A x2, n=4 a side): bytes written 701.2 MiB
  (692.6-713.4) -> 448.5 MiB (442.3-452.4), -36%; CPU 20.9 s (18.8-23.0) -> 15.9 s (14.8-16.9), -24%; every
  B below every A, p 0.03. Differences 0 in the 4 B runs.
- Guard on E3 (built-in script, 2 runs): differences 0.
- Gate: typecheck pass; clippy prism-core 10; judge 277/277.
- Decision: KEEP.

### Open defect found by the F-004 A/B (not fixed)

One of the 4 A runs (the code of release 1.0.21 plus E-008 and F-003) ended with 1 difference: an EXTRA row
for a folder that no longer exists (`...\cit\t705\bar\target`). It did not show in 20 earlier replay
runs. Suspect, not confirmed: a repair walk reads a folder listing, the folder is removed and the flush
deletes its row, and the walk then writes the row from its old listing (`scanner.rs` `scan_volume_inner`
lists first and writes later). Next step: make it reproduce (a script that removes folders while walks
run), then give the fix to a subagent.

### F-005 A repair walk does not write a row for an entry that is gone (fix for the open defect)

- Evidence: the recording for the ghost row. `t705` is removed and made again (NTFS gives the new folder the
  old creation time, so it gets a recursive repair walk, 2-20 s later); `t705\bar\target` gets its name by
  a rename at 39.19 s; `t705\bar` is renamed to `bar2` at 40.97 s. The EXTRA row is `t705\bar\target`.
- Cause (from the code, `scanner.rs` `scan_volume_inner`): the walk lists a folder, puts the rows that
  differ in `batch`, and writes the batch at the end of the walk (or at 20,000 rows). When the watcher
  applies a rename or a removal between the listing and that write, the walk then writes rows with the
  old paths. The folder row of `target` differs (its write time moved), so it is in the batch; the rename
  of `bar` moves the catalog's row to `bar2\target`; the walk writes `bar\target` again.
- Hypothesis: if the walk tests that each entry of its batch still exists just before it writes (one
  metadata call for each changed row; an idle sweep has almost none), the stale row is not written. The
  ghost row should not show in 8 replay runs, with CPU and bytes inside the F-004 range.
- Test: `churn_bench` on the replay, 8 runs: differences 0 in each. A/A rate before: 1 in about 12 runs.
- Change (Sonnet subagent, commit 574d0ba4 picked): `scanner.rs` `flush_file_batch` drops each item whose
  path gives "not found" just before the write; another error keeps the item.
- Result: 8 replay runs of the fix (`results/raw/f005-replay.jsonl`): differences 0 in each. An interleaved
  A/B against the F-004 build (`results/raw/f005-ab.jsonl`; a server restart stopped it after 3 runs a
  side): CPU A 23.4 / 21.0 / 23.9 s, B 22.3 / 20.3 / 21.2 s; bytes written A 432 / 429 / 499 MiB, B 434 / 446 /
  443 MiB; differences 0 in all 6. No cost shows. (Both sides read higher than in the F-004 A/B: the
  machine was busier.)
- Limit of the proof: the defect showed once in about 12 runs before, so 11 clean runs make it unlikely,
  not certain, that it is gone. The cause is from the code and one recording, not from a run that fails on
  demand.
- Gate: typecheck pass; clippy prism-core 10; judge 277/277.
- Decision: KEEP.

### F-006 Palette rows share their items (no copy of each item on each rebuild and frame)

- Journey: E5 with the owner's app list (`fixture-real.json`): time in frames for the typed keys and for
  the second open (`uiframes.py`: `type_ms`, `reopen_ms`), same frame counts and same captures.
- Profile (read-only audit U-04, by reading): `features/palette/sections.rs` builds each `PaletteItem` and
  clones every item into `flat_items` (`:297-303`, `:406`, `:499`); `features/palette/palette.rs`
  `render_row` and its callers clone the item 3-4 times for each built row on each frame (`:925`, `:935`,
  near `:1072`, `:1153`, `:1200`), and the groups are copied each frame (`:1509`). An item holds its icon as
  a base64 string of about 5 KB.
- Hypothesis: with the items behind `Rc` (sections and `flat_items` hold the same `Rc<PaletteItem>`; the row
  closures clone the `Rc`), `type_ms` and `reopen_ms` should drop by 10% or more with the same frame counts
  and the same images. If the drop is inside the noise, the change goes out.
- Test: `uiframes.py` with `--fixture target/tmp/bench/fixture-real.json`; parity journeys 23/23.
- Change (Sonnet subagent, commit 370a6e10): items behind `Rc<PaletteItem>` in the sections, `flat_items`,
  the row closures, the drag states and the context menu; the groups borrowed for each frame.
- Result (`results/raw/f006-uiframes.jsonl`, real app list, A B B A x4, n=8 a side): time in frames for the
  typed keys 45.7 ms (36.7-66.1) -> 40.8 ms (34.5-57.0), -11% at the median with fully overlapping ranges;
  second open 4.12 -> 4.17 ms; first open 17.6 -> 17.0 ms; same frame counts (29) and same captures.
- Decision: REVERT (picked and reverted on the branch). The gain is inside the noise, and the change
  touches five files. The copies are not where the frame time goes.

### Session F summary (2026-11-10)

Kept: F-001 hidden warm frame (first open after a start: first frame 48.9 -> 14.8 ms), F-002 first key with
no file-search wait (owner choice; frames 34 -> 29 for `report`), F-003 name-index reload beside the live
index (searches during a reload: 15 ms a query, before: slower than the reload), F-004 one transaction for
each flush (replay: bytes written -36%, CPU -24%), F-005 a walk writes no row for a gone entry (0
differences in 11 runs). Reverted: F-006. Floor: typecheck pass, clippy 10 / 24 / 1, judge 277/277, parity
journeys 23/23 on the UI changes. Not done: a real-app check on the agent screen (its tool server was not
available); the owner decisions listed at the end of session E, except the debounce.


## Session 2026-11-12 (G): background disk and CPU spikes

Owner report: hidden Prism at 183.7 MB/s disk, 4.9% CPU, "Very high" power (normal 0.9 MB/s, 0.3%).
Plan, findings and raw-data paths: `oploop/io-spike/` (task_plan.md, findings.md, progress.md).

- Journey G1: catalog cost while files change, hidden app (`churn_bench` replay of a real 180 s slice of
  `C:\Users\hi` events, `--ballast N` static files below `work\hi` as the home folder; driver
  `C:\Users\hi\prism-scratch\io\run_ab.sh`). Metrics: CPU ms, read MiB, largest repair walk; gate:
  0 catalog differences at the end.
- Floor: `cargo test -p prism-core` 44/44 (after the change; 45 before, one retry test deleted with the
  retry). Judge: cannot build at HEAD (89d02ea3 put `use gpui::SharedString` in prism-ui pure types);
  pre-existing, not in this loop; the judge adapter does not link prism-core.

### G-001 Bound deferral by catalog rows; remove the incomplete-walk retry

- Profile (live, owner's 1.0.25, `io\mon.log` + stack dump): `FileIndex::request_scope_repair` ->
  `scanner::repair_scope` on `C:\Users\hi` (4,582,780 of ~4.7 M rows): ~3 min at 35-65% of a core,
  50-150 MiB/s reads, then again 30 s later (Incomplete retry; 4 folders always deny access).
- Cause: `watcher.rs` `hot_scopes` defers the lowest ancestor with >= 512 unclaimed events in one flush;
  diffuse churn climbs to the home folder (simulated on real events: 5 of the hidden windows in 142 s).
  Nothing bounds the walk it schedules. `mod.rs` retried Incomplete walks (30 s, 2 min, 8 min).
- Hypothesis: defer only scopes with <= 50,000 catalog rows below (useful scopes: 0-3,829 rows; harmful:
  185 k-4.58 M) and drop the retry; G1 reads and CPU should fall when the home subtree is large, with no
  walk of `work\hi`.
- Change (Sonnet subagent, uncommitted): `MAX_DEFERRED_SCOPE_ROWS`, `Database::rows_below_at_most` (count
  outside the queue lock), `take_all` no longer defers; retry, `ScanOutcome.complete`, `repair_scope`
  removed (mod.rs +30/-135).
- Result: ballast 100 k, A B B A n=2/side: CPU 4969/4875 -> 5531/5922 ms, read 257.6/257.4 ->
  270.1/233.7 MiB; A walks work\hi (126 k entries) once a run, B never (largest walk 8,980).
  Ballast 1 M, n=1/side: CPU 7906 -> 7078 ms, read 735 -> 500 MiB; A walk 1,035,400 entries.
  0 differences in all runs. Capped count on the real catalog: 250-270 ms cold, 3-12 ms warm.
- Repeat at 1 M (A C C A, C = G-001 + G-002; raw `io\result-big2-*.txt`): A CPU 5407/7281 ms, read
  728.1/750.1 MiB; C CPU 4000/4235 ms, read 483.9/488.8 MiB. All 1 M runs: A n=3 CPU 5.4-7.9 s (median
  7.3), read 728-750 MiB; fix n=3 CPU 4.0-7.1 s (median 4.2), read 484-500 MiB (-34%, ranges do not
  overlap). n is too small for a rank-sum p < 0.05; the read drop is the same in every pair.
- Decision: KEEP. At the owner's real size (4.58 M rows, 4 walks) the cost removed is minutes of disk and
  CPU per deferral; at a 126 k home the fix costs +0.8 s CPU per 180 s (near break-even).

### G-002 A walk covers the deferred records below it (pattern check of G-001)

- Found by the pattern check: nested records (`C:\Users\hi` and `...\AppData\Local` in the owner's catalog)
  are requeued as two walks; `clear_deferred_scope` deletes only the exact path; a full startup sweep is
  followed by walks of every recorded scope.
- Change (Sonnet subagent, uncommitted): clear records at and below the walked scope; requeue only
  top-most records (`PathBuf::starts_with`); after a full sweep, clear the records older than the sweep.
- Test (end to end, ballast 100 k, catalog copy seeded with `work\hi` and `work\hi\ballast`, stamp 1):
  G-001 only walked both after the startup sweep (101,000 + 119,512 entries), read 380 MiB; with G-002 no
  walk, read 242 MiB. Records left: none in both; 0 differences.
- Decision: KEEP.
- Residual instances, not changed: a failed folder rename walks `to.parent()` recursively (watcher.rs
  ~1124; needs a folder rename onto existing rows, rare); queue collapse merges dirty scopes upward (only
  above ~21 k events/s, and those events are lost, so a walk is required).

### Session G summary (2026-11-12)

Kept (uncommitted on main, owner go-ahead needed): G-001, G-002. Floor: prism-core tests 44/44, release
build of prism-app and all prism-core examples, clippy no new warnings; judge blocked at HEAD (pre-existing
prism-ui break). Next hypotheses: (1) an always-on log line for each repair walk over 1 s (scope, entries,
ms, reason) next to `ui-stall.log`; (2) remember a rejected scope for its deferral period, so the capped
count does not run at each hot flush (3-12 ms warm, 250 ms cold, on the shared reader); (3) a failed folder
rename walks `to.parent()` recursively: walk `to` plus the parent's direct children only.

### G, wide metrics (owner: "lower on all metrics, disk read, GPU, power")

Driver `C:\Users\hi\prism-scratch\io\abrun.py` (raw `io\wide-wide2.jsonl`), ballast 1 M, C A A C C A.
Between the ready and settled marks: bench CPU and I/O, process cycles, peak private bytes / threads /
handles (100 ms), GPU engine running time of the bench pid, RAPL package energy (system-wide).

| metric | A (HEAD) n=3 | C (G-001+G-002) n=3 |
|---|---|---|
| read MiB | 723.2 / 722.5 / 713.5 | 492.3 / 492.2 / 512.3 |
| Gcycles | 20.04 / 25.86 / 24.58 | 18.84 / 18.07 / 18.81 |
| write MiB | 175.2 / 175.3 / 162.5 | 162.4 / 162.4 / 183.4 |
| converged s | 41.1 / 41.7 / 40.7 | 39.5 / 39.2 / 33.8 |
| GPU ms | 0 / 0 / 0 | 0 / 0 / 0 |
| peak private MiB | 182.1 / 181.3 / 181.5 | 262.7 / 230.3 / 240.2 |
| peak threads / handles | 9-10 / 107-108 | 11 / 109 |
| package Wh (system) | 5.25 / 5.23 / 6.01 | 5.23 / 5.53 / 6.21 |

Reads -32% and cycles -24% (ranges apart); writes inside the noise; GPU 0 on both (the live 1.0.25 app
also showed 0 ms GPU in 60 s while it read 5.18 GB); package energy shows no signal (the bench is a small
part of ~70 W). Peak private memory is +50-80 MiB with C: a regression, under investigation (timeline run).

### G, memory question resolved; review round 1 (Opus 5.5 high)

- 1 M memory maps at settle (`io\memmap-mm1m-1-C.txt`, `io\memmap-mm1mA-1-A.txt`): C 199.2 MiB, A 164.6 MiB.
  Every large C buffer is x1.19-1.22 of A's (18.64 -> 22.18, 47.55 -> 58.11 MiB) = the 1 M ballast rows on a
  ~4.8 M-row name index. In A all replay events are deferred, so no flush calls `sync_names`: A's name
  index never takes the ballast rows in the window (stale index, not a saving). Not a regression of G-001.
  Peak above settle (+10-60 MiB): `Names::reserve` grows by max(extra, len/32), so a big append leaves no
  headroom and the next small append reallocates every buffer (pre-existing).
- Review round 1: no blocker. Taken: (1) memo rejected scopes + reject ancestors without a count (reader
  mutex shared with search); (2) re-record in-memory deferred scopes after a clear; (3) filter queued
  events in `defer_scopes`; (4) collapse during sweep buffering can merge dirty scopes up to the home
  (reproduce first: harness `--sweep-at`); always-on `catalog-walks.log`. Not taken: Err/stall retry
  (6 h sweep covers; subtract), ratio bound (fixed cap separates the observed scopes by >10x).
- Round 2 implementation delegated (Sonnet 5.5 high), with the name-index headroom fix (extra + len/32).

### G-003 (in progress) Broad repair after a full sweep under dense churn (review finding 4)

- Harness: `churn_bench --sweep-at S` (full sweep while the replay runs; the watcher buffers).
- Reproduced (D = G-001+G-002+round 2, 1 M ballast, dense Better-Cargo slice prefixed `hi\`, 222 k events
  in 60 s, `--sweep-at 10`): repair walk of `\tree\work` (shard root) 1,073,943 entries, 23 s; run read
  4.75 GB, 162 G cycles; 0 differences. Control without `--sweep-at`: largest walk 95 entries, read 921 MiB,
  46 G cycles. 180 s slice (~477 ev/s) with `--sweep-at 60`: no broad walk.
- Review round 2 (Opus 5.5 high): no blocker in round 2. The walked scope equals the reader's shard root,
  so the cause may be a kernel-buffer overflow of the reader (collapsed pushes do `is_dir` under the queue
  lock on the reader thread) rather than the dirty-scope merge. Debug lines added (temporary) at the reader
  overflow and the collapse; rerun in progress. Design pick (agreed): Candidate A, run the bounded deferral
  on the queue while buffering; only when the volume had a complete sweep before (first index: counts are 0).
- Debug runs (`catalog_debug` lines at the reader overflow and the collapse, kept; a temporary line at
  each name-index load, removed): 2 runs of the same `--sweep-at 10` case: 0 reader overflows; one collapse (6 ms) merged to
  `...\cit` -> walk 153-157 k entries, 8-9 s; no walk of `\tree\work`. Name index: catch-ups only
  (0-858 ms), no full reload. The extra reads (~5 GB vs ~1 GB) come from the mid-churn sweep itself
  (t=10-33 s in the read timeline), not from walks. The one `\tree\work` walk is not reproduced.
- Decision so far: no G-003 code. Candidate A would defer `cit` and walk it after quiet: the same walk as
  the collapse gives now, so no proven gain. A third repro run and a final C vs D check are running.
- Third repro run: 1 reader overflow -> repair walk of `\tree\work` 1,160,685 entries, 10 s, run read
  6.23 GB; the collapse merged only to `...\cit`. Cause confirmed (review round 2 theory): collapsed pushes
  do `is_dir` under the queue lock on the reader thread; with new sandbox folders per event and a busy
  disk the reader falls behind and the 512 KB kernel buffer overflows -> `Overflow(shard root)`.
  2 of 4 sweep-under-churn runs. Fix (round 3, Sonnet): lexical parents on the reader, existing-folder
  resolution on the flusher; deletes the reader's parent memo.
- Round 2 vs round 1 (standard slice, 1 M, C D D C): read 517/518 -> 501/507 MiB; Gcycles 18.6/20.4 ->
  22.4/25.8; converged 32/33 -> 42/37 s; peak private 210/210 -> 212/219 MiB; 0 differences. The
  name-index headroom change did not lower the peak: REVERTED (OpLoop rule). The memo, re-record and
  queued-event filter are correctness/latency fixes from the review (not visible in this bench); kept.
- Review round 3 (Opus 5.5 high, final diff): no blocking defect. Taken: F1 keep only top-most dirty
  scopes after the flusher resolves them (a gone `cit\box7` resolves to `cit` while `cit\keep` stays:
  two walks); F3 a scope outside the root stays as is (Skipped), not a whole-volume walk. Gate F2: the
  round-2 cycle rise must not show in the final check. Accepted: F4 (a gone folder resolves to a large
  parent: correct, as before), F5 (debug lines stay).
- Round 4 (Sonnet): `dirty_scopes.dedup_by(starts_with)` after the path sort; `nearest_existing_folder`
  returns an outside scope unchanged. Gates: build, prism-app build, tests 44/44, clippy no new warnings.
- Final gate on the final tree (F), sweep under dense churn, 4 runs (raw `io\ab-sweepF.log`): 0 reader
  overflows, 0 shard-root walks (before: 2 of 4 runs, 1.07-1.16 M entries); largest walk 153-162 k
  entries (`cit`, from the queue collapse); read 4.75-5.02 GB (the mid-churn sweep itself), 101.5-125.8
  Gcycles; 0 differences. Tests 44/44; clippy 13 warnings, all old.
- NOT RUN: the F C C F check on the standard slice (review gate F2: round 2 showed 22.4/25.8 Gcycles
  against 18.6/20.4, n=2, unexplained; A alone ranged 20.0-28.3). The owner asked to release now. Next
  session: run `abrun.py finalF 1000000 F C C F`; if F is above C's range, bisect memo / re-record /
  queued-event filter.

### Session G summary, final (2026-11-13)

Kept and released as 1.0.26: G-001 (row-bounded deferral, no incomplete-walk retry), G-002 (a walk covers
the records below it), review fixes (rejected-scope memo, re-record after a clear, queued-event filter,
top-most dirty scopes, outside-root guard), G-003 (no file system call on the reader thread),
`catalog-walks.log`. Reverted: name-index headroom. Open: F2 check above; first index during buffering
is not row-bounded (no code added); a record can be lost if the process ends between an outer clear and
an inner walk (low).

## Session 2026-11-14 (H): Win key to result, every state, indexing

Owner: "fix all the issues within Prism, test every state, every button, every app, indexing speed;
optimize; improve the time from the Windows key to when you chose or have it closed". Branch `oploop-h`
from release 1.0.26 (ac41e6cc) in `C:\Users\hi\Prism`.

Rules new in this session:
- GUI work runs only on the agent desktop (Windows Sandbox, `C:\Users\hi\.t3\scratch\agent-desktop`):
  the owner's desktop, cursor, focus and installed Prism are never touched. The old bench (`bench.py`,
  `functest.py`) opens the palette on the owner's desktop; in this session it runs inside the guest, where
  the guest's `%LOCALAPPDATA%\Prism\prism.exe` is the "owner" launcher and every real effect is discarded.
- Headless benches (`catalog_sweep`, `catalog_bench`, `churn_bench`) run on the host.
- Builds: toolchain 1.99.1 (`RUSTUP_TOOLCHAIN=1.99.1-x86_64-pc-windows-msvc`); the host `stable` toolchain
  lost `rustc.exe` on 2026-11-12. Script: `target/tmp/h-build.sh`.

Field data at the start (owner's 1.0.26, `%LOCALAPPDATA%\Prism\logs`):
- `ui-stall.log`: 4 Win-key opens on 2026-11-13, about 1 min after a start: 1537, 3207, 533, 257 ms. UI thread
  `Waiting/WrPageIn` in every sample (2-14 hard faults, 776-4,119 page faults); the start loads the name
  index (about 4.3 GB of reads, session E).
- `palette-focus.log`: foreground 2-9 ms after the open in normal use (one 47 ms with an Explorer request).
- `catalog-walks.log`: full sweep of C:\ 5,037,020 entries in 244.7 s; repair walks 0-67 k entries.
- `catalog.db` 5.9 GB (+16 MB WAL).

Issues found before the loop (to fix or to ask about):
- I1 On a clean Windows 11 24H2 (the sandbox) Win-key mode fails: "Explorer Start-command bridge
  installation failed", shown in TWO identical toasts. Release builds drop the real cause (`debug_trace`
  is a no-op without debug assertions).
- I2 Prism does not start on a Windows without the VC++ Redistributable: `prism.exe` imports
  `VCRUNTIME140.dll`, the NSIS installer ships only `prism.exe` (the WebView2 section is gone; no redist).
  Seen in the sandbox (clean 24H2): "The code execution cannot proceed because VCRUNTIME140.dll was not
  found". The owner's PC has the runtime from other software. Candidate fix: static CRT.

Fixes before the loop (kept, gates: `cargo check --workspace --all-targets` pass, `cargo test -p prism-core`
44/44 = floor): beedd8aa static C runtime for prism.exe and the hook DLL (I2, and I1 cause 1); d7772ca9
Win-key mode in Remote Desktop sessions (UIA process id 0 for the taskbar's XAML elements, I1 cause 2) and
`win-key.log`; 81ea4b73 an identical toast shows once. Proof: in the sandbox, a real Win key now opens the
palette (before: Start menu, error toast twice).
- I3 (owner decision): when Win-key mode fails, the fallback shortcut is the default, which is "Win" itself,
  so the user has no working shortcut.
- I4 (low): a permanent install error is retried every 250 ms for 2 minutes at startup (each attempt writes
  the hook DLL to %TEMP%).

Baseline H1 (`winkey.py open`, build h-fix = beedd8aa..81ea4b73, sandbox, 2 sessions x 20): Win key to first
painted frame 71.9 ms median (p95 73.8, n=38 warm; first open 78.4); window visible at 38.0 ms; settled =
first; close (second Win key to hidden) 35.5 ms (p95 48.5); foreground 40/40. App events in the window:
`palette_toggle` 0.04 ms, `palette_present` 6.1 ms. The sandbox renders with WARP (no vGPU), so the
visible-to-first-frame part (34 ms) is larger than on the owner's GPU.

### H-001 Toggle a plain Win tap as soon as no raw input is queued

- Journey: H1.
- Profile: key to visible 38 ms; of it, `WIN_TOGGLE_RELEASE_GRACE` (win_key.rs:68) waits 30 ms after every
  Win-up before the toggle is queued; toggle + present are 6 ms.
- Hypothesis: the grace exists for a chord key-up that is queued after Win-up while `GetAsyncKeyState`
  already shows the key up (a key still down is caught by `blocked_keys`). Such a key-up is already in the
  thread's raw-input queue when the toggle is due. Toggling when `GetQueueStatus(QS_RAWINPUT)` shows no
  queued raw input, 3 ms after Win-up, keeps the chord rule and should save about 25-27 ms of H1.
- Test: `winchord.py` (end to end, guest): tap, Win+E, Win released 0/5/15/40 ms before E, Ctrl+Win, a key
  typed 5 ms after a tap: same outcome (palette toggled or not, Explorer opened or not) on A and B.
- Change: `WIN_TOGGLE_QUIET_MIN` 3 ms; `take_if_ready(now, input_queued)` fires at the quiet time when
  `GetQueueStatus(QS_RAWINPUT)` is empty; a key-down after Win-up clears the quiet time (full grace as
  before); the pump wait rounds up to whole ms.
- Test: `winchord.py`, 8 cases x 3 reps, A and B: ALL SAME (tap: palette; Win+E and Win released 0/5/15/40 ms
  before E: Explorer, no palette; Ctrl+Win: nothing; a key 5 ms after a tap: palette).
- Result (raw `results/raw/20261114-155251-winkey-open`, interleaved, 2 x 20 a build): H1 first frame
  71.5 -> 53.5 ms median (p95 73.8 -> 56.8, n=38, rank-sum p 3e-12); close 35.6 -> 20.6 ms (p 6e-14);
  foreground 38/38 both. Less than the 27 ms estimate: frames land on the display cycle (~16.7 ms).
- Gates: check pass, prism-core tests 44/44.
- Decision: KEEP.

### H-002 Wake the Win-key pump with a high-resolution timer

- Journey: H1 (and H2c close).
- Profile (h001, 11 warm opens, app perf events against the key's wall time,
  `results/raw/20261114-155808-winkey-open`): key to `palette_toggle` end 15.9 ms median, bimodal (5-7 or
  15-20 ms); to `palette_present` end 26.9; visible 22.0; first frame 53.8.
- Hypothesis: the pump waits for the 3 ms quiet time with `MsgWaitForMultipleObjectsEx(timeout)`; a
  timeout ends on the system clock tick (15.6 ms by default), so the toggle waits up to one tick. A
  high-resolution waitable timer in the same wait should make key-to-toggle about 4 ms and save about
  10 ms of the H1 median.
- Change: `CreateWaitableTimerExW(CREATE_WAITABLE_TIMER_HIGH_RESOLUTION)` armed for pump waits under 1 s
  and passed to `MsgWaitForMultipleObjectsEx`; the timeout stays as a backstop.
- Test: `winchord.py` 8 cases x 3: ALL SAME.
- Result (`results/raw/20261114-160351-winkey-open`, 2 x 20 a build): H1 warm 53.2 -> 37.9 ms (p95 54.8 -> 39.3,
  n=38); close 20.9 -> 6.5 ms (p95 22.9 -> 8.1). First open after a start (`20261114-160805`, 6 starts a
  build): 71.0 (58-77) -> 73.7 (62-77), no change. A was bimodal (25 or 53 ms, by where the 15.6 ms tick
  fell); B is steady at 38 ms.
- Gates: check pass, prism-core tests 44/44.
- Decision: KEEP.

### H-003 Gone-entry check with one system call (first index)

- Journey: H3, first index of `C:\Program Files` (90,767 entries) into an empty catalog,
  `catalog_sweep <db> "C:\Program Files" --fresh`, warm file cache: 6006 / 6274 ms wall (first, cold run
  10,199), kernel 4891 / 5250 ms, user 719 / 656 ms; read 187.3 MiB, write 180.6 MiB; catalog 72 MB.
- Profile: kernel time is 83% of the wall. `flush_file_batch` (scanner.rs:416) calls
  `std::fs::symlink_metadata` for every batched entry (F-005, "a walk writes no row for a gone entry";
  cheap on an idle sweep, but a first index batches every entry): open, query, close a handle, about
  50 us of kernel time each.
- Hypothesis: `GetFileAttributesW` answers the same question (not found, or there; no link is followed)
  with one system call and no handle. It should cut the first index from about 6 s to about 2 s.
- Test: `catalog_sweep --fresh --verify` (catalog rows against a fresh walk of the disk): 0 differences.
- Result: A/B 3 a side (A 5938/6138/6333 ms, B 5835/6097/6124 ms; kernel 5.0-5.3 s on both): no gain.
  `GetFileAttributesW` still opens the file inside the kernel (`NtQueryAttributesFile`).
- Decision: REVERT. The pre-existing `--verify` result on A and B: 2 differences (two Java junctions,
  `javapath` and `jdk-21`, reparse folders that the verify walk lists as files); not in this loop.

Profile of H3 with `oploop/bench/sampler.py` (new: suspends each thread about every 1 ms, reads the
instruction pointer, names it with dbghelp; a thread in a system call shows the ntdll stub; no admin):
scan thread `NtCreateFile` 57%, `NtClose` 11%, `NtWriteFile` + `NtFlushBuffersFile` 9%,
`NtQueryDirectoryFile` (the listing) 3%. A bare `os.scandir` walk of the same tree: 0.6 s. Upper bound
without the gone-entry check: 1984 / 2396 ms (A 6242 / 6241). Eliminated: SQLite mmap (6298-6373 vs
6286-6606 ms), the scan efficiency guard (6055-6526 vs 6371-6433 ms).

### H-004 Gone-entry check only after the watcher received a removal

- Journey: H3 (and every repair walk of new folders: the owner's `catalog-walks.log` has 36,313 entries
  in 12,975 ms, 67,746 in 5,757 ms).
- Hypothesis: the per-entry `symlink_metadata` in `flush_file_batch` (scanner.rs:414) costs about 4 s of the
  6.2 s first index. It guards one race: the watcher applies a removal before the walk writes the entry
  (F-005). That needs a removal the watcher received after the folder was listed. A counter of received
  removals (removed, rename old name, overflow) lets a batch skip the check when it did not change; when
  it changes during the batch's write, the batch is checked after the write and gone rows are removed.
  Expected: first index about 2.4 s.
- Gates: `catalog_sweep --verify` (same as A); `churn_bench` replays (`rec-hi-180s`, and `rec-bc-hi-60s`
  with `--sweep-at 10`): 0 catalog differences.
- Result (3 a side, interleaved): first index 5806-6629 -> 1733-1844 ms (-70%), kernel 5047-5094 ->
  953-1297 ms; `--verify` 2 differences, as A.

H4 every state (agent desktop): `functest.py run`, 30 tests on build h002: 22 pass at first. Triage:
- harness: footer clicks assumed a 560 px window (the guest default is 640): `refresh_apps`,
  `check_for_updates` failed; fixed (`footer()` from the right edge), now pass.
- environment, not Prism: `file_search_open` (no Notepad in the sandbox), `autostart_entry` (Prism copied,
  not installed), `taskbar_density` (a fresh profile has no TaskbarSi values to return to),
  `quick_access_folder` (expects Home missing, the owner's state).
- Settings "Display settings" opens Settings Home in the sandbox; `start ms-settings:display` does the same
  without Prism (Remote Desktop session), so not a Prism defect.
- I6: "Couldn't open item" (palette.rs:922) drops the error; the result also covers the palette hide after
  the launch, so a failed hide reads as a failed open. Seen once in the functest run, not reproduced by hand.
Screen tour (`agent-desktop/host/batch.ts`): 18 states in `C:\Users\hi\.t3\scratch\prism-shots\states`.
H5 new file to catalog: owner's 1.0.26 (directory backend) 11.0 s with the palette hidden, by design
(`HIDDEN_FLUSH_AGE` 10 s; an open flushes within one 750 ms tick); the sandbox's MFT backend 3-5 s.
- Gates: check pass; prism-core tests 44/44; `churn_bench` (driver `prism-scratch/io/run_h004.sh`, ballast
  100 k): `rec-hi-180s` 0 differences; `rec-bc-hi-60s --sweep-at 10` twice: 0 differences (exit 0 all).
- Decision: KEEP.

### Session H summary (2026-11-14)

| Journey | Before | Now | Change | n, noise |
|---|---|---|---|---|
| Clean Windows (no VC++ runtime): Prism starts | no ("VCRUNTIME140.dll was not found") | yes | fixed | sandbox |
| Clean Windows / Remote Desktop: Win-key mode | fails (2 toasts) | works | fixed | sandbox, real Win key |
| H1 Win key to first frame, warm (sandbox) | 71.5 ms (p95 73.8) | 37.9 ms (p95 39.3) | -47% | 38 a build, p 3e-12 |
| H2c Win key to closed | 35.6 ms (p95 49.1) | 6.5 ms (p95 8.1) | -82% | 38 a build |
| H1 first open after a start | 71.0 ms (58-77) | 73.7 ms (62-77) | none | 6 a build |
| H3 first index, 90,767 entries | 6.2 s (5.8-6.6), kernel 5.1 s | 1.8 s (1.73-1.84), kernel 1.1 s | -70% | 3 a side |
| H4 functest (agent desktop) | 22/30 | 26/30 (4 environment) | harness fixed | 1 run |

Kept: beedd8aa, d7772ca9, 81ea4b73 (fixes), b30dd2ab (H-001), 0cb56711 (H-002), 841eca6e (H-004); bench
0107d70e, 2ce58c44. Reverted: H-003. Floor before and after: `cargo check --workspace --all-targets` pass,
`cargo test -p prism-core` 44/44; judge not run (it does not build at HEAD since 89d02ea3, session G).
Final build (`target/oploop-h-builds/final`): `winchord.py` 8 cases ALL SAME.

Open for the owner: I3 (the fallback shortcut after a Win-mode failure is Win itself); I5 (the rare
"palette does not show typing" freeze behind the 1.0.24 revert of the hidden warm frame); I6 (show the real
error of "Couldn't open item"); P1 slim catalog rows (offline estimate on 90,767 rows: files + indexes
602 -> 122 bytes a row, -80%; the owner's catalog.db is 5.9 GB; a format change with a migration).

Next hypotheses: (1) the field Win-key stalls (1.5-3.2 s, `WrPageIn`, 2-14 hard faults, little own I/O, right
after an update) are first-touch page-ins of new code: prefetch the image at startup with low I/O priority
(harness: cold file cache plus a busy disk); (2) `ShowWindow` is 6.5 ms of `palette_present` and raise 1.4 ms
in the sandbox: measure on a GPU desktop before any change; (3) the MFT backend reads the journal every
5 s (3-5 s new-file latency in the sandbox): wait on the journal instead of a timer.

After the session (owner: I3 "only win key" (no change), P1 "you decide" (later session: a format change
with a migration needs its own tests), I6 "yes"): "Couldn't open item" shows `<title>: <error>`; a failed
hide after a launch is not a failed open (RULEBOOK deviation 2026-11-14). Release candidate checks on the
agent desktop: functest launch set 8/9 pass; `prism_pin_unpin` passes after `window_width` (its row pin
click assumes a 560 px window, as the footer did). Gates: check pass, prism-core tests 44/44.


## Session 2026-11-17 (I): background memory

Owner: "mem usage is around 250 MB when in background, lets try to improve even more" (1.0.30). Branch: `main`
(work stays uncommitted until a win is kept). No sandbox (Windows Sandbox missing), so no app runs: the file
store is measured offline from a copy of the owner's `file-index.bin`.

Profile (read-only, the owner's running 1.0.30, `prism-scratch/mem/memws.py` = resident pages per allocation):
private committed 336 MiB, private resident about 200 MiB; the file store about 147 MiB of it (2,640,475
entries, 337,801 dead = 12.8%, 937,079 lowercase names, 942,136 display names of which 156,286 differ in case,
`by_record` 6.39 M slots for 2.35 M records). UI layer alone (session E, parity mode): working set about 66 MiB.

Harness: `crates/prism-core/examples/index_mem_bench.rs <snapshot> <results.txt> [reps]` loads the snapshot
(no walk, no journal, no disk check), prints store buffers, process private and working set, and the median
candidate time of 40 queries; writes the ranked candidates for an A/B diff. `INDEX_BENCH_COMPACT=1` compacts
first.

Baseline (3 runs): store 146.3 MiB, private +146.6 MiB, load 210-224 ms, 40 queries 57.4-58.1 ms (noise ~1%).
With one compaction: dropped 337,801 in 439 ms, store 135.0 MiB (-11.3), queries 50.0 ms.

Rejected before the loop: a paged `by_record` saves 3-5 MiB (pages of 256 records: 20,183 of 24,975 in use).

### I-001 Compact at a lower tombstone share

- Hypothesis: dead entries stay until 25% (`COMPACT_SHARE` 4). They cost about 33 bytes each and slow every
  scan. Compacting at 12.5% (share 8) should keep about 5-6 MiB less on average and keep queries faster.
- Change: `COMPACT_SHARE` 4 -> 8 (98a4893a).
- Measure: the bench has no churn, so no steady-state number. Evidence: one compaction of the owner's
  snapshot (12.8% dead) frees 11.3 MiB and takes the 40 queries from 57.6 to 50.0 ms; at share 8 that
  snapshot compacts at the next journal change (at share 4 it waits until 25%).
- Gates: build clean, prism-core 107/107, judge 269/269. Decision: KEEP.

### I-002 Places on demand

- Hypothesis: `places` (u32 per entry, 10.1 MiB) is only a tie break in `compare` and an input for a new
  child. Computing depth and path length from the parent chain when a tie needs it should save 10.1 MiB with
  no measurable query cost (ties are rare; chains are about 10 deep).
- Change (0a896ad4): `Segment::places_of` walks the chain (`MAX_DEPTH` guard); `compare` reads places only
  for hits that tie on score and name, cached once per `Hit`. Snapshot version 3 has no places section;
  version 2 still loads.
- Result (interleaved, base `main` vs B, 10 pairs, memory exact every run): store 146.3 -> 136.2 MiB (-10.1),
  private 147.1 -> 137.0 MiB. Ranked candidates of all 40 queries byte-identical. Query sum (14 pairs, a busy
  host: a qemu VM at ~49% CPU, so best runs): min 57.5 -> 60.0 ms, q1 59.5 -> 60.9 ms (+2.5 ms over 40
  queries, about 0.06 ms a search).
- Gates: build clean, prism-core 110/110, judge 269/269.
- Decision: KEEP (10.1 MiB for an unnoticeable 0.06 ms a search).

### I-003 Display names only for case variants

- Hypothesis: `Displays` keeps ends, lower and a hash slot for all 942,136 names, but only 156,286 differ from
  their lowercase form. An entry that points to its lowercase name, with case variants in a small table,
  should save about 12 MiB (snapshot format version 3; an old snapshot is rebuilt).
- Change (328b9208): `Segment::display` holds the lowercase name number, or `VARIANT_TAG` (bit 31) | a case
  variant number; `Variants` keeps only names that differ from lowercase. Snapshot version 4; versions 2 and 3
  load through `Variants::from_legacy` (no rebuild).
- Result (interleaved, I-002 vs I-003, 10 pairs, host load 11%): store 136.2 -> 123.2 MiB (-13.0), private
  137.0 -> 124.0 MiB, load of the v2 copy 213 -> 194 ms (median), query sum min 60.5 -> 60.0, median 64.3 ->
  64.4 ms (no change). Ranked candidates byte-identical to I-002 and to the base.
- Gates: build clean, prism-core 117/117, judge 269/269. Decision: KEEP.

### Session I summary (offline, owner's snapshot copy)

| Step | Store MiB | Private MiB after load | 40 queries (best) |
|---|---|---|---|
| base (1.0.30) | 146.3 | 147.1 | 57.5 ms |
| I-002 | 136.2 | 137.0 | 60.0 ms |
| I-003 | 123.2 | 124.0 | 60.0 ms |
| + one compaction (I-001 makes it happen at 12.5%) | about 112 (base: 135.0 after compaction) | | about 50 ms |

Next hypotheses: (1) UI layer at rest (~66 MiB WS): release GPU/atlas memory while the palette is hidden
(needs the app: sandbox); (2) the 18 MiB and 16 MiB private blocks outside the store (unknown owner: needs a
heap trace on a running build); (3) `names.text` grows by doubling (67 MiB committed for 35 MiB of names in
the live app): grow by a share as the entry arrays do (commit only, not working set).

## Session 2026-12-24 (J): lighter in the background

Owner: "make it even lighter". Base: `970329da` (release 1.1.0). Branch `t3/prism-footprint-exe-size-memory-idle`.
The machine ran at 80-100% CPU (other builds), so counts, bytes and memory are the evidence; times are weak.
The real app did not run. The live 1.1.0 was only read (counters, thread times, memory regions).

### Field profile of the live 1.1.0 (5 days up, read-only)

- CPU 1,800 s: vsync thread 634 s, rayon and other unnamed Prism threads 504 s, index thread 224 s, GPU driver
  97 s, main 37 s. 161 threads: 103 GPU driver, 39 unnamed Prism (32 rayon), 4 tokio.
- Private memory has two states: about 220 MiB with the index base on the mapped snapshot, about 319 MiB with
  the base on the heap after a compaction. Samples each 10 s for 51 minutes: 62% of the time in the high state,
  median 318.5 MiB, peak 489 MiB (a compaction holds the old and the new base).
- Two causes. A compaction ran in each 10 minute save period (it merged an overlay, only 697 of 2.48 M
  entries were dead), and one of five saves in that time did not swap to the new file (generations 741 and 742 both on disk).
- 81 GB written in 5 days: a snapshot of 100 MB each 10 minutes.
- With the base mapped, the resident private memory is about 32 MiB, and no single block of it is large.
  This answers the 18 and 16 MiB blocks of session I: they were arrays of the base.

### Kept

| Step | Commit | Before | After |
|---|---|---|---|
| J-001 a save replays the changes that arrive during it, then swaps | 60062ec6 | private 100.6 MiB after a save under churn, 0 of 12 saves swap | 3.2 MiB, 12 of 12 swap, no change lost |
| J-002 a save merges the overlay, not a compaction; a save for few changes waits 60 min | b9780d55 | store heap after 16,000 changes 97.6 MiB, 1,332 ms to apply | 1.0 MiB, 19 ms |
| J-003 rayon pool of 8 threads | 53ff0128 | 32 threads | 8 threads, same search time and results |
| J-004 no vsync wakeups while hidden (patch 41, which is patch 33 again) | 624a6b36 | hidden 6.93 ms/s, 282 switches/s | 2.78 ms/s, 112 switches/s (busy machine) |
| J-005 one D3D device, lazy path textures (patch 42) | a1ed7177 | private 128.5 MiB open, 78.5 hidden | 70.6 open, 70.7 hidden |
| J-006 own thread pool in place of tokio | 2709ad6b | exe 12,296,192 bytes | 11,618,816 bytes |
| J-007 an idle volume thread wakes once a second | a8f94bc8 | 4 wakeups/s | 1 wakeup/s (by construction) |
| J-008 no async-io reactor on Windows (patch 43) | aad6d521 | exe 11,618,816 bytes | 11,564,544 bytes |

Why J-004 is not a repeat of a rejected idea: patch 33 was measured and kept in session E (E-001), and came out in
1.0.24 only to find the palette freeze. The freeze came back on 1.0.24, and its cause was a full reload of the
SQLite name index, which catalog v2 removed.

Harness: `index_mem_bench --churn-saves` (J-001) and `--delta` (J-002), both on a copy of the owner's snapshot.
`uimem.py` read a folder that left the repo; it works again (e7eae4a2).

### All steps together (`970329da` against `aad6d521`, parity mode, interleaved)

| Metric | Before | After | n a side |
|---|---|---|---|
| prism.exe | 12,277,760 bytes | 11,564,544 bytes (-5.8%) | 1 |
| Private memory, palette open | 127.1 MiB (126.8-128.0) | 70.5 MiB (70.1-70.8) | 3 |
| Private memory, hidden | 77.9 MiB (77.0-80.8) | 70.7 MiB (70.4-71.0) | 3 |
| Working set, hidden | 63.3 MiB (63.0-63.5) | 62.6 MiB (62.1-71.2) | 3 |
| Threads, hidden (parity has no index and no backend pool) | 115 | 114 | 3 |
| CPU, hidden | 3.81 ms/s (3.66-3.96) | 0.56 ms/s (0.45-0.66) | 2 |
| Context switches, hidden | 222 /s (221-223) | 71 /s (70-72) | 2 |
| Process start to visible window | 1,097 ms (922-1,358) | 792 ms (781-1,149) | 3 |

First frame of the first open 22.1 -> 14.3 ms, of a reopen after 1.5 s hidden 6.7 -> 3.3 ms (medians, n=9 a side,
builds with the frame output restored). Frame counts are equal. All 25 parity journeys run; two runs of the base
differ in more captures (12 of 36) than base and candidate (8 of 36): fades that a capture meets half way.
`gpu-loss-recovery` with its test hook recovers. Floor: 145 tests and clippy pass.

### Rejected

- `opt-level = "z"` for 22 cold crates (SVG, JSON, text): -48 KB (0.4%), and it slows the SVG icons of the first
  open.
- SSE4.1 as a build flag, to drop the scalar code of the typo matcher: the exe got 24 KB larger. The enum of
  backends keeps the code.
- `HeapCompact` and `HeapOptimizeResources` after an index build: 1.6 MiB private before, 1.5 after.

### Next hypotheses

(1) The typo matcher (`neo_frizbee`) is 1.5 MB of the exe, 792 KB of it scalar code for a CPU without SSE4.1.
Dropping it needs a vendored copy and an owner decision on the oldest CPU. (2) The Explorer hook DLL is 220 KB of
the exe, mostly the Rust standard library. (3) On a busy PC the index thread opens each changed file by its id
(224 s of CPU in 5 days): records of excluded folders could be dropped before the open. (4) A save holds the read
lock while it writes 100 MB, so a journal batch and the searches behind it wait 0.2-0.5 s: skip the timer save
while the palette is visible. (5) The scrollbar gutter of the results settles a frame late after a fast open and
type, sometimes not within 500 ms (2 of 48 cycles on the base).

Only the real app can prove: J-001 and J-002 on the live index (expected: about 220 MiB private all the time, no
319 MiB state, far fewer than 100 MB writes per 10 minutes on a quiet PC), 28 fewer threads (24 rayon, 4 tokio),
and the show path of the real shell with J-004.

## Session 2026-12-24 (K): a tenth of the memory, a new file search, a smaller index

Owner: "100 times faster ... 100 times lighter, less resources, faster search, smaller indexes". 100 times is not
possible everywhere; it was the direction. Base: `03fe92ad` (session J and the UI pass, on 1.1.0). Branch `ui-polish`.
Six agents on their own branches (A to F), an independent review of the storage layer, and a review of every branch
before its merge. The owner's rule for this session: off-screen `--parity` runs only. The real app did not run.

### All steps together (parity mode, interleaved, `score.py` and `uiidle.py`)

| Metric | 1.1.0 | 03fe92ad | Now (`0f6edfa5`; CPU rows `f97e255e`) | n a side |
|---|---|---|---|---|
| prism.exe | 12,277,760 bytes | 11,665,408 | 6,972,928 | exact |
| Private memory, hidden | 78.8 MiB | 71.0 | 7.4 | 3 |
| Working set, hidden | 63.3 MiB | 62.4 | 24.5 | 3 |
| Threads, hidden | 115 | 114 | 13 | 3 |
| GPU memory | 19.4 MiB | 19.4 | 0 | 3 |
| CPU, open and idle | 17.4 ms/s (13.9-20.6) | - | 0.41 (0.40-0.42) | 4 |
| CPU, hidden | 4.56 ms/s (4.39-4.90) | - | 0.00 | 4 |
| Context switches, hidden | 250 /s | - | 0 | 4 |
| Frame, typed key | - | 1.46 ms | 0.92 | 3 |
| Search cases, right row first (of 238) | 176 | 233 | 233 | exact |

The start times are not comparable: the parity runner waited a fixed 400 ms before the first open, and waits for the
settings now. With that wait taken off, agent D measured 214 -> 87 ms (n=8, median). Parity mode has no index, no
hooks and no Explorer bridge: the real app takes more memory than this.

### Kept

| Step | Branch | Before | After |
|---|---|---|---|
| K-A index format v7: packed arrays, one compressed name table, an append-only change log | `opt-a` | 41 bytes an entry; 102 MB written at each save | 14.9 bytes an entry; about 600 bytes for a small save |
| K-B file search: one thread, a letter and triple filter stored in the index, no `neo_frizbee`, no wait between keys | `opt-b` | typed key 1,615 us, 12.8 Mcycles (865,299 entries) | 112 us, 0.47 Mcycles |
| K-C generated folders are not indexed (built programs still are); journal reads on a change notification | `opt-c` | 2,471,961 entries | 899,219 |
| K-D the window is drawn on the CPU (patches 44 to 47), a frame only when something changed | `opt-d` | private 70 MiB, 113 threads, 299 switches/s while open | 7.5 MiB, 13 threads, 10 switches/s |
| K-E exe size: no `image`, no `usvg` at run time, a `no_std` Explorer hook, size options | `opt-e` | 11,665,408 bytes | 8,131,072 bytes |
| K-F Phase 1 keys, shared rows, saved tool and settings lists read in a child process, gated mouse hook | `opt-f` | Phase 1 key 224 us; 6 timers and hooks while hidden | 28 us; the update check |

Proof of equal results: 6,000 generated file queries and 5,000 typing errors against the old engine (the only
difference is the new tie rule: a program before its build by-products), 47,193 Phase 1 queries byte-identical,
171 captures within 4 of 255 levels of Direct3D, and the same backend calls in all 41 journeys.

### Found by the reviews, and fixed

- A full save lost the contents of a folder that came back while the save ran (new in K-A). The random test skipped
  the case on purpose; it covers it now, and the old condition fails it within 62 steps.
- A failed save wrote the whole index again every 15 s. A damaged volume with no journal was never repaired.
- `GetMessageW` returns posted messages before input: with frames as posted messages, an animation of slow frames kept
  keys waiting for up to 3 s, and the app could not quit (patch 47).
- `ArcCow` derived `PartialEq` and `Hash`, so a constant and an equal text made at run time were different
  `SharedString`s (patch 68; rule `derived-identity`).
- The Explorer hook leaked one bitmap at each refresh of the Start icon (rule `static-image-copy`).
- Hebrew and Arabic names were drawn mirrored, with the caret, clicks and selection to match (patch 48; rule
  `text-range-as-one-box`; compared with DirectWrite in `crates/prism-ui/tests/bidi_text.rs`). Thai tone marks were
  drawn into the vowel below them.
- A long path in a toast ran out of its box (journey `toast-long-path`).

### Rejected

- WARP in place of the graphics driver: `Present` returns before its workers finish. With them counted, a frame takes
  14 to 16 ms.
- Search results kept between keys, letter-pair blocks, a larger filter: no gain, too weak, a tenth for 1.6 MB.
- `panic = "abort"`: about 2.3 MB less, but a panic of a background task would close Prism.
- `opt-level = 3` for GPUI: a tenth faster for 560 KB.

### Only the real app can prove

Memory after an hour with the live index. The first start on the owner's index (v6 to v7, new exclusions). The Win key,
Start clicks and Start icon with the new hook. The mouse hook that comes and goes at the taskbar. The reader process
under an antivirus. How the layered window looks on a desktop (no DWM shadow), a remote session, a real lock, a
monitor unplugged. Typing with an IME during slow frames. A clean Windows 10 start (static C runtime).
