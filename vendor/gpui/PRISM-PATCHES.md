# Patches on gpui 0.2.2 (crates.io) for prism-gpui

1. `src/style.rs`, `TextStyle::line_height_in_pixels`: no `.round()`. Chromium keeps
   fractional line heights; the rounding moved stacked text by 1 px per block
   (measured with migration/parity, settings sheet).
2. `src/text_system/line.rs`, `paint_line`: the baseline follows Blink. The font
   ascent and descent round to whole device pixels, and the half-leading floors
   to a whole device pixel (`InlineBoxState::CalculateLeadingSpace`). Measured in
   Chromium: a 13 px line with line-height 18.85 has its baseline at line top +
   14.000, not + 14.92. Settings captures went from 9.53-9.69 to 9.67-9.80 with a
   1/64 px floor; the whole-pixel floor is patch 24.
3. `src/tab_stop.rs` `TabStopMap::is_at_end` and `src/window.rs` `Window::focus_at_tab_end`:
   tell whether Tab would wrap. Chromium moves focus to the document body before
   it wraps, and the port does the same.
4. `src/window.rs` `Window::dispatch_key_up`: the parity runner releases keys
   (GPUI clicks a focused element on Enter or Space key-up).
5. `Frame::focused_bounds` (`src/window.rs`, set in `src/elements/div.rs`) and
   `Window::focused_bounds`: where the focused element painted. Scroll
   containers use it to scroll a newly focused element into view.
6. `src/window.rs`, the `on_request_frame` callback: next-frame callbacks that
   cannot run (the window update fails because a native call re-entered the
   window procedure during an app update) stay queued for the next frame.
   Before, they were dropped, and the second palette open stayed invisible in
   the `Preparing` phase (found in the real app, 2026-10-10).
7. `src/window.rs`, `Window::paint_shadows`: a sharp ring shadow (no offset, no
   blur, spread > 0) paints as a border quad outside the element, with radii
   grown by the spread, as CSS does. Before, the shadow also filled the
   element, so the focus ring filled transparent buttons with the accent. Other
   sharp shadows keep a 0.3 px blur (the shader divides by the blur).
8. `src/scene.rs` `ElementScale`, `src/window.rs` `Window::with_element_scale`
   (all paint calls go through `Window::insert_primitive`, and `paint_layer`
   maps its bounds), `src/style.rs` `Style::scale` (applied in `Style::paint`
   around the center of the bounds) and `src/styled.rs` `Styled::scale`: CSS
   `transform: scale()` for short effects (press feedback, enter and exit,
   `hover:scale-105`). Each primitive is mapped on the CPU when it goes into the
   scene: bounds, content mask, corner radii, border widths, shadow blur,
   underline thickness, path vertices, and the SVG transformation. The mapped
   clip is cut by the clip that was active where the scale started, as the
   ancestors of a CSS transform still clip it. Text, icons and images are
   drawn as scaled sprites (the atlas sampler is linear), so a glyph is not
   rasterized again for each frame of an animation and the glyphs move
   together without jitter; text is a little soft while the scale is not 1.0.
   The atlas has no gutter, so the HLSL sprite shaders clamp each sample to the
   sprite's tile, inset by half a texel (`to_tile_rect`); before, a scaled
   sprite sampled the next tile at its edges.
   Limits: layout, hitboxes and `focused_bounds` stay unscaled; deferred draws
   (`deferred`, `anchored`) paint outside the scale; a cached view
   (`AnyView::cached`) replays the scale of its last paint. A factor of 1.0
   gives the same scene as before.
9. `src/color.rs` `radial_gradient` (`BackgroundTag::RadialGradient = 3`) and
   `src/platform/windows/shaders.hlsl` `gradient_color` `case 3`: CSS
   `radial-gradient(<rx> <ry> at <cx> <cy>, <stop>, <stop>)` with an ellipse,
   center and radii as fractions of the bounds. The four values go in the
   `solid` field, which a gradient does not use, so the `repr(C)` layout does
   not change (`Background::opacity` does not touch `solid` for this tag). Two
   stops; t = length((p - center) / radii); the colors before the first stop
   and after the last stop are the stop colors; premultiplied interpolation in
   sRGB or Oklab, as in CSS (`mix_gradient_stops`, which the linear gradient
   `case 1` also uses: a stop with alpha 0 made a dark band; an unknown color
   space mixes as sRGB). The gradient is relative to the border box (CSS
   uses the padding box: 1 px off for a 1 px border). Only the DirectX shader
   has `case 3`; the Metal and WGSL shaders do not.
