//! PRISM PATCH 44: draws a window on the CPU and shows it as a layered window
//! (`UpdateLayeredWindowIndirect`, per-pixel alpha). No Direct3D device, no
//! driver and none of their threads are in the process, and there is no device
//! to lose.
//!
//! The window is a grid of tiles. A tile's hash covers every primitive that
//! touches it, in paint order, so a frame draws and shows only the tiles whose
//! hash changed, and a frame that changes nothing costs only the hashes.

use std::{num::NonZeroUsize, sync::Arc, sync::Mutex};

use anyhow::{Context, Result};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT, SIZE},
    Graphics::Gdi::*,
    System::Threading::{
        CloseThreadpoolWork, CreateThreadpoolWork, PTP_CALLBACK_INSTANCE, PTP_WORK, SubmitThreadpoolWork,
        WaitForThreadpoolWorkCallbacks,
    },
    UI::WindowsAndMessaging::{ULW_ALPHA, UPDATELAYEREDWINDOWINFO, UpdateLayeredWindowIndirect},
};

use crate::util::ResultExt;

use super::software_raster::{Canvas, CoverageTables, GradientTables, Hash, Item, Paint, PixelRect};
use crate::*;

/// The side of a tile. Smaller tiles draw less around a change, and cost more hashes.
const TILE: i32 = 32;
/// The hash of a tile that shows nothing. 0 stands for unknown content.
const EMPTY: u64 = 1;
/// A frame that draws more pixels than this gets one more thread for each such share.
const PIXELS_PER_THREAD: usize = 120_000;
const MAX_THREADS: usize = 4;

pub(crate) struct SoftwareRenderer {
    hwnd: HWND,
    atlas: Arc<SoftwareAtlas>,
    width: i32,
    height: i32,
    /// `None` while the window is hidden, and before the first frame.
    surface: Option<Surface>,
    /// The hash of each tile as the window shows it.
    shown: Vec<u64>,
    /// The hash of each tile as the surface holds it.
    held: Vec<u64>,
    /// The hash of each tile in the frame that is being drawn.
    next: Vec<u64>,
    gradients: GradientTables,
    coverages: CoverageTables,
}

