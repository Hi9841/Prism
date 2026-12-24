//! Hebrew and Arabic names (GPUI patch 48): where GPUI puts the glyphs, the caret, a click and a selection, against
//! the hit tests of DirectWrite for the same text. It opens no window.

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{Application, Hsla, LineLayout, Pixels, ShapedRun, TextRun, WindowTextSystem, font, px};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::DirectWrite::*;
use windows::core::{BOOL, Error, HSTRING, IUnknown, Ref, Result, implement, w};

const FONT: &str = "Segoe UI";
const SIZE: f32 = 14.0;
/// GPUI asks only for kerning, DirectWrite adds its default features: a rounding error stays between them.
const NEAR: f32 = 0.06;

const HEBREW: &str = "שלום עולם";
const HEBREW_MARKS: &str = "תַּלְמִיד חָכָם";
const ARABIC: &str = "تقرير المبيعات";
const ARABIC_MARKS: &str = "مُحَمَّدٌ كِتَابٌ";
const NAMES: &[&str] = &[
    HEBREW,
    HEBREW_MARKS,
    ARABIC,
    ARABIC_MARKS,
    "ש",
    "דוח 2026 final.pdf",
    "report דוח (1).docx",
    "דוח 12 מתוך 345",
    "(דוח)",
    "[דוח] (סופי)",
    "תקציב.xlsx",
    "تقرير 2026 (نهائي).pdf",
    "الميزانية ٢٠٢٦.xlsx",
    "abc שלום def عربي 12",
    "לא لا לא",
];
const LEFT_TO_RIGHT: &[&str] = &["report.pdf", "Zürich 報告 😀 12", "٢٠٢٦", ""];

/// The same text laid out by DirectWrite.
struct Oracle {
    factory: IDWriteFactory,
    layout: IDWriteTextLayout,
    /// The utf-8 index of each utf-16 unit, and of the end.
    utf8: Vec<usize>,
}

impl Oracle {
    fn new(text: &str) -> Self {
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut utf8 = Vec::new();
        for (index, ch) in text.char_indices() {
            utf8.extend(std::iter::repeat_n(index, ch.len_utf16()));
        }
        utf8.push(text.len());
        let factory: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }.unwrap();
        let layout = unsafe {
            let format = factory
                .CreateTextFormat(
                    &HSTRING::from(FONT),
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    SIZE,
                    w!("en-us"),
                )
                .unwrap();
            factory.CreateTextLayout(&wide, &format, 1e6, 1e6).unwrap()
        };
        Self { factory, layout, utf8 }
    }

    fn utf16(&self, index: usize) -> u32 {
        self.utf8.iter().position(|&utf8| utf8 == index).unwrap() as u32
    }

    /// The caret before the character at `index`; at the end of the text, after the last one.
    fn caret(&self, index: usize) -> f32 {
        let (mut x, mut y, mut metrics) = (0.0, 0.0, DWRITE_HIT_TEST_METRICS::default());
        let at_end = index == *self.utf8.last().unwrap();
        let position = self.utf16(index) - at_end as u32;
        unsafe { self.layout.HitTestTextPosition(position, at_end, &mut x, &mut y, &mut metrics) }.unwrap();
        x
    }

    /// The index that a click at `x` gives.
    fn click(&self, x: f32) -> usize {
        let (mut trailing, mut inside) = (BOOL(0), BOOL(0));
        let mut metrics = DWRITE_HIT_TEST_METRICS::default();
        unsafe { self.layout.HitTestPoint(x, SIZE / 2.0, &mut trailing, &mut inside, &mut metrics) }.unwrap();
        self.utf8[(metrics.textPosition + if trailing.as_bool() { metrics.length } else { 0 }) as usize]
    }

    /// The largest difference of a pixel (0 to 255) in each run between the line of GPUI and this one.
    fn compare(&self, line: &LineLayout) -> Vec<u8> {
        let differences = Rc::default();
        let compare = Compare {
            factory: self.factory.clone(),
            runs: line.runs.clone(),
            differences: Rc::clone(&differences),
        };
        unsafe { self.layout.Draw(None, &IDWriteTextRenderer::from(compare), 0.0, 0.0) }.unwrap();
        differences.take()
    }

    fn selection(&self, range: Range<usize>) -> Vec<Range<f32>> {
        let (start, end) = (self.utf16(range.start), self.utf16(range.end));
        let (mut parts, mut count) = (vec![DWRITE_HIT_TEST_METRICS::default(); 32], 0);
        unsafe { self.layout.HitTestTextRange(start, end - start, 0.0, 0.0, Some(&mut parts), &mut count) }.unwrap();
        let mut spans: Vec<Range<f32>> =
            parts[..count as usize].iter().map(|part| part.left..part.left + part.width).collect();
        spans.sort_by(|a, b| a.start.total_cmp(&b.start));
        let mut merged: Vec<Range<f32>> = Vec::new();
        for span in spans.into_iter().filter(|span| span.end > span.start) {
            match merged.last_mut() {
                Some(last) if span.start - last.end < NEAR => last.end = last.end.max(span.end),
                _ => merged.push(span),
            }
        }
        merged
    }
}

