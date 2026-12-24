use crate::{AssetSource, DevicePixels, IsZero, Result, SharedString, Size};
use std::{hash::Hash, sync::Arc};

/// Icons render at twice their size, and the linear sampler scales them down: a rotated or scaled icon stays smooth.
pub const SMOOTH_SVG_SCALE_FACTOR: f32 = 2.;

/// The edge of the square that the points of a stroke icon are in (the `viewBox` of the SVG).
const ICON_EDGE: f32 = 24.;
/// The points of a stroke icon are multiples of 1/1024.
const ICON_UNIT: f32 = 1. / 1024.;
/// How far a flattened curve can be from the curve, in pixels.
const FLATNESS: f32 = 0.05;

#[derive(Clone, PartialEq, Hash, Eq)]
pub(crate) struct RenderSvgParams {
    pub(crate) path: SharedString,
    pub(crate) size: Size<DevicePixels>,
}

/// Draws the app's icons as alpha masks.
///
/// An icon is a stroke with round caps and round joins. The app's build script turns the SVG files into this format,
/// so no SVG parser and no general rasterizer is in the app. All numbers are `i16` (LE) in units of 1/1024:
/// the stroke width, then one record for each path command, a byte (`0` move, `1` line, `2` cubic curve) and its
/// 1, 1 or 3 points.
#[derive(Clone)]
pub struct SvgRenderer {
    asset_source: Arc<dyn AssetSource>,
}

impl SvgRenderer {
    pub fn new(asset_source: Arc<dyn AssetSource>) -> Self {
        Self { asset_source }
    }

    pub(crate) fn render(
        &self,
        params: &RenderSvgParams,
    ) -> Result<Option<(Size<DevicePixels>, Vec<u8>)>> {
        anyhow::ensure!(!params.size.is_zero(), "can't render at a zero size");
        let Some(bytes) = self.asset_source.load(&params.path)? else {
            return Ok(None);
        };
        let edge = params.size.width;
        let mask = render_stroke_icon(&bytes, edge.0 as usize)
            .ok_or_else(|| anyhow::anyhow!("{} is not a stroke icon", params.path))?;
        Ok(Some((Size::new(edge, edge), mask)))
    }
}

/// The alpha mask of a stroke icon (`SvgRenderer` has the format), `edge` x `edge` pixels; `None` when the bytes are
/// not a stroke icon.
pub fn render_stroke_icon(mut bytes: &[u8], edge: usize) -> Option<Vec<u8>> {
    let scale = edge as f32 / ICON_EDGE;
    let number = |bytes: &mut &[u8]| {
        let (value, rest) = bytes.split_first_chunk::<2>()?;
        *bytes = rest;
        Some(i16::from_le_bytes(*value) as f32 * ICON_UNIT * scale)
    };
    let mut mask = Mask {
        edge,
        radius: number(&mut bytes)? / 2.,
        alpha: vec![0; edge * edge],
    };
    let mut at = [0.; 2];
    while let Some((&command, rest)) = bytes.split_first() {
        bytes = rest;
        let mut point = || Some([number(&mut bytes)?, number(&mut bytes)?]);
        let start = at;
        match command {
            0 => at = point()?,
            1 => {
                at = point()?;
                mask.stroke(start, at);
            }
            2 => {
                let (b, c, d) = (point()?, point()?, point()?);
                at = d;
                // Wang's formula: the steps that keep the lines within `FLATNESS` of a cubic curve.
                let bend = |p: [f32; 2], q: [f32; 2], r: [f32; 2]| {
                    (p[0] - 2. * q[0] + r[0]).hypot(p[1] - 2. * q[1] + r[1])
                };
                let steps = (0.75 * bend(start, b, c).max(bend(b, c, d)) / FLATNESS)
                    .sqrt()
                    .ceil()
                    .max(1.);
                let mut from = start;
                for step in 1..=steps as usize {
                    let t = step as f32 / steps;
                    let s = 1. - t;
                    let to = [0, 1].map(|i| {
                        s * s * s * start[i]
                            + 3. * s * s * t * b[i]
                            + 3. * s * t * t * c[i]
                            + t * t * t * d[i]
                    });
                    mask.stroke(from, to);
                    from = to;
                }
            }
            _ => return None,
        }
    }
    Some(mask.alpha)
}

