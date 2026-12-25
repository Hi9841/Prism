//! The search field (`src/features/palette/PaletteSearchInput.tsx`).

use gpui::{AnyElement, App, Entity, KeyDownEvent, ParentElement, Styled, Window, div, prelude::*, relative};

use crate::components::text_input::{InputStyle, TextInput};
use crate::components::ui::{IconButtonProps, icon_button, kbd, weight};
use crate::features::palette::result_context_menu::MenuChoice;
use crate::gfx::{icon, r, zoomed};
use crate::theme::{Theme, fade, hsla, shadow};

/// What a key press in the search field asks the palette to do.
pub enum SearchKey {
    Move(i32),
    RunSelected,
    OpenSelectedMenu,
    /// A context menu item's own shortcut.
    Shortcut(MenuChoice),
    Dismiss,
    /// Ctrl+K: close the palette (`prism:close`).
    Close,
    ClearQuery,
}

/// The rows that Page Up and Page Down move by (a screen of the default window has ten).
const PAGE_ROWS: i32 = 8;

/// Maps a key press to a palette command (PaletteSearchInput.tsx:35-82).
pub fn search_key(event: &KeyDownEvent, composing: bool) -> Option<SearchKey> {
    if composing {
        return None;
    }
    let k = &event.keystroke;
    let ctrl = k.modifiers.control;
    if let Some(choice) = MenuChoice::for_keystroke(k) {
        return (!event.is_held).then_some(SearchKey::Shortcut(choice));
    }
    if k.key == "menu" || (k.key == "f10" && k.modifiers.shift) {
        return Some(SearchKey::OpenSelectedMenu);
    }
    Some(match k.key.as_str() {
        "down" => SearchKey::Move(1),
        "up" => SearchKey::Move(-1),
        "pagedown" => SearchKey::Move(PAGE_ROWS),
        "pageup" => SearchKey::Move(-PAGE_ROWS),
        // A held Enter repeats: it must not run twice, or confirm a restart.
        "enter" if event.is_held => return None,
        "enter" => SearchKey::RunSelected,
        "escape" => SearchKey::Dismiss,
        // `event.key` is "K" / "W" with Shift held, so the original ignores Ctrl+Shift+K/W.
        "k" if ctrl && !k.modifiers.shift => SearchKey::Close,
        "w" if ctrl && !k.modifiers.shift => SearchKey::Dismiss,
        "backspace" if ctrl => SearchKey::ClearQuery,
        _ => return None,
    })
}

pub fn input_style(t: &Theme) -> InputStyle {
    InputStyle { text: t.fg, placeholder: t.fg_quiet, selection: fade(t.accent, 40.0), caret: t.fg }
}

pub struct SearchInputProps<'a> {
    pub input: &'a Entity<TextInput>,
    pub shortcut: String,
    pub settings_open: bool,
    /// Text in the field: the clear button takes the place of the shortcut.
    pub has_text: bool,
}

use super::{FRAME_INSET, RESULT_ICON_SIZE, RESULT_LABEL_GAP};

const SEARCH_ICON_SIZE: f32 = 16.;
const SEARCH_ICON_INSET: f32 = (RESULT_ICON_SIZE - SEARCH_ICON_SIZE) / 2.;

/// The rendered field. Key handling stays in the palette.
pub fn render_search_input(
    props: SearchInputProps,
    t: &Theme,
    zoom: f32,
    window: &mut Window,
    cx: &mut App,
    on_clear: impl Fn(&mut Window, &mut App) + 'static,
    on_toggle_settings: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let focused = props.input.read(cx).shows_focus(window);
    props.input.update(cx, |input, _| input.style = input_style(t));
    let field_shadow = if focused { zoomed(vec![shadow(0., 4., 16., 0., fade(t.accent, 5.0))], zoom) } else { vec![] };
    let wrapper = div().px(r(FRAME_INSET)).pb(r(6.)).pt(r(18.));
    wrapper.child(
        div()
            .relative()
            .flex()
            .items_center()
            .gap(r(6.))
            // Aligns the 16 px search icon center with the 32 px row icon center (x = 36 px)
            // and the search text with every row title (x = 64 px).
            .pl(r(SEARCH_ICON_INSET - 1. / zoom))
            .pr(r(10.))
            .py(r(9.))
            .rounded(r(14.))
            .bg(hsla(if focused { t.field_bg_focus } else { t.field_bg }))
            .border_1()
            .border_color(hsla(if focused { fade(t.accent, 46.0) } else { t.field_line }))
            .shadow(field_shadow)
            .child(crate::components::ui::inset_top_highlight(t.field_hi, 14.))
            // The focus tint (`.search-field:has(input:focus) > svg`) never applies in the
            // original: the `text-fg-tertiary` utility layer outranks the components layer.
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(r(RESULT_LABEL_GAP + SEARCH_ICON_INSET))
                    .child(div().flex_none().child(icon("search", SEARCH_ICON_SIZE, t.fg_tertiary)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(r(15.))
                            .font_weight(weight(500.))
                            .line_height(relative(1.45))
                            .child(props.input.clone()),
                    ),
            )
            .child(if props.has_text {
                let clear = IconButtonProps {
                    label: "Clear search",
                    icon_name: "x",
                    icon_size: 15.,
                    active: false,
                    disabled: false,
                    focus: None,
                };
                icon_button("clear-search", clear, t, on_clear, window, cx).into_any_element()
            } else {
                kbd(&props.shortcut, t).into_any_element()
            })
            .child(icon_button(
                "settings-trigger",
                IconButtonProps {
                    label: "Settings",
                    icon_name: "settings-2",
                    icon_size: 16.,
                    active: props.settings_open,
                    disabled: false,
                    focus: Some(crate::components::focus::settings_trigger(cx)),
                },
                t,
                on_toggle_settings,
                window,
                cx,
            )),
    )
    .into_any_element()
}
