//! What the browser gave the original for free: embedded assets, lucide icons,
//! data-URL images, CSS transitions, reduced motion, and px lengths that
//! scale with the view zoom (RULEBOOK A11: every length is in rems).

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use gpui::{
    AnyElement, App, AssetSource, Bounds, BoxShadow, Element, ElementId, GlobalElementId, Hsla,
    InspectorElementId, IntoElement, LayoutId, ParentElement, Pixels, RenderImage, Rems, Rgba, SharedString, Styled, Svg,
    Transformation, Window,
    div, point, rems, svg,
};

use crate::theme::hsla;

mod table {
    include!(concat!(env!("OUT_DIR"), "/assets.rs"));
}

/// Serves the embedded `assets/` tree.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(table::ASSETS
            .binary_search_by(|(key, _)| (*key).cmp(path))
            .ok()
            .map(|ix| Cow::Borrowed(table::ASSETS[ix].1)))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(table::ASSETS
            .iter()
            .filter(|(key, _)| key.starts_with(path))
            .map(|(key, _)| SharedString::from(*key))
            .collect())
    }
}

/// Scroll distance per wheel line in logical px.
pub const SCROLL_LINE_PX: f32 = 36.0;

/// A CSS pixel length that scales with the view zoom (`px / 16` rems).
pub fn r(px: f32) -> Rems {
    rems(px / 16.0)
}

/// A lucide icon by its file name (`search`, `chevron-down`, ...), sized in CSS px.
pub fn icon(name: &str, size: f32, color: Rgba) -> Svg {
    svg().path(SharedString::from(format!("icons/{name}.svg"))).size(r(size)).flex_none().text_color(hsla(color))
}

/// `animate-spin`: one turn per `SPIN_MS`, linear.
pub fn spinning_icon(name: &str, size: f32, color: Rgba) -> gpui::AnimationElement<gpui::Svg> {
    use gpui::{Animation, AnimationExt, percentage};
    icon(name, size, color).with_animation(
        gpui::ElementId::Name(format!("spin-{name}").into()),
        Animation::new(Duration::from_millis(crate::theme::motion::SPIN_MS)).repeat(),
        |svg, delta| svg.with_transformation(Transformation::rotate(percentage(delta))),
    )
}

/// An icon with a non-default stroke width (`check@3`).
pub fn icon_stroke(name: &str, stroke: f32, size: f32, color: Rgba) -> Svg {
    let suffix = format!("{stroke}").replace('.', "_");
    icon(&format!("{name}@{suffix}"), size, color)
}

/// Rotates an icon about its center (radians).
pub fn rotated(svg: Svg, radians: f32) -> Svg {
    svg.with_transformation(Transformation::rotate(gpui::radians(radians)))
}

/// Scales a list of CSS box shadows by the view zoom.
pub fn zoomed(shadows: Vec<BoxShadow>, zoom: f32) -> Vec<BoxShadow> {
    shadows
        .into_iter()
        .map(|s| BoxShadow {
            offset: gpui::point(s.offset.x * zoom, s.offset.y * zoom),
            blur_radius: s.blur_radius * zoom,
            spread_radius: s.spread_radius * zoom,
            ..s
        })
        .collect()
}

/// Parity captures (`prism --parity`): an opaque backdrop behind the shell and
/// no caret, so both sides render deterministic pixels.
#[derive(Clone, Copy, Debug)]
pub struct ParityOptions {
    pub backdrop: Rgba,
}

static PARITY: std::sync::OnceLock<ParityOptions> = std::sync::OnceLock::new();

pub fn enable_parity(options: ParityOptions) {
    let _ = PARITY.set(options);
}