impl SoftwareRenderer {
    pub(crate) fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            atlas: Arc::default(),
            width: 1,
            height: 1,
            surface: None,
            shown: Vec::new(),
            held: Vec::new(),
            next: Vec::new(),
            gradients: GradientTables::default(),
            coverages: CoverageTables::default(),
        }
    }

    pub(crate) fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.atlas.clone()
    }

    pub(crate) fn resize(&mut self, new_size: Size<DevicePixels>) {
        let (width, height) = (new_size.width.0.max(1), new_size.height.0.max(1));
        if (self.width, self.height) != (width, height) {
            (self.width, self.height) = (width, height);
            self.surface = None;
            self.shown.clear();
        }
    }

    /// The next frame draws and shows every tile, whatever the window shows now.
    pub(crate) fn repaint_all(&mut self) {
        self.shown.clear();
    }

    /// Gives back what only a visible window needs. Windows keeps what the
    /// window shows, so the next frame still draws only what changed.
    pub(crate) fn window_hidden(&mut self) {
        self.surface = None;
        self.gradients.clear();
    }

    pub(crate) fn draw(&mut self, scene: &Scene) -> Result<()> {
        let window = PixelRect { left: 0, top: 0, right: self.width, bottom: self.height };
        let columns = (self.width + TILE - 1) / TILE;
        let rows = (self.height + TILE - 1) / TILE;
        let tiles = (columns * rows) as usize;
        self.shown.resize(tiles, 0);

        let mut items = scene_items(scene);
        items.retain_mut(|(_, rect)| {
            *rect = rect.intersect(&window);
            !rect.is_empty()
        });
        self.next.clear();
        self.next.resize(tiles, EMPTY);
        for (item, rect) in &items {
            let hash = item.hash();
            for row in rect.top / TILE..=(rect.bottom - 1) / TILE {
                for column in rect.left / TILE..=(rect.right - 1) / TILE {
                    let tile = &mut self.next[(row * columns + column) as usize];
                    let mut combined = Hash(*tile);
                    combined.add(hash as u32, (hash >> 32) as u32);
                    *tile = combined.0;
                }
            }
        }

        // Windows takes one rectangle for each update: the one around the changes.
        let mut changed: Option<PixelRect> = None;
        for (index, (next, shown)) in self.next.iter().zip(&self.shown).enumerate() {
            if next != shown {
                let (column, row) = (index as i32 % columns, index as i32 / columns);
                let around = changed.get_or_insert(PixelRect { left: column, top: row, right: column, bottom: row });
                around.left = around.left.min(column);
                around.right = around.right.max(column + 1);
                around.bottom = row + 1;
            }
        }
        let Some(changed) = changed else {
            return Ok(());
        };

        if self.surface.is_none() {
            self.surface = Some(Surface::new(self.width, self.height)?);
            self.held.clear();
        }
        self.held.resize(tiles, 0);
        let mut runs: Vec<PixelRect> = Vec::new();
        for row in changed.top..changed.bottom {
            for column in changed.left..changed.right {
                let index = (row * columns + column) as usize;
                if self.next[index] == self.held[index] {
                    continue;
                }
                self.held[index] = self.next[index];
                let tile = PixelRect {
                    left: column * TILE,
                    top: row * TILE,
                    right: ((column + 1) * TILE).min(self.width),
                    bottom: ((row + 1) * TILE).min(self.height),
                };
                match runs.last_mut() {
                    Some(run) if run.top == tile.top && run.right == tile.left => run.right = tile.right,
                    _ => runs.push(tile),
                }
            }
        }

        let area = PixelRect {
            left: changed.left * TILE,
            top: changed.top * TILE,
            right: (changed.right * TILE).min(self.width),
            bottom: (changed.bottom * TILE).min(self.height),
        };
        self.paint(&items, &runs, &area);
        let surface = self.surface.as_ref().context("the surface was just made")?;
        surface.show(self.hwnd, &area)?;
        std::mem::swap(&mut self.shown, &mut self.next);
        Ok(())
    }

    /// Paints the runs of tiles into the surface.
    fn paint(&mut self, items: &[(Item, PixelRect)], runs: &[PixelRect], area: &PixelRect) {
        self.coverages.clear();
        self.gradients.trim();
        let needed: Vec<_> = items
            .iter()
            .filter(|(_, rect)| !rect.intersect(area).is_empty())
            .map(|&(item, rect)| (item, rect, item.prepare(&mut self.gradients, &mut self.coverages)))
            .collect();
        let atlas = self.atlas.lock();
        let paints: Vec<Paint> = needed
            .into_iter()
            .filter_map(|(item, rect, table)| {
                Paint::new(item, rect, table, &self.gradients, &self.coverages, |tile| atlas.pixels(tile))
            })
            .collect();

        let Some(surface) = self.surface.as_mut() else { return };
        let width = self.width as usize;
        let mut rows_left = surface.pixels();
        let mut rows_top = 0;
        // Runs come row by row; each row of tiles is a slice of its own.
        let bands: Vec<_> = runs
            .chunk_by(|a, b| a.top == b.top)
            .map(|band| {
                let (top, bottom) = (band[0].top, band[0].bottom);
                let rest = std::mem::take(&mut rows_left).split_at_mut((top - rows_top) as usize * width).1;
                let (pixels, rest) = rest.split_at_mut((bottom - top) as usize * width);
                (rows_left, rows_top) = (rest, bottom);
                (Canvas { pixels, width, top }, band)
            })
            .collect();
        let paint_band = |(mut canvas, band): (Canvas, &[PixelRect])| {
            let (top, bottom) = (band[0].top, band[0].bottom);
            let paints: Vec<&Paint> = paints.iter().filter(|paint| paint.touches_rows(top, bottom)).collect();
            // Nothing under the topmost opaque item shows.
            let first_of = |tile: &PixelRect| paints.iter().rposition(|paint| paint.hides(tile));
            for run in band {
                // Neighbors with the same first item are painted as one.
                let mut left = run.left;
                let mut first = None;
                while left < run.right {
                    let mut part = PixelRect { left, right: (left + TILE).min(run.right), ..*run };
                    if left == run.left {
                        first = first_of(&part);
                    }
                    let mut next = None;
                    while part.right < run.right {
                        let tile = PixelRect { left: part.right, right: (part.right + TILE).min(run.right), ..*run };
                        next = first_of(&tile);
                        if next != first {
                            break;
                        }
                        part.right = tile.right;
                    }
                    if first.is_none() {
                        canvas.clear(&part);
                    }
                    for paint in &paints[first.unwrap_or(0)..] {
                        paint.paint(&mut canvas, &part);
                    }
                    left = part.right;
                    first = next;
                }
            }
        };

        let pixels: usize = runs.iter().map(|run| ((run.right - run.left) * (run.bottom - run.top)) as usize).sum();
        let processors = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
        let threads = (pixels / PIXELS_PER_THREAD + 1).min(MAX_THREADS).min(processors);
        if threads == 1 {
            bands.into_iter().for_each(paint_band);
            return;
        }
        let bands = Mutex::new(bands.into_iter());
        with_helpers(threads - 1, &|| {
            loop {
                let next = bands.lock().unwrap_or_else(|error| error.into_inner()).next();
                let Some(band) = next else { break };
                paint_band(band);
            }
        });
    }
}

