//! PRISM PATCH 44: the pixels of a scene, computed on the CPU.
//!
//! These are the pixel shaders of the DirectX renderer that this file replaces
//! (`shaders.hlsl` up to patch 43), with the same formulas and the same blend
//! state: straight colors blend over a premultiplied target, and alpha adds up.
//! A pixel belongs to a shape when its center does, as in Direct3D.
//!
//! Speed comes from the rows: the inside of a shape is one color or one step
//! along a color table, and only edges, corners and shadows need a formula per
//! pixel. The blend loops use SSE2, which every x86-64 CPU has.

use std::{arch::x86_64::*, sync::LazyLock};

use collections::FxHashMap;

use crate::{
    AtlasTile, Background, BackgroundTag, BorderStyle, Bounds, ColorSpace, Corners, Edges, Hsla,
    MonochromeSprite, PolychromeSprite, Quad, ScaledPixels, Shadow, Underline,
};

/// A half-open rectangle in device pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PixelRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl PixelRect {
    pub fn is_empty(&self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    pub fn intersect(&self, other: &Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    fn contains(&self, other: &Self) -> bool {
        self.left <= other.left
            && self.top <= other.top
            && self.right >= other.right
            && self.bottom >= other.bottom
    }

    /// The pixels whose centers are inside `bounds`.
    pub fn covered_by(bounds: &Bounds<ScaledPixels>) -> Self {
        let first = |edge: f32| (edge - 0.5).ceil() as i32;
        Self {
            left: first(bounds.origin.x.0),
            top: first(bounds.origin.y.0),
            right: first(bounds.origin.x.0 + bounds.size.width.0),
            bottom: first(bounds.origin.y.0 + bounds.size.height.0),
        }
    }
}

/// The rows of the target that one thread draws, over the full width.
pub(crate) struct Canvas<'a> {
    pub pixels: &'a mut [u32],
    pub width: usize,
    /// The row of the target at the start of `pixels`.
    pub top: i32,
}

impl Canvas<'_> {
    #[inline(always)]
    fn span(&mut self, y: i32, left: i32, right: i32) -> &mut [u32] {
        let row = (y - self.top) as usize * self.width;
        &mut self.pixels[row + left as usize..row + right as usize]
    }

    pub fn clear(&mut self, rect: &PixelRect) {
        for y in rect.top..rect.bottom {
            self.span(y, rect.left, rect.right).fill(0);
        }
    }
}

/// A premultiplied pixel, four 8.8 fixed-point values: blue, green, red, alpha.
type Pixel = u64;

const ONE: f32 = 65280.0; // 255 in 8.8 fixed point
const OPAQUE: u64 = 0xFF00;

/// A straight color: (blue, green, red, 1) and the alpha apart, so that one
/// multiplication by the alpha premultiplies all four values.
#[derive(Clone, Copy)]
struct Color {
    bgr1: __m128,
    a: f32,
}

// SAFETY of the intrinsics in this file: SSE2 is part of x86-64, and the loads
// and stores go through slices of the needed length.
impl Color {
    #[inline(always)]
    fn new([r, g, b, a]: [f32; 4]) -> Self {
        Self { bgr1: unsafe { _mm_setr_ps(b, g, r, 1.0) }, a }
    }

    #[inline(always)]
    fn pixel(&self, coverage: f32) -> Pixel {
        unsafe { fixed(_mm_mul_ps(self.bgr1, _mm_set1_ps(self.a * coverage))) }
    }
}

impl Color {
    /// Blends the color over up to four pixels, each with its own coverage.
    #[inline(always)]
    unsafe fn blend_four(&self, targets: &mut [u32], coverage: __m128) {
        unsafe {
            let alpha = _mm_mul_ps(_mm_max_ps(coverage, _mm_setzero_ps()), _mm_set1_ps(self.a * ONE));
            let alpha = _mm_cvtps_epi32(_mm_min_ps(alpha, _mm_set1_ps(ONE)));
            if _mm_movemask_epi8(_mm_cmpeq_epi32(alpha, _mm_setzero_si128())) == 0xFFFF {
                return;
            }
            // The alpha in the low and the high half of each lane.
            let alpha = _mm_or_si128(alpha, _mm_slli_epi32::<16>(alpha));
            let color = _mm_mul_ps(self.bgr1, _mm_set1_ps(65535.0));
            let color = _mm_sub_epi32(_mm_cvtps_epi32(color), _mm_set1_epi32(0x8000));
            let color = _mm_xor_si128(_mm_packs_epi32(color, color), _mm_set1_epi16(-0x8000));
            let low = _mm_mulhi_epu16(color, _mm_unpacklo_epi32(alpha, alpha));
            let high = _mm_mulhi_epu16(color, _mm_unpackhi_epi32(alpha, alpha));
            if let Some(targets) = targets.as_mut_array::<4>() {
                let target = _mm_loadu_si128(targets.as_ptr() as _);
                let low = over(target, low, remaining(low));
                let high = over(_mm_unpackhi_epi64(target, target), high, remaining(high));
                _mm_storeu_si128(targets.as_mut_ptr() as _, _mm_packus_epi16(low, high));
            } else {
                let sources: [Pixel; 4] = std::mem::transmute([low, high]);
                for (target, source) in targets.iter_mut().zip(sources) {
                    blend(target, source);
                }
            }
        }
    }
}

/// Values from 0 to 1 as 8.8 fixed point.
#[inline(always)]
fn fixed(values: __m128) -> Pixel {
    unsafe {
        let scaled = _mm_cvtps_epi32(_mm_mul_ps(values, _mm_set1_ps(ONE)));
        // SSE2 packs with signed saturation only: shift the range around zero.
        let shifted = _mm_sub_epi32(scaled, _mm_set1_epi32(0x8000));
        let packed = _mm_xor_si128(_mm_packs_epi32(shifted, shifted), _mm_set1_epi16(-0x8000));
        _mm_cvtsi128_si64(packed) as u64
    }
}

/// The share of the target that stays under two source pixels. Alpha lanes keep
/// all of it: the blend state adds alpha up (`DestBlendAlpha = ONE`).
#[inline(always)]
unsafe fn remaining(source: __m128i) -> __m128i {
    unsafe {
        let alpha = _mm_shufflehi_epi16::<0xFF>(_mm_shufflelo_epi16::<0xFF>(source));
        let rest = _mm_sub_epi16(_mm_set1_epi16(OPAQUE as i16), alpha);
        // 65280 is one here, 65536 is one for `_mm_mulhi_epu16`.
        let rest = _mm_add_epi16(rest, _mm_srli_epi16::<8>(rest));
        _mm_or_si128(rest, _mm_set1_epi64x(0xFFFF_0000_0000_0000u64 as i64))
    }
}

/// Two source pixels over the two target pixels in the low half of `target`.
#[inline(always)]
unsafe fn over(target: __m128i, source: __m128i, remaining: __m128i) -> __m128i {
    unsafe {
        let target = _mm_unpacklo_epi8(_mm_setzero_si128(), target);
        let sum = _mm_adds_epu16(_mm_mulhi_epu16(target, remaining), source);
        _mm_srli_epi16::<8>(_mm_adds_epu16(sum, _mm_set1_epi16(0x80)))
    }
}

#[inline(always)]
fn to_bgra8(pixel: Pixel) -> u32 {
    let byte = |shift: u32| (((pixel >> shift) as u16 as u32 + 0x80) >> 8).min(255);
    byte(0) | byte(16) << 8 | byte(32) << 16 | byte(48) << 24
}

#[inline(always)]
fn blend(target: &mut u32, source: Pixel) {
    if source == 0 {
        return;
    }
    unsafe {
        let source = _mm_cvtsi64_si128(source as i64);
        let result = over(_mm_cvtsi32_si128(*target as i32), source, remaining(source));
        *target = _mm_cvtsi128_si32(_mm_packus_epi16(result, result)) as u32;
    }
}

/// One color over a row.
fn blend_solid(row: &mut [u32], source: Pixel) {
    if source == 0 {
        return;
    }
    if source >> 48 == OPAQUE {
        row.fill(to_bgra8(source));
        return;
    }
    unsafe {
        let source_pair = _mm_set1_epi64x(source as i64);
        let rest = remaining(source_pair);
        let (chunks, tail) = row.as_chunks_mut::<4>();
        for chunk in chunks {
            let target = _mm_loadu_si128(chunk.as_ptr() as _);
            let low = over(target, source_pair, rest);
            let high = over(_mm_unpackhi_epi64(target, target), source_pair, rest);
            _mm_storeu_si128(chunk.as_mut_ptr() as _, _mm_packus_epi16(low, high));
        }
        for target in tail {
            blend(target, source);
        }
    }
}

