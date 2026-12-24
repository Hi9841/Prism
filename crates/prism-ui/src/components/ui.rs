//! Shared primitives (`src/components/ui.tsx`): settings rows, key chips, row
//! icons, section labels, the toggle, the segmented control, and icon buttons.

use gpui::{
    AnyElement, App, BoxShadow, ClickEvent, ElementId, FontWeight, IntoElement, ObjectFit, ParentElement,
    Rgba, SharedString, Styled, TextRun, Window, div, img, prelude::*, px, relative,
};

use crate::gfx::{Tween, data_url_image, icon, r, zoomed};
use crate::transition::{self, Timing};
use crate::lib::emoji::{hue_for_name, name_to_monogram};
use crate::lib::icon_images::icon_image;
use crate::lib::types::PaletteIcon;
use crate::theme::{Theme, hsla, motion, shadow, shadow_tile, white};

pub fn weight(w: f32) -> FontWeight {
    FontWeight(w)
}

/// Tailwind `shadow-sm`: `0 1px 3px 0 rgb(0 0 0 / .1), 0 1px 2px -1px rgb(0 0 0 / .1)`.
pub fn shadow_sm() -> Vec<BoxShadow> {
    // GPUI paints the list bottom-up; CSS lists the top shadow first.
    vec![shadow(0., 1., 2., -1., crate::theme::black(0.1)), shadow(0., 1., 3., 0., crate::theme::black(0.1))]
}

/// A single line of text that truncates with an ellipsis.
pub fn truncate(text: impl Into<SharedString>) -> gpui::Div {
    div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(text.into())
}

/// Measures one line of text at the current rem size, in CSS px.
pub fn text_width(text: &str, size_px: f32, font_weight: f32, window: &mut Window) -> f32 {
    let font_size = r(size_px).to_pixels(window.rem_size());
    let mut style = window.text_style();
    style.font_weight = weight(font_weight);
    let run = TextRun {
        len: text.len(),
        font: style.font(),
        color: gpui::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line = window.text_system().layout_line(text, font_size, &[run], None);
    f32::from(line.width) * 16.0 / f32::from(window.rem_size())
}

/* ---------------- Native tooltip ---------------- */

/// The `title` attribute. WebView2 shows the Windows tooltip control after the
/// hover delay, below the pointer, in system metrics (the view zoom does not apply).
/// Use with `.tooltip(title_tooltip(.., t.mode))`.
pub fn title_tooltip(
    text: impl Into<SharedString>,
    mode: crate::theme::Mode,
) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + 'static {
    let text: SharedString = text.into();
    let dark = mode == crate::theme::Mode::Dark;
    move |_, cx| {
        // Parity captures leave the tooltip out, as the captures of the original app did.
        let text = if crate::gfx::parity().is_some() { SharedString::default() } else { text.clone() };
        cx.new(|_| TitleTooltip { text, dark }).into()
    }
}

struct TitleTooltip {
    text: SharedString,
    dark: bool,
}

impl gpui::Render for TitleTooltip {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        let (bg, line, fg) = if self.dark {
            (gpui::rgb(0x20222a), gpui::rgb(0x333745), gpui::rgb(0xf4f5f8))
        } else {
            (gpui::rgb(0xfcfcfd), gpui::rgb(0xe2e4ec), gpui::rgb(0x181a20))
        };
        if self.text.is_empty() {
            return div();
        }
        div().pt(px(18.)).child(
            div()
                .max_w(px(500.))
                .px(px(9.))
                .py(px(5.))
                .rounded(px(6.))
                .border_1()
                .border_color(line)
                .bg(bg)
                .shadow(vec![shadow(0., 3., 10., 0., crate::theme::black(0.22))])
                .font_family(crate::theme::FONT_SANS)
                .text_size(px(11.5))
                .line_height(px(15.))
                .font_weight(weight(500.))
                .text_color(fg)
                .child(self.text.clone()),
        )
    }
}

/* ---------------- Settings row ---------------- */

fn settings_label(title: &str, detail: Option<&str>, t: &Theme) -> gpui::Div {
    div()
        .min_w_0()
        .child(div().text_size(r(13.)).font_weight(weight(500.)).text_color(hsla(t.fg)).child(title.to_owned()))
        .when_some(detail, |d, detail| {
            d.child(div().mt(r(2.)).text_size(r(11.5)).text_color(hsla(t.fg_tertiary)).child(detail.to_owned()))
        })
}