/// Draws each run of a layout twice, as DirectWrite does it and glyph by glyph where GPUI has the glyphs, and keeps
/// the largest difference of a pixel for each run.
#[implement(IDWriteTextRenderer)]
struct Compare {
    factory: IDWriteFactory,
    runs: Vec<ShapedRun>,
    differences: Rc<RefCell<Vec<u8>>>,
}

const TEXTURE: RECT = RECT { left: -20, top: -60, right: 1200, bottom: 40 };

impl Compare_Impl {
    /// The coverage of each pixel at three times the size (and three times more in a row, for ClearType).
    fn draw(&self, run: &DWRITE_GLYPH_RUN, x: f32, y: f32) -> Result<Vec<u8>> {
        let mut pixels = vec![0; ((TEXTURE.right - TEXTURE.left) * (TEXTURE.bottom - TEXTURE.top) * 3) as usize];
        unsafe {
            let analysis = self.factory.CreateGlyphRunAnalysis(
                run,
                3.0,
                None,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                DWRITE_MEASURING_MODE_NATURAL,
                x,
                y,
            )?;
            analysis.CreateAlphaTexture(DWRITE_TEXTURE_CLEARTYPE_3x1, &TEXTURE, &mut pixels)?;
        }
        Ok(pixels)
    }
}

#[allow(non_snake_case)]
impl IDWriteTextRenderer_Impl for Compare_Impl {
    fn DrawGlyphRun(
        &self,
        _: *const c_void,
        x: f32,
        _: f32,
        _: DWRITE_MEASURING_MODE,
        run: *const DWRITE_GLYPH_RUN,
        _: *const DWRITE_GLYPH_RUN_DESCRIPTION,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        let run = unsafe { &*run };
        let glyphs = self.runs.get(self.differences.borrow().len()).map(|run| &run.glyphs);
        let glyphs = glyphs.filter(|glyphs| glyphs.len() == run.glyphCount as usize).ok_or_else(Error::empty)?;
        let expected = self.draw(run, x, 0.0)?;
        let mut drawn = vec![0u8; expected.len()];
        for (at, glyph) in glyphs.iter().enumerate() {
            let one = DWRITE_GLYPH_RUN {
                fontFace: ManuallyDrop::new((*run.fontFace).clone()),
                fontEmSize: run.fontEmSize,
                glyphCount: 1,
                glyphIndices: unsafe { run.glyphIndices.add(at) },
                ..Default::default()
            };
            let pixels = self.draw(&one, glyph.position.x.into(), glyph.position.y.into());
            drop(ManuallyDrop::into_inner(one.fontFace));
            drawn.iter_mut().zip(pixels?).for_each(|(sum, pixel)| *sum = sum.saturating_add(pixel));
        }
        let difference = expected.iter().zip(&drawn).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        self.differences.borrow_mut().push(difference);
        Ok(())
    }

    fn DrawUnderline(&self, _: *const c_void, _: f32, _: f32, _: *const DWRITE_UNDERLINE, _: Ref<IUnknown>) -> Result<()> {
        Ok(())
    }

