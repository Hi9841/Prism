//! Embeds every icon under `assets/` into the crate as a sorted `(path, bytes)` table that the GPUI asset source
//! serves. An SVG file becomes GPUI's stroke icon format (`vendor/gpui/src/svg_renderer.rs`): the app has no SVG
//! parser. An icon that this format cannot hold stops the build.

use std::path::{Path, PathBuf};

use usvg::tiny_skia_path::{PathSegment, Point};

fn collect(dir: &Path, root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, root, out);
        } else {
            out.push(path.strip_prefix(root).expect("under root").to_path_buf());
        }
    }
}

/// `ICON_EDGE` in `svg_renderer.rs`.
const ICON_EDGE: f32 = 24.0;

/// The paths of an icon and their stroke width, which all of them share.
struct Strokes {
    /// From the size of the SVG file to `ICON_EDGE`.
    scale: f32,
    width: Option<f32>,
    commands: Vec<u8>,
}

impl Strokes {
    fn number(value: f32) -> [u8; 2] {
        let units = (value * 1024.0).round();
        assert!(units.abs() <= f32::from(i16::MAX), "{value} is outside of the icon");
        (units as i16).to_le_bytes()
    }

    fn command(&mut self, command: u8, points: &[Point]) {
        self.commands.push(command);
        for point in points {
            self.commands.extend(Self::number(point.x));
            self.commands.extend(Self::number(point.y));
        }
    }

    fn add(&mut self, group: &usvg::Group) {
        for node in group.children() {
            let path = match node {
                usvg::Node::Group(group) => {
                    assert!(group.opacity().get() == 1.0, "a group with opacity");
                    self.add(group);
                    continue;
                }
                usvg::Node::Path(path) => path,
                _ => panic!("only paths"),
            };
            let stroke = path.stroke().expect("only strokes");
            assert!(path.fill().is_none(), "a fill");
            // A file whose width is not that of its viewBox has a transform.
            let transform = path.abs_transform().post_scale(self.scale, self.scale);
            assert!(transform.sx == transform.sy && !transform.has_skew(), "a rotated or skewed path");
            let data = path.data().clone().transform(transform).expect("a path with a size");
            assert!(stroke.opacity().get() == 1.0 && stroke.dasharray().is_none(), "a transparent or dashed stroke");
            assert!(
                stroke.linecap() == usvg::LineCap::Round && stroke.linejoin() == usvg::LineJoin::Round,
                "only round caps and joins"
            );
            let width = stroke.width().get() * transform.sx;
            assert!(*self.width.get_or_insert(width) == width, "more than one stroke width");
            let (mut start, mut at) = (Point::zero(), Point::zero());
            for segment in data.segments() {
                match segment {
                    PathSegment::MoveTo(to) => {
                        self.command(0, &[to]);
                        (start, at) = (to, to);
                    }
                    PathSegment::LineTo(to) => {
                        self.command(1, &[to]);
                        at = to;
                    }
                    PathSegment::QuadTo(control, to) => {
                        let toward = |from: Point| {
                            Point::from_xy(from.x + (control.x - from.x) * 2.0 / 3.0, from.y + (control.y - from.y) * 2.0 / 3.0)
                        };
                        self.command(2, &[toward(at), toward(to), to]);
                        at = to;
                    }
                    PathSegment::CubicTo(first, second, to) => {
                        self.command(2, &[first, second, to]);
                        at = to;
                    }
                    PathSegment::Close => {
                        self.command(1, &[start]);
                        at = start;
                    }
                }
            }
        }
    }
}

fn stroke_icon(svg: &[u8]) -> Vec<u8> {
    let tree = usvg::Tree::from_data(svg, &usvg::Options::default()).expect("an SVG file");
    assert!(tree.size().width() == tree.size().height(), "not square");
    let mut strokes = Strokes { scale: ICON_EDGE / tree.size().width(), width: None, commands: Vec::new() };
    strokes.add(tree.root());
    let mut icon = Strokes::number(strokes.width.expect("no path")).to_vec();
    icon.extend(strokes.commands);
    icon
}

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir")).join("assets");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut files = Vec::new();
    collect(&root, &root, &mut files);
    files.sort();
    let mut code = String::from("pub static ASSETS: &[(&str, &[u8])] = &[\n");
    for file in files {
        let key = file.to_string_lossy().replace('\\', "/");
        assert!(key.ends_with(".svg"), "assets/{key}: only SVG icons");
        let icon = stroke_icon(&std::fs::read(root.join(&file)).expect("read an icon"));
        code.push_str(&format!("    ({key:?}, &{icon:?}),\n"));
    }
    code.push_str("];\n");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("out dir")).join("assets.rs");
    std::fs::write(out, code).expect("write asset table");
}