/// A setting with one toggle or one button: the control sits at the right of the label.
pub fn settings_row(title: &str, detail: Option<&str>, control: impl IntoElement, t: &Theme) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap(r(16.))
        .py(r(12.))
        .child(settings_label(title, detail, t).flex_1())
        .child(div().flex_none().child(control))
}

/// A setting with several options: the control sits under the label, over the full column width.
pub fn settings_block(title: &str, detail: Option<&str>, control: impl IntoElement, t: &Theme) -> gpui::Div {
    // Block layout: a wrapped detail in a flex column shrinks a `w_full` control.
    div().w_full().py(r(12.)).child(settings_label(title, detail, t)).child(div().w_full().mt(r(8.)).child(control))
}

/// A remark under a control.
pub fn settings_note(text: &'static str, t: &Theme) -> gpui::Div {
    div().mt(r(8.)).text_size(r(11.)).line_height(relative(1.5)).text_color(hsla(t.fg_tertiary)).child(text)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonTone {
    Neutral,
    /// A destructive action at rest: red text on a red tint.
    Danger,
    /// A destructive action that waits for its second press.
    DangerSolid,
}

/// Text on a `danger` fill. The dark theme's danger is a light tone, where white is about 2:1.
pub fn danger_fg(t: &Theme) -> Rgba {
    if t.is_light() { white(1.0) } else { crate::theme::oklch(0.2, 0.03, 20.0, 1.0) }
}

pub struct SettingsButtonProps {
    pub glyph: Option<&'static str>,
    pub label: &'static str,
    pub tone: ButtonTone,
    pub disabled: bool,
}

/// A 32px settings action (Clear, Quit, Reset, Retry).
pub fn settings_button(
    id: &'static str,
    props: SettingsButtonProps,
    t: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> gpui::Stateful<gpui::Div> {
    let SettingsButtonProps { glyph, label, tone, disabled } = props;
    let id = ElementId::Name(id.into());
    let (text, bg) = match tone {
        ButtonTone::Neutral => ((t.fg_secondary, t.fg), (t.surface, t.surface_active)),
        ButtonTone::Danger => ((t.danger, danger_fg(t)), (t.danger_soft, t.danger)),
        ButtonTone::DangerSolid => ((danger_fg(t), danger_fg(t)), (t.danger, t.danger)),
    };
    let (text, bg) = if disabled { ((text.0, text.0), (bg.0, bg.0)) } else { (text, bg) };
    let paint = transition::hover_paint(&id, text, bg, Timing::PRESS, window, cx);
    let opacity = transition::number(&id, "opacity", if disabled { 0.45 } else { 1.0 }, Timing::PRESS, window, cx);
    let button = transition::press(div().id(id.clone()), &id, !disabled, window, cx);
    crate::components::focus::button(button, !disabled, t)
        .flex()
        .flex_none()
        .items_center()
        .gap(r(6.))
        .h(r(32.))
        .rounded(r(9.))
        .px(r(12.))
        .text_size(r(12.))
        .font_weight(weight(if tone == ButtonTone::Neutral { 500. } else { 600. }))
        .line_height(relative(1.45))
        .bg(hsla(paint.bg))
        .text_color(hsla(paint.text))
        .opacity(opacity)
        .when(!disabled, |d| d.on_click(on_click))
        .when_some(glyph, |d, glyph| d.child(icon(glyph, 14., paint.text)))
        .child(label)
        .child(paint.tracker)
}

/* ---------------- Kbd ---------------- */

pub fn kbd(label: &str, t: &Theme) -> gpui::Div {
    div()
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .min_w(r(20.))
        .h(r(20.))
        .px(r(6.))
        .rounded(r(6.))
        .border_1()
        .border_color(hsla(t.kbd_line))
        .bg(t.kbd.background())
        .text_color(hsla(t.fg_secondary))
        .text_size(r(11.))
        .font_weight(weight(550.))
        .line_height(relative(1.45))
        .child(inset_top_highlight(t.kbd_hi, 5.))
        // Segoe UI has no U+21B5; Chromium falls back to Cambria Math (CSS.getPlatformFontsForNode).
        .when(label.contains('\u{21B5}'), |d| d.font_family("Cambria Math"))
        .child(label.to_owned())
}

/// `box-shadow: inset 0 1px 0 <color>`: a 1px highlight along the top edge.
/// `box-shadow: inset 0 1px 0 color` on a box with corner `radius`: a top
/// border on a rounded overlay, so the line follows the corner curves and
/// tapers like the CSS shadow (a straight line would leave the curve).
pub fn inset_top_highlight(color: Rgba, radius: f32) -> gpui::Div {
    div().absolute().inset_0().rounded(r(radius)).border_t(px(1.)).border_color(hsla(color))
}

/* ---------------- Row icon ---------------- */

pub fn row_icon(icon_value: &PaletteIcon, size: f32, t: &Theme, zoom: f32, window: &mut Window, cx: &App) -> AnyElement {
    let radius = (size * 0.25).clamp(6., 10.);
    match icon_value {
        PaletteIcon::Tile { icon: lucide, tint } => tile(t.tile(tint).background(), size, radius, t, zoom)
            .child(icon(&lucide_file(lucide.0), size * 0.48, white(0.95)))
            .into_any_element(),
        PaletteIcon::Emoji { char } => div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(r(size))
            .child(div().text_size(r((size * 0.6).max(16.))).line_height(relative(1.0)).child(char.clone()))
            .into_any_element(),
        PaletteIcon::Image { src, .. } => {
            let mut frame = div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .rounded(r(radius))
                .bg(hsla(t.surface))
                .size(r(size));
            if let Some(image) = data_url_image(src, window, cx) {
                frame = frame.child(img(image).size_full().object_fit(ObjectFit::Cover).rounded(r(radius)));
            }
            frame.into_any_element()
        }
        PaletteIcon::App { name, icon } => match icon.as_ref().and_then(|icon| icon_image(icon, window, cx)) {
            Some(image) => div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(r(size))
                .child(img(image).size(r((size * 0.875).max(16.))).object_fit(ObjectFit::Contain))
                .into_any_element(),
            None => monogram(name, size, radius, t, zoom),
        },
    }
}

/// `.tile`: a gradient chip with a top highlight and the tile shadow.
fn tile(background: gpui::Background, size: f32, radius: f32, t: &Theme, zoom: f32) -> gpui::Div {
    div()
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(r(size))
        .rounded(r(radius))
        .bg(background)
        .shadow(zoomed(shadow_tile(t), zoom))
        .child(inset_top_highlight(white(0.14), radius))
}

fn monogram(name: &str, size: f32, radius: f32, t: &Theme, zoom: f32) -> AnyElement {
    let hue = hue_for_name(name);
    tile(t.mono_tile(hue).background(), size, radius, t, zoom)
        .child(
            div()
                .font_weight(weight(600.))
                .text_color(hsla(Rgba { a: 0.9, ..white(1.0) }))
                .text_size(r((size * 0.36).max(11.)))
                .line_height(relative(1.45))
                .child(name_to_monogram(name)),
        )
        .into_any_element()
}

/// The asset file of a lucide icon from its React display name.
pub fn lucide_file(display_name: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = display_name.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.push(c.to_ascii_lowercase());
        } else if c.is_ascii_digit() {
            if i > 0 && !chars[i - 1].is_ascii_digit() {
                out.push('-');
            }
            out.push(*c);
        } else {
            out.push(*c);
        }
    }
    out
}