10. `src/elements/text.rs`, the text measure: a text box rounds its width up to
    a LayoutUnit (1/64 px), as Blink does, not to a whole pixel. Right-aligned
    and centered text moved left by up to 1 px (file paths in result rows).
    The wrap width also rounds up to 1/64 px: with taffy rounding off, a parent
    can give a width 1 ulp below the measured width, and the last word wrapped.
    Parity: search-files 9.55 -> 9.58, keyboard-deep 9.56 -> 9.61.
11. `src/taffy.rs` (rounding off) and `src/window.rs` `snap` / `snap_mask`:
    layout keeps fractional positions, and painting snaps boxes as Blink's
    `PixelSnappedIntRect` (each edge rounds to a device pixel, .5 up as
    `floor(v + 0.5)`, not away from zero): quads, the base
    box of shadows, SVG icons, images and clip masks. Text keeps its fractional
    x, so glyphs sit where Chromium puts them. Parity mean 9.71 -> 9.74
    (search-files +0.12, keyboard-deep +0.11). A probe without the snapping
    lost up to 0.11 in captures with many 1 px borders.
12. `src/scene.rs` `Shadow::element_bounds` / `element_radii`, `src/window.rs`
    `paint_shadows`, and the HLSL `shadow_fragment`: an outer box shadow is
    cut out under the element that casts it, as CSS paints it only outside the
    border box. Before, the shadow showed through translucent elements (row
    tiles at 90% alpha were 12-20 levels too dark). The two fields are appended
    to the end of the struct. The DirectX and WGSL (`fs_shadow`) shaders have
    the fields and the cut-out; before, the WGSL struct had a 72-byte stride
    against 104 in Rust, so each shadow after the first read wrong data. Metal
    reads the struct that cbindgen makes from `scene.rs` (`build.rs`), so its
    layout is correct, but `shadow_fragment` in `shaders.metal` has no cut-out.
14. (Reverted, then kept in patch 24.) A glyph row y rounded instead of floored: alone, the
    settings captures lost up to 0.16, because the baseline was still too low (patch 2).
15. `src/platform/windows/shaders.hlsl` `gradient_color` case 1: the CSS gradient
    line. It runs through the center in the angle's direction, and its length is
    |w sin a| + |h cos a|, so the corners take the end colors. GPUI measured the
    line over the box height (40 px for a 145deg 40 px tile, not 55.7 px), so the
    end colors came too early. 90deg and 180deg gradients do not change.
16. (Reverted.) Text gamma and contrast overrides for a sweep: 12 settings scored
    within 0.01 of each other.
17. `src/color.rs` `ColorSpace::OklabValues` and the HLSL `prepare_gradient_color`:
    the stops are Oklab values (L, a, b in the Hsla fields), not sRGB colors. CSS
    mixes `oklch()` stops before it clips to sRGB, so a stop outside sRGB (the azure
    tile end has linear red -0.016) stays exact. prism-ui `Gradient::oklch` uses it.
18. `src/platform/windows/shaders.hlsl` `srgb_to_linear` / `linear_to_srgb`: the
    CSS Color 4 transfer functions, sign-extended, with signed cube roots and a
    final clip in `oklab_to_srgb`. The two helpers were swapped (and approximated
    as 2.2), so every Oklab mix ran on gamma-encoded values. They are used only by
    the Oklab conversions.