/// A different source for each pixel of a row.
#[inline(always)]
fn blend_row(row: &mut [u32], mut source: impl FnMut(usize) -> Pixel) {
    let (pairs, tail) = row.as_chunks_mut::<2>();
    let mut index = 0;
    for pair in pairs {
        let (first, second) = (source(index), source(index + 1));
        index += 2;
        if first | second == 0 {
            continue;
        }
        unsafe {
            let source = _mm_set_epi64x(second as i64, first as i64);
            let target = _mm_loadl_epi64(pair.as_ptr() as _);
            let result = over(target, source, remaining(source));
            _mm_storel_epi64(pair.as_mut_ptr() as _, _mm_packus_epi16(result, result));
        }
    }
    for target in tail {
        blend(target, source(index));
    }
}

fn saturate(value: f32) -> f32 {
    value.clamp(0.0, 1.0)
}

fn lerp(from: f32, to: f32, t: f32) -> f32 {
    from + (to - from) * t
}

fn hsla_to_rgba(color: Hsla) -> [f32; 4] {
    let hue = color.h * 6.0;
    let c = (1.0 - (2.0 * color.l - 1.0).abs()) * color.s;
    let x = c * (1.0 - (hue % 2.0 - 1.0).abs());
    let m = color.l - c / 2.0;
    let (r, g, b) = match hue {
        h if (0.0..1.0).contains(&h) => (c, x, 0.0),
        h if (1.0..2.0).contains(&h) => (x, c, 0.0),
        h if (2.0..3.0).contains(&h) => (0.0, c, x),
        h if (3.0..4.0).contains(&h) => (0.0, x, c),
        h if (4.0..5.0).contains(&h) => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [r + m, g + m, b + m, color.a]
}

// The CSS Color 4 transfer functions, extended by sign (patch 18).
fn linear_to_srgb(value: f32) -> f32 {
    let a = value.abs();
    let encoded = if a <= 0.0031308 { 12.92 * a } else { 1.055 * a.powf(1.0 / 2.4) - 0.055 };
    encoded.copysign(value)
}

fn srgb_to_linear(value: f32) -> f32 {
    let a = value.abs();
    let decoded = if a <= 0.04045 { a / 12.92 } else { ((a + 0.055) / 1.055).powf(2.4) };
    decoded.copysign(value)
}

fn srgb_to_oklab([r, g, b, a]: [f32; 4]) -> [f32; 4] {
    let (r, g, b) = (srgb_to_linear(r), srgb_to_linear(g), srgb_to_linear(b));
    let l = (0.41222147 * r + 0.53633254 * g + 0.051445993 * b).cbrt();
    let m = (0.2119035 * r + 0.68069955 * g + 0.10739696 * b).cbrt();
    let s = (0.08830246 * r + 0.28171884 * g + 0.6299787 * b).cbrt();
    [
        0.21045426 * l + 0.7936178 * m - 0.004072047 * s,
        1.9779985 * l - 2.4285922 * m + 0.4505937 * s,
        0.025904037 * l + 0.78277177 * m - 0.80867577 * s,
        a,
    ]
}

fn oklab_to_srgb([lightness, a_axis, b_axis, alpha]: [f32; 4]) -> [f32; 4] {
    let l = (lightness + 0.39633778 * a_axis + 0.21580376 * b_axis).powi(3);
    let m = (lightness - 0.105561346 * a_axis - 0.06385417 * b_axis).powi(3);
    let s = (lightness - 0.08948418 * a_axis - 1.2914855 * b_axis).powi(3);
    let srgb = |linear: f32| saturate(linear_to_srgb(linear));
    [
        srgb(4.0767417 * l - 3.3077116 * m + 0.23096993 * s),
        srgb(-1.268438 * l + 2.6097574 * m - 0.34131938 * s),
        srgb(-0.0041960863 * l - 0.7034186 * m + 1.7076147 * s),
        alpha,
    ]
}

/// The colors along a gradient, from the first stop to the last. CSS mixes the
/// stops with premultiplied alpha (patches 9 and 17).
struct GradientTable {
    pixels: Vec<Pixel>,
    /// The same colors as target pixels when none of them is translucent.
    opaque: Option<Vec<u32>>,
}

/// The stops and the color space of a gradient, as bits.
type GradientKey = [u32; 9];

fn gradient_key(background: &Background) -> GradientKey {
    let [from, to] = &background.colors;
    let mut key = [0; 9];
    for (bits, value) in key.iter_mut().zip([
        from.color.h, from.color.s, from.color.l, from.color.a, to.color.h, to.color.s, to.color.l, to.color.a,
    ]) {
        *bits = value.to_bits();
    }
    key[8] = background.color_space as u32;
    key
}

impl GradientTable {
    fn new(background: &Background) -> Self {
        let stop = |color: Hsla| match background.color_space {
            ColorSpace::Srgb => hsla_to_rgba(color),
            ColorSpace::Oklab => srgb_to_oklab(hsla_to_rgba(color)),
            ColorSpace::OklabValues => [color.h, color.s, color.l, color.a],
        };
        let [from, to] = background.colors.map(|stop_| stop(stop_.color));
        let color_at = |t: f32| {
            let alpha = lerp(from[3], to[3], t);
            let mut color = [0.0, 0.0, 0.0, alpha];
            if alpha > 0.0 {
                for channel in 0..3 {
                    color[channel] = lerp(from[channel] * from[3], to[channel] * to[3], t) / alpha;
                }
            }
            match background.color_space {
                ColorSpace::Srgb => color,
                ColorSpace::Oklab | ColorSpace::OklabValues => oklab_to_srgb(color),
            }
        };
        // Eight steps for each of the 255 levels between the stops.
        let premultiplied = |color: [f32; 4]| [color[0] * color[3], color[1] * color[3], color[2] * color[3], color[3]];
        let (first, last) = (premultiplied(color_at(0.0)), premultiplied(color_at(1.0)));
        let difference = first.iter().zip(last).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        let steps = ((difference * 255.0 * 8.0) as usize).clamp(16, 1024);
        let pixels: Vec<Pixel> = (0..=steps)
            .map(|step| Color::new(color_at(step as f32 / steps as f32)).pixel(1.0))
            .collect();
        let opaque = (from[3] >= 1.0 && to[3] >= 1.0).then(|| pixels.iter().map(|&pixel| to_bgra8(pixel)).collect());
        Self { pixels, opaque }
    }
}

/// What the inside of a quad shows.
enum Fill<'a> {
    Solid { color: Color, pixel: Pixel },
    /// `t = x * dx + y * dy + start` along the gradient line, in steps of the table.
    Linear { table: &'a GradientTable, dx: f32, dy: f32, start: f32 },
    /// `t = length((position - center) * scale)`, then the stops, in steps of the table.
    Radial { table: &'a GradientTable, center: [f32; 2], scale: [f32; 2], first: f32, steps: f32 },
    Slash { color: Color, origin: [f32; 2], height: f32 },
}

impl<'a> Fill<'a> {
    fn new(background: &Background, bounds: &Bounds<ScaledPixels>, tables: &'a GradientTables) -> Self {
        let (x, y) = (bounds.origin.x.0, bounds.origin.y.0);
        let (width, height) = (bounds.size.width.0, bounds.size.height.0);
        let [stop0, stop1] = [background.colors[0].percentage, background.colors[1].percentage];
        match background.tag {
            BackgroundTag::Solid => {
                let color = Color::new(hsla_to_rgba(background.solid));
                Fill::Solid { color, pixel: color.pixel(1.0) }
            }
            BackgroundTag::LinearGradient => {
                let table = tables.get(background);
                // The CSS gradient line (patch 15).
                let radians = (background.gradient_angle_or_pattern_height % 360.0).to_radians();
                let (sin, cos) = (radians.sin(), -radians.cos());
                let length = ((width * sin).abs() + (height * cos).abs()).max(1e-4);
                let steps = (table.pixels.len() - 1) as f32 / (stop1 - stop0);
                let (dx, dy) = (sin / length * steps, cos / length * steps);
                let center = (x + width * 0.5) * dx + (y + height * 0.5) * dy;
                Fill::Linear { table, dx, dy, start: (0.5 - stop0) * steps - center }
            }
            BackgroundTag::RadialGradient => {
                // Patch 9: `solid` holds the center and the radii.
                let shape = background.solid;
                let table = tables.get(background);
                Fill::Radial {
                    table,
                    center: [x + shape.h * width, y + shape.s * height],
                    scale: [1.0 / (shape.l * width).max(1e-4), 1.0 / (shape.a * height).max(1e-4)],
                    first: stop0,
                    steps: (table.pixels.len() - 1) as f32 / (stop1 - stop0).max(1e-4),
                }
            }
            BackgroundTag::PatternSlash => Fill::Slash {
                color: Color::new(hsla_to_rgba(background.solid)),
                origin: [x, y],
                height: background.gradient_angle_or_pattern_height,
            },
        }
    }

    fn is_opaque(&self) -> bool {
        match self {
            Fill::Solid { pixel, .. } => pixel >> 48 == OPAQUE,
            Fill::Linear { table, .. } | Fill::Radial { table, .. } => table.opaque.is_some(),
            Fill::Slash { .. } => false,
        }
    }

    fn is_transparent(&self) -> bool {
        match self {
            Fill::Solid { pixel, .. } => *pixel == 0,
            Fill::Linear { table, .. } | Fill::Radial { table, .. } => table.pixels.iter().all(|&pixel| pixel == 0),
            Fill::Slash { color, .. } => color.a <= 0.0,
        }
    }

    fn slash_coverage(origin: &[f32; 2], height: f32, x: f32, y: f32) -> f32 {
        let pattern_width = (height / 65535.0) / 255.0;
        let pattern_interval = (height % 65535.0) / 255.0;
        let pattern_height = pattern_width + pattern_interval;
        let diagonal = std::f32::consts::FRAC_1_SQRT_2;
        let period = pattern_height * diagonal;
        let pattern = ((x - origin[0]) * diagonal + (y - origin[1]) * diagonal) % period;
        saturate(0.5 - (pattern.min(period - pattern) - period * (pattern_width / pattern_height) / 2.0))
    }

    /// The straight color at a pixel center.
    fn color_at(&self, x: f32, y: f32) -> Color {
        let straight = |table: &GradientTable, step: f32| {
            let last = table.pixels.len() - 1;
            let pixel = table.pixels[(step.max(0.0) + 0.5).min(last as f32) as usize];
            let value = |shift: u32| (pixel >> shift) as u16 as f32 / ONE;
            let alpha = value(48);
            let over = if alpha > 0.0 { 1.0 / alpha } else { 0.0 };
            Color::new([value(32) * over, value(16) * over, value(0) * over, alpha])
        };
        match self {
            Fill::Solid { color, .. } => *color,
            Fill::Linear { table, dx, dy, start } => straight(table, x * dx + y * dy + start),
            Fill::Radial { table, center, scale, first, steps } => {
                let (dx, dy) = ((x - center[0]) * scale[0], (y - center[1]) * scale[1]);
                straight(table, ((dx * dx + dy * dy).sqrt() - first) * steps)
            }
            Fill::Slash { color, origin, height } => {
                Color { a: color.a * Self::slash_coverage(origin, *height, x, y), ..*color }
            }
        }
    }

    /// The fill over the row whose first pixel is `left` and whose center is `y`.
    fn paint(&self, row: &mut [u32], left: i32, y: f32) {
        let x = left as f32 + 0.5;
        match self {
            Fill::Solid { pixel, .. } => blend_solid(row, *pixel),
            Fill::Linear { table, dx, dy, start } => {
                let start = x * dx + y * dy + start;
                if (dx * row.len() as f32).abs() < 1.0 / 16.0 {
                    let last = (table.pixels.len() - 1) as f32;
                    blend_solid(row, table.pixels[(start.max(0.0) + 0.5).min(last) as usize]);
                } else {
                    table.paint(row, |indices| unsafe {
                        _mm_add_ps(_mm_set1_ps(start), _mm_mul_ps(indices, _mm_set1_ps(*dx)))
                    });
                }
            }
            Fill::Radial { table, center, scale, first, steps } => {
                let dy = (y - center[1]) * scale[1];
                let last = table.pixels.len() - 1;
                // Every pixel of the row is past the last stop.
                if (dy.abs() - first) * steps >= last as f32 {
                    blend_solid(row, table.pixels[last]);
                    return;
                }
                // Beyond the last stop on both sides, too.
                let reach = first + last as f32 / steps;
                let half = (reach * reach - dy * dy).max(0.0).sqrt() / scale[0];
                let (left_end, right_start) = split(
                    left,
                    left + row.len() as i32,
                    ((center[0] - half - 0.5).floor() as i32, (center[0] + half + 0.5).ceil() as i32),
                );
                let (outside_left, row) = row.split_at_mut((left_end - left) as usize);
                let (row, outside_right) = row.split_at_mut((right_start - left_end) as usize);
                blend_solid(outside_left, table.pixels[last]);
                blend_solid(outside_right, table.pixels[last]);
                let start = (left_end as f32 + 0.5 - center[0]) * scale[0];
                table.paint(row, |indices| unsafe {
                    let dx = _mm_add_ps(_mm_set1_ps(start), _mm_mul_ps(indices, _mm_set1_ps(scale[0])));
                    let length = _mm_sqrt_ps(_mm_add_ps(_mm_mul_ps(dx, dx), _mm_set1_ps(dy * dy)));
                    _mm_mul_ps(_mm_sub_ps(length, _mm_set1_ps(*first)), _mm_set1_ps(*steps))
                });
            }
            Fill::Slash { color, origin, height } => blend_row(row, |index| {
                color.pixel(Self::slash_coverage(origin, *height, x + index as f32, y))
            }),
        }
    }
}

impl GradientTable {
    /// Paints a row from the table. `position` gives the places in the table of
    /// four pixels, from their indices in the row.
    #[inline(always)]
    fn paint(&self, row: &mut [u32], position: impl Fn(__m128) -> __m128) {
        let last = self.pixels.len() - 1;
        let places = |first: usize| -> [i32; 4] {
            unsafe {
                let indices = _mm_add_ps(_mm_set1_ps(first as f32), _mm_setr_ps(0.0, 1.0, 2.0, 3.0));
                let place = _mm_add_ps(position(indices), _mm_set1_ps(0.5));
                // The order of the operands sends a NaN to 0.
                let place = _mm_min_ps(_mm_max_ps(place, _mm_setzero_ps()), _mm_set1_ps(last as f32));
                std::mem::transmute(_mm_cvttps_epi32(place))
            }
        };
        for (chunk_index, chunk) in row.chunks_mut(4).enumerate() {
            let places = places(chunk_index * 4);
            match &self.opaque {
                Some(colors) => {
                    for (target, place) in chunk.iter_mut().zip(places) {
                        *target = colors[place as usize];
                    }
                }
                None => blend_row(chunk, |index| self.pixels[places[index] as usize]),
            }
        }
    }
}

/// The gradient tables of the last frames.
#[derive(Default)]
pub(crate) struct GradientTables(FxHashMap<GradientKey, GradientTable>);

impl GradientTables {
    const LIMIT: usize = 96;

    /// Makes the table of a gradient, before the frame is drawn from it.
    fn prepare(&mut self, background: &Background) {
        if matches!(background.tag, BackgroundTag::LinearGradient | BackgroundTag::RadialGradient) {
            self.0.entry(gradient_key(background)).or_insert_with(|| GradientTable::new(background));
        }
    }

    fn get(&self, background: &Background) -> &GradientTable {
        &self.0[&gradient_key(background)]
    }

    /// Between frames: an animated gradient makes new tables for each frame.
    pub fn trim(&mut self) {
        if self.0.len() > Self::LIMIT {
            self.0.clear();
        }
    }

    pub fn clear(&mut self) {
        self.0 = FxHashMap::default();
    }
}

/// The signed distance to a rounded rectangle, from the point relative to the
/// center of the nearest corner's circle.
#[inline(always)]
fn corner_distance(x: f32, y: f32, radius: f32) -> f32 {
    if radius == 0.0 {
        x.max(y)
    } else {
        let outside = (x.max(0.0) * x.max(0.0) + y.max(0.0) * y.max(0.0)).sqrt();
        outside + x.max(y).min(0.0) - radius
    }
}

/// A rounded rectangle around its center.
struct RoundedRect {
    center: [f32; 2],
    half: [f32; 2],
    radii: Corners<f32>,
}

impl RoundedRect {
    fn new(bounds: &Bounds<ScaledPixels>, radii: &Corners<ScaledPixels>) -> Self {
        let half = [bounds.size.width.0 / 2.0, bounds.size.height.0 / 2.0];
        Self {
            center: [bounds.origin.x.0 + half[0], bounds.origin.y.0 + half[1]],
            half,
            radii: Corners {
                top_left: radii.top_left.0,
                top_right: radii.top_right.0,
                bottom_right: radii.bottom_right.0,
                bottom_left: radii.bottom_left.0,
            },
        }
    }

    fn radius(&self, right: bool, bottom: bool) -> f32 {
        match (right, bottom) {
            (false, false) => self.radii.top_left,
            (true, false) => self.radii.top_right,
            (true, true) => self.radii.bottom_right,
            (false, true) => self.radii.bottom_left,
        }
    }

    fn distance(&self, x: f32, y: f32) -> f32 {
        let (x, y) = (x - self.center[0], y - self.center[1]);
        let radius = self.radius(x >= 0.0, y >= 0.0);
        corner_distance(x.abs() - self.half[0] + radius, y.abs() - self.half[1] + radius, radius)
    }

    /// The middle pixels of a row, for a shape with borders of these widths. What
    /// a middle pixel shows depends only on the row, not on a corner or a side
    /// border; when the row is more than half a pixel inside the top or bottom
    /// border, a middle pixel is also half a pixel inside everywhere.
    fn middle(&self, y: f32, widths: &Edges<f32>) -> (i32, i32) {
        let y = y - self.center[1];
        let bottom = y >= 0.0;
        let width_y = if bottom { widths.bottom } else { widths.top };
        let inset = |right: bool| {
            let radius = self.radius(right, bottom);
            let width_x = if right { widths.right } else { widths.left };
            // Below 0 in the rows between the corners.
            let circle_y = y.abs() - self.half[1] + radius;
            let clear_radius = radius - width_x.max(width_y) - 0.5;
            let corner = if circle_y <= 0.0 {
                0.0
            } else if circle_y < clear_radius {
                radius - (clear_radius * clear_radius - circle_y * circle_y).sqrt()
            } else {
                radius
            };
            corner.max(width_x + 0.5)
        };
        let left = self.center[0] - self.half[0] + inset(false);
        let right = self.center[0] + self.half[0] - inset(true);
        ((left - 0.5).floor() as i32 + 1, (right - 0.5).ceil() as i32)
    }

    /// The pixels of a row outside of which the rounded corners leave nothing.
    fn outline(&self, y: f32) -> (i32, i32) {
        let y = y - self.center[1];
        let inset = |right: bool| {
            let radius = self.radius(right, y >= 0.0);
            let circle_y = y.abs() - self.half[1] + radius;
            let reach = radius + 0.5;
            if circle_y <= 0.0 {
                0.0
            } else {
                radius - (reach * reach - circle_y * circle_y).max(0.0).sqrt()
            }
        };
        let left = self.center[0] - self.half[0] + inset(false);
        let right = self.center[0] + self.half[0] - inset(true);
        ((left - 0.5).floor() as i32, (right - 0.5).ceil() as i32 + 1)
    }

    /// The pixels of a row that are half a pixel or more inside.
    fn inside(&self, y: f32) -> (i32, i32) {
        if (y - self.center[1]).abs() - self.half[1] > -0.5 {
            return (i32::MAX, i32::MAX);
        }
        self.middle(y, &Edges::default())
    }
}

/// Splits `left..right` around the part that is in `inside`.
fn split(left: i32, right: i32, inside: (i32, i32)) -> (i32, i32) {
    let start = inside.0.clamp(left, right);
    (start, inside.1.clamp(start, right))
}

struct QuadPaint<'a> {
    shape: RoundedRect,
    fill: Fill<'a>,
    border: Color,
    widths: Edges<f32>,
    dashed: bool,
    /// Neither a border nor a radius: the fill covers every pixel.
    plain: bool,
    unrounded: bool,
}

impl<'a> QuadPaint<'a> {
    fn new(quad: &Quad, tables: &'a GradientTables) -> Option<Self> {
        let shape = RoundedRect::new(&quad.bounds, &quad.corner_radii);
        let fill = Fill::new(&quad.background, &quad.bounds, tables);
        let widths = Edges {
            top: quad.border_widths.top.0,
            right: quad.border_widths.right.0,
            bottom: quad.border_widths.bottom.0,
            left: quad.border_widths.left.0,
        };
        let borderless = widths.top == 0.0 && widths.right == 0.0 && widths.bottom == 0.0 && widths.left == 0.0;
        let border = Color::new(hsla_to_rgba(quad.border_color));
        if (borderless || border.a <= 0.0) && fill.is_transparent() {
            return None;
        }
        let radii = &shape.radii;
        let unrounded = radii.top_left == 0.0
            && radii.top_right == 0.0
            && radii.bottom_right == 0.0
            && radii.bottom_left == 0.0;
        Some(Self {
            fill,
            border,
            dashed: quad.border_style == BorderStyle::Dashed,
            plain: borderless && unrounded,
            unrounded,
            widths,
            shape,
        })
    }

    /// The part where only the fill shows, as whole pixels.
    fn opaque_inside(&self, rect: &PixelRect) -> PixelRect {
        if !self.fill.is_opaque() {
            return PixelRect::default();
        }
        if self.plain {
            return *rect;
        }
        let radii = &self.shape.radii;
        let inset = |radius: f32, other: f32, width: f32| (radius.max(other).max(width) + 0.5).ceil() as i32;
        PixelRect {
            left: rect.left + inset(radii.top_left, radii.bottom_left, self.widths.left),
            top: rect.top + inset(radii.top_left, radii.top_right, self.widths.top),
            right: rect.right - inset(radii.top_right, radii.bottom_right, self.widths.right),
            bottom: rect.bottom - inset(radii.bottom_left, radii.bottom_right, self.widths.bottom),
        }
    }

    /// True for a row between the corners and the top and bottom borders, of a
    /// quad with one color: all such rows show the same.
    fn repeats(&self, y: f32) -> bool {
        let y = y - self.shape.center[1];
        let radius = self.shape.radius(false, y >= 0.0).max(self.shape.radius(true, y >= 0.0));
        let width = if y >= 0.0 { self.widths.bottom } else { self.widths.top };
        !self.dashed
            && matches!(self.fill, Fill::Solid { .. })
            && y.abs() - self.shape.half[1] + radius.max(width + 0.5) < 0.0
    }

    fn paint(&self, canvas: &mut Canvas, rect: &PixelRect) {
        // The pixels at both sides of the last row that repeats.
        let mut sides: Vec<Pixel> = Vec::new();
        for y in rect.top..rect.bottom {
            let center_y = y as f32 + 0.5;
            if self.plain {
                self.fill.paint(canvas.span(y, rect.left, rect.right), rect.left, center_y);
                continue;
            }
            let (first, last) = split(rect.left, rect.right, self.shape.outline(center_y));
            let (start, end) = split(first, last, self.shape.middle(center_y, &self.widths));
            let pixel = |x: i32| self.pixel(x as f32 + 0.5, center_y);
            if self.repeats(center_y) {
                if sides.is_empty() {
                    sides.extend((first..start).chain(end..last).map(pixel));
                }
                let (left, right) = sides.split_at((start - first) as usize);
                blend_row(canvas.span(y, first, start), |index| left[index]);
                blend_row(canvas.span(y, end, last), |index| right[index]);
            } else {
                blend_row(canvas.span(y, first, start), |index| pixel(first + index as i32));
                blend_row(canvas.span(y, end, last), |index| pixel(end + index as i32));
            }
            if start == end {
                continue;
            }
            let from_center = center_y - self.shape.center[1];
            let width = if from_center < 0.0 { self.widths.top } else { self.widths.bottom };
            let to_edge = from_center.abs() - self.shape.half[1];
            // A border of width 0 counts as -0.5, so that no edge pixel shows it.
            let to_border = to_edge + if width == 0.0 { -0.5 } else { width };
            let row = canvas.span(y, start, end);
            if to_border < -0.5 {
                self.fill.paint(row, start, center_y);
            } else if self.dashed {
                blend_row(row, |index| self.pixel(start as f32 + index as f32 + 0.5, center_y));
            } else {
                let coverage = saturate(0.5 - to_edge);
                let border_share = saturate(0.5 + to_border);
                let mix = |fill: Color| mix_border(fill, self.border, border_share).pixel(coverage);
                match &self.fill {
                    Fill::Solid { color, .. } => blend_solid(row, mix(*color)),
                    fill => blend_row(row, |index| {
                        mix(fill.color_at(start as f32 + index as f32 + 0.5, center_y))
                    }),
                }
            }
        }
    }

    /// The shader's `quad_fragment`, for the pixels near a corner or a side border.
    fn pixel(&self, x: f32, y: f32) -> Pixel {
        let (from_x, from_y) = (x - self.shape.center[0], y - self.shape.center[1]);
        let radius = self.shape.radius(from_x >= 0.0, from_y >= 0.0);
        let width_x = if from_x < 0.0 { self.widths.left } else { self.widths.right };
        let width_y = if from_y < 0.0 { self.widths.top } else { self.widths.bottom };
        let reduced_x = if width_x == 0.0 { -0.5 } else { width_x };
        let reduced_y = if width_y == 0.0 { -0.5 } else { width_y };
        // From the corner of the quad to the point, mirrored into the bottom
        // right quadrant; then from the center of the corner's circle.
        let (corner_x, corner_y) = (from_x.abs() - self.shape.half[0], from_y.abs() - self.shape.half[1]);
        let (circle_x, circle_y) = (corner_x + radius, corner_y + radius);
        let near_corner = circle_x >= 0.0 && circle_y >= 0.0;
        let (border_x, border_y) = (corner_x + reduced_x, corner_y + reduced_y);
        if border_x < -0.5 && border_y < -0.5 && !near_corner {
            return self.fill.color_at(x, y).pixel(1.0);
        }

        let outer = corner_distance(circle_x, circle_y, radius);
        let coverage = saturate(0.5 - outer);
        if coverage == 0.0 {
            return 0;
        }
        let inner = if circle_x <= 0.0 || circle_y <= 0.0 {
            -border_x.max(border_y)
        } else if border_x > 0.0 || border_y > 0.0 {
            -1.0
        } else if reduced_x == reduced_y {
            -(outer + reduced_x)
        } else {
            // The distance to a quarter ellipse, near enough for its edge.
            let (radius_x, radius_y) = ((radius - reduced_x).max(0.0), (radius - reduced_y).max(0.0));
            let (unit_x, unit_y) = (circle_x / radius_x, circle_y / radius_y);
            ((unit_x * unit_x + unit_y * unit_y).sqrt() - 1.0) * (radius_x + radius_y) * -0.5
        };

        let mut color = self.fill.color_at(x, y);
        if inner.max(outer) < 0.5 {
            let mut border = self.border;
            if self.dashed {
                border.a *= self.dash_coverage([from_x, from_y], [circle_x, circle_y], radius, near_corner);
            }
            color = mix_border(color, border, saturate(0.5 - inner));
        }
        color.pixel(coverage)
    }

    /// How much of a dash covers a border pixel. A dash is two border widths
    /// long and a gap one, and `t` counts them along the border.
    fn dash_coverage(&self, from: [f32; 2], circle: [f32; 2], radius: f32, near_corner: bool) -> f32 {
        const DASH_LENGTH: f32 = 2.0 / 3.0;
        let size = [self.shape.half[0] * 2.0, self.shape.half[1] * 2.0];
        let point = [from[0] + self.shape.half[0], from[1] + self.shape.half[1]];
        let widths = &self.widths;
        let horizontal = circle[0] < circle[1];
        let coverage = |t: f32, period: f32, velocity: f32| {
            let centered = (t + period / 2.0 - DASH_LENGTH / 2.0) % period - period / 2.0;
            saturate(0.5 - (centered.abs() - DASH_LENGTH / 2.0) / velocity)
        };
        if self.unrounded {
            // Each side has its own dashes, and starts and ends with one.
            let (width, along, length) = if horizontal {
                (widths.bottom.max(widths.top), point[0], size[0])
            } else {
                (widths.right.max(widths.left), point[1], size[1])
            };
            let velocity = 1.0 / 3.0 / width;
            let max_t = length * velocity - DASH_LENGTH;
            return if max_t >= 1.0 {
                coverage(along * velocity, max_t / max_t.floor(), velocity)
            } else if max_t - DASH_LENGTH > 0.0 {
                coverage(along * velocity, max_t, velocity)
            } else {
                1.0
            };
        }
        // Clockwise around the whole border, from the top left.
        let radii = &self.shape.radii;
        let speed = |width: f32| if width <= 0.0 { 0.0 } else { 1.0 / 3.0 / width };
        let [top, right, bottom, left] = [widths.top, widths.right, widths.bottom, widths.left].map(speed);
        let corner = |a: f32, b: f32| if a == 0.0 { b } else if b == 0.0 { a } else { a.min(b) };
        let quarter = std::f32::consts::FRAC_PI_2;
        let (corner_tr, corner_br) = (corner(top, right), corner(bottom, right));
        let (corner_bl, corner_tl) = (corner(bottom, left), corner(top, left));
        let until_tr = (size[0] - radii.top_left - radii.top_right) * top;
        let until_right = until_tr + radii.top_right * quarter * corner_tr;
        let until_br = until_right + (size[1] - radii.top_right - radii.bottom_right) * right;
        let until_bottom = until_br + radii.bottom_right * quarter * corner_br;
        let until_bl = until_bottom + (size[0] - radii.bottom_right - radii.bottom_left) * bottom;
        let until_left = until_bl + radii.bottom_left * quarter * corner_bl;
        let until_tl = until_left + (size[1] - radii.bottom_left - radii.top_left) * left;
        let max_t = until_tl + radii.top_left * quarter * corner_tl;
        let (on_right, on_bottom) = (from[0] >= 0.0, from[1] >= 0.0);
        let (t, velocity) = if near_corner {
            let arc = circle[1].atan2(circle[0]) * radius;
            match (on_right, on_bottom) {
                (true, false) => (until_right - arc * corner_tr, corner_tr),
                (true, true) => (until_br + arc * corner_br, corner_br),
                (false, true) => (until_left - arc * corner_bl, corner_bl),
                (false, false) => (until_tl + arc * corner_tl, corner_tl),
            }
        } else if horizontal {
            if on_bottom {
                (until_bl - (point[0] - radii.bottom_left) * bottom, bottom)
            } else {
                ((point[0] - radii.top_left) * top, top)
            }
        } else if on_right {
            (until_right + (point[1] - radii.top_right) * right, right)
        } else {
            (until_tl - (point[1] - radii.top_left) * left, left)
        };
        if max_t >= 1.0 { coverage(t, max_t / max_t.floor(), velocity) } else { 1.0 }
    }
}

/// The border over the fill, faded into the fill at its inner edge.
#[inline(always)]
fn mix_border(fill: Color, border: Color, share: f32) -> Color {
    if share == 0.0 {
        return fill;
    }
    let below = fill.a * (1.0 - border.a);
    let alpha = border.a + below;
    if alpha <= 0.0 {
        return Color { a: 0.0, ..fill };
    }
    unsafe {
        let sum = _mm_add_ps(
            _mm_mul_ps(border.bgr1, _mm_set1_ps(border.a / alpha)),
            _mm_mul_ps(fill.bgr1, _mm_set1_ps(below / alpha)),
        );
        // The fourth value stays 1: the two weights add up to 1.
        let step = _mm_mul_ps(_mm_sub_ps(sum, fill.bgr1), _mm_set1_ps(share));
        Color { bgr1: _mm_add_ps(fill.bgr1, step), a: lerp(fill.a, alpha, share) }
    }
}

struct ShadowPaint {
    shape: RoundedRect,
    sigma: f32,
    /// The blur along a row between the corners, from the pixel `profile_left`.
    /// Those rows differ only in their weight.
    profile: Vec<f32>,
    profile_left: i32,
    color: Color,
    /// The element that casts the shadow; CSS paints none under it (patch 12).
    element: Option<RoundedRect>,
}

impl ShadowPaint {
    fn new(shadow: &Shadow, rect: &PixelRect) -> Option<Self> {
        let color = Color::new(hsla_to_rgba(shadow.color));
        if color.a <= 0.0 {
            return None;
        }
        let shape = RoundedRect::new(&shadow.bounds, &shadow.corner_radii);
        let sigma = shadow.blur_radius.0;
        let element = &shadow.element_bounds.size;
        let mut profile = vec![0.0; (rect.right - rect.left) as usize];
        for (index, chunk) in profile.chunks_mut(4).enumerate() {
            let x = (rect.left + index as i32 * 4) as f32 + 0.5 - shape.center[0];
            chunk.copy_from_slice(&blur_along_row(x, shape.half[0], sigma)[..chunk.len()]);
        }
        Some(Self {
            shape,
            sigma,
            profile,
            profile_left: rect.left,
            color,
            element: (element.width.0 > 0.0 && element.height.0 > 0.0)
                .then(|| RoundedRect::new(&shadow.element_bounds, &shadow.element_radii)),
        })
    }

    fn paint(&self, canvas: &mut Canvas, rect: &PixelRect) {
        for y in rect.top..rect.bottom {
            let center_y = y as f32 + 0.5;
            let hidden = self.element.as_ref().map_or((rect.right, rect.right), |element| element.inside(center_y));
            let (start, end) = split(rect.left, rect.right, hidden);
            // The corner radius changes at the middle.
            let middle = (self.shape.center[0] - 0.5).ceil() as i32;
            for (left, right) in [(rect.left, start), (end, rect.right)] {
                let middle = middle.clamp(left, right);
                self.paint_half(canvas.span(y, left, middle), left, center_y, false);
                self.paint_half(canvas.span(y, middle, right), middle, center_y, true);
            }
        }
    }

    /// The shader's `shadow_fragment`: the exact blur along the row, and four
    /// samples of the blur across the rows.
    fn paint_half(&self, row: &mut [u32], left: i32, y: f32, right_half: bool) {
        if row.is_empty() {
            return;
        }
        let from_center = y - self.shape.center[1];
        let radius = self.shape.radius(right_half, from_center >= 0.0);
        let [half_width, half_height] = self.shape.half;
        let sigma = self.sigma;
        let low = from_center - half_height;
        let high = from_center + half_height;
        let start = (-3.0 * sigma).clamp(low, high);
        let step = ((3.0 * sigma).clamp(low, high) - start) / 4.0;
        // For each sample: its weight, and the half width of the shape there.
        let samples: [(f32, f32); 4] = std::array::from_fn(|index| {
            let offset = start + step * (index as f32 + 0.5);
            let gaussian = (-(offset * offset) / (2.0 * sigma * sigma)).exp()
                / ((2.0 * std::f32::consts::PI).sqrt() * sigma);
            let delta = (half_height - radius - (from_center - offset).abs()).min(0.0);
            let curved = half_width - radius + (radius * radius - delta * delta).max(0.0).sqrt();
            (gaussian * step, curved)
        });
        let straight = samples.iter().all(|&(_, curved)| curved == half_width);
        let total: f32 = samples.iter().map(|&(weight, _)| weight).sum();
        if total * self.color.a * ONE < 0.5 {
            return;
        }
        let profile = &self.profile[(left - self.profile_left) as usize..][..row.len()];
        let first = left as f32 + 0.5 - self.shape.center[0];
        // The element covers part of the pixels at its edge.
        let cut = self.element.as_ref().filter(|element| {
            (y - element.center[1]).abs() < element.half[1] + 0.5
        });
        for (chunk_index, chunk) in row.chunks_mut(4).enumerate() {
            let offset = first + (chunk_index * 4) as f32;
            unsafe {
                let mut alpha = _mm_setzero_ps();
                if straight {
                    let mut blur = [0.0f32; 4];
                    blur[..chunk.len()].copy_from_slice(&profile[chunk_index * 4..][..chunk.len()]);
                    alpha = _mm_mul_ps(_mm_loadu_ps(blur.as_ptr()), _mm_set1_ps(total));
                } else {
                    for &(weight, curved) in &samples {
                        let blur = blur_along_row(offset, curved, sigma);
                        alpha = _mm_add_ps(alpha, _mm_mul_ps(_mm_loadu_ps(blur.as_ptr()), _mm_set1_ps(weight)));
                    }
                }
                if let Some(element) = cut {
                    let x = offset + self.shape.center[0];
                    let near = (x + 1.5 - element.center[0]).abs() < element.half[0] + 2.5;
                    if near {
                        let outside: [f32; 4] =
                            std::array::from_fn(|index| saturate(element.distance(x + index as f32, y) + 0.5));
                        alpha = _mm_mul_ps(alpha, _mm_loadu_ps(outside.as_ptr()));
                    }
                }
                self.color.blend_four(chunk, alpha);
            }
        }
    }
}

/// How much of a bar from `-half_width` to `half_width` a blur leaves at `x`
/// and at the three pixels after it.
#[inline(always)]
fn blur_along_row(x: f32, half_width: f32, sigma: f32) -> [f32; 4] {
    unsafe {
        let x = _mm_add_ps(_mm_set1_ps(x), _mm_setr_ps(0.0, 1.0, 2.0, 3.0));
        let scale = _mm_set1_ps(std::f32::consts::FRAC_1_SQRT_2 / sigma);
        let edge = _mm_set1_ps(half_width);
        let upper = erf(_mm_mul_ps(_mm_add_ps(x, edge), scale));
        let lower = erf(_mm_mul_ps(_mm_sub_ps(x, edge), scale));
        std::mem::transmute(_mm_mul_ps(_mm_sub_ps(upper, lower), _mm_set1_ps(0.5)))
    }
}

/// The error function, near enough for a blur.
#[inline(always)]
unsafe fn erf(x: __m128) -> __m128 {
    unsafe {
        let sign_bit = _mm_set1_ps(-0.0);
        let a = _mm_andnot_ps(sign_bit, x);
        let poly = _mm_add_ps(_mm_set1_ps(0.230389), _mm_mul_ps(_mm_set1_ps(0.078108), _mm_mul_ps(a, a)));
        let poly = _mm_add_ps(_mm_set1_ps(0.278393), _mm_mul_ps(poly, a));
        let poly = _mm_add_ps(_mm_set1_ps(1.0), _mm_mul_ps(poly, a));
        let poly = _mm_mul_ps(poly, poly);
        let result = _mm_sub_ps(_mm_set1_ps(1.0), _mm_div_ps(_mm_set1_ps(1.0), _mm_mul_ps(poly, poly)));
        _mm_or_ps(result, _mm_and_ps(sign_bit, x))
    }
}

/// Skia's mask gamma for the coverage of a glyph (patch 23), as a table for each
/// of the eight luminances of the text color that Skia tells apart.
static MASK_GAMMA: LazyLock<Box<[[u8; 256]; 8]>> = LazyLock::new(|| {
    let luminance_of = |value: f32| if value <= 0.04045 { value / 12.92 } else { ((value + 0.055) / 1.055).powf(2.4) };
    let encode = |value: f32| if value <= 0.0031308 { value * 12.92 } else { 1.055 * value.powf(1.0 / 2.4) - 0.055 };
    let mut tables = Box::new([[0; 256]; 8]);
    for (index, table) in tables.iter_mut().enumerate() {
        let source = (index << 5 | index << 2 | index >> 1) as f32 / 255.0;
        let target = 1.0 - source;
        let (linear_source, linear_target) = (luminance_of(source), luminance_of(target));
        for (coverage, entry) in table.iter_mut().enumerate() {
            let raw = coverage as f32 / 255.0;
            // Chromium's text contrast on Windows is 1.
            let contrasted = raw + (1.0 - raw) * linear_target * raw;
            let result = if (source - target).abs() >= 1.0 / 256.0 {
                (encode(linear_source * contrasted + (1.0 - contrasted) * linear_target) - target) / (source - target)
            } else {
                contrasted
            };
            *entry = (saturate(result) * 255.0).round() as u8;
        }
    }
    tables
});

/// The pixel for each coverage of a glyph or an icon, in one color.
type CoverageTable = [Pixel; 256];

/// The coverage tables of one frame. Text has few colors.
#[derive(Default)]
pub(crate) struct CoverageTables {
    index: FxHashMap<[u32; 5], usize>,
    tables: Vec<CoverageTable>,
}

impl CoverageTables {
    pub fn clear(&mut self) {
        self.index.clear();
        self.tables.clear();
    }

    fn prepare(&mut self, sprite: &MonochromeSprite) -> usize {
        let color = sprite.color;
        let key = [color.h.to_bits(), color.s.to_bits(), color.l.to_bits(), color.a.to_bits(), sprite.pad];
        *self.index.entry(key).or_insert_with(|| {
            let rgba = hsla_to_rgba(color);
            // `pad` marks a glyph; an icon keeps its coverage.
            let gamma = (sprite.pad == 1).then(|| {
                let [r, g, b] = [rgba[0], rgba[1], rgba[2]].map(|v| (saturate(v) * 255.0).round() as usize);
                &MASK_GAMMA[(r * 54 + g * 183 + b * 19) >> 8 >> 5]
            });
            let color = Color::new(rgba);
            self.tables.push(std::array::from_fn(|coverage| {
                let coverage = gamma.map_or(coverage, |gamma| gamma[coverage] as usize);
                color.pixel(coverage as f32 / 255.0)
            }));
            self.tables.len() - 1
        })
    }
}

/// The pixels of an atlas tile.
#[derive(Clone, Copy)]
struct Texels<'a> {
    bytes: &'a [u8],
    width: usize,
    height: usize,
}