/* ---------------- Section label ---------------- */

pub fn section_label(label: &str, t: &Theme) -> gpui::Div {
    div()
        .text_size(r(12.))
        .font_weight(weight(600.))
        .line_height(relative(1.45))
        .text_color(hsla(t.fg_tertiary))
        .child(label.to_owned())
}

/* ---------------- Toggle ---------------- */

pub struct ToggleProps {
    pub checked: bool,
    pub disabled: bool,
    pub zoom: f32,
}

/// A switch. `on_change` receives the next value.
pub fn toggle(
    id: impl Into<ElementId>,
    props: ToggleProps,
    t: &Theme,
    window: &mut Window,
    cx: &mut App,
    on_change: impl Fn(bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let ToggleProps { checked, disabled, zoom } = props;
    let id: ElementId = id.into();
    // The knob: `transition-transform duration-150 ease-out-soft`. The track: `transition-colors duration-200`.
    let progress = transition::number(&id, "knob", if checked { 1.0 } else { 0.0 }, Timing { ms: 150, ease: motion::ease_out_soft }, window, cx);
    let background = transition::color(&id, "track", if checked { t.accent } else { t.track }, Timing::tw(200), window, cx);
    let opacity = transition::number(&id, "opacity", if disabled { 0.45 } else { 1.0 }, Timing::tw(150), window, cx);
    let on_change = std::rc::Rc::new(on_change);
    let key_change = on_change.clone();
    // A `<button role="switch">`: focusable, Enter and Space toggle it. A disabled one keeps
    // the focus it has, so a short busy state does not drop it.
    crate::components::focus::button(div().id(id.clone()), !disabled, t)
        .when(!disabled, |d| d.on_click(move |_, window, cx| key_change(!checked, window, cx)))
        .relative()
        .flex_none()
        .h(r(24.))
        .w(r(40.))
        .rounded_full()
        .bg(hsla(background))
        .opacity(opacity)
        .child(
            div()
                .absolute()
                .top(r(3.))
                .left(r(3. + 16. * progress))
                .size(r(18.))
                .rounded_full()
                .bg(gpui::white())
                .shadow(zoomed(shadow_sm(), zoom)),
        )
        .child(
            // `after:-inset-2.5`: the hit area extends 10px past the track.
            div()
                .id(ElementId::Name(format!("{id}-hit").into()))
                .absolute()
                .top(r(-10.))
                .bottom(r(-10.))
                .left(r(-10.))
                .right(r(-10.))
                .when(!disabled, |d| {
                    d.on_click(move |_, window, cx| {
                        // The track's own click listener must not fire twice.
                        cx.stop_propagation();
                        on_change(!checked, window, cx)
                    })
                }),
        )
        .into_any_element()
}

/* ---------------- Segmented ---------------- */

pub struct SegmentOption {
    pub value: SharedString,
    pub label: SharedString,
}

pub struct SegmentedProps<'a> {
    pub value: &'a str,
    pub options: Vec<SegmentOption>,
    pub disabled: bool,
    pub zoom: f32,
}