struct Mask {
    edge: usize,
    radius: f32,
    alpha: Vec<u8>,
}

impl Mask {
    /// Adds a line with round ends. A pixel takes the largest coverage of all lines, so where the lines of a path meet
    /// there is no seam.
    fn stroke(&mut self, a: [f32; 2], b: [f32; 2]) {
        let reach = self.radius + 1.;
        // The pixels between two points of one axis, and those that the stroke around them can touch.
        let edge = self.edge;
        let around = |p: f32, q: f32| {
            let from = (p.min(q) - reach).max(0.) as usize;
            let to = (p.max(q) + reach).max(0.) as usize + 1;
            from..to.min(edge)
        };
        // A pixel's center is at most half a diagonal from its corners: farther than this the pixel is empty or full.
        let half_diagonal = std::f32::consts::FRAC_1_SQRT_2;
        let outside = (self.radius + half_diagonal).powi(2);
        let inside = match self.radius - half_diagonal {
            reach if reach > 0. => reach * reach,
            _ => -1.,
        };
        let line = [b[0] - a[0], b[1] - a[1]];
        let length_squared = line[0] * line[0] + line[1] * line[1];
        for y in around(a[1], b[1]) {
            let from_top = y as f32 + 0.5 - a[1];
            // Only this part of the line is close enough to the row.
            let x_at = |rows: f32| {
                a[0] + line[0]
                    * if line[1] == 0. {
                        rows.signum()
                    } else {
                        rows / line[1]
                    }
                    .clamp(0., 1.)
            };
            let row = &mut self.alpha[y * edge..][..edge];
            for x in around(x_at(from_top - reach), x_at(from_top + reach)) {
                if row[x] == 255 {
                    continue;
                }
                let from_start = [x as f32 + 0.5 - a[0], from_top];
                let along = if length_squared > 0. {
                    ((from_start[0] * line[0] + from_start[1] * line[1]) / length_squared)
                        .clamp(0., 1.)
                } else {
                    0.
                };
                let (dx, dy) = (
                    from_start[0] - line[0] * along,
                    from_start[1] - line[1] * along,
                );
                let distance_squared = dx * dx + dy * dy;
                if distance_squared >= outside {
                    continue;
                }
                if distance_squared <= inside {
                    row[x] = 255;
                    continue;
                }
                let distance = distance_squared.sqrt();
                let normal = if distance > 0. {
                    [dx / distance, dy / distance]
                } else {
                    [1., 0.]
                };
                // Inside the near edge, minus what is outside the far edge (a stroke thinner than a pixel).
                let coverage = half_plane_coverage(self.radius - distance, normal)
                    + half_plane_coverage(self.radius + distance, normal)
                    - 1.;
                row[x] = row[x].max((coverage * 255. + 0.5) as u8);
            }
        }
    }
}

/// How much of a pixel is inside a straight edge: `inside` is the distance from the pixel's center to the edge (negative
/// when the center is outside), `normal` the direction of the edge's normal.
fn half_plane_coverage(inside: f32, normal: [f32; 2]) -> f32 {
    let (long, short) = {
        let (x, y) = (normal[0].abs(), normal[1].abs());
        (x.max(y), x.min(y))
    };
    let reach = (long + short) / 2.;
    let depth = inside.abs();
    let half = if depth >= reach {
        0.5
    } else if depth <= (long - short) / 2. {
        depth / long
    } else {
        // Only a corner of the pixel is on the other side.
        let corner = reach - depth;
        0.5 - corner * corner / (2. * long * short)
    };
    if inside < 0. { 0.5 - half } else { 0.5 + half }
}