/// Runs `work` on this thread and on up to `helpers` threads of the Windows
/// thread pool, and returns when all of them are done.
fn with_helpers<F: Fn() + Sync>(helpers: usize, work: &F) {
    unsafe extern "system" fn help<F: Fn() + Sync>(
        _: PTP_CALLBACK_INSTANCE,
        context: *mut std::ffi::c_void,
        _: PTP_WORK,
    ) {
        // SAFETY: `with_helpers` waits for this call before its borrow of `work` ends.
        let work = unsafe { &*(context as *const F) };
        // A panic must not reach the thread pool, which cannot unwind.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    }

    struct Helpers(PTP_WORK);
    impl Drop for Helpers {
        fn drop(&mut self) {
            unsafe {
                // Also after a panic of this thread. What has not started is not needed.
                WaitForThreadpoolWorkCallbacks(self.0, true);
                CloseThreadpoolWork(self.0);
            }
        }
    }

    let context = work as *const F as *mut std::ffi::c_void;
    let helpers = unsafe { CreateThreadpoolWork(Some(help::<F>), Some(context), None) }.log_err().map(|pool_work| {
        for _ in 0..helpers {
            unsafe { SubmitThreadpoolWork(pool_work) };
        }
        Helpers(pool_work)
    });
    work();
    drop(helpers);
}

/// The primitives of the scene in paint order, with the pixels that each can change.
fn scene_items<'a>(scene: &'a Scene) -> Vec<(Item<'a>, PixelRect)> {
    let mut items = Vec::with_capacity(scene.len());
    let mut add = |item: Item<'a>| items.push((item, item.rect()));
    for batch in scene.batches() {
        match batch {
            PrimitiveBatch::Shadows(shadows) => shadows.iter().map(Item::Shadow).for_each(&mut add),
            PrimitiveBatch::Quads(quads) => quads.iter().map(Item::Quad).for_each(&mut add),
            PrimitiveBatch::Underlines(underlines) => underlines.iter().map(Item::Underline).for_each(&mut add),
            PrimitiveBatch::MonochromeSprites { sprites, .. } => sprites.iter().map(Item::Mask).for_each(&mut add),
            PrimitiveBatch::PolychromeSprites { sprites, .. } => sprites.iter().map(Item::Image).for_each(&mut add),
            PrimitiveBatch::Paths(_) => {
                debug_assert!(false, "the software renderer draws no paths");
                log::error!("the software renderer draws no paths");
            }
            PrimitiveBatch::Surfaces(_) => {}
        }
    }
    items
}

/// A bitmap in memory, premultiplied BGRA, rows from the top.
struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    pixels: *mut u32,
    width: i32,
    height: i32,
}

impl Surface {
    fn new(width: i32, height: i32) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(None);
            anyhow::ensure!(!dc.is_invalid(), "no memory device context for the window");
            let mut pixels = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut pixels, None, 0);
            let bitmap = match bitmap {
                Ok(bitmap) if !pixels.is_null() => bitmap,
                result => {
                    let _ = DeleteDC(dc);
                    result.context("no bitmap for the window")?;
                    anyhow::bail!("the bitmap for the window has no pixels");
                }
            };
            let previous = SelectObject(dc, bitmap.into());
            Ok(Self { dc, bitmap, previous, pixels: pixels.cast(), width, height })
        }
    }

    fn pixels(&mut self) -> &mut [u32] {
        // SAFETY: `CreateDIBSection` gave a bitmap of this size, and `self` owns it.
        unsafe { std::slice::from_raw_parts_mut(self.pixels, (self.width * self.height) as usize) }
    }

    /// Shows the part `area` of the bitmap in the window.
    fn show(&self, hwnd: HWND, area: &PixelRect) -> Result<()> {
        let size = SIZE { cx: self.width, cy: self.height };
        let origin = POINT::default();
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let dirty = RECT { left: area.left, top: area.top, right: area.right, bottom: area.bottom };
        let update = UPDATELAYEREDWINDOWINFO {
            cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            psize: &size,
            hdcSrc: self.dc,
            pptSrc: &origin,
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: &dirty,
            ..Default::default()
        };
        unsafe { UpdateLayeredWindowIndirect(hwnd, &update) }.ok().context("Windows did not take the frame")
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}