    fn DrawStrikethrough(
        &self,
        _: *const c_void,
        _: f32,
        _: f32,
        _: *const DWRITE_STRIKETHROUGH,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        Ok(())
    }

    fn DrawInlineObject(
        &self,
        _: *const c_void,
        _: f32,
        _: f32,
        _: Ref<IDWriteInlineObject>,
        _: BOOL,
        _: BOOL,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        Ok(())
    }
}

#[allow(non_snake_case)]
impl IDWritePixelSnapping_Impl for Compare_Impl {
    fn IsPixelSnappingDisabled(&self, _: *const c_void) -> Result<BOOL> {
        Ok(BOOL(1))
    }

    fn GetCurrentTransform(&self, _: *const c_void, transform: *mut DWRITE_MATRIX) -> Result<()> {
        unsafe { *transform = DWRITE_MATRIX { m11: 1.0, m22: 1.0, ..Default::default() } };
        Ok(())
    }

    fn GetPixelsPerDip(&self, _: *const c_void) -> Result<f32> {
        Ok(1.0)
    }
}

fn with_text_system(test: impl FnOnce(&WindowTextSystem) + 'static) {
    Application::new().run(move |cx| {
        test(&WindowTextSystem::new(cx.text_system().clone()));
        cx.quit();
    });
}