pub fn parity() -> Option<ParityOptions> {
    PARITY.get().copied()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ImageKey {
    len: usize,
    hash_a: u64,
    hash_b: u64,
}

impl ImageKey {
    fn of(url: &str) -> Self {
        let bytes = url.as_bytes();
        // Dual independent 64-bit hashes (128-bit fingerprint + exact byte length) avoid
        // duplicating 10-100 KB base64 URL strings as map keys while keeping O(1) lookup.
        let mut a = 0xcbf2_9ce4_8422_2325_u64;
        let mut b = 0x9e37_79b9_7f4a_7c15_u64 ^ bytes.len() as u64;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            let word = u64::from_le_bytes(chunk);
            a = (a ^ word).wrapping_mul(0x0100_0000_01b3);
            b = b.rotate_left(27).wrapping_add(word).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        for &byte in rem {
            a = (a ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            b = b.rotate_left(13).wrapping_add(u64::from(byte)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        Self { len: bytes.len(), hash_a: a, hash_b: b }
    }
}

struct ImageCacheEntry {
    image: Option<Arc<RenderImage>>,
    tick: u64,
}

#[derive(Default)]
struct ImageCache {
    map: HashMap<ImageKey, ImageCacheEntry>,
    tick: u64,
}

/// `data:image/...;base64,` URLs (icons and thumbnails), decoded to pixels and
/// cached by 128-bit fingerprint with incremental LRU eviction.
static DATA_IMAGES: LazyLock<Mutex<ImageCache>> = LazyLock::new(Mutex::default);
const DATA_IMAGE_CACHE_LIMIT: usize = 512;

/// The pixels of a data URL image, ready to paint in this frame.
pub fn data_url_image(url: &str, window: &mut Window, _cx: &App) -> Option<Arc<RenderImage>> {
    let key = ImageKey::of(url);
    {
        let mut cache = DATA_IMAGES.lock().unwrap_or_else(|e| e.into_inner());
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        if let Some(entry) = cache.map.get_mut(&key) {
            entry.tick = tick;
            return entry.image.clone();
        }
    }
    let image = decode_data_url(url);
    let mut cache = DATA_IMAGES.lock().unwrap_or_else(|e| e.into_inner());
    cache.tick = cache.tick.wrapping_add(1);
    let tick = cache.tick;
    if cache.map.len() >= DATA_IMAGE_CACHE_LIMIT
        && let Some((&oldest_key, _)) = cache.map.iter().min_by_key(|(_, entry)| entry.tick)
        && let Some(evicted) = cache.map.remove(&oldest_key)
        && let Some(evicted_image) = evicted.image
    {
        let _ = window.drop_image(evicted_image);
    }
    cache.map.insert(key, ImageCacheEntry { image: image.clone(), tick });
    image
}

fn decode_data_url(url: &str) -> Option<Arc<RenderImage>> {
    let (meta, data) = url.strip_prefix("data:")?.split_once(',')?;
    if !meta.ends_with(";base64") {
        return None;
    }
    file_image(&base64::engine::general_purpose::STANDARD.decode(data).ok()?)
}

/// The pixels of an image file (the backend makes PNG files only).
pub fn file_image(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let image = prism_core::pixels::decode(bytes)?;
    RenderImage::new(image.width, image.height, image.bgra).map(Arc::new)
}

/// An interruptible CSS-style transition of one number.
#[derive(Clone, Copy, Debug)]
pub struct Tween {
    from: f32,
    to: f32,
    start: Instant,
    duration: Duration,
    ease: fn(f32) -> f32,
}

impl Tween {
    pub fn at(value: f32) -> Self {
        Self { from: value, to: value, start: Instant::now(), duration: Duration::ZERO, ease: linear }
    }

    pub fn value(&self) -> f32 {
        if self.duration.is_zero() {
            return self.to;
        }
        let t = (self.start.elapsed().as_secs_f32() / self.duration.as_secs_f32()).min(1.0);
        self.from + (self.to - self.from) * (self.ease)(t)
    }

    pub fn target(&self) -> f32 {
        self.to
    }

    pub fn is_active(&self) -> bool {
        !self.duration.is_zero() && self.start.elapsed() < self.duration
    }

    /// Starts a transition from the current value. No-op when the target is unchanged.
    pub fn set(&mut self, to: f32, duration_ms: u64, ease: fn(f32) -> f32) {
        if (to - self.to).abs() < f32::EPSILON {
            return;
        }
        let from = self.value();
        *self = Self { from, to, start: Instant::now(), duration: Duration::from_millis(duration_ms), ease };
    }

    /// A transition of a presence between 0 (gone) and 1 (shown), for example
    /// an `@starting-style` entry and an exit class. It starts from the current
    /// value. An interruption reverses it, and Chromium's reversing shortening
    /// factor scales the duration by the distance that is left (exact while
    /// every target is 0 or 1).
    pub fn toggle(&mut self, to: f32, duration_ms: u64, ease: fn(f32) -> f32) {
        let left = (to - self.value()).abs().min(1.0);
        self.set(to, (duration_ms as f32 * left).round() as u64, ease);
    }

    /// Jumps to a value with no transition.
    pub fn jump(&mut self, to: f32) {
        *self = Self::at(to);
    }

    /// Restarts a keyframe animation `from -> to` (a CSS `animation`).
    pub fn play(&mut self, from: f32, to: f32, duration_ms: u64, ease: fn(f32) -> f32) {
        *self = Self { from, to, start: Instant::now(), duration: Duration::from_millis(duration_ms), ease };
    }

    /// Keeps frames coming while the transition runs.
    pub fn animate(&self, window: &mut Window) -> f32 {
        if self.is_active() {
            window.request_animation_frame();
        }
        self.value()
    }
}

pub fn linear(t: f32) -> f32 {
    t
}

static REDUCED_MOTION_CACHED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn query_reduced_motion() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    let mut enabled = windows::core::BOOL(1);
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut enabled as *mut _ as *mut std::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    ok.is_ok() && !enabled.as_bool()
}

/// Refreshes the cached Windows animation setting (called on palette open).
pub fn refresh_reduced_motion() {
    let val = if query_reduced_motion() { 2 } else { 1 };
    REDUCED_MOTION_CACHED.store(val, std::sync::atomic::Ordering::Relaxed);
}

/// `prefers-reduced-motion: reduce` = Windows "Animation effects" off (cached between opens).
pub fn reduced_motion() -> bool {
    match REDUCED_MOTION_CACHED.load(std::sync::atomic::Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => {
            let reduced = query_reduced_motion();
            REDUCED_MOTION_CACHED.store(if reduced { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
            reduced
        }
    }
}

/// Duration for a decorative animation: 0 under reduced motion (`0.01ms !important`).
pub fn motion_ms(ms: u64) -> u64 {
    if reduced_motion() { 0 } else { ms }
}

/// Text color with an extra opacity (`text-fg/90`).
pub fn alpha(color: Rgba, a: f32) -> Hsla {
    hsla(Rgba { a: color.a * a, ..color })
}

pub fn into_any(element: impl IntoElement) -> AnyElement {
    element.into_any_element()
}

/// Rows of `columns` cells with equal widths, `gap` apart (CSS `repeat(columns, minmax(0, 1fr))`).
pub fn columns(columns: usize, gap: Rems, cells: impl IntoIterator<Item = AnyElement>) -> gpui::Div {
    let cell = || div().flex_1().min_w_0();
    let mut rows = div().flex().flex_col().w_full().gap(gap);
    let mut cells = cells.into_iter().peekable();
    while cells.peek().is_some() {
        let mut row = div().flex().flex_none().gap(gap);
        for _ in 0..columns {
            // The empty cells of the last row keep its widths.
            row = row.child(cell().children(cells.next()));
        }
        rows = rows.child(row);
    }
    rows
}

/// CSS `transform: scale(factor)` with a `transform-origin` given as fractions
/// of the bounds (`right bottom` is `(1., 1.)`); `Styled::scale` always scales
/// around the center. The child keeps its own layout, and only its painting
/// scales (PRISM-PATCHES 8). Inside `deferred`, wrap the deferred root.
pub fn scale_from(child: impl IntoElement, factor: f32, origin: (f32, f32)) -> ScaleFrom {
    ScaleFrom { child: child.into_any_element(), factor, origin }
}

pub struct ScaleFrom {
    child: AnyElement,
    factor: f32,
    origin: (f32, f32),
}

impl IntoElement for ScaleFrom {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for ScaleFrom {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let origin = bounds.origin + point(bounds.size.width * self.origin.0, bounds.size.height * self.origin.1);
        window.with_element_scale(origin, self.factor, |window| self.child.paint(window, cx));
    }
}

/// Chromium's wheel scrolling for one overflow container: 100/3 px per wheel
/// line at any zoom (M3), animated toward the target like Chrome's smooth
/// scrolling, innermost hovered scroller first, and passed on at a boundary
/// (scroll chaining). GPUI's own wheel handling scrolls by the container's
/// rounded line height, which drifts 1% per line.
///
/// It also keeps the state of the container's scrollbar (`wheel_scroll_layer`).
#[derive(Default)]
pub struct WheelScroll {
    target: Option<f32>,
    from: f32,
    start: Option<Instant>,
    /// The content overflowed in the last frame, so the gutter is reserved.
    overflowing: bool,
    /// A thumb drag: the pointer's y and the scroll offset at its start.
    drag: Option<(f32, f32)>,
}

const WHEEL_SCROLL_MS: f32 = 150.0;

// Sleek native-feel pill overlay scrollbar: no arrow buttons, 8 px slim gutter
// reserved only while overflowing, 5 px rounded capsule thumb with 2 px right
// inset and 4 px top/bottom breathing room.
const SCROLLBAR_GUTTER: f32 = 8.0;
const SCROLLBAR_TRACK_INSET: f32 = 4.0;
const SCROLLBAR_THUMB: f32 = 5.0;
const SCROLLBAR_RIGHT_INSET: f32 = 2.0;
const SCROLLBAR_MIN_THUMB: f32 = 24.0;
const SCROLLBAR_PAGE_FRACTION: f32 = 0.875;

impl WheelScroll {
    /// Advances the animation; returns true when it moved the offset. The
    /// layer steps during paint, after the container painted, so the caller
    /// needs one more frame to show the offset set here (also the last one).
    fn step(&mut self, handle: &gpui::ScrollHandle) -> bool {
        let (Some(target), Some(start)) = (self.target, self.start) else { return false };
        let t = (start.elapsed().as_secs_f32() * 1000.0 / WHEEL_SCROLL_MS).min(1.0);
        let eased = 1.0 - (1.0 - t).powi(3);
        let y = self.from + (target - self.from) * eased;
        let offset = handle.offset();
        handle.set_offset(gpui::point(offset.x, gpui::px(y)));
        if t >= 1.0 {
            self.target = None;
            self.start = None;
        }
        true
    }

    /// The scrollbar gutter, as the container's right padding. Chromium
    /// reserves it only while the content overflows (`overflow-y: auto`).
    pub fn gutter(&self) -> gpui::Pixels {
        gpui::px(if self.overflowing { SCROLLBAR_GUTTER } else { 0.0 })
    }

    /// Starts a smooth scroll by `delta` px from the current target. Returns
    /// false at a boundary, where the scroll belongs to the next scroller.
    fn scroll_by(&mut self, handle: &gpui::ScrollHandle, delta: f32) -> bool {
        let max = f32::from(handle.max_offset().height).max(0.0);
        let current = -f32::from(handle.offset().y);
        let base = self.target.map(|t| -t).unwrap_or(current);
        let next = (base + delta).clamp(0.0, max);
        if (next - base).abs() < 0.01 {
            return false;
        }
        self.from = -current;
        self.target = Some(-next);
        self.start = Some(Instant::now());
        true
    }
}

/// The scrollbar parts in the layer bounds. `None` while nothing overflows.
struct ScrollbarGeometry {
    gutter: gpui::Bounds<gpui::Pixels>,
    track_len: f32,
    thumb: gpui::Bounds<gpui::Pixels>,
    max: f32,
}

impl ScrollbarGeometry {
    fn new(bounds: gpui::Bounds<gpui::Pixels>, handle: &gpui::ScrollHandle) -> Option<Self> {
        let max = f32::from(handle.max_offset().height);
        let view = f32::from(bounds.size.height);
        let track_len = view - 2.0 * SCROLLBAR_TRACK_INSET;
        if max <= 0.0 || track_len <= SCROLLBAR_MIN_THUMB {
            return None;
        }
        let right = f32::from(bounds.right());
        let thumb_len = (track_len * view / (view + max)).clamp(SCROLLBAR_MIN_THUMB, track_len);
        let offset = (-f32::from(handle.offset().y)).clamp(0.0, max);
        let track_top = f32::from(bounds.top()) + SCROLLBAR_TRACK_INSET;
        let thumb_top = track_top + (track_len - thumb_len) * offset / max;
        Some(Self {
            gutter: gpui::Bounds::new(
                gpui::point(gpui::px(right - SCROLLBAR_GUTTER), bounds.top()),
                gpui::size(gpui::px(SCROLLBAR_GUTTER), bounds.size.height),
            ),
            track_len,
            thumb: gpui::Bounds::new(
                gpui::point(gpui::px(right - SCROLLBAR_RIGHT_INSET - SCROLLBAR_THUMB), gpui::px(thumb_top)),
                gpui::size(gpui::px(SCROLLBAR_THUMB), gpui::px(thumb_len)),
            ),
            max,
        })
    }

    /// Scroll offset per pointer pixel along the track.
    fn offset_per_px(&self) -> f32 {
        let free = self.track_len - f32::from(self.thumb.size.height);
        if free > 0.0 { self.max / free } else { 0.0 }
    }
}

/// Smooth wheel scrolling and slim pill scrollbar layer for a scroll container.
pub fn wheel_scroll_layer(
    handle: gpui::ScrollHandle,
    state: std::rc::Rc<std::cell::RefCell<WheelScroll>>,
    color: Rgba,
) -> impl IntoElement {
    use gpui::{
        DispatchPhase, HitboxBehavior, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ScrollDelta,
        ScrollWheelEvent, canvas,
    };
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |bounds, hitbox, window, _| {
            if state.borrow_mut().step(&handle) {
                window.request_animation_frame();
            }
            let overflowing = handle.max_offset().height > gpui::px(0.);
            if std::mem::replace(&mut state.borrow_mut().overflowing, overflowing) != overflowing {
                window.request_animation_frame();
            }

            let geometry = ScrollbarGeometry::new(bounds, &handle);
            if let Some(geometry) = &geometry {
                window.paint_quad(gpui::fill(geometry.thumb, hsla(color)).corner_radii(gpui::px(SCROLLBAR_THUMB / 2.0)));
            }

            {
                let handle = handle.clone();
                let state = state.clone();
                window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || event.modifiers.control || !hitbox.should_handle_scroll(window) {
                        return;
                    }
                    let delta = match event.delta {
                        ScrollDelta::Lines(lines) => -lines.y * SCROLL_LINE_PX,
                        ScrollDelta::Pixels(pixels) => -f32::from(pixels.y),
                    };
                    if delta != 0.0 && state.borrow_mut().scroll_by(&handle, delta) {
                        cx.stop_propagation();
                        window.refresh();
                    }
                });
            }

            let Some(geometry) = geometry else {
                state.borrow_mut().drag = None;
                return;
            };
            {
                let handle = handle.clone();
                let state = state.clone();
                let ScrollbarGeometry { gutter, thumb, .. } = geometry;
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble || event.button != MouseButton::Left || !gutter.contains(&event.position)
                    {
                        return;
                    }
                    cx.stop_propagation();
                    window.prevent_default();
                    let y = f32::from(event.position.y);
                    let mut state = state.borrow_mut();
                    if thumb.contains(&event.position) {
                        state.target = None;
                        state.start = None;
                        state.drag = Some((y, -f32::from(handle.offset().y)));
                        return;
                    }
                    let page = f32::from(gutter.size.height) * SCROLLBAR_PAGE_FRACTION;
                    let delta = if y < f32::from(thumb.top()) { -page } else { page };
                    if state.scroll_by(&handle, delta) {
                        window.refresh();
                    }
                });
            }
            {
                let handle = handle.clone();
                let state = state.clone();
                let per_px = geometry.offset_per_px();
                let max = geometry.max;
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    let Some((from_y, from_offset)) = state.borrow().drag else { return };
                    if !event.dragging() {
                        state.borrow_mut().drag = None;
                        return;
                    }
                    cx.stop_propagation();
                    let next = (from_offset + (f32::from(event.position.y) - from_y) * per_px).clamp(0.0, max);
                    let offset = handle.offset();
                    handle.set_offset(gpui::point(offset.x, gpui::px(-next)));
                    window.refresh();
                });
            }
            window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture && state.borrow_mut().drag.take().is_some() {
                    cx.stop_propagation();
                }
            });
        },
    )
    // Anchored: with no inset, an absolute child starts where the flow left off,
    // and the scrollbar landed below the list.
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/* ---------------- Settings panel shadow ---------------- */