/// The two texels around a texture coordinate, and the weight of the second in
/// steps of 1/256, as in Direct3D. The coordinate stays inside the tile.
#[inline(always)]
fn texel_pair(coordinate: f32, size: usize) -> (usize, usize, f32) {
    let position = coordinate.clamp(0.5, size as f32 - 0.5) - 0.5;
    let weight = (position.fract() * 256.0 + 0.5).floor() / 256.0;
    let first = position as usize;
    (first, (first + 1).min(size - 1), weight)
}

enum MaskSampling {
    /// One texel for each pixel.
    Same,
    /// Four texels for each pixel (icons are rasterized at twice their size).
    Half,
    /// From a device position to a texture coordinate: `matrix * p + offset`.
    Free { matrix: [f32; 4], offset: [f32; 2] },
}

struct MaskPaint<'a> {
    origin: [i32; 2],
    texels: Texels<'a>,
    sampling: MaskSampling,
    table: &'a CoverageTable,
    glyph: bool,
    color: Color,
}

impl MaskPaint<'_> {
    fn paint(&self, canvas: &mut Canvas, rect: &PixelRect) {
        let Texels { bytes, width, height } = self.texels;
        for y in rect.top..rect.bottom {
            let row = canvas.span(y, rect.left, rect.right);
            match &self.sampling {
                MaskSampling::Same => {
                    let start = (y - self.origin[1]) as usize * width + (rect.left - self.origin[0]) as usize;
                    let coverage = &bytes[start..start + row.len()];
                    blend_row(row, |index| self.table[coverage[index] as usize]);
                }
                MaskSampling::Half => {
                    let start = (y - self.origin[1]) as usize * 2 * width + (rect.left - self.origin[0]) as usize * 2;
                    let upper = &bytes[start..start + row.len() * 2];
                    let lower = &bytes[start + width..start + width + row.len() * 2];
                    blend_row(row, |index| {
                        let sum = [upper[index * 2], upper[index * 2 + 1], lower[index * 2], lower[index * 2 + 1]]
                            .into_iter()
                            .map(u32::from)
                            .sum::<u32>();
                        if sum == 0 { 0 } else { self.color.pixel(sum as f32 / 1020.0) }
                    });
                }
                MaskSampling::Free { matrix, offset } => {
                    let center_y = y as f32 + 0.5;
                    blend_row(row, |index| {
                        let x = rect.left as f32 + index as f32 + 0.5;
                        let u = matrix[0] * x + matrix[1] * center_y + offset[0];
                        let v = matrix[2] * x + matrix[3] * center_y + offset[1];
                        if u < 0.0 || v < 0.0 || u >= width as f32 || v >= height as f32 {
                            return 0;
                        }
                        let ((x0, x1, across), (y0, y1, down)) = (texel_pair(u, width), texel_pair(v, height));
                        let texel = |x: usize, y: usize| bytes[y * width + x] as f32;
                        let coverage = lerp(
                            lerp(texel(x0, y0), texel(x1, y0), across),
                            lerp(texel(x0, y1), texel(x1, y1), across),
                            down,
                        );
                        if self.glyph {
                            self.table[(coverage + 0.5) as usize]
                        } else {
                            self.color.pixel(coverage / 255.0)
                        }
                    });
                }
            }
        }
    }
}