fn style(text: &str) -> TextRun {
    TextRun {
        len: text.len(),
        font: font(FONT),
        color: Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

fn run(test: impl FnOnce(&dyn Fn(&str) -> Arc<LineLayout>) + 'static) {
    with_text_system(|text_system| test(&|text| text_system.layout_line(text, px(SIZE), &[style(text)], None)));
}

/// The places where the caret can be: DirectWrite does not stop inside a cluster either.
fn stops(line: &LineLayout) -> Vec<usize> {
    let mut stops: Vec<usize> = line.bidi_clusters.iter().map(|cluster| cluster.range.start).collect();
    stops.push(line.len);
    stops.sort();
    stops.dedup();
    stops
}

fn near(a: Pixels, b: f32) -> bool {
    (f32::from(a) - b).abs() < NEAR
}

#[test]
fn right_to_left_text_is_where_directwrite_has_it() {
    run(|layout| {
        for text in NAMES {
            let (line, oracle) = (layout(text), Oracle::new(text));
            assert!(!line.bidi_clusters.is_empty(), "{text}");

            let differences = oracle.compare(&line);
            assert_eq!(differences.len(), line.runs.len(), "{text}");
            // The edges of joined Arabic letters overlap: there, the sum is not the drawing of the whole run.
            assert!(differences.iter().all(|&difference| difference < 32), "pixels of {text:?}: {differences:?}");

            for index in stops(&line) {
                let (x, expected) = (line.x_for_index(index), oracle.caret(index));
                assert!(near(x, expected), "caret of {text:?} at {index}: {x:?}, DirectWrite {expected}");
            }
            for cluster in line.bidi_clusters.iter().filter(|cluster| cluster.right - cluster.left > px(0.5)) {
                for part in [0.2, 0.8] {
                    let x = cluster.left + (cluster.right - cluster.left) * part;
                    let expected = oracle.click(f32::from(x));
                    assert_eq!(line.closest_index_for_x(x), expected, "click on {text:?} at {x:?}");
                }
            }
            let stops = stops(&line);
            for (at, &start) in stops.iter().enumerate() {
                for &end in &stops[at + 1..] {
                    let (spans, expected) = (line.spans_for_range(start..end), oracle.selection(start..end));
                    let spans: Vec<_> = spans.iter().filter(|span| span.end - span.start > px(NEAR)).collect();
                    assert_eq!(spans.len(), expected.len(), "{text:?} {start}..{end}: {spans:?}, DirectWrite {expected:?}");
                    for (span, expected) in spans.iter().zip(&expected) {
                        let same = near(span.start, expected.start) && near(span.end, expected.end);
                        assert!(same, "{text:?} {start}..{end}: {span:?}, DirectWrite {expected:?}");
                    }
                }
            }
        }
    });
}

#[test]
fn the_arrow_keys_cross_the_line_the_way_they_point() {
    run(|layout| {
        for text in NAMES {
            let line = layout(text);
            // Every place that the caret can have, from left to right.
            let mut places: Vec<Pixels> = stops(&line).iter().map(|&index| line.x_for_index(index)).collect();
            places.sort();
            places.dedup_by(|a, b| near(*a, f32::from(*b)));
            for to_the_right in [true, false] {
                if !to_the_right {
                    places.reverse();
                }
                let first = *stops(&line).iter().find(|&&index| line.x_for_index(index) == places[0]).unwrap();
                let way = std::iter::successors(Some(first), |&index| {
                    line.index_beside(index, to_the_right).filter(|&next| next != index)
                });
                let way: Vec<Pixels> = way.take(places.len() + 1).map(|index| line.x_for_index(index)).collect();
                assert_eq!(way.len(), places.len(), "{text:?} {to_the_right}: {way:?}, places {places:?}");
                assert!(way.iter().zip(&places).all(|(a, b)| near(*a, f32::from(*b))), "{text:?}: {way:?} {places:?}");
            }
        }
        // In one direction, that is every place in the text.
        for text in [HEBREW, ARABIC] {
            let line = layout(text);
            let way = std::iter::successors(Some(0), |&index| line.index_beside(index, false).filter(|&next| next != index));
            assert_eq!(way.collect::<Vec<_>>(), stops(&line), "{text}");
        }
        // Where the direction changes: "report " stays left, and the name keeps the caret at its letters.
        let line = layout("report דוח (1).docx");
        let way = |from: usize, to_the_right: bool| {
            std::iter::successors(Some(from), |&index| line.index_beside(index, to_the_right)).take(6).collect::<Vec<_>>()
        };
        assert_eq!(way(14, false), [14, 13, 9, 11, 6, 5]);
        assert_eq!(way(5, true), [5, 6, 11, 9, 7, 14]);
    });
}

#[test]
fn a_long_text_breaks_between_words_and_starts_in_the_first_line() {
    with_text_system(|text_system| {
        for text in [
            "Could not open דוח מסכם של כל הפעילות בשנה האחרונה 2026 (עותק אחרון).docx",
            "تقرير شامل عن جميع الأنشطة خلال السنة الماضية مع كل البيانات 2026.pdf",
        ] {
            let width = px(180.0);
            let lines = text_system.shape_text(text.into(), px(SIZE), &[style(text)], Some(width), None).unwrap();
            assert!(lines.len() > 1 && lines.iter().all(|line| line.unwrapped_layout.width <= width), "{text}");
            let words: Vec<&str> = lines.iter().map(|line| line.text.as_ref()).collect();
            assert_eq!(words.join(" "), text);
            // No line could take the first word of the next one.
            for pair in words.windows(2) {
                let longer = format!("{} {}", pair[0], pair[1].split(' ').next().unwrap());
                let line = text_system.layout_line(&longer, px(SIZE), &[style(&longer)], None);
                assert!(line.width > width, "{longer}");
            }
        }
    });
}

/// A Thai tone mark above a vowel, and Vietnamese marks as characters of their own.
#[test]
fn marks_have_the_height_that_directwrite_gives_them() {
    run(|layout| {
        for text in ["\u{e19}\u{e49}\u{e33} \u{e17}\u{e35}\u{e48}\u{e19}\u{e35}\u{e48}.docx", "Vie\u{302}\u{323}t Nam.txt"] {
            let (line, oracle) = (layout(text), Oracle::new(text));
            let differences = oracle.compare(&line);
            assert!(!differences.is_empty() && differences.iter().all(|&difference| difference < 32), "{text}: {differences:?}");
        }
    });
}

#[test]
fn left_to_right_text_keeps_the_order_of_the_text() {
    run(|layout| {
        for text in LEFT_TO_RIGHT {
            let line = layout(text);
            assert!(line.bidi_clusters.is_empty(), "{text}");
            assert_eq!(line.index_beside(0, true), None);
            let positions: Vec<Pixels> = line.runs.iter().flat_map(|run| &run.glyphs).map(|glyph| glyph.position.x).collect();
            assert!(positions.is_sorted(), "{text}: {positions:?}");
        }
    });
}