// The settings panel's border box in the current frame. Set in prepaint;
// `None` at the start of every frame.
thread_local! {
    static SHEET_PANEL: std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>> = const { std::cell::Cell::new(None) };
}

pub fn set_sheet_panel(panel: Option<gpui::Bounds<gpui::Pixels>>) {
    SHEET_PANEL.with(|cell| cell.set(panel));
}

/// The panel's `box-shadow`: CSS paints an outer shadow outside the border box
/// only, so it is clipped to the area left of the panel.
pub fn sheet_panel_shadow(shadows: Vec<BoxShadow>, radii: gpui::Corners<gpui::Pixels>) -> impl IntoElement {
    gpui::canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            // The panel prepaints after this element, but every prepaint precedes paint.
            let Some(panel) = SHEET_PANEL.with(|cell| cell.get()) else { return };
            let outside = gpui::Bounds::from_corners(bounds.origin, gpui::point(panel.left(), bounds.bottom()));
            window.with_content_mask(Some(gpui::ContentMask { bounds: outside }), |window| {
                window.paint_shadows(panel, radii, &shadows);
            });
        },
    )
    .absolute()
    .size_full()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::render_stroke_icon;

    fn icon(width: f32, commands: &[(u8, &[f32])]) -> Vec<u8> {
        let number = |value: f32| ((value * 1024.) as i16).to_le_bytes();
        let mut bytes = number(width).to_vec();
        for (command, points) in commands {
            bytes.push(*command);
            bytes.extend(points.iter().flat_map(|value| number(*value)));
        }
        bytes
    }

    #[test]
    fn a_straight_stroke_covers_its_area() {
        // 2 units wide from (4, 12) to (20, 12), at 24 px: rows 11 and 12 are full, the round ends reach x = 3 and 21.
        let mask = render_stroke_icon(&icon(2., &[(0, &[4., 12.]), (1, &[20., 12.])]), 24).unwrap();
        let at = |x: usize, y: usize| mask[y * 24 + x];
        assert_eq!((at(12, 10), at(12, 11), at(12, 12), at(12, 13)), (0, 255, 255, 0));
        // A pixel beside a round end can get a trace: the coverage takes the edge as straight.
        assert!(at(2, 11) <= 2 && at(3, 11) > 100 && at(20, 12) > 100 && at(21, 12) <= 2);
        // The area is the rectangle plus one circle of radius 1.
        let area = mask.iter().map(|&alpha| alpha as f32 / 255.).sum::<f32>();
        assert!((area - (32. + std::f32::consts::PI)).abs() < 0.2, "{area}");
    }

    #[test]
    fn a_curve_has_no_seams_and_scales() {
        let ring: &[(u8, &[f32])] = &[
            (0, &[21., 12.]),
            (2, &[21., 16.97, 16.97, 21., 12., 21.]),
            (2, &[7.03, 21., 3., 16.97, 3., 12.]),
            (2, &[3., 7.03, 7.03, 3., 12., 3.]),
            (2, &[16.97, 3., 21., 7.03, 21., 12.]),
        ];
        for edge in [24, 32, 48, 200] {
            let mask = render_stroke_icon(&icon(2., ring), edge).unwrap();
            let scale = edge as f32 / 24.;
            let area = mask.iter().map(|&alpha| alpha as f32 / 255.).sum::<f32>() / (scale * scale);
            let ring_area = std::f32::consts::PI * (100. - 64.);
            assert!((area - ring_area).abs() < ring_area * 0.01, "{edge} px: {area} for {ring_area}");
        }
    }

    #[test]
    fn a_thin_stroke_is_not_too_dark() {
        // Half a pixel wide along the middle of row 12.
        let mask = render_stroke_icon(&icon(0.5, &[(0, &[4., 12.5]), (1, &[20., 12.5])]), 24).unwrap();
        assert!((mask[12 * 24 + 12] as i32 - 128).abs() <= 1);
        assert_eq!(mask[11 * 24 + 12], 0);
    }

    #[test]
    fn every_icon_draws_at_every_size() {
        for (name, icon) in table::ASSETS {
            for edge in [1, 13, 24, 32, 75, 160] {
                let mask = render_stroke_icon(icon, edge).unwrap_or_else(|| panic!("{name} at {edge} px"));
                assert_eq!(mask.len(), edge * edge);
                assert!(edge < 13 || mask.iter().any(|&alpha| alpha > 200), "{name} at {edge} px is empty");
            }
        }
    }

    #[test]
    fn broken_icons_are_refused() {
        assert_eq!(render_stroke_icon(&[], 24), None);
        assert_eq!(render_stroke_icon(&icon(2., &[(1, &[4.])]), 24), None);
        assert_eq!(render_stroke_icon(b"<svg xmlns=", 24), None);
    }
}