struct ImagePaint<'a> {
    shape: RoundedRect,
    texels: Texels<'a>,
    opacity: f32,
    grayscale: bool,
}

impl ImagePaint<'_> {
    fn paint(&self, canvas: &mut Canvas, rect: &PixelRect) {
        let Texels { bytes, width, height } = self.texels;
        let (texels, _) = bytes.as_chunks::<4>();
        let [half_width, half_height] = self.shape.half;
        let (left, top) = (self.shape.center[0] - half_width, self.shape.center[1] - half_height);
        let (scale_x, scale_y) = (width as f32 / (half_width * 2.0), height as f32 / (half_height * 2.0));
        for y in rect.top..rect.bottom {
            let center_y = y as f32 + 0.5;
            let (y0, y1, down) = texel_pair((center_y - top) * scale_y, height);
            let (upper, lower) = (&texels[y0 * width..][..width], &texels[y1 * width..][..width]);
            let (inside_start, inside_end) = self.shape.inside(center_y);
            blend_row(canvas.span(y, rect.left, rect.right), |index| {
                let pixel_x = rect.left + index as i32;
                let x = pixel_x as f32 + 0.5;
                let (x0, x1, across) = texel_pair((x - left) * scale_x, width);
                let [mut b, mut g, mut r, a] = unsafe {
                    let load = |texel: [u8; 4]| {
                        let zero = _mm_setzero_si128();
                        let bytes = _mm_cvtsi32_si128(i32::from_le_bytes(texel));
                        _mm_cvtepi32_ps(_mm_unpacklo_epi16(_mm_unpacklo_epi8(bytes, zero), zero))
                    };
                    let mix = |from: __m128, to: __m128, t: f32| {
                        _mm_add_ps(from, _mm_mul_ps(_mm_sub_ps(to, from), _mm_set1_ps(t)))
                    };
                    let color = mix(
                        mix(load(upper[x0]), load(upper[x1]), across),
                        mix(load(lower[x0]), load(lower[x1]), across),
                        down,
                    );
                    std::mem::transmute::<__m128, [f32; 4]>(_mm_mul_ps(color, _mm_set1_ps(1.0 / 255.0)))
                };
                if self.grayscale {
                    let gray = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                    (b, g, r) = (gray, gray, gray);
                }
                let coverage = if (inside_start..inside_end).contains(&pixel_x) {
                    1.0
                } else {
                    saturate(0.5 - self.shape.distance(x, center_y))
                };
                Color::new([r, g, b, a]).pixel(self.opacity * coverage)
            });
        }
    }
}