/// A segmented control over the full width of its container, with equal segments.
pub fn segmented(
    id: impl Into<ElementId>,
    props: SegmentedProps<'_>,
    t: &Theme,
    window: &mut Window,
    cx: &mut App,
    on_change: impl Fn(SharedString, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let SegmentedProps { value, options, disabled, zoom } = props;
    let id: ElementId = id.into();
    let active_index = options.iter().position(|o| o.value.as_ref() == value).unwrap_or(0);
    let pill = window.use_keyed_state(ElementId::Name(format!("{id}-pill").into()), cx, |_, _| {
        Tween::at(active_index as f32)
    });
    if pill.read(cx).target() != active_index as f32 {
        pill.update(cx, |p, _| p.set(active_index as f32, crate::gfx::motion_ms(200), motion::ease_out_soft));
    }
    let share = 1.0 / options.len().max(1) as f32;
    let position = pill.read(cx).animate(window);
    // A busy state is often shorter than this fade: the control must not blink.
    let dim = transition::number(&id, "disabled", if disabled { 1.0 } else { 0.0 }, Timing::tw(150), window, cx);
    let on_change = std::rc::Rc::new(on_change);
    // Roving focus: the active option is the tab stop; arrows, Home and End
    // select and focus a neighbor (`selectWithKeyboard`).
    let handles: Vec<gpui::FocusHandle> = (0..options.len())
        .map(|index| crate::components::focus::keyed_handle(ElementId::Name(format!("{id}-focus-{index}").into()), window, cx))
        .collect();
    let values: Vec<SharedString> = options.iter().map(|o| o.value.clone()).collect();
    let key_handles = handles.clone();
    let key_change = on_change.clone();
    div()
        .id(id.clone())
        .when(!disabled, |d| {
            d.on_key_down(move |event: &gpui::KeyDownEvent, window, cx| {
                let count = values.len();
                let next = match event.keystroke.key.as_str() {
                    "left" => (active_index + count - 1) % count,
                    "right" => (active_index + 1) % count,
                    "home" => 0,
                    "end" => count - 1,
                    _ => return,
                };
                cx.stop_propagation();
                key_change(values[next].clone(), window, cx);
                window.focus(&key_handles[next]);
            })
        })
        .relative()
        .w_full()
        .rounded(r(10.))
        .bg(hsla(t.surface))
        .p(r(3.))
        .opacity(1.0 - 0.55 * dim)
        .child(inset_top_highlight(white(0.04), 10.))
        .child(div().relative().flex().w_full().child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(relative(share * position))
                .w(relative(share))
                .rounded(r(7.))
                .bg(hsla(crate::theme::fade(t.seg_active, 100.0 - 65.0 * dim)))
                .shadow(zoomed(vec![shadow(0., 1., 3., 0., t.shade(0.25 * (1.0 - dim)))], zoom))
                .child(inset_top_highlight(white(0.08 - 0.05 * dim), 7.)),
        )
        .children(options.into_iter().enumerate().map(|(index, option)| {
            let active = index == active_index;
            let on_change = on_change.clone();
            let value = option.value.clone();
            let segment_id = ElementId::Name(format!("{id}-{index}").into());
            let (hovered, hover) = transition::hover(&segment_id, window, cx);
            let text = if disabled {
                t.fg_tertiary
            } else if active {
                t.fg
            } else if hovered {
                t.fg_secondary
            } else {
                t.fg_tertiary
            };
            // `transition-colors duration-150`.
            let text = transition::color(&segment_id, "text", text, Timing::tw(150), window, cx);
            // Disabled segments keep their handles: a short busy state does not drop the focus.
            crate::components::focus::button_with(div().id(segment_id), &handles[index], active && !disabled, t)
                .relative()
                .flex()
                .flex_1()
                .min_w_0()
                .h(r(28.))
                .items_center()
                .justify_center()
                .rounded(r(7.))
                .text_size(r(12.))
                .font_weight(weight(500.))
                .line_height(relative(1.45))
                .text_color(hsla(text))
                .when(!disabled, |d| d.on_click(move |_, window, cx| on_change(value.clone(), window, cx)))
                .child(option.label)
                .child(hover)
        })))
        .into_any_element()
}