19. `src/platform/windows/direct_write.rs` `create_glyph_run_analysis`,
    `raster_bounds` and `rasterize_monochrome`: glyph coverage as Skia makes it
    on Windows. DirectWrite gives ClearType 3x1 coverage, and the three values
    average into one alpha byte (Skia's `rgb_to_a8`), not grayscale 1x1. Parity:
    25 captures +0.01 to +0.03, none down. A recommended `ALIASED` mode (a gasp
    table or embedded bitmaps, as in SimSun) becomes `NATURAL_SYMMETRIC`, as
    `OUTLINE` does: an aliased analysis has no 3x1 texture, so the glyph had
    empty bounds. Skia uses aliased rendering only for BW masks.
13. `src/window.rs` `paint_glyph`: a glyph's x goes to the nearest quarter
    pixel, as Skia does; the floor put text 1/8 px left on average. Parity mean
    +0.005 (12 captures up, none down). (Listed here after 19: measured later.)
20. (Reverted.) Unhinted glyph outlines: text captures lost 0.01-0.03.
21. `src/platform/windows/direct_write.rs` `get_font_id_from_font_collection` and
    `wws_font_face`: when the font set has no match, the WWS family model
    (`FindFamilyName`, `GetFirstMatchingFont`) resolves the family, as Chromium
    does. The font set does not match a variable font's named-instance family
    ("Segoe UI Variable Text"), so GPUI drew all text with the "Segoe UI"
    fallback and logged "not found" at each start.
22. `src/elements/text.rs` `TextLayoutInner::truncate_width`: the measure cache
    keys on the truncation width too. A `nowrap` text has no wrap width, so the
    first measure (taffy's untruncated max-content pass) stayed cached and
    `text_ellipsis` never cut: long titles and paths ran into the next column
    with no "...". Now they end in "..." as in Chromium. Each measure truncates
    a copy of the runs, as a later wider pass shapes the full text.
23. `src/platform/windows/alpha_correction.hlsl` `skia_mask_preblend`, the HLSL
    `monochrome_sprite_fragment`, `src/window.rs` `paint_glyph` (`pad: 1`) and
    `src/platform/windows/direct_write.rs` `rasterize_monochrome`: text weight as
    Chromium draws it on Windows. Glyph coverage goes through Skia's mask gamma
    table (`SkTMaskGamma_build_correcting_lut`) for the text color's luminance
    (`SkComputeLuminance`, 3 bits), with sRGB gamma and contrast 1.0 (Chromium's
    Windows build values). The A8 mean truncates, as Skia's `RGBToA8`. Icons
    (`pad: 0`) keep linear coverage, as Chromium draws SVG paths with no mask
    gamma. This replaces the Windows Terminal correction for monochrome sprites
    (color glyphs keep it). Light text was 10% too thin and dark text 12% too
    heavy. Parity (8 text captures): mean 9.726 -> 9.735, none down. The values
    that are constant for a sprite (`skia_mask_preblend_values`: the table
    luminance and its linear values) come from `monochrome_sprite_vertex`.
24. `src/text_system/line.rs` `paint_line` (patch 2, corrected) and `src/window.rs`
    `paint_glyph`: the half-leading floors to a whole device pixel, as Blink does,
    and the glyph row rounds (`floor(y + 0.5)`), as Skia does when there are no y
    variants. Patch 2 floored the half-leading to 1/64 px, so most baselines were
    up to 0.95 px low; the floor of the glyph row (patch 14 reverted) hid part of
    that. Measured with a zero-size baseline probe in Chromium: the port's
    baselines now equal Chromium's. Parity mean 9.767 -> 9.835, 32 of 33
    captures up (settings-scroll-1 +0.21), zoom-120 -0.01. This also closes the
    "weight 500/600 sits 1 px low" item (I-012): it was the baseline, not the font.
25. `src/style.rs` `TextStyle::line_height_in_pixels` and `src/elements/text.rs` (the text
    measure uses it, not its own conversion): the line height floors to 1/64 px, as Blink
    stores it in a LayoutUnit (13 px x 1.45 = 18.85 becomes 18.84375). The 0.006 px per line
    added up down the settings sheet and moved a line by 1 px at some scroll positions.
    Parity: settings-scroll-3 +0.08, none down.
26. `src/elements/div.rs` `Interactivity::clamp_scroll_position`: the maximum scroll offset is
    in whole device pixels, the pixel-snapped contents size minus the pixel-snapped client size,
    as Blink computes it. With the fractional maximum, a list scrolled to its end stopped about
    0.1 px short of Chromium's, and lines near a pixel edge moved 1 px. Parity: settings-bottom
    +0.07, idle-bottom +0.04, none down.
27. `src/platform/windows/direct_write.rs` `apply_font_features`: `kern` is always in the feature
    list. Every text run gets an `IDWriteTypography` (an empty one when it has no features), and a
    typography object replaces DirectWrite's default features, so no text was kerned. Chromium kerns
    by default (HarfBuzz: "Ta" at 13 px is -1.46 px). A run can still turn it off with `kern` = 0.
    Parity mean 9.877 -> 9.902, 31 of 33 captures up (settings-scroll-1/2 +0.07), none down.
28. (Reverted.) `D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS`: UI threads 116 -> 49 and
    -10 MiB, but the warm first frame of an open went from 12 to 17 ms in the E2E run (p 0.007).
30. `src/style.rs` `Style::overflow_mask`: a single-line ellipsis element (`nowrap` with
    `text_overflow`, Tailwind's `truncate`) clips only horizontally; vertically it keeps one line
    height of room above and below (the parent's clip still applies). With a tight line height the
    glyphs reach past the box (13.5 px text at leading 1.25: a 16.875 px box under 18 px of ascent +
    descent), and since the glyph row rounds (patch 24) the clip cut the last pixel row of a "g" or
    "y" when a row's top fell at a fractional y of 0.5-0.625 (the owner saw "grilling" cut). CSS
    clips both axes, so Chromium can cut the same rows; this is a deliberate difference.
31. `src/timer.rs` `Timer` (it replaces `pub use smol::Timer`) and
    `src/platform/windows/dispatcher.rs` `precise_timer` (also used by `dispatch_after`):
    a timer waits on one thread with a high-resolution waitable timer
    (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`, Windows 10 1803 and later). `smol::Timer`
    waits in the async-io reactor, and the thread-pool timer behind `dispatch_after` waits on a
    thread-pool timer. On Windows both wake on the 15.6 ms system tick. Measured in the real app:
    the 35 ms file-search delay took 46.9-47.5 ms, and now takes 35.5 ms. The system timer
    resolution does not change (no `timeBeginPeriod`). Without that timer, `Timer` is a
    `smol::Timer` and `dispatch_after` uses the thread pool, as before.
32. `src/elements/div.rs`, `handle_tooltip_mouse_move`: while a tooltip shows, or for
    300 ms after it closes, the next tooltip opens with no 500 ms delay
    (`LAST_TOOLTIP_SEEN`). A row of icon buttons then reads like the Windows tooltip
    control, which also skips the delay for a neighbor.
33. (Reverted 2026-11-11, release 1.0.24: the owner sees a rare palette freeze since 1.0.20, and the
    render-path changes of 1.0.20-1.0.22 come out together to find it.)
    `src/platform/windows/vsync.rs` (`notify_window_shown`, `wait_for_window_shown`),
    `src/platform/windows/platform.rs` `begin_vsync_thread`, and `src/platform/windows/events.rs`
    (`WM_SHOWWINDOW`, `WM_WINDOWPOSCHANGED` with `SWP_SHOWWINDOW`): while no window is visible, the
    vsync thread waits for a show signal (1 s timeout as a safety net) and does not call `DwmFlush`
    and `RedrawWindow` on each vertical blank. A hidden window gets no `WM_PAINT`, so those wakeups
    did no work. After a show the thread keeps its pace for 1 s before it tests visibility again
    (`WM_SHOWWINDOW` arrives before the window is visible). Measured in parity mode
    (`oploop/bench/uiidle.py`): hidden CPU 4.46 -> 0.61 ms/s, context switches 262 -> 67 per second.
34. (Gone with Direct3D, patch 44.)
    `src/platform/windows/directx_renderer.rs` `handle_device_lost`, `src/platform/windows/platform.rs`
    `handle_gpu_device_lost` and the vsync loop, `src/platform/windows/direct_write.rs` `handle_gpu_lost`,
    `src/platform/windows/events.rs`: a GPU device-lost recovery (a driver reset; the owner's machine logged
    nvlddmkm event 153 three times in two weeks) that fails is tried again, and a failed attempt leaves the
    renderer whole. Before, the renderer released its GPU objects first and then made new ones. When an
    attempt failed, the retry released the same objects again (a double free: in parity mode the process
    ended with 0xC000041D), and with the composition gone, the retry made a window swap chain for a composed
    window. A failed device recreation was only logged: the windows still got the lost device, and nothing
    tried again. Now the renderer makes every new object first (only the window's composition target goes
    before its replacement) and reports the result. The vsync thread tries again at each wakeup until the
    devices, the text system and every window recovered. It also no longer holds the window-list lock while
    it waits in `SendMessageW` for the main thread. Without composition (`GPUI_DISABLE_DIRECT_COMPOSITION`,
    which Prism does not use), the new swap chain is made while the lost one exists; if DXGI refuses that,
    each attempt fails. Test hook, debug builds only: `PRISM_TEST_GPU_LOSS=<ms>,<failures>`
    (`directx_devices.rs` `test_gpu_loss`), driven by the verify-prism journey `gpu-loss-recovery`.
35. `src/app.rs` `release_dropped_entities` and `src/platform/windows/directx_atlas.rs` `DirectXAtlas::remove`
    (plus warning fixes in `src/taffy.rs` and `src/platform/windows/directx_devices.rs`): remove dropped
    entities from `window_invalidators_by_entity` so transient keyed entities do not leak permanently, and
    call `texture.allocator.deallocate(tile.tile_id.into())` when removing an atlas tile so freed tiles are
    reclaimed instead of leaking 4 MB VRAM textures.
36. `Cargo.toml` `[dependencies.image]`: restrict codecs to `bmp`, `gif`, `ico`, `jpeg`, `png`, `webp`
    (`default-features = false`), dropping unused `rav1e` AV1 video encoder, `exr`, `tiff`, `qoi`, `hdr`,
    `pnm`, `dds`, `tga`, `ff`, and `rayon`.
37. `Cargo.toml` `[dependencies.resvg]` and `src/svg_renderer.rs`: disable `text`, `system-fonts`, and
    `memmap-fonts` features and use `usvg::Options::default()` directly (Prism's bundled SVGs contain no
    `<text>` elements, dropping `fontdb`, `rustybuzz`, `ttf-parser`, `unicode-bidi`, and avoiding
    `C:\Windows\Fonts` scans).
38. `Cargo.toml`, `src/gpui.rs`, `src/app.rs`, `src/app/test_context.rs`, `src/elements/img.rs`: make
    `gpui_http_client` optional behind the `http-client` feature (off by default). Prism never fetches
    remote image URLs through GPUI, dropping `zed-reqwest`, `hyper`, `h2`, `quinn`, `tokio-rustls`, and
    their transitive stack.
39. `Cargo.toml` and `src/util.rs`: replace the external `gpui_util` dependency with an in-crate
    implementation of the ten small helpers GPUI actually uses (`ResultExt`, `TryFutureExt`, `debug_panic!`,
    `maybe!`, `post_inc`, `measure`, `defer`/`Deferred`, `ArcCow`, `SanitizedPath`, `new_std_command`),
    dropping `regex`, `globset`, `rust-embed`, `async_zip`, `async-compression`, `sha2`, `tempfile`,
    `serde_json_lenient`, and their transitive crates. `measure` prints when `ZED_MEASUREMENTS=1`, like the
    original: the frame bench (`oploop/bench/uiframes.py`) reads these lines.
40. `src/platform/windows/window.rs` (`WindowsDragDropHandler::DragEnter`) and
    `src/platform/windows/clipboard.rs` (`read_files_from_clipboard`): pass `HDROP(idata.u.hGlobal.0)`
    directly to `with_file_names` instead of dereferencing `idata.u.hGlobal.0 as *mut HDROP` (which read
    `DROPFILES.pFiles` = `0x14` as an `HDROP` handle and caused `0xc0000005` in
    `windows.storage.dll!DragQueryFileAorW` during outgoing `DoDragDrop`), check `TYMED_HGLOBAL`, and
    guard `ReleaseStgMedium` with a drop guard so early returns never leak the medium.
41. (Patch 46 replaced it. Patch 33 again.)
    `src/platform/windows/vsync.rs` (`notify_window_shown`, `wait_for_window_shown`),
    `src/platform/windows/platform.rs` `begin_vsync_thread`, and `src/platform/windows/events.rs`
    (`WM_SHOWWINDOW`, `WM_WINDOWPOSCHANGED` with `SWP_SHOWWINDOW`): while no window is visible, the vsync
    thread waits for a show signal (at most 1 s, then it checks for a lost device) and does not call
    `DwmFlush` and `RedrawWindow` on each vertical blank. Patch 33 came out in 1.0.24 to find a palette
    freeze. The freeze came back on 1.0.24 without it, and its cause was a full reload of the old file
    index, so the patch was not at fault.
42. (Gone with Direct3D, patch 44.)
    `src/platform/windows/directx_renderer.rs` (`PathIntermediate`) and
    `src/platform/windows/directx_devices.rs` (`get_adapter_and_device`): the two window-sized textures
    for path drawing (one with 4x MSAA: 20 bytes a pixel together) are made by the first path that a
    window draws, not with the window. Prism draws no paths. And the device that proves that an adapter
    supports Direct3D 11 is the one that GPUI uses; before, it was dropped and made again.
43. `src/timer.rs` `Timer`: on a Windows without the high-resolution waitable timer of patch 31, a thread
    sleeps for each timer. Before, that case was a `smol::Timer`, which linked the async-io reactor into
    every build for a Windows older than 10 1803.
44. `src/platform/windows/software_renderer.rs`, `software_raster.rs` and `software_atlas.rs`, in place of
    `directx_renderer.rs`, `directx_devices.rs`, `directx_atlas.rs`, `shaders.hlsl`, `alpha_correction.hlsl`,
    `color_text_raster.hlsl` and the shader build in `build.rs` (no `fxc.exe` is needed now): the window is drawn
    on the CPU, and Windows gets the pixels with `UpdateLayeredWindowIndirect`. No Direct3D device, no graphics
    driver and none of their threads are in the process, and there is no device to lose. Patches 28, 34 and 42
    have no subject any more, and patches 8, 9, 12, 15, 17, 18 and 23 live on in `software_raster.rs`: it has the
    formulas of the pixel shaders, and their blend state (alpha adds up).
    Damage: the window is a grid of 32 px tiles. The hash of a tile covers every primitive that touches it, in
    paint order; a frame draws the tiles whose hash changed, and shows the rectangle around them. A frame that
    changes nothing costs 0.02 ms. While the window is hidden, its bitmap is given back; Windows keeps what the
    window shows, so the first frame of the next open also draws only what changed.
    Cost: nothing under the topmost opaque item of a tile is painted, only the pixels at an edge or a corner take
    the full formula, and frames of more than 120,000 pixels are split over up to 4 threads of the Windows pool.
    Pixels: 85 captures against the Direct3D build on an RTX 4090: 73% of the pixels are equal, 26% differ by 1
    of 255 levels, 0.8% by 2, 0.02% by 3. That is the rounding of the NVIDIA blend unit: the Direct3D build on
    WARP (Microsoft's reference) differs from the same card as much, and from this renderer by 0 or 1 level in
    99.99% of the pixels.
    Windows rules: a layered window gets no `WM_PAINT` for `RedrawWindow`, so frames come as posted `WM_GPUI_FRAME`
    messages (patch 46). It gets one `WM_PAINT` when it is shown, and `DefWindowProcW` must not see it
    (`handle_paint_msg` in `events.rs`): `BeginPaint` turns the window into one that GDI paints, and it stays black.
    The window has no redirection for a frame: its client area must be the whole window (`remove_frame` in
    `prism-app`), and DWM draws no shadow around it.
    A display change repaints every tile (`handle_display_change_msg`). It no longer shows a hidden window when the
    window's monitor goes away.
    Checked in parity mode: the rounded corners over a bright pattern that DWM blends under the window (at most 2 levels
    from the Direct3D build); emoji, color fonts, CJK, Arabic, Hebrew, Devanagari and Thai at 100, 150 and 200%
    (at most 3 levels); a second, inactive desktop, which is the state behind a lock or UAC screen (same frames and
    pixels, no busy wait); display changes and scale changes on an open window. Not checked: a remote session.
    Clicks: Windows gives a click on a pixel of alpha 0 to the window below. The panel fills the window, so these are only
    the pixels outside its rounded corners (228 at 100%). The click then takes the foreground from the palette, which
    closes it, like any click outside.
    Limits: x86-64 only (SSE2), no paths (`Window::paint_path`; Prism draws none), `gpu_specs` is `None`.
    Why not WARP, the software renderer of Windows: with its worker threads counted, a frame takes 14-16 ms and
    each second refresh is lost at 143 Hz (`oploop/bench/uirender.py`).
45. `src/platform/windows/direct_write.rs` (`DirectWriteTextSystem::new`) and `src/platform/windows/window.rs`
    (`drop_target_helper`): two waits that every start paid. `GetSystemFontCollection` no longer checks for new
    fonts at the start (the check reads the whole font set, about 35 ms of CPU); a font that is not found still
    asks for the check, as before. The shell's drag-image helper (10 ms, it loads the shell's DLLs) is made when
    something is first dragged over the window.
46. `src/platform/windows/vsync.rs`, `src/window.rs` (`WindowInvalidator`, `on_next_frame`, the frame callback) and
    `src/platform/windows/platform.rs` (`draw_visible_windows`): a window draws when something asks for a frame, not
    at each vertical blank. The first frame after a pause is drawn at once; a frame within one refresh of the last
    one waits for the blank, so animations keep their pace and no refresh gets two frames. Before, each change waited
    for the next blank (half a refresh on average) and only then began to draw. The frame callback asks again when
    it could not draw (patch 6) or left callbacks for the next frame. While a window is visible, a frame check runs
    every 250 ms: a lost request can cost that much, never a frozen palette, and a frame that Windows did not take is
    shown again. While none is visible, nothing runs.
    `ZED_MEASUREMENTS=1` also prints `input to frame`: from an input to the end of the first frame after it.
    Parity mode, 143 Hz, 4 processors, medians: input to finished frame 5.5 -> 1.1 ms (typing), 8.2 -> 2.0 ms (wheel),
    6.8 -> 4.1 ms (menu); idle and visible 299 -> 10 context switches a second; idle and hidden 1 -> 0.
47. `src/platform/windows/platform.rs` (`run`, `dispatch_waiting`, `frame_of_another_loop`) and
    `src/platform/windows/vsync.rs`: a frame goes last, after all other messages that wait, as `WM_PAINT` did before
    patch 46. `GetMessageW` returns posted messages before the keyboard, the mouse, timers and `WM_QUIT`. When frames
    took longer than a refresh (4K at 200%, a busy CPU), the next `WM_GPUI_FRAME` was posted before the last one
    ended, so an animation kept every key and click waiting until it stopped, and the app could not quit. Now the
    message loop runs what waits before it draws, in its normal order, for at most 8 ms or the time of the last frame:
    messages that never stop cannot hold the frames back. A frame that comes to the loop of a dialog or of a drag must
    not take that loop's messages; it steps aside until the next vertical blank, for at most 100 ms.
    Measured with frames of about 35 ms (`PRISM_TEST_SLOW_FRAMES=20`, debug builds; a `WM_TIMER` stands in for the
    hardware input, which nothing can make for a window in the background): a key waited up to 3,108 ms, inside another
    loop forever; now 11 to 46 ms. The journey `key-during-slow-frames` keeps it that way.
    The refresh interval is read when it is needed (1 us), not once at the start: a dock or a power-saving panel
    changes it.
48. Hebrew and Arabic text. `src/platform/windows/direct_write.rs` (`DrawGlyphRun`) ignored the direction of a glyph
    run, so every such name was drawn mirrored. The origin of a right-to-left run is its right end. Each glyph goes to
    the left of the one before, by the width in the font (not the kerned one, which only moves the next glyph), and its
    offsets point left and up. Upstream drops the vertical offset of every script; here right-to-left text uses it
    (`src/text_system/line.rs`), the rest keeps its pixels. Thai tone marks above a vowel stay too low for that reason.
    A line with such a run has a table of its character clusters from left to right (`LineLayout::bidi_clusters`);
    for every other line it is empty, and all functions work as before. With the table:
    - `x_for_index`, `index_for_x` and `closest_index_for_x` give the places of the caret and of a click;
      `spans_for_range` gives the parts of a selection, `index_beside` the next place of the caret on the screen.
    - `truncate_bidi_line` measures the line. `LineWrapper` adds up the widths of single characters, but Arabic
      letters change their width when they join.
    - `break_bidi_lines` splits a long text before it is shaped, because each line has an order of its own.
    An index has one place, as `IDWriteTextLayout::HitTestTextPosition` gives it for the character that follows. Where
    the direction changes, the caret passes over the other place. The underline of an IME composition can have a wrong
    length in a line that also has right-to-left text.
    `crates/prism-ui/tests/bidi_text.rs` compares the pixels, the caret, clicks and selections with DirectWrite for 15
    names. `WindowTextSystem::new` is public for it.
60. (49 to 59 are free.) `src/svg_renderer.rs`, `src/elements/svg.rs`:
    icons draw with a rasterizer of 100 lines, not with `resvg`, `usvg` and `tiny-skia`. All icons of Prism are strokes
    with round caps and joins. The build script of prism-ui reads the SVG files with `usvg` and writes the geometry in a
    compact format (`SvgRenderer` describes it); the app has no SVG parser. The mask is the area coverage of each line,
    where `tiny-skia` takes 4 x 4 samples a pixel: the mean error against 16 x 16 samples is 0.24 levels of 255 (it was
    0.95). As shown, 96% of the pixels of all icons at 11 sizes differ by at most 10 levels.
61. `src/elements/img.rs`, `src/elements/image_cache.rs`, `src/assets.rs` `RenderImage`, `src/asset_cache.rs`,
    `src/platform.rs` `Image`, `src/platform/windows/clipboard.rs`: GPUI has no image codecs. `img()` takes a
    `RenderImage`, which the app makes from pixels (`prism_core::pixels`, the Windows Imaging Component). Image files by
    path or URL, animated images, image caches, and the copy of a clipboard image as PNG are gone. `AnyImageCache` is an
    empty type, because `window.rs` still has a stack of them.
62. `src/elements/div.rs`: `Div` is one pointer to its parts, and `Interactivity` has its base style inline (one
    allocation, as before). The builder API moves the element at each call, and `Div` had 600 bytes. The style closures
    (`hover`, `focus`, ...) get a boxed `StyleRefinement` for the same reason.
63. `src/arena.rs` `Arena::store`, `src/app/entity_map.rs` (`retain_entity`, `release_entity`, `try_retain_entity`),
    `src/app.rs` (`start_entity_update`, `start_weak_entity_update`), `src/elements/div.rs` (`add_child`,
    `add_listener`): these functions are `extern "C"`, so a panic in them ends the process and does not unwind to the
    caller. On Windows each call that can unwind while the caller holds a value costs about 100 bytes of cleanup code
    and tables, and a view makes hundreds of these calls. They panic only for a bug in GPUI (an entity in two updates,
    a reference count below 0) or when a list does not fit into memory. All other code unwinds as before.
64. `src/app.rs` `update_entity`, `update_weak_entity` (new in `AppContext`), `update_window_id`: the work before and
    after the caller's closure is in functions without type parameters. It was in the app once for each of 130 callers.
65. `src/element.rs` `Drawable`: the state of a drawn element that does not depend on its type is `DrawState`, with one
    copy of its code for all types. It stays in place: before, each phase moved it (about 1 KB) out and in again.
66. `Cargo.toml` `taffy`, `src/style.rs`, `src/styled.rs`, `src/geometry.rs`, `src/taffy.rs`: no CSS grid. Prism had four
    grids of equal columns; `gfx::columns` in prism-ui makes them from flex rows, with the same pixels.
67. `Cargo.toml` `log`: `release_max_level_off`. Prism installs no logger, so nothing ever printed these messages.
68. `src/util.rs` `ArcCow` (the text of a `SharedString`): equality, order and hash are those of the value, as in
    upstream's `gpui_util`. The vendored copy derived them, so a constant and an equal text made at run time were
    different, and `SharedString` broke the rules of `Borrow<str>`: a map lookup by `&str` found nothing.