fn paint_underline(underline: &Underline, canvas: &mut Canvas, rect: &PixelRect) {
    let color = Color::new(hsla_to_rgba(underline.color));
    if underline.wavy == 0 {
        for y in rect.top..rect.bottom {
            blend_solid(canvas.span(y, rect.left, rect.right), color.pixel(1.0));
        }
        return;
    }
    let (thickness, height) = (underline.thickness.0, underline.bounds.size.height.0);
    let frequency = std::f32::consts::PI * 2.0 * thickness / height;
    let amplitude = thickness * 0.8 / height;
    for y in rect.top..rect.bottom {
        let down = (y as f32 + 0.5 - underline.bounds.origin.y.0) / height - 0.5;
        blend_row(canvas.span(y, rect.left, rect.right), |index| {
            let along = (rect.left as f32 + index as f32 + 0.5 - underline.bounds.origin.x.0) / height;
            let (sin, cos) = (along * frequency).sin_cos();
            let slope = cos * amplitude * frequency;
            let distance = (down - sin * amplitude) / (1.0 + slope * slope).sqrt() * height;
            color.pixel(saturate(0.5 - (distance.abs() - thickness * 0.5)))
        });
    }
}

/// A primitive of the scene, in paint order.
#[derive(Clone, Copy)]
pub(crate) enum Item<'a> {
    Shadow(&'a Shadow),
    Quad(&'a Quad),
    Underline(&'a Underline),
    Mask(&'a MonochromeSprite),
    Image(&'a PolychromeSprite),
}

impl Item<'_> {
    /// The pixels that the item can change.
    pub fn rect(&self) -> PixelRect {
        let (bounds, mask) = match self {
            Item::Shadow(shadow) => {
                (shadow.bounds.dilate(ScaledPixels(3.0 * shadow.blur_radius.0)), &shadow.content_mask)
            }
            Item::Quad(quad) => (quad.bounds, &quad.content_mask),
            Item::Underline(underline) => (underline.bounds, &underline.content_mask),
            Item::Mask(sprite) => (transformed_bounds(sprite), &sprite.content_mask),
            Item::Image(sprite) => (sprite.bounds, &sprite.content_mask),
        };
        PixelRect::covered_by(&bounds).intersect(&PixelRect::covered_by(&mask.bounds))
    }

    /// Identifies what the item paints: equal items paint equal pixels.
    pub fn hash(&self) -> u64 {
        let mut hash = Hash(0);
        match self {
            Item::Shadow(shadow) => {
                hash.add(1, 0);
                hash.bounds(&shadow.bounds);
                hash.bounds(&shadow.element_bounds);
                hash.bounds(&shadow.content_mask.bounds);
                hash.corners(&shadow.corner_radii);
                hash.corners(&shadow.element_radii);
                hash.color(&shadow.color);
                hash.add(shadow.blur_radius.0.to_bits(), 0);
            }
            Item::Quad(quad) => {
                hash.add(2, quad.border_style as u32);
                hash.bounds(&quad.bounds);
                hash.bounds(&quad.content_mask.bounds);
                hash.color(&quad.background.solid);
                hash.add(quad.background.tag as u32, quad.background.color_space as u32);
                if !matches!(quad.background.tag, BackgroundTag::Solid) {
                    let [from, to] = &quad.background.colors;
                    hash.color(&from.color);
                    hash.color(&to.color);
                    hash.add(from.percentage.to_bits(), to.percentage.to_bits());
                    hash.add(quad.background.gradient_angle_or_pattern_height.to_bits(), 0);
                }
                hash.color(&quad.border_color);
                hash.corners(&quad.corner_radii);
                let widths = &quad.border_widths;
                hash.add(widths.top.0.to_bits(), widths.right.0.to_bits());
                hash.add(widths.bottom.0.to_bits(), widths.left.0.to_bits());
            }
            Item::Underline(underline) => {
                hash.add(3, underline.wavy);
                hash.bounds(&underline.bounds);
                hash.bounds(&underline.content_mask.bounds);
                hash.color(&underline.color);
                hash.add(underline.thickness.0.to_bits(), 0);
            }
            Item::Mask(sprite) => {
                hash.add(4 + (sprite.pad << 8), sprite.tile.tile_id.0);
                hash.bounds(&sprite.bounds);
                hash.bounds(&sprite.content_mask.bounds);
                hash.color(&sprite.color);
                let [[a, b], [c, d]] = sprite.transformation.rotation_scale;
                let [x, y] = sprite.transformation.translation;
                hash.add(a.to_bits(), b.to_bits());
                hash.add(c.to_bits(), d.to_bits());
                hash.add(x.to_bits(), y.to_bits());
            }
            Item::Image(sprite) => {
                hash.add(5 + ((sprite.grayscale as u32) << 8), sprite.tile.tile_id.0);
                hash.bounds(&sprite.bounds);
                hash.bounds(&sprite.content_mask.bounds);
                hash.corners(&sprite.corner_radii);
                hash.add(sprite.opacity.to_bits(), 0);
            }
        }
        hash.0
    }

    /// Makes the color tables that `Paint::new` reads.
    pub fn prepare(&self, gradients: &mut GradientTables, coverages: &mut CoverageTables) -> usize {
        match self {
            Item::Quad(quad) => gradients.prepare(&quad.background),
            Item::Mask(sprite) => return coverages.prepare(sprite),
            _ => {}
        }
        0
    }
}

/// A hash of 32-bit values, for the comparison of two frames.
pub(crate) struct Hash(pub u64);

impl Hash {
    #[inline(always)]
    pub fn add(&mut self, first: u32, second: u32) {
        let value = first as u64 | (second as u64) << 32;
        self.0 = (self.0.rotate_left(23) ^ value).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 ^= self.0 >> 32;
    }

    fn bounds(&mut self, bounds: &Bounds<ScaledPixels>) {
        self.add(bounds.origin.x.0.to_bits(), bounds.origin.y.0.to_bits());
        self.add(bounds.size.width.0.to_bits(), bounds.size.height.0.to_bits());
    }

    fn corners(&mut self, corners: &Corners<ScaledPixels>) {
        self.add(corners.top_left.0.to_bits(), corners.top_right.0.to_bits());
        self.add(corners.bottom_left.0.to_bits(), corners.bottom_right.0.to_bits());
    }

    fn color(&mut self, color: &Hsla) {
        self.add(color.h.to_bits(), color.s.to_bits());
        self.add(color.l.to_bits(), color.a.to_bits());
    }
}

fn transformed_bounds(sprite: &MonochromeSprite) -> Bounds<ScaledPixels> {
    if sprite.transformation == crate::TransformationMatrix::unit() {
        return sprite.bounds;
    }
    let [[a, b], [c, d]] = sprite.transformation.rotation_scale;
    let [x, y] = sprite.transformation.translation;
    let (left, top) = (sprite.bounds.origin.x.0, sprite.bounds.origin.y.0);
    let (right, bottom) = (left + sprite.bounds.size.width.0, top + sprite.bounds.size.height.0);
    let corners = [(left, top), (right, top), (left, bottom), (right, bottom)]
        .map(|(px, py)| (a * px + b * py + x, c * px + d * py + y));
    let min = corners.iter().fold((f32::MAX, f32::MAX), |min, p| (min.0.min(p.0), min.1.min(p.1)));
    let max = corners.iter().fold((f32::MIN, f32::MIN), |max, p| (max.0.max(p.0), max.1.max(p.1)));
    Bounds {
        origin: crate::point(ScaledPixels(min.0), ScaledPixels(min.1)),
        size: crate::size(ScaledPixels(max.0 - min.0), ScaledPixels(max.1 - min.1)),
    }
}

enum Shape<'a> {
    Shadow(ShadowPaint),
    Quad(QuadPaint<'a>),
    Underline(&'a Underline),
    Mask(MaskPaint<'a>),
    Image(ImagePaint<'a>),
}

/// An item, ready to paint any part of itself.
pub(crate) struct Paint<'a> {
    rect: PixelRect,
    /// The part that shows only this item.
    opaque: PixelRect,
    shape: Shape<'a>,
}

impl<'a> Paint<'a> {
    /// `texels` gives the pixels of an atlas tile, and `table` is what
    /// `Item::prepare` returned. `None` when the item paints nothing.
    pub fn new(
        item: Item<'a>,
        rect: PixelRect,
        table: usize,
        gradients: &'a GradientTables,
        coverages: &'a CoverageTables,
        texels: impl Fn(&AtlasTile) -> Option<&'a [u8]>,
    ) -> Option<Self> {
        let texels = |tile: &AtlasTile, bytes_per_pixel: usize| {
            let (width, height) = (tile.bounds.size.width.0 as usize, tile.bounds.size.height.0 as usize);
            let bytes = texels(tile)?;
            (width > 0 && height > 0 && bytes.len() >= width * height * bytes_per_pixel)
                .then_some(Texels { bytes, width, height })
        };
        let mut opaque = PixelRect::default();
        let shape = match item {
            Item::Shadow(shadow) => Shape::Shadow(ShadowPaint::new(shadow, &rect)?),
            Item::Quad(quad) => {
                let paint = QuadPaint::new(quad, gradients)?;
                let whole = PixelRect::covered_by(&quad.bounds);
                opaque = paint.opaque_inside(&whole).intersect(&rect);
                Shape::Quad(paint)
            }
            Item::Underline(underline) => Shape::Underline(underline),
            Item::Mask(sprite) => {
                let texels = texels(&sprite.tile, 1)?;
                Shape::Mask(MaskPaint {
                    origin: [sprite.bounds.origin.x.0 as i32, sprite.bounds.origin.y.0 as i32],
                    sampling: mask_sampling(sprite, &texels)?,
                    texels,
                    table: &coverages.tables[table],
                    glyph: sprite.pad == 1,
                    color: Color::new(hsla_to_rgba(sprite.color)),
                })
            }
            Item::Image(sprite) => Shape::Image(ImagePaint {
                shape: RoundedRect::new(&sprite.bounds, &sprite.corner_radii),
                texels: texels(&sprite.tile, 4)?,
                opacity: sprite.opacity,
                grayscale: sprite.grayscale,
            }),
        };
        Some(Self { rect, opaque, shape })
    }

    pub fn hides(&self, clip: &PixelRect) -> bool {
        self.opaque.contains(clip)
    }

    /// Whether the item can change a row of tiles.
    pub fn touches_rows(&self, top: i32, bottom: i32) -> bool {
        self.rect.top < bottom && self.rect.bottom > top
    }

    pub fn paint(&self, canvas: &mut Canvas, clip: &PixelRect) {
        let rect = self.rect.intersect(clip);
        if rect.is_empty() {
            return;
        }
        match &self.shape {
            Shape::Shadow(shadow) => shadow.paint(canvas, &rect),
            Shape::Quad(quad) => quad.paint(canvas, &rect),
            Shape::Underline(underline) => paint_underline(underline, canvas, &rect),
            Shape::Mask(mask) => mask.paint(canvas, &rect),
            Shape::Image(image) => image.paint(canvas, &rect),
        }
    }
}

fn mask_sampling(sprite: &MonochromeSprite, texels: &Texels) -> Option<MaskSampling> {
    let (origin, size) = (sprite.bounds.origin, sprite.bounds.size);
    let (texel_width, texel_height) = (texels.width as f32, texels.height as f32);
    if sprite.transformation == crate::TransformationMatrix::unit()
        && origin.x.0.fract() == 0.0
        && origin.y.0.fract() == 0.0
    {
        if size.width.0 == texel_width && size.height.0 == texel_height {
            return Some(MaskSampling::Same);
        }
        if size.width.0 * 2.0 == texel_width && size.height.0 * 2.0 == texel_height {
            return Some(MaskSampling::Half);
        }
    }
    let [[a, b], [c, d]] = sprite.transformation.rotation_scale;
    let [x, y] = sprite.transformation.translation;
    let determinant = a * d - b * c;
    if determinant == 0.0 || size.width.0 <= 0.0 || size.height.0 <= 0.0 {
        return None;
    }
    let (scale_x, scale_y) = (texel_width / size.width.0, texel_height / size.height.0);
    let matrix = [
        d / determinant * scale_x,
        -b / determinant * scale_x,
        -c / determinant * scale_y,
        a / determinant * scale_y,
    ];
    let offset = [
        -(matrix[0] * x + matrix[1] * y) - origin.x.0 * scale_x,
        -(matrix[2] * x + matrix[3] * y) - origin.y.0 * scale_y,
    ];
    Some(MaskSampling::Free { matrix, offset })
}