/* ---------------- Icon button ---------------- */

pub struct IconButtonProps<'a> {
    /// `aria-label` and `title`.
    pub label: &'static str,
    pub icon_name: &'a str,
    pub icon_size: f32,
    pub active: bool,
    pub disabled: bool,
    /// A handle the caller focuses (`[data-settings-trigger]`).
    pub focus: Option<gpui::FocusHandle>,
}

/// A 32px square icon button (`IconButton`) with a lucide icon.
pub fn icon_button(
    id: impl Into<ElementId>,
    props: IconButtonProps<'_>,
    t: &Theme,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> gpui::Stateful<gpui::Div> {
    let IconButtonProps { label, icon_name, icon_size, active, disabled, focus } = props;
    let id: ElementId = id.into();
    let (hovered, hover) = transition::hover(&id, window, cx);
    let hovered = hovered && !active && !disabled;
    // `.press`: color, background-color, opacity, and the press scale.
    let glyph = if active { t.fg } else if hovered { t.fg_secondary } else { t.fg_tertiary };
    let glyph = transition::color(&id, "text", glyph, Timing::PRESS, window, cx);
    let background = if disabled {
        crate::theme::TRANSPARENT
    } else if active {
        t.surface_active
    } else if hovered {
        t.surface_hover
    } else {
        crate::theme::TRANSPARENT
    };
    let background = transition::color(&id, "bg", background, Timing::PRESS, window, cx);
    let opacity = transition::number(&id, "opacity", if disabled { 0.4 } else { 1.0 }, Timing::PRESS, window, cx);
    let button = transition::press(div().id(id.clone()), &id, !disabled, window, cx);
    // `after:-inset-1.5`: the pseudo-element is part of the button, so it extends the button's
    // `:hover`, `:active`, and mouse clicks 6px past each side. The overlay takes the mouse
    // clicks (and lets them bubble, as the DOM does); the button keeps the keyboard clicks.
    let on_click = std::rc::Rc::new(on_click);
    let hover = hover.top(r(-6.)).right(r(-6.)).bottom(r(-6.)).left(r(-6.));
    let hover = if disabled {
        hover
    } else {
        let on_mouse_click = on_click.clone();
        let (_, hover) = transition::active(hover, &id, window, cx);
        hover.on_click(move |event, window, cx| {
            if !matches!(event, ClickEvent::Keyboard(_)) {
                on_mouse_click(window, cx)
            }
        })
    };
    // `aria-disabled` keeps the button focusable.
    let button = match &focus {
        Some(handle) => crate::components::focus::button_with(button, handle, true, t),
        None => crate::components::focus::button(button, true, t),
    };
    button
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(r(32.))
        .rounded(r(10.))
        .bg(hsla(background))
        .opacity(opacity)
        .when(!disabled, |d| {
            d.on_click(move |event, window, cx| {
                if matches!(event, ClickEvent::Keyboard(_)) {
                    on_click(window, cx)
                }
            })
        })
        // An open panel or menu (`active`) would sit under its button's
        // tooltip: a native tooltip hides on the click that opens it.
        .when(!active, |d| d.tooltip(title_tooltip(label, t.mode)))
        .child(icon(icon_name, icon_size, glyph))
        .child(hover)
}
